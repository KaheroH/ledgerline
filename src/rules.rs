//! Categorisation rules and transfer detection.
//!
//! Rules are ordered, case-insensitive regexes over description, payee and memo joined by
//! spaces (`Txn::match_text`); the first match wins.
//! They own every transaction whose category came from a rule (or has none), so reordering or
//! deleting a rule re-categorises consistently. A category set by hand is never touched.
//!
//! Transfers: an amount leaving one account and the same amount arriving in another within
//! `TRANSFER_WINDOW_DAYS` is a transfer, and stays out of spending and income. Unmarking one by
//! hand records that, and auto-detection leaves it alone afterwards.

use color_eyre::eyre::Result;
use regex::{Regex, RegexBuilder};
use tracing::{debug, info, instrument, warn};

use crate::db::{Db, Rule, Txn};

pub const TRANSFER_WINDOW_DAYS: i64 = 4;

pub struct Compiled {
    pub rule: Rule,
    pub re: Regex,
}

/// Rules that fail to compile are logged and skipped rather than failing the whole run.
pub fn compile(rules: Vec<Rule>) -> Vec<Compiled> {
    rules
        .into_iter()
        .filter_map(|rule| match RegexBuilder::new(&rule.pattern).case_insensitive(true).build() {
            Ok(re) => Some(Compiled { rule, re }),
            Err(e) => {
                warn!(rule_id = rule.id, pattern = %rule.pattern, error = %e, "skipping rule because its pattern does not compile");
                None
            }
        })
        .collect()
}

pub fn first_match<'a>(rules: &'a [Compiled], description: &str) -> Option<&'a Compiled> {
    rules.iter().find(|c| c.re.is_match(description))
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ApplyStats {
    pub assigned: usize,
    pub changed: usize,
    pub cleared: usize,
}

/// Re-run every rule over transactions that aren't categorised by hand.
#[instrument(skip(db), fields(peer = "sqlite"), ret, err)]
pub fn apply(db: &Db) -> Result<ApplyStats> {
    let rules = compile(db.rules()?);
    let mut stats = ApplyStats::default();
    let tx = db.conn.unchecked_transaction()?;
    for t in db.all_transactions()? {
        if t.category_source.as_deref() == Some("manual") {
            continue;
        }
        let want = first_match(&rules, &t.match_text()).map(|c| c.rule.category_id);
        if want == t.category_id {
            continue;
        }
        match (t.category_id, want) {
            (None, Some(_)) => stats.assigned += 1,
            (Some(_), Some(_)) => stats.changed += 1,
            (Some(_), None) => stats.cleared += 1,
            (None, None) => {}
        }
        debug!(txn_id = t.id, description = %t.description, from = ?t.category_id, to = ?want,
            "rule result differs from stored category, updating");
        db.set_category(t.id, want, "rule")?;
    }
    tx.commit()?;
    Ok(stats)
}

/// Pattern offered when saving a rule from a hand-categorised transaction: the leading words of
/// the payee (or description, when there's no payee) up to the first one with a digit or reference-like punctuation, escaped.
/// "AMAZON MKTPLACE PMTS AMZN.COM/BILL" → "AMAZON MKTPLACE PMTS"; "SQ *BLUE BOTTLE 0423" → "SQ \*BLUE BOTTLE".
pub fn suggest_pattern_for(t: &Txn) -> String {
    suggest_pattern(t.payee.as_deref().unwrap_or(&t.description))
}

pub fn suggest_pattern(description: &str) -> String {
    let words: Vec<&str> = description
        .split_whitespace()
        .take_while(|w| {
            !w.chars()
                .any(|c| c.is_ascii_digit() || c == '#' || c == '/')
        })
        .take(3)
        .collect();
    let base = if words.is_empty() {
        description.split_whitespace().next().unwrap_or("")
    } else {
        &words.join(" ")
    };
    regex::escape(base)
}

#[derive(Debug, Default, Clone, Copy)]
pub struct TransferStats {
    pub pairs: usize,
}

/// Pair opposite amounts across different accounts. Each transaction pairs at most once, with
/// the closest-in-time candidate.
#[instrument(skip(db), fields(peer = "sqlite"), ret, err)]
pub fn detect_transfers(db: &Db) -> Result<TransferStats> {
    let all = db.all_transactions()?;
    let candidates: Vec<&Txn> = all
        .iter()
        .filter(|t| !t.transfer && t.transfer_source.is_none())
        .collect();
    let window = TRANSFER_WINDOW_DAYS * 86_400;
    let mut used = vec![false; candidates.len()];
    let mut stats = TransferStats::default();
    let tx = db.conn.unchecked_transaction()?;
    for i in 0..candidates.len() {
        let out = candidates[i];
        if used[i] || out.amount_cents >= 0 {
            continue;
        }
        let best = (0..candidates.len())
            .filter(|&j| !used[j] && j != i)
            .filter(|&j| {
                let inn = candidates[j];
                inn.account_id != out.account_id
                    && inn.amount_cents == -out.amount_cents
                    && (inn.posted - out.posted).abs() <= window
            })
            .min_by_key(|&j| (candidates[j].posted - out.posted).abs());
        if let Some(j) = best {
            let inn = candidates[j];
            used[i] = true;
            used[j] = true;
            info!(out_id = out.id, out_account = %out.account, in_id = inn.id, in_account = %inn.account,
                amount_cents = inn.amount_cents, days_apart = (inn.posted - out.posted).abs() / 86_400,
                "marking pair as transfer because amounts are opposite within the window");
            db.set_transfer(out.id, true, "auto")?;
            db.set_transfer(inn.id, true, "auto")?;
            stats.pairs += 1;
        }
    }
    tx.commit()?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::tests::nt;

    #[test]
    fn suggestion_stops_at_references() {
        assert_eq!(
            suggest_pattern("AMAZON MKTPLACE PMTS AMZN.COM/BILL WA"),
            "AMAZON MKTPLACE PMTS"
        );
        assert_eq!(suggest_pattern("SQ *BLUE BOTTLE 0423"), r"SQ \*BLUE BOTTLE");
        assert_eq!(suggest_pattern("#1234 THING"), r"\#1234");
    }

    fn setup() -> (Db, i64, i64) {
        let db = Db::open_in_memory().unwrap();
        let a = db
            .upsert_account("p", "c", "a", "Checking", "B", "USD", 0, 0)
            .unwrap();
        let b = db
            .upsert_account("p", "c", "b", "Card", "B", "USD", 0, 0)
            .unwrap();
        (db, a, b)
    }

    #[test]
    fn rules_respect_manual_and_order() {
        let (db, a, _) = setup();
        db.upsert_transaction(a, &nt("1", 100, -500, "SAFEWAY 123"), 0)
            .unwrap();
        db.upsert_transaction(a, &nt("2", 100, -900, "SAFEWAY FUEL"), 0)
            .unwrap();
        let cats = db.categories().unwrap();
        let groceries = cats
            .iter()
            .find(|c| c.name == "Expenses:Groceries")
            .unwrap()
            .id;
        let transport = cats
            .iter()
            .find(|c| c.name == "Expenses:Transport")
            .unwrap()
            .id;
        db.add_rule("safeway fuel", transport, 0).unwrap();
        db.add_rule("safeway", groceries, 0).unwrap();
        let s = apply(&db).unwrap();
        assert_eq!(s.assigned, 2);
        let by_remote = |db: &Db, d: &str| {
            db.all_transactions()
                .unwrap()
                .into_iter()
                .find(|t| t.description == d)
                .unwrap()
        };
        assert_eq!(by_remote(&db, "SAFEWAY FUEL").category_id, Some(transport));
        assert_eq!(by_remote(&db, "SAFEWAY 123").category_id, Some(groceries));
        // Hand-set wins over rules, even after re-running.
        let t = by_remote(&db, "SAFEWAY 123");
        db.set_category(t.id, Some(transport), "manual").unwrap();
        apply(&db).unwrap();
        assert_eq!(by_remote(&db, "SAFEWAY 123").category_id, Some(transport));
        // Deleting the fuel rule moves the rule-owned one to the next match.
        let fuel_rule = db.rules().unwrap()[0].id;
        db.delete_rule(fuel_rule).unwrap();
        let s = apply(&db).unwrap();
        assert_eq!(s.changed, 1);
        assert_eq!(by_remote(&db, "SAFEWAY FUEL").category_id, Some(groceries));
    }

    #[test]
    fn rules_match_payee_and_memo() {
        let (db, a, _) = setup();
        let t = crate::db::NewTxn {
            payee: Some("Grocery store"),
            memo: Some("LOCAL GROCER STORE #1133"),
            ..nt("1", 100, -550, "POS PURCHASE")
        };
        db.upsert_transaction(a, &t, 0).unwrap();
        let groceries = db
            .categories()
            .unwrap()
            .into_iter()
            .find(|c| c.name == "Expenses:Groceries")
            .unwrap()
            .id;
        db.add_rule("local grocer", groceries, 0).unwrap();
        assert_eq!(apply(&db).unwrap().assigned, 1);
        let stored = db.all_transactions().unwrap().remove(0);
        assert_eq!(suggest_pattern_for(&stored), "Grocery store");
    }

    #[test]
    fn transfers_pair_once_and_respect_manual() {
        let (db, a, b) = setup();
        let day = 86_400;
        db.upsert_transaction(a, &nt("out", 10 * day, -20_000, "PAYMENT TO CARD"), 0)
            .unwrap();
        db.upsert_transaction(b, &nt("in", 11 * day, 20_000, "PAYMENT THANK YOU"), 0)
            .unwrap();
        db.upsert_transaction(b, &nt("far", 30 * day, 20_000, "REFUND"), 0)
            .unwrap();
        db.upsert_transaction(a, &nt("same", 10 * day, 20_000, "SAME ACCOUNT"), 0)
            .unwrap();
        assert_eq!(detect_transfers(&db).unwrap().pairs, 1);
        let txns = db.all_transactions().unwrap();
        let flag = |d: &str| txns.iter().find(|t| t.description == d).unwrap().transfer;
        assert!(flag("PAYMENT TO CARD") && flag("PAYMENT THANK YOU"));
        assert!(!flag("REFUND") && !flag("SAME ACCOUNT"));
        // Unmarked by hand: stays unmarked.
        let id = txns
            .iter()
            .find(|t| t.description == "PAYMENT TO CARD")
            .unwrap()
            .id;
        db.set_transfer(id, false, "manual").unwrap();
        detect_transfers(&db).unwrap();
        let t = db
            .all_transactions()
            .unwrap()
            .into_iter()
            .find(|t| t.id == id)
            .unwrap();
        assert!(!t.transfer);
    }
}
