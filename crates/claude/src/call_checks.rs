//! A command row's checks (giverny#580): the background Bash calls every
//! session puts on the management panel ([`crate::calls`], giverny#562) get
//! what a manager's `giverny-manage` rows get when they go wrong — told when
//! their estimate runs out, when they starve for memory or go quiet — and a
//! session waiting on one is told how to hear of it while idle.
//!
//! **Which calls.** A background call with its shell found (its pid, from
//! `/proc`, as [`crate::bg_shells`] finds it). A foreground call blocks its
//! caller and ends within its timeout (ten minutes at most; one moved to the
//! background by it becomes a background call), so nothing could be done on
//! a word about it before it ends anyway.
//!
//! **Overdue.** A background call whose estimate (its `# eta`, or the median
//! of its last runs) has run out while it still runs is told once per
//! figure: what it is, how long it has run, its estimate, its output, and
//! what can be done — look at the output, give it a new estimate
//! (`giverny-manage eta <shell id> <time left>`, which [`crate::calls::reestimate`]
//! takes for a call's shell id as for a task), or stop it (`TaskStop <shell
//! id>`, `kill <pid>`). A new estimate that runs out too is told again.
//!
//! **Starved and quiet, from the call's process tree.** A call has no cgroup
//! of its own, so what [`crate::run_health`] reads of a `run` scope cannot
//! be read for it alone. What can be, and is honest:
//! - **Its tree** (the shell and everything below it in `/proc`): its CPU,
//!   `utime + stime` and the reaped children's `cutime + cstime` summed, a
//!   counter that only grows while nothing leaves the tree; and its memory,
//!   the resident sets summed.
//! - **Its cgroup** (`/proc/<pid>/cgroup`: the tab's claude scope it was
//!   born in, [`crate::tab_cap`]): `memory.pressure`'s `full` total, the
//!   time all the scope's busy tasks stood stalled on memory. The claude
//!   beside it is idle while it waits, so the stall is the command's.
//! - **The cap above it**: the nearest cgroup up from there with a memory
//!   limit (`memory.high`, else `memory.max`: the Claude tabs' slice and its
//!   `MemoryMax`), its `memory.current` and `memory.events`' `high` and `max`.
//!
//! **Starved** is one window of at least [`WINDOW_MS`] in which the scope
//! stood stalled on memory [`STARVED_PCT`]% of the time or more, the cap
//! above it at [`AT_CAP_PCT`]% of its limit or hit in the window, and the
//! call's tree holding at least [`SHARE_PCT`]% of what the cap holds: a
//! stall with the cap far off is the machine's, and a small command beside
//! a big one is not the one to move. With no limit anywhere above it (no
//! tab cap) starved is never told. **Quiet** is consecutive windows under
//! [`QUIET_PERMILLE`]‰ of a core spanning [`QUIET_MS`], as for a `run`. A
//! tree whose CPU counter went down (a process left it with its time) starts
//! its window again. A shell the session's `Stop` hook watches as its own
//! ([`crate::strays`], which asks once it has had no output and no CPU for
//! ten minutes) is not told quiet here again.
//!
//! **Who hears.** The caller: the session for its own calls, a subagent for
//! its own, on its next tool call (or the session's prompt); and the session
//! for a subagent's too, as its manager. Each finding is kept on the call
//! with whom it was told to, so the hook and the watch never tell one twice.
//!
//! **The watch.** `giverny-manage watch` ([`crate::manage_progress::watch`])
//! makes the same checks for the session ([`watch_look`]) and ends printing
//! them, so an idle session is woken; it keeps watching a session whose only
//! work is call rows. A session with a background call that carries an
//! estimate and no live watch is told once, on its next tool call, to keep
//! one going ([`WATCH_HINT`]): hooks reach a session only on its own calls,
//! and a session idle on a long command hears nothing. Told again only after
//! a time with no such call.
//!
//! **Cheap.** A `stat` for a session with no calls; a small read and no
//! write while nothing is due; `/proc` read at most once every
//! [`LOOK_EVERY_MS`] per session, between the hook and the watch.
//!
//! Giverny suggests, sessions decide: nothing here stops, slows or
//! re-estimates a command.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::calls::{self, Call};
use crate::feed;

/// The shortest window a look judges.
pub const WINDOW_MS: u64 = 60_000;
/// Starved: the scope's tasks all stalled on memory this share of the
/// window, percent (as a `run`'s, [`crate::run_health::STARVED_PCT`]).
pub const STARVED_PCT: u64 = 10;
/// At its cap: the cap above at this share of its limit, percent.
pub const AT_CAP_PCT: u64 = 90;
/// The call's tree holds at least this share of what the cap holds,
/// percent.
pub const SHARE_PCT: u64 = 25;
/// Quiet: under this much of one core, per mille (1%).
pub const QUIET_PERMILLE: u64 = 10;
/// …for this long.
pub const QUIET_MS: u64 = 15 * 60_000;
/// At most one look at `/proc` per session in this span.
pub const LOOK_EVERY_MS: u64 = 30_000;

/// What one look reads of a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Sample {
    /// Its tree's CPU, microseconds.
    pub cpu_us: u64,
    /// Its tree's resident memory, bytes.
    pub tree_bytes: u64,
    /// Its cgroup and the cap above it, where there is one.
    pub cg: Option<Cg>,
}

/// The call's cgroup and the cap above it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Cg {
    /// Its own cgroup's `memory.pressure` `full` total, microseconds.
    pub full_us: u64,
    /// The cap's `memory.current`, bytes.
    pub current: u64,
    /// The cap's limit (`memory.high`, else `memory.max`), bytes.
    pub limit: Option<u64>,
    /// The cap's `memory.events` `high` + `max`.
    pub events: u64,
}

/// A call's current window, kept on it between looks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    /// When the window started, and the counters then.
    pub at: u64,
    pub cpu_us: u64,
    #[serde(default)]
    pub full_us: u64,
    #[serde(default)]
    pub events: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_since: Option<u64>,
}

/// What was found on a call, and whom it was told to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Said {
    pub what: Event,
    /// Told to the session.
    #[serde(default)]
    pub main: bool,
    /// Told to the subagent that made the call; none for the session's own.
    #[serde(default)]
    pub agent: bool,
}

/// A finding on a call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    /// Its estimate, `eta_s` in all, ran out.
    Overdue { eta_s: u64 },
    /// Stalled on memory at the cap since `since`.
    Starved {
        since: u64,
        full_pct: u64,
        cpu_permille: u64,
        tree_mb: u64,
        cap_mb: u64,
        limit_mb: u64,
    },
    /// Next to no CPU since `since`.
    Quiet {
        since: u64,
        cpu_permille: u64,
        tree_mb: u64,
    },
}

impl Event {
    fn same_kind(&self, other: &Event) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

/// How the checks read the machine: the system, or a test's.
pub trait Probe {
    /// One sample per `(pid, start ticks)`, `None` for one gone.
    fn sample(&self, pids: &[(u32, Option<u64>)]) -> Vec<Option<Sample>>;
    /// Whether the session has a `giverny-manage watch` running.
    fn watched(&self, feed_dir: &Path, session: &str) -> bool;
    /// The session's shells its `Stop` hook watches as its own
    /// ([`crate::strays`]): told quiet there, not here.
    fn strays(&self, _feed_dir: &Path, _session: &str) -> Vec<String> {
        Vec::new()
    }
}

/// The real probe: `/proc` and the cgroup files.
pub struct System;

impl Probe for System {
    fn sample(&self, pids: &[(u32, Option<u64>)]) -> Vec<Option<Sample>> {
        sample_system(pids)
    }

    fn watched(&self, feed_dir: &Path, session: &str) -> bool {
        crate::manage_progress::watch_running(feed_dir, session)
    }

    fn strays(&self, feed_dir: &Path, session: &str) -> Vec<String> {
        crate::strays::watched_ids(feed_dir, session)
    }
}

#[cfg(target_os = "linux")]
fn sample_system(pids: &[(u32, Option<u64>)]) -> Vec<Option<Sample>> {
    use crate::session_use as su;
    let page_kb = su::sysconf(libc::_SC_PAGESIZE).unwrap_or(4096) / 1024;
    let per_s = su::sysconf(libc::_SC_CLK_TCK).unwrap_or(100).max(1);
    let table = su::proc_table(page_kb);
    pids.iter()
        .map(|&(pid, start)| {
            let root = table.iter().find(|p| p.pid == pid)?;
            if start.is_some_and(|s| s != root.start) {
                return None; // the pid is another process's now
            }
            let tree = su::subtree(&table, pid);
            let (ticks, kb) = table
                .iter()
                .filter(|p| tree.contains(&p.pid))
                .fold((0u64, 0u64), |(t, m), p| (t + p.ticks, m + p.mem_kb));
            Some(Sample {
                cpu_us: ticks.saturating_mul(1_000_000) / per_s,
                tree_bytes: kb * 1024,
                cg: read_cg(pid),
            })
        })
        .collect()
}

#[cfg(not(target_os = "linux"))]
fn sample_system(pids: &[(u32, Option<u64>)]) -> Vec<Option<Sample>> {
    vec![None; pids.len()]
}

/// The cgroup v2 directory of `pid`.
#[cfg(target_os = "linux")]
fn cgroup_dir(pid: u32) -> Option<std::path::PathBuf> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let rel = text.lines().find_map(|l| l.strip_prefix("0::"))?.trim();
    Some(Path::new("/sys/fs/cgroup").join(rel.trim_start_matches('/')))
}

/// A cgroup's memory limit: `memory.high`, else `memory.max`; `None` for
/// `max` in both, or none readable.
fn limit_of(cg: &Path) -> Option<u64> {
    let read = |f: &str| {
        std::fs::read_to_string(cg.join(f))
            .ok()
            .and_then(|t| t.trim().parse::<u64>().ok())
    };
    read("memory.high").or_else(|| read("memory.max"))
}

/// `name N` in a flat-keyed cgroup file.
fn field(text: &str, name: &str) -> Option<u64> {
    text.lines().find_map(|l| {
        let mut w = l.split_whitespace();
        (w.next() == Some(name)).then(|| w.next()?.parse().ok())?
    })
}

/// The call's cgroup's pressure, and the nearest cap above it (itself
/// included), read from a cgroup directory `own` under `root`.
pub fn read_cg_at(own: &Path, root: &Path) -> Option<Cg> {
    let pressure = std::fs::read_to_string(own.join("memory.pressure")).ok()?;
    let full_us = pressure
        .lines()
        .find(|l| l.split_whitespace().next() == Some("full"))?
        .split_whitespace()
        .find_map(|w| w.strip_prefix("total="))?
        .parse()
        .ok()?;
    let mut at = Some(own);
    let mut cap = None;
    while let Some(dir) = at {
        if !dir.starts_with(root) {
            break;
        }
        if let Some(limit) = limit_of(dir) {
            cap = Some((dir.to_path_buf(), limit));
            break;
        }
        at = dir.parent();
    }
    let Some((dir, limit)) = cap else {
        return Some(Cg {
            full_us,
            ..Cg::default()
        });
    };
    let current = std::fs::read_to_string(dir.join("memory.current"))
        .ok()
        .and_then(|t| t.trim().parse().ok())
        .unwrap_or(0);
    let events = std::fs::read_to_string(dir.join("memory.events"))
        .map(|t| field(&t, "high").unwrap_or(0) + field(&t, "max").unwrap_or(0))
        .unwrap_or(0);
    Some(Cg {
        full_us,
        current,
        limit: Some(limit),
        events,
    })
}

#[cfg(target_os = "linux")]
fn read_cg(pid: u32) -> Option<Cg> {
    read_cg_at(&cgroup_dir(pid)?, Path::new("/sys/fs/cgroup"))
}

/// The calls this checks: in the background, with their shell found.
fn watched(c: &Call) -> bool {
    c.background && c.pid.is_some()
}

/// One look's sample on `c`'s window at `now`: the finding it makes, if
/// any not made on `c` already.
pub fn judge(c: &mut Call, s: &Sample, now: u64) -> Option<Event> {
    let fresh = || Health {
        at: now,
        cpu_us: s.cpu_us,
        full_us: s.cg.map_or(0, |g| g.full_us),
        events: s.cg.map_or(0, |g| g.events),
        quiet_since: None,
    };
    let h = c.health.get_or_insert_with(fresh);
    if s.cpu_us < h.cpu_us {
        // A process left the tree with its time: start again.
        let since = h.quiet_since;
        *h = fresh();
        h.quiet_since = since;
        return None;
    }
    let span_ms = now.saturating_sub(h.at);
    if span_ms < WINDOW_MS {
        return None;
    }
    let span_us = span_ms * 1000;
    let cpu_us = s.cpu_us - h.cpu_us;
    let cpu_permille = cpu_us * 1000 / span_us;
    let starved = s.cg.is_some_and(|g| {
        let Some(limit) = g.limit else {
            return false;
        };
        let full_pct = g.full_us.saturating_sub(h.full_us) * 100 / span_us;
        let at_cap = g.current.saturating_mul(100) >= limit.saturating_mul(AT_CAP_PCT)
            || g.events > h.events;
        let holds = s.tree_bytes.saturating_mul(100) >= g.current.saturating_mul(SHARE_PCT);
        full_pct >= STARVED_PCT && at_cap && holds
    });
    let quiet = !starved && cpu_us * 1000 < span_us * QUIET_PERMILLE;
    let started = h.at;
    if quiet {
        h.quiet_since.get_or_insert(started);
    } else {
        h.quiet_since = None;
    }
    let quiet_since = h.quiet_since;
    let full_pct =
        s.cg.map_or(0, |g| g.full_us.saturating_sub(h.full_us) * 100 / span_us);
    *h = Health {
        quiet_since,
        ..fresh()
    };
    let mb = |b: u64| b.div_ceil(1024 * 1024);
    let event = if starved {
        let g = s.cg.unwrap_or_default();
        Event::Starved {
            since: started,
            full_pct,
            cpu_permille,
            tree_mb: mb(s.tree_bytes),
            cap_mb: mb(g.current),
            limit_mb: mb(g.limit.unwrap_or(0)),
        }
    } else {
        let since = quiet_since.filter(|t| now.saturating_sub(*t) >= QUIET_MS)?;
        Event::Quiet {
            since,
            cpu_permille,
            tree_mb: mb(s.tree_bytes),
        }
    };
    (!c.said.iter().any(|s| s.what.same_kind(&event))).then_some(event)
}

/// Its estimate ran out: the finding, once per figure.
fn overdue(c: &Call, now: u64) -> Option<Event> {
    let eta = c.eta_s.filter(|e| *e > 0)?;
    if now <= c.started_ms + c.waited_ms + eta * 1000 {
        return None;
    }
    let told = c
        .said
        .iter()
        .any(|s| s.what == Event::Overdue { eta_s: eta });
    (!told).then_some(Event::Overdue { eta_s: eta })
}

/// When the next estimate of the session's calls runs out, epoch ms.
fn next_due(calls: &[Call]) -> Option<u64> {
    calls
        .iter()
        .filter(|c| watched(c))
        .filter_map(|c| {
            let eta = c.eta_s.filter(|e| *e > 0)?;
            let told = c
                .said
                .iter()
                .any(|s| s.what == Event::Overdue { eta_s: eta });
            (!told).then_some(c.started_ms + c.waited_ms + eta * 1000 + 1)
        })
        .min()
}

/// Who a delivery is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum To<'a> {
    /// The session: its own calls and its subagents'.
    Main,
    /// A subagent: its own calls.
    Agent(&'a str),
}

/// What [`check`] found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Looked {
    pub told: Option<String>,
    /// A background call of the session's still runs.
    pub running: bool,
    /// When the next estimate runs out.
    pub due: Option<u64>,
}

/// The checks on `session`'s calls at `now`, told to `to`; with `hint`, the
/// watch hint too (the session's own hook call). See the module's doc.
pub fn check(
    feed_dir: &Path,
    session: &str,
    to: To,
    hint: bool,
    now: u64,
    probe: &dyn Probe,
) -> Looked {
    let file = calls::path(feed_dir, session);
    if std::fs::metadata(&file).is_err() {
        return Looked::default();
    }
    let doc = calls::read_doc(&file);
    if !doc.calls.iter().any(watched) && !doc.watch_hint {
        return Looked::default();
    }
    // Look at `/proc` at most once every [`LOOK_EVERY_MS`], outside the lock.
    let look = doc
        .looked_ms
        .is_none_or(|t| now.saturating_sub(t) >= LOOK_EVERY_MS || t > now);
    let pids: Vec<(String, u32, Option<u64>)> = if look {
        doc.calls
            .iter()
            .filter(|c| watched(c))
            .filter_map(|c| Some((c.id.clone(), c.pid?, c.ticks)))
            .collect()
    } else {
        Vec::new()
    };
    let samples = if pids.is_empty() {
        Vec::new()
    } else {
        let p: Vec<(u32, Option<u64>)> = pids.iter().map(|(_, p, t)| (*p, *t)).collect();
        probe.sample(&p)
    };
    let strays = if pids.is_empty() {
        Vec::new()
    } else {
        probe.strays(feed_dir, session)
    };
    // The watch hint needs the watch's lock looked at: only when due.
    let wants_hint = hint
        && to == To::Main
        && !doc.watch_hint
        && doc
            .calls
            .iter()
            .any(|c| watched(c) && c.eta_s.is_some_and(|e| e > 0));
    let unwatched = wants_hint && !probe.watched(feed_dir, session);
    // A call whose `run` waits for its turn neither works nor hangs
    // (giverny#589): the wait is off its estimate and is never quiet.
    let late = |c: &Call| watched(c) && overdue(c, now).is_some();
    let waits = if look || doc.calls.iter().any(late) {
        let ledger = crate::resources::ledger_path(feed_dir);
        crate::resources::waiting_runs(&ledger, session, now)
    } else {
        Default::default()
    };
    let mut lines = Vec::new();
    let mut out = Looked::default();
    calls::edit(feed_dir, session, |doc| {
        let mut changed = false;
        let last_look = doc.looked_ms;
        if look && !pids.is_empty() {
            doc.looked_ms = Some(now);
            changed = true;
        }
        for c in doc.calls.iter_mut().filter(|c| watched(c)) {
            let waits =
                !waits.is_empty() && calls::run_keys(&c.cmd).iter().any(|t| waits.contains(t));
            if waits {
                c.health = None;
                if look {
                    let from = last_look.unwrap_or(0).max(c.started_ms);
                    c.waited_ms += now.saturating_sub(from);
                    changed = true;
                }
            }
            if let Some(e) = overdue(c, now).filter(|_| !waits) {
                c.said.retain(|s| !matches!(s.what, Event::Overdue { .. }));
                c.said.push(Said {
                    what: e,
                    main: false,
                    agent: false,
                });
                changed = true;
            }
            let at = pids.iter().position(|(id, ..)| *id == c.id);
            if let Some(Some(s)) = at.and_then(|i| samples.get(i)).filter(|_| !waits) {
                let found = judge(c, s, now);
                changed = true;
                let stray = c.bg_id.as_ref().is_some_and(|b| strays.contains(b));
                // A monitor waits by design, up to its own deadline.
                let hush = stray || c.monitor;
                if let Some(e) = found.filter(|e| !(hush && matches!(e, Event::Quiet { .. }))) {
                    c.said.push(Said {
                        what: e,
                        main: false,
                        agent: false,
                    });
                }
            }
            let mut said = std::mem::take(&mut c.said);
            for s in said.iter_mut() {
                // The session hears of its own call and its subagents'; a
                // subagent of its own only.
                let about = match to {
                    To::Main if !s.main => {
                        s.main = true;
                        c.agent.as_deref()
                    }
                    To::Agent(a) if !s.agent && c.agent.as_deref() == Some(a) => {
                        s.agent = true;
                        None
                    }
                    _ => continue,
                };
                lines.push(line(c, &s.what, about, now));
                changed = true;
            }
            c.said = said;
        }
        let has_eta = doc
            .calls
            .iter()
            .any(|c| watched(c) && c.eta_s.is_some_and(|e| e > 0));
        if doc.watch_hint && !has_eta {
            doc.watch_hint = false; // a later one hears it again
            changed = true;
        }
        if unwatched && has_eta && !doc.watch_hint {
            doc.watch_hint = true;
            let first = doc
                .calls
                .iter()
                .find(|c| watched(c) && c.eta_s.is_some_and(|e| e > 0));
            if let Some(c) = first {
                lines.push(watch_hint(c, now));
            }
            changed = true;
        }
        out.running = doc.calls.iter().any(watched);
        out.due = next_due(&doc.calls);
        changed
    });
    out.told = (!lines.is_empty()).then(|| lines.join("\n\n"));
    out
}

/// On a hook call: what `to` is told of the session's calls.
pub fn deliver(
    feed_dir: &Path,
    session: &str,
    to: To,
    now: u64,
    probe: &dyn Probe,
) -> Option<String> {
    check(feed_dir, session, to, true, now, probe).told
}

/// The watch's look ([`crate::manage_progress::watch_step`]): the session's
/// calls whose shells ended taken off, then the checks, told to the
/// session.
pub fn watch_look(feed_dir: &Path, session: &str, now: u64) -> Looked {
    calls::sweep(feed_dir, session, now, &crate::bg_shells::System);
    check(feed_dir, session, To::Main, false, now, &System)
}

fn span(ms: u64) -> String {
    feed::fmt_span((ms / 1000) as i64)
}

fn per_core(permille: u64) -> String {
    match permille {
        0..100 => format!("{}.{}%", permille / 10, permille % 10),
        p => format!("{}%", p / 10),
    }
}

/// The call as a line names it: its command, its shell.
fn named(c: &Call) -> String {
    let cmd = crate::strays::quote(calls::bare(&c.cmd));
    format!("`{cmd}` ({})", shell(c))
}

/// What it is known by: Claude Code's shell, or a detached command's pid
/// (giverny#583), which `giverny-manage eta` takes the end of.
fn shell(c: &Call) -> String {
    match c.pid.filter(|_| c.detached()) {
        Some(pid) => format!("detached, pid {pid}"),
        None => format!("shell {}", calls::handle(c)),
    }
}

/// Where its output is, as a line says it.
fn output(c: &Call) -> String {
    match &c.log {
        Some(l) => format!("Look at its output ({l})"),
        None => "Look at its output".to_string(),
    }
}

/// How it is stopped.
fn stop(c: &Call) -> String {
    let h = calls::handle(c);
    match c.pid {
        // No shell of Claude Code's: its process alone.
        Some(pid) if c.detached() => format!("`kill {pid}`"),
        Some(pid) => format!("`TaskStop {h}` (or `kill {pid}`)"),
        None => format!("`TaskStop {h}`"),
    }
}

/// The line told of `what` on `c`: to its caller (`about` `None`), or to
/// the session about its subagent `about`'s call.
pub fn line(c: &Call, what: &Event, about: Option<&str>, now: u64) -> String {
    let whose = match about {
        Some(a) => format!("your subagent {a}'s background command"),
        None => "your background command".to_string(),
    };
    let h = calls::handle(c);
    let ran = now.saturating_sub(c.started_ms);
    let told_too = match about {
        Some(a) => {
            format!(" It hears of it too, on its next tool call; or tell it (SendMessage `{a}`).")
        }
        None => String::new(),
    };
    match what {
        Event::Overdue { eta_s } => {
            // Told the moment it runs out (the watch): not "1m, past its 1m".
            let past = match ran.saturating_sub(eta_s * 1000) {
                0..60_000 => format!(
                    "has run {}: its {} estimate has just run out",
                    span(ran),
                    span(eta_s * 1000)
                ),
                _ => format!(
                    "has run {}, past its {} estimate",
                    span(ran),
                    span(eta_s * 1000)
                ),
            };
            format!(
                "Giverny: {whose} {} {past}. {}. Still on its way: give it a new estimate, \
                 `giverny-manage eta {h} <time left>` (e.g. `10m`). Stuck or not needed: stop \
                 it, {}.{told_too} Your call; Giverny stops nothing.",
                named(c),
                output(c),
                stop(c),
            )
        }
        Event::Starved {
            since,
            full_pct,
            cpu_permille,
            tree_mb,
            cap_mb,
            limit_mb,
        } => format!(
            "Giverny: {whose} {} is starved for memory: for {} its tab's processes all stood \
             stalled on memory {full_pct}% of the time, the Claude tabs' memory cap at {} of \
             {} with this command holding {} of it, on {} of a core. Slowed at the cap, it is \
             not killed: it crawls, and its row's clock runs on. To give it room: stop it \
             ({}) and run work like it as `giverny-manage run <task> -- <command>` with a \
             lease (`giverny-manage claim <task> --ram <size>`), or stop something else heavy \
             under the cap; or let it crawl.{told_too} Your call; Giverny stops nothing.",
            named(c),
            span(now.saturating_sub(*since)),
            crate::session_use::gb(*cap_mb),
            crate::session_use::gb(*limit_mb),
            crate::session_use::gb(*tree_mb),
            per_core(*cpu_permille),
            stop(c),
        ),
        Event::Quiet {
            since,
            cpu_permille,
            tree_mb,
        } => format!(
            "Giverny: {whose} {} has used next to no CPU for {} ({} of a core, {} of memory, \
             {} after it started): stuck, or waiting on something? {}. {} stops it and all it \
             started; or let it go on.{told_too} Your call; Giverny stops nothing.",
            named(c),
            span(now.saturating_sub(*since)),
            per_core(*cpu_permille),
            crate::session_use::gb(*tree_mb),
            span(ran),
            output(c),
            stop(c),
        ),
    }
}

/// What a session is told, once, when it has a background call with an
/// estimate and no watch: `{what}` names one.
pub const WATCH_HINT: &str = "Giverny: {what} runs in the background with an estimate on the \
management panel, and this session has no `giverny-manage watch` running. A hook reaches you \
only on your own tool calls and prompts: waiting idle, you hear nothing of it running past its \
estimate, starving for memory or going quiet. Keep `giverny-manage watch` going in the \
background (run_in_background) while it runs: it ends, printing why, when one of these needs \
you, and its end wakes you; start it again after. One per session; it ends at once when \
nothing runs.";

fn watch_hint(c: &Call, now: u64) -> String {
    let left = c
        .eta_s
        .map(|e| {
            let left = (c.started_ms + e * 1000).saturating_sub(now);
            format!(", ~{} left", span(left.max(60_000)))
        })
        .unwrap_or_default();
    let cmd = crate::strays::quote(calls::bare(&c.cmd));
    let named = format!("`{cmd}` ({}{left})", shell(c));
    let what = match &c.agent {
        Some(a) => format!("your subagent {a}'s command {named}"),
        None => format!("your command {named}"),
    };
    WATCH_HINT.replace("{what}", &what)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::path::PathBuf;

    const T0: u64 = 1_800_000_000_000;
    const S: u64 = 1000;
    const M: u64 = 60 * S;
    const G: u64 = 1024 * 1024 * 1024;

    struct Fake {
        sample: RefCell<Option<Sample>>,
        watched: Cell<bool>,
        looks: Cell<u32>,
    }

    impl Fake {
        fn new(s: Option<Sample>) -> Fake {
            Fake {
                sample: RefCell::new(s),
                watched: Cell::new(false),
                looks: Cell::new(0),
            }
        }
        fn set(&self, s: Sample) {
            *self.sample.borrow_mut() = Some(s);
        }
    }

    impl Probe for Fake {
        fn sample(&self, pids: &[(u32, Option<u64>)]) -> Vec<Option<Sample>> {
            self.looks.set(self.looks.get() + 1);
            vec![*self.sample.borrow(); pids.len()]
        }
        fn watched(&self, _: &Path, _: &str) -> bool {
            self.watched.get()
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("giverny-580-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A background call `id` by `agent` started at `T0`, its shell `bg`
    /// found as pid 4242.
    fn bg_call(d: &Path, id: &str, agent: Option<&str>, cmd: &str, bg: &str) {
        let p = calls::Pre {
            session: "s1".into(),
            agent: agent.map(String::from),
            id: id.into(),
            cmd: cmd.into(),
            title: None,
            cwd: Some("/w".into()),
            background: true,
            timeout_ms: calls::DEFAULT_TIMEOUT_MS,
            monitor: false,
        };
        assert_eq!(calls::pre(d, &p, T0, false), calls::Verdict::Run);
        calls::edit(d, "s1", |doc| {
            let c = doc.calls.iter_mut().find(|c| c.id == id).unwrap();
            c.bg_id = Some(bg.into());
            c.pid = Some(4242);
            c.log = Some(format!("/tmp/tasks/{bg}.output"));
            true
        });
    }

    fn busy(t: u64) -> Sample {
        Sample {
            cpu_us: t * 1_500_000 / S,
            tree_bytes: G,
            cg: None,
        }
    }

    /// A call past its estimate is told once to its session; a new
    /// estimate that runs out is told again.
    #[test]
    fn an_overdue_call_is_told_once_per_figure() {
        let d = scratch("overdue");
        bg_call(
            &d,
            "toolu_1",
            None,
            "cargo build --release # eta 20m",
            "b8x3k2",
        );
        let p = Fake::new(None);
        p.watched.set(true);
        assert_eq!(deliver(&d, "s1", To::Main, T0 + 19 * M, &p), None);
        let told = deliver(&d, "s1", To::Main, T0 + 25 * M, &p).expect("overdue");
        for want in [
            "your background command `cargo build --release` (shell b8x3k2)",
            "has run 25m, past its 20m estimate",
            "(/tmp/tasks/b8x3k2.output)",
            "`giverny-manage eta b8x3k2 <time left>`",
            "`TaskStop b8x3k2` (or `kill 4242`)",
            "Giverny stops nothing",
        ] {
            assert!(told.contains(want), "{want:?} in {told}");
        }
        assert_eq!(deliver(&d, "s1", To::Main, T0 + 26 * M, &p), None, "once");
        // Re-estimated: 10m more from 26m in.
        let msg = calls::reestimate(&d, "s1", "b8x3k2", 600, T0 + 26 * M).expect("a call");
        assert!(msg.contains("36m in all"), "{msg}");
        assert_eq!(deliver(&d, "s1", To::Main, T0 + 35 * M, &p), None);
        let again = deliver(&d, "s1", To::Main, T0 + 36 * M + 30 * S, &p).expect("again");
        assert!(
            again.contains("its 36m estimate has just run out"),
            "{again}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A subagent's call is told to it and to its session, once each.
    #[test]
    fn a_subagents_call_is_told_to_it_and_its_session() {
        let d = scratch("agent");
        bg_call(&d, "toolu_2", Some("a1"), "python sim.py # eta 5m", "bq1");
        let p = Fake::new(None);
        p.watched.set(true);
        assert_eq!(deliver(&d, "s1", To::Agent("a2"), T0 + 6 * M, &p), None);
        let own = deliver(&d, "s1", To::Agent("a1"), T0 + 6 * M, &p).expect("its own");
        assert!(own.starts_with("Giverny: your background command"), "{own}");
        assert_eq!(deliver(&d, "s1", To::Agent("a1"), T0 + 7 * M, &p), None);
        let main = deliver(&d, "s1", To::Main, T0 + 7 * M, &p).expect("the session");
        assert!(
            main.contains("your subagent a1's background command"),
            "{main}"
        );
        assert!(main.contains("SendMessage `a1`"), "{main}");
        assert_eq!(deliver(&d, "s1", To::Main, T0 + 8 * M, &p), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A call on next to no CPU for 15 minutes is told quiet; a busy one is
    /// not; looks closer than 30 s apart are one.
    #[test]
    fn a_quiet_call_is_told_and_a_busy_one_never() {
        let d = scratch("quiet");
        bg_call(&d, "toolu_3", None, "curl -o big http://x", "bz9");
        let p = Fake::new(Some(Sample {
            cpu_us: 5_000_000,
            tree_bytes: 30 * 1024 * 1024,
            cg: None,
        }));
        p.watched.set(true);
        for m in 1..=15 {
            assert_eq!(deliver(&d, "s1", To::Main, T0 + m * M, &p), None, "{m}m");
        }
        let n = p.looks.get();
        assert_eq!(deliver(&d, "s1", To::Main, T0 + 15 * M + 10 * S, &p), None);
        assert_eq!(p.looks.get(), n, "a look 10 s on waits");
        let told = deliver(&d, "s1", To::Main, T0 + 16 * M + 10 * S, &p).expect("quiet");
        assert!(told.contains("next to no CPU for 15m"), "{told}");
        assert!(told.contains("`TaskStop bz9` (or `kill 4242`)"), "{told}");
        assert_eq!(deliver(&d, "s1", To::Main, T0 + 40 * M, &p), None, "once");

        // A busy call beside it is never told.
        let d2 = scratch("busy");
        bg_call(&d2, "toolu_4", None, "make", "bb1");
        let p = Fake::new(None);
        p.watched.set(true);
        for m in 1..=40 {
            p.set(busy(m * M));
            assert_eq!(deliver(&d2, "s1", To::Main, T0 + m * M, &p), None, "{m}m");
        }
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&d2);
    }

    /// giverny#589: a `run` waiting for its turn is neither quiet nor past
    /// its estimate, which goes on from when it started.
    #[test]
    fn a_run_waiting_for_its_turn_is_not_quiet_and_its_clock_stands() {
        let d = scratch("waits");
        let cmd = "giverny-manage run t1 -- cargo test # eta 10m";
        bg_call(&d, "toolu_5", None, cmd, "bw1");
        let p = Fake::new(Some(Sample {
            cpu_us: 1000,
            tree_bytes: 1024 * 1024,
            cg: None,
        }));
        p.watched.set(true);
        let ledger = d.join("resources/ledger.json");
        let queue = |now: u64, waits: bool| {
            let at = crate::manage::stamp(now);
            let w = serde_json::json!({"id": "s1:t1#run7", "session": "s1", "task": "t1",
                "ram_mb": 1024, "queued_at": at, "heartbeat_at": at,
                "run": {"polled_at": at}});
            let q = if waits { vec![w] } else { vec![] };
            let l = serde_json::json!({"version": 1, "leases": [], "queue": q});
            crate::manage::write(&ledger, &l).unwrap();
        };
        std::fs::create_dir_all(ledger.parent().unwrap()).unwrap();
        for m in 1..=30 {
            queue(T0 + m * M, true);
            assert_eq!(deliver(&d, "s1", To::Main, T0 + m * M, &p), None, "{m}m");
        }
        queue(T0 + 31 * M, false);
        assert_eq!(deliver(&d, "s1", To::Main, T0 + 39 * M, &p), None);
        let told = deliver(&d, "s1", To::Main, T0 + 41 * M, &p).expect("overdue");
        assert!(told.contains("estimate"), "{told}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Stalled on memory with the cap full and the call holding much of
    /// it: starved, told once. The same stall with the cap far off, or a
    /// small command beside a big one, is not.
    #[test]
    fn a_starved_call_is_told_and_a_bystander_is_not() {
        let cg = |t: u64, current: u64| Cg {
            full_us: t * 200_000 / S,
            current,
            limit: Some(22 * G),
            events: 0,
        };
        let sample = |t: u64, tree: u64, current: u64| Sample {
            cpu_us: t * 300_000 / S,
            tree_bytes: tree,
            cg: Some(cg(t, current)),
        };
        let mut c = Call {
            id: "t".into(),
            agent: None,
            cmd: "cargo build".into(),
            title: None,
            cwd: None,
            started_ms: T0,
            timeout_ms: 0,
            eta_s: None,
            eta_given: false,
            background: true,
            bg_id: Some("b1".into()),
            pid: Some(7),
            ticks: None,
            log: None,
            looked_ms: None,
            ..Call::default()
        };
        let mut far = c.clone();
        let mut small = c.clone();
        assert_eq!(judge(&mut c, &sample(0, 12 * G, 21 * G), T0), None);
        let e = judge(&mut c, &sample(70 * S, 12 * G, 21 * G), T0 + 70 * S).expect("starved");
        let Event::Starved { full_pct, .. } = e else {
            panic!("{e:?}")
        };
        assert_eq!(full_pct, 20);
        let l = line(&c, &e, None, T0 + 70 * S);
        assert!(l.contains("starved for memory"), "{l}");
        assert!(l.contains("stalled on memory 20% of the time"), "{l}");
        assert!(
            l.contains("`giverny-manage run <task> -- <command>`"),
            "{l}"
        );
        // Under the cap: the machine's, not told.
        judge(&mut far, &sample(0, 12 * G, 10 * G), T0);
        assert_eq!(
            judge(&mut far, &sample(70 * S, 12 * G, 10 * G), T0 + 70 * S),
            None
        );
        // A small command beside a big one.
        judge(&mut small, &sample(0, G, 21 * G), T0);
        assert_eq!(
            judge(&mut small, &sample(70 * S, G, 21 * G), T0 + 70 * S),
            None
        );
    }

    /// The watch hint: once, to the session, only with no watch running;
    /// again after a time with no such call.
    #[test]
    fn the_watch_hint_is_given_once() {
        let d = scratch("hint");
        bg_call(&d, "toolu_5", None, "cargo test # eta 12m", "bw1");
        let p = Fake::new(None);
        p.watched.set(true);
        assert_eq!(deliver(&d, "s1", To::Main, T0 + S, &p), None, "watched");
        p.watched.set(false);
        assert_eq!(
            deliver(&d, "s1", To::Agent("a1"), T0 + S, &p),
            None,
            "a subagent is not told"
        );
        let hint = deliver(&d, "s1", To::Main, T0 + 2 * S, &p).expect("hint");
        assert!(
            hint.starts_with("Giverny: your command `cargo test` (shell bw1, ~12m left) runs"),
            "{hint}"
        );
        assert!(hint.contains("Keep `giverny-manage watch` going"), "{hint}");
        assert_eq!(deliver(&d, "s1", To::Main, T0 + 3 * S, &p), None, "once");
        // The call ends; a later one hears it again.
        calls::edit(&d, "s1", |doc| {
            doc.calls.clear();
            doc.held.push("x".into());
            true
        });
        assert_eq!(deliver(&d, "s1", To::Main, T0 + 4 * S, &p), None);
        bg_call(&d, "toolu_6", None, "cargo test # eta 12m", "bw2");
        assert!(deliver(&d, "s1", To::Main, T0 + 5 * S, &p).is_some());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The cap is the nearest cgroup up with a limit; the pressure is the
    /// call's own.
    #[test]
    fn the_cap_above_is_found() {
        let d = scratch("cg");
        let slice = d.join("g.slice");
        let scope = slice.join("c-1.scope");
        std::fs::create_dir_all(&scope).unwrap();
        std::fs::write(
            scope.join("memory.pressure"),
            "some avg10=0 total=9\nfull avg10=0 total=1234\n",
        )
        .unwrap();
        std::fs::write(scope.join("memory.high"), "max\n").unwrap();
        std::fs::write(scope.join("memory.max"), "max\n").unwrap();
        std::fs::write(slice.join("memory.high"), "max\n").unwrap();
        std::fs::write(slice.join("memory.max"), "2048\n").unwrap();
        std::fs::write(slice.join("memory.current"), "1900\n").unwrap();
        std::fs::write(slice.join("memory.events"), "low 0\nhigh 0\nmax 3\n").unwrap();
        let cg = read_cg_at(&scope, &d).expect("read");
        assert_eq!(
            cg,
            Cg {
                full_us: 1234,
                current: 1900,
                limit: Some(2048),
                events: 3
            }
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
