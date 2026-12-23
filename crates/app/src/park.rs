//! Parked tabs: Claude or Codex tabs with no agent running behind them.
//!
//! An idle agent holds a few hundred MB for as long as its tab is open, and
//! people keep tabs open to come back to. A parked tab gives that memory
//! back: its terminal is closed (the conversation is on disk, and resumes
//! from there exactly as it does after a restart), and what the tab shows in
//! the meantime is the last screen its agent drew, grayed, with a button to
//! resume it and one to start a new session instead, in a small group
//! floating over the middle of it. Every agent tab starts parked after a
//! restart.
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

/// The resume and new-session buttons: a pair of icons in thin outlines with
/// nothing behind them but the group's ground.
const BUTTON: Vec2 = Vec2::new(44.0, 32.0);
/// Between the two.
const BUTTON_GAP: f32 = 8.0;
/// Around what the group holds, up to its ground's edge.
const GROUP_PAD: f32 = 10.0;
/// Between the buttons and the label under them.
const LABEL_GAP: f32 = 7.0;
/// What the group with its label leaves free of the tab on every side; in a
/// tighter pane the label gives way.
const GROUP_MARGIN: f32 = 12.0;
/// The group's ground lets no more than this through however see-through the
/// window is: it is read against the text of the screen under it.
const GROUND_OPACITY: f32 = 0.85;
/// The group's writing.
const LABEL_FONT: FontId = FontId::proportional(12.0);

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

/// What the group over a parked screen says.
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
/// group over the middle of it. Says which of the group's buttons was pressed.
pub fn show(
    ui: &mut egui::Ui,
    shared: &mut RenderShared,
    chrome: &Chrome,
    view: Option<&mut FrozenView>,
    bar: Bar<'_>,
) -> Option<Pressed> {
    let rect = ui.available_rect_before_wrap();
    let pressed = show_in(ui, rect, shared, chrome, view, bar);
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
    // Over the terminal: it takes no click while covered.
    ui.interact(
        rect,
        ui.scope_id().with("park-cover"),
        Sense::click_and_drag(),
    );
    show_in(ui, rect, shared, chrome, view, Bar::Starting { new });
}

fn show_in(
    ui: &mut egui::Ui,
    rect: Rect,
    shared: &mut RenderShared,
    chrome: &Chrome,
    view: Option<&mut FrozenView>,
    bar: Bar<'_>,
) -> Option<Pressed> {
    let painter = ui.painter_at(rect);
    let group = place_group(rect, label_size(&painter));
    match view {
        Some(view) => {
            ui.scope_builder(UiBuilder::new().max_rect(rect), |ui| {
                view.show(ui, shared);
            });
        }
        None => {
            // As see-through as a live terminal: a solid fill would read as
            // a black hole next to the others.
            shared.paint_ground(&painter, rect, shared.theme.bg);
            // Above the group, wrapped in a narrow pane.
            let mut note = egui::text::LayoutJob::simple(
                "no screen saved for this conversation yet".to_owned(),
                FontId::proportional(13.0),
                chrome.dim,
                (rect.width() - 2.0 * GROUP_MARGIN).max(1.0),
            );
            note.halign = egui::Align::Center;
            let note = painter.layout_job(note);
            let top = group.ground.min.y - GROUP_MARGIN - note.size().y;
            if top >= rect.min.y {
                painter.galley(egui::pos2(rect.center().x, top), note, chrome.dim);
            }
        }
    }
    show_group(ui, &painter, &group, shared.opacity, chrome, bar)
}

/// Where the parts of the group go.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Group {
    /// The rounded panel behind it all, in the middle of the tab.
    ground: Rect,
    resume: Rect,
    new: Rect,
    /// The middle of the label's top edge, where there is room for one.
    label: Option<egui::Pos2>,
    /// How much smaller than their own size the buttons are, in a pane that
    /// holds them no other way.
    scale: f32,
}

/// Lay the group out in the middle of `area`, with a `label` this big under
/// its buttons where that fits. It is the same whatever the group says, so
/// nothing moves when a button is pressed.
fn place_group(area: Rect, label: Vec2) -> Group {
    // Whole points, for outlines equally crisp.
    let label = label.ceil();
    let row = Vec2::new(2.0 * BUTTON.x + BUTTON_GAP, BUTTON.y);
    let stack = Vec2::new(BUTTON.x, 2.0 * BUTTON.y + BUTTON_GAP);
    let pad = Vec2::splat(2.0 * GROUP_PAD);
    let labelled = Vec2::new(row.x.max(label.x), row.y + LABEL_GAP + label.y) + pad;
    let room = area.size() - Vec2::splat(2.0 * GROUP_MARGIN);
    let fits = labelled.x <= room.x && labelled.y <= room.y;

    // Side by side, unless the pane is so narrow that one above the other
    // leaves them larger.
    let scale_of = |pair: Vec2| {
        let s = (area.size() - Vec2::splat(4.0)).max(Vec2::ZERO) / pair;
        s.min_elem().min(1.0)
    };
    let stacked = scale_of(stack) > scale_of(row);
    let pair = if stacked { stack } else { row };
    let scale = scale_of(pair);
    let pair = pair * scale;

    let size = if fits {
        labelled
    } else {
        (pair + pad).min(area.size())
    };
    let ground = Rect::from_min_size((area.center() - size / 2.0).round(), size).intersect(area);
    let top = if fits {
        ground.min.y + GROUP_PAD
    } else {
        ground.center().y - pair.y / 2.0
    };
    let min = egui::pos2(ground.center().x - pair.x / 2.0, top);
    let button = BUTTON * scale;
    let step = BUTTON_GAP * scale;
    let resume = Rect::from_min_size(min, button);
    let new = resume.translate(if stacked {
        Vec2::new(0.0, button.y + step)
    } else {
        Vec2::new(button.x + step, 0.0)
    });
    Group {
        ground,
        resume,
        new,
        label: fits.then(|| egui::pos2(ground.center().x, resume.max.y + LABEL_GAP)),
        scale,
    }
}

fn label_text(agent: &str) -> String {
    format!("parked · {agent} is not running")
}

/// The room the group keeps for its label: the longer agent name's, in every
/// tab and while one is starting, so the group is the same size in all.
fn label_size(painter: &egui::Painter) -> Vec2 {
    painter
        .layout_no_wrap(label_text("Claude"), LABEL_FONT, Color32::WHITE)
        .size()
}

/// The group itself: its ground, and the two buttons with what the tab is
/// under them, or what is starting.
fn show_group(
    ui: &mut egui::Ui,
    painter: &egui::Painter,
    group: &Group,
    opacity: f32,
    chrome: &Chrome,
    bar: Bar<'_>,
) -> Option<Pressed> {
    // A press between the buttons is not one on the screen under them. The
    // keyboard has nothing to do here, so it takes no focus.
    ui.interact(
        group.ground,
        ui.scope_id().with("park-group"),
        Sense::CLICK | Sense::DRAG,
    );
    painter.rect(
        group.ground,
        chrome.corner(8.0, group.ground.height()),
        see_through(chrome.panel, opacity.max(GROUND_OPACITY)),
        Stroke::new(chrome.form.line, chrome.dim.gamma_multiply(0.3)),
        StrokeKind::Inside,
    );
    match bar {
        Bar::Parked {
            tab,
            agent,
            focus_button,
        } => parked_group(ui, painter, group, chrome, tab, agent, focus_button),
        Bar::Starting { new } => {
            let what = if new { "starting…" } else { "resuming…" };
            let text = painter.layout_no_wrap(what.to_owned(), LABEL_FONT, chrome.dim);
            const SPINNER: f32 = 14.0;
            const GAP: f32 = 8.0;
            let c = group.ground.center();
            let whole = SPINNER + GAP + text.size().x;
            // The spinner alone, where the word has no room.
            let worded = whole <= group.ground.width() - 8.0;
            let left = c.x - if worded { whole } else { SPINNER } / 2.0;
            let spinner =
                Rect::from_min_size(egui::pos2(left, c.y - SPINNER / 2.0), Vec2::splat(SPINNER));
            egui::Spinner::new().color(chrome.dim).paint_at(ui, spinner);
            if worded {
                let at = egui::pos2(spinner.max.x + GAP, c.y - text.size().y / 2.0);
                painter.galley(at, text, chrome.dim);
            }
            None
        }
    }
}

/// A parked tab's group: its two buttons, and what the tab is.
fn parked_group(
    ui: &mut egui::Ui,
    painter: &egui::Painter,
    group: &Group,
    chrome: &Chrome,
    tab: TabId,
    agent: &str,
    focus_button: bool,
) -> Option<Pressed> {
    if let Some(at) = group.label {
        painter.text(
            at,
            Align2::CENTER_TOP,
            label_text(agent),
            LABEL_FONT,
            chrome.dim,
        );
    }
    let resume_id = ui.auto_id_with("park-resume");
    let resume = icon_button(
        ui,
        painter,
        chrome,
        group.resume,
        group.scale,
        resume_id,
        Pressed::Resume,
        &format!("Resume this {agent} conversation (Enter)"),
    );
    // Its own in every tab: moved onto with the keyboard, it must not keep
    // the focus, and the Enter meant for resume, in the next parked tab.
    let new_id = ui.scope_id().with(("park-new", tab.0));
    let new = icon_button(
        ui,
        painter,
        chrome,
        group.new,
        group.scale,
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
#[allow(clippy::too_many_arguments)]
fn icon_button(
    ui: &egui::Ui,
    painter: &egui::Painter,
    chrome: &Chrome,
    at: Rect,
    scale: f32,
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
    draw_icon(painter, at.center(), scale, kind, icon);
    response
}

/// The icons, as shapes rather than font glyphs so they are crisp and
/// centred: a cassette deck's play triangle, and an arrow going round.
fn draw_icon(p: &egui::Painter, c: egui::Pos2, scale: f32, kind: Pressed, color: Color32) {
    let stroke = Stroke::new(1.5, color);
    match kind {
        Pressed::Resume => {
            // Its corners all as far from the centre, which is where the eye
            // puts a triangle's middle.
            let r = 7.5 * scale;
            let corner = |deg: f32| c + r * Vec2::angled(deg.to_radians());
            p.add(egui::Shape::closed_line(
                vec![corner(0.0), corner(120.0), corner(240.0)],
                stroke,
            ));
        }
        Pressed::New => {
            // Clockwise from the right, round to the upper right, where the
            // head points on across the gap.
            let (r, from, to) = (6.5 * scale, 0.0_f32, 290.0_f32);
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
                vec![
                    end + out * 3.4 * scale,
                    end + ahead * 5.0 * scale,
                    end - out * 3.4 * scale,
                ],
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

    const AREA: Rect = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(700.0, 500.0));
    const LABEL: Vec2 = Vec2::new(170.0, 15.0);

    fn chrome() -> Chrome {
        Chrome::from_theme(&giverny_term::render::theme::Theme::monet_dark())
    }

    /// One frame of a parked tab's group over a screen that takes clicks,
    /// with `events` coming in: the button pressed, and whether the screen
    /// under the group was clicked.
    fn frame(ctx: &egui::Context, tab: u64, events: Vec<egui::Event>) -> (Option<Pressed>, bool) {
        let input = egui::RawInput {
            screen_rect: Some(AREA),
            events,
            ..Default::default()
        };
        let mut got = (None, false);
        ctx.run_frame(input, |ui| {
            let screen = ui.interact(AREA, egui::Id::unique("screen"), Sense::CLICK | Sense::DRAG);
            let painter = ui.painter_at(AREA);
            let bar = Bar::Parked {
                tab: TabId(tab),
                agent: "Claude",
                focus_button: true,
            };
            let group = place_group(AREA, LABEL);
            let pressed = show_group(ui, &painter, &group, 1.0, &chrome(), bar);
            got = (pressed, screen.clicked());
        });
        got
    }

    fn bar(ctx: &egui::Context, tab: u64, events: Vec<egui::Event>) -> Option<Pressed> {
        frame(ctx, tab, events).0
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
    fn a_click_says_which_button_it_was_and_the_screen_gets_only_its_own() {
        let g = place_group(AREA, LABEL);
        for (at, want) in [
            (g.resume.center(), (Some(Pressed::Resume), false)),
            (g.new.center(), (Some(Pressed::New), false)),
            // Between the buttons, and on the ground beside the label.
            (g.resume.right_center() + Vec2::new(4.0, 0.0), (None, false)),
            (g.ground.left_bottom() + Vec2::new(3.0, -3.0), (None, false)),
            // Beside the group, and where the bar once was.
            (g.ground.left_center() - Vec2::new(9.0, 0.0), (None, true)),
            (AREA.center_bottom() - Vec2::new(0.0, 20.0), (None, true)),
        ] {
            let ctx = egui::Context::default();
            let button = |pressed| egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(&ctx, 1, vec![egui::Event::PointerMoved(at)]);
            assert_eq!(frame(&ctx, 1, vec![button(true)]), (None, false));
            assert_eq!(frame(&ctx, 1, vec![button(false)]), want, "at {at}");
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
    fn the_group_sits_in_the_middle_and_its_label_gives_way() {
        let g = place_group(AREA, LABEL);
        assert!((g.ground.center() - AREA.center()).length() < 1.0);
        let label = g.label.expect("room for the label");
        assert!(g.ground.contains_rect(Rect::from_min_size(
            label - Vec2::new(LABEL.x / 2.0, 0.0),
            LABEL
        )));
        // Too narrow for it, or too low.
        for size in [Vec2::new(150.0, 500.0), Vec2::new(700.0, 70.0)] {
            let area = Rect::from_min_size(egui::pos2(300.0, 40.0), size);
            let g = place_group(area, LABEL);
            assert_eq!(g.label, None);
            assert_eq!(g.scale, 1.0);
            assert!((g.ground.center() - area.center()).length() < 1.0);
            let pair = g.resume.union(g.new);
            assert!((pair.center() - area.center()).length() < 1.0);
        }
    }

    #[test]
    fn both_buttons_are_inside_the_smallest_pane() {
        for (w, h) in [(110.0, 300.0), (60.0, 300.0), (40.0, 200.0), (300.0, 24.0)] {
            let area = Rect::from_min_size(egui::pos2(300.0, 7.0), Vec2::new(w, h));
            let g = place_group(area, LABEL);
            assert!(area.contains_rect(g.ground), "{w}x{h}: {g:?}");
            assert!(g.ground.contains_rect(g.resume), "{w}x{h}: {g:?}");
            assert!(g.ground.contains_rect(g.new), "{w}x{h}: {g:?}");
            assert!(!g.resume.intersects(g.new), "{w}x{h}: {g:?}");
            assert!(g.resume.is_positive(), "{w}x{h}: {g:?}");
        }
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
