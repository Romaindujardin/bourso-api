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

    /// Get the account totals and the positions of a trading account in one call.
    ///
    /// The totals include the real cash balance reported by Bourso, which cannot
    /// be derived reliably from the account balance and the positions alone.
    #[cfg(not(tarpaulin_include))]
    pub async fn get_trading_snapshot(
        &self,
        account: &Account,
    ) -> Result<TradingAccountSnapshot> {
        if account.kind != AccountKind::Trading {
            return Err(anyhow::anyhow!("Account is not a trading account"));
        }

        let summary = self.get_trading_summary(account.clone()).await?;
        Ok(TradingAccountSnapshot::from_summary(summary))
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
        Ok(self
            .get_trading_snapshot(account)
            .await?
            .positions
            .unwrap_or_default())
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

/// Totals and positions of a trading account, as returned by Bourso.
#[derive(Debug, Clone)]
pub struct TradingAccountSnapshot {
    /// `None` when Bourso did not return the account section.
    pub account: Option<AccountSummary>,
    /// `None` when Bourso did not return the positions section. An empty
    /// vector means that the account really has no position.
    pub positions: Option<Vec<PositionSummary>>,
}

impl TradingAccountSnapshot {
    /// Build a snapshot from the items returned by the trading summary endpoint.
    pub fn from_summary(summary: Vec<TradingSummaryItem>) -> Self {
        let mut account = None;
        let mut positions = None;

        for item in summary {
            let TradingSummaryItem {
                id,
                account: item_account,
                positions: item_positions,
            } = item;
            match id.as_str() {
                "account" => account = item_account,
                "positions" => positions = item_positions,
                _ => {}
            }
        }

        Self { account, positions }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn amount(value: f64, decimals: u64) -> SummaryValue {
        SummaryValue {
            value,
            decimals,
            currency: Some("EUR".to_string()),
        }
    }

    fn account_summary() -> AccountSummary {
        AccountSummary {
            name: "PEA".to_string(),
            currency: "EUR".to_string(),
            type_category: "TRADING".to_string(),
            activation_date: "2020-01-01".to_string(),
            balance: amount(15420.75, 2),
            cash: amount(120.75, 2),
            valuation: amount(15300.0, 2),
            total: amount(15420.75, 2),
            gain_loss: amount(0.0, 2),
            gain_loss_percent: amount(0.0, 2),
            liquidation_amount: amount(15420.75, 2),
            contribution: 10000.0,
        }
    }

    #[test]
    fn from_summary_extracts_cash_and_positions() {
        let summary = vec![
            TradingSummaryItem {
                id: "account".to_string(),
                account: Some(account_summary()),
                positions: None,
            },
            TradingSummaryItem {
                id: "positions".to_string(),
                account: None,
                positions: Some(vec![PositionSummary {
                    symbol: "1rTCW8".to_string(),
                    label: "AMUNDI ETF".to_string(),
                    permalink: String::new(),
                    quantity: amount(30.0, 0),
                    buying_price: amount(400.0, 2),
                    amount: amount(15300.0, 2),
                    last: amount(510.0, 2),
                    var: amount(0.0, 2),
                    gain_loss: amount(3300.0, 2),
                    gain_loss_percent: amount(27.5, 2),
                    last_movement_date: "2026-01-01".to_string(),
                }]),
            },
        ];

        let snapshot = TradingAccountSnapshot::from_summary(summary);
        let account = snapshot.account.unwrap();
        assert_eq!(account.cash.value, 120.75);
        assert_eq!(account.balance.value, 15420.75);
        assert_eq!(snapshot.positions.unwrap().len(), 1);
    }

    #[test]
    fn from_summary_marks_missing_positions_as_unknown() {
        let snapshot = TradingAccountSnapshot::from_summary(vec![TradingSummaryItem {
            id: "account".to_string(),
            account: Some(account_summary()),
            positions: None,
        }]);

        assert!(snapshot.account.is_some());
        assert!(snapshot.positions.is_none());
    }

    #[test]
    fn from_summary_keeps_an_explicit_empty_positions_section() {
        let snapshot = TradingAccountSnapshot::from_summary(vec![
            TradingSummaryItem {
                id: "account".to_string(),
                account: Some(account_summary()),
                positions: None,
            },
            TradingSummaryItem {
                id: "positions".to_string(),
                account: None,
                positions: Some(vec![]),
            },
        ]);

        assert_eq!(snapshot.positions, Some(vec![]));
    }

    #[test]
    fn from_summary_marks_missing_account_as_unknown() {
        let snapshot = TradingAccountSnapshot::from_summary(vec![]);
        assert!(snapshot.account.is_none());
        assert!(snapshot.positions.is_none());
    }

    #[test]
    fn position_summary_serializes_camel_case_fields() {
        let position = PositionSummary {
            symbol: "1rTCW8".to_string(),
            label: "AMUNDI ETF".to_string(),
            permalink: String::new(),
            quantity: amount(30.0, 0),
            buying_price: amount(400.0, 2),
            amount: amount(15300.0, 2),
            last: amount(510.0, 2),
            var: amount(0.0, 2),
            gain_loss: amount(3300.0, 2),
            gain_loss_percent: amount(27.5, 2),
            last_movement_date: "2026-01-01".to_string(),
        };

        let json = serde_json::to_value(position).unwrap();
        assert!(json.get("buyingPrice").is_some());
        assert!(json.get("buying_price").is_none());
        assert_eq!(json["quantity"]["value"], 30.0);
    }
}

