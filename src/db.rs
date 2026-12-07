//! SQLite storage: the findings, and the block ranges that were scanned for them.

use crate::Result;
use rusqlite::{params, Connection, OptionalExtension};
use std::{path::Path, time::Duration};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS findings (
    id          INTEGER PRIMARY KEY,
    chain       TEXT NOT NULL,
    -- 'missed', 'short', or 'gap': a run of missed slots too long to be attributed
    kind        TEXT NOT NULL,
    -- first slot of a gap
    slot        INTEGER NOT NULL,
    -- same as slot, except for a gap
    last_slot   INTEGER NOT NULL,
    -- start of the slot, unix time in milliseconds
    time_ms     INTEGER NOT NULL,
    -- expected author, NULL for a gap
    author      TEXT,
    -- missed and gap: the blocks before and after the empty slots
    -- short: the first and last block of the slot
    first_block INTEGER NOT NULL,
    last_block  INTEGER NOT NULL,
    -- short only: blocks in the slot and the usual number
    blocks      INTEGER,
    expected    INTEGER,
    -- a block range can be scanned again without repeating its findings
    UNIQUE (chain, kind, slot)
);
CREATE INDEX IF NOT EXISTS findings_blocks ON findings (chain, first_block);
-- Block ranges that were scanned. A range without findings had none.
CREATE TABLE IF NOT EXISTS coverage (
    chain       TEXT NOT NULL,
    first_block INTEGER NOT NULL,
    last_block  INTEGER NOT NULL,
    PRIMARY KEY (chain, first_block)
);
";

pub struct Finding<'a> {
    pub kind: &'a str,
    pub slot: u64,
    pub last_slot: u64,
    pub time_ms: u64,
    pub author: Option<&'a str>,
    pub first_block: u64,
    pub last_block: u64,
    pub blocks: Option<u64>,
    pub expected: Option<u64>,
}

pub struct Db(Connection);

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        let db = Connection::open(path)?;
        // every chain thread has its own connection, and they write at the same time
        db.busy_timeout(Duration::from_secs(30))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.execute_batch(SCHEMA)?;
        Ok(Db(db))
    }

    /// Store a finding, unless it is already there.
    pub fn add_finding(&self, chain: &str, f: &Finding) -> Result<()> {
        self.0.execute(
            "INSERT OR IGNORE INTO findings (chain, kind, slot, last_slot, time_ms, author,
                 first_block, last_block, blocks, expected)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                chain,
                f.kind,
                f.slot,
                f.last_slot,
                f.time_ms,
                f.author,
                f.first_block,
                f.last_block,
                f.blocks,
                f.expected
            ],
        )?;
        Ok(())
    }

    /// The scanned range of `chain` that ends last, as (first block, last block).
    pub fn latest_range(&self, chain: &str) -> Result<Option<(u64, u64)>> {
        Ok(self
            .0
            .query_row(
                "SELECT first_block, last_block FROM coverage WHERE chain = ?1
                 ORDER BY last_block DESC LIMIT 1",
                [chain],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    /// Record that the range starting at `first` is scanned up to `last`. It never shrinks.
    pub fn set_scanned(&self, chain: &str, first: u64, last: u64) -> Result<()> {
        self.0.execute(
            "INSERT INTO coverage (chain, first_block, last_block) VALUES (?1, ?2, ?3)
             ON CONFLICT (chain, first_block)
             DO UPDATE SET last_block = max(last_block, excluded.last_block)",
            params![chain, first, last],
        )?;
        Ok(())
    }
}
