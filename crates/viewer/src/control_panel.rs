//! What lies over the picture when several people want to control the same computer: the question to whoever has control,
//! the waiting of who has asked, and the news that someone has lost it.
//!
//! The question comes while the user types and clicks on the picture. None of that may count as an answer, and no answer
//! may reach the other computer.

use std::time::{Duration, Instant};

use cleandesk_proto::{ControlRequest, Everyone, Participant};
use eframe::egui::{
    self, Align, Align2, Color32, FontId, Id, Label, LayerId, Order, Pos2, Rect, Response, RichText, Sense,
    Stroke, StrokeKind, Ui, pos2, text::LayoutJob, vec2,
};

use crate::bar::{BACKGROUND, Clicks, OUTLINE, VIEWING};
use crate::icons;
use crate::people::{avatar, find, name, origin, other_in_control};
use crate::theme::medium;

/// How long the buttons have to be in the same place before they do something. Until then, a click there was meant for
/// what was there before.
const TOO_SOON: Duration = Duration::from_millis(700);
/// How long an agent waits for an answer, in milliseconds. Only for the length of the line that shows it.
const ANSWER_TIME: f32 = 10_000.0;
/// How many requests are shown at once. There are never more, because not more people can connect.
const ROWS: usize = 3;
const WIDTH: f32 = 380.0;
/// For several requests. Most names then fit into one line, so that there is room for all of them in a small window.
const WIDE: f32 = 560.0;
/// How high one request is, about.
const ROW: f32 = 100.0;
/// How far the pointer has to be from where the question appears.
const AWAY: f32 = 60.0;
const DIM: Color32 = Color32::from_gray(200);
const HAND_OVER: Color32 = Color32::from_rgb(29, 98, 184);

/// How long it says that the user has lost control, from when they look at the window.
const LOST_TIME: Duration = Duration::from_secs(8);
/// How long the picture is darker then.
const DARK_TIME: Duration = Duration::from_millis(1800);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Answer {
    HandOver(u64),
    NotNow(u64),
    /// Not to wait any more.
    Cancel,
}

/// What there is to show.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Content {
    Nothing,
    /// Others want what the user has.
    Requests(Vec<(Participant, ControlRequest)>),
    /// The user waits for this person.
    Waiting(Participant, ControlRequest),
}

impl Content {
    /// What others ask for while the user has control.
    pub fn requests(everyone: &Everyone) -> Self {
        let requests = everyone.requests.iter().filter(|request| request.by != everyone.you);
        let asked: Vec<_> = requests
            .filter_map(|request| Some((find(everyone, request.by)?.clone(), request.clone())))
            .take(ROWS)
            .collect();
        if asked.is_empty() { Self::Nothing } else { Self::Requests(asked) }
    }

    /// What the user asks for while somebody else has it.
    pub fn waiting(everyone: &Everyone) -> Self {
        let own = everyone.requests.iter().find(|request| request.by == everyone.you);
        own.zip(other_in_control(everyone))
            .map_or(Self::Nothing, |(request, other)| Self::Waiting(other.clone(), request.clone()))
    }
}

/// Where the buttons are, and since when. A click only counts once they have been there for a while, and if the user has
/// gone to the button. One that has come to their pointer is in the way of something else.
#[derive(Default)]
struct Guard {
    buttons: Vec<(Answer, Rect)>,
    since: Option<Instant>,
    /// The one that has come to the pointer, until that leaves it.
    under_pointer: Option<Answer>,
}

impl Guard {
    /// To be called in each frame. `start_over` if something happened after which the user has to look again.
    fn follow(
        &mut self,
        now: Instant,
        buttons: Vec<(Answer, Rect)>,
        pointer: Option<Pos2>,
        start_over: bool,
    ) {
        // They are never exactly in the same place after rounding.
        let is_same = self.buttons.len() == buttons.len()
            && self.buttons.iter().zip(&buttons).all(|(old, new)| {
                old.0 == new.0 && old.1.min.distance(new.1.min) < 1.0 && old.1.max.distance(new.1.max) < 1.0
            });
        if !is_same {
            self.buttons = buttons;
        }
        let on_button = pointer.and_then(|pos| self.buttons.iter().find(|(_, area)| area.contains(pos)));
        let on_button = on_button.map(|(answer, _)| *answer);
        if !is_same {
            self.under_pointer = on_button;
        } else if self.under_pointer != on_button {
            self.under_pointer = None;
        }
        if !is_same || start_over {
            self.since = Some(now);
        }
    }

    /// Whether a click on this one counts.
    fn is_ready(&self, answer: Answer, now: Instant) -> bool {
        self.under_pointer != Some(answer) && self.since.is_some_and(|since| now - since >= TOO_SOON)
    }
}

#[derive(Default)]
pub(crate) struct ControlPanel {
    /// While there is something: where it goes, and the area from the last frame.
    shown: Option<(Align2, Rect)>,
    /// How many requests fewer than [`ROWS`] fit into the window.
    too_many: usize,
    guard: Guard,
    /// Where it was until a moment ago. Clicks there are still meant for it.
    gone: Vec<(Rect, Instant)>,
}

impl ControlPanel {
    /// Where clicks must not reach the other computer, although nothing is there any more.
    pub fn gone(&self, now: Instant) -> Vec<Rect> {
        let recent = self.gone.iter().filter(|(_, since)| now - *since < TOO_SOON);
        recent.map(|(area, _)| *area).collect()
    }

    /// Has to be called in each frame, after the bar. `below` is how high that is, also while it is hidden: this must
    /// not move when it comes.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        picture: Rect,
        below: f32,
        content: &Content,
    ) -> Option<Answer> {
        let now = Instant::now();
        self.gone.retain(|(_, since)| now - *since < TOO_SOON);
        let rows = match content {
            Content::Nothing => {
                (self.guard, self.too_many) = (Guard::default(), 0);
                if let Some((_, area)) = self.shown.take() {
                    self.gone.push((area, now));
                }
                return None;
            }
            Content::Requests(asked) => asked.len().min(ROWS - self.too_many),
            Content::Waiting(..) => 1,
        };
        let inner =
            Rect::from_min_max(picture.min + vec2(12.0, below + 12.0), picture.max - vec2(12.0, 24.0));
        let width = if rows > 1 { WIDE } else { WIDTH };
        let width = width.min(inner.width() - 24.0).max(160.0);
        let (align, before) = match self.shown {
            Some((align, area)) => (align, Some(area)),
            None => {
                let size = vec2(width + 24.0, ROW * rows as f32);
                let pointer = ctx.input(|input| input.pointer.latest_pos());
                let is_asked = matches!(content, Content::Requests(_));
                // The user has just clicked in the bar, and sees it best next to that. They are not doing anything on the
                // picture yet.
                (place(inner, size, pointer.filter(|_| is_asked), call_panel(ctx)), None)
            }
        };
        let area = egui::Area::new(Id::unique("control"))
            .order(Order::Foreground)
            .pivot(align)
            .fixed_pos(align.pos_in_rect(&inner))
            // Better over the bar than outside of the window.
            .constrain_to(picture)
            .fade_in(false)
            .show(ctx, |ui| {
                // On top of the other computer's screen it looks the same in light and dark mode.
                *ui.visuals_mut() = egui::Visuals::dark();
                egui::Frame::new()
                    .fill(BACKGROUND)
                    .stroke(Stroke::new(1.0, OUTLINE))
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::symmetric(12, 10))
                    .shadow(ui.visuals().popup_shadow)
                    .show(ui, |ui| {
                        // Always the same, so that the buttons do not move with the time that is left.
                        ui.set_width(width);
                        contents(ui, content, rows, &|answer| self.guard.is_ready(answer, now))
                    })
                    .inner
            });
        let rect = area.response.rect;
        if let Some(before) = before
            && before != rect
        {
            self.gone.push((before, now));
        }
        self.shown = Some((align, rect));
        if rect.height() > inner.height() && rows > 1 {
            self.too_many = ROWS + 1 - rows;
            ctx.request_repaint();
        }

        // Somebody who clicks there again and again does not mean this either.
        let is_settled = self.guard.since.is_some_and(|since| now - since >= TOO_SOON);
        let is_pressed = |event: &egui::Event| matches!(event, egui::Event::PointerButton { pos, pressed: true, .. } if rect.contains(*pos));
        let is_pressed_early = !is_settled && ctx.input(|input| input.events.iter().any(is_pressed));
        // The click that brings the window to the front is not an answer either.
        let is_focused = ctx.input(|input| input.focused);
        let places = area.inner.iter().map(|(answer, button)| (*answer, button.rect)).collect();
        let pointer = ctx.input(|input| input.pointer.latest_pos());
        self.guard.follow(now, places, pointer, is_pressed_early || !is_focused);
        ctx.request_repaint_after(Duration::from_millis(100));
        // Only these buttons exist for a click. They do not listen to the keyboard at all, see `button`.
        let mut answer = None;
        for (meaning, button) in &area.inner {
            if self.guard.is_ready(*meaning, now) && Clicks::on(("control", *meaning), button) {
                answer = Some(*meaning);
            }
        }
        answer
    }

    #[cfg(test)]
    pub fn buttons(&self) -> Vec<(Answer, Rect)> {
        self.guard.buttons.clone()
    }
}

/// Where the call is shown, if there is one.
fn call_panel(ctx: &egui::Context) -> Option<Rect> {
    let id = Id::unique("call");
    ctx.memory(|memory| {
        let is_there = memory.areas().is_visible(&LayerId::new(Order::Foreground, id));
        memory.area_rect(id).filter(|_| is_there)
    })
}

/// Where something of this size goes. Not where the user is doing something, and not over the call.
fn place(inner: Rect, size: egui::Vec2, pointer: Option<Pos2>, call: Option<Rect>) -> Align2 {
    let places = [Align2::CENTER_TOP, Align2::CENTER_BOTTOM, Align2::LEFT_TOP, Align2::RIGHT_TOP];
    let is_free = |align: &Align2| {
        let area = align.align_size_within_rect(size, inner);
        !pointer.is_some_and(|pos| area.expand(AWAY).contains(pos))
            && !call.is_some_and(|call| call.intersects(area))
    };
    places.into_iter().find(is_free).unwrap_or(Align2::CENTER_TOP)
}

fn contents(
    ui: &mut Ui,
    content: &Content,
    rows: usize,
    is_ready: &dyn Fn(Answer) -> bool,
) -> Vec<(Answer, Response)> {
    ui.spacing_mut().item_spacing.y = 6.0;
    let mut buttons = Vec::new();
    match content {
        Content::Nothing => {}
        Content::Requests(asked) => {
            let mut asked: Vec<_> = asked.iter().collect();
            let more = asked.len() - rows;
            if more > 0 {
                // Those who get control without an answer must not be missing.
                asked.sort_by_key(|(_, request)| !request.takes_over);
            }
            for (index, (person, request)) in asked.into_iter().take(rows).enumerate() {
                if index > 0 {
                    ui.add(egui::Separator::default().spacing(8.0));
                }
                let end = if request.takes_over { "They get control" } else { "This goes away" };
                about(ui, person, &format!("{} would like to take control", name(person)));
                line(ui, request);
                ui.horizontal(|ui| {
                    let (yes, no) = (Answer::HandOver(request.number), Answer::NotNow(request.number));
                    buttons.push((yes, button(ui, "Hand over", HAND_OVER, is_ready(yes))));
                    buttons.push((no, button(ui, "Not now", Color32::from_gray(68), is_ready(no))));
                    time(ui, request, end);
                });
            }
            if more > 0 {
                ui.label(RichText::new(format!("{more} more would like to take control")).color(DIM));
            }
        }
        Content::Waiting(person, request) => {
            about(ui, person, &format!("Waiting for {} to hand over control", name(person)));
            line(ui, request);
            ui.horizontal(|ui| {
                let is_ready = is_ready(Answer::Cancel);
                buttons.push((Answer::Cancel, button(ui, "Cancel", Color32::from_gray(68), is_ready)));
                time(ui, request, if request.takes_over { "You get control" } else { "This goes away" });
            });
        }
    }
    buttons
}

/// Who it is, with the name that can be trusted.
fn about(ui: &mut Ui, person: &Participant, title: &str) {
    ui.horizontal(|ui| {
        let (area, _) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::hover());
        avatar(ui.painter(), area.center(), 13.0, person, false, BACKGROUND);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            let title = RichText::new(title).font(medium(15.0)).color(Color32::WHITE);
            ui.add(Label::new(title).wrap().selectable(false));
            if let Some(origin) = origin(person) {
                ui.add(Label::new(RichText::new(origin).size(13.0).color(DIM)).wrap().selectable(false));
            }
        });
    });
}

/// How long there is until `end` happens by itself, if nobody answers.
fn time(ui: &mut Ui, request: &ControlRequest, end: &str) {
    let text = RichText::new(format!("{end} in {} s", request.left.div_ceil(1000))).size(13.0).color(DIM);
    ui.add(Label::new(text).truncate().selectable(false));
}

/// The same as a line that gets shorter.
fn line(ui: &mut Ui, request: &ControlRequest) {
    let (track, _) = ui.allocate_exact_size(vec2(ui.available_width(), 3.0), Sense::hover());
    let part = (request.left as f32 / ANSWER_TIME).min(1.0);
    ui.painter().rect_filled(track, 1.5, Color32::from_rgb(74, 80, 90));
    let left = track.with_max_x(egui::lerp(track.x_range(), part));
    ui.painter().rect_filled(left, 1.5, Color32::from_rgb(90, 165, 255));
}

/// It cannot get the focus, because then a key would press it, for example after Tab in the chat.
fn button(ui: &mut Ui, text: &str, fill: Color32, is_ready: bool) -> Response {
    let text_color = if is_ready { Color32::WHITE } else { Color32::from_gray(150) };
    let text_shape = ui.painter().layout_no_wrap(text.to_owned(), FontId::proportional(14.0), text_color);
    let size = vec2(text_shape.size().x + 28.0, 30.0);
    let (area, response) = ui.allocate_exact_size(size, Sense::CLICK);
    if is_ready {
        let fill = if response.hovered() { fill.gamma_multiply(1.25) } else { fill };
        ui.painter().rect_filled(area, 6.0, fill);
    } else {
        ui.painter().rect_stroke(area, 6.0, Stroke::new(1.0, OUTLINE), StrokeKind::Inside);
    }
    ui.painter().galley(area.center() - text_shape.size() / 2.0, text_shape, text_color);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, is_ready, text));
    response
}

/// Says that the user does not control the other computer any more. Stays for as long as they go on typing.
pub(crate) struct Lost {
    title: String,
    reason: String,
    at: Instant,
    /// Since when they can have read it. `None` while they are in another window.
    seen: Option<Instant>,
    /// They know already, because they wanted it.
    is_own_wish: bool,
}

impl Lost {
    pub fn new(title: String, reason: String, is_own_wish: bool) -> Self {
        Self { title, reason, at: Instant::now(), seen: None, is_own_wish }
    }

    pub fn age(&self) -> Duration {
        self.at.elapsed()
    }

    /// How long it still has to be there. `is_busy` if the user has just tried to do something on the other computer.
    fn left(&mut self, now: Instant, is_focused: bool, is_busy: bool) -> Option<Duration> {
        if !is_focused {
            self.seen = None;
            return Some(LOST_TIME);
        }
        if is_busy || self.seen.is_none() {
            self.seen = Some(now);
        }
        LOST_TIME.checked_sub(now - self.seen?).filter(|left| !left.is_zero())
    }

    /// Returns whether it is still needed.
    pub fn paint(&mut self, ui: &Ui, picture: Rect, is_busy: bool) -> bool {
        let now = Instant::now();
        let Some(left) = self.left(now, ui.input(|input| input.focused), is_busy) else { return false };
        ui.ctx().request_repaint_after(left);
        let painter = ui.painter();
        if let Some(rest) = DARK_TIME.checked_sub(now - self.at)
            && !self.is_own_wish
        {
            // The whole picture gets dark at once and comes back slowly. One can see that from the corner of the eye.
            let part = (rest.as_secs_f32() / (DARK_TIME.as_secs_f32() * 0.7)).min(1.0);
            painter.rect_filled(picture, 0.0, Color32::from_black_alpha((part * 170.0) as u8));
            ui.ctx().request_repaint();
        }
        let width = (picture.width() - 96.0).clamp(120.0, 460.0);
        let centered = |text: &str, font, color| {
            let mut job = LayoutJob::simple(text.to_owned(), font, color, width);
            job.halign = Align::Center;
            painter.layout_job(job)
        };
        let title = centered(&self.title, medium(20.0), Color32::WHITE);
        let reason = centered(&self.reason, FontId::proportional(15.0), DIM);
        const ICON: f32 = 30.0;
        let size =
            vec2(title.size().x.max(reason.size().x), ICON + 8.0 + title.size().y + 6.0 + reason.size().y);
        let center = pos2(picture.center().x, picture.top() + picture.height() * 0.42);
        let area = Rect::from_center_size(center, size);
        let card = area.expand2(vec2(24.0, 18.0));
        painter.rect(card, 12.0, BACKGROUND, Stroke::new(3.0, VIEWING), StrokeKind::Inside);
        let icon = Rect::from_center_size(area.center_top() + vec2(0.0, ICON / 2.0), vec2(ICON, ICON));
        icons::paint(painter, icon, icons::POINTER, Color32::WHITE);
        icons::cross_out(painter, icon, Color32::WHITE, BACKGROUND);
        let mut top = icon.bottom() + 8.0;
        for text in [title, reason] {
            let height = text.size().y;
            painter.galley(pos2(center.x, top), text, Color32::WHITE);
            top += height + 6.0;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LATER: Duration = Duration::from_millis(701);

    #[test]
    fn buttons_wait_until_they_stay_in_their_place() {
        let mut now = Instant::now();
        let mut guard = Guard::default();
        let at = |number, y: f32| {
            let area = Rect::from_min_size(pos2(100.0, y), vec2(90.0, 30.0));
            vec![(Answer::HandOver(number), area), (Answer::NotNow(number), area.translate(vec2(100.0, 0.0)))]
        };
        let mut see = |now, buttons: Vec<(Answer, Rect)>, pointer: Option<Pos2>, start_over| {
            let first = buttons[0].0;
            guard.follow(now, buttons, pointer, start_over);
            guard.is_ready(first, now)
        };
        assert!(!see(now, at(1, 50.0), None, false));
        now += Duration::from_millis(600);
        assert!(!see(now, at(1, 50.2), None, false));
        now += Duration::from_millis(101);
        assert!(see(now, at(1, 50.0), None, false));
        // They move, somebody else takes the place, there is another one, or the user has clicked too early.
        let both = || [at(2, 50.0), at(3, 150.0)].concat();
        let changes = [(at(1, 80.0), false), (at(2, 80.0), false), (both(), false), (both(), true)];
        for (buttons, start_over) in changes {
            assert!(!see(now, buttons.clone(), None, start_over));
            now += LATER;
            assert!(see(now, buttons, None, false));
        }
        // One comes to the pointer. It waits until that goes away and comes back.
        let on_it = Some(pos2(110.0, 90.0));
        assert!(!see(now, at(4, 80.0), on_it, false));
        now += 5 * LATER;
        assert!(!see(now, at(4, 80.0), on_it, false));
        see(now, at(4, 80.0), Some(pos2(110.0, 200.0)), false);
        assert!(see(now, at(4, 80.0), on_it, false));
    }

    #[test]
    fn goes_where_the_user_is_not_doing_anything() {
        let picture = Rect::from_min_size(pos2(0.0, 50.0), vec2(1000.0, 600.0));
        let size = vec2(400.0, 120.0);
        let at = |x, y| place(picture, size, Some(pos2(x, y)), None);
        assert_eq!(place(picture, size, None, None), Align2::CENTER_TOP);
        assert_eq!(at(500.0, 400.0), Align2::CENTER_TOP);
        assert_eq!(at(500.0, 100.0), Align2::CENTER_BOTTOM);
        assert_eq!(at(500.0, 220.0), Align2::CENTER_BOTTOM);
        let call = Rect::from_min_size(pos2(400.0, 500.0), vec2(200.0, 90.0));
        assert_eq!(place(picture, size, Some(pos2(600.0, 100.0)), Some(call)), Align2::LEFT_TOP);
        // There is no room for more than one place.
        let small = Rect::from_min_size(pos2(0.0, 0.0), vec2(420.0, 200.0));
        assert_eq!(place(small, size, Some(pos2(200.0, 100.0)), None), Align2::CENTER_TOP);
    }

    #[test]
    fn stays_until_the_user_has_seen_it_and_stopped_typing() {
        let start = Instant::now();
        let after = |seconds: f32| start + Duration::from_secs_f32(seconds);
        let mut lost = Lost::new("You".into(), String::new(), false);
        assert!(lost.left(after(0.0), true, false).is_some());
        assert!(lost.left(after(7.0), true, true).is_some());
        assert!(lost.left(after(14.0), true, false).is_some());
        // They are somewhere else, and come back after a while.
        assert!(lost.left(after(14.5), false, false).is_some());
        assert!(lost.left(after(100.0), true, false).is_some());
        assert!(lost.left(after(107.0), true, false).is_some());
        assert!(lost.left(after(108.1), true, false).is_none());
    }
}
