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
//! an estimate of that length. A grep never shows. The row turns Done when
//! the command ends: a foreground call at its `PostToolUse`, a background
//! one when its process is gone. Nothing is written into a manager's feed,
//! so no row of these is ever a chore to land.
//!
//! **Done stays** (giverny#566, Ita: "after a process runs it doesnt stay
//! as done.. i want it to stay"). A call that was shown while it ran is
//! kept as a Done row when it ends ([`Doc::done`]): its time against its
//! estimate, and how it ended as far as that is known ([`How`]). The newest
//! [`DONE_MAX`] of a session are kept, for [`BG_KEEP_MS`]; the pane shows
//! them as `management_panel.done_rows` says, like every Done row.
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

/// How many ended calls a session keeps as Done rows (giverny#566).
pub const DONE_MAX: usize = 100;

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
    /// When it ended, on a Done call ([`Doc::done`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_ms: Option<u64>,
    /// How it ended, on a Done call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub how: Option<How>,
}

/// How a call ended, as far as Giverny can tell (giverny#566).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum How {
    /// A foreground call's `PostToolUse` came: it ran to its end.
    Done,
    /// A foreground call ended with no `PostToolUse`: it failed, or was
    /// interrupted (its caller's next call, its turn's end, its timeout).
    Unheard,
    /// A background call's shell is gone; its exit is not known.
    Ended,
}

impl How {
    /// What a Done row's NOW says.
    pub fn word(self) -> &'static str {
        match self {
            How::Done => "done",
            How::Unheard => "failed or stopped",
            How::Ended => "ended",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Doc {
    #[serde(default)]
    calls: Vec<Call>,
    /// Commands held back once ([`hash`]).
    #[serde(default)]
    held: Vec<String>,
    /// Calls that ended, oldest first: Done rows (giverny#566).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    done: Vec<Call>,
}

/// Whether a call ran long enough, or was meant to, to be shown: what
/// [`row`] draws while it runs, and what is kept as Done when it ends.
fn shown(c: &Call, at: u64) -> bool {
    let long = c.eta_s.is_some_and(|s| s * 1000 >= SHOW_AFTER_MS);
    c.background || long || at.saturating_sub(c.started_ms) >= SHOW_AFTER_MS
}

impl Doc {
    /// Keep `c`, ended at `ended` as `how`, as a Done row when it was
    /// shown; the newest [`DONE_MAX`] stay, none past [`BG_KEEP_MS`].
    fn finish(&mut self, mut c: Call, ended: u64, how: How, now: u64) {
        if shown(&c, ended) {
            c.ended_ms = Some(ended.max(c.started_ms));
            c.how = Some(how);
            c.pid = None;
            c.ticks = None;
            self.done.retain(|d| d.id != c.id);
            self.done.push(c);
        }
        self.done
            .retain(|d| now.saturating_sub(d.ended_ms.unwrap_or(d.started_ms)) < BG_KEEP_MS);
        if self.done.len() > DONE_MAX {
            let extra = self.done.len() - DONE_MAX;
            self.done.drain(..extra);
        }
    }

    /// Take off the calls `gone` says, each finished as it says.
    fn end_where(&mut self, now: u64, gone: impl Fn(&Call) -> Option<(u64, How)>) -> bool {
        let mut ended = Vec::new();
        self.calls.retain(|c| match gone(c) {
            Some((at, how)) => {
                ended.push((c.clone(), at, how));
                false
            }
            None => true,
        });
        let changed = !ended.is_empty();
        for (c, at, how) in ended {
            self.finish(c, at, how, now);
        }
        changed
    }
}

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

fn read_doc(file: &Path) -> Doc {
    std::fs::read(file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn keep_doc(file: &Path, doc: &Doc) {
    if doc.calls.is_empty() && doc.held.is_empty() && doc.done.is_empty() {
        let _ = std::fs::remove_file(file);
        return;
    }
    if let Ok(v) = serde_json::to_value(doc) {
        let _ = manage::write(file, &v);
    }
}

/// Change the session's calls under its lock; `f` says whether it changed
/// anything.
fn edit(dir: &Path, session: &str, f: impl FnOnce(&mut Doc) -> bool) {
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
fn bare(cmd: &str) -> &str {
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
        doc.end_where(now, |c| {
            (!c.background
                && c.agent == p.agent
                && c.id != p.id
                && now.saturating_sub(c.started_ms) >= SEQUENTIAL_MS)
                .then_some((now, How::Unheard))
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
            ended_ms: None,
            how: None,
        });
        true
    });
    verdict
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
                let c = doc.calls.remove(i);
                doc.finish(c.clone(), now, How::Done, now);
                ended = Some(c);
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
pub fn turn_ended(dir: &Path, session: &str, agent: Option<&str>, now: u64) {
    if !path(dir, session).exists() {
        return;
    }
    edit(dir, session, |doc| {
        doc.end_where(now, |c| {
            (!c.background && c.agent.as_deref() == agent).then_some((now, How::Unheard))
        })
    });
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
    // Each call that ended, and how: `None` for one that is only dropped,
    // its end not known (a background call never found).
    let mut gone: Vec<(String, Option<(u64, How)>)> = Vec::new();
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
            gone.push((c.id.clone(), Some((ended_at(c, now), How::Ended))));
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
            let end = if !c.background {
                Some(((c.started_ms + c.timeout_ms).min(now), How::Unheard))
            } else {
                c.pid.is_some().then(|| (ended_at(c, now), How::Ended))
            };
            gone.push((c.id.clone(), end));
        }
    }
    if gone.is_empty() {
        return;
    }
    let mut times: Vec<(Option<String>, String, u64)> = Vec::new();
    edit(dir, session, |doc| {
        let before = doc.calls.len();
        let mut ended: Vec<(Call, u64, How)> = Vec::new();
        doc.calls
            .retain(|c| match gone.iter().find(|(id, _)| *id == c.id) {
                Some((_, end)) => {
                    if let Some((end, how)) = end {
                        if *how == How::Ended {
                            times.push((
                                c.cwd.clone(),
                                c.cmd.clone(),
                                end.saturating_sub(c.started_ms) / 1000,
                            ));
                        }
                        ended.push((c.clone(), *end, *how));
                    }
                    false
                }
                None => true,
            });
        for (c, end, how) in ended {
            doc.finish(c, end, how, now);
        }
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
/// once when it runs in the background or is expected to take that long;
/// and those that ended, Done (giverny#566).
pub fn rows(dir: &Path, ids: &[&str], now: u64) -> Vec<FeedRow> {
    let mut out = Vec::new();
    for id in ids {
        if !id_ok(id) {
            continue;
        }
        let doc = read_doc(&path(dir, id));
        for c in doc.calls.iter().chain(&doc.done) {
            if let Some(r) = row(c, now) {
                out.push(r);
            }
        }
    }
    out
}

/// One call's row, or `None` while it is not shown: Done once it ended
/// ([`Call::ended_ms`]).
pub fn row(c: &Call, now: u64) -> Option<FeedRow> {
    if let Some(end) = c.ended_ms {
        let mut r = base_row(c);
        r.stage = Some(Stage::Done);
        r.ended_ms = Some(end);
        r.landing = Some(c.how.unwrap_or(How::Ended).word().to_string());
        return Some(r);
    }
    if !shown(c, now) {
        return None;
    }
    if !c.background && now > c.started_ms + c.timeout_ms + GRACE_MS {
        return None;
    }
    let mut r = base_row(c);
    r.cmd = c.pid.map(|pid| crate::manage_cmd::RowCmd {
        pid,
        ticks: c.ticks,
        line: Some(first_line(&c.cmd, 200)),
        started_ms: Some(c.started_ms),
    });
    r.running_cmd = Some(first_line(bare(&c.cmd), 200));
    r.call_until_ms = Some(if c.background {
        c.started_ms.saturating_add(BG_KEEP_MS)
    } else {
        c.started_ms + c.timeout_ms + GRACE_MS
    });
    Some(r)
}

/// A call's row as it runs and as it ended alike: its id, title, clock,
/// estimate, output and command.
fn base_row(c: &Call) -> FeedRow {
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
    r.log = c.log.as_deref().map(PathBuf::from);
    r.note = Some(if c.eta_given || c.eta_s.is_none() {
        first_line(&c.cmd, 200)
    } else {
        format!("{} (estimate: its last runs)", first_line(&c.cmd, 200))
    });
    r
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
    fn a_foreground_call_shows_after_thirty_seconds_and_is_done_at_its_end() {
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
        // Done, and kept so (giverny#566).
        let r = rows(&d, &["s1"], T0 + 96_000);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].stage, Some(Stage::Done));
        assert_eq!(r[0].ended_ms, Some(T0 + 95_000));
        assert_eq!(r[0].landing.as_deref(), Some("done"));
        assert!(r[0].call);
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
        assert_eq!(r[0].stage, Some(Stage::Running));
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
        let ended: Vec<_> = doc
            .done
            .iter()
            .map(|c| (c.id.as_str(), c.how, c.ended_ms))
            .collect();
        assert_eq!(
            ended,
            [
                ("toolu_a", Some(How::Done), Some(T0 + 95_000)),
                ("toolu_b", Some(How::Unheard), Some(T0 + 110_000)),
            ]
        );
        // So does its turn's end; a quick `ls` is not kept.
        turn_ended(&d, "s1", None, T0 + 112_000);
        let doc = read_doc(&path(&d, "s1"));
        assert!(doc.calls.is_empty());
        assert_eq!(doc.done.len(), 2);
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
            .map(|r| (r.title.unwrap_or_default(), r.stage, r.landing))
            .collect();
        assert_eq!(
            left,
            [
                ("run toolu_y".into(), Some(Stage::Running), None),
                (
                    "run toolu_x".into(),
                    Some(Stage::Done),
                    Some("ended".into())
                ),
            ],
            "the shell's row is Done; the ls runs on"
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
        turn_ended(&d, "s1", None, T0 + 41_000);
        assert_eq!(
            read_doc(&path(&d, "s1")).calls.len(),
            1,
            "the session's turn is not the worker's"
        );
        turn_ended(&d, "s1", Some("a1"), T0 + 45_000);
        let doc = read_doc(&path(&d, "s1"));
        assert!(doc.calls.is_empty());
        assert_eq!(doc.done.len(), 1, "its python ran 45 s: kept Done");
        assert_eq!(doc.done[0].how, Some(How::Unheard));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Only a call that was shown is kept Done; the newest [`DONE_MAX`]
    /// stay, none past two days (giverny#566).
    #[test]
    fn done_calls_are_kept_bounded() {
        let c = |id: &str, started: u64, background: bool| Call {
            id: id.into(),
            agent: None,
            cmd: "python x.py".into(),
            title: None,
            cwd: None,
            started_ms: started,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            eta_s: None,
            eta_given: false,
            background,
            bg_id: None,
            pid: Some(7),
            ticks: Some(9),
            log: None,
            looked_ms: None,
            ended_ms: None,
            how: None,
        };
        let mut doc = Doc::default();
        doc.finish(c("quick", T0, false), T0 + 2_000, How::Done, T0 + 2_000);
        assert!(doc.done.is_empty(), "a 2 s call never showed");
        doc.finish(c("bg", T0, true), T0 + 2_000, How::Ended, T0 + 2_000);
        assert_eq!(doc.done.len(), 1, "a background one showed at once");
        assert_eq!(doc.done[0].pid, None, "no process is looked at again");
        for i in 0..DONE_MAX + 5 {
            let t = T0 + 10_000 + i as u64;
            doc.finish(c(&format!("c{i}"), t - 40_000, false), t, How::Done, t);
        }
        assert_eq!(doc.done.len(), DONE_MAX);
        assert_eq!(doc.done[0].id, "c5", "the oldest went");
        let later = T0 + BG_KEEP_MS + 20_000;
        doc.finish(c("late", later - 40_000, false), later, How::Done, later);
        assert_eq!(
            doc.done.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            ["late"],
            "none past two days"
        );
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
