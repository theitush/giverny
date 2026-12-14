//! Subagents: the workers a tab's Claude session has spawned, as rows.
//!
//! The management panel (off by default, `claude.management_panel`) lists the subagents
//! of the Claude session in the tab you are looking at — the ones running and
//! the ones that finished — so a finished worker stays on screen until
//! `/clear` instead of vanishing thirty seconds after it lands. This module
//! is the model behind that list, and it needs no setup from the user: every
//! row comes from data Claude Code already writes.
//!
//! Three sources, each carrying what the others cannot:
//!
//! * **The worker's own transcript.**
//!   `projects/<munged cwd>/<parent session>/subagents/agent-<id>.jsonl`, with
//!   `agent-<id>.meta.json` beside it (`description`, `agentType`, `model`,
//!   and for an agent another agent spawned `parentAgentId` and
//!   `spawnDepth`: what nests it under its parent's row, giverny#464;
//!   `finished: true` once its run has ended, gone again when it is
//!   messaged, with `revivedAt`). The last `tool_use` in it is what the
//!   worker is doing ([`read_activity`]). A worker with a transcript and no
//!   landing since its last turn runs — if it has written since the claude
//!   now running its session started, since one killed with an earlier
//!   claude of the conversation lands nowhere ([`Tracker::refresh`]).
//!   Claude Code 2.1.323 took away the live list below, and this is what
//!   says a worker runs since (giverny#523).
//! * **The live list**, from a Claude Code before 2.1.323, which handed its
//!   `subagentStatusLine` command a JSON object on stdin at least every five
//!   seconds while workers ran: `session_id`, and `tasks[]` with `id`,
//!   `type`, `status`, `description`, `label`, `startTime`, `model`,
//!   `tokenCount`, `cwd`, and `name` only when the agent was given one.
//!   [`LiveSnapshot::parse`] reads it. While it comes it is the authority on
//!   what is running *now*, and the rows are the same rows: one per agent
//!   id, whichever source found it first.
//! * **The parent's transcript.** When a worker stops, Claude Code queues a
//!   `<task-notification>` naming its `<task-id>` and a `<status>` —
//!   `completed`, `failed`, `killed` or `stopped` on every transcript on the
//!   machine this was written against. [`NotificationTail`] follows the parent
//!   transcript and collects them. A worker that is messaged again after it
//!   finished writes new lines to its transcript and gets a *new*
//!   notification when it stops again, so "done" is always "the latest
//!   notification is newer than the worker's latest line", never "a
//!   notification exists".
//!
//! [`Tracker`] folds the three into [`SubagentRow`]s for one tab. It is
//! serde-serialisable so the tab can persist it and a Giverny restart keeps
//! the Done rows.
//!
//! **Merging with the feed.** The optional feed (`feed.rs`) adds Planned
//! rows, titles, ETAs and landings. A feed row carrying `agent_id` merges with
//! the [`SubagentRow`] whose [`SubagentRow::id`] equals it — that string, the
//! agent id in `agent-<id>.jsonl` and in `tasks[].id`, is the one join key
//! and is never rewritten. The native row owns [`SubagentRow::started_ms`],
//! [`SubagentRow::tokens`] and [`SubagentRow::activity`]; the feed owns
//! title, ETA and landing. [`Tracker::get`] is the lookup the merge uses.
//!
//! Everything read here is Claude Code's private state and will change shape.
//! Fields are pulled out of `serde_json::Value` one at a time, as in
//! `jobs.rs`, so a surprise costs one field and never the row.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

// ---------------------------------------------------------------------------
// Field helpers (tolerant: a wrong type is an absent field)
// ---------------------------------------------------------------------------

fn as_str(v: &Value, key: &str) -> Option<String> {
    v.get(key)?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(Into::into)
}

fn as_u64(v: &Value, key: &str) -> Option<u64> {
    match v.get(key)? {
        Value::Number(n) => n.as_u64().or_else(|| n.as_f64().map(|f| f.max(0.0) as u64)),
        _ => None,
    }
}

/// Milliseconds since the epoch, from a number or an RFC 3339 string.
fn as_millis(v: &Value, key: &str) -> Option<u64> {
    match v.get(key)? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => parse_rfc3339_ms(s),
        _ => None,
    }
}

fn parse_rfc3339_ms(s: &str) -> Option<u64> {
    s.parse::<jiff::Timestamp>()
        .ok()
        .map(|t| t.as_millisecond().max(0) as u64)
}

// ---------------------------------------------------------------------------
// Stage and outcome
// ---------------------------------------------------------------------------

/// Where a native row stands. Planned rows exist only in the feed, so they
/// are not a stage here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    Running,
    Done,
}

/// How a Done row ended, from the `<status>` of its notification or the
/// `status` of its live-list entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Completed,
    Failed,
    /// Killed by the user or the parent (`TaskStop`).
    Killed,
    Stopped,
    /// It left the live list and no notification has said how. The usual
    /// case for the few seconds between the two, and the permanent one when
    /// the parent transcript cannot be found.
    Unknown,
}

impl Outcome {
    /// Map a status word. `None` for the words that mean "still going".
    pub fn parse(s: &str) -> Option<Outcome> {
        match s {
            "running" | "pending" | "queued" | "starting" | "" => None,
            "completed" | "complete" | "done" | "finished" | "success" => Some(Outcome::Completed),
            "failed" | "error" | "errored" => Some(Outcome::Failed),
            "killed" | "cancelled" | "canceled" => Some(Outcome::Killed),
            "stopped" => Some(Outcome::Stopped),
            _ => Some(Outcome::Unknown),
        }
    }

    /// Anything but a clean completion — worth a warning colour.
    pub fn is_bad(self) -> bool {
        matches!(self, Outcome::Failed | Outcome::Killed)
    }
}

// ---------------------------------------------------------------------------
// The live list (subagentStatusLine stdin)
// ---------------------------------------------------------------------------

/// One `tasks[]` entry of the `subagentStatusLine` input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveTask {
    /// The agent id — `agent-<id>.jsonl`, and the merge key.
    pub id: String,
    /// `local_agent` for a subagent; carried through as-is.
    pub kind: Option<String>,
    /// Raw status word (`running`, `completed`, …).
    pub status: String,
    /// The Agent tool's `description`.
    pub description: Option<String>,
    /// Claude Code's own one-line "what it's doing" (often empty).
    pub label: Option<String>,
    /// Present only for an agent that was given a name.
    pub name: Option<String>,
    pub start_ms: Option<u64>,
    pub model: Option<String>,
    pub tokens: Option<u64>,
    pub cwd: Option<PathBuf>,
}

impl LiveTask {
    fn from_value(v: &Value) -> Option<LiveTask> {
        Some(LiveTask {
            id: as_str(v, "id")?,
            kind: as_str(v, "type"),
            status: as_str(v, "status").unwrap_or_default(),
            description: as_str(v, "description"),
            label: as_str(v, "label"),
            name: as_str(v, "name"),
            start_ms: as_millis(v, "startTime"),
            model: as_str(v, "model"),
            tokens: as_u64(v, "tokenCount"),
            cwd: as_str(v, "cwd").map(PathBuf::from),
        })
    }

    /// Still going, by its own status word.
    pub fn is_running(&self) -> bool {
        Outcome::parse(&self.status).is_none()
    }
}

/// One `subagentStatusLine` input: whose session, and its visible workers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveSnapshot {
    pub session_id: Option<String>,
    pub tasks: Vec<LiveTask>,
}

impl LiveSnapshot {
    /// Parse the stdin JSON. Never fails: garbage is an empty snapshot, an
    /// entry with no `id` is skipped.
    pub fn parse(json: &str) -> LiveSnapshot {
        serde_json::from_str::<Value>(json)
            .map(|v| LiveSnapshot::from_value(&v))
            .unwrap_or_default()
    }

    pub fn from_value(v: &Value) -> LiveSnapshot {
        LiveSnapshot {
            session_id: as_str(v, "session_id"),
            tasks: v
                .get("tasks")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(LiveTask::from_value).collect())
                .unwrap_or_default(),
        }
    }
}

// ---------------------------------------------------------------------------
// Files on disk
// ---------------------------------------------------------------------------

/// The `subagents/` directory of a parent session:
/// `projects/<munged cwd>/<session>/subagents`. Found by scanning project
/// dirs, since the munging is lossy (as `registry::find_transcript`).
pub fn subagents_dir(config_dir: &Path, parent_session: &str) -> Option<PathBuf> {
    for entry in std::fs::read_dir(config_dir.join("projects"))
        .ok()?
        .flatten()
    {
        let candidate = entry.path().join(parent_session).join("subagents");
        if candidate.is_dir() {
            return Some(candidate);
        }
    }
    None
}

/// A parent session's own transcript: `projects/<munged cwd>/<session>.jsonl`,
/// found by scanning project dirs as [`subagents_dir`] does.
///
/// For an account across the WSL share the scan costs a round trip per
/// project, and the pane, the job watch and a tab's table each ask again and
/// again (giverny#567): a transcript found is remembered (a session's never
/// moves), and one not found is not looked for again for ten seconds.
pub fn session_transcript(config_dir: &Path, session: &str) -> Option<PathBuf> {
    let find = || {
        std::fs::read_dir(config_dir.join("projects"))
            .ok()?
            .flatten()
            .map(|e| e.path().join(format!("{session}.jsonl")))
            .find(|p| p.is_file())
    };
    if !crate::wsl::is_wsl_path(config_dir) {
        return find();
    }
    type Found = HashMap<(PathBuf, String), Result<PathBuf, std::time::Instant>>;
    static FOUND: std::sync::LazyLock<std::sync::Mutex<Found>> =
        std::sync::LazyLock::new(Default::default);
    let key = (config_dir.to_path_buf(), session.to_string());
    match FOUND.lock().ok()?.get(&key) {
        Some(Ok(path)) => return Some(path.clone()),
        Some(Err(at)) if at.elapsed().as_millis() < u128::from(REMOTE_LOOK_EVERY_MS) => {
            return None;
        }
        _ => {}
    }
    let found = find();
    if let Ok(mut map) = FOUND.lock() {
        map.insert(key, found.clone().ok_or_else(std::time::Instant::now));
    }
    found
}

/// How long a session whose `subagents/` dir was not found waits before it
/// is looked for again, for an account across the WSL share (giverny#567).
const REMOTE_LOOK_EVERY_MS: u64 = 10_000;

/// Lines of a transcript's head the conversation's root can hide in.
const ROOT_SCAN: usize = 500;

/// The conversation a transcript holds: the `uuid` of the record its chain
/// starts from, the first one with no parent. That is a turn, or a record
/// Claude Code writes before one: a conversation `/clear` (or a hooked
/// startup) began opens with its `SessionStart` hook's record, and its first
/// turn hangs off that, so a root read from turns alone would leave every
/// such conversation without one. Claude Code copies a conversation's records
/// forward when it re-ids a session, so this is the same before and after
/// where the session id is not; `/clear` starts a new root, and a different
/// conversation has its own (a key a manager can file its sessions by). A
/// compaction's boundary starts no conversation. `None` for a transcript
/// with no record of its own yet — a session just switched to in the agents
/// view holds only headers until its next turn.
pub fn conversation_root(transcript: &Path) -> Option<String> {
    // Across the WSL share a head read is round trips, asked for again and
    // again; a root once found is the transcript's for good (giverny#567).
    if !crate::wsl::is_wsl_path(transcript) {
        return read_root(transcript);
    }
    static ROOTS: std::sync::LazyLock<std::sync::Mutex<HashMap<PathBuf, String>>> =
        std::sync::LazyLock::new(Default::default);
    if let Some(root) = ROOTS.lock().ok()?.get(transcript) {
        return Some(root.clone());
    }
    let root = read_root(transcript)?;
    if let Ok(mut map) = ROOTS.lock() {
        map.insert(transcript.to_path_buf(), root.clone());
    }
    Some(root)
}

/// [`conversation_root`], read from the file.
fn read_root(transcript: &Path) -> Option<String> {
    use std::io::BufRead;
    let file = std::fs::File::open(transcript).ok()?;
    for line in std::io::BufReader::new(file).lines().take(ROOT_SCAN) {
        let Ok(line) = line else { break };
        if !line.contains("\"uuid\"") || !line.contains("\"parentUuid\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if v.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if !matches!(
            v.get("type").and_then(Value::as_str),
            Some("user" | "assistant" | "attachment" | "system")
        ) || v.get("subtype").and_then(Value::as_str) == Some("compact_boundary")
        {
            continue;
        }
        let parent = v.get("parentUuid").and_then(Value::as_str);
        if parent.is_none_or(str::is_empty)
            && let Some(uuid) = as_str(&v, "uuid")
        {
            return Some(uuid);
        }
    }
    None
}

/// `agent-<id>.jsonl` inside a `subagents/` dir.
pub fn agent_transcript(subagents_dir: &Path, id: &str) -> PathBuf {
    subagents_dir.join(format!("agent-{id}.jsonl"))
}

/// Agent ids with a transcript in a `subagents/` dir.
pub fn list_agent_ids(subagents_dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(subagents_dir) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.strip_prefix("agent-")?
                .strip_suffix(".jsonl")
                .map(str::to_string)
        })
        .collect();
    ids.sort();
    ids
}

/// [`list_agent_ids`], noting each file's `(length, mtime)` the listing
/// gave in `stats`: on Windows the listing carries them, so a `subagents/`
/// dir across the WSL share costs one listing, not a stat per file too
/// (giverny#567).
fn list_agents_stat(
    subagents_dir: &Path,
    stats: &mut HashMap<PathBuf, (u64, Option<u64>)>,
) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(subagents_dir) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.starts_with("agent-") {
            continue;
        }
        if let Ok(m) = e.metadata() {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64);
            stats.insert(e.path(), (m.len(), mtime));
        }
        if let Some(id) = name
            .strip_prefix("agent-")
            .and_then(|n| n.strip_suffix(".jsonl"))
        {
            ids.push(id.to_string());
        }
    }
    ids.sort();
    ids
}

/// `agent-<id>.meta.json`: what the spawn said about the worker.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentMeta {
    pub description: Option<String>,
    pub agent_type: Option<String>,
    /// Only when the spawn passed one.
    pub model: Option<String>,
    /// The agent that spawned it (`parentAgentId`), when that was an agent
    /// and not the session itself.
    pub parent_id: Option<String>,
    /// How deep it was spawned (`spawnDepth`): 1 for the session's own
    /// workers, 2 for an agent one of them spawned, and so on.
    pub depth: Option<u32>,
    /// `finished: true`: Claude Code writes it into the meta when the
    /// worker's run ends, and drops it when the worker is messaged again
    /// (2.1.3xx).
    pub finished: bool,
    /// `revivedAt` (epoch ms): when the worker was last messaged again.
    pub revived_ms: Option<u64>,
}

pub fn read_meta(subagents_dir: &Path, id: &str) -> AgentMeta {
    let path = subagents_dir.join(format!("agent-{id}.meta.json"));
    let Some(v) = std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    else {
        return AgentMeta::default();
    };
    AgentMeta {
        description: as_str(&v, "description"),
        agent_type: as_str(&v, "agentType"),
        model: as_str(&v, "model"),
        parent_id: as_str(&v, "parentAgentId"),
        depth: as_u64(&v, "spawnDepth").map(|d| d.min(u64::from(u32::MAX)) as u32),
        finished: v.get("finished").and_then(Value::as_bool) == Some(true),
        revived_ms: as_millis(&v, "revivedAt"),
    }
}

/// What a worker's transcript says about it, read from its tail.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Activity {
    /// The last tool call, one line: `Bash: cargo test`, `Read: src/lib.rs`.
    pub doing: Option<String>,
    /// Timestamp of the newest *assistant* line — the worker's last turn.
    /// Only its own turns count: a background shell it left running can
    /// land a notification line in its transcript after it has finished,
    /// and that is not the worker working (seen on real transcripts).
    pub last_turn_ms: Option<u64>,
    /// The context the worker carries now: input + cache creation + cache
    /// read of its *last* API response, assigned, never summed — the rule
    /// [`crate::tokens`] counts by, so the pane and the status line
    /// agree.
    pub tokens: Option<u64>,
    /// The model the last assistant turn ran on.
    pub model: Option<String>,
    /// Spans the worker stood stopped on an API error, oldest first: from
    /// Claude Code's `<synthetic>` `isApiErrorMessage` line to its next real
    /// turn, the last one open while nothing came after it.
    pub stops: Vec<Stop>,
}

/// A span a worker stood stopped on an API error — no network, a usage
/// limit, an expired login — and its clocks with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stop {
    /// The error line's timestamp.
    pub from_ms: u64,
    /// Its next real turn (or its revival in the live list); `None` while
    /// it is still stopped.
    #[serde(default)]
    pub to_ms: Option<u64>,
    /// `no network`, `usage limit`, `login expired`, `timed out`,
    /// `API error`.
    pub reason: String,
}

/// How many stop spans a row keeps; older ones are long before any clock.
const MAX_STOPS: usize = 32;

/// The words for an API error line: its `error` code first, else its text.
fn stop_reason(v: &Value) -> String {
    let text = v
        .pointer("/message/content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| c.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    let has = |needles: &[&str]| needles.iter().any(|n| text.contains(n));
    match v.get("error").and_then(Value::as_str) {
        Some("rate_limit") => "usage limit",
        Some("authentication_failed") => "login expired",
        _ if has(&[
            "EAI_AGAIN",
            "ENOTFOUND",
            "ECONNREFUSED",
            "ECONNRESET",
            "Can't reach",
            "Connection lost",
            "Connection error",
        ]) =>
        {
            "no network"
        }
        _ if has(&["timed out", "Timed out", "timeout"]) => "timed out",
        _ if has(&["limit"]) => "usage limit",
        _ if has(&["/login", "authenticate"]) => "login expired",
        _ => "API error",
    }
    .to_string()
}

/// How far back from the end a first read starts. A tool result can be
/// large, so this is generous; a transcript whose last tool call is further
/// back than this reports no activity, which is honest enough.
const TAIL_BYTES: u64 = 512 * 1024;

/// Read the tail of an agent transcript once. A worker that is still
/// running is followed with a [`TranscriptTail`] instead.
pub fn read_activity(path: &Path) -> Activity {
    let mut tail = TranscriptTail::new(path);
    tail.poll();
    tail.act
}

/// Follows one worker's transcript: the first [`poll`] reads its last
/// [`TAIL_BYTES`], every later one only the bytes appended since, so
/// keeping a running worker's tokens and activity current every second
/// costs a `stat` while it is thinking and a few lines' parse when it
/// writes.
///
/// [`poll`]: TranscriptTail::poll
#[derive(Debug, Clone, Default)]
pub struct TranscriptTail {
    path: PathBuf,
    /// Bytes consumed; `None` before the first read.
    offset: Option<u64>,
    /// A line not yet ended by `\n`.
    partial: Vec<u8>,
    act: Activity,
}

impl TranscriptTail {
    pub fn new(path: impl Into<PathBuf>) -> TranscriptTail {
        TranscriptTail {
            path: path.into(),
            ..TranscriptTail::default()
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn activity(&self) -> &Activity {
        &self.act
    }

    /// Read what was appended. Returns true when the activity changed. A
    /// file that shrank (rewritten) is read again as new.
    pub fn poll(&mut self) -> bool {
        let Ok(mut file) = std::fs::File::open(&self.path) else {
            return false;
        };
        let Ok(len) = file.metadata().map(|m| m.len()) else {
            return false;
        };
        let (from, fresh) = match self.offset {
            Some(o) if len >= o => (o, false),
            _ => (len.saturating_sub(TAIL_BYTES), true),
        };
        if fresh {
            self.partial.clear();
            self.act = Activity::default();
        }
        if len == from && !fresh {
            return false;
        }
        if file.seek(SeekFrom::Start(from)).is_err() {
            return false;
        }
        let mut bytes = Vec::new();
        if file.take(len - from).read_to_end(&mut bytes).is_err() {
            return false;
        }
        self.offset = Some(from + bytes.len() as u64);
        let mut chunk = std::mem::take(&mut self.partial);
        chunk.extend_from_slice(&bytes);
        let mut lines = &chunk[..];
        if fresh && from > 0 {
            // The first line is cut; drop it rather than half-parse it.
            match lines.iter().position(|&b| b == b'\n') {
                Some(i) => lines = &lines[i + 1..],
                None => lines = &[],
            }
        }
        let cut = lines.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let before = self.act.clone();
        for line in lines[..cut].split(|&b| b == b'\n') {
            fold_line(&mut self.act, line);
        }
        self.partial = lines[cut..].to_vec();
        self.act != before
    }
}

/// Fold one transcript line into `act`, oldest line first.
fn fold_line(act: &mut Activity, line: &[u8]) {
    // Only an assistant line says anything, and most lines are not one:
    // skip the parse for those.
    const ASSISTANT: &[u8] = b"\"assistant\"";
    if line.len() < ASSISTANT.len() || !line.windows(ASSISTANT.len()).any(|w| w == ASSISTANT) {
        return;
    }
    let Ok(v) = serde_json::from_slice::<Value>(line) else {
        return;
    };
    if v.get("type").and_then(Value::as_str) != Some("assistant") {
        return;
    }
    let ts = as_millis(&v, "timestamp");
    if let Some(ms) = ts {
        act.last_turn_ms = Some(ms);
    }
    let Some(msg) = v.get("message") else {
        return;
    };
    // Claude Code's own messages (an interrupt, an API error) are not a
    // reply anything was billed for, and say nothing about the context.
    if msg.get("model").and_then(Value::as_str) == Some("<synthetic>") {
        // An API error is the worker stopping, until its next real turn.
        let open = act.stops.last().is_some_and(|s| s.to_ms.is_none());
        if v.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true)
            && !open
            && let Some(from_ms) = ts
        {
            act.stops.push(Stop {
                from_ms,
                to_ms: None,
                reason: stop_reason(&v),
            });
            if act.stops.len() > MAX_STOPS {
                act.stops.remove(0);
            }
        }
        return;
    }
    if let Some(open) = act.stops.last_mut().filter(|s| s.to_ms.is_none()) {
        open.to_ms = Some(ts.unwrap_or(open.from_ms).max(open.from_ms));
    }
    if let Some(m) = as_str(msg, "model") {
        act.model = Some(m);
    }
    if let Some(ctx) = msg.get("usage").map(context_tokens)
        && ctx > 0
    {
        act.tokens = Some(ctx);
    }
    if let Some(tu) = msg
        .get("content")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .rev()
                .find(|c| c.get("type").and_then(Value::as_str) == Some("tool_use"))
        })
    {
        act.doing = Some(describe_tool_use(tu));
    }
}

/// The context one `usage` says the worker carries: input, cache creation
/// and cache read, added. Claude Code measures a turn that ran several API
/// iterations by the last real one (not an `advisor_message` or a
/// `compaction`), and falls back to the top level on anything unexpected.
fn context_tokens(u: &Value) -> u64 {
    let n = |v: &Value, k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
    let top = n(u, "input_tokens")
        + n(u, "cache_creation_input_tokens")
        + n(u, "cache_read_input_tokens");
    let Some(its) = u.get("iterations").and_then(Value::as_array) else {
        return top;
    };
    if top == 0 {
        return top;
    }
    let last = its.iter().rfind(|it| {
        it.is_object()
            && !matches!(
                it.get("type").and_then(Value::as_str),
                Some("advisor_message" | "compaction")
            )
    });
    let Some(last) = last else { return top };
    if !matches!(
        last.get("type").and_then(Value::as_str),
        Some("message" | "fallback_message")
    ) {
        return top;
    }
    let mut sum = 0u64;
    for k in [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
        "output_tokens",
    ] {
        match last.get(k).and_then(Value::as_f64) {
            Some(x) if x >= 0.0 => {
                if k != "output_tokens" {
                    sum += x as u64;
                }
            }
            _ => return top,
        }
    }
    if sum == 0 { top } else { sum }
}

/// Longest `doing` line, in characters.
const DOING_MAX: usize = 80;

/// `Tool: the argument that says what it is doing`, one line.
pub fn describe_tool_use(tool_use: &Value) -> String {
    let name = as_str(tool_use, "name").unwrap_or_else(|| "tool".into());
    let input = tool_use.get("input").unwrap_or(&Value::Null);
    let arg = [
        "description",
        "command",
        "file_path",
        "path",
        "pattern",
        "url",
        "query",
        "skill",
        "to",
        "prompt",
    ]
    .iter()
    .find_map(|k| as_str(input, k));
    let line = match arg {
        Some(a) => format!("{name}: {a}"),
        None => name,
    };
    one_line(&line, DOING_MAX)
}

fn one_line(s: &str, max: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > max {
        flat.chars().take(max - 1).collect::<String>() + "…"
    } else {
        flat
    }
}

// ---------------------------------------------------------------------------
// Completion notifications in the parent transcript
// ---------------------------------------------------------------------------

/// A `<task-notification>` for one worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Completion {
    pub outcome: Outcome,
    /// When the notification was queued — the landing time.
    pub at_ms: u64,
    /// `<summary>`: `Agent "…" finished`.
    pub summary: Option<String>,
    /// Not a landing (giverny#563): Claude Code wrote it as the worker
    /// ended its turn with background work of its own still running —
    /// `<status>completed</status>`, yet "is waiting on its own background
    /// work", "may resume on its own when that work completes". It wakes
    /// the worker when that work ends, and the worker notifies again.
    #[serde(default)]
    pub waiting: bool,
}

/// The words Claude Code's notification says a worker waits with
/// (2.1.3xx): the `<summary>` (`Agent "…" is waiting on its own background
/// work`) and the `<note>` (`This agent stopped with background work of its
/// own still running.`). Either marks it [`Completion::waiting`].
const WAITING_WORDS: [&str; 2] = [
    "waiting on its own background work",
    "background work of its own still running",
];

/// A notification `body` that says its worker waits on its own background
/// work ([`Completion::waiting`]): only its `<summary>` and `<note>` are
/// read, never the worker's own report in `<result>`.
fn says_waiting(body: &str) -> bool {
    [tag(body, "summary"), tag(body, "note")]
        .into_iter()
        .flatten()
        .any(|t| WAITING_WORDS.iter().any(|w| t.contains(w)))
}

/// Pull `<tag>…</tag>` out of `text`.
fn tag<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = text.find(&open)? + open.len();
    let end = start + text[start..].find(&close)?;
    Some(text[start..end].trim())
}

/// Parse one transcript line for a notification. The same notification is
/// written up to three times (queue enqueue, attachment, user turn) with
/// timestamps milliseconds apart; the caller keeps the latest.
fn completion_in_line(line: &str) -> Option<(String, Completion)> {
    if line.contains("\"toolUseResult\"")
        && line.contains("\"agentId\"")
        && let Some(found) = foreground_result(line)
    {
        return Some(found);
    }
    if !line.contains("<task-notification>") {
        return None;
    }
    let v: Value = serde_json::from_str(line).ok()?;
    // A dequeue ("remove") is the queue letting go, not a new landing.
    if v.get("operation").and_then(Value::as_str) == Some("remove") {
        return None;
    }
    let at_ms = as_millis(&v, "timestamp")?;
    // The text sits in one of three places depending on the line's type; a
    // string search over the serialised value finds it in all of them
    // without binding to any.
    let texts = collect_strings(&v);
    let text = texts.iter().find(|s| s.contains("<task-notification>"))?;
    let body = tag(text, "task-notification")?;
    let id = tag(body, "task-id")?.to_string();
    if id.is_empty() {
        return None;
    }
    let outcome = tag(body, "status")
        .and_then(Outcome::parse)
        .unwrap_or(Outcome::Unknown);
    let summary = tag(body, "summary").map(str::to_string);
    let waiting = outcome == Outcome::Completed && says_waiting(body);
    Some((
        id,
        Completion {
            outcome,
            at_ms,
            summary,
            waiting,
        },
    ))
}

/// A foreground worker sends no notification: the Agent tool call simply
/// returns, and the parent's `tool_result` line carries `toolUseResult` with
/// the `agentId` and a `status`. A background spawn writes the same shape at
/// launch with `status: "async_launched"`, which is not a landing.
fn foreground_result(line: &str) -> Option<(String, Completion)> {
    let v: Value = serde_json::from_str(line).ok()?;
    let r = v.get("toolUseResult")?;
    let id = as_str(r, "agentId")?;
    let status = as_str(r, "status").unwrap_or_default();
    if status == "async_launched" {
        return None;
    }
    let outcome = Outcome::parse(&status).unwrap_or(Outcome::Unknown);
    Some((
        id,
        Completion {
            outcome,
            at_ms: as_millis(&v, "timestamp")?,
            summary: None,
            waiting: false,
        },
    ))
}

fn collect_strings(v: &Value) -> Vec<&str> {
    let mut out = Vec::new();
    let mut stack = vec![v];
    while let Some(v) = stack.pop() {
        match v {
            Value::String(s) => out.push(s.as_str()),
            Value::Array(a) => stack.extend(a),
            Value::Object(o) => stack.extend(o.values()),
            _ => {}
        }
    }
    out
}

/// Follows a parent transcript and collects the latest landing per worker:
/// a `<task-notification>` for a background worker, the Agent tool's result
/// for a foreground one. [`NotificationTail::poll`] reads only what was appended since the
/// last call, so polling a long session every second costs a `stat`.
///
/// Background shells (`run_in_background`) notify through the same channel;
/// their ids are not agent ids, so they never match a row and are harmless.
#[derive(Debug, Clone, Default)]
pub struct NotificationTail {
    path: PathBuf,
    offset: u64,
    partial: String,
    latest: HashMap<String, Completion>,
}

impl NotificationTail {
    pub fn new(path: impl Into<PathBuf>) -> NotificationTail {
        NotificationTail {
            path: path.into(),
            ..NotificationTail::default()
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read what was appended. Returns true when anything new was learned.
    /// A file that shrank (rewritten) is read again from the start.
    pub fn poll(&mut self) -> bool {
        let Ok(mut file) = std::fs::File::open(&self.path) else {
            return false;
        };
        let Ok(len) = file.metadata().map(|m| m.len()) else {
            return false;
        };
        if len < self.offset {
            self.offset = 0;
            self.partial.clear();
            self.latest.clear();
        }
        if len == self.offset || file.seek(SeekFrom::Start(self.offset)).is_err() {
            return false;
        }
        let mut bytes = Vec::new();
        if file.read_to_end(&mut bytes).is_err() {
            return false;
        }
        self.offset += bytes.len() as u64;
        self.partial.push_str(&String::from_utf8_lossy(&bytes));
        let Some(cut) = self.partial.rfind('\n') else {
            return false;
        };
        let complete: String = self.partial.drain(..=cut).collect();
        let mut changed = false;
        for line in complete.lines() {
            if let Some((id, c)) = completion_in_line(line) {
                let newer = self.latest.get(&id).is_none_or(|old| c.at_ms > old.at_ms);
                if newer {
                    self.latest.insert(id, c);
                    changed = true;
                }
            }
        }
        changed
    }

    /// Latest notification per task id.
    pub fn completions(&self) -> &HashMap<String, Completion> {
        &self.latest
    }
}

/// Every notification in a whole transcript, latest per id. A one-shot
/// [`NotificationTail`].
pub fn read_completions(parent_transcript: &Path) -> HashMap<String, Completion> {
    let mut tail = NotificationTail::new(parent_transcript);
    tail.poll();
    tail.latest
}

/// [`read_completions`] over only the last `max` bytes of a parent
/// transcript: a long session's runs to a hundred megabytes, and a hook
/// asking about its recent workers needs only their recent landings. A
/// landing further back than that is not found.
pub fn read_completions_tail(parent_transcript: &Path, max: u64) -> HashMap<String, Completion> {
    let len = std::fs::metadata(parent_transcript).map_or(0, |m| m.len());
    let mut tail = NotificationTail::new(parent_transcript);
    // The cut first line parses as nothing.
    tail.offset = len.saturating_sub(max);
    tail.poll();
    tail.latest
}

/// A worker is done when its latest notification is at least as new as its
/// latest turn. A turn after a notification means it was messaged again and
/// is working. `SLACK_MS` absorbs the few milliseconds by which the final
/// turn and the notification can land out of order.
pub fn is_finished(completion: &Completion, last_turn_ms: Option<u64>) -> bool {
    const SLACK_MS: u64 = 2_000;
    match last_turn_ms {
        Some(last) => completion.at_ms + SLACK_MS >= last,
        None => true,
    }
}

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

/// One subagent, as the pane shows it. The stable type the pane and the
/// relay consume; fields are only ever added.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentRow {
    /// Agent id: `agent-<id>.jsonl`, `tasks[].id`, `<task-id>`. The join key
    /// with the feed's `agent_id`. Never rewritten.
    pub id: String,
    pub stage: Stage,
    /// Set once Done.
    #[serde(default)]
    pub outcome: Option<Outcome>,
    /// A name, when the agent was given one.
    #[serde(default)]
    pub name: Option<String>,
    /// The Agent tool's `description` — what the pane shows without a feed.
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub agent_type: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// Epoch ms; ELAPSED is drawn from this every second.
    #[serde(default)]
    pub started_ms: Option<u64>,
    /// Epoch ms it landed (notification time, else when it left the list).
    #[serde(default)]
    pub ended_ms: Option<u64>,
    #[serde(default)]
    pub tokens: Option<u64>,
    /// What it is doing now: the live `label` when Claude Code gave one,
    /// else the last tool call in its transcript. Cleared on Done.
    #[serde(default)]
    pub activity: Option<String>,
    /// Its `agent-<id>.jsonl`, once known — what a click opens.
    #[serde(default)]
    pub transcript: Option<PathBuf>,
    /// Its last assistant turn (epoch ms), for revival detection.
    #[serde(default)]
    pub last_turn_ms: Option<u64>,
    /// Summary line of its last notification.
    #[serde(default)]
    pub summary: Option<String>,
    /// `tokens` came from its transcript, not the live list. Once it has,
    /// the live list's `tokenCount` never replaces it: that count is the
    /// context *plus* output so far, and an API error zeroes the context
    /// part, so a failed worker lists at its output alone — the `764`
    /// of the real transcript in the tests.
    #[serde(default)]
    pub tokens_from_transcript: bool,
    /// Claude Code's own count, the live list's `tokenCount`: the context of
    /// its last turn *plus* every output token of the run so far (and an
    /// estimate of a reply still streaming) — the number its agents view
    /// shows. [`SubagentRow::shown_tokens`] is the one the pane draws.
    #[serde(default)]
    pub live_tokens: Option<u64>,
    /// Spans it stood stopped on an API error ([`Stop`]), oldest first.
    #[serde(default)]
    pub stops: Vec<Stop>,
    /// The agent that spawned it, when another agent did (its meta's
    /// `parentAgentId`): the pane draws it under that agent's row
    /// (giverny#464). `None` for the session's own workers.
    #[serde(default)]
    pub parent_id: Option<String>,
    /// Its meta's `spawnDepth`: 1 for the session's own workers.
    #[serde(default)]
    pub depth: Option<u32>,
    /// When a live list (an older Claude Code's `subagentStatusLine`) last
    /// listed it running. Only a row a live list has listed is ended by
    /// leaving it, and while one lists it the disk does not end it.
    #[serde(default)]
    pub listed_ms: Option<u64>,
    /// Running, its turn ended at this time with background work of its
    /// own still running (giverny#563): Claude Code's "waiting on its own
    /// background work" ([`Completion::waiting`]). It wakes the worker when
    /// that work ends; `None` again once it writes a turn after, or ends.
    #[serde(default)]
    pub waiting_ms: Option<u64>,
}

impl SubagentRow {
    fn new(id: &str, stage: Stage) -> SubagentRow {
        SubagentRow {
            id: id.to_string(),
            stage,
            outcome: None,
            name: None,
            description: None,
            agent_type: None,
            model: None,
            started_ms: None,
            ended_ms: None,
            tokens: None,
            activity: None,
            transcript: None,
            last_turn_ms: None,
            summary: None,
            tokens_from_transcript: false,
            live_tokens: None,
            stops: Vec::new(),
            parent_id: None,
            depth: None,
            listed_ms: None,
            waiting_ms: None,
        }
    }

    /// Why its clocks stand still, and since when: an API error it has not
    /// written past, else a failed, killed or stopped end. `None` while it
    /// is working — or finished cleanly, where the manager's landing is
    /// still time on the task.
    pub fn stopped(&self) -> Option<(u64, String)> {
        if let Some(s) = self.stops.last().filter(|s| s.to_ms.is_none()) {
            return Some((s.from_ms, format!("stopped: {}", s.reason)));
        }
        if self.stage != Stage::Done {
            return None;
        }
        let word = match self.outcome? {
            Outcome::Failed => "failed",
            Outcome::Killed => "killed",
            Outcome::Stopped => "stopped",
            Outcome::Completed | Outcome::Unknown => return None,
        };
        Some((self.ended_ms?, format!("stopped: {word}")))
    }

    /// How much of `[start, upto)` it stood stopped on API errors, in ms —
    /// taken off its clocks the way a usage-limit hold is.
    pub fn stopped_ms(&self, start: u64, upto: u64) -> u64 {
        self.stops
            .iter()
            .map(|s| {
                let a = s.from_ms.max(start);
                let b = s.to_ms.unwrap_or(upto).min(upto);
                b.saturating_sub(a)
            })
            .sum()
    }

    /// Fold in the spans a transcript read found: a known span (same
    /// start) that is still open takes the read's end — one the live list
    /// already closed at the continue keeps that — and a new one is added.
    fn merge_stops(&mut self, found: &[Stop]) {
        for f in found {
            match self.stops.iter_mut().find(|s| s.from_ms == f.from_ms) {
                Some(s) => {
                    if s.to_ms.is_none() {
                        s.to_ms = f.to_ms;
                    }
                }
                None => self.stops.push(f.clone()),
            }
        }
        self.stops.sort_by_key(|s| s.from_ms);
        // Only the newest may be open: an older one the read no longer
        // reached ended when a later error began, at the latest.
        for i in 1..self.stops.len() {
            if self.stops[i - 1].to_ms.is_none() {
                self.stops[i - 1].to_ms = Some(self.stops[i].from_ms);
            }
        }
        let over = self.stops.len().saturating_sub(MAX_STOPS);
        self.stops.drain(..over);
    }

    /// The live list lists it running again from `start_ms`: an open stop
    /// ends there. True when one did — a resume, not a new run.
    fn resume_at(&mut self, start_ms: Option<u64>) -> bool {
        match (self.stops.last_mut(), start_ms) {
            (Some(s), Some(at)) if s.to_ms.is_none() && at > s.from_ms => {
                s.to_ms = Some(at);
                true
            }
            _ => false,
        }
    }

    /// The join key with the feed's `agent_id` (same as [`SubagentRow::id`]).
    /// With [`SubagentRow::running`], [`SubagentRow::started_ms`] and
    /// [`SubagentRow::tokens`] this is everything `feed::LiveAgent` asks of a
    /// live row, so its impl is one line per method.
    pub fn agent_id(&self) -> &str {
        &self.id
    }

    /// Still running (else it has finished).
    pub fn running(&self) -> bool {
        self.stage == Stage::Running
    }

    /// Name, else description, else the id — never empty.
    pub fn display_name(&self) -> &str {
        self.name
            .as_deref()
            .or(self.description.as_deref())
            .unwrap_or(&self.id)
    }

    /// The count the pane draws: Claude Code's own (`tokenCount`, what its
    /// agents view shows), unless the transcript's context is
    /// larger. By construction Claude Code's is the context plus output, so
    /// it is only ever smaller when it is wrong: after an API error it is
    /// the output alone, and just after a continue it is a
    /// count the next turn replaces. Then the transcript's stands in, as it
    /// does while no live list has named one.
    pub fn shown_tokens(&self) -> Option<u64> {
        match (self.live_tokens, self.tokens) {
            (Some(live), Some(ctx)) => Some(live.max(ctx)),
            (live, ctx) => live.or(ctx),
        }
    }

    /// Wall time so far (Running) or taken (Done), in ms.
    pub fn elapsed_ms(&self, now_ms: u64) -> Option<u64> {
        let start = self.started_ms?;
        let end = match self.stage {
            Stage::Running => now_ms,
            Stage::Done => self.ended_ms.unwrap_or(now_ms),
        };
        Some(end.saturating_sub(start))
    }

    fn mark_done(&mut self, outcome: Outcome, at_ms: u64) {
        self.stage = Stage::Done;
        // A known outcome is never downgraded to Unknown.
        if self.outcome.is_none() || outcome != Outcome::Unknown {
            self.outcome = Some(outcome);
        }
        if self.ended_ms.is_none() || outcome != Outcome::Unknown {
            self.ended_ms = Some(at_ms);
        }
        self.activity = None;
        self.waiting_ms = None;
    }

    fn revive(&mut self) {
        self.stage = Stage::Running;
        self.outcome = None;
        self.ended_ms = None;
        self.summary = None;
        self.waiting_ms = None;
    }

    /// Its turn ended, at `at_ms`, with background work of its own still
    /// running (giverny#563): not done, waiting. A Done row from the meta's
    /// `finished` (the moment before the notice) runs again on its clock.
    fn mark_waiting(&mut self, at_ms: u64) {
        if self.stage == Stage::Done {
            self.revive();
        }
        self.waiting_ms = Some(at_ms);
    }

    /// Waiting on its own background work ([`SubagentRow::waiting_ms`]):
    /// Running, but no turn of its own going.
    pub fn waiting(&self) -> bool {
        self.stage == Stage::Running && self.waiting_ms.is_some()
    }

    fn fill_meta(&mut self, meta: AgentMeta) {
        if self.description.is_none() {
            self.description = meta.description;
        }
        if self.agent_type.is_none() {
            self.agent_type = meta.agent_type;
        }
        if self.model.is_none() {
            self.model = meta.model;
        }
        if meta.parent_id.is_some() {
            self.parent_id = meta.parent_id;
        }
        if meta.depth.is_some() {
            self.depth = meta.depth;
        }
    }
}

/// A native row is what the feed merge calls a live row.
impl crate::feed::LiveAgent for SubagentRow {
    fn agent_id(&self) -> &str {
        SubagentRow::agent_id(self)
    }
    fn running(&self) -> bool {
        SubagentRow::running(self)
    }
    fn started_ms(&self) -> Option<u64> {
        self.started_ms
    }
    fn tokens(&self) -> Option<u64> {
        self.shown_tokens()
    }
    fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }
    fn ended_ms(&self) -> Option<u64> {
        self.ended_ms
    }
    fn last_sign_ms(&self) -> Option<u64> {
        self.last_turn_ms.max(self.started_ms)
    }
    fn parent_id(&self) -> Option<&str> {
        self.parent_id.as_deref()
    }
}

/// The subagents of one tab's Claude session, Running and Done.
///
/// Call [`Tracker::refresh`] about once a second, and feed it
/// [`LiveSnapshot`]s if a relay delivers any ([`Tracker::apply_live`]);
/// read [`Tracker::rows`]. Nothing ages out — Done rows stay until
/// [`Tracker::clear`] (the tab's `/clear`, or `SessionStart` with
/// `source=clear`).
///
/// Serialise it with the tab; the on-disk readers (`subagents_dir`, the
/// notification offset) are rebuilt after a restart, from the stored session
/// and config dir, on the first `refresh`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Tracker {
    /// Parent session id: the one the rows belong to, the latest seen.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Earlier ids of the same conversation (a resume re-ids it); rows
    /// survive the change.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Claude config dir the session runs under.
    #[serde(default)]
    pub config_dir: Option<PathBuf>,
    rows: Vec<SubagentRow>,
    #[serde(skip)]
    dirs: Vec<PathBuf>,
    #[serde(skip)]
    tails: Vec<NotificationTail>,
    /// Sessions whose `subagents/` dir has been found.
    #[serde(skip)]
    resolved: Vec<String>,
    /// A follower per Running worker's transcript, by agent id.
    #[serde(skip)]
    followers: HashMap<String, TranscriptTail>,
    /// Finished workers whose transcript this process has read once: a row
    /// restored with the live list's count (or none) is set right from its
    /// transcript after a restart, and then left alone.
    #[serde(skip)]
    checked: std::collections::HashSet<String>,
    /// Each worker's `agent-<id>.meta.json` as last read, with its length
    /// and mtime: read again only when they change, since `finished` and
    /// `revivedAt` come and go in it as the worker ends and is messaged
    /// again.
    #[serde(skip)]
    metas: HashMap<String, ((u64, Option<u64>), AgentMeta)>,
    /// Each worker's transcript length at the last refresh: a finished
    /// worker whose transcript grows is looked at again, its new lines
    /// alone (messaged again, it is Running).
    #[serde(skip)]
    lens: HashMap<String, u64>,
    /// An account inside WSL, read from Windows (giverny#567): when the
    /// sessions not found yet are looked for again (epoch ms), as every look
    /// lists `projects/` and tries each project across the share. Zero: at
    /// the next refresh, as a new id or [`Tracker::look_soon`] asks.
    #[serde(skip)]
    look_after_ms: u64,
    /// The same account's files as the last refresh's listing of each
    /// `subagents/` dir gave them, `(length, mtime)` by path: a stat each
    /// that costs nothing more, where [`file_stat`] is a 9P round trip.
    #[serde(skip)]
    listed: HashMap<PathBuf, (u64, Option<u64>)>,
    /// Workers whose Done rows were cleared by hand ([`Tracker::clear_done`]):
    /// not brought back by the disk or the live list unless they run again.
    #[serde(default)]
    dismissed: Vec<String>,
    /// When the Done rows were last cleared by hand: the pane hides the
    /// feed's Done rows that landed before it too.
    #[serde(default)]
    pub done_cleared_ms: Option<u64>,
}

impl Tracker {
    pub fn new(config_dir: Option<PathBuf>) -> Tracker {
        Tracker {
            config_dir,
            ..Tracker::default()
        }
    }

    /// All rows: Running first (oldest start first), then Done (most recent
    /// landing first).
    pub fn rows(&self) -> &[SubagentRow] {
        &self.rows
    }

    /// The row for an agent id — the feed merge's lookup.
    pub fn get(&self, id: &str) -> Option<&SubagentRow> {
        self.rows.iter().find(|r| r.id == id)
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Forget every row (the tab's `/clear`). Keeps the session binding.
    pub fn clear(&mut self) {
        self.rows.clear();
    }

    /// Clear the Done rows by hand (`giverny manage clear-done`),
    /// keeping the Running ones. A cleared worker stays gone — the next
    /// refresh finds its transcript and notification still on disk — unless
    /// it runs again. Returns how many rows went.
    pub fn clear_done(&mut self, now_ms: u64) -> usize {
        let before = self.rows.len();
        for r in &self.rows {
            if r.stage == Stage::Done && !self.dismissed.contains(&r.id) {
                self.dismissed.push(r.id.clone());
            }
        }
        self.rows.retain(|r| r.stage != Stage::Done);
        self.done_cleared_ms = Some(now_ms);
        before - self.rows.len()
    }

    /// The session these rows belong to was stopped from its tab
    /// (giverny#474): its workers died with it, so every Running row is
    /// Done as of `now_ms`, `Stopped`. Returns how many were.
    pub fn end_running(&mut self, now_ms: u64) -> usize {
        let mut ended = 0;
        for r in &mut self.rows {
            if r.stage == Stage::Running {
                r.mark_done(Outcome::Stopped, now_ms);
                ended += 1;
            }
        }
        if ended > 0 {
            self.sort();
        }
        ended
    }

    /// Has anything worth keeping over a restart: rows, or a clear that has
    /// to keep holding.
    pub fn worth_saving(&self) -> bool {
        !self.rows.is_empty() || !self.dismissed.is_empty()
    }

    /// Is `session` the conversation these rows belong to? `Some(true)` for
    /// the bound id or an alias, or a transcript with the same root
    /// ([`conversation_root`]) as one of them; `Some(false)` for one whose
    /// root is another; `None` when either side has no root to compare
    /// (no transcript yet, or only headers).
    pub fn continues(&self, session: &str) -> Option<bool> {
        if self.session_id.as_deref() == Some(session) || self.aliases.iter().any(|a| a == session)
        {
            return Some(true);
        }
        let config = self.config_dir.as_deref()?;
        let theirs = conversation_root(&session_transcript(config, session)?)?;
        let mut any = false;
        for sid in self.session_id.iter().chain(self.aliases.iter()) {
            let Some(root) = session_transcript(config, sid).and_then(|p| conversation_root(&p))
            else {
                continue;
            };
            if root == theirs {
                return Some(true);
            }
            any = true;
        }
        any.then_some(false)
    }

    /// Forget the earlier ids that hold another conversation than the bound
    /// session (a root of their own, not its root), and the rows found
    /// under them: a table that took one for a re-id while the roots could
    /// not be read keeps showing that conversation's workers, and the pane
    /// its feed. An id whose root cannot be read stays. Reads transcript
    /// heads, so call it when a session starts, not every tick. Returns
    /// whether anything went.
    pub fn forget_other_conversations(&mut self) -> bool {
        if self.aliases.is_empty() {
            return false;
        }
        let (Some(config), Some(session)) =
            (self.config_dir.as_deref(), self.session_id.as_deref())
        else {
            return false;
        };
        let root = |sid: &str| session_transcript(config, sid).and_then(|p| conversation_root(&p));
        let Some(own) = root(session) else {
            return false;
        };
        let others: Vec<String> = self
            .aliases
            .iter()
            .filter(|a| root(a).is_some_and(|r| r != own))
            .cloned()
            .collect();
        if others.is_empty() {
            return false;
        }
        self.aliases.retain(|a| !others.contains(a));
        // A worker's transcript is `<session>/subagents/agent-<id>.jsonl`.
        let under = |r: &SubagentRow| {
            r.transcript
                .as_deref()
                .and_then(Path::parent)
                .and_then(Path::parent)
                .and_then(Path::file_name)
                .is_some_and(|s| others.iter().any(|o| s == o.as_str()))
        };
        self.rows.retain(|r| !under(r));
        // The readers are rebuilt for the ids left on the next refresh.
        self.dirs.clear();
        self.tails.clear();
        self.resolved.clear();
        true
    }

    /// Bind to a session. A different id keeps the rows and records the old
    /// one as an alias — a resumed or re-id'd conversation is still the same
    /// session; call [`Tracker::clear`] as well if it is not.
    pub fn set_session(&mut self, session_id: &str) {
        if let Some(cur) = &self.session_id {
            if cur == session_id {
                return;
            }
            if !self.aliases.contains(cur) {
                self.aliases.push(cur.clone());
            }
        }
        self.aliases.retain(|a| a != session_id);
        self.session_id = Some(session_id.to_string());
        self.look_after_ms = 0;
    }

    /// Look for the sessions' `subagents/` dirs on the next refresh: a hook
    /// says a worker started. Only an account read across the WSL share
    /// waits between looks otherwise (giverny#567).
    pub fn look_soon(&mut self) {
        self.look_after_ms = 0;
    }

    /// Worker `id`'s transcript length at the last refresh: what a reader of
    /// the same file can skip its own `stat` by.
    pub fn transcript_len(&self, id: &str) -> Option<u64> {
        self.lens.get(id).copied()
    }

    /// [`file_stat`], or for an account across the WSL share the listing's
    /// answer when it had the file.
    fn stat(&self, path: &Path) -> (u64, Option<u64>) {
        match self.listed.get(path) {
            Some(stat) => *stat,
            None => file_stat(path),
        }
    }

    fn row_mut(&mut self, id: &str, stage: Stage) -> &mut SubagentRow {
        if let Some(i) = self.rows.iter().position(|r| r.id == id) {
            &mut self.rows[i]
        } else {
            self.rows.push(SubagentRow::new(id, stage));
            self.rows.last_mut().expect("just pushed")
        }
    }

    /// Fold in one live list. Every listed task becomes (or stays) a row;
    /// a Running row absent from the list is Done as of `now_ms`, with its
    /// outcome to be filled by a notification.
    pub fn apply_live(&mut self, snap: &LiveSnapshot, now_ms: u64) {
        if let Some(sid) = &snap.session_id {
            self.set_session(sid);
        }
        for t in &snap.tasks {
            if let Some(i) = self.dismissed.iter().position(|d| *d == t.id) {
                // Cleared by hand: still listed finished for a while, which
                // must not bring it back; running again, it is a row again.
                if Outcome::parse(&t.status).is_some() {
                    continue;
                }
                self.dismissed.remove(i);
            }
            let row = self.row_mut(&t.id, Stage::Running);
            if t.name.is_some() {
                row.name = t.name.clone();
            }
            if t.description.is_some() {
                row.description = t.description.clone();
            }
            if t.model.is_some() {
                row.model = t.model.clone();
            }
            // A worker continued after an API error is listed afresh, its
            // start moved to the continue: the stop ends there and the
            // clock carries on from where it stood.
            let resumed = Outcome::parse(&t.status).is_none() && row.resume_at(t.start_ms);
            if t.start_ms.is_some() && !(resumed && row.started_ms.is_some()) {
                row.started_ms = t.start_ms;
            }
            // The transcript's count is the one the pane keeps once there
            // is one (it moves every second, and agrees with the
            // manager's); the live list's stands in until then. It is
            // never taken back: after an API error the live count is the
            // output alone.
            if t.tokens.is_some() && !row.tokens_from_transcript {
                row.tokens = t.tokens;
            }
            // Claude Code writes 0 for a worker with no progress yet.
            if let Some(n) = t.tokens.filter(|&n| n > 0) {
                row.live_tokens = Some(n);
            }
            match Outcome::parse(&t.status) {
                None => {
                    row.listed_ms = Some(now_ms);
                    if row.stage == Stage::Done {
                        row.revive();
                    }
                    // The transcript's last tool call is kept once there
                    // is one: it is re-read every second, where the label
                    // comes every few and often just repeats the
                    // description. The label stands in until then.
                    if t.label.is_some() && (row.transcript.is_none() || row.activity.is_none()) {
                        row.activity = t.label.clone();
                    }
                }
                // Claude Code lists a finished task for a while after: it
                // ended when first listed so (or when its notification
                // says), not on every list since (giverny#486: a moving end
                // re-told its manager the task was now really paused).
                Some(o) if row.stage == Stage::Done && row.outcome == Some(o) => {}
                Some(o) => row.mark_done(o, now_ms),
            }
        }
        // Only a row a live list has listed is ended by leaving it: one the
        // disk found (a worker's own agent, say) may never be listed.
        for row in &mut self.rows {
            if row.stage == Stage::Running
                && row.listed_ms.is_some()
                && !snap.tasks.iter().any(|t| t.id == row.id)
            {
                row.mark_done(Outcome::Unknown, now_ms);
            }
        }
        self.sort();
    }

    /// Read the disk: find the session's `subagents/` dir and transcript,
    /// pick up new notifications, refresh each row's activity, meta and
    /// transcript path, and add the workers it finds: Running ones, and Done
    /// ones that finished while nothing was watching (Giverny closed, or the
    /// pane just switched on).
    ///
    /// The disk is what says a worker runs since Claude Code 2.1.323 calls
    /// no `subagentStatusLine`: one with an `agent-<id>.jsonl`, no landing
    /// since its last turn (no notification, no `finished` in its meta),
    /// written since the claude now running the session started
    /// (`host_started_ms`, its registry `startedAt`). That last test is
    /// what tells it from a worker killed with an earlier claude of the same
    /// conversation, which lands nowhere: such a worker is never a new row,
    /// and a Running row of one ends, stopped, at its last write. With no
    /// claude known for the session (`None`) the disk adds no Running row
    /// and ends none; a live list still can.
    ///
    /// Cheap enough for once a second: one `read_dir`, a `stat` per worker,
    /// and an appended-bytes read of the parent transcript and of each
    /// Running worker's ([`TranscriptTail`]). A finished worker is read
    /// again only when its transcript grows.
    pub fn refresh(&mut self, host_started_ms: Option<u64>, now_ms: u64) {
        let Some(config) = self.config_dir.clone() else {
            return;
        };
        // Across the WSL share every file op is a round trip (giverny#567).
        let remote = crate::wsl::is_wsl_path(&config);
        // Resolve each session's dir once; one not found yet (no worker
        // spawned so far) is looked for again next time — across the share,
        // ten seconds on unless a new id or a worker's hook says sooner.
        let sessions: Vec<String> = self
            .session_id
            .iter()
            .chain(self.aliases.iter())
            .filter(|s| !self.resolved.contains(s))
            .filter(|_| !remote || now_ms >= self.look_after_ms)
            .cloned()
            .collect();
        if remote && !sessions.is_empty() {
            self.look_after_ms = now_ms + REMOTE_LOOK_EVERY_MS;
        }
        for sid in sessions {
            if let Some(dir) = subagents_dir(&config, &sid) {
                if let Some(parent) = dir.parent().and_then(Path::parent) {
                    self.tails
                        .push(NotificationTail::new(parent.join(format!("{sid}.jsonl"))));
                }
                self.dirs.push(dir);
                self.resolved.push(sid);
            }
        }
        for tail in &mut self.tails {
            tail.poll();
        }
        let mut completions: HashMap<String, Completion> = HashMap::new();
        for tail in &self.tails {
            for (id, c) in tail.completions() {
                if completions.get(id).is_none_or(|old| c.at_ms > old.at_ms) {
                    completions.insert(id.clone(), c.clone());
                }
            }
        }
        let dirs = self.dirs.clone();
        if remote {
            self.listed.clear();
        }
        for dir in &dirs {
            let ids = if remote {
                list_agents_stat(dir, &mut self.listed)
            } else {
                list_agent_ids(dir)
            };
            for id in ids {
                let host = Host {
                    started_ms: host_started_ms,
                    now_ms,
                };
                self.refresh_agent(dir, &id, completions.get(&id), host);
            }
        }
        let rows = &self.rows;
        self.followers.retain(|id, _| {
            rows.iter()
                .any(|r| &r.id == id && r.stage == Stage::Running)
        });
        self.sort();
    }

    /// The meta of worker `id`, read again only when its file changed, and
    /// that file's mtime.
    fn meta_of(&mut self, dir: &Path, id: &str) -> (AgentMeta, Option<u64>) {
        let stat = self.stat(&dir.join(format!("agent-{id}.meta.json")));
        match self.metas.get(id) {
            Some((seen, meta)) if *seen == stat && stat.1.is_some() => (meta.clone(), stat.1),
            _ => {
                let meta = read_meta(dir, id);
                self.metas.insert(id.to_string(), (stat, meta.clone()));
                (meta, stat.1)
            }
        }
    }

    /// One worker of [`Tracker::refresh`].
    fn refresh_agent(&mut self, dir: &Path, id: &str, notified: Option<&Completion>, host: Host) {
        let path = agent_transcript(dir, id);
        let (len, written) = self.stat(&path);
        let before = self.lens.insert(id.to_string(), len);
        let grew = before.filter(|&b| len > b);
        let row = self.rows.iter().find(|r| r.id == id);
        let known = row.is_some();
        let dismissed = !known && self.dismissed.iter().any(|d| d == id);
        let unchecked = !self.checked.contains(id);
        let meta_seen = self
            .metas
            .get(id)
            .is_some_and(|(_, m)| *m != AgentMeta::default());
        // Written since the claude running the session now started: it may
        // be alive. `None`: no such claude known.
        let alive = host.alive(written);
        match row {
            // A finished worker is looked at again only when something may
            // have changed: its transcript grew (messaged again?), a
            // notification to apply, its first read in this process.
            Some(r) if r.stage == Stage::Done => {
                let first_read = r.transcript.is_none() || (unchecked && !r.tokens_from_transcript);
                let news = notified
                    .is_some_and(|c| r.outcome != Some(c.outcome) || r.ended_ms != Some(c.at_ms));
                if grew.is_none() && !news && meta_seen && !first_read {
                    return;
                }
            }
            Some(_) => {}
            // Cleared by hand: back only if it runs again.
            None if dismissed && (grew.is_none() || alive != Some(true)) => return,
            // Never notified: Running if alive, else not ours to invent (a
            // worker killed with its parent's earlier claude, or one whose
            // session is not known to run).
            None if !dismissed && notified.is_none() && alive != Some(true) => return,
            None => {}
        }
        let (meta, meta_mtime) = self.meta_of(dir, id);
        let row_stage = self.rows.iter().find(|r| r.id == id).map(|r| r.stage);
        let needs_read = !known
            || row_stage == Some(Stage::Running)
            || self.rows.iter().any(|r| {
                r.id == id && (r.transcript.is_none() || (unchecked && !r.tokens_from_transcript))
            });
        // A Running worker is followed: only what it appended since the
        // last second is read. A finished one that grew has its new lines
        // read; anything else is read once.
        let act = if row_stage == Some(Stage::Running) {
            let f = self
                .followers
                .entry(id.to_string())
                .or_insert_with(|| TranscriptTail::new(&path));
            f.poll();
            Some(f.activity().clone())
        } else if needs_read {
            self.checked.insert(id.to_string());
            Some(read_activity(&path))
        } else if let Some(from) = before.filter(|_| grew.is_some()) {
            let mut tail = TranscriptTail::new(&path);
            tail.offset = Some(from);
            tail.poll();
            Some(tail.act)
        } else {
            None
        };
        let last_turn = act
            .as_ref()
            .and_then(|a| a.last_turn_ms)
            .or_else(|| self.rows.iter().find(|r| r.id == id)?.last_turn_ms);
        let started = self
            .rows
            .iter()
            .find(|r| r.id == id)
            .and_then(|r| r.started_ms);
        // A worker woken by a message is listed afresh with its start moved
        // to the message, minutes before its first turn after it: that
        // listing is newer than the notice too (giverny#485). Its last
        // turn alone would land it here and revive it at the next live
        // list, every few seconds, until it next wrote.
        let alive_ms = match (last_turn, started) {
            (Some(t), Some(s)) => Some(t.max(s)),
            (t, s) => t.or(s),
        };
        // Landed: its notification is at least as new as its last turn, or,
        // with none that is, its meta says `finished` (rewritten as the run
        // ends, so its mtime is when) — the few seconds before the
        // notification, or for good where none comes.
        let finished = meta
            .finished
            .then_some(meta_mtime)
            .flatten()
            .map(|at_ms| Completion {
                outcome: Outcome::Unknown,
                at_ms,
                summary: None,
                waiting: false,
            });
        let landing = notified
            .filter(|c| is_finished(c, alive_ms))
            .cloned()
            .or_else(|| finished.filter(|f| is_finished(f, alive_ms)));
        // A notice that it waits on its own background work is no landing
        // (giverny#563): it runs on, and Claude Code wakes it when that
        // work ends. Its meta says `finished` all the same, so the notice
        // wins over the meta.
        let waiting = landing.as_ref().filter(|l| l.waiting).map(|l| l.at_ms);
        let landing = landing.filter(|l| !l.waiting);
        let landed = landing.is_some();
        // A worker new to us is Done when landed; else it has run since its
        // landing (messaged again) or has none yet: Running, until the
        // test below finds its claude gone.
        let initial = if landed { Stage::Done } else { Stage::Running };
        if dismissed {
            if landed {
                return;
            }
            self.dismissed.retain(|d| d != id);
        }
        let row = self.row_mut(id, initial);
        row.transcript = Some(path.clone());
        if meta != AgentMeta::default() {
            row.fill_meta(meta.clone());
        }
        if let Some(act) = act {
            if act.last_turn_ms.is_some() {
                row.last_turn_ms = act.last_turn_ms;
            }
            if row.model.is_none() {
                row.model = act.model;
            }
            // The transcript's count wins at every stage: a Done row
            // holding the live list's (the output alone, after an API
            // error) is set right the first time it is read.
            if act.tokens.is_some() {
                row.tokens = act.tokens;
                row.tokens_from_transcript = true;
            }
            row.merge_stops(&act.stops);
            // The transcript's last tool call; the live label stands
            // until the worker has made one.
            if row.stage == Stage::Running && act.doing.is_some() {
                row.activity = act.doing;
            }
        }
        if !known && row.started_ms.is_none() {
            // Running again after a landing, its clock starts at the
            // message that woke it, as a live list's would.
            row.started_ms = meta
                .revived_ms
                .filter(|_| !landed)
                .or_else(|| first_line_ms(&path));
        }
        if let Some(l) = landing {
            row.mark_done(l.outcome, l.at_ms);
            if l.summary.is_some() {
                row.summary = l.summary;
            }
            return;
        }
        match waiting {
            Some(at) => row.mark_waiting(at),
            // A turn since its notice: woken, working again.
            None => row.waiting_ms = None,
        }
        let listed = row
            .listed_ms
            .is_some_and(|at| host.now_ms < at + LISTED_HOLD_MS);
        match row.stage {
            // Killed with an earlier claude of its conversation: it lands
            // nowhere, and stopped writing when that claude went.
            Stage::Running if alive == Some(false) && !listed => {
                let at = written.unwrap_or(host.now_ms);
                row.mark_done(Outcome::Stopped, at);
            }
            // Messaged again: a turn after it ended, from the claude that
            // runs the session now. Its clock starts over at the message,
            // as a live list's would.
            Stage::Done
                if alive != Some(false)
                    && last_turn
                        .zip(row.ended_ms)
                        .is_some_and(|(t, end)| t > end + LANDING_SLACK_MS) =>
            {
                row.revive();
                if let Some(at) = meta
                    .revived_ms
                    .filter(|&at| row.started_ms.is_none_or(|s| at > s))
                {
                    row.started_ms = Some(at);
                }
            }
            _ => {}
        }
    }

    fn sort(&mut self) {
        self.rows.sort_by(|a, b| match (a.stage, b.stage) {
            (Stage::Running, Stage::Done) => std::cmp::Ordering::Less,
            (Stage::Done, Stage::Running) => std::cmp::Ordering::Greater,
            (Stage::Running, Stage::Running) => a
                .started_ms
                .unwrap_or(u64::MAX)
                .cmp(&b.started_ms.unwrap_or(u64::MAX))
                .then_with(|| a.id.cmp(&b.id)),
            (Stage::Done, Stage::Done) => b.ended_ms.cmp(&a.ended_ms).then_with(|| a.id.cmp(&b.id)),
        });
    }
}

/// How much later than a row's end a turn must be to be the worker
/// messaged again: past the few milliseconds by which the files of one
/// ending land out of order.
const LANDING_SLACK_MS: u64 = 2_000;

/// How long after a live list last listed a worker running the disk leaves
/// it Running whatever it says: the list is the authority on what runs now.
const LISTED_HOLD_MS: u64 = 15_000;

/// How far a worker's last write may fall before its claude's start and
/// still be taken as that claude's: clocks that disagree by a little.
const HOST_SLACK_MS: u64 = 5_000;

/// The claude running a tracker's session, as [`Tracker::refresh`] is told.
#[derive(Debug, Clone, Copy)]
struct Host {
    /// Its registry `startedAt`; `None` when no claude is known to run it.
    started_ms: Option<u64>,
    now_ms: u64,
}

impl Host {
    /// Was a file last written at `written` written by this claude?
    /// `None` when there is no claude to ask about.
    fn alive(&self, written: Option<u64>) -> Option<bool> {
        let started = self.started_ms?;
        Some(written.is_some_and(|w| w + HOST_SLACK_MS >= started))
    }
}

/// A file's length and mtime (epoch ms); `(0, None)` when it is not there.
fn file_stat(path: &Path) -> (u64, Option<u64>) {
    let Ok(m) = std::fs::metadata(path) else {
        return (0, None);
    };
    let mtime = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64);
    (m.len(), mtime)
}

/// Timestamp of the first line of a transcript — its start, when no live
/// list ever said.
fn first_line_ms(path: &Path) -> Option<u64> {
    use std::io::BufRead;
    let file = std::fs::File::open(path).ok()?;
    for line in std::io::BufReader::new(file).lines().take(20) {
        let Ok(line) = line else { break };
        if let Ok(v) = serde_json::from_str::<Value>(&line)
            && let Some(ms) = as_millis(&v, "timestamp")
        {
            return Some(ms);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("giverny-subagents-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    const T0: u64 = 1_790_000_000_000;

    fn iso(ms: u64) -> String {
        jiff::Timestamp::from_millisecond(ms as i64)
            .unwrap()
            .to_string()
    }

    fn notification_lines(id: &str, status: &str, ms: u64) -> String {
        let text = format!(
            "<task-notification>\n<task-id>{id}</task-id>\n<status>{status}</status>\n<summary>Agent \"x\" finished</summary>\n</task-notification>"
        );
        [
            serde_json::json!({"type": "queue-operation", "operation": "enqueue", "timestamp": iso(ms), "content": text}),
            serde_json::json!({"type": "queue-operation", "operation": "remove", "timestamp": iso(ms + 900), "content": text}),
            serde_json::json!({"type": "user", "timestamp": iso(ms + 30), "message": {"role": "user", "content": text}}),
        ]
        .iter()
        .map(|v| v.to_string() + "\n")
        .collect()
    }

    /// config/projects/-w/<sid>.jsonl + <sid>/subagents/
    fn layout(name: &str, sid: &str) -> (PathBuf, PathBuf, PathBuf) {
        let config = scratch(name);
        let proj = config.join("projects").join("-w");
        let subs = proj.join(sid).join("subagents");
        std::fs::create_dir_all(&subs).unwrap();
        let parent = proj.join(format!("{sid}.jsonl"));
        std::fs::write(&parent, "{\"type\":\"user\"}\n").unwrap();
        (config, subs, parent)
    }

    fn append(path: &Path, text: &str) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    #[test]
    fn parses_live_snapshot_tolerantly() {
        let snap = LiveSnapshot::parse(
            r#"{"session_id":"s1","columns":179,"tasks":[
                {"id":"a1","type":"local_agent","status":"running","description":"Work acme#74",
                 "label":"Grepping","startTime":1790089835667,"model":"m","tokenCount":124832,"cwd":"/w"},
                {"id":"a2","status":"completed","startTime":"2026-09-23T08:00:00Z","tokenCount":"oops"},
                {"status":"running"}
            ]}"#,
        );
        assert_eq!(snap.session_id.as_deref(), Some("s1"));
        assert_eq!(snap.tasks.len(), 2, "entry with no id skipped");
        assert_eq!(snap.tasks[0].label.as_deref(), Some("Grepping"));
        assert_eq!(snap.tasks[0].tokens, Some(124832));
        assert!(snap.tasks[0].is_running());
        assert!(!snap.tasks[1].is_running());
        assert!(snap.tasks[1].start_ms.is_some(), "RFC 3339 start accepted");
        assert_eq!(
            snap.tasks[1].tokens, None,
            "wrong type costs the field only"
        );
        assert_eq!(LiveSnapshot::parse("not json"), LiveSnapshot::default());
    }

    #[test]
    fn notifications_keep_the_latest_per_id() {
        let (_c, _s, parent) = layout("notif", "s1");
        append(&parent, &notification_lines("a1", "completed", T0));
        append(&parent, &notification_lines("a2", "failed", T0 + 10));
        append(&parent, &notification_lines("a1", "killed", T0 + 5000));
        let got = read_completions(&parent);
        assert_eq!(got.len(), 2);
        assert_eq!(got["a1"].outcome, Outcome::Killed);
        assert_eq!(
            got["a1"].at_ms,
            T0 + 5030,
            "latest of the copies, dequeue ignored"
        );
        assert_eq!(got["a2"].outcome, Outcome::Failed);
        assert_eq!(got["a2"].summary.as_deref(), Some("Agent \"x\" finished"));
    }

    fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    /// One assistant turn calling Bash with `cmd`, at `ms`.
    fn turn(ms: u64, cmd: &str) -> String {
        serde_json::json!({
            "type": "assistant", "timestamp": iso(ms),
            "message": {"model": "claude-x",
                "usage": {"input_tokens": 100, "cache_read_input_tokens": 900},
                "content": [{"type": "tool_use", "name": "Bash", "input": {"command": cmd}}]},
        })
        .to_string()
            + "\n"
    }

    /// A worker as Claude Code 2.1.325 writes it: its meta, and a
    /// transcript opening with its prompt and one turn, the files written
    /// now whatever their timestamps say.
    fn spawn(subs: &Path, id: &str, at: u64) {
        std::fs::write(
            subs.join(format!("agent-{id}.meta.json")),
            r#"{"agentType":"general-purpose","description":"pics: more pictures","spawnDepth":1,"requestShape":"background"}"#,
        )
        .unwrap();
        let prompt = serde_json::json!({"type": "user", "timestamp": iso(at), "message": {"role": "user", "content": "go"}});
        append(&agent_transcript(subs, id), &(prompt.to_string() + "\n"));
        append(&agent_transcript(subs, id), &turn(at + 1000, "cargo test"));
    }

    /// Rewrite the meta with `finished` set (or not) and `extra` fields.
    fn meta(subs: &Path, id: &str, finished: bool, extra: &str) {
        let fin = if finished { r#","finished":true"# } else { "" };
        std::fs::write(
            subs.join(format!("agent-{id}.meta.json")),
            format!(r#"{{"agentType":"general-purpose","description":"pics: more pictures","spawnDepth":1{fin}{extra}}}"#),
        )
        .unwrap();
    }

    #[test]
    fn a_worker_runs_from_the_disk_alone() {
        // Claude Code 2.1.323 runs no `subagentStatusLine`: the meta and the
        // transcript are all there is.
        let (config, subs, parent) = layout("disk-runs", "s1");
        let t0 = now() - 60_000;
        spawn(&subs, "a1", t0);
        let mut t = Tracker::new(Some(config));
        t.set_session("s1");
        let host = Some(t0 - 600_000);
        t.refresh(host, now());
        let r = t
            .get("a1")
            .expect("a running worker is a row with no live list");
        assert!(r.running());
        assert_eq!(r.description.as_deref(), Some("pics: more pictures"));
        assert_eq!(r.activity.as_deref(), Some("Bash: cargo test"));
        assert_eq!(r.shown_tokens(), Some(1000));
        assert_eq!(r.started_ms, Some(t0), "its transcript's first line");

        // It works on: the follower keeps the activity current.
        append(
            &agent_transcript(&subs, "a1"),
            &turn(t0 + 5000, "cargo clippy"),
        );
        t.refresh(host, now());
        assert_eq!(
            t.get("a1").unwrap().activity.as_deref(),
            Some("Bash: cargo clippy")
        );

        // It ends: the notification lands it.
        meta(&subs, "a1", true, "");
        append(&parent, &notification_lines("a1", "completed", t0 + 6000));
        t.refresh(host, now());
        let r = t.get("a1").unwrap();
        assert!(!r.running());
        assert_eq!(r.outcome, Some(Outcome::Completed));
        assert_eq!(r.ended_ms, Some(t0 + 6030));
    }

    /// The notice Claude Code 2.1.3xx writes as a worker ends its turn with
    /// background work of its own still running (giverny#563, poly#926).
    fn waiting_lines(id: &str, ms: u64) -> String {
        let text = format!(
            "<task-notification>\n<task-id>{id}</task-id>\n<status>completed</status>\n<summary>Agent \"x\" is waiting on its own background work</summary>\n<note>This agent stopped with background work of its own still running. It may resume on its own when that work completes or reports, and the same task-id notifies again if it does; the result below may be interim.</note>\n<result>Still waiting.</result>\n</task-notification>"
        );
        [
            serde_json::json!({"type": "queue-operation", "operation": "enqueue", "timestamp": iso(ms), "content": text}),
            serde_json::json!({"type": "user", "timestamp": iso(ms + 30), "message": {"role": "user", "content": text}}),
        ]
        .iter()
        .map(|v| v.to_string() + "\n")
        .collect()
    }

    #[test]
    fn a_notice_of_waiting_is_read_as_such() {
        let (_, _, parent) = layout("waiting-notice", "s1");
        append(&parent, &waiting_lines("a1", 1_000_000));
        append(&parent, &notification_lines("a2", "completed", 1_000_000));
        let got = read_completions(&parent);
        assert!(got["a1"].waiting);
        assert_eq!(got["a1"].outcome, Outcome::Completed);
        assert!(!got["a2"].waiting, "a plain finish is a landing");
        // Only the summary and note count: a report that says the words
        // is no wait.
        let body = "<summary>Agent \"x\" finished</summary><result>was waiting on its own background work</result>";
        assert!(!says_waiting(body));
    }

    #[test]
    fn a_worker_waiting_on_its_own_background_work_runs_on() {
        // poly#926: the worker ended its turn with a `giverny-manage run`
        // and a Monitor of its own still running. Claude Code wrote
        // `finished` into its meta and a `completed` notice, but one that
        // says it waits; the row read Done.
        let (config, subs, parent) = layout("disk-waiting", "s1");
        let t0 = now() - 60_000;
        spawn(&subs, "a1", t0);
        let mut t = Tracker::new(Some(config));
        t.set_session("s1");
        let host = Some(t0 - 600_000);
        t.refresh(host, now());
        meta(&subs, "a1", true, "");
        append(&parent, &waiting_lines("a1", t0 + 6000));
        t.refresh(host, now());
        let r = t.get("a1").unwrap();
        assert!(r.running(), "waiting is not done");
        assert!(r.waiting());
        assert_eq!(r.waiting_ms, Some(t0 + 6030));
        assert_eq!(r.outcome, None);
        assert_eq!(r.started_ms, Some(t0), "its clock runs on from its start");

        // Its work ends and Claude Code wakes it: it works again.
        let woke = now() + 5_000;
        append(&agent_transcript(&subs, "a1"), &turn(woke, "cat pass.log"));
        t.refresh(host, now());
        let r = t.get("a1").unwrap();
        assert!(r.running());
        assert!(!r.waiting(), "a turn since its notice: working");
        assert_eq!(r.started_ms, Some(t0));

        // It hands back: done.
        append(
            &parent,
            &notification_lines("a1", "completed", woke + 3_000),
        );
        t.refresh(host, now());
        let r = t.get("a1").unwrap();
        assert!(!r.running());
        assert!(!r.waiting());
        assert_eq!(r.outcome, Some(Outcome::Completed));
    }

    #[test]
    fn a_row_done_from_its_meta_waits_once_the_notice_says_so() {
        // The meta's `finished` comes a moment before the notice: Done for
        // that moment, then Running again on the same clock.
        let (config, subs, parent) = layout("disk-waiting-meta", "s1");
        let t0 = now() - 60_000;
        spawn(&subs, "a1", t0);
        let mut t = Tracker::new(Some(config));
        t.set_session("s1");
        let host = Some(t0 - 600_000);
        t.refresh(host, now());
        meta(&subs, "a1", true, "");
        t.refresh(host, now());
        assert!(!t.get("a1").unwrap().running());
        append(&parent, &waiting_lines("a1", t0 + 6000));
        t.refresh(host, now());
        let r = t.get("a1").unwrap();
        assert!(r.waiting());
        assert_eq!(r.ended_ms, None);
        assert_eq!(r.started_ms, Some(t0));
    }

    #[test]
    fn a_finished_meta_lands_it_before_its_notification() {
        let (config, subs, parent) = layout("disk-finished", "s1");
        let t0 = now() - 60_000;
        spawn(&subs, "a1", t0);
        let mut t = Tracker::new(Some(config));
        t.set_session("s1");
        let host = Some(t0 - 600_000);
        t.refresh(host, now());
        assert!(t.get("a1").unwrap().running());
        meta(&subs, "a1", true, "");
        t.refresh(host, now());
        let r = t.get("a1").unwrap();
        assert!(!r.running(), "`finished` in its meta is a landing");
        assert_eq!(r.outcome, Some(Outcome::Unknown));
        append(&parent, &notification_lines("a1", "failed", t0 + 2000));
        t.refresh(host, now());
        assert_eq!(t.get("a1").unwrap().outcome, Some(Outcome::Failed));
    }

    #[test]
    fn a_worker_killed_with_an_earlier_claude_does_not_run() {
        let (config, subs, _parent) = layout("disk-dead", "s1");
        let t0 = now() - 60_000;
        spawn(&subs, "a1", t0);
        let mut t = Tracker::new(Some(config));
        t.set_session("s1");
        // a1 is a row from when its claude ran; a2 spawns after that look.
        t.refresh(Some(t0 - 600_000), now());
        assert!(t.get("a1").unwrap().running());
        spawn(&subs, "a2", t0);
        // The conversation is resumed in a claude started after both last
        // wrote: neither lands, ever.
        let later = now() + 60_000;
        let mut fresh = Tracker::new(t.config_dir.clone());
        fresh.set_session("s1");
        fresh.refresh(Some(later), now());
        assert!(fresh.get("a1").is_none(), "not ours to invent");
        t.refresh(Some(later), now());
        let r = t.get("a1").unwrap();
        assert!(!r.running(), "a Running row of a dead claude ends");
        assert_eq!(r.outcome, Some(Outcome::Stopped));
        assert!(t.get("a2").is_none());
        // No claude known for the session: the disk says nothing.
        let mut blind = Tracker::new(t.config_dir.clone());
        blind.set_session("s1");
        blind.refresh(None, now());
        assert!(blind.is_empty());
    }

    #[test]
    fn a_worker_messaged_again_runs_again() {
        let (config, subs, parent) = layout("disk-revive", "s1");
        let t0 = now() - 600_000;
        spawn(&subs, "a1", t0);
        meta(&subs, "a1", true, "");
        append(&parent, &notification_lines("a1", "completed", t0 + 2000));
        let mut t = Tracker::new(Some(config));
        t.set_session("s1");
        let host = Some(t0 - 600_000);
        t.refresh(host, now());
        assert!(!t.get("a1").unwrap().running());
        t.refresh(host, now());
        assert!(!t.get("a1").unwrap().running(), "settled");
        // SendMessage: the meta loses `finished`, gains `revivedAt`, and a
        // new turn lands minutes after the notification.
        let woke = t0 + 300_000;
        meta(&subs, "a1", false, &format!(r#","revivedAt":{woke}"#));
        append(
            &agent_transcript(&subs, "a1"),
            &turn(woke + 3000, "git status"),
        );
        t.refresh(host, now());
        let r = t.get("a1").unwrap();
        assert!(r.running(), "revived from the disk");
        assert_eq!(r.started_ms, Some(woke), "its clock starts at the message");
        assert_eq!(r.outcome, None);
        // And it lands again.
        meta(&subs, "a1", true, &format!(r#","revivedAt":{woke}"#));
        append(&parent, &notification_lines("a1", "completed", woke + 9000));
        t.refresh(host, now());
        let r = t.get("a1").unwrap();
        assert!(!r.running());
        assert_eq!(r.ended_ms, Some(woke + 9030));
    }

    /// A transcript as Claude Code 2.1.325 writes a conversation `/clear`
    /// began: a header, the `SessionStart:clear` hook's record with no
    /// parent, and the first turn hanging off it.
    fn cleared(path: &Path, root: &str) {
        let lines = [
            serde_json::json!({"type": "permission-mode", "permissionMode": "default"}),
            serde_json::json!({"parentUuid": null, "isSidechain": false, "type": "attachment",
                "uuid": root, "attachment": {"type": "hook_success", "hookName": "SessionStart:clear"}}),
            serde_json::json!({"parentUuid": root, "isSidechain": false, "type": "user",
                "uuid": format!("{root}-1"), "message": {"role": "user", "content": "hi"}}),
        ];
        let text: String = lines.iter().map(|l| l.to_string() + "\n").collect();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn a_table_lets_go_of_another_conversations_id() {
        // Conversation A (`a`, a Done worker) and B (`b1`, re-id'd as `b2`:
        // its records copied forward), both begun by a `/clear`.
        let (config, subs, a) = layout("other-conversation", "a");
        let proj = subs.parent().and_then(Path::parent).unwrap().to_path_buf();
        let t0 = now() - 600_000;
        cleared(&a, "root-a");
        spawn(&subs, "w1", t0);
        meta(&subs, "w1", true, "");
        append(&a, &notification_lines("w1", "completed", t0 + 2000));
        cleared(&proj.join("b1.jsonl"), "root-b");
        std::fs::copy(proj.join("b1.jsonl"), proj.join("b2.jsonl")).unwrap();
        assert_eq!(conversation_root(&a).as_deref(), Some("root-a"));

        // The cut: B is not A's conversation; A's own re-id is.
        let mut t = Tracker::new(Some(config.clone()));
        t.set_session("a");
        t.refresh(Some(t0 - 600_000), now());
        assert!(t.get("w1").is_some());
        assert_eq!(t.continues("b2"), Some(false));
        std::fs::copy(&a, proj.join("a2.jsonl")).unwrap();
        assert_eq!(t.continues("a2"), Some(true));

        // A table that took B for a re-id of A (before roots were read
        // past a `/clear`'s opening record): A's id and its worker go,
        // B's own earlier id stays.
        t.set_session("b1");
        t.set_session("b2");
        assert!(t.forget_other_conversations());
        assert_eq!(t.aliases, vec!["b1".to_string()]);
        assert!(t.get("w1").is_none(), "A's worker went with its id");
        t.refresh(Some(t0 - 600_000), now());
        assert!(t.get("w1").is_none(), "and stays gone");
        assert!(!t.forget_other_conversations());

        // A compaction's boundary is not a conversation's start.
        let compacted = proj.join("c.jsonl");
        let lines = [
            serde_json::json!({"parentUuid": null, "type": "system", "subtype": "compact_boundary", "uuid": "cb"}),
            serde_json::json!({"parentUuid": "cb", "type": "user", "uuid": "u1"}),
        ];
        let text: String = lines.iter().map(|l| l.to_string() + "\n").collect();
        std::fs::write(&compacted, text).unwrap();
        assert_eq!(conversation_root(&compacted), None);
        let _ = std::fs::remove_dir_all(&config);
    }

    #[test]
    fn a_live_list_and_the_disk_make_one_row() {
        // A Claude Code that still runs the relay: both sources, one model.
        let (config, subs, _parent) = layout("disk-and-live", "s1");
        let t0 = now() - 60_000;
        spawn(&subs, "a1", t0);
        spawn(&subs, "n1", t0);
        let mut t = Tracker::new(Some(config));
        t.set_session("s1");
        let host = Some(t0 - 600_000);
        t.refresh(host, now());
        assert_eq!(t.rows().len(), 2);
        let tick = |ids: &[&str]| {
            LiveSnapshot::parse(
                &serde_json::json!({"session_id": "s1", "tasks": ids.iter().map(|id| serde_json::json!({
                    "id": id, "status": "running", "startTime": t0, "tokenCount": 5000,
                })).collect::<Vec<_>>()})
                .to_string(),
            )
        };
        // The list names a1 only (n1 a worker's own agent, say).
        t.apply_live(&tick(&["a1"]), now());
        t.refresh(host, now());
        assert_eq!(t.rows().len(), 2, "no double rows");
        assert!(t.get("a1").unwrap().running());
        assert_eq!(t.get("a1").unwrap().shown_tokens(), Some(5000));
        assert!(
            t.get("n1").unwrap().running(),
            "a row the list never named is not ended by its absence"
        );
        // a1 leaves the list: Done, as before.
        t.apply_live(&tick(&[]), now());
        assert!(!t.get("a1").unwrap().running());
        t.refresh(host, now());
        assert!(!t.get("a1").unwrap().running(), "the disk does not undo it");
        // The list holds a row Running whatever the disk's clock says.
        t.apply_live(&tick(&["n1"]), now());
        t.refresh(Some(now() + 60_000), now());
        assert!(t.get("n1").unwrap().running(), "listed just now");
    }

    #[test]
    fn finished_means_notified_after_the_last_turn() {
        let c = Completion {
            outcome: Outcome::Completed,
            at_ms: T0,
            summary: None,
            waiting: false,
        };
        assert!(is_finished(&c, Some(T0 - 5000)));
        assert!(is_finished(&c, Some(T0 + 500)), "within slack");
        assert!(!is_finished(&c, Some(T0 + 60_000)), "messaged again");
        assert!(is_finished(&c, None));
    }
}
