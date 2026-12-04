//! Report missed Aura slots on Polkadot and Kusama system chains.
//!
//! Follows the finalized chain of each parachain. A gap in the slot numbers of two
//! consecutive finalized blocks means the slots in between were missed; the expected
//! author of slot S is authorities[S % authorities.len()].

use blake2::{Blake2b512, Digest};
use chrono::DateTime;
use clap::Parser;
use serde_json::{json, Value};
use std::{thread, time::Duration};
use tracing::{debug, info, warn};
use tracing_subscriber::EnvFilter;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// (name, RPC endpoint, SS58 address prefix)
const CHAINS: &[(&str, &str, u8)] = &[
    (
        "asset-hub-polkadot",
        "https://polkadot-asset-hub-rpc.polkadot.io",
        0,
    ),
    (
        "bridge-hub-polkadot",
        "https://polkadot-bridge-hub-rpc.polkadot.io",
        0,
    ),
    (
        "collectives-polkadot",
        "https://polkadot-collectives-rpc.polkadot.io",
        0,
    ),
    (
        "coretime-polkadot",
        "https://polkadot-coretime-rpc.polkadot.io",
        0,
    ),
    (
        "people-polkadot",
        "https://polkadot-people-rpc.polkadot.io",
        0,
    ),
    (
        "asset-hub-kusama",
        "https://kusama-asset-hub-rpc.polkadot.io",
        2,
    ),
    (
        "bridge-hub-kusama",
        "https://kusama-bridge-hub-rpc.polkadot.io",
        2,
    ),
    (
        "coretime-kusama",
        "https://kusama-coretime-rpc.polkadot.io",
        2,
    ),
    ("people-kusama", "https://kusama-people-rpc.polkadot.io", 2),
    ("encointer-kusama", "https://kusama.api.encointer.org", 2),
];

/// twox128("Aura") + twox128("Authorities")
const AUTHORITIES_KEY: &str = "0x57f8dc2f5ab09467896f47300f0424385e0621c4869aa60c02be9adcc98a0d1d";
/// PreRuntime digest item, engine id "aura"
const AURA_PRE_DIGEST: &str = "0x0661757261";
/// Max JSON-RPC batch size accepted by all endpoints
const BATCH: u64 = 10;
/// Longer gaps are reported as a single line
const MAX_GAP_LINES: u64 = 100;

#[derive(Parser)]
#[command(about = "Report missed Aura slots on Polkadot and Kusama system chains")]
struct Args {
    /// Chains to watch (default: all)
    #[arg(long, num_args = 1.., value_name = "CHAIN")]
    chains: Vec<String>,
    /// Start this many blocks behind the finalized head
    #[arg(long, default_value_t = 0)]
    back: u64,
    /// Exit after catching up instead of watching
    #[arg(long)]
    once: bool,
    /// Seconds between polls
    #[arg(long, default_value_t = 6.0)]
    poll: f64,
}

/// Send a batch of (method, params) calls, return the results in the same order.
fn rpc(agent: &ureq::Agent, url: &str, calls: &[(&str, Value)]) -> Result<Vec<Value>> {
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

fn str_of(value: &Value) -> Result<&str> {
    value
        .as_str()
        .ok_or_else(|| format!("expected a string, got {value}").into())
}

fn hex_bytes(value: &Value) -> Result<Vec<u8>> {
    Ok(hex::decode(str_of(value)?.trim_start_matches("0x"))?)
}

fn block_number(header: &Value) -> Result<u64> {
    Ok(u64::from_str_radix(
        str_of(&header["number"])?.trim_start_matches("0x"),
        16,
    )?)
}

fn aura_slot(header: &Value) -> Result<u64> {
    for log in header["digest"]["logs"].as_array().into_iter().flatten() {
        let log = str_of(log)?;
        if log.starts_with(AURA_PRE_DIGEST) && log.len() >= 16 {
            let slot = hex::decode(&log[log.len() - 16..])?; // u64
            return Ok(u64::from_le_bytes(slot.as_slice().try_into()?));
        }
    }
    Err(format!("no aura digest in block {}", header["number"]).into())
}

fn ss58(pubkey: &[u8], prefix: u8) -> String {
    let mut data = vec![prefix];
    data.extend_from_slice(pubkey);
    let checksum = Blake2b512::new()
        .chain_update(b"SS58PRE")
        .chain_update(&data)
        .finalize();
    data.extend_from_slice(&checksum[..2]);
    bs58::encode(data).into_string()
}

struct Chain {
    name: &'static str,
    url: &'static str,
    prefix: u8,
    agent: ureq::Agent,
    slot_ms: u64,
    /// Next block to process
    next: u64,
    /// Slot and hash of the last processed block
    prev: Option<(u64, String)>,
}

impl Chain {
    fn new(&(name, url, prefix): &(&'static str, &'static str, u8), back: u64) -> Result<Self> {
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(30))
            .build();
        let slot_duration = rpc(
            &agent,
            url,
            &[("state_call", json!(["AuraApi_slot_duration", "0x"]))],
        )?;
        let slot_duration_ms =
            u64::from_le_bytes(hex_bytes(&slot_duration[0])?.as_slice().try_into()?);
        let mut chain = Chain {
            name,
            url,
            prefix,
            agent,
            slot_ms: slot_duration_ms,
            next: 0,
            prev: None,
        };
        chain.next = chain.finalized_number()?.saturating_sub(back).max(1);
        info!(
            chain = name,
            start_block = chain.next,
            slot_duration_ms,
            "watching chain"
        );
        Ok(chain)
    }

    fn finalized_number(&self) -> Result<u64> {
        let head = rpc(
            &self.agent,
            self.url,
            &[("chain_getFinalizedHead", json!([]))],
        )?;
        let header = rpc(
            &self.agent,
            self.url,
            &[("chain_getHeader", json!([head[0]]))],
        )?;
        block_number(&header[0])
    }

    /// Process all finalized blocks not seen yet.
    fn catch_up(&mut self) -> Result<()> {
        let finalized = self.finalized_number()?;
        while self.next <= finalized {
            let numbers = self.next..(self.next + BATCH).min(finalized + 1);
            let calls: Vec<_> = numbers
                .clone()
                .map(|n| ("chain_getBlockHash", json!([n])))
                .collect();
            let hashes = rpc(&self.agent, self.url, &calls)?;
            let calls: Vec<_> = hashes
                .iter()
                .map(|h| ("chain_getHeader", json!([h])))
                .collect();
            let headers = rpc(&self.agent, self.url, &calls)?;
            debug!(
                chain = self.name,
                from = numbers.start,
                to = numbers.end - 1,
                finalized,
                "processing blocks"
            );
            for ((number, hash), header) in numbers.zip(&hashes).zip(&headers) {
                let slot = aura_slot(header)?;
                debug!(chain = self.name, number, slot, hash = %hash, "finalized block");
                if let Some((prev_slot, prev_hash)) = &self.prev {
                    if slot > prev_slot + 1 {
                        self.report(prev_slot + 1, slot - 1, number, prev_hash)?;
                    }
                }
                self.prev = Some((slot, str_of(hash)?.to_string()));
                self.next = number + 1;
            }
        }
        Ok(())
    }

    fn slot_time(&self, slot: u64) -> String {
        DateTime::from_timestamp_millis((slot * self.slot_ms) as i64)
            .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_default()
    }

    /// Slots first..=last are empty; `number` is the block right after the gap and
    /// `prev_hash` the hash of the block right before it.
    fn report(&self, first: u64, last: u64, number: u64, prev_hash: &str) -> Result<()> {
        let name = self.name;
        let place = format!("between blocks #{} and #{number}", number - 1);
        if last - first >= MAX_GAP_LINES {
            let (time, count) = (self.slot_time(first), last - first + 1);
            println!("{time}  {name}  MISSED slots {first}..{last} ({count} slots)  {place}");
            return Ok(());
        }
        // The authority set in force is the one in the state of the block before the gap.
        let raw = rpc(
            &self.agent,
            self.url,
            &[("state_getStorage", json!([AUTHORITIES_KEY, prev_hash]))],
        )?;
        let raw = hex_bytes(&raw[0])?;
        let authorities: Vec<_> = raw[raw.len() % 32..].chunks(32).collect(); // skips the SCALE length prefix
        if authorities.is_empty() {
            return Err("empty authority set".into());
        }
        for slot in first..=last {
            let author = ss58(authorities[slot as usize % authorities.len()], self.prefix);
            println!(
                "{}  {name}  MISSED slot {slot}  expected author {author}  {place}",
                self.slot_time(slot)
            );
        }
        Ok(())
    }
}

fn main() {
    let args = Args::parse();
    // Logs go to stderr so that stdout carries only the missed slot report.
    // The level is set with RUST_LOG (default: info).
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let known = || CHAINS.iter().map(|c| c.0).collect::<Vec<_>>().join(", ");
    if let Some(unknown) = args
        .chains
        .iter()
        .find(|name| !CHAINS.iter().any(|c| c.0 == *name))
    {
        eprintln!("unknown chain '{unknown}', known chains: {}", known());
        std::process::exit(2);
    }
    // Chains are created on first successful contact.
    let mut chains: Vec<(&(&str, &str, u8), Option<Chain>)> = CHAINS
        .iter()
        .filter(|c| args.chains.is_empty() || args.chains.iter().any(|name| name == c.0))
        .map(|c| (c, None))
        .collect();

    loop {
        for (config, chain) in &mut chains {
            let result = match chain {
                Some(chain) => chain.catch_up(),
                None => Chain::new(config, args.back).and_then(|mut new| {
                    let result = new.catch_up();
                    *chain = Some(new);
                    result
                }),
            };
            if let Err(e) = result {
                // keep going, retry on the next poll
                warn!(chain = config.0, error = %e, "poll failed");
            }
        }
        if args.once {
            break;
        }
        thread::sleep(Duration::from_secs_f64(args.poll));
    }
}
