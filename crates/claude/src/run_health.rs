//! A `giverny manage run` command starved at its memory cap, or gone quiet
//! (giverny#577): told to its manager, who decides.
//!
//! **Why.** A command over its grant is slowed at its scope's `MemoryHigh`
//! (twice the lease), never killed ([`crate::manage_run`]). A build that
//! needs more than that does not fail: it crawls, its processes stalled on
//! reclaim most of the time, for hours (batch-build-4: 2h15m at 2G, about a
//! quarter of a core, 21% of its time stalled). And a command that waits on
//! something forever uses no CPU at all. Neither shows on the row: its clock
//! runs as if it worked.
//!
//! **What is read.** Each of the session's commands with a scope of its own
//! ([`run_live::session_scopes`]): its cgroup's `memory.pressure` (the
//! `full` line's `total`: microseconds in which all its tasks stood stalled
//! on memory), `cpu.stat`'s `usage_usec`, `memory.current`, `memory.high`
//! and `memory.events`' `high` (times it was throttled at its cap). A
//! command run plain (no cgroup: macOS, Windows) is passed by.
//!
//! **Windows of at least [`WINDOW_MS`].** Each look compares what it reads
//! with the start of the run's current window, kept in
//! `<feed dir>/progress/<session>.runs.json` with what was told; the first
//! window starts when the command did (the cgroup's counters start at 0 with
//! the scope), so a run starved for an hour is told on the first look. A
//! window is closed once it is [`WINDOW_MS`] long:
//! - **Starved**: all its tasks stalled on memory at least [`STARVED_PCT`]%
//!   of the window, at its cap (`memory.current` at [`AT_CAP_PCT`]% of
//!   `memory.high` or more, or throttled there in the window). One such
//!   window is told: a minute of it is sustained.
//! - **Quiet**: under [`QUIET_PERMILLE`]‰ of a core over consecutive
//!   windows spanning [`QUIET_MS`].
//!
//! Each is told once per run.
//!
//! **Two ways in, as the progress check** ([`crate::manage_progress`]): on
//! the dispatcher's own tool call (the plugin's hook) and from its `giverny
//! manage watch`, which ends printing it and so wakes an idle manager. Both
//! look through [`deliver`], at most once every [`LOOK_EVERY_MS`] between
//! them (the mtime of `progress/<session>.runs-look`), and share the state
//! file, so neither tells what the other told.
//!
//! **Giverny suggests, managers decide.** The line names the row, what was
//! measured and the commands that would fix it (`kill <run pid>`, `release`,
//! `claim --ram <more>`, run again); Giverny stops, releases and claims
//! nothing.

use std::path::{Path, PathBuf};

use giverny_core::limits::Mem;
use serde_json::{Map, Value, json};

use crate::manage::{self, Lock};
use crate::run_live::{self, ScopeRun};
use crate::{feed, resources};

/// The shortest window a look judges.
pub const WINDOW_MS: u64 = 60_000;
/// Starved: all its tasks stalled on memory this share of the window, in
/// percent (batch-build-4 stood at 21%; a healthy build under its cap at 0).
pub const STARVED_PCT: u64 = 10;
/// At its cap: `memory.current` at this share of `memory.high`, percent.
pub const AT_CAP_PCT: u64 = 90;
/// Quiet: under this much of one core, per mille (1%).
pub const QUIET_PERMILLE: u64 = 10;
/// …for this long.
pub const QUIET_MS: u64 = 15 * 60_000;
/// At most one look per session in this span (the watch's own pace).
pub const LOOK_EVERY_MS: u64 = 30_000;

/// What one look reads of a scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Sample {
    /// `memory.pressure`'s `full` total, microseconds.
    pub full_us: u64,
    /// `cpu.stat`'s `usage_usec`.
    pub cpu_us: u64,
    /// `memory.current`, bytes.
    pub current: u64,
    /// `memory.high`, bytes; `None` for `max`.
    pub high: Option<u64>,
    /// `memory.events`' `high`.
    pub high_events: u64,
}

/// `key=N` on the line starting `kind` of a PSI file.
fn psi_total(text: &str, kind: &str) -> Option<u64> {
    text.lines()
        .find(|l| l.split_whitespace().next() == Some(kind))?
        .split_whitespace()
        .find_map(|w| w.strip_prefix("total="))?
        .parse()
        .ok()
}

/// `name N` in a flat-keyed cgroup file (`cpu.stat`, `memory.events`).
fn field(text: &str, name: &str) -> Option<u64> {
    text.lines().find_map(|l| {
        let mut w = l.split_whitespace();
        (w.next() == Some(name)).then(|| w.next()?.parse().ok())?
    })
}

/// Read a scope's cgroup directory; `None` when it is gone or has no PSI.
pub fn read_scope(cg: &Path) -> Option<Sample> {
    let read = |f: &str| std::fs::read_to_string(cg.join(f)).ok();
    Some(Sample {
        full_us: read("memory.pressure").and_then(|t| psi_total(&t, "full"))?,
        cpu_us: read("cpu.stat").and_then(|t| field(&t, "usage_usec"))?,
        current: read("memory.current").and_then(|t| t.trim().parse().ok())?,
        high: read("memory.high").and_then(|t| t.trim().parse().ok()),
        high_events: read("memory.events")
            .and_then(|t| field(&t, "high"))
            .unwrap_or(0),
    })
}

/// What a closed window found on a run.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Finding {
    /// Stalled on memory at its cap since `since` (epoch ms).
    Starved {
        since: u64,
        full_pct: u64,
        cpu_pct: f64,
        current: u64,
        high: Option<u64>,
    },
    /// Next to no CPU since `since`.
    Quiet {
        since: u64,
        cpu_pct: f64,
        current: u64,
    },
}

const STARVED: &str = "starved";
const QUIET: &str = "quiet";

fn get(o: &Map<String, Value>, k: &str) -> Option<u64> {
    o.get(k).and_then(Value::as_u64)
}

/// One look at `runs` at `now`, against `state` (by run pid; see the
/// module's doc), reading each scope with `read`. Returns what is to be
/// told, each once per run, and leaves `state` as the next look needs it;
/// runs no longer going are dropped from it.
pub fn look(
    state: &mut Map<String, Value>,
    runs: &[ScopeRun],
    read: impl Fn(&Path) -> Option<Sample>,
    now: u64,
) -> Vec<(ScopeRun, Finding)> {
    state.retain(|pid, _| runs.iter().any(|r| r.pid.to_string() == *pid));
    let mut out = Vec::new();
    for run in runs {
        let Some(s) = read(&run.cgroup) else {
            continue;
        };
        let key = run.pid.to_string();
        let fresh = || {
            // The cgroup's counters started at 0 with the scope.
            let at = run.started_ms.filter(|t| *t <= now);
            let mut o = Map::new();
            o.insert("task".into(), json!(run.task));
            o.insert("at".into(), json!(at.unwrap_or(now)));
            if at.is_none() {
                o.insert("full_us".into(), json!(s.full_us));
                o.insert("cpu_us".into(), json!(s.cpu_us));
                o.insert("high_events".into(), json!(s.high_events));
            }
            Value::Object(o)
        };
        let entry = state.entry(key).or_insert_with(fresh);
        if entry.get("task").and_then(Value::as_str) != Some(run.task.as_str()) {
            *entry = fresh(); // a pid used again
        }
        let Some(o) = entry.as_object_mut() else {
            continue;
        };
        let at = get(o, "at").unwrap_or(now);
        let span_ms = now.saturating_sub(at);
        if span_ms < WINDOW_MS {
            continue;
        }
        let span_us = span_ms * 1000;
        let d = |k: &str, v: u64| v.saturating_sub(get(o, k).unwrap_or(0));
        let full_pct = d("full_us", s.full_us) * 100 / span_us;
        let cpu_us = d("cpu_us", s.cpu_us);
        let cpu_pct = cpu_us as f64 * 100.0 / span_us as f64;
        let throttled = d("high_events", s.high_events) > 0;
        let at_cap = s
            .high
            .is_some_and(|h| s.current.saturating_mul(100) >= h.saturating_mul(AT_CAP_PCT))
            || (throttled && s.high.is_some());
        let starved = full_pct >= STARVED_PCT && at_cap;
        let quiet = !starved && cpu_us * 1000 < span_us * QUIET_PERMILLE;
        for (name, on) in [(STARVED, starved), (QUIET, quiet)] {
            let k = format!("{name}_since");
            if on {
                o.entry(k).or_insert(json!(at));
            } else {
                o.remove(&k);
            }
        }
        o.insert("at".into(), json!(now));
        o.insert("full_us".into(), json!(s.full_us));
        o.insert("cpu_us".into(), json!(s.cpu_us));
        o.insert("high_events".into(), json!(s.high_events));
        let told = |o: &Map<String, Value>, name: &str| {
            o.get("told")
                .and_then(Value::as_array)
                .is_some_and(|t| t.iter().any(|v| v.as_str() == Some(name)))
        };
        let finding = if let Some(since) = get(o, "starved_since").filter(|_| !told(o, STARVED)) {
            Some((
                STARVED,
                Finding::Starved {
                    since,
                    full_pct,
                    cpu_pct,
                    current: s.current,
                    high: s.high,
                },
            ))
        } else {
            get(o, "quiet_since")
                .filter(|since| now.saturating_sub(*since) >= QUIET_MS && !told(o, QUIET))
                .map(|since| {
                    (
                        QUIET,
                        Finding::Quiet {
                            since,
                            cpu_pct,
                            current: s.current,
                        },
                    )
                })
        };
        if let Some((name, f)) = finding {
            let told = o.entry("told").or_insert(json!([]));
            if let Some(t) = told.as_array_mut() {
                t.push(json!(name));
            }
            out.push((run.clone(), f));
        }
    }
    out
}

fn mb(bytes: u64) -> Mem {
    Mem(bytes.div_ceil(1024 * 1024))
}

fn pct(p: f64) -> String {
    if p < 10.0 {
        format!("{p:.1}%")
    } else {
        format!("{p:.0}%")
    }
}

/// The line told for `f` on `run` at `now`; `log`, the row's log, when
/// there is one.
pub fn line(run: &ScopeRun, f: &Finding, now: u64, log: Option<&Path>) -> String {
    let task = &run.task;
    let pid = run.pid;
    let cmd = run
        .cmd
        .as_deref()
        .map_or("(command not recorded)".to_string(), manage::short_cmd);
    let span = |since: u64| feed::fmt_span((now.saturating_sub(since) / 1000) as i64);
    match *f {
        Finding::Starved {
            since,
            full_pct,
            cpu_pct,
            current,
            high,
        } => {
            let lease_mb = run.bound_mb.map(|b| b / 2).filter(|l| *l > 0);
            let held = match (high, lease_mb) {
                (Some(h), Some(l)) => format!(
                    "{} of the {} it is held to (twice its {} lease)",
                    mb(current),
                    mb(h),
                    Mem(l)
                ),
                (Some(h), None) => format!("{} of the {} it is held to", mb(current), mb(h)),
                (None, _) => mb(current).to_string(),
            };
            let more = Mem(lease_mb.map_or(4096, |l| (l * 2).max(1024)));
            format!(
                "Giverny: `{task}`'s command {cmd} is starved at its memory cap: for {} its \
                 processes all stood stalled on memory {full_pct}% of the time, at {held}, on {} \
                 of a core. Slowed at its cap, it is not killed: it crawls, and its row's clock \
                 runs on. To give it room: stop it (`kill {pid}`: `run` stops its scope and \
                 gives back a lease it claimed), then `giverny-manage release {task}`, \
                 `giverny-manage claim {task} --ram {more}`, and run it again (tell its worker \
                 so, if a worker runs it). Or let it crawl. Giverny stops nothing.",
                span(since),
                pct(cpu_pct),
            )
        }
        Finding::Quiet {
            since,
            cpu_pct,
            current,
        } => {
            let out = log.map_or(String::new(), |l| format!(" ({})", l.display()));
            let ran = run
                .started_ms
                .map_or(String::new(), |t| format!(", {} after it started", span(t)));
            format!(
                "Giverny: `{task}`'s command {cmd} has used next to no CPU for {} ({} of a core, \
                 {} of memory{ran}): stuck, or waiting on something? Look at its output{out}. \
                 `kill {pid}` stops it and all it started; or let it go on. Giverny stops \
                 nothing.",
                span(since),
                pct(cpu_pct),
                mb(current),
            )
        }
    }
}

/// `<feed dir>/progress/<session>.runs.json`: the looks' state.
fn state_path(feed_dir: &Path, session: &str) -> PathBuf {
    feed_dir
        .join(crate::manage_progress::DIR)
        .join(format!("{session}.runs.json"))
}

/// Whether `session`'s look is due at `now`: none within
/// [`LOOK_EVERY_MS`] of the last, timed by the mtime of
/// `progress/<session>.runs-look`, set to `now` when it says yes.
fn look_due(feed_dir: &Path, session: &str, now: u64) -> bool {
    let marker = feed_dir
        .join(crate::manage_progress::DIR)
        .join(format!("{session}.runs-look"));
    let last = std::fs::metadata(&marker)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64);
    if last.is_some_and(|t| t <= now && now - t < LOOK_EVERY_MS) {
        return false;
    }
    let _ = std::fs::create_dir_all(marker.parent().unwrap_or(feed_dir));
    if let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&marker)
    {
        let _ = f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(now));
    }
    true
}

fn safe(session: &str) -> bool {
    !session.is_empty()
        && session
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// What one look found on `session`'s commands.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Looked {
    /// The lines to tell, joined.
    pub told: Option<String>,
    /// Some of the session's commands still run (with a scope or not): the
    /// watch has something to watch.
    pub running: bool,
}

/// The look, for the dispatcher's hook and its watch (see the module's
/// doc): `feed_dir` is the feed directory, the runs beside its ledger.
pub fn deliver(feed_dir: &Path, session: &str, now: u64) -> Looked {
    deliver_with(feed_dir, session, now, read_scope)
}

/// [`deliver`], each scope read by `read`.
pub fn deliver_with(
    feed_dir: &Path,
    session: &str,
    now: u64,
    read: impl Fn(&Path) -> Option<Sample>,
) -> Looked {
    if !safe(session) {
        return Looked::default();
    }
    let runs_dir = run_live::runs_dir(&resources::ledger_path(feed_dir));
    let path = state_path(feed_dir, session);
    let running = !run_live::session_runs(&runs_dir, session).is_empty();
    if !running {
        let _ = std::fs::remove_file(&path);
        return Looked::default();
    }
    if !look_due(feed_dir, session, now) {
        return Looked {
            told: None,
            running,
        };
    }
    let runs = run_live::session_scopes(&runs_dir, session);
    let Ok(_lock) = Lock::take(&path) else {
        return Looked {
            told: None,
            running,
        };
    };
    let mut state = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| match v {
            Value::Object(o) => Some(o),
            _ => None,
        })
        .unwrap_or_default();
    let before = state.clone();
    let found = look(&mut state, &runs, read, now);
    if state != before {
        let _ = manage::write(&path, &Value::Object(state));
    }
    let feed_file = manage::file_for(feed_dir, session);
    let logs = crate::run_log::logs_dir(feed_dir, &feed_file);
    let lines: Vec<String> = found
        .iter()
        .map(|(run, f)| {
            let log = crate::run_log::log_file(&logs, &run.task);
            line(run, f, now, log.is_file().then_some(log.as_path()))
        })
        .collect();
    Looked {
        told: (!lines.is_empty()).then(|| lines.join("\n\n")),
        running,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 1_790_000_000_000;
    const S: u64 = 1000;
    const G: u64 = 1024 * 1024 * 1024;

    fn run(pid: u32, task: &str) -> ScopeRun {
        ScopeRun {
            task: task.into(),
            pid,
            cgroup: PathBuf::from(format!("/cg/{pid}")),
            started_ms: Some(T0),
            cmd: Some("cargo build --release".into()),
            bound_mb: Some(2048),
        }
    }

    #[test]
    fn the_cgroup_files_are_read() {
        let p = "some avg10=0.00 avg60=0.00 avg300=0.00 total=14693499\n\
                 full avg10=1.00 avg60=21.00 avg300=0.00 total=13399351\n";
        assert_eq!(psi_total(p, "full"), Some(13_399_351));
        assert_eq!(psi_total(p, "some"), Some(14_693_499));
        let c = "usage_usec 10008964514\nuser_usec 5219483295\n";
        assert_eq!(field(c, "usage_usec"), Some(10_008_964_514));
        let e = "low 0\nhigh 37\nmax 0\noom 0\n";
        assert_eq!(field(e, "high"), Some(37));
        assert_eq!(field(e, "nope"), None);
    }

    /// A run held at its cap and stalled on memory a fifth of the time is
    /// told once, after a minute of it, naming the row and the fix; a
    /// healthy run beside it is not.
    #[test]
    fn a_starved_run_is_told_once_and_a_healthy_one_never() {
        let starved = run(10, "batch-build-4");
        let healthy = run(11, "tests");
        let runs = vec![starved.clone(), healthy.clone()];
        let mut state = Map::new();
        // `t` seconds in: the starved one stalled 21% of the time, at 2G of
        // its 2G cap, on a quarter of a core; the healthy one well under its
        // cap, on two cores, never stalled.
        let at = |t: u64| {
            move |cg: &Path| {
                Some(if cg.ends_with("10") {
                    Sample {
                        full_us: t * 210_000,
                        cpu_us: t * 270_000,
                        current: 2 * G - 1024,
                        high: Some(2 * G),
                        high_events: t,
                    }
                } else {
                    Sample {
                        full_us: 0,
                        cpu_us: t * 2_000_000,
                        current: G / 2,
                        high: Some(2 * G),
                        high_events: 0,
                    }
                })
            }
        };
        assert!(
            look(&mut state, &runs, at(30), T0 + 30 * S).is_empty(),
            "under a minute"
        );
        let told = look(&mut state, &runs, at(70), T0 + 70 * S);
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].0.task, "batch-build-4");
        let Finding::Starved { full_pct, .. } = told[0].1 else {
            panic!("{told:?}");
        };
        assert_eq!(full_pct, 21);
        let l = line(&told[0].0, &told[0].1, T0 + 70 * S, None);
        for want in [
            "`batch-build-4`",
            "starved at its memory cap",
            "21% of the time",
            "2G of the 2G it is held to (twice its 1G lease)",
            "`kill 10`",
            "`giverny-manage release batch-build-4`",
            "`giverny-manage claim batch-build-4 --ram 2G`",
            "Giverny stops nothing",
        ] {
            assert!(l.contains(want), "{want:?} in {l}");
        }
        // Told once.
        assert!(look(&mut state, &runs, at(140), T0 + 140 * S).is_empty());
        // A run gone is dropped from the state.
        look(&mut state, &runs[1..], at(200), T0 + 200 * S);
        assert!(!state.contains_key("10"));
    }

    /// The same stall well under its cap is the slice's or the machine's,
    /// not its lease's: not told as starved.
    #[test]
    fn a_stall_under_the_cap_is_not_starved() {
        let runs = vec![run(12, "t")];
        let mut state = Map::new();
        let read = |_: &Path| {
            Some(Sample {
                full_us: 30 * 1_000_000,
                cpu_us: 60 * 1_000_000,
                current: G,
                high: Some(2 * G),
                high_events: 0,
            })
        };
        assert!(look(&mut state, &runs, read, T0 + 90 * S).is_empty());
    }

    /// A run on next to no CPU is told once it has been so for 15 minutes.
    #[test]
    fn a_quiet_run_is_told_after_fifteen_minutes() {
        let runs = vec![run(13, "fetch")];
        let mut state = Map::new();
        let read = |cpu_us: u64| {
            move |_: &Path| {
                Some(Sample {
                    full_us: 0,
                    cpu_us,
                    current: 300 * 1024 * 1024,
                    high: Some(2 * G),
                    high_events: 0,
                })
            }
        };
        // Busy for its first two minutes, then quiet.
        assert!(look(&mut state, &runs, read(100_000_000), T0 + 120 * S).is_empty());
        for m in 3..=16 {
            let got = look(&mut state, &runs, read(100_000_000), T0 + m * 60 * S);
            assert!(got.is_empty(), "{m}m: {got:?}");
        }
        let got = look(&mut state, &runs, read(100_000_000), T0 + 17 * 60 * S);
        assert_eq!(got.len(), 1, "{got:?}");
        let l = line(&got[0].0, &got[0].1, T0 + 17 * 60 * S, None);
        assert!(l.contains("next to no CPU for 15m"), "{l}");
        assert!(l.contains("`kill 13`"), "{l}");
        assert!(look(&mut state, &runs, read(100_000_000), T0 + 30 * 60 * S).is_empty());
    }

    /// Through the files, as the hook and the watch read them: a scope at
    /// its cap and under pressure is told within a look or two of a minute;
    /// looks closer than 30 s apart are one.
    #[cfg(target_os = "linux")]
    #[test]
    fn deliver_reads_the_scope_and_tells_its_manager() {
        let feeds = std::env::temp_dir().join(format!("giverny-577-health-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&feeds);
        let runs = run_live::runs_dir(&resources::ledger_path(&feeds));
        std::fs::create_dir_all(&runs).unwrap();
        let cg = feeds.join("cg");
        std::fs::create_dir_all(&cg).unwrap();
        let stats = runs.join("1-0.stats");
        std::fs::write(&stats, format!("started\ncgroup {}\n", cg.display())).unwrap();
        let cmd = ["cargo".to_string(), "build".to_string()];
        let _live = run_live::register_bound(&stats, "bb", "s1", T0, Some(2048), &cmd).unwrap();
        let write = |t: u64, full_us: u64| {
            let f = |n: &str, s: String| std::fs::write(cg.join(n), s).unwrap();
            f(
                "memory.pressure",
                format!(
                    "some avg10=0 avg60=0 avg300=0 total={full_us}\nfull avg10=0 avg60=0 avg300=0 total={full_us}\n"
                ),
            );
            f("cpu.stat", format!("usage_usec {}\n", t * 250_000));
            f("memory.current", format!("{}\n", 2 * G - 4096));
            f("memory.high", format!("{}\n", 2 * G));
            f("memory.events", "low 0\nhigh 5\n".into());
        };
        write(40, 0);
        let none = deliver(&feeds, "s1", T0 + 40 * S);
        assert!(none.running && none.told.is_none(), "{none:?}");
        write(65, 20_000_000);
        assert_eq!(
            deliver(&feeds, "s1", T0 + 65 * S).told,
            None,
            "a look 25 s after the last waits"
        );
        write(75, 20_000_000);
        let told = deliver(&feeds, "s1", T0 + 75 * S).told.expect("told");
        assert!(told.contains("`bb`'s command `cargo build`"), "{told}");
        assert!(told.contains("giverny-manage claim bb --ram 2G"), "{told}");
        assert_eq!(deliver(&feeds, "s1", T0 + 120 * S).told, None, "once");
        // Another session hears nothing of it.
        assert_eq!(deliver(&feeds, "s2", T0 + 200 * S), Looked::default());
        let _ = std::fs::remove_dir_all(&feeds);
    }
}
