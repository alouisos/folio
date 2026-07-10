//! Portfolio Tracker CLI — a terminal UI for tracking stock and crypto holdings.
//!
//! Two tabs: **Stocks** (priced via Finnhub, needs `FINNHUB_API_KEY`) and
//! **Crypto** (priced via CoinGecko, no key required). A combined net-worth bar,
//! per-holding sparklines and day-change, a detail chart (F3), an allocation
//! donut (F4), and a net-worth-over-time chart (F6). Holdings persist to disk.

mod model;
mod worker;

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use color_eyre::Result;
use ratatui::crossterm::event::{self, KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::canvas::{Canvas, Line as CanvasLine};
use ratatui::widgets::{
    Axis, Block, BorderType, Cell, Chart, Clear, Dataset, GraphType, Paragraph, Row, Table,
    TableState,
};
use ratatui::{DefaultTerminal, Frame};

use model::{
    compute_totals, load_holdings, save_holdings, top_by_dollars, top_by_percent, AssetClass,
    Holding, Leader, PriceState, Quote,
};
use worker::{spawn_worker, PriceRequest, PriceUpdate, WorkerUpdate};

const REDRAW_TICK: Duration = Duration::from_millis(100);
const AUTO_REFRESH: Duration = Duration::from_secs(60);
const FLASH: Duration = Duration::from_millis(700);
const STATUS_TTL: Duration = Duration::from_secs(4);
const STOCKS_FILE: &str = "holdings.json";
const CRYPTO_FILE: &str = "crypto.json";

/// Accent color used for borders, the header bar, and the selection highlight.
const ACCENT: Color = Color::Rgb(64, 124, 196);
/// Braille spinner frames for the "live" indicator and loading cells.
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// Block characters used to draw inline price sparklines.
const SPARK_BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
/// Distinct colors cycled through for pie-chart slices.
const SLICE_COLORS: [Color; 8] = [
    Color::Cyan,
    Color::Green,
    Color::Yellow,
    Color::Magenta,
    Color::Blue,
    Color::LightRed,
    Color::LightGreen,
    Color::LightMagenta,
];

fn main() -> Result<()> {
    color_eyre::install()?;
    load_env();

    let api_key = std::env::var("FINNHUB_API_KEY").ok();
    let has_key = api_key.is_some();
    let (req_tx, upd_rx) = spawn_worker(api_key);

    let (stocks, status) = match load_holdings(STOCKS_FILE) {
        Ok(holdings) => (holdings, String::new()),
        Err(err) => (Vec::new(), format!("Could not load stocks: {err}")),
    };
    let crypto = load_holdings(CRYPTO_FILE).unwrap_or_default();

    let app = App::new(stocks, crypto, req_tx, has_key, status);
    ratatui::run(|terminal| app.run(terminal, &upd_rx))
}

/// Load environment variables from a `.env` file so the API key doesn't have to
/// be typed on every launch. A real shell variable always wins; a project-local
/// `.env` takes precedence over one in the config directory.
fn load_env() {
    let _ = dotenvy::dotenv();
    if let Some(dir) = dirs::config_dir() {
        let _ = dotenvy::from_path(dir.join("portfolio-tracker-cli").join(".env"));
    }
}

/// Which input field currently has focus.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Field {
    #[default]
    Ticker,
    Quantity,
    AvgCost,
}

impl Field {
    fn next(self) -> Self {
        match self {
            Self::Ticker => Self::Quantity,
            Self::Quantity => Self::AvgCost,
            Self::AvgCost => Self::Ticker,
        }
    }

    fn prev(self) -> Self {
        match self {
            Self::Ticker => Self::AvgCost,
            Self::Quantity => Self::Ticker,
            Self::AvgCost => Self::Quantity,
        }
    }
}

/// Whether the form is creating a new holding or editing an existing one.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Mode {
    #[default]
    Add,
    Edit(usize),
}

/// A transient highlight applied to a row right after its price changes.
struct Flash {
    at: Instant,
    up: bool,
}

/// Everything tracked for one asset class.
#[derive(Default)]
struct Portfolio {
    holdings: Vec<Holding>,
    history: HashMap<String, Vec<f64>>,
    quotes: HashMap<String, Quote>,
    flash: HashMap<String, Flash>,
    table_state: TableState,
}

impl Portfolio {
    fn new(holdings: Vec<Holding>) -> Self {
        let mut table_state = TableState::default();
        if !holdings.is_empty() {
            table_state.select(Some(0));
        }
        Self {
            holdings,
            table_state,
            ..Default::default()
        }
    }
}

struct App {
    stocks: Portfolio,
    crypto: Portfolio,
    tab: AssetClass,
    ticker: String,
    quantity: String,
    avg_cost: String,
    focus: Field,
    mode: Mode,
    status: String,
    status_at: Instant,
    has_key: bool,
    should_quit: bool,
    show_detail: bool,
    show_alloc: bool,
    started: Instant,
    last_auto: Instant,
    req_tx: Sender<PriceRequest>,
}

impl App {
    fn new(
        stocks: Vec<Holding>,
        crypto: Vec<Holding>,
        req_tx: Sender<PriceRequest>,
        has_key: bool,
        status: String,
    ) -> Self {
        let now = Instant::now();
        Self {
            stocks: Portfolio::new(stocks),
            crypto: Portfolio::new(crypto),
            tab: AssetClass::Stock,
            ticker: String::new(),
            quantity: String::new(),
            avg_cost: String::new(),
            focus: Field::Ticker,
            mode: Mode::Add,
            status,
            status_at: now,
            has_key,
            should_quit: false,
            show_detail: false,
            show_alloc: false,
            started: now,
            last_auto: now,
            req_tx,
        }
    }

    fn current(&self) -> &Portfolio {
        match self.tab {
            AssetClass::Stock => &self.stocks,
            AssetClass::Crypto => &self.crypto,
        }
    }

    const fn file_for(class: AssetClass) -> &'static str {
        match class {
            AssetClass::Stock => STOCKS_FILE,
            AssetClass::Crypto => CRYPTO_FILE,
        }
    }

    fn holdings_of(&self, class: AssetClass) -> &[Holding] {
        match class {
            AssetClass::Stock => &self.stocks.holdings,
            AssetClass::Crypto => &self.crypto.holdings,
        }
    }

    fn set_status(&mut self, message: impl Into<String>) {
        self.status = message.into();
        self.status_at = Instant::now();
    }

    fn run(mut self, terminal: &mut DefaultTerminal, upd_rx: &Receiver<WorkerUpdate>) -> Result<()> {
        self.refresh_all(true);

        while !self.should_quit {
            terminal.draw(|frame| self.render(frame))?;

            while let Ok(update) = upd_rx.try_recv() {
                match update {
                    WorkerUpdate::Price(price) => self.apply_update(price),
                    WorkerUpdate::History { class, ticker, points } => {
                        self.apply_history(class, ticker, points);
                    }
                }
            }

            if self.last_auto.elapsed() >= AUTO_REFRESH {
                self.refresh_all(false);
            }

            if event::poll(REDRAW_TICK)? {
                if let Some(key) = event::read()?.as_key_press_event() {
                    self.handle_key(key);
                }
            }
        }

        let _ = save_holdings(STOCKS_FILE, &self.stocks.holdings);
        let _ = save_holdings(CRYPTO_FILE, &self.crypto.holdings);
        let _ = self.req_tx.send(PriceRequest::Shutdown);
        Ok(())
    }

    fn refresh_all(&mut self, show_loading: bool) {
        self.last_auto = Instant::now();
        self.refresh_class(AssetClass::Stock, show_loading);
        self.refresh_class(AssetClass::Crypto, show_loading);
        // 12-month history is fetched on startup / manual refresh, not on the timer.
        if show_loading {
            self.fetch_histories(AssetClass::Stock);
            self.fetch_histories(AssetClass::Crypto);
        }
    }

    fn fetch_histories(&self, class: AssetClass) {
        let symbols: Vec<String> = self.holdings_of(class).iter().map(|h| h.ticker.clone()).collect();
        if !symbols.is_empty() {
            let _ = self.req_tx.send(PriceRequest::History { class, symbols });
        }
    }

    fn refresh_class(&mut self, class: AssetClass, show_loading: bool) {
        let portfolio = match class {
            AssetClass::Stock => &mut self.stocks,
            AssetClass::Crypto => &mut self.crypto,
        };
        if portfolio.holdings.is_empty() {
            return;
        }
        if show_loading {
            for holding in &mut portfolio.holdings {
                holding.price = PriceState::Loading;
            }
        }
        let symbols = portfolio.holdings.iter().map(|h| h.ticker.clone()).collect();
        let _ = self.req_tx.send(PriceRequest::Fetch { class, symbols });
    }

    fn apply_update(&mut self, update: PriceUpdate) {
        let portfolio = match update.class {
            AssetClass::Stock => &mut self.stocks,
            AssetClass::Crypto => &mut self.crypto,
        };

        // Flash the row when a loaded price actually changes.
        if let PriceState::Loaded(price) = update.state {
            let previous = portfolio
                .holdings
                .iter()
                .find(|h| h.ticker == update.ticker)
                .and_then(Holding::price_value);
            if let Some(previous) = previous {
                if (price - previous).abs() > f64::EPSILON {
                    portfolio.flash.insert(
                        update.ticker.clone(),
                        Flash {
                            at: Instant::now(),
                            up: price > previous,
                        },
                    );
                }
            }
        }

        if let Some(quote) = update.quote {
            portfolio.quotes.insert(update.ticker.clone(), quote);
        }

        for holding in portfolio.holdings.iter_mut().filter(|h| h.ticker == update.ticker) {
            holding.price = update.state.clone();
        }
    }

    /// Store a freshly fetched 12-month price history for a holding.
    fn apply_history(&mut self, class: AssetClass, ticker: String, points: Vec<f64>) {
        let portfolio = match class {
            AssetClass::Stock => &mut self.stocks,
            AssetClass::Crypto => &mut self.crypto,
        };
        portfolio.history.insert(ticker, points);
    }

    fn handle_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                if self.show_alloc || self.show_detail {
                    self.close_popups();
                } else if matches!(self.mode, Mode::Edit(_)) {
                    self.cancel_edit();
                } else {
                    self.should_quit = true;
                }
            }
            KeyCode::Char('c') if ctrl => self.should_quit = true,
            KeyCode::Char('r') if ctrl => self.refresh_all(true),
            KeyCode::Char('e') if ctrl => self.enter_edit(),
            KeyCode::F(1) => self.switch_tab(),
            KeyCode::F(5) => self.refresh_all(true),
            KeyCode::F(4) => self.toggle_popup(Popup::Alloc),
            KeyCode::F(3) => self.toggle_popup(Popup::Detail),
            KeyCode::F(2) => self.enter_edit(),
            KeyCode::Tab => self.focus = self.focus.next(),
            KeyCode::BackTab => self.focus = self.focus.prev(),
            KeyCode::Enter => self.submit(),
            KeyCode::Up => self.select_previous(),
            KeyCode::Down => self.select_next(),
            KeyCode::Delete => self.delete_selected(),
            KeyCode::Backspace => self.backspace(),
            KeyCode::Char(c) => self.input_char(c),
            _ => {}
        }
    }

    fn close_popups(&mut self) {
        self.show_detail = false;
        self.show_alloc = false;
    }

    /// Open the requested popup exclusively, or close it if already open.
    fn toggle_popup(&mut self, which: Popup) {
        let was_open = match which {
            Popup::Detail => self.show_detail,
            Popup::Alloc => self.show_alloc,
        };
        self.close_popups();
        if !was_open {
            match which {
                Popup::Detail => self.show_detail = true,
                Popup::Alloc => self.show_alloc = true,
            }
        }
    }

    fn switch_tab(&mut self) {
        self.tab = match self.tab {
            AssetClass::Stock => AssetClass::Crypto,
            AssetClass::Crypto => AssetClass::Stock,
        };
        self.mode = Mode::Add;
        self.clear_form();
        self.set_status(format!("Viewing {}", self.tab.label()));
    }

    fn input_char(&mut self, c: char) {
        match self.focus {
            Field::Ticker => {
                if c.is_ascii_alphanumeric() || c == '.' {
                    self.ticker.push(c.to_ascii_uppercase());
                }
            }
            Field::Quantity => push_decimal(&mut self.quantity, c),
            Field::AvgCost => push_decimal(&mut self.avg_cost, c),
        }
    }

    fn backspace(&mut self) {
        let field = match self.focus {
            Field::Ticker => &mut self.ticker,
            Field::Quantity => &mut self.quantity,
            Field::AvgCost => &mut self.avg_cost,
        };
        field.pop();
    }

    fn enter_edit(&mut self) {
        let portfolio = self.current();
        let Some(index) = portfolio.table_state.selected() else {
            self.set_status("Select a holding first (↑/↓), then press F2 to edit");
            return;
        };
        let Some(holding) = portfolio.holdings.get(index) else {
            return;
        };
        let ticker = holding.ticker.clone();
        let quantity = holding.quantity;
        let avg_cost = holding.avg_cost;

        self.ticker = ticker.clone();
        self.quantity = format!("{quantity}");
        self.avg_cost = format!("{avg_cost}");
        self.focus = Field::Quantity;
        self.mode = Mode::Edit(index);
        self.set_status(format!("Editing {ticker} — Enter saves, Esc cancels"));
    }

    fn cancel_edit(&mut self) {
        self.mode = Mode::Add;
        self.clear_form();
        self.set_status("Edit cancelled");
    }

    fn clear_form(&mut self) {
        self.ticker.clear();
        self.quantity.clear();
        self.avg_cost.clear();
        self.focus = Field::Ticker;
    }

    fn submit(&mut self) {
        let ticker = self.ticker.trim().to_ascii_uppercase();
        if ticker.is_empty() {
            self.set_status("Ticker is required");
            return;
        }
        let quantity = match self.quantity.trim().parse::<f64>() {
            Ok(q) if q > 0.0 && q.is_finite() => q,
            _ => {
                self.set_status("Quantity must be a positive number");
                return;
            }
        };
        let avg_cost = match self.avg_cost.trim().parse::<f64>() {
            Ok(c) if c >= 0.0 && c.is_finite() => c,
            _ => {
                self.set_status("Average cost must be a number ≥ 0");
                return;
            }
        };

        let class = self.tab;
        let mut fetch = false;
        let mut message = String::new();
        match self.mode {
            Mode::Add => {
                let portfolio = match class {
                    AssetClass::Stock => &mut self.stocks,
                    AssetClass::Crypto => &mut self.crypto,
                };
                portfolio.holdings.push(Holding {
                    ticker: ticker.clone(),
                    quantity,
                    avg_cost,
                    price: PriceState::Loading,
                });
                if portfolio.table_state.selected().is_none() {
                    portfolio.table_state.select(Some(0));
                }
                fetch = true;
                message = format!("Added {ticker}");
            }
            Mode::Edit(index) => {
                let portfolio = match class {
                    AssetClass::Stock => &mut self.stocks,
                    AssetClass::Crypto => &mut self.crypto,
                };
                if index < portfolio.holdings.len() {
                    let changed = portfolio.holdings[index].ticker != ticker;
                    portfolio.holdings[index].ticker = ticker.clone();
                    portfolio.holdings[index].quantity = quantity;
                    portfolio.holdings[index].avg_cost = avg_cost;
                    if changed {
                        portfolio.holdings[index].price = PriceState::Loading;
                        fetch = true;
                    }
                    message = format!("Updated {ticker}");
                }
            }
        }

        if fetch {
            let _ = self.req_tx.send(PriceRequest::History {
                class,
                symbols: vec![ticker.clone()],
            });
            let _ = self.req_tx.send(PriceRequest::Fetch {
                class,
                symbols: vec![ticker],
            });
        }
        self.mode = Mode::Add;
        self.clear_form();
        if !message.is_empty() {
            self.set_status(message);
        }
        let _ = save_holdings(Self::file_for(class), self.holdings_of(class));
    }

    fn delete_selected(&mut self) {
        let class = self.tab;
        let removed_ticker;
        {
            let portfolio = match class {
                AssetClass::Stock => &mut self.stocks,
                AssetClass::Crypto => &mut self.crypto,
            };
            let Some(index) = portfolio.table_state.selected() else {
                return;
            };
            if index >= portfolio.holdings.len() {
                return;
            }
            removed_ticker = portfolio.holdings.remove(index).ticker;
            if portfolio.holdings.is_empty() {
                portfolio.table_state.select(None);
            } else if index >= portfolio.holdings.len() {
                portfolio.table_state.select(Some(portfolio.holdings.len() - 1));
            }
        }
        if matches!(self.mode, Mode::Edit(_)) {
            self.mode = Mode::Add;
            self.clear_form();
        }
        self.set_status(format!("Removed {removed_ticker}"));
        let _ = save_holdings(Self::file_for(class), self.holdings_of(class));
    }

    fn select_next(&mut self) {
        let portfolio = match self.tab {
            AssetClass::Stock => &mut self.stocks,
            AssetClass::Crypto => &mut self.crypto,
        };
        if portfolio.holdings.is_empty() {
            portfolio.table_state.select(None);
            return;
        }
        let last = portfolio.holdings.len() - 1;
        let next = portfolio.table_state.selected().map_or(0, |i| (i + 1).min(last));
        portfolio.table_state.select(Some(next));
    }

    fn select_previous(&mut self) {
        let portfolio = match self.tab {
            AssetClass::Stock => &mut self.stocks,
            AssetClass::Crypto => &mut self.crypto,
        };
        if portfolio.holdings.is_empty() {
            portfolio.table_state.select(None);
            return;
        }
        let prev = portfolio.table_state.selected().map_or(0, |i| i.saturating_sub(1));
        portfolio.table_state.select(Some(prev));
    }

    fn render(&mut self, frame: &mut Frame) {
        let [header_area, networth_area, form_area, table_area, summary_area, status_area, help_area] =
            frame.area().layout(&Layout::vertical([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(5),
                Constraint::Min(3),
                Constraint::Length(6),
                Constraint::Length(1),
                Constraint::Length(2),
            ]));

        self.render_header(frame, header_area);
        self.render_networth(frame, networth_area);
        self.render_form(frame, form_area);
        self.render_table(frame, table_area);
        self.render_summary(frame, summary_area);
        self.render_status(frame, status_area);
        render_help(frame, help_area);

        if self.show_detail || self.show_alloc {
            dim_background(frame);
            let full = frame.area();
            if self.show_detail {
                self.render_detail(frame, full);
            } else {
                self.render_alloc(frame, full);
            }
        }
    }

    fn render_header(&self, frame: &mut Frame, area: Rect) {
        let spinner = spinner_frame(self.started.elapsed());
        let remaining = AUTO_REFRESH.saturating_sub(self.last_auto.elapsed()).as_secs();
        let bar = Style::new().bg(ACCENT).fg(Color::White).bold();

        let left = Line::from(vec![
            Span::from("  📈 Portfolio Tracker   "),
            tab_span("Stocks", self.tab == AssetClass::Stock),
            Span::from(" "),
            tab_span("Crypto", self.tab == AssetClass::Crypto),
        ]);
        let right = if self.has_key || self.tab == AssetClass::Crypto {
            format!("{spinner} live  ⟳ {remaining:>2}s ")
        } else {
            "⚠ no API key ".to_string()
        };

        let [left_area, right_area] =
            area.layout(&Layout::horizontal([Constraint::Min(0), Constraint::Length(24)]));
        frame.render_widget(Paragraph::new(left).style(bar), left_area);
        frame.render_widget(Paragraph::new(right).style(bar).right_aligned(), right_area);
    }

    /// The combined net worth and growth ($ and %) across both stocks and crypto.
    fn render_networth(&self, frame: &mut Frame, area: Rect) {
        let stocks = compute_totals(&self.stocks.holdings);
        let crypto = compute_totals(&self.crypto.holdings);
        let total = stocks.merged(crypto);

        let growth = total.return_dollars;
        let growth_text = match total.return_percent() {
            Some(pct) => format!("{} ({pct:+.2}%)", usd_signed(growth)),
            None => usd_signed(growth),
        };
        let growth_span = if growth >= 0.0 {
            growth_text.green().bold()
        } else {
            growth_text.red().bold()
        };

        let mut spans = vec![
            Span::from("  Net Worth ").bold(),
            Span::styled(usd(total.market_value), Style::new().fg(ACCENT).bold()),
            Span::from("   Growth "),
            growth_span,
            Span::from(format!(
                "   ·  Stocks {}  Crypto {}",
                usd(stocks.market_value),
                usd(crypto.market_value)
            ))
            .dim(),
        ];
        if !total.all_priced {
            spans.push(Span::from("  ·partial").dim());
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn render_form(&self, frame: &mut Frame, area: Rect) {
        let title = match self.mode {
            Mode::Add => {
                let noun = match self.tab {
                    AssetClass::Stock => "stock",
                    AssetClass::Crypto => "crypto",
                };
                format!(" Add {noun} · Tab to switch fields ")
            }
            Mode::Edit(_) => " Edit holding (Enter saves · Esc cancels) ".to_string(),
        };
        let block = themed_block(title);
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let [ticker_area, quantity_area, cost_area] =
            inner.layout(&Layout::vertical(Constraint::from_lengths([1, 1, 1])));

        let ticker_label = match self.tab {
            AssetClass::Stock => "Ticker  ",
            AssetClass::Crypto => "Coin    ",
        };
        let fields: [(Field, &str, &str, Rect); 3] = [
            (Field::Ticker, ticker_label, self.ticker.as_str(), ticker_area),
            (Field::Quantity, "Quantity", self.quantity.as_str(), quantity_area),
            (Field::AvgCost, "Avg Cost", self.avg_cost.as_str(), cost_area),
        ];

        for (field, label, value, rect) in fields {
            let focused = self.focus == field;
            let prefix = format!("{label}: ");
            let label_span: Span = if focused {
                prefix.clone().fg(ACCENT).bold()
            } else {
                Span::from(prefix.clone())
            };
            let line = Line::from(vec![label_span, Span::from(value.to_string())]);
            frame.render_widget(line, rect);

            if focused {
                let cursor_x = rect.x + (prefix.len() + value.chars().count()) as u16;
                let cursor_x = cursor_x.min(rect.right().saturating_sub(1));
                frame.set_cursor_position((cursor_x, rect.y));
            }
        }
    }

    fn render_table(&mut self, frame: &mut Frame, area: Rect) {
        let class = self.tab;
        let rows: Vec<Row> = {
            let portfolio = match class {
                AssetClass::Stock => &self.stocks,
                AssetClass::Crypto => &self.crypto,
            };
            if portfolio.holdings.is_empty() {
                let hint = match class {
                    AssetClass::Stock => "No stocks yet — type a ticker above and press Enter.",
                    AssetClass::Crypto => "No crypto yet — type a coin (e.g. BTC) and press Enter.",
                };
                frame.render_widget(
                    Paragraph::new(hint.dim())
                        .centered()
                        .block(themed_block(format!(" {} ", class.label()))),
                    area,
                );
                return;
            }
            let spinner = spinner_frame(self.started.elapsed());
            portfolio
                .holdings
                .iter()
                .map(|holding| {
                    let history: &[f64] = match portfolio.history.get(&holding.ticker) {
                        Some(samples) => samples,
                        None => &[],
                    };
                    let day = portfolio.quotes.get(&holding.ticker).map(|q| q.dp);
                    let mut row = build_row(holding, day, history, spinner);
                    let flashing = portfolio
                        .flash
                        .get(&holding.ticker)
                        .filter(|f| f.at.elapsed() < FLASH);
                    let bg = match flashing {
                        Some(flash) if flash.up => Some(Color::Rgb(0, 72, 0)),
                        Some(_) => Some(Color::Rgb(90, 0, 0)),
                        None => heat_bg(holding.return_percent()),
                    };
                    if let Some(bg) = bg {
                        row = row.style(Style::new().bg(bg));
                    }
                    row
                })
                .collect()
        };

        let symbol_header = match class {
            AssetClass::Stock => "Ticker",
            AssetClass::Crypto => "Coin",
        };
        let header = Row::new([
            symbol_header,
            "Qty",
            "Price",
            "Day %",
            "Mkt Value",
            "Return $",
            "Return %",
            "Trend",
        ])
        .style(Style::new().fg(ACCENT).bold());

        let widths = [
            Constraint::Length(7),
            Constraint::Length(6),
            Constraint::Length(9),
            Constraint::Length(7),
            Constraint::Length(11),
            Constraint::Length(10),
            Constraint::Length(8),
            Constraint::Min(6),
        ];
        let table = Table::new(rows, widths)
            .header(header)
            .row_highlight_style(Style::new().bg(ACCENT).fg(Color::Black).bold())
            .highlight_symbol("» ")
            .block(themed_block(format!(" {} ", class.label())));

        let portfolio = match class {
            AssetClass::Stock => &mut self.stocks,
            AssetClass::Crypto => &mut self.crypto,
        };
        frame.render_stateful_widget(table, area, &mut portfolio.table_state);
    }

    fn render_summary(&self, frame: &mut Frame, area: Rect) {
        let holdings = &self.current().holdings;
        let totals = compute_totals(holdings);
        let partial = if totals.all_priced { "" } else { "  (partial)" };

        let value_line = Line::from(format!("Total Market Value:  {}{partial}", usd(totals.market_value)));

        let ret = totals.return_dollars;
        let ret_text = match totals.return_percent() {
            Some(pct) => format!("Total Return:        {}  ({pct:+.2}%)", usd_signed(ret)),
            None => format!("Total Return:        {}", usd_signed(ret)),
        };
        let ret_line = if ret >= 0.0 {
            Line::from(ret_text.green().bold())
        } else {
            Line::from(ret_text.red().bold())
        };

        let dollar_line = leader_line("Top $ return:        ", top_by_dollars(holdings), |v| {
            usd_signed(v)
        });
        let percent_line = leader_line("Top % return:        ", top_by_percent(holdings), |v| {
            format!("{v:+.2}%")
        });

        let summary = Paragraph::new(vec![value_line, ret_line, dollar_line, percent_line])
            .block(themed_block(format!(" {} summary ", self.tab.label())));
        frame.render_widget(summary, area);
    }

    fn render_status(&self, frame: &mut Frame, area: Rect) {
        let faded = self.status_at.elapsed() > STATUS_TTL;
        let line = if !self.has_key && self.tab == AssetClass::Stock {
            Line::from("FINNHUB_API_KEY not set — stock prices unavailable.".yellow())
        } else if self.status.is_empty() || faded {
            Line::from("")
        } else {
            Line::from(self.status.clone().yellow())
        };
        frame.render_widget(Paragraph::new(line), area);
    }

    /// F3: the selected holding's stats and its last-12-months price chart.
    fn render_detail(&self, frame: &mut Frame, full: Rect) {
        let area = centered_rect(full, 72, 80);
        frame.render_widget(Clear, area);
        let portfolio = self.current();

        let Some(holding) = portfolio.table_state.selected().and_then(|i| portfolio.holdings.get(i))
        else {
            frame.render_widget(
                Paragraph::new("Select a holding (↑/↓), then press F3.".dim())
                    .centered()
                    .block(themed_block(" Detail ")),
                area,
            );
            return;
        };

        let history: &[f64] = match portfolio.history.get(&holding.ticker) {
            Some(samples) => samples,
            None => &[],
        };
        let growth = year_growth(history);
        let title = match growth {
            Some(g) => format!(" {}  ·  1Y {g:+.1}%  ·  F3/Esc to close ", holding.ticker),
            None => format!(" {}  ·  F3/Esc to close ", holding.ticker),
        };
        let block = themed_block(title);
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let [stats_area, chart_area] =
            inner.layout(&Layout::vertical([Constraint::Length(7), Constraint::Min(2)]));

        let quote = portfolio.quotes.get(&holding.ticker);
        let mut lines: Vec<Line> = Vec::new();
        if let Some(quote) = quote {
            let price = money(quote.c);
            let price = if quote.c >= holding.avg_cost {
                price.green().bold()
            } else {
                price.red().bold()
            };
            let day = format!("{:+.2}%", quote.dp);
            let day = if quote.dp >= 0.0 { day.green() } else { day.red() };
            lines.push(Line::from(vec![Span::from("Price    "), price, Span::from("    "), day]));
        } else {
            lines.push(Line::from("No live quote yet…".dim()));
        }
        if let Some(g) = growth {
            let text = format!("1Y       {g:+.2}%");
            lines.push(if g >= 0.0 {
                Line::from(text.green().bold())
            } else {
                Line::from(text.red().bold())
            });
        }
        lines.push(Line::from(format!("Avg Cost {}", money(holding.avg_cost))));
        if let Some(quote) = quote {
            if quote.o > 0.0 {
                lines.push(Line::from(format!("Open     {}", money(quote.o))));
            }
            if quote.h > 0.0 {
                lines.push(Line::from(format!("High     {}", money(quote.h))));
            }
            if quote.l > 0.0 {
                lines.push(Line::from(format!("Low      {}", money(quote.l))));
            }
            if quote.pc > 0.0 {
                lines.push(Line::from(format!("Prev     {}", money(quote.pc))));
            }
        }
        lines.truncate(7);
        frame.render_widget(Paragraph::new(lines), stats_area);

        render_line_chart(frame, chart_area, history, "Loading 12-month history…");
    }

    /// F4: allocation donut with net worth in the center and a % legend.
    fn render_alloc(&self, frame: &mut Frame, full: Rect) {
        let area = centered_rect(full, 82, 82);
        frame.render_widget(Clear, area);
        let block = themed_block(format!(" {} allocation · F4/Esc to close ", self.tab.label()));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let mut slices: Vec<(String, f64)> = self
            .current()
            .holdings
            .iter()
            .filter_map(|h| h.market_value().map(|v| (h.ticker.clone(), v)))
            .filter(|(_, value)| *value > 0.0)
            .collect();
        slices.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let total: f64 = slices.iter().map(|(_, v)| v).sum();

        if slices.is_empty() || total <= 0.0 {
            frame.render_widget(
                Paragraph::new("No priced holdings to chart yet.".dim()).centered(),
                inner,
            );
            return;
        }

        let [pie_area, legend_area] =
            inner.layout(&Layout::horizontal([Constraint::Percentage(58), Constraint::Percentage(42)]));

        let wedges: Vec<(f64, Color)> = slices
            .iter()
            .enumerate()
            .map(|(i, (_, value))| (*value, SLICE_COLORS[i % SLICE_COLORS.len()]))
            .collect();
        let canvas = Canvas::default()
            .marker(Marker::Braille)
            .x_bounds([-1.8, 1.8])
            .y_bounds([-1.0, 1.0])
            .paint(move |ctx| {
                let inner_r = 0.5;
                let mut start = 0.0_f64;
                for (value, color) in &wedges {
                    let sweep = value / total * std::f64::consts::TAU;
                    let steps = ((sweep * 48.0).ceil() as usize).max(2);
                    for k in 0..=steps {
                        let angle = start + sweep * (k as f64 / steps as f64);
                        ctx.draw(&CanvasLine {
                            x1: inner_r * angle.cos(),
                            y1: inner_r * angle.sin(),
                            x2: angle.cos(),
                            y2: angle.sin(),
                            color: *color,
                        });
                    }
                    start += sweep;
                }
                if wedges.len() > 1 {
                    let mut boundary = 0.0_f64;
                    for (value, _) in &wedges {
                        ctx.draw(&CanvasLine {
                            x1: (inner_r - 0.05) * boundary.cos(),
                            y1: (inner_r - 0.05) * boundary.sin(),
                            x2: 1.05 * boundary.cos(),
                            y2: 1.05 * boundary.sin(),
                            color: Color::Black,
                        });
                        boundary += value / total * std::f64::consts::TAU;
                    }
                }
            });
        frame.render_widget(canvas, pie_area);

        // Net worth in the donut's hollow center.
        let center = centered_rect(pie_area, 42, 28);
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(self.tab.label().dim()).centered(),
                Line::from(usd(total).bold()).centered(),
            ]),
            center,
        );

        let legend: Vec<Line> = slices
            .iter()
            .enumerate()
            .map(|(i, (ticker, value))| {
                let pct = value / total * 100.0;
                let color = SLICE_COLORS[i % SLICE_COLORS.len()];
                Line::from(vec![
                    Span::styled("██ ", Style::new().fg(color)),
                    Span::from(format!("{ticker:<6} {pct:5.1}%  {}", usd(*value))),
                ])
            })
            .collect();
        frame.render_widget(Paragraph::new(legend), legend_area);
    }

}

/// Which popup a key toggles.
enum Popup {
    Detail,
    Alloc,
}

fn tab_span(label: &str, active: bool) -> Span<'static> {
    if active {
        Span::styled(format!(" {label} "), Style::new().bg(Color::White).fg(ACCENT).bold())
    } else {
        Span::styled(format!(" {label} "), Style::new().fg(Color::Gray))
    }
}

fn render_help(frame: &mut Frame, area: Rect) {
    let [top, bottom] = area.layout(&Layout::vertical([Constraint::Length(1), Constraint::Length(1)]));
    frame.render_widget(
        Paragraph::new("F1 tab · Enter add/save · F2 edit · F3 chart · F4 pie".dim()),
        top,
    );
    frame.render_widget(
        Paragraph::new("↑↓ select · Del remove · F5 refresh · Tab field · Esc back/quit".dim()),
        bottom,
    );
}

/// Render a braille line chart of `values` into `area`, or a placeholder when
/// there aren't yet two points to draw.
fn render_line_chart(frame: &mut Frame, area: Rect, values: &[f64], placeholder: &str) {
    if values.len() < 2 {
        frame.render_widget(Paragraph::new(placeholder.dim()).centered(), area);
        return;
    }
    let points: Vec<(f64, f64)> = values.iter().enumerate().map(|(i, &v)| (i as f64, v)).collect();
    let (min, max) = values
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), &v| (lo.min(v), hi.max(v)));
    let pad = ((max - min) * 0.08).max(f64::EPSILON);
    let rising = values.last().copied().unwrap_or(0.0) >= values.first().copied().unwrap_or(0.0);
    let color = if rising { Color::Green } else { Color::Red };

    let dataset = Dataset::default()
        .marker(Marker::Braille)
        .graph_type(GraphType::Line)
        .style(Style::new().fg(color))
        .data(&points);
    let chart = Chart::new(vec![dataset])
        .x_axis(Axis::default().bounds([0.0, (values.len() - 1) as f64]))
        .y_axis(
            Axis::default()
                .bounds([min - pad, max + pad])
                .labels([money(min), money(max)]),
        );
    frame.render_widget(chart, area);
}

/// Percentage change from the first to the last point of a history series.
fn year_growth(history: &[f64]) -> Option<f64> {
    let first = history.first().copied()?;
    let last = history.last().copied()?;
    if first.abs() < f64::EPSILON {
        None
    } else {
        Some((last - first) / first * 100.0)
    }
}

/// Dim every cell currently in the buffer (used behind popups so they pop).
fn dim_background(frame: &mut Frame) {
    for cell in frame.buffer_mut().content.iter_mut() {
        let dimmed = cell.style().add_modifier(Modifier::DIM);
        cell.set_style(dimmed);
    }
}

/// A bordered block in the app's accent theme (rounded corners, bold title).
fn themed_block(title: impl Into<String>) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(title.into().bold())
}

/// A rectangle centered within `area`, sized as a percentage of it.
fn centered_rect(area: Rect, percent_x: u16, percent_y: u16) -> Rect {
    let [_, mid, _] = area.layout(&Layout::vertical([
        Constraint::Percentage((100 - percent_y) / 2),
        Constraint::Percentage(percent_y),
        Constraint::Percentage((100 - percent_y) / 2),
    ]));
    let [_, center, _] = mid.layout(&Layout::horizontal([
        Constraint::Percentage((100 - percent_x) / 2),
        Constraint::Percentage(percent_x),
        Constraint::Percentage((100 - percent_x) / 2),
    ]));
    center
}

/// The current braille spinner frame for the given elapsed time.
fn spinner_frame(elapsed: Duration) -> &'static str {
    let index = (elapsed.as_millis() / 90) as usize % SPINNER.len();
    SPINNER[index]
}

/// Append `c` to `buf` if it keeps the string a valid partial decimal number.
fn push_decimal(buf: &mut String, c: char) {
    if c.is_ascii_digit() {
        buf.push(c);
    } else if c == '.' && !buf.contains('.') {
        buf.push(c);
    }
}

/// Format a number with thousands separators and two decimals: `1234.5` → `1,234.50`.
fn money(value: f64) -> String {
    let s = format!("{:.2}", value.abs());
    let (int, frac) = s.split_once('.').unwrap_or((s.as_str(), "00"));
    let len = int.len();
    let mut grouped = String::new();
    for (i, ch) in int.chars().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    let sign = if value < 0.0 { "-" } else { "" };
    format!("{sign}{grouped}.{frac}")
}

/// A dollar amount: `$1,234.50`.
fn usd(value: f64) -> String {
    format!("${}", money(value.abs()))
}

/// A signed dollar amount: `+$1,234.50` / `-$50.00`.
fn usd_signed(value: f64) -> String {
    let sign = if value < 0.0 { "-" } else { "+" };
    format!("{sign}${}", money(value.abs()))
}

/// Build a table row for one holding: colored price, day change, value, returns,
/// and an inline sparkline. `spinner` animates the loading state.
fn build_row(holding: &Holding, day: Option<f64>, history: &[f64], spinner: &str) -> Row<'static> {
    let price_cell: Cell = match &holding.price {
        PriceState::Loading => format!("{spinner} loading").dim().into(),
        PriceState::Invalid => "invalid".red().into(),
        PriceState::Error(_) => "error".red().into(),
        PriceState::Loaded(price) => {
            let text = money(*price);
            if *price >= holding.avg_cost {
                text.green().into()
            } else {
                text.red().into()
            }
        }
    };
    let day_cell: Cell = match day {
        Some(d) if d >= 0.0 => format!("{d:+.2}%").green().into(),
        Some(d) => format!("{d:+.2}%").red().into(),
        None => "—".dim().into(),
    };
    let value_cell: Cell = match holding.market_value() {
        Some(value) => money(value).into(),
        None => "—".dim().into(),
    };

    Row::new(vec![
        Cell::from(holding.ticker.clone()),
        Cell::from(format!("{}", holding.quantity)),
        price_cell,
        day_cell,
        value_cell,
        signed_cell(holding.return_dollars(), usd_signed),
        signed_cell(holding.return_percent(), |v| format!("{v:+.2}%")),
        trend_cell(history),
    ])
}

/// A sparkline cell colored by overall direction, or a placeholder until there
/// are at least two samples to draw a trend from.
fn trend_cell(history: &[f64]) -> Cell<'static> {
    if history.len() < 2 {
        return "·".dim().into();
    }
    let spark = sparkline(history, 16);
    let rising = history.last().copied().unwrap_or(0.0) >= history.first().copied().unwrap_or(0.0);
    if rising {
        spark.green().into()
    } else {
        spark.red().into()
    }
}

/// Render the most recent `max_points` prices as a block-character sparkline.
fn sparkline(prices: &[f64], max_points: usize) -> String {
    let start = prices.len().saturating_sub(max_points);
    let recent = &prices[start..];
    if recent.is_empty() {
        return String::new();
    }
    let (min, max) = recent
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), &p| {
            (lo.min(p), hi.max(p))
        });
    let range = max - min;
    if range < f64::EPSILON {
        return recent.iter().map(|_| SPARK_BARS[SPARK_BARS.len() / 2]).collect();
    }
    recent
        .iter()
        .map(|&p| {
            let level = ((p - min) / range * (SPARK_BARS.len() - 1) as f64).round() as usize;
            SPARK_BARS[level.min(SPARK_BARS.len() - 1)]
        })
        .collect()
}

/// Format an optional signed value into a cell colored green (≥0) or red (<0),
/// or a dim em dash when the value is unavailable.
fn signed_cell(value: Option<f64>, format: impl Fn(f64) -> String) -> Cell<'static> {
    match value {
        None => "—".dim().into(),
        Some(v) if v >= 0.0 => format(v).green().into(),
        Some(v) => format(v).red().into(),
    }
}

/// Build a summary line naming a leader holding and its (colored) return value,
/// or a dim em dash when there is no priced holding to report.
fn leader_line(label: &str, leader: Option<Leader>, format: impl Fn(f64) -> String) -> Line<'static> {
    match leader {
        None => Line::from(format!("{label}—")),
        Some(leader) => {
            let value = format(leader.value);
            let value_span = if leader.value >= 0.0 {
                value.green().bold()
            } else {
                value.red().bold()
            };
            Line::from(vec![
                Span::from(format!("{label}{}  ", leader.ticker)),
                value_span,
            ])
        }
    }
}

/// Subtle row-background tint scaled by return magnitude (green gain / red loss).
fn heat_bg(return_pct: Option<f64>) -> Option<Color> {
    let pct = return_pct?;
    if pct.abs() < 0.05 {
        return None;
    }
    let intensity = ((pct.abs() / 25.0).clamp(0.0, 1.0) * 55.0) as u8;
    Some(if pct >= 0.0 {
        Color::Rgb(0, intensity, 0)
    } else {
        Color::Rgb(intensity, 0, 0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn priced(ticker: &str, quantity: f64, avg_cost: f64, price: f64) -> Holding {
        Holding {
            ticker: ticker.to_string(),
            quantity,
            avg_cost,
            price: PriceState::Loaded(price),
        }
    }

    fn render_to_string(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect()
    }

    fn app_with(stocks: Vec<Holding>) -> App {
        let (req_tx, _req_rx) = std::sync::mpsc::channel();
        App::new(stocks, Vec::new(), req_tx, true, String::new())
    }

    #[test]
    fn renders_holdings_and_totals() {
        let holdings = vec![
            priced("AAPL", 10.0, 100.0, 110.0),
            Holding {
                ticker: "MSFT".to_string(),
                quantity: 5.0,
                avg_cost: 200.0,
                price: PriceState::Loading,
            },
        ];
        let text = render_to_string(&mut app_with(holdings), 90, 24);
        assert!(text.contains("AAPL"), "table should list the ticker");
        assert!(text.contains("Portfolio Tracker"), "header title");
        assert!(text.contains("Stocks"), "tab label");
        assert!(text.contains("Day %"), "day-change column");
        assert!(text.contains("Total Market Value"), "summary value line");
        assert!(text.contains("Net Worth"), "combined net-worth bar");
    }

    #[test]
    fn renders_empty_state() {
        let text = render_to_string(&mut app_with(Vec::new()), 90, 24);
        assert!(text.contains("No stocks yet"), "empty-state hint");
    }

    #[test]
    fn renders_without_panicking_on_a_tiny_terminal() {
        let _ = render_to_string(&mut app_with(vec![priced("AAPL", 1.0, 1.0, 2.0)]), 16, 6);
    }

    #[test]
    fn entering_edit_mode_prefills_the_form() {
        let mut app = app_with(vec![priced("AAPL", 10.0, 100.0, 110.0)]);
        app.enter_edit();
        assert!(matches!(app.mode, Mode::Edit(0)));
        assert_eq!(app.ticker, "AAPL");
        assert_eq!(app.quantity, "10");
        assert_eq!(app.avg_cost, "100");
        let text = render_to_string(&mut app, 90, 24);
        assert!(text.contains("Edit holding"), "form title should switch to edit mode");
    }

    #[test]
    fn switching_tab_shows_the_crypto_view() {
        let mut app = app_with(Vec::new());
        app.switch_tab();
        assert_eq!(app.tab, AssetClass::Crypto);
        let text = render_to_string(&mut app, 90, 24);
        assert!(text.contains("No crypto yet"), "crypto empty-state hint");
        assert!(text.contains("Coin"), "crypto symbol label");
    }

    #[test]
    fn money_formats_thousands_and_signs() {
        assert_eq!(money(50639.65), "50,639.65");
        assert_eq!(money(1234567.0), "1,234,567.00");
        assert_eq!(money(42.5), "42.50");
        assert_eq!(usd(1823.0), "$1,823.00");
        assert_eq!(usd_signed(-50.0), "-$50.00");
        assert_eq!(usd_signed(323.0), "+$323.00");
    }

    #[test]
    fn sparkline_maps_values_to_bars() {
        let chars: Vec<char> = sparkline(&[1.0, 2.0, 3.0], 16).chars().collect();
        assert_eq!(chars.len(), 3);
        assert_eq!(chars[0], '▁');
        assert_eq!(chars[2], '█');
    }

    #[test]
    fn flat_history_draws_a_midline() {
        let bars = sparkline(&[42.0, 42.0, 42.0], 16);
        assert!(bars.chars().all(|c| c == SPARK_BARS[SPARK_BARS.len() / 2]));
    }

    fn render_grid(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let cols = buffer.area.width as usize;
        let mut out = String::new();
        for (i, cell) in buffer.content().iter().enumerate() {
            if i > 0 && i % cols == 0 {
                out.push('\n');
            }
            out.push_str(cell.symbol());
        }
        out
    }

    #[test]
    #[ignore = "visual preview only"]
    fn preview_main() {
        let (req_tx, _req_rx) = std::sync::mpsc::channel();
        let mut app = App::new(
            vec![priced("AAPL", 10.0, 150.0, 182.30), priced("MSFT", 4.0, 300.0, 430.10)],
            vec![priced("BTC", 0.5, 60000.0, 73944.0), priced("ETH", 5.0, 1800.0, 2024.85)],
            req_tx,
            true,
            String::new(),
        );
        app.stocks.quotes.insert(
            "AAPL".into(),
            Quote { c: 182.30, o: 180.0, h: 184.0, l: 179.0, pc: 181.0, dp: 0.72 },
        );
        app.stocks.quotes.insert(
            "MSFT".into(),
            Quote { c: 430.10, o: 425.0, h: 432.0, l: 424.0, pc: 426.0, dp: 0.96 },
        );
        println!("\n{}", render_grid(&mut app, 96, 22));
    }

    #[test]
    #[ignore = "visual preview only"]
    fn preview_alloc() {
        let mut app = app_with(vec![
            priced("AAPL", 10.0, 150.0, 182.30),
            priced("NVDA", 8.0, 90.0, 138.07),
            priced("TSLA", 6.0, 250.0, 213.65),
            priced("MSFT", 4.0, 300.0, 430.10),
        ]);
        app.show_alloc = true;
        println!("\n{}", render_grid(&mut app, 96, 26));
    }

    #[test]
    #[ignore = "visual preview only"]
    fn preview_detail() {
        let mut app = app_with(vec![priced("AAPL", 10.0, 150.0, 312.06)]);
        app.stocks.history.insert(
            "AAPL".into(),
            vec![
                205.17, 207.57, 232.14, 254.63, 270.37, 278.85, 271.86, 259.48, 264.18, 253.79,
                271.35, 312.51, 312.06,
            ],
        );
        app.stocks.quotes.insert(
            "AAPL".into(),
            Quote { c: 312.06, o: 309.0, h: 315.0, l: 308.0, pc: 312.51, dp: 0.65 },
        );
        app.show_detail = true;
        println!("\n{}", render_grid(&mut app, 80, 22));
    }
}
