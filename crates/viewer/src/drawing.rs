//! Turns what the user does with the pointer in "Pointing" into marks on the other computer's screen.

use cleandesk_proto::{Mark, Point, Shape};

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
}

impl Default for Pen {
    fn default() -> Self {
        Self { tool: Tool::default(), fades: true, shown: None, drawing: false, points: Vec::new() }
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
    fn a_click_only_pings() {
        let sent = marks(|pen, mut send| {
            pen.press((1, 1), &mut send);
            pen.move_to((2, 2));
            pen.release(&mut send);
        });
        assert_eq!(sent, [Mark::Ping((1, 1))]);
    }
}
