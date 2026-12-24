//! Money as integer cents. SimpleFIN sends amounts as decimal strings ("-33293.43"); they're
//! parsed digit by digit so no value ever passes through a float.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoneyError {
    pub input: String,
    pub reason: &'static str,
}

impl fmt::Display for MoneyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid amount {:?}: {}", self.input, self.reason)
    }
}

impl std::error::Error for MoneyError {}

/// Parse a decimal string into cents. Digits past the second decimal place are rounded half
/// away from zero, so "1.005" is 101 and "-1.005" is -101.
pub fn parse_cents(input: &str) -> Result<i64, MoneyError> {
    let err = |reason| MoneyError {
        input: input.to_string(),
        reason,
    };
    let s = input.trim();
    let (negative, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        Some(_) => (false, s),
        None => return Err(err("empty")),
    };
    let (whole, frac) = match digits.split_once('.') {
        Some((w, f)) => (w, f),
        None => (digits, ""),
    };
    if whole.is_empty() && frac.is_empty() {
        return Err(err("no digits"));
    }
    if !whole
        .bytes()
        .chain(frac.bytes())
        .all(|b| b.is_ascii_digit())
    {
        return Err(err("non-digit character"));
    }
    let whole_val: i64 = if whole.is_empty() {
        0
    } else {
        whole.parse().map_err(|_| err("whole part out of range"))?
    };
    let fb = frac.as_bytes();
    let digit = |i: usize| fb.get(i).map(|b| i64::from(b - b'0')).unwrap_or(0);
    let mut cents = digit(0) * 10 + digit(1);
    if digit(2) >= 5 {
        cents += 1;
    }
    let total = whole_val
        .checked_mul(100)
        .and_then(|v| v.checked_add(cents))
        .ok_or_else(|| err("out of range"))?;
    Ok(if negative { -total } else { total })
}

/// "1,234.56" with a leading "-" for negatives. No currency symbol: columns are labelled.
pub fn format_cents(cents: i64) -> String {
    let sign = if cents < 0 { "-" } else { "" };
    let abs = cents.unsigned_abs();
    let whole = (abs / 100).to_string();
    let mut grouped = String::with_capacity(whole.len() + whole.len() / 3);
    for (i, ch) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    format!("{sign}{grouped}.{:02}", abs % 100)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_spec_examples() {
        assert_eq!(parse_cents("-33293.43"), Ok(-3_329_343));
        assert_eq!(parse_cents("100"), Ok(10_000));
        assert_eq!(parse_cents("1.5"), Ok(150));
        assert_eq!(parse_cents("+0.07"), Ok(7));
        assert_eq!(parse_cents(".99"), Ok(99));
        assert_eq!(parse_cents(" 12.00 "), Ok(1_200));
    }

    #[test]
    fn rounds_extra_places_half_away_from_zero() {
        assert_eq!(parse_cents("1.005"), Ok(101));
        assert_eq!(parse_cents("1.004"), Ok(100));
        assert_eq!(parse_cents("-1.005"), Ok(-101));
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_cents("").is_err());
        assert!(parse_cents("-").is_err());
        assert!(parse_cents("1,000.00").is_err());
        assert!(parse_cents("1e5").is_err());
        assert!(parse_cents("99999999999999999999").is_err());
    }

    #[test]
    fn formats_with_grouping() {
        assert_eq!(format_cents(0), "0.00");
        assert_eq!(format_cents(5), "0.05");
        assert_eq!(format_cents(-3_329_343), "-33,293.43");
        assert_eq!(format_cents(123_456_789), "1,234,567.89");
        assert_eq!(format_cents(100_000), "1,000.00");
    }
}
