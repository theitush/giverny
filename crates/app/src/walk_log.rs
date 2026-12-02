//! The walks' timing log on disk (giverny#548): one line per walk between a
//! tab's main view and a worker's (`agent_open::Walk`), with how it ended,
//! its phases' timings and what it did when, in `state/walks.log`.
//!
//! The same lines go to the tracing log, but Giverny started from WSLg sends
//! that to `/init`'s pipe, where nobody sees it: a walk that stopped short
//! left no trace of which phase it stopped in. The file keeps the last
//! [`KEEP`] walks at most, and never much more than [`MAX_BYTES`].

use std::io::Write;
use std::path::{Path, PathBuf};

/// The file's name, in Giverny's `state/`.
pub const FILE: &str = "walks.log";
/// The most walks kept.
pub const KEEP: usize = 200;
/// Past this size the file is cut back to its last walks, to at most half
/// of it, so it is not rewritten at every walk after.
pub const MAX_BYTES: usize = 256 * 1024;
/// The most events a walk's line lists; past them it says how many more.
pub const MAX_EVENTS: usize = 40;

/// `<base>/state/walks.log`.
pub fn path(base: &Path) -> PathBuf {
    base.join("state").join(FILE)
}

/// Add one walk's line to the log, cut back when it has grown past
/// [`MAX_BYTES`]. A failure is logged and otherwise ignored: the log is
/// for reading after the fact, never in a walk's way.
pub fn append(path: &Path, line: &str) {
    if let Err(err) = try_append(path, line) {
        tracing::debug!("walk log not written to {}: {err}", path.display());
    }
}

fn try_append(path: &Path, line: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let line = one_line(line);
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(f, "{line}")?;
    let len = f.metadata()?.len() as usize;
    drop(f);
    if len > MAX_BYTES {
        let text = String::from_utf8_lossy(&std::fs::read(path)?).into_owned();
        let tmp = path.with_extension("log.tmp");
        std::fs::write(&tmp, tail(&text, KEEP, MAX_BYTES / 2))?;
        std::fs::rename(&tmp, path)?;
    }
    Ok(())
}

/// A line with no line breaks in it.
fn one_line(line: &str) -> String {
    line.replace(['\n', '\r'], " ")
}

/// The end of `text` to keep: its last `keep` lines at most, and as many of
/// those as fit in `bytes` (the last one always).
pub fn tail(text: &str, keep: usize, bytes: usize) -> &str {
    // Where each line starts, the last first; the text's own last newline
    // ends its last line.
    let body = text.strip_suffix('\n').unwrap_or(text);
    let starts = body
        .rmatch_indices('\n')
        .map(|(at, _)| at + 1)
        .chain(std::iter::once(0));
    let mut start = text.len();
    for (n, from) in starts.take(keep).enumerate() {
        if n > 0 && text.len() - from > bytes {
            break;
        }
        start = from;
    }
    &text[start..]
}

/// A walk's events as its line lists them: `list`, then how many `more`
/// there were past [`MAX_EVENTS`], which were not kept.
pub fn events(list: &[String], more: usize) -> String {
    let mut out = list.join("; ");
    if more > 0 {
        out.push_str(&format!("; … {more} more"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tail_keeps_the_last_walks() {
        let text = "a 1\nb 22\nc 333\n";
        assert_eq!(tail(text, 10, 1000), text);
        assert_eq!(tail(text, 2, 1000), "b 22\nc 333\n");
        assert_eq!(tail(text, 1, 1000), "c 333\n");
        // And no more of them than fit in the bytes, the last one always.
        assert_eq!(tail(text, 10, 11), "b 22\nc 333\n");
        assert_eq!(tail(text, 10, 3), "c 333\n");
        assert_eq!(tail("", 10, 10), "");
    }

    #[test]
    fn a_long_walk_lists_its_first_events() {
        let list: Vec<String> = (0..3).map(|i| format!("e{i}")).collect();
        assert_eq!(events(&list, 0), "e0; e1; e2");
        assert_eq!(events(&list, 5), "e0; e1; e2; … 5 more");
    }

    #[test]
    fn the_log_stays_small() {
        let dir = std::env::temp_dir().join(format!("giverny-walk-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = path(&dir);
        let long = "x".repeat(1000);
        for i in 0..(MAX_BYTES / 1000 + 50) {
            append(&p, &format!("walk {i} {long}\nsecond line"));
        }
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.len() <= MAX_BYTES + 1100, "{}", text.len());
        assert!(text.lines().count() <= KEEP);
        let last = text.lines().last().unwrap();
        assert!(last.starts_with(&format!("walk {} ", MAX_BYTES / 1000 + 49)));
        assert!(last.ends_with(" second line"), "one line per walk");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
