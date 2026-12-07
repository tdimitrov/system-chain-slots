//! Report missed Aura slots on Polkadot and Kusama system chains.
//!
//! Follows the finalized chain of each parachain. A gap in the slot numbers of two
//! consecutive finalized blocks means the slots in between were missed; the expected
//! author of slot S is authorities[S % authorities.len()].
//!
//! While watching, a subscription per chain also records every block the node imports.
//! A recorded block that does not end up finalized is an orphan: it is reported as a
//! FORK, and a missed slot is annotated with whether a block for it was seen.

use blake2::{Blake2b512, Digest};
use chrono::DateTime;
use clap::Parser;
use forks::{ForkTracker, Head, MissedSlot, Seen};
use rpc::{aura_slot, block_number, header_hash, hex_bytes, rpc, str_of};
use serde_json::json;
use std::{
    thread,
    time::{Duration, Instant},
};
use tracing::{debug, info, warn};
use tracing_subscriber::EnvFilter;

mod forks;
mod rpc;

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
/// Max JSON-RPC batch size accepted by all endpoints
const BATCH: u64 = 10;
/// Longer gaps are reported as a single line
const MAX_GAP_LINES: u64 = 100;
/// How often each chain logs a status line
const STATUS_INTERVAL: Duration = Duration::from_secs(60);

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
    /// Also report forks where a collator's block lost against another block of its own
    /// in the same slot. Collators do this by design on relay chain forks.
    #[arg(long)]
    self_forks: bool,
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
    forks: ForkTracker,
    /// Report forks between two blocks of the same slot
    self_forks: bool,
    /// Totals since start, for the status line
    stats: Stats,
    last_status: Option<Instant>,
}

#[derive(Default)]
struct Stats {
    blocks: u64,
    missed_slots: u64,
    forks: u64,
    self_forks: u64,
}

impl Chain {
    /// `follow` also subscribes to the chain's heads to track forks.
    fn new(
        &(name, url, prefix): &(&'static str, &'static str, u8),
        back: u64,
        follow: bool,
        self_forks: bool,
    ) -> Result<Self> {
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
            forks: ForkTracker::new(slot_duration_ms),
            self_forks,
            stats: Stats::default(),
            last_status: None,
        };
        chain.next = chain.finalized_number()?.saturating_sub(back).max(1);
        info!(
            chain = name,
            start_block = chain.next,
            slot_duration_ms,
            "watching chain"
        );
        if follow {
            chain.forks.follow(name, url);
        }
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
                let hash = str_of(hash)?;
                debug!(chain = self.name, number, slot, hash, "finalized block");
                // Fork detection compares hashes we compute with hashes from the node.
                if header_hash(header)? != hash {
                    return Err(format!("cannot reproduce the hash of block #{number}").into());
                }
                let seen = self.forks.seen_besides(hash);
                if let Some((prev_slot, prev_hash)) = &self.prev {
                    if slot > prev_slot + 1 {
                        self.report(prev_slot + 1, slot - 1, number, prev_hash, &seen)?;
                    }
                    for orphan in seen.orphans_at(number) {
                        // Same slot means same author: it competed with itself.
                        if orphan.slot == slot && !self.self_forks {
                            debug!(chain = self.name, number, slot, orphan = %orphan.hash, "self fork");
                            self.stats.self_forks += 1;
                            continue;
                        }
                        self.report_fork(orphan, slot, hash, prev_hash)?;
                        self.stats.forks += 1;
                    }
                }
                self.forks.finalized(number);
                if let Some((prev_slot, _)) = &self.prev {
                    self.stats.missed_slots += slot.saturating_sub(prev_slot + 1);
                }
                self.stats.blocks += 1;
                self.prev = Some((slot, hash.to_string()));
                self.next = number + 1;
            }
            self.log_status(finalized);
        }
        self.log_status(finalized);
        Ok(())
    }

    /// Log where the chain stands, at most once per STATUS_INTERVAL.
    fn log_status(&mut self, finalized: u64) {
        if self
            .last_status
            .is_some_and(|at| at.elapsed() < STATUS_INTERVAL)
        {
            return;
        }
        self.last_status = Some(Instant::now());
        let (unfinalized_heads, subscribed) = self.forks.status();
        info!(
            chain = self.name,
            processed_up_to = self.next - 1,
            finalized,
            blocks = self.stats.blocks,
            missed_slots = self.stats.missed_slots,
            forks = self.stats.forks,
            self_forks = self.stats.self_forks,
            unfinalized_heads,
            subscribed,
            "status"
        );
    }

    fn slot_time(&self, slot: u64) -> String {
        DateTime::from_timestamp_millis((slot * self.slot_ms) as i64)
            .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_default()
    }

    /// Addresses of the authority set in the state of block `at`.
    fn authorities(&self, at: &str) -> Result<Vec<String>> {
        let raw = rpc(
            &self.agent,
            self.url,
            &[("state_getStorage", json!([AUTHORITIES_KEY, at]))],
        )?;
        let raw = hex_bytes(&raw[0])?;
        if raw.len() < 32 {
            return Err("empty authority set".into());
        }
        // skips the SCALE length prefix
        Ok(raw[raw.len() % 32..]
            .chunks(32)
            .map(|key| ss58(key, self.prefix))
            .collect())
    }

    /// Slots first..=last are empty; `number` is the block right after the gap and
    /// `prev_hash` the hash of the block right before it.
    fn report(
        &self,
        first: u64,
        last: u64,
        number: u64,
        prev_hash: &str,
        seen: &Seen,
    ) -> Result<()> {
        let name = self.name;
        let place = format!("between blocks #{} and #{number}", number - 1);
        if last - first >= MAX_GAP_LINES {
            let (time, count) = (self.slot_time(first), last - first + 1);
            println!("{time}  {name}  MISSED slots {first}..{last} ({count} slots)  {place}");
            return Ok(());
        }
        // The authority set in force is the one in the state of the block before the gap.
        let authorities = self.authorities(prev_hash)?;
        for slot in first..=last {
            let author = &authorities[slot as usize % authorities.len()];
            let block = match seen.missed_slot(slot) {
                MissedSlot::Orphaned(orphan) => {
                    format!("  orphaned block #{} {} seen", orphan.number, orphan.hash)
                }
                MissedSlot::NotSeen => "  no block seen".into(),
                MissedSlot::Unknown => String::new(),
            };
            println!(
                "{}  {name}  MISSED slot {slot}  expected author {author}  {place}{block}",
                self.slot_time(slot)
            );
        }
        Ok(())
    }

    /// `orphan` lost against the finalized block `hash` of the same height, authored in
    /// `slot` on top of `prev_hash`.
    fn report_fork(&self, orphan: &Head, slot: u64, hash: &str, prev_hash: &str) -> Result<()> {
        // The set in the last finalized state; the orphan's own parent may be pruned.
        let authorities = self.authorities(prev_hash)?;
        let author = |slot: u64| &authorities[slot as usize % authorities.len()];
        let parent = if orphan.parent == prev_hash {
            "same parent".to_string()
        } else {
            format!("parent {}", orphan.parent)
        };
        println!(
            "{}  {}  FORK at block #{}  orphaned {} (slot {}, author {}, {parent})  finalized {hash} (slot {slot}, author {})",
            self.slot_time(orphan.slot),
            self.name,
            orphan.number,
            orphan.hash,
            orphan.slot,
            author(orphan.slot),
            author(slot)
        );
        Ok(())
    }
}

fn main() {
    let args = Args::parse();
    // Logs go to stderr so that stdout carries only the missed slot report.
    // Everything logs at info; RUST_LOG adds to that, e.g. RUST_LOG=missed_aura_slots=debug.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(EnvFilter::new(format!(
            "info,{}",
            std::env::var("RUST_LOG").unwrap_or_default()
        )))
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
                None => Chain::new(config, args.back, !args.once, args.self_forks).and_then(
                    |mut new| {
                        let result = new.catch_up();
                        *chain = Some(new);
                        result
                    },
                ),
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
