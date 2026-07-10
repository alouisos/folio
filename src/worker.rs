//! Background price-fetching worker.
//!
//! All network I/O happens on a single long-lived thread so the UI never
//! blocks. Two kinds of data are fetched:
//! - **Current prices** — Finnhub `/quote` (stocks, needs key) and CoinGecko
//!   `/coins/markets` (crypto, keyless), refreshed every 60s.
//! - **12-month history** — Yahoo Finance `chart` (stocks) and CoinGecko
//!   `market_chart` (crypto), fetched on add / startup / manual refresh.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;
use std::time::Duration;

use serde::Deserialize;

use crate::model::{AssetClass, PriceState, Quote};

/// A request sent from the UI thread to the worker.
pub enum PriceRequest {
    /// Fetch current quotes for these symbols.
    Fetch { class: AssetClass, symbols: Vec<String> },
    /// Fetch ~12 months of monthly price history for these symbols.
    History { class: AssetClass, symbols: Vec<String> },
    /// Ask the worker to exit (sent on quit).
    Shutdown,
}

/// A current-price result, keyed by class + ticker.
pub struct PriceUpdate {
    pub class: AssetClass,
    pub ticker: String,
    pub state: PriceState,
    pub quote: Option<Quote>,
}

/// Updates flowing from the worker back to the UI.
pub enum WorkerUpdate {
    Price(PriceUpdate),
    History {
        class: AssetClass,
        ticker: String,
        points: Vec<f64>,
    },
}

/// One row of the CoinGecko `/coins/markets` response.
#[derive(Deserialize)]
struct CoinMarket {
    id: String,
    current_price: Option<f64>,
    high_24h: Option<f64>,
    low_24h: Option<f64>,
    price_change_percentage_24h: Option<f64>,
}

/// CoinGecko `/coins/{id}/market_chart` response (`prices` is `[[ts, price], …]`).
#[derive(Deserialize)]
struct MarketChart {
    prices: Vec<Vec<f64>>,
}

/// Yahoo Finance `chart` response (only the close series is needed).
#[derive(Deserialize)]
struct YahooResponse {
    chart: YahooChart,
}
#[derive(Deserialize)]
struct YahooChart {
    result: Option<Vec<YahooResult>>,
}
#[derive(Deserialize)]
struct YahooResult {
    indicators: YahooIndicators,
}
#[derive(Deserialize)]
struct YahooIndicators {
    quote: Vec<YahooQuote>,
}
#[derive(Deserialize)]
struct YahooQuote {
    close: Vec<Option<f64>>,
}

/// Spawn the worker thread and return the channels to talk to it.
pub fn spawn_worker(api_key: Option<String>) -> (Sender<PriceRequest>, Receiver<WorkerUpdate>) {
    let (req_tx, req_rx) = channel::<PriceRequest>();
    let (upd_tx, upd_rx) = channel::<WorkerUpdate>();

    thread::spawn(move || {
        // A browser-like User-Agent keeps Yahoo's chart endpoint happy.
        let agent = ureq::AgentBuilder::new()
            .user_agent(
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
                 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
            )
            .timeout_connect(Duration::from_secs(5))
            .timeout_read(Duration::from_secs(15))
            .build();

        while let Ok(request) = req_rx.recv() {
            let sent_ok = match request {
                PriceRequest::Shutdown => break,
                PriceRequest::Fetch {
                    class: AssetClass::Stock,
                    symbols,
                } => symbols.into_iter().try_for_each(|ticker| {
                    let (state, quote) = fetch_stock(&agent, api_key.as_deref(), &ticker);
                    upd_tx.send(WorkerUpdate::Price(PriceUpdate {
                        class: AssetClass::Stock,
                        ticker,
                        state,
                        quote,
                    }))
                }),
                PriceRequest::Fetch {
                    class: AssetClass::Crypto,
                    symbols,
                } => fetch_crypto_prices(&agent, &symbols)
                    .into_iter()
                    .try_for_each(|(ticker, state, quote)| {
                        upd_tx.send(WorkerUpdate::Price(PriceUpdate {
                            class: AssetClass::Crypto,
                            ticker,
                            state,
                            quote,
                        }))
                    }),
                PriceRequest::History { class, symbols } => {
                    symbols.into_iter().try_for_each(|ticker| {
                        let points = match class {
                            AssetClass::Stock => fetch_stock_history(&agent, &ticker),
                            AssetClass::Crypto => fetch_crypto_history(&agent, &ticker),
                        };
                        match points {
                            Some(points) => upd_tx.send(WorkerUpdate::History { class, ticker, points }),
                            None => Ok(()),
                        }
                    })
                }
            };
            if sent_ok.is_err() {
                break; // UI is gone
            }
        }
    });

    (req_tx, upd_rx)
}

/// Fetch one stock's current quote from Finnhub.
fn fetch_stock(agent: &ureq::Agent, api_key: Option<&str>, ticker: &str) -> (PriceState, Option<Quote>) {
    let Some(key) = api_key else {
        return (PriceState::Error("no API key".to_string()), None);
    };

    let response = agent
        .get("https://finnhub.io/api/v1/quote")
        .query("symbol", ticker)
        .query("token", key)
        .call();

    match response {
        Ok(response) => match response.into_json::<Quote>() {
            Ok(quote) if quote.c == 0.0 => (PriceState::Invalid, None),
            Ok(quote) => (PriceState::Loaded(quote.c), Some(quote)),
            Err(err) => (PriceState::Error(format!("parse: {err}")), None),
        },
        Err(ureq::Error::Status(code, _)) => (PriceState::Error(format!("HTTP {code}")), None),
        Err(err) => (PriceState::Error(format!("net: {err}")), None),
    }
}

/// Fetch all crypto current prices in one batched CoinGecko request.
fn fetch_crypto_prices(
    agent: &ureq::Agent,
    symbols: &[String],
) -> Vec<(String, PriceState, Option<Quote>)> {
    let pairs: Vec<(String, String)> = symbols
        .iter()
        .map(|ticker| (ticker.clone(), coingecko_id(ticker)))
        .collect();
    let ids = pairs.iter().map(|(_, id)| id.as_str()).collect::<Vec<_>>().join(",");

    let response = agent
        .get("https://api.coingecko.com/api/v3/coins/markets")
        .query("vs_currency", "usd")
        .query("ids", &ids)
        .call();

    let markets: Vec<CoinMarket> = match response {
        Ok(response) => match response.into_json::<Vec<CoinMarket>>() {
            Ok(markets) => markets,
            Err(err) => return error_results(&pairs, format!("parse: {err}")),
        },
        Err(ureq::Error::Status(code, _)) => return error_results(&pairs, format!("HTTP {code}")),
        Err(err) => return error_results(&pairs, format!("net: {err}")),
    };

    pairs
        .iter()
        .map(|(ticker, id)| {
            match markets
                .iter()
                .find(|m| &m.id == id)
                .and_then(|m| m.current_price.map(|price| (m, price)))
            {
                Some((market, price)) => (
                    ticker.clone(),
                    PriceState::Loaded(price),
                    Some(Quote {
                        c: price,
                        o: 0.0,
                        h: market.high_24h.unwrap_or(0.0),
                        l: market.low_24h.unwrap_or(0.0),
                        pc: 0.0,
                        dp: market.price_change_percentage_24h.unwrap_or(0.0),
                    }),
                ),
                None => (ticker.clone(), PriceState::Invalid, None),
            }
        })
        .collect()
}

fn error_results(
    pairs: &[(String, String)],
    message: String,
) -> Vec<(String, PriceState, Option<Quote>)> {
    pairs
        .iter()
        .map(|(ticker, _)| (ticker.clone(), PriceState::Error(message.clone()), None))
        .collect()
}

/// Fetch ~12 months of monthly closes for a stock from Yahoo Finance.
fn fetch_stock_history(agent: &ureq::Agent, ticker: &str) -> Option<Vec<f64>> {
    let url = format!("https://query1.finance.yahoo.com/v8/finance/chart/{ticker}");
    let response = agent
        .get(&url)
        .query("range", "1y")
        .query("interval", "1mo")
        .call()
        .ok()?;
    let parsed: YahooResponse = response.into_json().ok()?;
    let result = parsed.chart.result?.into_iter().next()?;
    let quote = result.indicators.quote.into_iter().next()?;
    let closes: Vec<f64> = quote.close.into_iter().flatten().collect();
    (closes.len() >= 2).then(|| to_monthly(&closes))
}

/// Fetch ~12 months of price history for a coin from CoinGecko (downsampled).
fn fetch_crypto_history(agent: &ureq::Agent, ticker: &str) -> Option<Vec<f64>> {
    let id = coingecko_id(ticker);
    let url = format!("https://api.coingecko.com/api/v3/coins/{id}/market_chart");
    let response = agent
        .get(&url)
        .query("vs_currency", "usd")
        .query("days", "365")
        .call()
        .ok()?;
    let chart: MarketChart = response.into_json().ok()?;
    let daily: Vec<f64> = chart.prices.iter().filter_map(|p| p.get(1).copied()).collect();
    (daily.len() >= 2).then(|| to_monthly(&daily))
}

/// Downsample a series to ~13 evenly-spaced points (≈ one per month over a year).
fn to_monthly(values: &[f64]) -> Vec<f64> {
    const TARGET: usize = 13;
    if values.len() <= TARGET {
        return values.to_vec();
    }
    let n = values.len();
    (0..TARGET).map(|i| values[i * (n - 1) / (TARGET - 1)]).collect()
}

/// Map a common ticker to its CoinGecko coin id, falling back to the lowercased
/// input (so users can also type an exact id like `polkadot`).
fn coingecko_id(ticker: &str) -> String {
    let id = match ticker.to_ascii_uppercase().as_str() {
        "BTC" | "XBT" => "bitcoin",
        "ETH" => "ethereum",
        "USDT" => "tether",
        "BNB" => "binancecoin",
        "SOL" => "solana",
        "XRP" => "ripple",
        "USDC" => "usd-coin",
        "ADA" => "cardano",
        "DOGE" => "dogecoin",
        "AVAX" => "avalanche-2",
        "TRX" => "tron",
        "DOT" => "polkadot",
        "MATIC" | "POL" => "matic-network",
        "LTC" => "litecoin",
        "SHIB" => "shiba-inu",
        "LINK" => "chainlink",
        "ATOM" => "cosmos",
        "XLM" => "stellar",
        "BCH" => "bitcoin-cash",
        "NEAR" => "near",
        "APT" => "aptos",
        "ARB" => "arbitrum",
        "OP" => "optimism",
        "UNI" => "uniswap",
        _ => return ticker.to_ascii_lowercase(),
    };
    id.to_string()
}
