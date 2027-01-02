//! Turns what the user does with the pointer in "Pointing" into marks on the other computer's screen.

use std::f32::consts::TAU;
use std::time::{Duration, Instant};

use cleandesk_proto::{Mark, MarkColor, Point, Shape};
use eframe::egui::{self, Painter, Pos2, Rect, Stroke, Vec2, vec2};

use crate::widgets::rgb;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Tool {
    /// A click makes a ripple.
    #[default]
    Ping,
    Draw(Shape),
}

pub(crate) struct Pen {
    pub tool: Tool,
    /// Whether drawings go away by themselves.
    pub fades: bool,
    /// Where the other computer shows our pointer.
    shown: Option<Point>,
    drawing: bool,
    /// Points of the drawing that were not sent yet.
    points: Vec<Point>,
    /// What was drawn lately, until the picture is sure to show it.
    own: Vec<Own>,
}

/// Shown here right away. The way to the other computer and back can take a moment, and a line that follows the
/// pointer late is hard to draw with.
struct Own {
    shape: Shape,
    points: Vec<Point>,
    finished: Option<Instant>,
}

/// How long a drawing stays here after its end. By then the picture shows it at the same place, and it does not fade yet.
const HAND_OVER: Duration = Duration::from_secs(1);

impl Default for Pen {
    fn default() -> Self {
        Self {
            tool: Tool::default(),
            fades: true,
            shown: None,
            drawing: false,
            points: Vec::new(),
            own: Vec::new(),
        }
    }
}

impl Pen {
    pub fn is_drawing(&self) -> bool {
        self.drawing
    }

    pub fn press(&mut self, at: Point, send: &mut impl FnMut(Mark)) {
        match self.tool {
            Tool::Ping => send(Mark::Ping(at)),
            Tool::Draw(shape) => {
                self.release(send);
                send(Mark::Start { shape, fades: self.fades, at });
                self.own.push(Own { shape, points: vec![at], finished: None });
                self.drawing = true;
            }
        }
    }

    pub fn move_to(&mut self, at: Point) {
        if self.drawing {
            self.points.push(at);
            if let Some(own) = self.own.last_mut() {
                // Only a free line goes through all of them.
                if own.shape != Shape::Pen {
                    own.points.truncate(1);
                }
                own.points.push(at);
            }
        }
    }

    pub fn release(&mut self, send: &mut impl FnMut(Mark)) {
        if std::mem::take(&mut self.drawing) {
            self.send_points(send);
            send(Mark::Finish);
            if let Some(own) = self.own.last_mut() {
                own.finished = Some(Instant::now());
            }
        }
    }

    /// Sends what has come together since the last time. `at` is where the pointer is, unless that is not on
    /// the picture.
    pub fn update(&mut self, at: Option<Point>, send: &mut impl FnMut(Mark)) {
        self.send_points(send);
        if self.shown != at {
            self.shown = at;
            send(Mark::Pointer(at));
        }
    }

    /// Takes everything off the other computer's screen, for example because the mode is over.
    pub fn put_away(&mut self, send: &mut impl FnMut(Mark)) {
        self.release(send);
        self.update(None, send);
        send(Mark::Clear);
        self.own.clear();
    }

    /// To be called when the other computer is asked to take drawings away.
    pub fn forget(&mut self, mark: &Mark) {
        match mark {
            Mark::Undo => _ = self.own.pop(),
            Mark::Clear => self.own.clear(),
            _ => {}
        }
    }

    /// Shows what the user has drawn just now, where the other computer will show it too. `rect` is where its screen is,
    /// which is `width` pixels wide.
    pub fn paint(&mut self, painter: &Painter, rect: Rect, width: f32, color: MarkColor) {
        let now = Instant::now();
        self.own.retain(|own| own.finished.is_none_or(|finished| now - finished < HAND_OVER));
        let ends = self.own.iter().filter_map(|own| own.finished).min();
        if let Some(first) = ends {
            painter.ctx().request_repaint_after(HAND_OVER.saturating_sub(now - first));
        }
        let size = rect.width() / width.max(1.0);
        for own in &self.own {
            for (width, color) in [(7.0, color.edge()), (4.0, color.rgb())] {
                let stroke = Stroke::new((width * size).max(1.0), rgb(color));
                painter.extend(own.outline(rect, size).into_iter().map(|line| match line {
                    Outline::Line(points) => egui::Shape::line(points, stroke),
                    Outline::Closed(points) => egui::Shape::closed_line(points, stroke),
                }));
            }
        }
    }

    fn send_points(&mut self, send: &mut impl FnMut(Mark)) {
        if !self.points.is_empty() {
            send(Mark::Extend(std::mem::take(&mut self.points)));
        }
    }
}

enum Outline {
    Line(Vec<Pos2>),
    Closed(Vec<Pos2>),
}

impl Own {
    /// The same as what the agent draws. `size` is how large one of its pixels is here.
    fn outline(&self, rect: Rect, size: f32) -> Vec<Outline> {
        let place = |(x, y): &Point| {
            let part = |v: u16| f32::from(v) / f32::from(u16::MAX);
            rect.lerp_inside(vec2(part(*x), part(*y)))
        };
        let points: Vec<Pos2> = self.points.iter().map(place).collect();
        let (Some(start), Some(end)) = (points.first().copied(), points.last().copied()) else {
            return vec![];
        };
        match self.shape {
            // A single point has no direction, so it would not be visible.
            _ if start == end && points.len() < 3 => {
                vec![Outline::Line(vec![start, start + vec2(0.5, 0.0)])]
            }
            Shape::Pen => vec![Outline::Line(points)],
            Shape::Line => vec![Outline::Line(vec![start, end])],
            Shape::Arrow => {
                let angle = (end - start).angle();
                let side = |turn: f32| end + 16.0 * size * Vec2::angled(angle + turn);
                vec![Outline::Line(vec![start, end]), Outline::Line(vec![side(2.6), end, side(-2.6)])]
            }
            Shape::Box => {
                let area = Rect::from_two_pos(start, end);
                let corners = [area.left_top(), area.right_top(), area.right_bottom(), area.left_bottom()];
                vec![Outline::Closed(corners.into())]
            }
            Shape::Circle => {
                let area = Rect::from_two_pos(start, end);
                let point =
                    |i: u8| area.center() + Vec2::angled(f32::from(i) * TAU / 64.0) * area.size() / 2.0;
                vec![Outline::Closed((0..64).map(point).collect())]
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marks(act: impl FnOnce(&mut Pen, &mut dyn FnMut(Mark))) -> Vec<Mark> {
        let (mut pen, mut sent) = (Pen::default(), Vec::new());
        act(&mut pen, &mut |mark| sent.push(mark));
        sent
    }

    #[test]
    fn drawing() {
        let sent = marks(|pen, mut send| {
            pen.tool = Tool::Draw(Shape::Pen);
            pen.press((1, 1), &mut send);
            pen.move_to((2, 2));
            pen.move_to((3, 3));
            pen.update(Some((3, 3)), &mut send);
            pen.update(Some((3, 3)), &mut send);
            pen.move_to((4, 4));
            pen.release(&mut send);
            pen.move_to((5, 5));
            pen.put_away(&mut send);
        });
        assert_eq!(
            sent,
            [
                Mark::Start { shape: Shape::Pen, fades: true, at: (1, 1) },
                Mark::Extend(vec![(2, 2), (3, 3)]),
                Mark::Pointer(Some((3, 3))),
                Mark::Extend(vec![(4, 4)]),
                Mark::Finish,
                Mark::Pointer(None),
                Mark::Clear,
            ]
        );
    }

    #[test]
    fn own_drawings_are_there_right_away() {
        let (mut pen, mut send) = (Pen::default(), |_| {});
        let rect = Rect::from_min_size(Pos2::new(100.0, 50.0), vec2(200.0, 100.0));
        let (end, middle) = (u16::MAX, u16::MAX / 2);
        for shape in [Shape::Pen, Shape::Line, Shape::Arrow, Shape::Box, Shape::Circle] {
            pen.tool = Tool::Draw(shape);
            pen.press((0, 0), &mut send);
            pen.move_to((middle, 0));
            pen.move_to((end, end));
            let lines = pen.own.last().unwrap().outline(rect, 1.0);
            let points = lines.iter().flat_map(|line| match line {
                Outline::Line(points) | Outline::Closed(points) => points,
            });
            let area = Rect::from_points(&points.copied().collect::<Vec<_>>());
            let expected = if shape == Shape::Arrow { rect.union(area) } else { rect };
            assert!(
                area.min.distance(expected.min) < 0.1 && area.max.distance(expected.max) < 0.1,
                "{area:?}"
            );
            // Only a free line goes through what was between the ends.
            assert_eq!(pen.own.last().unwrap().points.len(), if shape == Shape::Pen { 3 } else { 2 });
            pen.release(&mut send);
        }
        pen.forget(&Mark::Undo);
        assert_eq!(pen.own.len(), 4);
        pen.put_away(&mut send);
        assert!(pen.own.is_empty());
    }

    #[test]
    fn a_click_only_pings() {
        let sent = marks(|pen, mut send| {
            pen.press((1, 1), &mut send);
            pen.move_to((2, 2));
            pen.release(&mut send);
        });
        assert_eq!(sent, [Mark::Ping((1, 1))]);
    }
}
