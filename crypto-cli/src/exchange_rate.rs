//! BRL/USDT exchange rate and the BRL -> USDT conversion, in exact integer math.
//!
//! A rate is kept as the decimal text the source sent ("5.45" -> 545 / 10^2), never as
//! a float, so the amount we send on-chain is exactly reproducible from the event log.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use serde_json::value::RawValue;

const CENTS_PER_REAL: u128 = 100;
const MAX_RATE_DECIMALS: usize = 18;

/// How many BRL one USDT costs, stored exactly as `digits / 10^scale`. Always positive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rate {
    digits: u128,
    scale: u32,
}

impl FromStr for Rate {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
        let is_plain_decimal = !whole.is_empty()
            && !text.ends_with('.')
            && whole.bytes().all(|b| b.is_ascii_digit())
            && fraction.bytes().all(|b| b.is_ascii_digit());
        if !is_plain_decimal {
            bail!("exchange rate must be a plain decimal like 5.45, got {text:?}");
        }
        if fraction.len() > MAX_RATE_DECIMALS {
            bail!("exchange rate has more than {MAX_RATE_DECIMALS} decimal places: {text:?}");
        }
        let digits: u128 = format!("{whole}{fraction}")
            .parse()
            .with_context(|| format!("exchange rate is too large: {text:?}"))?;
        if digits == 0 {
            bail!("exchange rate must be positive, got {text:?}");
        }
        let scale = u32::try_from(fraction.len()).expect("bounded by MAX_RATE_DECIMALS");
        Ok(Rate { digits, scale })
    }
}

impl fmt::Display for Rate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scale = self.scale as usize;
        if scale == 0 {
            return write!(f, "{}", self.digits);
        }
        let padded = format!("{:0>width$}", self.digits, width = scale + 1);
        let (whole, fraction) = padded.split_at(padded.len() - scale);
        write!(f, "{whole}.{fraction}")
    }
}

/// Convert BRL centavos into the token's smallest unit:
///
///   units = amount_brl_cents * 10^decimals / (100 * rate)
///
/// rounded half up at the smallest unit (one millionth of a USDT).
pub fn brl_cents_to_token_units(amount_brl_cents: u64, rate: Rate, decimals: u8) -> Result<u128> {
    let too_large = || anyhow!("amount of {amount_brl_cents} centavos is too large to convert");
    let unit_scale = 10u128
        .checked_pow(u32::from(decimals) + rate.scale)
        .ok_or_else(too_large)?;
    let numerator = u128::from(amount_brl_cents)
        .checked_mul(unit_scale)
        .ok_or_else(too_large)?;
    let denominator = rate
        .digits
        .checked_mul(CENTS_PER_REAL)
        .ok_or_else(too_large)?;

    // (2n + d) / 2d == round_half_up(n / d)
    let doubled_numerator = numerator.checked_mul(2).ok_or_else(too_large)?;
    let rounded = doubled_numerator
        .checked_add(denominator)
        .ok_or_else(too_large)?
        / denominator.checked_mul(2).ok_or_else(too_large)?;
    Ok(rounded)
}

/// Live USDT price in BRL from CoinGecko's public API.
pub struct CoinGeckoRateProvider {
    http: reqwest::Client,
    url: reqwest::Url,
}

const MAX_RATE_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Deserialize)]
struct CoinGeckoResponse<'a> {
    #[serde(borrow)]
    tether: CoinGeckoPrice<'a>,
}

#[derive(Deserialize)]
struct CoinGeckoPrice<'a> {
    // Raw JSON text, so the price is never parsed through a float.
    #[serde(borrow)]
    brl: &'a RawValue,
}

impl CoinGeckoRateProvider {
    pub fn new(url: String, timeout: Duration) -> Result<Self> {
        let url = reqwest::Url::parse(&url).context("invalid COINGECKO_RATE_URL")?;
        if url.scheme() != "https"
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            bail!("COINGECKO_RATE_URL must use HTTPS without user information or a fragment");
        }
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("failed to build the CoinGecko HTTP client")?;
        Ok(Self { http, url })
    }

    /// Expects `{ "tether": { "brl": <price> } }`, which is already BRL per USDT.
    pub async fn fetch_rate(&self) -> Result<Rate> {
        let mut response = self
            .http
            .get(self.url.clone())
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("CoinGecko request failed")?
            .error_for_status()
            .map_err(reqwest::Error::without_url)
            .context("CoinGecko returned an HTTP error")?;
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)
            .context("read CoinGecko response")?
        {
            if chunk.len() > MAX_RATE_RESPONSE_BYTES - body.len() {
                bail!("CoinGecko rate response exceeds its size limit");
            }
            body.extend_from_slice(&chunk);
        }
        parse_coingecko_rate(std::str::from_utf8(&body).context("CoinGecko response is not UTF-8")?)
    }
}

fn parse_coingecko_rate(body: &str) -> Result<Rate> {
    let response: CoinGeckoResponse =
        serde_json::from_str(body).context("unexpected CoinGecko response structure")?;
    response
        .tether
        .brl
        .get()
        .parse()
        .map_err(|_| anyhow!("CoinGecko returned an invalid BRL price"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rate(text: &str) -> Rate {
        text.parse().unwrap()
    }

    #[test]
    fn converts_brl_to_usdt_six_decimals() {
        // R$100.00 at 5.45 -> 18.3486238... USDT -> 18_348_624 units.
        assert_eq!(
            brl_cents_to_token_units(10_000, rate("5.45"), 6).unwrap(),
            18_348_624
        );
    }

    #[test]
    fn exact_division_is_exact() {
        assert_eq!(
            brl_cents_to_token_units(1_000, rate("2"), 6).unwrap(),
            5_000_000
        );
    }

    #[test]
    fn rounds_half_up_at_the_smallest_unit() {
        // With 3 decimals, 1 / 2 / 3 centavos at 8 BRL/USDT are 1.25 / 2.5 / 3.75 units.
        assert_eq!(brl_cents_to_token_units(1, rate("8"), 3).unwrap(), 1);
        assert_eq!(brl_cents_to_token_units(3, rate("8"), 3).unwrap(), 4);
        assert_eq!(brl_cents_to_token_units(2, rate("8"), 3).unwrap(), 3);
    }

    #[test]
    fn zero_amount_is_zero() {
        assert_eq!(brl_cents_to_token_units(0, rate("5.45"), 6).unwrap(), 0);
    }

    #[test]
    fn overflow_is_an_error_not_a_panic() {
        assert!(brl_cents_to_token_units(u64::MAX, rate("0.000000000000000001"), 18).is_err());
    }

    #[test]
    fn parses_and_prints_rates_exactly() {
        assert_eq!(rate("5.45").to_string(), "5.45");
        assert_eq!(rate("0.05").to_string(), "0.05");
        assert_eq!(rate("6").to_string(), "6");
        assert_eq!(rate("5.4500").to_string(), "5.4500");
    }

    #[test]
    fn rejects_bad_rates() {
        for bad in [
            "0", "0.00", "-1", "", ".5", "5.", "1e3", "abc", "5,45", "NaN",
        ] {
            assert!(bad.parse::<Rate>().is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn reads_coingecko_price_without_floats() {
        let parsed = parse_coingecko_rate(r#"{"tether":{"brl":5.4512345678901234}}"#).unwrap();
        assert_eq!(parsed.to_string(), "5.4512345678901234");
        assert!(parse_coingecko_rate(r#"{"tether":{}}"#).is_err());
        assert!(parse_coingecko_rate(r#"{"tether":{"brl":null}}"#).is_err());
    }
}
