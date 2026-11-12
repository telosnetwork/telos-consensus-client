use crate::{block::ProcessingEVMBlock, types::evm_types::PrintedReceipt};
use alloy_consensus::Header;
use alloy_primitives::{Address, Bloom, Bytes, Log, B256};
use alloy_rpc_types_engine::ExecutionPayloadV1;
use eyre::{eyre, Context, Result};
use reqwest::{header::CONTENT_LENGTH, redirect::Policy, Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeMap, net::IpAddr, time::Duration};
use tracing::info;

const JSONRPC: &str = "2.0";
const NORMALIZATION_SCHEMA: &str = "telos-receipt-normalization/v1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptGasNormalization {
    pub transaction_hash: B256,
    pub transaction_index: u64,
    pub ship_transaction_gas_used: u64,
    pub canonical_transaction_gas_used: u64,
    pub refund_delta: u64,
    pub ship_cumulative_gas_used: u64,
    pub canonical_cumulative_gas_used: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptRecoveryEvidence {
    pub transaction_hash: B256,
    pub transaction_index: u64,
    pub canonical_block_hash: B256,
    pub canonical_transaction_gas_used: u64,
    pub canonical_cumulative_gas_used: u64,
    pub canonical_status: u8,
    pub canonical_log_count: usize,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptNormalizationEvidence {
    pub schema: String,
    pub evm_block_number: u32,
    pub native_block_number: u32,
    pub native_block_hash: String,
    pub canonical_block_hash: B256,
    pub reference_client_version: String,
    pub reference_transactions_matched: bool,
    pub transactions: Vec<ReceiptGasNormalization>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovered_receipts: Vec<ReceiptRecoveryEvidence>,
}

#[derive(Clone)]
pub struct CanonicalReceiptNormalizer {
    client: Client,
    endpoint: String,
    expected_client_version: String,
    max_response_bytes: usize,
    transport_retries: usize,
}

pub struct CanonicalizedBlock {
    witness: RpcBlockWitness,
    pub evidence: Option<ReceiptNormalizationEvidence>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RpcBlockWitness {
    hash: B256,
    parent_hash: B256,
    state_root: B256,
    transactions_root: B256,
    receipts_root: B256,
    logs_bloom: Bloom,
    number: String,
    gas_limit: String,
    gas_used: String,
    timestamp: String,
    extra_data: Bytes,
    transactions: Vec<B256>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RpcReceiptWitness {
    status: String,
    cumulative_gas_used: String,
    #[serde(rename = "type")]
    transaction_type: String,
    transaction_hash: B256,
    transaction_index: String,
    block_hash: B256,
    block_number: String,
    gas_used: String,
    contract_address: Option<Address>,
    logs: Vec<RpcLogWitness>,
}

#[derive(Debug, Deserialize)]
struct RpcLogWitness {
    address: Address,
    topics: Vec<B256>,
    data: Bytes,
}

#[derive(Debug, Deserialize)]
struct RpcEnvelope {
    jsonrpc: String,
    id: Value,
    #[serde(default)]
    result: Value,
    #[serde(default)]
    error: Option<Value>,
}

impl CanonicalReceiptNormalizer {
    pub fn new(
        endpoint: &str,
        expected_client_version: String,
        connect_timeout: Duration,
        request_timeout: Duration,
        max_response_bytes: usize,
    ) -> Result<Self> {
        if expected_client_version.is_empty() {
            return Err(eyre!(
                "canonical receipt reference client version cannot be empty"
            ));
        }
        if max_response_bytes == 0 {
            return Err(eyre!(
                "canonical receipt response-size limit cannot be zero"
            ));
        }

        let parsed =
            Url::parse(endpoint).wrap_err("canonical receipt endpoint is not a valid URL")?;
        if !matches!(parsed.scheme(), "http" | "https")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(eyre!(
                "canonical receipt endpoint must be HTTP(S) without credentials, query, or fragment"
            ));
        }
        let host = parsed
            .host_str()
            .ok_or_else(|| eyre!("canonical receipt endpoint has no host"))?;
        let loopback = host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<IpAddr>()
                .is_ok_and(|address| address.is_loopback());
        if parsed.scheme() == "http" && !loopback {
            return Err(eyre!(
                "plaintext canonical receipt RPC is allowed only on loopback"
            ));
        }

        let client = Client::builder()
            .connect_timeout(connect_timeout)
            .timeout(request_timeout)
            .redirect(Policy::none())
            .build()
            .wrap_err("failed to build canonical receipt RPC client")?;

        Ok(Self {
            client,
            endpoint: parsed.to_string(),
            expected_client_version,
            max_response_bytes,
            transport_retries: 2,
        })
    }

    pub async fn verify_chain(
        &self,
        expected_chain_id: u64,
        anchor_number: u64,
        anchor_hash: B256,
    ) -> Result<()> {
        let anchor = format!("0x{anchor_number:x}");
        let responses = self
            .rpc_batch(vec![
                rpc_request(1, "eth_chainId", json!([])),
                rpc_request(2, "web3_clientVersion", json!([])),
                rpc_request(3, "eth_getBlockByNumber", json!([anchor, false])),
            ])
            .await?;

        let chain_id: String = decode_result(&responses, 1, "eth_chainId")?;
        if parse_hex_u64("reference chain id", &chain_id)? != expected_chain_id {
            return Err(eyre!(
                "canonical receipt reference chain id {chain_id} does not match {expected_chain_id}"
            ));
        }
        let client_version: String = decode_result(&responses, 2, "web3_clientVersion")?;
        if client_version != self.expected_client_version {
            return Err(eyre!(
                "canonical receipt reference client {client_version:?} does not match configured {:?}",
                self.expected_client_version
            ));
        }
        let block: RpcBlockWitness = decode_result(&responses, 3, "anchor block")?;
        if parse_hex_u64("reference anchor number", &block.number)? != anchor_number
            || block.hash != anchor_hash
        {
            return Err(eyre!(
                "canonical receipt reference anchor {} ({}) does not match {} ({})",
                block.number,
                block.hash,
                anchor_number,
                anchor_hash
            ));
        }
        Ok(())
    }

    pub async fn recover_missing_printed_receipt(
        &self,
        evm_block_number: u32,
        transaction_hash: B256,
        transaction_index: usize,
    ) -> Result<(PrintedReceipt, ReceiptRecoveryEvidence)> {
        let block_tag = format!("0x{evm_block_number:x}");
        let responses = self
            .rpc_batch(vec![
                rpc_request(1, "eth_getBlockByNumber", json!([block_tag, false])),
                rpc_request(2, "eth_getTransactionReceipt", json!([transaction_hash])),
            ])
            .await?;
        let block: RpcBlockWitness = decode_result(&responses, 1, "receipt recovery block")?;
        let receipt: RpcReceiptWitness =
            decode_result(&responses, 2, "receipt recovery transaction receipt")?;

        let returned_block = parse_hex_u64("receipt recovery block number", &block.number)?;
        let receipt_block = parse_hex_u64(
            "receipt recovery receipt block number",
            &receipt.block_number,
        )?;
        let receipt_index = parse_hex_u64(
            "receipt recovery transaction index",
            &receipt.transaction_index,
        )?;
        let receipt_type = parse_hex_u64(
            "receipt recovery transaction type",
            &receipt.transaction_type,
        )?;
        let status = parse_hex_u64("receipt recovery status", &receipt.status)?;
        let transaction_gas = parse_hex_u64("receipt recovery transaction gas", &receipt.gas_used)?;
        let cumulative_gas = parse_hex_u64(
            "receipt recovery cumulative gas",
            &receipt.cumulative_gas_used,
        )?;
        let expected_index = u64::try_from(transaction_index)
            .wrap_err("receipt recovery transaction index exceeds u64")?;
        let printed_index = u16::try_from(transaction_index)
            .wrap_err("receipt recovery transaction index exceeds u16")?;
        let expected_transaction = block.transactions.get(transaction_index).ok_or_else(|| {
            eyre!(
                "canonical block {evm_block_number} has no transaction at index {transaction_index}"
            )
        })?;

        if returned_block != u64::from(evm_block_number)
            || receipt_block != u64::from(evm_block_number)
            || receipt_index != expected_index
            || receipt.transaction_hash != transaction_hash
            || *expected_transaction != transaction_hash
            || receipt.block_hash != block.hash
            || receipt_type != 0
            || !matches!(status, 0 | 1)
            || cumulative_gas < transaction_gas
        {
            return Err(eyre!(
                "canonical receipt recovery identity mismatch at transaction {transaction_index} in block {evm_block_number}"
            ));
        }

        let logs = receipt
            .logs
            .into_iter()
            .map(RpcLogWitness::into_log)
            .collect::<Result<Vec<_>>>()?;
        let log_count = logs.len();
        let gasused = format!("{transaction_gas:x}");
        let block_timestamp = parse_hex_u64("receipt recovery block timestamp", &block.timestamp)?;
        let createdaddr = receipt
            .contract_address
            .map(|address| format!("{address:x}"))
            .unwrap_or_default();
        let printed = PrintedReceipt {
            charged_gas: gasused.clone(),
            trx_index: printed_index,
            block: u64::from(evm_block_number),
            status: status as u8,
            epoch: block_timestamp,
            createdaddr,
            gasused,
            logs,
            output: String::new(),
            errors: None,
        };
        let evidence = ReceiptRecoveryEvidence {
            transaction_hash,
            transaction_index: expected_index,
            canonical_block_hash: block.hash,
            canonical_transaction_gas_used: transaction_gas,
            canonical_cumulative_gas_used: cumulative_gas,
            canonical_status: status as u8,
            canonical_log_count: log_count,
            reason: "missing-ship-console-receipt-marker".to_string(),
        };
        Ok((printed, evidence))
    }

    pub async fn normalize(
        &self,
        block: &mut ProcessingEVMBlock,
        parent_hash: B256,
        block_delta: u32,
    ) -> Result<Option<CanonicalizedBlock>> {
        if block.transactions.is_empty() {
            return Ok(None);
        }
        let evm_block_number = block.block_num.checked_sub(block_delta).ok_or_else(|| {
            eyre!(
                "native block {} is before EVM block delta {block_delta}",
                block.block_num
            )
        })?;
        let block_tag = format!("0x{evm_block_number:x}");
        let transaction_hashes = block
            .transactions
            .iter()
            .map(|(transaction, _)| *transaction.hash())
            .collect::<Vec<_>>();

        let mut requests = Vec::with_capacity(transaction_hashes.len() + 1);
        requests.push(rpc_request(
            1,
            "eth_getBlockByNumber",
            json!([block_tag, false]),
        ));
        for (index, hash) in transaction_hashes.iter().enumerate() {
            requests.push(rpc_request(
                receipt_request_id(index)?,
                "eth_getTransactionReceipt",
                json!([hash]),
            ));
        }
        let responses = self.rpc_batch(requests).await?;
        let witness: RpcBlockWitness = decode_result(&responses, 1, "reference block")?;

        if parse_hex_u64("reference block number", &witness.number)? != u64::from(evm_block_number)
        {
            return Err(eyre!(
                "canonical receipt reference returned block {} for requested {evm_block_number}",
                witness.number
            ));
        }
        if witness.parent_hash != parent_hash {
            return Err(eyre!(
                "canonical receipt reference parent {} does not match translated parent {} at block {evm_block_number}",
                witness.parent_hash,
                parent_hash
            ));
        }

        for recovery in &block.receipt_recoveries {
            let index = usize::try_from(recovery.transaction_index)
                .wrap_err("recovered receipt transaction index exceeds usize")?;
            if recovery.canonical_block_hash != witness.hash
                || transaction_hashes.get(index) != Some(&recovery.transaction_hash)
                || witness.transactions.get(index) != Some(&recovery.transaction_hash)
            {
                return Err(eyre!(
                    "recovered receipt evidence does not match canonical block {evm_block_number}"
                ));
            }
        }

        let reference_transactions_matched = witness.transactions == transaction_hashes;
        let mut canonical_cumulative = Vec::with_capacity(transaction_hashes.len());
        let mut gas_evidence = Vec::with_capacity(transaction_hashes.len());
        let mut previous_ship = 0;
        let mut previous_canonical = 0;
        let mut changed = !reference_transactions_matched || !block.receipt_recoveries.is_empty();

        for (index, ((transaction, translated_receipt), expected_hash)) in block
            .transactions
            .iter()
            .zip(&transaction_hashes)
            .enumerate()
        {
            let receipt: RpcReceiptWitness = decode_result(
                &responses,
                receipt_request_id(index)?,
                "reference transaction receipt",
            )?;
            let transaction_index = parse_hex_u64(
                "reference receipt transaction index",
                &receipt.transaction_index,
            )?;
            let receipt_block =
                parse_hex_u64("reference receipt block number", &receipt.block_number)?;
            let receipt_type = parse_hex_u64("reference receipt type", &receipt.transaction_type)?;
            let status = parse_hex_u64("reference receipt status", &receipt.status)?;
            let cumulative = parse_hex_u64(
                "reference receipt cumulative gas",
                &receipt.cumulative_gas_used,
            )?;
            let transaction_gas =
                parse_hex_u64("reference receipt transaction gas", &receipt.gas_used)?;

            if transaction.hash() != expected_hash
                || receipt.transaction_hash != *expected_hash
                || transaction_index != index as u64
                || receipt_block != u64::from(evm_block_number)
                || receipt.block_hash != witness.hash
                || receipt_type != 0
            {
                return Err(eyre!(
                    "canonical receipt identity mismatch at transaction {index} in block {evm_block_number}"
                ));
            }
            if !matches!(status, 0 | 1) || translated_receipt.receipt.success != (status == 1) {
                return Err(eyre!(
                    "canonical receipt status mismatch at transaction {index} in block {evm_block_number}"
                ));
            }
            let canonical_logs = receipt
                .logs
                .into_iter()
                .map(RpcLogWitness::into_log)
                .collect::<Result<Vec<_>>>()?;
            if translated_receipt.receipt.logs != canonical_logs {
                return Err(eyre!(
                    "canonical receipt logs mismatch at transaction {index} in block {evm_block_number}"
                ));
            }
            if cumulative < previous_canonical {
                return Err(eyre!(
                    "canonical cumulative gas decreased at transaction {index} in block {evm_block_number}"
                ));
            }
            let canonical_transaction_gas = cumulative - previous_canonical;
            if canonical_transaction_gas != transaction_gas {
                return Err(eyre!(
                    "canonical transaction gas {transaction_gas} does not match cumulative delta {canonical_transaction_gas} at transaction {index} in block {evm_block_number}"
                ));
            }

            let ship_cumulative = translated_receipt.receipt.cumulative_gas_used;
            if ship_cumulative < previous_ship {
                return Err(eyre!(
                    "SHiP cumulative gas decreased at transaction {index} in block {evm_block_number}"
                ));
            }
            let ship_transaction_gas = ship_cumulative - previous_ship;
            if canonical_transaction_gas > ship_transaction_gas {
                return Err(eyre!(
                    "canonical transaction gas {canonical_transaction_gas} exceeds authenticated SHiP gas {ship_transaction_gas} at transaction {index} in block {evm_block_number}"
                ));
            }
            let refund_delta = ship_transaction_gas - canonical_transaction_gas;
            changed |= refund_delta != 0;
            gas_evidence.push(ReceiptGasNormalization {
                transaction_hash: *expected_hash,
                transaction_index,
                ship_transaction_gas_used: ship_transaction_gas,
                canonical_transaction_gas_used: canonical_transaction_gas,
                refund_delta,
                ship_cumulative_gas_used: ship_cumulative,
                canonical_cumulative_gas_used: cumulative,
            });
            canonical_cumulative.push(cumulative);
            previous_ship = ship_cumulative;
            previous_canonical = cumulative;
        }

        let reference_block_gas = parse_hex_u64("reference block gas used", &witness.gas_used)?;
        if reference_block_gas != previous_canonical {
            return Err(eyre!(
                "reference block gas {reference_block_gas} does not match final receipt cumulative gas {previous_canonical} at block {evm_block_number}"
            ));
        }
        block.replace_cumulative_receipt_gas(&canonical_cumulative)?;

        let evidence = changed.then(|| ReceiptNormalizationEvidence {
            schema: NORMALIZATION_SCHEMA.to_string(),
            evm_block_number,
            native_block_number: block.block_num,
            native_block_hash: block.block_hash.as_string(),
            canonical_block_hash: witness.hash,
            reference_client_version: self.expected_client_version.clone(),
            reference_transactions_matched,
            transactions: gas_evidence,
            recovered_receipts: block.receipt_recoveries.clone(),
        });
        if let Some(evidence) = evidence.as_ref() {
            let normalized_transactions = evidence
                .transactions
                .iter()
                .filter(|transaction| transaction.refund_delta != 0)
                .count();
            let total_refund_delta = evidence
                .transactions
                .iter()
                .map(|transaction| transaction.refund_delta)
                .sum::<u64>();
            info!(
                evm_block_number = evidence.evm_block_number,
                native_block_number = evidence.native_block_number,
                canonical_block_hash = %evidence.canonical_block_hash,
                transactions = evidence.transactions.len(),
                normalized_transactions,
                recovered_receipts = evidence.recovered_receipts.len(),
                total_refund_delta,
                reference_transactions_matched = evidence.reference_transactions_matched,
                "Canonical receipt witness applied"
            );
        }
        Ok(Some(CanonicalizedBlock { witness, evidence }))
    }

    async fn rpc_batch(&self, requests: Vec<Value>) -> Result<BTreeMap<u64, Value>> {
        let mut attempt = 0;
        'request: loop {
            let result = self
                .client
                .post(&self.endpoint)
                .json(&requests)
                .send()
                .await;
            let mut response = match result {
                Ok(response) => response,
                Err(error)
                    if attempt < self.transport_retries
                        && (error.is_connect() || error.is_timeout() || error.is_body()) =>
                {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(100 * attempt as u64)).await;
                    continue;
                }
                Err(error) => return Err(error).wrap_err("canonical receipt RPC request failed"),
            };
            if !response.status().is_success() {
                return Err(eyre!(
                    "canonical receipt RPC returned HTTP status {}",
                    response.status()
                ));
            }
            if let Some(content_length) = response
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok())
            {
                if content_length > self.max_response_bytes as u64 {
                    return Err(eyre!(
                        "canonical receipt response is {content_length} bytes; limit is {}",
                        self.max_response_bytes
                    ));
                }
            }

            let mut bytes = Vec::new();
            loop {
                let chunk = match response.chunk().await {
                    Ok(chunk) => chunk,
                    Err(error)
                        if attempt < self.transport_retries
                            && (error.is_connect() || error.is_timeout() || error.is_body()) =>
                    {
                        attempt += 1;
                        tokio::time::sleep(Duration::from_millis(100 * attempt as u64)).await;
                        continue 'request;
                    }
                    Err(error) => {
                        return Err(error).wrap_err("canonical receipt response body failed")
                    }
                };
                let Some(chunk) = chunk else {
                    break;
                };
                if bytes.len().saturating_add(chunk.len()) > self.max_response_bytes {
                    return Err(eyre!(
                        "canonical receipt response exceeded {} bytes",
                        self.max_response_bytes
                    ));
                }
                bytes.extend_from_slice(&chunk);
            }
            return parse_rpc_responses(&bytes);
        }
    }
}

impl CanonicalizedBlock {
    pub fn validate_generated(&self, header: &Header, payload: &ExecutionPayloadV1) -> Result<()> {
        let witness = &self.witness;
        let expected_number = parse_hex_u64("reference block number", &witness.number)?;
        let expected_gas_limit = parse_hex_u64("reference block gas limit", &witness.gas_limit)?;
        let expected_gas_used = parse_hex_u64("reference block gas used", &witness.gas_used)?;
        let expected_timestamp = parse_hex_u64("reference block timestamp", &witness.timestamp)?;
        let expected_extra_data = canonical_reference_extra_data(&witness.extra_data)?;

        let matches = header.hash_slow() == witness.hash
            && payload.block_hash == witness.hash
            && header.parent_hash == witness.parent_hash
            && payload.parent_hash == witness.parent_hash
            && header.state_root == witness.state_root
            && payload.state_root == witness.state_root
            && header.transactions_root == witness.transactions_root
            && header.receipts_root == witness.receipts_root
            && payload.receipts_root == witness.receipts_root
            && header.logs_bloom == witness.logs_bloom
            && payload.logs_bloom == witness.logs_bloom
            && header.number == expected_number
            && payload.block_number == expected_number
            && header.gas_limit == u128::from(expected_gas_limit)
            && payload.gas_limit == expected_gas_limit
            && header.gas_used == u128::from(expected_gas_used)
            && payload.gas_used == expected_gas_used
            && header.timestamp == expected_timestamp
            && payload.timestamp == expected_timestamp
            && header.extra_data == expected_extra_data
            && payload.extra_data == expected_extra_data;
        if !matches {
            return Err(eyre!(
                "canonicalized translator header does not match reference block {} ({})",
                expected_number,
                witness.hash
            ));
        }
        Ok(())
    }
}

impl RpcLogWitness {
    fn into_log(self) -> Result<Log> {
        Log::new(self.address, self.topics, self.data)
            .ok_or_else(|| eyre!("reference receipt log contains more than four topics"))
    }
}

fn rpc_request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": JSONRPC, "id": id, "method": method, "params": params})
}

fn receipt_request_id(index: usize) -> Result<u64> {
    u64::try_from(index)
        .ok()
        .and_then(|index| index.checked_add(1_000))
        .ok_or_else(|| eyre!("transaction index exceeds canonical receipt request range"))
}

fn parse_rpc_responses(bytes: &[u8]) -> Result<BTreeMap<u64, Value>> {
    let envelopes: Vec<RpcEnvelope> = serde_json::from_slice(bytes)
        .wrap_err("canonical receipt RPC returned invalid JSON batch")?;
    let mut responses = BTreeMap::new();
    for envelope in envelopes {
        if envelope.jsonrpc != JSONRPC {
            return Err(eyre!(
                "canonical receipt RPC returned JSON-RPC version {:?}",
                envelope.jsonrpc
            ));
        }
        let id = envelope
            .id
            .as_u64()
            .ok_or_else(|| eyre!("canonical receipt RPC returned a non-numeric id"))?;
        if let Some(error) = envelope.error {
            return Err(eyre!("canonical receipt RPC request {id} failed: {error}"));
        }
        if envelope.result.is_null() {
            return Err(eyre!("canonical receipt RPC request {id} returned null"));
        }
        if responses.insert(id, envelope.result).is_some() {
            return Err(eyre!(
                "canonical receipt RPC returned duplicate response id {id}"
            ));
        }
    }
    Ok(responses)
}

fn decode_result<T: for<'de> Deserialize<'de>>(
    responses: &BTreeMap<u64, Value>,
    id: u64,
    label: &str,
) -> Result<T> {
    let value = responses
        .get(&id)
        .ok_or_else(|| eyre!("canonical receipt RPC omitted {label} response {id}"))?;
    serde_json::from_value(value.clone())
        .wrap_err_with(|| format!("canonical receipt RPC returned invalid {label}"))
}

fn parse_hex_u64(label: &str, encoded: &str) -> Result<u64> {
    let digits = encoded.strip_prefix("0x").unwrap_or(encoded);
    if digits.is_empty() {
        return Err(eyre!("{label} is empty"));
    }
    u64::from_str_radix(digits, 16).wrap_err_with(|| format!("{label} is not hexadecimal u64"))
}

fn canonical_reference_extra_data(extra_data: &Bytes) -> Result<Bytes> {
    if extra_data.len() == 34 && extra_data.starts_with(&[0, 0]) {
        return Ok(Bytes::copy_from_slice(&extra_data[2..]));
    }
    if extra_data.len() != 32 {
        return Err(eyre!(
            "reference block extraData has unsupported length {}",
            extra_data.len()
        ));
    }
    Ok(extra_data.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        block::{ProcessingEVMBlock, ProcessingEVMBlockArgs},
        transaction::{make_unique_vrs, TelosEVMTransaction},
        types::{
            evm_types::{PrintedReceipt, RawAction},
            ship_types::GetBlocksResultV0,
        },
    };
    use alloy_consensus::{SignableTransaction, TxEnvelope, TxLegacy};
    use alloy_primitives::{Address, TxKind, U256};
    use antelope::chain::{checksum::Checksum256, name::Name};
    use reth_primitives::ReceiptWithBloom;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    #[test]
    fn parses_batched_rpc_responses_by_id() {
        let responses = parse_rpc_responses(
            br#"[{"jsonrpc":"2.0","id":2,"result":"second"},{"jsonrpc":"2.0","id":1,"result":"first"}]"#,
        )
        .unwrap();
        assert_eq!(
            decode_result::<String>(&responses, 1, "first").unwrap(),
            "first"
        );
        assert_eq!(
            decode_result::<String>(&responses, 2, "second").unwrap(),
            "second"
        );
    }

    #[test]
    fn rejects_rpc_errors_nulls_and_duplicates() {
        assert!(parse_rpc_responses(
            br#"[{"jsonrpc":"2.0","id":1,"error":{"code":-1,"message":"failed"}}]"#,
        )
        .is_err());
        assert!(parse_rpc_responses(br#"[{"jsonrpc":"2.0","id":1,"result":null}]"#).is_err());
        assert!(parse_rpc_responses(
            br#"[{"jsonrpc":"2.0","id":1,"result":1},{"jsonrpc":"2.0","id":1,"result":1}]"#,
        )
        .is_err());
    }

    #[test]
    fn normalizes_only_the_proven_legacy_extra_data_shape() {
        let mut legacy = vec![0, 0];
        legacy.extend([7; 32]);
        assert_eq!(
            canonical_reference_extra_data(&Bytes::from(legacy))
                .unwrap()
                .len(),
            32
        );
        assert!(canonical_reference_extra_data(&Bytes::from(vec![0; 33])).is_err());
    }

    #[test]
    fn parses_known_refund_values() {
        assert_eq!(parse_hex_u64("SHiP gas", "0x1a8c8").unwrap(), 108_744);
        assert_eq!(parse_hex_u64("canonical gas", "0x16e30").unwrap(), 93_744);
        assert_eq!(108_744 - 93_744, 15_000);
    }

    fn synthetic_transaction(
        transaction_index: usize,
        transaction_gas: u64,
        previous_cumulative: u64,
        native_hash: Checksum256,
    ) -> (TelosEVMTransaction, ReceiptWithBloom) {
        let transaction = TxLegacy {
            chain_id: Some(40),
            nonce: transaction_index as u64,
            gas_price: 7,
            gas_limit: 200_000,
            to: TxKind::Call(Address::repeat_byte(0x44)),
            value: U256::ZERO,
            input: Default::default(),
        };
        let signature =
            make_unique_vrs(native_hash, Address::repeat_byte(0x55), transaction_index).unwrap();
        let transaction = TelosEVMTransaction {
            envelope: TxEnvelope::Legacy(transaction.into_signed(signature)),
            receipt: PrintedReceipt {
                status: 1,
                gasused: format!("{transaction_gas:x}"),
                ..Default::default()
            },
        };
        let receipt = transaction.receipt(previous_cumulative).unwrap();
        (transaction, receipt)
    }

    fn synthetic_block(native_hash: Checksum256, native_parent: Checksum256) -> ProcessingEVMBlock {
        ProcessingEVMBlock::new(ProcessingEVMBlockArgs {
            chain_id: 40,
            block_num: 1_036,
            block_hash: native_hash,
            prev_block_hash: Some(native_parent),
            lib_num: 1_036,
            lib_hash: native_hash,
            result: GetBlocksResultV0::default(),
            skip_events: false,
        })
    }

    #[tokio::test]
    async fn leaves_a_no_refund_receipt_unchanged_without_evidence() {
        let native_hash = Checksum256::from_hex(&"11".repeat(32)).unwrap();
        let native_parent = Checksum256::from_hex(&"22".repeat(32)).unwrap();
        let parent_hash = B256::repeat_byte(0x33);
        let canonical_block_hash = B256::repeat_byte(0x44);
        let mut block = synthetic_block(native_hash, native_parent);
        block
            .transactions
            .push(synthetic_transaction(0, 21_000, 0, native_hash));
        block.replace_cumulative_receipt_gas(&[21_000]).unwrap();
        let transaction_hash = *block.transactions[0].0.hash();

        let endpoint = serve_one_response(
            serde_json::to_vec(&json!([
                {
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": receipt_block_witness(
                        canonical_block_hash,
                        parent_hash,
                        1_000,
                        21_000,
                        vec![transaction_hash]
                    )
                },
                {
                    "jsonrpc": "2.0",
                    "id": 1000,
                    "result": receipt_witness(
                        canonical_block_hash,
                        transaction_hash,
                        1_000,
                        0,
                        21_000,
                        21_000
                    )
                }
            ]))
            .unwrap(),
        );
        let normalizer = test_normalizer(&endpoint);

        let normalized = normalizer
            .normalize(&mut block, parent_hash, 36)
            .await
            .unwrap()
            .unwrap();
        assert!(normalized.evidence.is_none());
        assert_eq!(block.transactions[0].1.receipt.cumulative_gas_used, 21_000);
    }

    #[tokio::test]
    async fn recovers_a_missing_console_receipt_only_for_exact_canonical_membership() {
        let native_hash = Checksum256::from_hex(&"31".repeat(32)).unwrap();
        let transaction = synthetic_transaction(0, 282_085, 0, native_hash).0;
        let transaction_hash = *transaction.hash();
        let canonical_block_hash = B256::repeat_byte(0x32);
        let parent_hash = B256::repeat_byte(0x33);
        let endpoint = serve_one_response(
            serde_json::to_vec(&json!([
                {
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": receipt_block_witness(
                        canonical_block_hash,
                        parent_hash,
                        225_000_011,
                        282_085,
                        vec![transaction_hash]
                    )
                },
                {
                    "jsonrpc": "2.0",
                    "id": 2,
                    "result": receipt_witness(
                        canonical_block_hash,
                        transaction_hash,
                        225_000_011,
                        0,
                        282_085,
                        282_085
                    )
                }
            ]))
            .unwrap(),
        );
        let normalizer = test_normalizer(&endpoint);

        let (receipt, evidence) = normalizer
            .recover_missing_printed_receipt(225_000_011, transaction_hash, 0)
            .await
            .unwrap();

        assert_eq!(receipt.status, 1);
        assert_eq!(receipt.gasused, "44de5");
        assert_eq!(receipt.trx_index, 0);
        assert_eq!(evidence.transaction_hash, transaction_hash);
        assert_eq!(evidence.canonical_block_hash, canonical_block_hash);
        assert_eq!(evidence.reason, "missing-ship-console-receipt-marker");
    }

    #[tokio::test]
    async fn normalizes_distinct_refunds_in_a_multi_transaction_block() {
        let native_hash = Checksum256::from_hex(&"55".repeat(32)).unwrap();
        let native_parent = Checksum256::from_hex(&"66".repeat(32)).unwrap();
        let parent_hash = B256::repeat_byte(0x77);
        let canonical_block_hash = B256::repeat_byte(0x88);
        let mut block = synthetic_block(native_hash, native_parent);
        block
            .transactions
            .push(synthetic_transaction(0, 50_000, 0, native_hash));
        block
            .transactions
            .push(synthetic_transaction(1, 80_000, 50_000, native_hash));
        block
            .replace_cumulative_receipt_gas(&[50_000, 130_000])
            .unwrap();
        let first_hash = *block.transactions[0].0.hash();
        let second_hash = *block.transactions[1].0.hash();

        let endpoint = serve_one_response(
            serde_json::to_vec(&json!([
                {
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": receipt_block_witness(
                        canonical_block_hash,
                        parent_hash,
                        1_000,
                        110_000,
                        vec![first_hash, second_hash]
                    )
                },
                {
                    "jsonrpc": "2.0",
                    "id": 1000,
                    "result": receipt_witness(
                        canonical_block_hash,
                        first_hash,
                        1_000,
                        0,
                        35_000,
                        35_000
                    )
                },
                {
                    "jsonrpc": "2.0",
                    "id": 1001,
                    "result": receipt_witness(
                        canonical_block_hash,
                        second_hash,
                        1_000,
                        1,
                        110_000,
                        75_000
                    )
                }
            ]))
            .unwrap(),
        );
        let normalizer = test_normalizer(&endpoint);

        let evidence = normalizer
            .normalize(&mut block, parent_hash, 36)
            .await
            .unwrap()
            .unwrap()
            .evidence
            .unwrap();
        assert_eq!(
            evidence
                .transactions
                .iter()
                .map(|transaction| transaction.refund_delta)
                .collect::<Vec<_>>(),
            vec![15_000, 5_000]
        );
        assert_eq!(block.transactions[0].1.receipt.cumulative_gas_used, 35_000);
        assert_eq!(block.transactions[1].1.receipt.cumulative_gas_used, 110_000);
    }

    fn test_normalizer(endpoint: &str) -> CanonicalReceiptNormalizer {
        CanonicalReceiptNormalizer::new(
            endpoint,
            "reth/v1.0.8-8c37741e/x86_64-unknown-linux-gnu".to_string(),
            Duration::from_secs(1),
            Duration::from_secs(2),
            1024 * 1024,
        )
        .unwrap()
    }

    fn receipt_block_witness(
        hash: B256,
        parent_hash: B256,
        block_number: u64,
        gas_used: u64,
        transactions: Vec<B256>,
    ) -> Value {
        json!({
            "hash": hash,
            "parentHash": parent_hash,
            "stateRoot": B256::repeat_byte(0x99),
            "transactionsRoot": B256::repeat_byte(0xaa),
            "receiptsRoot": B256::repeat_byte(0xbb),
            "logsBloom": format!("0x{}", "00".repeat(256)),
            "number": format!("0x{block_number:x}"),
            "gasLimit": "0x7fffffff",
            "gasUsed": format!("0x{gas_used:x}"),
            "timestamp": "0x1",
            "extraData": format!("0x{}", "cc".repeat(32)),
            "transactions": transactions,
        })
    }

    fn receipt_witness(
        block_hash: B256,
        transaction_hash: B256,
        block_number: u64,
        transaction_index: u64,
        cumulative_gas_used: u64,
        gas_used: u64,
    ) -> Value {
        json!({
            "status": "0x1",
            "cumulativeGasUsed": format!("0x{cumulative_gas_used:x}"),
            "logs": [],
            "type": "0x0",
            "transactionHash": transaction_hash,
            "transactionIndex": format!("0x{transaction_index:x}"),
            "blockHash": block_hash,
            "blockNumber": format!("0x{block_number:x}"),
            "gasUsed": format!("0x{gas_used:x}"),
        })
    }

    #[tokio::test]
    async fn normalizes_the_archived_mainnet_refund_block() {
        let transaction_hash: B256 =
            "0x888672afa1d3c57c1a195f6f8b3871bab277cda5d6052c9bb58d8e2b430daefc"
                .parse()
                .unwrap();
        let canonical_block_hash: B256 =
            "0x5ff11e47c3db7837942cabebe1d435c9be550dc1b50b5cfef32b0aa9e2a2d48e"
                .parse()
                .unwrap();
        let parent_hash: B256 =
            "0xf21d2c6974257c899b790942b63bc4c2f9414a54b50ab20b0013317f6ad532fa"
                .parse()
                .unwrap();
        let native_hash = Checksum256::from_hex(
            "0aded93783a1cdcfcac4309939148171a92690c2774849b5cf6ed94ea3162967",
        )
        .unwrap();
        let native_parent = Checksum256::from_hex(
            "0aded9360898058ceb4899552a92bf6e55027caa67e819e654b9c1fe94c7013b",
        )
        .unwrap();
        let raw_transaction = hex::decode(
            "f88901859176af8bbd830212fa94639a647fbe20b6c8ac19e48e2de44ea792c62c5c80a42ebe3fbb000000000000000000000000e9058a6685fb99b1dda6a8aab2865b59f7095c3d74a0ae43430ccdd867715c7472aee42788c9da67ac52d658c4dade10a6fa59c25e65a040a5afbec27ab9f630692b254d1408e9f9ccae07ee2d1fa42846992242a521e1",
        )
        .unwrap();
        let transaction = TelosEVMTransaction::from_raw_action(
            40,
            0,
            native_hash,
            RawAction {
                ram_payer: Name::default(),
                tx: raw_transaction,
                estimate_gas: false,
                sender: None,
            },
            PrintedReceipt {
                gasused: "01a8c8".to_string(),
                status: 1,
                block: 182_376_723,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(*transaction.hash(), transaction_hash);
        let translated_receipt = transaction.receipt(0).unwrap();
        let mut block = ProcessingEVMBlock::new(ProcessingEVMBlockArgs {
            chain_id: 40,
            block_num: 182_376_759,
            block_hash: native_hash,
            prev_block_hash: Some(native_parent),
            lib_num: 182_376_759,
            lib_hash: native_hash,
            result: GetBlocksResultV0::default(),
            skip_events: false,
        });
        block.transactions.push((transaction, translated_receipt));
        block.replace_cumulative_receipt_gas(&[108_744]).unwrap();

        let response = serde_json::to_vec(&json!([
            {
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "hash": canonical_block_hash,
                    "parentHash": parent_hash,
                    "stateRoot": "0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421",
                    "transactionsRoot": "0x639a42c2da50789182944ff07ecc709991ebc755a5c1ce09ef7916676240555e",
                    "receiptsRoot": "0xeecf77de5acd1ebbf6260b581012d2910e980539e306161af01515026bd5382c",
                    "logsBloom": format!("0x{}", "00".repeat(256)),
                    "number": "0xaded913",
                    "gasLimit": "0x7fffffff",
                    "gasUsed": "0x16e30",
                    "timestamp": "0x6184f37b",
                    "extraData": "0x0aded93783a1cdcfcac4309939148171a92690c2774849b5cf6ed94ea3162967",
                    "transactions": [transaction_hash]
                }
            },
            {
                "jsonrpc": "2.0",
                "id": 1000,
                "result": {
                    "status": "0x1",
                    "cumulativeGasUsed": "0x16e30",
                    "logs": [],
                    "type": "0x0",
                    "transactionHash": transaction_hash,
                    "transactionIndex": "0x0",
                    "blockHash": canonical_block_hash,
                    "blockNumber": "0xaded913",
                    "gasUsed": "0x16e30"
                }
            }
        ]))
        .unwrap();
        let endpoint = serve_one_response(response);
        let normalizer = CanonicalReceiptNormalizer::new(
            &endpoint,
            "reth/v1.0.8-8c37741e/x86_64-unknown-linux-gnu".to_string(),
            Duration::from_secs(1),
            Duration::from_secs(2),
            1024 * 1024,
        )
        .unwrap();

        let normalized = normalizer
            .normalize(&mut block, parent_hash, 36)
            .await
            .unwrap()
            .unwrap();
        let evidence = normalized.evidence.unwrap();
        assert_eq!(block.transactions[0].1.receipt.cumulative_gas_used, 93_744);
        assert_eq!(evidence.canonical_block_hash, canonical_block_hash);
        assert_eq!(evidence.transactions[0].refund_delta, 15_000);
        assert!(evidence.reference_transactions_matched);
    }

    fn serve_one_response(body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            let header_end = loop {
                let read = stream.read(&mut buffer).unwrap();
                if read == 0 {
                    panic!("request ended before HTTP headers were complete");
                }
                request.extend_from_slice(&buffer[..read]);
                if let Some(position) = request.windows(4).position(|window| window == b"\r\n\r\n")
                {
                    break position + 4;
                }
            };
            let headers = String::from_utf8_lossy(&request[..header_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(str::trim)
                        .and_then(|value| value.parse::<usize>().ok())
                })
                .unwrap();
            while request.len() < header_end + content_length {
                let read = stream.read(&mut buffer).unwrap();
                assert!(read > 0, "request body ended early");
                request.extend_from_slice(&buffer[..read]);
            }
            assert!(String::from_utf8_lossy(&request).contains("eth_getTransactionReceipt"));
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(&body).unwrap();
            stream.flush().unwrap();
        });
        format!("http://{address}")
    }
}
