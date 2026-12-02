//! Claude accounts that live inside WSL, seen from a Windows Giverny.
//!
//! On Windows, Giverny opens tabs in a WSL login shell by default, because
//! that is where Claude Code and unix tooling usually live. Everything that
//! reads an account then has the wrong home: `~/.claude` on the Windows side
//! is a different directory from `~/.claude` in the distribution, so the
//! usage cache is empty, the identity is unknown, and `claude -p /usage`
//! finds no program to run.
//!
//! A distribution's filesystem is reachable from Windows as a UNC path, so
//! *reading* needs nothing special once the path is known — the mapping in
//! this module is what makes it known. Anything that has to *run* (refreshing
//! usage, the hook relay) goes back through `wsl.exe`, which is the only part
//! that needs a live distribution.

use std::path::{Path, PathBuf};

/// Windows' two spellings for the share that exposes a distribution's
/// filesystem. `\\wsl.localhost\` is current; `\\wsl$\` is the older one,
/// still in use and still what plenty of config files say.
const UNC_PREFIXES: [&str; 2] = [r"\\wsl.localhost\", r"\\wsl$\"];

/// Split a Windows path into the distribution it lives in and the unix path
/// inside it. `None` for any path that is not inside WSL.
pub fn split_unc(path: &Path) -> Option<(String, String)> {
    let text = path.to_str()?;
    let rest = UNC_PREFIXES
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix))?;
    let (distro, tail) = match rest.split_once('\\') {
        Some((distro, tail)) => (distro, tail),
        // `\\wsl.localhost\Ubuntu` — the root of the distribution.
        None => (rest, ""),
    };
    if distro.is_empty() {
        return None;
    }
    let unix = format!("/{}", tail.replace('\\', "/"));
    Some((distro.to_string(), unix.trim_end_matches('/').to_string()))
}

/// The Windows path for `unix_path` inside `distro`.
pub fn unc_path(distro: &str, unix_path: &str) -> PathBuf {
    let tail = unix_path.trim_start_matches('/').replace('/', "\\");
    PathBuf::from(format!("{}{distro}\\{tail}", UNC_PREFIXES[0]))
}

/// A path a process inside a distribution wrote down — a feed row's `brief`
/// or `log` from a `giverny manage` running in WSL (giverny#551) — as
/// Windows opens it: `/mnt/<drive>/…` back on its drive, any other absolute
/// unix path under the distribution's share. `distro` is asked only for the
/// latter; with no answer, or for a path that is not an absolute unix one
/// (a Windows path, a relative one), the path is returned as it is.
///
/// Pure, so it is tested everywhere; [`openable`] is where it applies.
pub fn from_distro(path: &Path, distro: impl FnOnce() -> Option<String>) -> PathBuf {
    let Some(text) = path.to_str().filter(|t| t.starts_with('/')) else {
        return path.to_path_buf();
    };
    if let Some(on_drive) = mnt_drive_path(text) {
        return on_drive;
    }
    match distro() {
        Some(distro) if !distro.is_empty() => unc_path(&distro, text),
        _ => path.to_path_buf(),
    }
}

/// `/mnt/c/Users/x` → `C:\Users\x`; `None` for anything not on a drive.
fn mnt_drive_path(text: &str) -> Option<PathBuf> {
    let rest = text.strip_prefix("/mnt/")?;
    let (drive, tail) = rest.split_once('/').unwrap_or((rest, ""));
    let mut chars = drive.chars();
    let letter = chars.next().filter(char::is_ascii_alphabetic)?;
    if chars.next().is_some() {
        return None;
    }
    let tail = tail.trim_end_matches('/').replace('/', "\\");
    Some(PathBuf::from(format!(
        "{}:\\{tail}",
        letter.to_ascii_uppercase()
    )))
}

/// A path a WSL session wrote, as this app can open it: on Windows,
/// [`from_distro`] in the distribution `config_dir` lives in (a session's
/// canonical config dir, a UNC path for one inside WSL), else in the
/// default one. Unchanged off Windows, where a unix path is already right.
pub fn openable(path: &Path, config_dir: Option<&Path>) -> PathBuf {
    #[cfg(windows)]
    {
        from_distro(path, || {
            config_dir
                .and_then(split_unc)
                .map(|(distro, _)| distro)
                .or_else(default_distro)
        })
    }
    #[cfg(not(windows))]
    {
        let _ = config_dir;
        path.to_path_buf()
    }
}

/// Does this path live inside a WSL distribution?
pub fn is_wsl_path(path: &Path) -> bool {
    split_unc(path).is_some()
}

/// Claude account directories inside every installed distribution, as
/// Windows paths. Empty off Windows, where a unix home is just the home.
pub fn account_dirs() -> Vec<PathBuf> {
    distros()
        .iter()
        .filter_map(|distro| {
            let dir = account_dir(distro)?;
            dir.is_dir().then_some(dir)
        })
        .collect()
}

/// Where one distribution keeps the account Claude Code uses by default.
pub fn account_dir(distro: &str) -> Option<PathBuf> {
    let home = home(distro)?;
    Some(unc_path(distro, &format!("{home}/.claude")))
}

/// The profile directory a config dir reported from inside a distribution
/// belongs to.
///
/// Profiles are keyed by the path Windows can open; a session running inside
/// WSL reports the path *it* can open. Everything the app stores — which
/// account a tab is on, which account a session resumes under — uses the
/// Windows-side name, so the translation happens once, at the boundary.
pub fn canonical_config_dir(reported: &Path, known: &[PathBuf]) -> Option<PathBuf> {
    if known.iter().any(|k| k == reported) {
        return Some(reported.to_path_buf());
    }
    let text = reported.to_str()?;
    if !text.starts_with('/') {
        return None;
    }
    // Two distributions can hold the same unix path; the first match is the
    // best available answer, and only a machine running the same account in
    // two distributions at once can tell the difference.
    known
        .iter()
        .find(|k| split_unc(k).is_some_and(|(_, unix)| unix == text))
        .cloned()
}

/// Where a drive is mounted by default, for a distribution that answered
/// nothing at all. Wrong only where someone has moved the automount root, and
/// better than handing Linux a path with a drive letter in it.
pub fn mnt_guess(windows_path: &Path) -> Option<String> {
    let text = windows_path.to_str()?;
    let (drive, rest) = text.split_once(":\\")?;
    let drive = drive.chars().next()?.to_ascii_lowercase();
    Some(format!("/mnt/{drive}/{}", rest.replace('\\', "/")))
}

/// Where each Giverny tab's shell is, inside every distribution:
/// `(tab id, distribution, unix path)`.
///
/// A tab inside WSL had no source for this at all. Windows can see `wsl.exe`'s
/// own working directory and nothing about the shell it started; `/proc` is on
/// the other side; and a WSL bash emits no OSC 7 unless something configured
/// it to. The distribution can answer for itself: every process Giverny
/// started carries `GIVERNY_TAB_ID` in its environment, and `/proc` has the
/// rest. One `wsl.exe` per distribution answers for every tab at once.
pub fn tab_cwds() -> Vec<(String, String, String)> {
    #[cfg(windows)]
    {
        let mut out = Vec::new();
        for distro in distros() {
            out.extend(
                tab_cwds_in(&distro)
                    .into_iter()
                    .map(|(tab, cwd)| (tab, distro.clone(), cwd)),
            );
        }
        out
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// One distribution's answer, or nothing.
///
/// The script travels as a *file* over the share rather than as an argument
/// to `wsl.exe`. A command line crossing that boundary is rebuilt on the way
/// through, and this one is quotes, newlines and `$` from end to end — the
/// version that passed it as an argument came back empty every time, on a
/// machine where running the same script by hand worked. Rewritten each
/// sweep, since a distribution that restarted took `/tmp` with it.
#[cfg(windows)]
pub fn tab_cwds_in(distro: &str) -> Vec<(String, String)> {
    const AT: &str = "/tmp/.giverny-probe.sh";
    if std::fs::write(unc_path(distro, AT), TAB_CWD_SCRIPT).is_err() {
        return Vec::new();
    }
    let Some(text) = imp::capture(distro, &["sh", AT]) else {
        return Vec::new();
    };
    publish_live_pids(distro, parse_live_pids(&text));
    let tabs = parse_tab_cwds(&text);
    publish_tabs(distro, !tabs.is_empty());
    tabs
}

/// Nothing to probe where there is no distribution.
#[cfg(not(windows))]
pub fn tab_cwds_in(distro: &str) -> Vec<(String, String)> {
    let _ = distro;
    Vec::new()
}

/// Every process that belongs to a tab, with its parent and its directory.
/// `sh`, not `bash`: this runs in whatever the distribution has. Not a
/// background job's (`CLAUDE_JOB_DIR`): its `GIVERNY_TAB_ID` is whichever
/// tab started the job's daemon (giverny#244).
#[cfg(any(windows, test))]
const TAB_CWD_SCRIPT: &str = r#"for d in /proc/[0-9]*; do
env=$(tr '\0' '\n' 2>/dev/null < "$d/environ") || continue
case "$env" in *CLAUDE_JOB_DIR=*) continue ;; esac
id=$(printf '%s\n' "$env" | sed -n 's/^GIVERNY_TAB_ID=//p' | head -n1)
[ -n "$id" ] || continue
cwd=$(readlink "$d/cwd" 2>/dev/null) || continue
[ -n "$cwd" ] || continue
ppid=$(sed -n 's/^PPid:[[:space:]]*//p' "$d/status" 2>/dev/null)
printf '%s\t%s\t%s\t%s\n' "$id" "${d#/proc/}" "$ppid" "$cwd"
done
printf 'pids'
for d in /proc/[0-9]*; do
s=
read -r s < "$d/stat" 2>/dev/null || continue
set -- ${s##*)}
printf ' %s:%s' "${d#/proc/}" "${20}"
done
printf '\n'"#;

/// The `pids` line: every process id the distribution had when asked, each
/// as `<pid>:<starttime>` (field 22 of its `/proc/<pid>/stat`, read after
/// the last `)`), or a bare `<pid>` whose start is unknown.
#[cfg(any(windows, test))]
fn parse_live_pids(text: &str) -> Vec<(u32, Option<u64>)> {
    text.lines()
        .find_map(|line| line.strip_prefix("pids "))
        .map(|list| {
            list.split_whitespace()
                .filter_map(|p| {
                    let (pid, start) = match p.split_once(':') {
                        Some((pid, start)) => (pid, start.parse().ok()),
                        None => (p, None),
                    };
                    Some((pid.parse().ok()?, start))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// What the last sweep saw running inside each distribution.
///
/// Read by the session registry, which cannot ask for itself: it is consulted
/// from the UI thread, and a `wsl.exe` launch there is a frozen window. So the
/// sweep — already off-thread, already walking `/proc` — leaves the answer
/// here, and the registry only ever reads it.
static LIVE_PIDS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, Seen>>> =
    std::sync::LazyLock::new(Default::default);

/// One distribution's pids, each with its start time when the sweep read it.
type Seen = std::collections::HashMap<u32, Option<u64>>;

/// Publish one distribution's live pids, each with its start time when the
/// sweep read one. Called only by the sweep.
pub fn publish_live_pids(distro: &str, pids: Vec<(u32, Option<u64>)>) {
    if pids.is_empty() {
        return;
    }
    if let Ok(mut map) = LIVE_PIDS.lock() {
        map.insert(distro.to_string(), pids.into_iter().collect());
    }
}

/// Is `pid` running in any distribution a sweep has reported — and, when
/// `start` is given and the sweep read that pid's start time, is it the
/// process that started then? For a pid whose distribution is not known: a
/// `giverny manage run` command's or a task row's command's, which a Linux
/// Giverny in WSL recorded (giverny#546). `None` before any sweep.
pub fn pid_alive_anywhere(pid: u32, start: Option<u64>) -> Option<bool> {
    let map = LIVE_PIDS.lock().ok()?;
    if map.is_empty() {
        return None;
    }
    Some(map.values().any(|pids| match (pids.get(&pid), start) {
        (None, _) => false,
        (Some(Some(seen)), Some(start)) => *seen == start,
        (Some(_), _) => true,
    }))
}

/// The distributions the last sweep found a Giverny tab in.
static TAB_DISTROS: std::sync::LazyLock<std::sync::Mutex<std::collections::BTreeSet<String>>> =
    std::sync::LazyLock::new(Default::default);

/// Say whether a sweep found tabs in `distro`. Called only by the sweep,
/// and only when the distribution answered.
pub fn publish_tabs(distro: &str, any: bool) {
    if let Ok(mut set) = TAB_DISTROS.lock() {
        if any {
            set.insert(distro.to_string());
        } else {
            set.remove(distro);
        }
    }
}

/// The distributions with a Giverny tab in them, as the last sweep found:
/// where the app's figures are read ([`crate::use_reading::wsl_stream`]).
pub fn tab_distros() -> Vec<String> {
    TAB_DISTROS
        .lock()
        .map(|s| s.iter().cloned().collect())
        .unwrap_or_default()
}

/// Is `pid` running inside the distribution holding `config_dir` — and,
/// when `start` is given and the sweep read that pid's start time, is it the
/// process that started then (giverny#447)?
///
/// `None` when no sweep has reported that distribution yet — at startup, or
/// where Giverny has no tab in it. The caller decides what to do with not
/// knowing; treating it as "still running" would refuse to restore a
/// conversation on exactly the launch that wants to.
pub fn pid_alive_in(config_dir: &Path, pid: u32, start: Option<u64>) -> Option<bool> {
    let (distro, _) = split_unc(config_dir)?;
    let map = LIVE_PIDS.lock().ok()?;
    let pids = map.get(&distro)?;
    Some(match (pids.get(&pid), start) {
        (None, _) => false,
        (Some(Some(seen)), Some(start)) => *seen == start,
        (Some(_), _) => true,
    })
}

/// One directory per tab, from the script's per-process lines.
///
/// A tab holds a tree — the login shell, claude, whatever claude ran — and
/// they are in different directories. The shell is the one to report: it is
/// the root of the tree, the process whose parent is not also in it.
#[cfg(any(windows, test))]
fn parse_tab_cwds(text: &str) -> Vec<(String, String)> {
    struct Row<'a> {
        tab: &'a str,
        pid: &'a str,
        ppid: &'a str,
        cwd: &'a str,
    }
    let rows: Vec<Row> = text
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(4, '\t');
            Some(Row {
                tab: parts.next()?,
                pid: parts.next()?,
                ppid: parts.next()?,
                // A directory may contain anything but a tab, which is why it
                // is last and why the split is bounded.
                cwd: parts.next()?,
            })
        })
        .filter(|r| !r.tab.is_empty() && r.cwd.starts_with('/'))
        .collect();

    let mut out: Vec<(String, String)> = Vec::new();
    for row in &rows {
        if out.iter().any(|(tab, _)| tab == row.tab) {
            continue;
        }
        let root = rows
            .iter()
            .filter(|r| r.tab == row.tab)
            .find(|r| {
                !rows
                    .iter()
                    .any(|other| other.tab == r.tab && other.pid == r.ppid)
            })
            .unwrap_or(row);
        out.push((root.tab.to_string(), root.cwd.to_string()));
    }
    out
}

/// Installed distributions. Empty off Windows.
pub fn distros() -> Vec<String> {
    #[cfg(windows)]
    {
        imp::distros()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// The distribution `wsl.exe` opens when no `-d` names one.
pub fn default_distro() -> Option<String> {
    #[cfg(windows)]
    {
        imp::default_distro()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// The unix home of a distribution's default user.
pub fn home(distro: &str) -> Option<String> {
    #[cfg(windows)]
    {
        imp::home(distro)
    }
    #[cfg(not(windows))]
    {
        let _ = distro;
        None
    }
}

/// Where `claude` is inside a distribution.
pub fn claude_bin(distro: &str) -> Option<String> {
    #[cfg(windows)]
    {
        imp::claude_bin(distro)
    }
    #[cfg(not(windows))]
    {
        let _ = distro;
        None
    }
}

/// The Linux Giverny inside a distribution, as a path there: Giverny's
/// stable link (`${XDG_CONFIG_HOME:-~/.config}/giverny/bin/giverny`, which a
/// Linux Giverny points at itself), else a `giverny` on a login shell's
/// `PATH`. `None` when the distribution has neither, or did not answer.
///
/// A WSL account's `giverny manage`, `giverny eta` and `giverny hook` must
/// run there, not as this `giverny.exe` through interop: they read `/proc`,
/// start Linux commands, and take the session id Claude Code exports, which
/// no `%WSLENV%` carries out (giverny#546).
pub fn linux_giverny(distro: &str) -> Option<String> {
    #[cfg(windows)]
    {
        imp::linux_giverny(distro)
    }
    #[cfg(not(windows))]
    {
        let _ = distro;
        None
    }
}

/// What [`linux_giverny`] runs inside the distribution, as `sh -l` (where a
/// `~/.local/bin` lands on `PATH`). Never a `giverny.exe`: `command -v`
/// finds only the exact name.
#[cfg(any(windows, test))]
const LINUX_GIVERNY_SCRIPT: &str = r#"g="${XDG_CONFIG_HOME:-$HOME/.config}/giverny/bin/giverny"
if [ -f "$g" ] && [ -x "$g" ]; then printf '%s\n' "$g"; exit 0; fi
command -v giverny || echo none
"#;

/// What is known of a distribution's Linux Giverny ([`linux_giverny`])
/// without waiting for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// There, at this path inside the distribution.
    Yes(String),
    /// The distribution answered: it has none.
    No,
    /// Not known yet: never asked, being asked, or the distribution did not
    /// answer in time (a cold start). Nothing may be decided on it.
    Undecided,
}

/// [`linux_giverny`] as far as it is known now, never waiting: a
/// distribution not asked yet is asked on a thread of its own, and is
/// [`Found::Undecided`] until it answers; [`probes_done`] then counts up.
/// For the UI thread, where a `wsl.exe` launch is a frozen window — a cold
/// distribution takes seconds (giverny#546). An answer of "none" is kept
/// for a while and asked again; a path is kept for the run. `warm`: Windows
/// paths the caller will want in the distribution's terms
/// ([`to_wsl_path`], a `wsl.exe` of its own), asked on the same thread
/// before a yes is told, so the caller's next look finds them answered.
pub fn linux_giverny_now(distro: &str, warm: &[PathBuf]) -> Found {
    #[cfg(windows)]
    {
        imp::linux_giverny_now(distro, warm)
    }
    #[cfg(not(windows))]
    {
        let _ = (distro, warm);
        Found::No
    }
}

/// How many background [`linux_giverny_now`] probes have finished, with or
/// without an answer: a caller that saw [`Found::Undecided`] looks again
/// when this moves.
pub fn probes_done() -> u64 {
    PROBES_DONE.load(std::sync::atomic::Ordering::Relaxed)
}

static PROBES_DONE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What one run of [`LINUX_GIVERNY_SCRIPT`] said: `None` for no answer at
/// all (the distribution did not run it, or not in time), which decides
/// nothing.
#[cfg(any(windows, test))]
fn found_from(out: Option<&str>) -> Found {
    match out {
        None => Found::Undecided,
        Some(text) => parse_linux_giverny(text).map_or(Found::No, Found::Yes),
    }
}

/// The path [`LINUX_GIVERNY_SCRIPT`] printed, if it printed one.
#[cfg(any(windows, test))]
fn parse_linux_giverny(out: &str) -> Option<String> {
    out.lines()
        .map(str::trim)
        .rfind(|l| l.starts_with('/'))
        .map(str::to_string)
}

/// A Windows path as the distribution sees it.
pub fn to_wsl_path(distro: &str, windows_path: &Path) -> Option<String> {
    #[cfg(windows)]
    {
        imp::to_wsl_path(distro, windows_path)
    }
    #[cfg(not(windows))]
    {
        let (_, _) = (distro, windows_path);
        None
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::collections::HashMap;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::{LazyLock, Mutex};
    use std::time::{Duration, Instant};

    /// CREATE_NO_WINDOW: no console flashes up in front of the app.
    const NO_WINDOW: u32 = 0x0800_0000;

    /// Distributions that belong to another program rather than to a person.
    ///
    /// Docker Desktop installs two, and they hold no home, no shell worth
    /// speaking of and certainly no Claude account. Asking one of them about
    /// itself while Docker is not running is where the startup hang came
    /// from, and there was never a reason to ask.
    fn is_infrastructure(name: &str) -> bool {
        name.starts_with("docker-desktop")
    }

    pub fn command(distro: &str) -> Command {
        let mut cmd = Command::new("wsl.exe");
        cmd.arg("-d")
            .arg(distro)
            .creation_flags(NO_WINDOW)
            .stdin(Stdio::null());
        cmd
    }

    /// How long any one `wsl.exe` may take before it is abandoned.
    ///
    /// Every call here can land on a distribution that has to be started
    /// first, and some never answer at all. Discovery runs during startup, so
    /// "never answers" means a window that never opens — which is exactly what
    /// a machine with Docker Desktop's distributions installed saw: no output,
    /// no crash, no window.
    const CAP: Duration = Duration::from_secs(6);

    /// Run something inside `distro` and return its stdout, trimmed.
    /// `None` when the distribution, or the command, is not there — or when it
    /// takes longer than anyone can wait for a terminal to open.
    pub fn capture(distro: &str, args: &[&str]) -> Option<String> {
        let mut cmd = command(distro);
        cmd.arg("--").args(args);
        let out = run_capped(cmd)?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!text.is_empty()).then_some(text)
    }

    /// `Command::output`, with a deadline and a kill behind it.
    pub fn run_capped(mut cmd: Command) -> Option<std::process::Output> {
        let mut child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let deadline = std::time::Instant::now() + CAP;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return child.wait_with_output().ok(),
                Ok(None) if std::time::Instant::now() >= deadline => {
                    let _ = child.kill();
                    return None;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(_) => return None,
            }
        }
    }

    /// Installed distributions. `wsl.exe -l -q` answers in UTF-16 (it is
    /// wsl.exe talking, not a program inside a distribution) and fails
    /// outright when nothing is installed.
    ///
    /// A list is kept; an empty answer is kept only briefly, for the same
    /// reason `cached` retries — "nothing installed" and "did not answer in
    /// time" arrive here as the same empty vector, and only one of them is
    /// worth believing for the rest of the run.
    pub fn distros() -> Vec<String> {
        /// The listing, and when it was taken.
        type Listing = Mutex<Option<(Vec<String>, Instant)>>;
        static DISTROS: LazyLock<Listing> = LazyLock::new(|| Mutex::new(None));
        match DISTROS.lock().as_deref() {
            Ok(Some((found, _))) if !found.is_empty() => return found.clone(),
            Ok(Some((_, at))) if at.elapsed() < RETRY_AFTER => return Vec::new(),
            Ok(_) => {}
            Err(_) => return Vec::new(),
        }
        let found = ask_distros();
        if let Ok(mut slot) = DISTROS.lock() {
            *slot = Some((found.clone(), Instant::now()));
        }
        found
    }

    fn ask_distros() -> Vec<String> {
        {
            let mut cmd = Command::new("wsl.exe");
            cmd.args(["-l", "-q"])
                .creation_flags(NO_WINDOW)
                .stdin(Stdio::null());
            let Some(out) = run_capped(cmd) else {
                return Vec::new();
            };
            if !out.status.success() {
                return Vec::new();
            }
            let utf16: Vec<u16> = out
                .stdout
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| u16::from_le_bytes(*b))
                .collect();
            String::from_utf16_lossy(&utf16)
                .lines()
                .map(|line| line.trim().trim_matches('\u{feff}').to_string())
                .filter(|line| !line.is_empty())
                .filter(|name| !is_infrastructure(name))
                .collect()
        }
    }

    /// How long a distribution that did not answer is left alone before it is
    /// asked again.
    const RETRY_AFTER: Duration = Duration::from_secs(30);

    /// One answer per distribution, kept for the life of the process: these
    /// are asked on the UI thread and each one costs a `wsl.exe` launch.
    ///
    /// An answer is kept forever; *no answer* is kept only briefly. A cold
    /// distribution can take longer to boot than the cap above allows, and
    /// remembering that as a fact meant one slow morning decided, for the
    /// whole run, that a distribution had no home and no Claude — which is
    /// how every tab ended up naming an account it should have left alone.
    fn cached(
        store: &'static LazyLock<Answers>,
        key: &str,
        ask: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        match store.lock().ok()?.get(key) {
            Some((answer @ Some(_), _)) => return answer.clone(),
            Some((None, at)) if at.elapsed() < RETRY_AFTER => return None,
            _ => {}
        }
        let answer = ask();
        if let Ok(mut map) = store.lock() {
            map.insert(key.to_string(), (answer.clone(), Instant::now()));
        }
        answer
    }

    /// What a distribution last said, and when it said it.
    type Answers = Mutex<HashMap<String, (Option<String>, Instant)>>;

    static HOMES: LazyLock<Answers> = LazyLock::new(|| Mutex::new(HashMap::new()));
    static BINS: LazyLock<Answers> = LazyLock::new(|| Mutex::new(HashMap::new()));
    static EXES: LazyLock<Answers> = LazyLock::new(|| Mutex::new(HashMap::new()));
    static NAMES: LazyLock<Answers> = LazyLock::new(|| Mutex::new(HashMap::new()));

    /// The distribution `wsl.exe` opens with no `-d`: the one a tab lands in
    /// unless something says otherwise. Asked, because the listing order is
    /// not it.
    ///
    /// The listing is the fallback all the same. A distribution that is still
    /// starting answers nothing, and answering "none" here is the difference
    /// between a tab that opens where the user keeps their work and a tab that
    /// opens in PowerShell — for the rest of the run, if the answer is kept.
    pub fn default_distro() -> Option<String> {
        cached(&NAMES, "default", || {
            let mut cmd = Command::new("wsl.exe");
            cmd.args(["--", "sh", "-c", "printf %s \"$WSL_DISTRO_NAME\""])
                .creation_flags(NO_WINDOW)
                .stdin(Stdio::null());
            let asked = run_capped(cmd)
                .filter(|out| out.status.success())
                .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
                .filter(|name| !name.is_empty());
            asked.or_else(|| distros().first().cloned())
        })
    }

    /// The unix home of the distribution's default user.
    pub fn home(distro: &str) -> Option<String> {
        cached(&HOMES, distro, || {
            capture(distro, &["sh", "-c", "cd ~ && pwd"])
        })
    }

    /// Where `claude` is inside the distribution.
    ///
    /// A login shell first, since Claude Code's own installer puts it in
    /// `~/.local/bin` and leaves the `PATH` line in `~/.profile`; then an
    /// interactive bash, which is the only place an nvm-managed npm install
    /// exists. Resolved to a path rather than run by name, so the answer can
    /// be printed by `giverny doctor` and a failure says which step failed.
    pub fn claude_bin(distro: &str) -> Option<String> {
        cached(&BINS, distro, || {
            capture(distro, &["sh", "-lc", "command -v claude"])
                .or_else(|| capture(distro, &["bash", "-lic", "command -v claude"]))
                .and_then(|out| out.lines().last().map(|l| l.trim().to_string()))
                .filter(|path| path.starts_with('/'))
        })
    }

    /// `windows_path` as the distribution sees it.
    ///
    /// Asked of `wslpath`, which knows where the drives are actually mounted —
    /// but asked through a *file*, not through an argument. A Windows path is
    /// backslashes and a colon, and a command line carrying one across this
    /// boundary is rebuilt on the way through; when that mangles it, wslpath
    /// answers nothing and the caller falls back to writing a `C:\` path into
    /// a file only Linux will read. Which is a hook that can never run, and
    /// says nothing when it doesn't.
    pub fn to_wsl_path(distro: &str, windows_path: &Path) -> Option<String> {
        let key = format!("{distro}\u{0}{}", windows_path.display());
        cached(&EXES, &key, || {
            ask_wslpath(distro, windows_path).or_else(|| mnt_guess(windows_path))
        })
    }

    /// Put the path in the script, where nothing rewrites it.
    fn ask_wslpath(distro: &str, windows_path: &Path) -> Option<String> {
        const AT: &str = "/tmp/.giverny-wslpath.sh";
        let quoted = windows_path.to_string_lossy().replace('\'', r"'\''");
        let script = format!("wslpath -a -u '{quoted}'\n");
        std::fs::write(super::unc_path(distro, AT), script).ok()?;
        capture(distro, &["sh", AT]).filter(|path| path.starts_with('/'))
    }

    /// One run of the finder: the script travels as a file, as
    /// [`super::tab_cwds_in`]'s does, for the same reason. Blocks.
    fn ask_linux_giverny(distro: &str) -> super::Found {
        const AT: &str = "/tmp/.giverny-which.sh";
        if std::fs::write(super::unc_path(distro, AT), super::LINUX_GIVERNY_SCRIPT).is_err() {
            return super::Found::Undecided;
        }
        super::found_from(capture(distro, &["sh", "-l", AT]).as_deref())
    }

    /// [`super::linux_giverny`]: asks, and waits (`giverny doctor`).
    pub fn linux_giverny(distro: &str) -> Option<String> {
        match ask_linux_giverny(distro) {
            super::Found::Yes(path) => Some(path),
            _ => None,
        }
    }

    /// Each distribution's last answer and when it came, or `None` while a
    /// probe is out.
    type Probes = Mutex<HashMap<String, Option<(super::Found, Instant)>>>;
    static PROBES: LazyLock<Probes> = LazyLock::new(|| Mutex::new(HashMap::new()));

    /// [`super::linux_giverny_now`].
    pub fn linux_giverny_now(distro: &str, warm: &[PathBuf]) -> super::Found {
        let Ok(mut map) = PROBES.lock() else {
            return super::Found::Undecided;
        };
        match map.get(distro) {
            Some(None) => return super::Found::Undecided,
            Some(Some((found @ super::Found::Yes(_), _))) => return found.clone(),
            Some(Some((found, at))) if at.elapsed() < RETRY_AFTER => return found.clone(),
            _ => {}
        }
        // What was known stands while it is asked again; a first ask is
        // undecided until it answers.
        let was = match map.get(distro) {
            Some(Some((super::Found::No, _))) => super::Found::No,
            _ => super::Found::Undecided,
        };
        map.insert(distro.to_string(), None);
        drop(map);
        let name = distro.to_string();
        let warm = warm.to_vec();
        let spawned = std::thread::Builder::new()
            .name("wsl-giverny-probe".into())
            .spawn(move || {
                let found = ask_linux_giverny(&name);
                if matches!(found, super::Found::Yes(_)) {
                    for path in &warm {
                        let _ = to_wsl_path(&name, path);
                    }
                }
                if let Ok(mut map) = PROBES.lock() {
                    map.insert(name, Some((found, Instant::now())));
                }
                super::PROBES_DONE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            });
        if spawned.is_err()
            && let Ok(mut map) = PROBES.lock()
        {
            map.remove(distro);
        }
        was
    }

    pub use super::mnt_guess;
}

#[cfg(windows)]
pub use imp::command;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unc_paths_map_both_ways() {
        let dir = Path::new(r"\\wsl.localhost\Ubuntu\home\itay\.claude");
        let (distro, unix) = split_unc(dir).expect("a WSL path");
        assert_eq!(distro, "Ubuntu");
        assert_eq!(unix, "/home/itay/.claude");
        assert_eq!(unc_path(&distro, &unix), dir);
    }

    /// What a WSL `giverny manage` writes into a feed row, as the Windows
    /// app opens it (giverny#551).
    #[test]
    fn a_feed_rows_linux_path_opens_under_its_distribution() {
        let ubuntu = || Some("Ubuntu".to_string());
        assert_eq!(
            from_distro(
                Path::new("/tmp/claude-1000/-home-ita-giverny/s/tasks/by0gphexv.output"),
                ubuntu
            ),
            PathBuf::from(
                r"\\wsl.localhost\Ubuntu\tmp\claude-1000\-home-ita-giverny\s\tasks\by0gphexv.output"
            )
        );
        assert_eq!(
            from_distro(Path::new("/home/ita/giverny/.claude/briefs/551.md"), ubuntu),
            PathBuf::from(r"\\wsl.localhost\Ubuntu\home\ita\giverny\.claude\briefs\551.md")
        );
        // Round trip with the share's own reading.
        let (distro, unix) = split_unc(&from_distro(Path::new("/var/log/x.log"), ubuntu)).unwrap();
        assert_eq!(
            (distro.as_str(), unix.as_str()),
            ("Ubuntu", "/var/log/x.log")
        );
    }

    #[test]
    fn a_path_on_a_mounted_drive_goes_back_to_the_drive() {
        let never = || -> Option<String> { panic!("no distribution needed for a drive") };
        assert_eq!(
            from_distro(Path::new("/mnt/c/Users/ita/AppData/x.log"), never),
            PathBuf::from(r"C:\Users\ita\AppData\x.log")
        );
        assert_eq!(
            from_distro(Path::new("/mnt/d"), never),
            PathBuf::from(r"D:\")
        );
        // Not a drive letter: an ordinary directory under /mnt.
        assert_eq!(
            from_distro(Path::new("/mnt/wslg/weston.log"), || Some("Ubuntu".into())),
            PathBuf::from(r"\\wsl.localhost\Ubuntu\mnt\wslg\weston.log")
        );
    }

    #[test]
    fn windows_and_relative_paths_and_no_distribution_stay_as_they_are() {
        let ubuntu = || Some("Ubuntu".to_string());
        for p in [
            r"C:\Users\ita\brief.md",
            r"\\wsl.localhost\Ubuntu\home\ita\brief.md",
            "briefs/551.md",
        ] {
            assert_eq!(from_distro(Path::new(p), ubuntu), PathBuf::from(p));
        }
        assert_eq!(
            from_distro(Path::new("/home/ita/brief.md"), || None),
            PathBuf::from("/home/ita/brief.md")
        );
    }

    /// Off Windows a unix path is already the one to open.
    #[cfg(not(windows))]
    #[test]
    fn off_windows_nothing_is_translated() {
        let config = Path::new(r"\\wsl.localhost\Ubuntu\home\ita\.claude");
        assert_eq!(
            openable(Path::new("/home/ita/brief.md"), Some(config)),
            PathBuf::from("/home/ita/brief.md")
        );
    }

    /// The older spelling is still what plenty of machines use.
    #[test]
    fn the_legacy_share_name_is_understood() {
        let (distro, unix) =
            split_unc(Path::new(r"\\wsl$\Debian\home\x\.claude.json")).expect("a WSL path");
        assert_eq!(distro, "Debian");
        assert_eq!(unix, "/home/x/.claude.json");
    }

    #[test]
    fn a_distribution_name_may_have_spaces() {
        let (distro, unix) =
            split_unc(Path::new(r"\\wsl.localhost\Ubuntu 22.04\root\.claude")).unwrap();
        assert_eq!(distro, "Ubuntu 22.04");
        assert_eq!(unix, "/root/.claude");
    }

    /// What a session inside a distribution reports, mapped back to the name
    /// the app keys everything by.
    #[test]
    fn a_unix_config_dir_maps_back_to_the_windows_one() {
        let known = vec![
            PathBuf::from(r"C:\Users\itay\.claude"),
            PathBuf::from(r"\\wsl.localhost\Ubuntu\home\itay\.claude"),
        ];
        assert_eq!(
            canonical_config_dir(Path::new("/home/itay/.claude"), &known),
            Some(known[1].clone())
        );
        // A path already in Windows terms is already canonical.
        assert_eq!(
            canonical_config_dir(&known[0], &known),
            Some(known[0].clone())
        );
        // An account nobody knows about stays unknown rather than being
        // attributed to the nearest match.
        assert_eq!(
            canonical_config_dir(Path::new("/home/itay/.claude-work"), &known),
            None
        );
    }

    /// A tab is a tree of processes in different directories; the shell at
    /// the root of it is the tab's place.
    #[test]
    fn a_tabs_directory_is_its_shells() {
        let text = "giverny-3\t900\t1\t/home/ita/proj\n\
                    giverny-3\t901\t900\t/home/ita/proj/src\n\
                    giverny-3\t902\t901\t/tmp\n\
                    giverny-7\t950\t1\t/home/ita\n";
        let mut found = parse_tab_cwds(text);
        found.sort();
        assert_eq!(
            found,
            vec![
                ("giverny-3".to_string(), "/home/ita/proj".to_string()),
                ("giverny-7".to_string(), "/home/ita".to_string()),
            ]
        );
    }

    /// The script is only ever run by a distribution, which means a syntax
    /// error in it is invisible until someone with WSL hits it. Any unix can
    /// run it: what it finds here does not matter, that it runs does.
    #[cfg(unix)]
    #[test]
    fn the_probe_script_runs() {
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(TAB_CWD_SCRIPT)
            .output()
            .expect("sh");
        assert!(
            out.status.success(),
            "script failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        for (tab, cwd) in parse_tab_cwds(&text) {
            assert!(!tab.is_empty());
            assert!(cwd.starts_with('/'), "{cwd}");
        }
    }

    /// The Linux Giverny's finder runs in any `sh`, and names a path only:
    /// login noise before it is skipped, and no answer is no Giverny.
    #[cfg(unix)]
    #[test]
    fn the_linux_giverny_finder_runs() {
        let home = std::env::temp_dir().join(format!("giverny-which-{}", std::process::id()));
        let bin = home.join(".config/giverny/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let run = || {
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(LINUX_GIVERNY_SCRIPT)
                .env("HOME", &home)
                .env_remove("XDG_CONFIG_HOME")
                .env("PATH", "/nonexistent")
                .output()
                .expect("sh");
            parse_linux_giverny(&String::from_utf8_lossy(&out.stdout))
        };
        assert_eq!(run(), None, "no link, nothing on PATH");
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(LINUX_GIVERNY_SCRIPT)
            .env("HOME", &home)
            .env_remove("XDG_CONFIG_HOME")
            .env("PATH", "/nonexistent")
            .output()
            .expect("sh");
        assert_eq!(
            found_from(Some(&String::from_utf8_lossy(&out.stdout))),
            Found::No,
            "an answer of none is a no, not silence"
        );
        let link = bin.join("giverny");
        std::fs::write(&link, "#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&link, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(run(), Some(link.display().to_string()));
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(
            parse_linux_giverny("Welcome to Ubuntu\n/usr/local/bin/giverny\n").as_deref(),
            Some("/usr/local/bin/giverny")
        );
        assert_eq!(parse_linux_giverny(""), None);
        // No answer decides nothing; "none" is a no; a path is a yes.
        assert_eq!(found_from(None), Found::Undecided);
        assert_eq!(found_from(Some("none")), Found::No);
        assert_eq!(
            found_from(Some("/home/x/.config/giverny/bin/giverny")),
            Found::Yes("/home/x/.config/giverny/bin/giverny".into())
        );
    }

    /// The pid list rides along with the same sweep, and is not mistaken for
    /// a tab.
    #[test]
    fn the_pid_line_is_read_and_not_confused_for_a_tab() {
        let text = "giverny-3\t900\t1\t/home/ita/proj\npids 1:135 2 900:4410 1043:x\n";
        assert_eq!(
            parse_live_pids(text),
            vec![(1, Some(135)), (2, None), (900, Some(4410)), (1043, None)]
        );
        assert_eq!(
            parse_tab_cwds(text),
            vec![("giverny-3".to_string(), "/home/ita/proj".to_string())]
        );
        assert!(parse_live_pids("giverny-3\t900\t1\t/home/x\n").is_empty());
    }

    /// The sweep reads each pid's start time, so the registry can tell a
    /// reused pid from the claude that wrote the file (giverny#447).
    #[cfg(target_os = "linux")]
    #[test]
    fn the_probe_reports_start_times() {
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(TAB_CWD_SCRIPT)
            .output()
            .expect("sh");
        let text = String::from_utf8_lossy(&out.stdout);
        let me = std::process::id();
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
        let start = crate::registry::stat_start_ticks(&stat);
        assert!(start.is_some());
        assert!(parse_live_pids(&text).contains(&(me, start)), "{text}");
    }

    #[test]
    fn a_pid_is_alive_in_any_distribution_a_sweep_reported() {
        // Other tests publish too: only this test's pids are asked about.
        let distro = format!("test-546-{}", std::process::id());
        publish_live_pids(&distro, vec![(4_000_001, Some(70)), (4_000_002, None)]);
        assert_eq!(pid_alive_anywhere(4_000_001, Some(70)), Some(true));
        assert_eq!(pid_alive_anywhere(4_000_001, None), Some(true));
        assert_eq!(
            pid_alive_anywhere(4_000_001, Some(71)),
            Some(false),
            "reused"
        );
        assert_eq!(
            pid_alive_anywhere(4_000_002, Some(5)),
            Some(true),
            "start unread"
        );
        assert_eq!(pid_alive_anywhere(4_000_003, None), Some(false));
    }

    #[test]
    fn the_distributions_with_tabs_are_the_last_sweeps() {
        let distro = format!("test-546-tabs-{}", std::process::id());
        publish_tabs(&distro, true);
        assert!(tab_distros().contains(&distro));
        publish_tabs(&distro, false);
        assert!(!tab_distros().contains(&distro));
    }

    #[test]
    fn a_reused_pid_in_a_distribution_is_not_alive() {
        let distro = format!("test-447-{}", std::process::id());
        let dir = unc_path(&distro, "/home/u/.claude");
        assert_eq!(pid_alive_in(&dir, 3204, None), None, "no sweep yet");
        publish_live_pids(&distro, vec![(3204, Some(48254)), (77, None)]);
        assert_eq!(pid_alive_in(&dir, 3204, Some(48254)), Some(true));
        assert_eq!(pid_alive_in(&dir, 3204, Some(2300)), Some(false));
        assert_eq!(pid_alive_in(&dir, 3204, None), Some(true));
        assert_eq!(pid_alive_in(&dir, 77, Some(5)), Some(true), "start unread");
        assert_eq!(pid_alive_in(&dir, 78, None), Some(false));
    }

    /// A directory with a space in it is still one field.
    #[test]
    fn directories_with_spaces_survive_parsing() {
        let found = parse_tab_cwds("giverny-1\t5\t1\t/home/ita/my proj\n");
        assert_eq!(
            found,
            vec![("giverny-1".into(), "/home/ita/my proj".into())]
        );
        assert!(parse_tab_cwds("nonsense\n").is_empty());
    }

    /// The fallback when a distribution will not answer: a path Linux can at
    /// least attempt, rather than one with a drive letter in it.
    #[test]
    fn a_windows_path_has_a_default_mount_point() {
        assert_eq!(
            mnt_guess(Path::new(
                r"C:\Users\ita\AppData\Local\Giverny\bin\giverny.exe"
            ))
            .as_deref(),
            Some("/mnt/c/Users/ita/AppData/Local/Giverny/bin/giverny.exe")
        );
        assert_eq!(mnt_guess(Path::new("/already/unix")), None);
    }

    #[test]
    fn ordinary_paths_are_not_wsl() {
        assert!(!is_wsl_path(Path::new(r"C:\Users\itay\.claude")));
        assert!(!is_wsl_path(Path::new("/home/itay/.claude")));
        assert!(!is_wsl_path(Path::new(r"\\server\share\.claude")));
    }
}
