//! Which Giverny an account's hooks name, and whether that one is running
//! (giverny#547).
//!
//! "The hooks" are everything a Giverny writes into an account to point it
//! at itself: the relay entries under `hooks`, `statusLine`,
//! `subagentStatusLine`, the `giverny` marketplace's path (in `settings.json`
//! and in Claude Code's own `plugins/known_marketplaces.json`), and on Unix
//! the stable link all of those name ([`crate::hooks::link_path`]).
//! Whichever Giverny started last used to take them all, even from one
//! still running: a Windows `giverny.exe` opened for three minutes left a
//! WSL account's every event going to its spool, and the Linux Giverny's
//! glyphs went still with no word why.
//!
//! Now a Giverny that starts takes them only from one that is not running
//! ([`Holder::take_at_start`]), and a running one that finds them naming
//! someone else says so and takes them back only when asked
//! ([`Holder::warns`]).
//!
//! **Is the other one running?** It has to be answerable from both sides of
//! the WSL boundary, without a `wsl.exe` launch: a Linux Giverny asking
//! about a Windows `giverny.exe`, and the other way round. The one place
//! both sides already read is the account itself, so each running Giverny
//! keeps a beacon there ([`beat`]): `<account>/giverny-live/<os>-<key>.json`,
//! rewritten every [`BEAT`], with its pid and the values it writes into
//! that account ([`Mine`]). A value is held by a running Giverny when a
//! live beacon claims it ([`alive`]):
//! - a Linux beacon read on Linux: its pid with the same start time in
//!   `/proc`, exactly, whatever the clocks say;
//! - a Linux beacon read from Windows: the pid in the distribution's last
//!   process sweep ([`crate::wsl::pid_alive_in`]), when one has run;
//! - otherwise its age: the file's modification time within [`STALE`] of
//!   now. A Windows Giverny's beacon in a WSL account sits on the
//!   distribution's own disk, so Linux reads its age off one clock.
//!
//! A Giverny from before this has no beacon. On Linux the hooks' binary is
//! looked for in `/proc` too ([`app_pid`]), so an older Linux build is still
//! seen running; an older Windows one is not, and its hooks are taken at
//! start as they always were.
//!
//! The beacon goes only into an account that already holds our hooks: the
//! same consent boundary as the status line and the plugin.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{hooks, plugin};

/// The directory in an account where running Givernys keep their beacons.
pub const LIVE_DIR: &str = "giverny-live";
/// How often a running Giverny rewrites its beacons.
pub const BEAT: Duration = Duration::from_secs(5);
/// A beacon this much older (or newer: the other side's clock) than now is
/// a Giverny that has stopped.
pub const STALE: Duration = Duration::from_secs(30);
/// A beacon this old is removed by whoever reads it: its Giverny is long
/// gone, and builds in many folders would otherwise pile them up.
const FORGET: Duration = Duration::from_secs(24 * 3600);

/// This Giverny's side of the boundary, as its beacon says it.
pub const OS: &str = if cfg!(windows) { "windows" } else { "linux" };

/// One thing a Giverny writes into an account to point it at itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Part {
    Hooks,
    StatusLine,
    SubagentLine,
    Marketplace,
}

impl Part {
    pub fn label(self) -> &'static str {
        match self {
            Part::Hooks => "hooks",
            Part::StatusLine => "statusLine",
            Part::SubagentLine => "subagentStatusLine",
            Part::Marketplace => "plugin marketplace",
        }
    }
}

/// What this Giverny writes into one account, value by value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mine {
    pub relay: String,
    pub statusline: String,
    pub subagent_line: String,
    pub marketplace: String,
}

impl Mine {
    /// For the account whose settings are at `settings_path`, with the
    /// plugin's marketplace at `plugin_dir` ([`plugin::marketplace_dir`]).
    pub fn for_settings(settings_path: &Path, plugin_dir: &Path) -> Mine {
        Mine {
            relay: hooks::relay_command_for(settings_path),
            statusline: hooks::statusline_command_for(settings_path),
            subagent_line: hooks::subagent_line_command_for(settings_path),
            marketplace: plugin::dir_for(settings_path, plugin_dir),
        }
    }

    /// Is `value` one this Giverny writes?
    pub fn claims(&self, value: &str) -> bool {
        [
            &self.relay,
            &self.statusline,
            &self.subagent_line,
            &self.marketplace,
        ]
        .iter()
        .any(|v| same_value(v, value, cfg!(windows)))
    }
}

/// Do two values of ours name the same thing? Byte for byte, except on
/// Windows, where `C:\Users\…\giverny.exe` is the binary this Giverny now
/// writes as `C:/Users/…/giverny.exe`: an older build's spelling of this
/// one's path is not another Giverny (giverny#557). Paths there ignore case
/// too.
fn same_value(a: &str, b: &str, windows: bool) -> bool {
    if a == b {
        return true;
    }
    windows
        && a.len() == b.len()
        && a.chars().zip(b.chars()).all(|(x, y)| {
            let fold = |c: char| {
                if c == '\\' {
                    '/'
                } else {
                    c.to_ascii_lowercase()
                }
            };
            fold(x) == fold(y)
        })
}

/// A relay command of ours, whatever binary it names.
fn is_our_relay(command: &str) -> bool {
    command.contains("giverny") && command.trim_end().ends_with("relay")
}

/// The values of ours in an account (`settings`, and Claude Code's
/// `known_marketplaces.json` as `known`) that are not what this Giverny
/// writes, each with its part, once each. A value the user wrote is never
/// ours, and never here.
pub fn foreign(settings: &Value, known: Option<&Value>, mine: &Mine) -> Vec<(Part, String)> {
    let mut out: Vec<(Part, String)> = Vec::new();
    let mut add = |part: Part, value: &str, want: &str| {
        if !same_value(value, want, cfg!(windows))
            && !out.iter().any(|(p, v)| *p == part && v == value)
        {
            out.push((part, value.to_string()));
        }
    };
    let commands = settings
        .get("hooks")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|hooks| hooks.values())
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|entry| entry.get("hooks").and_then(Value::as_array))
        .flatten()
        .filter_map(|h| h.get("command").and_then(Value::as_str));
    for command in commands.filter(|c| is_our_relay(c)) {
        add(Part::Hooks, command, &mine.relay);
    }
    let command_of = |key: &str| {
        settings
            .get(key)
            .and_then(|s| s.get("command"))
            .and_then(Value::as_str)
    };
    if let Some(c) = command_of("statusLine").filter(|c| hooks::is_our_statusline(c)) {
        add(Part::StatusLine, c, &mine.statusline);
    }
    if let Some(c) = command_of("subagentStatusLine").filter(|c| hooks::is_our_subagent_line(c)) {
        add(Part::SubagentLine, c, &mine.subagent_line);
    }
    let marketplace = |root: &Value| -> Option<String> {
        let entry = root.get(plugin::MARKETPLACE)?;
        plugin::is_our_source(entry).then(|| {
            entry
                .get("source")?
                .get("path")?
                .as_str()
                .map(str::to_string)
        })?
    };
    if let Some(path) = settings.get("extraKnownMarketplaces").and_then(marketplace) {
        add(Part::Marketplace, &path, &mine.marketplace);
    }
    if let Some(path) = known.and_then(marketplace) {
        add(Part::Marketplace, &path, &mine.marketplace);
    }
    out
}

/// Who an account's hooks name, against this Giverny.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holder {
    /// Everything of ours there names this Giverny, or nothing of ours is
    /// there at all.
    Me,
    /// Something of ours names another Giverny: each such value with its
    /// part, and whether a Giverny holding one of them is running.
    Other {
        parts: Vec<(Part, String)>,
        running: bool,
    },
    /// The settings could not be read: nothing is decided, and nothing
    /// written or warned about.
    Unreadable,
}

impl Holder {
    /// From what [`foreign`] found and whether a running Giverny claims a
    /// value: `running(value)`.
    pub fn of(parts: Vec<(Part, String)>, running: impl Fn(&str) -> bool) -> Holder {
        if parts.is_empty() {
            return Holder::Me;
        }
        let running = parts.iter().any(|(_, v)| running(v));
        Holder::Other { parts, running }
    }

    /// May a Giverny that is starting write its own hooks here, as it always
    /// did? Not over one that is running (giverny#547).
    pub fn take_at_start(&self) -> bool {
        match self {
            Holder::Me => true,
            Holder::Other { running, .. } => !running,
            Holder::Unreadable => false,
        }
    }

    /// Should a running Giverny say the hooks are not its own? Whenever they
    /// name another, running or not: it takes them back only when asked.
    pub fn warns(&self) -> bool {
        matches!(self, Holder::Other { .. })
    }

    /// The other Giverny, as a person would name it: the binary its hooks
    /// run, else the marketplace it points at.
    pub fn named(&self) -> Option<String> {
        let Holder::Other { parts, .. } = self else {
            return None;
        };
        parts
            .iter()
            .find(|(p, _)| *p != Part::Marketplace)
            .map(|(_, v)| command_exe(v))
            .or_else(|| parts.first().map(|(_, v)| v.clone()))
    }
}

/// The binary a hook command runs: its first word, unquoted.
pub fn command_exe(command: &str) -> String {
    let command = command.trim();
    if let Some(rest) = command.strip_prefix('\'') {
        // `'…'` with `'\''` for a quote inside, as `shell_quote` writes it.
        let mut out = String::new();
        let mut rest = rest;
        loop {
            match rest.find('\'') {
                Some(i) => {
                    out.push_str(&rest[..i]);
                    rest = &rest[i + 1..];
                    if let Some(more) = rest.strip_prefix("\\''") {
                        out.push('\'');
                        rest = more;
                    } else {
                        return out;
                    }
                }
                None => {
                    out.push_str(rest);
                    return out;
                }
            }
        }
    }
    command
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_string()
}

/// A running Giverny's word that it is running, kept in each account it
/// has hooked ([`beat`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Beacon {
    /// `linux` or `windows` ([`OS`]).
    pub os: String,
    pub pid: u32,
    /// Its start time, field 22 of `/proc/<pid>/stat`, on Linux: a pid used
    /// again by another process is not it.
    #[serde(default)]
    pub start: Option<u64>,
    /// The binary, for a person reading the file.
    pub exe: String,
    /// What it writes into this account.
    pub mine: Mine,
}

/// 64-bit FNV-1a: a stable name for a binary's beacon, the same in every
/// build.
fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// This binary, as its beacon names it.
fn own_exe() -> String {
    hooks::running_exe()
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
        .map(|p| p.display().to_string())
        .unwrap_or_default()
}

/// Where the Giverny running `exe` keeps its beacon in `account`.
pub fn beacon_path(account: &Path, exe: &str) -> PathBuf {
    account
        .join(LIVE_DIR)
        .join(format!("{OS}-{:016x}.json", fnv(exe)))
}

/// This process's start time, as a Linux beacon carries it.
fn own_start() -> Option<u64> {
    start_of(std::process::id())
}

/// Field 22 of `/proc/<pid>/stat`: when the process started, in ticks
/// since boot. `None` off Linux and for a pid that is not running.
pub fn start_of(pid: u32) -> Option<u64> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name, in parentheses, may hold spaces; the fields after
    // its closing parenthesis start at field 3.
    let after = stat.rsplit_once(')')?.1;
    after.split_whitespace().nth(19)?.parse().ok()
}

/// Keep this Giverny's beacon in `account`: written (and so dated) now.
/// Only into an account whose settings already hold our hooks.
pub fn beat(account: &Path, mine: &Mine) -> std::io::Result<()> {
    if !hooks::partly_installed_in(&account.join("settings.json")) {
        return Ok(());
    }
    let exe = own_exe();
    let beacon = Beacon {
        os: OS.into(),
        pid: std::process::id(),
        start: own_start(),
        exe: exe.clone(),
        mine: mine.clone(),
    };
    let path = beacon_path(account, &exe);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(&beacon)?)?;
    std::fs::rename(&tmp, &path)
}

/// Take this Giverny's beacon out of `account`: it is closing.
pub fn forget(account: &Path) {
    let _ = std::fs::remove_file(beacon_path(account, &own_exe()));
}

/// Every other Giverny's beacon in `account`, with when it was last written.
/// One older than [`FORGET`] is removed on the way.
pub fn beacons(account: &Path) -> Vec<(Beacon, SystemTime)> {
    let own = beacon_path(account, &own_exe());
    let Ok(entries) = std::fs::read_dir(account.join(LIVE_DIR)) else {
        return Vec::new();
    };
    let now = SystemTime::now();
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| *p != own && p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| {
            let at = std::fs::metadata(&p).and_then(|m| m.modified()).ok()?;
            if now.duration_since(at).is_ok_and(|age| age > FORGET) {
                let _ = std::fs::remove_file(&p);
                return None;
            }
            let beacon = serde_json::from_slice(&std::fs::read(&p).ok()?).ok()?;
            Some((beacon, at))
        })
        .collect()
}

/// Is a time within [`STALE`] of now, either way?
pub fn fresh(at: SystemTime, now: SystemTime) -> bool {
    match now.duration_since(at) {
        Ok(age) => age < STALE,
        Err(ahead) => ahead.duration() < STALE,
    }
}

/// Is the Giverny that wrote `beacon` (into the account at `account`, last
/// at `at`) still running? See the module's notes for how each side tells.
pub fn alive(beacon: &Beacon, at: SystemTime, now: SystemTime, account: &Path) -> bool {
    if beacon.os == "linux" {
        #[cfg(target_os = "linux")]
        return match beacon.start {
            Some(start) => start_of(beacon.pid) == Some(start),
            None => Path::new(&format!("/proc/{}", beacon.pid)).exists(),
        };
        #[cfg(windows)]
        if let Some(alive) = crate::wsl::pid_alive_in(account, beacon.pid, beacon.start) {
            return alive;
        }
    }
    let _ = account;
    fresh(at, now)
}

/// Who holds the hooks in the account at `account`, against `mine`.
pub fn holder(account: &Path, mine: &Mine) -> Holder {
    let settings = match std::fs::read(account.join("settings.json")) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(v) => v,
            Err(_) => return Holder::Unreadable,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Holder::Me,
        Err(_) => return Holder::Unreadable,
    };
    let known = std::fs::read(account.join("plugins").join("known_marketplaces.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let parts = foreign(&settings, known.as_ref(), mine);
    if parts.is_empty() {
        return Holder::Me;
    }
    let now = SystemTime::now();
    let live: Vec<Beacon> = beacons(account)
        .into_iter()
        .filter(|(b, at)| alive(b, *at, now, account))
        .map(|(b, _)| b)
        .collect();
    Holder::of(parts, |value| {
        live.iter().any(|b| b.mine.claims(value)) || linux_binary_running(value)
    })
}

/// Is the Linux binary a hook command names running as the app? Only for a
/// command naming a binary in this filesystem: a Giverny from before the
/// beacons has none, and is found this way.
fn linux_binary_running(command: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        let exe = command_exe(command);
        if !exe.starts_with('/') || exe.starts_with("/mnt/") {
            return false;
        }
        std::fs::canonicalize(&exe).is_ok_and(|exe| app_pid(&exe).is_some())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = command;
        false
    }
}

/// The pid of a Giverny app — not a `relay`, `statusline` or other
/// subcommand, which run for a moment every second — running `exe`, other
/// than this process. Linux reads `/proc`; elsewhere `None`, so a link held
/// there is taken as it always was.
pub fn app_pid(exe: &Path) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        let me = std::process::id();
        for entry in std::fs::read_dir("/proc").ok()?.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            if pid == me {
                continue;
            }
            let Ok(target) = std::fs::read_link(entry.path().join("exe")) else {
                continue;
            };
            let target = target.to_string_lossy();
            let target = target.strip_suffix(" (deleted)").unwrap_or(&target);
            if Path::new(target) != exe {
                continue;
            }
            let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
                continue;
            };
            if is_app(&cmdline) {
                return Some(pid);
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = exe;
        None
    }
}

/// Is this `/proc/<pid>/cmdline` the app's? No first argument, or a flag.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_app(cmdline: &[u8]) -> bool {
    match cmdline.split(|b| *b == 0).nth(1) {
        None | Some([]) => true,
        Some(arg) => arg.starts_with(b"-") && arg != b"--version" && arg != b"--help",
    }
}

/// Who holds the stable link ([`hooks::link_path`]), against this binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkHolder {
    /// It names this binary.
    Me,
    /// Nothing to hold it: missing, not a link, or naming a binary that is
    /// gone.
    Free,
    /// It names another binary, with the pid running it as the app, if one
    /// is.
    Other { target: PathBuf, pid: Option<u32> },
}

impl LinkHolder {
    /// May a Giverny that is starting point the link at itself?
    pub fn take_at_start(&self) -> bool {
        !matches!(self, LinkHolder::Other { pid: Some(_), .. })
    }

    /// Should a running Giverny say the link is not its own?
    pub fn warns(&self) -> bool {
        matches!(self, LinkHolder::Other { .. })
    }
}

/// Who holds `link`, for the binary `me` (canonical), with `running` telling
/// whether a binary runs as the app.
pub fn link_holder_at(
    link: &Path,
    me: &Path,
    running: impl Fn(&Path) -> Option<u32>,
) -> LinkHolder {
    let is_link = std::fs::symlink_metadata(link).is_ok_and(|m| m.file_type().is_symlink());
    if !is_link {
        return LinkHolder::Free;
    }
    let Ok(target) = std::fs::canonicalize(link) else {
        return LinkHolder::Free;
    };
    if !target.is_file() {
        return LinkHolder::Free;
    }
    if target == me {
        return LinkHolder::Me;
    }
    let pid = running(&target);
    LinkHolder::Other { target, pid }
}

/// Who holds the stable link now. `Free` where there is none (Windows).
pub fn link_holder() -> LinkHolder {
    #[cfg(unix)]
    if let (Some(link), Some(me)) = (hooks::link_path(), hooks::running_exe()) {
        let me = std::fs::canonicalize(&me).unwrap_or(me);
        return link_holder_at(&link, &me, app_pid);
    }
    LinkHolder::Free
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mine() -> Mine {
        Mine {
            relay: "/home/u/.config/giverny/bin/giverny relay".into(),
            statusline: "/home/u/.config/giverny/bin/giverny statusline".into(),
            subagent_line: "/home/u/.config/giverny/bin/giverny relay --subagent-line".into(),
            marketplace: "/home/u/.config/giverny/claude-plugin".into(),
        }
    }

    /// An account as a Windows `giverny.exe` leaves it (giverny#547): every
    /// part of ours names it, and one hook of the user's sits beside them.
    fn windows_took_it() -> Value {
        let exe = "'/mnt/c/Program Files/Giverny/giverny.exe'";
        serde_json::json!({
            "hooks": {
                "Stop": [
                    {"hooks": [{"type": "command", "command": format!("{exe} relay")}]},
                    {"hooks": [{"type": "command", "command": "notify-send done"}]},
                ],
                "SessionStart": [
                    {"hooks": [{"type": "command", "command": format!("{exe} relay")}]},
                ],
            },
            "statusLine": {"type": "command", "command": format!("{exe} statusline")},
            "subagentStatusLine": {"type": "command", "command": format!("{exe} relay --subagent-line")},
            "extraKnownMarketplaces": {"giverny": {"source": {"source": "directory", "path": "/mnt/c/Users/u/AppData/Roaming/giverny/claude-plugin"}}},
        })
    }

    #[test]
    fn every_part_another_giverny_wrote_is_found_once() {
        let known = serde_json::json!({
            "giverny": {"source": {"source": "directory", "path": "/mnt/c/Users/u/AppData/Roaming/giverny/claude-plugin"}}
        });
        let parts = foreign(&windows_took_it(), Some(&known), &mine());
        let kinds: Vec<Part> = parts.iter().map(|(p, _)| *p).collect();
        assert_eq!(
            kinds,
            [
                Part::Hooks,
                Part::StatusLine,
                Part::SubagentLine,
                Part::Marketplace
            ],
            "{parts:?}"
        );
        let holder = Holder::of(parts, |_| false);
        assert_eq!(
            holder.named().as_deref(),
            Some("/mnt/c/Program Files/Giverny/giverny.exe")
        );
    }

    #[test]
    fn an_account_that_names_this_giverny_or_none_is_mine() {
        let m = mine();
        let ours = serde_json::json!({
            "hooks": {"Stop": [{"hooks": [{"type": "command", "command": m.relay}]}]},
            "statusLine": {"type": "command", "command": m.statusline},
            "extraKnownMarketplaces": {"giverny": {"source": {"source": "directory", "path": m.marketplace}}},
        });
        assert!(foreign(&ours, None, &m).is_empty());
        // The user's own status line and marketplace are theirs, not
        // another Giverny's.
        let theirs = serde_json::json!({
            "statusLine": {"type": "command", "command": "~/bin/my-line.sh"},
            "extraKnownMarketplaces": {"giverny": {"source": {"source": "github", "repo": "x/giverny"}}},
        });
        assert!(foreign(&theirs, None, &m).is_empty());
        assert_eq!(Holder::of(Vec::new(), |_| true), Holder::Me);
    }

    /// The decision, for each owner: this Giverny, another one running,
    /// another one that is not, and settings nobody can read.
    #[test]
    fn a_running_owner_keeps_its_hooks_and_a_gone_one_loses_them() {
        let other = || vec![(Part::Hooks, "/x/giverny relay".to_string())];

        let me = Holder::Me;
        assert!(me.take_at_start());
        assert!(!me.warns());

        let running = Holder::of(other(), |v| v == "/x/giverny relay");
        assert!(!running.take_at_start(), "never taken from a live one");
        assert!(running.warns());

        let gone = Holder::of(other(), |_| false);
        assert!(gone.take_at_start(), "taken at start, as before");
        assert!(
            gone.warns(),
            "while running, said and left for a click, never taken"
        );

        let unreadable = Holder::Unreadable;
        assert!(!unreadable.take_at_start());
        assert!(!unreadable.warns());
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "giverny-owner-{name}-{}-{}",
            std::process::id(),
            jiff::Timestamp::now().as_nanosecond()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_live_beacon_holds_what_it_claims() {
        let account = scratch("beacon");
        let theirs = Mine {
            relay: "/mnt/c/g/giverny.exe relay".into(),
            statusline: "/mnt/c/g/giverny.exe statusline".into(),
            subagent_line: "/mnt/c/g/giverny.exe relay --subagent-line".into(),
            marketplace: "/mnt/c/u/giverny/claude-plugin".into(),
        };
        std::fs::write(
            account.join("settings.json"),
            serde_json::to_vec(&serde_json::json!({
                "hooks": {"Stop": [{"hooks": [{"type": "command", "command": theirs.relay}]}]},
            }))
            .unwrap(),
        )
        .unwrap();
        // No beacon: whoever wrote it is not known to be running.
        assert_eq!(
            holder(&account, &mine()),
            Holder::Other {
                parts: vec![(Part::Hooks, theirs.relay.clone())],
                running: false
            }
        );
        // A Windows Giverny's beacon, just written.
        let dir = account.join(LIVE_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        let beacon = Beacon {
            os: "windows".into(),
            pid: 4242,
            start: None,
            exe: "C:/g/giverny.exe".into(),
            mine: theirs.clone(),
        };
        let file = dir.join("windows-1.json");
        std::fs::write(&file, serde_json::to_vec(&beacon).unwrap()).unwrap();
        assert!(matches!(
            holder(&account, &mine()),
            Holder::Other { running: true, .. }
        ));
        // The same beacon, read long after it was last written.
        let later = SystemTime::now() + STALE + Duration::from_secs(1);
        assert!(!alive(&beacon, SystemTime::now(), later, &account));
        // A Linux beacon naming a pid that is not running is no one's,
        // however fresh the file.
        #[cfg(target_os = "linux")]
        {
            let dead = Beacon {
                os: "linux".into(),
                pid: u32::MAX - 1,
                start: Some(1),
                ..beacon.clone()
            };
            assert!(!alive(
                &dead,
                SystemTime::now(),
                SystemTime::now(),
                &account
            ));
            let me = Beacon {
                pid: std::process::id(),
                start: own_start(),
                ..dead
            };
            assert!(alive(&me, SystemTime::now(), SystemTime::now(), &account));
        }
        let _ = std::fs::remove_dir_all(&account);
    }

    #[test]
    fn a_beacon_goes_only_where_the_hooks_are() {
        let account = scratch("consent");
        beat(&account, &mine()).unwrap();
        assert!(!account.join(LIVE_DIR).exists(), "no hooks, no beacon");
        hooks::install_into(&account.join("settings.json")).unwrap();
        beat(&account, &mine()).unwrap();
        let own = beacon_path(&account, &own_exe());
        assert!(own.exists());
        assert!(
            beacons(&account).is_empty(),
            "its own beacon is not another's"
        );
        forget(&account);
        assert!(!own.exists());
        let _ = std::fs::remove_dir_all(&account);
    }

    #[test]
    fn a_hook_command_names_its_binary() {
        assert_eq!(command_exe("/a/giverny relay"), "/a/giverny");
        assert_eq!(
            command_exe("'/mnt/c/Program Files/G/giverny.exe' statusline"),
            "/mnt/c/Program Files/G/giverny.exe"
        );
        assert_eq!(
            command_exe(r"'/a/it'\''s/giverny' relay"),
            "/a/it's/giverny"
        );
    }

    #[test]
    fn only_the_app_counts_as_running_not_its_subcommands() {
        assert!(is_app(b"/a/giverny\0"));
        assert!(is_app(b"/a/giverny"));
        assert!(is_app(b"/a/giverny\0--new-window\0"));
        assert!(!is_app(b"/a/giverny\0statusline\0"));
        assert!(!is_app(b"/a/giverny\0relay\0--subagent-line\0"));
        assert!(!is_app(b"/a/giverny\0--version\0"));
    }

    #[cfg(unix)]
    #[test]
    fn the_link_is_held_only_by_a_running_other_binary() {
        let dir = scratch("link");
        let (me, other) = (dir.join("me"), dir.join("other"));
        std::fs::write(&me, b"").unwrap();
        std::fs::write(&other, b"").unwrap();
        let link = dir.join("giverny");
        assert_eq!(link_holder_at(&link, &me, |_| None), LinkHolder::Free);
        std::os::unix::fs::symlink(&other, &link).unwrap();
        let held = link_holder_at(&link, &me, |_| Some(7));
        assert_eq!(
            held,
            LinkHolder::Other {
                target: other.clone(),
                pid: Some(7)
            }
        );
        assert!(!held.take_at_start() && held.warns());
        let gone = link_holder_at(&link, &me, |_| None);
        assert!(gone.take_at_start() && gone.warns());
        std::fs::remove_file(&other).unwrap();
        assert_eq!(
            link_holder_at(&link, &me, |_| Some(7)),
            LinkHolder::Free,
            "a link to nothing is anyone's"
        );
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&me, &link).unwrap();
        assert_eq!(link_holder_at(&link, &me, |_| Some(7)), LinkHolder::Me);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// giverny#557: on Windows an older build wrote this one's path with
    /// backslashes, the current one writes forward slashes; the same binary
    /// either way, so not another Giverny. Elsewhere bytes are bytes.
    #[test]
    fn an_older_spelling_of_this_path_is_mine_on_windows() {
        let new = "C:/Users/u/AppData/Local/Giverny/bin/giverny.exe statusline";
        let old = r"C:\Users\u\AppData\Local\Giverny\bin\giverny.exe statusline";
        assert!(same_value(new, old, true));
        assert!(same_value(
            new,
            &old.to_uppercase().replace("STATUSLINE", "statusline"),
            true
        ));
        assert!(!same_value(new, old, false));
        assert!(!same_value(new, "C:/Other/giverny.exe statusline", true));
        assert!(same_value(new, new, false));
    }
}
