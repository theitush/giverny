//! `giverny manage run <task> -- <cmd…>`: a worker's heavy command, given
//! its task's granted lease and measured.
//!
//! **The cap.** On Linux with a user systemd the command runs in a scope of
//! its own, in the slice every Claude tab's claude sits in
//! ([`crate::tab_cap::SLICE`]): `systemd-run --user --scope
//! --slice=giverny-claude.slice -p MemoryLow=<ram> -p MemoryHigh=<2×ram>
//! -p CPUWeight=`[`RUN_CPU_WEIGHT`] (and `OOMPolicy=continue`, so the scope
//! outlives a kill and can be read), visible in `systemctl --user status
//! giverny-run-…` while it runs. The grant is a guarantee, not a ceiling:
//! the slice's hard `CPUQuota`/`MemoryMax` at `[manager.limits]` is the one
//! ceiling, and inside it the command may use idle cores and free memory;
//! its grant's RAM is protected from reclaim, and above twice its grant it
//! is slowed (reclaimed), never killed. When the slice does run out, the
//! command (`oom_score_adj` 500) is killed before any claude.
//!
//! **CPU is shared, not reserved** (giverny#387): a lease holds no cores.
//! Every `run` scope gets the same `CPUWeight`, below the Claude tabs'
//! ([`crate::tab_cap::TAB_CPU_WEIGHT`]), so when the cores are contended
//! the builds split them evenly and Ita's interactive claude goes first;
//! the ledger holds a claim back only while the CPU is measured busy.
//! `CARGO_BUILD_JOBS` follows the lease's RAM ([`jobs_for`], a job a GiB,
//! at most the limit's cores) unless set, so more idle cores never push a
//! build past its memory.
//!
//! **Anywhere else** (no user systemd, macOS, Windows,
//! `$GIVERNY_RUN_NO_SYSTEMD`) it runs plain, registered as running like a
//! scope ([`run_live`]) so the app and the ledger see it. On macOS, one
//! of the supported platforms (with Linux and WSL), the command starts at
//! low priority, `taskpolicy -c utility`, so the person's own work goes
//! first ([`low_priority`]), and Giverny holds it itself, with no cgroups
//! (giverny#389, [`crate::user_cap::RunGuard`]): four times a second its
//! tree is measured, and killed — the biggest process in it, reported as
//! an OOM kill — once it passes twice its lease (or the limit's RAM, if
//! less); its CPU is held to the limit's cores by a duty cycle, unless a
//! Giverny app holds it with the tabs' already. Linux without systemd and
//! Windows run it as they always have, the lease advisory
//! (`$GIVERNY_RUN_NO_SYSTEMD` on Linux stands in for macOS, for tests).
//!
//! **The lease, and its turn** (giverny#589). A lease reserves memory only
//! while a command goes, so each `run` is admitted by the ledger
//! ([`resources::Ledger::admit_run`], [`admit`]): at once under a lease just
//! granted or already running something, else when its expected peak fits,
//! in the ledger's one queue. When the command ends the lease is idle and
//! its room goes to the next in line. With no lease, `run` claims one itself
//! — the default lease (`[management_panel.lease]`,
//! Settings → Management panel; 3G unless changed there) unless `--ram`
//! says — and releases it when the command ends. Refused (larger than the
//! limits): the command does not run, exit 5.
//!
//! **Waiting.** It says on stderr what it waits for, again every
//! [`SAY_AGAIN`], and its row is waiting (as `eta --why wait`) with the same
//! in its note. Nothing is registered as running yet, so no wait is judged
//! starved or quiet. Killed while it waits (a Bash call's timeout), its
//! place is kept for the task's next `run`.
//!
//! **Slots.** For the command's life `run` holds an exclusive `flock` on
//! each slot its lease holds and each `--slot` it was given
//! (`<ledger dir>/slots/<name>.lock`, with its holder's name in it), so
//! commands take a slot in turn. It takes them with its memory, never
//! before: one waiting for a slot reserves nothing.
//!
//! **Heartbeat.** Leases expire 20 minutes after their session's last
//! `giverny manage` command; while the command runs, `run` beats the
//! session's leases every [`HEARTBEAT_EVERY`].
//!
//! **Measured.** Peak memory: the scope cgroup's `memory.peak` (read by a
//! small `sh` shim inside the scope after the command exits, while the
//! cgroup still exists, along with `memory.events`' `oom_kill`), else the
//! largest process's RSS (`wait4`'s `ru_maxrss`). CPU time: `wait4`'s user +
//! system time of the command and every descendant it waited for. Both go
//! on the task's feed row (`usage`), and from there into the history when
//! the task lands, so a later `claim` can say what tasks like it peaked at.
//! A command the memory cap killed is reported as such. What a scope held
//! over its life goes beside the ledger ([`run_use`], giverny#590), for a
//! replay; nothing reads it yet.
//!
//! The exit code is the command's (128 + the signal when one killed it).
//!
//! **Killed, it takes its command with it** (giverny#426). Under a scope,
//! a `run` that gets SIGTERM, SIGHUP or SIGINT stops its own scope
//! ([`ScopeStop`]: SIGTERM to its processes, [`STOP_GRACE`] later
//! `cgroup.kill`), records and releases as usual, and exits 128 + the
//! signal. One that dies before it can (SIGKILL) is covered by the shim's
//! watcher, which stops the scope once `run`'s pid is gone. Run plain, it
//! stops its command's process tree the same way ([`TreeStop`],
//! giverny#436): every process below the command, and any that detached
//! from it while `run` watched. A command that ends on its own is
//! unchanged: what it left running on purpose stays.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use giverny_core::limits::Mem;
use serde_json::{Map, Value, json};

use crate::manage::{self, Flags};
use crate::{manage_history, resources, run_live, run_use, user_cap};

/// How often a running command's session leases are beaten (the TTL is 20m).
pub const HEARTBEAT_EVERY: Duration = Duration::from_secs(5 * 60);
/// How often a waiting `run` asks the ledger again: well under
/// [`resources::RUN_STALE_MS`].
const QUEUED_POLL: Duration = Duration::from_secs(5);
/// How often it says again that it waits: output, so its background shell
/// does not look hung.
const SAY_AGAIN: Duration = Duration::from_secs(5 * 60);
/// Set (non-empty): never use systemd; run plain.
pub const NO_SYSTEMD_ENV: &str = "GIVERNY_RUN_NO_SYSTEMD";
/// Where the shim writes what it read of the scope.
const STATS_ENV: &str = "GIVERNY_RUN_STATS";
/// The scope's unit, for the shim's watcher (giverny#426).
const UNIT_ENV: &str = "GIVERNY_RUN_UNIT";
/// `run`'s pid: the shim's watcher stops the scope once it is gone.
const PID_ENV: &str = "GIVERNY_RUN_PID";
/// Every `run` scope's `CPUWeight` (giverny#387): systemd's default, the
/// same for every worker's command — CPU is shared, not leased — and below
/// the Claude tabs' ([`crate::tab_cap::TAB_CPU_WEIGHT`]).
pub const RUN_CPU_WEIGHT: u64 = 100;

/// Runs the command inside its scope, then reads the scope's cgroup while
/// it still exists. `started` first, so an empty file means the scope never
/// ran (systemd-run failed) and the command can be run plain instead.
const SHIM: &str = r#"# giverny manage run: run the command in its systemd scope, then
# record the scope's peak memory and OOM kills while the scope still exists.
s="$GIVERNY_RUN_STATS"
cg=$(sed -n 's/^0:://p' /proc/self/cgroup 2>/dev/null)
[ -n "$cg" ] || cg=/nonexistent
d="/sys/fs/cgroup$cg"
[ -n "$s" ] && printf 'started\ncgroup %s\n' "$d" > "$s" 2>/dev/null
# giverny#426: a `run` that dies before its command (SIGKILL, say) must not
# leave the command running here. A watcher, in a session of its own so a
# signal to run's group does not take it, stops this scope once run's pid
# is gone: SIGTERM to its processes, then cgroup.kill. Only this scope, and
# only when it is the unit run named; any doubt and there is no watcher.
w=
u="$GIVERNY_RUN_UNIT"
case "$d" in
  */"$u".scope)
    if [ -n "$u" ] && [ -n "$GIVERNY_RUN_PID" ] && [ -e "$d/cgroup.procs" ]; then
      ss=; command -v setsid >/dev/null 2>&1 && ss=setsid
      $ss sh -c 'trap "" TERM HUP INT QUIT
while kill -0 "$1" 2>/dev/null; do sleep 1; done
for p in $(cat "$2/cgroup.procs" 2>/dev/null); do kill -TERM "$p" 2>/dev/null; done
sleep 3
echo 1 > "$2/cgroup.kill" 2>/dev/null || systemctl --user kill --signal=KILL "$3.scope" >/dev/null 2>&1' \
        sh "$GIVERNY_RUN_PID" "$d" "$u" </dev/null >/dev/null 2>&1 &
      w=$!
    fi;;
esac
# The command goes first when the slice runs out of memory, before any
# claude and before this shim, which still has to read the cgroup.
sh -c 'echo 500 > /proc/self/oom_score_adj 2>/dev/null; exec "$@"' sh "$@"
rc=$?
# Ended on its own: the watcher goes (with its group, when setsid made one),
# and whatever the command left running on purpose stays.
[ -n "$w" ] && { kill -9 -"$w" 2>/dev/null || kill -9 "$w" 2>/dev/null; }
if [ -n "$s" ]; then
  {
    echo started
    [ -r "$d/memory.peak" ] && echo "peak $(cat "$d/memory.peak")"
    grep '^oom_kill ' "$d/memory.events" 2>/dev/null
  } > "$s" 2>/dev/null
fi
exit $rc
"#;

/// How the command is run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// In a `systemd-run --user --scope`; `expand_flag` when systemd is new
    /// enough (254) to take `--expand-environment=no`, so a `$` in the
    /// command is never expanded by systemd.
    Systemd { expand_flag: bool },
    /// Plain, uncapped: the lease is advisory.
    Plain,
}

/// A user systemd that `systemd-run --user --scope` can use, else plain.
pub fn detect_mode() -> Mode {
    if std::env::var_os(NO_SYSTEMD_ENV).is_some_and(|v| !v.is_empty()) {
        return Mode::Plain;
    }
    #[cfg(target_os = "linux")]
    {
        use std::process::Stdio;
        let quiet = |c: &mut Command| {
            c.stdin(Stdio::null()).stderr(Stdio::null());
        };
        let mut show = Command::new("systemctl");
        show.args(["--user", "show", "-p", "Version", "--value"]);
        quiet(&mut show);
        let major = show
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .split(|c: char| !c.is_ascii_digit())
                    .next()
                    .and_then(|n| n.parse::<u32>().ok())
            });
        let mut run = Command::new("systemd-run");
        run.arg("--version").stdout(Stdio::null());
        quiet(&mut run);
        if let Some(major) = major
            && run.status().is_ok_and(|s| s.success())
        {
            return Mode::Systemd {
                expand_flag: major >= 254,
            };
        }
    }
    Mode::Plain
}

/// Does `run` hold a command to its lease's bound here
/// ([`resources::lease_bound_mb`])? Under a systemd scope, or held by
/// Giverny itself ([`user_cap::active`]) — the probe `run` makes; else the
/// lease is advisory (giverny#456).
pub fn caps_here() -> bool {
    matches!(detect_mode(), Mode::Systemd { .. }) || user_cap::active()
}

/// Say beside the ledger whether this `run` held its command
/// ([`resources::run_caps_path`]), so the ledger counts leases by it. Only
/// when that changed; a failure costs only that.
fn record_caps(ledger: &Path, capped: bool) {
    let path = resources::run_caps_path(ledger);
    let word = if capped { "capped" } else { "advisory" };
    if std::fs::read_to_string(&path).is_ok_and(|t| t.trim() == word) {
        return;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&tmp, format!("{word}\n")).is_ok() && std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// What the command is held to: the lease's RAM (0 = no memory cap), and
/// the build jobs that RAM pays for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cap {
    pub ram_mb: u64,
    /// `CARGO_BUILD_JOBS` unless set ([`jobs_for`]).
    pub jobs: u32,
}

impl Cap {
    /// `3G, 3 jobs`.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if self.ram_mb > 0 {
            parts.push(Mem(self.ram_mb).to_string());
        }
        parts.push(match self.jobs {
            1 => "1 job".to_string(),
            n => format!("{n} jobs"),
        });
        parts.join(", ")
    }
}

/// Build jobs for a lease of `ram_mb` (giverny#387): about one a GiB —
/// what a rustc job peaks at — at least one, at most `cores` (the limit's).
/// From RAM, not from cores: more idle cores must never push a build past
/// the memory it holds. A lease of no RAM builds by `default_mb`.
pub fn jobs_for(ram_mb: u64, default_mb: u64, cores: u32) -> u32 {
    let mb = if ram_mb > 0 { ram_mb } else { default_mb };
    let jobs = u32::try_from(mb / 1024).unwrap_or(u32::MAX);
    jobs.min(cores.max(1)).max(1)
}

/// `cmd` as a plain run starts it (giverny#387): on macOS, which has no
/// systemd scope to weigh it, at low priority — `taskpolicy -c utility`,
/// when it is there — so the person's own work goes first and a build
/// still gets every idle core. As given anywhere else: Linux has its
/// scope, and other platforms are not supported for this.
pub fn low_priority(cmd: &[String]) -> Vec<String> {
    if cfg!(target_os = "macos") && Path::new(TASKPOLICY).exists() {
        return [TASKPOLICY, "-c", "utility"]
            .iter()
            .map(|s| s.to_string())
            .chain(cmd.iter().cloned())
            .collect();
    }
    cmd.to_vec()
}

/// macOS's tool for a process's QoS clamp.
const TASKPOLICY: &str = "/usr/sbin/taskpolicy";

/// A unit name from `task`: `giverny-run-giverny_161-4242`.
pub fn unit_name(task: &str, pid: u32) -> String {
    let t: String = task
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    format!("giverny-run-{t}-{pid}")
}

/// `systemd-run`'s arguments for `cmd` in a capped scope, through `shim`.
pub fn scope_args(
    expand_flag: bool,
    unit: &str,
    task: &str,
    cap: &Cap,
    shim: &Path,
    cmd: &[String],
) -> Vec<String> {
    let mut a: Vec<String> = ["--user", "--scope", "--quiet", "--collect"]
        .map(String::from)
        .into();
    if expand_flag {
        a.push("--expand-environment=no".into());
    }
    // Beside the Claude tabs, inside the machine's budget (giverny#262).
    a.push(format!("--slice={}", crate::tab_cap::SLICE));
    a.push(format!("--unit={unit}"));
    a.push(format!(
        "--description=giverny manage run {}",
        task.replace('%', "%%")
    ));
    let mut prop = |p: String| {
        a.push("-p".into());
        a.push(p);
    };
    // Guarantees from the grant; the slice is the hard ceiling. A soft
    // `MemoryHigh` at twice the grant keeps one runaway from taking the
    // whole slice from its neighbours: above it the kernel reclaims and
    // slows the command, and never kills it.
    if cap.ram_mb > 0 {
        prop(format!("MemoryLow={}M", cap.ram_mb));
        prop(format!("MemoryHigh={}M", high_mb(cap)));
    }
    // One weight for every run, below the tabs': CPU is shared (giverny#387).
    prop(format!("CPUWeight={RUN_CPU_WEIGHT}"));
    // A kill when the slice runs out stops only the command: the shim lives
    // on to read the cgroup, and the scope is not torn down under it.
    prop("OOMPolicy=continue".into());
    a.push("--".into());
    a.push("sh".into());
    a.push(shim.display().to_string());
    a.extend(cmd.iter().cloned());
    a
}

/// Where a run's memory is throttled: twice its grant.
pub fn high_mb(cap: &Cap) -> u64 {
    resources::lease_bound_mb(cap.ram_mb)
}

/// What the shim read of the scope.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScopeStats {
    /// The shim ran: the scope was made.
    pub started: bool,
    pub peak_bytes: Option<u64>,
    pub oom_kills: u64,
}

pub fn parse_stats(text: &str) -> ScopeStats {
    let mut s = ScopeStats::default();
    for line in text.lines() {
        let mut w = line.split_whitespace();
        match (w.next(), w.next().and_then(|n| n.parse::<u64>().ok())) {
            (Some("started"), _) => s.started = true,
            (Some("peak"), Some(n)) => s.peak_bytes = Some(n),
            (Some("oom_kill"), Some(n)) => s.oom_kills = n,
            _ => {}
        }
    }
    s
}

/// One run, measured.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Measured {
    pub exit: i32,
    /// The signal that killed the command, when `wait4` saw one.
    pub signal: Option<i32>,
    pub peak_mb: Option<u64>,
    pub cpu_ms: Option<u64>,
    pub wall_ms: u64,
    pub oom_kills: u64,
    /// Held: by a systemd scope, or by Giverny itself ([`Measured::held_mb`]).
    pub capped: bool,
    /// Held by Giverny itself, with no cgroups here (macOS;
    /// [`crate::user_cap::RunGuard`]): the memory it was held to, MiB.
    pub held_mb: Option<u64>,
    /// `run` itself got this signal and stopped the command's scope
    /// (giverny#426); `exit` is then 128 + it.
    pub stopped_by: Option<i32>,
    /// What its scope held over its life (giverny#590).
    pub curve: Option<run_use::Curve>,
}

/// Knobs a test turns.
#[derive(Debug, Clone, Copy)]
pub struct Opts {
    pub mode: Mode,
    pub heartbeat_every: Duration,
    /// Ignore Ctrl-C and Ctrl-\ while the command runs, as a shell does, so
    /// the command's usage is still recorded (the CLI only: it is
    /// process-wide).
    pub ignore_signals: bool,
    /// A plain command is held by Giverny itself ([`crate::user_cap`]):
    /// [`user_cap::active`] for the CLI (macOS, or the Linux stand-in);
    /// said outright by a test, so the suite means the same whatever its
    /// environment (giverny#389).
    pub hold: bool,
    /// Where a signal `run` caught is set (giverny#426), and the scope —
    /// run plain, the command's tree (giverny#436) — is stopped once it is. The CLI's is [`CAUGHT`], set by the
    /// SIGTERM/SIGHUP/SIGINT handlers it takes while the command runs; a
    /// test sets its own.
    pub stop: Option<&'static AtomicI32>,
    /// How long the scope's processes have between SIGTERM and SIGKILL.
    pub stop_grace: Duration,
    /// Keep the command's output in its row's log as well
    /// ([`crate::run_log`], giverny#568), passing it on unchanged.
    pub tee: bool,
}

/// The signal `run` caught while its scope ran (0: none).
pub static CAUGHT: AtomicI32 = AtomicI32::new(0);
/// Between a stopped scope's SIGTERM and its SIGKILL.
pub const STOP_GRACE: Duration = Duration::from_secs(3);

/// `giverny manage run`, from [`manage::run_in_code`].
pub fn run(
    dir: &Path,
    ledger: &Path,
    session: &str,
    task: &str,
    flags: &Flags,
    cap: Option<&resources::Capacity>,
) -> Result<(String, i32), String> {
    let opts = Opts {
        mode: detect_mode(),
        heartbeat_every: HEARTBEAT_EVERY,
        ignore_signals: true,
        hold: user_cap::active(),
        stop: Some(&CAUGHT),
        stop_grace: STOP_GRACE,
        tee: true,
    };
    run_with(dir, ledger, session, task, flags, cap, opts)
}

fn say(task: &str, s: &str) {
    eprintln!("giverny manage run {task}: {s}");
}

/// [`run`] with its knobs.
pub fn run_with(
    dir: &Path,
    ledger: &Path,
    session: &str,
    task: &str,
    flags: &Flags,
    cap: Option<&resources::Capacity>,
    opts: Opts,
) -> Result<(String, i32), String> {
    if let Some(n) = flags.cpu_note() {
        say(task, n);
    }
    let ledger_cap = cap;
    let Some(Admitted {
        lease,
        claimed,
        slots,
    }) = admit(dir, ledger, session, task, flags, cap)?
    else {
        return Ok((String::new(), resources::exit::REFUSED));
    };
    // The limits (the jobs' cores; the ceiling where Giverny holds it
    // itself) and the default lease.
    let (limit, default_mb) = match cap {
        Some(c) => (
            user_cap::Ceiling {
                ram_mb: c.limits.ram.0,
                cpu_cores: c.limits.cpu_cores,
            },
            c.default_lease.ram.0,
        ),
        None => (
            user_cap::Ceiling::now(),
            giverny_core::config::DefaultLease::load().ram.0,
        ),
    };
    let cores = limit.cpu_cores;
    let started_ms = manage::now_ms();
    let held = {
        let cap = Cap {
            ram_mb: lease.ram_mb,
            jobs: jobs_for(lease.ram_mb, default_mb, cores),
        };
        let hb = Heartbeat::start(
            ledger.to_path_buf(),
            session.to_string(),
            opts.heartbeat_every,
        );
        // The row's page shows what ran and its output (giverny#545, #568),
        // so a manager's own command needs no worker to follow it.
        let log = opts
            .tee
            .then(|| start_log(dir, session, task, &flags.command))
            .flatten();
        let m = execute(
            ledger,
            session,
            task,
            &cap,
            limit,
            &flags.command,
            opts,
            log,
        );
        drop(hb);
        m.map(|m| (m, cap))
    };
    // Whatever happened, its slots and its memory are free again: a lease
    // `run` claimed goes back (unless another `run` of the task goes under
    // it), any other is idle.
    drop(slots);
    let now = manage::now_ms();
    let others = !run_live::task_runs(&run_live::runs_dir(ledger), session, task).is_empty();
    if !claimed || others {
        let at = lease.granted_at;
        if let Err(e) =
            resources::run_ended_at(ledger, Some(dir), session, task, at, now, ledger_cap)
        {
            say(task, &format!("could not mark its lease idle: {e}"));
        }
    } else {
        match resources::release_at(ledger, Some(dir), session, task, now, ledger_cap) {
            Ok(_) => resources::annotate_row(dir, session, task, None),
            Err(e) => say(
                task,
                &format!("could not release the lease it claimed: {e}"),
            ),
        }
    }
    let (m, cap) = held?;
    if let Some(c) = m.curve.as_ref().filter(|_| m.wall_ms >= run_use::MIN_MS) {
        let rec = run_use::Record {
            session: session.to_string(),
            task: task.to_string(),
            repo: lease.repo.clone(),
            cmd: short_cmd(&flags.command),
            started_ms,
            wall_s: m.wall_ms / 1000,
            exit: m.exit,
            oom_kills: m.oom_kills,
            ram_mb: lease.ram_mb,
            counted_mb: resources::expected_within(
                lease.peak_mb,
                (cap.ram_mb > 0).then(|| high_mb(&cap)),
                lease.ram_mb,
                default_mb,
            ),
            peak_mb: m.peak_mb,
            step_s: c.step.as_secs(),
            held_mb: c.held_mb.clone(),
            slice_mb: c.slice_mb.clone(),
        };
        if let Err(e) = run_use::append(&run_use::path(ledger), &rec, run_use::MAX_BYTES) {
            say(task, &format!("could not record its memory over time: {e}"));
        }
    }
    let _ = resources::heartbeat(ledger, Some(dir), session, manage::now_ms(), ledger_cap);
    let recorded = manage::edit_row(dir, session, task, |row| {
        record_usage(row, &m, &cap, &flags.command, manage::now_ms())
    });
    // Its row lands when this was what it waited on: no worker, or its
    // worker ended, and nothing else of it runs (giverny#580).
    crate::manage_land::after_run(dir, session, task, manage::now_ms());
    say(task, &summary(&m, &cap));
    let more = Mem((cap.ram_mb * 2).max(1024));
    if m.oom_kills > 0 && m.held_mb.is_some() {
        say(
            task,
            &format!(
                "killed (OOM): its command passed the memory Giverny holds it to on this \
                 machine, which has no cgroups ({}: twice its lease, within the limits). Its \
                 lease was {}. Ask for more: `giverny manage release {task}` then `giverny \
                 manage claim {task} --ram {more}` (or have the manager do it), and run it again",
                Mem(m.held_mb.unwrap_or(0)),
                Mem(cap.ram_mb)
            ),
        );
    } else if m.oom_kills > 0 {
        say(
            task,
            &format!(
                "killed (OOM): the Claude work on this machine together ran out of the memory \
                 the limits allow ({}), and this command was the one to go. Its lease was {}. \
                 Ask for more: `giverny manage release {task}` then `giverny manage claim \
                 {task} --ram {more}` (or have the manager do it), and run it again",
                crate::tab_cap::SLICE,
                Mem(cap.ram_mb)
            ),
        );
    } else if m.held_mb.is_some() && m.signal == Some(9) {
        say(
            task,
            "killed by SIGKILL: perhaps the Giverny app's memory ceiling (the Claude work on \
             this machine together passed the limits), perhaps someone else",
        );
    } else if m.capped && m.signal == Some(9) && cap.ram_mb > 0 {
        say(
            task,
            "killed by SIGKILL: perhaps the slice's memory ceiling, perhaps someone else",
        );
    }
    if !recorded {
        say(
            task,
            "no row for it in this manager session, so the usage is on no row and will not reach the history",
        );
    }
    Ok((String::new(), m.exit))
}

/// `exit 0; peak 1.2G of 3G, 45.1s CPU in 30.2s`.
pub fn summary(m: &Measured, cap: &Cap) -> String {
    let secs = |ms: u64| format!("{:.1}s", ms as f64 / 1000.0);
    let mut s = match (m.stopped_by, m.signal) {
        (Some(sig), _) => format!("exit {} (stopped: run got {})", m.exit, signal_name(sig)),
        (None, Some(sig)) => format!("exit {} (signal {sig})", m.exit),
        (None, None) => format!("exit {}", m.exit),
    };
    let peak = m
        .peak_mb
        .map(|p| Mem(p).to_string())
        .unwrap_or_else(|| "?".into());
    if m.capped && cap.ram_mb > 0 {
        s.push_str(&format!("; peak {peak} of {}", Mem(cap.ram_mb)));
    } else {
        s.push_str(&format!("; peak {peak}"));
    }
    if let Some(c) = m.cpu_ms {
        s.push_str(&format!(", {} CPU", secs(c)));
    }
    s.push_str(&format!(" in {}", secs(m.wall_ms)));
    if !m.capped {
        s.push_str(" (uncapped)");
    }
    s
}

/// A `run` that may start: its lease, reserved, and its slots.
struct Admitted {
    lease: resources::Lease,
    /// `run` claimed the lease itself, so gives it back.
    claimed: bool,
    slots: Vec<SlotLock>,
}

/// What a waiting `run` was last found waiting for, said when it changes.
#[derive(PartialEq)]
enum Waits {
    Room,
    Slot(String),
}

/// Wait for this `run`'s turn ([`resources::Ledger::admit_run`]): its slots
/// and its memory, taken together under the ledger's lock. `None`: refused,
/// already said.
fn admit(
    dir: &Path,
    ledger: &Path,
    session: &str,
    task: &str,
    flags: &Flags,
    cap: Option<&resources::Capacity>,
) -> Result<Option<Admitted>, String> {
    let default = match cap {
        Some(c) => c.default_lease,
        None => giverny_core::config::DefaultLease::load(),
    };
    let repo = flags.repo.clone().or_else(|| {
        let cwd = std::env::current_dir().unwrap_or_default();
        manage_history::repo_of(task, &cwd)
    });
    let peaks = manage::Peaks::load(dir);
    let req = resources::Request {
        ram_mb: flags.ram_mb.unwrap_or(default.ram.0),
        peak_mb: peaks.expected(session, task, repo.as_deref()),
        ..flags.request()
    };
    let me = std::process::id().to_string();
    let queued_at = manage::now_ms();
    let mut waits: Option<Waits> = None;
    let mut said = Instant::now();
    // It opened the row's waiting span, so it closes it.
    let mut waiting = false;
    loop {
        let capacity = match cap {
            Some(c) => c.clone(),
            None => resources::Capacity::detect(ledger)?,
        };
        let now = manage::now_ms();
        let (answer, slots) = resources::with_ledger(ledger, now, |l| {
            peaks.fill(l);
            let own = l.lease(session, task).map(|l| l.slots.clone());
            let wanted = own.unwrap_or_default().into_iter().chain(req.slots.clone());
            let (slots, busy) = try_slots(ledger, wanted.collect())?;
            let ask = resources::RunAsk {
                session,
                task,
                repo: repo.as_deref(),
                run: &me,
                req: &req,
                ram_given: flags.ram_mb.is_some(),
                busy_slot: busy.as_deref(),
                queued_at,
            };
            let left = |s: &str, t: &str| resources::eta_or_estimate_s(dir, s, t, now);
            Ok::<_, String>((l.admit_run(&capacity, &ask, now, &left), slots))
        })??;
        let eta = |s: &str, t: &str| resources::eta_left_s(dir, s, t, now);
        let (outcome, slot) = match answer {
            resources::RunAnswer::Go { lease, claimed } => {
                for s in &slots {
                    s.sign(session, task);
                }
                if waiting {
                    manage::mark_waiting(dir, session, task, None, now);
                }
                if let Some(out) = &claimed {
                    resources::annotate_row(dir, session, task, resources::row_lease(out, &req));
                    let line = resources::outcome_line(task, out, &eta);
                    say(task, &format!("held no lease, so claimed one: {line}"));
                    if flags.ram_mb.is_none()
                        && let Some(w) = default_lease_word(task, &flags.command, lease.ram_mb)
                    {
                        say(task, &w);
                    }
                } else if waits.is_some() {
                    say(task, "its turn: starting");
                }
                return Ok(Some(Admitted {
                    lease,
                    claimed: claimed.is_some(),
                    slots,
                }));
            }
            resources::RunAnswer::Refused(why) => {
                say(task, &format!("held no lease and cannot claim one: {why}"));
                if waiting {
                    manage::mark_waiting(dir, session, task, None, now);
                }
                return Ok(None);
            }
            resources::RunAnswer::Wait { outcome, slot } => (outcome, slot),
        };
        // Not its turn: whoever's it is may take the slots.
        drop(slots);
        let what = slot.clone().map_or(Waits::Room, Waits::Slot);
        let changed = waits.as_ref() != Some(&what);
        if changed || said.elapsed() >= SAY_AGAIN {
            let (note, line) = wait_words(ledger, task, &outcome, slot.as_deref(), &eta);
            let tail = if waits.is_none() { IF_TIMED_OUT } else { "" };
            say(task, &format!("{line}{tail}"));
            said = Instant::now();
            if changed {
                if waiting {
                    manage::mark_waiting(dir, session, task, None, now);
                }
                let note = format!("giverny manage run: {note}");
                waiting = manage::mark_waiting(dir, session, task, Some(&note), now);
            }
        }
        waits = Some(what);
        // A slot another command has is worth a look every second (one
        // `flock`): the build folder should not stand empty between turns.
        let asked = Instant::now();
        loop {
            std::thread::sleep(Duration::from_secs(1));
            let free = slot
                .as_deref()
                .is_some_and(|s| slot_taken_by(ledger, s).is_none());
            if free || asked.elapsed() >= QUEUED_POLL {
                break;
            }
        }
    }
}

/// Said once by a `run` that waits: a Bash call can time out under it.
const IF_TIMED_OUT: &str = ". Nothing is wrong and nothing is lost by waiting. If your Bash call \
     times out first, run the same command again, in the background \
     (`run_in_background`), and its end wakes you: its place in line is kept for 10 minutes";

/// What a waiting `run` says of itself: the row's note, and the line.
fn wait_words(
    ledger: &Path,
    task: &str,
    out: &resources::Outcome,
    slot: Option<&str>,
    eta: &dyn Fn(&str, &str) -> Option<i64>,
) -> (String, String) {
    let resources::Outcome::Queued {
        behind,
        request,
        short,
        ..
    } = out
    else {
        return ("waiting".into(), "waiting".into());
    };
    if let Some(s) = slot {
        let by = slot_taken_by(ledger, s)
            .filter(|t| !t.is_empty())
            .or(behind.clone())
            .map(|t| format!(", {t} has it"))
            .unwrap_or_default();
        return (
            format!("waiting for slot {s}{by}"),
            format!("waiting for slot {s}{by}; it reserves no memory until its turn"),
        );
    }
    let need = resources::short_need(short, request.ram_mb, request.vram_mb);
    let after = behind
        .as_ref()
        .map(|b| format!(" behind {b}"))
        .unwrap_or_default();
    (
        format!("waiting for {need}{after}"),
        format!(
            "waiting for room: {}",
            resources::outcome_words(task, out, eta)
        ),
    )
}

/// Programs whose command is a build: one that may need more than the
/// default lease.
const BUILDERS: &[&str] = &[
    "cargo",
    "cargo-shared",
    "cargo-zigbuild",
    "build-win",
    "rustc",
    "make",
    "ninja",
    "cmake",
    "gradle",
    "mvn",
];

/// Whether `cmd` looks like a build: any of its words a [`BUILDERS`]
/// program, by its file name.
pub fn looks_like_build(cmd: &[String]) -> bool {
    cmd.iter().flat_map(|a| a.split_whitespace()).any(|w| {
        let name = w.rsplit(['/', '\\']).next().unwrap_or(w);
        BUILDERS.contains(&name)
    })
}

/// A word when `run` claimed the default lease (no `--ram`) for what looks
/// like a build (giverny#577): above twice it the build is slowed, not
/// killed, and can crawl for hours unseen.
pub fn default_lease_word(task: &str, cmd: &[String], ram_mb: u64) -> Option<String> {
    if ram_mb == 0 || !looks_like_build(cmd) {
        return None;
    }
    Some(format!(
        "a build on the default lease ({}): above {} it is slowed, not killed, and can crawl \
         for hours. If it needs more, stop it and claim first: `giverny-manage claim {task} \
         --ram <more>`, then `run` again. Giverny tells the manager if it starves.",
        Mem(ram_mb),
        Mem(resources::lease_bound_mb(ram_mb)),
    ))
}

/// `cargo:/x/target` → `cargo_3a_2fx_2ftarget.lock`: every character a
/// file name may not safely hold, escaped, so two slots never share a file.
pub fn slot_file(slot: &str) -> String {
    let mut s = String::new();
    for c in slot.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '.') {
            s.push(c);
        } else {
            let mut b = [0u8; 4];
            for byte in c.encode_utf8(&mut b).bytes() {
                s.push_str(&format!("_{byte:02x}"));
            }
        }
    }
    format!("{s}.lock")
}

/// An exclusive hold on one slot's lock file, let go when dropped (or when
/// the process dies: `flock`).
pub struct SlotLock {
    #[cfg(unix)]
    file: std::fs::File,
}

impl SlotLock {
    /// Write who holds it into the file, for those who wait to say.
    fn sign(&self, session: &str, task: &str) {
        #[cfg(unix)]
        {
            use std::io::{Seek, Write};
            let mut f = &self.file;
            let _ = f.set_len(0);
            let _ = f.rewind();
            let _ = writeln!(f, "{task}\n{session}");
        }
        #[cfg(not(unix))]
        let _ = (session, task);
    }
}

fn slot_path(ledger: &Path, slot: &str) -> PathBuf {
    let dir = ledger.parent().unwrap_or(Path::new(".")).join("slots");
    dir.join(slot_file(slot))
}

/// The task whose `run` has `slot` now (empty when it did not say), or
/// `None` when it is free.
fn slot_taken_by(ledger: &Path, slot: &str) -> Option<String> {
    match lock_slot(ledger, slot) {
        Ok(None) => Some(
            std::fs::read_to_string(slot_path(ledger, slot))
                .ok()
                .and_then(|t| t.lines().next().map(String::from))
                .unwrap_or_default(),
        ),
        _ => None,
    }
}

/// Take `slot`'s lock under `ledger`'s directory; `None` when another holds
/// it.
pub fn lock_slot(ledger: &Path, slot: &str) -> Result<Option<SlotLock>, String> {
    let path = slot_path(ledger, slot);
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        loop {
            // SAFETY: a valid open descriptor; flock only locks it.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Some(SlotLock { file }));
            }
            let e = std::io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EWOULDBLOCK) => return Ok(None),
                _ => return Err(format!("{}: {e}", path.display())),
            }
        }
    }
    #[cfg(not(unix))]
    {
        // No flock: the ledger's own exclusivity is all there is.
        Ok(Some(SlotLock {}))
    }
}

/// Every one of `slots`, or none and the first another `run` has.
fn try_slots(
    ledger: &Path,
    mut slots: Vec<String>,
) -> Result<(Vec<SlotLock>, Option<String>), String> {
    slots.sort();
    slots.dedup();
    let mut held = Vec::new();
    for s in slots {
        match lock_slot(ledger, &s)? {
            Some(l) => held.push(l),
            None => return Ok((Vec::new(), Some(s))),
        }
    }
    Ok((held, None))
}

/// Beats `session`'s leases every `every` until dropped.
struct Heartbeat {
    stop: Option<std::sync::mpsc::Sender<()>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Heartbeat {
    fn start(ledger: PathBuf, session: String, every: Duration) -> Heartbeat {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(every) {
                if let Err(e) =
                    resources::heartbeat(&ledger, None, &session, manage::now_ms(), None)
                {
                    eprintln!("giverny manage run: heartbeat: {e}");
                }
            }
        });
        Heartbeat {
            stop: Some(tx),
            handle: Some(handle),
        }
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Write the shim beside the ledger (only when its bytes differ).
fn shim_path(ledger: &Path) -> Result<PathBuf, String> {
    let dir = ledger.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let path = dir.join("run-shim.sh");
    if std::fs::read(&path).is_ok_and(|b| b == SHIM.as_bytes()) {
        return Ok(path);
    }
    let tmp = dir.join(format!("run-shim.sh.{}.tmp", std::process::id()));
    std::fs::write(&tmp, SHIM)
        .and_then(|_| std::fs::rename(&tmp, &path))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

fn stats_path(ledger: &Path) -> Result<PathBuf, String> {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = run_live::runs_dir(ledger);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(dir.join(format!(
        "{}-{}.stats",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )))
}

/// The row's log, opened for this run, with the row told what runs
/// (`log`, `run`: [`crate::run_log`], giverny#568). `None` when the task
/// has no row in this session (nothing would show it) or the log cannot be
/// written: the command runs as it would have, its output only passed on.
fn start_log(dir: &Path, session: &str, task: &str, cmd: &[String]) -> Option<std::fs::File> {
    use crate::run_log;
    let now = manage::now_ms();
    let feed = manage::file_for(dir, session);
    let path = run_log::log_file(&run_log::logs_dir(dir, &feed), task);
    let line = run_log::line_of(cmd);
    let when = jiff::Zoned::now().strftime("%Y-%m-%d %H:%M:%S").to_string();
    let existed = path.exists();
    let file = match run_log::open(&path, &line, &when) {
        Ok(f) => f,
        Err(e) => {
            say(
                task,
                &format!("could not keep its output in {}: {e}", path.display()),
            );
            return None;
        }
    };
    let transcript = crate::continuation::config_dir()
        .and_then(|c| crate::subagents::session_transcript(&c, session));
    let started = run_log::Started {
        cmd: line,
        started_ms: now,
        session: session.to_string(),
        by: crate::names::shown(dir, session, transcript.as_deref()),
        transcript,
        cwd: std::env::current_dir().ok(),
        // The subagent that called it, as the hook saw the call go out
        // (giverny#571): its row hangs under that agent's on the pane.
        agent: crate::calls::run_agent(dir, session, task),
    };
    let on_row = manage::edit_row(dir, session, task, |row| {
        row.insert("log".into(), json!(path.to_string_lossy()));
        row.insert("run".into(), started.to_json(&manage::stamp));
    });
    if !on_row {
        if !existed {
            let _ = std::fs::remove_file(&path);
            if let Some(d) = path.parent() {
                let _ = std::fs::remove_dir(d);
            }
        }
        return None;
    }
    Some(file)
}

/// Run `cmd` under `cap` and measure it. A scope systemd would not make
/// falls back to running plain, held by Giverny itself where it holds the
/// limits (macOS: [`crate::user_cap`]) under `limit`. With a `log`, the
/// command's output goes through `run` into it as well ([`crate::run_log`]).
#[allow(clippy::too_many_arguments)]
fn execute(
    ledger: &Path,
    session: &str,
    task: &str,
    cap: &Cap,
    limit: user_cap::Ceiling,
    cmd: &[String],
    opts: Opts,
    log: Option<std::fs::File>,
) -> Result<Measured, String> {
    let log_for = || log.as_ref().and_then(|f| f.try_clone().ok());
    if let Mode::Systemd { expand_flag } = opts.mode {
        let shim = shim_path(ledger)?;
        let stats = stats_path(ledger)?;
        let unit = unit_name(task, std::process::id());
        if let Err(err) = crate::tab_cap::cap_slice_now() {
            say(
                task,
                &format!("{} not capped: {err}", crate::tab_cap::SLICE),
            );
        }
        let mut c = Command::new("systemd-run");
        c.args(scope_args(expand_flag, &unit, task, cap, &shim, cmd))
            .env(STATS_ENV, &stats)
            // The shim's watcher stops the scope if `run` dies first.
            .env(UNIT_ENV, &unit)
            .env(PID_ENV, std::process::id().to_string());
        jobs_env(&mut c, cap);
        say(
            task,
            &format!(
                "leased {} in {unit}.scope, in {} (`systemctl --user status {unit}.scope`)",
                cap.describe(),
                crate::tab_cap::SLICE
            ),
        );
        // Seen by the management panel while it runs; the ledger counts its
        // lease at least at its `MemoryHigh` until it ends (giverny#456).
        let bound = (cap.ram_mb > 0).then(|| high_mb(cap));
        let live = run_live::register_bound(&stats, task, session, manage::now_ms(), bound, cmd);
        // giverny#426: a signal to `run` stops its scope, as Ctrl-C would
        // stop the command, and `run` still releases and records. Taken
        // before the spawn: a caught signal is the default again after exec.
        let mut stop = opts.stop.map(|caught| {
            caught.store(0, Ordering::Relaxed);
            ScopeStop::new(caught, &unit, opts.stop_grace)
        });
        #[cfg(unix)]
        let catching = (opts.ignore_signals && stop.is_some()).then(CatchSignals::new);
        let sampler = run_use::Sampler::start(stats.clone(), run_use::EVERY);
        let w = spawn_wait(
            &mut c,
            "systemd-run",
            opts.ignore_signals,
            stop.as_mut(),
            log_for(),
            |_| (),
        )
        .map(|w| w.0);
        let curve = sampler.finish();
        #[cfg(unix)]
        drop(catching);
        drop(live);
        let stopped_by = stop.as_ref().and_then(ScopeStop::signal);
        if let Some(sig) = stopped_by {
            say(
                task,
                &format!(
                    "got {}: stopped its own scope {unit}.scope (SIGTERM, SIGKILL after {}s)",
                    signal_name(sig),
                    opts.stop_grace.as_secs()
                ),
            );
        }
        let st = std::fs::read_to_string(&stats)
            .map(|t| parse_stats(&t))
            .unwrap_or_default();
        let _ = std::fs::remove_file(&stats);
        let w = w?;
        if st.started {
            record_caps(ledger, true);
        }
        // Stopped, it never falls back to a plain run.
        if st.started || stopped_by.is_some() {
            let cg_mb = st.peak_bytes.map(|b| b.div_ceil(1024 * 1024));
            return Ok(Measured {
                // Stopped: `run` exits as the signal it got would have.
                exit: stopped_by.map_or(w.exit, |s| 128 + s),
                signal: w.signal,
                stopped_by,
                // What the cap measures; RSS only where the kernel has no
                // `memory.peak`.
                peak_mb: cg_mb.or(w.maxrss_mb),
                cpu_ms: w.cpu_ms,
                wall_ms: w.wall_ms,
                oom_kills: st.oom_kills,
                capped: st.started,
                held_mb: None,
                curve,
            });
        }
        say(
            task,
            &format!(
                "systemd-run did not make the scope (exit {}); running it plain, uncapped",
                w.exit
            ),
        );
    }
    // No cgroups (macOS): Giverny holds the command itself (giverny#389).
    let held = (opts.mode == Mode::Plain && opts.hold)
        .then(|| user_cap::Ceiling::for_run(cap.ram_mb, limit));
    // The app, when one holds this work, holds its CPU with every other
    // claude's: two duty cycles on one process would undo each other.
    let hold_cpu = held.is_some() && !user_cap::app_holds();
    match held {
        Some(ceiling) => say(
            task,
            &format!(
                "no cgroups here (macOS, or ${NO_SYSTEMD_ENV} set): leased {}, held by Giverny \
                 itself: killed above {} (twice its lease, within the limits), its CPU held to \
                 {} {}",
                cap.describe(),
                Mem(ceiling.ram_mb),
                user_cap::cores_text(ceiling.cpu_cores),
                if hold_cpu {
                    "by this run"
                } else {
                    "by the Giverny app with the tabs'"
                }
            ),
        ),
        None if opts.mode == Mode::Plain => say(
            task,
            &format!(
                "not capped (no user systemd here, or ${NO_SYSTEMD_ENV} set): \
                 running it plain, the lease ({}) advisory",
                cap.describe()
            ),
        ),
        None => {}
    }
    // No scope weighs it: on macOS, low priority instead, so the person's
    // work goes first (giverny#387). The `.live` file names the command
    // as given.
    let given = cmd;
    let cmd = low_priority(cmd);
    let mut c = Command::new(&cmd[0]);
    c.args(&cmd[1..]);
    jobs_env(&mut c, cap);
    // Seen by the app (which holds it with the tabs where there are no
    // cgroups) and by the ledger's CPU-busy check, as a scope is.
    record_caps(ledger, held.is_some());
    let live = stats_path(ledger).ok().and_then(|stats| {
        run_live::register_bound(
            &stats,
            task,
            session,
            manage::now_ms(),
            held.map(|c| c.ram_mb),
            given,
        )
    });
    // giverny#436: a signal to `run` stops the command's whole tree, as
    // under a scope; taken before the spawn, as there.
    let mut stop = opts.stop.map(|caught| {
        caught.store(0, Ordering::Relaxed);
        TreeStop::new(caught, opts.stop_grace)
    });
    #[cfg(unix)]
    let catching = (opts.ignore_signals && stop.is_some()).then(CatchSignals::new);
    let t = task.to_string();
    let waited = spawn_wait(
        &mut c,
        &cmd[0],
        opts.ignore_signals,
        stop.as_mut(),
        log_for(),
        |pid| {
            held.map(|ceiling| {
                user_cap::RunGuard::start(pid, ceiling, hold_cpu, move |s| say(&t, s))
            })
        },
    );
    #[cfg(unix)]
    drop(catching);
    let (w, guard) = waited?;
    drop(live);
    let seen = guard.map(user_cap::RunGuard::finish).unwrap_or_default();
    let stopped_by = stop.as_ref().and_then(TreeStop::signal);
    if let Some(sig) = stopped_by {
        say(
            task,
            &format!(
                "got {}: stopped its command and everything under it (SIGTERM, SIGKILL after {}s)",
                signal_name(sig),
                opts.stop_grace.as_secs()
            ),
        );
    }
    Ok(Measured {
        exit: stopped_by.map_or(w.exit, |s| 128 + s),
        signal: w.signal,
        // The whole tree's, where the guard watched it.
        peak_mb: match (seen.peak_mb, w.maxrss_mb) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        },
        cpu_ms: w.cpu_ms,
        wall_ms: w.wall_ms,
        oom_kills: seen.kills,
        capped: held.is_some(),
        held_mb: held.map(|c| c.ram_mb),
        stopped_by,
        curve: None,
    })
}

/// `CARGO_BUILD_JOBS=<jobs>` (from the lease's RAM) unless it is set
/// already.
fn jobs_env(c: &mut Command, cap: &Cap) {
    if std::env::var_os("CARGO_BUILD_JOBS").is_none() {
        c.env("CARGO_BUILD_JOBS", cap.jobs.max(1).to_string());
    }
}

struct Waited {
    exit: i32,
    signal: Option<i32>,
    cpu_ms: Option<u64>,
    maxrss_mb: Option<u64>,
    wall_ms: u64,
}

/// Spawn and reap `c`, with its rusage on Unix; `watch` is handed the
/// child's pid as it starts, and what it returns is held until the child
/// is reaped.
/// With `stop`, the wait polls it, and once it has stopped the scope (or
/// the command's tree) it sees that empty (or killed) before returning.
/// With a `log`, the child's stdout and stderr come through `run`, which
/// passes them on and keeps them there too ([`crate::run_log::Tee`]).
fn spawn_wait<G, S: Stop>(
    c: &mut Command,
    what: &str,
    ignore_signals: bool,
    stop: Option<&mut S>,
    log: Option<std::fs::File>,
    watch: impl FnOnce(u32) -> G,
) -> Result<(Waited, G), String> {
    use std::process::Stdio;
    if log.is_some() {
        c.stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    let t0 = Instant::now();
    let mut child = c.spawn().map_err(|e| format!("{what}: {e}"))?;
    let tee =
        log.map(|log| crate::run_log::Tee::start(child.stdout.take(), child.stderr.take(), log));
    let watching = watch(child.id());
    #[cfg(unix)]
    {
        let mut stop = stop;
        let _ = &mut child;
        // SIGINT is the scope stopper's when there is one; SIGQUIT is left
        // to the command either way.
        let _quiet = ignore_signals.then(|| IgnoreSignals::new(stop.is_none()));
        let pid = child.id() as libc::pid_t;
        let mut status: libc::c_int = 0;
        // SAFETY: zeroed rusage is a valid value; wait4 fills it.
        let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
        let flags = if stop.is_some() { libc::WNOHANG } else { 0 };
        loop {
            // SAFETY: our own child's pid, valid out-pointers.
            let r = unsafe { libc::wait4(pid, &mut status, flags, &mut ru) };
            if r == pid {
                break;
            }
            if r == 0 {
                if let Some(s) = stop.as_deref_mut() {
                    s.tick(child.id());
                }
                std::thread::sleep(STOP_POLL);
                continue;
            }
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EINTR) {
                return Err(format!("{what}: wait: {e}"));
            }
        }
        if let Some(s) = stop {
            s.finish();
        }
        let wall_ms = t0.elapsed().as_millis() as u64;
        if let Some(t) = tee {
            t.finish();
        }
        let (exit, signal) = if libc::WIFEXITED(status) {
            (libc::WEXITSTATUS(status), None)
        } else if libc::WIFSIGNALED(status) {
            let s = libc::WTERMSIG(status);
            (128 + s, Some(s))
        } else {
            (1, None)
        };
        let tv = |t: libc::timeval| t.tv_sec as u64 * 1000 + t.tv_usec as u64 / 1000;
        let cpu_ms = tv(ru.ru_utime) + tv(ru.ru_stime);
        // Linux counts KiB, macOS bytes.
        let rss = ru.ru_maxrss.max(0) as u64;
        let maxrss_mb = if cfg!(target_os = "macos") {
            rss.div_ceil(1024 * 1024)
        } else {
            rss.div_ceil(1024)
        };
        Ok((
            Waited {
                exit,
                signal,
                cpu_ms: Some(cpu_ms),
                maxrss_mb: (maxrss_mb > 0).then_some(maxrss_mb),
                wall_ms,
            },
            watching,
        ))
    }
    #[cfg(not(unix))]
    {
        let _ = (ignore_signals, stop);
        let st = child.wait().map_err(|e| format!("{what}: wait: {e}"))?;
        if let Some(t) = tee {
            t.finish();
        }
        Ok((
            Waited {
                exit: st.code().unwrap_or(1),
                signal: None,
                cpu_ms: None,
                maxrss_mb: None,
                wall_ms: t0.elapsed().as_millis() as u64,
            },
            watching,
        ))
    }
}

/// SIGQUIT, and SIGINT when `int`, ignored in this process until dropped.
/// Taken after the spawn, so the command keeps its own defaults.
#[cfg(unix)]
struct IgnoreSignals {
    int: Option<libc::sighandler_t>,
    quit: libc::sighandler_t,
}

#[cfg(unix)]
impl IgnoreSignals {
    fn new(int: bool) -> IgnoreSignals {
        // SAFETY: setting a disposition to SIG_IGN is always sound.
        unsafe {
            IgnoreSignals {
                int: int.then(|| libc::signal(libc::SIGINT, libc::SIG_IGN)),
                quit: libc::signal(libc::SIGQUIT, libc::SIG_IGN),
            }
        }
    }
}

#[cfg(unix)]
impl Drop for IgnoreSignals {
    fn drop(&mut self) {
        // SAFETY: restoring the dispositions `new` replaced.
        unsafe {
            if let Some(int) = self.int {
                libc::signal(libc::SIGINT, int);
            }
            libc::signal(libc::SIGQUIT, self.quit);
        }
    }
}

/// SIGTERM, SIGHUP and SIGINT caught into [`CAUGHT`] until dropped
/// (giverny#426), so a `run` told to go stops its scope first. One this
/// process ignored (`nohup`) stays ignored.
#[cfg(unix)]
struct CatchSignals {
    old: Vec<(libc::c_int, libc::sighandler_t)>,
}

#[cfg(unix)]
extern "C" fn on_signal(sig: libc::c_int) {
    // Async-signal-safe: one atomic store.
    CAUGHT.store(sig, Ordering::Relaxed);
}

#[cfg(unix)]
impl CatchSignals {
    fn new() -> CatchSignals {
        let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        let mut old = Vec::new();
        for sig in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
            // SAFETY: a handler that only stores an atomic.
            let prev = unsafe { libc::signal(sig, handler) };
            if prev == libc::SIG_IGN {
                // SAFETY: putting back the ignore it replaced.
                unsafe { libc::signal(sig, libc::SIG_IGN) };
            } else if prev != libc::SIG_ERR {
                old.push((sig, prev));
            }
        }
        CatchSignals { old }
    }
}

#[cfg(unix)]
impl Drop for CatchSignals {
    fn drop(&mut self) {
        for &(sig, prev) in &self.old {
            // SAFETY: restoring the disposition `new` replaced.
            unsafe { libc::signal(sig, prev) };
        }
    }
}

/// How often a wait with a [`ScopeStop`] looks again.
const STOP_POLL: Duration = Duration::from_millis(100);
/// How long a stopped scope is still watched after its SIGKILL.
const STOP_AFTER_KILL: Duration = Duration::from_secs(2);

#[cfg(unix)]
const SIGTERM: i32 = libc::SIGTERM;
#[cfg(unix)]
const SIGKILL: i32 = libc::SIGKILL;
#[cfg(not(unix))]
const SIGTERM: i32 = 15;
#[cfg(not(unix))]
const SIGKILL: i32 = 9;

/// `SIGTERM`, `SIGHUP`, `SIGINT`, else `signal <n>`.
fn signal_name(sig: i32) -> String {
    match sig {
        15 => "SIGTERM".into(),
        1 => "SIGHUP".into(),
        2 => "SIGINT".into(),
        n => format!("signal {n}"),
    }
}

/// Stops the run's own scope once `run` has caught a signal (giverny#426):
/// SIGTERM to every process in it, and after the grace `cgroup.kill` (or,
/// where that cannot be written, SIGKILL to each process still listed).
/// The scope is found from the child's own cgroup, and only when that is
/// the unit `run` named; else only the child itself (systemd-run, not yet
/// in its scope) is signalled. Doubt falls on the side of killing nothing.
pub struct ScopeStop {
    caught: &'static AtomicI32,
    unit: String,
    grace: Duration,
    /// Where `/proc` and the cgroup tree are (a test's fakes).
    proc_root: PathBuf,
    cgroup_root: PathBuf,
    /// The scope's directory, learnt from the child while it lives (so a
    /// child that dies with the signal still leaves it known).
    scope: Option<PathBuf>,
    stopping: Option<Stopping>,
}

/// A stop under way.
struct Stopping {
    signal: i32,
    at: Instant,
    /// The child, signalled itself when the scope is not known.
    child: Option<u32>,
    killed: bool,
}

impl ScopeStop {
    pub fn new(caught: &'static AtomicI32, unit: &str, grace: Duration) -> ScopeStop {
        ScopeStop::with_roots(caught, unit, grace, "/proc", CGROUP_ROOT)
    }

    pub fn with_roots(
        caught: &'static AtomicI32,
        unit: &str,
        grace: Duration,
        proc_root: impl Into<PathBuf>,
        cgroup_root: impl Into<PathBuf>,
    ) -> ScopeStop {
        ScopeStop {
            caught,
            unit: unit.to_string(),
            grace,
            proc_root: proc_root.into(),
            cgroup_root: cgroup_root.into(),
            scope: None,
            stopping: None,
        }
    }

    /// The signal it stopped the scope for.
    pub fn signal(&self) -> Option<i32> {
        self.stopping.as_ref().map(|s| s.signal)
    }

    /// While the child (not yet reaped, so its pid is its own) runs: learns
    /// the scope, starts the stop once a signal is in, kills past the grace.
    pub fn tick(&mut self, child: u32) {
        if self.scope.is_none() {
            self.scope =
                std::fs::read_to_string(self.proc_root.join(child.to_string()).join("cgroup"))
                    .ok()
                    .and_then(|text| scope_dir(&text, &self.unit, &self.cgroup_root));
        }
        self.begin(Some(child));
        self.escalate();
    }

    /// A caught signal starts the stop: SIGTERM to the scope's processes,
    /// else to the child alone.
    fn begin(&mut self, child: Option<u32>) {
        if self.stopping.is_some() {
            return;
        }
        let sig = self.caught.load(Ordering::Relaxed);
        if sig == 0 {
            return;
        }
        match (&self.scope, child) {
            (Some(dir), _) => signal_procs(dir, SIGTERM),
            (None, Some(pid)) => send(pid, SIGTERM),
            (None, None) => {}
        }
        self.stopping = Some(Stopping {
            signal: sig,
            at: Instant::now(),
            child,
            killed: false,
        });
    }

    /// Past the grace: SIGKILL, once.
    fn escalate(&mut self) {
        let Some(s) = self.stopping.as_mut() else {
            return;
        };
        if s.killed || s.at.elapsed() < self.grace {
            return;
        }
        s.killed = true;
        match (&self.scope, s.child) {
            (Some(dir), _) => {
                if std::fs::write(dir.join("cgroup.kill"), "1").is_err() {
                    signal_procs(dir, SIGKILL);
                }
            }
            (None, Some(pid)) => send(pid, SIGKILL),
            (None, None) => {}
        }
    }

    /// After the child is reaped (its pid no longer ours): a signal caught
    /// meanwhile still stops the scope, which is watched until it is empty,
    /// killed past the grace, and let go a little after that.
    pub fn finish(&mut self) {
        if let Some(s) = self.stopping.as_mut() {
            s.child = None;
        }
        self.begin(None);
        let Some(dir) = self.scope.clone() else {
            return;
        };
        while let Some(s) = self.stopping.as_ref() {
            if live_procs(&dir).is_empty() || s.at.elapsed() >= self.grace + STOP_AFTER_KILL {
                return;
            }
            self.escalate();
            std::thread::sleep(STOP_POLL);
        }
    }
}

/// What a `run` told to go stops, polled by [`spawn_wait`]: its scope
/// ([`ScopeStop`], giverny#426) or, run plain, its command's process tree
/// ([`TreeStop`], giverny#436).
pub trait Stop {
    /// While the child (not yet reaped) runs.
    fn tick(&mut self, child: u32);
    /// After the child is reaped.
    fn finish(&mut self);
}

impl Stop for ScopeStop {
    fn tick(&mut self, child: u32) {
        ScopeStop::tick(self, child)
    }
    fn finish(&mut self) {
        ScopeStop::finish(self)
    }
}

/// How often a [`TreeStop`] looks at the command's tree before it is told
/// to go.
const TREE_EVERY: Duration = Duration::from_secs(1);

/// Stops a plain run's command once `run` has caught a signal
/// (giverny#436), as [`ScopeStop`] stops a scope: SIGTERM to every process
/// of the command's tree, and after the grace SIGKILL to each still there.
/// With no cgroup to list them, the tree is the child and everything below
/// it, looked at every [`TREE_EVERY`] and remembered by pid and start time
/// ([`user_cap::Members`]), so a process that detached from it (`nohup …
/// &`, a double fork) is still stopped, and a pid reused by another
/// program is never signalled.
pub struct TreeStop {
    caught: &'static AtomicI32,
    grace: Duration,
    members: user_cap::Members,
    /// The tree at the last look.
    tree: std::collections::HashSet<u32>,
    looked: Option<Instant>,
    stopping: Option<Stopping>,
}

impl TreeStop {
    pub fn new(caught: &'static AtomicI32, grace: Duration) -> TreeStop {
        TreeStop {
            caught,
            grace,
            members: user_cap::Members::default(),
            tree: Default::default(),
            looked: None,
            stopping: None,
        }
    }

    /// The signal it stopped the command for.
    pub fn signal(&self) -> Option<i32> {
        self.stopping.as_ref().map(|s| s.signal)
    }

    /// The tree now: below `child` while it is ours, and every earlier
    /// member still alive with all below it.
    fn look(&mut self, child: Option<u32>) {
        self.looked = Some(Instant::now());
        let Some(snap) = user_cap::Snapshot::take() else {
            return;
        };
        let now = child
            .map(|c| crate::session_use::subtree(&snap.procs, c))
            .unwrap_or_default();
        self.tree = self.members.hold(&snap.procs, now);
        self.tree.remove(&std::process::id());
    }

    fn signal_tree(&self, sig: i32) {
        for &pid in &self.tree {
            send(pid, sig);
        }
    }

    /// A caught signal starts the stop: SIGTERM to the whole tree.
    fn begin(&mut self, child: Option<u32>) {
        if self.stopping.is_some() {
            return;
        }
        let sig = self.caught.load(Ordering::Relaxed);
        if sig == 0 {
            return;
        }
        self.look(child);
        self.signal_tree(SIGTERM);
        self.stopping = Some(Stopping {
            signal: sig,
            at: Instant::now(),
            child,
            killed: false,
        });
    }

    /// Past the grace: SIGKILL to what is left, once.
    fn escalate(&mut self) {
        let Some(s) = self.stopping.as_ref() else {
            return;
        };
        if s.killed || s.at.elapsed() < self.grace {
            return;
        }
        let child = s.child;
        self.look(child);
        self.signal_tree(SIGKILL);
        if let Some(s) = self.stopping.as_mut() {
            s.killed = true;
        }
    }
}

impl Stop for TreeStop {
    fn tick(&mut self, child: u32) {
        if self.stopping.is_none() && self.looked.is_none_or(|t| t.elapsed() >= TREE_EVERY) {
            self.look(Some(child));
        }
        self.begin(Some(child));
        self.escalate();
    }

    /// After the child is reaped: a signal caught meanwhile still stops
    /// the tree, which is watched until it is gone, killed past the grace,
    /// and let go a little after that. A command that ended on its own
    /// leaves what it meant to running.
    fn finish(&mut self) {
        if let Some(s) = self.stopping.as_mut() {
            s.child = None;
        }
        self.begin(None);
        while let Some(s) = self.stopping.as_ref() {
            if s.at.elapsed() >= self.grace + STOP_AFTER_KILL {
                return;
            }
            self.look(None);
            if self.tree.is_empty() {
                return;
            }
            self.escalate();
            std::thread::sleep(STOP_POLL);
        }
    }
}

/// The cgroup v2 tree.
const CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// The directory of the scope `cgroup_text` (a `/proc/<pid>/cgroup`) puts
/// its process in, under `cgroup_root`, when that scope is `<unit>.scope`;
/// else None.
pub fn scope_dir(cgroup_text: &str, unit: &str, cgroup_root: &Path) -> Option<PathBuf> {
    let path = cgroup_text
        .lines()
        .find_map(|l| l.strip_prefix("0::"))?
        .trim();
    let name = path.rsplit('/').next()?;
    if unit.is_empty() || name != format!("{unit}.scope") || path.split('/').any(|p| p == "..") {
        return None;
    }
    Some(cgroup_root.join(path.trim_start_matches('/')))
}

/// The pids `dir`'s `cgroup.procs` lists that are still there.
fn live_procs(dir: &Path) -> Vec<u32> {
    std::fs::read_to_string(dir.join("cgroup.procs"))
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|p| p.parse::<u32>().ok())
        .filter(|&p| p > 1 && alive(p))
        .collect()
}

fn signal_procs(dir: &Path, sig: i32) {
    for pid in live_procs(dir) {
        send(pid, sig);
    }
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[cfg(unix)]
fn send(pid: u32, sig: i32) {
    if pid > 1 {
        // SAFETY: a plain kill(2) of one positive pid.
        unsafe { libc::kill(pid as libc::pid_t, sig) };
    }
}

#[cfg(not(unix))]
fn alive(_: u32) -> bool {
    false
}

#[cfg(not(unix))]
fn send(_: u32, _: i32) {}

/// `cmd` on one line, at most 200 characters.
fn short_cmd(cmd: &[String]) -> String {
    let line = cmd.join(" ");
    if line.chars().count() > 200 {
        return line.chars().take(199).collect::<String>() + "…";
    }
    line
}

/// Add one run to the row's `usage` (see `docs/management-panel.md`, **Row**).
pub fn record_usage(
    row: &mut Map<String, Value>,
    m: &Measured,
    cap: &Cap,
    cmd: &[String],
    now: u64,
) {
    let mut u = row
        .get("usage")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let get = |u: &Map<String, Value>, k: &str| manage::u64_of(u, k).unwrap_or(0);
    let runs = get(&u, "runs") + 1;
    u.insert("runs".into(), json!(runs));
    match m.peak_mb {
        Some(p) => {
            let peak = p.max(get(&u, "peak_mb"));
            u.insert("peak_mb".into(), json!(peak));
            u.insert("last_peak_mb".into(), json!(p));
        }
        None => {
            u.remove("last_peak_mb");
        }
    }
    let cpu_s = get(&u, "cpu_s") + m.cpu_ms.unwrap_or(0).div_ceil(1000);
    u.insert("cpu_s".into(), json!(cpu_s));
    let wall_s = get(&u, "wall_s") + m.wall_ms.div_ceil(1000);
    u.insert("wall_s".into(), json!(wall_s));
    // What the row's page says of its last run (giverny#568).
    u.insert("last_wall_ms".into(), json!(m.wall_ms));
    u.insert(
        "oom_kills".into(),
        json!(get(&u, "oom_kills") + m.oom_kills),
    );
    // The mark follows the latest run alone: a clean run closes it.
    u.insert("oom_open".into(), json!(m.oom_kills > 0));
    u.insert("last_cmd".into(), json!(short_cmd(cmd)));
    u.insert("last_exit".into(), json!(m.exit));
    u.insert("capped".into(), json!(m.capped));
    // A lease holds no cores since giverny#387: an old `cap_cpu` goes.
    u.remove("cap_cpu");
    if m.capped && cap.ram_mb > 0 {
        u.insert("cap_ram_mb".into(), json!(cap.ram_mb));
    } else {
        u.remove("cap_ram_mb");
    }
    u.insert("last_at".into(), json!(manage::stamp(now)));
    row.insert("usage".into(), Value::Object(u));
}

/// A fresh grant for the row's task (giverny#452): an open OOM closes once
/// the task is granted, after that run, more RAM than the run was held to,
/// which is the release-and-claim-bigger the OOM line asks for. A lease
/// held from before the run, or one no bigger, leaves it open. `oom_kills`
/// stays: the history counts every kill.
pub fn close_oom_on_grant(row: &mut Map<String, Value>, lease: &Value) {
    let Some(lease) = lease.as_object() else {
        return;
    };
    if !matches!(
        lease.get("state").and_then(Value::as_str),
        Some("granted" | "smaller")
    ) {
        return;
    }
    let Some(usage) = row.get_mut("usage") else {
        return;
    };
    if !crate::feed::oom_open(usage) {
        return;
    }
    let Some(u) = usage.as_object_mut() else {
        return;
    };
    let after = match (
        manage::ms_of(lease, "granted_at"),
        manage::ms_of(u, "last_at"),
    ) {
        (Some(granted), Some(ran)) => granted >= ran,
        // Nothing says when the run was: a grant now is after it.
        (Some(_), None) => true,
        _ => false,
    };
    let ram = manage::u64_of(lease, "ram_mb").unwrap_or(0);
    let bigger = manage::u64_of(u, "cap_ram_mb").is_none_or(|cap| ram > cap);
    if after && bigger {
        u.insert("oom_open".into(), json!(false));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::manage::{Cmd, parse_args};

    /// giverny#577: a build on the default lease gets a word; anything
    /// else, or a lease of no RAM, does not.
    #[test]
    fn a_build_on_the_default_lease_is_told_it_may_crawl() {
        let v = |s: &str| -> Vec<String> { s.split_whitespace().map(String::from).collect() };
        assert!(looks_like_build(&v("cargo build --release")));
        assert!(looks_like_build(&v(
            "/home/ita/giverny/.claude/bin/cargo-shared clippy -p x"
        )));
        assert!(looks_like_build(&[
            "sh".into(),
            "-c".into(),
            "build-win --install".into()
        ]));
        assert!(!looks_like_build(&v("python3 backtest.py --cargo")));
        let w = default_lease_word("bb", &v("cargo build"), 1024).unwrap();
        assert!(
            w.contains("default lease (1G): above 2G it is slowed"),
            "{w}"
        );
        assert!(w.contains("`giverny-manage claim bb --ram <more>`"), "{w}");
        assert_eq!(default_lease_word("bb", &v("python3 x.py"), 1024), None);
        assert_eq!(default_lease_word("bb", &v("cargo build"), 0), None);
    }

    #[test]
    fn the_command_is_everything_after_the_double_dash() {
        let a: Vec<String> = "run t --cpu 2 -- cargo test --release -p x -- --nocapture"
            .split_whitespace()
            .map(String::from)
            .collect();
        let (c, f) = parse_args(&a).unwrap();
        assert_eq!(c, Cmd::Run("t".into()));
        assert!(f.cpu_ignored, "an old --cpu is taken, and ignored");
        assert_eq!(
            f.command,
            ["cargo", "test", "--release", "-p", "x", "--", "--nocapture"]
        );
        let none: Vec<String> = ["run", "t"].map(String::from).into();
        assert!(parse_args(&none).unwrap_err().contains("needs a command"));
        let no_task: Vec<String> = ["run", "--", "ls"].map(String::from).into();
        assert!(parse_args(&no_task).is_err());
    }

    #[test]
    fn the_scope_carries_the_cap() {
        let cap = Cap {
            ram_mb: 3072,
            jobs: 3,
        };
        let cmd: Vec<String> = ["cargo", "test", "$HOME"].map(String::from).into();
        let a = scope_args(
            true,
            &unit_name("demo#161", 42),
            "demo#161",
            &cap,
            Path::new("/l/run-shim.sh"),
            &cmd,
        );
        let s = a.join(" ");
        assert!(s.starts_with("--user --scope --quiet --collect --expand-environment=no"));
        assert!(s.contains("--unit=giverny-run-demo_161-42"), "{s}");
        assert!(s.contains("--slice=giverny-claude.slice"), "{s}");
        assert!(
            s.contains("-p MemoryLow=3072M -p MemoryHigh=6144M -p CPUWeight=100"),
            "the same weight for every run: {s}"
        );
        assert!(s.contains("-p OOMPolicy=continue"), "{s}");
        assert!(s.ends_with("-- sh /l/run-shim.sh cargo test $HOME"), "{s}");
        // A lease of no RAM sets no memory cap; old systemd gets no flag.
        let a = scope_args(
            false,
            "u",
            "t",
            &Cap { ram_mb: 0, jobs: 1 },
            Path::new("/s"),
            &cmd,
        )
        .join(" ");
        assert!(!a.contains("Memory") && !a.contains("expand"), "{a}");
        assert!(a.contains("-p CPUWeight=100"), "{a}");
        // The slice is the one hard ceiling.
        assert!(!s.contains("MemoryMax") && !s.contains("CPUQuota"), "{s}");
        assert_eq!(slot_file("cargo:/x/t"), "cargo_3a_2fx_2ft.lock");
        assert_eq!(
            parse_stats("started\npeak 3221225472\noom_kill 2\n"),
            ScopeStats {
                started: true,
                peak_bytes: Some(3 << 30),
                oom_kills: 2
            }
        );
        assert!(!parse_stats("").started);
    }

    /// giverny#589: a slot is one command's at a time and says whose; all of
    /// a command's slots are taken, or none.
    #[test]
    fn a_slot_is_taken_whole_or_not_at_all_and_names_its_holder() {
        let dir = std::env::temp_dir().join(format!("giverny-slots-{}", std::process::id()));
        let ledger = dir.join("ledger.json");
        let two = || vec!["cargo:/a".to_string(), "cargo:/b".to_string()];
        let (held, busy) = try_slots(&ledger, vec!["cargo:/b".into()]).unwrap();
        assert_eq!((held.len(), busy), (1, None));
        held[0].sign("s1", "t1");
        let (none, busy) = try_slots(&ledger, two()).unwrap();
        assert_eq!((none.len(), busy.as_deref()), (0, Some("cargo:/b")));
        assert_eq!(slot_taken_by(&ledger, "cargo:/b").as_deref(), Some("t1"));
        assert_eq!(slot_taken_by(&ledger, "cargo:/a"), None, "given back");
        drop(held);
        assert_eq!(try_slots(&ledger, two()).unwrap().0.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
