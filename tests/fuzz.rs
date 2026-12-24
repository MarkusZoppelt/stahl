//! Seeded random input: broker files, plans, and hands on the real app. Every run is the same
//! unless told otherwise, so a failure names the seed that brings it back:
//!
//! ```sh
//! STAHL_FUZZ=20000 cargo test --release --test fuzz
//! STAHL_FUZZ_SEED=1234 STAHL_FUZZ=1 cargo test --test fuzz
//! ```

use std::{
    env, fs,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    path::Path,
    process,
    sync::Once,
};

use portfolio_rs::{AppConfig, FixtureProvider, services::quotes::AnyProvider, state::AppState};
use rune::{Key, KeyEvent, Mods, Runtime};
use stahl::{
    app,
    backend::Backend,
    demo,
    intake::{
        self, Outcome,
        apply::{self, Choice},
        reconcile::{Bought, Holding, reconcile},
        rules::Reading,
    },
    rebalance::{self, Class, PlaceError},
    state::{Page, State},
};
use tempfile::TempDir;
use tokio::runtime::Runtime as Tokio;

/// SplitMix64: small, seeded, and the same everywhere.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Run `check` on `default` seeds, or as many as `STAHL_FUZZ` says, from `STAHL_FUZZ_SEED`.
fn seeds(default: u64, check: impl Fn(&mut Rng)) {
    let number = |name: &str| {
        env::var(name)
            .ok()
            .and_then(|text| text.parse::<u64>().ok())
    };
    let first = number("STAHL_FUZZ_SEED").unwrap_or(0);
    for seed in first..first + number("STAHL_FUZZ").unwrap_or(default) {
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| check(&mut Rng(seed)))) {
            eprintln!("failed with STAHL_FUZZ_SEED={seed} STAHL_FUZZ=1");
            resume_unwind(panic);
        }
    }
}

// --- Broker files ---

fn on_record() -> Vec<Holding> {
    let holding = |id: &str, name: &str, ticker: &str, quantity: f64, currency: &str| Holding {
        id: id.to_string(),
        name: Some(name.to_string()),
        ticker: Some(ticker.to_string()),
        class: "Stocks".to_string(),
        quantity,
        purchases: Vec::new(),
        currency: Some(currency.to_string()),
    };
    let mut held = vec![
        holding("pos_btc", "Bitcoin", "BTC-USD", 0.45, "USD"),
        holding("pos_spy", "S&P 500 ETF", "SPY", 80.0, "EUR"),
        holding("pos_tlt", "Long Bonds", "TLT", 60.0, "EUR"),
        holding("pos_gld", "Gold", "GLD", 25.0, "EUR"),
    ];
    held[1].purchases = vec![Bought {
        date: None,
        quantity: 80.0,
        price: Some(410.0),
    }];
    held
}

/// What a reading leads to must hold together: spots inside the file, and changes that apply.
fn check_reading(reading: &Reading) {
    for entry in &reading.entries {
        assert!(entry.quantity.value.is_finite() && entry.quantity.value != 0.0);
        assert!(entry.price.as_ref().is_none_or(|price| price.value >= 0.0));
        assert!(entry.fees.as_ref().is_none_or(|fees| fees.value >= 0.0));
    }
    let ledger = reconcile(reading, &on_record());
    for proposal in &ledger.proposals {
        assert!(
            proposal.ready || !proposal.in_all,
            "taken unseen, and not ready"
        );
        let op = apply::op(proposal, &Choice::of(proposal));
        assert!(
            !proposal.ready || op.is_some(),
            "ready, and changes nothing"
        );
        if let Some(op) = op.filter(|_| proposal.ready)
            && let Ok(after) = apply::apply(demo::POSITIONS, &[op])
        {
            serde_json::from_str::<serde_json::Value>(&after).unwrap();
        }
    }
}

#[test]
fn no_mangled_file_brings_the_reader_down() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/intake");
    let mut paths: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .collect();
    paths.sort();
    let files: Vec<Vec<u8>> = paths.iter().map(|path| fs::read(path).unwrap()).collect();
    const PIECES: &[&str] = &[
        "\"",
        "\"\"",
        ";",
        ",",
        "\t",
        "|",
        "\n",
        "\r\n",
        "-",
        "−",
        "(",
        ")",
        "€",
        "$",
        "EUR",
        "GBp",
        "1.000",
        "1,5",
        "0",
        "99999999999999999999",
        "Storno",
        "Verkauf",
        "ISIN",
        "Total",
        "31.02.2026",
        "10/11/2026",
        "Nov",
        "ß",
        "\u{a0}",
        "\u{feff}",
        "İ",
        "'",
        " ",
    ];
    seeds(400, |rng| {
        let mut bytes = rng.pick(&files).clone();
        for _ in 0..=rng.below(12) {
            let at = rng.below(bytes.len() + 1);
            match rng.below(5) {
                0 if at < bytes.len() => bytes[at] = rng.next() as u8,
                1 => {
                    let end = (at + rng.below(40)).min(bytes.len());
                    bytes.drain(at..end);
                }
                2 => {
                    let end = (at + rng.below(200)).min(bytes.len());
                    let copy = bytes[at..end].to_vec();
                    bytes.splice(at..at, copy);
                }
                _ => {
                    let piece = rng.pick(PIECES).bytes();
                    bytes.splice(at..at, piece);
                }
            }
        }
        if let Outcome::Read { reading, .. } = intake::understand(&bytes) {
            check_reading(&reading);
        }
    });
}

/// A number as an export writes it, with `decimal` as its mark.
fn written(rng: &mut Rng, value: f64, places: usize, decimal: char) -> String {
    let plain = format!("{value:.places$}");
    let (whole, fraction) = plain.split_once('.').unwrap();
    let mut grouped = String::new();
    let group = if decimal == ',' { '.' } else { ',' };
    let group = rng.chance(50).then_some(group);
    for (at, digit) in whole.chars().enumerate() {
        if at > 0
            && (whole.len() - at) % 3 == 0
            && let Some(group) = group
        {
            grouped.push(group);
        }
        grouped.push(digit);
    }
    format!("{grouped}{decimal}{fraction}")
}

/// An export whose every row is known: each is read as it was written, or set aside. Nothing is
/// read as something else, and an ordinary file is read whole.
#[test]
fn a_well_formed_export_is_read_as_it_was_written() {
    seeds(400, |rng| {
        let decimal = *rng.pick(&[',', '.']);
        let delimiter = if decimal == ',' {
            *rng.pick(&[';', '\t'])
        } else {
            *rng.pick(&[';', '\t', ','])
        };
        let quote_all = rng.chance(40);
        let padded = rng.chance(30);
        let crlf = rng.chance(50);
        let iso = rng.chance(50);
        let cell = |rng: &mut Rng, text: &str| {
            let text = if padded && rng.chance(50) {
                format!(" {text} ")
            } else {
                text.to_string()
            };
            if quote_all || text.contains([delimiter, '"']) {
                format!("\"{}\"", text.replace('"', "\"\""))
            } else {
                text
            }
        };
        let names = [
            "Bitcoin",
            "Nordic Timber, Inc.",
            "Müller & Söhne",
            "The \"Quoted\" Fund",
            "Long; Name",
        ];
        let mut truth = Vec::new();
        let sep = delimiter.to_string();
        let mut lines = vec![
            [
                "Date", "Type", "Name", "Ticker", "Quantity", "Price", "Currency",
            ]
            .join(&sep),
        ];
        for row in 0..2 + rng.below(8) {
            let buy = rng.chance(60);
            let quantity = (1.0 + rng.unit() * 5000.0 * 100.0).round() / 100.0;
            let price = (1.0 + rng.unit() * 90000.0 * 100.0).round() / 100.0;
            let day = 13 + rng.below(15);
            let date = if iso {
                format!("2026-10-{day}")
            } else {
                format!("{day}.10.2026")
            };
            let name = *rng.pick(&names);
            let cells = [
                date,
                if buy { "Buy" } else { "Sell" }.to_string(),
                name.to_string(),
                format!("TK{row}"),
                written(rng, quantity, 2, decimal),
                written(rng, price, 2, decimal),
                "EUR".to_string(),
            ];
            let cells: Vec<String> = cells.iter().map(|text| cell(rng, text)).collect();
            lines.push(cells.join(&sep));
            truth.push((name, if buy { quantity } else { -quantity }, price));
        }
        let text = lines.join(if crlf { "\r\n" } else { "\n" });
        let Outcome::Read { reading, .. } = intake::understand(text.as_bytes()) else {
            panic!("not read:\n{text}");
        };
        assert!(reading.aside.is_empty(), "{:?}\n{text}", reading.aside);
        assert_eq!(reading.entries.len(), truth.len(), "{text}");
        for (entry, (name, quantity, price)) in reading.entries.iter().zip(&truth) {
            assert_eq!(entry.name.as_ref().unwrap().text, *name, "{text}");
            assert_eq!(entry.quantity.value, *quantity, "{text}");
            assert_eq!(entry.price.as_ref().unwrap().value, *price, "{text}");
        }
        check_reading(&reading);
    });
}

// --- Plans ---

#[test]
fn a_plan_never_loses_money_or_trades_the_wrong_way() {
    seeds(2_000, |rng| {
        let scale = 10f64.powi(rng.below(9) as i32);
        let mut classes: Vec<Class> = (0..1 + rng.below(14))
            .map(|index| {
                let value = if rng.chance(15) {
                    0.0
                } else {
                    rng.unit() * scale
                };
                let class = Class::new(format!("Class {index}"), value);
                if rng.chance(80) {
                    class.target((rng.unit() * 60.0).round())
                } else {
                    class
                }
            })
            .collect();
        if rng.chance(70) {
            let last = classes.pop().unwrap();
            classes.push(last.cash());
        }
        let total: f64 = classes.iter().map(Class::held_value).sum();
        let near = |a: f64, b: f64| (a - b).abs() <= 1e-6 * total.abs().max(a.abs()).max(1.0);

        let blend = rebalance::blend(&classes, rng.unit());
        assert!(near(blend.total, total), "{classes:?}\n{blend:?}");

        let index = rng.below(classes.len());
        let start: Vec<f64> = classes.iter().map(Class::held_value).collect();
        let want = rng.unit() * total * 1.2;
        let set = rebalance::set_class(&classes, &start, index, want);
        assert!(near(set.iter().sum(), total), "{classes:?} {want}\n{set:?}");
        assert!(set.iter().all(|value| *value >= 0.0), "{set:?}");

        let amount = (rng.unit() * 2.0 - 1.0) * total.max(100.0);
        // Less than a cent is not a trade.
        if amount.abs() < 0.01 {
            return;
        }
        match rebalance::place(&classes, amount) {
            Ok(plan) => {
                assert!(
                    near(plan.total, total + amount),
                    "{classes:?} {amount}\n{plan:?}"
                );
                for (value, held) in plan.values.iter().zip(&start) {
                    let slack = 1e-6 * total.max(1.0);
                    assert!(*value >= -slack);
                    assert!(if amount > 0.0 {
                        *value >= held - slack
                    } else {
                        *value <= held + slack
                    });
                }
            }
            Err(PlaceError::NoTargets) => {
                assert!(classes.iter().all(|class| class.target.is_none()));
            }
            Err(_) => assert!(amount < 0.0),
        }
    });
}

// --- Hands on the app ---

fn sandboxed() {
    static ONCE: Once = Once::new();
    // SAFETY: before any test here reads the environment.
    ONCE.call_once(|| unsafe {
        let home = env::temp_dir().join(format!("stahl-fuzz-{}", process::id()));
        fs::create_dir_all(&home).unwrap();
        env::set_var("PORTFOLIO_RS_QUOTES", "offline");
        env::set_var("HOME", &home);
        env::set_var("USERPROFILE", &home);
        env::set_var("XDG_DATA_HOME", home.join("data"));
        env::set_var("XDG_CONFIG_HOME", home.join("config"));
    });
}

/// A portfolio nobody planned for: more classes than usual, odd names, tiny and huge amounts.
fn odd_positions(rng: &mut Rng) -> String {
    let names = [
        "A",
        "Ünïcödé 🪙",
        "A very long name that goes on and on and on",
        "",
    ];
    let positions: Vec<serde_json::Value> = (0..rng.below(40))
        .map(|index| {
            let amount = *rng.pick(&[0.0, 1e-9, 1.0, 1234.56, 1e12]) * (1.0 + rng.unit());
            serde_json::json!({
                "Name": format!("{}{index}", rng.pick(&names)),
                "AssetClass": format!("Class {}", rng.below(25)),
                "Amount": amount,
            })
        })
        .collect();
    serde_json::to_string(&positions).unwrap()
}

struct App {
    rt: Runtime<State>,
    _dir: TempDir,
    _tokio: Tokio,
}

fn boot(rng: &mut Rng) -> App {
    sandboxed();
    let tokio = Tokio::new().unwrap();
    let dir = TempDir::new().unwrap();
    let size = *rng.pick(&[
        (1320.0, 860.0),
        (820.0, 1156.0),
        (390.0, 844.0),
        (600.0, 400.0),
    ]);
    let (backend, initial) = if rng.chance(60) {
        let root = dir.path().join("portfolio");
        demo::seed_workspace(&root);
        if rng.chance(40) {
            fs::write(root.join("positions.json"), odd_positions(rng)).unwrap();
        }
        (
            demo::backend(dir.path(), Some(&root), tokio.handle().clone()),
            None,
        )
    } else {
        let path = dir.path().join("portfolio.json");
        fs::write(&path, odd_positions(rng)).unwrap();
        let quotes = FixtureProvider::from_json("{}").unwrap();
        let backend = Backend::new(
            AppState::with_quotes("EUR".to_string(), AnyProvider::Fixture(Box::new(quotes))),
            AppConfig::default(),
            Some(dir.path().join("config.yml")),
            tokio.handle().clone(),
        );
        (backend, Some(path.to_string_lossy().into_owned()))
    };
    let mut rt = app::headless(backend, initial, size);
    rt.state.compact = size.0 < 500.0;
    App {
        rt,
        _dir: dir,
        _tokio: tokio,
    }
}

#[test]
fn no_run_of_input_brings_the_app_down() {
    const TEXT: &[&str] = &[
        "1", "0", ",", ".", "-", "e", "%", "ü", "🪙", " ", "9999999", "What if",
    ];
    seeds(3, |rng| {
        let App {
            mut rt,
            _dir,
            _tokio,
        } = boot(rng);
        for _ in 0..150 {
            let mods = Mods {
                shift: rng.chance(20),
                ..Mods::default()
            };
            match rng.below(12) {
                0..=5 => {
                    let spots: Vec<[f32; 4]> = rt
                        .elements()
                        .into_iter()
                        .filter(|element| {
                            element.focusable
                                && element.visible[2] > 0.0
                                && element.visible[3] > 0.0
                        })
                        .map(|element| element.visible)
                        .collect();
                    if spots.is_empty() {
                        continue;
                    }
                    let [x, y, w, h] = *rng.pick(&spots);
                    let (x, y) = (x + w * rng.unit() as f32, y + h * rng.unit() as f32);
                    rt.pointer_move(x, y);
                    rt.pointer_down(x, y);
                    if rng.chance(25) {
                        rt.pointer_move(x + rng.unit() as f32 * 300.0 - 150.0, y);
                        rt.frame(1.0 / 60.0);
                    }
                    rt.pointer_up(x, y);
                }
                6 | 7 => {
                    let key = rng.pick(TEXT).to_string();
                    rt.key(KeyEvent {
                        key: Key::Text(key),
                        mods,
                    });
                }
                8 | 9 => {
                    let key = rng
                        .pick(&[
                            Key::Enter,
                            Key::Tab,
                            Key::Escape,
                            Key::Up,
                            Key::Down,
                            Key::Left,
                            Key::Right,
                            Key::Backspace,
                            Key::Home,
                            Key::End,
                            Key::PageDown,
                        ])
                        .clone();
                    rt.key(KeyEvent { key, mods });
                }
                10 => {
                    let key = Key::Command(*rng.pick(&[
                        '1', '2', '3', '4', '5', '6', '7', '8', '9', '0', 'k', 'n', 'r', 's', 'z',
                        'f', ',', 'b', 'a',
                    ]));
                    rt.key(KeyEvent {
                        key,
                        mods: Mods { cmd: true, ..mods },
                    });
                }
                _ => {
                    let page = *rng.pick(&Page::ALL);
                    let step = if rng.chance(30) {
                        rng.below(40) as i64 - 20
                    } else {
                        0
                    };
                    // Through the runtime, which rebuilds the view before it routes a key.
                    rt.update(|state, _| {
                        state.navigate(page);
                        state.step_time(step);
                    });
                }
            }
            for _ in 0..1 + rng.below(6) {
                rt.frame(1.0 / 30.0);
            }
            if rng.chance(40) {
                rt.state.settle();
            }
        }
        rt.state.settle();
        rt.frame(1.0 / 60.0);
    });
}
