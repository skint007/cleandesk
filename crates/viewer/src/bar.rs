//! The bar that floats over the picture of a session. It hides until the pointer rests at the top edge.

use std::fmt::Debug;
use std::hash::Hash;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, Margin, Popup, Pos2, Rect, Response, Sense, Stroke, Ui, Vec2, pos2,
    vec2,
};

use cleandesk_proto::{Everyone, InputLock, Lockable, Mark, MarkColor, Participant, Quality, Shape};

use crate::drawing::{Pen, Tool};
use crate::icons::{self, Icon};
use crate::people::{self, avatar, other_in_control};
use crate::session::Screens;
use crate::widgets::rgb;

/// How long the pointer has to rest at the edge. The other computer has things up there too, and moving
/// past must not cover them.
const DWELL: Duration = Duration::from_millis(250);
/// How far the pointer may move along the edge while it rests.
const STILL: f32 = 30.0;
/// How long the bar waits for a pointer that has left the window at the top.
const COME_BACK: Duration = Duration::from_millis(1500);
/// How long the bar stays after the pointer has left it.
const LINGER: Duration = Duration::from_millis(450);
/// How close to the edge counts. A window needs more, because the pointer does not stop at its edge.
const EDGE: f32 = 3.0;
const EDGE_IN_WINDOW: f32 = 12.0;

const HEIGHT: f32 = 34.0;
const ICON: f32 = 20.0;
pub(crate) const BACKGROUND: Color32 = Color32::from_rgb(27, 30, 35);
pub(crate) const OUTLINE: Color32 = Color32::from_rgb(58, 63, 72);
const TEXT: Color32 = Color32::from_rgb(228, 231, 235);
const DIMMED: Color32 = Color32::from_rgb(139, 146, 156);
const HOVERED: Color32 = Color32::from_rgb(52, 57, 66);
const ON: Color32 = Color32::from_rgb(39, 67, 100);
pub(crate) const VIEWING: Color32 = Color32::from_rgb(29, 98, 184);
const POINTING: Color32 = Color32::from_rgb(122, 79, 192);
pub(crate) const CONTROLLING: Color32 = Color32::from_rgb(184, 95, 23);
const PAUSED: Color32 = Color32::from_rgb(242, 184, 75);
const UNREAD: Color32 = Color32::from_rgb(90, 165, 255);
const LEAVING: Color32 = Color32::from_rgb(168, 50, 45);

/// What the user's mouse and keyboard do to the other computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Mode {
    /// Nothing.
    Viewing,
    /// The mouse shows and draws things on top of its screen.
    Pointing,
    Controlling,
}

impl Mode {
    const ALL: [Self; 3] = [Self::Viewing, Self::Pointing, Self::Controlling];

    fn color(self) -> Color32 {
        match self {
            Self::Viewing => VIEWING,
            Self::Pointing => POINTING,
            Self::Controlling => CONTROLLING,
        }
    }
}

/// Decides when the bar is there.
#[derive(Default)]
struct Visibility {
    open: bool,
    /// Since when, and where, the pointer has been at the edge.
    resting: Option<(Instant, f32)>,
    /// Since when the pointer has been outside the window.
    outside: Option<Instant>,
    /// Since when nothing has kept the bar open.
    leaving: Option<Instant>,
    /// Where the pointer was before it left the window.
    last: Option<Pos2>,
}

struct Surroundings {
    /// `None` if the pointer is outside the window.
    pointer: Option<Pos2>,
    /// A button is held down.
    dragging: bool,
    /// Where the bar is, or would be. Its top is the edge.
    bar: Rect,
    in_window: bool,
    /// Something else keeps it open.
    keep: bool,
}

impl Visibility {
    /// Returns when to look again, if nothing happens until then.
    fn update(&mut self, now: Instant, around: &Surroundings) -> Option<Duration> {
        let edge = if around.in_window { EDGE_IN_WINDOW } else { EDGE };
        let above = |pos: Pos2, distance: f32| {
            around.bar.x_range().contains(pos.x) && pos.y - around.bar.top() <= distance
        };
        let outside = match around.pointer {
            Some(_) => Duration::ZERO,
            None => now - *self.outside.get_or_insert(now),
        };
        if around.pointer.is_some() {
            self.outside = None;
        }
        let at_edge = match around.pointer {
            Some(pos) => above(pos, edge),
            // It went over the edge of the window, maybe because it was on the way to the bar. If it was on the
            // way to somewhere else, it does not come back.
            None => {
                around.in_window
                    && outside < COME_BACK
                    && self.last.is_some_and(|last| above(last, 2.0 * HEIGHT))
            }
        };
        self.last = around.pointer.or(self.last);
        let mut wait = None;
        if at_edge && !around.dragging {
            let x = self.last.map_or(0.0, |last| last.x);
            let (since, start) =
                self.resting.filter(|(_, start)| (x - start).abs() <= STILL).unwrap_or((now, x));
            self.resting = Some((since, start));
            self.open |= now - since >= DWELL;
            wait = DWELL.checked_sub(now - since);
            if around.pointer.is_none() {
                wait = wait.or(COME_BACK.checked_sub(outside));
            }
        } else {
            self.resting = None;
        }
        self.open |= around.keep;
        if around.keep || at_edge || around.pointer.is_some_and(|pos| near(around.bar, pos)) {
            self.leaving = None;
        } else if self.open {
            let leaving = now - *self.leaving.get_or_insert(now);
            self.open = leaving < LINGER;
            wait = LINGER.checked_sub(leaving);
        }
        wait
    }
}

/// The middle closest to this one with which a bar of this width does not stick out. If there is not enough
/// room, the right end is visible, which has the way out.
fn within(window: Rect, middle: f32, width: f32) -> f32 {
    let room = (window.width() - width) / 2.0;
    if room < 0.0 {
        return window.right() - width / 2.0;
    }
    middle.clamp(window.center().x - room, window.center().x + room)
}

/// A little next to it still counts.
fn near(bar: Rect, pointer: Pos2) -> bool {
    bar.expand(12.0).contains(pointer)
}

/// What the bar shows and changes.
pub(crate) struct Options {
    pub share_clipboard: bool,
    pub send_shortcuts: bool,
    pub can_send_shortcuts: bool,
    pub shortcuts_released: bool,
    pub pinned: bool,
    pub quality: Quality,
}

/// What the bar only shows.
pub(crate) struct Status<'a> {
    pub name: &'a str,
    pub fps: u64,
    /// There is a picture. Before that, all one can do is leave.
    pub active: bool,
    pub mode: Mode,
    /// They want to control, but somebody else still does.
    pub asking: bool,
    /// Who is connected to the other computer.
    pub everyone: &'a Everyone,
    pub fullscreen: bool,
    pub screens: &'a Screens,
    pub show_files: bool,
    /// How many files are being copied, and what part of them is done.
    pub copying: Option<(usize, f32)>,
    pub show_chat: bool,
    /// There are messages that the user has not seen.
    pub unread: bool,
    pub sound: bool,
    /// There is a call, or about to be one.
    pub call: bool,
    /// From 0 to 1.
    pub volume: f32,
    /// Of the other computer's own keyboard and mouse, once it is known.
    pub lock: Option<InputLock>,
}

impl Status<'_> {
    fn controls(&self) -> bool {
        self.mode == Mode::Controlling && !self.asking
    }

    /// When something works that needs control, for the end of a sentence. Empty if it does now.
    fn later(&self) -> String {
        match other_in_control(self.everyone) {
            _ if self.controls() => String::new(),
            Some(other) => format!(" once {} hands over control to you", people::name(other)),
            None => " once you take control".to_owned(),
        }
    }
}

pub(crate) enum Action {
    Leave,
    ToggleFullScreen,
    ToggleFiles,
    ToggleChat,
    ToggleSound,
    /// Start a call, or end it.
    ToggleCall,
    /// They want something that needs control.
    Refused,
    SetVolume(f32),
    SetMode(Mode),
    SelectScreen(usize),
    /// Lock the other computer's own keyboard and mouse, or unlock them.
    LockInput(bool),
    /// Undo or clear.
    Mark(Mark),
}

pub(crate) struct Bar {
    visibility: Visibility,
    /// From the last time it was shown, each row for itself.
    size: Vec2,
    tools: Vec2,
    /// How wide the tools are in one row.
    full_tools: f32,
    /// How wide it is with everything in it, and without the words.
    full_width: f32,
    compact_width: f32,
    middle: f32,
    /// How many people are connected.
    people: usize,
    /// Open at least until then.
    introduced: Instant,
}

impl Bar {
    pub fn new() -> Self {
        Self {
            visibility: Visibility::default(),
            size: vec2(420.0, 46.0),
            tools: Vec2::ZERO,
            full_tools: 0.0,
            full_width: 0.0,
            compact_width: 0.0,
            middle: 0.0,
            people: 0,
            introduced: Instant::now(),
        }
    }

    /// Shows it for a moment, so that the user knows that it is there.
    pub fn introduce(&mut self, time: Duration) {
        self.introduced = self.introduced.max(Instant::now() + time);
    }

    /// How high it is, also while it is hidden.
    pub fn height(&self) -> f32 {
        self.size.y
    }

    /// Shows it over `picture`, which is where the other computer's screen goes.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        picture: Rect,
        status: &Status,
        options: &mut Options,
        pen: &mut Pen,
    ) -> Option<Action> {
        let introduction = self.introduced.saturating_duration_since(Instant::now());
        if !introduction.is_zero() {
            ctx.request_repaint_after(introduction);
        }
        let pointer = ctx.input(|i| i.pointer.latest_pos());
        Clicks::follow(ctx);
        let window = ctx.content_rect();
        // Each row fits into the window for itself.
        let row = |middle: f32, size: Vec2, top: f32| {
            Align2::CENTER_TOP.anchor_size(pos2(within(window, middle, size.x), top), size)
        };
        let (size, tools_size) = (self.size, self.tools);
        let place = |middle: f32| {
            let bar = row(middle, size, picture.top());
            if tools_size == Vec2::ZERO { bar } else { bar.union(row(middle, tools_size, bar.bottom())) }
        };
        // Stays where it is while it is used. Opening the files makes the picture narrower, and moving the bar
        // then would put another button under the pointer: the one that disconnects.
        let in_use = self.visibility.open
            && (Popup::is_any_open(ctx) || pointer.is_some_and(|pos| near(place(self.middle), pos)));
        if !in_use {
            self.middle = picture.center().x;
        }
        let around = Surroundings {
            pointer,
            dragging: ctx.input(|i| i.pointer.any_down()) || pen.is_drawing(),
            bar: place(self.middle),
            in_window: !status.fullscreen,
            keep: !status.active || options.pinned || !introduction.is_zero() || Popup::is_any_open(ctx),
        };
        if let Some(wait) = self.visibility.update(Instant::now(), &around) {
            ctx.request_repaint_after(wait);
        }
        let shown = ctx.animate_bool_with_time(egui::Id::unique("bar"), self.visibility.open, 0.15);
        if status.active && shown < 1.0 {
            // They still only watch while they wait.
            let mode = if status.asking { Mode::Viewing } else { status.mode };
            paint_line(ctx, picture, mode.color(), status.unread);
        }
        if shown == 0.0 {
            return None;
        }
        let hidden = (1.0 - shown) * (self.size.y + self.tools.y + 8.0);
        let top = row(self.middle, self.size, picture.top() - hidden).center_top();
        let fit = if self.full_width <= window.width() {
            Fit::Full
        } else if self.compact_width <= window.width() {
            Fit::Compact
        } else {
            Fit::TwoRows
        };
        let area =
            floating(ctx, "session bar", top, |ui| contents(ui, status, options, fit, window.width() - 16.0));
        let before = std::mem::replace(&mut self.size, area.response.rect.size());
        let people = status.everyone.people.len();
        if std::mem::replace(&mut self.people, people) != people {
            // Everything can fit now, or not any more.
            (self.full_width, self.compact_width) = (0.0, 0.0);
            if in_use {
                // Somebody has come or left. The right end stays where it is, because it has the button that disconnects.
                self.middle -= (self.size.x - before.x) / 2.0;
            }
        }
        match fit {
            Fit::Full => self.full_width = self.size.x,
            Fit::Compact => self.compact_width = self.size.x,
            Fit::TwoRows => {}
        }
        let mut action = area.inner;
        if status.active && status.mode == Mode::Pointing {
            let two_rows = self.full_tools > window.width();
            let below = row(self.middle, self.tools, top.y + self.size.y).center_top();
            let tools =
                floating(ctx, "session tools", below, |ui| tools(ui, pen, status.everyone.color(), two_rows));
            action = action.or(tools.inner);
            self.tools = tools.response.rect.size();
            if !two_rows {
                self.full_tools = self.tools.x;
            }
        } else {
            self.tools = Vec2::ZERO;
        }
        action
    }
}

/// How the bar fits into the window.
#[derive(Clone, Copy, PartialEq)]
enum Fit {
    Full,
    /// Without the words.
    Compact,
    /// Also with the modes in a row of their own.
    TwoRows,
}

/// A row of buttons in front of everything, below `top` and centered on it.
fn floating<R>(
    ctx: &egui::Context,
    id: &str,
    top: Pos2,
    contents: impl FnOnce(&mut Ui) -> R,
) -> egui::InnerResponse<R> {
    egui::Area::new(egui::Id::unique(id))
        .order(egui::Order::Foreground)
        .pivot(Align2::CENTER_TOP)
        .fixed_pos(top)
        .constrain(false)
        .fade_in(false)
        .show(ctx, |ui| {
            // On top of the other computer's screen it looks the same in light and dark mode.
            *ui.visuals_mut() = egui::Visuals::dark();
            egui::Frame::new()
                .fill(BACKGROUND)
                .stroke(Stroke::new(1.0, OUTLINE))
                .corner_radius(10.0)
                .inner_margin(4.0)
                // Part of the row, so that a click right at the edge does not go to the other computer.
                .outer_margin(Margin { top: 4, ..Margin::ZERO })
                .shadow(ui.visuals().popup_shadow)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        contents(ui)
                    })
                    .inner
                })
                .inner
        })
}

/// Finds out which button of the bar was clicked. egui decides that by where the pointer is at the end of a
/// frame. With a quick movement that can be a button of the bar, although the click was on the other computer's
/// screen, or the other way around. This goes by the buttons that the user saw when it happened.
#[derive(Clone, Default)]
pub(crate) struct Clicks {
    /// The buttons that are visible, and those that will be with this frame.
    visible: Vec<Button>,
    next: Vec<Button>,
    /// The one that is held down.
    pressed: Option<egui::Id>,
    /// Those that were clicked in this frame.
    clicked: Vec<egui::Id>,
}

#[derive(Clone)]
struct Button {
    /// Made from its name.
    id: egui::Id,
    layer: egui::LayerId,
    area: Rect,
}

impl Clicks {
    fn with<R>(ctx: &egui::Context, act: impl FnOnce(&mut Self) -> R) -> R {
        ctx.data_mut(|data| act(data.get_temp_mut_or_default(egui::Id::unique("clicks of the bar"))))
    }

    /// Has to be called once in each frame, before anything of the bar is shown or moved.
    fn follow(ctx: &egui::Context) {
        let events = ctx.input(|i| i.events.clone());
        let mut clicks = Self::with(ctx, std::mem::take);
        clicks.visible = std::mem::take(&mut clicks.next);
        clicks.clicked.clear();
        for event in &events {
            clicks.add(event, |pos| ctx.layer_id_at(pos));
        }
        Self::with(ctx, |all| *all = clicks);
    }

    fn add(&mut self, event: &egui::Event, front: impl Fn(Pos2) -> Option<egui::LayerId>) {
        match event {
            egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, .. } => {
                let is_there =
                    |button: &&Button| button.area.contains(*pos) && front(*pos) == Some(button.layer);
                let button = self.visible.iter().find(is_there).map(|button| button.id);
                if *pressed {
                    self.pressed = button;
                } else if self.pressed.take().is_some_and(|pressed| Some(pressed) == button) {
                    self.clicked.extend(button);
                }
            }
            // It can be let go somewhere else then, without us hearing of it.
            egui::Event::WindowFocused(false) => self.pressed = None,
            _ => {}
        }
    }

    /// Says where a button is now, and returns whether it was clicked. Each one needs its own name.
    pub fn on(name: impl Hash + Debug, response: &Response) -> bool {
        let id = egui::Id::unique(name);
        let button = Button { id, layer: response.layer_id, area: response.rect };
        Self::with(&response.ctx, |clicks| {
            clicks.next.push(button);
            clicks.clicked.contains(&id)
        })
    }
}

/// What to point and draw with.
fn tools(ui: &mut Ui, pen: &mut Pen, color: MarkColor, two_rows: bool) -> Option<Action> {
    if two_rows {
        return ui
            .vertical(|ui| {
                ui.horizontal(|ui| shapes(ui, pen, color));
                ui.horizontal(|ui| drawings(ui, pen, color)).inner
            })
            .inner;
    }
    shapes(ui, pen, color);
    separator(ui);
    drawings(ui, pen, color)
}

fn shapes(ui: &mut Ui, pen: &mut Pen, color: MarkColor) {
    for (tool, icon, tip) in [
        (Tool::Ping, icons::HERE, "Point. Click to say \"here\"."),
        (Tool::Draw(Shape::Pen), icons::PEN, "Draw freely"),
        (Tool::Draw(Shape::Line), icons::LINE, "Line"),
        (Tool::Draw(Shape::Arrow), icons::ARROW, "Arrow"),
        (Tool::Draw(Shape::Box), icons::BOX, "Box"),
        (Tool::Draw(Shape::Circle), icons::CIRCLE, "Circle"),
    ] {
        let look = if pen.tool == tool { Look::Chosen(color) } else { Look::Plain };
        if Clicks::on(tip, &button(ui, icon, look, tip)) {
            pen.tool = tool;
        }
    }
}

/// What they look like, and what to do with those that are there.
fn drawings(ui: &mut Ui, pen: &mut Pen, color: MarkColor) -> Option<Action> {
    own_color(ui, color);
    let (look, tip) = if pen.fades {
        (Look::On, "Drawings fade after 4 seconds")
    } else {
        (Look::Off, "Drawings stay until you clear them")
    };
    if Clicks::on("fade", &button(ui, icons::FADE, look, tip)) {
        pen.fades = !pen.fades;
    }
    let undo = Clicks::on("undo", &button(ui, icons::UNDO, Look::Plain, "Undo the last one"));
    let clear = Clicks::on("clear", &button(ui, icons::CLEAR, Look::Plain, "Clear everything"));
    undo.then_some(Mark::Undo).or(clear.then_some(Mark::Clear)).map(Action::Mark)
}

/// Only shows it. The other computer chooses it, so that no two people have the same.
fn own_color(ui: &mut Ui, color: MarkColor) {
    let (rect, response) = ui.allocate_exact_size(vec2(26.0, HEIGHT), Sense::hover());
    let edge = Stroke::new(1.5, rgb(color.edge()));
    ui.painter().circle(rect.center(), 8.0, rgb(color.rgb()), edge);
    let tip = format!("Your pointer and drawings there are {}", color.name());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, &tip));
    response.on_hover_text(&tip);
}

/// Says what the mode is while the bar is hidden, and whether there is something to read.
fn paint_line(ctx: &egui::Context, picture: Rect, color: Color32, unread: bool) {
    let width = (picture.width() * 0.19).clamp(100.0, 220.0);
    let line = Rect::from_min_size(picture.center_top() - vec2(width / 2.0, 0.0), vec2(width, 4.0));
    let corners = CornerRadius { sw: 4, se: 4, ..CornerRadius::ZERO };
    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Middle, egui::Id::unique("mode line")));
    painter.rect_filled(line.expand(1.0), corners, Color32::from_black_alpha(90));
    painter.rect_filled(line, corners, color);
    if unread {
        let below = line.center_bottom() + vec2(0.0, 7.0);
        painter.circle(below, 5.0, UNREAD, Stroke::new(1.5, Color32::from_black_alpha(160)));
    }
}

fn contents(ui: &mut Ui, status: &Status, options: &mut Options, fit: Fit, room: f32) -> Option<Action> {
    if fit == Fit::Full {
        ui.add_space(8.0);
        ui.scope(|ui| {
            ui.set_max_width(170.0);
            let name = egui::RichText::new(status.name).strong().color(Color32::WHITE);
            let name = ui.add(egui::Label::new(name).truncate().selectable(false));
            if status.active {
                name.on_hover_text(format!("{} pictures per second", status.fps));
            }
        });
        ui.add_space(8.0);
    }
    if !status.active {
        return buttons(ui, status, options);
    }
    if fit == Fit::TwoRows {
        let rows = ui.vertical(|ui| {
            let mode = ui.horizontal(|ui| {
                let mode = mode_switch(ui, status, true);
                people_button(ui, status.everyone);
                mode
            });
            let mode = mode.inner;
            // And more than one row for the rest, if it has to be.
            ui.set_max_width(room);
            let action = ui.horizontal_wrapped(|ui| buttons(ui, status, options)).inner;
            mode.map(Action::SetMode).or(action)
        });
        return rows.inner;
    }
    let mode = mode_switch(ui, status, fit == Fit::Compact);
    people_button(ui, status.everyone);
    separator(ui);
    let action = buttons(ui, status, options);
    mode.map(Action::SetMode).or(action)
}

/// Everything but the name and the modes.
fn buttons(ui: &mut Ui, status: &Status, options: &mut Options) -> Option<Action> {
    let mut action = None;
    if status.active {
        if status.screens.all.len() > 1
            && let Some(screen) = screen_list(ui, status)
        {
            action = Some(Action::SelectScreen(screen));
        }
        quality_list(ui, options);
        if Clicks::on("files", &files_button(ui, status)) {
            action = Some(Action::ToggleFiles);
        }
        if Clicks::on("chat", &chat_button(ui, status)) {
            action = Some(Action::ToggleChat);
        }
        action = call_button(ui, status).or(action);
        action = sound_buttons(ui, status).or(action);
        toggles(ui, status, options);
        if let Some(lock) = &status.lock
            && Clicks::on("lock", &lock_button(ui, lock, status))
        {
            action = Some(Action::LockInput(!lock.locked));
        }
        separator(ui);
    }
    let tip = if options.pinned { "The bar stays open" } else { "Keep the bar open" };
    let look = if options.pinned { Look::On } else { Look::Dimmed };
    if Clicks::on("pin", &button(ui, icons::PIN, look, tip)) {
        options.pinned = !options.pinned;
    }
    let (icon, tip) = if status.fullscreen {
        (icons::WINDOW, "Leave full screen")
    } else {
        (icons::FULL_SCREEN, "Full screen")
    };
    if Clicks::on("full screen", &button(ui, icon, Look::Plain, tip)) {
        action = Some(Action::ToggleFullScreen);
    }
    if Clicks::on("leave", &button(ui, icons::LEAVE, Look::Leave, "Disconnect")) {
        action = Some(Action::Leave);
    }
    action
}

/// Clipboard and shortcuts. They only work while controlling, but can be changed before that.
fn toggles(ui: &mut Ui, status: &Status, options: &mut Options) {
    let (controlling, later) = (status.controls(), status.later());
    let look = |on| match (on, controlling) {
        (true, true) => Look::On,
        (true, false) => Look::Dimmed,
        (false, _) => Look::Off,
    };
    let tip = if options.share_clipboard {
        format!("Clipboard: text copied on one computer can be pasted on the other{later}")
    } else {
        "Clipboard: not shared".to_owned()
    };
    if Clicks::on("clipboard", &button(ui, icons::CLIPBOARD, look(options.share_clipboard), &tip)) {
        options.share_clipboard = !options.share_clipboard;
    }
    if !options.can_send_shortcuts {
        return;
    }
    let paused = options.send_shortcuts && options.shortcuts_released && controlling;
    let tip = if paused {
        "Shortcuts: paused. Tap Right Ctrl to send them again.".to_owned()
    } else if options.send_shortcuts {
        format!("Shortcuts: Alt+Tab and the like go to the other computer{later}. Tap Right Ctrl to pause.")
    } else {
        "Shortcuts: Alt+Tab and the like stay on this computer".to_owned()
    };
    let keys = button(ui, icons::KEYBOARD, look(options.send_shortcuts), &tip);
    if paused {
        let dot = keys.rect.right_top() + vec2(-8.0, 8.0);
        ui.painter().circle(dot, 4.0, PAUSED, Stroke::new(2.0, ON));
    }
    if Clicks::on("shortcuts", &keys) {
        options.send_shortcuts = !options.send_shortcuts;
    }
}

/// Says how things are there, also if locking is not possible. A click then still asks for it, because that can change.
fn lock_button(ui: &mut Ui, lock: &InputLock, status: &Status) -> Response {
    let (what, but) = match &lock.can {
        Lockable::KeyboardAndMouse => ("keyboard and mouse", String::new()),
        Lockable::OnlyMouse(why) => ("mouse", format!(". Its keyboard keeps working: {why}")),
        Lockable::Nothing(why) => {
            let tip = format!("Lock: not possible for the other computer's own keyboard and mouse: {why}");
            return button(ui, icons::LOCK, Look::Off, &tip);
        }
    };
    let later = status.later();
    let (look, tip) = match (lock.locked, status.controls()) {
        (true, true) => (Look::On, format!("Lock: only you can use the other computer's {what}{but}")),
        (true, false) => (Look::Dimmed, format!("Lock: the other computer's own {what} is turned off{but}")),
        (false, true) => (Look::Plain, format!("Lock: turn off the other computer's own {what}{but}")),
        (false, false) => {
            (Look::Dimmed, format!("Lock: turn off the other computer's own {what}{later}{but}"))
        }
    };
    button(ui, icons::LOCK, look, &tip)
}

fn files_button(ui: &mut Ui, status: &Status) -> Response {
    let tip = match status.copying {
        Some((count, part)) => format!("Files: copying {count}, {:.0}%", part * 100.0),
        None => "Files: copy between this and the other computer".to_owned(),
    };
    let look = if status.show_files { Look::On } else { Look::Plain };
    let files = button(ui, icons::FOLDER, look, &tip);
    if let Some((_, part)) = status.copying {
        let track = Rect::from_min_max(
            files.rect.left_bottom() + vec2(7.0, -6.0),
            files.rect.right_bottom() + vec2(-7.0, -3.0),
        );
        let done = track.with_max_x(egui::lerp(track.x_range(), part));
        ui.painter().rect_filled(track, 1.5, Color32::from_rgb(74, 80, 90));
        ui.painter().rect_filled(done, 1.5, Color32::from_rgb(90, 165, 255));
    }
    files
}

fn chat_button(ui: &mut Ui, status: &Status) -> Response {
    let tip = match status.everyone.people.len() {
        _ if status.unread => "Chat: there is a new message",
        0 | 1 => "Chat: write to the other person",
        _ => "Chat: write to everybody",
    };
    let look = if status.show_chat { Look::On } else { Look::Plain };
    let chat = button(ui, icons::CHAT, look, tip);
    if status.unread {
        let dot = chat.rect.right_top() + vec2(-8.0, 8.0);
        ui.painter().circle(dot, 5.0, UNREAD, Stroke::new(2.0, BACKGROUND));
    }
    chat
}

/// Also works for those who only watch, because everybody gets a picture of their own.
fn quality_list(ui: &mut Ui, options: &mut Options) {
    let all = [
        (Quality::Auto, "Auto", "Follows the connection"),
        (Quality::Best, "Best", "Sharpest, but can lag"),
        (Quality::Balanced, "Balanced", "Less data"),
        (Quality::Low, "Low data", "For bad connections"),
    ];
    let name = all.iter().find(|(quality, ..)| *quality == options.quality).map_or("", |(_, name, _)| name);
    let button = button(ui, icons::QUALITY, Look::Plain, &format!("Picture quality: {name}"));
    let toggle = Clicks::on("quality", &button).then_some(egui::SetOpenCommand::Toggle);
    Popup::menu(&button).open_memory(toggle).gap(8.0).show(|ui| {
        for (quality, name, what) in all {
            let text = egui::WidgetText::from(name);
            let entry = ui.add(
                egui::Button::selectable(quality == options.quality, text)
                    .right_text(egui::RichText::new(what).color(DIMMED)),
            );
            if Clicks::on(("quality", quality), &entry) {
                options.quality = quality;
                ui.close();
            }
        }
    });
}

/// Turns the sound on and off, and has a list with the volume next to that.
fn sound_buttons(ui: &mut Ui, status: &Status) -> Option<Action> {
    let (look, tip) = match (status.sound, status.call) {
        (true, true) => (Look::Dimmed, "Sound: comes back after the call, because you would hear yourself"),
        // It is off for everybody then.
        (true, false) if status.everyone.call.is_some() => (Look::Dimmed, "Sound: comes back after the call"),
        (true, false) => (Look::On, "Sound: you hear what the other computer plays"),
        (false, _) => (Look::Off, "Sound: off"),
    };
    let toggled = Clicks::on("sound", &button(ui, icons::SPEAKER, look, tip));
    let arrow = narrow_button(ui, icons::EXPANDED, "Volume");
    let open = Clicks::on("volume", &arrow).then_some(egui::SetOpenCommand::Toggle);
    let mut volume = status.volume * 100.0;
    Popup::menu(&arrow)
        .open_memory(open)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .gap(8.0)
        .show(|ui| ui.add(egui::Slider::new(&mut volume, 0.0..=100.0).fixed_decimals(0).suffix("%")));
    let changed = (volume != status.volume * 100.0).then_some(Action::SetVolume(volume / 100.0));
    toggled.then_some(Action::ToggleSound).or(changed)
}

/// Belongs to the button before it.
fn narrow_button(ui: &mut Ui, icon: Icon, tip: &str) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(16.0, HEIGHT), Sense::click());
    let (fill, color) = if response.hovered() { (HOVERED, TEXT) } else { (BACKGROUND, DIMMED) };
    ui.painter().rect_filled(rect, 5.0, fill);
    icons::paint(ui.painter(), Rect::from_center_size(rect.center(), Vec2::splat(12.0)), icon, color);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tip));
    response.on_hover_text(tip)
}

fn screen_list(ui: &mut Ui, status: &Status) -> Option<usize> {
    let screens = status.screens;
    let number = |ui: &Ui, button: &Response, color| {
        let middle = button.rect.center() - vec2(0.0, 2.0);
        let font = egui::FontId::proportional(10.0);
        ui.painter().text(middle, Align2::CENTER_CENTER, screens.selected + 1, font, color);
    };
    if let Some(other) = other_in_control(status.everyone) {
        let tip = format!("Screens: everybody sees the one that {} chooses", people::name(other));
        let button = button(ui, icons::SCREEN, Look::Dimmed, &tip);
        number(ui, &button, DIMMED);
        return None;
    }
    let tip = format!("Choose a screen (showing {} of {})", screens.selected + 1, screens.all.len());
    let button = button(ui, icons::SCREEN, Look::Plain, &tip);
    number(ui, &button, TEXT);
    let mut chosen = None;
    let toggle = Clicks::on("screens", &button).then_some(egui::SetOpenCommand::Toggle);
    Popup::menu(&button).open_memory(toggle).gap(8.0).show(|ui| {
        for (index, screen) in screens.all.iter().enumerate() {
            let text = format!("Screen {} ({}x{})", index + 1, screen.width, screen.height);
            let entry = ui.selectable_label(index == screens.selected, text);
            if Clicks::on(("screen", index), &entry) {
                chosen = (index != screens.selected).then_some(index);
                ui.close();
            }
        }
    });
    chosen
}

/// Who is connected, with a list of their names. Only there if the user is not alone.
fn people_button(ui: &mut Ui, everyone: &Everyone) {
    /// More would take too much room.
    const MOST: usize = 4;
    const STEP: f32 = 23.0;
    let people = &everyone.people;
    if people.len() < 2 {
        return;
    }
    let more = people.len().saturating_sub(MOST);
    let more_width = if more > 0 { 22.0 } else { 0.0 };
    let width = 18.0 + STEP * people.len().min(MOST) as f32 + more_width;
    let (rect, response) = ui.allocate_exact_size(vec2(width, HEIGHT), Sense::click());
    let fill = if response.hovered() { HOVERED } else { BACKGROUND };
    ui.painter().rect_filled(rect, 7.0, fill);
    let center = |index: usize| rect.left_center() + vec2(18.0 + STEP * index as f32, 0.0);
    let controls = |person: &Participant| everyone.controls == Some(person.number);
    let shown = || people.iter().take(MOST).enumerate();
    // Whoever controls comes last, so that nobody covers the arrow.
    for (index, person) in shown().filter(|(_, person)| !controls(person)) {
        avatar(ui.painter(), center(index), 11.0, person, false, fill);
    }
    for (index, person) in shown().filter(|(_, person)| controls(person)) {
        avatar(ui.painter(), center(index), 11.0, person, true, fill);
    }
    if more > 0 {
        let font = egui::FontId::proportional(13.0);
        ui.painter().text(center(MOST), Align2::CENTER_CENTER, format!("+{more}"), font, TEXT);
    }
    let tip = people::summary(everyone);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &tip));
    let toggle = Clicks::on("people", &response).then_some(egui::SetOpenCommand::Toggle);
    Popup::menu(&response)
        .open_memory(toggle)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .gap(8.0)
        .show(|ui| people::list(ui, everyone));
    response.on_hover_text(tip);
}

fn call_button(ui: &mut Ui, status: &Status) -> Option<Action> {
    let Everyone { you, call, .. } = status.everyone;
    let other = call.filter(|number| number != you).and_then(|number| people::find(status.everyone, number));
    let (look, tip, action) = if status.call {
        (Look::On, "Call: hang up".to_owned(), Action::ToggleCall)
    } else if !status.controls() {
        let tip = format!("Call: talk to the other person{}", status.later());
        (Look::Dimmed, tip, Action::Refused)
    } else if let Some(other) = other {
        // The other computer says the same if they try it anyway.
        let tip = format!("Call: {} is talking to the other person already", people::name(other));
        (Look::Dimmed, tip, Action::ToggleCall)
    } else {
        (Look::Plain, "Call: talk to the other person, if they want to".to_owned(), Action::ToggleCall)
    };
    Clicks::on("call", &button(ui, icons::PHONE, look, &tip)).then_some(action)
}

/// Returns the mode that the user has chosen, if it is another one.
fn mode_switch(ui: &mut Ui, status: &Status, compact: bool) -> Option<Mode> {
    let frame = egui::Frame::new().fill(Color32::from_rgb(16, 18, 21)).corner_radius(8.0).inner_margin(2.0);
    frame
        .show(ui, |ui| Mode::ALL.into_iter().filter(|mode| mode_button(ui, *mode, status, compact)).last())
        .inner
}

/// One part of the switch, which has a label only while it is on. Returns whether it was turned on.
fn mode_button(ui: &mut Ui, mode: Mode, status: &Status, compact: bool) -> bool {
    let (on, is_asking) = (status.mode == mode, status.asking && mode == Mode::Controlling);
    let other = other_in_control(status.everyone).map(people::name);
    let (ask, wait);
    let (icon, name, tip, tip_on) = match mode {
        Mode::Viewing => {
            let tip = if status.asking { "Cancel, and only view" } else { "Only view" };
            (icons::EYE, "Viewing", tip, "Your mouse and keyboard do nothing on the other computer")
        }
        Mode::Pointing => (
            icons::HERE,
            "Pointing",
            "Point and draw",
            "The other person sees your pointer and what you draw. Nothing gets clicked.",
        ),
        Mode::Controlling if let Some(other) = &other => {
            ask = format!("Ask {other} for control");
            wait = format!("Waiting for {other}");
            (icons::POINTER, if is_asking { "Asking" } else { "Controlling" }, ask.as_str(), wait.as_str())
        }
        Mode::Controlling => (
            icons::POINTER,
            "Controlling",
            "Take control",
            "Your mouse and keyboard work on the other computer",
        ),
    };
    let font = egui::FontId::proportional(14.0);
    let label = (on && !compact).then(|| ui.painter().layout_no_wrap(name.to_owned(), font, Color32::WHITE));
    let width = ICON + 16.0 + label.as_ref().map_or(0.0, |label| label.size().x + 9.0);
    let (rect, response) = ui.allocate_exact_size(vec2(width, HEIGHT - 4.0), Sense::click());
    let fill = match (on, response.hovered()) {
        (true, _) if is_asking => HOVERED,
        (true, _) => mode.color(),
        (false, true) => HOVERED,
        (false, false) => Color32::TRANSPARENT,
    };
    ui.painter().rect_filled(rect, 6.0, fill);
    let icon_area =
        Rect::from_center_size(pos2(rect.left() + 8.0 + ICON / 2.0, rect.center().y), Vec2::splat(ICON));
    icons::paint(ui.painter(), icon_area, icon, if on { Color32::WHITE } else { DIMMED });
    if let Some(label) = label {
        let at = pos2(icon_area.right() + 6.0, rect.center().y - label.size().y / 2.0);
        ui.painter().galley(at, label, Color32::WHITE);
    }
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, on, name));
    let clicked = Clicks::on(mode, &response) && !on;
    response.on_hover_text(if on { tip_on } else { tip });
    clicked
}

#[derive(Clone, Copy, PartialEq)]
enum Look {
    Plain,
    On,
    /// The one of several that is used. It draws in this color.
    Chosen(MarkColor),
    /// Crossed out.
    Off,
    Dimmed,
    /// Red under the pointer.
    Leave,
}

fn button(ui: &mut Ui, icon: Icon, look: Look, tip: &str) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(HEIGHT), Sense::click());
    let fill = match look {
        Look::Chosen(color) => rgb(color.rgb()),
        Look::Leave if response.hovered() => LEAVING,
        _ if response.hovered() => HOVERED,
        Look::On => ON,
        _ => BACKGROUND,
    };
    let color = match look {
        Look::Off | Look::Dimmed => DIMMED,
        Look::On => Color32::from_rgb(207, 227, 255),
        Look::Chosen(color) => rgb(color.edge()),
        Look::Plain | Look::Leave => TEXT,
    };
    ui.painter().rect_filled(rect, 7.0, fill);
    if let Look::Chosen(_) = look {
        // A dark one would hardly be different from the bar.
        ui.painter().rect_stroke(rect, 7.0, Stroke::new(1.5, color), egui::StrokeKind::Inside);
    }
    let area = Rect::from_center_size(rect.center(), Vec2::splat(ICON));
    icons::paint(ui.painter(), area, icon, color);
    if look == Look::Off {
        icons::cross_out(ui.painter(), area, color, fill);
    }
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tip));
    response.on_hover_text(tip)
}

fn separator(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(11.0, HEIGHT), Sense::hover());
    ui.painter().vline(rect.center().x, rect.shrink(7.0).y_range(), Stroke::new(1.0, OUTLINE));
}

#[cfg(test)]
mod tests {
    use super::*;

    const BAR: Rect = Rect { min: pos2(300.0, 0.0), max: pos2(700.0, 46.0) };

    #[test]
    fn clicks_count_for_the_visible_button() {
        let layer = |name: &str| egui::LayerId::new(egui::Order::Foreground, egui::Id::unique(name));
        let button = |name: &str, left: f32| Button {
            id: egui::Id::unique(name),
            layer: layer("bar"),
            area: Rect::from_min_size(pos2(left, 0.0), vec2(34.0, 34.0)),
        };
        let bar = [button("files", 100.0), button("leave", 140.0)];
        let (files, leave, picture) = (pos2(110.0, 10.0), pos2(150.0, 10.0), pos2(110.0, 200.0));
        let event = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        // What is visible at the press and at the release, and which click comes out of it.
        let click = |at_press: &[Button], press, at_release: &[Button], release, name: Option<&str>| {
            let mut clicks = Clicks { visible: at_press.to_vec(), ..Clicks::default() };
            clicks.add(&event(press, true), |_| Some(layer("bar")));
            assert!(clicks.clicked.is_empty());
            clicks.visible = at_release.to_vec();
            clicks.add(&event(release, false), |_| Some(layer("bar")));
            // Where the pointer goes after that, or clicks elsewhere, do not matter.
            clicks.add(&egui::Event::PointerMoved(picture), |_| None);
            clicks.add(&event(picture, true), |_| None);
            clicks.add(&event(picture, false), |_| None);
            assert_eq!(clicks.clicked, name.map(egui::Id::unique).into_iter().collect::<Vec<_>>());
        };
        click(&bar, files, &bar, files, Some("files"));
        click(&bar, files, &bar, leave, None);
        click(&bar, files, &bar, picture, None);
        click(&bar, picture, &bar, leave, None);
        // The bar was not there yet.
        click(&[], leave, &bar, leave, None);
        // It has moved in the meantime.
        click(&bar, files, &[button("leave", 100.0)], files, None);

        // Something else is in front.
        let mut clicks = Clicks { visible: bar.to_vec(), ..Clicks::default() };
        for pressed in [true, false] {
            clicks.add(&event(files, pressed), |_| Some(layer("list")));
        }
        // The window lost the focus while the button was held.
        clicks.add(&event(leave, true), |_| Some(layer("bar")));
        clicks.add(&egui::Event::WindowFocused(false), |_| None);
        clicks.add(&event(leave, false), |_| Some(layer("bar")));
        assert!(clicks.clicked.is_empty());
    }

    struct Test {
        visibility: Visibility,
        now: Instant,
        around: Surroundings,
    }

    impl Test {
        fn new(in_window: bool) -> Self {
            let around = Surroundings { pointer: None, dragging: false, bar: BAR, in_window, keep: false };
            Self { visibility: Visibility::default(), now: Instant::now(), around }
        }

        /// Puts the pointer somewhere, lets time pass, and returns whether the bar is open then.
        fn at(&mut self, pointer: impl Into<Option<Pos2>>, milliseconds: u64) -> bool {
            self.around.pointer = pointer.into();
            self.visibility.update(self.now, &self.around);
            self.now += Duration::from_millis(milliseconds);
            self.visibility.update(self.now, &self.around);
            self.visibility.open
        }
    }

    #[test]
    fn does_not_stick_out_of_the_window() {
        let window = Rect::from_min_size(pos2(0.0, 0.0), vec2(700.0, 400.0));
        assert_eq!(within(window, 160.0, 500.0), 250.0);
        assert_eq!(within(window, 960.0, 500.0), 450.0);
        assert_eq!(within(window, 300.0, 500.0), 300.0);
        assert_eq!(within(window, 100.0, 900.0), 250.0);
    }

    #[test]
    fn opens_when_the_pointer_rests_at_the_edge() {
        let mut test = Test::new(false);
        assert!(!test.at(pos2(500.0, 300.0), 1000));
        assert!(!test.at(pos2(500.0, 0.0), 200), "moving past");
        assert!(!test.at(pos2(500.0, 30.0), 1000), "near the edge");
        assert!(!test.at(pos2(100.0, 0.0), 1000), "to the side of the bar");
        assert!(test.at(pos2(500.0, 0.0), 260));
        // Using it, and coming back in time.
        assert!(test.at(pos2(690.0, 30.0), 5000));
        assert!(test.at(pos2(500.0, 200.0), 400));
        assert!(test.at(pos2(500.0, 20.0), 5000));
        assert!(!test.at(pos2(500.0, 200.0), 460));
    }

    #[test]
    fn does_not_open_while_moving_along_the_edge() {
        let mut test = Test::new(false);
        for x in (300..700).step_by(40) {
            assert!(!test.at(pos2(x as f32, 0.0), 100));
        }
        assert!(test.at(pos2(670.0, 0.0), 260));
    }

    #[test]
    fn stays_away_while_dragging() {
        let mut test = Test::new(false);
        test.around.dragging = true;
        assert!(!test.at(pos2(500.0, 0.0), 5000));
        test.around.dragging = false;
        assert!(test.at(pos2(500.0, 0.0), 260));
    }

    #[test]
    fn opens_when_the_pointer_leaves_a_window_at_the_top() {
        let mut test = Test::new(true);
        assert!(!test.at(pos2(500.0, 40.0), 10));
        assert!(test.at(None, 260));
        assert!(!test.at(pos2(500.0, 200.0), 460));
        assert!(!test.at(None, 5000), "left somewhere else");
        // On its way to another window.
        let mut test = Test::new(true);
        assert!(!test.at(pos2(500.0, 5.0), 20));
        assert!(test.at(None, 1400));
        assert!(test.at(None, 200));
        assert!(!test.at(None, 460));
        assert!(!test.at(None, 60_000));
        // In full screen it has gone to another screen.
        let mut test = Test::new(false);
        assert!(!test.at(pos2(500.0, 2.0), 10));
        assert!(!test.at(None, 5000));
    }

    #[test]
    fn stays_while_something_keeps_it() {
        let mut test = Test::new(false);
        test.around.keep = true;
        assert!(test.at(pos2(500.0, 300.0), 5000));
        test.around.keep = false;
        assert!(test.at(pos2(500.0, 300.0), 400));
        assert!(!test.at(pos2(500.0, 300.0), 60));
    }
}
