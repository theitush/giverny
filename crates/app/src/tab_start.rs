//! A restored tab's first start, off the UI thread (giverny#552).
//!
//! On Windows, deciding how a tab opens asks WSL things — which distribution
//! is the default, whether the folder the tab was in is still there across
//! `\\wsl.localhost` — and resuming its conversation first makes sure nothing
//! else runs it, which a fresh look does by reading every account's
//! `sessions/` file by file across that share: 602 files, 5.6–6.3 s, on the
//! machine it was measured on. Done on the UI thread, a click on a tab that
//! had not started froze the whole window for that long.
//!
//! So the click shows the tab's saved scrollback under "starting…" at once,
//! and a helper thread does the asking: first how the shell opens
//! ([`crate::prepare_spawn`]), which the UI thread then starts, then the
//! resume plan, which it then types. Whether the conversation runs elsewhere
//! comes from the app's own background scan where it has one: a conversation
//! that scan says is not running is taken at its word, and one it says is
//! running is looked at again, since a tab stopped a moment ago may still be
//! in it.
//!
//! Only on Windows: elsewhere both are local reads that take no time, and a
//! tab starts on its click as it always has.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Instant;

use crossbeam_channel::{Receiver, TryRecvError};

use crate::walk;
use crate::{Prepared, ResumePlan, SpawnAsk};
use giverny_core::tabs::TabId;

/// What the helper thread sends back, in this order.
pub enum Msg {
    /// The shell is decided: start it.
    Ready(Prepared),
    /// The conversation's resume plan, for the conversation it names; `None`
    /// when there was nothing to plan.
    Resume(Option<(String, ResumePlan)>),
}

/// What resuming a tab's conversation needs to be planned elsewhere.
pub struct ResumeAsk {
    pub sid: String,
    pub tab_cwd: Option<PathBuf>,
    pub preferred: Option<PathBuf>,
    pub all_dirs: Vec<PathBuf>,
    /// The background scan's running conversations, when it has scanned.
    pub live: Option<HashSet<String>>,
}

impl ResumeAsk {
    fn plan(self) -> (String, ResumePlan) {
        let plan = crate::resume_plan_with(
            &self.sid,
            self.tab_cwd.as_deref(),
            self.preferred.as_deref(),
            &self.all_dirs,
            || {
                is_live(self.live.as_ref(), &self.sid, || {
                    giverny_claude::registry::session_is_live(self.all_dirs.clone(), &self.sid)
                })
            },
        );
        (self.sid, plan)
    }
}

/// Is `sid` running somewhere? `known` is the last background scan's answer,
/// when there is one: its "no" stands, its "yes" (or no scan yet) is asked
/// again with `fresh`.
pub fn is_live(known: Option<&HashSet<String>>, sid: &str, fresh: impl FnOnce() -> bool) -> bool {
    match known {
        Some(ids) if !ids.contains(sid) => false,
        _ => fresh(),
    }
}

/// One tab on its way.
pub struct Starting {
    /// Its saved scrollback, shown until the shell is up.
    pub preview: walk::Preview,
    /// The same scrollback, for the terminal to open with.
    preseed: Option<String>,
    rx: Receiver<Msg>,
    since: Instant,
}

/// What the UI thread does next for a starting tab.
pub enum Next {
    /// Nothing has come yet.
    Wait,
    /// Start the shell, with this scrollback.
    Spawn(Prepared, Option<String>),
    /// Queue the resume, with the plan when there is one.
    Resume(Option<(String, ResumePlan)>),
    /// The helper thread is gone without a word: before the shell was
    /// decided (`true`) or after.
    Lost(bool),
}

impl Starting {
    /// Ask on a helper thread: the shell, then the resume plan. Repaints
    /// `ctx` as each arrives.
    pub fn begin(
        ctx: &egui::Context,
        tab: TabId,
        dump: Option<&str>,
        preseed: Option<String>,
        ask: SpawnAsk,
        resume: Option<ResumeAsk>,
    ) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("giverny tab {} start", tab.0))
            .spawn(move || {
                let at = Instant::now();
                let prepared = crate::prepare_spawn(ask);
                tracing::info!("tab {tab:?}: shell decided in {:?}", at.elapsed());
                let _ = tx.send(Msg::Ready(prepared));
                ctx.request_repaint();
                let at = Instant::now();
                let plan = resume.map(ResumeAsk::plan);
                if plan.is_some() {
                    tracing::info!("tab {tab:?}: resume planned in {:?}", at.elapsed());
                }
                let _ = tx.send(Msg::Resume(plan));
                ctx.request_repaint();
            });
        if let Err(err) = spawned {
            tracing::error!("tab {tab:?}: no thread to start it on: {err}");
        }
        Self {
            preview: walk::Preview::new(tab, dump),
            preseed,
            rx,
            since: Instant::now(),
        }
    }

    /// What has arrived, one message at a time.
    pub fn next(&mut self, spawned: bool) -> Next {
        match self.rx.try_recv() {
            Ok(Msg::Ready(prepared)) => {
                tracing::info!(
                    "tab {:?}: starting its shell, {:?} after the click",
                    self.preview.tab,
                    self.since.elapsed()
                );
                Next::Spawn(prepared, self.preseed.take())
            }
            Ok(Msg::Resume(plan)) => Next::Resume(plan),
            Err(TryRecvError::Empty) => Next::Wait,
            Err(TryRecvError::Disconnected) => Next::Lost(!spawned),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn a_scan_that_saw_it_stopped_is_taken_at_its_word() {
        let known: HashSet<String> = ["other".to_string()].into();
        let asked = Cell::new(false);
        assert!(!is_live(Some(&known), "mine", || {
            asked.set(true);
            true
        }));
        assert!(!asked.get(), "no fresh scan for a conversation not running");
    }

    #[test]
    fn a_scan_that_saw_it_running_is_checked_again() {
        // A tab stopped a moment ago may still be in the last scan.
        let known: HashSet<String> = ["mine".to_string()].into();
        assert!(!is_live(Some(&known), "mine", || false));
        assert!(is_live(Some(&known), "mine", || true));
    }

    /// What a click on a restored tab gets at once, and then in order: its
    /// saved scrollback under "starting…", the shell decided with the
    /// scrollback to open with, then the resume (none here).
    #[test]
    fn a_start_shows_the_scrollback_then_hands_over_the_shell() {
        let dir = std::env::temp_dir().join(format!("giverny-552-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ask = SpawnAsk {
            cwd: Some(dir.clone()),
            profile_dir: None,
            category: None,
            saved_in: None,
            tab_in: None,
            cfg: giverny_core::config::Config::default(),
            paths: giverny_core::state::Paths::at(&dir),
        };
        let ctx = egui::Context::default();
        let mut starting = Starting::begin(
            &ctx,
            TabId(7),
            Some("$ make\nok\n"),
            Some("seed".into()),
            ask,
            None,
        );
        assert_eq!(starting.preview.tab, TabId(7));
        assert_eq!(starting.preview.lines(), ["$ make", "ok"]);

        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        let mut next = || loop {
            match starting.next(false) {
                Next::Wait if Instant::now() < deadline => std::thread::yield_now(),
                other => return other,
            }
        };
        match next() {
            Next::Spawn(prepared, preseed) => {
                assert_eq!(prepared.cwd, dir);
                assert_eq!(preseed.as_deref(), Some("seed"));
                assert!(!prepared.shape.in_wsl);
            }
            _ => panic!("the shell comes first"),
        }
        assert!(matches!(next(), Next::Resume(None)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_scan_yet_means_a_fresh_one() {
        assert!(is_live(None, "mine", || true));
        assert!(!is_live(None, "mine", || false));
    }
}
