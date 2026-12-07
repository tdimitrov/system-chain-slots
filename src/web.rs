//! The dashboard: one page, and the JSON it reads from the database.

use crate::{
    db::{Db, Filter},
    Result, CHAINS,
};
use serde_json::json;
use std::{collections::BTreeMap, path::Path};
use tiny_http::{Header, Response, Server};
use tracing::warn;

const PAGE: &str = include_str!("dashboard.html");
/// Findings sent when the page does not ask for a number
const DEFAULT_LIMIT: u64 = 200;
/// Most findings sent in one reply
const MAX_LIMIT: u64 = 1000;

/// Answer requests forever. Returns only if the database cannot be opened.
pub fn serve(server: &Server, db: &Path) -> Result<()> {
    let db = Db::open(db)?;
    for request in server.incoming_requests() {
        let (status, content_type, body) = match reply(&db, request.url()) {
            Ok(Some((content_type, body))) => (200, content_type, body),
            Ok(None) => (404, "text/plain", "not found".to_string()),
            // the only errors are bad parameters, apart from a broken database
            Err(e) => (400, "text/plain", e.to_string()),
        };
        let header = Header::from_bytes("Content-Type", content_type).expect("valid header");
        let response = Response::from_string(body)
            .with_status_code(status)
            .with_header(header);
        if let Err(e) = request.respond(response) {
            warn!(error = %e, "dashboard reply not sent");
        }
    }
    Ok(())
}

/// Content type and body for `url`, None if there is no such page.
fn reply(db: &Db, url: &str) -> Result<Option<(&'static str, String)>> {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    // The values are chain names and numbers, so nothing needs decoding. An empty value
    // is the same as none.
    let params: BTreeMap<&str, &str> = query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .filter(|(_, value)| !value.is_empty())
        .collect();
    let number = |name: &str| -> Result<Option<u64>> {
        let parsed = params.get(name).map(|value| value.parse());
        Ok(parsed.transpose().map_err(|e| format!("{name}: {e}"))?)
    };
    let body = match path {
        "/" => return Ok(Some(("text/html; charset=utf-8", PAGE.to_string()))),
        // every known chain with its scanned block ranges
        "/api/chains" => {
            let chains = CHAINS
                .iter()
                .map(|chain| Ok(json!({"name": chain.name, "coverage": db.coverage(chain.name)?})));
            json!(chains.collect::<Result<Vec<_>>>()?)
        }
        // The newest findings, optionally of one chain, kind and block range. With a
        // block range the totals per author come along, as they are not cut off by the limit.
        "/api/findings" => {
            let filter = Filter {
                chain: params.get("chain").copied(),
                short: match params.get("kind").copied() {
                    None => None,
                    Some("short") => Some(true),
                    Some("missed") => Some(false),
                    Some(other) => return Err(format!("kind: unknown value '{other}'").into()),
                },
                from: number("from")?,
                to: number("to")?,
            };
            let limit = number("limit")?.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT);
            let mut body = json!({"findings": db.findings(&filter, limit)?, "limit": limit});
            if filter.from.is_some() || filter.to.is_some() {
                body["summary"] = db.summary(&filter)?;
            }
            body
        }
        _ => return Ok(None),
    };
    Ok(Some(("application/json", body.to_string())))
}
