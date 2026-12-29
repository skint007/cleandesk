//! Turns what the user does with the pointer in "Pointing" into marks on the other computer's screen.

use cleandesk_proto::{Mark, MarkColor, Point, Shape};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Tool {
    /// A click makes a ripple.
    #[default]
    Ping,
    Draw(Shape),
}

pub(crate) struct Pen {
    pub tool: Tool,
    pub color: MarkColor,
    /// Whether drawings go away by themselves.
    pub fades: bool,
    /// Where the other computer shows our pointer, and in which color.
    shown: Option<(Point, MarkColor)>,
    drawing: bool,
    /// Points of the drawing that were not sent yet.
    points: Vec<Point>,
}

impl Default for Pen {
    fn default() -> Self {
        Self {
            tool: Tool::default(),
            color: MarkColor::default(),
            fades: true,
            shown: None,
            drawing: false,
            points: Vec::new(),
        }
    }
}

impl Pen {
    pub fn is_drawing(&self) -> bool {
        self.drawing
    }

    pub fn press(&mut self, at: Point, send: &mut impl FnMut(Mark)) {
        let color = self.color;
        match self.tool {
            Tool::Ping => send(Mark::Ping { at, color }),
            Tool::Draw(shape) => {
                self.release(send);
                send(Mark::Start { shape, color, fades: self.fades, at });
                self.drawing = true;
            }
        }
    }

    pub fn move_to(&mut self, at: Point) {
        if self.drawing {
            self.points.push(at);
        }
    }

    pub fn release(&mut self, send: &mut impl FnMut(Mark)) {
        if std::mem::take(&mut self.drawing) {
            self.send_points(send);
            send(Mark::Finish);
        }
    }

    /// Sends what has come together since the last time. `at` is where the pointer is, unless that is not on
    /// the picture.
    pub fn update(&mut self, at: Option<Point>, send: &mut impl FnMut(Mark)) {
        self.send_points(send);
        let shown = at.map(|at| (at, self.color));
        if self.shown != shown {
            self.shown = shown;
            send(Mark::Pointer { at, color: self.color });
        }
    }

    /// Takes everything off the other computer's screen, for example because the mode is over.
    pub fn put_away(&mut self, send: &mut impl FnMut(Mark)) {
        self.release(send);
        self.update(None, send);
        send(Mark::Clear);
    }

    fn send_points(&mut self, send: &mut impl FnMut(Mark)) {
        if !self.points.is_empty() {
            send(Mark::Extend(std::mem::take(&mut self.points)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COLOR: MarkColor = MarkColor::Red;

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
                Mark::Start { shape: Shape::Pen, color: COLOR, fades: true, at: (1, 1) },
                Mark::Extend(vec![(2, 2), (3, 3)]),
                Mark::Pointer { at: Some((3, 3)), color: COLOR },
                Mark::Extend(vec![(4, 4)]),
                Mark::Finish,
                Mark::Pointer { at: None, color: COLOR },
                Mark::Clear,
            ]
        );
    }

    #[test]
    fn a_click_only_pings() {
        let sent = marks(|pen, mut send| {
            pen.press((1, 1), &mut send);
            pen.move_to((2, 2));
            pen.release(&mut send);
        });
        assert_eq!(sent, [Mark::Ping { at: (1, 1), color: COLOR }]);
    }
}
