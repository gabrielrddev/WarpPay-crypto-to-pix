use alloy::primitives::Address;
use anyhow::{ensure, Context, Result};

/// Callers may pass lowercase addresses without an EIP-55 checksum.
pub fn parse_evm_address(input: &str) -> Result<Address> {
    let address = input.parse::<Address>().context("invalid EVM address")?;
    ensure!(!address.is_zero(), "EVM address must be nonzero");
    Ok(address)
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
        assert!(parse_evm_address("0x0000000000000000000000000000000000000000").is_err());
    }
}
