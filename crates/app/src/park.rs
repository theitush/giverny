//! Parked tabs: Claude or Codex tabs with no agent running behind them.
//!
//! An idle agent holds a few hundred MB for as long as its tab is open, and
//! people keep tabs open to come back to. A parked tab gives that memory
//! back: its terminal is closed (the conversation is on disk, and resumes
//! from there exactly as it does after a restart), and what the tab shows in
//! the meantime is the last screen its agent drew, grayed, with a button to
//! resume it and one to start a new session instead. Every agent tab starts parked after a restart.
//!
//! Parking closes the terminal rather than typing `/exit` into it: an unsent
//! draft in the prompt would take the `/exit` as more text and send it as a
//! message. A closed terminal is what quitting Giverny has always done to
//! every agent, and both Claude Code and Codex keep the conversation whole
//! through it.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use egui::{Align2, Color32, FontId, Rect, Sense, Stroke, StrokeKind, UiBuilder, Vec2};
use giverny_core::agent::AgentState;
use giverny_core::tabs::TabId;
use giverny_term::frozen::{FrozenView, Saved};
use giverny_term::render::opacity::see_through;
use giverny_term::widget::RenderShared;

use crate::chrome::Chrome;

/// Height of the bar under a parked tab's screen.
const BAR_H: f32 = 60.0;

/// The resume and new-session buttons: a centred pair of icons in thin
/// outlines with nothing behind them, so the bar's own see-through shows in
/// them and a window of parked tabs is not a wall of colour.
const BUTTON: Vec2 = Vec2::new(44.0, 32.0);
/// Between the two.
const BUTTON_GAP: f32 = 8.0;
/// The pair, as the bar places it.
const BUTTONS: Vec2 = Vec2::new(2.0 * BUTTON.x + BUTTON_GAP, BUTTON.y);

/// How long a resuming tab keeps its preview up at most: past it, whatever
/// the terminal shows is the better answer.
const RESUME_COVER_MAX: Duration = Duration::from_secs(12);
/// After the agent says it has started (or a fullscreen one takes the alt
/// screen), the preview stays this much longer, for its first screen to be
/// drawn under it.
const RESUME_SETTLE: Duration = Duration::from_millis(500);
/// How long after a park its agent's "session ended" is taken as the park
/// itself, not the conversation ending.
const QUIET_FOR: Duration = Duration::from_secs(30);

/// Why a tab cannot be parked right now, as the menu says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocked {
    /// No agent conversation in it.
    NoAgent,
    /// Not running: already parked, or its shell has exited.
    NotLive,
    Working,
    WaitingOnYou,
    /// Background shells or subagents of its agent are still running:
    /// closing the terminal would end them.
    Background,
    /// Its conversation runs as a Claude Code background job, which the tab
    /// shows or was opened for (giverny#242, #243): the job is not the tab's
    /// to close.
    Job,
}

impl Blocked {
    pub fn why(self) -> &'static str {
        match self {
            Blocked::NoAgent => "no Claude or Codex conversation in this tab",
            Blocked::NotLive => "already parked",
            Blocked::Working => "the agent is working",
            Blocked::WaitingOnYou => "the agent is waiting on you",
            Blocked::Background => "something it started still runs in the background",
            Blocked::Job => "its conversation runs as a background job",
        }
    }
}

/// Whether an agent in `state`, with `background` work, may be parked.
pub fn parkable(state: AgentState, background: bool) -> Result<(), Blocked> {
    match state {
        AgentState::Busy => Err(Blocked::Working),
        AgentState::NeedsYou => Err(Blocked::WaitingOnYou),
        _ if background => Err(Blocked::Background),
        _ => Ok(()),
    }
}

/// Flags a resumed Claude does not get back: it is started again with
/// `claude --resume <id>` and nothing else, so what these gave it (another
/// directory, its MCP servers, settings, tool rules, a permission mode) would
/// be gone. A tab whose agent was started with one is not parked by itself;
/// by hand it still can be.
const LOST_ON_RESUME: &[&str] = &[
    "--add-dir",
    "--mcp-config",
    "--settings",
    "--allowedTools",
    "--allowed-tools",
    "--disallowedTools",
    "--disallowed-tools",
    "--permission-mode",
    "--dangerously-skip-permissions",
    "--plugin-dir",
    "--agents",
    "--append-system-prompt",
    "--system-prompt",
];

/// Whether the command a tab last ran comes back whole from a resume.
pub fn survives_resume(command: Option<&str>) -> bool {
    command.is_none_or(|cmd| {
        !cmd.split_whitespace().any(|word| {
            LOST_ON_RESUME
                .iter()
                .any(|flag| word.split('=').next() == Some(*flag))
        })
    })
}

/// A live tab's idleness: since when nothing has happened in it, by its
/// agent's turns and by your typing. What the screen does is not counted: a
/// status line can redraw at rest, and an agent at rest is idle whatever it
/// draws.
struct Activity {
    input: u64,
    since: Instant,
    /// The input count when its agent last finished a turn: anything typed
    /// after that may be a draft still in the prompt.
    input_at_turn_end: Option<u64>,
}

/// A tab coming back from parked: its preview stays over the terminal until
/// the agent has drawn its own screen.
struct Resuming {
    since: Instant,
    /// When the agent was first seen started: its session-start hook, or a
    /// fullscreen agent taking the alt screen.
    started: Option<Instant>,
    /// A new session is starting, not the parked conversation.
    new: bool,
}

#[derive(Default)]
pub struct Park {
    /// Previews of parked tabs, read from disk the first time each is drawn
    /// (`None`: nothing was saved for it).
    views: HashMap<TabId, Option<FrozenView>>,
    resuming: HashMap<TabId, Resuming>,
    /// Tabs parked a moment ago, until when their agent's end is quiet.
    quiet: HashMap<TabId, Instant>,
    activity: HashMap<TabId, Activity>,
    /// Codex tabs whose resume was asked for with the button: that click is
    /// the confirmation `codex.restore = "prompt"` would ask for again.
    pub confirmed: HashSet<TabId>,
}

impl Park {
    /// The preview for `tab`, loading it with `load` the first time.
    pub fn view(
        &mut self,
        tab: TabId,
        load: impl FnOnce() -> Option<String>,
    ) -> Option<&mut FrozenView> {
        self.views
            .entry(tab)
            .or_insert_with(|| {
                load()
                    .as_deref()
                    .and_then(Saved::parse)
                    .map(FrozenView::new)
            })
            .as_mut()
    }

    /// Replace `tab`'s preview with the screen just saved for it.
    pub fn set_view(&mut self, tab: TabId, text: &str) {
        self.views
            .insert(tab, Saved::parse(text).map(FrozenView::new));
    }

    /// `tab` has no saved screen: it shows the note saying so.
    pub fn forget_view(&mut self, tab: TabId) {
        self.views.insert(tab, None);
    }

    /// Forget a closed tab.
    pub fn forget(&mut self, tab: TabId) {
        self.views.remove(&tab);
        self.resuming.remove(&tab);
        self.quiet.remove(&tab);
        self.activity.remove(&tab);
        self.confirmed.remove(&tab);
    }

    /// `tab` was just parked: its agent's end, when the hook for it comes,
    /// is the park.
    pub fn parked(&mut self, tab: TabId, now: Instant) {
        self.quiet.insert(tab, now + QUIET_FOR);
        self.activity.remove(&tab);
        self.resuming.remove(&tab);
    }

    /// Whether a "session ended" for `tab` is the park, and so changes
    /// nothing about the tab's conversation.
    pub fn end_is_quiet(&self, tab: TabId, live: bool, now: Instant) -> bool {
        !live || self.quiet.get(&tab).is_some_and(|until| now < *until)
    }

    pub fn start_resuming(&mut self, tab: TabId, now: Instant) {
        self.start(tab, now, false);
    }

    /// As [`Self::start_resuming`], for a new session in the parked tab.
    pub fn start_new(&mut self, tab: TabId, now: Instant) {
        self.start(tab, now, true);
    }

    /// Whether what is starting in `tab` is a new session.
    pub fn starting_new(&self, tab: TabId) -> bool {
        self.resuming.get(&tab).is_some_and(|r| r.new)
    }

    fn start(&mut self, tab: TabId, now: Instant, new: bool) {
        self.resuming.insert(
            tab,
            Resuming {
                since: now,
                started: None,
                new,
            },
        );
        // The quiet outlasts a quick resume: the hook for the park can still
        // be on its way, and it is about the conversation now resuming.
    }

    /// A resume that will not happen after all: uncover the tab now.
    pub fn stop_resuming(&mut self, tab: TabId) {
        self.resuming.remove(&tab);
        self.views.remove(&tab);
    }

    /// The agent in a resuming tab has started.
    pub fn agent_started(&mut self, tab: TabId, now: Instant) {
        if let Some(r) = self.resuming.get_mut(&tab) {
            r.started.get_or_insert(now);
        }
    }

    /// Whether `tab` still shows its preview over the terminal. `alt` says
    /// whether the terminal is on the alt screen, where a fullscreen agent
    /// draws; `exited`, whether its shell is gone.
    pub fn covering(&mut self, tab: TabId, alt: bool, exited: bool, now: Instant) -> bool {
        let Some(r) = self.resuming.get_mut(&tab) else {
            return false;
        };
        if alt {
            r.started.get_or_insert(now);
        }
        let done = exited
            || now.duration_since(r.since) >= RESUME_COVER_MAX
            || r.started
                .is_some_and(|at| now.duration_since(at) >= RESUME_SETTLE);
        if done {
            self.resuming.remove(&tab);
            // The preview is of the parked screen; the next park saves anew.
            self.views.remove(&tab);
        }
        !done
    }

    /// When the next change to a resuming tab's cover is due.
    pub fn next_cover_change(&self, now: Instant) -> Option<Duration> {
        self.resuming
            .values()
            .map(|r| {
                let cap = (r.since + RESUME_COVER_MAX).saturating_duration_since(now);
                r.started
                    .map(|at| (at + RESUME_SETTLE).saturating_duration_since(now))
                    .map_or(cap, |s| s.min(cap))
            })
            .min()
    }

    /// Note what has been typed into a live tab, once a sweep.
    pub fn observe(&mut self, tab: TabId, input: u64, now: Instant) {
        let a = self.activity.entry(tab).or_insert(Activity {
            input,
            since: now,
            input_at_turn_end: None,
        });
        if a.input != input {
            a.input = input;
            a.since = now;
        }
    }

    /// `tab`'s agent came to rest: a turn ended, or it started. `input` is
    /// the tab's input count then.
    pub fn turn_ended(&mut self, tab: TabId, input: u64, now: Instant) {
        self.activity.insert(
            tab,
            Activity {
                input,
                since: now,
                input_at_turn_end: Some(input),
            },
        );
    }

    /// Whether `tab` has been idle for `after`, with nothing typed since its
    /// agent's last turn: what parking it by itself waits for.
    pub fn idle_for(&self, tab: TabId, after: Duration, now: Instant) -> bool {
        self.activity.get(&tab).is_some_and(|a| {
            now.duration_since(a.since) >= after && a.input_at_turn_end == Some(a.input)
        })
    }

    /// Drop what is kept for tabs no longer live or parked.
    pub fn retain(&mut self, keep: impl Fn(TabId) -> bool) {
        self.views.retain(|t, _| keep(*t));
        self.resuming.retain(|t, _| keep(*t));
        self.activity.retain(|t, _| keep(*t));
        self.confirmed.retain(|t| keep(*t));
        let now = Instant::now();
        self.quiet.retain(|t, until| keep(*t) && now < *until);
    }
}

/// What the bar under a parked screen says.
pub enum Bar<'a> {
    /// Parked: its buttons resume it or start a new session. `agent` names
    /// it ("Claude", "Codex").
    Parked {
        tab: TabId,
        agent: &'a str,
        focus_button: bool,
    },
    /// On its way back: resuming, or starting a `new` session.
    Starting { new: bool },
}

/// Which of a parked tab's buttons was pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pressed {
    /// Resume the parked conversation.
    Resume,
    /// Leave it on disk and start a new session.
    New,
}

/// Draw a parked tab into the rest of `ui`: its last screen, grayed, and the
/// bar under it. Says which of the bar's buttons was pressed.
pub fn show(
    ui: &mut egui::Ui,
    shared: &mut RenderShared,
    chrome: &Chrome,
    view: Option<&mut FrozenView>,
    bar: Bar<'_>,
) -> Option<Pressed> {
    let rect = ui.available_rect_before_wrap();
    let screen = Rect::from_min_max(rect.min, egui::pos2(rect.max.x, rect.max.y - BAR_H));
    let bar_rect = Rect::from_min_max(egui::pos2(rect.min.x, screen.max.y), rect.max);
    let pressed = show_in(ui, screen, bar_rect, shared, chrome, view, bar);
    // The space is taken, with no widget of its own over the buttons.
    ui.advance_cursor_after_rect(rect);
    pressed
}

/// [`show`], drawn over `rect` that something else already holds: a
/// resuming terminal, or one starting a `new` session, until its agent has
/// drawn.
pub fn cover(
    ui: &mut egui::Ui,
    rect: Rect,
    shared: &mut RenderShared,
    chrome: &Chrome,
    view: Option<&mut FrozenView>,
    new: bool,
) {
    let screen = Rect::from_min_max(rect.min, egui::pos2(rect.max.x, rect.max.y - BAR_H));
    let bar_rect = Rect::from_min_max(egui::pos2(rect.min.x, screen.max.y), rect.max);
    // Over the terminal: it takes no click while covered.
    ui.interact(
        rect,
        ui.scope_id().with("park-cover"),
        Sense::click_and_drag(),
    );
    let bar = Bar::Starting { new };
    show_in(ui, screen, bar_rect, shared, chrome, view, bar);
}

fn show_in(
    ui: &mut egui::Ui,
    screen: Rect,
    bar_rect: Rect,
    shared: &mut RenderShared,
    chrome: &Chrome,
    view: Option<&mut FrozenView>,
    bar: Bar<'_>,
) -> Option<Pressed> {
    match view {
        Some(view) => {
            ui.scope_builder(UiBuilder::new().max_rect(screen), |ui| {
                view.show(ui, shared);
            });
        }
        None => {
            let painter = ui.painter_at(screen);
            // As see-through as a live terminal: a solid fill would read as
            // a black hole next to the others.
            shared.paint_ground(&painter, screen, shared.theme.bg);
            painter.text(
                screen.center(),
                Align2::CENTER_CENTER,
                "no screen saved for this conversation yet",
                FontId::proportional(13.0),
                chrome.dim,
            );
        }
    }
    let painter = ui.painter_at(bar_rect);
    painter.rect_filled(bar_rect, 0.0, see_through(chrome.panel, shared.opacity));
    painter.hline(
        bar_rect.x_range(),
        bar_rect.min.y,
        egui::Stroke::new(1.0, chrome.dim.gamma_multiply(0.3)),
    );
    match bar {
        Bar::Parked {
            tab,
            agent,
            focus_button,
        } => parked_bar(ui, bar_rect, chrome, tab, agent, focus_button),
        Bar::Starting { new } => {
            ui.scope_builder(
                UiBuilder::new().max_rect(bar_rect.shrink2(Vec2::new(12.0, 6.0))),
                |ui| {
                    ui.horizontal_centered(|ui| {
                        ui.add(egui::Spinner::new().size(14.0).color(chrome.dim));
                        let what = if new { "starting…" } else { "resuming…" };
                        ui.label(egui::RichText::new(what).color(chrome.dim));
                    });
                },
            );
            None
        }
    }
}

/// Where the two buttons go in `bar`, resume first, and whether a label
/// `label_w` wide fits left of them.
fn place_buttons(bar: Rect, label_w: f32) -> (Rect, Rect, bool) {
    let label_end = bar.min.x + LABEL_X + label_w + 16.0;
    // The pair sits in the middle; the label stays left of it, and gives way
    // in a pane too narrow for both.
    let centred = bar.center().x - BUTTONS.x / 2.0;
    let label_fits = label_end.max(centred) + BUTTONS.x <= bar.max.x - 12.0;
    let x = if label_fits {
        label_end.max(centred)
    } else {
        centred.max(bar.min.x + 6.0)
    };
    // On whole points, for two outlines equally crisp.
    let min = egui::pos2(x.round(), (bar.center().y - BUTTONS.y / 2.0).round());
    let resume = Rect::from_min_size(min, BUTTON);
    let new = resume.translate(Vec2::new(BUTTON.x + BUTTON_GAP, 0.0));
    (resume, new, label_fits)
}

/// Left edge of the bar's label.
const LABEL_X: f32 = 14.0;

/// The bar of a parked tab: what it is, and its two buttons.
fn parked_bar(
    ui: &mut egui::Ui,
    bar_rect: Rect,
    chrome: &Chrome,
    tab: TabId,
    agent: &str,
    focus_button: bool,
) -> Option<Pressed> {
    let painter = ui.painter_at(bar_rect);
    let galley = painter.layout_no_wrap(
        format!("parked · {agent} is not running"),
        FontId::proportional(13.0),
        chrome.dim,
    );
    let (resume_at, new_at, label_fits) = place_buttons(bar_rect, galley.size().x);
    if label_fits {
        let at = egui::pos2(
            bar_rect.min.x + LABEL_X,
            bar_rect.center().y - galley.size().y / 2.0,
        );
        painter.galley(at, galley, chrome.dim);
    }
    let resume_id = ui.auto_id_with("park-resume");
    let resume = icon_button(
        ui,
        &painter,
        chrome,
        resume_at,
        resume_id,
        Pressed::Resume,
        &format!("Resume this {agent} conversation (Enter)"),
    );
    // Its own in every tab: moved onto with the keyboard, it must not keep
    // the focus, and the Enter meant for resume, in the next parked tab.
    let new_id = ui.scope_id().with(("park-new", tab.0));
    let new = icon_button(
        ui,
        &painter,
        chrome,
        new_at,
        new_id,
        Pressed::New,
        &format!("Start a new {agent} session here; this conversation stays on disk"),
    );
    // Enter resumes: a focused button clicks on it.
    if focus_button && !ui.ctx().text_edit_focused() && ui.ctx().memory(|m| m.focused().is_none()) {
        resume.request_focus();
    }
    if resume.clicked() {
        Some(Pressed::Resume)
    } else if new.clicked() {
        Some(Pressed::New)
    } else {
        None
    }
}

/// One hollow button: a thin outline and its icon, brighter under the
/// pointer. The new-session one is also bright while it has the keyboard;
/// resume has it whenever nothing else does, and says so in its tooltip.
fn icon_button(
    ui: &egui::Ui,
    painter: &egui::Painter,
    chrome: &Chrome,
    at: Rect,
    id: egui::Id,
    kind: Pressed,
    tip: &str,
) -> egui::Response {
    let response = ui
        .interact(at, id, Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tip);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), tip));
    let bright = response.hovered() || (kind == Pressed::New && response.has_focus());
    let (outline, icon) = if bright {
        (chrome.dim, chrome.fg)
    } else {
        (chrome.dim.gamma_multiply(0.5), chrome.dim)
    };
    painter.rect_stroke(
        at,
        chrome.corner(6.0, at.height()),
        Stroke::new(chrome.form.line, outline),
        StrokeKind::Inside,
    );
    draw_icon(painter, at.center(), kind, icon);
    response
}

/// The icons, as shapes rather than font glyphs so they are crisp and
/// centred: a cassette deck's play triangle, and an arrow going round.
fn draw_icon(p: &egui::Painter, c: egui::Pos2, kind: Pressed, color: Color32) {
    let stroke = Stroke::new(1.5, color);
    match kind {
        Pressed::Resume => {
            // Its corners all as far from the centre, which is where the eye
            // puts a triangle's middle.
            let r = 7.5;
            let corner = |deg: f32| c + r * Vec2::angled(deg.to_radians());
            p.add(egui::Shape::closed_line(
                vec![corner(0.0), corner(120.0), corner(240.0)],
                stroke,
            ));
        }
        Pressed::New => {
            // Clockwise from the right, round to the upper right, where the
            // head points on across the gap.
            let (r, from, to) = (6.5, 0.0_f32, 290.0_f32);
            let on = |deg: f32| c + r * Vec2::angled(deg.to_radians());
            const STEPS: u8 = 40;
            let arc = (0..=STEPS)
                .map(|i| on(from + (to - from) * f32::from(i) / f32::from(STEPS)))
                .collect();
            p.add(egui::Shape::line(arc, stroke));
            let out = Vec2::angled(to.to_radians());
            let ahead = Vec2::new(-out.y, out.x);
            let end = on(to);
            p.add(egui::Shape::convex_polygon(
                vec![end + out * 3.4, end + ahead * 5.0, end - out * 3.4],
                color,
                Stroke::NONE,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_frame::RunFrame;

    const BAR: Rect = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(700.0, BAR_H));

    /// One frame of a parked bar, with `events` coming in.
    fn bar(ctx: &egui::Context, tab: u64, events: Vec<egui::Event>) -> Option<Pressed> {
        let input = egui::RawInput {
            screen_rect: Some(BAR),
            events,
            ..Default::default()
        };
        let chrome = Chrome::from_theme(&giverny_term::render::theme::Theme::monet_dark());
        let mut pressed = None;
        ctx.run_frame(input, |ui| {
            pressed = parked_bar(ui, BAR, &chrome, TabId(tab), "Claude", true);
        });
        pressed
    }

    fn key(key: egui::Key) -> Vec<egui::Event> {
        vec![egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }]
    }

    #[test]
    fn a_click_says_which_button_it_was() {
        let (resume, new, _) = place_buttons(BAR, 200.0);
        for (at, want) in [
            (resume.center(), Some(Pressed::Resume)),
            (new.center(), Some(Pressed::New)),
            (egui::pos2(resume.max.x + BUTTON_GAP / 2.0, 1.0), None),
        ] {
            let ctx = egui::Context::default();
            let button = |pressed| egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            bar(&ctx, 1, vec![egui::Event::PointerMoved(at)]);
            assert_eq!(bar(&ctx, 1, vec![button(true)]), None);
            assert_eq!(bar(&ctx, 1, vec![button(false)]), want);
        }
    }

    #[test]
    fn enter_resumes_unless_the_keyboard_was_moved_to_new_session() {
        let ctx = egui::Context::default();
        bar(&ctx, 1, vec![]);
        assert_eq!(bar(&ctx, 1, key(egui::Key::Enter)), Some(Pressed::Resume));
        bar(&ctx, 1, key(egui::Key::Tab));
        bar(&ctx, 1, vec![]);
        assert_eq!(bar(&ctx, 1, key(egui::Key::Enter)), Some(Pressed::New));
        // Another parked tab: Enter is resume there again.
        for _ in 0..3 {
            bar(&ctx, 2, vec![]);
        }
        assert_eq!(bar(&ctx, 2, key(egui::Key::Enter)), Some(Pressed::Resume));
    }

    #[test]
    fn both_buttons_fit_a_narrow_pane_where_the_label_gives_way() {
        let (resume, new, label) = place_buttons(BAR, 200.0);
        assert!(label);
        assert!((resume.union(new).center() - BAR.center()).length() < 1.0);
        let narrow = Rect::from_min_size(egui::pos2(300.0, 0.0), Vec2::new(130.0, BAR_H));
        let (resume, new, label) = place_buttons(narrow, 200.0);
        assert!(!label);
        assert!(narrow.contains_rect(resume) && narrow.contains_rect(new));
        assert!(!resume.intersects(new));
    }

    #[test]
    fn a_new_session_is_covered_as_a_resume_is_and_says_so() {
        let mut park = Park::default();
        let t0 = Instant::now();
        let tab = TabId(5);
        park.start_new(tab, t0);
        assert!(park.starting_new(tab));
        assert!(park.covering(tab, false, false, t0));
        park.agent_started(tab, t0);
        assert!(!park.covering(tab, false, false, t0 + RESUME_SETTLE));
        assert!(!park.starting_new(tab));
        park.start_resuming(tab, t0);
        assert!(!park.starting_new(tab));
    }

    #[test]
    fn a_launch_flag_resume_drops_keeps_the_tab_from_parking_by_itself() {
        assert!(survives_resume(None));
        assert!(survives_resume(Some("claude")));
        assert!(survives_resume(Some("claude --resume 1234 --model opus")));
        assert!(!survives_resume(Some("claude --add-dir ../other")));
        assert!(!survives_resume(Some("claude --mcp-config=mcp.json")));
        assert!(!survives_resume(Some(
            "claude --dangerously-skip-permissions"
        )));
    }

    #[test]
    fn only_an_agent_at_rest_with_nothing_behind_it_parks() {
        assert_eq!(parkable(AgentState::Idle, false), Ok(()));
        assert_eq!(parkable(AgentState::DoneUnseen, false), Ok(()));
        assert_eq!(parkable(AgentState::None, false), Ok(()));
        assert_eq!(parkable(AgentState::Busy, false), Err(Blocked::Working));
        assert_eq!(
            parkable(AgentState::NeedsYou, false),
            Err(Blocked::WaitingOnYou)
        );
        assert_eq!(parkable(AgentState::Idle, true), Err(Blocked::Background));
    }

    #[test]
    fn the_end_of_a_parked_agent_is_quiet_for_a_while() {
        let mut park = Park::default();
        let now = Instant::now();
        let tab = TabId(7);
        assert!(!park.end_is_quiet(tab, true, now));
        // A tab with nothing running has no conversation to end.
        assert!(park.end_is_quiet(tab, false, now));
        park.parked(tab, now);
        assert!(park.end_is_quiet(tab, true, now + Duration::from_secs(1)));
        assert!(!park.end_is_quiet(tab, true, now + QUIET_FOR));
        // A resume straight after: the park's own end, arriving late, is
        // still the park's.
        park.parked(tab, now);
        park.start_resuming(tab, now + Duration::from_secs(1));
        assert!(park.end_is_quiet(tab, true, now + Duration::from_secs(2)));
    }

    #[test]
    fn a_resuming_tab_is_covered_until_its_agent_has_drawn() {
        let mut park = Park::default();
        let t0 = Instant::now();
        let tab = TabId(1);
        park.start_resuming(tab, t0);
        assert!(park.covering(tab, false, false, t0 + Duration::from_secs(1)));
        // A fullscreen agent takes the alt screen; the cover lifts a beat later.
        let alt = t0 + Duration::from_secs(2);
        assert!(park.covering(tab, true, false, alt));
        assert!(!park.covering(tab, true, false, alt + RESUME_SETTLE));
        assert!(!park.covering(tab, true, false, alt + RESUME_SETTLE));
    }

    #[test]
    fn a_resume_that_never_draws_uncovers_anyway() {
        let mut park = Park::default();
        let t0 = Instant::now();
        let (slow, gone) = (TabId(1), TabId(2));
        park.start_resuming(slow, t0);
        park.start_resuming(gone, t0);
        assert!(!park.covering(gone, false, true, t0));
        assert!(park.covering(slow, false, false, t0 + Duration::from_secs(5)));
        assert!(!park.covering(slow, false, false, t0 + RESUME_COVER_MAX));
    }

    #[test]
    fn a_hook_saying_the_agent_started_lifts_the_cover() {
        let mut park = Park::default();
        let t0 = Instant::now();
        let tab = TabId(3);
        park.start_resuming(tab, t0);
        park.agent_started(tab, t0 + Duration::from_secs(1));
        assert_eq!(
            park.next_cover_change(t0 + Duration::from_secs(1)),
            Some(RESUME_SETTLE)
        );
        assert!(!park.covering(tab, false, false, t0 + Duration::from_secs(2)));
    }

    #[test]
    fn idle_counts_from_the_turn_ending_with_nothing_typed_since() {
        let mut park = Park::default();
        let t0 = Instant::now();
        let tab = TabId(4);
        let hour = Duration::from_secs(3600);
        park.observe(tab, 5, t0);
        // No turn has ended under watch: what is in the prompt is unknown.
        assert!(!park.idle_for(tab, hour, t0 + hour));
        park.turn_ended(tab, 5, t0);
        park.observe(tab, 5, t0 + Duration::from_secs(60));
        assert!(park.idle_for(tab, hour, t0 + hour));
        assert!(!park.idle_for(tab, hour, t0 + hour - Duration::from_secs(1)));
        // A keystroke after the turn may be a draft: never parked by itself.
        park.observe(tab, 6, t0 + Duration::from_secs(60));
        assert!(!park.idle_for(tab, hour, t0 + hour * 3));
        // The next turn ending starts the clock again, the prompt empty.
        let t1 = t0 + hour * 3;
        park.turn_ended(tab, 6, t1);
        assert!(!park.idle_for(tab, hour, t1 + Duration::from_secs(1)));
        assert!(park.idle_for(tab, hour, t1 + hour));
    }
}
