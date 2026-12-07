//! JSON-RPC access to a node, and decoding of the block headers it returns.

use crate::Result;
use blake2::{digest::consts::U32, Blake2b, Digest};
use parity_scale_codec::{Compact, Encode};
use serde_json::{json, Value};

/// PreRuntime digest item, engine id "aura"
const AURA_PRE_DIGEST: &str = "0x0661757261";

/// Send a batch of (method, params) calls, return the results in the same order.
pub fn rpc(agent: &ureq::Agent, url: &str, calls: &[(&str, Value)]) -> Result<Vec<Value>> {
    let body: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(i, (method, params))| json!({"jsonrpc": "2.0", "id": i, "method": method, "params": params}))
        .collect();
    let reply: Value = agent.post(url).send_json(body)?.into_json()?;
    // Anything but an array means the batch as a whole was rejected.
    let Value::Array(mut replies) = reply else {
        return Err(reply["error"].to_string().into());
    };
    replies.sort_by_key(|r| r["id"].as_u64());
    replies
        .into_iter()
        .map(|mut r| match r["result"].take() {
            Value::Null => Err(format!("rpc error: {}", r["error"]).into()),
            result => Ok(result),
        })
        .collect()
}

pub fn str_of(value: &Value) -> Result<&str> {
    value
        .as_str()
        .ok_or_else(|| format!("expected a string, got {value}").into())
}

pub fn hex_bytes(value: &Value) -> Result<Vec<u8>> {
    Ok(hex::decode(str_of(value)?.trim_start_matches("0x"))?)
}

pub fn block_number(header: &Value) -> Result<u64> {
    Ok(u64::from_str_radix(
        str_of(&header["number"])?.trim_start_matches("0x"),
        16,
    )?)
}

pub fn aura_slot(header: &Value) -> Result<u64> {
    for log in header["digest"]["logs"].as_array().into_iter().flatten() {
        let log = str_of(log)?;
        if log.starts_with(AURA_PRE_DIGEST) && log.len() >= 16 {
            let slot = hex::decode(&log[log.len() - 16..])?; // u64
            return Ok(u64::from_le_bytes(slot.as_slice().try_into()?));
        }
    }
    Err(format!("no aura digest in block {}", header["number"]).into())
}

/// Block hash: blake2-256 of the SCALE encoded header. Needed because subscriptions
/// deliver headers without their hash.
pub fn header_hash(header: &Value) -> Result<String> {
    let logs = header["digest"]["logs"]
        .as_array()
        .ok_or("header without digest logs")?;
    let mut data = hex_bytes(&header["parentHash"])?;
    data.extend(Compact(block_number(header)?).encode());
    data.extend(hex_bytes(&header["stateRoot"])?);
    data.extend(hex_bytes(&header["extrinsicsRoot"])?);
    data.extend(Compact(logs.len() as u64).encode());
    for log in logs {
        data.extend(hex_bytes(log)?);
    }
    Ok(format!("0x{}", hex::encode(Blake2b::<U32>::digest(&data))))
}
