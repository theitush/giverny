//! What a `giverny manage run` command held over its life (giverny#590):
//! recorded, and read by nothing yet.
//!
//! **Why.** Admission counts a command at its kind's p90 peak until it ends
//! ([`crate::resources::Capacity::counted_mb`]). Whether one that has run a
//! while could count at its real use plus a margin depends on how late
//! commands grow, and until now only their peaks were kept. This keeps the
//! curve, so such a rule can be replayed on real runs before it is trusted.
//!
//! **What.** One line a run in `<ledger dir>/run-use.jsonl` ([`Record`]),
//! written when the command ends, for runs in a systemd scope that lasted
//! [`MIN_MS`]. Every [`EVERY`] the scope's cgroup and the slice's are read
//! for what they hold ([`MemSplit::held`]: page cache left out), the figure
//! admission compares with. A run's lines up with its neighbours' by
//! `started_ms` and `step_s`, so a replay can add up who ran together.
//!
//! **Small and bounded.** Each point is the *highest* reading of its
//! `step_s` seconds; past [`MAX_POINTS`] points neighbours are merged and
//! the step doubles, so a spike seen is never averaged away and a run of any
//! length is a few KiB. At [`MAX_BYTES`] the file becomes `run-use.1.jsonl`,
//! replacing the one before.
//!
//! **Not covered:** a run without a scope (macOS, Windows), a spike shorter
//! than [`EVERY`] (`peak_mb`, the kernel's own, page cache included, bounds
//! it), and a run whose `run` was SIGKILLed or lost with the machine.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::manage::Lock;
use crate::resources::MemSplit;
use crate::run_live;

/// How often a running command is read; the first `step_s`.
pub const EVERY: Duration = Duration::from_secs(5);
/// The most points kept of one run.
pub const MAX_POINTS: usize = 240;
/// A run shorter than this is not recorded: no rule about commands that
/// have run a while would ever reach it.
pub const MIN_MS: u64 = 60_000;
/// The file is set aside once it is this big: months of runs.
pub const MAX_BYTES: u64 = 4 * 1024 * 1024;

/// The highest use in each `step` of a run's life, MiB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Curve {
    /// The span of one point.
    pub step: Duration,
    /// What the command's scope held.
    pub held_mb: Vec<u64>,
    /// What the whole slice held, at the same times.
    pub slice_mb: Vec<u64>,
}

impl Curve {
    pub fn new(step: Duration) -> Curve {
        Curve {
            step: step.max(Duration::from_millis(1)),
            held_mb: Vec::new(),
            slice_mb: Vec::new(),
        }
    }

    /// A reading `at` this long into the run. Steps no reading fell in
    /// (the machine was busy) take the one before them.
    pub fn add(&mut self, at: Duration, held_mb: u64, slice_mb: u64) {
        let index = |step: Duration| (at.as_millis() / step.as_millis()) as usize;
        while index(self.step) >= MAX_POINTS {
            self.step *= 2;
            for v in [&mut self.held_mb, &mut self.slice_mb] {
                *v = v
                    .chunks(2)
                    .map(|c| c.iter().copied().max().unwrap_or(0))
                    .collect();
            }
        }
        let i = index(self.step);
        for (v, mb) in [(&mut self.held_mb, held_mb), (&mut self.slice_mb, slice_mb)] {
            if v.len() <= i {
                let fill = v.last().copied().unwrap_or(mb);
                v.resize(i, fill);
                v.push(mb);
            } else {
                v[i] = v[i].max(mb);
            }
        }
    }
}

/// Reads a run's scope until it is finished, on a thread of its own.
pub struct Sampler {
    stop: Sender<()>,
    handle: JoinHandle<Curve>,
}

impl Sampler {
    /// `stats` is where the scope's shim names its cgroup as it starts.
    pub fn start(stats: PathBuf, every: Duration) -> Sampler {
        let (stop, rx) = channel::<()>();
        let handle = std::thread::spawn(move || {
            let t0 = Instant::now();
            let mut curve = Curve::new(every);
            // Kept once found: the shim writes the file anew at the end.
            let mut scope: Option<PathBuf> = None;
            while let Err(RecvTimeoutError::Timeout) = rx.recv_timeout(every) {
                if scope.is_none() {
                    scope = std::fs::read_to_string(&stats)
                        .ok()
                        .and_then(|t| run_live::cgroup_of(&t));
                }
                let Some(dir) = &scope else { continue };
                if let Some(own) = MemSplit::read(dir) {
                    let slice = dir.parent().and_then(MemSplit::read);
                    curve.add(
                        t0.elapsed(),
                        own.held_mb(),
                        slice.map_or(0, |s| s.held_mb()),
                    );
                }
            }
            curve
        });
        Sampler { stop, handle }
    }

    /// The run ended: its curve, `None` when nothing was read.
    pub fn finish(self) -> Option<Curve> {
        drop(self.stop);
        self.handle.join().ok().filter(|c| !c.held_mb.is_empty())
    }
}

/// One run, a line of the file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    pub session: String,
    /// With `session`, the key of its line in `history.jsonl`.
    pub task: String,
    pub repo: Option<String>,
    pub cmd: String,
    pub started_ms: u64,
    pub wall_s: u64,
    pub exit: i32,
    pub oom_kills: u64,
    /// The lease's RAM.
    pub ram_mb: u64,
    /// What admission counted it at as it started.
    pub counted_mb: u64,
    /// The scope's `memory.peak`, page cache included.
    pub peak_mb: Option<u64>,
    pub step_s: u64,
    pub held_mb: Vec<u64>,
    pub slice_mb: Vec<u64>,
}

/// `<ledger dir>/run-use.jsonl`.
pub fn path(ledger: &Path) -> PathBuf {
    ledger.with_file_name("run-use.jsonl")
}

/// Append `rec`, setting a file of `max` bytes or more aside first. With
/// the lock not to be had, the line still goes in and the file stays.
pub fn append(file: &Path, rec: &Record, max: u64) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(rec)?;
    line.push(b'\n');
    if std::fs::metadata(file).is_ok_and(|m| m.len() >= max)
        && let Ok(_lock) = Lock::take(file)
        // Again under the lock: another run may just have done it.
        && std::fs::metadata(file).is_ok_and(|m| m.len() >= max)
    {
        std::fs::rename(file, file.with_extension("1.jsonl"))?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)?
        .write_all(&line)
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("giverny-run-use-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_long_run_keeps_its_spikes_in_a_bounded_curve() {
        let mut c = Curve::new(EVERY);
        // Eight hours, 1G but for one reading of 7G four hours in.
        for i in 1..=(8 * 3600 / 5) {
            let mb = if i == 4 * 3600 / 5 { 7000 } else { 1000 };
            c.add(EVERY * i, mb, mb + 500);
        }
        assert!(c.held_mb.len() <= MAX_POINTS && c.held_mb.len() > MAX_POINTS / 2);
        assert_eq!(c.held_mb.len(), c.slice_mb.len());
        assert_eq!(c.step, EVERY * 32);
        let at = (4 * 3600 / c.step.as_secs()) as usize;
        assert_eq!(c.held_mb[at], 7000, "still at its own time");
        assert_eq!(c.held_mb.iter().filter(|m| **m > 1000).count(), 1);
        assert_eq!(c.slice_mb[at], 7500);
    }

    #[test]
    fn a_missed_step_takes_the_reading_before_it() {
        let mut c = Curve::new(EVERY);
        c.add(S * 5, 10, 20);
        c.add(S * 7, 8, 21);
        c.add(S * 21, 30, 40);
        assert_eq!(c.held_mb, [10, 10, 10, 10, 30]);
        assert_eq!(c.slice_mb, [20, 21, 21, 21, 40]);
    }

    #[test]
    fn a_sampler_reads_the_scope_the_shim_names_and_its_slice() {
        let dir = tmp("sampler");
        let scope = dir.join("slice/run.scope");
        std::fs::create_dir_all(&scope).unwrap();
        let mb = 1024 * 1024;
        let cg = |d: &Path, anon: u64| {
            std::fs::write(d.join("memory.current"), format!("{}\n", 900 * mb)).unwrap();
            std::fs::write(
                d.join("memory.stat"),
                format!("anon {}\nfile {}\nkernel 0\n", anon * mb, 500 * mb),
            )
            .unwrap();
        };
        cg(&scope, 100);
        cg(scope.parent().unwrap(), 300);
        let stats = dir.join("1-0.stats");
        std::fs::write(&stats, format!("started\ncgroup {}\n", scope.display())).unwrap();
        let s = Sampler::start(stats, Duration::from_millis(20));
        std::thread::sleep(Duration::from_millis(400));
        let c = s.finish().unwrap();
        assert!(c.held_mb.iter().all(|m| *m == 100), "no page cache: {c:?}");
        assert!(c.slice_mb.iter().all(|m| *m == 300), "{c:?}");
        // A run whose scope never came has no curve.
        let s = Sampler::start(dir.join("none"), Duration::from_millis(5));
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(s.finish(), None);
    }

    #[test]
    fn a_full_file_is_set_aside_and_the_one_before_it_goes() {
        let dir = tmp("rotate");
        let file = path(&dir.join("ledger.json"));
        let old = dir.join("run-use.1.jsonl");
        let rec = |task: &str| Record {
            task: task.into(),
            held_mb: vec![1, 2],
            ..Record::default()
        };
        let tasks = |f: &Path| -> Vec<String> {
            std::fs::read_to_string(f)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str::<Record>(l).unwrap().task)
                .collect()
        };
        append(&file, &rec("a"), 10_000).unwrap();
        append(&file, &rec("b"), 10_000).unwrap();
        assert_eq!(tasks(&file), ["a", "b"]);
        append(&file, &rec("c"), 10).unwrap();
        assert_eq!(
            (tasks(&file), tasks(&old)),
            (vec!["c".into()], vec!["a".into(), "b".into()])
        );
        append(&file, &rec("d"), 10).unwrap();
        assert_eq!(
            (tasks(&file), tasks(&old)),
            (vec!["d".into()], vec!["c".into()])
        );
    }
}
