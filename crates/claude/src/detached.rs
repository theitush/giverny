//! Commands a session's agents detached from it, on the management panel
//! (giverny#583).
//!
//! Ita: "sometimes agents still run stuff in shells that dont open a
//! panel". [`crate::calls`] records each Bash call as it goes out and takes
//! a foreground one off as it returns, and `nohup x &`, `(npm run dash &)`,
//! `setsid x` or a script that daemonizes returns at once: its row went
//! while its process ran on, handed to init (WSL: the tab's `Relay`), where
//! nothing that looks below a claude finds it.
//!
//! **Found by the app's sampler** ([`Watch::tick`], each pass, in Linux and
//! in WSL's `use-stream` for the Windows app): a process whose environment
//! names a session (`CLAUDE_CODE_SESSION_ID`) and a tab, that is no claude
//! and has none above it, left its session's tree, however it did. The
//! topmost of each such tree is one command. Each process's environment is
//! read once.
//!
//! **Put on its session's calls** ([`crate::calls::adopt`]) as a background
//! call with its pid and its own start, once it has outlived the call that
//! started it by [`SETTLE_MS`] (one on its way out never flashes). Rows,
//! checks and the pane opening then work as for any background call. It
//! turns Done when its process ends (giverny#566).
//!
//! **Whose it is.** The call it was born during and whose text names it
//! ([`owner`]): the same text, for a subshell still carrying Claude Code's
//! wrapper, else its program or script. That call gives the title, the
//! subagent, the folder and the estimate. None, or calls of two callers
//! that fit alike: its own command line and no agent, never a guess. A
//! process left by an adopted command that ended is that command's still.
//!
//! **No row** for one in a `giverny-run-*` scope, one a `giverny-manage
//! start --cmd <pid>` row holds (then or later), `giverny` itself at work
//! (`manage run` keeps its own row), a bare shell, the far end of a pipe
//! from another, and helpers with nothing to say ([`HELPERS`]).
//!
//! Giverny suggests, managers decide: nothing here stops or slows anything.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::bash_guard::{self, base};
use crate::calls::{self, Call, Ended, Off};
use crate::escapes::Env;
use crate::session_use::Proc;

/// How long a detached command must outlive its call, or be seen with no
/// call to wait for, before it is a row.
pub const SETTLE_MS: u64 = 5_000;

/// How far a process's start, worked out from clock ticks, may lie outside
/// its call's span as the hook timed it.
const SLACK_MS: u64 = 2_000;

/// How often the session's feed is asked whether a row holds an adopted
/// command (`start --cmd`).
const HELD_EVERY_MS: u64 = 5_000;

/// Programs that daemonize themselves beside what one runs.
const HELPERS: &[&str] = &[
    "chrome_crashpad_handler",
    "crashpad_handler",
    "ssh-agent",
    "gpg-agent",
    "dbus-daemon",
    "dbus-launch",
    "dconf-service",
    "at-spi-bus-launcher",
    "at-spi2-registryd",
];

const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "fish"];

/// Programs that run a script or tool, which is what their command is.
const RUNNERS: &[&str] = &[
    "sh", "bash", "zsh", "dash", "ksh", "fish", "env", "node", "python", "python3", "deno", "bun",
    "ruby", "perl", "nohup", "setsid", "timeout", "nice", "stdbuf", "sudo", "npm", "npx", "pnpm",
    "yarn", "uv", "run", "exec",
];

/// What the watch asks of a process: `/proc`, or a test's.
pub trait Look {
    fn environ(&self, pid: u32) -> Option<Env>;
    fn argv(&self, pid: u32) -> Vec<String>;
    fn is_claude(&self, pid: u32) -> bool;
    fn cgroup(&self, pid: u32) -> Option<String>;
    /// Where a link in its `/proc` folder leads: `cwd`, `fd/1`.
    fn link(&self, pid: u32, what: &str) -> Option<String>;
    /// When a process that started at `start` (clock ticks after boot)
    /// did, epoch ms.
    fn started_ms(&self, start: u64, now_ms: u64) -> u64;
}

/// The real look.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct System;

#[cfg(target_os = "linux")]
impl Look for System {
    fn environ(&self, pid: u32) -> Option<Env> {
        std::fs::read(format!("/proc/{pid}/environ"))
            .ok()
            .map(|b| Env::parse(&b))
    }
    fn argv(&self, pid: u32) -> Vec<String> {
        std::fs::read(format!("/proc/{pid}/cmdline"))
            .unwrap_or_default()
            .split(|b| *b == 0)
            .map(|w| String::from_utf8_lossy(w).trim().to_string())
            .filter(|w| !w.is_empty())
            .collect()
    }
    fn is_claude(&self, pid: u32) -> bool {
        crate::lineage::proc_is_claude(pid)
    }
    fn cgroup(&self, pid: u32) -> Option<String> {
        std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()
    }
    fn link(&self, pid: u32, what: &str) -> Option<String> {
        std::fs::read_link(format!("/proc/{pid}/{what}"))
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
    }
    fn started_ms(&self, start: u64, now_ms: u64) -> u64 {
        let hz = crate::session_use::sysconf(libc::_SC_CLK_TCK).unwrap_or(100);
        let up_ms = std::fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|t| t.split_whitespace().next()?.parse::<f64>().ok())
            .map_or(0, |s| (s * 1000.0) as u64);
        now_ms.saturating_sub(up_ms.saturating_sub(start * 1000 / hz.max(1)))
    }
}

/// One pass's processes.
#[derive(Debug, Clone, Copy)]
pub struct Pass<'a> {
    pub procs: &'a [Proc],
    /// The root the tabs are under; what sits below the app itself (a
    /// tab's shell) is not detached from it.
    pub app: u32,
    pub claudes: &'a HashSet<u32>,
    /// Every process in a `run`.
    pub runs: &'a HashSet<u32>,
    pub now_ms: u64,
}

/// A detached command on the panel, for the heavy-work look
/// ([`crate::unrowed`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    /// Its topmost process.
    pub pid: u32,
    pub session: String,
    pub agent: Option<String>,
}

/// What became of a detached tree.
#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    /// Seen, its call not yet over for long enough.
    Waiting,
    /// No row for it.
    Passed,
    /// On the session's calls, as this id.
    Row(String),
}

#[derive(Debug, Clone)]
struct Seen {
    session: String,
    first_ms: u64,
    started_ms: u64,
    state: State,
    /// The call it came from, once matched; for an heir, its forebear's.
    owner: Option<Ended>,
    /// Left by an adopted command that ended: no call to look for.
    heir: bool,
    /// Its tree's processes, last pass: what it may leave behind.
    members: HashSet<(u32, u64)>,
}

/// The sampler's watch for detached commands.
#[derive(Debug, Default)]
pub struct Watch {
    /// The one tab followed, when set.
    pub only: Option<String>,
    /// Each process's session, when it is one of a tab's whose app writes
    /// to this feed dir.
    envs: HashMap<(u32, u64), Option<String>>,
    /// By topmost process.
    trees: HashMap<(u32, u64), Seen>,
    /// The rows of an earlier Giverny's were taken up.
    resumed: bool,
    held_ms: u64,
}

impl Watch {
    /// One pass. Writes to the calls under `feeds`; returns the detached
    /// commands on the panel now.
    pub fn tick(&mut self, pass: &Pass, look: &dyn Look, feeds: &Path) -> Vec<Tree> {
        let now = pass.now_ms;
        let by_pid: HashMap<u32, &Proc> = pass.procs.iter().map(|p| (p.pid, p)).collect();
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for p in pass.procs.iter().filter(|p| p.pid != p.ppid) {
            children.entry(p.ppid).or_default().push(p.pid);
        }
        let below = |roots: Vec<u32>| -> HashSet<u32> {
            let mut seen = HashSet::new();
            let mut stack = roots;
            while let Some(pid) = stack.pop() {
                if seen.insert(pid) {
                    stack.extend(children.get(&pid).into_iter().flatten());
                }
            }
            seen
        };
        let alive = |k: &(u32, u64)| by_pid.get(&k.0).is_some_and(|p| p.start == k.1);
        if !self.resumed {
            self.resumed = true;
            self.resume(feeds, now, alive);
        }
        self.envs.retain(|k, _| alive(k));

        // The topmost processes of the sessions' that are under no claude.
        let claimed = below(pass.claudes.iter().copied().collect());
        let mut session_of: HashMap<u32, String> = HashMap::new();
        for p in pass.procs.iter().filter(|p| !claimed.contains(&p.pid)) {
            let only = self.only.as_deref();
            let env = self.envs.entry((p.pid, p.start)).or_insert_with(|| {
                look.environ(p.pid)
                    .filter(|e| e.tab.is_some() && only.is_none_or(|o| e.tab.as_deref() == Some(o)))
                    .filter(|e| e.feeds.as_deref().is_none_or(|f| same_dir(f, feeds)))
                    .and_then(|e| e.session)
            });
            if let Some(s) = env {
                session_of.insert(p.pid, s.clone());
            }
        }
        let mut roots: Vec<(u32, u64)> = session_of
            .keys()
            .filter_map(|pid| by_pid.get(pid))
            .filter(|p| !session_of.contains_key(&p.ppid))
            .filter(|p| !claude_above(p, &by_pid, pass.app, look))
            .map(|p| (p.pid, p.start))
            .collect();
        roots.sort_unstable_by_key(|r| (r.1, r.0));

        // Ended ones come off; what an adopted one leaves is its heir.
        let gone: Vec<Seen> = {
            let now_root: HashSet<&(u32, u64)> = roots.iter().collect();
            let keys: Vec<(u32, u64)> = self
                .trees
                .keys()
                .filter(|k| !now_root.contains(k))
                .copied()
                .collect();
            keys.iter().filter_map(|k| self.trees.remove(k)).collect()
        };
        for t in &gone {
            if let State::Row(id) = &t.state {
                // What it leaves running is that command still.
                let off = match roots.iter().any(|r| t.members.contains(r)) {
                    true => Off::RunsOn(now),
                    false => Off::Ended(now),
                };
                calls::release(feeds, &t.session, id, off);
            }
        }
        for &(pid, start) in &roots {
            let members: HashSet<(u32, u64)> = below(vec![pid])
                .into_iter()
                .filter_map(|p| by_pid.get(&p).map(|p| (p.pid, p.start)))
                .collect();
            let t = self.trees.entry((pid, start)).or_insert_with(|| {
                let from = gone.iter().find(|g| {
                    matches!(g.state, State::Row(_)) && g.members.contains(&(pid, start))
                });
                Seen {
                    session: session_of[&pid].clone(),
                    first_ms: now,
                    started_ms: look.started_ms(start, now),
                    state: State::Waiting,
                    owner: from.and_then(|g| g.owner.clone()),
                    heir: from.is_some(),
                    members: HashSet::new(),
                }
            });
            t.members = members;
        }

        self.settle(pass, &roots, look, feeds);
        if now.saturating_sub(self.held_ms) >= HELD_EVERY_MS {
            self.held_ms = now;
            self.drop_held(feeds);
        }
        roots
            .iter()
            .filter_map(|k| {
                let t = self.trees.get(k)?;
                matches!(t.state, State::Row(_)).then(|| Tree {
                    pid: k.0,
                    session: t.session.clone(),
                    agent: t.owner.as_ref().and_then(|o| o.agent.clone()),
                })
            })
            .collect()
    }

    /// Decide on each waiting tree whose time has come.
    fn settle(&mut self, pass: &Pass, roots: &[(u32, u64)], look: &dyn Look, feeds: &Path) {
        let now = pass.now_ms;
        // One read of a session's calls and feed a pass, and only while
        // something of it waits.
        let mut docs: HashMap<String, calls::Doc> = HashMap::new();
        let mut held: HashMap<String, HashSet<u32>> = HashMap::new();
        for key in roots {
            let Some(t) = self.trees.get(key).cloned() else {
                continue;
            };
            if t.state != State::Waiting || now.saturating_sub(t.first_ms) < SETTLE_MS {
                continue;
            }
            let pid = key.0;
            let argv = look.argv(pid);
            let text = wrapped(&argv);
            let in_run = pass.runs.contains(&pid)
                || look
                    .cgroup(pid)
                    .is_some_and(|c| c.contains("/giverny-run-"));
            let piped = look
                .link(pid, "fd/0")
                .filter(|l| l.starts_with("pipe:"))
                .is_some_and(|l| {
                    roots.iter().any(|r| {
                        r != key
                            && (look.link(r.0, "fd/1").as_ref() == Some(&l)
                                || look.link(r.0, "fd/2").as_ref() == Some(&l))
                    })
                });
            if in_run || piped || says_nothing(&argv, text.as_deref()) {
                self.set(key, State::Passed, None);
                continue;
            }
            let on_row = held
                .entry(t.session.clone())
                .or_insert_with(|| held_pids(feeds, &t.session));
            if t.members.iter().any(|(p, _)| on_row.contains(p)) {
                self.set(key, State::Passed, None);
                continue;
            }
            let doc = docs
                .entry(t.session.clone())
                .or_insert_with(|| calls::read_doc(&calls::path(feeds, &t.session)));
            // Already a call of its own: a background shell whose claude ended.
            if doc.calls.iter().any(|c| c.pid == Some(pid)) {
                continue;
            }
            let owner = if t.heir {
                t.owner.clone()
            } else {
                match owner(doc, t.started_ms, &argv, text.as_deref(), now) {
                    Found::Wait => continue,
                    Found::Call(e) => Some(e),
                    Found::None => None,
                }
            };
            let call = call_of(key, &t, owner.as_ref(), &argv, text, look);
            let id = call.id.clone();
            tracing::info!(
                "pid {pid} of session {} left its call's tree and runs on: on its panel as {id}",
                t.session
            );
            if calls::adopt(feeds, &t.session, call) {
                self.set(key, State::Row(id), owner);
            } else {
                self.set(key, State::Passed, None);
            }
        }
    }

    fn set(&mut self, key: &(u32, u64), state: State, owner: Option<Ended>) {
        if let Some(t) = self.trees.get_mut(key) {
            t.state = state;
            t.owner = owner;
        }
    }

    /// Take off the rows of commands a `start --cmd` row has taken up since.
    fn drop_held(&mut self, feeds: &Path) {
        let mut held: HashMap<String, HashSet<u32>> = HashMap::new();
        for t in self.trees.values_mut() {
            let State::Row(id) = &t.state else { continue };
            let on_row = held
                .entry(t.session.clone())
                .or_insert_with(|| held_pids(feeds, &t.session));
            if t.members.iter().any(|(p, _)| on_row.contains(p)) {
                calls::release(feeds, &t.session, id, Off::Held);
                t.state = State::Passed;
            }
        }
    }

    /// Take up the rows an earlier Giverny adopted: those still running are
    /// followed on, the rest come off.
    fn resume(&mut self, feeds: &Path, now: u64, alive: impl Fn(&(u32, u64)) -> bool) {
        let files = std::fs::read_dir(feeds.join(calls::DIR))
            .into_iter()
            .flatten()
            .flatten();
        for f in files.map(|e| e.path()) {
            let Some(session) = f
                .file_name()
                .and_then(|n| n.to_str()?.strip_suffix(".json").map(String::from))
            else {
                continue;
            };
            // Most hold none: not parsed (`times.json` is large).
            let names = std::fs::read(&f).is_ok_and(|b| {
                let pat = calls::DETACHED.as_bytes();
                b.windows(pat.len()).any(|w| w == pat)
            });
            if !names || session == "times" {
                continue;
            }
            for c in calls::read_doc(&f).calls.iter().filter(|c| c.detached()) {
                let key = c.pid.zip(c.ticks);
                let Some(key) = key.filter(|k| alive(k)) else {
                    // It ended while no one looked.
                    let end = calls::ended_at(c, now);
                    calls::release(feeds, &session, &c.id, Off::Ended(end));
                    continue;
                };
                let seen = Seen {
                    session: session.clone(),
                    first_ms: now,
                    started_ms: c.started_ms,
                    state: State::Row(c.id.clone()),
                    owner: c.started_by.as_ref().map(|cmd| Ended {
                        cmd: cmd.clone(),
                        agent: c.agent.clone(),
                        title: c.title.clone(),
                        cwd: c.cwd.clone(),
                        ..Ended::default()
                    }),
                    heir: false,
                    members: HashSet::from([key]),
                };
                self.trees.insert(key, seen);
            }
        }
    }
}

/// The row a detached command gets.
fn call_of(
    key: &(u32, u64),
    t: &Seen,
    owner: Option<&Ended>,
    argv: &[String],
    text: Option<String>,
    look: &dyn Look,
) -> Call {
    let (pid, start) = *key;
    let line: String = argv.join(" ").chars().take(calls::ENDED_CMD_MAX).collect();
    let mut pids: Vec<u32> = t
        .members
        .iter()
        .map(|m| m.0)
        .filter(|p| *p != pid)
        .collect();
    pids.sort_unstable();
    pids.insert(0, pid);
    Call {
        id: format!("{}{start}-{pid:04}", calls::DETACHED),
        agent: owner.and_then(|o| o.agent.clone()),
        cmd: text.unwrap_or(line),
        title: owner.and_then(|o| o.title.clone()),
        cwd: owner
            .and_then(|o| o.cwd.clone())
            .or_else(|| look.link(pid, "cwd")),
        started_ms: t.started_ms,
        eta_s: owner.and_then(|o| o.eta_s),
        eta_given: owner.is_some_and(|o| o.eta_s.is_some()),
        background: true,
        pid: Some(pid),
        ticks: Some(start),
        log: log_of(&pids, look),
        started_by: owner.map(|o| o.cmd.clone()),
        ..Call::default()
    }
}

/// Where a tree's output goes: the first of `pids` whose stdout is a regular
/// file of its own, else the call's output file Claude Code keeps.
fn log_of(pids: &[u32], look: &dyn Look) -> Option<String> {
    let files: Vec<String> = pids
        .iter()
        .take(16)
        .filter_map(|p| look.link(*p, "fd/1"))
        .filter(|l| l.starts_with('/') && Path::new(l).is_file())
        .collect();
    files
        .iter()
        .find(|l| crate::use_reading::wsl_stream::output_key(l).is_none())
        .or(files.first())
        .cloned()
}

/// The command Claude Code's Bash wrapper was given, when `argv` is one: a
/// subshell it forked carries its whole command line still.
fn wrapped(argv: &[String]) -> Option<String> {
    match argv {
        [sh, c, script, ..] if c == "-c" && base(sh) == "bash" => {
            crate::worker_pids::eval_command(script)
        }
        _ => None,
    }
}

/// A process with no row of its own: a helper, a bare shell, or Giverny at
/// work (`manage run`, `manage watch`, a hook).
fn says_nothing(argv: &[String], text: Option<&str>) -> bool {
    if let Some(text) = text {
        return calls::is_manage(text);
    }
    let Some(first) = argv.first() else {
        return true; // gone, or a kernel thread
    };
    let prog = base(first).trim_start_matches('-');
    let args = &argv[1..];
    if HELPERS.contains(&prog) {
        return true;
    }
    if SHELLS.contains(&prog) {
        let script = args.iter().find(|a| !a.starts_with('-'));
        return script.is_none_or(|s| {
            let s = base(s);
            s.starts_with("giverny-") || calls::is_manage(s)
        });
    }
    prog.starts_with("giverny-")
        || prog == "giverny"
            && args
                .first()
                .is_some_and(|a| matches!(a.as_str(), "manage" | "hook" | "use-stream" | "eta"))
}

/// Whether a claude, or the app itself, is above `p`.
fn claude_above(p: &Proc, by_pid: &HashMap<u32, &Proc>, app: u32, look: &dyn Look) -> bool {
    // In WSL every tab's process is grafted under a stand-in for the app.
    let real_app = app != crate::use_reading::wsl_stream::APP;
    if look.is_claude(p.pid) {
        return true;
    }
    let mut at = p.ppid;
    for _ in 0..64 {
        if real_app && at == app {
            return true;
        }
        let Some(up) = by_pid.get(&at) else {
            return false;
        };
        if look.is_claude(at) {
            return true;
        }
        if up.ppid == at {
            return false;
        }
        at = up.ppid;
    }
    false
}

fn same_dir(a: &str, b: &Path) -> bool {
    let a = PathBuf::from(a);
    a == b
        || match (a.canonicalize(), b.canonicalize()) {
            (Ok(x), Ok(y)) => {
                x == y || x.to_string_lossy().to_lowercase() == y.to_string_lossy().to_lowercase()
            }
            _ => false,
        }
}

/// The pids the session's rows hold (`start --cmd <pid>`).
fn held_pids(feeds: &Path, session: &str) -> HashSet<u32> {
    std::fs::read(crate::feed::feed_path(feeds, session))
        .ok()
        .and_then(|b| crate::feed::parse(&b).ok())
        .map(|f| {
            f.rows
                .iter()
                .filter_map(|r| r.cmd.as_ref())
                .map(|c| c.pid)
                .collect()
        })
        .unwrap_or_default()
}

/// The answer of [`owner`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum Found {
    /// Its call, or one it may be of, is not over yet, or only just.
    Wait,
    Call(Ended),
    /// None of the session's calls is certainly it.
    None,
}

/// The call that left a process running: one it was born during
/// (`started_ms`) whose text names it ([`fits`]). Several that fit equally
/// well are one caller's, or no one's.
fn owner(
    doc: &calls::Doc,
    started_ms: u64,
    argv: &[String],
    text: Option<&str>,
    now: u64,
) -> Found {
    let after = |from: u64| started_ms + SLACK_MS >= from;
    let live = doc
        .calls
        .iter()
        .filter(|c| !c.detached() && after(c.started_ms));
    let over = doc
        .ended
        .iter()
        .filter(|e| after(e.started_ms) && started_ms <= e.ended_ms + SLACK_MS);
    // A foreground call that may have started it still runs: it has not
    // outlived that yet. A background one may run for hours: only its own.
    let mut running = false;
    let mut its_own = false;
    let mut best: Vec<(usize, Option<&Ended>, Option<&str>)> = Vec::new();
    for c in live {
        running |= !c.background;
        if let Some(n) = fits(&c.cmd, argv, text) {
            its_own |= !c.background;
            best.push((n, None, c.agent.as_deref()));
        }
    }
    let mut last = 0;
    for e in over {
        last = last.max(e.ended_ms);
        if let Some(n) = fits(&e.cmd, argv, text) {
            best.push((n, Some(e), e.agent.as_deref()));
        }
    }
    let known = best.iter().any(|b| b.1.is_some());
    if its_own || (running && !known) || now.saturating_sub(last) < SETTLE_MS {
        return Found::Wait;
    }
    let top = best.iter().map(|b| b.0).max();
    best.retain(|b| Some(b.0) == top);
    let Some(first) = best.first() else {
        return Found::None;
    };
    if best.iter().any(|b| b.2 != first.2) {
        return Found::None;
    }
    match best.iter().filter_map(|b| b.1).max_by_key(|e| e.started_ms) {
        Some(e) => Found::Call(e.clone()),
        // A background call's, which has its row while it runs.
        None => Found::Wait,
    }
}

/// How well a call's command `cmd` fits a process: `None` when it does not
/// name it. The wrapper's own text must be the same; else the process's
/// first telling word (its program, or what a runner runs: `a.py`, `dash`)
/// must be a word of the command, and every further argument found counts.
fn fits(cmd: &str, argv: &[String], text: Option<&str>) -> Option<usize> {
    if let Some(text) = text {
        let same =
            text == cmd || cmd.chars().count() == calls::ENDED_CMD_MAX && text.starts_with(cmd);
        return same.then_some(usize::MAX);
    }
    // `npm run dash` is one word of argv: npm writes its title over it.
    let words: Vec<&str> = match argv {
        [one] => one.split_whitespace().collect(),
        _ => argv.iter().map(String::as_str).collect(),
    };
    let telling = words
        .iter()
        .find(|w| !w.starts_with('-') && !RUNNERS.contains(&runner(base(w))))
        .or(words.first())?;
    let said: HashSet<String> = spoken(cmd, 0);
    let has = |w: &str| {
        said.contains(w)
            || said.contains(base(w))
            || (w.len() > 8 && w.contains(' ') && cmd.contains(w))
    };
    has(telling).then(|| words.iter().filter(|w| has(w)).count())
}

/// `python3.12` is `python3`.
fn runner(name: &str) -> &str {
    if name.starts_with("python3.") {
        "python3"
    } else {
        name
    }
}

/// Every word a command would run or pass, and each one's last part.
fn spoken(cmd: &str, depth: usize) -> HashSet<String> {
    let mut out = HashSet::new();
    let parsed = bash_guard::split(cmd);
    for w in parsed.segments.iter().flat_map(|s| &s.words) {
        out.insert(w.clone());
        out.insert(base(w).to_string());
        // `bash -c 'node a.js &'`
        if depth < 2 && w.contains(' ') {
            out.extend(spoken(w, depth + 1));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bg_shells::{Found as Shown, Probe, Shell};
    use crate::calls::{Post, Pre, Verdict};
    use std::cell::RefCell;

    const T0: u64 = 1_800_000_000_000;
    const S: u64 = 1_000;

    struct NoLook;
    impl Probe for NoLook {
        fn look(&self, _: &str, shells: &[Shell]) -> Vec<Shown> {
            vec![Shown::default(); shells.len()]
        }
    }

    #[derive(Clone)]
    struct P {
        ppid: u32,
        argv: Vec<String>,
        env: Env,
        cgroup: String,
        links: HashMap<String, String>,
    }

    /// A machine: its processes; a start tick is a ms after [`T0`].
    #[derive(Default)]
    struct Box_ {
        procs: HashMap<(u32, u64), P>,
        env_reads: RefCell<HashMap<u32, usize>>,
    }

    impl Box_ {
        fn put(&mut self, pid: u32, ppid: u32, start: u64, argv: &[&str], session: Option<&str>) {
            self.procs.insert(
                (pid, start),
                P {
                    ppid,
                    argv: argv.iter().map(|a| a.to_string()).collect(),
                    env: Env {
                        tab: session.map(|_| "giverny-3".into()),
                        session: session.map(Into::into),
                        ..Env::default()
                    },
                    cgroup: "0::/x/giverny-claude-10.scope".into(),
                    links: HashMap::new(),
                },
            );
        }
        fn get(&self, pid: u32) -> Option<&P> {
            self.procs.iter().find(|(k, _)| k.0 == pid).map(|(_, p)| p)
        }
        fn of(&mut self, pid: u32) -> &mut P {
            self.procs
                .iter_mut()
                .find(|(k, _)| k.0 == pid)
                .map(|(_, p)| p)
                .unwrap()
        }
        fn end(&mut self, pid: u32) {
            self.procs.retain(|k, _| k.0 != pid);
        }
        fn table(&self) -> Vec<Proc> {
            self.procs
                .iter()
                .map(|((pid, start), p)| Proc {
                    pid: *pid,
                    ppid: p.ppid,
                    ticks: 0,
                    mem_kb: 0,
                    start: *start,
                })
                .collect()
        }
    }

    impl Look for Box_ {
        fn environ(&self, pid: u32) -> Option<Env> {
            *self.env_reads.borrow_mut().entry(pid).or_default() += 1;
            self.get(pid).map(|p| p.env.clone())
        }
        fn argv(&self, pid: u32) -> Vec<String> {
            self.get(pid).map(|p| p.argv.clone()).unwrap_or_default()
        }
        fn is_claude(&self, pid: u32) -> bool {
            self.argv(pid).first().is_some_and(|a| a == "claude")
        }
        fn cgroup(&self, pid: u32) -> Option<String> {
            self.get(pid).map(|p| p.cgroup.clone())
        }
        fn link(&self, pid: u32, what: &str) -> Option<String> {
            self.get(pid)?.links.get(what).cloned()
        }
        fn started_ms(&self, start: u64, _now: u64) -> u64 {
            T0 + start
        }
    }

    struct Rig {
        feeds: PathBuf,
        m: Box_,
        w: Watch,
        runs: HashSet<u32>,
    }

    impl Rig {
        fn new(name: &str) -> Rig {
            let feeds = std::env::temp_dir()
                .join(format!("giverny-detached-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&feeds);
            std::fs::create_dir_all(&feeds).unwrap();
            let mut m = Box_::default();
            m.put(1, 0, 0, &["init"], None);
            m.put(10, 1, 0, &["claude"], None);
            Rig {
                feeds,
                m,
                w: Watch::default(),
                runs: HashSet::new(),
            }
        }
        fn tick(&mut self, at: u64) -> Vec<Tree> {
            let procs = self.m.table();
            let claudes = HashSet::from([10]);
            let pass = Pass {
                procs: &procs,
                app: 5,
                claudes: &claudes,
                runs: &self.runs,
                now_ms: T0 + at,
            };
            self.w.tick(&pass, &self.m, &self.feeds)
        }
        fn pre(&self, id: &str, agent: Option<&str>, cmd: &str, at: u64) {
            let p = Pre {
                session: "s1".into(),
                agent: agent.map(Into::into),
                id: id.into(),
                cmd: cmd.into(),
                title: Some(format!("title {id}")),
                cwd: Some("/w".into()),
                timeout_ms: 120_000,
                ..Pre::default()
            };
            assert_eq!(calls::pre(&self.feeds, &p, T0 + at, false), Verdict::Run);
        }
        fn post(&self, id: &str, at: u64) {
            let p = Post {
                session: "s1".into(),
                id: id.into(),
                ..Post::default()
            };
            calls::post(&self.feeds, &p, T0 + at, &NoLook);
        }
        fn calls(&self, session: &str) -> Vec<Call> {
            calls::read_doc(&calls::path(&self.feeds, session)).calls
        }
        fn rows(&self, at: u64) -> Vec<crate::feed::FeedRow> {
            calls::rows(&self.feeds, &["s1"], T0 + at)
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.feeds);
        }
    }

    /// `nohup python sim.py &` by a subagent: no row while its call is just
    /// over, then one with the call's title and agent, the process's clock
    /// and log; it is Done when the process ends, its time the next estimate.
    #[test]
    fn a_detached_command_gets_its_calls_row_until_it_ends() {
        let mut r = Rig::new("row");
        let log = r.feeds.join("sim.log");
        std::fs::write(&log, "x").unwrap();
        let cmd = "cd /w && nohup python -u sim.py --jobs 3 > sim.log 2>&1 &";
        r.pre("t1", Some("a1"), cmd, 0);
        r.m.put(
            20,
            1,
            300,
            &["python", "-u", "sim.py", "--jobs", "3"],
            Some("s1"),
        );
        r.m.put(21, 20, 400, &["python", "worker"], Some("s1"));
        let l = log.to_str().unwrap().to_string();
        r.m.of(20).links.insert("fd/1".into(), l.clone());
        r.tick(500);
        r.post("t1", 600);
        for at in [1, 3, 5] {
            assert!(r.tick(at * S).is_empty());
            assert!(r.rows(at * S).is_empty(), "not shown at {at} s");
        }
        let trees = r.tick(7 * S);
        assert_eq!(trees.len(), 1);
        assert_eq!(trees[0].agent.as_deref(), Some("a1"));
        let rows = r.rows(7 * S);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title.as_deref(), Some("title t1"));
        assert_eq!(rows[0].cmd_agent.as_deref(), Some("a1"));
        assert_eq!(rows[0].started_ms, Some(T0 + 300));
        assert_eq!(rows[0].log.as_deref(), Some(Path::new(&l)));
        assert_eq!(rows[0].key, "$ python·0020");
        assert!(rows[0].call_detached);
        // Its processes' environments were read once each, claude's never.
        for at in 8..30 {
            r.tick(at * S);
        }
        assert_eq!(r.rows(30 * S).len(), 1, "one row, however many passes");
        assert_eq!(r.m.env_reads.borrow().get(&20), Some(&1));
        assert_eq!(r.m.env_reads.borrow().get(&10), None);
        // Its call's and its caller's end are not its own.
        calls::turn_ended(&r.feeds, "s1", Some("a1"), T0 + 31 * S);
        assert_eq!(r.rows(31 * S).len(), 1);
        r.m.end(20);
        r.m.end(21);
        assert!(r.tick(60 * S).is_empty());
        // Done, under the agent still (giverny#566).
        let done = r.rows(60 * S);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].stage, Some(crate::feed::Stage::Done));
        assert_eq!(done[0].ended_ms, Some(T0 + 60 * S));
        assert_eq!(done[0].cmd_agent.as_deref(), Some("a1"));
        assert_eq!(done[0].log.as_deref(), Some(Path::new(&l)));
        assert_eq!(calls::estimate(&r.feeds, Some("/w"), cmd), Some(59));
    }

    /// Two subagents' calls at once: the one whose text names the process;
    /// alike, no one's.
    #[test]
    fn the_agent_is_matched_never_guessed() {
        let mut r = Rig::new("agent");
        r.pre("t1", Some("a1"), "nohup node a.js --port 1 &", 0);
        r.pre("t2", Some("a2"), "nohup node b.js --port 2 &", 10);
        r.pre("t3", Some("a3"), "(npm run dash > l 2>&1 &)", 20);
        r.pre("t4", Some("a1"), "./start.sh", 30);
        r.m.put(20, 1, 100, &["node", "b.js", "--port", "2"], Some("s1"));
        r.m.put(21, 1, 110, &["npm run dash"], Some("s1"));
        r.m.put(22, 1, 120, &["redis-server", "*:6379"], Some("s1"));
        for t in ["t1", "t2", "t3", "t4"] {
            r.post(t, 500);
        }
        r.tick(S);
        r.tick(7 * S);
        let by: HashMap<u32, (Option<String>, Option<String>)> = r
            .calls("s1")
            .into_iter()
            .map(|c| (c.pid.unwrap(), (c.agent, c.title)))
            .collect();
        assert_eq!(by[&20], (Some("a2".into()), Some("title t2".into())));
        assert_eq!(by[&21].0.as_deref(), Some("a3"));
        assert_eq!(by[&22], (None, None), "a script's daemon names no call");
        let redis = r.rows(8 * S);
        assert!(
            redis
                .iter()
                .any(|r| r.title.as_deref() == Some("redis-server *:6379"))
        );

        let mut r = Rig::new("alike");
        r.pre("t1", Some("a1"), "nohup node a.js &", 0);
        r.pre("t2", Some("a2"), "nohup node a.js &", 10);
        r.m.put(20, 1, 100, &["node", "a.js"], Some("s1"));
        r.post("t1", 500);
        r.post("t2", 500);
        r.tick(S);
        r.tick(7 * S);
        assert_eq!(r.calls("s1")[0].agent, None, "two callers fit alike");
    }

    /// A subshell still shows Claude Code's wrapper: its text is the call's.
    #[test]
    fn a_forked_subshell_is_its_call_by_the_wrappers_text() {
        let mut r = Rig::new("wrapper");
        let cmd = "(cd web && sleep 1 && npm run dev > l 2>&1) &";
        let wrap = format!("source x && eval '{cmd}' < /dev/null && pwd -P >| /tmp/c");
        r.pre("t1", Some("a1"), cmd, 0);
        r.m.put(20, 1, 100, &["/bin/bash", "-c", &wrap], Some("s1"));
        r.post("t1", 200);
        r.tick(S);
        r.tick(7 * S);
        let c = r.calls("s1").remove(0);
        assert_eq!((c.agent.as_deref(), c.cmd.as_str()), (Some("a1"), cmd));
        // A run in a subshell: its own row says it.
        let wrap = "source x && eval '(giverny-manage run t -- make) &' && pwd -P >| /tmp/c";
        r.m.put(30, 1, 100, &["/bin/bash", "-c", wrap], Some("s1"));
        r.tick(8 * S);
        r.tick(15 * S);
        assert_eq!(r.calls("s1").len(), 1);
    }

    /// No row: a `run` scope's, a helper, a bare shell, Giverny's own, the
    /// end of a pipe, one under a claude or under the app, one on a `--cmd`
    /// row, and one that ends at once.
    #[test]
    fn what_has_a_row_or_nothing_to_say_gets_none() {
        let mut r = Rig::new("none");
        r.m.put(20, 1, 1, &["ssh", "-N", "h"], Some("s1"));
        r.m.of(20).cgroup = "0::/u/giverny-claude.slice/giverny-run-t-9.scope".into();
        r.m.put(21, 1, 1, &["/x/chrome_crashpad_handler", "--m"], Some("s1"));
        r.m.put(22, 1, 1, &["-bash"], Some("s1"));
        r.m.put(
            23,
            1,
            1,
            &["/h/bin/giverny", "manage", "run", "t", "--", "make"],
            Some("s1"),
        );
        r.m.put(
            24,
            1,
            1,
            &["/bin/sh", "/h/bin/giverny-manage", "watch"],
            Some("s1"),
        );
        r.m.put(25, 10, 1, &["make"], Some("s1"));
        r.m.put(5, 1, 1, &["giverny"], None);
        r.m.put(26, 5, 1, &["make"], Some("s1"));
        r.m.put(27, 1, 1, &["make", "held"], Some("s1"));
        r.m.put(28, 1, 1, &["cc"], Some("s1"));
        r.m.put(29, 1, 1, &["make", "run"], Some("s1"));
        r.runs.insert(29);
        r.m.put(40, 1, 1, &["claude", "-p", "x"], Some("s1"));
        r.m.put(41, 40, 1, &["make"], Some("s2"));
        r.m.put(42, 1, 1, &["sleep", "1"], Some("s1"));
        r.m.put(50, 1, 1, &["node", "a.js"], Some("s1"));
        r.m.of(50).links.insert("fd/1".into(), "pipe:[7]".into());
        r.m.put(51, 1, 1, &["tee", "log"], Some("s1"));
        r.m.of(51).links.insert("fd/0".into(), "pipe:[7]".into());
        std::fs::write(
            crate::feed::feed_path(&r.feeds, "s1"),
            r#"{"version":1,"session":"s1","rows":[
                {"key":"bt","stage":"running","cmd":{"pid":27,"ticks":1}}]}"#,
        )
        .unwrap();
        r.tick(S);
        r.m.end(42);
        r.tick(7 * S);
        let mut got: Vec<String> = r.calls("s1").into_iter().map(|c| c.cmd).collect();
        got.sort();
        assert_eq!(got, ["cc", "node a.js"]);
        assert!(r.calls("s2").is_empty());
    }

    /// `start --cmd <pid>` a while after the row came: the row goes, the
    /// process's own stays.
    #[test]
    fn a_row_given_to_a_task_later_is_not_doubled() {
        let mut r = Rig::new("later");
        r.m.put(27, 1, 1, &["make"], Some("s1"));
        r.tick(S);
        r.tick(7 * S);
        assert_eq!(r.rows(7 * S).len(), 1);
        std::fs::write(
            crate::feed::feed_path(&r.feeds, "s1"),
            r#"{"version":1,"session":"s1","rows":[
                {"key":"bt","stage":"running","cmd":{"pid":27,"ticks":1}}]}"#,
        )
        .unwrap();
        r.tick(13 * S);
        assert!(r.rows(13 * S).is_empty());
        r.tick(20 * S);
        assert!(r.rows(20 * S).is_empty());
    }

    /// What an adopted command leaves running is that command's still; a
    /// Giverny started again takes up the rows it finds and clears the dead.
    #[test]
    fn an_heir_and_a_restart_keep_the_row() {
        let mut r = Rig::new("heir");
        r.pre("t1", Some("a1"), "nohup ./go.sh &", 0);
        r.m.put(20, 1, 100, &["/bin/sh", "./go.sh"], Some("s1"));
        r.post("t1", 200);
        r.tick(S);
        r.tick(7 * S);
        r.m.put(21, 20, 8 * S, &["node", "srv.js"], Some("s1"));
        r.tick(9 * S);
        r.m.end(20);
        r.m.of(21).ppid = 1;
        r.tick(10 * S);
        r.tick(16 * S);
        let c = r.calls("s1");
        assert_eq!(c.len(), 1);
        assert_eq!((c[0].pid, c[0].agent.as_deref()), (Some(21), Some("a1")));
        assert_eq!(r.rows(16 * S).len(), 1, "one command: no Done row yet");

        r.w = Watch::default();
        let t = r.tick(20 * S);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].agent.as_deref(), Some("a1"));
        assert_eq!(r.calls("s1").len(), 1);
        r.w = Watch::default();
        r.m.end(21);
        assert!(r.tick(30 * S).is_empty());
        assert!(r.calls("s1").is_empty());
        let done = r.rows(30 * S);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].stage, Some(crate::feed::Stage::Done));
    }

    /// Another app's tab (its own feed dir) is that app's to show.
    #[test]
    fn another_apps_tab_is_left_to_it() {
        let mut r = Rig::new("other");
        r.m.put(20, 1, 1, &["make"], Some("s1"));
        r.m.of(20).env.feeds = Some("/somewhere/else".into());
        r.m.put(21, 1, 1, &["cc"], Some("s1"));
        r.m.of(21).env.feeds = Some(r.feeds.display().to_string());
        r.tick(S);
        r.tick(7 * S);
        let c = r.calls("s1");
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].pid, Some(21));
    }
}
