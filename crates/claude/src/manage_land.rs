//! Landing is a hook (giverny#580): a task lands itself when its work ends,
//! and the session that spawned the work is told to check it.
//!
//! **A manager's task.** When the worker holding a Running row ends its
//! turn (its `SubagentStop`, let through: [`worker_stopped`]) and nothing
//! else of the task still runs — no `giverny-manage run` command of it, no
//! background shell of its worker, no command `start --cmd` tied it to —
//! the row lands **Done** at that instant, as `giverny-manage land` lands
//! it: its measured time into the history (gut and settled figures
//! included), its lease given back, the Next up rows planned `--after` it
//! free to start. A worker that ended its turn with shells of its own
//! still running is asleep on them, not done: Claude Code wakes it when
//! they end, and its next end lands the row. One that ended while
//! something else of the task still runs (a `run` its manager started) has
//! its row stamped `worker_ended`, and the row lands when that stops. A row
//! with no worker, tied to a `--cmd` or `run` command, lands when that
//! command ends ([`after_run`], [`sweep`]).
//!
//! **What does not land.** A row its manager paused — a killed row is
//! paused too (giverny#489): Giverny, WSL or the session went off, and its
//! worker never finished — or held; a landed one. A worker woken again
//! (its next tool call) is no longer ended: its stamp goes
//! ([`woke`]).
//!
//! **A missed stop.** Should a worker's `SubagentStop` never come (one
//! stopped with TaskStop, its session ended: not known to fire it), the
//! app, which sees Claude Code's own word that the worker finished, keeps a
//! `land` chore for its Running row three minutes on; the hook takes it on
//! the manager's next call or its watch and lands the row the same way, at
//! the worker's end ([`deliver`]). Done there rather than in the app: the
//! Windows app has no `/proc` to tell what of the task still runs.
//!
//! **More work under it.** A `run` or `start --cmd` of a row that landed
//! itself puts it back in Running, the time it sat landed left out, and
//! takes back its notice if unread ([`manage::reopen_auto`], [`retract`]);
//! one landed by hand is left alone.
//!
//! **The spawning session is told**, once: the notice waits in
//! `<feed dir>/landed/<session>.json` for its next own tool call or prompt
//! ([`deliver`]), or its `giverny-manage watch`, which ends on it and so
//! wakes an idle manager. It says the task is done, its time against its
//! estimate, to read the report and diff and run the tests, and the one
//! command that says otherwise: `land <task> --outcome Blocked --note …`
//! or `--review …`, which on a landed row changes only its outcome
//! ([`crate::manage`]).
//!
//! **A plain session's subagent** (no row: its estimate is an agent ETA,
//! [`crate::agent_eta`]) gets the same at its end ([`plain_stopped`]): its
//! first and last estimate against its measured working time go into the
//! history the estimates learn from, keyed `agent-<id>`, of the session's
//! repo and of the kind its description's type word gives (`BUG:` …), else
//! `agent` — so a plain session's helpers are a kind of their own beside a
//! manager's issue work, and count with it only at the repo and machine
//! levels. Its spawner is told it is done. Read-only helpers (Explore,
//! Plan, claude-code-guide, statusline-setup) are skipped, as
//! [`crate::manage_hint`] skips them; so is a subagent no one estimated.
//!
//! **Giverny suggests, managers decide.** Landing is Giverny's own
//! bookkeeping; it stops, kills and messages nothing.
//!
//! **Cheap.** A `SubagentStop` reads the session's feed; a dispatcher's
//! call `stat`s two files unless a row waits on a command of its own
//! (`<feed dir>/landing/<session>` is there while one does), when the feed
//! is read and each such row's command looked at.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::leftovers::Stop;
use crate::manage::{self, Cmd, Flags, Lock};
use crate::{agent_eta, feed, manage_history, sleeps};

/// The notices waiting for their session, under the feed directory.
pub const NOTICES_DIR: &str = "landed";

/// The markers of sessions with a row waiting on a command, under the feed
/// directory.
pub const PENDING_DIR: &str = "landing";

/// Subagent types that only read: their end is no work to check.
pub const READ_ONLY_TYPES: &[&str] = &["Explore", "Plan", "claude-code-guide", "statusline-setup"];

/// The row field a worker's end leaves while something else of its task
/// still runs.
const ENDED: &str = "worker_ended";

fn safe(session: &str) -> bool {
    !session.is_empty()
        && session
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// `<feed dir>/landed/<session>.json`: the notices `session` has not read.
pub fn notices_path(feed_dir: &Path, session: &str) -> PathBuf {
    feed_dir.join(NOTICES_DIR).join(format!("{session}.json"))
}

/// `<feed dir>/landing/<session>`: there while a row of `session` waits on
/// a command of its own to land.
pub fn pending_path(feed_dir: &Path, session: &str) -> PathBuf {
    feed_dir.join(PENDING_DIR).join(session)
}

/// A row of `session` now waits on a command to land: [`sweep`] looks.
pub fn mark_pending(feed_dir: &Path, session: &str) {
    if !safe(session) {
        return;
    }
    let p = pending_path(feed_dir, session);
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(p, b"");
}

/// Whether a row of `session` waits on a command to land.
pub fn is_pending(feed_dir: &Path, session: &str) -> bool {
    safe(session) && pending_path(feed_dir, session).exists()
}

/// A subagent's `SubagentStop`, let through: its turn has ended. The
/// manager rows it holds land if nothing else of them runs; a subagent
/// that holds none is a plain one ([`plain_stopped`]).
pub fn worker_stopped(feed_dir: &Path, stop: &Stop, now: u64) {
    if !safe(&stop.session) {
        return;
    }
    match held_rows(feed_dir, stop) {
        Some(keys) if !keys.is_empty() => {
            for key in keys {
                ended(feed_dir, &stop.session, &key, &stop.agent_id, now);
            }
        }
        _ => plain_stopped(feed_dir, stop, now),
    }
}

/// The Running rows, not paused, that worker `stop.agent_id` holds as its
/// current task in its session's feed; `None` with no feed of this
/// writer's. A row started for it before its id was known is stamped with
/// it first, as its first tool call would have.
fn held_rows(feed_dir: &Path, stop: &Stop) -> Option<Vec<String>> {
    let file = manage::file_for(feed_dir, &stop.session);
    std::fs::metadata(&file).ok()?;
    let _lock = Lock::take(&file).ok()?;
    let mut doc = manage::read_doc(feed_dir, &stop.session)?;
    let desc = stop.description.as_deref();
    if crate::manage_nudge::stamp_agent(&mut doc, &stop.agent_id, desc) {
        manage::write(&file, &doc).ok()?;
    }
    Some(
        rows(&doc)
            .filter(|r| r.get("agent_id").and_then(Value::as_str) == Some(&stop.agent_id))
            .filter(|r| under_way(r))
            .filter_map(|r| r.get("key").and_then(Value::as_str))
            .filter(|k| manage::current_worker(&doc, k).as_deref() == Some(&stop.agent_id))
            .map(String::from)
            .collect(),
    )
}

fn rows(doc: &Value) -> impl Iterator<Item = &Map<String, Value>> {
    doc.get("rows")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
}

fn row<'a>(doc: &'a Value, key: &str) -> Option<&'a Map<String, Value>> {
    rows(doc).find(|r| r.get("key").and_then(Value::as_str) == Some(key))
}

/// Running, and not set aside: not paused (nor so killed), not held.
fn under_way(r: &Map<String, Value>) -> bool {
    manage::stage_of(r) == Some(feed::Stage::Running)
        && !r.contains_key("paused_since")
        && !r.contains_key("killed")
        && !r.contains_key("held")
}

/// Worker `agent` of row `key` has ended its turn: the row lands now when
/// nothing else of it runs; with shells of its own still running it is
/// asleep, and its next end lands it; else it lands when what runs ends.
fn ended(feed_dir: &Path, session: &str, key: &str, agent: &str, now: u64) {
    let Some(doc) = manage::read_doc(feed_dir, session) else {
        return;
    };
    let still = manage::still_runs_but_worker(feed_dir, session, key, &doc, now);
    if still.is_empty() {
        land(feed_dir, session, key, now);
        return;
    }
    let asleep = still.shells.iter().any(|l| l.shell.agent == agent);
    stamp_ended(feed_dir, session, key, (!asleep).then_some(now));
    if !asleep {
        mark_pending(feed_dir, session);
    }
}

/// Set (`Some`) or clear row `key`'s worker-ended stamp.
fn stamp_ended(feed_dir: &Path, session: &str, key: &str, at: Option<u64>) {
    let file = manage::file_for(feed_dir, session);
    let Ok(_lock) = Lock::take(&file) else { return };
    let Some(mut doc) = manage::read_doc(feed_dir, session) else {
        return;
    };
    let Some(r) = doc
        .get_mut("rows")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object_mut)
        .find(|r| r.get("key").and_then(Value::as_str) == Some(key))
    else {
        return;
    };
    let changed = match at {
        Some(t) => r.insert(ENDED.into(), json!(manage::stamp(t))).is_none(),
        None => r.remove(ENDED).is_some(),
    };
    if changed {
        let _ = manage::write(&file, &doc);
    }
}

/// A worker's tool call, on `doc` under its feed's lock: the rows it had
/// ended on are its again, no longer waiting to land. True when one was.
pub fn woke(doc: &mut Value, agent: &str) -> bool {
    let mut changed = false;
    for r in doc
        .get_mut("rows")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object_mut)
    {
        if r.get("agent_id").and_then(Value::as_str) == Some(agent) {
            changed |= r.remove(ENDED).is_some();
        }
    }
    changed
}

/// Land row `key` Done, as `giverny-manage land` does, and queue its
/// notice. False when it did not land (something of it runs, it is not
/// under way, the feed is another's).
fn land(feed_dir: &Path, session: &str, key: &str, now: u64) -> bool {
    let flags = Flags {
        auto_land: true,
        ..Flags::default()
    };
    if manage::run_in(feed_dir, session, &Cmd::Land(key.to_string()), &flags, now).is_err() {
        return false;
    }
    if let Some(line) = manager_notice(feed_dir, session, key) {
        push(feed_dir, session, Some(key), line);
    }
    true
}

/// A `run` command of `task` ended: its row lands when it has no worker
/// (or its worker has ended) and nothing else of it runs.
pub fn after_run(feed_dir: &Path, session: &str, task: &str, now: u64) {
    if !safe(session) {
        return;
    }
    let Some(doc) = manage::read_doc(feed_dir, session) else {
        return;
    };
    if row(&doc, task).is_some_and(|r| landable(r, &doc)) {
        let still = manage::still_runs_but_worker(feed_dir, session, task, &doc, now);
        if still.is_empty() {
            land(feed_dir, session, task, now);
        }
    }
}

/// Whether row `r` of `doc` lands once nothing of it runs: under way, and
/// its worker ended, or with no worker at all (none stamped, none whose
/// spawn names it) and a command of its own — `--cmd`, or a `run` that
/// has ended (its `usage`).
fn landable(r: &Map<String, Value>, doc: &Value) -> bool {
    if !under_way(r) {
        return false;
    }
    if r.contains_key(ENDED) {
        return true;
    }
    if !(r.contains_key("cmd") || r.contains_key("usage")) {
        return false;
    }
    let key = r.get("key").and_then(Value::as_str).unwrap_or("");
    let spawned = manage::with_spawns(doc, None);
    row(&spawned, key).is_some_and(|r| !r.contains_key("agent_id"))
}

/// On a dispatcher's call and its watch: each row waiting on a command of
/// its own lands once that has ended. A `stat` when none waits.
pub fn sweep(feed_dir: &Path, session: &str, now: u64) {
    if !is_pending(feed_dir, session) {
        return;
    }
    let Some(doc) = manage::read_doc(feed_dir, session) else {
        let _ = std::fs::remove_file(pending_path(feed_dir, session));
        return;
    };
    let waiting: Vec<String> = rows(&doc)
        .filter(|r| landable(r, &doc))
        .filter_map(|r| r.get("key").and_then(Value::as_str).map(String::from))
        .collect();
    let mut left = false;
    for key in waiting {
        let still = manage::still_runs_but_worker(feed_dir, session, &key, &doc, now);
        left |= !(still.is_empty() && land(feed_dir, session, &key, now));
    }
    // A row with a --cmd still running waits; one paused keeps its mark
    // for when it runs again.
    let kept = left
        || rows(&doc).any(|r| {
            manage::stage_of(r) == Some(feed::Stage::Running)
                && (r.contains_key("cmd") || r.contains_key(ENDED))
                && !under_way(r)
        });
    if !kept {
        let _ = std::fs::remove_file(pending_path(feed_dir, session));
    }
}

/// The spawning session's notices, once each, on its own call or prompt
/// or its watch, after a [`sweep`]. A `stat` or two when there are none.
pub fn deliver(feed_dir: &Path, session: &str, now: u64) -> Option<String> {
    if !safe(session) {
        return None;
    }
    sweep(feed_dir, session, now);
    for (key, ended_ms) in crate::manage_chores::take_land(feed_dir, session, now) {
        missed_stop(feed_dir, session, &key, ended_ms, now);
    }
    take(feed_dir, session)
}

/// The fallback for a `SubagentStop` that never came (giverny#580): the app
/// saw row `key`'s worker finished at `ended_ms`, three minutes or more
/// ago, with nothing of it running and no landing ([`crate::manage_chores::Kind::Land`]).
/// It lands as at that end, stamped then: now when nothing of it runs,
/// else when what runs ends; with shells of the worker's own running, at
/// its next end. The same notice goes to its manager.
fn missed_stop(feed_dir: &Path, session: &str, key: &str, ended_ms: u64, now: u64) {
    let Some(doc) = manage::read_doc(feed_dir, session) else {
        return;
    };
    let Some(r) = row(&doc, key).filter(|r| under_way(r)) else {
        return;
    };
    let at = ended_ms
        .max(manage::ms_of(r, "started").unwrap_or(0))
        .min(now);
    let still = manage::still_runs_but_worker(feed_dir, session, key, &doc, now);
    if still.is_empty() {
        land(feed_dir, session, key, at);
        return;
    }
    let agent = r.get("agent_id").and_then(Value::as_str);
    if !still
        .shells
        .iter()
        .any(|l| Some(l.shell.agent.as_str()) == agent)
    {
        stamp_ended(feed_dir, session, key, Some(at));
        mark_pending(feed_dir, session);
    }
}

/// One notice waiting: the row it is of (none for a plain subagent's),
/// and its line.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Notice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<String>,
    line: String,
}

fn read_notices(path: &Path) -> Vec<Notice> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// The notices waiting, taken.
fn take(feed_dir: &Path, session: &str) -> Option<String> {
    let path = notices_path(feed_dir, session);
    std::fs::metadata(&path).ok()?;
    let _lock = Lock::take(&path).ok()?;
    let lines: Vec<String> = read_notices(&path).into_iter().map(|n| n.line).collect();
    let _ = std::fs::remove_file(&path);
    (!lines.is_empty()).then(|| lines.join("\n\n"))
}

/// Row `key` is Running again ([`manage::reopen_auto`]): its landing's
/// notice, not read yet, goes.
pub fn retract(feed_dir: &Path, session: &str, key: &str) {
    let path = notices_path(feed_dir, session);
    if std::fs::metadata(&path).is_err() {
        return;
    }
    let Ok(_lock) = Lock::take(&path) else { return };
    let mut all = read_notices(&path);
    let before = all.len();
    all.retain(|n| n.key.as_deref() != Some(key));
    if all.len() == before {
        return;
    }
    if all.is_empty() {
        let _ = std::fs::remove_file(&path);
    } else {
        let _ = manage::write(&path, &json!(all));
    }
}

/// Whether notices wait for `session`.
pub fn has_notices(feed_dir: &Path, session: &str) -> bool {
    safe(session) && notices_path(feed_dir, session).exists()
}

/// Queue `line` for `session`, of row `key` when it is a row's.
fn push(feed_dir: &Path, session: &str, key: Option<&str>, line: String) {
    let path = notices_path(feed_dir, session);
    if let Some(d) = path.parent()
        && std::fs::create_dir_all(d).is_err()
    {
        return;
    }
    let Ok(_lock) = Lock::take(&path) else { return };
    let mut all = read_notices(&path);
    all.push(Notice {
        key: key.map(String::from),
        line,
    });
    let _ = manage::write(&path, &json!(all));
}

fn span(s: u64) -> String {
    feed::fmt_span(s as i64)
}

/// `23m, est. 20m`, `23m, est. 20m then 30m`, `23m, no estimate`.
fn against(work_s: u64, first: Option<u64>, last: Option<u64>) -> String {
    let est = match (first.filter(|e| *e > 0), last.filter(|e| *e > 0)) {
        (Some(f), Some(l)) if f != l => format!("est. {} then {}", span(f), span(l)),
        (Some(e), _) | (None, Some(e)) => format!("est. {}", span(e)),
        (None, None) => "no estimate".to_string(),
    };
    format!("{}, {est}", span(work_s))
}

/// What the manager reads when row `key` has landed itself: done, its time
/// against its estimate, what to check, and the command that says it is
/// not done; and the Next up rows it freed.
fn manager_notice(feed_dir: &Path, session: &str, key: &str) -> Option<String> {
    let doc = manage::read_doc(feed_dir, session)?;
    let r = row(&doc, key)?;
    let rec = manage::record_of(r, session, &sleeps::load(feed_dir))?;
    let time = against(rec.work_s, rec.eta_s, rec.eta_final_s);
    let otherwise = format!(
        "If it is not done: `giverny-manage land {key} --outcome Blocked --note \"…\"`, or \
         `--review \"<who> — <what> — <where>\"` for a person's eye."
    );
    let mut out = if r.contains_key("agent_id") {
        format!(
            "Giverny: `{key}` is done ({time}) and has landed: its worker ended with nothing of \
             it running. Read its report and diff, run the tests. {otherwise}"
        )
    } else {
        format!(
            "Giverny: `{key}`'s command ended, so it has landed ({time}): check its output. \
             {otherwise}"
        )
    };
    let freed: Vec<String> = rows(&doc)
        .filter(|p| manage::stage_of(p) == Some(feed::Stage::Planned))
        .filter(|p| p.get("after").and_then(Value::as_str) == Some(key))
        .filter_map(|p| p.get("key").and_then(Value::as_str))
        .map(|k| format!("`{k}`"))
        .collect();
    if !freed.is_empty() {
        out.push_str(&format!(
            " {} waited on it and can start now.",
            freed.join(", ")
        ));
    }
    Some(out)
}

/// A plain subagent's end (no manager row holds it): its estimate against
/// its working time into the history, once, and its spawner told — unless
/// it only read (its type), no one estimated it, or it is asleep on
/// commands of its own (Claude Code wakes it when they end, and that end
/// counts).
pub fn plain_stopped(feed_dir: &Path, stop: &Stop, now: u64) {
    let agent = stop.agent_id.as_str();
    let meta = stop
        .transcript
        .as_deref()
        .and_then(Path::parent)
        .map(|d| crate::subagents::read_meta(d, agent))
        .unwrap_or_default();
    if meta
        .agent_type
        .as_deref()
        .is_some_and(|t| READ_ONLY_TYPES.contains(&t))
    {
        return;
    }
    if !stop.commands.is_empty()
        && stop
            .transcript
            .as_deref()
            .is_some_and(|t| !crate::leftovers::owned(t, &stop.commands).is_empty())
    {
        return;
    }
    let Some(eta) = take_eta(feed_dir, &stop.session, agent, now) else {
        return;
    };
    let start = stop
        .transcript
        .as_deref()
        .and_then(crate::worker_log::first_written_ms)
        .unwrap_or(eta.first_at_ms)
        .min(now);
    let first = agent_eta::Eta {
        left_s: eta.first_left_s,
        at_ms: eta.first_at_ms,
        ..eta
    }
    .total_s(start);
    let last = eta.total_s(start);
    let wall_s = now.saturating_sub(start) / 1000;
    let slept_s = sleeps::slept_ms(&sleeps::load(feed_dir), start, now) / 1000;
    let work_s = wall_s.saturating_sub(slept_s);
    let desc = stop.description.clone().or(meta.description);
    let cwd = stop
        .cwd
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    let rec = manage_history::Record {
        key: format!("agent-{agent}"),
        kind: Some(
            desc.as_deref()
                .and_then(manage_history::kind_of)
                .unwrap_or_else(|| "agent".to_string()),
        ),
        title: desc.clone(),
        repo: manage_history::repo_of("", &cwd),
        session: Some(stop.session.clone()),
        estimate_s: Some(first),
        gut_s: Some(first),
        eta_s: Some(first),
        eta_final_s: Some(last),
        wall_s,
        slept_s,
        work_s,
        started: Some(manage::stamp(start)),
        ended: Some(manage::stamp(now)),
        outcome: Some("Done".to_string()),
        ..Default::default()
    };
    if let Some(h) = manage_history::path(feed_dir)
        && let Err(e) = manage_history::append(&h, &rec)
    {
        eprintln!("giverny hook: {}: {e}", h.display());
    }
    let what = desc
        .map(|d| format!("\"{}\"", d.trim().replace(['"', '`'], "'")))
        .unwrap_or_else(|| "your subagent".to_string());
    push(
        feed_dir,
        &stop.session,
        None,
        format!(
            "Giverny: {what} ({agent}) is done ({}): read its report and diff, run the tests.",
            against(work_s, Some(first), Some(last))
        ),
    );
}

/// `agent`'s estimate in `session`'s agent-ETA file, marked done there so
/// its end is counted once; `None` with no estimate, or counted already.
fn take_eta(feed_dir: &Path, session: &str, agent: &str, now: u64) -> Option<agent_eta::Eta> {
    let file = agent_eta::find(feed_dir, session)?;
    let _lock = Lock::take(&file).ok()?;
    let mut doc: Value = serde_json::from_slice(&std::fs::read(&file).ok()?).ok()?;
    let eta = agent_eta::parse(&serde_json::to_vec(&doc).ok()?).remove(agent)?;
    let entry = doc.get_mut("agents")?.get_mut(agent)?.as_object_mut()?;
    if entry.contains_key("done") {
        return None;
    }
    entry.insert("done".into(), json!(manage::stamp(now)));
    manage::write(&file, &doc).ok()?;
    Some(eta)
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 1_790_000_000_000;
    const MIN: u64 = 60_000;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("giverny-land-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn run(dir: &Path, session: &str, line: &str, now: u64) -> Result<String, String> {
        let args: Vec<String> = line.split_whitespace().map(String::from).collect();
        let (cmd, flags) = manage::parse_args(&args)?;
        manage::run_in(dir, session, &cmd, &flags, now)
    }

    fn stop(session: &str, agent: &str) -> Stop {
        Stop {
            session: session.into(),
            agent_id: agent.into(),
            transcript: None,
            description: None,
            commands: Vec::new(),
            in_flight: Vec::new(),
            cwd: None,
        }
    }

    fn the_row(dir: &Path, session: &str, key: &str) -> Map<String, Value> {
        let doc = manage::read_doc(dir, session).unwrap();
        row(&doc, key).unwrap().clone()
    }

    fn stage(dir: &Path, session: &str, key: &str) -> Option<feed::Stage> {
        manage::stage_of(&the_row(dir, session, key))
    }

    fn history(dir: &Path) -> Vec<manage_history::Record> {
        manage_history::load(&dir.join(manage_history::FILE))
    }

    #[test]
    fn a_workers_end_with_nothing_running_lands_its_row_done_and_tells_once() {
        let (dir, s) = (scratch("done"), "land-done");
        run(&dir, s, "start t1 --eta 20 --agent w1", T0).unwrap();
        run(&dir, s, "plan next --eta 10 --after t1", T0).unwrap();
        worker_stopped(&dir, &stop(s, "w1"), T0 + 23 * MIN);
        let r = the_row(&dir, s, "t1");
        assert_eq!(manage::stage_of(&r), Some(feed::Stage::Done));
        assert_eq!(manage::ms_of(&r, "ended"), Some(T0 + 23 * MIN));
        assert_eq!(r.get("landing").and_then(Value::as_str), Some("Done"));
        let h = history(&dir);
        assert_eq!(h.len(), 1);
        assert_eq!((h[0].key.as_str(), h[0].work_s), ("t1", 23 * 60));
        assert_eq!(h[0].estimate_s, Some(20 * 60));
        // The spawner hears of it once, on its call or its watch.
        let told = deliver(&dir, s, T0 + 24 * MIN).expect("a notice");
        assert!(told.contains("`t1` is done (23m, est. 20m)"), "{told}");
        assert!(
            told.contains("Read its report and diff, run the tests"),
            "{told}"
        );
        assert!(told.contains("giverny-manage land t1 --outcome Blocked"));
        assert!(told.contains("`next` waited on it"), "{told}");
        assert_eq!(deliver(&dir, s, T0 + 25 * MIN), None, "once");
        // Its end again (a later turn) changes nothing.
        worker_stopped(&dir, &stop(s, "w1"), T0 + 30 * MIN);
        assert_eq!(history(&dir).len(), 1);
        assert_eq!(deliver(&dir, s, T0 + 31 * MIN), None);
    }

    /// giverny#512: a worker that handed back, its transcript written a
    /// moment ago and no finish notice for it in the session's: `land`
    /// alone takes it for one still at work. Its end lands the row, its
    /// clock stopped there, and a `land` after that is not refused.
    #[test]
    fn a_worker_that_handed_back_lands_though_its_transcript_looks_live() {
        let (dir, s) = (scratch("handback"), "land-handback");
        let cfg = dir.join("claude");
        let sub = cfg.join("projects/-work").join(s).join("subagents");
        std::fs::create_dir_all(&sub).unwrap();
        let now = manage::now_ms() / 1000 * 1000;
        run(&dir, s, "start t1 --eta 20 --agent w1", now - 10 * MIN).unwrap();
        std::fs::write(
            sub.join("agent-w1.jsonl"),
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"h1","name":"SubagentHandback","input":{"message":"done"}}]}}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"h1","content":"ok"}]},"toolEndsTurn":true}
"#,
        )
        .unwrap();
        let land = |at: u64| {
            let flags = Flags {
                claude_dir: Some(cfg.clone()),
                ..Flags::default()
            };
            manage::run_in(&dir, s, &Cmd::Land("t1".into()), &flags, at)
        };
        // The look that refused it, before its end is known.
        let e = land(now).unwrap_err();
        assert!(e.contains("still working"), "{e}");
        worker_stopped(&dir, &stop(s, "w1"), now);
        let r = the_row(&dir, s, "t1");
        assert_eq!(manage::stage_of(&r), Some(feed::Stage::Done));
        assert_eq!(manage::ms_of(&r, "ended"), Some(now));
        land(now + 3 * MIN).expect("landed already: not refused");
        let r = the_row(&dir, s, "t1");
        assert_eq!(manage::ms_of(&r, "ended"), Some(now));
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct Quiet;
    impl crate::manage_progress::Look for Quiet {
        fn work(&self, _: &Map<String, Value>, _: &str, _: u64) -> crate::manage_progress::Work {
            crate::manage_progress::Work::default()
        }
    }

    #[test]
    fn the_watch_ends_on_a_landing_and_looks_often_while_a_command_waits() {
        use crate::manage_progress::{LAND_POLL_MS, Watch, watch_step};
        let (dir, s) = (scratch("watch"), "land-watch");
        run(&dir, s, "start t1 --eta 60 --agent w1", T0).unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        run(
            &dir,
            s,
            &format!("start bt --eta 60 --cmd {}", child.id()),
            T0,
        )
        .unwrap();
        let now = T0 + MIN;
        match watch_step(&dir, s, now, &Quiet) {
            Watch::Until(Some(t)) => assert!(t <= now + LAND_POLL_MS, "polls the command"),
            w => panic!("{w:?}"),
        }
        // The worker's end lands its row: the watch ends on it, once.
        worker_stopped(&dir, &stop(s, "w1"), T0 + 2 * MIN);
        let Watch::Told(t) = watch_step(&dir, s, T0 + 2 * MIN, &Quiet) else {
            panic!("told")
        };
        assert!(t.contains("`t1` is done"), "{t}");
        assert!(matches!(
            watch_step(&dir, s, T0 + 2 * MIN, &Quiet),
            Watch::Until(_)
        ));
        // The command's end lands its row, found by the watch itself.
        let _ = child.kill();
        let _ = child.wait();
        let Watch::Told(t) = watch_step(&dir, s, T0 + 3 * MIN, &Quiet) else {
            panic!("told")
        };
        assert!(t.contains("`bt`'s command ended"), "{t}");
        assert_eq!(watch_step(&dir, s, T0 + 3 * MIN, &Quiet), Watch::Idle);
    }

    #[test]
    fn a_woken_worker_runs_its_landed_task_again() {
        let (dir, s) = (scratch("woken"), "land-woken");
        // poly#1023's day: the worker ends, its row lands itself; a review
        // finds gaps and the manager wakes the same worker (giverny#561).
        run(&dir, s, "start t1 --eta 20 --agent w1", T0).unwrap();
        worker_stopped(&dir, &stop(s, "w1"), T0 + 16 * MIN);
        assert_eq!(stage(&dir, s, "t1"), Some(feed::Stage::Done));
        let said = manage::reopen_woken(&dir, s, "w1", T0 + 25 * MIN).unwrap();
        assert!(
            said.starts_with("reopened t1: its worker w1 runs again"),
            "{said}"
        );
        let r = the_row(&dir, s, "t1");
        assert_eq!(manage::stage_of(&r), Some(feed::Stage::Running));
        assert!(!r.contains_key("landing") && !r.contains_key("auto_landed"));
        assert!(!r.contains_key(ENDED), "awake: its own end lands it");
        assert_eq!(manage::u64_of(&r, "paused_s"), Some(9 * 60));
        assert_eq!(deliver(&dir, s, T0 + 25 * MIN), None, "the notice went");
        assert_eq!(history(&dir)[0].outcome.as_deref(), Some(manage::REOPENED));
        // Running already: nothing more.
        assert_eq!(manage::reopen_woken(&dir, s, "w1", T0 + 26 * MIN), None);
        // Its next end lands it again, the landed span left out.
        worker_stopped(&dir, &stop(s, "w1"), T0 + 40 * MIN);
        assert_eq!(stage(&dir, s, "t1"), Some(feed::Stage::Done));
        let h = history(&dir);
        assert_eq!(
            (h[1].outcome.as_deref(), h[1].work_s),
            (Some("Done"), 31 * 60)
        );

        // Handed on: its later task is the one woken; one landed by hand,
        // review and all, runs again too.
        run(&dir, s, "start t2 --eta 5 --agent w1", T0 + 41 * MIN).unwrap();
        run(&dir, s, "land t2 --review ita-look", T0 + 41 * MIN).unwrap();
        assert!(
            manage::reopen_woken(&dir, s, "w1", T0 + 50 * MIN)
                .unwrap()
                .contains("t2")
        );
        assert_eq!(stage(&dir, s, "t2"), Some(feed::Stage::Running));
        assert_eq!(stage(&dir, s, "t1"), Some(feed::Stage::Done));
        assert!(!the_row(&dir, s, "t2").contains_key("review"));
        // A worker with no row, or another session's feed: nothing.
        assert_eq!(manage::reopen_woken(&dir, s, "w9", T0 + 51 * MIN), None);
        assert_eq!(
            manage::reopen_woken(&dir, "other", "w1", T0 + 51 * MIN),
            None
        );
    }

    #[test]
    fn start_on_a_landed_row_that_is_not_the_workers_says_to_use_a_key_of_its_own() {
        let (dir, s) = (scratch("not-its"), "land-not-its");
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        run(&dir, s, &format!("start p858 --cmd {}", child.id()), T0).unwrap();
        let _ = child.kill();
        let _ = child.wait();
        run(&dir, s, "land p858", T0 + MIN).ok();
        assert_eq!(stage(&dir, s, "p858"), Some(feed::Stage::Done));
        let e = run(&dir, s, "start p858 --agent w1 --eta 22", T0 + 2 * MIN).unwrap_err();
        assert!(e.contains("it was a command's row"), "{e}");
        assert!(e.contains("`start p858-2 --agent w1`"), "{e}");
        run(&dir, s, "start t1 --eta 5 --agent w2", T0).unwrap();
        run(&dir, s, "land t1", T0 + MIN).unwrap();
        let e = run(&dir, s, "start t1 --agent w1", T0 + 2 * MIN).unwrap_err();
        assert!(e.contains("its worker was w2"), "{e}");
        assert!(
            run(&dir, s, "start t1 --agent w2", T0 + 2 * MIN)
                .unwrap()
                .contains("reopened")
        );
    }

    #[test]
    fn more_work_under_a_row_that_landed_itself_reopens_it() {
        let (dir, s) = (scratch("reopen"), "land-reopen");
        // A worker's row lands at its end; its notice waits, unread.
        run(&dir, s, "start t1 --eta 20 --agent w1", T0).unwrap();
        worker_stopped(&dir, &stop(s, "w1"), T0 + 10 * MIN);
        assert_eq!(stage(&dir, s, "t1"), Some(feed::Stage::Done));
        // A `run` of it (as `run_in` does for one) puts it back: Running,
        // the 5m it sat landed left out, its notice gone.
        let runs = crate::run_live::runs_dir(&crate::resources::ledger_path(&dir));
        std::fs::create_dir_all(&runs).unwrap();
        let live = crate::run_live::register(&runs.join("3-0.stats"), "t1", s, T0 + 15 * MIN);
        let said = manage::reopen_auto(&dir, s, "t1", T0 + 15 * MIN).unwrap();
        assert!(said.contains("reopened"), "{said}");
        let r = the_row(&dir, s, "t1");
        assert_eq!(manage::stage_of(&r), Some(feed::Stage::Running));
        assert!(!r.contains_key("ended") && !r.contains_key("landing"));
        assert_eq!(manage::u64_of(&r, "paused_s"), Some(5 * 60));
        assert!(r.contains_key(ENDED), "its worker had ended");
        assert_eq!(deliver(&dir, s, T0 + 15 * MIN), None, "the notice went");
        // The first landing teaches nothing now.
        let h = history(&dir);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].outcome.as_deref(), Some(manage::REOPENED));
        assert_eq!(
            manage_history::instinct(&h, manage_history::Track::Guess, None, None),
            None
        );
        // The command ends: it lands again, its whole working time counted.
        drop(live);
        after_run(&dir, s, "t1", T0 + 25 * MIN);
        assert_eq!(stage(&dir, s, "t1"), Some(feed::Stage::Done));
        let h = history(&dir);
        assert_eq!(h.len(), 2);
        assert_eq!(
            (h[1].outcome.as_deref(), h[1].work_s),
            (Some("Done"), 20 * 60)
        );
        let told = deliver(&dir, s, T0 + 26 * MIN).unwrap();
        assert!(told.contains("`t1` is done (20m, est. 20m)"), "{told}");

        // A `start --cmd` of a row that landed itself goes through `run_in`.
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let said = run(
            &dir,
            s,
            &format!("start t1 --cmd {}", child.id()),
            T0 + 30 * MIN,
        )
        .unwrap();
        assert!(said.contains("reopened"), "{said}");
        assert_eq!(stage(&dir, s, "t1"), Some(feed::Stage::Running));
        let _ = child.kill();
        let _ = child.wait();
        assert!(deliver(&dir, s, T0 + 31 * MIN).is_some());
        assert_eq!(stage(&dir, s, "t1"), Some(feed::Stage::Done));

        // One landed by hand with an outcome is left alone.
        run(&dir, s, "land t1 --outcome Blocked", T0 + 32 * MIN).unwrap();
        assert_eq!(manage::reopen_auto(&dir, s, "t1", T0 + 33 * MIN), None);
        assert_eq!(stage(&dir, s, "t1"), Some(feed::Stage::Done));
        run(&dir, s, "start t2 --eta 5", T0).unwrap();
        run(&dir, s, "land t2", T0 + MIN).unwrap();
        assert_eq!(manage::reopen_auto(&dir, s, "t2", T0 + 2 * MIN), None);
    }

    #[test]
    fn a_missed_stop_lands_on_the_apps_chore_at_the_workers_end() {
        use crate::manage_chores::{Chore, Kind, publish};
        let (dir, s) = (scratch("missed"), "land-missed");
        run(&dir, s, "start t1 --eta 20 --agent w1", T0).unwrap();
        run(&dir, s, "start t2 --eta 20 --agent w2", T0).unwrap();
        // The app saw both workers finish, no SubagentStop having come.
        let chore = |key: &str, since: u64| Chore {
            key: key.into(),
            kind: Kind::Land,
            since,
            how: Some("stopped".into()),
        };
        publish(
            &dir,
            s,
            &[chore("t1", T0 + 12 * MIN), chore("t2", T0 + 14 * MIN)],
        )
        .unwrap();
        // Not due yet: nothing; the manager's own chores leave it be.
        assert_eq!(deliver(&dir, s, T0 + 13 * MIN), None);
        assert_eq!(crate::manage_chores::deliver(&dir, s, T0 + 16 * MIN), None);
        // Due: it lands, stamped at the worker's end, and the manager is
        // told the same way. Only t1 is due.
        let told = deliver(&dir, s, T0 + 16 * MIN).unwrap();
        assert!(told.contains("`t1` is done (12m, est. 20m)"), "{told}");
        assert_eq!(
            manage::ms_of(&the_row(&dir, s, "t1"), "ended"),
            Some(T0 + 12 * MIN)
        );
        assert_eq!(stage(&dir, s, "t2"), Some(feed::Stage::Running));
        let told = deliver(&dir, s, T0 + 18 * MIN).unwrap();
        assert!(told.contains("`t2` is done (14m"), "{told}");
        assert_eq!(history(&dir).len(), 2);
        assert_eq!(deliver(&dir, s, T0 + 19 * MIN), None, "once");
    }

    #[test]
    fn land_on_a_landed_row_changes_only_its_outcome() {
        let (dir, s) = (scratch("reland"), "land-reland");
        run(&dir, s, "start t1 --eta 20 --agent w1", T0).unwrap();
        worker_stopped(&dir, &stop(s, "w1"), T0 + 23 * MIN);
        let said = run(
            &dir,
            s,
            "land t1 --outcome Blocked --note tests-fail",
            T0 + 40 * MIN,
        )
        .unwrap();
        assert!(
            said.contains("its outcome is now Blocked — tests-fail"),
            "{said}"
        );
        let r = the_row(&dir, s, "t1");
        assert_eq!(
            manage::ms_of(&r, "ended"),
            Some(T0 + 23 * MIN),
            "times stand"
        );
        assert_eq!(
            r.get("landing").and_then(Value::as_str),
            Some("Blocked — tests-fail")
        );
        // The history reads the landing once, with its new outcome.
        let h = history(&dir);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].outcome.as_deref(), Some("Blocked — tests-fail"));
        assert_eq!(h[0].work_s, 23 * 60);
        // And Review the same way.
        run(&dir, s, "land t1 --review ita—look", T0 + 41 * MIN).unwrap();
        assert!(
            the_row(&dir, s, "t1")
                .get("landing")
                .and_then(Value::as_str)
                .is_some_and(|l| l.starts_with("Review"))
        );
    }

    #[test]
    fn a_killed_or_paused_row_does_not_land() {
        let (dir, s) = (scratch("killed"), "land-killed");
        run(&dir, s, "start t1 --eta 20 --agent w1", T0).unwrap();
        let file = manage::file_for(&dir, s);
        let mut doc = manage::read_doc(&dir, s).unwrap();
        assert_eq!(
            manage::kill_running(&mut doc, T0 + 5 * MIN, T0 + 6 * MIN, |_| None),
            ["t1"]
        );
        manage::write(&file, &doc).unwrap();
        worker_stopped(&dir, &stop(s, "w1"), T0 + 7 * MIN);
        assert_eq!(stage(&dir, s, "t1"), Some(feed::Stage::Running));
        assert!(history(&dir).is_empty());
        assert_eq!(deliver(&dir, s, T0 + 8 * MIN), None);
        // Paused by its manager: the same.
        run(&dir, s, "start t2 --eta 20 --agent w2", T0).unwrap();
        run(&dir, s, "pause t2", T0 + MIN).unwrap();
        worker_stopped(&dir, &stop(s, "w2"), T0 + 2 * MIN);
        assert_eq!(stage(&dir, s, "t2"), Some(feed::Stage::Running));
    }

    #[test]
    fn a_workers_end_with_its_own_shell_running_waits_for_its_next_end() {
        let (dir, s) = (scratch("shell"), "land-shell");
        run(&dir, s, "start t1 --eta 20 --agent w1", T0).unwrap();
        // A background shell of the worker's: a process holding its output.
        let out = dir.join(s).join("tasks").join("bsh1.output");
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .stdout(std::fs::File::create(&out).unwrap())
            .spawn()
            .unwrap();
        let now = manage::now_ms();
        crate::bg_shells::record(
            &dir,
            s,
            crate::bg_shells::Shell {
                id: "bsh1".into(),
                agent: "w1".into(),
                task: "t1".into(),
                cmd: "sleep 60".into(),
                started_ms: now,
            },
            now,
        );
        worker_stopped(&dir, &stop(s, "w1"), now + MIN);
        assert_eq!(stage(&dir, s, "t1"), Some(feed::Stage::Running), "asleep");
        assert!(!the_row(&dir, s, "t1").contains_key(ENDED));
        assert!(!is_pending(&dir, s), "its next end lands it, not a sweep");
        let _ = child.kill();
        let _ = child.wait();
        // Claude Code wakes it when the shell ends; its next end lands it.
        worker_stopped(&dir, &stop(s, "w1"), now + 2 * MIN);
        assert_eq!(stage(&dir, s, "t1"), Some(feed::Stage::Done));
        assert!(deliver(&dir, s, now + 3 * MIN).is_some());
    }

    #[test]
    fn a_workers_end_with_a_run_going_lands_when_the_run_ends() {
        let (dir, s) = (scratch("run"), "land-run");
        run(&dir, s, "start t1 --eta 20 --agent w1", T0).unwrap();
        let runs = crate::run_live::runs_dir(&crate::resources::ledger_path(&dir));
        std::fs::create_dir_all(&runs).unwrap();
        let live = crate::run_live::register(&runs.join("1-0.stats"), "t1", s, T0 + MIN);
        assert!(live.is_some());
        worker_stopped(&dir, &stop(s, "w1"), T0 + 10 * MIN);
        assert_eq!(stage(&dir, s, "t1"), Some(feed::Stage::Running));
        assert!(the_row(&dir, s, "t1").contains_key(ENDED));
        assert!(is_pending(&dir, s));
        assert_eq!(deliver(&dir, s, T0 + 11 * MIN), None, "still runs");
        // Its worker woken again is no longer ended.
        let mut doc = manage::read_doc(&dir, s).unwrap();
        assert!(woke(&mut doc, "w1"));
        assert!(!woke(&mut doc, "w1"));
        drop(live);
        worker_stopped(&dir, &stop(s, "w1"), T0 + 12 * MIN);
        assert_eq!(stage(&dir, s, "t1"), Some(feed::Stage::Done));
        let told = deliver(&dir, s, T0 + 13 * MIN).unwrap();
        assert!(told.contains("`t1` is done (12m, est. 20m)"), "{told}");
    }

    #[test]
    fn a_sweep_lands_a_row_whose_run_ended_after_its_worker() {
        let (dir, s) = (scratch("sweep"), "land-sweep");
        run(&dir, s, "start t1 --eta 20 --agent w1", T0).unwrap();
        let runs = crate::run_live::runs_dir(&crate::resources::ledger_path(&dir));
        std::fs::create_dir_all(&runs).unwrap();
        let live = crate::run_live::register(&runs.join("2-0.stats"), "t1", s, T0 + MIN);
        worker_stopped(&dir, &stop(s, "w1"), T0 + 10 * MIN);
        assert!(is_pending(&dir, s));
        drop(live);
        let told = deliver(&dir, s, T0 + 15 * MIN).unwrap();
        assert!(told.contains("`t1` is done (15m"), "{told}");
        assert!(!is_pending(&dir, s));
    }

    #[test]
    fn a_row_with_no_worker_lands_when_its_command_ends() {
        let (dir, s) = (scratch("cmd"), "land-cmd");
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        run(
            &dir,
            s,
            &format!("start bt --eta 30 --cmd {}", child.id()),
            T0,
        )
        .unwrap();
        assert!(is_pending(&dir, s));
        assert_eq!(deliver(&dir, s, T0 + MIN), None, "it runs");
        assert_eq!(stage(&dir, s, "bt"), Some(feed::Stage::Running));
        let _ = child.kill();
        let _ = child.wait();
        let told = deliver(&dir, s, T0 + 40 * MIN).unwrap();
        assert!(
            told.contains("`bt`'s command ended, so it has landed"),
            "{told}"
        );
        assert_eq!(stage(&dir, s, "bt"), Some(feed::Stage::Done));
        assert!(!is_pending(&dir, s));
        // A `run` with no worker: lands as the run ends.
        run(&dir, s, "start build --eta 5", T0).unwrap();
        let file = manage::file_for(&dir, s);
        let mut doc = manage::read_doc(&dir, s).unwrap();
        for r in doc["rows"].as_array_mut().unwrap() {
            if r["key"] == "build" {
                r["usage"] = json!({"runs": 1});
            }
        }
        manage::write(&file, &doc).unwrap();
        after_run(&dir, s, "build", T0 + 6 * MIN);
        assert_eq!(stage(&dir, s, "build"), Some(feed::Stage::Done));
    }

    #[test]
    fn a_plain_subagents_end_is_learned_and_told_once() {
        let (dir, s) = (scratch("plain"), "land-plain");
        let subs = dir.join("subagents");
        std::fs::create_dir_all(&subs).unwrap();
        let t = subs.join("agent-a1.jsonl");
        std::fs::write(
            &t,
            format!(
                "{{\"type\":\"user\",\"timestamp\":\"{}\"}}\n",
                manage::stamp(T0)
            ),
        )
        .unwrap();
        std::fs::write(
            subs.join("agent-a1.meta.json"),
            r#"{"description":"FEATURE: add the thing","agentType":"general-purpose"}"#,
        )
        .unwrap();
        agent_eta::set(&dir, s, "a1", 10 * 60, None, T0).unwrap();
        agent_eta::set(&dir, s, "a1", 8 * 60, None, T0 + 6 * MIN).unwrap();
        let mut st = stop(s, "a1");
        st.transcript = Some(t);
        st.cwd = Some(dir.clone());
        worker_stopped(&dir, &st, T0 + 15 * MIN);
        let h = history(&dir);
        assert_eq!(h.len(), 1);
        let r = &h[0];
        assert_eq!(r.key, "agent-a1");
        assert_eq!(r.kind.as_deref(), Some("FEATURE"));
        assert_eq!(r.work_s, 15 * 60);
        assert_eq!(
            r.estimate_s,
            Some(10 * 60),
            "the first figure, from the spawn"
        );
        assert_eq!(r.eta_final_s, Some(14 * 60), "the last: 6m in, 8m left");
        assert_eq!(r.outcome.as_deref(), Some("Done"));
        let told = deliver(&dir, s, T0 + 16 * MIN).unwrap();
        assert!(
            told.contains("\"FEATURE: add the thing\" (a1) is done (15m, est. 10m then 14m)"),
            "{told}"
        );
        // Once.
        worker_stopped(&dir, &st, T0 + 20 * MIN);
        assert_eq!(history(&dir).len(), 1);
        assert_eq!(deliver(&dir, s, T0 + 21 * MIN), None);
        // A read-only helper's end teaches nothing.
        std::fs::write(subs.join("agent-a2.jsonl"), "").unwrap();
        std::fs::write(
            subs.join("agent-a2.meta.json"),
            r#"{"description":"Find the parser","agentType":"Explore"}"#,
        )
        .unwrap();
        agent_eta::set(&dir, s, "a2", 5 * 60, None, T0).unwrap();
        let mut st = stop(s, "a2");
        st.transcript = Some(subs.join("agent-a2.jsonl"));
        worker_stopped(&dir, &st, T0 + 10 * MIN);
        assert_eq!(history(&dir).len(), 1);
        // Nor does one no one estimated.
        worker_stopped(&dir, &stop(s, "a3"), T0 + 10 * MIN);
        assert_eq!(history(&dir).len(), 1);
        assert_eq!(deliver(&dir, s, T0 + 11 * MIN), None);
    }
}
