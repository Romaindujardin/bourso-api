use anyhow::{Context, Result};
use bourso_api::{
    account::{Account, AccountKind},
    client::{
        banking::{calculate_transaction_balances, transactions_to_csv},
        trade::{order::OrderSide, tick::QuoteTab, positions_to_csv},
        transfer::TransferProgress,
        BoursoWebClient,
    },
    get_client,
};
use clap::ArgMatches;
use futures_util::{pin_mut, StreamExt};
use tracing::{debug, info, warn};

pub mod qrcode;
pub mod settings;
pub mod validate;

use settings::{get_settings, save_settings, Settings};

#[cfg(not(tarpaulin_include))]
pub async fn parse_matches(matches: ArgMatches) -> Result<()> {
    let settings = match matches.get_one::<String>("credentials") {
        Some(credentials_path) => Settings::load(credentials_path)?,
        None => get_settings()?,
    };

    info!("Welcome to BoursoBank CLI 👋");
    info!(
        "ℹ️ - Version {}. Make sure you're running the latest version: {}",
        env!("CARGO_PKG_VERSION"),
        env!("CARGO_PKG_REPOSITORY")
    );
    println!("");

    match matches.subcommand() {
        // These matches do not require authentication
        Some(("config", config_matches)) => {
            let customer_id = config_matches
                .get_one::<String>("username")
                .map(|s| s.as_str())
                .unwrap();
            save_settings(&Settings {
                customer_id: Some(customer_id.to_string()),
                password: None,
            })?;
            info!("Configuration saved ✅");
            return Ok(());
        }
        Some(("quote", quote_matches)) => {
            info!("Fetching quotes...");

            let symbol = quote_matches
                .get_one::<String>("symbol")
                .map(|s| s.as_str())
                .unwrap();
            let length = quote_matches
                .get_one::<String>("length")
                .map(|s| s.as_str())
                .unwrap();
            let interval = quote_matches
                .get_one::<String>("interval")
                .map(|s| s.as_str())
                .unwrap();
            let web_client: BoursoWebClient = get_client();

            let quotes = web_client
                .get_ticks(symbol, length.parse()?, interval.parse()?)
                .await?;

            match quote_matches.subcommand() {
                Some(("highest", _)) => {
                    let highest_quote = quotes.d.get_highest_value();
                    info!(highest_quote, "Highest quote: {:#?}", highest_quote);
                }
                Some(("lowest", _)) => {
                    let lowest_quote = quotes.d.get_lowest_value();
                    info!(lowest_quote, "Lowest quote: {:#?}", lowest_quote);
                }
                Some(("volume", _)) => {
                    let volume = quotes.d.get_volume();
                    info!(volume, "Volume: {:#?}", volume);
                }
                Some(("average", _)) => {
                    let average_quote = quotes.d.get_average_value();
                    info!(average_quote, "Average quote: {:#?}", average_quote);
                }
                Some(("last", _)) => {
                    let quote: QuoteTab;

                    let last_quote = quotes.d.get_last_quote();
                    if last_quote.is_some() {
                        quote = last_quote.unwrap();
                    } else {
                        quote = quotes.d.quote_tab.last().unwrap().clone();
                    }

                    info!(
                        close = quote.close, open = quote.open, high = quote.high, low = quote.low, volume = quote.volume,
                        "Last quote: current: {:#?}, open: {:#?}, high: {:#?}, low: {:#?}, volume: {:#?}",
                        quote.close, quote.open, quote.high, quote.low, quote.volume
                    );
                }
                _ => {
                    info!("Quotes:");
                    for quote in quotes.d.quote_tab.iter() {
                        info!(
                            date = quote.date, close = quote.close, open = quote.open, high = quote.high, low = quote.low, volume = quote.volume,
                            "Quote day {:#?}: Close: {:#?}, Open: {:#?}, High: {:#?}, Low: {:#?}, Volume: {:#?}",
                            quote.date, quote.close, quote.open, quote.high, quote.low, quote.volume,
                        );
                    }
                }
            }

            return Ok(());
        }
        // These matches require authentication
        Some(("accounts", _))
        | Some(("transactions", _))
        | Some(("positions", _))
        | Some(("summary", _))
        | Some(("balance", _))
        | Some(("trade", _))
        | Some(("transfer", _)) => (),
        _ => unreachable!(),
    }

    if settings.customer_id.is_none() {
        warn!("Please configure your customer id with `bourso config --username <customer_id>`");
        return Ok(());
    }
    let customer_id = settings.customer_id.unwrap();

    info!(
        "We'll try to log you in with your customer id: {}",
        customer_id
    );
    info!("If you want to change it, run `bourso config --username <customer_id>`");
    println!("");
    info!("We'll need your password to log you in. It will not be stored anywhere and will be asked everytime you run a command. The password will be hidden while typing.");

    // Get password from stdin
    let password = match settings.password {
        Some(password) => password,
        None => rpassword::prompt_password("Enter your password: ")
            .context("Failed to read password")?
            .trim()
            .to_string(),
    };

    let mut web_client: BoursoWebClient = get_client();
    web_client.init_session().await?;
    match web_client.login(&customer_id, &password).await {
        Ok(_) => {
            info!("Login successful ✅");
        }
        Err(e) => match e.downcast_ref() {
            Some(bourso_api::client::error::ClientError::MfaRequired) => {
                warn!("An MFA is required.");

                let (otp_id, form_state, token, mfa_type) = match web_client.request_mfa().await {
                    Ok(mfa_info) => mfa_info,
                    Err(e) => {
                        debug!("{:#?}", e);
                        return Err(e);
                    }
                };
                info!("To validate your identity, please open the BoursoBank app and validate the login request.");

                // Loop until MFA is ready, timeout after 5 minutes
                let wait_interval = 8;
                let max_wait_time = 300;

                // Initial grace delay so the user has time to receive the push notification and take their phone
                info!("Attente de la notification sur votre application mobile (première vérification dans {}s)...", wait_interval);
                tokio::time::sleep(std::time::Duration::from_secs(wait_interval)).await;
                let mut wait_time = wait_interval;
                let mut consecutive_errors = 0;

                loop {
                    info!(
                        "Checking MFA status... (waited {}s/{})",
                        wait_time, max_wait_time
                    );
                    match web_client
                        .check_mfa(
                            mfa_type.clone(),
                            otp_id.clone(),
                            form_state.clone(),
                            token.clone(),
                        )
                        .await
                    {
                        Ok(mfa_validated) => {
                            consecutive_errors = 0;
                            if mfa_validated {
                                break;
                            }

                            if wait_time >= max_wait_time {
                                return Err(anyhow::anyhow!(
                                    "MFA validation timed out after {} seconds",
                                    max_wait_time
                                ));
                            }

                            wait_time += wait_interval;
                            tokio::time::sleep(std::time::Duration::from_secs(wait_interval)).await;
                        }
                        Err(e) => match e.downcast_ref() {
                            Some(bourso_api::client::error::ClientError::QRCodeRequired(code)) => {
                                match qrcode::generate_qr_code(code) {
                                    Ok(qr) => {
                                        println!();
                                        println!("{}", qrcode::render_to_terminal(&qr));
                                        println!();
                                    }
                                    Err(e) => {
                                        debug!("{:#?}", e);
                                        return Err(e);
                                    }
                                }
                                info!(
                                    "Please scan the latest QR code in your BoursoBank app to validate the login request."
                                );
                                wait_time += wait_interval;
                                tokio::time::sleep(std::time::Duration::from_secs(wait_interval))
                                    .await;
                            }
                            _ => {
                                consecutive_errors += 1;
                                if consecutive_errors <= 3 && wait_time < max_wait_time {
                                    warn!(
                                        "MFA check en cours, attente de votre validation sur l'application ({}/3)...",
                                        consecutive_errors
                                    );
                                    wait_time += wait_interval;
                                    tokio::time::sleep(std::time::Duration::from_secs(wait_interval)).await;
                                    continue;
                                }
                                debug!("{:#?}", e);
                                return Err(e);
                            }
                        },
                    }
                }

                info!("MFA successful ✅");
            }
            _ => {
                debug!("{:#?}", e);
                return Err(e);
            }
        },
    }

    let accounts: Vec<Account>;

    match matches.subcommand() {
        Some(("accounts", sub_matches)) => {
            if sub_matches.contains_id("bank") {
                accounts = web_client.get_accounts(Some(AccountKind::Banking)).await?;
            } else if sub_matches.contains_id("saving") {
                accounts = web_client.get_accounts(Some(AccountKind::Savings)).await?;
            } else if sub_matches.contains_id("trading") {
                accounts = web_client.get_accounts(Some(AccountKind::Trading)).await?;
            } else if sub_matches.contains_id("loans") {
                accounts = web_client.get_accounts(Some(AccountKind::Loans)).await?;
            } else {
                accounts = web_client.get_accounts(None).await?;
            }

            info!("Found {} accounts", accounts.len());
            println!("{:#?}", accounts);
        }

        Some(("trade", trade_matches)) => {
            accounts = web_client.get_accounts(Some(AccountKind::Trading)).await?;

            match trade_matches.subcommand() {
                Some(("order", order_matches)) => {
                    match order_matches.subcommand() {
                        Some(("new", new_order_matches)) => {
                            let account_id = new_order_matches
                                .get_one::<String>("account")
                                .map(|s| s.as_str())
                                .unwrap();

                            // Get account from previously fetched accounts
                            let account = accounts
                                .iter()
                                .find(|a| a.id == account_id)
                                .context("Account not found. Are you sure you have access to it? Run `bourso accounts` to list your accounts")?;

                            let side = new_order_matches.get_one::<OrderSide>("side").unwrap();
                            let quantity = new_order_matches.get_one::<usize>("quantity").unwrap();
                            let symbol = new_order_matches
                                .get_one::<String>("symbol")
                                .map(|s| s.as_str())
                                .unwrap();

                            let _ = web_client
                                .order(side.to_owned(), account, symbol, quantity.to_owned(), None)
                                .await?;
                        }
                        _ => unreachable!(),
                    }
                }
                _ => unreachable!(),
            }
        }

        Some(("transfer", transfer_matches)) => {
            accounts = web_client.get_accounts(None).await?;

            let from_account_id = transfer_matches
                .get_one::<String>("account")
                .map(|s| s.as_str())
                .unwrap();
            let to_account_id = transfer_matches
                .get_one::<String>("to_account")
                .map(|s| s.as_str())
                .unwrap();
            let amount = transfer_matches
                .get_one::<String>("amount")
                .map(|s| s.parse::<f64>().unwrap())
                .unwrap();
            let reason = transfer_matches
                .get_one::<String>("reason")
                .map(|s| s.as_str());

            // Get from_account from previously fetched accounts
            let from_account = accounts
                .iter()
                .find(|a| a.id == from_account_id)
                .context("From account not found. Are you sure you have access to it? Run `bourso accounts` to list your accounts")?;

            // Get to_account from previously fetched accounts
            let to_account = accounts
                .iter()
                .find(|a| a.id == to_account_id)
                .context("To account not found. Are you sure you have access to it? Run `bourso accounts` to list your accounts")?;

            let stream = web_client.transfer_funds(
                amount,
                from_account.clone(),
                to_account.clone(),
                reason.map(|s| s.to_string()),
            );

            pin_mut!(stream);

            // Track progress and update display
            while let Some(progress_result) = stream.next().await {
                let progress = progress_result?;
                let step = progress.step_number();
                let total = TransferProgress::total_steps();
                let percentage = (step as f32 / total as f32 * 100.0) as u8;

                // Create a simple progress bar
                let bar_length = 30;
                let filled = (bar_length as f32 * step as f32 / total as f32) as usize;
                let bar: String = "█".repeat(filled) + &"░".repeat(bar_length - filled);

                // Use ANSI escape code to clear the line before printing
                // \x1B[2K clears the entire line, \r returns cursor to start
                print!(
                    "\x1B[2K\r[{}] {:3}% - {}/{} - {}",
                    bar,
                    percentage,
                    step,
                    total,
                    progress.description()
                );
                use std::io::Write;
                std::io::stdout().flush().unwrap();
            }
            println!(); // New line after progress is complete

            info!(
                "Transfer of {} from account {} to account {} successful ✅",
                amount, from_account.id, to_account.id
            );
        }

        Some(("transactions", transactions_matches)) => {
            accounts = web_client.get_accounts(None).await?;

            let account_id = transactions_matches
                .get_one::<String>("account")
                .map(|s| s.as_str())
                .unwrap();
            let pages = *transactions_matches.get_one::<usize>("pages").unwrap_or(&1);
            let format = transactions_matches
                .get_one::<String>("format")
                .map(|s| s.as_str())
                .unwrap_or("json");
            let output_file = transactions_matches
                .get_one::<String>("output")
                .map(|s| s.as_str());

            // Get account from previously fetched accounts
            let account = accounts
                .iter()
                .find(|a| a.id == account_id)
                .context("Account not found. Are you sure you have access to it? Run `bourso accounts` to list your accounts")?;

            if account.kind != AccountKind::Banking {
                return Err(anyhow::anyhow!("Account is not a banking account. Use `bourso positions` for trading accounts."));
            }

            let mut transactions = web_client
                .get_banking_transactions_with_pages(account, pages)
                .await?;

            // Calculate balances starting from the account's current balance
            // Convert account.balance (isize) to i64 for consistency
            let initial_balance = account.balance as i64;
            calculate_transaction_balances(&mut transactions, initial_balance);

            info!("Found {} transactions for account {}", transactions.len(), account.name);
            
            match format {
                "csv" => {
                    let csv_content = transactions_to_csv(&transactions);
                    if let Some(output_path) = output_file {
                        use std::fs::File;
                        use std::io::Write;
                        let mut file = File::create(output_path)
                            .context(format!("Failed to create output file: {}", output_path))?;
                        file.write_all(csv_content.as_bytes())
                            .context(format!("Failed to write to output file: {}", output_path))?;
                        info!("CSV exported to: {}", output_path);
                    } else {
                        println!("{}", csv_content);
                    }
                }
                _ => {
                    if let Some(output_path) = output_file {
                        use std::fs::File;
                        use std::io::Write;
                        let json_content = serde_json::to_string_pretty(&transactions)
                            .context("Failed to serialize transactions to JSON")?;
                        let mut file = File::create(output_path)
                            .context(format!("Failed to create output file: {}", output_path))?;
                        file.write_all(json_content.as_bytes())
                            .context(format!("Failed to write to output file: {}", output_path))?;
                        info!("JSON exported to: {}", output_path);
                    } else {
                        println!("{:#?}", transactions);
                    }
                }
            }
        }

        Some(("summary", summary_matches)) => {
            accounts = web_client.get_accounts(None).await?;

            let account_id = summary_matches
                .get_one::<String>("account")
                .map(|s| s.as_str())
                .unwrap();
            let output_file = summary_matches
                .get_one::<String>("output")
                .map(|s| s.as_str());

            let account = accounts
                .iter()
                .find(|a| a.id == account_id)
                .context("Account not found. Are you sure you have access to it? Run `bourso accounts` to list your accounts")?;

            if account.kind != AccountKind::Trading {
                return Err(anyhow::anyhow!("Account is not a trading account. Use `bourso transactions` for banking accounts."));
            }

            let snapshot = web_client.get_trading_snapshot(account).await?;
            let account_summary = snapshot
                .account
                .context("Trading summary has no account section")?;
            let positions = snapshot.positions;
            info!(
                "Trading summary for {}: balance {:.2}, cash {:.2}, {} positions",
                account_summary.name,
                account_summary.balance.value,
                account_summary.cash.value,
                positions.as_ref().map(Vec::len).unwrap_or(0)
            );

            let payload = serde_json::json!({
                "schema": "bourso-sidecar/trading-summary/v1",
                "accountId": account.id,
                "name": account_summary.name,
                "currency": account_summary.currency,
                "balance": account_summary.balance.value,
                "cash": account_summary.cash.value,
                "valuation": account_summary.valuation.value,
                "total": account_summary.total.value,
                "positions": positions,
            });
            let json_content = serde_json::to_string(&payload)
                .context("Failed to serialize trading summary to JSON")?;

            if let Some(output_path) = output_file {
                use std::fs::File;
                use std::io::Write;
                let mut file = File::create(output_path)
                    .context(format!("Failed to create output file: {}", output_path))?;
                file.write_all(json_content.as_bytes())
                    .context(format!("Failed to write to output file: {}", output_path))?;
                info!("JSON exported to: {}", output_path);
            } else {
                println!("{}", json_content);
            }
        }

        Some(("positions", positions_matches)) => {
            accounts = web_client.get_accounts(None).await?;

            let account_id = positions_matches
                .get_one::<String>("account")
                .map(|s| s.as_str())
                .unwrap();
            let format = positions_matches
                .get_one::<String>("format")
                .map(|s| s.as_str())
                .unwrap_or("json");
            let output_file = positions_matches
                .get_one::<String>("output")
                .map(|s| s.as_str());

            // Get account from previously fetched accounts
            let account = accounts
                .iter()
                .find(|a| a.id == account_id)
                .context("Account not found. Are you sure you have access to it? Run `bourso accounts` to list your accounts")?;

            if account.kind != AccountKind::Trading {
                return Err(anyhow::anyhow!("Account is not a trading account. Use `bourso transactions` for banking accounts."));
            }

            let positions = web_client.get_trading_positions(account).await?;

            info!("Found {} positions for account {}", positions.len(), account.name);
            
            match format {
                "csv" => {
                    let csv_content = positions_to_csv(&positions);
                    if let Some(output_path) = output_file {
                        use std::fs::File;
                        use std::io::Write;
                        let mut file = File::create(output_path)
                            .context(format!("Failed to create output file: {}", output_path))?;
                        file.write_all(csv_content.as_bytes())
                            .context(format!("Failed to write to output file: {}", output_path))?;
                        info!("CSV exported to: {}", output_path);
                    } else {
                        println!("{}", csv_content);
                    }
                }
                _ => {
                    if let Some(output_path) = output_file {
                        use std::fs::File;
                        use std::io::Write;
                        let json_content = serde_json::to_string_pretty(&positions)
                            .context("Failed to serialize positions to JSON")?;
                        let mut file = File::create(output_path)
                            .context(format!("Failed to create output file: {}", output_path))?;
                        file.write_all(json_content.as_bytes())
                            .context(format!("Failed to write to output file: {}", output_path))?;
                        info!("JSON exported to: {}", output_path);
                    } else {
                        println!("{:#?}", positions);
                    }
                }
            }
        }

        _ => unreachable!(),
    }

    Ok(())
}
