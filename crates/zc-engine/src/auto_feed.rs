//! Event sources for auto clips: CS2 posts its state to a local port (Game State Integration),
//! and War Thunder serves its kill feed on a local port that is polled, and Rainbow Six Siege
//! writes a replay file per round that is read once the round is over. They turn what they see
//! into event ids from [`zc_core::auto_clip`] and hand them to the engine as
//! [`Command::AutoClip`] (or [`Command::AutoClipAgo`] for Siege's late reports). Nothing here
//! touches the game: CS2 and War Thunder are their own public interfaces on 127.0.0.1, Siege's
//! replays are files the game saves itself. Deadlock has no such interface, so its kill banner is
//! read off the captured frames with OCR (see [`RegionReader`]).

use std::collections::HashMap;
use std::io::{self, Read, Write};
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
const DL_COOLDOWN: Duration = Duration::from_secs(5);
// UNVERIFIED, TUNE ME: nobody has checked these against real Deadlock frames. If no clips
// appear, or the wrong things make them, change the two constants below and nothing else.
/// Where the kill banner is: `[x, y, width, height]` as fractions of the frame. A guess: the
/// upper right, where kill-feed lines usually sit.
const DL_REGION: [f32; 4] = [0.65, 0.05, 0.34, 0.25];
/// Lower-case words that show the player just got a kill. Matched with letters and digits only,
/// so spacing and punctuation OCR gets wrong do not matter. Guesses at the banner wording.
const DL_KEYWORDS: [&str; 3] = ["you killed", "enemy slain", "kill streak"];
/// How often Siege's replay folder is scanned.
const SIEGE_POLL: Duration = Duration::from_secs(3);
/// Scans a replay file must stay the same size for before the round counts as over (so ~6 s).
const SIEGE_STABLE_POLLS: u8 = 2;
/// The pause between two clips of one round, so the engine has cut the first before the next
/// arrives (it holds one auto clip at a time).
const SIEGE_GAP: Duration = Duration::from_secs(3);
/// The longest request body read from CS2.
const MAX_BODY: usize = 1 << 20;

/// Where events go: the engine's inbox.
pub(crate) type Sink = Arc<dyn Fn(Command) + Send + Sync>;

// ---------------------------------------------------------------------------
// CS2
// ---------------------------------------------------------------------------

/// What one CS2 payload says about the local player.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Cs2Snap {
    map: String,
    kills: i64,
    deaths: i64,
    mvps: i64,
    round_kills: i64,
    round_hs: i64,
    bomb: String,
}

/// Turns CS2's stream of payloads into events by comparing each with the one before.
#[derive(Default)]
pub(crate) struct Cs2Tracker {
    prev: Option<Cs2Snap>,
}

impl Cs2Tracker {
    /// The events one payload caused. `token` is the secret in our config file.
    pub(crate) fn on_payload(&mut self, body: &str, token: &str) -> Vec<&'static str> {
        let Ok(v) = serde_json::from_str::<Value>(body) else { return Vec::new() };
        if !token.is_empty() && v["auth"]["token"].as_str() != Some(token) {
            return Vec::new();
        }
        let (Some(me), Some(who)) =
            (v["provider"]["steamid"].as_str(), v["player"]["steamid"].as_str())
        else {
            return Vec::new();
        };
        if me != who {
            // Watching someone else: their counters are not ours, and ours restart on return.
            self.prev = None;
            return Vec::new();
        }
        let (state, stats) = (&v["player"]["state"], &v["player"]["match_stats"]);
        if !state.is_object() || !stats.is_object() {
            return Vec::new();
        }
        let n = |x: &Value| x.as_i64().unwrap_or(0);
        let snap = Cs2Snap {
            map: v["map"]["name"].as_str().unwrap_or_default().to_owned(),
            kills: n(&stats["kills"]),
            deaths: n(&stats["deaths"]),
            mvps: n(&stats["mvps"]),
            round_kills: n(&state["round_kills"]),
            round_hs: n(&state["round_killhs"]),
            bomb: v["round"]["bomb"].as_str().unwrap_or_default().to_ascii_lowercase(),
        };
        let Some(prev) = self.prev.replace(snap.clone()) else { return Vec::new() };
        // A new map or match starts the counters over: that is a new baseline, not events.
        if prev.map != snap.map
            || snap.kills < prev.kills
            || snap.deaths < prev.deaths
            || snap.mvps < prev.mvps
        {
            return Vec::new();
        }
        let mut out = Vec::new();
        if snap.kills > prev.kills {
            out.push("kill");
        }
        if snap.round_hs > prev.round_hs {
            out.push("headshot");
        }
        if snap.round_kills > prev.round_kills {
            match snap.round_kills {
                2..=4 => out.push("multi_kill"),
                5.. => out.push("ace"),
                _ => {}
            }
        }
        if snap.mvps > prev.mvps {
            out.push("mvp");
        }
        if snap.bomb != prev.bomb {
            match snap.bomb.as_str() {
                "planted" => out.push("bomb_planted"),
                "defused" => out.push("bomb_defused"),
                _ => {}
            }
        }
        if snap.deaths > prev.deaths {
            out.push("death");
        }
        out
    }
}

/// The body of one HTTP request: waits for the headers, then `Content-Length` bytes.
fn read_body(r: &mut impl Read) -> io::Result<String> {
    let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_owned());
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let (head_end, len) = loop {
        let n = r.read(&mut chunk)?;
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
        if buf.len() > MAX_BODY {
            return Err(bad("headers too long"));
        }
    };
    if len > MAX_BODY {
        return Err(bad("body too long"));
    }
    while buf.len() < head_end + len {
        let n = r.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let end = (head_end + len).min(buf.len());
    Ok(String::from_utf8_lossy(&buf[head_end..end]).into_owned())
}

/// Answers CS2's posts on [`CS2_PORT`] until `stop`, giving each body to `on_body`.
fn serve_cs2(stop: &AtomicBool, mut on_body: impl FnMut(&str)) {
    let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, CS2_PORT)) {
        Ok(l) => l,
        Err(error) => {
            tracing::warn!(%error, port = CS2_PORT, "CS2 auto clips can't listen");
            return;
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
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                if let Ok(body) = read_body(&mut stream) {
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

/// Where `nick` stands in `msg` as a whole name, not as part of another one.
fn find_name(msg: &str, nick: &str) -> Option<usize> {
    msg.match_indices(nick).map(|(at, _)| at).find(|&at| {
        !msg[..at].chars().next_back().is_some_and(is_word)
            && !msg[at + nick.len()..].chars().next().is_some_and(is_word)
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
    let killed = low.contains("destroyed") || low.contains("shot down");
    match (first, killed) {
        (true, true) => Some("kill"),
        (false, true) => Some("death"),
        (true, false) if low.contains("set afire") => Some("set_afire"),
        _ => None,
    }
}

/// Turns War Thunder's kill feed into events. Message ids keep counting across matches.
#[derive(Default)]
pub(crate) struct WtTracker {
    /// The newest message seen. `None` until the first poll, which only sets it, so old
    /// messages never fire.
    last_id: Option<u64>,
    last_kill: Option<Instant>,
}

impl WtTracker {
    /// The game stopped answering; the next answer sets the baseline again.
    pub(crate) fn reset(&mut self) {
        self.last_id = None;
        self.last_kill = None;
    }

    /// The events in one `hudmsg` answer. Two kills within `window` also make a multi-kill.
    pub(crate) fn on_poll(
        &mut self,
        body: &str,
        nick: &str,
        now: Instant,
        window: Duration,
    ) -> Vec<&'static str> {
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
        let Some(last) = self.last_id else {
            self.last_id = Some(newest.unwrap_or(0));
            return Vec::new();
        };
        self.last_id = Some(newest.map_or(last, |n| n.max(last)));
        let mut out = Vec::new();
        for (_, msg) in msgs.into_iter().filter(|m| m.0 > last) {
            let Some(event) = wt_event(msg, nick) else { continue };
            out.push(event);
            if event == "kill" {
                if self.last_kill.is_some_and(|t| now.duration_since(t) <= window) {
                    out.push("multi_kill");
                }
                self.last_kill = Some(now);
            }
        }
        out
    }
}

/// One `GET` on War Thunder's local API; the whole answer.
fn wt_get(path: &str) -> io::Result<String> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, WT_PORT));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(200))?;
    stream.set_read_timeout(Some(Duration::from_millis(500)))?;
    stream.set_write_timeout(Some(Duration::from_millis(500)))?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{WT_PORT}\r\nConnection: close\r\n\r\n"
    )?;
    let mut out = Vec::new();
    stream.take(MAX_BODY as u64).read_to_end(&mut out)?;
    Ok(String::from_utf8_lossy(&out).into_owned())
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

/// Turns the OCR text of Deadlock's kill banner into events. A banner stays up for seconds and is
/// read several times a second, so only its appearing counts, and kills come at most
/// [`DL_COOLDOWN`] apart.
// ponytail: a second kill while the first banner is still up looks the same, so it is missed.
#[derive(Default)]
pub(crate) struct DlTracker {
    shown: bool,
    last_fire: Option<Instant>,
    last_kill: Option<Instant>,
}

impl DlTracker {
    /// The events one reading caused. Two kills within `window` also make a multi-kill.
    pub(crate) fn on_text(
        &mut self,
        text: &str,
        now: Instant,
        window: Duration,
    ) -> Vec<&'static str> {
        let shown = dl_banner(text);
        let appeared = shown && !self.shown;
        self.shown = shown;
        if !appeared || self.last_fire.is_some_and(|t| now.duration_since(t) < DL_COOLDOWN) {
            return Vec::new();
        }
        self.last_fire = Some(now);
        let mut out = vec!["kill"];
        if self.last_kill.is_some_and(|t| now.duration_since(t) <= window) {
            out.push("multi_kill");
        }
        self.last_kill = Some(now);
        out
    }
}

// Rainbow Six Siege
// ---------------------------------------------------------------------------

/// The events of one round's kills, `(offset secs after the round's timestamp, event id)` in
/// time order. `kills` are `(offset, headshot)`. Kills within `window` seconds of the one before
/// make a multi-kill; the round's fifth kill is an ace.
fn siege_events(kills: &[(u32, bool)], window: u32) -> Vec<(u32, &'static str)> {
    let mut kills = kills.to_vec();
    kills.sort_unstable();
    let mut out = Vec::new();
    let (mut streak, mut prev) = (0_u32, None::<u32>);
    for (i, &(at, headshot)) in kills.iter().enumerate() {
        streak = if prev.is_some_and(|p| at - p <= window) { streak + 1 } else { 1 };
        prev = Some(at);
        out.push((at, "kill"));
        if headshot {
            out.push((at, "headshot"));
        }
        if i == 4 {
            out.push((at, "ace"));
        } else if streak >= 2 {
            out.push((at, "multi_kill"));
        }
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

/// Reads one finished round and hands its kills to the engine.
fn siege_round(path: &Path, key: &Key, sink: &Sink, stop: &AtomicBool) {
    let parsed = std::fs::read(path)
        .map_err(|e| e.to_string())
        .and_then(|data| r6_replay::parse_round(&data).map_err(|e| e.to_string()));
    let round = match parsed {
        Ok(round) => round,
        Err(error) => {
            tracing::warn!(%error, "Siege replay unreadable");
            return;
        }
    };
    // Two kills this close make a multi-kill, even when joining clips is off.
    let events = siege_events(&r6_replay::local_kills(&round), key.join.max(10));
    let mut prev = None::<u32>;
    for (at, id) in events {
        if prev.is_some_and(|p| at - p > key.join) && sleep_stop(stop, SIEGE_GAP) {
            return;
        }
        prev = Some(at);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_secs()).ok())
            .unwrap_or(0);
        key.fire_ago(sink, id, secs_ago(now, replay_unix(round.timestamp), at));
    }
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

/// Watches Siege's replay folder until `stop`. Files already there when it starts are old rounds.
fn siege_poll(stop: &AtomicBool, key: &Key, sink: &Sink) {
    let Some(root) = key.replay_dir.as_deref() else { return };
    // Per file: its size and how many scans it has held it, or `None` once the round was handled.
    let mut seen: HashMap<PathBuf, Option<(u64, u8)>> = HashMap::new();
    let mut first = true;
    while !stop.load(Ordering::Relaxed) {
        for (path, len) in rec_files(root) {
            let state = match seen.get(&path) {
                None if first => None,
                None => Some((len, 0)),
                Some(None) => None,
                Some(&Some((prev, n))) if prev == len && len > 0 => {
                    if n + 1 >= SIEGE_STABLE_POLLS {
                        siege_round(&path, key, sink, stop);
                        None
                    } else {
                        Some((len, n + 1))
                    }
                }
                Some(_) => Some((len, 0)),
            };
            seen.insert(path, state);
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
    /// the game, or with no event picked), a War Thunder profile with no name yet, or Siege when
    /// the tracked game isn't it (`game_path` is the tracked game's exe path, if it has one).
    fn for_game(s: &Settings, game: AutoGame, game_path: Option<&str>) -> Option<Self> {
        let a = &s.auto_clips;
        let profile = game.exes().iter().find_map(|exe| s.profiles.find(exe))?;
        let events = profile.auto_clips.active_events(game);
        if !a.enabled || !profile.auto_clips.enabled || !s.dvr.enabled || events.is_empty() {
            return None;
        }
        let nickname = profile.auto_clips.nickname.trim().to_owned();
        if game == AutoGame::WarThunder && nickname.is_empty() {
            return None;
        }
        let replay_dir = match game {
            AutoGame::Siege => Some(siege_replay_dir(game_path?)?),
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

    /// Sends `id`, which happened `ago_secs` ago, if this feed's profile wants it.
    fn fire_ago(&self, sink: &Sink, id: &'static str, ago_secs: i64) {
        if self.events.iter().any(|e| e == id) {
            sink(Command::AutoClipAgo {
                label: id.to_owned(),
                ago: Hns::from_secs(ago_secs),
                before: Hns::from_secs(i64::from(self.before)),
                after: Hns::from_secs(i64::from(self.after)),
            });
        }
    }

    /// Sends `id` to the engine if this feed's profile wants it.
    fn fire(&self, sink: &Sink, id: &'static str) {
        if self.events.iter().any(|e| e == id) {
            sink(Command::AutoClip {
                label: id.to_owned(),
                at: None,
                before: Hns::from_secs(i64::from(self.before)),
                after: Hns::from_secs(i64::from(self.after)),
            });
        }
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
                        for id in tracker.on_payload(body, &key.token) {
                            key.fire(&sink, id);
                        }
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
    while !stop.load(Ordering::Relaxed) {
        match wt_get(&format!("/hudmsg?lastEvt=0&lastDmg={last_dmg}")) {
            Ok(body) => {
                for id in tracker.on_poll(&body, &key.nickname, Instant::now(), window) {
                    key.fire(sink, id);
                }
                last_dmg = tracker.last_id.unwrap_or(0);
            }
            Err(_) => {
                tracker.reset();
                last_dmg = 0;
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
        let text = reader(DL_REGION).unwrap_or_default();
        for id in tracker.on_text(&text, Instant::now(), window) {
            key.fire(sink, id);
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
            r#"{{"provider":{{"steamid":"{me}"}},"map":{{"name":"{map}"}},
            "round":{{"phase":"live","bomb":"{bomb}"}},
            "player":{{"steamid":"{who}","state":{{"round_kills":{rk},"round_killhs":{hs}}},
            "match_stats":{{"kills":{kills},"deaths":1,"mvps":0}}}}}}"#
        )
    }

    #[test]
    fn cs2_kills_build_up_to_multi_kills_and_an_ace() {
        let mut t = Cs2Tracker::default();
        assert!(t.on_payload(&cs2("1", "1", "de_dust2", 0, 0, 0, ""), "").is_empty(), "baseline");
        assert_eq!(t.on_payload(&cs2("1", "1", "de_dust2", 1, 1, 0, ""), ""), ["kill"]);
        assert_eq!(
            t.on_payload(&cs2("1", "1", "de_dust2", 2, 2, 1, ""), ""),
            ["kill", "headshot", "multi_kill"]
        );
        assert_eq!(t.on_payload(&cs2("1", "1", "de_dust2", 2, 2, 1, ""), ""), Vec::<&str>::new());
        assert_eq!(t.on_payload(&cs2("1", "1", "de_dust2", 5, 5, 1, ""), ""), ["kill", "ace"]);
    }

    #[test]
    fn cs2_bomb_changes_fire_once_and_ignore_case() {
        let mut t = Cs2Tracker::default();
        t.on_payload(&cs2("1", "1", "m", 0, 0, 0, ""), "");
        assert_eq!(t.on_payload(&cs2("1", "1", "m", 0, 0, 0, "Planted"), ""), ["bomb_planted"]);
        assert!(t.on_payload(&cs2("1", "1", "m", 0, 0, 0, "planted"), "").is_empty());
        assert_eq!(t.on_payload(&cs2("1", "1", "m", 0, 0, 0, "defused"), ""), ["bomb_defused"]);
        assert!(t.on_payload(&cs2("1", "1", "m", 0, 0, 0, "exploded"), "").is_empty());
    }

    #[test]
    fn cs2_ignores_spectating_and_resets_on_a_new_map_or_lower_counters() {
        let mut t = Cs2Tracker::default();
        t.on_payload(&cs2("1", "1", "a", 3, 0, 0, ""), "");
        assert!(t.on_payload(&cs2("1", "2", "a", 9, 4, 0, ""), "").is_empty(), "someone else");
        assert!(t.on_payload(&cs2("1", "1", "a", 9, 0, 0, ""), "").is_empty(), "new baseline");
        assert!(t.on_payload(&cs2("1", "1", "b", 12, 3, 0, ""), "").is_empty(), "new map");
        assert!(t.on_payload(&cs2("1", "1", "b", 0, 0, 0, ""), "").is_empty(), "counters down");
        assert_eq!(t.on_payload(&cs2("1", "1", "b", 1, 1, 0, ""), ""), ["kill"]);
    }

    #[test]
    fn cs2_rejects_missing_null_non_string_and_wrong_tokens() {
        let base = cs2("1", "1", "a", 0, 0, 0, "");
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
        t.on_payload(&with(r#"{"token":"secret"}"#), "secret");
        assert!(t.prev.is_some());
        t.on_payload("not json", "secret");
        assert!(t.prev.is_some());
    }

    #[test]
    fn http_body_is_read_by_content_length() {
        let req = b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\n\r\nhelloEXTRA";
        assert_eq!(read_body(&mut &req[..]).unwrap(), "hello");
        assert!(read_body(&mut &b"GET / HTTP/1.1\r\n"[..]).is_err());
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
        assert!(dl_banner("Kill Streak!"));
        assert!(!dl_banner("Haze killed Seven"));
        assert!(!dl_banner(""));
    }

    #[test]
    fn dl_kills_fire_when_the_banner_appears_and_are_debounced() {
        let (mut t, now, win) = (DlTracker::default(), Instant::now(), Duration::from_secs(10));
        let secs = |n| now + Duration::from_secs(n);
        assert!(t.on_text("", now, win).is_empty());
        assert_eq!(t.on_text("you killed A", secs(1), win), ["kill"]);
        assert!(t.on_text("you killed A", secs(2), win).is_empty(), "same banner, still up");
        assert!(t.on_text("", secs(3), win).is_empty());
        assert!(t.on_text("you killed B", secs(4), win).is_empty(), "inside the cooldown");
        assert!(t.on_text("", secs(5), win).is_empty());
        assert_eq!(t.on_text("you killed C", secs(8), win), ["kill", "multi_kill"]);
        assert!(t.on_text("", secs(9), win).is_empty());
        assert_eq!(t.on_text("you killed D", secs(30), win), ["kill"], "too long ago");
    }

    #[test]
    fn siege_kills_make_multi_kills_and_an_ace() {
        // Kills at 100 s (headshot), 105 s, then 200 s, 203 s, 206 s: five in the round.
        let kills = [(203, false), (100, true), (206, false), (105, false), (200, false)];
        assert_eq!(
            siege_events(&kills, 10),
            [
                (100, "kill"),
                (100, "headshot"),
                (105, "kill"),
                (105, "multi_kill"),
                (200, "kill"),
                (203, "kill"),
                (203, "multi_kill"),
                (206, "kill"),
                (206, "ace"),
            ]
        );
        assert!(siege_events(&[], 10).is_empty());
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
    fn feeds_run_only_for_games_that_are_on_and_named() {
        let mut s = Settings::default();
        assert!(Key::for_game(&s, AutoGame::Cs2, None).is_none(), "profile switch is off");
        s.profiles.games[0].auto_clips.enabled = true;
        let key = Key::for_game(&s, AutoGame::Cs2, None).unwrap();
        assert_eq!(key.events, ["multi_kill", "ace", "mvp", "bomb_defused"]);
        s.auto_clips.enabled = false;
        assert!(Key::for_game(&s, AutoGame::Cs2, None).is_none(), "master switch is off");
        s.auto_clips.enabled = true;
        assert!(Key::for_game(&s, AutoGame::WarThunder, None).is_none(), "no aces.exe profile");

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
