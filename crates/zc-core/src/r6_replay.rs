//! Minimal parser for Rainbow Six Siege match replays (`.rec`, one file per round).
//!
//! Ported from [r6-dissect](https://github.com/redraskal/r6-dissect) (MIT, Copyright (c) 2022
//! Benjamin Ryan); see `THIRD_PARTY_NOTICES.md`. Only what ZeroClip needs is ported: the
//! header, the player list, the round clock, kill feedback and the bomb-plant timer.
//! Operators, scoreboard, defuser disable, win conditions and the pre-Y9S1 formats are not.
//!
//! The format is reverse engineered, so Ubisoft can break it with any season patch. Unknown
//! layouts fail soft (an unreadable packet is skipped) rather than panic.
//!
//! Pure functions on `&[u8]`: no I/O, no Windows.

use std::collections::HashMap;
use std::io::Read;

use ruzstd::decoding::StreamingDecoder;

/// Why a replay could not be parsed.
#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    /// Neither a `dissect` header nor a zstd stream.
    #[error("not a Siege replay file")]
    NotReplay,
    /// The zstd data could not be decoded.
    #[error("zstd decode failed: {0}")]
    Zstd(String),
    /// The `dissect` header is cut off or malformed.
    #[error("malformed replay header")]
    Header,
    /// A required header property is missing or not a number.
    #[error("header property `{0}` missing or invalid")]
    Field(&'static str),
    /// A game build older than the kill-feed layout this parser knows.
    #[error("replay from game build {0} is too old to read")]
    TooOld(i64),
}

/// A player listed in the replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Player {
    /// Header player id (`playerid`); matches [`Round::recording_player_id`].
    pub id: u64,
    /// Ubisoft profile id from the player packet; empty when it was not found.
    pub profile_id: String,
    /// In-game name.
    pub username: String,
}

/// A kill from the match feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kill {
    /// Username of the killer.
    pub killer: String,
    /// Username of the victim.
    pub target: String,
    /// Whether the kill was a headshot.
    pub headshot: bool,
    /// Round clock (seconds left on the displayed countdown) when the kill was logged.
    pub clock_secs: u32,
    /// True when the bomb had already been planted, so `clock_secs` is the defuse countdown.
    pub post_plant: bool,
    /// Seconds after [`Round::timestamp`] when this kill happened, computed using the round's
    /// detected prep/action/post-plant phase timings.
    pub offset_secs: u32,
}

/// One parsed round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Round {
    /// Profile id of the player who recorded the replay (may be empty on old builds).
    pub recording_profile_id: String,
    /// Header player id of the recording player.
    pub recording_player_id: u64,
    /// When the round's prep phase started: the header `datetime` digits read as if UTC, but the
    /// game writes the PC's local time, so callers must subtract the local UTC offset.
    pub timestamp: i64,
    /// Round number within the match.
    pub round_number: u32,
    /// Players found in the replay.
    pub players: Vec<Player>,
    /// Kills in log order, duplicates removed.
    pub kills: Vec<Kill>,
    /// Action-phase clock reading when the bomb was planted, if it was.
    pub plant: Option<u32>,
}

// Seconds of prep phase before the action countdown starts.
const PREP_SECS: u32 = 45;
// Length of the action countdown.
const ACTION_SECS: u32 = 180;
// The defuse countdown already reads this at the moment of the plant.
const DEFUSE_START: u32 = 44;

// Code versions from r6-dissect `version.go`.
const Y8S1: i64 = 7_408_213;
const Y9S1_UPDATE3: i64 = 8_211_379;
const Y9S3: i64 = 8_506_016;

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const DISSECT_MAGIC: &[u8] = b"dissect";

// Packet markers (r6-dissect `reader.go`).
const PLAYER: &[u8] = &[0x22, 0x07, 0x94, 0x9B, 0xDC];
const TIME: &[u8] = &[0x1F, 0x07, 0xEF, 0xC9];
const FEEDBACK: &[u8] = &[0x59, 0x34, 0xE5, 0x8B, 0x04];
const DEFUSER: &[u8] = &[0x22, 0xA9, 0xC8, 0x58, 0xD9];
// Inside a kill feedback packet (`feedback.go`).
const KILL: &[u8] = &[0x22, 0xD9, 0x13, 0x3C, 0xBA];

/// Parse one `.rec` file.
pub fn parse_round(data: &[u8]) -> Result<Round, ReplayError> {
    if data.starts_with(&ZSTD_MAGIC) {
        // Before Y8S4 the whole file is zstd and the header is inside it.
        let all = decompress(data)?;
        let mut cur = Cursor::new(&all);
        let header = read_header(&mut cur)?;
        if header.code < Y9S1_UPDATE3 {
            return Err(ReplayError::TooOld(header.code));
        }
        let mut scanner = BodyScanner::new(header);
        scanner.scan_slice(&all[cur.pos..], true);
        Ok(scanner.finish())
    } else if data.starts_with(b"diss") {
        // Y8S4+: plain header, then zstd frames back to back. Stream frame-by-frame so a 70+ MiB
        // replay never hits a low whole-buffer cap or allocates the entire decompressed body.
        let mut cur = Cursor::new(data);
        let header = read_header(&mut cur)?;
        if header.code < Y9S1_UPDATE3 {
            return Err(ReplayError::TooOld(header.code));
        }
        let mut scanner = BodyScanner::new(header);
        stream_scan(&data[cur.pos..], MAX_DECOMPRESSED, |chunk, is_last| {
            scanner.feed(chunk, is_last);
        })?;
        Ok(scanner.finish())
    } else {
        Err(ReplayError::NotReplay)
    }
}

/// Username of the player who recorded the replay: matched by player id first, then by
/// profile id.
pub fn local_username(round: &Round) -> Option<&str> {
    let by_id = round.players.iter().find(|p| p.id == round.recording_player_id);
    let found = by_id.or_else(|| {
        if round.recording_profile_id.is_empty() {
            return None;
        }
        round.players.iter().find(|p| p.profile_id == round.recording_profile_id)
    });
    found.map(|p| p.username.as_str()).filter(|u| !u.is_empty())
}

/// Seconds after [`Round::timestamp`] at which an event with this round clock happened.
///
/// Pass `plant_clock = None` for events before the plant: the action phase starts
/// 45 s after the timestamp and counts down from 180 s, so
/// `offset = 45 + (180 - clock)`. For events after the plant pass the plant's action clock:
/// the clock then restarts as the 45 s defuse countdown, which already reads 44 at the plant,
/// so `offset = plant_offset + (44 - clock)`.
///
/// r6-dissect does not do this conversion: it exposes the raw clock (`TimeInSeconds`) only,
/// and never tells pre- from post-plant kills apart. The 45 s prep / 180 s action lengths are
/// Siege's standard round timing; not yet checked against a real replay.
// ponytail: a kill during prep (clock counting down from 45) is mistaken for a late
// action-phase kill; track the phase from the clock jump if that turns out to matter.
pub fn event_offset_secs(clock_secs: u32, plant_clock: Option<u32>) -> u32 {
    let action = |clock: u32| PREP_SECS + ACTION_SECS.saturating_sub(clock);
    match plant_clock {
        None => action(clock_secs),
        Some(plant) => action(plant) + DEFUSE_START.saturating_sub(clock_secs),
    }
}

/// The local player's kills as `(offset secs after the timestamp, headshot)`.
pub fn local_kills(round: &Round) -> Vec<(u32, bool)> {
    let Some(me) = local_username(round) else { return Vec::new() };
    round.kills.iter().filter(|k| k.killer == me).map(|k| (k.offset_secs, k.headshot)).collect()
}

// ---------------------------------------------------------------------------------------
// Decompression
// ---------------------------------------------------------------------------------------

/// Maximum decompressed bytes read from a single replay file (256 MiB), guarding against bombs
/// while comfortably covering full-length ranked/overtime rounds (commonly 60–90+ MiB).
const MAX_DECOMPRESSED: usize = 256 << 20;
/// Largest `.rec` file worth reading: real ones stay well under this.
pub const MAX_FILE_BYTES: u64 = 128 << 20;
/// Most players and kills kept for one round; far above any real match, so a crafted file cannot
/// make the duplicate checks quadratic.
const MAX_PLAYERS: usize = 64;
const MAX_KILLS: usize = 1024;
/// Maximum consecutive false `ZSTD_MAGIC` hits before giving up.
const MAX_BAD_MAGICS: usize = 32;

/// Decode zstd frames laid end to end, ignoring bytes between frames (r6-dissect scans for
/// the magic the same way). Decoding stops at the first bad frame once some data is out: a
/// replay read while Siege is still flushing it ends in a cut frame.
fn decompress(data: &[u8]) -> Result<Vec<u8>, ReplayError> {
    decompress_limited(data, MAX_DECOMPRESSED)
}

fn decompress_limited(data: &[u8], limit: usize) -> Result<Vec<u8>, ReplayError> {
    let mut out = Vec::new();
    stream_scan(data, limit, |chunk, _| out.extend_from_slice(chunk))?;
    Ok(out)
}

fn stream_scan(
    data: &[u8],
    limit: usize,
    mut on_chunk: impl FnMut(&[u8], bool),
) -> Result<usize, ReplayError> {
    let mut total = 0usize;
    let mut pos = 0usize;
    let mut bad_magics = 0usize;
    let mut last_err: Option<ReplayError> = None;
    let mut frame_buf = Vec::new();

    while let Some(i) = find(&data[pos..], &ZSTD_MAGIC) {
        let remaining = limit.saturating_sub(total);
        if remaining == 0 {
            break;
        }
        let mut src: &[u8] = &data[pos + i..];
        let before = src.len();
        frame_buf.clear();
        let res = StreamingDecoder::new(&mut src)
            .map_err(|e| ReplayError::Zstd(format!("{e:?}")))
            .and_then(|dec| {
                dec.take(remaining as u64)
                    .read_to_end(&mut frame_buf)
                    .map(|_| ())
                    .map_err(|e| ReplayError::Zstd(e.to_string()))
            });
        match res {
            Ok(()) => {
                bad_magics = 0;
                if !frame_buf.is_empty() {
                    total += frame_buf.len();
                    on_chunk(&frame_buf, false);
                }
                pos += i + (before - src.len()).max(ZSTD_MAGIC.len());
            }
            Err(e) => {
                last_err = Some(e);
                bad_magics += 1;
                if total > 0 && bad_magics >= MAX_BAD_MAGICS {
                    break;
                }
                if total > 0 && pos + i + ZSTD_MAGIC.len() >= data.len() {
                    break;
                }
                // False magic inside padding/data, or cut trailing frame: keep scanning until cap.
                if total > 0 && bad_magics > 1 {
                    pos += i + ZSTD_MAGIC.len();
                } else if total == 0 && bad_magics >= MAX_BAD_MAGICS {
                    return Err(last_err.unwrap_or(ReplayError::NotReplay));
                } else {
                    pos += i + ZSTD_MAGIC.len();
                }
            }
        }
    }
    if total == 0 {
        return Err(last_err.unwrap_or(ReplayError::NotReplay));
    }
    on_chunk(&[], true);
    Ok(total)
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

// ---------------------------------------------------------------------------------------
// Cursor over bytes (mirrors r6-dissect's Reader helpers; every read is bounds-checked)
// ---------------------------------------------------------------------------------------

struct Cursor<'a> {
    b: &'a [u8],
    pos: usize,
    /// Bytes [`Cursor::seek`] may still search.
    budget: usize,
}

impl<'a> Cursor<'a> {
    fn new(b: &'a [u8]) -> Self {
        Self { b, pos: 0, budget: usize::MAX }
    }

    fn at(b: &'a [u8], pos: usize) -> Self {
        Self { b, pos, budget: usize::MAX }
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n).filter(|&e| e <= self.b.len())?;
        let s = &self.b[self.pos..end];
        self.pos = end;
        Some(s)
    }

    fn skip(&mut self, n: usize) -> Option<()> {
        self.take(n).map(drop)
    }

    fn byte(&mut self) -> Option<u8> {
        self.take(1).map(|s| s[0])
    }

    /// Length-prefixed (1 byte) string.
    fn string(&mut self) -> Option<String> {
        let n = self.byte()? as usize;
        self.take(n).map(|s| String::from_utf8_lossy(s).into_owned())
    }

    /// One size byte, then 4 little-endian bytes.
    fn u32(&mut self) -> Option<u32> {
        self.skip(1)?;
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    /// One size byte, then 8 little-endian bytes.
    fn u64(&mut self) -> Option<u64> {
        self.skip(1)?;
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    /// Advance to just past the next occurrence of `pattern`.
    fn seek(&mut self, pattern: &[u8]) -> Option<()> {
        let rest = &self.b[self.pos..];
        let hay = &rest[..rest.len().min(self.budget)];
        let found = find(hay, pattern).map(|i| i + pattern.len());
        self.budget -= found.unwrap_or(hay.len());
        self.pos += found?;
        Some(())
    }
}

// ---------------------------------------------------------------------------------------
// Header (`header.go`)
// ---------------------------------------------------------------------------------------

struct Header {
    code: i64,
    timestamp: i64,
    recording_player_id: u64,
    recording_profile_id: String,
    round_number: u32,
    players: Vec<Player>,
}

/// `readHeaderMagic` + `readHeader`: the `dissect` tag, two runs of seven zero bytes, then
/// `(len, 7 zero bytes, text)` key/value strings until `teamscore1` has been seen.
fn read_header(c: &mut Cursor) -> Result<Header, ReplayError> {
    if c.take(DISSECT_MAGIC.len()) != Some(DISSECT_MAGIC) {
        return Err(ReplayError::NotReplay);
    }
    let (mut run, mut runs) = (0, 0);
    while runs != 2 {
        let b = c.byte().ok_or(ReplayError::Header)?;
        if b != 0 {
            run = 0;
        } else if run == 6 {
            run = 0;
            runs += 1;
        } else {
            run += 1;
        }
    }

    let mut props: HashMap<String, String> = HashMap::new();
    let mut players = Vec::new();
    let mut cur: Option<Player> = None;
    while !props.contains_key("teamscore1") {
        let k = header_string(c)?;
        let v = header_string(c)?;
        if k == "playerid" {
            players.extend(cur.take());
            cur = Some(Player {
                id: v.parse().map_err(|_| ReplayError::Field("playerid"))?,
                profile_id: String::new(),
                username: String::new(),
            });
            continue;
        }
        if (k == "playlistcategory" || k == "id") && cur.is_some() {
            players.extend(cur.take());
        }
        match (&mut cur, k.as_str()) {
            (Some(p), "playername") => p.username = v,
            // Per-player fields we do not need.
            (
                Some(_),
                "team" | "heroname" | "alliance" | "roleimage" | "rolename" | "roleportrait",
            ) => {}
            _ => {
                props.insert(k.clone(), v);
            }
        }
    }
    players.extend(cur.take());
    players.truncate(MAX_PLAYERS);

    let num = |key: &'static str| -> Result<i64, ReplayError> {
        props.get(key).and_then(|v| v.parse().ok()).ok_or(ReplayError::Field(key))
    };
    Ok(Header {
        code: num("code")?,
        timestamp: props
            .get("datetime")
            .and_then(|s| parse_datetime(s))
            .ok_or(ReplayError::Field("datetime"))?,
        recording_player_id: props
            .get("recordingplayerid")
            .and_then(|v| v.parse().ok())
            .ok_or(ReplayError::Field("recordingplayerid"))?,
        recording_profile_id: props.get("recordingprofileid").cloned().unwrap_or_default(),
        round_number: u32::try_from(num("roundnumber")?)
            .map_err(|_| ReplayError::Field("roundnumber"))?,
        players,
    })
}

fn header_string(c: &mut Cursor) -> Result<String, ReplayError> {
    let n = c.byte().ok_or(ReplayError::Header)? as usize;
    if c.take(7).ok_or(ReplayError::Header)? != [0u8; 7] {
        return Err(ReplayError::Header);
    }
    let s = c.take(n).ok_or(ReplayError::Header)?;
    Ok(String::from_utf8_lossy(s).into_owned())
}

/// `YYYY-MM-DD-HH-MM-SS` (UTC) to unix seconds.
fn parse_datetime(s: &str) -> Option<i64> {
    let mut it = s.split('-').map(|p| p.parse::<i64>().ok());
    let (y, mo, d, h, mi, se) =
        (it.next()??, it.next()??, it.next()??, it.next()??, it.next()??, it.next()??);
    if it.next().is_some() || !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    // Bounds that also keep the arithmetic below from overflowing.
    if !(1970..=9999).contains(&y)
        || !(0..24).contains(&h)
        || !(0..60).contains(&mi)
        || !(0..=60).contains(&se)
    {
        return None;
    }
    // Days since 1970-01-01 (Howard Hinnant's days_from_civil).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (mo + if mo > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + se)
}

// ---------------------------------------------------------------------------------------
// Body: streaming pass over the decompressed stream, handlers run in file order
// ---------------------------------------------------------------------------------------

/// Overlap kept between streaming zstd chunks so packets spanning a frame boundary still parse.
const STREAM_OVERLAP: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Prep,
    Action,
    PostPlant,
}

struct BodyScanner {
    header: Header,
    players: Vec<Player>,
    kills: Vec<Kill>,
    plant: Option<u32>,
    plant_offset: u32,
    clock: Option<u32>,
    prev_nonzero_clock: Option<u32>,
    phase: Phase,
    prep_secs: u32,
    prep_inferred: bool,
    action_secs: u32,
    action_inferred: bool,
    saw_defuser: bool,
    has_profile: bool,
    /// Shared by every player packet's seeks, so a crafted file cannot rescan the body per marker.
    seek_budget: usize,
    tail: Vec<u8>,
}

impl BodyScanner {
    fn new(header: Header) -> Self {
        let has_profile = !header.recording_profile_id.is_empty();
        let players = header.players.clone();
        Self {
            header,
            players,
            kills: Vec::new(),
            plant: None,
            plant_offset: 0,
            clock: None,
            prev_nonzero_clock: None,
            phase: Phase::Prep,
            prep_secs: PREP_SECS,
            prep_inferred: false,
            action_secs: ACTION_SECS,
            action_inferred: false,
            saw_defuser: false,
            has_profile,
            seek_budget: MAX_DECOMPRESSED,
            tail: Vec::new(),
        }
    }

    fn feed(&mut self, chunk: &[u8], flush: bool) {
        if !chunk.is_empty() {
            self.tail.extend_from_slice(chunk);
        }
        let scan_end =
            if flush { self.tail.len() } else { self.tail.len().saturating_sub(STREAM_OVERLAP) };
        if scan_end > 0 {
            let buf = std::mem::take(&mut self.tail);
            self.scan_range(&buf, scan_end);
            self.tail = buf[scan_end..].to_vec();
        }
    }

    fn scan_slice(&mut self, body: &[u8], flush: bool) {
        if flush && self.tail.is_empty() {
            self.scan_range(body, body.len());
        } else {
            self.feed(body, flush);
        }
    }

    fn on_clock(&mut self, new_clock: u32) {
        if new_clock > 0 {
            match self.phase {
                Phase::Prep => {
                    let jumped_from_prep =
                        self.prev_nonzero_clock.is_some_and(|p| new_clock > p.saturating_add(30));
                    if jumped_from_prep || new_clock > 60 {
                        self.phase = Phase::Action;
                        if jumped_from_prep || new_clock > ACTION_SECS {
                            self.action_secs = new_clock.saturating_add(1).clamp(60, 360);
                            self.action_inferred = true;
                        }
                    } else if !self.prep_inferred && (14..=59).contains(&new_clock) {
                        self.prep_secs = (new_clock + 1).clamp(15, 60);
                        self.prep_inferred = true;
                    }
                }
                Phase::Action => {
                    if !self.action_inferred && new_clock > ACTION_SECS {
                        self.action_secs = new_clock.saturating_add(1).clamp(60, 360);
                        self.action_inferred = true;
                    }
                    // Fallback post-plant detection if `"0.00"` defuser timer formatting changes.
                    if self.saw_defuser
                        && self.plant.is_none()
                        && let Some(prev) = self.prev_nonzero_clock
                        && !(43..=46).contains(&prev)
                        && (44..=45).contains(&new_clock)
                    {
                        self.plant = Some(prev);
                        self.plant_offset = self.prep_secs + self.action_secs.saturating_sub(prev);
                        self.phase = Phase::PostPlant;
                    }
                }
                Phase::PostPlant => {}
            }
            self.prev_nonzero_clock = Some(new_clock);
        }
        self.clock = Some(new_clock);
    }

    fn offset_for(&self, clock_secs: u32) -> u32 {
        match self.phase {
            Phase::Prep => self.prep_secs.saturating_sub(clock_secs),
            Phase::Action => self.prep_secs + self.action_secs.saturating_sub(clock_secs),
            Phase::PostPlant => self.plant_offset + DEFUSE_START.saturating_sub(clock_secs),
        }
    }

    fn scan_range(&mut self, body: &[u8], limit: usize) {
        for i in 0..limit {
            let rest = &body[i..];
            let at = |p: &[u8]| rest.starts_with(p).then(|| Cursor::at(body, i + p.len()));
            if let Some(mut c) = at(PLAYER) {
                c.budget = self.seek_budget;
                if let Some(p) = read_player(&mut c, self.header.code, self.has_profile) {
                    merge_player(&mut self.players, p);
                }
                self.seek_budget = c.budget;
            } else if let Some(mut c) = at(TIME) {
                // `readTime`: the clock is a whole number of seconds left.
                if self.header.code >= Y8S1
                    && let Some(new_clock) = c.u32()
                {
                    self.on_clock(new_clock);
                }
            } else if let Some(mut c) = at(FEEDBACK) {
                if let (Some(clock_secs), Some((killer, target, headshot))) =
                    (self.clock.filter(|_| self.kills.len() < MAX_KILLS), read_kill(&mut c))
                {
                    let post_plant = self.phase == Phase::PostPlant;
                    // Dedupe duplicate packets for the same kill within 2 s, without dropping
                    // repeat kills on the same player in respawn modes (TDM/Arcade).
                    if !self.kills.iter().any(|k| {
                        k.killer == killer
                            && k.target == target
                            && k.post_plant == post_plant
                            && k.clock_secs.abs_diff(clock_secs) <= 2
                    }) {
                        let offset_secs = self.offset_for(clock_secs);
                        self.kills.push(Kill {
                            killer,
                            target,
                            headshot,
                            clock_secs,
                            post_plant,
                            offset_secs,
                        });
                    }
                }
            } else if let Some(mut c) = at(DEFUSER) {
                self.saw_defuser = true;
                // `readDefuserTimer`: the first "0.00" timer is the plant completing. Later ones
                // are the defuse, which r6-dissect also cannot tell apart from a plant start, so
                // only the first counts here.
                if let (Some(timer), Some(())) = (c.string(), c.skip(34 + 4))
                    && self.plant.is_none()
                    && timer.starts_with("0.00")
                {
                    let plant_clock = self.clock;
                    self.plant = plant_clock;
                    if let Some(pclk) = plant_clock {
                        self.plant_offset = self.prep_secs + self.action_secs.saturating_sub(pclk);
                    }
                    self.phase = Phase::PostPlant;
                }
            }
        }
    }

    fn finish(self) -> Round {
        Round {
            recording_profile_id: self.header.recording_profile_id,
            recording_player_id: self.header.recording_player_id,
            timestamp: self.header.timestamp,
            round_number: self.header.round_number,
            players: self.players,
            kills: self.kills,
            plant: self.plant,
        }
    }
}

/// `readMatchFeedback` for builds >= Y9S1 Update 3: a kill packet. Death-only packets (empty
/// killer) and non-kill feed items return `None`.
fn read_kill(c: &mut Cursor) -> Option<(String, String, bool)> {
    c.skip(38)?;
    if c.byte()? != 0 || c.take(5)? != KILL {
        return None;
    }
    let killer = c.string()?;
    c.skip(15)?; // unknown (kill type?) in r6-dissect too
    let target = c.string()?;
    if killer.is_empty() {
        return None;
    }
    c.skip(56)?;
    let headshot = c.byte()? == 1;
    Some((killer, target, headshot))
}

/// `readPlayer` (`player.go`), reduced to username and profile id. Returns `None` for empty
/// slots and anything that does not match the expected layout.
fn read_player(c: &mut Cursor, code: i64, has_profile: bool) -> Option<Player> {
    let username = c.string()?;
    c.seek(&[0x40, 0xF2, 0x15, 0x04])?;
    c.skip(8)?;
    if c.byte()? == 0x9D {
        return None; // duplicate marker
    }
    if c.u64()? == 0 {
        return None; // empty slot
    }
    if c.byte()? != 0x22 {
        return None;
    }
    c.seek(&[0x33, 0xD8, 0x3D, 0x4F, 0x23])?;
    c.skip(4)?; // dissect-internal player id
    c.seek(&[0xAF, 0x98, 0x99, 0xCA])?;
    if c.string()?.is_empty() {
        c.skip(10)?;
        if c.byte()? != 0x1B {
            return None;
        }
    }
    if code >= Y9S3 {
        c.seek(&[0x38, 0xDF, 0xEE, 0x88])?;
        c.skip(13)?;
        c.u64()?; // ui id
    }
    let mut p = Player { id: 0, profile_id: String::new(), username };
    if has_profile {
        c.seek(&[0x8A, 0x50, 0x9B, 0xD0])?;
        p.profile_id = c.string()?;
        c.skip(5)?;
        p.id = c.u64()?;
    }
    Some(p)
}

/// r6-dissect merges the packet into the header entry with the same name, else appends.
fn merge_player(players: &mut Vec<Player>, p: Player) {
    let full = players.len() >= MAX_PLAYERS;
    match players.iter_mut().find(|e| e.username == p.username) {
        Some(e) => e.profile_id = p.profile_id,
        None if !p.username.is_empty() && !full => players.push(p),
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use ruzstd::encoding::{CompressionLevel, compress_to_vec};

    use super::*;

    fn hstr(out: &mut Vec<u8>, s: &str) {
        out.push(s.len() as u8);
        out.extend([0u8; 7]);
        out.extend(s.as_bytes());
    }

    /// A tiny `dissect` header with two players and the given round props.
    fn header(code: &str, datetime: &str) -> Vec<u8> {
        let mut h = b"dissect".to_vec();
        h.extend([0u8; 7]);
        h.push(0x01);
        h.extend([0u8; 7]);
        let pairs = [
            ("version", "Y10S3"),
            ("code", code),
            ("datetime", datetime),
            ("recordingplayerid", "222"),
            ("recordingprofileid", "prof-me"),
            ("roundnumber", "3"),
            ("playerid", "111"),
            ("playername", "Other"),
            ("team", "0"),
            ("playerid", "222"),
            ("playername", "Me"),
            ("team", "1"),
            ("id", "match-1"),
            ("teamscore0", "1"),
            ("teamscore1", "2"),
        ];
        for (k, v) in pairs {
            hstr(&mut h, k);
            hstr(&mut h, v);
        }
        h
    }

    fn time_packet(secs: u32) -> Vec<u8> {
        let mut p = TIME.to_vec();
        p.push(4);
        p.extend(secs.to_le_bytes());
        p
    }

    fn kill_packet(killer: &str, target: &str, headshot: bool) -> Vec<u8> {
        let mut p = FEEDBACK.to_vec();
        p.extend([0u8; 38]);
        p.push(0);
        p.extend(KILL);
        p.push(killer.len() as u8);
        p.extend(killer.as_bytes());
        p.extend([0u8; 15]);
        p.push(target.len() as u8);
        p.extend(target.as_bytes());
        p.extend([0u8; 56]);
        p.push(headshot as u8);
        p.extend([0u8; 4]);
        p
    }

    fn plant_packet() -> Vec<u8> {
        let mut p = DEFUSER.to_vec();
        p.push(4);
        p.extend(b"0.00");
        p.extend([0u8; 38]);
        p
    }

    fn file(code: &str, body: &[u8]) -> Vec<u8> {
        let mut f = header(code, "2026-11-30-20-15-30");
        f.extend(compress_to_vec(body, CompressionLevel::Uncompressed));
        f
    }

    #[test]
    fn header_fields() {
        let h = header("9211553", "2026-11-30-20-15-30");
        let hdr = read_header(&mut Cursor::new(&h)).unwrap();
        assert_eq!(hdr.code, 9_211_553);
        assert_eq!(hdr.recording_player_id, 222);
        assert_eq!(hdr.recording_profile_id, "prof-me");
        assert_eq!(hdr.round_number, 3);
        assert_eq!(hdr.timestamp, 1_796_069_730);
        let names: Vec<_> = hdr.players.iter().map(|p| (p.id, p.username.as_str())).collect();
        assert_eq!(names, [(111, "Other"), (222, "Me")]);
    }

    #[test]
    fn datetime_is_utc_unix() {
        assert_eq!(parse_datetime("1970-01-01-00-00-00"), Some(0));
        assert_eq!(parse_datetime("2000-03-01-00-00-01"), Some(951_868_801));
        assert_eq!(parse_datetime("2024-02-29-12-00-00"), Some(1_709_208_000));
        assert_eq!(parse_datetime("nope"), None);
    }

    #[test]
    fn rejects_non_replay_and_bad_zstd() {
        assert!(matches!(parse_round(b""), Err(ReplayError::NotReplay)));
        assert!(matches!(parse_round(b"RIFF....not a replay"), Err(ReplayError::NotReplay)));
        // zstd magic with garbage after it
        assert!(matches!(
            parse_round(&[0x28, 0xB5, 0x2F, 0xFD, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]),
            Err(ReplayError::Zstd(_))
        ));
        // dissect header with no zstd frame after it
        assert!(parse_round(&header("9211553", "2026-11-30-20-15-30")).is_err());
        // cut-off header
        assert!(matches!(parse_round(b"dissect\0\0\0"), Err(ReplayError::Header)));
    }

    #[test]
    fn old_builds_are_refused() {
        let f = file("7000000", &time_packet(100));
        assert!(matches!(parse_round(&f), Err(ReplayError::TooOld(7_000_000))));
    }

    #[test]
    fn parses_kills_and_plant() {
        let mut body = vec![0xAA; 20];
        body.extend(time_packet(150));
        body.extend(kill_packet("Me", "Other", true));
        body.extend(kill_packet("Me", "Other", true)); // duplicate
        body.extend(kill_packet("Other", "Me", false));
        body.extend(time_packet(100));
        body.extend(plant_packet());
        body.extend(time_packet(40));
        body.extend(kill_packet("Me", "Third", false));
        let round = parse_round(&file("9211553", &body)).unwrap();

        assert_eq!(round.plant, Some(100));
        assert_eq!(round.kills.len(), 3);
        assert_eq!(local_username(&round), Some("Me"));
        // 45 + (180 - 150) = 75; plant at 45 + 80 = 125, then 125 + (44 - 40) = 129
        assert_eq!(local_kills(&round), [(75, true), (129, false)]);
    }

    #[test]
    fn two_zstd_frames_are_concatenated() {
        let mut f = header("9211553", "2026-11-30-20-15-30");
        f.extend(compress_to_vec(&time_packet(150)[..], CompressionLevel::Uncompressed));
        let mut second = kill_packet("Me", "Other", false);
        second.extend([0u8; 8]);
        f.extend(compress_to_vec(&second[..], CompressionLevel::Uncompressed));
        let round = parse_round(&f).unwrap();
        assert_eq!(local_kills(&round), [(75, false)]);
    }

    #[test]
    fn packet_spanning_zstd_frames_still_parses() {
        let mut body = time_packet(150);
        body.extend(kill_packet("Me", "Other", true));
        // Split right in the middle of the kill packet across two zstd frames.
        let split = time_packet(150).len() + 20;
        let mut f = header("9211553", "2026-11-30-20-15-30");
        f.extend(compress_to_vec(&body[..split], CompressionLevel::Uncompressed));
        f.extend(compress_to_vec(&body[split..], CompressionLevel::Uncompressed));
        let round = parse_round(&f).unwrap();
        assert_eq!(local_kills(&round), [(75, true)]);
    }

    #[test]
    fn quick_match_timings_and_prep_kills_and_respawn_kills_are_handled() {
        // Quick Match: 30 s prep (starts at 29), 165 s action (starts at 164).
        let mut body = time_packet(29);
        body.extend(time_packet(10));
        body.extend(kill_packet("Me", "SpawnPeeker", false)); // prep kill: 30 - 10 = 20 s
        body.extend(time_packet(164));
        body.extend(time_packet(120));
        body.extend(kill_packet("Me", "Other", true)); // action kill: 30 + (165 - 120) = 75 s
        body.extend(time_packet(90));
        body.extend(kill_packet("Me", "Other", false)); // respawn kill >2s later: 30 + (165 - 90) = 105 s
        let round = parse_round(&file("9211553", &body)).unwrap();
        assert_eq!(local_kills(&round), [(20, false), (75, true), (105, false)]);
    }

    #[test]
    fn post_plant_fallback_detects_defuse_clock_jump_without_zero_timer() {
        let mut body = time_packet(100);
        let mut defuser = DEFUSER.to_vec();
        defuser.push(5);
        defuser.extend(b"1.234");
        defuser.extend([0u8; 38]);
        body.extend(defuser);
        body.extend(time_packet(44)); // defuse countdown started
        body.extend(time_packet(30));
        body.extend(kill_packet("Me", "Other", false));
        let round = parse_round(&file("9211553", &body)).unwrap();
        assert_eq!(round.plant, Some(100));
        // 45 + (180 - 100) + (44 - 30) = 139
        assert_eq!(local_kills(&round), [(139, false)]);
    }

    #[test]
    fn local_username_falls_back_to_profile_id() {
        let round = Round {
            recording_profile_id: "p".into(),
            recording_player_id: 9,
            timestamp: 0,
            round_number: 1,
            players: vec![Player { id: 1, profile_id: "p".into(), username: "Me".into() }],
            kills: vec![],
            plant: None,
        };
        assert_eq!(local_username(&round), Some("Me"));
    }

    #[test]
    fn offset_math() {
        // Action phase starts 45 s in; the clock counts down from 180.
        assert_eq!(event_offset_secs(180, None), 45);
        assert_eq!(event_offset_secs(0, None), 225);
        // Plant at clock 100 is 125 s in; the defuse clock reads 44 right then.
        assert_eq!(event_offset_secs(44, Some(100)), 125);
        assert_eq!(event_offset_secs(30, Some(100)), 139);
        // Out-of-range clocks saturate instead of underflowing.
        assert_eq!(event_offset_secs(500, None), 45);
        assert_eq!(event_offset_secs(99, Some(500)), 45);
    }

    #[test]
    fn hostile_clocks_and_dates_do_not_panic() {
        let mut body = time_packet(u32::MAX - 1);
        body.extend(time_packet(u32::MAX));
        assert!(parse_round(&file("9211553", &body)).is_ok());
        assert_eq!(parse_datetime("9223372036854775807-01-01-00-00-00"), None);
        assert_eq!(parse_datetime("2026-01-01-9223372036854775807-00-00"), None);
    }

    #[test]
    fn seeks_players_and_kills_are_bounded() {
        let mut c = Cursor::new(b"aaaaaaXY");
        c.budget = 4;
        assert!(c.seek(b"XY").is_none());
        assert_eq!(c.budget, 0);

        let mut players = Vec::new();
        for i in 0..=MAX_PLAYERS {
            merge_player(
                &mut players,
                Player { id: 0, profile_id: String::new(), username: i.to_string() },
            );
        }
        assert_eq!(players.len(), MAX_PLAYERS);

        let mut body = time_packet(150);
        for i in 0..=MAX_KILLS {
            body.extend(kill_packet("Me", &i.to_string(), false));
        }
        let round = parse_round(&file("9211553", &body)).unwrap();
        assert_eq!(round.kills.len(), MAX_KILLS);
    }

    #[test]
    fn decompress_caps_output_size() {
        let payload = vec![0x5Au8; 4096];
        let frame = compress_to_vec(&payload[..], CompressionLevel::Uncompressed);
        let mut two_frames = frame.clone();
        two_frames.extend_from_slice(&frame);
        let capped = decompress_limited(&two_frames, 1024).unwrap();
        assert_eq!(capped.len(), 1024);
    }

    #[test]
    #[ignore = "needs a real .rec: set ZC_R6_REC=<path>"]
    fn real_replay() {
        let path = std::env::var("ZC_R6_REC").expect("set ZC_R6_REC=<path to a .rec>");
        let round = parse_round(&std::fs::read(path).unwrap()).unwrap();
        let me = local_username(&round).expect("recording player not found");
        let kills = local_kills(&round);
        assert!(!round.kills.is_empty(), "no kills parsed");
        for &(offset, _) in &kills {
            // The message shows what was parsed, so a failing run doubles as a dump.
            assert!(
                offset <= 45 + 180 + 45 + 1,
                "implausible offset {offset}; {me}: round {}, plant {:?}, kills {kills:?}",
                round.round_number,
                round.plant
            );
        }
    }
}
