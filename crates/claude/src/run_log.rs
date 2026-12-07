//! The output of a task's `giverny manage run` commands, kept beside its
//! row (giverny#568).
//!
//! A manager runs its own command through a pipe (`… | tail`, Claude
//! Code's Bash tool) as often as not, so the file its output went to says
//! nothing. `run` keeps its own: the command's stdout and stderr go through
//! `run`, which passes each on to where its own goes, unchanged, and writes
//! both to `<feeds>/run-logs/<feed>/<task>.log`. The row names it (`log`)
//! and says what ran (`run`: the command, when it started, the manager
//! session that started it, by name, and its transcript), so the row's page
//! has its header and its output's tail with no worker to follow it.
//!
//! One file a row: each run appends to it, under a line that marks where it
//! starts, and one past [`TRIM_BYTES`] starts over. A row with no feed row
//! keeps no log. The log goes with its row: `drop` and `clear-done` take the
//! logs of the rows they remove ([`prune`]).

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

/// A log past this size starts over at its next run.
pub const TRIM_BYTES: u64 = 8 * 1024 * 1024;

/// How long the output of a command that has ended is still waited for:
/// a process it left running may hold its pipes open for good.
const DRAIN_WAIT: Duration = Duration::from_secs(2);

/// `<feeds>/run-logs`.
pub fn logs_root(feeds: &Path) -> PathBuf {
    feeds.join("run-logs")
}

/// The folder of the logs of a feed file's rows: `<feeds>/run-logs/<stem>`.
pub fn logs_dir(feeds: &Path, feed_file: &Path) -> PathBuf {
    let stem = feed_file
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    logs_root(feeds).join(safe(&stem))
}

/// A row's log in `dir`: `giverny#568` → `giverny_23568.log`.
pub fn log_file(dir: &Path, task: &str) -> PathBuf {
    dir.join(format!("{}.log", safe(task)))
}

/// `s` with every character a file name may not safely hold escaped, so
/// two tasks never share a file.
fn safe(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '.') {
            out.push(c);
        } else {
            let mut b = [0u8; 4];
            for byte in c.encode_utf8(&mut b).bytes() {
                out.push_str(&format!("_{byte:02x}"));
            }
        }
    }
    if out.starts_with('.') {
        out.insert(0, '_');
    }
    out
}

/// What the row says of the run that started last (`run`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Started {
    /// The command line, held to 200 characters.
    pub cmd: String,
    pub started_ms: u64,
    /// The manager session that ran it.
    pub session: String,
    /// That session's name, when it has one.
    pub by: Option<String>,
    /// That session's transcript, when it was found.
    pub transcript: Option<PathBuf>,
    /// Where it ran.
    pub cwd: Option<PathBuf>,
    /// The subagent of the session whose call started it (giverny#571).
    pub agent: Option<String>,
}

impl Started {
    /// The row's `run` object.
    pub fn to_json(&self, stamp: &dyn Fn(u64) -> String) -> Value {
        let mut o = Map::new();
        o.insert("cmd".into(), json!(self.cmd));
        o.insert("started".into(), json!(stamp(self.started_ms)));
        o.insert("session".into(), json!(self.session));
        if let Some(b) = &self.by {
            o.insert("by".into(), json!(b));
        }
        if let Some(t) = &self.transcript {
            o.insert("transcript".into(), json!(t.to_string_lossy()));
        }
        if let Some(c) = &self.cwd {
            o.insert("cwd".into(), json!(c.to_string_lossy()));
        }
        if let Some(a) = &self.agent {
            o.insert("agent".into(), json!(a));
        }
        Value::Object(o)
    }
}

/// A command line as the row keeps it: held to 200 characters.
pub fn line_of(cmd: &[String]) -> String {
    let line = cmd.join(" ");
    if line.chars().count() > 200 {
        line.chars().take(199).collect::<String>() + "…"
    } else {
        line
    }
}

/// Open `path` to append a run to it: a log past [`TRIM_BYTES`] starts
/// over, and one with earlier runs in it gets a line marking where this one
/// starts.
pub fn open(path: &Path, cmd_line: &str, when: &str) -> std::io::Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > TRIM_BYTES) {
        File::create(path)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    if f.metadata()?.len() > 0 {
        f.write_all(format!("\n── giverny manage run, {when}: {cmd_line}\n").as_bytes())?;
    }
    Ok(f)
}

/// Copies a command's output to where `run`'s own goes and to its log.
pub struct Tee {
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Tee {
    /// Start copying `out` to this process's stdout and `err` to its
    /// stderr, both to `log`. A write that fails where `run`'s output goes
    /// (its reader went away) stops only that copy: the log keeps all of it.
    pub fn start(
        out: Option<impl Read + Send + 'static>,
        err: Option<impl Read + Send + 'static>,
        log: File,
    ) -> Tee {
        let log = Arc::new(Mutex::new(log));
        let mut threads = Vec::new();
        if let Some(r) = out {
            let log = log.clone();
            threads.extend(spawn(r, log, || Box::new(std::io::stdout())));
        }
        if let Some(r) = err {
            threads.extend(spawn(r, log, || Box::new(std::io::stderr())));
        }
        Tee { threads }
    }

    /// Wait for the copies to reach the end of the output, at most
    /// [`DRAIN_WAIT`] once the command has ended; any still held open (by
    /// a process the command left behind) is let go.
    pub fn finish(self) {
        let until = Instant::now() + DRAIN_WAIT;
        for t in self.threads {
            while !t.is_finished() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            if t.is_finished() {
                let _ = t.join();
            }
        }
    }
}

fn spawn(
    mut from: impl Read + Send + 'static,
    log: Arc<Mutex<File>>,
    to: fn() -> Box<dyn Write>,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("giverny run tee".into())
        .spawn(move || {
            let mut to = Some(to());
            let mut buf = [0u8; 16 * 1024];
            loop {
                let n = match from.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                if let Ok(mut f) = log.lock() {
                    let _ = f.write_all(&buf[..n]);
                }
                if let Some(w) = to.as_mut()
                    && (w.write_all(&buf[..n]).is_err() || w.flush().is_err())
                {
                    to = None;
                }
            }
        })
        .ok()
}

/// Remove the logs in `<feeds>/run-logs/<feed>` that no row of `doc` (the
/// feed as it is written now) names: its rows' logs go with them.
pub fn prune(feeds: &Path, feed_file: &Path, doc: &Value) {
    let dir = logs_dir(feeds, feed_file);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let kept: Vec<PathBuf> = doc
        .get("rows")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| r.get("log").and_then(Value::as_str))
        .map(PathBuf::from)
        .collect();
    for e in entries.flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x == "log") && !kept.contains(&p) {
            let _ = std::fs::remove_file(&p);
        }
    }
    let _ = std::fs::remove_dir(&dir);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("giverny-run-log-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_task_names_one_file_of_its_own() {
        let d = Path::new("/f/run-logs/s1");
        assert_eq!(
            log_file(d, "giverny#568"),
            Path::new("/f/run-logs/s1/giverny_23568.log")
        );
        assert_ne!(log_file(d, "a/b"), log_file(d, "a_b"));
        assert_eq!(log_file(d, "..").file_name().unwrap(), "_...log");
        assert_eq!(
            logs_dir(Path::new("/f"), Path::new("/f/abc-1.json")),
            Path::new("/f/run-logs/abc-1")
        );
    }

    #[test]
    fn a_second_run_is_marked_and_a_big_log_starts_over() {
        let tmp = scratch("marked");
        let p = tmp.join("x/t.log");
        open(&p, "make", "10:00")
            .unwrap()
            .write_all(b"one\n")
            .unwrap();
        open(&p, "make all", "10:05")
            .unwrap()
            .write_all(b"two\n")
            .unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert_eq!(text, "one\n\n── giverny manage run, 10:05: make all\ntwo\n");
        std::fs::write(&p, vec![b'x'; TRIM_BYTES as usize + 1]).unwrap();
        open(&p, "make", "10:09")
            .unwrap()
            .write_all(b"three\n")
            .unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "three\n");
    }

    #[test]
    fn the_log_gets_both_streams_whole() {
        let tmp = scratch("tee");
        let p = tmp.join("t.log");
        let log = open(&p, "x", "now").unwrap();
        let out = std::io::Cursor::new(b"out 1\nout 2\n".to_vec());
        let err = std::io::Cursor::new(b"err 1\n".to_vec());
        Tee::start(Some(out), Some(err), log).finish();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("out 1\nout 2\n"), "{text}");
        assert!(text.contains("err 1\n"), "{text}");
        assert_eq!(text.len(), "out 1\nout 2\nerr 1\n".len());
    }

    #[test]
    fn a_dropped_rows_log_goes_and_the_others_stay() {
        let tmp = scratch("prune");
        let feeds = tmp.as_path();
        let feed = feeds.join("s1.json");
        let dir = logs_dir(feeds, &feed);
        std::fs::create_dir_all(&dir).unwrap();
        let a = log_file(&dir, "a");
        let b = log_file(&dir, "b");
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        let doc = json!({"rows": [{"key": "a", "log": a.to_string_lossy()}]});
        prune(feeds, &feed, &doc);
        assert!(a.exists());
        assert!(!b.exists());
        prune(feeds, &feed, &json!({"rows": []}));
        assert!(!a.exists());
        assert!(!dir.exists(), "an empty folder goes too");
    }

    #[test]
    fn a_long_line_is_held_to_200() {
        let long: Vec<String> = vec!["x".repeat(300)];
        let l = line_of(&long);
        assert_eq!(l.chars().count(), 200);
        assert!(l.ends_with('…'));
        assert_eq!(line_of(&["ls".into(), "-l".into()]), "ls -l");
    }
}
