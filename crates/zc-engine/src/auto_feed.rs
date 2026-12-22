//! Event sources for auto clips: CS2 posts its state to a local port (Game State Integration),
//! and War Thunder serves its kill feed on a local port that is polled, and Rainbow Six Siege
//! writes a replay file per round that is read once the round is over. They turn what they see
//! into event ids from [`zc_core::auto_clip`] and hand them to the engine as
//! [`Command::AutoClip`] (or [`Command::AutoClipAgo`] for Siege's late reports). Nothing here
//! touches the game: CS2 and War Thunder are their own public interfaces on 127.0.0.1, Siege's
//! replays are files the game saves itself. Deadlock has no such interface, so its kill banner is
//! read off the captured frames with OCR (see [`RegionReader`]).

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use zc_core::Hns;
use zc_core::auto_clip::{AutoGame, CS2_PORT};
use zc_core::control::Command;
use zc_core::ports::RegionReader;
use zc_core::r6_replay;
use zc_core::settings::Settings;

/// War Thunder's local API port.
const WT_PORT: u16 = 8111;
/// How often War Thunder's kill feed is polled.
const WT_POLL: Duration = Duration::from_millis(500);
/// How often the Deadlock kill banner region is read.
// Once a second: the banner stays up for seconds, and OCR is the costliest thing a feed does.
const DL_POLL: Duration = Duration::from_secs(1);
/// Fewest time between two Deadlock kills: a banner stays up for a few seconds, and OCR may drop
/// out and back in while it does.
const DL_COOLDOWN: Duration = Duration::from_secs(2);
// UNVERIFIED, TUNE ME: nobody has checked these against real Deadlock frames. If no clips
// appear, or the wrong things make them, change the two constants below and nothing else.
/// Where the kill banner is: `[x, y, width, height]` as fractions of the frame. A guess: the
/// upper right, where kill-feed lines usually sit.
const DL_REGION: [f32; 4] = [0.65, 0.05, 0.34, 0.25];
/// Lower-case words that show the player just got a kill. Matched with letters and digits only,
/// so spacing and punctuation OCR gets wrong do not matter. Guesses at the banner wording.
const DL_KEYWORDS: [&str; 2] = ["you killed", "enemy slain"];
/// How often Siege's replay folder is scanned.
const SIEGE_POLL: Duration = Duration::from_secs(1);
/// Scans a replay file must stay the same size for before the round counts as over (so ~2–3 s).
const SIEGE_STABLE_POLLS: u8 = 2;
/// Maximum failed read/parse retries for a Siege `.rec` before giving up.
const SIEGE_MAX_RETRIES: u8 = 5;
/// The longest request body read from CS2.
const MAX_BODY: usize = 1 << 20;
/// The longest request headers read from CS2.
const MAX_HEAD: usize = 16 << 10;
/// Longest one CS2 request may take to arrive: a trickling client must not hold the listener.
const CS2_REQUEST_TIME: Duration = Duration::from_secs(2);
/// Most kills (or headshots) one payload can add.
const MAX_NEW_KILLS: usize = 10;

/// Where events go: the engine's inbox.
pub(crate) type Sink = Arc<dyn Fn(Command) + Send + Sync>;

// ---------------------------------------------------------------------------
// CS2
// ---------------------------------------------------------------------------

/// What one CS2 payload says about the local player.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Cs2Snap {
    kills: i64,
    deaths: i64,
    mvps: i64,
    round_kills: i64,
    round_hs: i64,
}

#[derive(Clone, Copy, Debug)]
struct RoundKill {
    at: Instant,
    headshot: bool,
}

/// Output of [`Cs2Tracker::on_payload_at`].
#[derive(Debug, Default)]
pub(crate) struct Cs2Batch {
    pub(crate) events: Vec<(&'static str, Duration)>,
    pub(crate) full_round: bool,
}

/// Turns CS2's stream of payloads into events by comparing each with the one before.
#[derive(Default)]
pub(crate) struct Cs2Tracker {
    map: String,
    bomb: String,
    round_phase: String,
    prev: Option<Cs2Snap>,
    /// A payload for this map was handled, so a new bomb state is news even while dead.
    seen_map: bool,
    round_kills: Vec<RoundKill>,
}

impl Cs2Tracker {
    /// The events one payload caused (as `(event_id, ago)` pairs). `token` is the secret in our
    /// config file.
    pub(crate) fn on_payload_at(
        &mut self,
        body: &str,
        token: &str,
        now: Instant,
        wanted: &[String],
    ) -> Cs2Batch {
        let Ok(v) = serde_json::from_str::<Value>(body) else { return Cs2Batch::default() };
        if token.is_empty() || v["auth"]["token"].as_str() != Some(token) {
            return Cs2Batch::default();
        }
        let map_phase = v["map"]["phase"].as_str().unwrap_or_default();
        let round_phase = v["round"]["phase"].as_str().unwrap_or_default();
        if map_phase.eq_ignore_ascii_case("warmup") || round_phase.eq_ignore_ascii_case("warmup") {
            return Cs2Batch::default();
        }

        let map_name = v["map"]["name"].as_str().unwrap_or_default();
        if !map_name.is_empty() && !self.map.is_empty() && self.map != map_name {
            self.map = map_name.to_owned();
            self.prev = None;
            self.seen_map = false;
            self.bomb.clear();
            self.round_phase.clear();
            self.round_kills.clear();
        } else if !map_name.is_empty() && self.map.is_empty() {
            self.map = map_name.to_owned();
        }

        let mut out: Vec<(&'static str, Duration)> = Vec::new();

        // Track round phase & bomb state even while dead/spectating.
        if !round_phase.is_empty() && self.round_phase != round_phase {
            if round_phase.eq_ignore_ascii_case("freezetime") {
                if let Some(p) = &mut self.prev {
                    p.round_kills = 0;
                    p.round_hs = 0;
                }
                self.round_kills.clear();
            }
            self.round_phase = round_phase.to_owned();
        }

        let bomb = v["round"]["bomb"].as_str().unwrap_or_default().to_ascii_lowercase();
        if !bomb.is_empty() && bomb != self.bomb {
            if !self.bomb.is_empty() || self.seen_map {
                match bomb.as_str() {
                    "planted" if wanted.iter().any(|e| e == "bomb_planted") => {
                        out.push(("bomb_planted", Duration::ZERO));
                    }
                    "defused" if wanted.iter().any(|e| e == "bomb_defused") => {
                        out.push(("bomb_defused", Duration::ZERO));
                    }
                    _ => {}
                }
            }
            self.bomb = bomb;
        } else if bomb.is_empty() && !self.bomb.is_empty() {
            self.bomb.clear();
        }
        self.seen_map |= !map_name.is_empty();

        let (Some(me), Some(who)) =
            (v["provider"]["steamid"].as_str(), v["player"]["steamid"].as_str())
        else {
            return Cs2Batch { events: out, full_round: false };
        };
        if me != who {
            // Watching someone else: keep map/bomb/phase, reset personal counters.
            self.prev = None;
            return Cs2Batch { events: out, full_round: false };
        }
        let (state, stats) = (&v["player"]["state"], &v["player"]["match_stats"]);
        if !state.is_object() || !stats.is_object() {
            return Cs2Batch { events: out, full_round: false };
        }
        let n = |x: &Value| x.as_i64().unwrap_or(0);
        let snap = Cs2Snap {
            kills: n(&stats["kills"]),
            deaths: n(&stats["deaths"]),
            mvps: n(&stats["mvps"]),
            round_kills: n(&state["round_kills"]),
            round_hs: n(&state["round_killhs"]),
        };
        let Some(prev) = self.prev.replace(snap.clone()) else {
            return Cs2Batch { events: out, full_round: false };
        };
        // A new match starts the counters over: that is a new baseline, not events.
        if snap.kills < prev.kills || snap.deaths < prev.deaths || snap.mvps < prev.mvps {
            self.round_kills.clear();
            return Cs2Batch { events: out, full_round: false };
        }
        // Reset round kill history if `round_kills` dropped (even if `freezetime` was skipped).
        if snap.round_kills < prev.round_kills {
            self.round_kills.clear();
        }

        let want = |id: &str| wanted.iter().any(|e| e == id);
        let got_kill = snap.kills > prev.kills;
        let got_hs = snap.round_hs > prev.round_hs;
        if got_kill {
            let count =
                |d: i64| usize::try_from(d.max(0)).map_or(MAX_NEW_KILLS, |d| d.min(MAX_NEW_KILLS));
            let new_kills = count(snap.kills.saturating_sub(prev.kills));
            let new_hs = count(snap.round_hs.saturating_sub(prev.round_hs));
            for i in 0..new_kills {
                self.round_kills.push(RoundKill { at: now, headshot: i < new_hs });
            }
        }
        let is_multi = snap.round_kills > prev.round_kills && (2..=4).contains(&snap.round_kills);
        let is_ace = snap.round_kills > prev.round_kills && snap.round_kills >= 5;

        let kill_triggered = (got_kill && want("kill"))
            || (got_hs && want("headshot"))
            || (is_multi && want("multi_kill"))
            || (is_ace && want("ace"));
        let full_round = kill_triggered
            && (2..=5).contains(&snap.round_kills)
            && (want("multi_kill") || (is_ace && want("ace")));
        if kill_triggered {
            if full_round {
                for rk in &self.round_kills {
                    let ago = now.saturating_duration_since(rk.at);
                    out.push(("kill", ago));
                    if rk.headshot {
                        out.push(("headshot", ago));
                    }
                }
            } else {
                if got_kill {
                    out.push(("kill", Duration::ZERO));
                }
                if got_hs {
                    out.push(("headshot", Duration::ZERO));
                }
            }
            if is_ace {
                out.push(("ace", Duration::ZERO));
            } else if is_multi {
                out.push(("multi_kill", Duration::ZERO));
            }
        }
        if snap.mvps > prev.mvps && want("mvp") {
            out.push(("mvp", Duration::ZERO));
        }
        if snap.deaths > prev.deaths && want("death") {
            out.push(("death", Duration::ZERO));
        }
        Cs2Batch { events: out, full_round }
    }

    #[cfg(test)]
    pub(crate) fn on_payload(&mut self, body: &str, token: &str) -> Vec<&'static str> {
        let all: Vec<String> =
            zc_core::auto_clip::AutoGame::Cs2.events().iter().map(|e| e.id.to_owned()).collect();
        self.on_payload_at(body, token, Instant::now(), &all)
            .events
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }
}

/// One `read`, refused once `stop` is raised or `deadline` has passed.
fn read_some(
    r: &mut impl Read,
    chunk: &mut [u8],
    stop: &AtomicBool,
    deadline: Instant,
) -> io::Result<usize> {
    if stop.load(Ordering::Relaxed) || Instant::now() >= deadline {
        return Err(io::ErrorKind::TimedOut.into());
    }
    r.read(chunk)
}

/// The body of one HTTP request: waits for the headers, then `Content-Length` bytes.
fn read_body(r: &mut impl Read, stop: &AtomicBool, deadline: Instant) -> io::Result<String> {
    let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_owned());
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let (head_end, len) = loop {
        let n = read_some(r, &mut chunk, stop, deadline)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..at]).to_ascii_lowercase();
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            break (at + 4, len);
        }
        if buf.len() > MAX_HEAD {
            return Err(bad("headers too long"));
        }
    };
    if len > MAX_BODY {
        return Err(bad("body too long"));
    }
    while buf.len() < head_end + len {
        let n = read_some(r, &mut chunk, stop, deadline)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let end = (head_end + len).min(buf.len());
    Ok(String::from_utf8_lossy(&buf[head_end..end]).into_owned())
}

/// Answers CS2's posts on [`CS2_PORT`] until `stop`, giving each body to `on_body`.
/// Retries binding if the port is momentarily busy.
fn serve_cs2(stop: &AtomicBool, mut on_body: impl FnMut(&str)) {
    let listener = loop {
        match TcpListener::bind((Ipv4Addr::LOCALHOST, CS2_PORT)) {
            Ok(l) => break l,
            Err(error) => {
                tracing::warn!(%error, port = CS2_PORT, "CS2 auto clips can't listen; retrying");
                if sleep_stop(stop, Duration::from_secs(2)) {
                    return;
                }
            }
        }
    };
    // Non-blocking, so `stop` is seen within a poll even when CS2 is closed.
    if listener.set_nonblocking(true).is_err() {
        return;
    }
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                // An accepted socket can inherit the listener's non-blocking mode.
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                let deadline = Instant::now() + CS2_REQUEST_TIME;
                if let Ok(body) = read_body(&mut stream, stop, deadline) {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    on_body(&body);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => thread::sleep(Duration::from_millis(200)),
        }
    }
}

// ---------------------------------------------------------------------------
// War Thunder
// ---------------------------------------------------------------------------

/// Whether `c` can be part of a player name.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Where `nick` stands in `msg` as a whole name (case-insensitive), not part of another one.
fn find_name(msg: &str, nick: &str) -> Option<usize> {
    let low_msg = msg.to_ascii_lowercase();
    let low_nick = nick.to_ascii_lowercase();
    low_msg.match_indices(&low_nick).map(|(at, _)| at).find(|&at| {
        !low_msg[..at].chars().next_back().is_some_and(is_word)
            && !low_msg[at + low_nick.len()..].chars().next().is_some_and(is_word)
    })
}

/// Whether `before` (the text ahead of a name) leaves the name first in the message: nothing,
/// or a squadron tag like `=TAG= `, then at most two glyph characters glued to the name.
fn is_first(before: &str) -> bool {
    let is_tag = |t: &str| {
        let (first, last) = (t.chars().next(), t.chars().next_back());
        t.chars().count() >= 3 && first == last && first.is_some_and(|c| !c.is_alphanumeric())
    };
    let rest = match before.split_once(' ') {
        Some((tag, after)) if is_tag(tag) => after,
        _ => before,
    };
    rest.chars().count() <= 2 && rest.chars().all(|c| !c.is_alphanumeric() && !c.is_whitespace())
}

/// The event a kill-feed line is for the player called `nick`, if it is one.
// ponytail: English verbs only. Other game languages word the feed differently; add their
// verbs here when someone plays in one.
pub(crate) fn wt_event(msg: &str, nick: &str) -> Option<&'static str> {
    if nick.is_empty() {
        return None;
    }
    let at = find_name(msg, nick)?;
    let low = msg.to_ascii_lowercase();
    if low.contains("has crashed") {
        return Some("death");
    }
    let first = is_first(&msg[..at]);
    if first && (low.contains("was destroyed by") || low.contains("was shot down by")) {
        return Some("death");
    }
    let killed = low.contains("destroyed") || low.contains("shot down");
    match (first, killed) {
        (true, true) => Some("kill"),
        (false, true) => Some("death"),
        (true, false) if low.contains("set afire") => Some("set_afire"),
        _ => None,
    }
}

/// Turns War Thunder's kill feed into events. Message ids keep counting across matches, but reset
/// when the game restarts.
#[derive(Default)]
pub(crate) struct WtTracker {
    /// The newest message seen. `None` until the first poll, which only sets it, so old
    /// messages never fire.
    last_id: Option<u64>,
    last_kill: Option<Instant>,
    unclipped_kill: Option<Instant>,
}

impl WtTracker {
    /// The game stopped answering; the next answer sets the baseline again.
    pub(crate) fn reset(&mut self) {
        self.last_id = None;
        self.last_kill = None;
        self.unclipped_kill = None;
    }

    /// The events in one `hudmsg` answer as `(event_id, ago)` pairs.
    pub(crate) fn on_poll_at(
        &mut self,
        body: &str,
        nick: &str,
        now: Instant,
        window: Duration,
        wanted: &[String],
    ) -> Vec<(&'static str, Duration)> {
        let json =
            body.find('{').zip(body.rfind('}')).filter(|(a, b)| a < b).map(|(a, b)| &body[a..=b]);
        let Some(v) = json.and_then(|j| serde_json::from_str::<Value>(j).ok()) else {
            return Vec::new();
        };
        let msgs: Vec<(u64, &str)> = v["damage"]
            .as_array()
            .map(|a| {
                a.iter().filter_map(|m| Some((m["id"].as_u64()?, m["msg"].as_str()?))).collect()
            })
            .unwrap_or_default();
        let newest = msgs.iter().map(|m| m.0).max();
        let Some(mut last) = self.last_id else {
            self.last_id = Some(newest.unwrap_or(0));
            return Vec::new();
        };
        // If message IDs reset (new match/game restart), re-sync from 0 instead of dropping all.
        if let Some(n) = newest
            && n < last
        {
            last = 0;
            self.last_kill = None;
            self.unclipped_kill = None;
        }
        self.last_id = Some(newest.map_or(last, |n| n.max(last)));
        let want = |id: &str| wanted.iter().any(|e| e == id);
        let mut out = Vec::new();
        for (_, msg) in msgs.into_iter().filter(|m| m.0 > last) {
            let Some(event) = wt_event(msg, nick) else { continue };
            if event == "kill" {
                let is_multi = self.last_kill.is_some_and(|t| now.duration_since(t) <= window);
                self.last_kill = Some(now);
                if want("kill") {
                    out.push(("kill", Duration::ZERO));
                    if is_multi && want("multi_kill") {
                        out.push(("multi_kill", Duration::ZERO));
                    }
                    self.unclipped_kill = None;
                } else if is_multi && want("multi_kill") {
                    if let Some(prev_at) = self.unclipped_kill.take() {
                        out.push(("kill", now.saturating_duration_since(prev_at)));
                    }
                    out.push(("kill", Duration::ZERO));
                    out.push(("multi_kill", Duration::ZERO));
                } else {
                    self.unclipped_kill = Some(now);
                }
            } else if want(event) {
                out.push((event, Duration::ZERO));
            }
        }
        out
    }

    #[cfg(test)]
    pub(crate) fn on_poll(
        &mut self,
        body: &str,
        nick: &str,
        now: Instant,
        window: Duration,
    ) -> Vec<&'static str> {
        let all: Vec<String> = zc_core::auto_clip::AutoGame::WarThunder
            .events()
            .iter()
            .map(|e| e.id.to_owned())
            .collect();
        self.on_poll_at(body, nick, now, window, &all).into_iter().map(|(id, _)| id).collect()
    }
}

/// One `GET` on War Thunder's local API; reads headers + `Content-Length` body so keep-alive
/// sockets don't block until read timeout.
fn wt_get(path: &str) -> io::Result<String> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, WT_PORT));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(200))?;
    stream.set_read_timeout(Some(Duration::from_millis(500)))?;
    stream.set_write_timeout(Some(Duration::from_millis(500)))?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{WT_PORT}\r\nConnection: close\r\n\r\n"
    )?;
    let mut reader = BufReader::new(stream);
    let mut content_len: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_len = v.trim().parse::<usize>().ok();
        }
    }
    let mut body = Vec::new();
    match content_len {
        Some(len) => {
            let cap = len.min(MAX_BODY);
            body.resize(cap, 0);
            reader.read_exact(&mut body)?;
        }
        None => {
            let _ = reader.take(MAX_BODY as u64).read_to_end(&mut body);
        }
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

// ---------------------------------------------------------------------------
// Deadlock
// ---------------------------------------------------------------------------

/// `text` with only its lower-case letters and digits.
fn squash(text: &str) -> String {
    text.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Whether OCR text from the banner region shows a kill.
pub(crate) fn dl_banner(text: &str) -> bool {
    let text = squash(text);
    DL_KEYWORDS.iter().any(|k| text.contains(&squash(k)))
}

/// Turns the OCR text of Deadlock's kill banner into events.
#[derive(Default)]
pub(crate) struct DlTracker {
    shown: bool,
    last_text: String,
    last_fire: Option<Instant>,
    last_kill: Option<Instant>,
    unclipped_kill: Option<Instant>,
}

impl DlTracker {
    /// The events one reading caused as `(event_id, ago)` pairs.
    pub(crate) fn on_text_at(
        &mut self,
        text: &str,
        now: Instant,
        window: Duration,
        wanted: &[String],
    ) -> Vec<(&'static str, Duration)> {
        if !dl_banner(text) {
            self.shown = false;
            self.last_text.clear();
            return Vec::new();
        }
        let squashed = squash(text);
        // No timed re-arm: a banner stuck on screen is still one kill. New text or a gap re-arms.
        let changed = self.shown && !self.last_text.is_empty() && squashed != self.last_text;
        let appeared = !self.shown || changed;
        self.shown = true;
        self.last_text = squashed;
        if !appeared || self.last_fire.is_some_and(|t| now.duration_since(t) <= DL_COOLDOWN) {
            return Vec::new();
        }
        self.last_fire = Some(now);
        let is_multi = self.last_kill.is_some_and(|t| now.duration_since(t) <= window);
        self.last_kill = Some(now);

        let want = |id: &str| wanted.iter().any(|e| e == id);
        let mut out = Vec::new();
        if want("kill") {
            out.push(("kill", Duration::ZERO));
            if is_multi && want("multi_kill") {
                out.push(("multi_kill", Duration::ZERO));
            }
            self.unclipped_kill = None;
        } else if is_multi && want("multi_kill") {
            if let Some(prev_at) = self.unclipped_kill.take() {
                out.push(("kill", now.saturating_duration_since(prev_at)));
            }
            out.push(("kill", Duration::ZERO));
            out.push(("multi_kill", Duration::ZERO));
        } else {
            self.unclipped_kill = Some(now);
        }
        out
    }

    #[cfg(test)]
    pub(crate) fn on_text(
        &mut self,
        text: &str,
        now: Instant,
        window: Duration,
    ) -> Vec<&'static str> {
        let all: Vec<String> = zc_core::auto_clip::AutoGame::Deadlock
            .events()
            .iter()
            .map(|e| e.id.to_owned())
            .collect();
        self.on_text_at(text, now, window, &all).into_iter().map(|(id, _)| id).collect()
    }
}

// Rainbow Six Siege
// ---------------------------------------------------------------------------

/// One clip batch produced from a Siege round's kills.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SiegeBatch {
    events: Vec<(u32, &'static str)>,
    full_round: bool,
}

/// Groups one round's kills into clip batches.
///
/// For standard rounds with 2–5 kills when `multi_kill` (or `ace` for 5 kills) is enabled, emits
/// a single full-round `SiegeBatch` spanning Kill #1 through the final kill regardless of gaps.
/// Otherwise (single kills, `multi_kill`+`ace` off, or 6+ respawn/TDM kills) clusters by
/// `join_secs`.
fn siege_clusters(kills: &[(u32, bool)], wanted: &[String], join_secs: u32) -> Vec<SiegeBatch> {
    if kills.is_empty() {
        return Vec::new();
    }
    let mut kills = kills.to_vec();
    kills.sort_unstable();

    let total_kills = kills.len();
    let want = |id: &str| wanted.iter().any(|e| e == id);

    if (2..=5).contains(&total_kills) && (want("multi_kill") || (total_kills == 5 && want("ace"))) {
        let mut batch = Vec::new();
        for &(at, hs) in &kills {
            batch.push((at, "kill"));
            if hs {
                batch.push((at, "headshot"));
            }
        }
        if let Some(&(last_at, _)) = kills.last() {
            if total_kills == 5 {
                batch.push((last_at, "ace"));
            } else {
                batch.push((last_at, "multi_kill"));
            }
        }
        return vec![SiegeBatch { events: batch, full_round: true }];
    }

    let mut clusters: Vec<Vec<(u32, bool)>> = Vec::new();
    for (at, hs) in kills {
        let join = join_secs > 0
            && clusters
                .last()
                .and_then(|c| c.last())
                .is_some_and(|&(prev, _)| at.saturating_sub(prev) <= join_secs);
        if join {
            if let Some(last) = clusters.last_mut() {
                last.push((at, hs));
            }
        } else {
            clusters.push(vec![(at, hs)]);
        }
    }

    let mut out = Vec::new();
    for cluster in clusters {
        let has_hs = cluster.iter().any(|&(_, hs)| hs);
        let triggers = want("kill")
            || (want("headshot") && has_hs)
            || (want("multi_kill") && cluster.len() >= 2)
            || (want("ace") && cluster.len() >= 5);
        if !triggers {
            continue;
        }
        let mut batch = Vec::new();
        for &(at, hs) in &cluster {
            batch.push((at, "kill"));
            if hs {
                batch.push((at, "headshot"));
            }
        }
        if let Some(&(last_at, _)) = cluster.last() {
            if cluster.len() >= 5 {
                batch.push((last_at, "ace"));
            } else if cluster.len() >= 2 {
                batch.push((last_at, "multi_kill"));
            }
        }
        out.push(SiegeBatch { events: batch, full_round: false });
    }
    out
}

/// How long ago an event `offset` seconds into a round that started at unix time `timestamp` was,
/// at unix time `now`. Never negative: a clock that disagrees with the game's means "just now".
fn secs_ago(now: i64, timestamp: i64, offset: u32) -> i64 {
    (now - timestamp - i64::from(offset)).max(0)
}

/// The `MatchReplay` folder of the Siege install whose exe is at `exe_path`, if that is a full
/// path to a Siege exe.
fn siege_replay_dir(exe_path: &str) -> Option<PathBuf> {
    AutoGame::from_exe(exe_path).filter(|g| *g == AutoGame::Siege)?;
    let mut dir = Path::new(exe_path).parent().filter(|d| !d.as_os_str().is_empty())?;
    // Steam's Siege runs from `<install>\multiexe\RainbowSix.exe`; `MatchReplay` is in `<install>`.
    if dir.file_name().is_some_and(|n| n.eq_ignore_ascii_case("multiexe")) {
        dir = dir.parent().filter(|d| !d.as_os_str().is_empty())?;
    }
    Some(dir.join("MatchReplay"))
}

/// The `.rec` files under `root`, directly or one folder down (Siege puts one folder per match
/// there), with their sizes. A folder that isn't there yet is just empty.
fn rec_files(root: &Path) -> Vec<(PathBuf, u64)> {
    fn push(out: &mut Vec<(PathBuf, u64)>, path: PathBuf) {
        let is_rec = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("rec"));
        if let (true, Ok(meta)) = (is_rec, path.metadata()) {
            out.push((path, meta.len()));
        }
    }
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else { return out };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Ok(inner) = std::fs::read_dir(&path) {
                inner.flatten().for_each(|f| push(&mut out, f.path()));
            }
        } else {
            push(&mut out, path);
        }
    }
    out
}

/// Sleeps for `duration` in 50 ms slices, returning `true` early if `stop` is raised.
fn sleep_stop(stop: &AtomicBool, duration: Duration) -> bool {
    let steps = (duration.as_millis() / 50).max(1);
    for _ in 0..steps {
        if stop.load(Ordering::Relaxed) {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    stop.load(Ordering::Relaxed)
}

/// `std::fs::read`, refusing a file over `max` bytes before allocating for it.
fn read_capped(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    if std::fs::metadata(path)?.len() > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "file too large"));
    }
    std::fs::read(path)
}

/// Reads one finished round and hands its kill clusters to the engine. Returns `true` if the
/// replay parsed cleanly, `false` if reading or parsing failed (so the caller can retry).
fn siege_round(path: &Path, key: &Key, sink: &Sink) -> bool {
    let parsed = read_capped(path, r6_replay::MAX_FILE_BYTES)
        .map_err(|e| e.to_string())
        .and_then(|data| r6_replay::parse_round(&data).map_err(|e| e.to_string()));
    let round = match parsed {
        Ok(round) => round,
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "Siege replay unreadable");
            return false;
        }
    };
    let clusters = siege_clusters(&r6_replay::local_kills(&round), &key.events, key.join);
    if clusters.is_empty() {
        return true;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0);
    let ts = replay_unix(round.timestamp);
    for cluster in clusters {
        let events = cluster
            .events
            .into_iter()
            .map(|(at, id)| (id, secs_ago(now, ts, at)))
            .collect::<Vec<_>>();
        key.fire_batch_ago(sink, &events, cluster.full_round);
    }
    true
}

/// The replay header's `datetime` is the PC's *local* wall clock, not UTC (checked against real
/// replays: header 02:06:10, file finished 02:09:32 local). `r6_replay` reads the digits as if
/// UTC, so shift by the local offset. Without it the timestamp lands hours in the future and
/// every event reads as "just now" (the clip is cut when the round ends, not at the kill).
fn replay_unix(naive: i64) -> i64 {
    let offset = time::OffsetDateTime::from_unix_timestamp(naive)
        .ok()
        .and_then(|t| time::UtcOffset::local_offset_at(t).ok())
        .map_or(0, |o| i64::from(o.whole_seconds()));
    naive - offset
}

struct SeenRec {
    len: u64,
    stable: u8,
    retries: u8,
    done: bool,
}

/// Watches Siege's replay folder until `stop`. Files already there when it starts are old rounds.
fn siege_poll(stop: &AtomicBool, key: &Key, sink: &Sink) {
    let Some(root) = key.replay_dir.as_deref() else { return };
    let mut seen: HashMap<PathBuf, SeenRec> = HashMap::new();
    let mut first = true;
    while !stop.load(Ordering::Relaxed) {
        let mut files = rec_files(root);
        files.sort_by(|a, b| a.0.cmp(&b.0));
        let current: HashSet<PathBuf> = files.iter().map(|(p, _)| p.clone()).collect();
        seen.retain(|p, _| current.contains(p));

        for (path, len) in files {
            if first {
                seen.insert(path, SeenRec { len, stable: 0, retries: 0, done: true });
                continue;
            }
            let entry = seen.entry(path.clone()).or_insert(SeenRec {
                len,
                stable: 0,
                retries: 0,
                done: false,
            });
            if entry.done {
                continue;
            }
            if len > 0 && entry.len == len {
                entry.stable = entry.stable.saturating_add(1);
                if entry.stable >= SIEGE_STABLE_POLLS {
                    if siege_round(&path, key, sink) {
                        entry.done = true;
                    } else {
                        entry.retries = entry.retries.saturating_add(1);
                        if entry.retries >= SIEGE_MAX_RETRIES {
                            entry.done = true;
                        }
                    }
                }
            } else {
                entry.len = len;
                entry.stable = 0;
            }
        }
        first = false;
        // Short sleeps, so a stop is noticed quickly.
        if sleep_stop(stop, SIEGE_POLL) {
            return;
        }
    }
}

// ---------------------------------------------------------------------------
// Running them
// ---------------------------------------------------------------------------

/// What a running feed was started with. A feed restarts when this changes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Key {
    events: Vec<String>,
    before: u32,
    after: u32,
    join: u32,
    /// CS2 only: the secret in the config file.
    token: String,
    /// War Thunder only: the player's name.
    nickname: String,
    /// Siege only: the `MatchReplay` folder next to the game's exe.
    replay_dir: Option<PathBuf>,
}

impl Key {
    /// What `game`'s feed needs, or `None` when it should not run: auto clips off (globally, for
    /// the game, or with no event picked), a War Thunder profile with no name yet, CS2 with no
    /// token yet, or the tracked game isn't it (`game_path` is the tracked game's exe path, if it
    /// has one). Tracking lasts until the game exits, so alt-tab keeps the feed.
    fn for_game(s: &Settings, game: AutoGame, game_path: Option<&str>) -> Option<Self> {
        let a = &s.auto_clips;
        let game_path = game_path.filter(|p| AutoGame::from_exe(p) == Some(game))?;
        if game == AutoGame::Cs2 && a.cs2_token.is_empty() {
            return None;
        }
        let profile = s
            .profiles
            .find(game_path)
            .or_else(|| game.exes().iter().find_map(|exe| s.profiles.find(exe)))?;
        let events = profile.auto_clips.active_events(game);
        if !a.enabled || !profile.auto_clips.enabled || !s.dvr.enabled || events.is_empty() {
            return None;
        }
        let nickname = profile.auto_clips.nickname.trim().to_owned();
        if game == AutoGame::WarThunder && nickname.is_empty() {
            return None;
        }
        let replay_dir = match game {
            AutoGame::Siege => Some(siege_replay_dir(game_path)?),
            _ => None,
        };
        Some(Self {
            events,
            before: a.before_secs,
            after: a.after_secs,
            join: a.join_secs,
            token: if game == AutoGame::Cs2 { a.cs2_token.clone() } else { String::new() },
            nickname: if game == AutoGame::WarThunder { nickname } else { String::new() },
            replay_dir,
        })
    }

    /// Sends a batch of `(event_id, ago_secs)` pairs to the engine as one clip.
    fn fire_batch_ago(&self, sink: &Sink, events: &[(&'static str, i64)], full_round: bool) {
        if events.is_empty() {
            return;
        }
        sink(Command::AutoClipBatch {
            events: events
                .iter()
                .map(|&(id, ago)| (id.to_owned(), Hns::from_secs(ago.max(0))))
                .collect(),
            before: Hns::from_secs(i64::from(self.before)),
            after: Hns::from_secs(i64::from(self.after)),
            full_round,
        });
    }

    /// Sends a batch of `(event_id, ago)` pairs to the engine as one clip.
    fn fire_batch(&self, sink: &Sink, events: &[(&'static str, Duration)], full_round: bool) {
        if events.is_empty() {
            return;
        }
        sink(Command::AutoClipBatch {
            events: events.iter().map(|&(id, ago)| (id.to_owned(), Hns::from(ago))).collect(),
            before: Hns::from_secs(i64::from(self.before)),
            after: Hns::from_secs(i64::from(self.after)),
            full_round,
        });
    }
}

/// A running source thread. Dropping it stops the thread and waits for it, so a restarted CS2
/// listener finds its port free.
struct Feed {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Feed {
    fn spawn(game: AutoGame, key: Key, sink: Sink, reader: Option<RegionReader>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("zc-auto-clips".into())
            .spawn(move || match game {
                AutoGame::Cs2 => {
                    let mut tracker = Cs2Tracker::default();
                    serve_cs2(&flag, |body| {
                        let batch =
                            tracker.on_payload_at(body, &key.token, Instant::now(), &key.events);
                        key.fire_batch(&sink, &batch.events, batch.full_round);
                    });
                }
                AutoGame::WarThunder => wt_poll(&flag, &key, &sink),
                AutoGame::Deadlock => dl_poll(&flag, &key, &sink, reader.as_ref()),
                AutoGame::Siege => siege_poll(&flag, &key, &sink),
            })
            .map_err(|error| tracing::warn!(%error, "auto clips can't start their thread"))
            .ok();
        Self { stop, thread }
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("auto clips thread panicked");
        }
    }
}

/// Polls War Thunder's kill feed until `stop`. A game that isn't running just doesn't answer.
fn wt_poll(stop: &AtomicBool, key: &Key, sink: &Sink) {
    // Two kills this close make a multi-kill, even when joining clips is off.
    let window = Duration::from_secs(u64::from(key.join.max(10)));
    let mut tracker = WtTracker::default();
    let mut last_dmg = 0_u64;
    let mut errors = 0_u32;
    while !stop.load(Ordering::Relaxed) {
        match wt_get(&format!("/hudmsg?lastEvt=0&lastDmg={last_dmg}")) {
            Ok(body) => {
                errors = 0;
                let events =
                    tracker.on_poll_at(&body, &key.nickname, Instant::now(), window, &key.events);
                key.fire_batch(sink, &events, false);
                last_dmg = tracker.last_id.unwrap_or(0);
            }
            Err(_) => {
                errors = errors.saturating_add(1);
                // Only reset after 5 consecutive failures (~2.5 s) so brief HTTP hiccups never drop
                // kills.
                if errors >= 5 {
                    tracker.reset();
                    last_dmg = 0;
                }
            }
        }
        // Short sleeps, so a stop is noticed quickly.
        if sleep_stop(stop, WT_POLL) {
            return;
        }
    }
}

/// Reads Deadlock's kill banner until `stop`. Without a reader (no capture) it does nothing.
fn dl_poll(stop: &AtomicBool, key: &Key, sink: &Sink, reader: Option<&RegionReader>) {
    let Some(reader) = reader else { return };
    let window = Duration::from_secs(u64::from(key.join.max(10)));
    let mut tracker = DlTracker::default();
    while !stop.load(Ordering::Relaxed) {
        let started = Instant::now();
        if let Some(text) = reader(DL_REGION) {
            let events = tracker.on_text_at(&text, Instant::now(), window, &key.events);
            key.fire_batch(sink, &events, false);
        }
        // Short sleeps, so a stop is noticed quickly.
        while started.elapsed() < DL_POLL {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// The running feeds, one per supported game.
#[derive(Default)]
pub(crate) struct Feeds {
    cs2: Option<(Key, Feed)>,
    wt: Option<(Key, Feed)>,
    dl: Option<(Key, Feed)>,
    siege: Option<(Key, Feed)>,
}

impl Feeds {
    /// Starts, stops or restarts each feed so it matches `settings`. `game_path` is the tracked
    /// game's exe path, where its own files are looked for; `reader` reads a region of the
    /// captured frames (Deadlock).
    pub(crate) fn sync(
        &mut self,
        settings: &Settings,
        game_path: Option<&str>,
        sink: &Sink,
        reader: Option<&RegionReader>,
    ) {
        for (game, slot) in [
            (AutoGame::Cs2, &mut self.cs2),
            (AutoGame::WarThunder, &mut self.wt),
            (AutoGame::Deadlock, &mut self.dl),
            (AutoGame::Siege, &mut self.siege),
        ] {
            let want = Key::for_game(settings, game, game_path);
            if slot.as_ref().map(|(k, _)| k) == want.as_ref() {
                continue;
            }
            // Stop the old one first: the CS2 port must be free before the new one binds it.
            *slot = None;
            if let Some(key) = want {
                let feed = Feed::spawn(game, key.clone(), Arc::clone(sink), reader.cloned());
                *slot = Some((key, feed));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cs2(me: &str, who: &str, map: &str, kills: i64, rk: i64, hs: i64, bomb: &str) -> String {
        format!(
            r#"{{"provider":{{"steamid":"{me}"}},"auth":{{"token":"t"}},"map":{{"name":"{map}"}},
            "round":{{"phase":"live","bomb":"{bomb}"}},
            "player":{{"steamid":"{who}","state":{{"round_kills":{rk},"round_killhs":{hs}}},
            "match_stats":{{"kills":{kills},"deaths":1,"mvps":0}}}}}}"#
        )
    }

    #[test]
    fn cs2_kills_build_up_to_multi_kills_and_an_ace() {
        let mut t = Cs2Tracker::default();
        assert!(t.on_payload(&cs2("1", "1", "de_dust2", 0, 0, 0, ""), "t").is_empty(), "baseline");
        assert_eq!(t.on_payload(&cs2("1", "1", "de_dust2", 1, 1, 0, ""), "t"), ["kill"]);
        assert_eq!(
            t.on_payload(&cs2("1", "1", "de_dust2", 2, 2, 1, ""), "t"),
            ["kill", "kill", "headshot", "multi_kill"]
        );
        assert_eq!(t.on_payload(&cs2("1", "1", "de_dust2", 2, 2, 1, ""), "t"), Vec::<&str>::new());
        assert_eq!(
            t.on_payload(&cs2("1", "1", "de_dust2", 5, 5, 1, ""), "t"),
            ["kill", "kill", "headshot", "kill", "kill", "kill", "ace"]
        );
    }

    #[test]
    fn cs2_spread_out_round_multikills_and_aces_include_all_round_kills() {
        let mut t = Cs2Tracker::default();
        let wanted = vec!["multi_kill".to_owned(), "ace".to_owned()];
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);

        // Baseline
        assert!(
            t.on_payload_at(&cs2("1", "1", "de_mirage", 0, 0, 0, ""), "t", t0, &wanted)
                .events
                .is_empty()
        );

        // Kill 1 at t=10s: singular `kill` is off, so nothing fires yet.
        assert!(
            t.on_payload_at(&cs2("1", "1", "de_mirage", 1, 1, 0, ""), "t", at(10), &wanted)
                .events
                .is_empty()
        );

        // Kill 2 at t=70s (60 s later): emits full_round=true with Kill 1 at ago=60s and Kill 2 at ago=0s.
        let b2 = t.on_payload_at(&cs2("1", "1", "de_mirage", 2, 2, 1, ""), "t", at(70), &wanted);
        assert!(b2.full_round);
        assert_eq!(
            b2.events,
            vec![
                ("kill", Duration::from_secs(60)),
                ("kill", Duration::ZERO),
                ("headshot", Duration::ZERO),
                ("multi_kill", Duration::ZERO),
            ]
        );

        // Kill 3 at t=110s, Kill 4 at t=120s, Kill 5 at t=150s: each includes all round kills.
        let b3 = t.on_payload_at(&cs2("1", "1", "de_mirage", 3, 3, 1, ""), "t", at(110), &wanted);
        assert!(b3.full_round);
        assert_eq!(b3.events.iter().filter(|(id, _)| *id == "kill").count(), 3);
        assert_eq!(b3.events.last().unwrap().0, "multi_kill");

        let b5 = t.on_payload_at(&cs2("1", "1", "de_mirage", 5, 5, 1, ""), "t", at(150), &wanted);
        assert!(b5.full_round);
        assert_eq!(b5.events.iter().filter(|(id, _)| *id == "kill").count(), 5);
        assert_eq!(b5.events[0], ("kill", Duration::from_secs(140)));
        assert_eq!(b5.events.last().unwrap().0, "ace");

        // Next round (`round_kills` drops back to 0 even without a freezetime packet): resets history.
        assert!(
            t.on_payload_at(&cs2("1", "1", "de_mirage", 5, 0, 0, ""), "t", at(165), &wanted)
                .events
                .is_empty()
        );
        assert!(
            t.on_payload_at(&cs2("1", "1", "de_mirage", 6, 1, 0, ""), "t", at(180), &wanted)
                .events
                .is_empty()
        );
        let next_2k =
            t.on_payload_at(&cs2("1", "1", "de_mirage", 7, 2, 0, ""), "t", at(200), &wanted);
        assert!(next_2k.full_round);
        assert_eq!(
            next_2k.events,
            vec![
                ("kill", Duration::from_secs(20)),
                ("kill", Duration::ZERO),
                ("multi_kill", Duration::ZERO),
            ]
        );
    }

    #[test]
    fn cs2_bomb_changes_fire_once_and_ignore_case() {
        let mut t = Cs2Tracker::default();
        t.on_payload(&cs2("1", "1", "m", 0, 0, 0, ""), "t");
        assert_eq!(t.on_payload(&cs2("1", "1", "m", 0, 0, 0, "Planted"), "t"), ["bomb_planted"]);
        assert!(t.on_payload(&cs2("1", "1", "m", 0, 0, 0, "planted"), "t").is_empty());
        assert_eq!(t.on_payload(&cs2("1", "1", "m", 0, 0, 0, "defused"), "t"), ["bomb_defused"]);
        assert!(t.on_payload(&cs2("1", "1", "m", 0, 0, 0, "exploded"), "t").is_empty());
    }

    #[test]
    fn cs2_ignores_spectating_and_resets_on_a_new_map_or_lower_counters() {
        let mut t = Cs2Tracker::default();
        t.on_payload(&cs2("1", "1", "a", 3, 0, 0, ""), "t");
        assert!(t.on_payload(&cs2("1", "2", "a", 9, 4, 0, ""), "t").is_empty(), "someone else");
        assert!(t.on_payload(&cs2("1", "1", "a", 9, 0, 0, ""), "t").is_empty(), "new baseline");
        assert!(t.on_payload(&cs2("1", "1", "b", 12, 3, 0, ""), "t").is_empty(), "new map");
        assert!(t.on_payload(&cs2("1", "1", "b", 0, 0, 0, ""), "t").is_empty(), "counters down");
        assert_eq!(t.on_payload(&cs2("1", "1", "b", 1, 1, 0, ""), "t"), ["kill"]);
    }

    #[test]
    fn cs2_rejects_missing_null_non_string_and_wrong_tokens() {
        let base = cs2("1", "1", "a", 0, 0, 0, "").replace(r#""auth":{"token":"t"},"#, "");
        let with =
            |auth: &str| base.replace(r#"{"provider""#, &format!(r#"{{"auth":{auth},"provider""#));
        let mut t = Cs2Tracker::default();
        assert!(t.on_payload(&base, "secret").is_empty());
        assert!(t.prev.is_none(), "missing auth object must be rejected");
        assert!(t.on_payload(&with(r#"{"token":null}"#), "secret").is_empty());
        assert!(t.prev.is_none(), "null token must be rejected");
        assert!(t.on_payload(&with(r#"{"token":12345}"#), "secret").is_empty());
        assert!(t.prev.is_none(), "non-string token must be rejected");
        assert!(t.on_payload(&with(r#"{"token":"nope"}"#), "secret").is_empty());
        assert!(t.prev.is_none(), "a wrong token changes nothing");
        assert!(t.on_payload(&with(r#"{"token":""}"#), "").is_empty());
        assert!(t.prev.is_none(), "no token of our own means no auth, not open access");
        t.on_payload(&with(r#"{"token":"secret"}"#), "secret");
        assert!(t.prev.is_some());
        t.on_payload("not json", "secret");
        assert!(t.prev.is_some());
    }

    #[test]
    fn cs2_bomb_plant_fires_while_dead_from_the_start() {
        let mut t = Cs2Tracker::default();
        assert!(t.on_payload(&cs2("1", "2", "a", 0, 0, 0, ""), "t").is_empty());
        assert_eq!(t.on_payload(&cs2("1", "2", "a", 0, 0, 0, "planted"), "t"), ["bomb_planted"]);
        assert!(t.on_payload(&cs2("1", "2", "b", 0, 0, 0, "planted"), "t").is_empty(), "new map");
    }

    #[test]
    fn cs2_absurd_counters_are_clamped() {
        let mut t = Cs2Tracker::default();
        t.on_payload(&cs2("1", "1", "a", 0, 0, i64::MIN, ""), "t");
        t.on_payload(&cs2("1", "1", "a", i64::MAX, 0, i64::MAX, ""), "t");
        assert_eq!(t.round_kills.len(), MAX_NEW_KILLS);
    }

    #[test]
    fn http_body_is_read_by_content_length() {
        let req = b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\n\r\nhelloEXTRA";
        let (stop, later) = (AtomicBool::new(false), Instant::now() + Duration::from_secs(60));
        assert_eq!(read_body(&mut &req[..], &stop, later).unwrap(), "hello");
        assert!(read_body(&mut &b"GET / HTTP/1.1\r\n"[..], &stop, later).is_err());
    }

    #[test]
    fn http_requests_are_bounded_in_time_and_header_size() {
        let req = b"POST / HTTP/1.1\r\nContent-Length: 0\r\n\r\n";
        let (stop, later) = (AtomicBool::new(false), Instant::now() + Duration::from_secs(60));
        assert!(read_body(&mut &req[..], &stop, Instant::now()).is_err(), "past the deadline");
        stop.store(true, Ordering::Relaxed);
        assert!(read_body(&mut &req[..], &stop, later).is_err(), "stopping");
        stop.store(false, Ordering::Relaxed);
        let long = vec![b'a'; MAX_HEAD + 1];
        let error = read_body(&mut &long[..], &stop, later).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn wt_kills_need_the_name_first() {
        let n = "Ace";
        let hit = "Ace (Spitfire) shot down *foe (Bf 109)";
        assert_eq!(wt_event(hit, n), Some("kill"));
        assert_eq!(wt_event("=SQD= Ace (Spitfire) destroyed foe (Bf 109)", n), Some("kill"));
        assert_eq!(wt_event("\u{22c7}Ace (Spitfire) destroyed foe (Bf 109)", n), Some("kill"));
        assert_eq!(wt_event("foe (Bf 109) shot down Ace (Spitfire)", n), Some("death"));
        assert_eq!(wt_event("Ace (Spitfire) has crashed", n), Some("death"));
        assert_eq!(wt_event("Ace (Spitfire) set afire foe (Bf 109)", n), Some("set_afire"));
        assert_eq!(wt_event("foe (Bf 109) set afire Ace (Spitfire)", n), None);
        assert_eq!(wt_event("Ace (Spitfire) was destroyed by foe (Bf 109)", n), Some("death"));
        assert_eq!(wt_event("ace (Spitfire) shot down foe (Bf 109)", n), Some("kill"));
        assert_eq!(wt_event("Acey (Spitfire) destroyed foe (Bf 109)", n), None, "other name");
        assert_eq!(wt_event("foe destroyed bar", n), None);
        assert_eq!(wt_event(hit, ""), None);
    }

    #[test]
    fn wt_first_poll_sets_the_baseline_and_kills_close_together_make_a_multi_kill() {
        let msgs = |ids: &[u64]| {
            let items: Vec<String> = ids
                .iter()
                .map(|i| format!(r#"{{"id":{i},"msg":"Ace (P) destroyed foe{i} (Q)"}}"#))
                .collect();
            format!("HTTP/1.1 200 OK\r\n\r\n{{\"events\":[],\"damage\":[{}]}}", items.join(","))
        };
        let (mut t, now, win) = (WtTracker::default(), Instant::now(), Duration::from_secs(10));
        assert!(t.on_poll(&msgs(&[1, 2, 3]), "Ace", now, win).is_empty(), "old messages");
        assert_eq!(t.on_poll(&msgs(&[3]), "Ace", now, win), Vec::<&str>::new());
        assert_eq!(t.on_poll(&msgs(&[3, 4]), "Ace", now, win), ["kill"]);
        assert_eq!(
            t.on_poll(&msgs(&[4, 5]), "Ace", now + Duration::from_secs(4), win),
            ["kill", "multi_kill"]
        );
        assert_eq!(t.on_poll(&msgs(&[6]), "Ace", now + Duration::from_secs(40), win), ["kill"]);
        t.reset();
        assert!(t.on_poll(&msgs(&[1]), "Ace", now, win).is_empty(), "baseline again");
    }

    #[test]
    fn dl_banner_matches_keywords_through_ocr_noise() {
        assert!(dl_banner("YOU  KILLED  Haze"));
        assert!(dl_banner("xx you-killed\nsomeone"));
        assert!(!dl_banner("Kill Streak!"));
        assert!(!dl_banner("Haze killed Seven"));
        assert!(!dl_banner(""));
    }

    #[test]
    fn dl_stuck_banner_fires_once() {
        let (mut t, now, win) = (DlTracker::default(), Instant::now(), Duration::from_secs(10));
        assert_eq!(t.on_text("you killed A", now, win), ["kill"]);
        for n in 1..60 {
            let later = now + Duration::from_secs(n);
            assert!(t.on_text("you killed A", later, win).is_empty(), "fired again at {n}s");
        }
    }

    #[test]
    fn dl_kills_fire_when_the_banner_appears_and_are_debounced() {
        let (mut t, now, win) = (DlTracker::default(), Instant::now(), Duration::from_secs(10));
        let secs = |n| now + Duration::from_secs(n);
        assert!(t.on_text("", now, win).is_empty());
        assert_eq!(t.on_text("you killed A", secs(1), win), ["kill"]);
        assert!(t.on_text("you killed A", secs(2), win).is_empty(), "same banner, still up");
        assert!(t.on_text("", secs(3), win).is_empty());
        assert!(t.on_text("you killed B", secs(3), win).is_empty(), "inside the 2s cooldown");
        assert!(t.on_text("", secs(4), win).is_empty());
        assert_eq!(t.on_text("you killed C", secs(6), win), ["kill", "multi_kill"]);
        assert!(t.on_text("", secs(7), win).is_empty());
        assert_eq!(t.on_text("you killed D", secs(30), win), ["kill"], "too long ago");
    }

    #[test]
    fn siege_kills_make_multi_kills_and_an_ace() {
        let all: Vec<String> = AutoGame::Siege.events().iter().map(|e| e.id.to_owned()).collect();
        // Spread-out 5K Ace (even with 95 s gaps > join_secs) becomes one full-round Ace clip.
        let kills = [(203, false), (100, true), (206, false), (105, false), (200, false)];
        let clusters = siege_clusters(&kills, &all, 10);
        assert_eq!(
            clusters,
            vec![SiegeBatch {
                events: vec![
                    (100, "kill"),
                    (100, "headshot"),
                    (105, "kill"),
                    (200, "kill"),
                    (203, "kill"),
                    (206, "kill"),
                    (206, "ace"),
                ],
                full_round: true,
            }]
        );

        // Spread-out 2K / 3K / 4K with 60 s gaps and only `multi_kill` + `ace` enabled: one full-round clip.
        let multi_only = vec!["multi_kill".to_owned(), "ace".to_owned()];
        let wide_2k = siege_clusters(&[(50, false), (110, false)], &multi_only, 30);
        assert_eq!(
            wide_2k,
            vec![SiegeBatch {
                events: vec![(50, "kill"), (110, "kill"), (110, "multi_kill")],
                full_round: true,
            }]
        );
        let wide_3k = siege_clusters(&[(30, false), (90, false), (150, true)], &multi_only, 30);
        assert_eq!(
            wide_3k,
            vec![SiegeBatch {
                events: vec![
                    (30, "kill"),
                    (90, "kill"),
                    (150, "kill"),
                    (150, "headshot"),
                    (150, "multi_kill"),
                ],
                full_round: true,
            }]
        );

        // Only `ace` enabled on a spread-out 5K Ace still emits all 5 kills as one clip.
        let ace_only = vec!["ace".to_owned()];
        let wide_ace = siege_clusters(
            &[(10, false), (70, false), (130, false), (180, false), (220, false)],
            &ace_only,
            30,
        );
        assert_eq!(wide_ace.len(), 1);
        assert!(wide_ace[0].full_round);
        assert_eq!(wide_ace[0].events.len(), 6);

        // Respawn/TDM mode (6+ kills) falls back to `join_secs` clustering.
        let tdm = siege_clusters(
            &[(10, false), (15, false), (80, false), (85, false), (150, false), (155, false)],
            &all,
            20,
        );
        assert_eq!(tdm.len(), 3);
        assert!(tdm.iter().all(|b| !b.full_round));

        assert!(siege_clusters(&[], &all, 10).is_empty());
    }

    #[test]
    fn siege_event_ages_count_back_from_now_and_never_go_negative() {
        assert_eq!(secs_ago(1_000, 800, 50), 150);
        assert_eq!(secs_ago(1_000, 800, 500), 0, "clock skew");
    }

    #[test]
    fn siege_replays_are_found_next_to_siege_exes_only() {
        assert_eq!(
            siege_replay_dir(r"D:\Games\Siege\RainbowSix_Vulkan.exe"),
            Some(Path::new(r"D:\Games\Siege").join("MatchReplay"))
        );
        assert_eq!(
            siege_replay_dir(r"E:\Steam\Siege\multiexe\RainbowSix.exe"),
            Some(Path::new(r"E:\Steam\Siege").join("MatchReplay")),
            "the multiexe folder is not the install root"
        );
        assert_eq!(siege_replay_dir("RainbowSix.exe"), None, "no folder known");
        assert_eq!(siege_replay_dir(r"D:\Games\cs2.exe"), None);
    }

    #[test]
    fn oversized_replays_are_not_read() {
        let path = std::env::temp_dir().join(format!("zc-capped-{}.rec", std::process::id()));
        std::fs::write(&path, b"12345").unwrap();
        assert_eq!(read_capped(&path, 5).unwrap(), b"12345");
        assert!(read_capped(&path, 4).is_err());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn feeds_run_only_for_games_that_are_on_and_named() {
        let mut s = Settings::default();
        let cs2 = Some(r"D:\Games\cs2.exe");
        s.auto_clips.cs2_token = "t".into();
        assert!(Key::for_game(&s, AutoGame::Cs2, cs2).is_none(), "profile switch is off");
        s.profiles.games[0].auto_clips.enabled = true;
        assert!(Key::for_game(&s, AutoGame::Cs2, None).is_none(), "game not running");
        let other = Some(r"D:\Games\aces.exe");
        assert!(Key::for_game(&s, AutoGame::Cs2, other).is_none(), "another game is running");
        s.auto_clips.cs2_token.clear();
        assert!(Key::for_game(&s, AutoGame::Cs2, cs2).is_none(), "no token");
        s.auto_clips.cs2_token = "t".into();
        let key = Key::for_game(&s, AutoGame::Cs2, cs2).unwrap();
        assert_eq!(key.events, ["multi_kill", "ace", "mvp", "bomb_defused"]);
        s.auto_clips.enabled = false;
        assert!(Key::for_game(&s, AutoGame::Cs2, cs2).is_none(), "master switch is off");
        s.auto_clips.enabled = true;
        assert!(Key::for_game(&s, AutoGame::WarThunder, other).is_none(), "no aces.exe profile");

        // Siege profiles keyed by RainbowSix_Vulkan.exe or RainbowSix_BE.exe are found too.
        s.profiles.games.retain(|g| !g.exe.eq_ignore_ascii_case("RainbowSix.exe"));
        let mut vulkan = zc_core::profile::GameProfile {
            exe: "RainbowSix_Vulkan.exe".into(),
            ..Default::default()
        };
        vulkan.auto_clips.enabled = true;
        s.profiles.upsert(vulkan);
        let siege =
            Key::for_game(&s, AutoGame::Siege, Some(r"D:\Games\Siege\RainbowSix_Vulkan.exe"));
        assert!(siege.is_some(), "Siege Vulkan profile must match AutoGame::Siege");
    }
}
