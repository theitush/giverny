//! Every run of every session on the management panel, each with a time
//! estimate (giverny#562).
//!
//! Ita, after an inbar session ran two `--jobs 3` builds as plain background
//! shells and ignored two notices to move them onto a row: "i want
//! everything there also the small things", "all on the board and all with
//! a time estimate. and not only for managers". Before this, a row came only
//! from `giverny manage start/run` or a subagent: a session that never ran
//! them showed nothing, whatever it ran.
//!
//! **Recorded by the hook.** The plugin's `PreToolUse` Bash hook records
//! each call of a session in a Giverny tab — its own or a subagent's — in
//! `<feed dir>/calls/<session>.json`, and its `PostToolUse` takes a
//! foreground one off again (its time goes into [`TIMES`], the estimate of
//! the same command next time), or notes a background one's shell: its
//! task id, its output file and, from `/proc`, its pid ([`crate::bg_shells`]'s
//! look). A `giverny manage` command is never recorded: `run` keeps its own
//! row.
//!
//! **Drawn by the pane** ([`rows`]): each recorded call is a Running row of
//! the tab's session — titled with the call's description, its clock from
//! its start, its estimate as the row's ETA — once it has run
//! [`SHOW_AFTER_MS`], or at once when it runs in the background or carries
//! an estimate of that length. A grep never shows. The row goes when the
//! command does: a foreground call at its `PostToolUse`, a background one
//! when its process is gone. Nothing is written into a manager's feed, so
//! no row of these is ever a chore to land.
//!
//! **An estimate for every run** (Ita's option 1, "ask first"). A call that
//! is sure to run on — in the background, or with a timeout raised past
//! Claude Code's two minutes — and has no estimate is held back once with
//! how to give one ([`HOLD`]): a `# eta 5m` comment at the end of the
//! command. Giverny gives one itself when it can: the same command's last
//! runs in the same folder ([`estimate`]). The same command tried again
//! as it was goes through: held once, never twice. Off with
//! `management_panel.ask_run_estimates = false` (Settings → Management
//! panel), read at every call, so a change counts at once; the rows stay.
//!
//! **Ended without a word.** A foreground call whose `PostToolUse` never
//! came (it failed, or was interrupted) is taken off at its session's
//! turn's end (`Stop`, `SubagentStop` for a subagent's), at the next call of
//! the same caller, and in any case once its timeout has passed: a
//! foreground call cannot outlive its timeout, which moves it to the
//! background with a `PostToolUse` of its own.
//!
//! Giverny suggests, managers decide: nothing here stops or slows a
//! command. The hold is a hold on Giverny's own panel, given once.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::feed::{FeedRow, Stage};
use crate::manage::{self, Lock};

/// The directory under the feed dir.
pub const DIR: &str = "calls";

/// The past runs' times, per folder and command, in [`DIR`].
pub const TIMES: &str = "times.json";

/// How long a foreground call runs before its row shows.
pub const SHOW_AFTER_MS: u64 = 30_000;

/// Claude Code's Bash timeout when a call gives none: a call that asks for
/// more expects to run long.
pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;

/// A foreground call still recorded this long past its timeout has ended
/// unheard.
const GRACE_MS: u64 = 60_000;

/// A caller's next call ends its foreground calls started at least this
/// long before (calls sent together start within milliseconds).
const SEQUENTIAL_MS: u64 = 5_000;

/// A background call no process could be found for is kept this long.
const BG_KEEP_MS: u64 = 2 * 24 * 3_600_000;

/// How often a background call with no shell found is looked for again.
const LOOK_EVERY_MS: u64 = 30_000;

/// How many past times each command keeps, and how many commands.
const TIMES_EACH: usize = 5;
const TIMES_MAX: usize = 500;

/// How many held-back commands a session remembers.
const HELD_MAX: usize = 50;

/// What a held call is told: run it again with an estimate.
pub const HOLD: &str = "Giverny: every run goes on the management panel with a time \
estimate, and this one runs on ({why}) with none. Add your honest estimate as a comment \
at the end of the command, e.g. `{example} # eta 5m` (s, m or h), and run it again. Heavy \
task work (a build, a backtest, a fleet) goes through `giverny-manage run <task> -- \
<command>` instead, after `giverny-manage start <task> --eta …`, so it holds a lease.";

/// One Bash call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Call {
    /// Claude Code's `tool_use_id`.
    pub id: String,
    /// The subagent that made it; `None` for the session's own.
    #[serde(default)]
    pub agent: Option<String>,
    pub cmd: String,
    /// The call's `description`.
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    pub started_ms: u64,
    pub timeout_ms: u64,
    /// Its estimate, seconds: the caller's (`# eta`) or [`estimate`]'s.
    #[serde(default)]
    pub eta_s: Option<u64>,
    /// The estimate is the caller's own.
    #[serde(default)]
    pub eta_given: bool,
    #[serde(default)]
    pub background: bool,
    /// Its background task id (`backgroundTaskId`).
    #[serde(default)]
    pub bg_id: Option<String>,
    /// Its background shell's wrapper and start, when found.
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub ticks: Option<u64>,
    /// Where a background call's output goes.
    #[serde(default)]
    pub log: Option<String>,
    /// When `/proc` was last searched for a background call whose shell
    /// was not found: searched again only after [`LOOK_EVERY_MS`].
    #[serde(default)]
    pub looked_ms: Option<u64>,
    /// What its checks found, and whom it was told to (giverny#580,
    /// [`crate::call_checks`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub said: Vec<crate::call_checks::Said>,
    /// Its checks' current window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<crate::call_checks::Health>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Doc {
    #[serde(default)]
    pub(crate) calls: Vec<Call>,
    /// Commands held back once ([`hash`]).
    #[serde(default)]
    pub(crate) held: Vec<String>,
    /// Who last called `giverny manage run` of each task (giverny#571):
    /// what `run` stamps on its row, so the pane hangs the command under
    /// the subagent that started it.
    #[serde(default)]
    runs: Vec<RunBy>,
    /// The session was told to keep a watch going (giverny#580,
    /// [`crate::call_checks::WATCH_HINT`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) watch_hint: bool,
    /// When its calls' processes were last looked at
    /// ([`crate::call_checks`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) looked_ms: Option<u64>,
}

/// A `giverny manage run <task>` call, as the hook saw it go out
/// (giverny#571): `run` itself cannot tell a subagent's call from its
/// session's, as both run in the one Claude Code process with the same
/// environment; the hook's payload says which (`agent_id`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunBy {
    pub task: String,
    /// The subagent that called it; `None` for the session's own call.
    #[serde(default)]
    pub agent: Option<String>,
    pub at_ms: u64,
}

/// How long a [`RunBy`] is kept: a `run` queued for its lease starts long
/// after its call, but not days after.
const RUN_BY_KEEP_MS: u64 = 2 * 24 * 3_600_000;

/// How many tasks' [`RunBy`] a session keeps.
const RUN_BY_MAX: usize = 50;

/// A `PreToolUse` Bash payload, as far as this reads it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Pre {
    pub session: String,
    pub agent: Option<String>,
    pub id: String,
    pub cmd: String,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub background: bool,
    pub timeout_ms: u64,
}

/// A `PostToolUse` Bash payload, as far as this reads it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Post {
    pub session: String,
    pub agent: Option<String>,
    pub id: String,
    /// `backgroundTaskId`: the call left a shell in the background.
    pub bg_id: Option<String>,
    pub log: Option<String>,
}

#[derive(Deserialize)]
struct Payload {
    hook_event_name: Option<String>,
    tool_name: Option<String>,
    tool_use_id: Option<String>,
    session_id: Option<String>,
    agent_id: Option<String>,
    cwd: Option<String>,
    tool_input: Option<Value>,
    tool_response: Option<Value>,
}

fn id_ok(s: &str) -> bool {
    !s.is_empty() && !s.contains(['/', '\\']) && !s.starts_with('.')
}

fn parse(input: &str, event: &str) -> Option<Payload> {
    if !input.contains("\"Bash\"") || !input.contains(event) {
        return None;
    }
    let p: Payload = serde_json::from_str(input).ok()?;
    (p.hook_event_name.as_deref() == Some(event) && p.tool_name.as_deref() == Some("Bash"))
        .then_some(p)
}

/// A `PreToolUse` payload's Bash call; `None` for anything else.
pub fn pre_of(input: &str) -> Option<Pre> {
    let p = parse(input, "PreToolUse")?;
    let i = p.tool_input.unwrap_or_default();
    let session = p.session_id.filter(|s| id_ok(s))?;
    Some(Pre {
        session,
        agent: p.agent_id.filter(|a| !a.is_empty()),
        id: p.tool_use_id.filter(|s| !s.is_empty())?,
        cmd: i.get("command").and_then(Value::as_str)?.to_string(),
        title: i
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(String::from),
        cwd: p.cwd,
        background: i.get("run_in_background").and_then(Value::as_bool) == Some(true),
        timeout_ms: i
            .get("timeout")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_TIMEOUT_MS),
    })
}

/// A `PostToolUse` payload's Bash call; `None` for anything else.
pub fn post_of(input: &str) -> Option<Post> {
    let p = parse(input, "PostToolUse")?;
    let r = p.tool_response.unwrap_or_default();
    let field = |k: &str| {
        r.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(String::from)
    };
    Some(Post {
        session: p.session_id.filter(|s| id_ok(s))?,
        agent: p.agent_id.filter(|a| !a.is_empty()),
        id: p.tool_use_id.filter(|s| !s.is_empty())?,
        bg_id: field("backgroundTaskId"),
        log: field("backgroundOutputPath"),
    })
}

/// The session's calls file.
pub fn path(dir: &Path, session: &str) -> PathBuf {
    dir.join(DIR).join(format!("{session}.json"))
}

fn times_path(dir: &Path) -> PathBuf {
    dir.join(DIR).join(TIMES)
}

pub(crate) fn read_doc(file: &Path) -> Doc {
    std::fs::read(file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn keep_doc(file: &Path, doc: &Doc) {
    if doc.calls.is_empty() && doc.held.is_empty() && doc.runs.is_empty() {
        let _ = std::fs::remove_file(file);
        return;
    }
    if let Ok(v) = serde_json::to_value(doc) {
        let _ = manage::write(file, &v);
    }
}

/// Change the session's calls under its lock; `f` says whether it changed
/// anything.
pub(crate) fn edit(dir: &Path, session: &str, f: impl FnOnce(&mut Doc) -> bool) {
    let file = path(dir, session);
    let _ = std::fs::create_dir_all(dir.join(DIR));
    let Ok(_lock) = Lock::take(&file) else {
        return;
    };
    let mut doc = read_doc(&file);
    if f(&mut doc) {
        keep_doc(&file, &doc);
    }
}

/// The `# eta 5m` comment's figure, seconds: a `#` that starts a word,
/// then `eta` and a duration (`90s`, `5m`, `1h30m`, `~2m`; a bare number is
/// minutes). The last such comment counts.
pub fn eta_marker(cmd: &str) -> Option<u64> {
    marker_at(cmd).map(|(_, s)| s)
}

/// Where the marker starts, and its figure.
fn marker_at(cmd: &str) -> Option<(usize, u64)> {
    let b = cmd.as_bytes();
    let mut found = None;
    for (i, _) in cmd.match_indices('#') {
        if i > 0 && !b[i - 1].is_ascii_whitespace() {
            continue;
        }
        let rest = cmd[i + 1..].trim_start();
        let Some(rest) = rest
            .get(..3)
            .filter(|w| w.eq_ignore_ascii_case("eta"))
            .map(|_| &rest[3..])
        else {
            continue;
        };
        let rest = rest.trim_start_matches([' ', ':', '=', '\t']);
        let word: String = rest.chars().take_while(|c| !c.is_whitespace()).collect();
        if let Some(s) = manage::parse_dur(&word).filter(|s| *s > 0) {
            found = Some((i, s));
        }
    }
    found
}

/// The command as its times are kept: without its estimate comment, its
/// ends trimmed.
pub(crate) fn bare(cmd: &str) -> &str {
    match marker_at(cmd) {
        Some((i, _)) => cmd[..i].trim(),
        None => cmd.trim(),
    }
}

fn times_key(cwd: Option<&str>, cmd: &str) -> String {
    format!("{}\n{}", cwd.unwrap_or(""), bare(cmd))
}

/// A short stable name for a command: what a session's held list keeps.
fn hash(cwd: Option<&str>, cmd: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    times_key(cwd, cmd).hash(&mut h);
    format!("{:016x}", h.finish())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Times {
    /// Per [`times_key`]: the last runs' seconds, oldest first, and when
    /// the last ended.
    #[serde(default)]
    runs: HashMap<String, (Vec<u64>, u64)>,
}

/// Giverny's own estimate of a command, seconds: the median of the same
/// command's last runs in the same folder.
pub fn estimate(dir: &Path, cwd: Option<&str>, cmd: &str) -> Option<u64> {
    let t: Times = serde_json::from_slice(&std::fs::read(times_path(dir)).ok()?).ok()?;
    let (runs, _) = t.runs.get(&times_key(cwd, cmd))?;
    let mut s = runs.clone();
    s.sort_unstable();
    s.get(s.len() / 2).copied()
}

/// Keep a run's time for [`estimate`].
fn remember(dir: &Path, cwd: Option<&str>, cmd: &str, secs: u64, now: u64) {
    let file = times_path(dir);
    let _ = std::fs::create_dir_all(dir.join(DIR));
    let Ok(_lock) = Lock::take(&file) else {
        return;
    };
    let mut t: Times = std::fs::read(&file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let e = t.runs.entry(times_key(cwd, cmd)).or_default();
    e.0.push(secs);
    if e.0.len() > TIMES_EACH {
        e.0.remove(0);
    }
    e.1 = now;
    if t.runs.len() > TIMES_MAX {
        let mut by_age: Vec<(u64, String)> = t.runs.iter().map(|(k, v)| (v.1, k.clone())).collect();
        by_age.sort_unstable();
        for (_, k) in by_age.into_iter().take(t.runs.len() - TIMES_MAX) {
            t.runs.remove(&k);
        }
    }
    if let Ok(v) = serde_json::to_value(&t) {
        let _ = manage::write(&file, &v);
    }
}

/// A command `giverny manage` runs, which keeps its own row (`run`) or is
/// quick (the rest).
fn is_manage(cmd: &str) -> bool {
    let c = cmd.trim_start();
    c.contains("giverny-manage ") || c.contains("giverny manage ") || c.starts_with("giverny-eta")
}

/// Why a call is sure to run on, as [`HOLD`] says it; `None` for a call
/// that may well be quick.
fn runs_on(pre: &Pre) -> Option<String> {
    if pre.background {
        return Some("in the background".into());
    }
    (pre.timeout_ms > DEFAULT_TIMEOUT_MS)
        .then(|| format!("with a {}m timeout", pre.timeout_ms.div_ceil(60_000)))
}

/// What the `PreToolUse` hook does with a Bash call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Held back once: the reason, for the caller.
    Hold(String),
    /// Recorded (or not one to record): run it.
    Run,
}

/// A Bash call about to run: held back once when it runs on with no
/// estimate and `ask` is on, else recorded. A caller's earlier foreground
/// calls end here (it makes one call at a time, save calls sent
/// together).
pub fn pre(dir: &Path, p: &Pre, now: u64, ask: bool) -> Verdict {
    if is_manage(&p.cmd) {
        note_runs(dir, p, now);
        return Verdict::Run;
    }
    let given = eta_marker(&p.cmd);
    let eta = given.or_else(|| estimate(dir, p.cwd.as_deref(), &p.cmd));
    let held = hash(p.cwd.as_deref(), &p.cmd);
    let hold = match (ask, eta, runs_on(p)) {
        (true, None, Some(why)) => Some(why),
        _ => None,
    };
    let mut verdict = Verdict::Run;
    edit(dir, &p.session, |doc| {
        doc.calls.retain(|c| {
            c.background || c.agent != p.agent || now.saturating_sub(c.started_ms) < SEQUENTIAL_MS
        });
        if let Some(why) = &hold
            && !doc.held.contains(&held)
        {
            doc.held.push(held.clone());
            if doc.held.len() > HELD_MAX {
                doc.held.remove(0);
            }
            let example = bare(&p.cmd).lines().next().unwrap_or("").to_string();
            let example = if example.chars().count() > 60 {
                "<command>".to_string()
            } else {
                example
            };
            verdict = Verdict::Hold(HOLD.replace("{why}", why).replace("{example}", &example));
            return true;
        }
        doc.held.retain(|h| *h != held);
        doc.calls.retain(|c| c.id != p.id);
        doc.calls.push(Call {
            id: p.id.clone(),
            agent: p.agent.clone(),
            cmd: p.cmd.clone(),
            title: p.title.clone(),
            cwd: p.cwd.clone(),
            started_ms: now,
            timeout_ms: p.timeout_ms,
            eta_s: eta,
            eta_given: given.is_some(),
            background: p.background,
            bg_id: None,
            pid: None,
            ticks: None,
            log: None,
            looked_ms: None,
            said: Vec::new(),
            health: None,
        });
        true
    });
    verdict
}

/// What a call is named by in its notices and in `giverny-manage eta`
/// (giverny#580): its background shell's id, what Claude Code told its
/// caller; else the last four of its id, as its row's key ends.
pub fn handle(c: &Call) -> String {
    c.bg_id.clone().unwrap_or_else(|| short_id(&c.id))
}

fn short_id(id: &str) -> String {
    let n = id.chars().count();
    id.chars().skip(n.saturating_sub(4)).collect()
}

/// `giverny-manage eta <id> <left>` on one of the session's calls
/// (giverny#580): `id` its shell's id, its tool-use id or its row's key
/// (`$ cargo·ab12`, or its last four); `left_s` the time left from `now`.
/// Its figure becomes the time run so far plus that, its own from then on.
/// `None` when no call of the session's goes by that name: `eta` goes on
/// to the manager's task rows.
pub fn reestimate(dir: &Path, session: &str, id: &str, left_s: u64, now: u64) -> Option<String> {
    if !id_ok(session) || !path(dir, session).exists() {
        return None;
    }
    let id = id.trim();
    let mut said = None;
    edit(dir, session, |doc| {
        let Some(c) = doc.calls.iter_mut().find(|c| {
            c.bg_id.as_deref() == Some(id)
                || c.id == id
                || (id.chars().count() == 4 && short_id(&c.id) == id)
                || row(c, c.started_ms + SHOW_AFTER_MS).is_some_and(|r| r.key == id)
        }) else {
            return false;
        };
        let ran = now.saturating_sub(c.started_ms) / 1000;
        let eta = ran + left_s;
        c.eta_s = Some(eta);
        c.eta_given = true;
        said = Some(format!(
            "{}: re-estimated, ~{} left ({} in all, {} run so far)",
            handle(c),
            crate::feed::fmt_span(left_s as i64),
            crate::feed::fmt_span(eta as i64),
            crate::feed::fmt_span(ran as i64),
        ));
        true
    });
    said
}

/// Note who calls each `giverny manage run <task>` in `p` ([`RunBy`],
/// giverny#571): the caller's agent, or none for the session's own call,
/// which then stands as the latest.
fn note_runs(dir: &Path, p: &Pre, now: u64) {
    let tasks = run_keys(&p.cmd);
    if tasks.is_empty() {
        return;
    }
    edit(dir, &p.session, |doc| {
        doc.runs
            .retain(|r| !tasks.contains(&r.task) && now.saturating_sub(r.at_ms) < RUN_BY_KEEP_MS);
        doc.runs.extend(tasks.iter().map(|t| RunBy {
            task: t.clone(),
            agent: p.agent.clone(),
            at_ms: now,
        }));
        let over = doc.runs.len().saturating_sub(RUN_BY_MAX);
        doc.runs.drain(..over);
        true
    });
}

/// The subagent whose call started `task`'s `giverny manage run` in
/// `session` ([`RunBy`], giverny#571): `None` when the session ran it
/// itself, or no call of it was seen.
pub fn run_agent(dir: &Path, session: &str, task: &str) -> Option<String> {
    if !id_ok(session) {
        return None;
    }
    read_doc(&path(dir, session))
        .runs
        .into_iter()
        .find(|r| r.task == task)
        .and_then(|r| r.agent)
}

/// The tasks a command line runs `giverny manage run` of (giverny#571):
/// `giverny-manage run 870c -- python3 x.py`, `cd ~/p && FOO=1 nohup
/// giverny-manage run 870c --ram 2G -- …`, `giverny manage run t -- …`.
/// The task is the word after `run`, past any flag and its value; what
/// follows `--` is the command, never read. Quotes around a word are
/// dropped; anything subtler is not a run this finds.
pub fn run_keys(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in bare(cmd).split(['&', ';', '|', '\n', '(', ')']) {
        let words: Vec<&str> = part
            .split_whitespace()
            .map(|w| w.trim_matches(['"', '\'']))
            .collect();
        let Some(at) = words.iter().position(|w| {
            let name = w.rsplit('/').next().unwrap_or(w);
            name == "giverny-manage"
        }) else {
            // `giverny manage run …`
            if let Some(i) = words
                .windows(2)
                .position(|w| w[0].rsplit('/').next() == Some("giverny") && w[1] == "manage")
            {
                out.extend(run_task(&words[i + 2..]));
            }
            continue;
        };
        out.extend(run_task(&words[at + 1..]));
    }
    out.dedup();
    out
}

/// The task of `giverny manage`'s arguments when its verb is `run`.
fn run_task(args: &[&str]) -> Option<String> {
    let mut pos = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if *a == "--" {
            break;
        }
        if a.starts_with("--") {
            if manage::takes_value(a) {
                it.next();
            }
            continue;
        }
        pos.push(*a);
        if pos.len() == 2 {
            break;
        }
    }
    match pos.as_slice() {
        ["run", task] if !task.is_empty() => Some(task.to_string()),
        _ => None,
    }
}

/// A Bash call that has run: a foreground one comes off, its time kept; a
/// background one keeps its row, with its shell found.
pub fn post(dir: &Path, p: &Post, now: u64, look: &dyn crate::bg_shells::Probe) {
    let file = path(dir, &p.session);
    if !file.exists() {
        return;
    }
    let mut ended: Option<Call> = None;
    let mut find: Option<Call> = None;
    edit(dir, &p.session, |doc| {
        let Some(i) = doc.calls.iter().position(|c| c.id == p.id) else {
            return false;
        };
        match &p.bg_id {
            None => {
                ended = Some(doc.calls.remove(i));
            }
            Some(bg) => {
                let c = &mut doc.calls[i];
                c.background = true;
                c.bg_id = Some(bg.clone());
                c.log = p.log.clone().or(c.log.take());
                find = Some(c.clone());
            }
        }
        true
    });
    if let Some(c) = ended {
        let secs = now.saturating_sub(c.started_ms) / 1000;
        remember(dir, c.cwd.as_deref(), &c.cmd, secs, now);
    }
    // Its shell, found outside the lock: one look at `/proc`.
    if let Some(c) = find
        && let Some(bg) = c.bg_id.as_deref()
    {
        let shell = crate::bg_shells::Shell {
            id: bg.to_string(),
            agent: c.agent.clone().unwrap_or_default(),
            task: String::new(),
            cmd: c.cmd.clone(),
            started_ms: c.started_ms,
        };
        if let Some(pid) = look
            .look(&p.session, std::slice::from_ref(&shell))
            .first()
            .and_then(|f| f.pid)
        {
            let ticks = crate::manage_cmd::start_ticks(pid);
            edit(dir, &p.session, |doc| {
                let Some(c) = doc.calls.iter_mut().find(|c| c.id == p.id) else {
                    return false;
                };
                c.pid = Some(pid);
                c.ticks = ticks;
                true
            });
        }
    }
}

/// The caller's turn ended (`Stop` for the session's own, `SubagentStop`
/// for a subagent's): its foreground calls have too.
pub fn turn_ended(dir: &Path, session: &str, agent: Option<&str>) {
    if !path(dir, session).exists() {
        return;
    }
    edit(dir, session, |doc| {
        let before = doc.calls.len();
        doc.calls
            .retain(|c| c.background || c.agent.as_deref() != agent);
        doc.calls.len() != before
    });
}

/// Whether subagent `agent` of `session` has a background call still
/// recorded: one [`sweep`] has not found ended (giverny#580).
pub fn agent_running(dir: &Path, session: &str, agent: &str) -> bool {
    id_ok(session)
        && read_doc(&path(dir, session))
            .calls
            .iter()
            .any(|c| c.background && c.agent.as_deref() == Some(agent))
}

/// Background calls whose shell has ended come off, their time kept (to
/// their output's last write); foreground ones past their timeout too.
/// Cheap: a `stat` when the session has no calls.
pub fn sweep(dir: &Path, session: &str, now: u64, look: &dyn crate::bg_shells::Probe) {
    let file = path(dir, session);
    if !file.exists() {
        return;
    }
    let doc = read_doc(&file);
    let mut gone: Vec<(String, Option<u64>)> = Vec::new();
    let unknown: Vec<&Call> = doc
        .calls
        .iter()
        .filter(|c| c.background && c.pid.is_none() && c.bg_id.is_some())
        .filter(|c| {
            c.looked_ms
                .is_none_or(|l| now.saturating_sub(l) >= LOOK_EVERY_MS)
        })
        .collect();
    let shells: Vec<crate::bg_shells::Shell> = unknown
        .iter()
        .map(|c| crate::bg_shells::Shell {
            id: c.bg_id.clone().unwrap_or_default(),
            agent: c.agent.clone().unwrap_or_default(),
            task: String::new(),
            cmd: c.cmd.clone(),
            started_ms: c.started_ms,
        })
        .collect();
    let looked = if shells.is_empty() {
        Vec::new()
    } else {
        look.look(session, &shells)
    };
    let mut found: Vec<(String, Option<u32>)> = Vec::new();
    for (c, f) in unknown.iter().zip(looked) {
        if f.running == Some(false) {
            gone.push((c.id.clone(), Some(ended_at(c, now))));
        } else {
            found.push((c.id.clone(), f.pid));
        }
    }
    if !found.is_empty() {
        edit(dir, session, |doc| {
            for c in doc.calls.iter_mut() {
                if let Some((_, pid)) = found.iter().find(|(id, _)| *id == c.id) {
                    c.looked_ms = Some(now);
                    if let Some(pid) = pid {
                        c.pid = Some(*pid);
                        c.ticks = crate::manage_cmd::start_ticks(*pid);
                    }
                }
            }
            true
        });
    }
    for c in &doc.calls {
        let done = if c.background {
            match c.pid {
                Some(pid) => !crate::manage_cmd::alive(pid, c.ticks),
                None => {
                    (c.bg_id.is_none() && now > c.started_ms + c.timeout_ms + GRACE_MS)
                        || now.saturating_sub(c.started_ms) > BG_KEEP_MS
                }
            }
        } else {
            now > c.started_ms + c.timeout_ms + GRACE_MS
        };
        if done && !gone.iter().any(|(id, _)| *id == c.id) {
            let end = (c.background && c.pid.is_some()).then(|| ended_at(c, now));
            gone.push((c.id.clone(), end));
        }
    }
    if gone.is_empty() {
        return;
    }
    let mut times: Vec<(Option<String>, String, u64)> = Vec::new();
    edit(dir, session, |doc| {
        let before = doc.calls.len();
        doc.calls
            .retain(|c| match gone.iter().find(|(id, _)| *id == c.id) {
                Some((_, end)) => {
                    if let Some(end) = end {
                        times.push((
                            c.cwd.clone(),
                            c.cmd.clone(),
                            end.saturating_sub(c.started_ms) / 1000,
                        ));
                    }
                    false
                }
                None => true,
            });
        doc.calls.len() != before
    });
    for (cwd, cmd, secs) in times {
        remember(dir, cwd.as_deref(), &cmd, secs, now);
    }
}

/// When a background call ended: its output's last write, else now.
fn ended_at(c: &Call, now: u64) -> u64 {
    c.log
        .as_deref()
        .and_then(|l| crate::manage_cmd::modified_ms(Path::new(l)))
        .map_or(now, |m| m.min(now))
}

/// The pane's rows for a session's calls (any of `ids`, its id and
/// aliases): each Running, shown once it has run [`SHOW_AFTER_MS`] or at
/// once when it runs in the background or is expected to take that long.
pub fn rows(dir: &Path, ids: &[&str], now: u64) -> Vec<FeedRow> {
    let mut out = Vec::new();
    for id in ids {
        if !id_ok(id) {
            continue;
        }
        let doc = read_doc(&path(dir, id));
        for c in doc.calls {
            if let Some(r) = row(&c, now) {
                out.push(r);
            }
        }
    }
    out
}

/// One call's row, or `None` while it is not shown.
pub fn row(c: &Call, now: u64) -> Option<FeedRow> {
    let ran = now.saturating_sub(c.started_ms);
    let long = c.eta_s.is_some_and(|s| s * 1000 >= SHOW_AFTER_MS);
    if !(c.background || long || ran >= SHOW_AFTER_MS) {
        return None;
    }
    if !c.background && now > c.started_ms + c.timeout_ms + GRACE_MS {
        return None;
    }
    let title = c.title.clone().unwrap_or_else(|| first_line(&c.cmd, 80));
    let short: String =
        c.id.chars()
            .rev()
            .take(4)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
    let mut r = FeedRow {
        key: format!("$ {}·{short}", program(&c.cmd)),
        stage: Some(Stage::Running),
        call: true,
        ..FeedRow::default()
    };
    r.title = Some(title);
    r.started_ms = Some(c.started_ms);
    r.eta_s = c.eta_s;
    r.agent_id = None;
    // The subagent that made it: the pane hangs it under that agent's row
    // (giverny#571).
    r.cmd_agent = c.agent.clone();
    r.cmd = c.pid.map(|pid| crate::manage_cmd::RowCmd {
        pid,
        ticks: c.ticks,
        line: Some(first_line(&c.cmd, 200)),
        started_ms: Some(c.started_ms),
    });
    r.log = c.log.as_deref().map(PathBuf::from);
    r.running_cmd = Some(first_line(bare(&c.cmd), 200));
    r.call_until_ms = Some(if c.background {
        c.started_ms.saturating_add(BG_KEEP_MS)
    } else {
        c.started_ms + c.timeout_ms + GRACE_MS
    });
    r.note = Some(if c.eta_given || c.eta_s.is_none() {
        first_line(&c.cmd, 200)
    } else {
        format!("{} (estimate: its last runs)", first_line(&c.cmd, 200))
    });
    Some(r)
}

/// The program a command runs, as its row's id shows it: the first word of
/// its first part that is no `cd`/`export`/`source` and no `VAR=value`,
/// without its folder (`.venv/bin/python x.py` → `python`).
pub fn program(cmd: &str) -> String {
    let skip = [
        "cd", "export", "source", ".", "set", "env", "nice", "time", "timeout",
    ];
    for part in bare(cmd).split(['&', ';', '|', '\n']) {
        let words = part
            .split_whitespace()
            .filter(|w| !w.contains('=') && !w.starts_with('-'));
        let mut words =
            words.skip_while(|w| skip.contains(w) || w.chars().all(|c| c.is_ascii_digit()));
        let first = part.split_whitespace().next().unwrap_or("");
        if matches!(first, "cd" | "export" | "source" | "." | "set") {
            continue;
        }
        if let Some(w) = words.next() {
            let w = w.trim_matches(['(', ')', '{', '}', '"', '\'']);
            let name = w.rsplit('/').next().unwrap_or(w);
            if !name.is_empty() {
                return name.chars().take(12).collect();
            }
        }
    }
    "bash".into()
}

fn first_line(s: &str, max: usize) -> String {
    let l = bare(s).lines().next().unwrap_or("").trim();
    if l.chars().count() <= max {
        return l.to_string();
    }
    let mut t: String = l.chars().take(max.saturating_sub(1)).collect();
    t.push('…');
    t
}

/// `[management_panel] ask_run_estimates`, read from the `config.toml`
/// beside the feed dir (the app's own, the Windows app's for its WSL tabs,
/// whose hooks it names that dir), else Giverny's; on when absent.
pub fn ask_on(feeds: &Path) -> bool {
    let beside = feeds.parent().map(|p| p.join("config.toml"));
    let file = beside
        .filter(|p| p.is_file())
        .unwrap_or_else(giverny_core::limits::default_config_path);
    std::fs::read_to_string(file)
        .map(|t| giverny_core::config::ManagementPanelConfig::ask_run_estimates_in(&t))
        .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bg_shells::{Found, Probe, Shell};

    struct NoLook;
    impl Probe for NoLook {
        fn look(&self, _: &str, shells: &[Shell]) -> Vec<Found> {
            vec![Found::default(); shells.len()]
        }
    }

    struct Gone;
    impl Probe for Gone {
        fn look(&self, _: &str, shells: &[Shell]) -> Vec<Found> {
            vec![
                Found {
                    running: Some(false),
                    pid: None
                };
                shells.len()
            ]
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("giverny-calls-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn call(id: &str, cmd: &str, bg: bool, timeout: u64) -> Pre {
        Pre {
            session: "s1".into(),
            agent: None,
            id: id.into(),
            cmd: cmd.into(),
            title: Some(format!("run {id}")),
            cwd: Some("/w".into()),
            background: bg,
            timeout_ms: timeout,
        }
    }

    const T0: u64 = 1_800_000_000_000;

    #[test]
    fn a_row_is_named_for_its_program() {
        assert_eq!(
            program(".venv/bin/python ofer/x.py days --jobs 3 > log 2>&1"),
            "python"
        );
        assert_eq!(program("cd /home/ita/x && cargo build --release"), "cargo");
        assert_eq!(program("RUST_LOG=1 timeout 60 node a.mjs"), "node");
        assert_eq!(program("until [ -f x ]; do sleep 5; done"), "until");
        assert_eq!(program(""), "bash");
    }

    #[test]
    fn the_estimate_comment_is_read() {
        assert_eq!(eta_marker("make # eta 5m"), Some(300));
        assert_eq!(eta_marker("make #eta 90s"), Some(90));
        assert_eq!(eta_marker("make > log 2>&1 # ETA: ~1h30m"), Some(5400));
        assert_eq!(
            eta_marker("make # eta 2"),
            Some(120),
            "a bare number is minutes"
        );
        assert_eq!(eta_marker("echo a#eta 5m"), None, "a # inside a word");
        assert_eq!(eta_marker("make # eta soon"), None);
        assert_eq!(eta_marker("make"), None);
        assert_eq!(bare("make -j4  # eta 5m"), "make -j4");
    }

    #[test]
    fn a_long_run_with_no_estimate_is_held_once_then_runs() {
        let d = scratch("hold");
        let p = call(
            "toolu_01",
            "cargo build --release",
            true,
            DEFAULT_TIMEOUT_MS,
        );
        let Verdict::Hold(why) = pre(&d, &p, T0, true) else {
            panic!("held")
        };
        assert!(why.contains("in the background"), "{why}");
        assert!(why.contains("cargo build --release # eta 5m"), "{why}");
        assert!(
            rows(&d, &["s1"], T0 + 1).is_empty(),
            "a held call has no row"
        );
        // The same command again: through, and on the panel at once.
        assert_eq!(
            pre(
                &d,
                &call(
                    "toolu_02",
                    "cargo build --release",
                    true,
                    DEFAULT_TIMEOUT_MS
                ),
                T0 + 5,
                true
            ),
            Verdict::Run
        );
        let r = rows(&d, &["s1"], T0 + 6);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].title.as_deref(), Some("run toolu_02"));
        assert_eq!(r[0].eta_s, None);
        // A raised timeout runs on too; with an estimate, nothing is held.
        assert!(
            matches!(pre(&d, &call("toolu_03", "pytest", false, 600_000), T0, true), Verdict::Hold(w) if w.contains("10m timeout"))
        );
        assert_eq!(
            pre(
                &d,
                &call("toolu_04", "pytest # eta 4m", false, 600_000),
                T0,
                true
            ),
            Verdict::Run
        );
        // Off: nothing is held.
        assert_eq!(
            pre(
                &d,
                &call("toolu_05", "make all", true, DEFAULT_TIMEOUT_MS),
                T0,
                false
            ),
            Verdict::Run
        );
        // A quick-looking call is never held, a manage command never recorded.
        assert_eq!(
            pre(
                &d,
                &call("toolu_06", "grep -r x .", false, DEFAULT_TIMEOUT_MS),
                T0,
                true
            ),
            Verdict::Run
        );
        assert_eq!(
            pre(
                &d,
                &call(
                    "toolu_07",
                    "giverny-manage run t -- make",
                    true,
                    DEFAULT_TIMEOUT_MS
                ),
                T0,
                true
            ),
            Verdict::Run
        );
        let doc = read_doc(&path(&d, "s1"));
        assert!(!doc.calls.iter().any(|c| c.id == "toolu_07"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_foreground_call_shows_after_thirty_seconds_and_goes_at_its_end() {
        let d = scratch("fg");
        assert_eq!(
            pre(
                &d,
                &call("toolu_a", "python sim.py", false, DEFAULT_TIMEOUT_MS),
                T0,
                true
            ),
            Verdict::Run
        );
        assert!(rows(&d, &["s1"], T0 + 29_000).is_empty());
        let r = rows(&d, &["s1"], T0 + 31_000);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].stage, Some(Stage::Running));
        assert!(r[0].call);
        post(
            &d,
            &Post {
                session: "s1".into(),
                id: "toolu_a".into(),
                ..Post::default()
            },
            T0 + 95_000,
            &NoLook,
        );
        assert!(rows(&d, &["s1"], T0 + 96_000).is_empty());
        assert!(!path(&d, "s1").exists(), "an empty file goes");
        // Its time is the next run's estimate, which shows it at once.
        assert_eq!(
            estimate(&d, Some("/w"), "python sim.py  # eta 3m"),
            Some(95)
        );
        assert_eq!(
            pre(
                &d,
                &call("toolu_b", "python sim.py", false, DEFAULT_TIMEOUT_MS),
                T0 + 100_000,
                true
            ),
            Verdict::Run
        );
        let r = rows(&d, &["s1"], T0 + 100_001);
        assert_eq!(r[0].eta_s, Some(95));
        // The caller's next call ends it, should no PostToolUse come.
        pre(
            &d,
            &call("toolu_c", "ls", false, DEFAULT_TIMEOUT_MS),
            T0 + 110_000,
            true,
        );
        let doc = read_doc(&path(&d, "s1"));
        assert_eq!(
            doc.calls.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            ["toolu_c"]
        );
        // So does its turn's end.
        turn_ended(&d, "s1", None);
        assert!(!path(&d, "s1").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_background_call_stays_until_its_shell_ends() {
        let d = scratch("bg");
        pre(
            &d,
            &call("toolu_x", "make # eta 20m", true, DEFAULT_TIMEOUT_MS),
            T0,
            true,
        );
        post(
            &d,
            &Post {
                session: "s1".into(),
                id: "toolu_x".into(),
                bg_id: Some("b1".into()),
                log: Some("/tmp/x.output".into()),
                ..Post::default()
            },
            T0 + 1_000,
            &NoLook,
        );
        // Another caller's call leaves it be; its own next call too.
        pre(
            &d,
            &call("toolu_y", "ls", false, DEFAULT_TIMEOUT_MS),
            T0 + 60_000,
            true,
        );
        let r = rows(&d, &["s1"], T0 + 61_000);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].eta_s, Some(1200));
        assert_eq!(r[0].log.as_deref(), Some(Path::new("/tmp/x.output")));
        sweep(&d, "s1", T0 + 70_000, &NoLook);
        assert_eq!(rows(&d, &["s1"], T0 + 71_000).len(), 1, "not known gone");
        // Not looked for again within 30 s; then found gone.
        sweep(&d, "s1", T0 + 80_000, &Gone);
        assert_eq!(rows(&d, &["s1"], T0 + 81_000).len(), 1);
        sweep(&d, "s1", T0 + 101_000, &Gone);
        let left: Vec<_> = rows(&d, &["s1"], T0 + 102_000)
            .into_iter()
            .filter_map(|r| r.title)
            .collect();
        assert_eq!(
            left,
            ["run toolu_y"],
            "the shell's row went; the ls runs on"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_subagents_calls_are_its_own() {
        let d = scratch("agent");
        let mut w = call("toolu_w", "python long.py", false, DEFAULT_TIMEOUT_MS);
        w.agent = Some("a1".into());
        pre(&d, &w, T0, true);
        // The session's own next call does not end the worker's.
        pre(
            &d,
            &call("toolu_s", "ls", false, DEFAULT_TIMEOUT_MS),
            T0 + 40_000,
            true,
        );
        assert_eq!(rows(&d, &["s1"], T0 + 41_000).len(), 1);
        turn_ended(&d, "s1", None);
        assert_eq!(
            read_doc(&path(&d, "s1")).calls.len(),
            1,
            "the session's turn is not the worker's"
        );
        turn_ended(&d, "s1", Some("a1"));
        assert!(!path(&d, "s1").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// giverny#571: the task of a `giverny manage run` call is read past
    /// its setup, its flags and their values; the command after `--` never
    /// counts.
    #[test]
    fn a_runs_task_is_read_off_its_call() {
        let cases: [(&str, &[&str]); 9] = [
            ("giverny-manage run 870c -- python3 x.py", &["870c"]),
            (
                "cd /p && R=/m; FARMERS_R=$R nohup giverny-manage run 870c --ram 2G -- \
                 python3 b.py fetch > $R/l.log 2>&1 &",
                &["870c"],
            ),
            ("giverny-manage --ram 2G run t1 -- make # eta 5m", &["t1"]),
            (
                "/home/u/.local/bin/giverny-manage run 'g#571' -- ls",
                &["g#571"],
            ),
            ("giverny manage run t2 -- cargo build", &["t2"]),
            (
                "giverny-manage run a -- x; giverny-manage run b -- y | tail",
                &["a", "b"],
            ),
            ("giverny-manage start 870c --eta 30m", &[]),
            ("giverny-manage eta run 5m", &[]),
            ("echo giverny-manage run -- run x", &[]),
        ];
        for (cmd, want) in cases {
            assert_eq!(run_keys(cmd), want, "{cmd}");
        }
    }

    /// giverny#571: the hook notes who calls `run` of a task — a subagent,
    /// or the session itself — and `run` reads the latest.
    #[test]
    fn a_runs_caller_is_noted_for_its_row() {
        let d = scratch("runby");
        let mut a = call(
            "toolu_a",
            "giverny-manage run 870c -- python3 x.py",
            false,
            1,
        );
        a.agent = Some("a1".into());
        assert_eq!(pre(&d, &a, T0, true), Verdict::Run);
        assert_eq!(run_agent(&d, "s1", "870c").as_deref(), Some("a1"));
        assert_eq!(run_agent(&d, "s1", "870"), None, "another task");
        assert!(
            rows(&d, &["s1"], T0 + 60_000).is_empty(),
            "no row of its own"
        );
        // The session's own call of it later: its own.
        let own = call("toolu_b", "giverny-manage run 870c -- ls", false, 1);
        pre(&d, &own, T0 + 1_000, true);
        assert_eq!(run_agent(&d, "s1", "870c"), None);
        // A subagent's again; another task's note stays.
        let mut b = call("toolu_c", "giverny-manage run 870b -- ls", false, 1);
        b.agent = Some("a2".into());
        pre(&d, &b, T0 + 2_000, true);
        pre(&d, &a, T0 + 3_000, true);
        assert_eq!(run_agent(&d, "s1", "870b").as_deref(), Some("a2"));
        assert_eq!(run_agent(&d, "s1", "870c").as_deref(), Some("a1"));
        // Two days on, a stale note goes at the next one.
        pre(&d, &b, T0 + RUN_BY_KEEP_MS + 5_000, true);
        assert_eq!(run_agent(&d, "s1", "870c"), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// giverny#571: a subagent's call row names it, for the pane to hang the
    /// row under it.
    #[test]
    fn a_subagents_call_row_names_it() {
        let d = scratch("callagent");
        let mut w = call("toolu_w", "python long.py", true, DEFAULT_TIMEOUT_MS);
        w.agent = Some("a1".into());
        pre(&d, &w, T0, false);
        pre(
            &d,
            &call("toolu_s", "make", true, DEFAULT_TIMEOUT_MS),
            T0,
            false,
        );
        let mut by: Vec<_> = rows(&d, &["s1"], T0 + 1_000)
            .into_iter()
            .map(|r| r.cmd_agent)
            .collect();
        by.sort();
        assert_eq!(by, [None, Some("a1".to_string())]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_setting_is_read_beside_the_feeds() {
        let d = scratch("setting");
        let feeds = d.join("feeds");
        std::fs::create_dir_all(&feeds).unwrap();
        std::fs::write(
            d.join("config.toml"),
            "[management_panel]\nask_run_estimates = false\n",
        )
        .unwrap();
        assert!(!ask_on(&feeds));
        std::fs::write(
            d.join("config.toml"),
            "[management_panel]\ndone_rows = \"all\"\n",
        )
        .unwrap();
        assert!(ask_on(&feeds));
        let _ = std::fs::remove_dir_all(&d);
    }
}
