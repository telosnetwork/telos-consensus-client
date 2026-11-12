use antelope::chain::checksum::Checksum256;
use antelope::chain::name::Name;
use antelope::chain::Encoder;
use antelope::serializer::{Decoder, Packer};
use antelope::{EnumPacker, StructPacker};
use clap::Parser;
use eyre::{bail, eyre, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::any::type_name;
use std::collections::{BTreeMap, BTreeSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use telos_translator_rs::types::evm_types::AccountStateRow;
use telos_translator_rs::types::ship_types::{
    ActionTrace, BlockPosition, ContractRow, GetBlocksAckRequestV0, GetBlocksRequestV0,
    GetBlocksResultV0, GetStatusRequestV0, GetStatusResultV0, TableDelta, TransactionTrace,
};
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

const MAX_ABI_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct GetStatusRequestV1;

impl Packer for GetStatusRequestV1 {
    fn size(&self) -> usize {
        0
    }

    fn pack(&self, _encoder: &mut Encoder) -> usize {
        0
    }

    fn unpack(&mut self, _data: &[u8]) -> usize {
        0
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, StructPacker)]
struct GetBlocksRequestV1 {
    start_block_num: u32,
    end_block_num: u32,
    max_messages_in_flight: u32,
    have_positions: Vec<BlockPosition>,
    irreversible_only: bool,
    fetch_block: bool,
    fetch_traces: bool,
    fetch_deltas: bool,
    fetch_finality_data: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, StructPacker)]
struct GetStatusResultV1 {
    head: BlockPosition,
    last_irreversible: BlockPosition,
    trace_begin_block: u32,
    trace_end_block: u32,
    chain_state_begin_block: u32,
    chain_state_end_block: u32,
    chain_id: Checksum256,
    finality_data_begin_block: u32,
    finality_data_end_block: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, StructPacker)]
struct GetBlocksResultV1 {
    head: BlockPosition,
    last_irreversible: BlockPosition,
    this_block: Option<BlockPosition>,
    prev_block: Option<BlockPosition>,
    block: Option<Vec<u8>>,
    traces: Option<Vec<u8>>,
    deltas: Option<Vec<u8>>,
    finality_data: Option<Vec<u8>>,
}

// SHiP variants are positional. Keep the v0 variants in their original order.
#[derive(Debug, Clone, Serialize, Deserialize, EnumPacker)]
enum ProbeRequest {
    GetStatusV0(GetStatusRequestV0),
    GetBlocksV0(GetBlocksRequestV0),
    GetBlocksAckV0(GetBlocksAckRequestV0),
    GetBlocksV1(GetBlocksRequestV1),
    GetStatusV1(GetStatusRequestV1),
}

#[derive(Debug, Clone, Serialize, Deserialize, EnumPacker)]
enum ProbeResult {
    GetStatusV0(GetStatusResultV0),
    GetBlocksV0(GetBlocksResultV0),
    GetBlocksV1(GetBlocksResultV1),
    GetStatusV1(GetStatusResultV1),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum ProbeMode {
    BlockOnly,
    Full,
    FullFinality,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ProbeSpec {
    block_num: u32,
    mode: ProbeMode,
}

impl FromStr for ProbeSpec {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        let (number, mode) = value
            .split_once(':')
            .ok_or_else(|| "probe must use BLOCK:block|full|finality".to_string())?;
        let block_num = number
            .parse::<u32>()
            .map_err(|_| format!("invalid probe block {number}"))?;
        if block_num == 0 {
            return Err("native SHiP probes begin at block 1".to_string());
        }
        let mode = match mode {
            "block" => ProbeMode::BlockOnly,
            "full" => ProbeMode::Full,
            "finality" => ProbeMode::FullFinality,
            _ => return Err(format!("invalid probe mode {mode}")),
        };
        Ok(Self { block_num, mode })
    }
}

#[derive(Debug, Parser)]
#[command(about = "Verify historical Antelope SHiP ranges and payloads")]
struct Args {
    #[arg(long)]
    endpoint: String,
    #[arg(long)]
    chain_id: String,
    #[arg(long = "probe", required = true)]
    probes: Vec<ProbeSpec>,
    #[arg(long = "expected-id", value_parser = parse_expected_id)]
    expected_ids: Vec<(u32, String)>,
    #[arg(long, default_value_t = 30)]
    timeout_seconds: u64,
}

#[derive(Debug, Clone, Serialize)]
struct StatusEvidence {
    head_block_num: u32,
    head_block_id: String,
    last_irreversible_block_num: u32,
    last_irreversible_block_id: String,
    trace_begin_block: u32,
    trace_end_block: u32,
    chain_state_begin_block: u32,
    chain_state_end_block: u32,
    finality_data_begin_block: u32,
    finality_data_end_block: u32,
}

#[derive(Debug, Serialize)]
struct ProbeEvidence {
    block_num: u32,
    block_id: String,
    previous_block_num: Option<u32>,
    previous_block_id: Option<String>,
    mode: ProbeMode,
    block_bytes: usize,
    trace_bytes: usize,
    delta_bytes: usize,
    finality_data_bytes: usize,
    accountstate_deltas: Vec<AccountStateDeltaEvidence>,
    raw_action_traces: Vec<RawActionTraceEvidence>,
}

#[derive(Debug, Serialize)]
struct AccountStateDeltaEvidence {
    order: usize,
    present: bool,
    scope: String,
    primary_key: u64,
    decoded_index: u64,
    key: String,
    value: String,
}

#[derive(Debug, Serialize)]
struct RawActionTraceEvidence {
    transaction_index: usize,
    transaction_id: String,
    transaction_status: u8,
    transaction_scheduled: bool,
    transaction_exception: Option<String>,
    transaction_error_code: Option<u64>,
    action_index: usize,
    action_variant: &'static str,
    receiver: String,
    receipt_present: bool,
    action_exception: Option<String>,
    action_error_code: Option<u64>,
    action_data_bytes: usize,
    console_bytes: usize,
    console_utf8: String,
    has_receipt_start_marker: bool,
    has_receipt_end_marker: bool,
}

fn decode_raw_action_traces(payload: &[u8]) -> Result<Vec<RawActionTraceEvidence>> {
    let traces = decode_ship::<Vec<TransactionTrace>>(payload)?;
    let evm_account = Name::new_from_str("eosio.evm");
    let raw_action = Name::new_from_str("raw");
    let mut evidence = Vec::new();

    for (transaction_index, TransactionTrace::V0(transaction)) in traces.into_iter().enumerate() {
        for (action_index, action) in transaction.action_traces.into_iter().enumerate() {
            let (
                action_variant,
                receiver,
                account,
                name,
                receipt_present,
                exception,
                error_code,
                data_bytes,
                console,
            ) = match action {
                ActionTrace::V0(action) => (
                    "v0",
                    action.receiver,
                    action.act.account,
                    action.act.name,
                    action.receipt.is_some(),
                    action.except,
                    action.error_code,
                    action.act.data.len(),
                    action.console,
                ),
                ActionTrace::V1(action) => (
                    "v1",
                    action.receiver,
                    action.act.account,
                    action.act.name,
                    action.receipt.is_some(),
                    action.except,
                    action.error_code,
                    action.act.data.len(),
                    action.console,
                ),
            };
            if account != evm_account || name != raw_action {
                continue;
            }
            let console_utf8 = String::from_utf8_lossy(&console).into_owned();
            evidence.push(RawActionTraceEvidence {
                transaction_index,
                transaction_id: transaction.id.as_string(),
                transaction_status: transaction.status,
                transaction_scheduled: transaction.scheduled,
                transaction_exception: transaction.except.clone(),
                transaction_error_code: transaction.error_code,
                action_index,
                action_variant,
                receiver: receiver.to_string(),
                receipt_present,
                action_exception: exception,
                action_error_code: error_code,
                action_data_bytes: data_bytes,
                console_bytes: console.len(),
                has_receipt_start_marker: console_utf8.contains("RCPT{{"),
                has_receipt_end_marker: console_utf8.contains("}}RCPT"),
                console_utf8,
            });
        }
    }
    Ok(evidence)
}

fn decode_accountstate_deltas(payload: &[u8]) -> Result<Vec<AccountStateDeltaEvidence>> {
    let table_deltas = decode_ship::<Vec<TableDelta>>(payload)?;
    let mut rows = Vec::new();
    let mut order = 0usize;
    for TableDelta::V0(delta) in table_deltas {
        if delta.name != "contract_row" {
            continue;
        }
        for row in delta.rows {
            let ContractRow::V0(contract_row) = decode_ship::<ContractRow>(&row.data)?;
            if contract_row.code != Name::new_from_str("eosio.evm")
                || contract_row.table != Name::new_from_str("accountstate")
            {
                continue;
            }
            let decoded = decode_ship::<AccountStateRow>(&contract_row.value)?;
            rows.push(AccountStateDeltaEvidence {
                order,
                present: row.present,
                scope: contract_row.scope.to_string(),
                primary_key: contract_row.primary_key,
                decoded_index: decoded.index,
                key: decoded.key.as_string(),
                value: decoded.value.as_string(),
            });
            order += 1;
        }
    }
    Ok(rows)
}

fn parse_expected_id(value: &str) -> std::result::Result<(u32, String), String> {
    let (number, block_id) = value
        .split_once('=')
        .ok_or_else(|| "expected ID must use BLOCK=64_HEX_ID".to_string())?;
    let number = number
        .parse::<u32>()
        .map_err(|_| format!("invalid expected-ID block {number}"))?;
    if block_id.len() != 64 || !block_id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("expected block ID must contain exactly 64 hexadecimal characters".to_string());
    }
    if u32::from_str_radix(&block_id[..8], 16).ok() != Some(number) {
        return Err("expected block ID does not encode its block number".to_string());
    }
    Ok((number, block_id.to_ascii_lowercase()))
}

fn validate_args(args: &Args) -> Result<BTreeMap<u32, String>> {
    if args.chain_id.len() != 64 || !args.chain_id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("chain ID must contain exactly 64 hexadecimal characters");
    }
    if args.timeout_seconds == 0 || args.timeout_seconds > 300 {
        bail!("timeout-seconds must be between 1 and 300");
    }
    let mut blocks = BTreeSet::new();
    for probe in &args.probes {
        if !blocks.insert(probe.block_num) {
            bail!("duplicate probe block {}", probe.block_num);
        }
    }
    let mut expected = BTreeMap::new();
    for (number, block_id) in &args.expected_ids {
        if !blocks.contains(number) {
            bail!("expected block ID supplied for unprobed block {number}");
        }
        if expected.insert(*number, block_id.clone()).is_some() {
            bail!("duplicate expected block ID for block {number}");
        }
    }
    Ok(expected)
}

fn decode_ship<T: Packer + Default>(raw: &[u8]) -> Result<T> {
    let mut value = T::default();
    let consumed = catch_unwind(AssertUnwindSafe(|| value.unpack(raw))).map_err(|_| {
        eyre!(
            "malformed Antelope binary data while decoding {}",
            type_name::<T>()
        )
    })?;
    if consumed != raw.len() {
        bail!(
            "Antelope decoder for {} consumed {consumed} of {} bytes",
            type_name::<T>(),
            raw.len()
        );
    }
    Ok(value)
}

fn variant_types<'a>(abi: &'a Value, name: &str) -> Result<Vec<&'a str>> {
    let variants = abi
        .get("variants")
        .and_then(Value::as_array)
        .ok_or_else(|| eyre!("SHiP ABI is missing variants"))?;
    let value = variants
        .iter()
        .filter(|entry| entry.get("name").and_then(Value::as_str) == Some(name))
        .collect::<Vec<_>>();
    if value.len() != 1 {
        bail!("SHiP ABI must contain exactly one {name} variant");
    }
    value[0]
        .get("types")
        .and_then(Value::as_array)
        .ok_or_else(|| eyre!("SHiP ABI variant {name} has no types"))?
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .ok_or_else(|| eyre!("SHiP ABI variant {name} contains a non-string type"))
        })
        .collect()
}

fn validate_abi(text: &str) -> Result<()> {
    if text.len() > MAX_ABI_BYTES {
        bail!("SHiP ABI exceeds the {MAX_ABI_BYTES}-byte limit");
    }
    let abi: Value = serde_json::from_str(text).wrap_err("invalid SHiP ABI JSON")?;
    if abi.get("version").and_then(Value::as_str) != Some("eosio::abi/1.1") {
        bail!("unsupported SHiP ABI version");
    }
    let requests = variant_types(&abi, "request")?;
    let results = variant_types(&abi, "result")?;
    let required_requests = [
        "get_status_request_v0",
        "get_blocks_request_v0",
        "get_blocks_ack_request_v0",
        "get_blocks_request_v1",
        "get_status_request_v1",
    ];
    let required_results = [
        "get_status_result_v0",
        "get_blocks_result_v0",
        "get_blocks_result_v1",
        "get_status_result_v1",
    ];
    if requests != required_requests || results != required_results {
        bail!("SHiP ABI does not preserve the required v0/v1 variant layout");
    }
    Ok(())
}

async fn connect(
    endpoint: &str,
    deadline: Duration,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
> {
    let (mut stream, _) = timeout(deadline, connect_async(endpoint))
        .await
        .map_err(|_| eyre!("timed out connecting to {endpoint}"))?
        .wrap_err_with(|| format!("failed to connect to {endpoint}"))?;
    let message = timeout(deadline, stream.next())
        .await
        .map_err(|_| eyre!("timed out waiting for SHiP ABI"))?
        .ok_or_else(|| eyre!("SHiP closed before the ABI handshake"))?
        .wrap_err("failed to receive SHiP ABI")?;
    let Message::Text(abi) = message else {
        bail!("SHiP did not begin with a text ABI handshake");
    };
    validate_abi(&abi)?;
    Ok(stream)
}

async fn receive_binary(
    stream: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    deadline: Duration,
) -> Result<Vec<u8>> {
    loop {
        let message = timeout(deadline, stream.next())
            .await
            .map_err(|_| eyre!("timed out waiting for SHiP response"))?
            .ok_or_else(|| eyre!("SHiP closed before returning a response"))?
            .wrap_err("failed to receive SHiP response")?;
        match message {
            Message::Binary(payload) => return Ok(payload),
            Message::Ping(_) | Message::Pong(_) => continue,
            Message::Close(frame) => bail!("SHiP closed unexpectedly: {frame:?}"),
            _ => bail!("SHiP returned a non-binary application response"),
        }
    }
}

async fn get_status(endpoint: &str, deadline: Duration, chain_id: &str) -> Result<StatusEvidence> {
    let mut stream = connect(endpoint, deadline).await?;
    stream
        .send(Message::Binary(Encoder::pack(&ProbeRequest::GetStatusV1(
            GetStatusRequestV1,
        ))))
        .await
        .wrap_err("failed to send SHiP status request")?;
    let payload = receive_binary(&mut stream, deadline).await?;
    let ProbeResult::GetStatusV1(status) = decode_ship::<ProbeResult>(&payload)? else {
        bail!("SHiP did not return a v1 status response");
    };
    let returned_chain_id = status.chain_id.as_string();
    if !returned_chain_id.eq_ignore_ascii_case(chain_id) {
        bail!("SHiP chain ID {returned_chain_id} does not match {chain_id}");
    }
    if status.trace_begin_block >= status.trace_end_block
        || status.chain_state_begin_block >= status.chain_state_end_block
        || status.finality_data_begin_block >= status.finality_data_end_block
    {
        bail!("SHiP status contains an empty or reversed historical range");
    }
    Ok(StatusEvidence {
        head_block_num: status.head.block_num,
        head_block_id: status.head.block_id.as_string(),
        last_irreversible_block_num: status.last_irreversible.block_num,
        last_irreversible_block_id: status.last_irreversible.block_id.as_string(),
        trace_begin_block: status.trace_begin_block,
        trace_end_block: status.trace_end_block,
        chain_state_begin_block: status.chain_state_begin_block,
        chain_state_end_block: status.chain_state_end_block,
        finality_data_begin_block: status.finality_data_begin_block,
        finality_data_end_block: status.finality_data_end_block,
    })
}

fn require_payload(name: &str, payload: &Option<Vec<u8>>, block_num: u32) -> Result<usize> {
    match payload {
        Some(value) if !value.is_empty() => Ok(value.len()),
        _ => bail!("SHiP block {block_num} is missing {name}"),
    }
}

async fn probe_block(
    args: &Args,
    spec: ProbeSpec,
    status: &StatusEvidence,
    expected_id: Option<&String>,
    deadline: Duration,
) -> Result<ProbeEvidence> {
    let full = spec.mode != ProbeMode::BlockOnly;
    let finality = spec.mode == ProbeMode::FullFinality;
    if full
        && (spec.block_num < status.trace_begin_block
            || spec.block_num >= status.trace_end_block
            || spec.block_num < status.chain_state_begin_block
            || spec.block_num >= status.chain_state_end_block)
    {
        bail!(
            "block {} is outside the trace or chain-state range",
            spec.block_num
        );
    }
    if finality
        && (spec.block_num < status.finality_data_begin_block
            || spec.block_num >= status.finality_data_end_block)
    {
        bail!(
            "block {} is outside the finality-data range",
            spec.block_num
        );
    }

    let mut stream = connect(&args.endpoint, deadline).await?;
    let end_block_num = spec
        .block_num
        .checked_add(1)
        .ok_or_else(|| eyre!("probe block cannot be u32::MAX"))?;
    let request = ProbeRequest::GetBlocksV1(GetBlocksRequestV1 {
        start_block_num: spec.block_num,
        end_block_num,
        max_messages_in_flight: 1,
        have_positions: vec![],
        irreversible_only: true,
        fetch_block: true,
        fetch_traces: full,
        fetch_deltas: full,
        fetch_finality_data: finality,
    });
    stream
        .send(Message::Binary(Encoder::pack(&request)))
        .await
        .wrap_err_with(|| format!("failed to request SHiP block {}", spec.block_num))?;
    let payload = receive_binary(&mut stream, deadline).await?;
    let ProbeResult::GetBlocksV1(result) = decode_ship::<ProbeResult>(&payload)? else {
        bail!("SHiP did not return a v1 block response");
    };
    let this_block = result
        .this_block
        .as_ref()
        .ok_or_else(|| eyre!("SHiP result is missing this_block"))?;
    if this_block.block_num != spec.block_num {
        bail!(
            "SHiP returned block {} for requested block {}",
            this_block.block_num,
            spec.block_num
        );
    }
    let block_id = this_block.block_id.as_string();
    if let Some(expected) = expected_id {
        if !block_id.eq_ignore_ascii_case(expected) {
            bail!(
                "SHiP block {} ID {block_id} does not match {expected}",
                spec.block_num
            );
        }
    }
    let block_bytes = require_payload("signed block", &result.block, spec.block_num)?;
    let trace_bytes = if full {
        require_payload("transaction traces", &result.traces, spec.block_num)?
    } else {
        result.traces.as_ref().map_or(0, Vec::len)
    };
    let delta_bytes = if full {
        require_payload("chain-state deltas", &result.deltas, spec.block_num)?
    } else {
        result.deltas.as_ref().map_or(0, Vec::len)
    };
    let finality_data_bytes = if finality {
        require_payload("finality data", &result.finality_data, spec.block_num)?
    } else {
        result.finality_data.as_ref().map_or(0, Vec::len)
    };
    let accountstate_deltas = if full {
        decode_accountstate_deltas(
            result
                .deltas
                .as_deref()
                .ok_or_else(|| eyre!("SHiP full probe is missing deltas"))?,
        )?
    } else {
        Vec::new()
    };
    let raw_action_traces = if full {
        decode_raw_action_traces(
            result
                .traces
                .as_deref()
                .ok_or_else(|| eyre!("SHiP full probe is missing traces"))?,
        )?
    } else {
        Vec::new()
    };
    if spec.block_num > 1 {
        let previous = result
            .prev_block
            .as_ref()
            .ok_or_else(|| eyre!("SHiP block {} is missing its parent", spec.block_num))?;
        if previous.block_num != spec.block_num - 1 {
            bail!(
                "SHiP block {} has unexpected parent number {}",
                spec.block_num,
                previous.block_num
            );
        }
    }
    Ok(ProbeEvidence {
        block_num: spec.block_num,
        block_id,
        previous_block_num: result.prev_block.as_ref().map(|value| value.block_num),
        previous_block_id: result
            .prev_block
            .as_ref()
            .map(|value| value.block_id.as_string()),
        mode: spec.mode,
        block_bytes,
        trace_bytes,
        delta_bytes,
        finality_data_bytes,
        accountstate_deltas,
        raw_action_traces,
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let expected_ids = validate_args(&args)?;
    let deadline = Duration::from_secs(args.timeout_seconds);
    let status = get_status(&args.endpoint, deadline, &args.chain_id).await?;
    let mut probes = Vec::with_capacity(args.probes.len());
    for spec in &args.probes {
        probes.push(
            probe_block(
                &args,
                *spec,
                &status,
                expected_ids.get(&spec.block_num),
                deadline,
            )
            .await
            .wrap_err_with(|| format!("historical SHiP probe {} failed", spec.block_num))?,
        );
    }
    let checked_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .wrap_err("system clock predates Unix epoch")?
        .as_secs();
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "schema": "telos-ship-history-probe/v1",
            "status": "pass",
            "checked_epoch": checked_epoch,
            "endpoint": args.endpoint,
            "chain_id": args.chain_id.to_ascii_lowercase(),
            "ship_status": status,
            "probes": probes,
        }))?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_probe_modes_and_expected_ids() {
        assert_eq!(
            "1:block".parse::<ProbeSpec>().unwrap().mode,
            ProbeMode::BlockOnly
        );
        assert_eq!("2:full".parse::<ProbeSpec>().unwrap().mode, ProbeMode::Full);
        assert_eq!(
            "480286656:finality".parse::<ProbeSpec>().unwrap().mode,
            ProbeMode::FullFinality
        );
        assert!("0:block".parse::<ProbeSpec>().is_err());
        assert!("2:unknown".parse::<ProbeSpec>().is_err());
        let block_id = format!("0000000a{}", "ab".repeat(28));
        assert_eq!(parse_expected_id(&format!("10={block_id}")).unwrap().0, 10);
        assert!(parse_expected_id(&format!("11={block_id}")).is_err());
    }

    #[test]
    fn validates_required_v1_variant_order() {
        let abi = json!({
            "version": "eosio::abi/1.1",
            "variants": [
                {"name":"request","types":[
                    "get_status_request_v0","get_blocks_request_v0",
                    "get_blocks_ack_request_v0","get_blocks_request_v1",
                    "get_status_request_v1"
                ]},
                {"name":"result","types":[
                    "get_status_result_v0","get_blocks_result_v0",
                    "get_blocks_result_v1","get_status_result_v1"
                ]}
            ]
        });
        assert!(validate_abi(&abi.to_string()).is_ok());
        let mut wrong = abi;
        wrong["variants"][0]["types"][3] = json!("get_status_request_v1");
        assert!(validate_abi(&wrong.to_string()).is_err());
    }
}
