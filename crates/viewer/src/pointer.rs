//! Decides which movements and clicks go to the other computer.

use std::time::{Duration, Instant};

use cleandesk_proto::{Cursor, InputEvent, MouseButton, Point};
use eframe::egui::{CursorIcon, Event, MouseWheelUnit, PointerButton, Pos2, Rect, Vec2};

use crate::session::Screens;

/// Gives up waiting for another screen after this, in case it cannot be shown.
const SWITCHING: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(crate) struct Pointer {
    /// What the other computer was last told.
    sent: Option<Point>,
    /// Where the pointer was at the end of the last frame.
    position: Option<Pos2>,
    /// Buttons that are down because of a press on the picture.
    held: Vec<PointerButton>,
    /// The screen that the user just chose, and when. Until it is visible, clicks do not count: they
    /// would be meant for the old picture, but land on the new screen.
    awaited: Option<(usize, Instant)>,
    screens: Screens,
}

impl Pointer {
    /// To be called in each frame with the computer's screens.
    pub fn follow_screens(&mut self, screens: &Screens) {
        if self.screens != *screens {
            self.screens = screens.clone();
            // The computer can show another one by itself. Its pointer is still on the one before then.
            self.sent = None;
        }
    }

    /// To be called when the user has chosen another screen.
    pub fn await_screen(&mut self, screen: usize, now: Instant) {
        self.awaited = Some((screen, now));
        // Where it was on the old screen says nothing about the new one.
        self.sent = None;
    }

    /// To be called with every picture that arrives.
    pub fn saw_screen(&mut self, screen: usize) {
        self.awaited = self.awaited.filter(|(awaited, _)| *awaited != screen);
    }

    pub fn is_switching(&self, now: Instant) -> bool {
        self.awaited.is_some_and(|(_, since)| now - since < SWITCHING)
    }

    /// To be called in each frame in which the user does not control the other computer. `latest` is where the
    /// pointer is.
    pub fn rest(&mut self, latest: Option<Pos2>) {
        // The first movement after taking control always counts, and buttons were let go.
        self.sent = None;
        self.held.clear();
        self.position = latest;
    }

    /// To be called in each frame in which the user does. `picture` is where the other computer's screen is,
    /// `free` says whether a position is on it with nothing in front, and `latest` is where the pointer is by
    /// the end of `events`.
    pub fn control(
        &mut self,
        events: &[Event],
        latest: Option<Pos2>,
        picture: Rect,
        free: impl Fn(Pos2) -> bool,
        mut send: impl FnMut(InputEvent),
    ) {
        // Something in front was clicked. Until that has had its effect, which can be that the user gives up
        // control, only what is held can still be let go.
        let mut over = false;
        let sent = &mut self.sent;
        let mut move_to = |pos, send: &mut dyn FnMut(InputEvent)| {
            let target = normalize(pos, picture);
            if sent.replace(target) != Some(target) {
                send(InputEvent::PointerMove { x: target.0, y: target.1 });
            }
        };
        for event in events {
            match event {
                Event::PointerMoved(pos) => {
                    self.position = Some(*pos);
                    if !over && (free(*pos) || !self.held.is_empty()) {
                        move_to(*pos, &mut send);
                    }
                }
                Event::PointerGone => self.position = None,
                // We may not hear of it when they are let go now. What `keyboard` sends then can be too early for a
                // press in the same frame.
                Event::WindowFocused(false) => {
                    for button in self.held.drain(..) {
                        send(InputEvent::PointerButton { button: remote(button), pressed: false });
                    }
                }
                Event::PointerButton { pos, button, pressed, .. } => {
                    self.position = Some(*pos);
                    // A release belongs to its press, wherever it happens. One from a click on the
                    // bar must not move the remote pointer.
                    let held = self.held.iter().position(|held| held == button);
                    if let Some(index) = held {
                        self.held.remove(index);
                    }
                    let counts = if *pressed { !over && free(*pos) } else { held.is_some() };
                    if *pressed && counts {
                        self.held.push(*button);
                    }
                    over |= !*pressed && held.is_none();
                    if counts {
                        move_to(*pos, &mut send);
                        send(InputEvent::PointerButton { button: remote(*button), pressed: *pressed });
                    }
                }
                Event::MouseWheel { unit, delta, .. } if !over && self.position.is_some_and(&free) => {
                    let notches = match unit {
                        MouseWheelUnit::Line => *delta,
                        MouseWheelUnit::Point => *delta / 40.0,
                        MouseWheelUnit::Page => *delta * 10.0,
                    };
                    if notches != Vec2::ZERO {
                        // The remote pointer can be somewhere else, for example on the screen before.
                        if let Some(pos) = self.position {
                            move_to(pos, &mut send);
                        }
                        send(InputEvent::Scroll { dx: -notches.x, dy: -notches.y });
                    }
                }
                _ => {}
            }
        }
        self.position = latest;
    }

    /// Whether what the user does with the pointer goes to the other computer. `free` as in [`Self::control`].
    pub fn is_there(&self, free: impl Fn(Pos2) -> bool) -> bool {
        !self.held.is_empty() || self.position.is_some_and(free)
    }
}

/// How this computer shows such a pointer.
pub(crate) fn icon(cursor: Cursor) -> CursorIcon {
    match cursor {
        Cursor::Arrow => CursorIcon::Default,
        Cursor::Text => CursorIcon::Text,
        Cursor::Hand => CursorIcon::PointingHand,
        Cursor::Wait => CursorIcon::Wait,
        Cursor::Progress => CursorIcon::Progress,
        Cursor::Cross => CursorIcon::Crosshair,
        Cursor::Help => CursorIcon::Help,
        Cursor::NotAllowed => CursorIcon::NotAllowed,
        Cursor::Move => CursorIcon::Move,
        Cursor::ResizeHorizontal => CursorIcon::ResizeHorizontal,
        Cursor::ResizeVertical => CursorIcon::ResizeVertical,
        Cursor::ResizeNwSe => CursorIcon::ResizeNwSe,
        Cursor::ResizeNeSw => CursorIcon::ResizeNeSw,
    }
}

fn remote(button: PointerButton) -> MouseButton {
    match button {
        PointerButton::Primary => MouseButton::Left,
        PointerButton::Secondary => MouseButton::Right,
        PointerButton::Middle => MouseButton::Middle,
        PointerButton::Extra1 => MouseButton::Back,
        PointerButton::Extra2 => MouseButton::Forward,
    }
}

/// Position within `rect`, scaled so that the edges are 0 and `u16::MAX`.
pub(crate) fn normalize(pos: Pos2, rect: Rect) -> Point {
    let relative = (pos - rect.min) / rect.size();
    let scale = |v: f32| (v.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16;
    (scale(relative.x), scale(relative.y))
}

#[cfg(test)]
mod tests {
    use cleandesk_proto::Screen;
    use eframe::egui::{Modifiers, MouseWheelSource, TouchPhase, pos2, vec2};

    use super::*;

    const LEFT: PointerButton = PointerButton::Primary;
    const RIGHT: PointerButton = PointerButton::Secondary;
    const PICTURE: Rect = Rect { min: pos2(0.0, 0.0), max: pos2(65535.0, 65535.0) };

    /// The upper part of the picture is covered by the bar.
    fn free(pos: Pos2) -> bool {
        PICTURE.contains(pos) && pos.y >= 100.0
    }

    fn at(x: u16, y: u16) -> Pos2 {
        pos2(x.into(), y.into())
    }

    fn moved(x: u16, y: u16) -> Event {
        Event::PointerMoved(at(x, y))
    }

    fn button(button: PointerButton, pressed: bool, x: u16, y: u16) -> Event {
        Event::PointerButton { pos: at(x, y), button, pressed, modifiers: Modifiers::NONE }
    }

    fn wheel(unit: MouseWheelUnit, x: f32, y: f32) -> Event {
        let (delta, modifiers) = (vec2(x, y), Modifiers::NONE);
        Event::MouseWheel { unit, delta, phase: TouchPhase::Move, source: MouseWheelSource::Wheel, modifiers }
    }

    /// What one frame with these events sends, in short.
    fn frame(pointer: &mut Pointer, events: &[Event]) -> Vec<String> {
        let mut sent = Vec::new();
        // As egui has it at the end of the frame.
        let latest = events.iter().fold(pointer.position, |latest, event| match event {
            Event::PointerMoved(pos) | Event::PointerButton { pos, .. } => Some(*pos),
            Event::PointerGone => None,
            _ => latest,
        });
        pointer.control(events, latest, PICTURE, free, |event| {
            sent.push(match event {
                InputEvent::PointerMove { x, y } => format!("{x},{y}"),
                InputEvent::PointerButton { button, pressed } => {
                    format!("{button:?} {}", if pressed { "down" } else { "up" })
                }
                InputEvent::Scroll { dx, dy } => format!("scroll {dx},{dy}"),
                other => panic!("{other:?}"),
            })
        });
        sent
    }

    #[test]
    fn clicks_and_movements_on_the_picture() {
        let mut pointer = Pointer::default();
        let click = [moved(5, 500), button(LEFT, true, 5, 500), button(LEFT, false, 6, 500)];
        assert_eq!(frame(&mut pointer, &click), ["5,500", "Left down", "6,500", "Left up"]);
        assert_eq!(frame(&mut pointer, &[moved(6, 500)]), [""; 0]);
        // After a pause without control, it says where it is again.
        pointer.rest(Some(at(6, 500)));
        assert_eq!(frame(&mut pointer, &[moved(6, 500)]), ["6,500"]);
    }

    #[test]
    fn the_bar_keeps_its_clicks() {
        let mut pointer = Pointer::default();
        assert_eq!(frame(&mut pointer, &[moved(5, 50), button(LEFT, true, 5, 50)]), [""; 0]);
        // It may just have given up control, so nothing counts for the rest of the frame.
        let rest = [button(LEFT, false, 5, 50), moved(5, 500), button(LEFT, true, 5, 500)];
        assert_eq!(frame(&mut pointer, &rest), [""; 0]);
        // That press did not count, so neither does its release.
        assert_eq!(frame(&mut pointer, &[button(LEFT, false, 5, 500)]), [""; 0]);
        assert_eq!(frame(&mut pointer, &[moved(5, 501)]), ["5,501"]);
    }

    #[test]
    fn a_drag_goes_on_over_the_bar_and_outside() {
        let mut pointer = Pointer::default();
        assert_eq!(frame(&mut pointer, &[button(LEFT, true, 5, 500)]), ["5,500", "Left down"]);
        assert_eq!(frame(&mut pointer, &[moved(5, 50)]), ["5,50"]);
        let outside = Event::PointerMoved(pos2(-20.0, 200.0));
        assert_eq!(frame(&mut pointer, &[outside]), ["0,200"]);
        // Another button on the bar is not part of it.
        assert_eq!(frame(&mut pointer, &[button(RIGHT, true, 5, 50)]), [""; 0]);
        assert_eq!(frame(&mut pointer, &[button(LEFT, false, 5, 50)]), ["5,50", "Left up"]);
        assert_eq!(frame(&mut pointer, &[moved(6, 50)]), [""; 0]);
    }

    #[test]
    fn what_was_held_is_let_go_after_a_click_on_the_bar() {
        let mut pointer = Pointer::default();
        assert_eq!(frame(&mut pointer, &[button(LEFT, true, 5, 500)]), ["5,500", "Left down"]);
        let events = [button(RIGHT, true, 5, 50), button(RIGHT, false, 5, 50), button(LEFT, false, 5, 60)];
        assert_eq!(frame(&mut pointer, &events), ["5,60", "Left up"]);
    }

    #[test]
    fn is_there_on_the_picture_and_while_something_is_held() {
        let mut pointer = Pointer::default();
        assert!(!pointer.is_there(free));
        frame(&mut pointer, &[moved(5, 500)]);
        assert!(pointer.is_there(free));
        frame(&mut pointer, &[button(LEFT, true, 5, 500), moved(5, 50)]);
        assert!(pointer.is_there(free));
        frame(&mut pointer, &[button(LEFT, false, 5, 50)]);
        assert!(!pointer.is_there(free));

        // Also lets go there.
        let events = [button(LEFT, true, 5, 500), moved(5, 50), Event::WindowFocused(false)];
        assert_eq!(frame(&mut pointer, &events), ["5,500", "Left down", "5,50", "Left up"]);
        assert!(!pointer.is_there(free));
    }

    #[test]
    fn scrolling() {
        let mut pointer = Pointer::default();
        // Unknown where.
        assert_eq!(frame(&mut pointer, &[wheel(MouseWheelUnit::Line, 0.0, 1.0)]), [""; 0]);
        let events = [moved(5, 500), wheel(MouseWheelUnit::Line, 0.0, 1.0)];
        assert_eq!(frame(&mut pointer, &events), ["5,500", "scroll -0,-1"]);
        assert_eq!(frame(&mut pointer, &[wheel(MouseWheelUnit::Point, 40.0, 0.0)]), ["scroll -1,-0"]);
        assert_eq!(frame(&mut pointer, &[wheel(MouseWheelUnit::Point, 0.0, 0.0)]), [""; 0]);
        // On the new screen, even if the pointer has not moved here.
        pointer.await_screen(1, Instant::now());
        assert_eq!(frame(&mut pointer, &[wheel(MouseWheelUnit::Page, 0.0, -1.0)]), ["5,500", "scroll -0,10"]);
        assert_eq!(frame(&mut pointer, &[moved(5, 50), wheel(MouseWheelUnit::Line, 0.0, 1.0)]), [""; 0]);
        assert_eq!(frame(&mut pointer, &[Event::PointerGone]), [""; 0]);
        assert_eq!(frame(&mut pointer, &[wheel(MouseWheelUnit::Line, 0.0, 1.0)]), [""; 0]);
    }

    #[test]
    fn waits_for_the_chosen_screen() {
        let (mut pointer, start) = (Pointer::default(), Instant::now());
        assert!(!pointer.is_switching(start));
        pointer.await_screen(1, start);
        // A late picture of the screen before.
        pointer.saw_screen(0);
        assert!(pointer.is_switching(start));
        pointer.saw_screen(1);
        assert!(!pointer.is_switching(start));
        pointer.await_screen(2, start);
        assert!(pointer.is_switching(start + Duration::from_millis(2900)));
        assert!(!pointer.is_switching(start + SWITCHING));
    }

    #[test]
    fn says_where_it_is_again_when_the_computer_changes_the_screen() {
        let screen = Screen { width: 100, height: 100 };
        let mut screens = Screens { all: vec![screen.clone()], selected: 0 };
        let mut pointer = Pointer::default();
        pointer.follow_screens(&screens);
        assert_eq!(frame(&mut pointer, &[moved(5, 500)]), ["5,500"]);
        pointer.follow_screens(&screens);
        let press = [button(LEFT, true, 5, 500)];
        assert_eq!(frame(&mut pointer, &press), ["Left down"]);
        assert_eq!(frame(&mut pointer, &[button(LEFT, false, 5, 500)]), ["Left up"]);
        // The chosen one is back, and even at the same position.
        screens.all.push(screen);
        pointer.follow_screens(&screens);
        assert_eq!(frame(&mut pointer, &press), ["5,500", "Left down"]);
    }

    #[test]
    fn positions_are_clamped() {
        let rect = Rect::from_min_size(pos2(10.0, 10.0), vec2(100.0, 50.0));
        assert_eq!(normalize(pos2(10.0, 10.0), rect), (0, 0));
        assert_eq!(normalize(pos2(110.0, 60.0), rect), (u16::MAX, u16::MAX));
        assert_eq!(normalize(pos2(-5.0, 500.0), rect), (0, u16::MAX));
    }
}
