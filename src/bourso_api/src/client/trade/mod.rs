pub mod error;
pub mod feed;
pub mod order;
pub mod tick;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::account::{Account, AccountKind};

use super::{config::Config, BoursoWebClient};

impl BoursoWebClient {
    pub async fn trade() {}
    pub async fn get_trading_summary(&self, account: Account) -> Result<Vec<TradingSummaryItem>> {
        let url = get_trading_summary_url(&self.config, account)?;
        let response = self.client.get(url).send().await?;

        let status_code = response.status();

        let response = response.text().await?;

        if status_code != 200 {
            return Err(anyhow::anyhow!(
                "Failed to get trading summary response: {}",
                response
            ));
        }

        let summary: Vec<TradingSummaryItem> = serde_json::from_str(&response).context(format!(
            "Failed to parse trading summary response. Response: {}",
            response
        ))?;
        Ok(summary)
    }

    /// Get the positions list for a trading account.
    ///
    /// # Arguments
    ///
    /// * `account` - The trading account to get positions from. Must be a trading account.
    ///
    /// # Returns
    ///
    /// A vector of positions for the given account.
    #[cfg(not(tarpaulin_include))]
    pub async fn get_trading_positions(&self, account: &Account) -> Result<Vec<PositionSummary>> {
        if account.kind != AccountKind::Trading {
            return Err(anyhow::anyhow!("Account is not a trading account"));
        }

        let summary = self.get_trading_summary(account.clone()).await?;

        // Find the positions item in the summary
        for item in summary {
            if item.id == "positions" {
                if let Some(positions) = item.positions {
                    return Ok(positions);
                }
            }
        }

        Ok(Vec::new())
    }
}

fn get_trading_base_url(config: &Config) -> Result<String> {
    if config.user_hash.is_none() {
        return Err(anyhow::anyhow!("User hash is not set"));
    }

    Ok(format!(
        "{}/_user_/_{}_/trading",
        config.api_url,
        config.user_hash.as_ref().unwrap()
    ))
}

fn get_trading_summary_url(config: &Config, account: Account) -> Result<String> {
    if account.kind != AccountKind::Trading {
        return Err(anyhow::anyhow!("Account is not a trading account"));
    }

    Ok(
        format!(
            "{}/accounts/summary/{}?_host=tradingboard.boursobank.com&position=ACCOUNTING&responseFormat=true",
            get_trading_base_url(config)?,
            account.id
        )
    )
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TradingSummaryItem {
    /// Either "account" or "positions"
    pub id: String,
    /// Will be Some if TradingSummaryItem is of id "account"
    pub account: Option<AccountSummary>,
    /// Will be Some if TradingSummaryItem is of id "positions"
    pub positions: Option<Vec<PositionSummary>>,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PositionSummary {
    /// The symbol of the position ie. 1rTCW8
    pub symbol: String,
    /// The name of the position ie. AMUNDI ETF MSCI WORLD UCITS ETF
    pub label: String,
    pub permalink: String,
    pub quantity: SummaryValue,
    pub buying_price: SummaryValue,
    pub amount: SummaryValue,
    pub last: SummaryValue,
    /// Variation ?
    pub var: SummaryValue,
    pub gain_loss: SummaryValue,
    pub gain_loss_percent: SummaryValue,
    /// YYYY-MM-DD
    pub last_movement_date: String,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SummaryValue {
    pub value: f64,
    pub decimals: u64,
    pub currency: Option<String>,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountSummary {
    /// Name of the account
    pub name: String,
    pub currency: String,
    /// eg "TRADING"
    pub type_category: String,
    /// YYYY-MM-DD
    pub activation_date: String,
    pub balance: SummaryValue,
    pub cash: SummaryValue,
    pub valuation: SummaryValue,
    pub total: SummaryValue,
    pub gain_loss: SummaryValue,
    pub gain_loss_percent: SummaryValue,
    pub liquidation_amount: SummaryValue,
    /// Cash deposited
    pub contribution: f64,
}

/// Convert positions to CSV format
pub fn positions_to_csv(positions: &[PositionSummary]) -> String {
    let mut csv = String::new();
    
    // CSV header with all relevant fields
    csv.push_str("symbol,label,quantity,buying_price,amount,last,variation,gain_loss,gain_loss_percent,last_movement_date,currency\n");
    
    // CSV rows
    for pos in positions {
        csv.push_str(&format!(
            "{},{},{:.qd$},{:.bd$},{:.ad$},{:.ld$},{:.vd$},{:.gd$},{:.gpd$}%,{},{}\n",
            pos.symbol,
            escape_csv_field(&pos.label),
            pos.quantity.value,
            pos.buying_price.value,
            pos.amount.value,
            pos.last.value,
            pos.var.value,
            pos.gain_loss.value,
            pos.gain_loss_percent.value,
            pos.last_movement_date,
            pos.amount.currency.as_ref().unwrap_or(&String::from("EUR")),
            qd = pos.quantity.decimals as usize,
            bd = pos.buying_price.decimals as usize,
            ad = pos.amount.decimals as usize,
            ld = pos.last.decimals as usize,
            vd = pos.var.decimals as usize,
            gd = pos.gain_loss.decimals as usize,
            gpd = pos.gain_loss_percent.decimals as usize,
        ));
    }
    
    csv
}

/// Escape CSV field (wrap in quotes if contains comma, quote, or newline)
fn escape_csv_field(field: &str) -> String {
    if field.contains(',') || field.contains('"') || field.contains('\n') {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

