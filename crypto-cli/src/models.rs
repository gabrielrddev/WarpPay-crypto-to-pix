//! Small typed helpers shared across crypto-cli.

use alloy::primitives::Address;
use anyhow::{Context, Result};

/// Parse and validate an EVM address (`0x` + 40 hex chars).
///
/// Accepts any correctly-formed address regardless of checksum casing, since calling
/// backends commonly send all-lowercase addresses. Malformed length/hex is rejected.
pub fn parse_evm_address(input: &str) -> Result<Address> {
    input
        .parse::<Address>()
        .with_context(|| format!("invalid EVM address: {input}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_addresses() {
        assert!(parse_evm_address("0x52908400098527886E0F7030069857D2E4169EE7").is_ok());
        assert!(parse_evm_address("0xde0b295669a9fd93d5f28d9ec85e40f4cb697bae").is_ok());
    }

    #[test]
    fn rejects_malformed_addresses() {
        assert!(parse_evm_address("0x123").is_err());
        assert!(parse_evm_address("not-an-address").is_err());
        assert!(parse_evm_address("0xZZ0b295669a9fd93d5f28d9ec85e40f4cb697bae").is_err());
    }
}
