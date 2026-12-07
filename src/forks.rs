//! Fork tracking: a subscription that records every block a node imports, so that the
//! blocks which do not end up finalized (orphans) can be told apart.

use crate::{
    rpc::{aura_slot, block_number, header_hash, str_of},
    Result,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::ErrorKind,
    net::{TcpStream, ToSocketAddrs},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tracing::{debug, info, warn};
use tungstenite::Message;

/// Timeout for connecting and writing to a head subscription
const WS_TIMEOUT: Duration = Duration::from_secs(10);
/// A head subscription that is silent for this long gets a ping. Also the timeout of
/// each read during the connection handshake.
const WS_IDLE: Duration = Duration::from_secs(3);
/// Reconnect a head subscription after this many pings in a row without any reply
const WS_MAX_UNANSWERED_PINGS: u32 = 2;
/// A head subscription that had worked reconnects at once. While reconnecting keeps
/// failing, the pause starts here and doubles after every attempt, up to the maximum.
const WS_RECONNECT_DELAY_MIN: Duration = Duration::from_secs(1);
const WS_RECONNECT_DELAY_MAX: Duration = Duration::from_secs(30);
/// A block may still arrive this long after its slot has ended. A slot is only said to
/// have had no block if the subscription was heard from later than that.
const SLOT_GRACE: Duration = Duration::from_secs(12);

/// A block seen on the head subscription.
#[derive(Clone)]
pub struct Head {
    pub number: u64,
    pub slot: u64,
    pub hash: String,
    pub parent: String,
}

/// Blocks seen but not finalized yet, shared with the subscription thread.
#[derive(Default)]
struct Unfinalized {
    /// By block hash
    heads: HashMap<String, Head>,
    /// Slot of the first head received since the subscription (re)connected, None while
    /// it is down. Only later slots can be said to have had no block.
    watching_from: Option<u64>,
    /// When the subscription last received anything, pongs included. Until the tool
    /// notices a dead connection, this is what tells how far it really listened.
    last_heard: Option<SystemTime>,
}

/// The seen blocks of one chain that are not finalized yet.
pub struct ForkTracker {
    unfinalized: Arc<Mutex<Unfinalized>>,
    slot_ms: u64,
}

/// What the tracker knows about a slot without a finalized block.
pub enum MissedSlot<'a> {
    /// A block for the slot was seen. It can no longer be finalized.
    Orphaned(&'a Head),
    /// The subscription was listening and no block came.
    NotSeen,
    /// The subscription was not listening for the whole slot.
    Unknown,
}

/// The tracker's view at the time one finalized block is processed.
pub struct Seen {
    /// The seen blocks other than that finalized block
    others: Vec<Head>,
    /// The slots (after the first, up to and including the second) during which the
    /// subscription was certainly listening.
    watched: Option<(u64, u64)>,
}

impl Seen {
    /// The blocks that lost against the finalized block of height `number`.
    pub fn orphans_at(&self, number: u64) -> impl Iterator<Item = &Head> {
        self.others.iter().filter(move |h| h.number == number)
    }

    /// `slot` must be one without a finalized block.
    pub fn missed_slot(&self, slot: u64) -> MissedSlot<'_> {
        match self.others.iter().find(|h| h.slot == slot) {
            // There was an unfinalized block at this slot
            Some(orphan) => MissedSlot::Orphaned(orphan),
            // We were active during the slot and we saw no forks
            None if self
                .watched
                .is_some_and(|(from, to)| slot > from && slot <= to) =>
            {
                MissedSlot::NotSeen
            }
            None => MissedSlot::Unknown,
        }
    }
}

impl ForkTracker {
    /// A tracker that sees nothing until `follow` is called.
    pub fn new(slot_ms: u64) -> Self {
        ForkTracker {
            unfinalized: Default::default(),
            slot_ms,
        }
    }

    /// Start recording, in a background thread, every block the node at `url` imports.
    pub fn follow(&self, name: &'static str, url: &'static str) {
        let unfinalized = self.unfinalized.clone();
        thread::spawn(move || follow_heads(name, url, unfinalized));
    }

    /// The view for processing the finalized block `hash`. Seen blocks at its height, or
    /// in a slot missed before it, can no longer be finalized: they are orphans.
    pub fn seen_besides(&self, hash: &str) -> Seen {
        let unfinalized = self.unfinalized.lock().unwrap();
        Seen {
            others: unfinalized
                .heads
                .values()
                .filter(|h| h.hash != hash)
                .cloned()
                .collect(),
            watched: self.watched_slots(&unfinalized),
        }
    }

    /// Forget the seen blocks up to the finalized height `number`.
    pub fn finalized(&self, number: u64) {
        self.unfinalized
            .lock()
            .unwrap()
            .heads
            .retain(|_, h| h.number > number);
    }

    /// Number of seen blocks not finalized yet, and whether the subscription is delivering.
    pub fn status(&self) -> (usize, bool) {
        let unfinalized = self.unfinalized.lock().unwrap();
        (unfinalized.heads.len(), unfinalized.watching_from.is_some())
    }

    fn watched_slots(&self, unfinalized: &Unfinalized) -> Option<(u64, u64)> {
        let from = unfinalized.watching_from?;
        let heard = unfinalized.last_heard?.duration_since(UNIX_EPOCH).ok()?;
        // The last slot that ended at least SLOT_GRACE before the subscription was last heard.
        let to =
            (heard.saturating_sub(SLOT_GRACE).as_millis() as u64 / self.slot_ms).checked_sub(1)?;
        Some((from, to))
    }
}

/// Keep `unfinalized` filled with every block the node imports, forks included.
fn follow_heads(name: &'static str, url: &'static str, unfinalized: Arc<Mutex<Unfinalized>>) {
    let mut delay = Duration::ZERO;
    loop {
        let result = subscribe_heads(name, url, &unfinalized);
        // It worked if it delivered at least one head.
        let worked = unfinalized.lock().unwrap().watching_from.take().is_some();
        delay = if worked {
            Duration::ZERO
        } else {
            (delay * 2).clamp(WS_RECONNECT_DELAY_MIN, WS_RECONNECT_DELAY_MAX)
        };
        if let Err(e) = result {
            warn!(chain = name, error = %e, retry_in = ?delay, "head subscription failed, reconnecting");
        }
        thread::sleep(delay);
    }
}

fn subscribe_heads(name: &str, url: &str, unfinalized: &Mutex<Unfinalized>) -> Result<()> {
    let url = url.replacen("http", "ws", 1); // https -> wss
    let uri: tungstenite::http::Uri = url.parse()?;
    let port = uri
        .port_u16()
        .unwrap_or(if uri.scheme_str() == Some("wss") {
            443
        } else {
            80
        });
    let address = (uri.host().ok_or("no host in url")?, port)
        .to_socket_addrs()?
        .next()
        .ok_or("cannot resolve host")?;
    // Every step has a timeout, so a dead peer can never block this thread for good.
    let stream = TcpStream::connect_timeout(&address, WS_TIMEOUT)?;
    stream.set_read_timeout(Some(WS_IDLE))?;
    stream.set_write_timeout(Some(WS_TIMEOUT))?;
    let (mut socket, _) = tungstenite::client_tls(url.as_str(), stream)?;
    let request =
        json!({"jsonrpc": "2.0", "id": 1, "method": "chain_subscribeAllHeads", "params": []});
    socket.send(Message::text(request.to_string()))?;
    info!(chain = name, "head subscription connected");
    let mut unanswered_pings = 0;
    loop {
        let message = match socket.read() {
            Ok(message) => message,
            // Nothing arrived for WS_IDLE: check that the peer is still there. Its pong
            // (or any other message) resets the count.
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                if unanswered_pings == WS_MAX_UNANSWERED_PINGS {
                    return Err("connection is silent, no reply to pings".into());
                }
                socket.send(Message::Ping(Default::default()))?;
                unanswered_pings += 1;
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        unanswered_pings = 0;
        unfinalized.lock().unwrap().last_heard = Some(SystemTime::now());
        if !message.is_text() {
            continue;
        }
        let message: Value = serde_json::from_str(message.to_text()?)?;
        if !message["error"].is_null() {
            return Err(format!("rpc error: {}", message["error"]).into());
        }
        let header = &message["params"]["result"];
        if header.is_null() {
            continue; // the reply to the subscribe request
        }
        let head = Head {
            number: block_number(header)?,
            slot: aura_slot(header)?,
            hash: header_hash(header)?,
            parent: str_of(&header["parentHash"])?.to_string(),
        };
        debug!(chain = name, number = head.number, slot = head.slot, hash = %head.hash, "new head");
        let mut unfinalized = unfinalized.lock().unwrap();
        unfinalized.watching_from.get_or_insert(head.slot);
        unfinalized.heads.insert(head.hash.clone(), head);
    }
}
