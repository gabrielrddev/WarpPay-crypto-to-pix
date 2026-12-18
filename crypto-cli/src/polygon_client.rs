//! Polygon interaction via alloy over Alchemy HTTP RPC.
//!
//! EIP-1559 transactions with an explicit nonce. Confirmations are tracked by HTTP polling.

use std::time::Duration;

use alloy::consensus::{transaction::SignerRecoverable, Transaction, TxEnvelope};
use alloy::eips::eip2718::Decodable2718;
use alloy::network::{EthereumWallet, TransactionBuilder};
use alloy::primitives::{Address, TxHash, U256};
use alloy::providers::{DynProvider, Provider, ProviderBuilder};
use alloy::rpc::client::RpcClient;
use alloy::rpc::types::{Filter, Log, TransactionRequest};
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use alloy::sol_types::{SolCall, SolEvent};
use alloy::transports::http::reqwest;
use anyhow::{anyhow, bail, ensure, Context, Result};

sol! {
    #[sol(rpc)]
    contract IERC20 {
        function balanceOf(address account) external view returns (uint256);
        function decimals() external view returns (uint8);
        function transfer(address to, uint256 amount) external returns (bool);
        event Transfer(address indexed from, address indexed to, uint256 value);
    }
}

/// A detected incoming USDT transfer to the watched address.
pub struct IncomingTransfer {
    pub tx_hash: TxHash,
    pub sender: Address,
    pub value: U256,
    pub block: u64,
}

pub struct TransferExpectation {
    pub sender: Address,
    pub recipient: Address,
    pub value: U256,
}

pub struct PolygonSettings {
    pub rpc_url: String,
    pub private_key: String,
    pub contract: Address,
    pub expected_chain_id: u64,
    pub http_timeout: Duration,
}

pub enum TxState {
    Pending,
    AwaitingConfirmations { confirmations: u64, block: u64 },
    Reverted { block: u64 },
    TransferMismatch { block: u64 },
    Mined { confirmations: u64, block: u64 },
}

pub struct PolygonClient {
    provider: DynProvider,
    wallet: EthereumWallet,
    from: Address,
    contract: Address,
    chain_id: u64,
}

/// A fully-built, gas-estimated transfer ready to broadcast. Holding this lets the caller
/// run the native-balance pre-check before committing to `send`.
pub struct PreparedTx {
    tx: TransactionRequest,
    gas_limit: u64,
    max_fee_per_gas: u128,
}

impl PreparedTx {
    /// Worst-case native (POL) cost of this tx = gas_limit * max_fee_per_gas.
    pub fn max_gas_cost(&self) -> U256 {
        U256::from(self.gas_limit) * U256::from(self.max_fee_per_gas)
    }
}

impl PolygonClient {
    /// Build a wallet-backed provider and check it talks to the expected chain, so a
    /// testnet setup can never send mainnet funds by mistake. The private key is only
    /// used to sign locally and is never logged.
    pub async fn connect(settings: &PolygonSettings) -> Result<Self> {
        const POLYGON_MAINNET: u64 = 137;
        const POLYGON_AMOY: u64 = 80002;
        const POLYGON_USDT0: &str = "0xc2132D05D31c914a87C6611C10748AEb04B58e8F";

        if settings.expected_chain_id == POLYGON_MAINNET
            && settings.contract
                != POLYGON_USDT0
                    .parse::<Address>()
                    .context("invalid Polygon USDT0 constant")?
        {
            bail!("USDT_CONTRACT_ADDRESS_POLYGON must be the Polygon mainnet USDT0 contract");
        }
        let signer: PrivateKeySigner = settings
            .private_key
            .parse()
            .context("WALLET_PRIVATE_KEY is not a valid private key")?;
        let from = signer.address();
        let wallet = EthereumWallet::from(signer);
        let url: reqwest::Url = settings
            .rpc_url
            .parse()
            .context("invalid ALCHEMY_RPC_URL_POLYGON")?;
        let local_mock = settings.expected_chain_id == POLYGON_AMOY
            && url.scheme() == "http"
            && url.host_str().is_some_and(|host| {
                host.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
            });
        if (url.scheme() != "https" && !local_mock)
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            bail!("ALCHEMY_RPC_URL_POLYGON must use HTTPS, except for a local Amoy mock");
        }
        let http = reqwest::Client::builder()
            .timeout(settings.http_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .context("failed to build the RPC HTTP client")?;
        let provider = ProviderBuilder::new()
            .connect_client(RpcClient::new_http_with_client(http, url))
            .erased();
        let chain_id = provider
            .get_chain_id()
            .await
            .context("failed to fetch chain id")?;
        if chain_id != settings.expected_chain_id {
            bail!(
                "RPC is on chain {chain_id} but POLYGON_CHAIN_ID is {}",
                settings.expected_chain_id
            );
        }
        let contract = settings.contract;
        Ok(Self {
            provider,
            wallet,
            from,
            contract,
            chain_id,
        })
    }

    /// Address of the configured wallet (used as the deposit/receive address for cash-out).
    pub fn address(&self) -> Address {
        self.from
    }

    pub async fn current_block(&self) -> Result<u64> {
        self.provider
            .get_block_number()
            .await
            .context("failed to fetch block number")
    }

    pub async fn block_time_ms(&self, block: u64) -> Result<i64> {
        let header = self
            .provider
            .get_block_by_number(block.into())
            .await
            .context("failed to fetch block time")?
            .context("block is missing")?;
        block_timestamp_ms(header.header.inner.timestamp)
    }

    /// Find an exact USDT deposit within a bounded block range.
    pub async fn find_incoming_transfer(
        &self,
        to: Address,
        expected_value: U256,
        from_block: u64,
        to_block: u64,
    ) -> Result<Option<IncomingTransfer>> {
        let filter = Filter::new()
            .address(self.contract)
            .event_signature(IERC20::Transfer::SIGNATURE_HASH)
            .topic2(to.into_word()) // indexed `to` is topic[2]
            .from_block(from_block)
            .to_block(to_block);
        let logs = self
            .provider
            .get_logs(&filter)
            .await
            .context("failed to fetch Transfer logs")?;
        for log in logs {
            if let Some(transfer) = decode_transfer(&log, self.contract, to, expected_value)? {
                return Ok(Some(IncomingTransfer {
                    tx_hash: log
                        .transaction_hash
                        .ok_or_else(|| anyhow!("log missing tx hash"))?,
                    sender: transfer.from,
                    value: transfer.value,
                    block: log
                        .block_number
                        .ok_or_else(|| anyhow!("log missing block number"))?,
                }));
            }
        }
        Ok(None)
    }

    /// On-chain token decimals (queried, not assumed, since the contract is configurable).
    pub async fn token_decimals(&self) -> Result<u8> {
        let token = IERC20::new(self.contract, &self.provider);
        token
            .decimals()
            .call()
            .await
            .context("failed to read token decimals")
    }

    pub async fn token_balance(&self) -> Result<U256> {
        let token = IERC20::new(self.contract, &self.provider);
        token
            .balanceOf(self.from)
            .call()
            .await
            .context("failed to read token balance")
    }

    pub async fn native_balance(&self) -> Result<U256> {
        self.provider
            .get_balance(self.from)
            .await
            .context("failed to read native (POL) balance")
    }

    /// Build a `transfer(to, amount)` with explicit nonce + EIP-1559 fees and estimate gas.
    /// Does NOT broadcast — pass the result to `send` after the native-balance check passes.
    pub async fn prepare_transfer(&self, to: Address, amount: U256) -> Result<PreparedTx> {
        let calldata = IERC20::transferCall { to, amount }.abi_encode();

        let nonce = self
            .provider
            .get_transaction_count(self.from)
            // Count transactions still in the mempool, so a send that timed out earlier
            // is never replaced by the next one.
            .pending()
            .await
            .context("failed to fetch nonce")?;
        let fees = self
            .provider
            .estimate_eip1559_fees()
            .await
            .context("failed to estimate EIP-1559 fees")?;

        let mut tx = TransactionRequest::default()
            .with_from(self.from)
            .with_to(self.contract)
            .with_input(calldata)
            .with_nonce(nonce)
            .with_chain_id(self.chain_id)
            .with_max_fee_per_gas(fees.max_fee_per_gas)
            .with_max_priority_fee_per_gas(fees.max_priority_fee_per_gas);

        let gas_limit = self
            .provider
            .estimate_gas(tx.clone())
            .await
            .context("failed to estimate gas")?;
        tx.set_gas_limit(gas_limit);

        Ok(PreparedTx {
            tx,
            gas_limit,
            max_fee_per_gas: fees.max_fee_per_gas,
        })
    }

    pub async fn sign_transfer(&self, prepared: PreparedTx) -> Result<TxEnvelope> {
        prepared
            .tx
            .build(&self.wallet)
            .await
            .context("failed to sign transaction")
    }

    pub async fn send(&self, signed: TxEnvelope) -> Result<TxHash> {
        let hash = *signed.tx_hash();
        let pending = self
            .provider
            .send_tx_envelope(signed)
            .await
            .map_err(|error| match error.as_error_resp() {
                Some(response) => anyhow!(
                    "Polygon RPC rejected transaction {hash} with code {}",
                    response.code
                ),
                None => anyhow!("Polygon RPC did not acknowledge transaction {hash}"),
            })?;
        Ok(*pending.tx_hash())
    }

    pub fn verify_signed_transfer(
        &self,
        raw: &[u8],
        hash: TxHash,
        expected: &TransferExpectation,
    ) -> Result<TxEnvelope> {
        let signed = TxEnvelope::decode_2718_exact(raw).context("decode saved transaction")?;
        let expected_data = IERC20::transferCall {
            to: expected.recipient,
            amount: expected.value,
        }
        .abi_encode();
        ensure!(
            *signed.tx_hash() == hash
                && signed.chain_id() == Some(self.chain_id)
                && signed.to() == Some(self.contract)
                && signed.value() == U256::ZERO
                && signed.input().as_ref() == expected_data,
            "signed transaction does not match this transfer"
        );
        ensure!(
            signed
                .recover_signer()
                .context("recover saved transfer signer")?
                == expected.sender,
            "signed transaction does not belong to the configured wallet"
        );
        Ok(signed)
    }

    pub async fn transaction_known(&self, tx_hash: TxHash) -> Result<bool> {
        Ok(self
            .provider
            .get_transaction_by_hash(tx_hash)
            .await
            .context("failed to look up transaction")?
            .is_some())
    }

    pub async fn transaction_state(
        &self,
        tx_hash: TxHash,
        expected: &TransferExpectation,
        required_confirmations: u64,
        deposit_expires_at: Option<i64>,
    ) -> Result<TxState> {
        let receipt = self
            .provider
            .get_transaction_receipt(tx_hash)
            .await
            .context("failed to fetch transaction receipt")?;
        let Some(receipt) = receipt else {
            return Ok(TxState::Pending);
        };
        if receipt.transaction_hash != tx_hash {
            bail!("RPC returned a receipt for a different transaction");
        }
        let block = receipt
            .block_number
            .ok_or_else(|| anyhow!("mined receipt is missing block_number"))?;
        let confirmations = self
            .current_block()
            .await?
            .checked_sub(block)
            .map_or(0, |depth| depth.saturating_add(1));
        if confirmations < required_confirmations {
            return Ok(TxState::AwaitingConfirmations {
                confirmations,
                block,
            });
        }
        let receipt_hash = receipt
            .block_hash
            .context("mined receipt is missing block_hash")?;
        let canonical = self
            .provider
            .get_block_by_number(block.into())
            .await
            .context("failed to fetch canonical block")?;
        let Some(canonical) = canonical.filter(|header| header.hash() == receipt_hash) else {
            return Ok(TxState::Pending);
        };
        if let Some(expires_at) = deposit_expires_at {
            if block_timestamp_ms(canonical.header.inner.timestamp)? >= expires_at {
                return Ok(TxState::TransferMismatch { block });
            }
        }
        if !receipt.status() {
            return Ok(TxState::Reverted { block });
        }
        for log in receipt.logs() {
            let transfer = decode_transfer(log, self.contract, expected.recipient, expected.value)?;
            if transfer.is_some_and(|transfer| transfer.from == expected.sender) {
                return Ok(TxState::Mined {
                    confirmations,
                    block,
                });
            }
        }
        Ok(TxState::TransferMismatch { block })
    }
}

fn block_timestamp_ms(timestamp: u64) -> Result<i64> {
    i64::try_from(timestamp)?
        .checked_mul(1_000)
        .context("block timestamp overflows milliseconds")
}

fn decode_transfer(
    log: &Log,
    contract: Address,
    recipient: Address,
    value: U256,
) -> Result<Option<IERC20::Transfer>> {
    if log.removed
        || log.address() != contract
        || log.topic0() != Some(&IERC20::Transfer::SIGNATURE_HASH)
    {
        return Ok(None);
    }
    let transfer = log
        .log_decode_validate::<IERC20::Transfer>()
        .context("invalid ERC-20 Transfer log")?
        .inner
        .data;
    Ok((transfer.to == recipient && transfer.value == value).then_some(transfer))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::eips::eip2718::Encodable2718;
    use alloy::primitives::{B256, U64};
    use alloy::rpc::types::{Block, TransactionReceipt};
    use alloy::transports::mock::Asserter;
    use serde_json::json;

    #[tokio::test]
    async fn restores_only_the_exact_saved_transfer() {
        let signer = PrivateKeySigner::from_bytes(&B256::repeat_byte(1)).expect("fixture signer");
        let sender = signer.address();
        let client = PolygonClient {
            provider: ProviderBuilder::new()
                .connect_mocked_client(Asserter::new())
                .erased(),
            wallet: EthereumWallet::from(signer),
            from: sender,
            contract: Address::repeat_byte(2),
            chain_id: 80002,
        };
        let mut expected = TransferExpectation {
            sender,
            recipient: Address::repeat_byte(3),
            value: U256::from(1234),
        };
        let input = IERC20::transferCall {
            to: expected.recipient,
            amount: expected.value,
        }
        .abi_encode();
        let tx = TransactionRequest::default()
            .with_from(sender)
            .with_to(client.contract)
            .with_input(input)
            .with_nonce(0)
            .with_chain_id(client.chain_id)
            .with_gas_limit(60_000)
            .with_max_fee_per_gas(100)
            .with_max_priority_fee_per_gas(10);
        let signed = tx
            .build(&client.wallet)
            .await
            .expect("sign fixture locally");
        let hash = *signed.tx_hash();
        let mut encoded = signed.encoded_2718();
        assert!(client
            .verify_signed_transfer(&encoded, hash, &expected)
            .is_ok());
        assert!(client
            .verify_signed_transfer(&encoded, B256::ZERO, &expected)
            .is_err());
        expected.value += U256::from(1);
        assert!(client
            .verify_signed_transfer(&encoded, hash, &expected)
            .is_err());
        expected.value -= U256::from(1);
        encoded.push(0);
        assert!(client
            .verify_signed_transfer(&encoded, hash, &expected)
            .is_err());
    }

    async fn check_mock_receipt(
        is_canonical: bool,
        expected_sender: Address,
        expires_at: i64,
    ) -> TxState {
        let contract = Address::repeat_byte(1);
        let sender = Address::repeat_byte(2);
        let recipient = Address::repeat_byte(3);
        let tx_hash = B256::repeat_byte(4);
        let block_hash = B256::repeat_byte(5);
        let amount = U256::from(1234);
        let block_number = 100;
        let asserter = Asserter::new();
        let receipt: TransactionReceipt = serde_json::from_value(json!({
            "type": "0x2", "status": "0x1", "cumulativeGasUsed": "0x1", "logsBloom": alloy::primitives::Bloom::ZERO,
            "transactionHash": tx_hash, "blockHash": block_hash, "blockNumber": U64::from(block_number),
            "from": sender, "to": contract, "gasUsed": "0x1", "effectiveGasPrice": "0x1",
            "logs": [Log { inner: alloy::primitives::Log { address: contract,
                data: IERC20::Transfer { from: sender, to: recipient, value: amount }.encode_log_data() }, ..Log::default() }],
        })).expect("fixture receipt must deserialize");
        asserter.push_success(&receipt);
        asserter.push_success(&U64::from(block_number + 4));
        let mut canonical: Block = Block::default();
        canonical.header.hash = if is_canonical {
            block_hash
        } else {
            B256::repeat_byte(6)
        };
        canonical.header.inner.number = block_number;
        canonical.header.inner.timestamp = 1;
        asserter.push_success(&canonical);
        let client = PolygonClient {
            provider: ProviderBuilder::new()
                .connect_mocked_client(asserter)
                .erased(),
            wallet: EthereumWallet::default(),
            from: sender,
            contract,
            chain_id: 80002,
        };
        let expected = TransferExpectation {
            sender: expected_sender,
            recipient,
            value: amount,
        };
        client
            .transaction_state(tx_hash, &expected, 5, Some(expires_at))
            .await
            .expect("mocked RPC calls must succeed")
    }

    #[tokio::test]
    async fn confirms_only_on_time_transfer_in_canonical_receipt() {
        let sender = Address::repeat_byte(2);
        assert!(matches!(
            check_mock_receipt(true, sender, 1001).await,
            TxState::Mined {
                confirmations: 5,
                ..
            }
        ));
        assert!(matches!(
            check_mock_receipt(false, sender, 1001).await,
            TxState::Pending
        ));
        assert!(matches!(
            check_mock_receipt(true, Address::repeat_byte(9), 1001).await,
            TxState::TransferMismatch { .. }
        ));
        assert!(matches!(
            check_mock_receipt(true, sender, 1000).await,
            TxState::TransferMismatch { .. }
        ));
    }
}
