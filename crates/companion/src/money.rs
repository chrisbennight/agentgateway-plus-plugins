//! Dollar amounts as whole numbers of nano-dollars (billionths of a US dollar).
//!
//! Costs of single requests are tiny (a few millionths of a dollar is common), so the ledger
//! counts in nano-dollars, whole numbers that add up exactly, instead of floating-point dollars,
//! which drift as they are added. A 64-bit count holds over 9 billion dollars.

/// Nano-dollars in one dollar.
pub const NANOS_PER_DOLLAR: i64 = 1_000_000_000;

/// The largest cost accepted from a provider: $10,000. No single model call costs anywhere near this, so a
/// larger reported cost is a fault, and it is refused rather than charged. The ceiling also keeps
/// running totals far from the limit of a 64-bit count: it takes over 900,000 requests at the
/// ceiling to reach it.
pub const MAX_COST_PER_REQUEST_NANOS: i64 = 10_000 * NANOS_PER_DOLLAR;

/// Why a cost could not be read.
#[derive(Debug, PartialEq, Eq)]
pub enum CostError {
    /// The text is not a plain non-negative decimal number such as `0.025`.
    NotADecimal,
    /// The amount is above [`MAX_COST_PER_REQUEST_NANOS`].
    TooLarge,
}

impl std::fmt::Display for CostError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotADecimal => formatter.write_str("the cost is not a non-negative decimal"),
            Self::TooLarge => formatter.write_str("the cost is above the per-request ceiling"),
        }
    }
}

impl std::error::Error for CostError {}

/// Reads a cost in dollars written as text, as agentgateway writes `agw.ai.usage.cost.total`
/// (for example `"0.025"`), into nano-dollars.
///
/// Digits beyond the ninth decimal place are rounded to the nearest nano-dollar, halves up, so a
/// cost computed in floating point such as `0.0010000000000000002` is charged as exactly $0.001.
/// Signs, exponents, and anything else are refused rather than guessed at, and so is a cost above
/// [`MAX_COST_PER_REQUEST_NANOS`]; a refused cost is never charged in part.
pub fn parse_dollars(text: &str) -> Result<i64, CostError> {
    parse_up_to(text, MAX_COST_PER_REQUEST_NANOS)
}

/// The largest budget limit: one billion dollars, far below the limit of a 64-bit count of
/// nano-dollars.
pub const MAX_LIMIT_NANOS: i64 = 1_000_000_000 * NANOS_PER_DOLLAR;

/// Reads a budget limit in dollars written as text, such as `"5.00"`, like [`parse_dollars`] but
/// up to [`MAX_LIMIT_NANOS`].
pub fn parse_limit(text: &str) -> Result<i64, CostError> {
    parse_up_to(text, MAX_LIMIT_NANOS)
}

fn parse_up_to(text: &str, ceiling: i64) -> Result<i64, CostError> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let all_digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    if (whole.is_empty() && fraction.is_empty()) || !all_digits(whole) || !all_digits(fraction) {
        return Err(CostError::NotADecimal);
    }
    let mut nanos: i64 = 0;
    for byte in whole.bytes() {
        nanos = nanos
            .checked_mul(10)
            .and_then(|value| value.checked_add(i64::from(byte - b'0')))
            .ok_or(CostError::TooLarge)?;
    }
    nanos = nanos
        .checked_mul(NANOS_PER_DOLLAR)
        .ok_or(CostError::TooLarge)?;
    let mut fraction_nanos: i64 = 0;
    let mut digits = fraction.bytes();
    for _ in 0..9 {
        let digit = digits.next().map_or(0, |byte| i64::from(byte - b'0'));
        fraction_nanos = fraction_nanos * 10 + digit;
    }
    if digits.next().is_some_and(|byte| byte >= b'5') {
        fraction_nanos += 1;
    }
    nanos
        .checked_add(fraction_nanos)
        .filter(|total| *total <= ceiling)
        .ok_or(CostError::TooLarge)
}

/// Writes nano-dollars as dollars with at least two decimal places, for example `$0.05` or
/// `$0.000068`.
pub fn format_dollars(nanos: i64) -> String {
    let sign = if nanos < 0 { "-" } else { "" };
    let magnitude = nanos.unsigned_abs();
    let whole = magnitude / NANOS_PER_DOLLAR.unsigned_abs();
    let fraction = format!("{:09}", magnitude % NANOS_PER_DOLLAR.unsigned_abs());
    let trimmed = fraction.trim_end_matches('0');
    let fraction = if trimmed.len() < 2 {
        &fraction[..2]
    } else {
        trimmed
    };
    format!("{sign}${whole}.{fraction}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_plain_decimals_exactly() {
        assert_eq!(parse_dollars("0.025"), Ok(25_000_000));
        assert_eq!(parse_dollars("0.000068"), Ok(68_000));
        assert_eq!(parse_dollars("1"), Ok(NANOS_PER_DOLLAR));
        assert_eq!(parse_dollars("12.5"), Ok(12_500_000_000));
        assert_eq!(parse_dollars(".5"), Ok(500_000_000));
        assert_eq!(parse_dollars("3."), Ok(3 * NANOS_PER_DOLLAR));
        assert_eq!(parse_dollars("0"), Ok(0));
    }

    #[test]
    fn rounds_digits_beyond_nano_dollars_to_the_nearest() {
        assert_eq!(parse_dollars("0.0010000000000000002"), Ok(1_000_000));
        assert_eq!(parse_dollars("0.0009999999999999998"), Ok(1_000_000));
        assert_eq!(parse_dollars("0.0000000005"), Ok(1));
        assert_eq!(parse_dollars("0.0000000004999"), Ok(0));
    }

    #[test]
    fn refuses_anything_but_a_plain_non_negative_decimal() {
        for text in ["", ".", "-0.1", "+1", "1e-6", "0.1.2", " 1", "NaN", "1,5"] {
            assert_eq!(parse_dollars(text), Err(CostError::NotADecimal), "{text:?}");
        }
        assert_eq!(parse_dollars("9223372037"), Err(CostError::TooLarge));
        assert_eq!(parse_dollars("10000"), Ok(MAX_COST_PER_REQUEST_NANOS));
        assert_eq!(parse_dollars("10000.000000001"), Err(CostError::TooLarge));
        assert_eq!(
            parse_dollars("10000.0000000004"),
            Ok(MAX_COST_PER_REQUEST_NANOS)
        );
        assert_eq!(
            parse_dollars("99999999999999999999999"),
            Err(CostError::TooLarge)
        );
    }

    #[test]
    fn budget_limits_may_exceed_the_per_request_ceiling_up_to_a_billion() {
        assert_eq!(parse_limit("25000.50"), Ok(25_000_500_000_000));
        assert_eq!(parse_limit("1000000000"), Ok(MAX_LIMIT_NANOS));
        assert_eq!(parse_limit("1000000000.01"), Err(CostError::TooLarge));
        assert_eq!(parse_limit("-5"), Err(CostError::NotADecimal));
    }

    #[test]
    fn writes_dollars_readably() {
        assert_eq!(format_dollars(50_000_000), "$0.05");
        assert_eq!(format_dollars(68_000), "$0.000068");
        assert_eq!(format_dollars(5 * NANOS_PER_DOLLAR), "$5.00");
        assert_eq!(format_dollars(1), "$0.000000001");
        assert_eq!(format_dollars(-1_500_000_000), "-$1.50");
    }
}
