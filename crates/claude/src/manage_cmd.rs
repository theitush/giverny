//! A task's own command, with no worker on it (giverny#545).
//!
//! A manager that runs a long command itself (a backtest, a build) needs no
//! worker to follow it: the row is Running while the command is. Two ways
//! tie a row to a command:
//!
//! - its `giverny manage run <task> -- <cmd…>` commands, which register
//!   themselves while they run (`run_live`'s `.live` files) and stamp the
//!   row's `usage` (`last_at`, `last_exit`) when they end; `run` also notes
//!   on the row where its output goes (`log`), when that is a file — a
//!   Claude Code Bash command's output always is;
//! - a command started some other way, named by its pid:
//!   `giverny manage start <task> --cmd <pid> [--log FILE]`, kept on the
//!   row as `cmd` (`pid`, `ticks`: the process's start time, so a reused
//!   pid is not taken for it; `line`, `started`) and `log`.
//!
//! The pane draws such a row in Running with its clock, opens it on its
//! `log`'s tail, and once the command has ended reads it finished. The row
//! then lands itself and its manager is told to check the output
//! ([`crate::manage_land`], giverny#580), as for a worker that finished.
//! Nothing here stops anything: Giverny suggests, managers decide.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

/// A row's `cmd`: the command `start --cmd` tied it to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowCmd {
    pub pid: u32,
    /// The process's start time in clock ticks since boot (`/proc/<pid>/stat`
    /// field 22), when it could be read: a pid reused by another process
    /// does not pass for it.
    pub ticks: Option<u64>,
    /// Its command line, for `land`'s refusal and the hover.
    pub line: Option<String>,
    /// When `start --cmd` tied it, epoch ms.
    pub started_ms: Option<u64>,
}

impl RowCmd {
    /// Is the command still running: its pid alive, as the same process.
    pub fn alive(&self) -> bool {
        alive(self.pid, self.ticks)
    }
}

/// The row's `cmd`, if it has one.
pub fn of_row(v: &Value) -> Option<RowCmd> {
    let c = v.get("cmd")?.as_object()?;
    let pid = c.get("pid").and_then(Value::as_u64)?;
    Some(RowCmd {
        pid: u32::try_from(pid).ok()?,
        ticks: c.get("ticks").and_then(Value::as_u64),
        line: c.get("line").and_then(Value::as_str).map(str::to_string),
        started_ms: c.get("started").and_then(|s| match s {
            Value::Number(n) => n.as_u64(),
            Value::String(s) => s
                .trim()
                .parse::<jiff::Timestamp>()
                .ok()
                .map(|t| t.as_millisecond().max(0) as u64),
            _ => None,
        }),
    })
}

/// The `cmd` object `start --cmd <pid>` writes, or why it cannot: no such
/// process.
pub fn record(pid: u32, started: &str) -> Result<Value, String> {
    if pid <= 1 || !alive(pid, None) {
        return Err(format!(
            "--cmd {pid}: no such process running. Start the command first (e.g. `nohup <cmd> \
             > out.log 2>&1 &`), then `start <task> --cmd $! --log out.log`"
        ));
    }
    let mut c = Map::new();
    c.insert("pid".into(), json!(pid));
    if let Some(t) = start_ticks(pid) {
        c.insert("ticks".into(), json!(t));
    }
    if let Some(l) = cmdline(pid) {
        c.insert("line".into(), json!(l));
    }
    c.insert("started".into(), json!(started));
    Ok(Value::Object(c))
}

/// Is `pid` running, and (when `ticks` is known and `/proc` says) the very
/// process that started at `ticks`.
///
/// The Windows app has no `/proc`: a row's command there was tied by a
/// Linux Giverny in WSL, so its pid and start are WSL's, and are looked for
/// in the last sweep of the distributions ([`crate::wsl::pid_alive_anywhere`],
/// giverny#546). Before the first sweep it is taken to run: a row read
/// ended would have its manager told to land it.
pub fn alive(pid: u32, ticks: Option<u64>) -> bool {
    if pid <= 1 {
        return false;
    }
    #[cfg(windows)]
    {
        crate::wsl::pid_alive_anywhere(pid, ticks).unwrap_or(true)
    }
    #[cfg(not(windows))]
    {
        unix_alive(pid, ticks)
    }
}

#[cfg(not(windows))]
fn unix_alive(pid: u32, ticks: Option<u64>) -> bool {
    if Path::new("/proc/self/stat").exists() {
        return match (start_ticks(pid), ticks) {
            (None, _) => false,
            (Some(now), Some(then)) => now == then,
            (Some(_), None) => true,
        };
    }
    signal_zero(pid)
}

#[cfg(unix)]
fn signal_zero(pid: u32) -> bool {
    // SAFETY: signal 0 only checks.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[cfg(not(any(unix, windows)))]
fn signal_zero(_: u32) -> bool {
    false
}

/// `/proc/<pid>/stat`'s field 22, the start time; `None` for a process
/// that is gone, or a zombie (it has ended, only not been reaped).
pub fn start_ticks(pid: u32) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name, field 2, is in parentheses and may hold spaces.
    let rest = &text[text.rfind(')')? + 1..];
    let mut fields = rest.split_whitespace();
    // Field 3, the state, comes first after the name.
    if fields.next()? == "Z" {
        return None;
    }
    // Field 22 is the 20th after the state (fields 3..=22).
    fields.nth(18)?.parse().ok()
}

/// `/proc/<pid>/cmdline`, its arguments joined by spaces, held to 200
/// characters.
fn cmdline(pid: u32) -> Option<String> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let line = raw
        .split(|b| *b == 0)
        .filter(|a| !a.is_empty())
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    let line = if line.chars().count() > 200 {
        line.chars().take(199).collect::<String>() + "…"
    } else {
        line
    };
    (!line.is_empty()).then_some(line)
}

/// Where this process's output goes, when that is a regular file: a Claude
/// Code Bash command's output file (foreground or background), or a log
/// the command was redirected to. `run` notes it on its row as `log`, for
/// the pane to show. `None` on a terminal or a pipe, and where `/proc` is
/// not.
pub fn stdout_file() -> Option<PathBuf> {
    let p = std::fs::read_link("/proc/self/fd/1").ok()?;
    let meta = std::fs::metadata(&p).ok()?;
    meta.is_file().then_some(p)
}

/// When a file was last written, epoch ms.
pub fn modified_ms(path: &Path) -> Option<u64> {
    let t = std::fs::metadata(path).ok()?.modified().ok()?;
    let d = t.duration_since(std::time::UNIX_EPOCH).ok()?;
    u64::try_from(d.as_millis()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_is_alive_and_a_wrong_start_time_is_not_it() {
        let me = std::process::id();
        let ticks = start_ticks(me);
        assert!(alive(me, ticks));
        if let Some(t) = ticks {
            assert!(!alive(me, Some(t + 1)));
        }
        let rec = record(me, "2026-12-02T10:00:00Z").unwrap();
        let cmd = of_row(&json!({ "cmd": rec })).unwrap();
        assert_eq!(cmd.pid, me);
        assert!(cmd.alive());
        assert!(cmd.started_ms.is_some());
    }

    #[test]
    fn a_pid_with_no_process_is_refused() {
        // Past the kernel's default pid_max (4194304).
        assert!(record(4_194_400, "2026-12-02T10:00:00Z").is_err());
        assert!(!alive(4_194_400, None));
    }
}
