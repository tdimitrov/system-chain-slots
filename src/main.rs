//! Report missed Aura slots on Polkadot and Kusama system chains.
//!
//! Follows the finalized chain of each parachain. A gap in the slot numbers of two
//! consecutive finalized blocks means the slots in between were missed; the expected
//! author of slot S is authorities[S % authorities.len()]. On chains with several blocks
//! per slot, a slot with fewer blocks than usual is reported as short.
//!
//! Authors are reported by collator account, not by Aura session key: the key can be
//! rotated and operators are known by their account.

use blake2::{Blake2b512, Digest};
use chrono::DateTime;
use clap::Parser;
use db::{Db, Finding};
use rpc::{aura_slot, block_number, hex_bytes, rpc, str_of};
use serde_json::json;
use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};
use tracing::{debug, info, warn};
use tracing_subscriber::EnvFilter;

mod db;
mod rpc;
mod web;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct ChainConfig {
    name: &'static str,
    /// RPC endpoint
    url: &'static str,
    /// SS58 address prefix
    prefix: u8,
}

const fn chain(name: &'static str, url: &'static str, prefix: u8) -> ChainConfig {
    ChainConfig { name, url, prefix }
}

const CHAINS: &[ChainConfig] = &[
    chain(
        "asset-hub-polkadot",
        "https://polkadot-asset-hub-rpc.polkadot.io",
        0,
    ),
    chain(
        "bridge-hub-polkadot",
        "https://polkadot-bridge-hub-rpc.polkadot.io",
        0,
    ),
    chain(
        "collectives-polkadot",
        "https://polkadot-collectives-rpc.polkadot.io",
        0,
    ),
    chain(
        "coretime-polkadot",
        "https://polkadot-coretime-rpc.polkadot.io",
        0,
    ),
    chain(
        "people-polkadot",
        "https://polkadot-people-rpc.polkadot.io",
        0,
    ),
    chain("bulletin-polkadot", "https://bulletin-rpc.polkadot.io", 0),
    chain(
        "asset-hub-kusama",
        "https://kusama-asset-hub-rpc.polkadot.io",
        2,
    ),
    chain(
        "bridge-hub-kusama",
        "https://kusama-bridge-hub-rpc.polkadot.io",
        2,
    ),
    chain(
        "coretime-kusama",
        "https://kusama-coretime-rpc.polkadot.io",
        2,
    ),
    chain("people-kusama", "https://kusama-people-rpc.polkadot.io", 2),
    chain("encointer-kusama", "https://kusama.api.encointer.org", 2),
];

/// twox128("Aura") + twox128("Authorities")
const AUTHORITIES_KEY: &str = "0x57f8dc2f5ab09467896f47300f0424385e0621c4869aa60c02be9adcc98a0d1d";
/// twox128("Session") + twox128("Validators"): the collator accounts, in the same order
const VALIDATORS_KEY: &str = "0xcec5070d609dd3497f72bde07fc96ba088dcde934c658227ee1dfafcd6e16903";
/// Max JSON-RPC batch size accepted by all endpoints
const BATCH: u64 = 10;
/// Longer gaps are reported as a single line
const MAX_GAP_LINES: u64 = 100;
/// How often each chain logs a status line
const STATUS_INTERVAL: Duration = Duration::from_secs(60);
/// Completed slots needed before the usual number of blocks per slot is trusted
const MIN_SLOTS: u64 = 10;
/// How often each chain logs its per-author summary when watching
const SUMMARY_INTERVAL: Duration = Duration::from_secs(3600);
/// Blocks scanned again when resuming from the database, and before and after a
/// backfilled range. The slots that were cut off by the end of a scan are in them, and
/// short slots need a few slots to be recognized.
const RESUME_OVERLAP: u64 = 200;

#[derive(Parser)]
#[command(about = "Report missed Aura slots on Polkadot and Kusama system chains")]
struct Args {
    /// Chains to watch (default: all)
    #[arg(long, num_args = 1.., value_name = "CHAIN")]
    chains: Vec<String>,
    /// Start this many blocks behind the finalized head (the time covered depends on
    /// the chain's block time)
    #[arg(long, default_value_t = 0)]
    back: u64,
    /// Exit after catching up instead of watching.
    #[arg(long)]
    once: bool,
    /// Seconds between polls
    #[arg(long, default_value = "6", value_parser = seconds)]
    poll: Duration,
    /// Store the findings in this SQLite file and resume from it on the next start
    #[arg(long, value_name = "FILE")]
    db: Option<PathBuf>,
    /// Scan blocks FROM to TO of one chain into the database, then exit
    #[arg(long, num_args = 3, value_names = ["CHAIN", "FROM", "TO"], requires = "db",
        conflicts_with_all = ["chains", "back", "once"])]
    backfill: Vec<String>,
    /// Serve the dashboard on this address, for example 127.0.0.1:8080
    #[arg(long, value_name = "ADDRESS", requires = "db", conflicts_with_all = ["once", "backfill"])]
    serve: Option<String>,
}

impl Args {
    /// The block range of --backfill, None if it is not valid.
    fn range(&self) -> Option<(u64, u64)> {
        let (from, to) = (
            self.backfill.get(1)?.parse().ok()?,
            self.backfill.get(2)?.parse().ok()?,
        );
        (1 <= from && from <= to).then_some((from, to))
    }
}

/// Rejects what Duration cannot hold: negative and non-finite values.
fn seconds(arg: &str) -> std::result::Result<Duration, String> {
    let seconds: f64 = arg.parse().map_err(|e| format!("{e}"))?;
    Duration::try_from_secs_f64(seconds).map_err(|e| e.to_string())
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
    /// Slot in progress: (slot, blocks so far, first block, hash of the block before it).
    /// None in the slot we joined, which is partial by construction.
    cur: Option<(u64, u64, u64, String)>,
    /// Completed slots not yet checked for being short, same layout as `cur`
    pending: VecDeque<(u64, u64, u64, String)>,
    /// Number of completed slots by block count; the most common count is the expected one
    counts: BTreeMap<u64, u64>,
    /// Totals since start, for the status line and the summary
    stats: Stats,
    last_status: Option<Instant>,
    last_summary: Instant,
    db: Option<Db>,
    /// First block of the scanned range this run extends in the database
    range_start: u64,
    /// Last block of the range to backfill, None when watching
    end: Option<u64>,
}

#[derive(Default)]
struct Stats {
    blocks: u64,
    missed_slots: u64,
    short_slots: u64,
    /// Slot of the first processed block
    first_slot: Option<u64>,
    /// (missed, short) slots by expected author, counted where they are logged
    authors: BTreeMap<String, (u64, u64)>,
    /// Size of the authority set last looked up
    set_size: u64,
    /// Missed slots in gaps too long to be attributed
    unattributed: u64,
}

impl Chain {
    fn new(
        &ChainConfig { name, url, prefix }: &ChainConfig,
        back: u64,
        db: Option<&Path>,
        range: Option<(u64, u64)>,
    ) -> Result<Self> {
        let db = db.map(Db::open).transpose()?;
        let resume = match (&db, range) {
            (Some(db), None) => db.latest_range(name)?,
            _ => None,
        };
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
            cur: None,
            pending: VecDeque::new(),
            counts: BTreeMap::new(),
            stats: Stats::default(),
            last_status: None,
            last_summary: Instant::now(),
            db,
            range_start: 0,
            end: range.map(|(_, to)| to),
        };
        (chain.range_start, chain.next) = match (range, resume) {
            (Some((from, _)), _) => (from, from.saturating_sub(RESUME_OVERLAP).max(1)),
            // carry on with the range scanned by the last run
            (None, Some((first, last))) => {
                (first, (last + 1).saturating_sub(RESUME_OVERLAP).max(first))
            }
            (None, None) => {
                let start = chain.finalized_number()?.saturating_sub(back).max(1);
                (start, start)
            }
        };
        info!(
            chain = name,
            start_block = chain.next,
            resumed = resume.is_some(),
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
        // a backfill stops there, or shortly after its range
        let finalized = finalized.min(self.end.map_or(u64::MAX, |end| end + RESUME_OVERLAP));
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
                if let Some((prev_slot, prev_hash)) = self.prev.clone() {
                    if slot != prev_slot {
                        // take() so that a retry of this block does not count the slot twice
                        if let Some(done) = self.cur.take() {
                            *self.counts.entry(done.1).or_default() += 1;
                            self.pending.push_back(done);
                        }
                        self.report_short(false)?;
                        if slot > prev_slot + 1 {
                            self.report(prev_slot + 1, slot - 1, number, &prev_hash)?;
                        }
                        self.cur = Some((slot, 0, number, prev_hash));
                    }
                    self.stats.missed_slots += slot.saturating_sub(prev_slot + 1);
                }
                if let Some(cur) = &mut self.cur {
                    cur.1 += 1;
                }
                self.stats.blocks += 1;
                self.stats.first_slot.get_or_insert(slot);
                self.prev = Some((slot, hash.to_string()));
                self.next = number + 1;
            }
            // after the findings of these blocks, so that a range marked as scanned has them
            // The blocks scanned around a backfilled range are not part of it.
            let scanned = (self.next - 1).min(self.end.unwrap_or(u64::MAX));
            if let Some(db) = self.db.as_ref().filter(|_| scanned >= self.range_start) {
                db.set_scanned(self.name, self.range_start, scanned)?;
            }
            self.log_status(finalized);
        }
        self.log_status(finalized);
        if self.last_summary.elapsed() >= SUMMARY_INTERVAL {
            self.last_summary = Instant::now();
            self.summary();
        }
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
        info!(
            chain = self.name,
            processed_up_to = self.next - 1,
            finalized,
            blocks = self.stats.blocks,
            missed_slots = self.stats.missed_slots,
            short_slots = self.stats.short_slots,
            "status"
        );
    }

    /// Store a finding, if there is a database. Storing twice is harmless, so this is
    /// done before logging: a failure is retried without repeating the log line.
    fn store(&self, finding: Finding) -> Result<()> {
        match &self.db {
            Some(db) => db.add_finding(self.name, &finding),
            None => Ok(()),
        }
    }

    fn slot_time(&self, slot: u64) -> String {
        DateTime::from_timestamp_millis((slot * self.slot_ms) as i64)
            .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_default()
    }

    /// Collator accounts of the authority set in the state of block `at`, in authority
    /// order. Session::Validators[i] owns Aura::Authorities[i] when both are read at the
    /// same block. Without usable accounts the Aura keys are returned, marked "aura key".
    fn authorities(&self, at: &str) -> Result<Vec<String>> {
        let calls = [
            ("state_getStorage", json!([AUTHORITIES_KEY, at])),
            ("state_getStorage", json!([VALIDATORS_KEY, at])),
        ];
        // A missing value (null) fails the whole batch, so ask again for the keys alone.
        let raw = rpc(&self.agent, self.url, &calls)
            .or_else(|_| rpc(&self.agent, self.url, &calls[..1]))?;
        let keys = hex_bytes(&raw[0])?;
        if keys.len() < 32 {
            return Err("empty authority set".into());
        }
        let accounts = raw.get(1).and_then(|v| hex_bytes(v).ok());
        // skips the SCALE length prefix
        let addresses = |raw: &[u8]| -> Vec<String> {
            raw[raw.len() % 32..]
                .chunks(32)
                .map(|key| ss58(key, self.prefix))
                .collect()
        };
        match accounts {
            // same byte length means same number of entries, both are 32 bytes each
            Some(accounts) if accounts.len() == keys.len() => Ok(addresses(&accounts)),
            _ => {
                warn!(
                    chain = self.name,
                    at, "no usable Session::Validators, reporting aura keys"
                );
                Ok(addresses(&keys)
                    .iter()
                    .map(|key| format!("aura key {key}"))
                    .collect())
            }
        }
    }

    /// Report the pending slots that have fewer blocks than the most common count.
    /// They are held back until MIN_SLOTS slots are known, unless `force` is set.
    fn report_short(&mut self, force: bool) -> Result<()> {
        if self.counts.values().sum::<u64>() < MIN_SLOTS && !force {
            return Ok(());
        }
        // ties go to the larger count
        let expected = self.counts.iter().max_by_key(|(_, seen)| **seen);
        let Some((&expected, _)) = expected else {
            return Ok(());
        };
        // A slot is removed only once it is logged, so a retry does not repeat lines.
        while let Some((slot, count, first, parent)) = self.pending.front() {
            if *count < expected {
                // The author is checked against the state of the parent of its first block.
                let authorities = self.authorities(parent)?;
                let author = &authorities[*slot as usize % authorities.len()];
                self.store(Finding {
                    kind: "short",
                    slot: *slot,
                    last_slot: *slot,
                    time_ms: slot * self.slot_ms,
                    author: Some(author),
                    first_block: *first,
                    last_block: first + count - 1,
                    blocks: Some(*count),
                    expected: Some(expected),
                })?;
                info!(
                    chain = self.name,
                    slot,
                    slot_time = self.slot_time(*slot),
                    author,
                    blocks = count,
                    expected,
                    first_block = first,
                    last_block = first + count - 1,
                    "short slot"
                );
                self.stats.short_slots += 1;
                self.stats.authors.entry(author.clone()).or_default().1 += 1;
                self.stats.set_size = authorities.len() as u64;
            }
            self.pending.pop_front();
        }
        Ok(())
    }

    /// Slots first..=last are empty; `number` is the block right after the gap and
    /// `prev_hash` the hash of the block right before it.
    fn report(&mut self, first: u64, last: u64, number: u64, prev_hash: &str) -> Result<()> {
        let name = self.name;
        // the gap is between these two blocks
        let (prev_block, next_block) = (number - 1, number);
        if last - first >= MAX_GAP_LINES {
            let (slot_time, count) = (self.slot_time(first), last - first + 1);
            self.store(Finding {
                kind: "gap",
                slot: first,
                last_slot: last,
                time_ms: first * self.slot_ms,
                author: None,
                first_block: prev_block,
                last_block: next_block,
                blocks: None,
                expected: None,
            })?;
            warn!(
                chain = name,
                first_slot = first,
                last_slot = last,
                slots = count,
                slot_time,
                prev_block,
                next_block,
                "missed slots"
            );
            self.stats.unattributed += count;
            return Ok(());
        }
        // The authority set in force is the one in the state of the block before the gap.
        let authorities = self.authorities(prev_hash)?;
        // all of them before the first line is logged, see store()
        for slot in first..=last {
            self.store(Finding {
                kind: "missed",
                slot,
                last_slot: slot,
                time_ms: slot * self.slot_ms,
                author: Some(&authorities[slot as usize % authorities.len()]),
                first_block: prev_block,
                last_block: next_block,
                blocks: None,
                expected: None,
            })?;
        }
        for slot in first..=last {
            let author = &authorities[slot as usize % authorities.len()];
            warn!(
                chain = name,
                slot,
                slot_time = self.slot_time(slot),
                author,
                prev_block,
                next_block,
                "missed slot"
            );
            self.stats.authors.entry(author.clone()).or_default().0 += 1;
        }
        self.stats.set_size = authorities.len() as u64;
        Ok(())
    }

    /// Log the totals per author since start, worst first. The slot time is that of the
    /// last processed slot.
    fn summary(&self) {
        let (Some(first), Some((last, _))) = (self.stats.first_slot, &self.prev) else {
            return;
        };
        let (slot_time, chain, slots) = (self.slot_time(*last), self.name, last - first + 1);
        let stats = &self.stats;
        if stats.authors.is_empty() && stats.unattributed == 0 {
            // a line rather than silence, which would look like a chain that was not reached
            info!(chain, slot_time, slots, missed = 0, short = 0, "summary");
            return;
        }
        // Approximate: assumes the set did not change and ignores where the range starts.
        let expected = slots.div_ceil(stats.set_size.max(1));
        let mut authors: Vec<_> = stats.authors.iter().collect();
        authors.sort_by_key(|(_, counts)| std::cmp::Reverse(**counts));
        for (author, (missed, short)) in authors {
            info!(chain, slot_time, author, missed, expected, short, "summary");
        }
        if stats.unattributed > 0 {
            info!(
                chain,
                slot_time,
                unattributed_missed = stats.unattributed,
                "summary"
            );
        }
    }
}

/// Poll one chain: forever when watching, once with --once or --backfill. Returns the
/// chain, if it was reached, and whether a poll failed.
fn poll(config: &ChainConfig, args: &Args) -> (Option<Chain>, bool) {
    // The chain is created on first successful contact.
    let mut chain: Option<Chain> = None;
    let mut failed = false;
    loop {
        let result = match &mut chain {
            Some(chain) => chain.catch_up(),
            None => Chain::new(config, args.back, args.db.as_deref(), args.range()).and_then(
                |mut new| {
                    let result = new.catch_up();
                    chain = Some(new);
                    result
                },
            ),
        };
        if let Err(e) = result {
            // keep going, retry on the next poll
            warn!(chain = config.name, error = %e, "poll failed");
            failed = true;
        }
        if args.once || !args.backfill.is_empty() {
            return (chain, failed);
        }
        thread::sleep(args.poll);
    }
}

fn main() {
    let args = Args::parse();
    // Everything the tool reports is logged to stderr, findings included, so that they
    // are in one stream with the status lines and the failures, in time order.
    // Everything logs at info; RUST_LOG adds to that, e.g. RUST_LOG=missed_aura_slots=debug.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(EnvFilter::new(format!(
            "info,{}",
            std::env::var("RUST_LOG").unwrap_or_default()
        )))
        .init();
    let known = || CHAINS.iter().map(|c| c.name).collect::<Vec<_>>().join(", ");
    if !args.backfill.is_empty() && args.range().is_none() {
        eprintln!("--backfill needs block numbers with 1 <= FROM <= TO");
        std::process::exit(2);
    }
    // a backfill is for the one chain it names
    let chains = match args.backfill.first() {
        Some(chain) => std::slice::from_ref(chain),
        None => &args.chains[..],
    };
    if let Some(unknown) = chains
        .iter()
        .find(|name| !CHAINS.iter().any(|c| c.name == *name))
    {
        eprintln!("unknown chain '{unknown}', known chains: {}", known());
        std::process::exit(2);
    }
    // Fail now rather than in every thread, and create the file before they all open it.
    if let Some(Err(e)) = args.db.as_deref().map(Db::open) {
        eprintln!("cannot open the database: {e}");
        std::process::exit(2);
    }
    let server = args.serve.as_deref().map(tiny_http::Server::http);
    let server = server.transpose().unwrap_or_else(|e| {
        eprintln!("cannot serve the dashboard: {e}");
        std::process::exit(2);
    });
    let configs: Vec<_> = CHAINS
        .iter()
        .filter(|c| chains.is_empty() || chains.iter().any(|name| name == c.name))
        .collect();
    // One thread per chain, so that a slow endpoint does not delay the others.
    let results: Vec<_> = thread::scope(|s| {
        if let (Some(server), Some(db)) = (&server, &args.db) {
            s.spawn(move || {
                // as with a panic: do not carry on without a part that was asked for
                if let Err(e) = web::serve(server, db) {
                    eprintln!("dashboard stopped: {e}");
                    std::process::exit(1);
                }
            });
        }
        let threads: Vec<_> = configs
            .iter()
            .map(|&config| s.spawn(|| poll(config, &args)))
            .collect();
        // a panic aborts the process (see Cargo.toml), so join cannot fail
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });

    // only --once and --backfill get here
    let mut failed = false;
    for (config, (mut chain, poll_failed)) in configs.iter().zip(results) {
        failed |= poll_failed;
        // too few slots to be sure of the expected count, report with what is known
        if let Some(Err(e)) = chain.as_mut().map(|c| c.report_short(true)) {
            warn!(chain = config.name, error = %e, "short slot report failed");
            failed = true;
        }
        if let (Some(chain), Some((_, to))) = (&chain, args.range()) {
            if chain.next <= to {
                // the chain is not that long yet, or the scan failed on the way
                let scanned_up_to = chain.next - 1;
                warn!(
                    chain = config.name,
                    scanned_up_to, to, "range not scanned to its end"
                );
                failed = true;
            }
        }
        match chain {
            Some(chain) => chain.summary(),
            // a line rather than silence, so that the summaries cover every chain
            None => warn!(chain = config.name, "chain not checked, never reached"),
        }
    }
    if failed {
        std::process::exit(1);
    }
}
