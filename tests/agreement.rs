//! Stahl and `portfolio_rs` on the same portfolio: the same totals, allocation and gains.
//!
//! The expected figures are worked out by hand from the quotes and purchases below, so the two
//! can't agree on a wrong one. Where they mean to differ, a test says how and why.

use std::{env, fs, path::Path, process, sync::Once};

use chrono::{Days, Local};
use portfolio_rs::{AppConfig, FixtureProvider, services::quotes::AnyProvider, state::AppState};
use rune::Runtime;
use stahl::{
    app,
    backend::{Backend, History, Period},
    facts::{self, Value},
    outlook, rebalance,
    rebalance::Class,
    scenario::{self, Shock},
    state::{Page, State},
    view,
};
use tempfile::TempDir;
use tokio::runtime::Runtime as Tokio;

/// Dollars at 1.25 to the euro, pounds at 0.80, a share quoted in pence, a fund valued by hand,
/// and an overdrawn account beside a savings account.
const POSITIONS: &str = r#"[
  {"Id": "pos_us", "Name": "US Share", "AssetClass": "Stocks", "Ticker": "USS", "Amount": 10.0,
   "Purchases": [{"Date": "2024-02-29", "Quantity": 10.0, "Price": 80.0}]},
  {"Id": "pos_uk", "Name": "UK Share", "AssetClass": "Stocks", "Ticker": "UKS.L", "Amount": 100.0,
   "Purchases": [{"Date": "2024-12-31", "Quantity": 100.0, "Price": 160.0}]},
  {"Id": "pos_bond", "Name": "Bond", "AssetClass": "Bonds", "Ticker": "BND", "Amount": 5.0,
   "Purchases": [{"Date": "2025-01-01", "Quantity": 5.0, "Price": 100.0}]},
  {"Id": "pos_house", "Name": "House Fund", "AssetClass": "Real Estate", "Amount": 300.0},
  {"Id": "pos_cash", "Name": "Savings", "AssetClass": "Cash", "Amount": 1000.0},
  {"Id": "pos_debt", "Name": "Current Account", "AssetClass": "Cash", "Amount": -200.0}
]"#;

const QUOTES: &str = r#"{
  "latest": {
    "USS": {"price": 100.0, "currency": "USD"},
    "UKS.L": {"price": 200.0, "currency": "GBp"},
    "BND": {"price": 90.0, "currency": "EUR"},
    "EURUSD=X": {"price": 1.25, "currency": "USD"},
    "EURGBP=X": {"price": 0.8, "currency": "GBP"}
  },
  "previous_close": {"USS": 110.0, "UKS.L": 190.0, "BND": 90.0}
}"#;

/// Every class the portfolio holds.
const EVERY_CLASS: &[(&str, f64)] = &[
    ("Stocks", 50.0),
    ("Bonds", 20.0),
    ("Real Estate", 10.0),
    ("Cash", 20.0),
];

// Worked out by hand, in euros:
// - US Share: 10 × $100 = $1,000 = 800. Paid $800 = 640. Yesterday $1,100 = 880.
// - UK Share: 100 × 200p = £200 = 250. Paid £160 = 200. Yesterday £190 = 237.50.
// - Bond: 5 × 90 = 450. Paid 500. Yesterday 450.
// - House Fund 300, and cash 1,000 - 200 = 800.
const TOTAL: f64 = 2_600.0;
const CLASSES: [(&str, f64); 4] = [
    ("Stocks", 1_050.0),
    ("Cash", 800.0),
    ("Bonds", 450.0),
    ("Real Estate", 300.0),
];
const PAID: f64 = 640.0 + 200.0 + 500.0;
const GAIN: f64 = 160.0 + 50.0 - 50.0;
const TODAY: f64 = -80.0 + 12.5;

struct App {
    rt: Runtime<State>,
    backend: Backend,
    tokio: Tokio,
    _dir: TempDir,
}

fn seed(dir: &Path, targets: &[(&str, f64)]) {
    fs::create_dir_all(dir.join("portfolio")).unwrap();
    fs::write(dir.join("positions.json"), POSITIONS).unwrap();
    let mut policy = r#"version = "1.0"
name = "Agreed"
base_currency = "EUR"
time_horizon_years = 10
risk_profile = "moderate"

[constraints]
"#
    .to_string();
    for (class, target) in targets {
        policy.push_str(&format!(
            "\n[[allocations]]\nasset_class = \"{class}\"\ntarget_percent = {target:.1}\n"
        ));
    }
    fs::write(dir.join("portfolio/policy.toml"), policy).unwrap();
}

/// Parts of `portfolio_rs` find their own quotes and history by the environment. They must never
/// reach the network or the real history.
fn sandboxed() {
    static ONCE: Once = Once::new();
    // SAFETY: before any test here reads the environment.
    ONCE.call_once(|| unsafe {
        env::set_var("PORTFOLIO_RS_QUOTES", "offline");
        env::remove_var("PORTFOLIO_RS_DATA_DIR");
        let data = env::temp_dir().join(format!("stahl-agreement-{}", process::id()));
        env::set_var("XDG_DATA_HOME", data);
    });
}

/// The app on this portfolio, and a second handle to the backend it asks. The history goes in the
/// workspace, which is in a directory of the test's own.
fn open(quotes: &str, targets: &[(&str, f64)]) -> App {
    sandboxed();
    let tokio = Tokio::new().unwrap();
    let dir = TempDir::new().unwrap();
    let workspace = dir.path().join("workspace");
    seed(&workspace, targets);
    let mut config = AppConfig::default();
    config.set_workspace(workspace.to_string_lossy().into_owned());
    let backend = Backend::new(
        AppState::with_quotes(
            "EUR".to_string(),
            AnyProvider::Fixture(Box::new(FixtureProvider::from_json(quotes).unwrap())),
        ),
        config,
        Some(dir.path().join("config.yml")),
        tokio.handle().clone(),
    );
    let mut rt = app::headless(backend.clone(), None, (1320.0, 860.0));
    rt.state.settle();
    rt.update(|state, _| state.navigate(Page::Rebalance));
    rt.state.settle();
    App {
        rt,
        backend,
        tokio,
        _dir: dir,
    }
}

#[track_caller]
fn close(left: f64, right: f64) {
    assert!((left - right).abs() < 1e-6, "{left} != {right}");
}

fn quoted(table: &facts::Table, id: &str) -> f64 {
    match table.get(id).unwrap_or_else(|| panic!("no {id}")).value {
        Value::Money(value)
        | Value::SignedMoney(value)
        | Value::Percent(value)
        | Value::SignedPercent(value)
        | Value::Points(value) => value,
        ref other => panic!("{id} is {other:?}"),
    }
}

/// The classes as Stahl plans with them, from what the library says each holds.
fn classes(state: &State, targets: &[(&str, f64)]) -> Vec<Class> {
    state
        .allocation
        .iter()
        .map(|item| {
            let class = Class::new(item.asset_class.clone(), item.value);
            let class = if item.asset_class == "Cash" {
                class.cash()
            } else {
                class
            };
            match targets.iter().find(|(name, _)| *name == item.asset_class) {
                Some((_, target)) => class.target(*target),
                None => class,
            }
        })
        .collect()
}

#[test]
fn both_agree_on_the_total_and_the_gains() {
    let app = open(QUOTES, EVERY_CLASS);
    let state = &app.rt.state;
    let summary = state.summary.as_ref().unwrap();
    assert!(summary.complete);
    close(summary.total_value, TOTAL);
    close(summary.cash_value, 800.0);
    close(summary.securities_value, 1_800.0);
    close(summary.total_invested, PAID);
    close(summary.total_pnl, GAIN);
    close(summary.pnl_percent, GAIN / PAID * 100.0);
    close(summary.day_change, TODAY);
    close(summary.day_change_percent, TODAY / (TOTAL - TODAY) * 100.0);

    // Stahl adds each holding up itself for the bars, the map and the sentences.
    let value: f64 = state.positions.iter().map(|position| position.value).sum();
    close(value, TOTAL);
    let gain: f64 = state.positions.iter().filter_map(|each| each.pnl).sum();
    close(gain, GAIN);
    let today: f64 = state
        .positions
        .iter()
        .filter_map(view::portfolio::day_amount)
        .sum();
    close(today, TODAY);

    // And what Counsel may quote is the same again.
    let table = facts::of(state);
    close(quoted(&table, "total"), TOTAL);
    close(quoted(&table, "unrealized.pnl"), GAIN);
    close(quoted(&table, "today.change"), TODAY);
    close(quoted(&table, "holding.pos_uk.value"), 250.0);
    close(quoted(&table, "holding.pos_debt.value"), -200.0);
    // Stocks were worth 1,117.50 yesterday.
    close(
        quoted(&table, "class.stocks.today"),
        TODAY / 1_117.5 * 100.0,
    );

    let briefing = app.tokio.block_on(app.backend.briefing()).unwrap();
    close(briefing.summary.total_value, TOTAL);
}

#[test]
fn both_agree_on_the_allocation() {
    let app = open(QUOTES, EVERY_CLASS);
    let state = &app.rt.state;
    let review = app.tokio.block_on(app.backend.review()).unwrap();
    close(review.portfolio_value, TOTAL);
    let table = facts::of(state);
    assert_eq!(state.allocation.len(), CLASSES.len());
    for (item, (name, value)) in state.allocation.iter().zip(CLASSES) {
        assert_eq!(item.asset_class, name);
        close(item.value, value);
        close(item.percent, value / TOTAL * 100.0);
        let id = facts::slug(name);
        close(
            quoted(&table, &format!("class.{id}.share")),
            value / TOTAL * 100.0,
        );
        let reviewed = review
            .allocations
            .iter()
            .find(|each| each.asset_class == name)
            .unwrap();
        close(reviewed.actual_percent, value / TOTAL * 100.0);
        // Both use five points where the policy names no tolerance.
        let class = classes(state, EVERY_CLASS)
            .into_iter()
            .find(|class| class.name == name)
            .unwrap();
        assert_eq!(
            rebalance::inside_band(&class, value, TOTAL),
            Some(reviewed.within_tolerance),
            "{name}"
        );
    }
    let shares: f64 = state.allocation.iter().map(|item| item.percent).sum();
    close(shares, 100.0);
}

#[test]
fn both_agree_on_a_full_rebalance() {
    let app = open(QUOTES, EVERY_CLASS);
    let classes = classes(&app.rt.state, EVERY_CLASS);
    let plan = rebalance::blend(&classes, 1.0);
    close(plan.total, TOTAL);
    // 50, 20, 10 and 20 percent of 2,600.
    let wanted = [
        ("Stocks", 250.0),
        ("Bonds", 70.0),
        ("Real Estate", -40.0),
        ("Cash", -280.0),
    ];
    let simulation = app.tokio.block_on(app.backend.simulation()).unwrap();
    let theirs = &simulation.scenarios[0].trades;
    assert_eq!(plan.trades.len(), wanted.len());
    assert_eq!(theirs.len(), wanted.len());
    for (name, change) in wanted {
        let ours = plan
            .trades
            .iter()
            .find(|trade| trade.asset_class == name)
            .unwrap();
        let theirs = theirs
            .iter()
            .find(|trade| trade.asset_class == name)
            .unwrap();
        close(ours.amount, f64::abs(change));
        close(theirs.amount, f64::abs(change));
        assert_eq!(ours.action.label(), theirs.action, "{name}");
        assert_eq!(theirs.action == "Increase", change > 0.0, "{name}");
    }

    // The page plans the same, and so do a what-if and the outlook start from the same total.
    close(view::rebalance::values(&app.rt.state).iter().sum(), TOTAL);
    let outcome = scenario::project(&classes, &[Shock::new("Stocks", -50.0)]);
    close(outcome.total_before, TOTAL);
    close(outcome.change(), -525.0);
    let fan = outlook::simulate(&outlook::Inputs {
        today: CLASSES
            .iter()
            .map(|(name, value)| ((*name).to_string(), *value))
            .collect(),
        monthly: 0.0,
        years: 1,
        goal: None,
        shock: None,
        assumptions: outlook::Assumptions::default(),
    });
    close(fan.months[0].median, TOTAL);
}

/// An intended difference. `portfolio_rs` measures each target against the whole portfolio and
/// says nothing about a class the policy doesn't name, so its trades need not add up: here they
/// buy 320 and sell 20. Stahl leaves the unnamed class where it is and shares out the rest, so
/// what a plan buys is what it sells.
#[test]
fn a_class_the_policy_does_not_name_is_kept_by_stahl_and_passed_over_by_the_library() {
    let targets = [("Stocks", 50.0), ("Bonds", 20.0), ("Cash", 30.0)];
    let app = open(QUOTES, &targets);
    let signed = |up: bool, amount: f64| if up { amount } else { -amount };
    let simulation = app.tokio.block_on(app.backend.simulation()).unwrap();
    let theirs: f64 = simulation.scenarios[0]
        .trades
        .iter()
        .map(|trade| signed(trade.action == "Increase", trade.amount))
        .sum();
    close(theirs, 300.0);

    let plan = rebalance::blend(&classes(&app.rt.state, &targets), 1.0);
    let ours: f64 = plan
        .trades
        .iter()
        .map(|trade| signed(trade.action == rebalance::Action::Increase, trade.amount))
        .sum();
    close(ours, 0.0);
    close(plan.total, TOTAL);
    // Stocks get half of the 2,300 outside the fund.
    let stocks = plan
        .trades
        .iter()
        .find(|trade| trade.asset_class == "Stocks")
        .unwrap();
    close(stocks.amount, 100.0);
}

/// An intended difference. A stored valuation adds up values rounded to the cent, as the history
/// file has them; the total on screen adds them up exactly. They are never a cent per holding
/// apart.
#[test]
fn a_stored_valuation_is_the_total_to_the_cent() {
    let quotes = QUOTES.replace("\"price\": 1.25", "\"price\": 1.2345");
    let app = open(&quotes, EVERY_CLASS);
    let state = &app.rt.state;
    let exact = 1_000.0 / 1.2345 + 250.0 + 450.0 + 300.0 + 800.0;
    close(state.summary.as_ref().unwrap().total_value, exact);
    let history = app
        .tokio
        .block_on(app.backend.history(Period::All))
        .unwrap();
    let today = history.points.last().unwrap().value;
    assert_eq!(today, (exact * 100.0).round() / 100.0);
    assert!((today - exact).abs() <= 0.005 * state.positions.len() as f64);
}

#[test]
fn a_missing_rate_leaves_the_holding_out_on_both_sides() {
    let quotes = QUOTES.replace("EURUSD=X", "EURXXX=X");
    let app = open(&quotes, EVERY_CLASS);
    let state = &app.rt.state;
    let summary = state.summary.as_ref().unwrap();
    // 800 is missing, and it is neither worth nothing nor a loss.
    assert!(!summary.complete);
    close(summary.total_value, TOTAL - 800.0);
    close(summary.total_pnl, GAIN - 160.0);
    close(summary.day_change, 12.5);
    let share = &state.positions[0];
    assert_eq!(share.pnl, None);
    assert_eq!(facts::value_of(share), None);
    let table = facts::of(state);
    assert_eq!(table.get("holding.pos_us.value"), None);
    // No history point is written, and nothing is asked for a signature.
    let history = app
        .tokio
        .block_on(app.backend.history(Period::All))
        .unwrap();
    assert!(history.points.is_empty());
    assert!(state.prepared().matters.is_empty());
}

#[test]
fn no_trades_are_shown_while_a_holding_has_no_rate() {
    let shows = |quotes: &str, page: Page, key: &str| {
        let mut app = open(quotes, EVERY_CLASS);
        app.rt.update(|state, _| state.navigate(page));
        app.rt.state.settle();
        app.rt.frame(1.0 / 60.0);
        app.rt
            .elements()
            .iter()
            .any(|element| element.key.as_deref() == Some(key))
    };
    let missing = QUOTES.replace("EURUSD=X", "EURXXX=X");
    for (page, note) in [
        (Page::Rebalance, "rebalance-unpriced"),
        (Page::Review, "review-unpriced"),
    ] {
        assert!(shows(&missing, page, note), "{note}");
        assert!(!shows(QUOTES, page, note), "{note} with every price");
    }
    assert!(shows(QUOTES, Page::Rebalance, "rebalance-rail"));
    assert!(!shows(&missing, Page::Rebalance, "rebalance-rail"));
}

/// A hundred shares at 200p three days ago, and what the week reads with `position` today.
fn week_of(position: &str) -> History {
    sandboxed();
    let tokio = Tokio::new().unwrap();
    let dir = TempDir::new().unwrap();
    let workspace = dir.path().join("workspace");
    seed(&workspace, EVERY_CLASS);
    let today = Local::now().date_naive();
    let history = workspace.join("portfolio/history/main");
    fs::create_dir_all(&history).unwrap();
    let stored = r#"{"date":"DATE","baseCurrency":"GBP","positions":[{"positionId":"pos_uk","kind":"market","assetClass":"Stocks","quantity":100.0,"price":200.0,"priceCurrency":"GBp","fxRate":0.01,"valueBase":200.0}],"cashBase":0.0,"totalBase":200.0,"complete":true}"#;
    let stored = stored.replace("DATE", &(today - Days::new(3)).to_string());
    fs::write(history.join("snapshots.jsonl"), stored + "\n").unwrap();
    let position = position.replace("YESTERDAY", &(today - Days::new(1)).to_string());
    fs::write(workspace.join("positions.json"), position).unwrap();
    let mut config = AppConfig::default();
    config.set_workspace(workspace.to_string_lossy().into_owned());
    let backend = Backend::new(
        AppState::with_quotes(
            "GBP".to_string(),
            AnyProvider::Fixture(Box::new(FixtureProvider::from_json(QUOTES).unwrap())),
        ),
        config,
        Some(dir.path().join("config.yml")),
        tokio.handle().clone(),
    );
    tokio.block_on(backend.startup(None)).unwrap();
    tokio.block_on(backend.history(Period::Week)).unwrap()
}

/// Fifty more shares at a flat 200p are £100 paid in. They are not £10,000, and not a gain,
/// whether or not the purchase has been written down.
#[test]
fn shares_added_in_pence_are_paid_in_and_not_gained() {
    let bought = r#"[{"Id": "pos_uk", "Name": "UK Share", "AssetClass": "Stocks", "Ticker": "UKS.L",
        "Amount": 150.0, "Purchases": [
            {"Date": "2024-01-02", "Quantity": 100.0, "Price": 200.0},
            {"Date": "YESTERDAY", "Quantity": 50.0, "Price": 200.0}]}]"#;
    let raised = r#"[{"Id": "pos_uk", "Name": "UK Share", "AssetClass": "Stocks", "Ticker": "UKS.L",
        "Amount": 150.0}]"#;
    for position in [bought, raised] {
        let week = week_of(position);
        close(week.change.unwrap(), 100.0);
        close(week.net_contributions.unwrap(), 100.0);
        close(week.market_effect.unwrap(), 0.0);
        close(week.twr_percent.unwrap(), 0.0);
    }
}

/// A debt has a history like any other holding: the total, and the change since.
#[test]
fn an_overdrawn_account_keeps_its_history() {
    sandboxed();
    let tokio = Tokio::new().unwrap();
    let dir = TempDir::new().unwrap();
    let workspace = dir.path().join("workspace");
    seed(&workspace, EVERY_CLASS);
    let today = Local::now().date_naive();
    let history = workspace.join("portfolio/history/main");
    fs::create_dir_all(&history).unwrap();
    // The fund stood at 290 three days ago, and the account was as overdrawn as it is now.
    let stored = r#"{"date":"DATE","baseCurrency":"EUR","positions":[{"positionId":"pos_house","kind":"manual","assetClass":"Real Estate","quantity":290.0,"price":null,"priceCurrency":null,"fxRate":null,"valueBase":290.0},{"positionId":"pos_debt","kind":"cash","assetClass":"Cash","quantity":-200.0,"price":null,"priceCurrency":null,"fxRate":null,"valueBase":-200.0}],"cashBase":-200.0,"totalBase":90.0,"complete":true}"#;
    let stored = stored.replace("DATE", &(today - Days::new(3)).to_string());
    fs::write(history.join("snapshots.jsonl"), stored + "\n").unwrap();
    let positions = r#"[
        {"Id": "pos_house", "Name": "House Fund", "AssetClass": "Real Estate", "Amount": 300.0},
        {"Id": "pos_debt", "Name": "Current Account", "AssetClass": "Cash", "Amount": -200.0}]"#;
    fs::write(workspace.join("positions.json"), positions).unwrap();
    let mut config = AppConfig::default();
    config.set_workspace(workspace.to_string_lossy().into_owned());
    let backend = Backend::new(
        AppState::with_quotes(
            "EUR".to_string(),
            AnyProvider::Fixture(Box::new(FixtureProvider::from_json(QUOTES).unwrap())),
        ),
        config,
        Some(dir.path().join("config.yml")),
        tokio.handle().clone(),
    );
    tokio.block_on(backend.startup(None)).unwrap();
    let week = tokio.block_on(backend.history(Period::Week)).unwrap();
    let values: Vec<f64> = week.points.iter().map(|point| point.value).collect();
    assert_eq!(values, [90.0, 100.0]);
    close(week.change.unwrap(), 10.0);
}
