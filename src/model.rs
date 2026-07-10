//! Portfolio data model: holdings, price state, derived metrics, and JSON
//! persistence. This module is deliberately free of any terminal or network
//! code so the math and the on-disk format can be unit-tested in isolation.

use std::fs;
use std::path::PathBuf;

use color_eyre::eyre::{eyre, Result};
use serde::{Deserialize, Serialize};

/// The transient price status of a holding. Never persisted — it is rebuilt at
/// runtime from live quotes (see `#[serde(skip)]` on [`Holding::price`]).
#[derive(Debug, Clone, PartialEq, Default)]
pub enum PriceState {
    /// A quote request is in flight and no price has arrived yet.
    #[default]
    Loading,
    /// A valid current price (Finnhub's `c` field).
    Loaded(f64),
    /// Finnhub returned `c == 0`, meaning the symbol is unknown/invalid.
    Invalid,
    /// A network or parse failure; carries a short reason for display.
    Error(String),
}

/// A single Finnhub `/quote` snapshot. Only `c` feeds the portfolio metrics;
/// the other fields power the detail view and seed the trend sparkline.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct Quote {
    /// Current price.
    pub c: f64,
    /// Open price of the day.
    pub o: f64,
    /// High price of the day.
    pub h: f64,
    /// Low price of the day.
    pub l: f64,
    /// Previous close price.
    pub pc: f64,
    /// Percent change on the day.
    pub dp: f64,
}

/// The asset classes the tracker manages, each with its own price source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AssetClass {
    #[default]
    Stock,
    Crypto,
}

impl AssetClass {
    /// Human-readable label for tabs and titles.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stock => "Stocks",
            Self::Crypto => "Crypto",
        }
    }
}

/// A single position in the portfolio.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Holding {
    /// Ticker symbol, stored uppercase (e.g. `"AAPL"`).
    pub ticker: String,
    /// Number of shares held (fractional shares allowed).
    pub quantity: f64,
    /// Average cost paid per share.
    pub avg_cost: f64,
    /// Live price state — skipped during (de)serialization, so only
    /// `ticker`/`quantity`/`avg_cost` are persisted and `price` defaults to
    /// [`PriceState::Loading`] on load.
    #[serde(skip, default)]
    pub price: PriceState,
}

impl Holding {
    /// Total amount originally paid for this position.
    pub fn cost_basis(&self) -> f64 {
        self.quantity * self.avg_cost
    }

    /// The current price, if a valid quote has been loaded.
    pub fn price_value(&self) -> Option<f64> {
        match self.price {
            PriceState::Loaded(price) => Some(price),
            _ => None,
        }
    }

    /// Current market value of the position (`None` until priced).
    pub fn market_value(&self) -> Option<f64> {
        self.price_value().map(|price| self.quantity * price)
    }

    /// Unrealized gain/loss in dollars (`None` until priced).
    pub fn return_dollars(&self) -> Option<f64> {
        self.price_value()
            .map(|price| self.quantity * (price - self.avg_cost))
    }

    /// Unrealized gain/loss as a percentage of cost basis. `None` until priced
    /// or when the cost basis is zero (avoids divide-by-zero).
    pub fn return_percent(&self) -> Option<f64> {
        let basis = self.cost_basis();
        if basis.abs() < f64::EPSILON {
            return None;
        }
        self.return_dollars().map(|ret| ret / basis * 100.0)
    }
}

/// Aggregate figures across the whole portfolio. Sums cover only holdings that
/// currently have a loaded price, so partial data still yields a meaningful
/// partial total; `all_priced` reports whether anything was left out.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Totals {
    pub market_value: f64,
    pub cost_basis: f64,
    pub return_dollars: f64,
    pub all_priced: bool,
}

impl Totals {
    /// Total return as a percentage of the (priced) cost basis. `None` when the
    /// cost basis is zero.
    pub fn return_percent(&self) -> Option<f64> {
        if self.cost_basis.abs() < f64::EPSILON {
            None
        } else {
            Some(self.return_dollars / self.cost_basis * 100.0)
        }
    }

    /// Merge two sets of totals (e.g. stocks + crypto into a net-worth total).
    pub fn merged(self, other: Self) -> Self {
        Self {
            market_value: self.market_value + other.market_value,
            cost_basis: self.cost_basis + other.cost_basis,
            return_dollars: self.return_dollars + other.return_dollars,
            all_priced: self.all_priced && other.all_priced,
        }
    }
}

/// Compute portfolio totals over the priced holdings.
pub fn compute_totals(holdings: &[Holding]) -> Totals {
    let mut totals = Totals {
        all_priced: true,
        ..Default::default()
    };
    for holding in holdings {
        match holding.market_value() {
            Some(market_value) => {
                totals.market_value += market_value;
                totals.cost_basis += holding.cost_basis();
                totals.return_dollars += market_value - holding.cost_basis();
            }
            None => totals.all_priced = false,
        }
    }
    totals
}

/// The best-performing holding by a particular return measure.
#[derive(Debug, Clone, PartialEq)]
pub struct Leader {
    pub ticker: String,
    pub value: f64,
}

/// The priced holding with the largest dollar return, or `None` if none are priced.
pub fn top_by_dollars(holdings: &[Holding]) -> Option<Leader> {
    leader(holdings, Holding::return_dollars)
}

/// The priced holding with the largest percentage return, or `None` if none qualify.
pub fn top_by_percent(holdings: &[Holding]) -> Option<Leader> {
    leader(holdings, Holding::return_percent)
}

/// Pick the holding that maximizes `measure`, considering only those for which
/// `measure` returns a value (i.e. priced holdings with a defined return).
fn leader(holdings: &[Holding], measure: impl Fn(&Holding) -> Option<f64>) -> Option<Leader> {
    holdings
        .iter()
        .filter_map(|holding| {
            measure(holding).map(|value| Leader {
                ticker: holding.ticker.clone(),
                value,
            })
        })
        .max_by(|a, b| a.value.partial_cmp(&b.value).unwrap_or(std::cmp::Ordering::Equal))
}

/// Path to a persisted holdings file under `<config_dir>/portfolio-tracker-cli/`.
pub fn data_path(file: &str) -> Result<PathBuf> {
    let dir = dirs::config_dir().ok_or_else(|| eyre!("could not determine the config directory"))?;
    Ok(dir.join("portfolio-tracker-cli").join(file))
}

/// Load saved holdings from `file`. A missing file is treated as an empty
/// portfolio (first run); a malformed file surfaces as an error.
pub fn load_holdings(file: &str) -> Result<Vec<Holding>> {
    let path = data_path(file)?;
    if !path.exists() {
        return Ok(Vec::new());
    }
    let data = fs::read_to_string(&path)?;
    let holdings = serde_json::from_str(&data)?;
    Ok(holdings)
}

/// Persist holdings to `file` as pretty JSON, creating the directory if needed.
pub fn save_holdings(file: &str, holdings: &[Holding]) -> Result<()> {
    let path = data_path(file)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let data = serde_json::to_string_pretty(holdings)?;
    fs::write(&path, data)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn holding(ticker: &str, quantity: f64, avg_cost: f64, price: PriceState) -> Holding {
        Holding {
            ticker: ticker.to_string(),
            quantity,
            avg_cost,
            price,
        }
    }

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn metrics_for_a_priced_holding() {
        let h = holding("AAPL", 10.0, 150.0, PriceState::Loaded(165.0));
        assert!(approx(h.cost_basis(), 1500.0));
        assert!(approx(h.market_value().unwrap(), 1650.0));
        assert!(approx(h.return_dollars().unwrap(), 150.0));
        assert!(approx(h.return_percent().unwrap(), 10.0));
    }

    #[test]
    fn metrics_are_none_until_priced() {
        let h = holding("AAPL", 10.0, 150.0, PriceState::Loading);
        assert_eq!(h.market_value(), None);
        assert_eq!(h.return_dollars(), None);
        assert_eq!(h.return_percent(), None);
    }

    #[test]
    fn zero_cost_basis_guards_percent() {
        let h = holding("FREE", 10.0, 0.0, PriceState::Loaded(5.0));
        assert_eq!(h.return_percent(), None);
        assert!(approx(h.return_dollars().unwrap(), 50.0));
    }

    #[test]
    fn totals_sum_only_priced_holdings() {
        let holdings = vec![
            holding("AAPL", 10.0, 100.0, PriceState::Loaded(110.0)),
            holding("MSFT", 5.0, 200.0, PriceState::Loading),
        ];
        let totals = compute_totals(&holdings);
        assert!(!totals.all_priced);
        assert!(approx(totals.market_value, 1100.0));
        assert!(approx(totals.cost_basis, 1000.0));
        assert!(approx(totals.return_dollars, 100.0));
        assert!(approx(totals.return_percent().unwrap(), 10.0));
    }

    #[test]
    fn totals_merge_across_classes() {
        let stocks = vec![holding("AAPL", 10.0, 100.0, PriceState::Loaded(110.0))]; // mv 1100, ret 100
        let crypto = vec![holding("BTC", 0.5, 100.0, PriceState::Loaded(120.0))]; //   mv 60,   ret 10
        let total = compute_totals(&stocks).merged(compute_totals(&crypto));
        assert!(approx(total.market_value, 1160.0));
        assert!(approx(total.cost_basis, 1050.0));
        assert!(approx(total.return_dollars, 110.0));
        assert!(approx(total.return_percent().unwrap(), 110.0 / 1050.0 * 100.0));
        assert!(total.all_priced);
    }

    #[test]
    fn leaders_pick_top_dollar_and_percent_gainers() {
        let holdings = vec![
            holding("AAPL", 10.0, 100.0, PriceState::Loaded(110.0)), // +$100, +10%
            holding("NVDA", 1.0, 100.0, PriceState::Loaded(150.0)),  // +$50,  +50%
            holding("CASH", 5.0, 200.0, PriceState::Loading),        // unpriced
        ];
        let dollars = top_by_dollars(&holdings).unwrap();
        assert_eq!(dollars.ticker, "AAPL");
        assert!(approx(dollars.value, 100.0));

        let percent = top_by_percent(&holdings).unwrap();
        assert_eq!(percent.ticker, "NVDA");
        assert!(approx(percent.value, 50.0));
    }

    #[test]
    fn leaders_are_none_without_priced_holdings() {
        let holdings = vec![holding("AAPL", 1.0, 1.0, PriceState::Loading)];
        assert_eq!(top_by_dollars(&holdings), None);
        assert_eq!(top_by_percent(&holdings), None);
    }

    #[test]
    fn json_roundtrip_skips_live_price() {
        let holdings = vec![holding("AAPL", 10.0, 150.0, PriceState::Loaded(165.0))];
        let serialized = serde_json::to_string(&holdings).unwrap();
        // The live price must not be persisted.
        assert!(!serialized.contains("price"));
        assert!(!serialized.contains("165"));

        let restored: Vec<Holding> = serde_json::from_str(&serialized).unwrap();
        assert_eq!(restored[0].ticker, "AAPL");
        assert!(approx(restored[0].quantity, 10.0));
        assert!(approx(restored[0].avg_cost, 150.0));
        assert_eq!(restored[0].price, PriceState::Loading);
    }
}
