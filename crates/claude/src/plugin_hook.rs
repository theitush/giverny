//! `giverny hook`: the plugin's `PostToolUse` hook, which runs on every tool
//! call of every session the plugin is loaded in — the dispatcher's and its
//! workers' alike — and hands each part of its work to the side that owns it.
//! The same command is the plugin's `PreToolUse` Bash hook, which lets a
//! command that would leave its tab's resource cap run and reminds the
//! session, once per kind, to keep heavy work in the cap ([`guard`],
//! [`crate::bash_guard`], giverny#271), and its `PreToolUse` hook on a
//! subagent's report (`SubagentHandback`), which holds a task worker's report
//! back once while background shells of its own still run ([`handback`],
//! giverny#478), and, with the manage skill in, its `PreToolUse` Agent
//! hook, which holds a session's spawn of a worker once when an idle one of
//! its own could be reused ([`crate::reuse_hint`], giverny#580), and its message
//! to a worker over the reuse limit ([`crate::send_hold`], giverny#584), and nudges a session
//! that is no manager toward the skill when a subagent it starts looks like
//! task work ([`crate::manage_hint`], giverny#358), and the plugin's
//! `UserPromptSubmit` hook, which sends a prompt that asks to manage to the
//! `giverny:manage` skill ([`crate::manage_trigger`]), and the `SessionStart`
//! hook that, with names on, gives a tab's session its name
//! ([`crate::names`]), and puts a tab's claude under its cap before its
//! first command ([`crate::tab_cap::on_session_start`], giverny#270)
//! — or, for a session whose start ran no such name hook, its
//! next prompt does (giverny#356) — and tells a manager's compacted
//! session it is one ([`crate::managers::start_context`],
//! giverny#448). And it is the `SubagentStop` hook, which
//! holds a subagent's finish once to ask whether a background command of its
//! own should keep running after it reports ([`crate::leftovers`],
//! giverny#370), and, let through, lands its task when nothing of it still
//! runs, or learns a plain subagent's estimate, and queues its spawner's
//! notice ([`crate::manage_land`], giverny#580), and the `Stop` hook, which holds a session's turn's end
//! once per background command of its own that its timeout moved there or
//! that went quiet ([`crate::strays`], giverny#450).
//!
//! - **Estimates.** Whoever spawns a worker gives its ETA. Right after a
//!   dispatcher's `Agent` call that started a worker in the background, if no
//!   estimate for it exists (no manager session task holds it, no agent
//!   ETA names it), the dispatcher is asked, once, to give one
//!   ([`agent_eta::dispatcher_ask`]). Five minutes into its work a worker is
//!   asked, once, to re-estimate, and again as each figure runs out (five
//!   minutes left, then past it): on its manager task's row when it
//!   holds one ([`manage_nudge::check`]), else on its agent ETA
//!   ([`agent_eta::worker_ask`], [`agent_eta::deadline_ask`]). Each ask
//!   tells a task worker how far off its gut on its kind's re-estimates
//!   usually runs; nothing is said between asks (giverny#469). A worker
//!   spawned in the foreground blocks its dispatcher until it is done, so
//!   only the worker's asks reach it.
//! - **A manager session's upkeep.** Its leases are renewed
//!   ([`manage_nudge::beat`]) and, on the dispatcher's own
//!   calls, its unread `ask`/`reply` messages delivered
//!   ([`manage_inbox`]), its tasks that landed themselves, to check
//!   ([`crate::manage_land`], giverny#580), and its rows' chores — a paused
//!   task whose worker finished, a Next up task idle with nothing to wait
//!   on — told once each ([`manage_chores`]), as is a task paused ten
//!   minutes with a `run`
//!   command of it still going, with how to stop it
//!   ([`manage_nudge::paused_runs`], giverny#471), and a Running worker
//!   whose context nears or passes the working cap, with how to wrap it up
//!   and hand the rest to a fresh worker ([`crate::manage_cap`],
//!   giverny#536), and a worker that ended
//!   its turn with background shells of its own still running
//!   ([`crate::bg_shells`], giverny#472: the shells a task's worker leaves
//!   in the background are recorded on its `PostToolUse`, checked on its
//!   `SubagentStop`), and a worker that ran out of its figure or asked for
//!   much more time, with what it has done so far, for the manager to
//!   judge ([`crate::manage_progress`], giverny#473), and a `run` command
//!   starved at its memory cap or gone quiet, with what would fix it
//!   ([`crate::run_health`], giverny#577).
//! - **Every session's command rows** (giverny#580). A background Bash
//!   call on the panel ([`crate::calls`]) that runs past its estimate,
//!   starves for memory or goes quiet is told once to its caller, and a
//!   subagent's to the session too; a session with one running and no
//!   `giverny-manage watch` is told once to keep one going
//!   ([`crate::call_checks`]).
//! - **What a subagent leaves running.** A subagent finishing with a
//!   background shell or monitor of its own still running is asked, once,
//!   whether it should keep running ([`crate::leftovers::subagent_stop`]);
//!   if it does, its parent session hears of it once, on its next tool call
//!   or prompt ([`crate::leftovers::deliver`]). Every subagent in a Giverny
//!   tab, managed or not (giverny#370).
//! - **What a session leaves running itself.** A shell of its own still
//!   running quiet for ten minutes, started in the background or moved
//!   there by its timeout, is asked about once on its next tool call or
//!   prompt ([`crate::strays::between`], giverny#450); its turn's end only
//!   takes it in and never holds the stop ([`crate::strays::stop`],
//!   giverny#569).
//! - **What left the cap afterwards.** A process of the session's that the
//!   app's sampler found outside its tab's slice is told once, on its next
//!   tool call or prompt ([`crate::escapes::deliver`], giverny#271). And
//!   every hook call of a tab's session leaves its hook mark
//!   ([`crate::escapes::mark_hooked`]), whose absence the management panel
//!   marks.
//! - **The manager mark.** The session's own `Skill` call running the
//!   manage skill marks it a manager ([`crate::managers`], giverny#357), as
//!   does the person typing `/giverny:manage` (the prompt hook): what lets
//!   its pane open before any worker, and draw its Next up.
//! - **What happened while it was away.** A session's next call after a
//!   reboot, a restart of its `claude`, a sleep or a long absence tells it
//!   once, in one short paragraph, what that took: its processes, `/tmp`,
//!   its connections and clocks, or only the person's patience to trust
//!   the last picture — and, for a manager, the Running rows whose workers
//!   went ([`crate::away`], giverny#373). On its start, its prompt or its
//!   own tool call, every session, in a tab or not; a subagent's call only
//!   keeps the record and passes what it saw to its parent.
//!
//! **Only where something tracks the worker.** Every ask is for the pane:
//! it goes out only when the session runs in a Giverny tab
//! (`$GIVERNY_TAB_ID`, whose pane shows the worker) or has a manager
//! session (its file is this writer's). Anywhere else — a plain `claude` in
//! another terminal — the hook says nothing, where a `giverny-eta` nobody
//! reads would raise a permission prompt for it.
//!
//! **Cheap when idle.** A call that is not a spawn and not a worker's costs a
//! few `stat`s, the clocks, the session's small away record and a read of
//! the small `run` records directory; a worker's
//! call before its five minutes, a `stat` of its spawn metadata, and after
//! them a read of its small agent-ETA file. A `SubagentStop` with no
//! background command in flight reads no file either. Whatever happens the hook exits 0, so it
//! never fails the tool call it rides on.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::{Map, Value, json};

use crate::manage::{self, Lock};
use crate::manage_nudge::{beat, check, holds_row, row_key, stamp_agent};
use crate::{agent_eta, away, manage_chores, manage_history, manage_inbox, resources};

/// What the hook payload says about who is calling.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Caller {
    pub session: String,
    pub agent_id: String,
    /// The dispatcher's transcript, whose `<stem>/subagents/` holds the
    /// workers' spawn metadata.
    pub transcript: Option<PathBuf>,
}

impl Caller {
    /// `None` for a call that is not a subagent's.
    pub fn of(payload: &Value) -> Option<Caller> {
        Some(Caller {
            agent_id: text(payload, "agent_id")?,
            session: text(payload, "session_id")?,
            transcript: text(payload, "transcript_path").map(PathBuf::from),
        })
    }

    /// Where the worker's `agent-<id>.meta.json` is.
    fn meta(&self) -> Option<PathBuf> {
        let t = self.transcript.as_ref()?;
        Some(
            t.with_extension("")
                .join("subagents")
                .join(format!("agent-{}.meta.json", self.agent_id)),
        )
    }

    /// The worker's spawn description, from its `agent-<id>.meta.json`.
    fn description(&self) -> Option<String> {
        let t = self.transcript.as_ref()?;
        let dir = t.with_extension("").join("subagents");
        crate::subagents::read_meta(&dir, &self.agent_id).description
    }

    /// When the worker was spawned: its metadata file, written once then.
    fn spawned_ms(&self) -> Option<u64> {
        let t = std::fs::metadata(self.meta()?).ok()?.modified().ok()?;
        Some(t.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_millis() as u64)
    }
}

/// A payload field as trimmed, non-empty text.
fn text(payload: &Value, key: &str) -> Option<String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(String::from)
}

/// The few fields of a hook payload the hook reads, as a small JSON object:
/// a `PostToolUse` payload carries the whole tool response, which is not
/// built into a tree only to be dropped. Only a dispatcher's `Agent` call
/// is read twice, for the worker it started (`spawned_agent`, its
/// `spawned_description`, and `spawned_background` when it runs on).
pub fn payload_of(input: &str) -> Option<Value> {
    #[derive(serde::Deserialize)]
    struct Hook {
        session_id: Option<String>,
        agent_id: Option<String>,
        transcript_path: Option<String>,
        hook_event_name: Option<String>,
        tool_name: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct Spawn {
        tool_input: Option<Value>,
        tool_response: Option<Value>,
    }
    let h: Hook = serde_json::from_str(input).ok()?;
    let mut m = Map::new();
    let spawn = matches!(h.tool_name.as_deref(), Some("Agent" | "Task")) && h.agent_id.is_none();
    let skill = h.tool_name.as_deref() == Some("Skill") && h.agent_id.is_none();
    let bash = h.tool_name.as_deref() == Some("Bash") && h.agent_id.is_some();
    let own_bash = h.tool_name.as_deref() == Some("Bash") && h.agent_id.is_none();
    for (k, v) in [
        ("session_id", h.session_id),
        ("agent_id", h.agent_id),
        ("transcript_path", h.transcript_path),
        ("hook_event_name", h.hook_event_name),
        ("tool_name", h.tool_name),
    ] {
        if let Some(v) = v {
            m.insert(k.into(), Value::String(v));
        }
    }
    if spawn && let Ok(s) = serde_json::from_str::<Spawn>(input) {
        let r = s.tool_response.unwrap_or_default();
        let field = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(String::from);
        if let Some(id) = field(&r, "agentId") {
            m.insert("spawned_agent".into(), json!(id));
        }
        let description = field(&r, "description")
            .or_else(|| s.tool_input.as_ref().and_then(|i| field(i, "description")));
        if let Some(d) = description {
            m.insert("spawned_description".into(), json!(d));
        }
        let background = r.get("status").and_then(Value::as_str) == Some("async_launched")
            || r.get("isAsync").and_then(Value::as_bool) == Some(true);
        m.insert("spawned_background".into(), json!(background));
    }
    // A worker's Bash call that left a shell in the background (its
    // response names it, Claude Code 2.1.303): its id and command, to
    // record against its task (giverny#472). Only then is it read whole;
    // such a response carries no output.
    if bash
        && input.contains("\"backgroundTaskId\"")
        && let Ok(s) = serde_json::from_str::<Spawn>(input)
    {
        let id = s
            .tool_response
            .as_ref()
            .and_then(|r| r.get("backgroundTaskId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|i| !i.is_empty());
        let cmd = s
            .tool_input
            .as_ref()
            .and_then(|i| i.get("command"))
            .and_then(Value::as_str);
        if let (Some(id), Some(cmd)) = (id, cmd) {
            m.insert("bg_shell".into(), json!({"id": id, "cmd": cmd}));
        }
    }
    // The dispatcher's own `eta` on a task: its decision, which drops that
    // task's pending more-time check (giverny#473). Read whole only when
    // the call looks like one.
    if own_bash
        && input.contains("manage eta ")
        && let Ok(s) = serde_json::from_str::<Spawn>(input)
        && let Some(task) = s
            .tool_input
            .as_ref()
            .and_then(|i| i.get("command"))
            .and_then(Value::as_str)
            .and_then(crate::manage_progress::own_eta)
    {
        m.insert("own_eta".into(), json!(task));
    }
    // The session's own `SendMessage` that woke a worker whose turn had
    // ended (its response names it, `resumedAgentId`): that worker's
    // landed task runs again (giverny#561). Read whole only then.
    if !m.contains_key("agent_id")
        && m.get("tool_name").and_then(Value::as_str) == Some("SendMessage")
        && m.get("hook_event_name").and_then(Value::as_str) == Some("PostToolUse")
        && input.contains("resumedAgentId")
        && let Ok(s) = serde_json::from_str::<Spawn>(input)
        && let Some(id) = s.tool_response.as_ref().and_then(resumed_agent)
    {
        m.insert("woke_agent".into(), json!(id));
    }
    // The session's own `Skill` call: which skill, for the manager mark
    // ([`crate::managers`]). Its response is the skill's text, never read.
    if skill && let Ok(s) = serde_json::from_str::<Spawn>(input) {
        let name = s
            .tool_input
            .as_ref()
            .and_then(crate::managers::skill_of)
            .map(String::from);
        if let Some(name) = name {
            m.insert("skill".into(), json!(name));
        }
    }
    Some(Value::Object(m))
}

/// The worker a `SendMessage` response says it woke: its `resumedAgentId`,
/// in the response as an object, or as the text of one (Claude Code
/// 2.1.3xx gives either).
fn resumed_agent(response: &Value) -> Option<String> {
    let of = |v: &Value| {
        v.get("resumedAgentId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(String::from)
    };
    match response {
        Value::String(s) => of(&serde_json::from_str::<Value>(s).ok()?),
        Value::Array(parts) => parts.iter().find_map(|p| {
            p.get("text")
                .and_then(Value::as_str)
                .and_then(|t| serde_json::from_str::<Value>(t).ok())
                .and_then(|v| of(&v))
        }),
        v => of(v),
    }
}

/// Whether this process runs for a session a Giverny pane shows: a tab's
/// own — `$GIVERNY_TAB_ID`, which the app sets in a tab's shell and a hook
/// inherits, and no other claude between it and the tab's
/// ([`crate::lineage`]), as a claude nested in the tab is not the tab's —
/// or a background job's own session, which the tab showing the job shows
/// (giverny#244). A claude nested in a job is neither.
pub fn in_giverny_tab() -> bool {
    if crate::lineage::in_bg_job() {
        return crate::lineage::bg_job().is_some();
    }
    crate::lineage::giverny_var("GIVERNY_TAB_ID").is_some()
        && crate::lineage::of_this_process().is_tabs()
}

/// Whether this process runs for a Giverny tab's own session: not a
/// background job's, not a claude nested in the tab ([`in_giverny_tab`]).
pub fn tabs_own() -> bool {
    !crate::lineage::in_bg_job()
        && crate::lineage::giverny_var("GIVERNY_TAB_ID").is_some()
        && crate::lineage::of_this_process().is_tabs()
}

/// The session's manager session, when it has one of this writer's:
/// its file and document. `Err` for a file another writer owns.
fn manager_doc(dir: &Path, session: &str) -> Result<Option<(PathBuf, Value)>, ()> {
    let file = manage::file_for(dir, session);
    let Some(bytes) = std::fs::read(&file).ok() else {
        return Ok(None);
    };
    let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else {
        return Err(());
    };
    if manage::writer_of(&doc) != Some(manage::WRITER) {
        return Err(());
    }
    Ok(Some((file, doc)))
}

/// The hook's whole run: `payload` is its stdin ([`payload_of`]), `dir` the
/// feed directory, `in_tab` whether the session runs in a Giverny tab
/// ([`in_giverny_tab`]). Returns what to print (the hook reply), or nothing.
pub fn run(payload: &Value, dir: &Path, now: u64, in_tab: bool) -> Option<String> {
    run_with(payload, dir, now, in_tab, None)
}

/// [`run`], with what happened while the session was away ([`crate::away`])
/// told first on the dispatcher's own call.
pub fn run_with(
    payload: &Value,
    dir: &Path,
    now: u64,
    in_tab: bool,
    away: Option<String>,
) -> Option<String> {
    let session = payload
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains(['/', '\\']) && !s.starts_with('.'))?;
    let ledger = resources::ledger_path(dir);
    beat(&ledger, Some(dir), session, now);
    // The manage skill ran: the session is a manager from now on
    // (giverny#357), whatever it has written yet.
    if crate::managers::skill_call(payload) {
        crate::managers::mark_from(dir, payload);
    }
    if let Some(caller) = Caller::of(payload) {
        // A subagent's call hears of its session's escapes too: it may be
        // the one that ran it (giverny#271).
        let asks: Vec<String> = [
            worker(&caller, payload, dir, now, in_tab),
            crate::escapes::deliver(dir, session),
            crate::unrowed::deliver(dir, session, Some(&caller.agent_id), now),
            // Its own command rows past their estimate, starved or quiet
            // (giverny#580).
            crate::call_checks::deliver(
                dir,
                session,
                crate::call_checks::To::Agent(&caller.agent_id),
                now,
                &crate::call_checks::System,
            ),
        ]
        .into_iter()
        .flatten()
        .collect();
        return (!asks.is_empty()).then(|| reply(&asks.join("\n\n")));
    }
    // The dispatcher's own call: its messages, its rows' chores, the
    // worker it just started, the commands a finished subagent left
    // running (giverny#370), and its own that went quiet (giverny#450).
    let asks: Vec<String> = [
        away,
        woke(payload, dir, session, now),
        manage_inbox::deliver(dir, &ledger, session, now),
        // Its tasks that landed themselves, to check (giverny#580).
        crate::manage_land::deliver(dir, session, now),
        resources::news(&ledger, session, now),
        manage_chores::deliver(dir, session, now),
        crate::manage_nudge::paused_runs(dir, session, now),
        crate::manage_cap::deliver(
            dir,
            session,
            payload
                .get("transcript_path")
                .and_then(Value::as_str)
                .map(Path::new),
            now,
        ),
        crate::manage_progress::deliver(
            dir,
            session,
            payload,
            now,
            &crate::manage_progress::System {
                feed_dir: dir,
                session,
                transcript: payload
                    .get("transcript_path")
                    .and_then(Value::as_str)
                    .map(Path::new),
            },
        ),
        // A `run` command starved at its memory cap or gone quiet
        // (giverny#577), shared with the watch.
        crate::run_health::deliver(dir, session, now).told,
        // Its command rows and its subagents' past their estimate, starved
        // or quiet, and the watch to keep while one runs (giverny#580).
        crate::call_checks::deliver(
            dir,
            session,
            crate::call_checks::To::Main,
            now,
            &crate::call_checks::System,
        ),
        crate::bg_shells::deliver(dir, session, now, &crate::bg_shells::System),
        spawned(payload, dir, session, in_tab),
        crate::leftovers::deliver(dir, session),
        crate::strays::between(dir, session, now, &crate::strays::System),
        crate::escapes::deliver(dir, session),
        crate::unrowed::deliver(dir, session, None, now),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!asks.is_empty()).then(|| reply(&asks.join("\n\n")))
}

/// A dispatcher's `Agent` call that started a worker in the background with
/// no estimate anywhere: ask the dispatcher for one.
fn spawned(payload: &Value, dir: &Path, session: &str, in_tab: bool) -> Option<String> {
    let agent = text(payload, "spawned_agent")?;
    if payload.get("spawned_background").and_then(Value::as_bool) != Some(true) {
        return None; // it has run to its end already
    }
    let description = text(payload, "spawned_description");
    match manager_doc(dir, session) {
        Err(()) => return None, // another writer's feed: its rows, its estimates
        Ok(Some((_, doc))) => {
            if holds_row(&doc, &agent, description.as_deref()) {
                return None; // a manager session's task: its row is its estimate
            }
        }
        Ok(None) if !in_tab => return None, // nothing would show this worker
        Ok(None) => {}
    }
    agent_eta::dispatcher_ask(dir, session, &agent, description.as_deref())
}

/// The dispatcher's `SendMessage` woke a worker whose task had landed
/// (giverny#561): the task is Running again, and the dispatcher is told,
/// with the old figure to replace.
fn woke(payload: &Value, dir: &Path, session: &str, now: u64) -> Option<String> {
    let agent = text(payload, "woke_agent")?;
    let said = manage::reopen_woken(dir, session, &agent, now)?;
    let key = said
        .strip_prefix("reopened ")
        .and_then(|s| s.split(':').next())
        .unwrap_or("<task>");
    Some(format!(
        "Giverny: {said}. Its estimate is still the one it landed with: give the new \
         work's with `giverny-manage eta {key} <dur>`."
    ))
}

/// A worker's call: its re-estimate ask, when something tracks it — a
/// Giverny tab, or a manager session.
fn worker(caller: &Caller, payload: &Value, dir: &Path, now: u64, in_tab: bool) -> Option<String> {
    let description = caller.description();
    let desc = description.as_deref();
    match manager_doc(dir, &caller.session) {
        Err(()) => return None,
        Ok(Some((file, d))) if holds_row(&d, &caller.agent_id, desc) => {
            // Calling tools again after its task landed: woken, so the
            // task runs again (giverny#561), should the message that woke
            // it not have said so. Its report is its turn's end, not a
            // wake.
            if text(payload, "tool_name").as_deref() != Some("SubagentHandback")
                && manage::all_landed(&d, &caller.agent_id)
            {
                manage::reopen_woken(dir, &caller.session, &caller.agent_id, now);
            }
            // A shell it left in the background is its task's
            // (giverny#472).
            if let Some(bg) = payload.get("bg_shell")
                && let Some(task) = row_key(&d, &caller.agent_id, desc)
            {
                let field = |k: &str| bg.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                crate::bg_shells::record(
                    dir,
                    &caller.session,
                    crate::bg_shells::Shell {
                        id: field("id"),
                        agent: caller.agent_id.clone(),
                        task,
                        cmd: field("cmd"),
                        started_ms: now,
                    },
                    now,
                );
            }
            // Under the lock, re-read: the dispatcher may be writing it.
            let _lock = Lock::take(&file).ok()?;
            let mut d: Value = serde_json::from_slice(&std::fs::read(&file).ok()?).ok()?;
            let stamped = stamp_agent(&mut d, &caller.agent_id, desc);
            // Working again: the rows it had ended on are its once more,
            // not waiting to land (giverny#580).
            let woke = crate::manage_land::woke(&mut d, &caller.agent_id);
            let ask = check(
                &mut d,
                &caller.agent_id,
                desc,
                now,
                manage_history::path(dir).as_deref(),
            );
            // Run out of its figure: its manager hears of it too
            // (giverny#473).
            let late = crate::manage_nudge::overdue(&mut d, &caller.agent_id, desc, now);
            if stamped || woke || ask.is_some() || late {
                manage::write(&file, &d).ok()?;
            }
            if late {
                crate::manage_progress::mark(dir, &caller.session, &d);
            }
            return ask;
        }
        Ok(Some(_)) => {}
        Ok(None) if !in_tab => return None, // nothing would show this worker
        Ok(None) => {}
    }
    let spawned = caller.spawned_ms()?;
    agent_eta::worker_ask(dir, &caller.session, &caller.agent_id, spawned, now)
        .or_else(|| agent_eta::deadline_ask(dir, &caller.session, &caller.agent_id, spawned, now))
}

/// At a task worker's `SubagentStop`: the background shells of its own
/// still in flight that were never recorded, recorded now against its task
/// (giverny#476). Its transcript says which are its own and when each was
/// started or moved to the background ([`crate::leftovers::owned`]); the
/// payload's registry says they are in flight. Poly's 170 lost its
/// `wrangler deploy` (`bohhzzia9`) so: the call's timeout moved it to the
/// background at 16:45:28Z, 52 s before the hook that records shells was
/// installed, and only its turn's end came after. Cheap: nothing is read
/// unless a command is in flight that is not recorded, and the worker holds
/// a row.
fn backfill(stop: &crate::leftovers::Stop, dir: &Path, now: u64) {
    let missing: Vec<crate::leftovers::Task> = stop
        .commands
        .iter()
        .filter(|c| !crate::bg_shells::is_recorded(dir, &stop.session, &c.id))
        .cloned()
        .collect();
    if missing.is_empty() {
        return;
    }
    let Ok(Some((_, doc))) = manager_doc(dir, &stop.session) else {
        return;
    };
    let desc = stop.description.as_deref();
    if !holds_row(&doc, &stop.agent_id, desc) {
        return;
    }
    let (Some(task), Some(transcript)) = (
        row_key(&doc, &stop.agent_id, desc),
        stop.transcript.as_deref(),
    ) else {
        return;
    };
    for l in crate::leftovers::owned(transcript, &missing) {
        crate::bg_shells::record(
            dir,
            &stop.session,
            crate::bg_shells::Shell {
                id: l.task.id,
                agent: stop.agent_id.clone(),
                task: task.clone(),
                cmd: l.task.what,
                started_ms: l.started_ms.unwrap_or(now),
            },
            now,
        );
    }
}

/// The tool a subagent sends its final report with (measured on Claude
/// Code 2.1.308, in auto mode: its `PreToolUse` payload carries
/// `agent_id`, `session_id`, the parent's `transcript_path` and
/// `tool_input.message`, but no `background_tasks`).
pub const HANDBACK_TOOL: &str = "SubagentHandback";

/// A task worker's final report (`SubagentHandback`'s `PreToolUse`) while
/// background shells of its own still run: denied once per task, with the
/// shells and how to stop each; the next try goes through
/// ([`crate::bg_shells::handback`], giverny#478). Its turn's end, asleep on
/// its shells (giverny#476), is the `SubagentStop` hook's and untouched.
/// Cheap: a `stat` when the session has no shell recorded.
pub fn handback(
    payload: &Value,
    dir: &Path,
    now: u64,
    probe: &dyn crate::bg_shells::Probe,
) -> Option<String> {
    if payload.get("tool_name").and_then(Value::as_str) != Some(HANDBACK_TOOL) {
        return None;
    }
    let caller = Caller::of(payload)?;
    std::fs::metadata(crate::bg_shells::path(dir, &caller.session)).ok()?;
    let task = match manager_doc(dir, &caller.session) {
        Ok(Some((_, doc))) => row_key(&doc, &caller.agent_id, caller.description().as_deref()),
        _ => None,
    };
    let why = crate::bg_shells::handback(
        dir,
        &caller.session,
        &caller.agent_id,
        task.as_deref(),
        now,
        probe,
    )?;
    Some(deny(&why))
}

/// The `PostToolUse` reply carrying `text` into the caller's context.
pub fn reply(text: &str) -> String {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PostToolUse",
            "additionalContext": text
        }
    })
    .to_string()
}

/// A `PreToolUse` payload's Bash command; `None` for any other payload
/// (read whole only when it names that event: the others carry a tool's
/// whole response).
pub fn pre_bash(input: &str) -> Option<String> {
    let p = pre_tool(input)?;
    if p.tool != "Bash" {
        return Some(String::new());
    }
    Some(p.command.unwrap_or_default())
}

/// What a `PreToolUse` payload says: the tool, its Bash command or the file
/// it edits, who calls and where.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PreTool {
    pub tool: String,
    pub command: Option<String>,
    /// Edit/Write/MultiEdit's `file_path`, NotebookEdit's `notebook_path`.
    pub file: Option<String>,
    pub session: Option<String>,
    pub cwd: Option<String>,
}

/// The tools that write a file, refused in another session's worktree
/// ([`crate::reach_guard`]).
pub const EDIT_TOOLS: &[&str] = &["Edit", "Write", "MultiEdit", "NotebookEdit"];

/// A `PreToolUse` payload, or `None` for any other.
pub fn pre_tool(input: &str) -> Option<PreTool> {
    #[derive(serde::Deserialize)]
    struct Input {
        command: Option<String>,
        file_path: Option<String>,
        notebook_path: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct Pre {
        hook_event_name: Option<String>,
        tool_name: Option<String>,
        tool_input: Option<Input>,
        session_id: Option<String>,
        cwd: Option<String>,
    }
    if !input.contains("\"PreToolUse\"") {
        return None;
    }
    let p: Pre = serde_json::from_str(input).ok()?;
    if p.hook_event_name.as_deref() != Some("PreToolUse") {
        return None;
    }
    let (command, file) = match p.tool_input {
        Some(i) => (i.command, i.file_path.or(i.notebook_path)),
        None => (None, None),
    };
    Some(PreTool {
        tool: p.tool_name.unwrap_or_default(),
        command,
        file,
        session: p.session_id.filter(|s| !s.trim().is_empty()),
        cwd: p.cwd,
    })
}

/// The `PreToolUse` reply refusing a tool call another session's work
/// would suffer ([`crate::reach_guard`], giverny#415): a Bash command
/// killing its processes, stopping its scopes, mutating git in its
/// worktree or speaking as it, or an edit in its worktree. Anywhere the
/// plugin runs, in a tab or not; with no session known, nothing. The
/// caller (`me`) is looked up only for a call that reaches for something.
pub fn reach(
    pre: &PreTool,
    w: &dyn crate::reach_guard::World,
    me: impl FnOnce() -> crate::reach_guard::Me,
) -> Option<String> {
    use crate::reach_guard::{edit_verdict, judge, linked_root, reaches};
    let why = if pre.tool == "Bash" {
        let cmd = pre.command.as_deref()?;
        let cwd = pre
            .cwd
            .as_deref()
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())?;
        let found = reaches(cmd, &cwd);
        if found.is_empty() {
            return None;
        }
        let me = me();
        found.iter().find_map(|r| judge(r, &me, w))?
    } else if EDIT_TOOLS.contains(&pre.tool.as_str()) {
        let file = PathBuf::from(pre.file.as_deref()?);
        let file = match (file.is_absolute(), pre.cwd.as_deref()) {
            (false, Some(cwd)) => Path::new(cwd).join(file),
            _ => file,
        };
        linked_root(file.parent().unwrap_or(&file))?;
        edit_verdict(&file, &me(), w)?
    } else {
        return None;
    };
    Some(deny(&why))
}

/// The `PreToolUse` reply denying the call, `why` shown to Claude.
fn deny(why: &str) -> String {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": why
        }
    })
    .to_string()
}

/// The `PreToolUse` reply reminding the session (`session`) that a Bash
/// `command` would leave its tab's resource cap ([`crate::bash_guard`]),
/// once per kind of escape ([`crate::escapes::remind`], giverny#271), or
/// nothing. The command runs either way: it is never refused. Only in a
/// Giverny tab (`in_tab`, asked only for a command that escapes), whose
/// claude runs capped: a claude elsewhere has no cap to leave.
pub fn guard(
    command: &str,
    session: Option<&str>,
    feeds: &Path,
    in_tab: impl FnOnce() -> bool,
) -> Option<String> {
    let found = crate::bash_guard::escapes(command);
    if found.is_empty() || !in_tab() {
        return None;
    }
    let said = crate::escapes::remind(feeds, session, &found)?;
    Some(pre_context(&said))
}

/// The `PreToolUse` reply letting the call run with `text` added to the
/// session's context.
fn pre_context(text: &str) -> String {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "additionalContext": text
        }
    })
    .to_string()
}

/// Leave the session's hook mark ([`crate::escapes::mark_hooked`]) when it
/// runs in a Giverny tab, or is the background job a tab shows: the pane
/// marks a session with none ("no guard"), which a manager Claude Code had
/// moved into a job always was (giverny#558).
fn mark_hooked(feeds: &Path, session: Option<&str>) {
    if let Some(s) = session
        && (crate::lineage::giverny_var("GIVERNY_TAB_ID").is_some()
            || crate::lineage::bg_job().is_some())
    {
        crate::escapes::mark_hooked(feeds, s);
    }
}

/// A prompt payload's `session_id`, read alone.
fn session_of(input: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Prompt {
        session_id: Option<String>,
    }
    serde_json::from_str::<Prompt>(input).ok()?.session_id
}

/// The `UserPromptSubmit` reply carrying every context given, one paragraph
/// each: a prompt can both ask to manage ([`crate::manage_trigger`]) and be
/// the first its session's name ask rides on ([`crate::names::first_prompt`]),
/// and bring what a finished subagent left running ([`crate::leftovers`])
/// and what happened while the session was away ([`crate::away`]).
fn prompt_reply(contexts: &[Option<&str>]) -> Option<String> {
    context_reply("UserPromptSubmit", contexts)
}

/// `event`'s reply carrying every context given, one paragraph each, or
/// nothing when none is.
fn context_reply(event: &str, contexts: &[Option<&str>]) -> Option<String> {
    let all: Vec<&str> = contexts.iter().flatten().copied().collect();
    (!all.is_empty()).then(|| {
        json!({
            "hookSpecificOutput": {
                "hookEventName": event,
                "additionalContext": all.join("\n\n")
            }
        })
        .to_string()
    })
}

/// A `PreToolUse` Bash or `Monitor` call, for the panel (giverny#562,
/// giverny#583): recorded, or held
/// back once (the deny reply) when it runs on with no estimate. Only in a
/// Giverny tab, whose pane shows it.
fn calls_pre(input: &str, feeds: &Path) -> Option<String> {
    let pre = crate::calls::pre_of(input)?;
    if !in_giverny_tab() {
        return None;
    }
    let ask = crate::calls::ask_on(feeds);
    match crate::calls::pre(feeds, &pre, manage::now_ms(), ask) {
        crate::calls::Verdict::Hold(why) => {
            // It has said what detaching costs: no reminder on the retry.
            if crate::calls::detaching(&pre).is_some() {
                crate::escapes::mark_told(feeds, &pre.session, "detach");
            }
            Some(deny(&why))
        }
        crate::calls::Verdict::Run => None,
    }
}

/// A `PostToolUse`, for the panel (giverny#562): a Bash call's end, and a
/// sweep of the session's calls whose shells ended.
fn calls_post(input: &str, payload: &Value, feeds: &Path, now: u64) {
    let probe = crate::bg_shells::System;
    if let Some(post) = crate::calls::post_of(input) {
        crate::calls::post(feeds, &post, now, &probe);
    }
    if let Some(session) = text(payload, "session_id") {
        crate::calls::sweep(feeds, &session, now, &probe);
    }
}

/// `giverny hook`: the payload on stdin, the reply (if any) on stdout, exit 0
/// whatever happens.
pub fn main() -> i32 {
    let mut input = String::new();
    let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut input);
    // The session's turn's end: its background commands taken in, never
    // held; one gone quiet is asked about at its next hook call
    // (giverny#450, giverny#569).
    if let Some(stop) = crate::strays::stop_payload(&input) {
        let feeds = crate::feed::feed_dir();
        // A named session's `/resume` row follows its text (giverny#496).
        if crate::names::is_on(&feeds)
            && let Ok(payload) = serde_json::from_str::<Value>(&input)
        {
            crate::names::keep_title(&feeds, &payload);
        }
        // Its foreground calls ended with its turn (giverny#562).
        crate::calls::turn_ended(&feeds, &stop.session, None, manage::now_ms());
        let probe = crate::strays::System;
        crate::strays::stop(&stop, &feeds, manage::now_ms(), &probe, in_giverny_tab);
        return 0;
    }
    // A subagent's finish: held once when a background command of its own
    // still runs (giverny#370).
    if let Some(stop) = crate::leftovers::stop_payload(&input) {
        let feeds = crate::feed::feed_dir();
        let now = manage::now_ms();
        // A task worker's shell its PostToolUse never recorded: recorded
        // now, so the manager hears of it with its task (giverny#476).
        backfill(&stop, &feeds, now);
        // Its foreground calls ended with its turn (giverny#562).
        crate::calls::turn_ended(&feeds, &stop.session, Some(&stop.agent_id), now);
        if let Some(out) = crate::leftovers::subagent_stop(&stop, &feeds, now, in_giverny_tab) {
            println!("{out}");
            return 0;
        }
        // Let through: the worker's turn ended. Its background shells
        // still running are its manager's to hear of (giverny#472).
        let in_flight: Vec<&str> = stop.in_flight.iter().map(String::as_str).collect();
        crate::bg_shells::turn_ended(
            &feeds,
            &stop.session,
            &stop.agent_id,
            &in_flight,
            now,
            &crate::bg_shells::System,
        );
        // Its task lands when nothing of it still runs, and its spawner
        // is told (giverny#580).
        crate::manage_land::worker_stopped(&feeds, &stop, now);
        return 0;
    }
    if let Some(prompt) = crate::manage_trigger::prompt_of(&input) {
        let feeds = crate::feed::feed_dir();
        // The person typed the skill's command: Claude Code expands it with
        // no `Skill` call, so the mark is made here (giverny#357).
        if crate::managers::typed_skill(&prompt)
            && let Ok(v) = serde_json::from_str::<Value>(&input)
        {
            crate::managers::mark_from(&feeds, &v);
        }
        let on = crate::names::is_on(&feeds);
        let name = on
            .then(|| serde_json::from_str::<Value>(&input).ok())
            .flatten()
            .and_then(|p| crate::names::first_prompt(&p, &feeds, on, tabs_own));
        let manage = crate::manage_trigger::asks_to_manage(&prompt)
            .then_some(crate::manage_trigger::CONTEXT);
        if manage.is_some() {
            // The skill about to be read is this binary's (giverny#470).
            crate::plugin::refresh_own_skill();
        }
        // What a finished subagent left running, if its parent has not
        // heard yet (giverny#370).
        let session = session_of(&input);
        let left = session
            .as_deref()
            .and_then(|s| crate::leftovers::deliver(&feeds, s));
        // Its own background commands that went quiet since its last turn
        // (giverny#450).
        let strays = session.as_deref().and_then(|s| {
            crate::strays::between(&feeds, s, manage::now_ms(), &crate::strays::System)
        });
        // Its tasks and subagents that landed themselves (giverny#580).
        let landed = session
            .as_deref()
            .and_then(|s| crate::manage_land::deliver(&feeds, s, manage::now_ms()));
        // What the sampler found outside its cap (giverny#271).
        mark_hooked(&feeds, session.as_deref());
        let escaped = session
            .as_deref()
            .and_then(|s| crate::escapes::deliver(&feeds, s));
        // Its heavy commands on no task's row, its workers' too (giverny#559).
        let unrowed = session
            .as_deref()
            .and_then(|s| crate::unrowed::deliver(&feeds, s, None, manage::now_ms()));
        // Its command rows past their estimate, starved or quiet
        // (giverny#580).
        let call_rows = session.as_deref().and_then(|s| {
            crate::call_checks::deliver(
                &feeds,
                s,
                crate::call_checks::To::Main,
                manage::now_ms(),
                &crate::call_checks::System,
            )
        });
        // What happened since its last turn, first (giverny#373).
        let away = session
            .as_deref()
            .and_then(|s| away::on_call(&feeds, s, manage::now_ms(), away::Call::Prompt));
        let contexts = [
            away.as_deref(),
            manage,
            name.as_deref(),
            landed.as_deref(),
            left.as_deref(),
            strays.as_deref(),
            escaped.as_deref(),
            unrowed.as_deref(),
            call_rows.as_deref(),
        ];
        if let Some(out) = prompt_reply(&contexts) {
            println!("{out}");
        }
        return 0;
    }
    // A session's end: its `/resume` row, should what came after its last
    // turn have pushed its title out of what the picker reads (giverny#496).
    if let Some(end) = crate::names::end_payload(&input) {
        let feeds = crate::feed::feed_dir();
        if crate::names::is_on(&feeds) {
            crate::names::keep_title(&feeds, &end);
        }
        return 0;
    }
    if let Some(start) = crate::names::start_payload(&input) {
        // A tab's claude is put under its cap before its first command,
        // not on the sampler's next pass (giverny#270).
        if start.get("agent_id").is_none() {
            let env_file = std::env::var_os("CLAUDE_ENV_FILE").map(PathBuf::from);
            crate::tab_cap::on_session_start(env_file.as_deref());
        }
        let feeds = crate::feed::feed_dir();
        if start.get("agent_id").is_none() {
            // The skill this session reads matches the CLI it runs, though
            // the app that writes the plugin has not restarted since the
            // binary was rebuilt (giverny#470).
            crate::plugin::refresh_own_skill();
            crate::escapes::prune_hooked(&feeds);
            mark_hooked(&feeds, text(&start, "session_id").as_deref());
        }
        let on = crate::names::is_on(&feeds);
        let name = crate::names::start_context(&start, &feeds, on, on && tabs_own());
        if on {
            // A resumed one's row, should its text have moved (giverny#496).
            crate::names::keep_title(&feeds, &start);
        }
        // A resume after a reboot or a relaunch hears of it here (giverny#373).
        let away = text(&start, "session_id")
            .filter(|_| start.get("agent_id").is_none())
            .and_then(|s| away::on_call(&feeds, &s, manage::now_ms(), away::Call::Start));
        // A manager's compacted session is told it is one
        // (giverny#448).
        let manager = crate::managers::start_context(&feeds, &start);
        if let Some(out) =
            context_reply("SessionStart", &[away.as_deref(), manager, name.as_deref()])
        {
            println!("{out}");
        }
        return 0;
    }
    // A session's own `Agent` call (a hook there only with the manage
    // skill in): maybe the nudge toward the skill (giverny#358), and held
    // once for an idle worker of its own to reuse instead (giverny#580). A subagent's spawn goes on to the
    // Bash check, which has nothing to say about it.
    if let Some(spawn) = crate::manage_hint::spawn_of(&input) {
        let feeds = crate::feed::feed_dir();
        let nudge = crate::manage_hint::nudge(&spawn, &feeds);
        // Held once to suggest an idle worker; the nudge rides the reason.
        let held = crate::reuse_hint::hold(
            &spawn,
            &crate::reuse_hint::Env {
                feeds: &feeds,
                config: crate::reuse_hint::config_beside(&feeds).as_deref(),
                probe: &crate::bg_shells::System,
                now: manage::now_ms(),
            },
        );
        if let Some(why) = held {
            let all: Vec<&str> = [Some(why.as_str()), nudge].into_iter().flatten().collect();
            println!("{}", deny(&all.join("\n\n")));
        } else if let Some(nudge) = nudge {
            println!("{}", crate::manage_hint::pre_context(nudge));
        }
        return 0;
    }
    // Its own message to a worker of its: held once when the worker is over
    // the reuse limit, its context told while it is at work (giverny#584).
    if let Some(send) = crate::send_hold::send_of(&input) {
        let feeds = crate::feed::feed_dir();
        let said = crate::send_hold::look(
            &send,
            &crate::reuse_hint::Env {
                feeds: &feeds,
                config: crate::reuse_hint::config_beside(&feeds).as_deref(),
                probe: &crate::bg_shells::System,
                now: manage::now_ms(),
            },
        );
        match said {
            Some(crate::send_hold::Say::Hold(why)) => println!("{}", deny(&why)),
            Some(crate::send_hold::Say::Tell(said)) => println!("{}", pre_context(&said)),
            None => {}
        }
        return 0;
    }
    if let Some(pre) = pre_tool(&input) {
        let feeds = crate::feed::feed_dir();
        mark_hooked(&feeds, pre.session.as_deref());
        // A task worker's report while shells of its own still run: held
        // back once (giverny#478).
        if pre.tool == HANDBACK_TOOL {
            if let Ok(payload) = serde_json::from_str::<Value>(&input)
                && let Some(out) = handback(
                    &payload,
                    &feeds,
                    manage::now_ms(),
                    &crate::bg_shells::System,
                )
            {
                println!("{out}");
            }
            return 0;
        }
        // Another session's work is refused (giverny#415); leaving the cap
        // only reminded of (giverny#271), and only for a call that runs.
        let refused = pre.session.as_deref().and_then(|session| {
            let w = crate::reach_guard::System::new(feeds.clone());
            reach(&pre, &w, || w.me(session))
        });
        // Every run on the panel, each with an estimate: a call sure to run
        // on with none is held back once (giverny#562).
        let held = refused
            .is_none()
            .then(|| calls_pre(&input, &feeds))
            .flatten();
        let out = refused.or(held).or_else(|| {
            (pre.tool == "Bash")
                .then(|| {
                    guard(
                        pre.command.as_deref().unwrap_or_default(),
                        pre.session.as_deref(),
                        &feeds,
                        in_giverny_tab,
                    )
                })
                .flatten()
        });
        if let Some(out) = out {
            println!("{out}");
        }
        return 0;
    }
    if let Some(payload) = payload_of(&input) {
        let feeds = crate::feed::feed_dir();
        let now = manage::now_ms();
        // A subagent's call keeps its session's record and queues what it
        // saw for the parent; the parent's is told (giverny#373).
        let call = if payload.get("agent_id").is_some() {
            away::Call::Subagent
        } else {
            away::Call::Tool
        };
        let away = text(&payload, "session_id").and_then(|s| away::on_call(&feeds, &s, now, call));
        mark_hooked(&feeds, text(&payload, "session_id").as_deref());
        let in_tab = in_giverny_tab();
        // A Bash call that ran: off the panel, or on it while its shell
        // runs; and the session's calls whose shells ended (giverny#562).
        if in_tab {
            calls_post(&input, &payload, &feeds, now);
        }
        if let Some(out) = run_with(&payload, &feeds, now, in_tab, away) {
            println!("{out}");
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prompt_reply_carries_every_context_given() {
        assert_eq!(prompt_reply(&[None, None]), None);
        let one: Value = serde_json::from_str(&prompt_reply(&[None, Some("b")]).unwrap()).unwrap();
        assert_eq!(
            one["hookSpecificOutput"]["hookEventName"],
            "UserPromptSubmit"
        );
        assert_eq!(one["hookSpecificOutput"]["additionalContext"], "b");
        let both: Value =
            serde_json::from_str(&prompt_reply(&[Some("a"), Some("b")]).unwrap()).unwrap();
        assert_eq!(both["hookSpecificOutput"]["additionalContext"], "a\n\nb");
    }

    /// What Claude Code sends after a dispatcher's `Agent` call.
    fn spawn_input(session: &str, agent: &str, desc: &str, background: bool) -> String {
        let status = if background {
            "async_launched"
        } else {
            "completed"
        };
        json!({"session_id": session, "hook_event_name": "PostToolUse", "tool_name": "Agent",
               "tool_input": {"description": desc, "prompt": "…"},
               "tool_response": {"isAsync": background, "status": status, "agentId": agent,
                                 "description": desc, "prompt": "…"}})
        .to_string()
    }

    #[test]
    fn a_spawn_is_read_from_the_agent_call_and_nothing_else() {
        let p = payload_of(&spawn_input("s1", "a1", "Classify chunk 0", true)).unwrap();
        assert_eq!(p["spawned_agent"], "a1");
        assert_eq!(p["spawned_description"], "Classify chunk 0");
        assert_eq!(p["spawned_background"], true);
        assert!(p.get("tool_response").is_none(), "the response is not kept");
        let p =
            payload_of(r#"{"session_id":"s1","tool_name":"Bash","tool_response":{"agentId":"x"}}"#)
                .unwrap();
        assert!(
            p.get("spawned_agent").is_none(),
            "only an Agent call spawns"
        );
        // A worker's own Agent call is a worker's call.
        let p = payload_of(
            r#"{"session_id":"s1","agent_id":"w","tool_name":"Agent","tool_response":{"agentId":"x"}}"#,
        )
        .unwrap();
        assert!(p.get("spawned_agent").is_none());
        // A response that is no object costs only the spawn.
        let p = payload_of(r#"{"session_id":"s1","tool_name":"Agent","tool_response":"done"}"#)
            .unwrap();
        assert_eq!(p["session_id"], "s1");
        assert!(p.get("spawned_agent").is_none());
    }

    #[test]
    fn a_send_message_that_woke_a_worker_names_it() {
        let input = |r: Value| {
            json!({"session_id": "s1", "hook_event_name": "PostToolUse", "tool_name": "SendMessage",
                   "tool_input": {"to": "a1", "message": "…"}, "tool_response": r})
            .to_string()
        };
        let woke = json!({"success": true, "message": "Resuming agent a1", "resumedAgentId": "a1"});
        let p = payload_of(&input(woke.clone())).unwrap();
        assert_eq!(p["woke_agent"], "a1");
        let p = payload_of(&input(json!(woke.to_string()))).unwrap();
        assert_eq!(p["woke_agent"], "a1", "as text");
        let p = payload_of(&input(json!([{"type": "text", "text": woke.to_string()}]))).unwrap();
        assert_eq!(p["woke_agent"], "a1", "as content");
        // Queued for a worker mid-turn: it woke nothing.
        let p = payload_of(&input(json!({"success": true, "message": "queued"}))).unwrap();
        assert!(p.get("woke_agent").is_none());
    }

    fn temp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("giverny-hook-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn stage(dir: &Path, s: &str, key: &str) -> Option<crate::feed::Stage> {
        let doc = manage::read_doc(dir, s).unwrap();
        let rows = doc["rows"].as_array().unwrap();
        rows.iter()
            .filter_map(Value::as_object)
            .find(|r| r["key"] == key)
            .and_then(manage::stage_of)
    }

    fn manage(dir: &Path, s: &str, line: &str, now: u64) {
        let args: Vec<String> = line.split_whitespace().map(String::from).collect();
        let (cmd, flags) = manage::parse_args(&args).unwrap();
        manage::run_in(dir, s, &cmd, &flags, now).unwrap();
    }

    #[test]
    fn a_landed_task_runs_again_when_its_worker_is_woken() {
        const T0: u64 = 1_790_000_000_000;
        const MIN: u64 = 60_000;
        let (dir, s) = (temp("woken"), "hook-woken");
        manage(&dir, s, "start t1 --eta 20 --agent w1", T0);
        manage(&dir, s, "land t1", T0 + 10 * MIN);
        // The manager's message wakes it: Running again, and told so.
        let send = json!({"session_id": s, "hook_event_name": "PostToolUse",
            "tool_name": "SendMessage", "tool_input": {"to": "w1", "message": "…"},
            "tool_response": {"success": true, "resumedAgentId": "w1"}})
        .to_string();
        let out = run(&payload_of(&send).unwrap(), &dir, T0 + 15 * MIN, false).unwrap();
        assert!(
            out.contains("reopened t1: its worker w1 runs again"),
            "{out}"
        );
        assert!(out.contains("giverny-manage eta t1 <dur>"), "{out}");
        assert_eq!(stage(&dir, s, "t1"), Some(crate::feed::Stage::Running));

        // Woken with no word of it (an older Claude Code): its own next
        // call does it; its report does not.
        manage(&dir, s, "land t1", T0 + 20 * MIN);
        let call = |tool: &str| {
            json!({"session_id": s, "agent_id": "w1", "hook_event_name": "PostToolUse",
                   "tool_name": tool})
        };
        run(&call("SubagentHandback"), &dir, T0 + 21 * MIN, false);
        assert_eq!(stage(&dir, s, "t1"), Some(crate::feed::Stage::Done));
        run(&call("Read"), &dir, T0 + 25 * MIN, false);
        assert_eq!(stage(&dir, s, "t1"), Some(crate::feed::Stage::Running));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
