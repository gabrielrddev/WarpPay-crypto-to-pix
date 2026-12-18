//! Polygon interaction via alloy over Alchemy HTTP RPC.
//!
//! EIP-1559 transactions with an explicit nonce. Confirmations are tracked by HTTP polling.

use std::time::Duration;

use alloy::network::{EthereumWallet, TransactionBuilder};
use alloy::primitives::{Address, TxHash, U256};
use alloy::providers::{DynProvider, Provider, ProviderBuilder};
use alloy::rpc::client::RpcClient;
use alloy::rpc::types::{Filter, TransactionRequest};
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use alloy::sol_types::{SolCall, SolEvent};
use alloy::transports::http::reqwest;
use anyhow::{anyhow, bail, Context, Result};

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
    pub value: U256,
    pub block: u64,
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
    Reverted { block: u64 },
    Mined { confirmations: u64, block: u64 },
}

pub struct PolygonClient {
    provider: DynProvider,
    from: Address,
    contract: Address,
    chain_id: u64,
}

/// A fully-built, gas-estimated transfer ready to broadcast. Holding this lets the caller
/// run the native-balance pre-check before committing to `send`.
pub struct PreparedTx {
    tx: TransactionRequest,
    pub nonce: u64,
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
        let signer: PrivateKeySigner = settings
            .private_key
            .parse()
            .context("WALLET_PRIVATE_KEY is not a valid private key")?;
        let from = signer.address();
        let wallet = EthereumWallet::from(signer);
        let url = settings
            .rpc_url
            .parse()
            .context("invalid ALCHEMY_RPC_URL_POLYGON")?;
        let http = reqwest::Client::builder()
            .timeout(settings.http_timeout)
            .build()
            .context("failed to build the RPC HTTP client")?;
        let provider = ProviderBuilder::new()
            .wallet(wallet)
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

    /// Find a USDT `Transfer` to `to` of exactly `expected_value`, from `from_block` on.
    ///
    /// Exact match on purpose: the backend gives every open order a different amount, so
    /// a deposit can only ever settle the order it was meant for.
    // ponytail: one shared deposit address + unique amounts; a dedicated address per order
    // would remove the "send exactly this amount" requirement.
    pub async fn find_incoming_transfer(
        &self,
        to: Address,
        expected_value: U256,
        from_block: u64,
    ) -> Result<Option<IncomingTransfer>> {
        let filter = Filter::new()
            .address(self.contract)
            .event_signature(IERC20::Transfer::SIGNATURE_HASH)
            .topic2(to.into_word()) // indexed `to` is topic[2]
            .from_block(from_block);
        let logs = self
            .provider
            .get_logs(&filter)
            .await
            .context("failed to fetch Transfer logs")?;
        for log in logs {
            let decoded = match log.log_decode::<IERC20::Transfer>() {
                Ok(decoded) => decoded,
                Err(e) => {
                    tracing::warn!(error = %e, tx_hash = ?log.transaction_hash, "skipping undecodable Transfer log");
                    continue;
                }
            };
            if decoded.inner.data.value == expected_value {
                return Ok(Some(IncomingTransfer {
                    tx_hash: log
                        .transaction_hash
                        .ok_or_else(|| anyhow!("log missing tx hash"))?,
                    value: decoded.inner.data.value,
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
            nonce,
            gas_limit,
            max_fee_per_gas: fees.max_fee_per_gas,
        })
    }

    /// Sign locally (via the wallet filler) and broadcast. Returns the mempool tx hash.
    pub async fn send(&self, prepared: PreparedTx) -> Result<TxHash> {
        let pending = self
            .provider
            .send_transaction(prepared.tx)
            .await
            .context("failed to broadcast transaction")?;
        Ok(*pending.tx_hash())
    }

    /// One confirmation poll. Confirmations = tip - mined_block + 1.
    // ponytail: HTTP polling; swap to Alchemy WS subscription if detection latency matters.
    pub async fn transaction_state(&self, tx_hash: TxHash) -> Result<TxState> {
        let receipt = self
            .provider
            .get_transaction_receipt(tx_hash)
            .await
            .context("failed to fetch transaction receipt")?;
        let Some(receipt) = receipt else {
            return Ok(TxState::Pending);
        };
        let block = receipt
            .block_number
            .ok_or_else(|| anyhow!("mined receipt is missing block_number"))?;
        // A reverted transfer is mined but moved no tokens.
        if !receipt.status() {
            return Ok(TxState::Reverted { block });
        }
        let tip = self
            .provider
            .get_block_number()
            .await
            .context("failed to fetch block number")?;
        let confirmations = tip.saturating_sub(block) + 1;
        Ok(TxState::Mined {
            confirmations,
            block,
        })
    }
}
