//! Heavy work a tab runs on no task's row (giverny#559): told to the
//! session that runs it, and to its manager, never stopped.
//!
//! Ita, on work that kept running "outside of our limits": the slice held
//! it, but the rows did not. A Bash command run straight in a tab (a
//! profiler, a build, a big script), not through `giverny-manage run
//! <task>`, holds no lease: the resource ledger grants leases as if it
//! were not there, and no row shows it. The guard ([`crate::bash_guard`])
//! only sees a command's words, and the escape sweep
//! ([`crate::escapes::Sweep`]) only work that leaves the slice, so neither
//! told anyone.
//!
//! **What is heavy.** Each command a claude runs (a child of the claude
//! that is no claude: Claude Code's Bash wrapper, with all below it), less
//! whatever sits in a `run` scope, is measured each sampler pass. It is
//! heavy once it has used [`HEAVY_CORES`] on average over the last
//! [`HEAVY_MS`], or holds [`HEAVY_RAM_KB`] at once. Each command is found
//! once ([`Watch::tick`]); a short burst (a test run, a grep) never is.
//! A command that detached itself (`nohup x &`) is no claude's child any
//! more: the trees [`crate::detached`] finds are measured the same way
//! (giverny#583).
//!
//! **Who is told.** The session the command's wrapper names
//! (`CLAUDE_CODE_SESSION_ID`, else the claude's registry file). A worker's
//! command (its Bash call matched to it, [`crate::worker_pids`]) is told
//! twice: to the worker on its next tool call, and to the dispatcher, its
//! manager, on its own next call or prompt, since the manager decides what
//! happens to it. The session's own command is told to the dispatcher.
//! Giverny suggests, managers decide: nothing here stops, moves or slows
//! anything.
//!
//! **File:** `<feed dir>/unrowed/<session>.json`, the commands found and
//! not yet told to all they are for; there only while one is.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::detached::Tree;
use crate::escapes::Look;
use crate::manage::{self, Lock};
use crate::session_use::{Proc, subtree};

/// The directory under the feed dir.
pub const DIR: &str = "unrowed";

/// Cores used on average over [`HEAVY_MS`] that make a command heavy.
pub const HEAVY_CORES: f64 = 1.5;

/// The span [`HEAVY_CORES`] is averaged over.
pub const HEAVY_MS: u64 = 120_000;

/// Memory held at once that makes a command heavy: 4 GiB, in KiB.
pub const HEAVY_RAM_KB: u64 = 4 * 1024 * 1024;

/// A found command not told to any it is for in this long is dropped (its
/// worker gone, its session closed).
const KEEP_MS: u64 = 24 * 3_600_000;

/// How many found commands one session's file keeps.
const FOUND_MAX: usize = 20;

/// One heavy command on no row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Heavy {
    /// The busiest process of the command, and its start (clock ticks
    /// after boot): which process.
    pub pid: u32,
    pub start: u64,
    /// Its command line.
    pub cmd: String,
    /// The worker that ran it, by agent id; `None` for the session's own.
    #[serde(default)]
    pub agent: Option<String>,
    /// Cores used on average over [`HEAVY_MS`] when found.
    pub cores: f64,
    /// Memory the command held when found, MiB.
    pub mem_mb: u64,
    /// How long the command had run when found.
    pub ran_ms: u64,
    pub seen_ms: u64,
    /// Told to the dispatcher (the manager, or the session itself).
    #[serde(default)]
    pub told_main: bool,
    /// Told to its worker; there is none to tell for the session's own.
    #[serde(default)]
    pub told_worker: bool,
}

impl Heavy {
    fn done(&self) -> bool {
        self.told_main && (self.agent.is_none() || self.told_worker)
    }
}

/// One command, measured pass by pass.
#[derive(Debug, Default)]
struct Track {
    first_ms: u64,
    /// Each pass's `(at, cpu ms spent since the pass before)`, the last
    /// [`HEAVY_MS`] of them.
    spent: VecDeque<(u64, u64)>,
    found: bool,
}

/// The sampler's watch, each pass ([`crate::tab_cap::Adopter::unrowed`]).
#[derive(Debug, Default)]
pub struct Watch {
    /// By the command's wrapper, `(pid, start)`.
    tracks: HashMap<(u32, u64), Track>,
}

impl Watch {
    /// One pass: the commands that became heavy since the last, each with
    /// its session. `spent` is each process's CPU ticks since the last
    /// pass; `runs` every process in a `run` scope; `agents` each worker's
    /// processes; `detached` the commands that left their claude's tree.
    #[allow(clippy::too_many_arguments)]
    pub fn tick(
        &mut self,
        procs: &[Proc],
        spent: &HashMap<u32, u64>,
        ticks_per_s: u64,
        claudes: &HashSet<u32>,
        runs: &HashSet<u32>,
        agents: &HashMap<String, HashSet<u32>>,
        detached: &[Tree],
        look: &dyn Look,
        now_ms: u64,
    ) -> Vec<(String, Heavy)> {
        let alive: HashSet<(u32, u64)> = procs.iter().map(|p| (p.pid, p.start)).collect();
        self.tracks.retain(|k, _| alive.contains(k));
        let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
        let per_s = ticks_per_s.max(1);
        let mut out = Vec::new();
        let below = procs
            .iter()
            .filter(|p| claudes.contains(&p.ppid) && !claudes.contains(&p.pid))
            .map(|p| (p, None));
        let left = detached
            .iter()
            .filter_map(|t| Some((*by_pid.get(&t.pid)?, Some(t))));
        for (root, detached) in below.chain(left) {
            let tree: Vec<u32> = subtree(procs, root.pid)
                .into_iter()
                .filter(|p| !runs.contains(p) && !claudes.contains(p))
                .collect();
            let ticks: u64 = tree.iter().filter_map(|p| spent.get(p)).sum();
            let mem_kb: u64 = tree
                .iter()
                .filter_map(|p| by_pid.get(p))
                .map(|p| p.mem_kb)
                .sum();
            let track = self
                .tracks
                .entry((root.pid, root.start))
                .or_insert_with(|| Track {
                    first_ms: now_ms,
                    ..Track::default()
                });
            track.spent.push_back((now_ms, ticks * 1000 / per_s));
            while track
                .spent
                .front()
                .is_some_and(|(at, _)| now_ms.saturating_sub(*at) >= HEAVY_MS)
            {
                track.spent.pop_front();
            }
            if track.found {
                continue;
            }
            let ran_ms = now_ms.saturating_sub(track.first_ms);
            let cpu_ms: u64 = track.spent.iter().map(|(_, ms)| ms).sum();
            let cores = cpu_ms as f64 / HEAVY_MS as f64;
            let busy = ran_ms >= HEAVY_MS && cores >= HEAVY_CORES;
            if !busy && mem_kb < HEAVY_RAM_KB {
                continue;
            }
            track.found = true;
            let session = match detached {
                Some(t) => Some(t.session.clone()),
                None => look.environ(root.pid).and_then(|e| e.session).or_else(|| {
                    let claude = by_pid.get(&root.ppid)?;
                    look.session_of(claude.pid, claude.start)
                }),
            };
            let Some(session) = session else { continue };
            // The busiest process names it: the wrapper is only a shell.
            let top = tree
                .iter()
                .filter(|p| **p != root.pid)
                .filter_map(|p| by_pid.get(p))
                .max_by_key(|p| p.ticks)
                .copied()
                .unwrap_or(root);
            let agent = match detached {
                Some(t) => t.agent.clone(),
                None => agents
                    .iter()
                    .find(|(_, pids)| pids.contains(&root.pid))
                    .map(|(a, _)| a.clone()),
            };
            out.push((
                session,
                Heavy {
                    pid: top.pid,
                    start: top.start,
                    cmd: look
                        .cmdline(top.pid)
                        .unwrap_or_else(|| format!("pid {}", top.pid)),
                    agent,
                    cores: if ran_ms >= HEAVY_MS {
                        cores
                    } else {
                        cpu_ms as f64 / ran_ms.max(1) as f64
                    },
                    mem_mb: mem_kb / 1024,
                    ran_ms,
                    seen_ms: now_ms,
                    told_main: false,
                    told_worker: false,
                },
            ));
        }
        out
    }
}

fn safe(session: &str) -> bool {
    !session.is_empty()
        && session.len() <= 128
        && session
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// `<feed dir>/unrowed/<session>.json`.
pub fn path(feed_dir: &Path, session: &str) -> PathBuf {
    feed_dir.join(DIR).join(format!("{session}.json"))
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Doc {
    #[serde(default)]
    found: Vec<Heavy>,
}

fn read(file: &Path) -> Doc {
    std::fs::read(file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Write `doc`, or remove the file when nothing in it is left to tell.
fn keep(file: &Path, doc: &Doc) {
    if doc.found.is_empty() {
        let _ = std::fs::remove_file(file);
    } else {
        let _ = manage::write(file, &json!(doc));
    }
}

/// Add what the sampler found to its sessions' files, each process once.
pub fn record(feed_dir: &Path, found: &[(String, Heavy)]) {
    let mut by: HashMap<&str, Vec<&Heavy>> = HashMap::new();
    for (s, h) in found {
        if safe(s) {
            by.entry(s.as_str()).or_default().push(h);
        }
    }
    if by.is_empty() || std::fs::create_dir_all(feed_dir.join(DIR)).is_err() {
        return;
    }
    for (session, hs) in by {
        let file = path(feed_dir, session);
        let Ok(_lock) = Lock::take(&file) else {
            continue;
        };
        let mut doc = read(&file);
        for h in hs {
            if !doc
                .found
                .iter()
                .any(|d| d.pid == h.pid && d.start == h.start)
            {
                doc.found.push(h.clone());
            }
        }
        let over = doc.found.len().saturating_sub(FOUND_MAX);
        doc.found.drain(..over);
        keep(&file, &doc);
    }
}

/// What the session's call is told of its heavy commands on no row, once
/// each: `agent` is the calling worker's id, `None` for the dispatcher's
/// own call or prompt. A `stat` when there is no file.
pub fn deliver(feed_dir: &Path, session: &str, agent: Option<&str>, now_ms: u64) -> Option<String> {
    if !safe(session) {
        return None;
    }
    let file = path(feed_dir, session);
    std::fs::metadata(&file).ok()?;
    let _lock = Lock::take(&file).ok()?;
    let mut doc = read(&file);
    let mut said = Vec::new();
    for h in &mut doc.found {
        match agent {
            None if !h.told_main => {
                h.told_main = true;
                said.push(told_main(h));
            }
            Some(a) if !h.told_worker && h.agent.as_deref() == Some(a) => {
                h.told_worker = true;
                said.push(told_worker(h));
            }
            _ => {}
        }
    }
    let before = doc.found.len();
    doc.found
        .retain(|h| !h.done() && now_ms.saturating_sub(h.seen_ms) < KEEP_MS);
    if !said.is_empty() || doc.found.len() != before {
        keep(&file, &doc);
    }
    (!said.is_empty()).then(|| said.join("\n\n"))
}

/// The command, as a line says it.
fn what(h: &Heavy) -> String {
    format!(
        "pid {} `{}` has used {:.1} cores on average and holds {}M, {} min in",
        h.pid,
        crate::strays::quote(&h.cmd),
        h.cores,
        h.mem_mb,
        h.ran_ms.div_ceil(60_000)
    )
}

const UNCOUNTED: &str = "It runs on no task's row: not through `giverny-manage run`, so it \
     holds no lease, the management panel shows it on no task, and the resource ledger \
     grants leases as if it were not there.";

/// To the dispatcher: the session's own command, or one of its worker's.
fn told_main(h: &Heavy) -> String {
    match &h.agent {
        Some(a) => format!(
            "Giverny: your worker {a}'s command {}. {UNCOUNTED} Your call, as its \
             manager: let it finish, or have the worker run work like it as \
             `giverny-manage run <task> -- <command>` (claim RAM first with \
             `giverny-manage claim <task> --ram <size>`). Giverny does not stop it.",
            what(h)
        ),
        None => format!(
            "Giverny: this session's command {}. {UNCOUNTED} If it is a task's work, run \
             work like it as `giverny-manage run <task> -- <command>`; if it is meant to \
             run here in the tab, carry on. Giverny does not stop it.",
            what(h)
        ),
    }
}

/// To the worker that ran it.
fn told_worker(h: &Heavy) -> String {
    format!(
        "Giverny: your command {}. {UNCOUNTED} Run heavy work as `giverny-manage run \
         <task> -- <command>` (claim RAM first with `giverny-manage claim <task> --ram \
         <size>`). Your manager has been told too; Giverny does not stop it.",
        what(h)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::escapes::Env;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("giverny-unrowed-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    struct Fake {
        session: HashMap<u32, String>,
    }

    impl Look for Fake {
        fn cgroup(&self, _pid: u32) -> Option<String> {
            None
        }
        fn environ(&self, pid: u32) -> Option<Env> {
            Some(Env {
                session: self.session.get(&pid).cloned(),
                ..Env::default()
            })
        }
        fn cmdline(&self, pid: u32) -> Option<String> {
            Some(format!("cmd-{pid}"))
        }
        fn session_of(&self, _claude: u32, _start: u64) -> Option<String> {
            Some("s-claude".into())
        }
    }

    fn proc(pid: u32, ppid: u32, ticks: u64, mem_kb: u64) -> Proc {
        Proc {
            pid,
            ppid,
            ticks,
            mem_kb,
            start: pid as u64,
        }
    }

    /// claude 10; its Bash wrapper 20 running 21 (busy) and a run scope's
    /// 30 under wrapper 25.
    fn table(mem21: u64) -> Vec<Proc> {
        vec![
            proc(10, 1, 0, 400_000),
            proc(20, 10, 0, 3_000),
            proc(21, 20, 900, mem21),
            proc(25, 10, 0, 3_000),
            proc(30, 25, 900, 1_000_000),
        ]
    }

    /// `passes` passes 10 s apart, each with `per_pass` ticks (100 a
    /// second) on 21 and 30.
    fn run(
        w: &mut Watch,
        passes: u64,
        per_pass: u64,
        agents: &HashMap<String, HashSet<u32>>,
    ) -> Vec<(String, Heavy)> {
        let look = Fake {
            session: HashMap::from([(20, "s1".to_string())]),
        };
        let claudes = HashSet::from([10]);
        let runs = HashSet::from([30]);
        let spent = HashMap::from([(21, per_pass), (30, per_pass)]);
        let mut out = Vec::new();
        for i in 0..passes {
            out.extend(w.tick(
                &table(500_000),
                &spent,
                100,
                &claudes,
                &runs,
                agents,
                &[],
                &look,
                1_000_000 + i * 10_000,
            ));
        }
        out
    }

    #[test]
    fn sustained_cpu_off_row_is_found_once() {
        let mut w = Watch::default();
        // 2 cores (2000 ticks per 10 s): heavy once 2 minutes have passed.
        let found = run(&mut w, 30, 2_000, &HashMap::new());
        assert_eq!(found.len(), 1, "{found:?}");
        let (s, h) = &found[0];
        assert_eq!(s, "s1");
        assert_eq!(h.pid, 21, "the busy process names it, not the wrapper");
        assert_eq!(h.agent, None);
        assert!(h.cores >= HEAVY_CORES, "{h:?}");
        assert!(h.ran_ms >= HEAVY_MS);
    }

    #[test]
    fn a_run_scope_and_a_short_burst_are_not() {
        let mut w = Watch::default();
        // 1 core: under the line; the run scope's 30 is not counted.
        assert!(run(&mut w, 30, 1_000, &HashMap::new()).is_empty());
        // 3 cores, but for a minute only.
        let mut w = Watch::default();
        assert!(run(&mut w, 6, 3_000, &HashMap::new()).is_empty());
    }

    /// giverny#583: a detached tree, under no claude, is measured too, and
    /// told once, its session and worker those it was adopted with.
    #[test]
    fn a_detached_tree_is_found_once() {
        let procs = vec![
            proc(10, 1, 0, 400_000),
            proc(50, 1, 0, 3_000),
            proc(51, 50, 900, 500_000),
            proc(60, 1, 900, 500_000), // nobody's
        ];
        let tree = Tree {
            pid: 50,
            session: "s1".into(),
            agent: Some("a1".into()),
        };
        let look = Fake {
            session: HashMap::new(),
        };
        let mut w = Watch::default();
        let mut found = Vec::new();
        for i in 0..30u64 {
            found.extend(w.tick(
                &procs,
                &HashMap::from([(51, 2_000), (60, 2_000)]),
                100,
                &HashSet::from([10]),
                &HashSet::new(),
                &HashMap::new(),
                std::slice::from_ref(&tree),
                &look,
                1_000_000 + i * 10_000,
            ));
        }
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, "s1");
        assert_eq!(found[0].1.pid, 51);
        assert_eq!(found[0].1.agent.as_deref(), Some("a1"));
    }

    #[test]
    fn big_memory_is_found_at_once_with_its_worker() {
        let mut w = Watch::default();
        let look = Fake {
            session: HashMap::new(),
        };
        let agents = HashMap::from([("a1".to_string(), HashSet::from([20, 21]))]);
        let found = w.tick(
            &table(5 * 1024 * 1024),
            &HashMap::new(),
            100,
            &HashSet::from([10]),
            &HashSet::from([30]),
            &agents,
            &[],
            &look,
            5_000,
        );
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].0, "s-claude",
            "the claude's session, with none in the env"
        );
        assert_eq!(found[0].1.agent.as_deref(), Some("a1"));
    }

    #[test]
    fn a_workers_command_is_told_to_it_and_to_its_manager_once_each() {
        let dir = scratch("told");
        let h = Heavy {
            pid: 21,
            start: 21,
            cmd: "node --cpu-prof x.mts".into(),
            agent: Some("a1".into()),
            cores: 1.6,
            mem_mb: 700,
            ran_ms: 130_000,
            seen_ms: 1_000,
            told_main: false,
            told_worker: false,
        };
        record(dir.as_path(), &[("s1".into(), h.clone()), ("s1".into(), h)]);
        let f = path(dir.as_path(), "s1");
        assert!(f.is_file());
        assert_eq!(deliver(dir.as_path(), "s1", Some("other"), 2_000), None);
        let worker = deliver(dir.as_path(), "s1", Some("a1"), 2_000).unwrap();
        assert!(
            worker.contains("your command pid 21 `node --cpu-prof x.mts`"),
            "{worker}"
        );
        assert!(worker.contains("giverny-manage run"), "{worker}");
        assert_eq!(deliver(dir.as_path(), "s1", Some("a1"), 2_000), None);
        let main = deliver(dir.as_path(), "s1", None, 2_000).unwrap();
        assert!(main.contains("your worker a1's command"), "{main}");
        assert!(main.contains("Giverny does not stop it"), "{main}");
        assert!(!f.exists(), "told to both: the file goes");
        assert_eq!(deliver(dir.as_path(), "s1", None, 2_000), None);
    }

    #[test]
    fn the_sessions_own_is_told_to_the_dispatcher_only() {
        let dir = scratch("own");
        let h = Heavy {
            pid: 7,
            start: 7,
            cmd: "cargo build".into(),
            agent: None,
            cores: 3.0,
            mem_mb: 1500,
            ran_ms: 120_000,
            seen_ms: 1_000,
            told_main: false,
            told_worker: false,
        };
        record(dir.as_path(), &[("s2".into(), h)]);
        assert_eq!(deliver(dir.as_path(), "s2", Some("a1"), 2_000), None);
        let main = deliver(dir.as_path(), "s2", None, 2_000).unwrap();
        assert!(
            main.starts_with("Giverny: this session's command pid 7"),
            "{main}"
        );
        assert!(
            main.contains("3.0 cores") && main.contains("1500M, 2 min in"),
            "{main}"
        );
        assert!(!path(dir.as_path(), "s2").exists());
    }

    #[test]
    fn an_untold_one_expires() {
        let dir = scratch("expire");
        let h = Heavy {
            pid: 7,
            start: 7,
            cmd: "x".into(),
            agent: Some("gone".into()),
            cores: 3.0,
            mem_mb: 1,
            ran_ms: 120_000,
            seen_ms: 1_000,
            told_main: true,
            told_worker: false,
        };
        record(dir.as_path(), &[("s3".into(), h)]);
        assert_eq!(deliver(dir.as_path(), "s3", None, 1_000 + KEEP_MS), None);
        assert!(!path(dir.as_path(), "s3").exists());
    }
}
