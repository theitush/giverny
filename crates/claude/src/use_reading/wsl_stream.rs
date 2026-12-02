//! The Windows app's figures for its tabs in WSL (giverny#546).
//!
//! The native Windows app runs its tabs inside WSL, where `/proc`, the
//! cgroups of `giverny manage run` and the claudes' worker commands are.
//! None of it can be read well from Windows: `\\wsl.localhost\…\proc` costs
//! tens of milliseconds a file, and a pass reads thousands. So the pass is
//! taken where the processes are, by a Linux Giverny in the distribution
//! (`giverny use-stream`, the same binary the plugin's `giverny-manage`
//! runs there), with the very sampler the Linux app uses, and sent to the
//! app as one JSON [`Reading`] a line, a second apart, over the `wsl.exe`
//! that started it ([`Streams`], one per distribution with a tab in it).
//! That costs one process for as long as the app runs, not a `wsl.exe`
//! launch a second, and no thread of the UI's waits on it.
//!
//! Two things differ from the Linux app's pass:
//!
//! - **Rooted at the tabs.** A tab's shell is not a child of the sampler,
//!   so there is no app's tree to walk. Every process Giverny started
//!   carries `GIVERNY_TAB_ID` (a background job's daemon aside, whose id is
//!   whichever tab started it: giverny#244); the topmost of each tab's are
//!   hung under a stand-in for the tab, the stand-ins under one for the
//!   app ([`graft`]), and the pass is taken as the Linux app's is. Its tabs
//!   are then keyed by tab id ([`Reading::by_tab`]), which the app matches
//!   to its tabs, as their Windows shell pids (`wsl.exe`'s) cannot be.
//! - **What else the app cannot see:** who holds each background shell's
//!   output file ([`Reading::held`], for [`crate::bg_shells`]), and the
//!   machine the shares are of, WSL's VM ([`Reading::machine`]).
//!
//! A distribution with no Linux Giverny, or one too old to know
//! `use-stream`, answers nothing: its stream ends and is tried again a
//! minute later, and the app shows no figures for it, as before.

#[cfg(target_os = "linux")]
use std::collections::HashSet;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::{Proc, Reading, Use};
#[cfg(target_os = "linux")]
use super::{Sampler, Size};

/// The stand-in for the app at the root of the tabs ([`graft`]). Real pids
/// stay under 2²² on Linux, so the stand-ins, counted down from here, are
/// never one.
pub const APP: u32 = u32::MAX;

/// The tab a process belongs to, from its environment (NUL-separated, as
/// `/proc/<pid>/environ`): its `GIVERNY_TAB_ID`, unless it is a background
/// job's (`CLAUDE_JOB_DIR`), whose id is whichever tab started the job's
/// daemon (giverny#244).
pub fn tab_of_environ(env: &[u8]) -> Option<String> {
    let mut tab = None;
    for kv in env.split(|b| *b == 0) {
        if kv.starts_with(b"CLAUDE_JOB_DIR=") {
            return None;
        }
        if let Some(v) = kv.strip_prefix(b"GIVERNY_TAB_ID=")
            && !v.is_empty()
        {
            tab = Some(String::from_utf8_lossy(v).into_owned());
        }
    }
    tab
}

/// Hang each tab's topmost processes (those in `tab_of` whose parent is not
/// the same tab's) under a stand-in for the tab, and the stand-ins under
/// [`APP`], so the tabs are [`APP`]'s children as a Linux app's shells are
/// its own. `skip` (the sampler itself) is left where it is. Returns each
/// stand-in's tab.
pub fn graft(
    procs: &mut Vec<Proc>,
    tab_of: &HashMap<u32, String>,
    skip: u32,
) -> BTreeMap<u32, String> {
    let ids: BTreeSet<&String> = tab_of.values().collect();
    let stand_ins: BTreeMap<u32, String> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| (APP - 1 - i as u32, (*id).clone()))
        .collect();
    let by_id: HashMap<&str, u32> = stand_ins.iter().map(|(p, id)| (id.as_str(), *p)).collect();
    for p in procs.iter_mut().filter(|p| p.pid != skip) {
        let Some(id) = tab_of.get(&p.pid) else {
            continue;
        };
        if tab_of.get(&p.ppid) == Some(id) {
            continue;
        }
        if let Some(&s) = by_id.get(id.as_str()) {
            p.ppid = s;
        }
    }
    let stand_in = |pid, ppid| Proc {
        pid,
        ppid,
        ticks: 0,
        mem_kb: 0,
        start: 0,
    };
    procs.extend(stand_ins.keys().map(|&pid| stand_in(pid, APP)));
    procs.push(stand_in(APP, 0));
    stand_ins
}

/// A pass over [`graft`]ed processes, keyed for the app: its tabs (and
/// those running a command) by tab id, from the stand-ins.
pub fn rekey(r: &mut Reading, stand_ins: &BTreeMap<u32, String>) {
    r.app = 0;
    r.by_tab = std::mem::take(&mut r.tabs)
        .into_iter()
        .filter_map(|(pid, u)| Some((stand_ins.get(&pid)?.clone(), u)))
        .collect();
    r.command_tabs = std::mem::take(&mut r.commands)
        .into_iter()
        .filter_map(|pid| stand_ins.get(&pid).cloned())
        .collect();
}

/// A background shell's output file (`…/<session>/tasks/<id>.output`) as
/// [`Reading::held`] keys it: `<session>/<id>`.
pub fn output_key(target: &str) -> Option<String> {
    let rest = target.strip_suffix(".output")?;
    let (dir, id) = rest.rsplit_once('/')?;
    let dir = dir.strip_suffix("/tasks")?;
    let session = dir.rsplit('/').next()?;
    (!session.is_empty() && !id.is_empty()).then(|| format!("{session}/{id}"))
}

/// Two disjoint groups' use together.
fn plus(a: Use, b: Use) -> Use {
    fn sum<T: std::ops::Add<Output = T>>(x: Option<T>, y: Option<T>) -> Option<T> {
        match (x, y) {
            (Some(x), Some(y)) => Some(x + y),
            (x, y) => x.or(y),
        }
    }
    Use {
        cpu_pct: (a.cpu_pct + b.cpu_pct).min(100),
        mem_mb: a.mem_mb + b.mem_mb,
        gpu_mb: sum(a.gpu_mb, b.gpu_mb),
        gpu_pct: sum(a.gpu_pct, b.gpu_pct).map(|p| p.min(100)),
    }
}

/// Several distributions' readings as one: their totals summed (all of
/// WSL's distributions share its one VM, so their shares are of the same
/// machine), the rest side by side. `None` for none.
pub fn merge(readings: impl IntoIterator<Item = Reading>) -> Option<Reading> {
    let mut it = readings.into_iter();
    let mut out = it.next()?;
    for r in it {
        out.at_ms = out.at_ms.max(r.at_ms);
        out.total = plus(out.total, r.total);
        out.sessions.extend(r.sessions);
        out.tabs.extend(r.tabs);
        out.runs.extend(r.runs);
        out.agents.extend(r.agents);
        out.commands.extend(r.commands);
        out.by_tab.extend(r.by_tab);
        out.command_tabs.extend(r.command_tabs);
        out.held.extend(r.held);
        out.machine = out.machine.or(r.machine);
    }
    Some(out)
}

/// One line of a stream: a reading, or nothing (anything else a login
/// script may have printed).
pub fn parse_line(line: &str) -> Option<Reading> {
    let line = line.trim();
    line.starts_with('{')
        .then(|| serde_json::from_str(line).ok())
        .flatten()
}

// ---- the Linux side: `giverny use-stream` ---------------------------------

/// What a stream's sampler has read once of each process, by
/// `(pid, start)`: its tab, and the shell output files it held (with how
/// many looks found none).
#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
pub struct Seen {
    tabs: HashMap<(u32, u64), Option<String>>,
    held: HashMap<(u32, u64), (Vec<String>, u8)>,
}

/// How many passes a process under a claude is looked at for an output
/// file before it is taken to hold none: a wrapper may open it a moment
/// after it starts.
#[cfg(target_os = "linux")]
const HELD_LOOKS: u8 = 3;

#[cfg(target_os = "linux")]
impl Sampler {
    /// One pass over every Giverny tab's processes here, for an app that is
    /// not here (the Windows app's tabs in WSL): rooted at the processes
    /// that carry `GIVERNY_TAB_ID` ([`graft`]), its tabs keyed by tab id
    /// ([`rekey`]), with the background shells' holders and this machine.
    /// `None` where there is no `/proc`.
    pub fn sample_tabs(&mut self, runs_dir: &std::path::Path) -> Option<Reading> {
        let mut procs = Self::proc_table();
        if procs.is_empty() {
            return None;
        }
        let alive: HashSet<(u32, u64)> = procs.iter().map(|p| (p.pid, p.start)).collect();
        self.tabs_seen.tabs.retain(|k, _| alive.contains(k));
        self.tabs_seen.held.retain(|k, _| alive.contains(k));
        let seen = &mut self.tabs_seen.tabs;
        let tab_of: HashMap<u32, String> = procs
            .iter()
            .filter_map(|p| {
                let tab = seen.entry((p.pid, p.start)).or_insert_with(|| {
                    std::fs::read(format!("/proc/{}/environ", p.pid))
                        .ok()
                        .and_then(|e| tab_of_environ(&e))
                });
                Some((p.pid, tab.clone()?))
            })
            .collect();
        let stand_ins = graft(&mut procs, &tab_of, std::process::id());
        let (mut reading, procs) = self.pass(APP, runs_dir, procs)?;
        rekey(&mut reading, &stand_ins);
        let claudes: HashSet<u32> = reading.sessions.keys().copied().collect();
        reading.held = self.held(&procs, &claudes);
        reading.machine = Some(size());
        Some(reading)
    }

    /// [`Reading::held`]: the output files held by the processes under the
    /// claudes, each process looked at until it is seen holding one (or
    /// [`HELD_LOOKS`] times), so a build's hundreds are read once.
    fn held(
        &mut self,
        procs: &[Proc],
        claudes: &HashSet<u32>,
    ) -> BTreeMap<String, Vec<(u32, u64)>> {
        let start: HashMap<u32, u64> = procs.iter().map(|p| (p.pid, p.start)).collect();
        let mut under: HashSet<u32> = HashSet::new();
        for &c in claudes {
            under.extend(super::subtree(procs, c));
        }
        let mut out: BTreeMap<String, Vec<(u32, u64)>> = BTreeMap::new();
        for pid in under.into_iter().filter(|p| !claudes.contains(p)) {
            let Some(&st) = start.get(&pid) else { continue };
            let (keys, looks) = self.tabs_seen.held.entry((pid, st)).or_default();
            if keys.is_empty() && *looks < HELD_LOOKS {
                *keys = output_files(pid);
                *looks += 1;
            }
            for k in keys.iter() {
                out.entry(k.clone()).or_default().push((pid, st));
            }
        }
        for v in out.values_mut() {
            v.sort_unstable();
        }
        out
    }
}

/// The background shell output files `pid` has open ([`output_key`]).
#[cfg(target_os = "linux")]
fn output_files(pid: u32) -> Vec<String> {
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return Vec::new();
    };
    let mut out: Vec<String> = fds
        .flatten()
        .filter_map(|fd| std::fs::read_link(fd.path()).ok())
        .filter_map(|t| output_key(t.to_str()?))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// This machine's cores and RAM, read once.
#[cfg(target_os = "linux")]
fn size() -> Size {
    static SIZE: std::sync::OnceLock<Size> = std::sync::OnceLock::new();
    *SIZE.get_or_init(|| {
        let m = giverny_core::limits::Machine::detect_cpu_ram();
        Size {
            cores: m.cores,
            ram_mb: m.ram.0,
        }
    })
}

/// `giverny use-stream [--runs <dir>]`: a reading of this machine's Giverny
/// tabs a second, one JSON line each, until nobody reads them (the app
/// closed its end). `--runs` is the `giverny manage run` records' directory
/// (the app's, as this side sees it); the ledger's own beside the feed
/// directory without it.
#[cfg(target_os = "linux")]
pub fn main(args: &[String]) -> i32 {
    use std::io::Write;
    let runs = args
        .windows(2)
        .find(|w| w[0] == "--runs")
        .map(|w| std::path::PathBuf::from(&w[1]))
        .unwrap_or_else(|| {
            crate::run_live::runs_dir(&crate::resources::ledger_path(&crate::feed::feed_dir()))
        });
    let mut sampler = Sampler::default();
    let mut out = std::io::stdout().lock();
    let mut next = std::time::Instant::now();
    loop {
        let r = sampler.sample_tabs(&runs).unwrap_or_default();
        let sent = serde_json::to_writer(&mut out, &r).is_ok()
            && out.write_all(b"\n").is_ok()
            && out.flush().is_ok();
        if !sent {
            return 0;
        }
        next += std::time::Duration::from_secs(1);
        let now = std::time::Instant::now();
        if next < now {
            next = now;
        }
        std::thread::sleep(next - now);
    }
}

// ---- the Windows side: one stream per distribution -------------------------

/// The streams the Windows app reads, one per distribution with a tab in
/// it ([`crate::wsl::tab_distros`]): started when a distribution has one,
/// ended when it has none left.
#[cfg(windows)]
#[derive(Debug, Default)]
pub struct Streams {
    live: HashMap<String, Stream>,
    /// When each distribution's last stream ended by itself: not started
    /// again for [`REST`].
    resting: HashMap<String, std::time::Instant>,
}

#[cfg(windows)]
#[derive(Debug)]
struct Stream {
    child: std::process::Child,
    last: Last,
}

#[cfg(windows)]
type Last = std::sync::Arc<std::sync::Mutex<Option<(Reading, std::time::Instant)>>>;

/// How long a stream that ended is left before it is started again: one with
/// no Linux Giverny to run ends at once, and a `wsl.exe` launch is not free.
#[cfg(windows)]
const REST: std::time::Duration = std::time::Duration::from_secs(60);

/// A reading older than this is its stream's last word, not its news: left
/// out of the figures.
#[cfg(windows)]
const STALE: std::time::Duration = std::time::Duration::from_secs(5);

/// Where the launch script goes inside a distribution.
#[cfg(windows)]
const SCRIPT_AT: &str = "/tmp/.giverny-use.sh";

/// The newest merged reading, and when it came: what [`crate::bg_shells`]
/// and the app's machine figures read between passes.
#[cfg(windows)]
static LATEST: std::sync::Mutex<Option<(std::sync::Arc<Reading>, std::time::Instant)>> =
    std::sync::Mutex::new(None);

/// The newest reading from WSL, and when it came; `None` before the first.
#[cfg(windows)]
pub fn latest() -> Option<(std::sync::Arc<Reading>, std::time::Instant)> {
    LATEST.lock().ok()?.clone()
}

/// WSL's VM: what the Windows app's figures and limits are a share of, once
/// a stream has said.
#[cfg(windows)]
pub fn machine() -> Option<super::Size> {
    latest()?.0.machine
}

#[cfg(windows)]
impl Streams {
    /// Start and end streams as the distributions' tabs say, and merge what
    /// the live ones last sent. `None` while none has.
    pub fn sample(&mut self, runs_dir: &std::path::Path) -> Option<Reading> {
        let wanted = crate::wsl::tab_distros();
        let now = std::time::Instant::now();
        let mut ended = Vec::new();
        self.live.retain(|distro, s| {
            let running = matches!(s.child.try_wait(), Ok(None));
            if !running {
                ended.push(distro.clone());
            } else if !wanted.contains(distro) {
                let _ = s.child.kill();
                let _ = s.child.wait();
                return false;
            }
            running
        });
        for d in ended {
            self.resting.insert(d, now);
        }
        self.resting.retain(|_, at| now.duration_since(*at) < REST);
        for distro in wanted {
            if self.live.contains_key(&distro) || self.resting.contains_key(&distro) {
                continue;
            }
            match spawn(&distro, runs_dir) {
                Some(s) => {
                    self.live.insert(distro, s);
                }
                None => {
                    self.resting.insert(distro, now);
                }
            }
        }
        let fresh: Vec<Reading> = self
            .live
            .values()
            .filter_map(|s| {
                let last = s.last.lock().ok()?;
                let (r, at) = last.as_ref()?;
                (now.duration_since(*at) < STALE).then(|| r.clone())
            })
            .collect();
        let merged = merge(fresh);
        if let Ok(mut l) = LATEST.lock() {
            *l = merged.clone().map(|r| (std::sync::Arc::new(r), now));
        }
        merged
    }
}

#[cfg(windows)]
impl Drop for Streams {
    fn drop(&mut self) {
        for s in self.live.values_mut() {
            let _ = s.child.kill();
        }
    }
}

/// The launch script: the first Linux Giverny there is — `GIVERNY_WSL_GIVERNY`
/// from the app's environment, the link each Linux Giverny keeps to itself
/// (`~/.config/giverny/bin/giverny`), `giverny` on the `PATH` — run as
/// `use-stream` with the app's runs directory.
#[cfg(any(windows, test))]
fn script(runs: &str, wanted: Option<&str>) -> String {
    let q = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
    format!(
        "runs={}\n\
         for g in {} \"$HOME/.config/giverny/bin/giverny\" \"$(command -v giverny 2>/dev/null)\"; do\n\
         if [ -n \"$g\" ] && [ -x \"$g\" ]; then exec \"$g\" use-stream --runs \"$runs\"; fi\n\
         done\n\
         exit 127\n",
        q(runs),
        q(wanted.unwrap_or("")),
    )
}

/// Start `distro`'s stream, its reader on a thread of its own.
#[cfg(windows)]
fn spawn(distro: &str, runs_dir: &std::path::Path) -> Option<Stream> {
    use std::io::BufRead;
    use std::process::Stdio;
    let runs = crate::wsl::to_wsl_path(distro, runs_dir)?;
    let wanted = std::env::var("GIVERNY_WSL_GIVERNY").ok();
    std::fs::write(
        crate::wsl::unc_path(distro, SCRIPT_AT),
        script(&runs, wanted.as_deref()),
    )
    .ok()?;
    let mut cmd = crate::wsl::command(distro);
    cmd.args(["--", "sh", SCRIPT_AT])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let last: Last = Default::default();
    let l = last.clone();
    let started = std::thread::Builder::new()
        .name(format!("wsl-use {distro}"))
        .spawn(move || {
            for line in std::io::BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
            {
                if let Some(r) = parse_line(&line)
                    && let Ok(mut slot) = l.lock()
                {
                    *slot = Some((r, std::time::Instant::now()));
                }
            }
        });
    if started.is_err() {
        let _ = child.kill();
        return None;
    }
    Some(Stream { child, last })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, ppid: u32) -> Proc {
        Proc {
            pid,
            ppid,
            ticks: 0,
            mem_kb: 0,
            start: pid as u64,
        }
    }

    #[test]
    fn a_tab_is_its_environments_id_and_a_jobs_is_none() {
        assert_eq!(
            tab_of_environ(b"HOME=/home/u\0GIVERNY_TAB_ID=giverny-3\0PATH=/bin\0"),
            Some("giverny-3".into())
        );
        assert_eq!(tab_of_environ(b"HOME=/home/u\0"), None);
        assert_eq!(tab_of_environ(b"GIVERNY_TAB_ID=\0"), None);
        assert_eq!(
            tab_of_environ(b"GIVERNY_TAB_ID=giverny-3\0CLAUDE_JOB_DIR=/x\0"),
            None,
            "a background job's id is not its tab's"
        );
    }

    /// Two tabs' shells, children of WSL's relays, a claude and a build
    /// under one, and a process of no tab: each tab is one stand-in under
    /// the app, holding its tree, and the rest is not the app's.
    #[test]
    fn tabs_are_grafted_under_stand_ins_and_keyed_by_id() {
        let mut procs = vec![
            p(1, 0),
            p(10, 1),  // relay
            p(11, 10), // tab 3's shell
            p(12, 11), // its claude
            p(13, 12), // a build
            p(20, 1),  // relay
            p(21, 20), // tab 7's shell
            p(30, 1),  // nobody's
        ];
        let tab_of: HashMap<u32, String> = [
            (11, "giverny-3"),
            (12, "giverny-3"),
            (13, "giverny-3"),
            (21, "giverny-7"),
        ]
        .into_iter()
        .map(|(p, t)| (p, t.to_string()))
        .collect();
        let stand_ins = graft(&mut procs, &tab_of, 999);
        assert_eq!(stand_ins.len(), 2);
        let tree = super::super::subtree(&procs, APP);
        for pid in [11, 12, 13, 21] {
            assert!(tree.contains(&pid), "{pid} is a tab's");
        }
        for pid in [1, 10, 20, 30] {
            assert!(!tree.contains(&pid), "{pid} is no tab's");
        }
        let three = stand_ins.iter().find(|(_, t)| *t == "giverny-3").unwrap().0;
        let parent = |pid| procs.iter().find(|p| p.pid == pid).unwrap().ppid;
        assert_eq!(parent(11), *three, "the shell is under its stand-in");
        assert_eq!(parent(12), 11, "the rest keep their parents");
        assert_eq!(parent(*three), APP);

        // The pass over them, keyed back by id.
        let table = super::super::Table {
            procs: procs.clone(),
            spent: [(13, 50u64)].into_iter().collect(),
            over_ms: 1000,
            ticks_per_s: 100,
            cores: 2,
            ..Default::default()
        };
        let commands: std::collections::HashSet<u32> = [13].into_iter().collect();
        let mut r = table.reading(
            1,
            APP,
            |pid| pid == 12,
            &[],
            &HashMap::new(),
            &HashMap::new(),
            &commands,
        );
        rekey(&mut r, &stand_ins);
        assert!(r.tabs.is_empty() && r.commands.is_empty());
        assert_eq!(r.by_tab["giverny-3"].cpu_pct, 25, "half a core of two");
        assert_eq!(r.by_tab["giverny-7"].cpu_pct, 0);
        assert_eq!(r.total.cpu_pct, 25);
        assert_eq!(r.command_tabs.iter().collect::<Vec<_>>(), vec!["giverny-3"]);
    }

    #[test]
    fn a_shell_output_file_is_keyed_by_session_and_id() {
        assert_eq!(
            output_key("/tmp/claude-1000/-home-u-p/f594-ab/tasks/bq4h1i6dn.output").as_deref(),
            Some("f594-ab/bq4h1i6dn")
        );
        assert_eq!(output_key("/tmp/x/tasks/.output"), None);
        assert_eq!(output_key("/tmp/x/notes/a.output"), None);
        assert_eq!(output_key("/dev/pts/3"), None);
    }

    #[test]
    fn readings_from_two_distributions_merge() {
        let u = |cpu, mem| Use {
            cpu_pct: cpu,
            mem_mb: mem,
            gpu_mb: None,
            gpu_pct: None,
        };
        let a = Reading {
            at_ms: 5,
            total: u(30, 100),
            by_tab: [("giverny-1".to_string(), u(30, 100))].into(),
            machine: Some(super::super::Size {
                cores: 8,
                ram_mb: 16000,
            }),
            ..Default::default()
        };
        let b = Reading {
            at_ms: 9,
            total: u(80, 50),
            by_tab: [("giverny-2".to_string(), u(80, 50))].into(),
            ..Default::default()
        };
        let m = merge([a, b]).unwrap();
        assert_eq!(m.at_ms, 9);
        assert_eq!(m.total, u(100, 150), "CPU at most the whole machine");
        assert_eq!(m.by_tab.len(), 2);
        assert_eq!(m.machine.unwrap().cores, 8);
        assert!(merge(Vec::new()).is_none());
    }

    /// What the stream sends is what the app reads back, and anything else
    /// on the line is skipped.
    #[test]
    fn a_reading_crosses_as_one_line() {
        let r = Reading {
            at_ms: 7,
            by_tab: [("giverny-4".to_string(), Use::default())].into(),
            held: [("s/b1".to_string(), vec![(42, 9)])].into(),
            ..Default::default()
        };
        let line = serde_json::to_string(&r).unwrap();
        assert!(!line.contains('\n'));
        assert_eq!(parse_line(&line), Some(r));
        assert_eq!(parse_line("Welcome to Ubuntu"), None);
        assert_eq!(parse_line("{not json"), None);
    }

    /// The launch script is run only by a distribution's `sh`: a syntax
    /// error in it would show only there. Any unix can run it, with a
    /// stand-in for Giverny that prints its arguments.
    #[cfg(unix)]
    #[test]
    fn the_launch_script_runs_the_first_giverny_with_the_runs_dir() {
        let dir = std::env::temp_dir().join(format!("giverny-546-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("giverny it's");
        std::fs::write(&fake, "#!/bin/sh\nprintf '%s|' \"$@\"\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let s = script("/mnt/c/Users/x y/runs", Some(fake.to_str().unwrap()));
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&s)
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "use-stream|--runs|/mnt/c/Users/x y/runs|"
        );
    }
}
