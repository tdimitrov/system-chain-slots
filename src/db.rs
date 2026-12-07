//! SQLite storage: the findings, and the block ranges that were scanned for them.

use crate::Result;
use rusqlite::{params, params_from_iter, types::Value as Sql, Connection, OptionalExtension};
use serde_json::{json, Value};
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
CREATE INDEX IF NOT EXISTS findings_time ON findings (time_ms);
CREATE INDEX IF NOT EXISTS findings_chain_time ON findings (chain, time_ms);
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

/// Which findings to read; a field that is None does not restrict them.
#[derive(Default)]
pub struct Filter<'a> {
    pub chain: Option<&'a str>,
    /// Short slots only, or missed slots and gaps only
    pub short: Option<bool>,
    /// The blocks of the finding are all in from..=to, as if only that range was scanned
    pub from: Option<u64>,
    pub to: Option<u64>,
}

impl Filter<'_> {
    /// The condition for a WHERE and the values of its parameters.
    fn sql(&self) -> (String, Vec<Sql>) {
        let mut conditions = vec!["1".to_string()];
        let mut values = Vec::new();
        let mut add = |condition: &str, value: Sql| {
            values.push(value);
            conditions.push(format!("{condition} ?{}", values.len()));
        };
        if let Some(chain) = self.chain {
            add("chain =", Sql::Text(chain.to_string()));
        }
        if let Some(from) = self.from {
            add("first_block >=", Sql::Integer(from as i64));
        }
        if let Some(to) = self.to {
            add("last_block <=", Sql::Integer(to as i64));
        }
        match self.short {
            Some(true) => conditions.push("kind = 'short'".to_string()),
            Some(false) => conditions.push("kind != 'short'".to_string()),
            None => {}
        }
        (conditions.join(" AND "), values)
    }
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

    /// The newest findings that pass the filter, at most `limit`, as JSON objects with
    /// the columns of the table.
    pub fn findings(&self, filter: &Filter, limit: u64) -> Result<Vec<Value>> {
        let (conditions, values) = filter.sql();
        let mut query = self.0.prepare(&format!(
            "SELECT id, chain, kind, slot, last_slot, time_ms, author, first_block, last_block,
                 blocks, expected
             FROM findings WHERE {conditions} ORDER BY time_ms DESC, id DESC LIMIT {limit}"
        ))?;
        let rows = query.query_map(params_from_iter(values), |row| {
            Ok(json!({
                "id": row.get::<_, u64>(0)?,
                "chain": row.get::<_, String>(1)?,
                "kind": row.get::<_, String>(2)?,
                "slot": row.get::<_, u64>(3)?,
                "last_slot": row.get::<_, u64>(4)?,
                "time_ms": row.get::<_, u64>(5)?,
                "author": row.get::<_, Option<String>>(6)?,
                "first_block": row.get::<_, u64>(7)?,
                "last_block": row.get::<_, u64>(8)?,
                "blocks": row.get::<_, Option<u64>>(9)?,
                "expected": row.get::<_, Option<u64>>(10)?,
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Missed and short slots per author for the findings that pass the filter, worst
    /// first, and the number of missed slots in gaps, which have no author.
    pub fn summary(&self, filter: &Filter) -> Result<Value> {
        let (conditions, values) = filter.sql();
        let mut query = self.0.prepare(&format!(
            "SELECT author, sum(kind = 'missed'), sum(kind = 'short')
             FROM findings WHERE {conditions} AND kind != 'gap'
             GROUP BY author ORDER BY 2 DESC, 3 DESC"
        ))?;
        let authors = query
            .query_map(params_from_iter(values.clone()), |row| {
                Ok(json!({
                    "author": row.get::<_, Option<String>>(0)?,
                    "missed": row.get::<_, u64>(1)?,
                    "short": row.get::<_, u64>(2)?,
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let unattributed: u64 = self.0.query_row(
            &format!(
                "SELECT coalesce(sum(last_slot - slot + 1), 0)
                 FROM findings WHERE {conditions} AND kind = 'gap'"
            ),
            params_from_iter(values),
            |row| row.get(0),
        )?;
        Ok(json!({"authors": authors, "unattributed": unattributed}))
    }

    /// The scanned block ranges of `chain` in block order, with the ranges that overlap
    /// or touch joined into one.
    pub fn coverage(&self, chain: &str) -> Result<Vec<(u64, u64)>> {
        let mut query = self.0.prepare(
            "SELECT first_block, last_block FROM coverage WHERE chain = ?1 ORDER BY first_block",
        )?;
        let rows = query.query_map([chain], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        for row in rows {
            let (first, last) = row?;
            match ranges.last_mut() {
                Some(range) if first <= range.1 + 1 => range.1 = range.1.max(last),
                _ => ranges.push((first, last)),
            }
        }
        Ok(ranges)
    }
}
