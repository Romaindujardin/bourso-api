use anyhow::Result;
use chrono;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use base64::Engine;
use tracing::{debug, info};

use crate::account::{Account, AccountKind};

use super::{config::Config, BoursoWebClient};

impl BoursoWebClient {
    /// Fetch transactions from an API endpoint
    async fn fetch_transactions_from_api(&self, url: &str) -> Result<Vec<BankingTransaction>> {
        let mut headers = self.get_headers();
        
        // Add Authorization header if we have a JWT token (for api.boursobank.com)
        if url.contains("api.boursobank.com") {
            // Try to get JWT token from config or cookies
            // For now, we'll rely on cookies being set automatically
            headers.insert("Content-Type", "application/json".parse().unwrap());
        }
        
        let response = self.client.get(url).headers(headers).send().await?;
        let status_code = response.status();
        
        if status_code != 200 {
            let error_text = response.text().await.unwrap_or_default();
            return Err(anyhow::anyhow!("API endpoint returned status {}: {}", status_code, &error_text[..error_text.len().min(200)]));
        }
        
        let response_text = response.text().await?;
        debug!("API response preview: {}", &response_text[..response_text.len().min(500)]);
        
        // Try to parse as JSON - could be direct array or wrapped in object
        match serde_json::from_str::<BankingTransactionsResponse>(&response_text) {
            Ok(transactions_response) => {
                debug!("Successfully parsed {} transactions from API", transactions_response.transactions.len());
                Ok(transactions_response.transactions)
            }
            Err(_) => {
                // Try parsing as direct array
                match serde_json::from_str::<Vec<BankingTransaction>>(&response_text) {
                    Ok(transactions) => {
                        debug!("Successfully parsed {} transactions from API (direct array)", transactions.len());
                        Ok(transactions)
                    }
                    Err(e) => {
                        debug!("Failed to parse API response as JSON: {}, response: {}", e, &response_text[..response_text.len().min(500)]);
                        Err(anyhow::anyhow!("Failed to parse API response"))
                    }
                }
            }
        }
    }
    /// Get the transactions list for a banking account.
    ///
    /// # Arguments
    ///
    /// * `account` - The banking account to get transactions from. Must be a banking account.
    ///
    /// # Returns
    ///
    /// A vector of transactions for the given account.
    #[cfg(not(tarpaulin_include))]
    pub async fn get_banking_transactions(&self, account: &Account) -> Result<Vec<BankingTransaction>> {
        self.get_banking_transactions_with_pages(account, 1).await
    }

    /// Get the transactions list for a banking account, attempting to load older pages.
    ///
    /// This mimics the website “Charger plus / Mouvements précédents” behavior by:
    /// - Fetching the first HTML page
    /// - Discovering candidate “mouvements” URLs in the HTML
    /// - Trying those URLs with page/offset-like parameters for subsequent pages
    ///
    /// The logic is best-effort (the website can change). Results are deduplicated by `reference`.
    #[cfg(not(tarpaulin_include))]
    pub async fn get_banking_transactions_with_pages(
        &self,
        account: &Account,
        pages: usize,
    ) -> Result<Vec<BankingTransaction>> {
        if account.kind != AccountKind::Banking {
            return Err(anyhow::anyhow!("Account is not a banking account"));
        }

        // The correct URL is the HTML page for movements
        // URL format: /compte/cav/{account_id}/mouvements
        let movements_url = format!("{}/compte/cav/{}/mouvements", crate::constants::BASE_URL, account.id);
        debug!("Fetching transactions from: {}", movements_url);

        let pages = pages.max(1).min(50); // safety bound

        let mut all_transactions: Vec<BankingTransaction> = Vec::new();
        let mut seen_refs: HashSet<String> = HashSet::new();
        let mut next_url: Option<String> = Some(movements_url.clone());
        let mut last_pagination_token: Option<String> = None;

        for page_idx in 1..=pages {
            let Some(url_to_fetch) = next_url.clone() else {
                break;
            };

            // For page>1, emulate XHR a bit more closely (the website loads older movements via AJAX).
            let mut headers = self.get_headers();
            if page_idx > 1 {
                headers.insert("X-Requested-With", "XMLHttpRequest".parse().unwrap());
                headers.insert("Accept", "text/html, */*;q=0.1".parse().unwrap());
            }

            let response = self.client.get(&url_to_fetch).headers(headers).send().await?;
            let status_code = response.status();

            if status_code != 200 {
                if page_idx == 1 {
                    return Err(anyhow::anyhow!(
                        "Failed to get banking transactions page. Status: {}",
                        status_code
                    ));
                }
                info!(
                    "Failed to fetch movements page {} (status: {}), stopping pagination.",
                    page_idx,
                    status_code
                );
                break;
            }

            let html = response.text().await?;
            debug!(
                "Fetched movements HTML page {} ({} bytes) from {}",
                page_idx,
                html.len(),
                url_to_fetch
            );

            // Diagnostic: on desktop the browser uses a continuationToken to fetch older movements.
            // If we can't find it, log whether the HTML even contains the keyword.
            if page_idx == 1 {
                if let Some(pos) = html.find("continuationToken") {
                    let start = pos.saturating_sub(200);
                    let end = (pos + 400).min(html.len());
                    info!(
                        "continuationToken keyword found in HTML at byte {} (snippet): {}",
                        pos,
                        html[start..end].replace('\n', " ")
                    );
                } else {
                    info!("continuationToken keyword NOT found in initial HTML.");
                }
            }

            // If the user asked for only 1 page, keep the old “try API first” short-circuit.
            // If they asked for multiple pages, we prioritize HTML pagination via continuationToken.
            if page_idx == 1 && pages == 1 {
                let api_endpoint = find_api_endpoint_in_html(&html, &account.id);
                if let Some(endpoint) = api_endpoint {
                    debug!("Found API endpoint in HTML: {}", endpoint);
                    match self.fetch_transactions_from_api(&endpoint).await {
                        Ok(transactions) if !transactions.is_empty() => {
                            return Ok(transactions);
                        }
                        Err(e) => {
                            debug!(
                                "Failed to fetch from API endpoint: {}, falling back to HTML parsing",
                                e
                            );
                        }
                        _ => {}
                    }
                }

                // Try API endpoint format similar to trading
                let api_urls = vec![
                    format!(
                        "{}/accounts/{}/mouvements?_host=clients.boursobank.com&responseFormat=true",
                        get_banking_base_url(&self.config)?,
                        account.id
                    ),
                    // Try api.boursobank.com format
                    format!(
                        "https://api.boursobank.com/services/api/v1.7/_user_/_{}_/banking/accounts/{}/mouvements",
                        self.config.user_hash.as_ref().unwrap(),
                        account.id
                    ),
                    format!(
                        "https://api.boursobank.com/services/api/v1.7/_user_/_{}_/accounts/{}/mouvements",
                        self.config.user_hash.as_ref().unwrap(),
                        account.id
                    ),
                ];

                for api_url in api_urls {
                    debug!("Trying API endpoint: {}", api_url);
                    match self.fetch_transactions_from_api(&api_url).await {
                        Ok(transactions) if !transactions.is_empty() => {
                            return Ok(transactions);
                        }
                        Err(e) => {
                            debug!("API endpoint {} failed: {}", api_url, e);
                        }
                        _ => {}
                    }
                }
            }

            // Extract transactions from HTML
            let page_transactions = extract_transactions_from_html(&html)?;
            let before_len = all_transactions.len();
            for t in page_transactions {
                if let Some(r) = &t.reference {
                    if seen_refs.insert(r.clone()) {
                        all_transactions.push(t);
                    }
                } else {
                    // fallback dedupe - check more fields to allow legitimate duplicate transactions
                    // Only skip if date, value_date, label, AND amount all match
                    if !all_transactions.iter().any(|x| 
                        x.date == t.date && 
                        x.value_date == t.value_date && 
                        x.label == t.label && 
                        x.amount == t.amount) {
                        all_transactions.push(t);
                    }
                }
            }

            let added = all_transactions.len().saturating_sub(before_len);
            info!(
                "Movements page {}: added {} transaction(s) (total: {})",
                page_idx,
                added,
                all_transactions.len()
            );

            if page_idx > 1 && added == 0 {
                info!("No new transactions on page {}, stopping pagination.", page_idx);
                break;
            }

            // The actual pagination token is stored in HTML attributes:
            // var continuationToken = $('[data-operations-next-pagination]').attr('data-operations-next-pagination');
            // (despite the variable name, the HTML usually contains data-operations-next-pagination="...").
            let token = extract_operations_next_pagination_token(&html);
            if let Some(tok) = &token {
                if last_pagination_token.as_deref() == Some(tok.as_str()) {
                    info!(
                        "Pagination token did not change after page {} (token reused); stopping pagination.",
                        page_idx
                    );
                    break;
                }
                last_pagination_token = Some(tok.clone());
            }

            next_url = token
                .and_then(|tok| build_next_page_url_candidates(&movements_url, &tok).into_iter().next());

            if next_url.is_none() {
                info!(
                    "No pagination token (data-operations-next-pagination) found after page {}, stopping pagination.",
                    page_idx
                );
                break;
            }
        }

        Ok(all_transactions)

    }
}

fn extract_operations_next_pagination_token(html: &str) -> Option<String> {
    // Examples seen in HTML:
    // - <div data-operations-next-pagination="eJ...">
    // - <li ... data-operations-next-pagination="eJ...">
    // - ... data-operations-next-pagination='eJ...'
    let patterns = vec![
        r#"data-operations-next-pagination\s*=\s*"([^"]+)""#,
        r#"data-operations-next-pagination\s*=\s*'([^']+)'"#,
    ];

    for pat in patterns {
        if let Ok(re) = Regex::new(pat) {
            if let Some(cap) = re.captures(html) {
                if let Some(m) = cap.get(1) {
                    let tok = m.as_str().to_string();
                    if !tok.is_empty() {
                        info!(
                            "Found data-operations-next-pagination token in HTML ({} chars)",
                            tok.len()
                        );
                        return Some(tok);
                    }
                }
            }
        }
    }

    None
}

fn build_next_page_url_candidates(movements_url: &str, token: &str) -> Vec<String> {
    // Website seems to use submit=ajax plus a token, and sometimes we observed rumroute in the URL.
    // We generate multiple candidates and will try them in order in the next iteration (we pick first here,
    // but you can extend this later to “try until one works” if needed).
    vec![
        format!("{movements_url}?submit=ajax&continuationToken={token}"),
        format!("{movements_url}?&rumroute=accounts.bank.movements&continuationToken={token}"),
        format!("{movements_url}?continuationToken={token}"),
    ]
}

fn extract_continuation_token(html: &str) -> Option<String> {
    // Token is URL-safe in practice (looks like base64url), so we can reuse as-is.
    // Examples that we try to match, anywhere in the HTML:
    // - continuationToken=eJy1z8tS...
    // - "continuationToken":"eJy1z8tS..."
    // - continuationToken : "eJy1z8tS..."
    //
    // We deliberately keep the pattern very loose and just capture the next
    // non-whitespace / non-separator chunk after "continuationToken".
    let patterns = vec![
        // continuationToken=eJy1...
        r#"continuationToken=([^&"' \t\r\n<>}]+)"#,
        // "continuationToken":"eJy1..."
        r#""continuationToken"\s*:\s*"([^"]+)""#,
        // continuationToken : 'eJy1...'
        r#"continuationToken\s*:\s*'([^']+)'"#,
        // data-continuation-token="..."
        r#"data-[a-z0-9_-]*continuation[a-z0-9_-]*\s*=\s*"([^"]+)""#,
        r#"data-[a-z0-9_-]*continuation[a-z0-9_-]*\s*=\s*'([^']+)'"#,
        // sometimes token is embedded as ...continuationToken\u003dXXXX\u0026...
        r#"continuationToken\\u003d([^\\"]+)"#,
    ];

    for pat in patterns {
        if let Ok(re) = Regex::new(pat) {
            if let Some(cap) = re.captures(html) {
                if let Some(m) = cap.get(1) {
                    let token = m.as_str().to_string();
                    if !token.is_empty() {
                        info!("Found continuationToken pattern in HTML ({} chars)", token.len());
                        return Some(token);
                    }
                }
            }
        }
    }

    None
}

fn discover_pagination_urls_from_html(html: &str) -> Vec<String> {
    // Best-effort: try to find any URL that looks like it could fetch more mouvements.
    // We keep only URLs containing "mouvements" and some pagination-ish hint.
    let mut out: Vec<String> = Vec::new();
    let patterns = vec![
        // href="...mouvements..."
        Regex::new(r#"(?is)\bhref\s*=\s*"([^"]*mouvements[^"]*)""#).ok(),
        Regex::new(r#"(?is)\bhref\s*=\s*'([^']*mouvements[^']*)'"#).ok(),
        // data-url="...mouvements..."
        Regex::new(r#"(?is)\bdata-url\s*=\s*"([^"]*mouvements[^"]*)""#).ok(),
        Regex::new(r#"(?is)\bdata-url\s*=\s*'([^']*mouvements[^']*)'"#).ok(),
        // JSON-ish: "url":"...mouvements..."
        Regex::new(r#"(?is)"url"\s*:\s*"([^"]*mouvements[^"]*)""#).ok(),
    ];

    for pat in patterns {
        if let Some(pat) = pat {
            for cap in pat.captures_iter(html) {
                if let Some(m) = cap.get(1) {
                    let mut u = m.as_str().to_string();
                    if u.starts_with("\\/") {
                        u = u.replace("\\/", "/");
                    }
                    if u.starts_with("/") {
                        u = format!("{}{}", crate::constants::BASE_URL, u);
                    }
                    let lower = u.to_lowercase();
                    let looks_paginated = lower.contains("page=")
                        || lower.contains("offset=")
                        || lower.contains("limit=")
                        || lower.contains("cursor=")
                        || lower.contains("before=")
                        || lower.contains("after=")
                        || lower.contains("suiv")
                        || lower.contains("preced")
                        || lower.contains("more")
                        || lower.contains("load");
                    if looks_paginated && !out.contains(&u) {
                        out.push(u);
                    }
                }
            }
        }
    }

    out
}

fn build_pagination_attempts(template: &str, page_idx: usize, page_size: usize) -> Vec<String> {
    // Best-effort rewriting of common query parameters.
    // Returns multiple attempts (the caller will pick first successful).
    let mut out = Vec::new();
    let mut t = template.to_string();

    if t.starts_with("\\/") {
        t = t.replace("\\/", "/");
    }
    if t.starts_with("/") {
        t = format!("{}{}", crate::constants::BASE_URL, t);
    }

    // If it already has page=, replace it.
    if t.contains("page=") {
        out.push(replace_query_param(&t, "page", &page_idx.to_string()));
        out.push(replace_query_param(&t, "p", &page_idx.to_string()));
    } else if t.contains("offset=") || t.contains("limit=") {
        out.push(replace_query_param(
            &t,
            "offset",
            &((page_idx - 1) * page_size).to_string(),
        ));
        out.push(replace_query_param(&t, "limit", &page_size.to_string()));
    } else {
        // Add page= or offset=.
        out.push(append_query_param(&t, "page", &page_idx.to_string()));
        out.push(append_query_param(
            &t,
            "offset",
            &((page_idx - 1) * page_size).to_string(),
        ));
    }

    out.into_iter().filter(|s| !s.is_empty()).collect()
}

fn append_query_param(url: &str, key: &str, value: &str) -> String {
    if url.contains('?') {
        format!("{}&{}={}", url, key, value)
    } else {
        format!("{}?{}={}", url, key, value)
    }
}

fn replace_query_param(url: &str, key: &str, value: &str) -> String {
    let re = Regex::new(&format!(r#"(?i)([?&]{}=)[^&#]*"#, regex::escape(key)));
    if let Ok(re) = re {
        if re.is_match(url) {
            return re
                .replace(url, format!("${{1}}{}", value))
                .to_string();
        }
    }
    append_query_param(url, key, value)
}

fn get_banking_base_url(config: &Config) -> Result<String> {
    if config.user_hash.is_none() {
        return Err(anyhow::anyhow!("User hash is not set"));
    }

    Ok(format!(
        "{}/_user_/_{}_/banking",
        config.api_url,
        config.user_hash.as_ref().unwrap()
    ))
}


#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BankingTransactionsResponse {
    pub transactions: Vec<BankingTransaction>,
}

/// A banking transaction
#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BankingTransaction {
    /// Transaction date in format YYYY-MM-DD
    pub date: String,
    /// Transaction value date in format YYYY-MM-DD
    pub value_date: Option<String>,
    /// Transaction label/description
    pub label: String,
    /// Transaction amount in euros (positive for credit, negative for debit)
    pub amount: f64,
    /// Transaction currency (e.g., "EUR")
    pub currency: String,
    /// Transaction category if available
    pub category: Option<String>,
    /// Transaction reference number
    pub reference: Option<String>,
    /// Balance after this transaction in euros
    pub balance: Option<f64>,
}

/// Calculate balances for transactions starting from an initial balance.
/// 
/// Transactions are assumed to be ordered from most recent to oldest.
/// The initial balance is the current account balance (after the most recent transaction).
/// For each transaction, the balance after that transaction is calculated by:
/// - Starting from the initial balance
/// - Subtracting all amounts of more recent transactions
/// 
/// Example: If initial_balance = 1000.00, and transactions are:
/// - Transaction 0 (most recent): amount = -10.00, balance_after = 1000.00
/// - Transaction 1: amount = -20.00, balance_after = 1000.00 - (-10.00) = 1010.00
/// - Transaction 2 (oldest): amount = -30.00, balance_after = 1000.00 - (-10.00) - (-20.00) = 1030.00
pub fn calculate_transaction_balances(
    transactions: &mut Vec<BankingTransaction>,
    initial_balance: i64, // in cents
) {
    if transactions.is_empty() {
        return;
    }
    
    // Convert initial balance from cents to euros
    let initial_balance_euros = initial_balance as f64 / 100.0;
    
    // The most recent transaction (index 0) has balance = initial_balance
    transactions[0].balance = Some(initial_balance_euros);
    
    // For each subsequent transaction, calculate balance by subtracting all previous amounts
    for i in 1..transactions.len() {
        // Balance after transaction i = initial_balance - sum of all amounts before i
        let sum_previous_amounts: f64 = transactions[0..i]
            .iter()
            .map(|t| t.amount)
            .sum();
        
        let balance_after = initial_balance_euros - sum_previous_amounts;
        transactions[i].balance = Some(balance_after);
    }
}

/// Convert transactions to CSV format
pub fn transactions_to_csv(transactions: &[BankingTransaction]) -> String {
    let mut csv = String::new();
    
    // CSV header
    csv.push_str("date,value_date,label,amount,currency,category,reference,balance\n");
    
    // CSV rows
    for tx in transactions {
        csv.push_str(&format!(
            "{},{},{},{:.2},{},{},{},{}\n",
            tx.date,
            tx.value_date.as_ref().unwrap_or(&String::new()),
            // Escape quotes and commas in label
            escape_csv_field(&tx.label),
            tx.amount,
            tx.currency,
            tx.category.as_ref().map(|s| escape_csv_field(s)).unwrap_or_default(),
            tx.reference.as_ref().unwrap_or(&String::new()),
            tx.balance.map(|b| format!("{:.2}", b)).unwrap_or_default(),
        ));
    }
    
    csv
}

/// Escape CSV field (wrap in quotes if contains comma, quote, or newline)
fn escape_csv_field(field: &str) -> String {
    if field.contains(',') || field.contains('"') || field.contains('\n') {
        format!("\"{}\"", field.replace("\"", "\"\""))
    } else {
        field.to_string()
    }
}

/// Extract transactions from HTML page
/// Boursorama loads transactions in the HTML page, either as embedded JSON or in HTML tables
fn extract_transactions_from_html(html: &str) -> Result<Vec<BankingTransaction>> {
    // Try to find JSON data embedded in the page
    // Boursorama often embeds transaction data in script tags or data attributes
    // Try both "transactions" and "mouvements" (French term)
    let patterns = vec![
        Regex::new(r#"(?s)"mouvements"\s*:\s*(\[.*?\])"#),
        Regex::new(r#"(?s)mouvements\s*=\s*(\[.*?\])"#),
        Regex::new(r#"(?s)"transactions"\s*:\s*(\[.*?\])"#),
        Regex::new(r#"(?s)transactions\s*=\s*(\[.*?\])"#),
        Regex::new(r#"(?s)data-mouvements\s*=\s*"([^"]+)"#),
        Regex::new(r#"(?s)data-transactions\s*=\s*"([^"]+)"#),
        Regex::new(r#"(?s)<script[^>]*>.*?mouvements.*?(\[.*?\]).*?</script>"#),
        Regex::new(r#"(?s)<script[^>]*>.*?transactions.*?(\[.*?\]).*?</script>"#),
        // Try to find JSON in data attributes or script tags with more flexible patterns
        Regex::new(r#"(?s)window\.__INITIAL_STATE__\s*=\s*(\{.*?\});"#),
        Regex::new(r#"(?s)window\.__DATA__\s*=\s*(\{.*?\});"#),
    ];

    for pattern_result in patterns {
        if let Ok(pattern) = pattern_result {
            if let Some(captures) = pattern.captures(html) {
                if let Some(json_str) = captures.get(1) {
                    let json_str = json_str.as_str();
                    // Try to decode HTML entities if needed
                    let json_str = json_str.replace("&quot;", "\"").replace("&amp;", "&").replace("&#39;", "'");
                    
                    // Try parsing as array directly
                    match serde_json::from_str::<Vec<BankingTransaction>>(&json_str) {
                        Ok(transactions) => {
                            debug!("Found {} transactions in HTML (direct array)", transactions.len());
                            return Ok(transactions);
                        }
                        Err(_) => {
                            // Try parsing as object with transactions/mouvements field
                            if let Ok(json_value) = serde_json::from_str::<serde_json::Value>(&json_str) {
                                if let Some(transactions_array) = json_value.get("mouvements").or(json_value.get("transactions")) {
                                    if let Ok(transactions) = serde_json::from_value::<Vec<BankingTransaction>>(transactions_array.clone()) {
                                        debug!("Found {} transactions in HTML (nested object)", transactions.len());
                                        return Ok(transactions);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Try to find API endpoint URL in the page that loads transactions via AJAX
    let api_url_patterns = vec![
        Regex::new(r#"(?s)/_user_/[^/]+/banking/accounts/[^/]+/mouvements[^"']*"#),
        Regex::new(r#"(?s)/_user_/[^/]+/banking/accounts/[^/]+/transactions[^"']*"#),
    ];
    
    for pattern_result in api_url_patterns {
        if let Ok(pattern) = pattern_result {
            if let Some(captures) = pattern.captures(html) {
                debug!("Found potential API URL in HTML: {}", captures.get(0).unwrap().as_str());
            }
        }
    }

    // If no JSON found, try to parse HTML structure
    // Boursorama displays transactions in elements with IDs like "movement-*"
    info!("No JSON found, trying to parse HTML movement elements");
    info!("HTML size: {} bytes", html.len());
    
    let mut all_transactions = Vec::new();
    
    // Count how many movement IDs we can find
    let movement_id_count_pattern = Regex::new(r#"(?s)id="movement-([^"]+)""#).ok();
    if let Some(pattern) = movement_id_count_pattern {
        let count = pattern.captures_iter(html).count();
        info!("Found {} movement IDs in HTML", count);
    }
    
    // Strategy: Find all movement IDs first, then for each ID, find its parent block container
    let movement_id_pattern = Regex::new(r#"(?s)id="movement-([^"]+)""#).ok();
    if let Some(id_pattern) = movement_id_pattern {
        let mut processed_ids = HashSet::new();
        
        for cap in id_pattern.captures_iter(html) {
            if let Some(id_match) = cap.get(1) {
                let id = id_match.as_str();
                
                // Skip if we already processed this ID
                if processed_ids.contains(id) {
                    continue;
                }
                processed_ids.insert(id.to_string());
                
                info!("Processing movement ID: {}", id);
                
                // Find the position of this ID in the HTML
                if let Some(id_pos_match) = cap.get(0) {
                    let id_pos = id_pos_match.start();
                    
                    // Try to find the parent <li> container for this transaction to isolate it better
                    // This is especially important for authorization payments to avoid mixing data
                    let context_html;
                    
                    // Look backwards for the opening <li> tag with class containing "list-operation-item"
                    let mut li_start = id_pos;
                    let mut found_li_start = false;
                    
                    // Search backwards for <li class="list-operation-item or <li class="...list-operation-item
                    let mut search_back_start = id_pos.saturating_sub(2000);
                    // Ensure UTF-8 char boundary
                    while search_back_start > 0 && !html.is_char_boundary(search_back_start) {
                        search_back_start -= 1;
                    }
                    let search_back_window = &html[search_back_start..id_pos];
                    if let Some(li_pos) = search_back_window.rfind("<li") {
                        // Check if this <li> contains "list-operation-item" in its attributes
                        let li_absolute_pos = search_back_start + li_pos;
                        let mut check_end = (li_absolute_pos + 200).min(html.len());
                        // Ensure UTF-8 char boundary
                        while check_end < html.len() && !html.is_char_boundary(check_end) {
                            check_end += 1;
                        }
                        let li_tag = &html[li_absolute_pos..check_end];
                        if li_tag.contains("list-operation-item") {
                            li_start = li_absolute_pos;
                            found_li_start = true;
                        }
                    }
                    
                    // Look forwards for the closing </li> tag
                    let mut li_end = (id_pos + 10000).min(html.len());
                    if found_li_start {
                        // Find the matching </li> tag
                        let search_start = li_start;
                        let mut search_end = (search_start + 15000).min(html.len());
                        // Ensure UTF-8 char boundary
                        while search_end < html.len() && !html.is_char_boundary(search_end) {
                            search_end += 1;
                        }
                        let search_window = &html[search_start..search_end];
                        
                        // Find the first </li> after our ID position
                        if let Some(li_close_pos) = search_window.find("</li>") {
                            let mut calculated_end = search_start + li_close_pos + 5; // +5 for "</li>"
                            // Ensure UTF-8 char boundary
                            while calculated_end < html.len() && !html.is_char_boundary(calculated_end) {
                                calculated_end += 1;
                            }
                            li_end = calculated_end;
                        }
                    } else {
                        // Fallback: use the old method with fixed window
                        let mut context_start = id_pos.saturating_sub(5000);
                        let mut context_end = (id_pos + 5000).min(html.len());
                        while context_start > 0 && !html.is_char_boundary(context_start) {
                            context_start -= 1;
                        }
                        while context_end < html.len() && !html.is_char_boundary(context_end) {
                            context_end += 1;
                        }
                        li_start = context_start;
                        li_end = context_end;
                    }
                    
                    // Ensure UTF-8 boundaries
                    while li_start > 0 && !html.is_char_boundary(li_start) {
                        li_start -= 1;
                    }
                    while li_end < html.len() && !html.is_char_boundary(li_end) {
                        li_end += 1;
                    }
                    
                    context_html = html[li_start..li_end].to_string();
                    
                    info!("Extracting context for ID {} (context size: {} bytes)", id, context_html.len());
                    
                    // Extract transaction from this context
                    match parse_transaction_from_movement_element(id, &context_html, &html) {
                        Ok(transaction) => {
                            info!("Successfully parsed transaction: {} - {} - {} euros", transaction.date, transaction.label, transaction.amount);
                            // Avoid duplicates - use reference if available, otherwise check multiple fields
                            let is_duplicate = if let Some(ref_id) = &transaction.reference {
                                all_transactions.iter().any(|t: &BankingTransaction| 
                                    t.reference.as_ref() == Some(ref_id))
                            } else {
                                all_transactions.iter().any(|t: &BankingTransaction| 
                                    t.date == transaction.date && 
                                    t.value_date == transaction.value_date && 
                                    t.label == transaction.label && 
                                    t.amount == transaction.amount)
                            };
                            if !is_duplicate {
                                all_transactions.push(transaction);
                            }
                        }
                        Err(e) => {
                            info!("Failed to parse transaction {}: {}", id, e);
                        }
                    }
                }
            }
        }
    }
    
    info!("After parsing blocks: found {} transactions", all_transactions.len());
    
    // If no blocks found, try to find the list container and parse all transactions from it
    if all_transactions.is_empty() {
        // More flexible pattern for list container (handles spaces in class names)
        let list_pattern = Regex::new(r#"(?s)<[^>]*class="[^"]*list[^"]*list__movement[^"]*"[^>]*>(.*?)</[^>]+>"#).ok();
        if let Some(pattern) = list_pattern {
            if let Some(captures) = pattern.captures(html) {
                if let Some(list_content) = captures.get(1) {
                    debug!("Found list__movement container, size: {} bytes", list_content.as_str().len());
                    // Find all elements with IDs starting with "movement-"
                    let movement_id_pattern = Regex::new(r#"(?s)id="movement-([^"]+)""#).ok();
                    
                    if let Some(movement_pattern) = movement_id_pattern {
                        let mut id_count = 0;
                        for cap in movement_pattern.captures_iter(list_content.as_str()) {
                            if let Some(id_match) = cap.get(1) {
                                let id = id_match.as_str();
                                id_count += 1;
                                debug!("Found movement ID {} in list container", id);
                                // Try to extract transaction from this element and its context
                                match parse_transaction_from_movement_element(id, "", list_content.as_str()) {
                                    Ok(transaction) => {
                                        debug!("Successfully parsed transaction: {} - {} - {}", transaction.date, transaction.label, transaction.amount);
                                        // Avoid duplicates - use reference if available, otherwise check multiple fields
                                        let is_duplicate = if let Some(ref_id) = &transaction.reference {
                                            all_transactions.iter().any(|t: &BankingTransaction| 
                                                t.reference.as_ref() == Some(ref_id))
                                        } else {
                                            all_transactions.iter().any(|t: &BankingTransaction| 
                                                t.date == transaction.date && 
                                                t.value_date == transaction.value_date && 
                                                t.label == transaction.label && 
                                                t.amount == transaction.amount)
                                        };
                                        if !is_duplicate {
                                            all_transactions.push(transaction);
                                        }
                                    }
                                    Err(e) => {
                                        debug!("Failed to parse transaction {}: {}", id, e);
                                    }
                                }
                            }
                        }
                        debug!("Found {} movement IDs in list container", id_count);
                    } else {
                        debug!("Could not create movement ID pattern");
                    }
                } else {
                    debug!("Could not extract list content");
                }
            } else {
                debug!("Could not find list__movement container");
            }
        } else {
            debug!("Could not create list pattern");
        }
    }
    
    debug!("After parsing list container: found {} transactions", all_transactions.len());
    
    // Fallback: try to find individual movement elements directly in HTML
    if all_transactions.is_empty() {
        // More flexible pattern for movement IDs
        let movement_id_pattern = Regex::new(r#"(?s)id="movement-([^"]+)"[^>]*>(.*?)(?=<[^>]*id="movement-|</[^>]+>|$)"#).ok();
        
        if let Some(pattern) = movement_id_pattern {
            for cap in pattern.captures_iter(html) {
                if let (Some(id_match), Some(content_match)) = (cap.get(1), cap.get(2)) {
                    let id = id_match.as_str();
                    let content_html = content_match.as_str();
                    
                    // Try to extract transaction from this element
                    if let Ok(transaction) = parse_transaction_from_movement_element(id, content_html, html) {
                        // Avoid duplicates
                        if !all_transactions.iter().any(|t: &BankingTransaction| 
                            t.label == transaction.label && 
                            t.amount == transaction.amount) {
                            all_transactions.push(transaction);
                        }
                    }
                }
            }
        }
    }
    
    if !all_transactions.is_empty() {
        debug!("Found {} transactions in HTML movement elements", all_transactions.len());
        return Ok(all_transactions);
    }
    
    // Fallback: try to parse table rows (old method)
    debug!("Trying fallback: parse HTML table rows");
    
    let table_body_pattern = Regex::new(r#"(?s)<tbody[^>]*>(.*?)</tbody>"#).ok();
    let html_to_parse = if let Some(pattern) = table_body_pattern {
        if let Some(captures) = pattern.captures(html) {
            captures.get(1).map(|m| m.as_str()).unwrap_or(html)
        } else {
            html
        }
    } else {
        html
    };
    
    let table_row_patterns = vec![
        Regex::new(r#"(?s)<tr[^>]*>(.*?)</tr>"#),
        Regex::new(r#"(?s)<tr[^>]*data-movement[^>]*>(.*?)</tr>"#),
        Regex::new(r#"(?s)<tr[^>]*class="[^"]*movement[^"]*"[^>]*>(.*?)</tr>"#),
    ];
    
    for pattern_result in table_row_patterns {
        if let Ok(pattern) = pattern_result {
            for cap in pattern.captures_iter(html_to_parse) {
                if let Some(row_html) = cap.get(1) {
                    if let Ok(transaction) = parse_transaction_from_table_row(row_html.as_str()) {
                        if !all_transactions.iter().any(|t: &BankingTransaction| 
                            t.date == transaction.date && 
                            t.label == transaction.label && 
                            t.amount == transaction.amount) {
                            all_transactions.push(transaction);
                        }
                    }
                }
            }
        }
    }
    
    if !all_transactions.is_empty() {
        debug!("Found {} transactions in HTML table", all_transactions.len());
        return Ok(all_transactions);
    }
    
    debug!("No transactions found in HTML. The page might load transactions dynamically via AJAX.");
    debug!("HTML preview (first 2000 chars): {}", &html[..html.len().min(2000)]);
    Ok(Vec::new())
}

/// Find API endpoint URL in HTML that loads transactions
fn find_api_endpoint_in_html(html: &str, _account_id: &str) -> Option<String> {
    // Try various patterns to find the API endpoint
    let patterns = vec![
        Regex::new(r#"(?s)"url"\s*:\s*"([^"]*mouvements[^"]*)""#),
        Regex::new(r#"(?s)"endpoint"\s*:\s*"([^"]*mouvements[^"]*)""#),
        Regex::new(r#"(?s)apiUrl["\s:]+"([^"]*mouvements[^"]*)""#),
        Regex::new(r#"(?s)/_user_/[^/]+/banking/accounts/[^/]+/mouvements[^"']*"#),
    ];
    
    for pattern_result in patterns {
        if let Ok(pattern) = pattern_result {
            if let Some(captures) = pattern.captures(html) {
                if let Some(url_match) = captures.get(1) {
                    let mut url = url_match.as_str().to_string();
                    // If relative URL, make it absolute
                    if url.starts_with("/") {
                        url = format!("{}{}", crate::constants::BASE_URL, url);
                    }
                    return Some(url);
                }
            }
        }
    }
    
    None
}

/// Parse a transaction from a movement element (ID starting with "movement-")
fn parse_transaction_from_movement_element(id: &str, content_html: &str, full_html: &str) -> Result<BankingTransaction> {
    fn preview_chars(s: &str, max_chars: usize) -> String {
        s.chars().take(max_chars).collect::<String>()
    }

    fn decode_embedded_movement_json(id: &str) -> Option<serde_json::Value> {
        if !id.starts_with("eyJ") {
            return None;
        }

        // Boursorama sometimes uses base64/base64url of a small JSON blob, e.g. {"id": "...", "d": "2026-01-24", ...}
        let candidates = [
            base64::engine::general_purpose::URL_SAFE_NO_PAD,
            base64::engine::general_purpose::URL_SAFE,
            base64::engine::general_purpose::STANDARD_NO_PAD,
            base64::engine::general_purpose::STANDARD,
        ];

        for engine in candidates {
            if let Ok(bytes) = engine.decode(id.as_bytes()) {
                if let Ok(s) = std::str::from_utf8(&bytes) {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(s) {
                        return Some(v);
                    }
                }
            }
        }
        None
    }

    fn extract_date_from_decoded_id(id: &str) -> Option<String> {
        let v = decode_embedded_movement_json(id)?;
        for key in ["d", "date", "operationDate", "bookingDate"] {
            if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
                let s = s.trim();
                if !s.is_empty() {
                    return Some(s.to_string());
                }
            }
        }
        None
    }

    fn extract_value_date_from_decoded_id(id: &str) -> Option<String> {
        let v = decode_embedded_movement_json(id)?;
        for key in ["vd", "dv", "valueDate", "value_date", "valeurDate"] {
            if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
                let s = s.trim();
                if !s.is_empty() {
                    return Some(s.to_string());
                }
            }
        }
        None
    }

    fn extract_nearest_group_date_from_html(id: &str, full_html: &str) -> Option<String> {
        // Find the movement position and look backwards for the nearest date header in a reasonable window.
        let needle1 = format!("aria-describedby=\"movement-{}\"", id);
        let needle2 = format!("id=\"movement-{}\"", id);

        let pos = full_html.find(&needle1).or_else(|| full_html.find(&needle2))?;
        let mut window_start = pos.saturating_sub(25_000);
        
        // Ensure UTF-8 char boundary
        while window_start > 0 && !full_html.is_char_boundary(window_start) {
            window_start -= 1;
        }
        
        let window = &full_html[window_start..pos];

        // Try HTML-ish patterns first (data-date/datetime), then French human dates.
        let patterns: [&str; 4] = [
            r#"data-date\s*=\s*"(\d{4}-\d{2}-\d{2})""#,
            r#"datetime\s*=\s*"(\d{4}-\d{2}-\d{2})""#,
            r#"(?i)((?:lundi|mardi|mercredi|jeudi|vendredi|samedi|dimanche)\s+\d{1,2}\s+(?:janvier|février|mars|avril|mai|juin|juillet|août|septembre|octobre|novembre|décembre)\s+\d{4})"#,
            r#"(\d{2}/\d{2}/\d{4})"#,
        ];

        for pat in patterns {
            if let Ok(re) = Regex::new(pat) {
                if let Some(last) = re.captures_iter(window).last().and_then(|c| c.get(1)) {
                    let s = last.as_str().trim();
                    if !s.is_empty() {
                        return Some(s.to_string());
                    }
                }
            }
        }
        None
    }

    fn extract_date_from_label_short(label: &str) -> Option<String> {
        // Fallback: many card labels embed a short date like "CARTE 19/01/26 ..."
        let re = Regex::new(r#"(\d{2}/\d{2}/\d{2})"#).ok()?;
        let cap = re.captures(label)?;
        let s = cap.get(1)?.as_str();
        let parts: Vec<&str> = s.split('/').collect();
        if parts.len() != 3 {
            return None;
        }
        let yyyy = format!("20{}", parts[2]);
        Some(format!("{}/{}/{}", parts[0], parts[1], yyyy))
    }

    // Narrow to the <li class="list-operation-item"...> that matches this movement ID.
    // This avoids picking an amount/date belonging to a different operation in the page.
    let source = if !content_html.is_empty() { content_html } else { full_html };
    let mut html_to_parse = source;

    if let Some(idx) = source.find(&format!("aria-describedby=\"movement-{}\"", id)) {
        // Find nearest enclosing list-operation-item <li ...> ... </li> (approx by next <li).
        let before = &source[..idx];
        if let Some(li_start_rel) = before.rfind("<li class=\"list-operation-item") {
            let after_li_start = &source[li_start_rel..];
            if let Some(next_li_rel) = after_li_start[1..].find("<li class=\"list-operation-item") {
                html_to_parse = &after_li_start[..(1 + next_li_rel)];
            } else {
                html_to_parse = after_li_start;
            }
        } else {
            // fallback: keep a reasonable context around idx
            let start = idx.saturating_sub(4000);
            let end = (idx + 4000).min(source.len());
            html_to_parse = &source[start..end];
        }
    }
    
    // Check if this is an authorization payment (autorisation de paiement)
    let is_authorization = html_to_parse.contains("Autorisation paiement") || 
                          html_to_parse.contains("autorisation paiement") ||
                          html_to_parse.contains("Autorisation de paiement");
    
    // Extract specific elements from the HTML block
    // 1. Extract label from list-operation-item__label or list__movement--label-user
    let mut label_str = String::new();
    let label_patterns = vec![
        Regex::new(&format!(r#"(?s)<[^>]*class="[^"]*list-operation-item__label[^"]*"[^>]*id="movement-{}"[^>]*>(.*?)</[^>]+>"#, regex::escape(id))).ok(),
        Regex::new(&format!(r#"(?s)<[^>]*id="movement-{}"[^>]*class="[^"]*list-operation-item__label[^"]*"[^>]*>(.*?)</[^>]+>"#, regex::escape(id))).ok(),
        Regex::new(r#"(?s)<[^>]*class="[^"]*list__movement--label-user[^"]*"[^>]*>(.*?)</[^>]+>"#).ok(),
    ];
    
    for label_pattern in label_patterns {
        if let Some(ref pattern) = label_pattern {
            if let Some(cap) = pattern.captures(html_to_parse) {
                if let Some(label_match) = cap.get(1) {
                    let label_html = label_match.as_str();
                    // Extract text from label HTML
                    let text_pattern = Regex::new(r#"(?s)<[^>]+>"#).ok();
                    label_str = label_html.to_string();
                    if let Some(pattern) = text_pattern {
                        label_str = pattern.replace_all(&label_str, " ").to_string();
                    }
                    label_str = label_str
                        .replace("&nbsp;", " ")
                        .replace("&amp;", "&")
                        .replace("&quot;", "\"")
                        .replace("&#39;", "'")
                        .replace("\u{a0}", " ")
                        .trim()
                        .to_string();
                    
                    // For authorization payments, try to extract the real merchant name before "Autorisation paiement"
                    if is_authorization && label_str.contains("Autorisation") {
                        // Look for text before "Autorisation paiement" - that's usually the real label
                        if let Some(auth_pos) = label_str.find("Autorisation") {
                            let before_auth = &label_str[..auth_pos].trim();
                            if !before_auth.is_empty() && before_auth.len() < 100 {
                                label_str = before_auth.to_string();
                            }
                        }
                    }
                    
                    if !label_str.is_empty() {
                        break;
                    }
                }
            }
        }
    }
    
    // 2. Extract amount from list-operation-item__amount or find it in the text
    // For authorization payments, be more strict: only look for amount in elements that are clearly
    // associated with this transaction ID (within the same <li> container)
    let mut amount_str = String::new();
    
    // First, try to find amount in an element that's clearly associated with this movement ID
    // Look for amount elements that are near the movement ID or within the same container
    let amount_element_pattern = Regex::new(r#"(?s)<[^>]*class="[^"]*list-operation-item__amount[^"]*"[^>]*>(.*?)</[^>]+>"#).ok();
    if let Some(ref pattern) = amount_element_pattern {
        // For authorization payments, be more careful: only take amounts that appear after the movement ID
        // (to avoid picking up amounts from previous transactions)
        for cap in pattern.captures_iter(html_to_parse) {
            if let Some(amount_match) = cap.get(1) {
                let amount_html = amount_match.as_str();
                let text_pattern = Regex::new(r#"(?s)<[^>]+>"#).ok();
                let mut amount_text = amount_html.to_string();
                if let Some(pattern) = text_pattern {
                    amount_text = pattern.replace_all(&amount_text, " ").to_string();
                }
                amount_text = amount_text.trim().to_string();
                // Extract amount pattern from the text
                // Handle formats with comma (French decimal separator): "8,10 €" or "1 200,50 €"
                // Also handle formats without comma: "810 €" or "1 200 €"
                // Support spaces as thousands separator: "1 200 €" or "12 345,67 €"
                let amount_value_pattern = Regex::new(r#"(?i)([−-]?\s*(?:\d{1,3}(?:\s+\d{3})*(?:[,\s]\d{2})?|\d+(?:[,\s]\d{2})?)\s*€)"#).ok();
                if let Some(ref pattern) = amount_value_pattern {
                    if let Some(cap) = pattern.captures(&amount_text) {
                        let candidate = cap.get(1).map(|m| m.as_str().trim().to_string()).unwrap_or_default();
                        if !candidate.is_empty() {
                            // For authorization payments, prefer amounts that appear after the movement ID
                            // to avoid picking up amounts from previous transactions
                            if is_authorization {
                                // Check if this amount element appears after the movement ID in the HTML
                                if let Some(id_pos) = html_to_parse.find(&format!("movement-{}", id)) {
                                    // Find the position of this specific amount element in the current capture
                                    // We need to find where this amount element starts in the original HTML
                                    // Since we're iterating, we can check if the amount appears in the text after the ID
                                    let amount_in_html = html_to_parse.find(&amount_html);
                                    if let Some(amount_elem_start) = amount_in_html {
                                        // Only use this amount if it appears after the movement ID
                                        if amount_elem_start > id_pos {
                                            amount_str = candidate;
                                            break;
                                        }
                                    } else {
                                        // If we can't find the element position, use the first amount found after ID
                                        amount_str = candidate;
                                        break;
                                    }
                                } else {
                                    // If we can't find the ID position, use the first amount found
                                    amount_str = candidate;
                                    break;
                                }
                            } else {
                                amount_str = candidate;
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    
    // If amount not found in specific element, search in the full block text
    // For authorization payments, be more careful: only search after the movement ID
    if amount_str.is_empty() {
        // Extract text from HTML (remove HTML tags)
        let text_pattern = Regex::new(r#"(?s)<[^>]+>"#).ok();
        let mut container_text = html_to_parse.to_string();
        if let Some(pattern) = text_pattern {
            container_text = pattern.replace_all(&container_text, " ").to_string();
        }
        container_text = container_text
            .replace("&nbsp;", " ")
            .replace("&amp;", "&")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("\u{a0}", " ")
            .replace("\n", " ")
            .replace("\r", " ")
            .replace("\t", " ");
        // Normalize multiple spaces
        let space_pattern = Regex::new(r#"\s+"#).ok();
        if let Some(pattern) = space_pattern {
            container_text = pattern.replace_all(&container_text, " ").to_string();
        }
        container_text = container_text.trim().to_string();
        
        // For authorization payments, only search for amount after the movement ID
        // to avoid picking up amounts from previous transactions
        let search_text = if is_authorization {
            if let Some(id_pos) = container_text.find(&format!("movement-{}", id)) {
                // Search only in the text after the movement ID
                &container_text[id_pos..]
            } else {
                &container_text
            }
        } else {
            &container_text
        };
        
        // Look for amount pattern in the text
        // Prioritize formats with comma and 2 decimals: "8,10 €" or "1 200,50 €"
        // Also handle formats without comma: "810 €" or "1 200 €"
        // Support spaces as thousands separator: "1 200 €" or "12 345,67 €"
        let amount_patterns = vec![
            Regex::new(r#"(?i)([−-]\s*(?:\d{1,3}(?:\s+\d{3})*(?:[,\s]\d{2})?|\d+(?:[,\s]\d{2})?)\s*€)"#).ok(), // Negative with optional decimals
            Regex::new(r#"(?i)((?:\d{1,3}(?:\s+\d{3})*(?:[,\s]\d{2})?|\d+(?:[,\s]\d{2})?)\s*€)"#).ok(), // Positive with optional decimals
        ];
        
        for amount_pattern in amount_patterns {
            if let Some(ref pattern) = amount_pattern {
                if let Some(cap) = pattern.captures(search_text) {
                    amount_str = cap.get(1).map(|m| m.as_str().trim().to_string()).unwrap_or_default();
                    if !amount_str.is_empty() {
                        break;
                    }
                }
            }
        }
    }
    
    // 3. Extract date - look for it near the label or in a date element
    let mut date_str = String::new();
    let mut value_date_str: Option<String> = extract_value_date_from_decoded_id(id);
    let mut category_str: Option<String> = None;
    let mut balance_str: Option<String> = None;

    // 3.a) Best-effort decode from the movement ID (base64/base64url JSON)
    if let Some(d) = extract_date_from_decoded_id(id) {
        date_str = d;
    }

    // 3.b) Best-effort: value date / category / balance from the HTML snippet if present
    
    // Extract category - appears in <span class="list-operation-item__category"> within <div class="list-operation-item__label-sub">
    // Structure: <div class="list-operation-item__label-sub"><span class="list-operation-item__category" title="...">...</span></div>
    if category_str.is_none() {
        // First try: extract from title attribute (most reliable)
        if let Ok(re) = Regex::new(r#"(?is)<span[^>]*class="[^"]*list-operation-item__category[^"]*"[^>]*title="([^"]+)""#) {
            if let Some(cap) = re.captures(html_to_parse).and_then(|c| c.get(1)) {
                let cat = cap.as_str()
                    .replace("&nbsp;", " ")
                    .replace("&amp;", "&")
                    .replace("&quot;", "\"")
                    .replace("&#39;", "'")
                    .replace("\u{a0}", " ")
                    .trim()
                    .to_string();
                if !cat.is_empty() && cat.len() < 150 {
                    category_str = Some(cat);
                }
            }
        }
        
        // Second try: extract text content from <span class="list-operation-item__category">
        if category_str.is_none() {
            if let Ok(re) = Regex::new(r#"(?is)<span[^>]*class="[^"]*list-operation-item__category[^"]*"[^>]*>(.*?)</span>"#) {
                if let Some(cap) = re.captures(html_to_parse).and_then(|c| c.get(1)) {
                    let mut cat = cap.as_str().to_string();
                    // Remove nested HTML tags
                    if let Ok(tag_re) = Regex::new(r#"(?s)<[^>]+>"#) {
                        cat = tag_re.replace_all(&cat, " ").to_string();
                    }
                    cat = cat
                        .replace("&nbsp;", " ")
                        .replace("&amp;", "&")
                        .replace("&quot;", "\"")
                        .replace("&#39;", "'")
                        .replace("\u{a0}", " ");
                    let cat = cat.split_whitespace().collect::<Vec<_>>().join(" ").trim().to_string();
                    if !cat.is_empty() && cat.len() < 150 {
                        category_str = Some(cat);
                    }
                }
            }
        }
        
        // Third try: look for category in data attributes
        if category_str.is_none() {
            if let Ok(re) = Regex::new(r#"(?is)data-category\s*=\s*"([^"]+)""#) {
                if let Some(cap) = re.captures(html_to_parse).and_then(|c| c.get(1)) {
                    let cat = cap.as_str().trim().to_string();
                    if !cat.is_empty() && cat.len() < 150 {
                        category_str = Some(cat);
                    }
                }
            }
        }
        
        // Fourth try: extract text content and look for common category patterns after the label
        if category_str.is_none() {
            let text_content = html_to_parse
                .replace("&nbsp;", " ")
                .replace("&amp;", "&")
                .replace("&quot;", "\"")
                .replace("&#39;", "'")
                .replace("\u{a0}", " ");
            
            // Remove HTML tags to get clean text
            let mut clean_text = text_content.clone();
            if let Ok(tag_re) = Regex::new(r#"(?s)<[^>]+>"#) {
                clean_text = tag_re.replace_all(&clean_text, "\n").to_string();
            }
            
            // Common French categories from Boursorama
            let category_keywords = [
                "Virements reçus",
                "Virements émis",
                "Loisirs et sorties",
                "Alimentation",
                "Transport",
                "Santé",
                "Shopping",
                "Services",
                "Factures",
                "Épargne",
                "Revenus",
                "Allocations familiales",
                "Restaurants, bars, discothèques",
                "Transports longue distance",
            ];
            
            // Find category that appears after the label
            if !label_str.is_empty() {
                if let Some(label_pos) = clean_text.find(&label_str) {
                    let after_label = &clean_text[label_pos + label_str.len()..];
                    for keyword in category_keywords.iter() {
                        if after_label.contains(keyword) {
                            // Extract the full category text (might have slight variations)
                            if let Ok(cat_re) = Regex::new(&format!(r#"(?i)\s*({}[^\n€−]*)"#, regex::escape(keyword))) {
                                if let Some(cap) = cat_re.captures(after_label) {
                                    if let Some(cat_match) = cap.get(1) {
                                        let cat = cat_match.as_str().trim();
                                        if !cat.is_empty() && cat.len() < 150 {
                                            category_str = Some(cat.to_string());
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    
    // Extract value date (date de facturation) - for card payments, often appears separately
    if value_date_str.is_none() {
        // Try patterns for "Date de valeur" or "Date de facturation"
        let value_date_patterns = [
            r#"(?is)Date\s+de\s+(?:valeur|facturation)[^0-9]*(\d{2}/\d{2}/\d{4}|\d{4}-\d{2}-\d{2})"#,
            r#"(?is)Facturé\s+le[^0-9]*(\d{2}/\d{2}/\d{4}|\d{4}-\d{2}-\d{2})"#,
            r#"(?is)Facturation[^0-9]*(\d{2}/\d{2}/\d{4}|\d{4}-\d{2}-\d{2})"#,
        ];
        for pat in value_date_patterns.iter() {
            if let Ok(re) = Regex::new(pat) {
                if let Some(cap) = re.captures(html_to_parse).and_then(|c| c.get(1)) {
                    value_date_str = Some(cap.as_str().trim().to_string());
                    break;
                }
            }
        }
        
        // For card transactions, sometimes the date in the label (CARTE DD/MM/YY) is the value date
        // and the section date is the payment date
        // This will be handled later when we compare dates
    }
    
    // Extract balance (solde après opération)
    if balance_str.is_none() {
        let balance_patterns = [
            r#"(?is)Solde[^0-9−-]*([−-]?\s*\d[\d\s]*[,\s]\d{2}\s*€)"#,
            r#"(?is)Solde\s+après[^0-9−-]*([−-]?\s*\d[\d\s]*[,\s]\d{2}\s*€)"#,
            r#"(?is)Solde\s+comptable[^0-9−-]*([−-]?\s*\d[\d\s]*[,\s]\d{2}\s*€)"#,
        ];
        for pat in balance_patterns.iter() {
            if let Ok(re) = Regex::new(pat) {
                if let Some(cap) = re.captures(html_to_parse).and_then(|c| c.get(1)) {
                    balance_str = Some(cap.as_str().trim().to_string());
                    break;
                }
            }
        }
    }
    
    // Extract text from HTML for date search
    let text_pattern = Regex::new(r#"(?s)<[^>]+>"#).ok();
    let mut container_text = html_to_parse.to_string();
    if let Some(pattern) = text_pattern {
        container_text = pattern.replace_all(&container_text, " ").to_string();
    }
    container_text = container_text
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("\u{a0}", " ")
        .replace("\n", " ")
        .replace("\r", " ")
        .replace("\t", " ");
    let space_pattern = Regex::new(r#"\s+"#).ok();
    if let Some(pattern) = space_pattern {
        container_text = pattern.replace_all(&container_text, " ").to_string();
    }
    container_text = container_text.trim().to_string();
    
    // Find date pattern - prefer French dates, then DD/MM/YYYY format
    let date_pattern = Regex::new(r#"(?i)((?:lundi|mardi|mercredi|jeudi|vendredi|samedi|dimanche)\s+\d{1,2}\s+(?:janvier|février|mars|avril|mai|juin|juillet|août|septembre|octobre|novembre|décembre)\s+\d{4}|\d{2}/\d{2}/\d{4}|\d{4}-\d{2}-\d{2})"#).ok();
    
    if date_str.is_empty() {
        if let Some(ref pattern) = date_pattern {
            // Find all dates and pick the one closest to the label or amount
            let mut best_date: Option<(String, usize)> = None;
            let label_pos = if !label_str.is_empty() {
                container_text.find(&label_str).unwrap_or(0)
            } else {
                0
            };
            let amount_pos = if !amount_str.is_empty() {
                container_text.find(&amount_str).unwrap_or(container_text.len())
            } else {
                container_text.len()
            };
            let target_pos = (label_pos + amount_pos) / 2;
            
            for cap in pattern.captures_iter(&container_text) {
                if let Some(date_match) = cap.get(1) {
                    let candidate = date_match.as_str().trim();
                    let candidate_pos = date_match.start();
                    let distance = if candidate_pos > target_pos {
                        candidate_pos - target_pos
                    } else {
                        target_pos - candidate_pos
                    };
                    
                    // Prefer French date format
                    let is_french = candidate.contains("janvier") || candidate.contains("février") || candidate.contains("mars") ||
                                   candidate.contains("avril") || candidate.contains("mai") || candidate.contains("juin") ||
                                   candidate.contains("juillet") || candidate.contains("août") || candidate.contains("septembre") ||
                                   candidate.contains("octobre") || candidate.contains("novembre") || candidate.contains("décembre");
                    
                    match best_date {
                        None => {
                            best_date = Some((candidate.to_string(), distance));
                        }
                        Some((_, best_distance)) => {
                            if is_french || distance < best_distance {
                                best_date = Some((candidate.to_string(), distance));
                            }
                        }
                    }
                }
            }
            
            if let Some((date, _)) = best_date {
                date_str = date;
            }
        }
    }

    // 3.c) Look for nearest group date in the full HTML (section header date)
    let section_date = extract_nearest_group_date_from_html(id, full_html);
    
    // 3.d) Try to parse a short date from label (CARTE dd/mm/yy ...)
    let label_date = extract_date_from_label_short(&label_str);
    let has_label_date = label_date.is_some();
    
    // Logic for card transactions:
    // - Section date (header) = date de débit sur le compte = `date`
    // - Label date (CARTE DD/MM/YY) = date de paiement/facturation = `value_date`
    if label_str.contains("CARTE") {
        // For card transactions:
        // - Use section date as main date (date de débit)
        if date_str.is_empty() {
            if let Some(d) = section_date {
                date_str = d;
            }
        }
        // - Use label date as value_date (date de paiement/facturation)
        if value_date_str.is_none() {
            if let Some(d) = label_date {
                value_date_str = Some(d);
            }
        }
    } else {
        // For other transactions (virements, etc.), use section date if available
        if date_str.is_empty() {
            if let Some(d) = section_date {
                date_str = d;
            } else if let Some(d) = label_date {
                date_str = d;
            }
        }
    }
    
    // If no value_date was found and label doesn't contain a date pattern,
    // set value_date to date (they're the same for non-card transactions)
    if value_date_str.is_none() && !has_label_date {
        if !date_str.is_empty() {
            value_date_str = Some(date_str.clone());
        }
    }
    
    // Clean up label - remove HTML artifacts and unwanted text
    // Remove patterns that look like HTML attributes or JavaScript
    let html_artifact_patterns = vec![
        Regex::new(r#"(?i)^[^a-zA-Z]*[=<>"'].*"#).ok(), // Starts with =, <, >, ", '
        Regex::new(r#"(?i).*<[^>]+>.*"#).ok(), // Contains HTML tags
        Regex::new(r#"(?i).*\(function.*"#).ok(), // Contains JavaScript
        Regex::new(r#"(?i).*console\.log.*"#).ok(), // Contains console.log
        Regex::new(r#"(?i).*Récupération des mouvements.*"#).ok(), // Contains loading text
    ];
    
    let mut label_needs_cleanup = false;
    for pattern in html_artifact_patterns {
        if let Some(ref pat) = pattern {
            if pat.is_match(&label_str) {
                label_needs_cleanup = true;
                break;
            }
        }
    }
    
    if label_str.is_empty() || label_str.len() > 200 || label_needs_cleanup {
        // Try to extract from container_text by removing amount and date
        let mut fallback_label = container_text.clone();
        if !amount_str.is_empty() {
            fallback_label = fallback_label.replace(&amount_str, "");
        }
        if !date_str.is_empty() {
            fallback_label = fallback_label.replace(&date_str, "");
        }
        
        // Remove common suffixes and unwanted patterns
        let cleanup_patterns = vec![
            "Virements reçus",
            "Virements émis",
            "Autorisation paiement en cours",
            "Autorisation de paiement",
            "CB*2351",
            "CB*",
            "Récupération des mouvements",
            "Mouvements précédents",
            "Aucune opération ne correspond",
            "Aucun mouvement à afficher",
        ];
        for pattern in cleanup_patterns {
            fallback_label = fallback_label.replace(pattern, "").trim().to_string();
        }
        
        // For authorization payments, try to extract merchant name before authorization text
        if is_authorization {
            // Look for text before "Autorisation" - that's usually the real merchant name
            if let Some(auth_pos) = fallback_label.find("Autorisation") {
                let before_auth = &fallback_label[..auth_pos].trim();
                if !before_auth.is_empty() && before_auth.len() < 100 {
                    fallback_label = before_auth.to_string();
                }
            }
        }
        
        // Remove JavaScript code blocks
        if let Some(js_start) = fallback_label.find("$(function") {
            fallback_label = fallback_label[..js_start].to_string();
        }
        if let Some(js_start) = fallback_label.find("console.log") {
            fallback_label = fallback_label[..js_start].to_string();
        }
        
        // Remove lines that look like HTML attributes (start with lowercase letter followed by =)
        let lines: Vec<&str> = fallback_label.split_whitespace().collect();
        let mut cleaned_lines = Vec::new();
        for line in lines {
            // Skip lines that look like HTML attributes or JavaScript
            if !line.starts_with(|c: char| c.is_lowercase() && line.contains('=')) &&
               !line.contains("function") &&
               !line.contains("console") &&
               !line.contains("aria-describedby") &&
               !line.contains("data-") &&
               !line.contains("class=") &&
               !line.contains("id=") &&
               line.len() > 2 {
                cleaned_lines.push(line);
            }
        }
        fallback_label = cleaned_lines.join(" ").trim().to_string();
        
        // Take first reasonable portion (up to 100 chars)
        if !fallback_label.is_empty() {
            label_str = fallback_label.chars().take(100).collect::<String>().trim().to_string();
        }
    }
    
    // Final cleanup: remove any remaining unwanted patterns
    let final_cleanup_patterns = vec![
        "Virements reçus",
        "Virements émis",
        "Autorisation paiement en cours",
        "CB*2351",
    ];
    for pattern in final_cleanup_patterns {
        if label_str.ends_with(pattern) {
            label_str = label_str[..label_str.len() - pattern.len()].trim().to_string();
        }
        label_str = label_str.replace(pattern, "").trim().to_string();
    }
    
    info!(
        "Extracted for {}: date='{}', label='{}', amount='{}'",
        id,
        if date_str.is_empty() { "NONE" } else { &date_str },
        preview_chars(&label_str, 80),
        if amount_str.is_empty() { "NONE" } else { &amount_str }
    );
    
    // Parse amount
    let amount = if !amount_str.is_empty() {
        parse_amount_to_euros(&amount_str)?
    } else {
        return Err(anyhow::anyhow!("No amount found"));
    };
    
    // Parse date (convert French date format to YYYY-MM-DD if needed)
    let date = if !date_str.is_empty() {
        normalize_date(&date_str)?
    } else {
        chrono::Utc::now().format("%Y-%m-%d").to_string()
    };

    let value_date = match value_date_str {
        Some(vd) if !vd.trim().is_empty() => Some(normalize_date(&vd)?),
        _ => None,
    };

    let balance = match balance_str {
        Some(b) if !b.trim().is_empty() => Some(parse_amount_to_euros(&b)?),
        _ => None,
    };
    
    if label_str.is_empty() {
        return Err(anyhow::anyhow!("No label found"));
    }
    
    Ok(BankingTransaction {
        date,
        value_date,
        label: label_str,
        amount,
        currency: "EUR".to_string(),
        category: category_str,
        reference: Some(id.to_string()),
        balance,
    })
}

/// Parse a transaction from a list item
fn parse_transaction_from_list_item(item_html: &str) -> Result<BankingTransaction> {
    // Extract text content
    let text_pattern = Regex::new(r#"(?s)<[^>]+>"#).ok();
    let mut text = item_html.to_string();
    if let Some(pattern) = text_pattern {
        text = pattern.replace_all(&text, " ").to_string();
    }
    let text = text.replace("&nbsp;", " ").trim().to_string();
    
    if text.len() < 10 {
        return Err(anyhow::anyhow!("Item text too short"));
    }
    
    // Extract amount
    // Support spaces as thousands separator: "1 200 €" or "12 345,67 €"
    let amount_pattern = Regex::new(r#"(?i)([−-]?\s*(?:\d{1,3}(?:\s+\d{3})*(?:[,\s]\d{2})?|\d+(?:[,\s]\d{2})?)\s*€)"#).ok();
    let amount_str = if let Some(pattern) = amount_pattern {
        pattern.captures(&text)
            .and_then(|cap| cap.get(1))
            .map(|m| m.as_str().to_string())
            .unwrap_or_default()
    } else {
        String::new()
    };
    
    // Extract date
    let date_pattern = Regex::new(r#"(?i)(\d{2}/\d{2}/\d{4}|\d{4}-\d{2}-\d{2})"#).ok();
    let date_str = if let Some(pattern) = date_pattern {
        pattern.captures(&text)
            .and_then(|cap| cap.get(1))
            .map(|m| m.as_str().to_string())
            .unwrap_or_default()
    } else {
        String::new()
    };
    
    // Extract label (remove amount and date)
    let mut label = text.clone();
    if !amount_str.is_empty() {
        label = label.replace(&amount_str, "");
    }
    if !date_str.is_empty() {
        label = label.replace(&date_str, "");
    }
    label = label.trim().to_string();
    
    if label.is_empty() || amount_str.is_empty() {
        return Err(anyhow::anyhow!("Missing essential fields"));
    }
    
    let amount = parse_amount_to_euros(&amount_str)?;
    let date = if !date_str.is_empty() {
        normalize_date(&date_str)?
    } else {
        chrono::Utc::now().format("%Y-%m-%d").to_string()
    };
    
    Ok(BankingTransaction {
        date,
        value_date: None,
        label,
        amount,
        currency: "EUR".to_string(),
        category: None,
        reference: None,
        balance: None,
    })
}

/// Normalize date string to YYYY-MM-DD format
fn normalize_date(date_str: &str) -> Result<String> {
    let date_str = date_str.trim();
    
    // Try DD/MM/YYYY format
    if let Ok(date) = chrono::NaiveDate::parse_from_str(date_str, "%d/%m/%Y") {
        return Ok(date.format("%Y-%m-%d").to_string());
    }
    
    // Try YYYY-MM-DD format
    if let Ok(date) = chrono::NaiveDate::parse_from_str(date_str, "%Y-%m-%d") {
        return Ok(date.format("%Y-%m-%d").to_string());
    }
    
    // Try French date format (e.g., "lundi 26 janvier 2026")
    let french_date_pattern = Regex::new(r#"(?i)(?:lundi|mardi|mercredi|jeudi|vendredi|samedi|dimanche)\s+(\d{1,2})\s+(janvier|février|mars|avril|mai|juin|juillet|août|septembre|octobre|novembre|décembre)\s+(\d{4})"#).ok();
    if let Some(pattern) = french_date_pattern {
        if let Some(cap) = pattern.captures(date_str) {
            if let (Some(day), Some(month_name), Some(year)) = (cap.get(1), cap.get(2), cap.get(3)) {
                let day_num: u32 = day.as_str().parse().map_err(|_| anyhow::anyhow!("Invalid day"))?;
                let year_num: i32 = year.as_str().parse().map_err(|_| anyhow::anyhow!("Invalid year"))?;
                
                let month_num = match month_name.as_str().to_lowercase().as_str() {
                    "janvier" => 1,
                    "février" | "fevrier" => 2,
                    "mars" => 3,
                    "avril" => 4,
                    "mai" => 5,
                    "juin" => 6,
                    "juillet" => 7,
                    "août" | "aout" => 8,
                    "septembre" => 9,
                    "octobre" => 10,
                    "novembre" => 11,
                    "décembre" | "decembre" => 12,
                    _ => return Err(anyhow::anyhow!("Invalid month name")),
                };
                
                if let Some(date) = chrono::NaiveDate::from_ymd_opt(year_num, month_num, day_num) {
                    return Ok(date.format("%Y-%m-%d").to_string());
                }
            }
        }
    }
    
    // If all parsing fails, return as-is (caller will handle it)
    Ok(date_str.to_string())
}

/// Parse a single transaction from an HTML table row
fn parse_transaction_from_table_row(row_html: &str) -> Result<BankingTransaction> {
    // Extract all <td> cells from the row
    let td_pattern = Regex::new(r#"(?s)<td[^>]*>(.*?)</td>"#).ok();
    let mut cells = Vec::new();
    
    if let Some(pattern) = td_pattern {
        for cap in pattern.captures_iter(row_html) {
            if let Some(cell_content) = cap.get(1) {
                // Remove HTML tags and decode entities
                let text = cell_content.as_str()
                    .replace("<br>", " ")
                    .replace("<br/>", " ")
                    .replace("<br />", " ");
                let text = Regex::new(r#"<[^>]+>"#).ok()
                    .map(|re| re.replace_all(&text, "").to_string())
                    .unwrap_or(text);
                let text = text.trim().to_string();
                if !text.is_empty() {
                    cells.push(text);
                }
            }
        }
    }
    
    // Need at least 3 cells (date, label, amount)
    if cells.len() < 3 {
        return Err(anyhow::anyhow!("Not enough cells in table row"));
    }
    
    // Try to identify which cell is which based on patterns
    let mut date = String::new();
    let mut label = String::new();
    let mut amount_str = String::new();
    
    // Date pattern: DD/MM/YYYY or YYYY-MM-DD
    let date_regex = Regex::new(r#"\d{2}[/-]\d{2}[/-]\d{2,4}"#).ok();
    // Amount pattern: contains € or numbers with decimal
    // Support spaces as thousands separator: "1 200 €" or "12 345,67 €"
    let amount_regex = Regex::new(r#"[−-]?\s*(?:\d{1,3}(?:\s+\d{3})*(?:[,\s]\d{2})?|\d+(?:[,\s]\d{2})?)\s*€"#).ok();
    
    for cell in &cells {
        // Check if it's a date
        if date.is_empty() {
            if let Some(re) = &date_regex {
                if re.is_match(cell) {
                    date = cell.clone();
                    continue;
                }
            }
        }
        
        // Check if it's an amount
        if amount_str.is_empty() {
            if let Some(re) = &amount_regex {
                if re.is_match(cell) {
                    amount_str = cell.clone();
                    continue;
                }
            }
        }
        
        // Otherwise, it's probably the label
        if label.is_empty() && !cell.is_empty() {
            label = cell.clone();
        }
    }
    
    // Fallback: assume order is date, label, amount
    if date.is_empty() && !cells.is_empty() {
        date = cells[0].clone();
    }
    if label.is_empty() && cells.len() > 1 {
        label = cells[1].clone();
    }
    if amount_str.is_empty() && cells.len() > 2 {
        amount_str = cells[cells.len() - 1].clone();
    }
    
    // Parse amount (remove currency symbols, spaces, convert to cents)
    let amount = parse_amount_to_euros(&amount_str)?;
    
    // Skip if essential fields are missing
    if date.is_empty() || label.is_empty() {
        return Err(anyhow::anyhow!("Missing essential fields"));
    }
    
    Ok(BankingTransaction {
        date,
        value_date: None,
        label,
        amount,
        currency: "EUR".to_string(),
        category: None,
        reference: None,
        balance: None,
    })
}

fn parse_amount_to_euros(amount_str: &str) -> Result<f64> {
    // Remove currency symbols, spaces, and parse
    // Handle both regular hyphen "-" and minus sign "−" (U+2212)
    let mut cleaned = amount_str
        .replace("€", "")
        .replace("EUR", "")
        .replace(" ", "")
        .replace("\u{a0}", "") // non-breaking space
        .replace("\u{2212}", "-") // minus sign (U+2212) -> regular hyphen
        .trim()
        .to_string();
    
    // Check if the amount has a comma (French decimal separator) or dot
    let has_comma = cleaned.contains(',');
    let has_dot = cleaned.contains('.');
    
    // If no decimal separator, we need to determine if it's already in euros or in centimes
    if !has_comma && !has_dot {
        // Remove the sign temporarily to check the absolute value
        let is_negative = cleaned.starts_with('-');
        let abs_cleaned = if is_negative { &cleaned[1..] } else { &cleaned };
        
        if let Ok(num) = abs_cleaned.parse::<i64>() {
            // If the number has 2-3 digits and is < 1000, it's likely euros with implicit cents
            // Example: "810" should be 8.10 euros, not 810.00 euros
            // More conservative: if 2-3 digits and < 1000, assume it's euros with implicit decimal
            // This handles cases like "810" → 8.10 euros, "23" → 0.23 euros, "456" → 4.56 euros
            let num_digits = abs_cleaned.len();
            if num_digits >= 2 && num_digits <= 3 && num < 1000 {
                // Treat as euros with implicit decimal point before last 2 digits
                // "810" → 8.10 euros
                // "23" → 0.23 euros  
                // "456" → 4.56 euros
                return Ok(if is_negative { -(num as f64 / 100.0) } else { num as f64 / 100.0 });
            }
            // For numbers >= 1000 or single digit, treat as euros (already in euros)
        }
    }
    
    // Replace comma with dot for parsing
    cleaned = cleaned.replace(",", ".");
    
    let amount: f64 = cleaned.parse()
        .map_err(|_| anyhow::anyhow!("Failed to parse amount: {}", amount_str))?;
    
    Ok(amount)
}
