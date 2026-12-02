//! Settings → about → "import from Giverny in WSL" (giverny#549).
//!
//! The Windows Giverny keeps its own `config.toml`, tabs and manager history
//! under `%APPDATA%\giverny`; a Linux Giverny in WSL keeps the same under
//! `~/.config/giverny`. Moving over should not mean starting again, so this
//! brings the Linux one's over, read through the distribution's share
//! (`\\wsl.localhost\<distro>\…`):
//!
//! * **settings** — its `config.toml`, less the options that belong to the
//!   install ([`settings::PER_INSTALL`], kept as they are here) and the keys
//!   this build does not know (dropped, since one would stop the file
//!   loading, giverny#130);
//! * **tabs** — its saved tabs, opened here as tabs of that distribution,
//!   in the same folders, under the same names and categories, with their
//!   conversations to resume and their last screen;
//! * **manager history** — its estimate history merged into this one's,
//!   and the names and agent ETAs this one does not have yet. Live feed
//!   files are not taken: they are the running sessions'.
//!
//! It says what it will bring before it does anything, never writes on the
//! WSL side, and running it again brings only what is new. What it decides
//! is plain data over files ([`plan`]); the app applies it ([`App::apply`]
//! for the tabs, which live in the running workspace).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crossbeam_channel::Receiver;
use giverny_claude::{agent_eta, manage_history, names, wsl};
use giverny_core::settings;
use giverny_core::state::{Paths, SaveState};
use giverny_core::tabs::{Tab, TabId, Workspace};

/// For testing: a unix directory inside the default distribution to import
/// from instead of each distribution's `~/.config/giverny`.
pub const DIR_ENV: &str = "GIVERNY_WSL_IMPORT_DIR";

/// Which WSL tabs have been brought in already, by distribution and their
/// id there, so a second import does not open them twice.
const RECORD: &str = "wsl-import.json";

/// A Linux Giverny's directory inside a distribution, as Windows reaches it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub distro: String,
    /// `\\wsl.localhost\<distro>\home\<user>\.config\giverny`.
    pub dir: PathBuf,
}

/// Every distribution holding a Linux Giverny's settings or tabs. Asks
/// `wsl.exe`, so off the UI thread. Empty off Windows.
pub fn find_sources() -> Vec<Source> {
    if let Some(dir) = std::env::var(DIR_ENV).ok().filter(|d| d.starts_with('/')) {
        return wsl::default_distro()
            .map(|distro| Source {
                dir: wsl::unc_path(&distro, &dir),
                distro,
            })
            .into_iter()
            .collect();
    }
    wsl::distros()
        .into_iter()
        .filter_map(|distro| {
            let home = wsl::home(&distro)?;
            let dir = wsl::unc_path(&distro, &format!("{home}/.config/giverny"));
            has_giverny(&dir).then_some(Source { distro, dir })
        })
        .collect()
}

fn has_giverny(dir: &Path) -> bool {
    dir.join("config.toml").is_file() || dir.join("state").join("tabs.json").is_file()
}

/// One saved Linux tab, made into a tab of the distribution.
#[derive(Debug, Clone)]
pub struct Incoming {
    /// Its id in the Linux Giverny.
    pub wsl_id: u64,
    pub category: IncomingCategory,
    pub tab: Tab,
    /// Its last screen, shown above the restored shell.
    pub snapshot: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IncomingCategory {
    pub name: String,
    pub color_index: usize,
    pub collapsed: bool,
    pub profile_dir: Option<PathBuf>,
}

/// A unix path as Windows opens it inside `distro`; anything else, as it is.
fn windows_side(distro: &str, path: &Path) -> PathBuf {
    match path.to_str().filter(|p| p.starts_with('/')) {
        Some(unix) => wsl::unc_path(distro, unix),
        None => path.to_path_buf(),
    }
}

/// A Linux Giverny's saved tabs as tabs of `distro`, in its rail order:
/// category by category, so the categories made for them come in the
/// order they had there.
///
/// The folder stays the unix one — a WSL tab's is ([`Tab::wsl_distro`]) —
/// and everything Giverny itself opens from Windows (the account, the
/// repository) is named by its share path, as a session's own would be.
/// A tab showing a background agent is left out, as a restart leaves it,
/// and a split row comes over as its terminals, one row each.
pub fn incoming(save: &SaveState, distro: &str) -> Vec<Incoming> {
    let ws = &save.workspace;
    ws.categories
        .iter()
        .flat_map(|cat| ws.tabs_in(cat.id).map(move |t| (cat, t)))
        .filter(|(_, t)| t.bg_job.is_none())
        .map(|(cat, t)| Incoming {
            wsl_id: t.id.0,
            category: IncomingCategory {
                name: cat.name.clone(),
                color_index: cat.color_index,
                collapsed: cat.collapsed,
                profile_dir: cat.profile_dir.as_deref().map(|p| windows_side(distro, p)),
            },
            tab: Tab {
                claude_config_dir: t
                    .claude_config_dir
                    .as_deref()
                    .map(|p| windows_side(distro, p)),
                git_repo: t.git_repo.as_deref().map(|p| windows_side(distro, p)),
                wsl_distro: Some(distro.to_string()),
                agent_session: t.agent_session.clone().map(|mut s| {
                    s.wsl_distro = Some(distro.to_string());
                    s
                }),
                bg_job: None,
                group: None,
                ..t.clone()
            },
            snapshot: None,
        })
        .collect()
}

/// The tabs of `all` not brought in already: not by an earlier import
/// (`done`, their WSL ids), and with no tab here holding their
/// conversation.
pub fn still_new<'a>(
    all: &'a [Incoming],
    ws: &Workspace,
    done: &BTreeSet<u64>,
) -> Vec<&'a Incoming> {
    let sessions: BTreeSet<&str> = ws
        .tabs
        .iter()
        .flat_map(|t| {
            t.claude_session
                .as_deref()
                .into_iter()
                .chain(t.agent_session.as_ref().map(|s| s.id.as_str()))
        })
        .collect();
    all.iter()
        .filter(|i| !done.contains(&i.wsl_id))
        .filter(|i| {
            let tab = &i.tab;
            let sid = tab
                .claude_session
                .as_deref()
                .or(tab.agent_session.as_ref().map(|s| s.id.as_str()));
            sid.is_none_or(|s| !sessions.contains(s))
        })
        .collect()
}

/// Put `tabs` into `ws`, each in the category of its name — made, as it
/// was there, when there is none — and say which tab each became. The
/// active tab stays as it is.
pub fn adopt(ws: &mut Workspace, tabs: &[&Incoming]) -> Vec<(u64, TabId)> {
    let mut out = Vec::new();
    for inc in tabs {
        let cat = match ws.categories.iter().find(|c| c.name == inc.category.name) {
            Some(c) => c.id,
            None => {
                let id = ws.add_category(&inc.category.name);
                if let Some(c) = ws.category_mut(id) {
                    c.color_index = inc.category.color_index;
                    c.collapsed = inc.category.collapsed;
                    c.profile_dir = inc.category.profile_dir.clone();
                }
                id
            }
        };
        out.push((inc.wsl_id, ws.adopt_tab(cat, inc.tab.clone())));
    }
    out
}

/// What an import will do, worked out before anything is written.
#[derive(Debug)]
pub struct Plan {
    pub source: Source,
    /// The new `config.toml`; `None` when the WSL side has none.
    pub config: Option<settings::Imported>,
    /// Why the WSL `config.toml` cannot be used, when it cannot.
    pub config_error: Option<String>,
    /// Every saved tab there (what is still new is decided as it is
    /// applied, against the tabs open then).
    pub tabs: Vec<Incoming>,
    /// How many of `tabs` are new as of the plan.
    pub new_tabs: usize,
    /// The merged history and how many lines it gains; `None` when there
    /// is nothing to add or nowhere to put it.
    pub history: Option<(PathBuf, String, usize)>,
    /// Names and agent ETAs this side does not have: `(from, to)`.
    pub files: Vec<(PathBuf, PathBuf)>,
    pub names: usize,
    pub etas: usize,
}

impl Plan {
    /// One line per part, for the screen to show before it is run.
    pub fn summary(&self) -> Vec<String> {
        let mut out = Vec::new();
        match (&self.config, &self.config_error) {
            (Some(c), _) => {
                let mut line = match c.changed.len() {
                    0 => "settings: already the same".to_string(),
                    n => format!(
                        "settings: {n} option{} change ({})",
                        s(n),
                        c.changed.join(", ")
                    ),
                };
                if !c.dropped.is_empty() {
                    line.push_str(&format!(
                        "; left out, unknown here: {}",
                        c.dropped.join(", ")
                    ));
                }
                out.push(line);
                out.push(format!(
                    "  kept as this install has them: {}",
                    settings::PER_INSTALL.join(", ")
                ));
            }
            (None, Some(err)) => out.push(format!("settings: not brought over: {err}")),
            (None, None) => out.push("settings: none there".into()),
        }
        let cats: BTreeSet<&str> = self.tabs.iter().map(|t| t.category.name.as_str()).collect();
        out.push(match self.new_tabs {
            0 if self.tabs.is_empty() => "tabs: none saved there".into(),
            0 => format!("tabs: all {} here already", self.tabs.len()),
            n => format!(
                "tabs: {n} of {} open here as {} tabs, in {} categor{}",
                self.tabs.len(),
                self.source.distro,
                cats.len(),
                if cats.len() == 1 { "y" } else { "ies" }
            ),
        });
        let lines = self.history.as_ref().map_or(0, |h| h.2);
        out.push(if lines + self.names + self.etas == 0 {
            "manager history: nothing new".into()
        } else {
            format!(
                "manager history: {lines} estimate line{}, {} name{}, {} agent ETA file{} new",
                s(lines),
                self.names,
                s(self.names),
                self.etas,
                s(self.etas)
            )
        });
        out
    }
}

fn s(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// What this side has, as the plan needs it.
pub struct Here {
    pub paths: Paths,
    pub feed_dir: PathBuf,
    pub ws: Workspace,
}

/// Work out what importing from `source` would bring. Reads the WSL side
/// and this side's files; writes nothing.
pub fn plan(source: Source, here: &Here) -> Plan {
    let base = &source.dir;
    let (config, config_error) = match std::fs::read_to_string(base.join("config.toml")) {
        Ok(theirs) => {
            let ours =
                std::fs::read_to_string(giverny_core::config::config_path(here.paths.base())).ok();
            match settings::import(&theirs, ours.as_deref()) {
                Ok(c) => (Some(c), None),
                Err(e) => (None, Some(e)),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, None),
        Err(e) => (None, Some(e.to_string())),
    };

    // Read as it is: `state::load` sets a file it cannot read aside, and
    // nothing here may change the WSL side.
    let saved = std::fs::read(base.join("state").join("tabs.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<SaveState>(&b).ok());
    let mut tabs = saved
        .map(|mut s| {
            s.workspace.normalize();
            incoming(&s, &source.distro)
        })
        .unwrap_or_default();
    let done = read_record(&here.paths, &source.distro);
    let new_tabs = still_new(&tabs, &here.ws, &done).len();
    for t in &mut tabs {
        let snap = base
            .join("state")
            .join("snapshots")
            .join(format!("{}.ansi", t.wsl_id));
        t.snapshot = std::fs::metadata(&snap)
            .ok()
            .filter(|m| m.len() <= 8 * 1024 * 1024)
            .and_then(|_| std::fs::read_to_string(&snap).ok())
            .filter(|s| !s.is_empty());
    }

    let feeds = base.join("feeds");
    let history = std::fs::read_to_string(feeds.join(manage_history::FILE))
        .ok()
        .and_then(|theirs| {
            let to = manage_history::path(&here.feed_dir)?;
            let ours = std::fs::read_to_string(&to).unwrap_or_default();
            let (text, added) = manage_history::merge(&ours, &theirs);
            (added > 0).then_some((to, text, added))
        });
    let names = missing_files(&feeds.join(names::DIR), &here.feed_dir.join(names::DIR));
    let etas = missing_files(
        &feeds.join(agent_eta::DIR),
        &here.feed_dir.join(agent_eta::DIR),
    );
    Plan {
        source,
        config,
        config_error,
        tabs,
        new_tabs,
        history,
        names: names.len(),
        etas: etas.len(),
        files: names.into_iter().chain(etas).collect(),
    }
}

/// The `*.json` files in `from` that `to` does not have, as `(from, to)`
/// pairs. What is here already is this side's, and stays.
pub fn missing_files(from: &Path, to: &Path) -> Vec<(PathBuf, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(from) else {
        return Vec::new();
    };
    let mut out: Vec<(PathBuf, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            name.ends_with(".json").then_some(name)
        })
        .filter(|name| !to.join(name).exists())
        .map(|name| (from.join(&name), to.join(&name)))
        .collect();
    out.sort();
    out
}

fn record_path(paths: &Paths) -> PathBuf {
    paths.base().join("state").join(RECORD)
}

fn read_record_all(paths: &Paths) -> BTreeMap<String, BTreeSet<u64>> {
    std::fs::read(record_path(paths))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn read_record(paths: &Paths, distro: &str) -> BTreeSet<u64> {
    read_record_all(paths).remove(distro).unwrap_or_default()
}

pub fn note_imported(paths: &Paths, distro: &str, ids: impl IntoIterator<Item = u64>) {
    let mut all = read_record_all(paths);
    all.entry(distro.to_string()).or_default().extend(ids);
    if let Ok(json) = serde_json::to_vec_pretty(&all) {
        let _ = write_atomic(&record_path(paths), &json);
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".import-tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// Write the settings and the manager history of `plan`: everything but
/// the tabs, which go into the running workspace. The config this replaces
/// is kept beside it as `config.toml.before-import`. Says what it did.
pub fn write_files(plan: &Plan, paths: &Paths) -> Vec<String> {
    let mut done = Vec::new();
    if let Some(c) = &plan.config {
        let path = giverny_core::config::config_path(paths.base());
        let before = std::fs::read_to_string(&path).ok();
        if before.as_deref() != Some(c.text.as_str()) {
            if let Some(before) = &before {
                let _ = std::fs::write(path.with_extension("toml.before-import"), before);
            }
            match write_atomic(&path, c.text.as_bytes()) {
                Ok(()) => done.push(format!("settings: {} changed", c.changed.len())),
                Err(e) => done.push(format!("settings: not written: {e}")),
            }
        }
    }
    if let Some((to, text, added)) = &plan.history {
        // Merged again at the last moment: a manager may have landed a
        // task since the plan was made.
        let ours = std::fs::read_to_string(to).unwrap_or_default();
        let theirs = text;
        let (text, _) = manage_history::merge(&ours, theirs);
        match write_atomic(to, text.as_bytes()) {
            Ok(()) => done.push(format!("history: {added} lines added")),
            Err(e) => done.push(format!("history: not written: {e}")),
        }
    }
    let mut copied = 0;
    for (from, to) in &plan.files {
        if to.exists() {
            continue;
        }
        if let Some(dir) = to.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if std::fs::copy(from, to).is_ok() {
            copied += 1;
        }
    }
    if copied > 0 {
        done.push(format!("names and agent ETAs: {copied} files"));
    }
    done
}

/// The import as the settings screen drives it: the scan for sources,
/// the plan being worked out, and what the last one did.
#[derive(Default)]
pub struct Importer {
    /// Where a Linux Giverny was found; `None` until the scan is back.
    pub sources: Option<Vec<Source>>,
    scan: Option<Receiver<Vec<Source>>>,
    planning: Option<Receiver<Plan>>,
    /// The plan on screen, waiting for a yes.
    pub plan: Option<Plan>,
    /// What the last import did, or why it could not.
    pub status: Vec<String>,
}

impl Importer {
    /// Look for a Linux Giverny once, off the UI thread. Only on Windows:
    /// elsewhere there is no WSL to import from.
    pub fn scan(&mut self, ctx: &eframe::egui::Context) {
        if !cfg!(windows) || self.sources.is_some() || self.scan.is_some() {
            return;
        }
        let (tx, rx) = crossbeam_channel::bounded(1);
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("wsl-import-scan".into())
            .spawn(move || {
                let _ = tx.send(find_sources());
                ctx.request_repaint();
            });
        if spawned.is_ok() {
            self.scan = Some(rx);
        } else {
            self.sources = Some(Vec::new());
        }
    }

    /// Take what the background threads have finished.
    pub fn poll(&mut self) {
        if let Some(found) = self.scan.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.sources = Some(found);
            self.scan = None;
        }
        if let Some(plan) = self.planning.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.plan = Some(plan);
            self.planning = None;
        }
    }

    pub fn planning(&self) -> bool {
        self.planning.is_some()
    }

    /// Work out what importing from `source` would bring, off the UI thread.
    pub fn ask(&mut self, source: Source, here: Here, ctx: &eframe::egui::Context) {
        if self.planning.is_some() {
            return;
        }
        self.plan = None;
        self.status.clear();
        let (tx, rx) = crossbeam_channel::bounded(1);
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("wsl-import-plan".into())
            .spawn(move || {
                let _ = tx.send(plan(source, &here));
                ctx.request_repaint();
            });
        match spawned {
            Ok(_) => self.planning = Some(rx),
            Err(e) => self.status = vec![format!("could not start: {e}")],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use giverny_core::agent::{AgentKind, AgentSession};

    fn linux_save() -> SaveState {
        let mut ws = Workspace::default();
        let main = ws.categories[0].id;
        let work = ws.add_category("work");
        ws.category_mut(work).unwrap().color_index = 7;
        ws.category_mut(work).unwrap().profile_dir = Some("/home/me/.claude-work".into());
        let a = ws.add_tab(main);
        let t = ws.tab_mut(a).unwrap();
        t.cwd = Some("/home/me/proj".into());
        t.claude_session = Some("6c547cd3-597b-4a96-8622-92cb0ec1fc6f".into());
        t.claude_config_dir = Some("/home/me/.claude".into());
        t.git_repo = Some("/home/me/proj".into());
        t.custom_title = Some("the project".into());
        let b = ws.add_tab(work);
        ws.tab_mut(b).unwrap().cwd = Some("/home/me/other".into());
        ws.tab_mut(b).unwrap().agent_session = Some(AgentSession {
            provider: AgentKind::Codex,
            id: "codex-1".into(),
            home: "/home/me/.codex".into(),
            cwd: "/home/me/other".into(),
            wsl_distro: None,
        });
        let c = ws.add_tab(work);
        ws.tab_mut(c).unwrap().bg_job = Some("abc123".into());
        // Folded away after its tabs were made, which open it.
        ws.category_mut(work).unwrap().collapsed = true;
        SaveState {
            version: 1,
            boot_id: String::new(),
            clean_shutdown: true,
            workspace: ws,
            font_size: 13.0,
            layout: Default::default(),
            windows: Vec::new(),
        }
    }

    /// A Linux tab is a WSL tab of the distribution: the unix folder kept,
    /// the account and repository named as Windows opens them.
    #[test]
    fn a_linux_tab_comes_over_as_a_tab_of_the_distribution() {
        let mut save = linux_save();
        // Rail order is the categories' order, whatever order the tabs
        // were made in.
        save.workspace.categories.reverse();
        let got = incoming(&save, "Ubuntu");
        assert_eq!(got.len(), 2, "the background agent's tab stays behind");
        assert_eq!(got[0].category.name, "work");
        let got: Vec<Incoming> = got.into_iter().rev().collect();
        let a = &got[0];
        assert_eq!(a.category.name, "main");
        assert_eq!(a.tab.wsl_distro.as_deref(), Some("Ubuntu"));
        assert_eq!(a.tab.cwd.as_deref(), Some(Path::new("/home/me/proj")));
        assert_eq!(a.tab.custom_title.as_deref(), Some("the project"));
        assert_eq!(
            a.tab.claude_session.as_deref(),
            Some("6c547cd3-597b-4a96-8622-92cb0ec1fc6f")
        );
        assert_eq!(
            a.tab.claude_config_dir.as_deref(),
            Some(Path::new(r"\\wsl.localhost\Ubuntu\home\me\.claude"))
        );
        assert_eq!(
            a.tab.git_repo.as_deref(),
            Some(Path::new(r"\\wsl.localhost\Ubuntu\home\me\proj"))
        );
        let b = &got[1];
        assert_eq!(b.category.name, "work");
        assert_eq!(b.category.color_index, 7);
        assert!(b.category.collapsed);
        assert_eq!(
            b.category.profile_dir.as_deref(),
            Some(Path::new(r"\\wsl.localhost\Ubuntu\home\me\.claude-work"))
        );
        let s = b.tab.agent_session.as_ref().unwrap();
        assert_eq!(s.wsl_distro.as_deref(), Some("Ubuntu"));
        assert_eq!(s.home, Path::new("/home/me/.codex"));
    }

    /// Twice is once: what came over, or holds a conversation open here,
    /// does not come again; categories are found by name.
    #[test]
    fn importing_tabs_again_brings_nothing_twice() {
        let all = incoming(&linux_save(), "Ubuntu");
        let mut ws = Workspace::default();
        let mine = ws.add_tab(ws.categories[0].id);
        let fresh = still_new(&all, &ws, &BTreeSet::new());
        assert_eq!(fresh.len(), 2);
        let made = adopt(&mut ws, &fresh);
        assert_eq!(made.len(), 2);
        assert_eq!(ws.active, Some(mine), "the tab in use stays in use");
        assert_eq!(ws.categories.len(), 2, "main found, work made");
        let work = ws.categories.iter().find(|c| c.name == "work").unwrap();
        assert_eq!(work.color_index, 7);
        assert!(work.collapsed);
        let done: BTreeSet<u64> = made.iter().map(|(w, _)| *w).collect();
        assert!(still_new(&all, &ws, &done).is_empty());
        // Even unrecorded, a conversation open here is not opened again.
        let again = still_new(&all, &ws, &BTreeSet::new());
        assert!(again.is_empty(), "{again:?}");
    }

    #[test]
    fn only_names_and_etas_this_side_lacks_are_copied() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        let to = dir.path().join("to");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        for f in ["a.json", "b.json", "c.json.123.tmp"] {
            std::fs::write(from.join(f), "{}").unwrap();
        }
        std::fs::write(to.join("b.json"), "{\"mine\":1}").unwrap();
        let got = missing_files(&from, &to);
        assert_eq!(got, vec![(from.join("a.json"), to.join("a.json"))]);
        assert!(missing_files(&dir.path().join("none"), &to).is_empty());
    }

    /// The whole of it against a Linux Giverny's folder on disk: what the
    /// plan says, what writing it does, and that a second run adds nothing
    /// and the source is untouched.
    #[test]
    fn a_plan_written_twice_lands_once_and_leaves_the_source_alone() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("wsl");
        let here = dir.path().join("win");
        let feeds = src.join("feeds");
        std::fs::create_dir_all(feeds.join("names")).unwrap();
        std::fs::create_dir_all(feeds.join("agent-etas")).unwrap();
        std::fs::create_dir_all(src.join("state").join("snapshots")).unwrap();
        std::fs::write(
            src.join("config.toml"),
            "[theme]\nname = \"ink\"\n[behavior]\nprefer_x11 = true\nnew_thing = 1\n",
        )
        .unwrap();
        let save = linux_save();
        let first = save.workspace.tabs[0].id.0;
        std::fs::write(
            src.join("state").join("tabs.json"),
            serde_json::to_vec(&save).unwrap(),
        )
        .unwrap();
        std::fs::write(
            src.join("state")
                .join("snapshots")
                .join(format!("{first}.ansi")),
            "$ ls\r\n",
        )
        .unwrap();
        std::fs::write(
            feeds.join("history.jsonl"),
            r#"{"key":"g#1","session":"s","started":"2026-10-01T10:00:00Z","ended":"2026-10-01T11:00:00Z","wall_s":60,"work_s":60}"#,
        )
        .unwrap();
        std::fs::write(feeds.join("names").join("s.json"), "{}").unwrap();
        std::fs::write(feeds.join("agent-etas").join("s.json"), "{}").unwrap();
        std::fs::write(feeds.join("s.json"), "{\"live\":true}").unwrap();
        let before = snapshot_dir(&src);

        let paths = Paths::at(&here);
        let feed_dir = here.join("feeds");
        let source = Source {
            distro: "Ubuntu".into(),
            dir: src.clone(),
        };
        let mut ws = Workspace::default();
        let p = plan(
            source.clone(),
            &Here {
                paths: paths.clone(),
                feed_dir: feed_dir.clone(),
                ws: ws.clone(),
            },
        );
        assert_eq!(p.new_tabs, 2);
        assert_eq!((p.names, p.etas), (1, 1));
        assert_eq!(p.history.as_ref().map(|h| h.2), Some(1));
        let c = p.config.as_ref().unwrap();
        assert!(c.dropped.iter().any(|k| k == "behavior.new_thing"));
        assert!(
            p.tabs
                .iter()
                .any(|t| t.snapshot.as_deref() == Some("$ ls\r\n"))
        );
        assert_eq!(p.summary().len(), 4, "{:?}", p.summary());

        let wrote = write_files(&p, &paths);
        assert_eq!(wrote.len(), 3, "{wrote:?}");
        let fresh = still_new(&p.tabs, &ws, &BTreeSet::new());
        let made = adopt(&mut ws, &fresh);
        note_imported(&paths, "Ubuntu", made.iter().map(|(w, _)| *w));
        let cfg = giverny_core::config::load(&here);
        assert_eq!(cfg.theme.name, "ink");
        assert!(!cfg.behavior.prefer_x11);
        assert!(feed_dir.join("names").join("s.json").is_file());
        assert!(!feed_dir.join("s.json").exists(), "live feeds stay behind");
        let history = std::fs::read_to_string(feed_dir.join("history.jsonl")).unwrap();
        assert_eq!(history.lines().count(), 1);

        let again = plan(
            source,
            &Here {
                paths: paths.clone(),
                feed_dir: feed_dir.clone(),
                ws: ws.clone(),
            },
        );
        assert_eq!(again.new_tabs, 0);
        assert!(again.history.is_none() && again.files.is_empty());
        assert!(again.config.as_ref().unwrap().changed.is_empty());
        assert!(write_files(&again, &paths).is_empty());
        assert_eq!(snapshot_dir(&src), before, "the WSL side is never written");
    }

    fn snapshot_dir(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    out.push((p.clone(), std::fs::read(&p).unwrap()));
                }
            }
        }
        out.sort();
        out
    }
}
