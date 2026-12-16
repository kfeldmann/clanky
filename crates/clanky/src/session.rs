//! Session persistence (M4).
//!
//! A session is one JSONL file in `./.clanky/sessions/`, one record per
//! line. The first line is a versioned header; every later line is one
//! [`Record`] describing an event of the conversation. The format is
//! append-only (autosave writes each record as it happens, and a turn cut
//! short by an error or ctrl+c consolidates and writes its streamed deltas
//! before the process exits, so killing the TUI loses at most the event in
//! flight) and forward-compatible (unknown
//! record types are skipped on load, mirroring the provider protocol's
//! versioning policy).
//!
//! Resuming restores two things: the transcript entries the TUI renders
//! and the full [`ChatMessage`] history, so the next turn continues with
//! the complete context. [`history_from_records`] rebuilds the history;
//! tool calls that were recorded but never got a result (an interrupted
//! turn) are answered with a synthetic error result so the message
//! sequence stays valid for the backend.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clanky_protocol::{ChatMessage, ThinkingBlock, ToolCall, Usage};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::settings::SessionSettings;

/// The wire shape of a `settings` record: `SessionSettings` with
/// `#[serde(rename_all = "camelCase")]` field names and unset fields
/// elided (the `type` tag itself is added by the enum).
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSettingsRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling: Option<crate::settings::SamplingParams>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_rounds: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
    /// Reasoning passback window (`off` | `previous-turn` | `all`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_passback: Option<String>,
}

impl From<&SessionSettings> for SessionSettingsRecord {
    fn from(s: &SessionSettings) -> Self {
        Self {
            provider: s.provider.clone(),
            model: s.model.clone(),
            thinking: s.thinking.clone(),
            sampling: s.sampling.clone(),
            max_tool_rounds: s.max_tool_rounds,
            max_retries: s.max_retries,
            project: s.project.clone(),
            timeout_seconds: s.timeout_seconds,
            thinking_passback: s.thinking_passback.clone(),
        }
    }
}

impl From<&SessionSettingsRecord> for SessionSettings {
    fn from(r: &SessionSettingsRecord) -> Self {
        Self {
            provider: r.provider.clone(),
            model: r.model.clone(),
            thinking: r.thinking.clone(),
            sampling: r.sampling.clone(),
            max_tool_rounds: r.max_tool_rounds,
            max_retries: r.max_retries,
            project: r.project.clone(),
            timeout_seconds: r.timeout_seconds,
            thinking_passback: r.thinking_passback.clone(),
        }
    }
}

/// Current session file format version (§ format header).
pub const FORMAT_VERSION: u32 = 1;

/// Where sessions of the current project live.
pub fn sessions_dir() -> PathBuf {
    crate::config::project_dir().join(crate::config::SESSIONS_DIR)
}

/// Current wall-clock time as epoch milliseconds.
pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Session file header: the first line of every session file. Write-once
/// since M18: `version` and `created` only — provider/model moved to
/// `settings` records (and the old header `stopReason` was removed; the
/// per-turn `stopReason` record carries that data). `provider`/`model`
/// remain in the struct as parse-only legacy fields so pre-M18 files
/// still load; they are never written and the loader keeps using them
/// only when the file has no `settings` record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Header {
    pub version: u32,
    /// Creation time, epoch milliseconds.
    pub created: u64,
    /// Legacy (pre-M18): provider/model lived in the header before
    /// settings records took over. Parsed, never written; used only
    /// when a file carries no `settings` record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Legacy: see [`Header::provider`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// One conversation event. Serialized with a `"type"` tag (camelCase
/// field names), one JSON object per line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Record {
    /// The user's prompt.
    User { text: String },
    /// The complete thinking text of one assistant round. A round cut
    /// short carries whatever had streamed when it was cut.
    ///
    /// `blocks` carries the round's opaque passback payload (M23) — the
    /// finished reasoning blocks with their signatures / redacted data,
    /// in the order the model produced them. They are written on this
    /// record, which is written *before* the round's `assistant` record,
    /// and [`history_from_records`] folds them back onto that assistant
    /// message. Absent when the round produced no passback payload (every
    /// record written before this field existed, a provider without the
    /// concept, and any round cut short — a partial signature is
    /// unusable). The blocks are stored and replayed **verbatim**: they
    /// are provider-authored payload the provider verifies, so a resumed
    /// session must not repair, reorder or invent them.
    Thinking {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blocks: Option<Vec<ThinkingBlock>>,
    },
    /// The complete visible text of one assistant round plus its parsed
    /// tool calls (empty when the round made none). A round cut short by
    /// an error or quit carries whatever had streamed when it was cut,
    /// with no tool calls.
    Assistant { text: String, calls: Vec<ToolCall> },
    /// A tool result fed back to the model. `images` carries the inline
    /// images the result put into the model's context (`view-image`'s
    /// attachment), in full base64 — a screenshot is ~300–400 KB encoded,
    /// so the JSONL line is large, but the file format rests on "replay
    /// reconstructs exactly what the model saw" and truncating the data
    /// would break that. Absent when the result carries none (every
    /// result before this field existed, and most results always).
    ToolResult {
        name: String,
        output: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        images: Option<Vec<clanky_protocol::ImagePart>>,
    },
    /// Token usage of one completed chat round. Every chat round is its
    /// own billed request (its `prompt_tokens` restates that request's
    /// whole prompt, and a turn re-sends the conversation every round),
    /// so usage records simply sum across rounds and turns. A turn with
    /// multiple model rounds writes one record per round.
    Usage {
        #[serde(default)]
        prompt_tokens: Option<u64>,
        #[serde(default)]
        completion_tokens: Option<u64>,
        /// How many of `prompt_tokens` were served from the provider's
        /// prompt cache. Persisted because the cost display prices that
        /// portion at the cache-read rate: dropping it would re-price the
        /// cached tokens at the full input rate on `/resume`, inflating
        /// the session cost well above what the same session showed
        /// before it was quit. Absent when the backend reported none
        /// (most do not), which also keeps records written before this
        /// field existed loading unchanged.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cached_tokens: Option<u64>,
    },
    /// A turn or write error, kept so the transcript survives resume.
    Error { message: String },
    /// A retryable provider failure is being retried (`attempt` counts
    /// from 1, `delay_ms` is the backoff the turn waited). Not
    /// conversation content — nothing is folded into the history on
    /// resume — but it is the difference between "the provider failed
    /// five times" and "the provider failed once", which is exactly what
    /// a session file otherwise cannot tell about a turn that ended in
    /// `error`.
    Retry {
        attempt: u32,
        max_retries: u32,
        delay_ms: u64,
        message: String,
    },
    /// Why a turn ended (`FinishReason`, protocol §8), appended when the
    /// turn's terminal `done` arrives — the last record of a completed
    /// turn, after its content, tool results, and usage. A turn cut short
    /// by an error writes an `error` record instead. A field with no
    /// session meaning (for example `toolCalls`, the tool loop's
    /// keep-going signal) is still recorded as the backend reported it.
    StopReason { reason: String },
    /// The effective settings of one session snapshot (M18): provider,
    /// model, and the merged settings a turn runs with. Written at
    /// session start (before the first user record) and again, in the
    /// order the changes happen, whenever settings change mid-session
    /// (`/model`, `/thinking`, `/sampling`, `/timeout`, `/provider`).
    /// Each record is a full snapshot, so a session's records folded in
    /// order (later records win per field) reconstruct the settings
    /// state as of the end of the session. On `/resume` the folded
    /// state is *compared* against the active settings — records never
    /// set values — and one change record is written for the
    /// differences. Unset fields are elided.
    Settings { settings: SessionSettingsRecord },
}

/// One parsed session file.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionData {
    pub header: Header,
    pub records: Vec<Record>,
}

/// Summary of one saved session, for the `/resume` picker.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionInfo {
    pub path: PathBuf,
    /// Display name (the file stem).
    pub name: String,
    /// Last modification time, epoch seconds.
    pub modified: u64,
    /// Number of user prompts in the session.
    pub turns: usize,
}

/// Append-only session file writer. The file is created lazily on the
/// first record, so a session that never sends a prompt leaves no file.
pub struct SessionWriter {
    path: PathBuf,
    header: Header,
    mode: Mode,
    file: Option<File>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    /// Create a fresh file (with header) on the first record.
    Create,
    /// Continue an existing file (no new header); create it with a
    /// header only if it has vanished.
    Reopen,
}

/// Create a file that only its owner can read (0600 on unix).
///
/// Session files carry the unredacted conversation — tool output (a model
/// running `env`), plugin stderr excerpts — so they must not be born
/// world-readable (finding 38). The mode is requested at creation
/// (`O_EXCL | O_CREAT` with a mode) rather than `chmod`ed afterwards: a
/// later `chmod` would leave the umask's default mode in place for the
/// instant between `open` and `chmod`, which is exactly the window a
/// curious local user needs. `create_new` also keeps the file exclusive,
/// so two sessions can never interleave their headers.
///
/// An *existing* file's permissions are left alone: tightening those is
/// the owner's call, not ours.
fn create_owner_only(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

impl SessionWriter {
    /// A writer for a new session file (not created until the first
    /// record is appended).
    pub fn new(path: PathBuf, header: Header) -> Self {
        Self {
            path,
            header,
            mode: Mode::Create,
            file: None,
        }
    }

    /// A writer that continues an existing session file (no new header,
    /// nothing read back: the header is write-once and appending never
    /// rewrites it).
    pub fn reopen(path: PathBuf) -> Self {
        let header = std::fs::read(&path)
            .ok()
            .and_then(|all| all.split(|&b| b == b'\n').next().map(|line| line.to_vec()))
            .filter(|line| !line.is_empty())
            .and_then(|line| serde_json::from_slice::<Value>(&line).ok())
            .filter(|value| value.get("type").and_then(Value::as_str) == Some("header"))
            .and_then(|value| serde_json::from_value::<Header>(value).ok())
            .unwrap_or(Header {
                version: FORMAT_VERSION,
                // No readable header to stamp `created` from; the fresh
                // file creation stamps now when it comes to exist.
                created: 0,
                provider: None,
                model: None,
            });
        Self {
            path,
            header,
            mode: Mode::Reopen,
            file: None,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one record (the header first, on file creation) and flush,
    /// so a killed process loses at most the record being written.
    pub fn append(&mut self, record: &Record) -> Result<()> {
        if self.file.is_none() {
            if let Some(parent) = self.path.parent() {
                std::fs::create_dir_all(parent).map_err(|source| Error::WriteSession {
                    path: self.path.clone(),
                    source,
                })?;
            }
            self.file = Some(self.open_file()?);
        }
        let file = self.file.as_mut().expect("file opened above");
        let line = serde_json::to_string(record).expect("record serializes") + "\n";
        file.write_all(line.as_bytes())
            .and_then(|_| file.flush())
            .map_err(|source| Error::WriteSession {
                path: self.path.clone(),
                source,
            })
    }

    fn open_file(&mut self) -> Result<File> {
        if self.mode == Mode::Reopen && self.path.exists() {
            return OpenOptions::new()
                .append(true)
                .open(&self.path)
                .map_err(|source| Error::WriteSession {
                    path: self.path.clone(),
                    source,
                });
        }
        // Fresh file: write the header first, tagged with its type. A
        // missing `created` value (reopened writer whose file vanished)
        // is stamped with now.
        if self.header.created == 0 {
            self.header.created = now_millis();
        }
        let mut file = create_owner_only(&self.path).map_err(|source| Error::WriteSession {
            path: self.path.clone(),
            source,
        })?;
        let mut header_value = serde_json::to_value(&self.header).expect("header serializes");
        header_value["type"] = "header".into();
        let header_line =
            serde_json::to_string(&header_value).expect("header is valid JSON") + "\n";
        file.write_all(header_line.as_bytes())
            .map_err(|source| Error::WriteSession {
                path: self.path.clone(),
                source,
            })?;
        Ok(file)
    }

    /// Rename the session file (the display name is the file stem).
    /// Fails if the target already exists or the name is invalid.
    pub fn rename(&mut self, name: &str) -> Result<PathBuf> {
        validate_name(name)?;
        let target = self
            .path
            .parent()
            .unwrap_or(Path::new("."))
            .join(format!("{name}.jsonl"));
        if target != self.path && target.exists() {
            return Err(Error::SessionExists(name.into()));
        }
        if target != self.path {
            std::fs::rename(&self.path, &target).map_err(|source| Error::WriteSession {
                path: target.clone(),
                source,
            })?;
            self.path = target.clone();
        }
        Ok(target)
    }
}

/// Validate a session display name.
pub fn validate_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok {
        Ok(())
    } else {
        Err(Error::InvalidSessionName(name.into()))
    }
}

/// A default file name for unnamed sessions: local-ish timestamp plus a
/// short unique suffix, e.g. `20250101-101530-3fa1.jsonl`.
pub fn default_name() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let stamp = format_timestamp_compact(now.as_secs());
    let mix = (now.subsec_nanos() ^ (process::id() << 13)) & 0xffff;
    format!("{stamp}-{mix:04x}")
}

/// `YYYYMMDD-HHMMSS` from epoch seconds (UTC; sessions are local files).
fn format_timestamp_compact(epoch_secs: u64) -> String {
    let (y, m, d, hh, mm, ss) = civil(epoch_secs);
    format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}")
}

/// Human date/time for pickers and listings: `YYYY-MM-DD HH:MM` (UTC).
pub fn format_datetime(epoch_secs: u64) -> String {
    let (y, m, d, hh, mm, _) = civil(epoch_secs);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}")
}

/// Split epoch seconds into UTC calendar fields. Days are converted with
/// the civil-from-days algorithm (Howard Hinnant) — no chrono needed.
fn civil(epoch_secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (epoch_secs / 86_400) as i64;
    let secs_of_day = (epoch_secs % 86_400) as u32;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // day of era [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // year of era
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // day of year
    let mp = (5 * doy + 2) / 153; // month index [0, 11] starting March
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (
        y,
        m,
        d,
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60,
    )
}

/// List saved sessions in `dir`, newest first. Files that do not parse
/// as sessions are skipped (they may be mid-write or corrupt).
pub fn list(dir: &Path) -> Vec<SessionInfo> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut infos: Vec<SessionInfo> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let Some(modified) = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        else {
            continue;
        };
        let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let name = name.to_string();
        let turns = count_user_turns(&path);
        infos.push(SessionInfo {
            path,
            name,
            modified: modified.as_secs(),
            turns,
        });
    }
    infos.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.name.cmp(&b.name))
    });
    infos
}

fn count_user_turns(path: &Path) -> usize {
    let Ok(file) = File::open(path) else {
        return 0;
    };
    BufReader::new(file)
        .lines()
        .map_while(std::result::Result::ok)
        .filter(|line| {
            serde_json::from_str::<Value>(line)
                .ok()
                .filter(|v| v.get("type").and_then(Value::as_str) == Some("user"))
                .is_some()
        })
        .count()
}

/// Find a saved session by display name (the file stem), for
/// `--resume NAME` in both front ends. Validates the name the same way
/// `/name` does and requires the file to exist; anything else is the
/// caller's problem (a pipe has no picker to offer).
pub fn find_by_name(name: &str) -> Result<PathBuf> {
    validate_name(name)?;
    let path = sessions_dir().join(format!("{name}.jsonl"));
    if !path.exists() {
        return Err(Error::SessionNotFound(name.into()));
    }
    Ok(path)
}

/// Read and parse a session file. Tolerates unknown record types and
/// malformed lines (skipped); the header must be present and known.
pub fn load(path: &Path) -> Result<SessionData> {
    let file = File::open(path).map_err(|source| Error::InvalidSession {
        path: path.to_path_buf(),
        message: format!("cannot open ({source})"),
    })?;
    let mut lines = BufReader::new(file).lines();

    let header_line = lines
        .next()
        .transpose()
        .map_err(|source| Error::InvalidSession {
            path: path.to_path_buf(),
            message: format!("cannot read ({source})"),
        })?
        .ok_or_else(|| Error::InvalidSession {
            path: path.to_path_buf(),
            message: "empty file".into(),
        })?;

    let header: Header = parse_header(path, &header_line)?;

    let mut records = Vec::new();
    for line in lines {
        let Ok(line) = line else { break };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue; // malformed line: skip
        };
        let kind = value.get("type").and_then(Value::as_str);
        if !matches!(
            kind,
            Some(
                "user"
                    | "thinking"
                    | "assistant"
                    | "toolResult"
                    | "usage"
                    | "error"
                    | "retry"
                    | "stopReason"
                    | "settings",
            )
        ) {
            continue; // unknown record type: skip (forward compatibility)
        }
        if let Ok(record) = serde_json::from_value::<Record>(value) {
            records.push(record); // known type, bad payload: skip
        }
    }
    Ok(SessionData { header, records })
}

fn parse_header(path: &Path, line: &str) -> Result<Header> {
    let value: Value = serde_json::from_str(line).map_err(|err| Error::InvalidSession {
        path: path.to_path_buf(),
        message: format!("bad header ({err})"),
    })?;
    if value.get("type").and_then(Value::as_str) != Some("header") {
        return Err(Error::InvalidSession {
            path: path.to_path_buf(),
            message: "first line is not a session header".into(),
        });
    }
    let header: Header = serde_json::from_value(value).map_err(|err| Error::InvalidSession {
        path: path.to_path_buf(),
        message: format!("bad header ({err})"),
    })?;
    if header.version > FORMAT_VERSION {
        return Err(Error::UnsupportedSessionVersion {
            path: path.to_path_buf(),
            found: header.version,
            supported: FORMAT_VERSION,
        });
    }
    Ok(header)
}

/// Fold a session file's settings records in order (M18): later records
/// win per field, exactly as they were written, so the result is the
/// settings state as of the end of the session. A file with no settings
/// record (pre-M18) falls back to the header's legacy provider/model.
pub fn fold_settings(data: &SessionData) -> SessionSettings {
    let mut state = SessionSettings {
        provider: data.header.provider.clone(),
        model: data.header.model.clone(),
        ..SessionSettings::default()
    };
    for record in &data.records {
        if let Record::Settings { settings } = record {
            state.overlay(&SessionSettings::from(settings));
        }
    }
    state
}

/// Rebuild the full conversation history (system context excluded —
/// callers re-assemble it) from session records. Tool results are matched
/// to their calls by order; calls without a result (interrupted turn)
/// get a synthetic error result so the sequence stays backend-valid.
/// The repair happens when the next `user` or `assistant` record is
/// reached (and at EOF for a session that ends mid-turn): an unmatched
/// call must not stay in the queue past the turn that issued it, or a
/// later round's real result would be attached to the interrupted call.
///
/// A round is recorded as a `thinking` record followed by its `assistant`
/// record, so a `thinking` record's passback blocks (M23) are folded onto
/// the *preceding* assistant message — the one its round produced — rather
/// than becoming a message of their own. Positional walking cannot do
/// this, so the fold is explicit: the blocks ride along and are attached
/// when the round's assistant record is pushed. A `thinking` record that
/// precedes no assistant message (a round that streamed reasoning and was
/// cut before any text, or a hand-edited file) attaches to nothing; it is
/// never given a message of its own, because an assistant message with
/// neither text nor calls is not part of what the model saw.
pub fn history_from_records(records: &[Record]) -> Vec<ChatMessage> {
    let mut messages = Vec::new();
    let mut awaiting: VecDeque<String> = VecDeque::new();
    // The passback blocks of the round whose `assistant` record has not
    // been pushed yet (the `thinking` record immediately before it).
    let mut pending_blocks: Option<Vec<ThinkingBlock>> = None;
    for record in records {
        match record {
            Record::User { text } => {
                pending_blocks = None;
                // A new user turn ends any previous turn: calls still
                // waiting for a result were interrupted, so answer them
                // before the new message instead of letting a later
                // round's real result attach to them.
                flush_awaiting(&mut messages, &mut awaiting);
                messages.push(ChatMessage::user(text));
            }
            Record::Thinking { blocks, .. } => {
                pending_blocks = blocks.clone().filter(|blocks| !blocks.is_empty());
            }
            // Nothing between a round's `thinking` record and its
            // `assistant` record (the recorder writes them adjacently), so
            // any other record ends the fold: blocks only ever attach to
            // the assistant message of their own round.
            Record::Usage { .. }
            | Record::Error { .. }
            | Record::Retry { .. }
            | Record::StopReason { .. }
            | Record::Settings { .. } => pending_blocks = None,
            Record::Assistant { text, calls } => {
                // An assistant message cannot follow unanswered tool calls
                // (same reason as for `user` above).
                flush_awaiting(&mut messages, &mut awaiting);
                for call in calls {
                    awaiting.push_back(call.id.clone());
                }
                // The blocks the model generated for this round, replayed
                // exactly as they were stored — no repair, no invention.
                let thinking = pending_blocks.take();
                messages.push(ChatMessage::Assistant {
                    content: text.clone(),
                    tool_calls: (!calls.is_empty()).then(|| calls.clone()),
                    thinking,
                });
            }
            Record::ToolResult { output, images, .. } => {
                pending_blocks = None;
                if let Some(id) = awaiting.pop_front() {
                    let message = if images.as_ref().is_some_and(|imgs| !imgs.is_empty()) {
                        ChatMessage::tool_with_images(
                            id,
                            output.clone(),
                            images.clone().expect("checked above"),
                        )
                    } else {
                        ChatMessage::tool(id, output.clone())
                    };
                    messages.push(message);
                }
            }
        }
    }
    flush_awaiting(&mut messages, &mut awaiting);
    messages
}

/// Answer every tool call still waiting for a result with the synthetic
/// interruption result, in call order.
fn flush_awaiting(messages: &mut Vec<ChatMessage>, awaiting: &mut VecDeque<String>) {
    for id in awaiting.drain(..) {
        messages.push(ChatMessage::tool(id, "ERROR: turn was interrupted"));
    }
}

/// Convenience: one chat round's usage as a record (clamps `None`s for
/// the file). Called per [`crate::turn::TurnEvent::Usage`], i.e. once per
/// round, so a multi-round turn writes one record per round. The cached
/// share of the prompt is persisted so `/resume` prices those tokens at
/// the cache-read rate the live session used, instead of re-pricing them
/// at the full input rate and inflating the restored cost.
pub fn usage_record(usage: Usage) -> Record {
    Record::Usage {
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        cached_tokens: usage.cached_tokens,
    }
}

/// Convenience: one session-settings snapshot as a record (M18). Called
/// by the recorder when settings are dumped (session start) or change
/// (slash commands, `/resume` difference).
pub fn settings_record(settings: &SessionSettings) -> Record {
    Record::Settings {
        settings: SessionSettingsRecord::from(settings),
    }
}

/// Convenience: one retry of a chat round as a record. Called from
/// [`crate::turn::TurnEvent::Retrying`], once per attempt, so a session
/// file shows how many times a provider failure was retried before the
/// turn gave up (or rode it out).
pub fn retry_record(attempt: u32, max_retries: u32, delay: Duration, message: &str) -> Record {
    Record::Retry {
        attempt,
        max_retries,
        delay_ms: delay.as_millis() as u64,
        message: message.to_string(),
    }
}

/// Convenience: a turn's stop reason as a record (`reason` is
/// `FinishReason::as_str`). Called with the turn's terminal `done`, once
/// per completed turn.
pub fn stop_reason_record(reason: clanky_protocol::FinishReason) -> Record {
    Record::StopReason {
        reason: reason.as_str().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("clanky-session-{name}"));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_records() -> Vec<Record> {
        vec![
            Record::User {
                text: "count files".into(),
            },
            Record::Assistant {
                text: "Let me check.".into(),
                calls: vec![ToolCall {
                    id: "call_1".into(),
                    name: "bash".into(),
                    arguments: json!({"command": "ls | wc -l"}),
                }],
            },
            Record::ToolResult {
                name: "bash".into(),
                output: "42".into(),
                images: None,
            },
            Record::Assistant {
                text: "42 files.".into(),
                calls: vec![],
            },
            Record::Usage {
                prompt_tokens: Some(10),
                completion_tokens: Some(4),
                cached_tokens: None,
            },
        ]
    }

    fn write_session(dir: &Path, name: &str, records: &[Record]) -> PathBuf {
        let path = dir.join(format!("{name}.jsonl"));
        let mut writer = SessionWriter::new(
            path.clone(),
            Header {
                version: FORMAT_VERSION,
                created: 1_700_000_000_000,
                provider: Some("deepinfra".into()),
                model: Some("test/model".into()),
            },
        );
        for record in records {
            writer.append(record).unwrap();
        }
        path
    }

    #[test]
    fn roundtrip_write_and_load() {
        let dir = temp_dir("roundtrip");
        let records = sample_records();
        let path = write_session(&dir, "test", &records);
        let data = load(&path).unwrap();
        assert_eq!(data.header.version, FORMAT_VERSION);
        assert_eq!(data.header.provider.as_deref(), Some("deepinfra"));
        assert_eq!(data.records, records);
        std::fs::remove_dir_all(dir).ok();
    }

    /// A usage record keeps the cached share of the prompt, so a resumed
    /// session prices those tokens at the cache-read rate the live session
    /// used. Dropping it re-priced them at the full input rate and made
    /// the resumed cost read far higher than the pre-quit cost.
    #[test]
    fn usage_records_round_trip_the_cached_prompt_share() {
        let dir = temp_dir("usage-cached");
        let records = vec![Record::Usage {
            prompt_tokens: Some(1000),
            completion_tokens: Some(50),
            cached_tokens: Some(800),
        }];
        let path = write_session(&dir, "usage", &records);
        let data = load(&path).unwrap();
        assert_eq!(data.records, records);
        std::fs::remove_dir_all(dir).ok();
    }

    /// A `retry` record serializes with a camelCase `delayMs` and loads
    /// back unchanged — and a retry sitting between a round's `thinking`
    /// and `assistant` records (the only place one can appear) neither
    /// breaks the fold nor becomes conversation content.
    #[test]
    fn retry_records_round_trip_and_stay_out_of_the_history() {
        use clanky_protocol::ChatMessage;
        let dir = temp_dir("retry");
        let records = vec![
            Record::User { text: "hi".into() },
            retry_record(
                2,
                5,
                Duration::from_millis(625),
                "backend: 504: Upstream idle timeout exceeded",
            ),
            Record::Thinking {
                text: "hmm".into(),
                blocks: None,
            },
            Record::Assistant {
                text: "hello".into(),
                calls: vec![],
            },
        ];
        let path = write_session(&dir, "retry", &records);
        let data = load(&path).unwrap();
        assert_eq!(data.records, records);
        let json = serde_json::to_string(&records[1]).unwrap();
        assert!(
            json.contains(r#""type":"retry""#) && json.contains(r#""delayMs":625"#),
            "{json}"
        );
        let history = history_from_records(&data.records);
        assert_eq!(
            history,
            vec![
                ChatMessage::user("hi"),
                ChatMessage::Assistant {
                    content: "hello".into(),
                    tool_calls: None,
                    thinking: None,
                }
            ],
            "a retry is not conversation content"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Records written before `cached_tokens` existed must still load: the
    /// field is absent, not null, and defaults to "unknown" — which the
    /// cost display treats as no cached share.
    #[test]
    fn usage_records_without_cached_tokens_still_load() {
        let dir = temp_dir("usage-legacy");
        let path = dir.join("legacy.jsonl");
        // Written by hand: the pre-cached-tokens shape, exactly.
        std::fs::write(
            &path,
            concat!(
                r#"{"version":1,"created":1700000000000,"type":"header"}"#,
                "\n",
                r#"{"type":"usage","promptTokens":1000,"completionTokens":50}"#,
                "\n",
            ),
        )
        .unwrap();
        let data = load(&path).unwrap();
        assert_eq!(
            data.records,
            vec![Record::Usage {
                prompt_tokens: Some(1000),
                completion_tokens: Some(50),
                cached_tokens: None,
            }]
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// The field is omitted from the wire when unknown, so a record for a
    /// backend that reports no cache data stays as compact as it was
    /// before the field existed.
    #[test]
    fn a_usage_record_without_a_cached_share_omits_the_field() {
        let record = usage_record(Usage {
            prompt_tokens: Some(10),
            completion_tokens: Some(4),
            cached_tokens: None,
        });
        let json = serde_json::to_string(&record).unwrap();
        assert!(!json.contains("cachedTokens"), "{json}");
        assert_eq!(
            json,
            r#"{"type":"usage","promptTokens":10,"completionTokens":4}"#
        );
        // And with one, it is carried under the record's camelCase name.
        let record = usage_record(Usage {
            prompt_tokens: Some(10),
            completion_tokens: Some(4),
            cached_tokens: Some(8),
        });
        let json = serde_json::to_string(&record).unwrap();
        assert_eq!(
            json,
            r#"{"type":"usage","promptTokens":10,"completionTokens":4,"cachedTokens":8}"#
        );
    }

    #[test]
    fn lazy_writer_creates_file_on_first_record() {
        let dir = temp_dir("lazy");
        let path = dir.join("lazy.jsonl");
        SessionWriter::new(
            path.clone(),
            Header {
                version: FORMAT_VERSION,
                created: 0,
                provider: None,
                model: None,
            },
        );
        assert!(!path.exists(), "no file before the first record");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    #[cfg(unix)]
    fn a_fresh_session_file_is_owner_only() {
        // Finding 38: a session file carries the unredacted conversation
        // — tool output, possibly secrets — so it must not be created
        // world-readable. (An existing file's mode is left alone.)
        use std::os::unix::fs::PermissionsExt as _;
        let dir = temp_dir("owner-only");
        let path = write_session(&dir, "secret", &sample_records());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "group/other must have no bits: {mode:o}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    #[cfg(unix)]
    fn a_reopened_session_file_keeps_its_own_mode() {
        // The append path must not fight the user over an existing
        // file's permissions.
        use std::os::unix::fs::PermissionsExt as _;
        let dir = temp_dir("reopen-mode");
        let path = write_session(&dir, "pre-existing", &sample_records());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut writer = SessionWriter::reopen(path.clone());
        writer
            .append(&Record::User {
                text: "again".into(),
            })
            .unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o644,
            "the user's mode is untouched: {mode:o}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn unknown_stop_reason_record_types_are_skipped_forward_compat() {
        // An older reader (before `stopReason` existed) skips the record;
        // this reader loads it. Also pin that a stopReason record with a
        // payload loads as `Record::StopReason`.
        let dir = temp_dir("stop-reason-record");
        let path = dir.join("record.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"header","version":1,"created":1}"#,
                "\n",
                r#"{"type":"stopReason","reason":"toolCalls"}"#,
                "\n",
            ),
        )
        .unwrap();
        let data = load(&path).unwrap();
        assert_eq!(
            data.records,
            vec![Record::StopReason {
                reason: "toolCalls".into()
            }]
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn rename_moves_the_file_and_later_appends_follow() {
        let dir = temp_dir("rename");
        let records = sample_records();
        let path = write_session(&dir, "before", &records);
        let mut writer = SessionWriter::reopen(path);
        let renamed = writer.rename("after").unwrap();
        assert!(renamed.exists());
        assert!(!dir.join("before.jsonl").exists());
        writer
            .append(&Record::User {
                text: "next".into(),
            })
            .unwrap();
        let data = load(&renamed).unwrap();
        assert_eq!(data.records.len(), records.len() + 1);
        assert_eq!(
            data.records.last(),
            Some(&Record::User {
                text: "next".into()
            })
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn rename_rejects_invalid_and_existing_names() {
        let dir = temp_dir("rename-invalid");
        let path = write_session(&dir, "a", &[Record::User { text: "x".into() }]);
        let mut writer = SessionWriter::reopen(path.clone());
        assert!(matches!(
            writer.rename("with/slash"),
            Err(Error::InvalidSessionName(_))
        ));
        assert!(matches!(
            writer.rename(""),
            Err(Error::InvalidSessionName(_))
        ));
        assert!(matches!(
            writer.rename(".hidden"),
            Err(Error::InvalidSessionName(_))
        ));
        write_session(&dir, "taken", &[Record::User { text: "x".into() }]);
        assert!(matches!(
            writer.rename("taken"),
            Err(Error::SessionExists(_))
        ));
        assert!(dir.join("a.jsonl").exists(), "failed rename keeps the file");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn load_skips_unknown_and_malformed_lines() {
        let dir = temp_dir("forward-compat");
        let path = dir.join("future.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"header","version":1,"created":1}"#,
                "\n",
                r#"{"type":"quantumFlux","level":11}"#,
                "\n",
                "not json at all\n",
                r#"{"type":"user","text":"hi"}"#,
                "\n",
            ),
        )
        .unwrap();
        let data = load(&path).unwrap();
        assert_eq!(data.records, vec![Record::User { text: "hi".into() }]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn load_rejects_missing_header_and_newer_versions() {
        let dir = temp_dir("bad-header");
        let bad = dir.join("bad.jsonl");
        std::fs::write(&bad, "{\"type\":\"user\",\"text\":\"hi\"}\n").unwrap();
        assert!(
            load(&bad)
                .unwrap_err()
                .to_string()
                .contains("not a session header")
        );

        let newer = dir.join("newer.jsonl");
        std::fs::write(
            &newer,
            "{\"type\":\"header\",\"version\":2,\"created\":1}\n",
        )
        .unwrap();
        assert!(matches!(
            load(&newer),
            Err(Error::UnsupportedSessionVersion { found: 2, .. })
        ));

        let empty = dir.join("empty.jsonl");
        std::fs::write(&empty, "").unwrap();
        assert!(
            load(&empty).unwrap_err().to_string().contains("empty file"),
            "empty file is an error, not an empty session"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn settings_record_roundtrips_with_unset_fields_elided() {
        let dir = temp_dir("settings-record");
        let path = dir.join("settings.jsonl");
        let settings = SessionSettings {
            provider: Some("deepinfra".into()),
            model: Some("m/x".into()),
            timeout_seconds: Some(5),
            ..SessionSettings::default()
        };
        let mut writer = SessionWriter::new(
            path.clone(),
            Header {
                version: FORMAT_VERSION,
                created: 1_700_000_000_000,
                provider: None,
                model: None,
            },
        );
        writer.append(&settings_record(&settings)).unwrap();
        drop(writer);
        let raw = std::fs::read_to_string(&path).unwrap();
        // Unset fields are elided on the wire, camelCase names.
        assert!(
            raw.contains(r#""type":"settings""#)
                && raw.contains(r#""provider":"deepinfra""#)
                && raw.contains(r#""timeoutSeconds":5"#),
            "{raw}"
        );
        assert!(!raw.contains("thinking"), "unset elided: {raw}");
        let data = load(&path).unwrap();
        assert_eq!(data.records, vec![settings_record(&settings)]);
        // Folding reconstructs the state and nothing is lost.
        assert_eq!(fold_settings(&data), settings);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn header_is_write_once_and_settings_records_carry_the_metadata() {
        let dir = temp_dir("write-once");
        let path = dir.join("m18.jsonl");
        let mut writer = SessionWriter::new(
            path.clone(),
            Header {
                version: FORMAT_VERSION,
                created: 1_700_000_000_000,
                provider: None,
                model: None,
            },
        );
        for record in &[
            settings_record(&SessionSettings {
                provider: Some("deepinfra".into()),
                model: Some("m/x".into()),
                ..SessionSettings::default()
            }),
            Record::User { text: "hi".into() },
        ] {
            writer.append(record).unwrap();
        }
        drop(writer);
        let mut writer = SessionWriter::reopen(path.clone());
        writer
            .append(&Record::User {
                text: "next".into(),
            })
            .unwrap();
        let (_, text) = (path.clone(), std::fs::read_to_string(&path).unwrap());
        assert_eq!(
            text.matches(r#""type":"header""#).count(),
            1,
            "appending never rewrites the header: {text}"
        );
        assert!(
            !text.contains(r#""stopReason""#),
            "the header carries no stopReason: {text}"
        );
        let data = load(&path).unwrap();
        assert_eq!(data.header.provider, None);
        assert_eq!(data.header.model, None);
        // fold_settings reads the metadata from the records.
        assert_eq!(fold_settings(&data).provider.as_deref(), Some("deepinfra"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn fold_settings_falls_back_to_legacy_header_fields() {
        // A pre-M18 file: no settings records; the header carries
        // provider/model.
        let dir = temp_dir("fold-legacy");
        let path = dir.join("legacy.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"header","version":1,"created":1,"provider":"deepinfra","model":"old/model"}"#,
                "\n",
                r#"{"type":"user","text":"hi"}"#,
                "\n",
            ),
        )
        .unwrap();
        let data = load(&path).unwrap();
        let folded = fold_settings(&data);
        assert_eq!(folded.provider.as_deref(), Some("deepinfra"));
        assert_eq!(folded.model.as_deref(), Some("old/model"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn unknown_settings_record_payloads_do_not_break_loading() {
        // A malformed `settings` payload is skipped like any other
        // known-type/bad-payload record.
        let dir = temp_dir("bad-settings");
        let path = dir.join("bad.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"header","version":1,"created":1}"#,
                "\n",
                r#"{"type":"settings","settings":{"timeoutSeconds":"five"}}"#,
                "\n",
                r#"{"type":"user","text":"hi"}"#,
                "\n",
            ),
        )
        .unwrap();
        let data = load(&path).unwrap();
        assert_eq!(data.records, vec![Record::User { text: "hi".into() }]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn pre_m18_headers_still_load() {
        // Before settings records, provider/model lived in the header and
        // the header carried a stopReason. Old files keep loading; the
        // loader reads the legacy fields back.
        let dir = temp_dir("legacy-header");
        let path = dir.join("old.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"header","version":1,"created":1,"provider":"deepinfra","model":"old/model","stopReason":"stop"}"#,
                "\n",
                r#"{"type":"user","text":"hi"}"#,
                "\n",
            ),
        )
        .unwrap();
        let data = load(&path).unwrap();
        assert_eq!(data.header.provider.as_deref(), Some("deepinfra"));
        assert_eq!(data.header.model.as_deref(), Some("old/model"));
        assert_eq!(data.records.len(), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn history_rebuilds_conversation_from_records() {
        let records = sample_records();
        let history = history_from_records(&records);
        assert_eq!(history.len(), 4, "user, assistant+call, tool, assistant");
        assert!(matches!(history[0], ChatMessage::User { .. }));
        assert!(matches!(
            &history[1],
            ChatMessage::Assistant {
                tool_calls: Some(_),
                ..
            }
        ));
        assert!(
            matches!(&history[2], ChatMessage::Tool { tool_call_id, .. } if tool_call_id == "call_1")
        );
        assert!(matches!(
            &history[3],
            ChatMessage::Assistant {
                tool_calls: None,
                ..
            }
        ));
    }

    /// M23 session 3: the passback payload of a round is written on its
    /// `thinking` record and folded back onto the assistant message of
    /// that same round — not into a message of its own.
    #[test]
    fn thinking_blocks_round_trip_and_fold_onto_their_round() {
        let blocks = vec![
            ThinkingBlock::thinking("", Some("sig-1".into())),
            ThinkingBlock::redacted("blob-2"),
            ThinkingBlock::thinking("real text", None),
        ];
        let records = vec![
            Record::User { text: "go".into() },
            Record::Thinking {
                text: String::new(),
                blocks: Some(blocks.clone()),
            },
            Record::Assistant {
                text: "checking".into(),
                calls: vec![ToolCall {
                    id: "call_1".into(),
                    name: "bash".into(),
                    arguments: json!({}),
                }],
            },
            Record::ToolResult {
                name: "bash".into(),
                output: "ok".into(),
                images: None,
            },
            // A second round with no payload at all: it must not inherit
            // the previous round's blocks.
            Record::Thinking {
                text: "more".into(),
                blocks: None,
            },
            Record::Assistant {
                text: "done".into(),
                calls: vec![],
            },
        ];
        let history = history_from_records(&records);
        assert_eq!(history.len(), 4, "user, assistant, tool, assistant");
        assert_eq!(
            history[1].thinking(),
            Some(blocks.as_slice()),
            "blocks ride the round that produced them, verbatim and in order"
        );
        assert_eq!(history[3].thinking(), None, "a blockless round sends none");

        // …and they survive a file round trip unchanged.
        let dir = temp_dir("blocks");
        let path = write_session(&dir, "blocks", &records);
        let data = load(&path).unwrap();
        assert_eq!(data.records, records);
        assert_eq!(
            history_from_records(&data.records),
            history,
            "a resumed session rebuilds the same message list"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Blocks attach only to the assistant message of their own round: a
    /// `thinking` record with no following assistant record (a round cut
    /// before any text) attaches to nothing, and a file written before
    /// the field existed still loads with no payload.
    #[test]
    fn thinking_blocks_attach_only_to_their_own_round() {
        let cut = vec![
            Record::User { text: "go".into() },
            Record::Thinking {
                text: "half a thought".into(),
                blocks: Some(vec![ThinkingBlock::thinking("", Some("sig".into()))]),
            },
        ];
        let history = history_from_records(&cut);
        assert_eq!(history.len(), 1, "no message is invented for the round");
        assert_eq!(history[0].thinking(), None);

        let legacy = vec![
            Record::User { text: "go".into() },
            Record::Thinking {
                text: "old file".into(),
                blocks: None,
            },
            Record::Assistant {
                text: "answer".into(),
                calls: vec![],
            },
        ];
        let history = history_from_records(&legacy);
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].thinking(), None);
        assert_eq!(history[1].content(), "answer");

        // A record between the thinking and assistant records ends the
        // fold: blocks never leak onto a later round's message.
        let separated = vec![
            Record::User { text: "go".into() },
            Record::Thinking {
                text: "reasoning".into(),
                blocks: Some(vec![ThinkingBlock::thinking("", Some("sig".into()))]),
            },
            Record::Usage {
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
                cached_tokens: None,
            },
            Record::Assistant {
                text: "answer".into(),
                calls: vec![],
            },
        ];
        let history = history_from_records(&separated);
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].thinking(), None);
    }

    /// A `thinking` record's `blocks` field is omitted when absent, so a
    /// session file written by a blockless round is byte-identical to the
    /// pre-M23 format.
    #[test]
    fn a_blockless_thinking_record_omits_the_field() {
        let record = Record::Thinking {
            text: "hmm".into(),
            blocks: None,
        };
        assert_eq!(
            serde_json::to_value(&record).unwrap(),
            json!({"type": "thinking", "text": "hmm"})
        );
        // And the pre-M23 shape still loads (no `blocks` key at all).
        let parsed: Record = serde_json::from_value(json!({"type": "thinking", "text": "hmm"}))
            .expect("pre-M23 thinking record loads");
        assert_eq!(parsed, record);
    }

    #[test]
    fn interrupted_calls_get_synthetic_results() {
        let records = vec![
            Record::User { text: "go".into() },
            Record::Assistant {
                text: String::new(),
                calls: vec![ToolCall {
                    id: "call_9".into(),
                    name: "bash".into(),
                    arguments: json!({}),
                }],
            },
            // No tool result: the turn was killed mid-flight.
        ];
        let history = history_from_records(&records);
        assert_eq!(history.len(), 3);
        assert!(
            matches!(&history[2], ChatMessage::Tool { content, .. } if content.contains("interrupted"))
        );
    }

    /// A call left unanswered by an interrupted turn is repaired *before*
    /// the next user turn, not at EOF: otherwise the next round's real
    /// result would be attached to the interrupted call and the later
    /// call would receive the synthetic interruption result.
    #[test]
    fn interrupted_calls_are_repaired_before_the_next_user_turn() {
        let call = |id: &str| ToolCall {
            id: id.into(),
            name: "bash".into(),
            arguments: json!({}),
        };
        let records = vec![
            Record::User {
                text: "first".into(),
            },
            Record::Assistant {
                text: String::new(),
                calls: vec![call("call_interrupted")],
            },
            // No result: the process died mid-flight, then the user
            // resumed the session with another prompt.
            Record::User {
                text: "second".into(),
            },
            Record::Assistant {
                text: String::new(),
                calls: vec![call("call_later")],
            },
            Record::ToolResult {
                name: "bash".into(),
                output: "real result".into(),
                images: None,
            },
            Record::Assistant {
                text: "done".into(),
                calls: vec![],
            },
        ];
        let history = history_from_records(&records);
        assert_eq!(
            history.len(),
            7,
            "user, assistant, repair, user, assistant, tool, assistant"
        );
        assert_eq!(history[0].content(), "first");
        assert!(
            matches!(&history[2], ChatMessage::Tool { tool_call_id, content, .. }
                if tool_call_id == "call_interrupted" && content.contains("interrupted")),
            "the interrupted call gets the synthetic result: {:?}",
            history[2]
        );
        assert_eq!(history[3].content(), "second");
        assert!(
            matches!(&history[5], ChatMessage::Tool { tool_call_id, content, .. }
                if tool_call_id == "call_later" && content == "real result"),
            "the later call gets its real result: {:?}",
            history[5]
        );
    }

    /// Same repair at an assistant boundary: an assistant message cannot
    /// follow unanswered tool calls, so they are answered before it.
    #[test]
    fn interrupted_calls_are_repaired_before_the_next_assistant_message() {
        let call = |id: &str| ToolCall {
            id: id.into(),
            name: "bash".into(),
            arguments: json!({}),
        };
        let records = vec![
            Record::User { text: "go".into() },
            Record::Assistant {
                text: String::new(),
                calls: vec![call("call_abandoned")],
            },
            Record::Assistant {
                text: String::new(),
                calls: vec![call("call_next")],
            },
            Record::ToolResult {
                name: "bash".into(),
                output: "real result".into(),
                images: None,
            },
        ];
        let history = history_from_records(&records);
        assert_eq!(history.len(), 5, "user, assistant, repair, assistant, tool");
        assert!(
            matches!(&history[2], ChatMessage::Tool { tool_call_id, content, .. }
                if tool_call_id == "call_abandoned" && content.contains("interrupted")),
            "the abandoned call is repaired before the next assistant: {:?}",
            history[2]
        );
        assert!(
            matches!(&history[4], ChatMessage::Tool { tool_call_id, content, .. }
                if tool_call_id == "call_next" && content == "real result"),
            "the next call keeps its real result: {:?}",
            history[4]
        );
    }

    #[test]
    fn list_reports_sessions_newest_first_with_turn_counts() {
        let dir = temp_dir("listing");
        write_session(&dir, "old", &sample_records());
        // Ensure a distinct mtime ordering.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let newer = write_session(&dir, "newer", &[Record::User { text: "x".into() }]);
        // A stray non-session file is ignored.
        std::fs::write(dir.join("notes.txt"), "hello").unwrap();

        let infos = list(&dir);
        assert_eq!(infos.len(), 2);
        assert_eq!(infos[0].name, "newer");
        assert_eq!(infos[0].path, newer);
        assert_eq!(infos[0].turns, 1);
        assert_eq!(infos[1].name, "old");
        assert_eq!(infos[1].turns, 1, "one user record in sample_records");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn default_name_is_timestamped_and_valid() {
        let name = default_name();
        assert!(validate_name(&name).is_ok(), "{name}");
        assert_eq!(name.len(), 20, "YYYYMMDD-HHMMSS-xxxx");
    }

    #[test]
    fn datetime_formatting() {
        assert_eq!(format_datetime(0), "1970-01-01 00:00");
        assert_eq!(format_datetime(951_825_600), "2000-02-29 12:00");
        assert_eq!(format_datetime(1_700_000_000), "2023-11-14 22:13");
        assert_eq!(format_timestamp_compact(1_700_000_000), "20231114-221320");
    }
}
