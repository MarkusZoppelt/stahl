//! A what-if: one or more asset classes move by a shock, and the app works out what that leaves.
//!
//! The model may name the shocks ("crypto -50%"), never the consequences. Everything here is
//! arithmetic over the same [`Class`] list the Rebalance page plans with, so a scenario and a plan
//! never disagree about what the portfolio holds.

use serde::{Deserialize, Serialize};

use crate::rebalance::{self, Class};

/// One class moving by `percent`, as in "crypto -50%" for a halving.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Shock {
    pub class: String,
    pub percent: f64,
}

impl Shock {
    pub fn new(class: impl Into<String>, percent: f64) -> Shock {
        Shock {
            class: class.into(),
            percent,
        }
    }

    /// The shock in words: "Crypto falls 50%", "Gold rises 7.5%".
    pub fn words(&self) -> String {
        let size = format!("{:.1}", self.percent.abs());
        let size = size.strip_suffix(".0").unwrap_or(&size);
        let verb = if self.percent < 0.0 { "falls" } else { "rises" };
        format!("{} {verb} {size}%", self.class)
    }

    /// What a class worth `value` is worth after this shock.
    fn apply(&self, value: f64) -> f64 {
        value * (1.0 + self.percent / 100.0).max(0.0)
    }
}

/// One asset class, before and after.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub name: String,
    pub before: f64,
    pub after: f64,
    pub before_share: f64,
    pub after_share: f64,
    pub target: Option<f64>,
    /// Inside its policy band before and after, where it has one.
    pub inside_before: Option<bool>,
    pub inside_after: Option<bool>,
}

impl Line {
    /// It was inside its band and the shock pushes it out.
    pub fn leaves_band(&self) -> bool {
        self.inside_before == Some(true) && self.inside_after == Some(false)
    }

    /// It was outside its band and the shock brings it back in.
    pub fn returns_to_band(&self) -> bool {
        self.inside_before == Some(false) && self.inside_after == Some(true)
    }

    pub fn moved(&self) -> bool {
        (self.after - self.before).abs() >= 0.005
    }
}

/// What the portfolio looks like after the shocks.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    pub total_before: f64,
    pub total_after: f64,
    pub lines: Vec<Line>,
    /// Shocks that named no class the portfolio has. Nothing is invented for them.
    pub unknown: Vec<String>,
}

impl Outcome {
    pub fn change(&self) -> f64 {
        self.total_after - self.total_before
    }

    /// The change as a share of what the portfolio was worth, in percent.
    pub fn percent(&self) -> Option<f64> {
        (self.total_before.abs() >= 0.005).then(|| self.change() / self.total_before * 100.0)
    }

    /// The classes the shock pushes outside their policy band.
    pub fn leaving(&self) -> Vec<&Line> {
        self.lines
            .iter()
            .filter(|line| line.leaves_band())
            .collect()
    }

    /// The classes it brings back inside.
    pub fn returning(&self) -> Vec<&Line> {
        self.lines
            .iter()
            .filter(|line| line.returns_to_band())
            .collect()
    }
}

/// The shocks a question asks for, if it asks for any: "what if crypto halves?", "if stocks fall
/// 20%", "crypto falls 50% and stocks 20%". Each move belongs to the class it is said of. `None`
/// when the question names no class the portfolio has, or no move. The shocks are the question's;
/// everything that follows from them is the app's.
pub fn asked<'a>(question: &str, classes: impl IntoIterator<Item = &'a str>) -> Option<Vec<Shock>> {
    let question = question.to_lowercase();
    let named = mentions(&question, classes);
    let moves = moves_in(&question);
    let mut shocks = Vec::new();
    // Classes up to here already have their move.
    let mut taken = 0;
    for (index, step) in moves.iter().enumerate() {
        let until = moves.get(index + 1).map_or(question.len(), |next| next.at);
        let before = named
            .iter()
            .rposition(|class| class.start >= taken && class.end <= step.at);
        let after = named
            .iter()
            .position(|class| class.start >= step.at && class.end <= until);
        // "A 20% fall in stocks" says it of what follows; "stocks fall 20%" of what came before.
        let Some(found) = (if step.leads {
            after.or(before)
        } else {
            before.or(after)
        }) else {
            continue;
        };
        // "Stocks and bonds fall 20%" is said of both.
        let joined = |left: usize| {
            named[left + 1].start >= named[left].end
                && question[named[left].end..named[left + 1].start]
                    .split([' ', ',', '&'])
                    .all(|word| matches!(word, "" | "and" | "or" | "my" | "the"))
        };
        let (mut first, mut last) = (found, found);
        if Some(found) == before {
            while first > 0 && named[first - 1].start >= taken && joined(first - 1) {
                first -= 1;
            }
        } else {
            while last + 1 < named.len() && named[last + 1].end <= until && joined(last) {
                last += 1;
            }
        }
        taken = named[last].end.max(step.at);
        shocks.extend(
            named[first..=last]
                .iter()
                .map(|class| Shock::new(class.name, step.percent)),
        );
    }
    (!shocks.is_empty()).then_some(shocks)
}

/// Where a question names a class.
struct Mention<'a> {
    name: &'a str,
    start: usize,
    end: usize,
}

/// Every class a lower-case question names, in the order it names them. Where one name holds
/// another ("US Stocks" and "Stocks"), the longer one is meant.
fn mentions<'a>(question: &str, classes: impl IntoIterator<Item = &'a str>) -> Vec<Mention<'a>> {
    let mut found: Vec<Mention> = classes
        .into_iter()
        .filter(|name| name.len() >= 3)
        .flat_map(|name| {
            let lower = name.to_lowercase();
            question
                .match_indices(&lower)
                .map(|(start, text)| Mention {
                    name,
                    start,
                    end: start + text.len(),
                })
                .collect::<Vec<_>>()
        })
        .collect();
    found.sort_by_key(|class| (class.start, usize::MAX - class.end));
    let mut end = 0;
    found.retain(|class| {
        let apart = class.start >= end;
        if apart {
            end = class.end;
        }
        apart
    });
    found
}

/// A move a question names, and where.
struct Move {
    at: usize,
    percent: f64,
    /// The word for its direction follows it: "a 20% fall".
    leads: bool,
}

/// The words of a question and where each begins, keeping what a number is written with.
fn words_of(question: &str) -> Vec<(usize, &str)> {
    let bytes = question.as_bytes();
    let digit = |at: usize| bytes.get(at).is_some_and(u8::is_ascii_digit);
    let part = |at: usize, c: char| {
        c.is_alphanumeric()
            || matches!(c, '.' | '%' | '+' | '-')
            || (c == ',' && at > 0 && digit(at - 1) && digit(at + 1))
    };
    let mut words = Vec::new();
    let mut start = None;
    for (at, c) in question.char_indices().chain([(question.len(), ' ')]) {
        match start {
            None if part(at, c) => start = Some(at),
            Some(from) if !part(at, c) => {
                let word = question[from..at].trim_end_matches(['.', '-']);
                if !word.is_empty() {
                    words.push((from, word));
                }
                start = None;
            }
            _ => {}
        }
    }
    words
}

/// The number a word writes: "20%", "-7.5", "7,5%", "1,000".
fn number(word: &str) -> Option<f64> {
    let digits = word.trim_start_matches(['+', '-']).trim_end_matches('%');
    let plain = match digits.split_once(',') {
        Some((_, rest)) if rest.len() == 3 => digits.replace(',', ""),
        _ => digits.replace(',', "."),
    };
    plain
        .parse::<f64>()
        .ok()
        .filter(|number| number.is_finite() && *number > 0.0)
}

/// How far a question says things move, in percent: "halves" is -50, "falls 20%" is -20, "rises
/// 5%" is +5.
fn moves_in(question: &str) -> Vec<Move> {
    let words = words_of(question);
    let word = |at: usize| words.get(at).map_or("", |(_, word)| *word);
    let is_percent = |at: usize| {
        number(word(at)).is_some()
            && (word(at).ends_with('%') || matches!(word(at + 1), "percent" | "%"))
    };
    // A number said to be a percentage first, or a word that is a move by itself.
    let mut found: Vec<usize> = (0..words.len())
        .filter(|at| {
            is_percent(*at) || word(*at).starts_with("halv") || word(*at).contains("doubl")
        })
        .collect();
    // "Half" is a move in "cut in half" and "loses half", and not in "half in stocks".
    if found.is_empty() {
        found.extend((0..words.len()).find(|at| {
            word(*at) == "half"
                && (at
                    .checked_sub(1)
                    .is_some_and(|before| matches!(word(before), "in" | "by" | "to" | "worth"))
                    || words.iter().any(|(_, word)| direction(word).is_some()))
        }));
    }
    // A bare number may be one: "stocks fall 20", but not a year, or the 500 in a name.
    if found.is_empty() {
        found.extend(
            (0..words.len()).find(|at| number(word(*at)).is_some_and(|number| number <= 100.0)),
        );
    }
    let mut moves: Vec<Move> = Vec::new();
    let mut previous = 0;
    let mut said: Option<usize> = None;
    for (index, &at) in found.iter().enumerate() {
        let next = found.get(index + 1).copied().unwrap_or(words.len());
        // The nearest word for a direction before the number, or the first one after it, or the
        // move before it: "crypto falls 50% and stocks 20%".
        let near = (previous..at)
            .rev()
            .chain(at + 1..next)
            .filter(|each| Some(*each) != said)
            .find_map(|each| Some((each, direction(word(each))?)));
        let mut leads = false;
        let up = if word(at).starts_with('+') {
            true
        } else if word(at).starts_with('-') {
            false
        } else if let Some((each, up)) = near {
            said = Some(each);
            leads = each > at && each <= at + 2;
            up
        } else {
            moves.last().is_some_and(|before| before.percent > 0.0)
        };
        let percent = if word(at).starts_with("halv") {
            -50.0
        } else if word(at).contains("doubl") {
            100.0
        } else {
            let size = number(word(at)).unwrap_or(50.0);
            // Nothing falls by more than all of itself.
            if up { size } else { -size.min(100.0) }
        };
        moves.push(Move {
            at: words[at].0,
            percent,
            leads,
        });
        previous = at + 1;
    }
    moves
}

/// Whether a word says up (`true`) or down (`false`), if it says either.
fn direction(word: &str) -> Option<bool> {
    const UP: [&str; 11] = [
        "rise", "rising", "rose", "gain", "grow", "grew", "increas", "climb", "jump", "surg",
        "rall",
    ];
    const DOWN: [&str; 11] = [
        "fall", "fell", "drop", "los", "declin", "decreas", "crash", "sink", "slump", "plung",
        "tumbl",
    ];
    let starts = |stems: &[&str]| stems.iter().any(|stem| word.starts_with(stem));
    if starts(&DOWN) || word == "down" {
        Some(false)
    } else if word == "up" || starts(&UP) {
        Some(true)
    } else {
        None
    }
}

fn share(value: f64, total: f64) -> f64 {
    if total.abs() < 0.005 {
        0.0
    } else {
        value / total * 100.0
    }
}

/// Apply `shocks` to `classes`. A class named twice is moved by both, in order.
pub fn project(classes: &[Class], shocks: &[Shock]) -> Outcome {
    let total_before: f64 = classes.iter().map(|class| class.held_value()).sum();
    let after: Vec<f64> = classes
        .iter()
        .map(|class| {
            shocks
                .iter()
                .filter(|shock| shock.class.eq_ignore_ascii_case(&class.name))
                .fold(class.held_value(), |value, shock| shock.apply(value))
        })
        .collect();
    let total_after: f64 = after.iter().sum();
    let lines = classes
        .iter()
        .enumerate()
        .map(|(index, class)| {
            let before = class.held_value();
            let now = after[index];
            Line {
                name: class.name.clone(),
                before,
                after: now,
                before_share: share(before, total_before),
                after_share: share(now, total_after),
                target: class.target,
                inside_before: rebalance::inside_band(class, before, total_before),
                inside_after: rebalance::inside_band(class, now, total_after),
            }
        })
        .collect();
    let unknown = shocks
        .iter()
        .filter(|shock| {
            !classes
                .iter()
                .any(|class| class.name.eq_ignore_ascii_case(&shock.class))
        })
        .map(|shock| shock.class.clone())
        .collect();
    Outcome {
        total_before,
        total_after,
        lines,
        unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stocks 40 (target 50 ± 5), Bonds 5 (15 ± 5), Crypto 25 (10 ± 3), Cash 30 (20 ± 5).
    fn book() -> Vec<Class> {
        vec![
            Class::new("Stocks", 40.0).target(50.0).tolerance(5.0),
            Class::new("Bonds", 5.0).target(15.0).tolerance(5.0),
            Class::new("Crypto", 25.0).target(10.0).tolerance(3.0),
            Class::new("Cash", 30.0).target(20.0).tolerance(5.0).cash(),
        ]
    }

    fn close(left: f64, right: f64) {
        assert!((left - right).abs() < 1e-6, "{left} != {right}");
    }

    #[test]
    fn a_question_that_names_a_class_and_a_move_is_a_what_if() {
        let classes = ["Stocks", "Bonds", "Gold", "Crypto", "Cash"];
        assert_eq!(
            asked("What if crypto halves?", classes),
            Some(vec![Shock::new("Crypto", -50.0)])
        );
        assert_eq!(
            asked("What if stocks fall 20%?", classes),
            Some(vec![Shock::new("Stocks", -20.0)])
        );
        assert_eq!(
            asked("If gold rises 10%, what happens?", classes),
            Some(vec![Shock::new("Gold", 10.0)])
        );
        assert_eq!(
            asked("What if bonds double?", classes),
            Some(vec![Shock::new("Bonds", 100.0)])
        );
        let percent = |question: &str| asked(question, classes).map(|shocks| shocks[0].percent);
        assert_eq!(percent("What if gold increases 10%?"), Some(10.0));
        assert_eq!(percent("What about a 10% gain in gold?"), Some(10.0));
        assert_eq!(percent("What if gold +10%?"), Some(10.0));
        assert_eq!(percent("What if crypto -50%?"), Some(-50.0));
        assert_eq!(
            percent("What if stocks fall 20% and bonds go up?"),
            Some(-20.0)
        );
        assert_eq!(percent("What if stocks rise by 20 percent."), Some(20.0));
        // A year or a name's number is not a move.
        assert_eq!(percent("What if stocks fall 20% in 2027?"), Some(-20.0));
        assert_eq!(percent("What if in 2027 stocks fall 20%?"), Some(-20.0));
        assert_eq!(percent("What if stocks crash in 2027?"), None);
        // A question about no class the portfolio has is not a shock.
        assert_eq!(asked("What if watches halve?", classes), None);
        // Neither is a question with no move in it.
        assert_eq!(asked("What if crypto is a good idea?", classes), None);
        assert_eq!(asked("How is crypto doing?", classes), None);
    }

    #[test]
    fn a_move_of_more_than_all_of_it_is_all_of_it() {
        let classes = ["Crypto"];
        assert_eq!(
            asked("What if crypto falls 400%?", classes),
            Some(vec![Shock::new("Crypto", -100.0)])
        );
    }

    #[test]
    fn a_halved_class_takes_its_half_out_of_the_total() {
        let outcome = project(&book(), &[Shock::new("Crypto", -50.0)]);
        close(outcome.total_before, 100.0);
        close(outcome.total_after, 87.5);
        close(outcome.change(), -12.5);
        close(outcome.percent().unwrap(), -12.5);
        let crypto = &outcome.lines[2];
        close(crypto.after, 12.5);
        close(crypto.before_share, 25.0);
        close(crypto.after_share, 14.285_714);
    }

    #[test]
    fn a_shock_names_a_class_however_it_is_written() {
        let outcome = project(&book(), &[Shock::new("crypto", -50.0)]);
        close(outcome.total_after, 87.5);
        assert!(outcome.unknown.is_empty());
    }

    /// Everything inside its band, so a shock can be seen to push one out.
    fn steady() -> Vec<Class> {
        vec![
            Class::new("Stocks", 48.0).target(50.0).tolerance(5.0),
            Class::new("Bonds", 14.0).target(15.0).tolerance(5.0),
            Class::new("Crypto", 11.0).target(10.0).tolerance(3.0),
            Class::new("Cash", 22.0).target(20.0).tolerance(5.0).cash(),
        ]
    }

    #[test]
    fn a_class_leaves_its_band_only_when_the_shock_pushes_it_out() {
        // Crypto is far outside its band already, so a fall doesn't "leave" it.
        let outcome = project(&book(), &[Shock::new("Crypto", -50.0)]);
        assert!(!outcome.lines[2].leaves_band());
        assert!(
            outcome.leaving().is_empty(),
            "every class was outside already"
        );
        // Stocks at 48% against 50 ± 5 is inside; a 30% fall takes it to 33.6 of 80.6: outside.
        let outcome = project(&steady(), &[Shock::new("Stocks", -30.0)]);
        assert!(outcome.lines[0].leaves_band());
        assert_eq!(outcome.leaving()[0].name, "Stocks");
        // Cash is not shocked, but the total falls under it, so it drifts up and out.
        let outcome = project(&steady(), &[Shock::new("Stocks", -30.0)]);
        assert!(outcome.lines[3].leaves_band());
    }

    #[test]
    fn a_class_without_a_target_never_leaves_a_band() {
        let mut classes = book();
        classes.push(Class::new("Art", 10.0));
        let outcome = project(&classes, &[Shock::new("Art", -80.0)]);
        assert_eq!(outcome.lines[4].inside_after, None);
        assert!(outcome.leaving().iter().all(|line| line.name != "Art"));
    }

    #[test]
    fn an_unknown_class_is_reported_and_changes_nothing() {
        let outcome = project(&book(), &[Shock::new("Watches", -50.0)]);
        close(outcome.total_after, outcome.total_before);
        assert_eq!(outcome.unknown, vec!["Watches".to_string()]);
    }

    #[test]
    fn two_shocks_apply_in_order_and_nothing_goes_negative() {
        let outcome = project(
            &book(),
            &[Shock::new("Crypto", -50.0), Shock::new("Crypto", -50.0)],
        );
        close(outcome.lines[2].after, 6.25);
        let gone = project(&book(), &[Shock::new("Bonds", -400.0)]);
        close(gone.lines[1].after, 0.0);
        assert!(gone.lines.iter().all(|line| line.after >= 0.0));
    }

    #[test]
    fn an_empty_portfolio_has_no_shares_to_divide() {
        let outcome = project(&[], &[Shock::new("Stocks", -20.0)]);
        close(outcome.total_before, 0.0);
        close(outcome.total_after, 0.0);
        assert_eq!(outcome.percent(), None);
        assert_eq!(outcome.unknown, vec!["Stocks".to_string()]);
    }

    #[test]
    fn an_overdrawn_account_is_part_of_the_total() {
        let classes = [
            Class::new("Stocks", 120.0),
            Class::new("Cash", -20.0).cash(),
        ];
        let outcome = project(&classes, &[Shock::new("Stocks", -50.0)]);
        close(outcome.total_before, 100.0);
        close(outcome.total_after, 40.0);
        close(outcome.percent().unwrap(), -60.0);
        close(outcome.lines[0].before_share, 120.0);
        close(outcome.lines[1].before_share, -20.0);
    }

    #[test]
    fn every_move_goes_to_the_class_it_is_said_of() {
        let classes = ["Stocks", "Bonds", "Gold", "Crypto", "Cash"];
        let read = |question: &str| -> Option<Vec<(String, f64)>> {
            asked(question, classes).map(|shocks| {
                shocks
                    .into_iter()
                    .map(|shock| (shock.class, shock.percent))
                    .collect()
            })
        };
        let is = |question: &str, wanted: &[(&str, f64)]| {
            let wanted: Vec<(String, f64)> = wanted
                .iter()
                .map(|(class, percent)| ((*class).to_string(), *percent))
                .collect();
            assert_eq!(read(question), Some(wanted), "{question}");
        };
        is(
            "What if crypto falls 50% and stocks 20%?",
            &[("Crypto", -50.0), ("Stocks", -20.0)],
        );
        is(
            "What if crypto falls 50% and stocks rise 10%?",
            &[("Crypto", -50.0), ("Stocks", 10.0)],
        );
        is(
            "What would a 20% fall in stocks and a 10% rise in bonds do?",
            &[("Stocks", -20.0), ("Bonds", 10.0)],
        );
        is("What if crypto halves, and stocks?", &[("Crypto", -50.0)]);
        is(
            "What if stocks and bonds fall 20%?",
            &[("Stocks", -20.0), ("Bonds", -20.0)],
        );
        is(
            "If gold falls 20%, what happens to my stocks?",
            &[("Gold", -20.0)],
        );
        is(
            "What happens to my stocks if gold falls 20%?",
            &[("Gold", -20.0)],
        );
        is(
            "Is my cash enough if a 20% fall hits stocks?",
            &[("Stocks", -20.0)],
        );
        is(
            "What if crypto halves and stocks fall 20%?",
            &[("Crypto", -50.0), ("Stocks", -20.0)],
        );
    }

    #[test]
    fn a_half_is_only_a_halving_when_it_is_the_move() {
        let classes = ["Stocks", "Crypto"];
        let percent = |question: &str| asked(question, classes).map(|shocks| shocks[0].percent);
        assert_eq!(
            percent("What if stocks fall 20% in the second half?"),
            Some(-20.0)
        );
        assert_eq!(percent("What if stocks rise by half?"), Some(50.0));
        assert_eq!(percent("What if crypto loses half its value?"), Some(-50.0));
        assert_eq!(percent("What if crypto is cut in half?"), Some(-50.0));
        assert_eq!(percent("What if I put half in stocks?"), None);
    }

    #[test]
    fn a_decimal_comma_is_not_the_end_of_a_number() {
        let percent = |question: &str| asked(question, ["Stocks"]).map(|shocks| shocks[0].percent);
        assert_eq!(percent("What if stocks fall 7,5%?"), Some(-7.5));
        assert_eq!(percent("What if stocks fall 7.5%?"), Some(-7.5));
        assert_eq!(percent("What if stocks fall 20%, then?"), Some(-20.0));
        assert_eq!(Shock::new("Stocks", -7.5).words(), "Stocks falls 7.5%");
        assert_eq!(Shock::new("Gold", 10.0).words(), "Gold rises 10%");
    }
}
