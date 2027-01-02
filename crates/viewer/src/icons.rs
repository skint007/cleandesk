//! Line icons, drawn on a grid of 24 by 24.

use eframe::egui::{Color32, Painter, Pos2, Rect, Shape, Stroke, StrokeKind, epaint::CubicBezierShape, vec2};

pub(crate) type Icon = &'static [Part];

type Point = (f32, f32);

pub(crate) enum Part {
    Line(&'static [Point]),
    Closed(&'static [Point]),
    Curve([Point; 4]),
    Circle(Point, f32),
    /// Left, top, width, height and the radius of the corners.
    Box(f32, f32, f32, f32, f32),
}

use Part::*;

pub(crate) const EYE: Icon = &[
    Curve([(2.0, 12.0), (2.0, 12.0), (5.6, 5.5), (12.0, 5.5)]),
    Curve([(12.0, 5.5), (18.4, 5.5), (22.0, 12.0), (22.0, 12.0)]),
    Curve([(22.0, 12.0), (22.0, 12.0), (18.4, 18.5), (12.0, 18.5)]),
    Curve([(12.0, 18.5), (5.6, 18.5), (2.0, 12.0), (2.0, 12.0)]),
    Circle((12.0, 12.0), 2.8),
];
pub(crate) const POINTER: Icon =
    &[Closed(&[(5.0, 3.5), (18.5, 11.5), (12.5, 13.1), (9.5, 18.7)]), Line(&[(13.0, 13.5), (17.5, 19.0)])];
pub(crate) const HERE: Icon =
    &[Circle((12.0, 12.0), 2.2), Circle((12.0, 12.0), 6.0), Circle((12.0, 12.0), 9.8)];
pub(crate) const PEN: Icon = &[
    Closed(&[(4.0, 20.0), (5.2, 15.4), (17.0, 3.6), (20.4, 7.0), (8.6, 18.8)]),
    Line(&[(14.4, 6.2), (17.8, 9.6)]),
];
pub(crate) const LINE: Icon = &[Line(&[(5.0, 19.0), (19.0, 5.0)])];
pub(crate) const ARROW: Icon =
    &[Line(&[(5.0, 19.0), (19.0, 5.0)]), Line(&[(10.0, 5.0), (19.0, 5.0), (19.0, 14.0)])];
pub(crate) const BOX: Icon = &[Box(4.0, 6.0, 16.0, 12.0, 1.0)];
pub(crate) const CIRCLE: Icon = &[Circle((12.0, 12.0), 8.0)];
pub(crate) const FADE: Icon = &[
    Circle((12.0, 13.2), 7.5),
    Line(&[(12.0, 9.2), (12.0, 13.2), (14.6, 15.2)]),
    Line(&[(9.5, 2.6), (14.5, 2.6)]),
];
pub(crate) const UNDO: Icon = &[
    Line(&[(8.0, 5.0), (4.0, 9.0), (8.0, 13.0)]),
    Line(&[(4.0, 9.0), (14.0, 9.0)]),
    Curve([(14.0, 9.0), (21.5, 9.0), (21.5, 20.0), (14.0, 20.0)]),
    Line(&[(14.0, 20.0), (11.0, 20.0)]),
];
pub(crate) const CLEAR: Icon = &[
    Line(&[(5.0, 7.0), (19.0, 7.0)]),
    Line(&[(9.5, 7.0), (9.5, 4.5), (14.5, 4.5), (14.5, 7.0)]),
    Line(&[(7.0, 7.0), (8.0, 20.0), (16.0, 20.0), (17.0, 7.0)]),
];
pub(crate) const QUALITY: Icon = &[
    Line(&[(4.0, 7.0), (11.0, 7.0)]),
    Circle((14.0, 7.0), 2.6),
    Line(&[(17.0, 7.0), (20.0, 7.0)]),
    Line(&[(4.0, 17.0), (7.0, 17.0)]),
    Circle((10.0, 17.0), 2.6),
    Line(&[(13.0, 17.0), (20.0, 17.0)]),
];
pub(crate) const SCREEN: Icon = &[
    Box(3.0, 4.5, 18.0, 12.0, 1.6),
    Line(&[(9.0, 20.0), (15.0, 20.0)]),
    Line(&[(12.0, 16.5), (12.0, 20.0)]),
];
pub(crate) const FOLDER: Icon =
    &[Closed(&[(3.0, 5.5), (8.8, 5.5), (10.8, 7.8), (21.0, 7.8), (21.0, 19.0), (3.0, 19.0)])];
pub(crate) const CLIPBOARD: Icon = &[
    Box(5.0, 4.8, 14.0, 16.0, 1.8),
    Line(&[(9.0, 4.8), (9.0, 3.4), (15.0, 3.4), (15.0, 4.8)]),
    Line(&[(9.0, 11.0), (15.0, 11.0)]),
    Line(&[(9.0, 15.0), (13.0, 15.0)]),
];
pub(crate) const SPEAKER: Icon = &[
    Closed(&[(3.0, 9.0), (7.0, 9.0), (12.0, 4.8), (12.0, 19.2), (7.0, 15.0), (3.0, 15.0)]),
    Curve([(15.2, 8.8), (17.3, 10.4), (17.3, 13.6), (15.2, 15.2)]),
    Curve([(17.8, 5.8), (22.2, 8.8), (22.2, 15.2), (17.8, 18.2)]),
];
pub(crate) const PHONE: Icon = &[Closed(&[
    (4.0, 4.6),
    (8.4, 3.4),
    (10.6, 8.6),
    (8.0, 10.6),
    (13.4, 16.0),
    (15.4, 13.4),
    (20.6, 15.6),
    (19.4, 20.0),
    (15.6, 20.4),
    (9.0, 16.8),
    (6.0, 12.6),
])];
pub(crate) const MICROPHONE: Icon = &[
    Box(9.0, 2.8, 6.0, 11.4, 3.0),
    Curve([(5.4, 11.4), (5.6, 20.0), (18.4, 20.0), (18.6, 11.4)]),
    Line(&[(12.0, 17.9), (12.0, 21.2)]),
];
pub(crate) const KEYBOARD: Icon = &[
    Box(2.5, 6.0, 19.0, 12.0, 1.8),
    Line(&[(5.8, 10.0), (6.8, 10.0)]),
    Line(&[(9.6, 10.0), (10.6, 10.0)]),
    Line(&[(13.4, 10.0), (14.4, 10.0)]),
    Line(&[(17.2, 10.0), (18.2, 10.0)]),
    Line(&[(7.5, 14.0), (16.5, 14.0)]),
];
pub(crate) const PIN: Icon = &[
    Closed(&[(9.0, 3.5), (15.0, 3.5), (14.2, 9.5), (17.5, 13.0), (6.5, 13.0), (9.8, 9.5)]),
    Line(&[(12.0, 13.0), (12.0, 20.5)]),
];
pub(crate) const FULL_SCREEN: Icon = &[
    Line(&[(4.0, 9.0), (4.0, 4.0), (9.0, 4.0)]),
    Line(&[(20.0, 9.0), (20.0, 4.0), (15.0, 4.0)]),
    Line(&[(4.0, 15.0), (4.0, 20.0), (9.0, 20.0)]),
    Line(&[(20.0, 15.0), (20.0, 20.0), (15.0, 20.0)]),
];
pub(crate) const WINDOW: Icon = &[
    Line(&[(9.0, 4.0), (9.0, 9.0), (4.0, 9.0)]),
    Line(&[(15.0, 4.0), (15.0, 9.0), (20.0, 9.0)]),
    Line(&[(9.0, 20.0), (9.0, 15.0), (4.0, 15.0)]),
    Line(&[(15.0, 20.0), (15.0, 15.0), (20.0, 15.0)]),
];
pub(crate) const LEAVE: Icon = &[
    Line(&[(14.0, 4.0), (5.5, 4.0), (5.5, 20.0), (14.0, 20.0)]),
    Line(&[(10.0, 12.0), (21.0, 12.0)]),
    Line(&[(17.5, 8.5), (21.0, 12.0), (17.5, 15.5)]),
];

pub(crate) const GEAR: Icon = &[
    Circle((12.0, 12.0), 3.2),
    Circle((12.0, 12.0), 6.6),
    Line(&[(12.0, 2.8), (12.0, 5.8)]),
    Line(&[(12.0, 18.2), (12.0, 21.2)]),
    Line(&[(2.8, 12.0), (5.8, 12.0)]),
    Line(&[(18.2, 12.0), (21.2, 12.0)]),
    Line(&[(5.5, 5.5), (7.6, 7.6)]),
    Line(&[(16.4, 16.4), (18.5, 18.5)]),
    Line(&[(5.5, 18.5), (7.6, 16.4)]),
    Line(&[(16.4, 7.6), (18.5, 5.5)]),
];
pub(crate) const FIND: Icon = &[Circle((10.5, 10.5), 6.5), Line(&[(15.4, 15.4), (21.0, 21.0)])];
pub(crate) const MORE: Icon =
    &[Circle((5.0, 12.0), 0.9), Circle((12.0, 12.0), 0.9), Circle((19.0, 12.0), 0.9)];
pub(crate) const PLUS: Icon = &[Line(&[(12.0, 5.0), (12.0, 19.0)]), Line(&[(5.0, 12.0), (19.0, 12.0)])];
pub(crate) const PEOPLE: Icon = &[
    Circle((9.0, 8.5), 3.5),
    Curve([(2.8, 19.5), (2.8, 15.5), (5.4, 13.5), (9.0, 13.5)]),
    Curve([(9.0, 13.5), (12.6, 13.5), (15.2, 15.5), (15.2, 19.5)]),
    Curve([(15.5, 5.3), (18.8, 6.2), (18.8, 10.8), (15.5, 11.7)]),
    Curve([(17.6, 14.2), (19.9, 15.0), (21.2, 16.8), (21.2, 19.5)]),
];
pub(crate) const PERSON: Icon = &[
    Circle((12.0, 8.5), 3.8),
    Curve([(4.5, 20.0), (4.5, 15.7), (7.5, 13.5), (12.0, 13.5)]),
    Curve([(12.0, 13.5), (16.5, 13.5), (19.5, 15.7), (19.5, 20.0)]),
];
pub(crate) const SERVER: Icon = &[
    Box(3.5, 4.0, 17.0, 7.0, 1.6),
    Box(3.5, 13.0, 17.0, 7.0, 1.6),
    Line(&[(7.0, 7.5), (8.0, 7.5)]),
    Line(&[(7.0, 16.5), (8.0, 16.5)]),
];
pub(crate) const SHARE: Icon = &[
    Line(&[(12.0, 15.0), (12.0, 3.5)]),
    Line(&[(8.0, 7.2), (12.0, 3.5), (16.0, 7.2)]),
    Line(&[(7.0, 11.0), (5.0, 11.0), (5.0, 20.5), (19.0, 20.5), (19.0, 11.0), (17.0, 11.0)]),
];
pub(crate) const CHAT: Icon = &[
    Closed(&[(3.0, 4.5), (21.0, 4.5), (21.0, 16.5), (12.0, 16.5), (7.0, 20.8), (7.0, 16.5), (3.0, 16.5)]),
    Line(&[(7.0, 8.8), (17.0, 8.8)]),
    Line(&[(7.0, 12.4), (13.5, 12.4)]),
];
/// Someone is asked.
pub(crate) const ASK: Icon = &[
    Closed(&[(4.0, 4.5), (20.0, 4.5), (20.0, 16.0), (11.0, 16.0), (6.5, 20.0), (6.5, 16.0), (4.0, 16.0)]),
    Line(&[(8.5, 10.2), (15.5, 10.2)]),
];
/// A door that is open.
pub(crate) const OPEN: Icon = &[
    Line(&[(5.5, 20.5), (5.5, 3.5), (14.5, 3.5), (14.5, 20.5)]),
    Line(&[(3.0, 20.5), (21.0, 20.5)]),
    Line(&[(11.3, 12.2), (11.3, 12.8)]),
    Line(&[(14.5, 6.0), (18.5, 6.0), (18.5, 20.5)]),
];
pub(crate) const LOCK: Icon = &[
    Box(5.0, 10.5, 14.0, 9.5, 1.6),
    Line(&[(8.0, 10.5), (8.0, 8.0)]),
    Curve([(8.0, 8.0), (8.0, 2.7), (16.0, 2.7), (16.0, 8.0)]),
    Line(&[(16.0, 8.0), (16.0, 10.5)]),
];
pub(crate) const CHECK: Icon = &[Line(&[(5.0, 12.5), (9.5, 17.0), (19.0, 7.5)])];
pub(crate) const CLOSED: Icon = &[Line(&[(9.0, 5.5), (15.5, 12.0), (9.0, 18.5)])];
pub(crate) const EXPANDED: Icon = &[Line(&[(5.5, 9.0), (12.0, 15.5), (18.5, 9.0)])];
pub(crate) const BACK: Icon = &[Line(&[(15.0, 5.5), (8.5, 12.0), (15.0, 18.5)])];

pub(crate) fn paint(painter: &Painter, area: Rect, icon: Icon, color: Color32) {
    let scale = area.width() / 24.0;
    let stroke = Stroke::new(1.7 * scale, color);
    let at = |(x, y): Point| area.min + vec2(x, y) * scale;
    let all = |points: &[Point]| points.iter().copied().map(at).collect::<Vec<Pos2>>();
    for part in icon {
        painter.add(match part {
            Line(points) => Shape::line(all(points), stroke),
            Closed(points) => Shape::closed_line(all(points), stroke),
            Curve(points) => {
                CubicBezierShape::from_points_stroke(points.map(at), false, Color32::TRANSPARENT, stroke)
                    .into()
            }
            Circle(center, radius) => Shape::circle_stroke(at(*center), radius * scale, stroke),
            Box(left, top, width, height, radius) => Shape::rect_stroke(
                Rect::from_min_max(at((*left, *top)), at((left + width, top + height))),
                radius * scale,
                stroke,
                StrokeKind::Middle,
            ),
        });
    }
}

/// From corner to corner, with a gap in the background's color next to it.
pub(crate) fn cross_out(painter: &Painter, area: Rect, color: Color32, background: Color32) {
    let scale = area.width() / 24.0;
    let line = |offset: f32, color| {
        let start = area.min + vec2(3.0 + offset, 3.0) * scale;
        let end = area.min + vec2(21.0 + offset, 21.0) * scale;
        painter.line_segment([start, end], Stroke::new(1.7 * scale, color));
    };
    line(2.2, background);
    line(0.0, color);
}

#[cfg(test)]
mod tests {
    use eframe::egui::pos2;

    use super::*;

    #[test]
    fn icons_stay_on_their_grid() {
        for icon in [
            EYE,
            POINTER,
            SCREEN,
            FOLDER,
            CLIPBOARD,
            SPEAKER,
            KEYBOARD,
            PIN,
            FULL_SCREEN,
            WINDOW,
            LEAVE,
            HERE,
            PEN,
            LINE,
            ARROW,
            BOX,
            CIRCLE,
            FADE,
            UNDO,
            CLEAR,
            GEAR,
            FIND,
            MORE,
            PLUS,
            PEOPLE,
            PERSON,
            SERVER,
            SHARE,
            CHAT,
            ASK,
            OPEN,
            LOCK,
            CHECK,
            CLOSED,
            EXPANDED,
            BACK,
        ] {
            for part in icon {
                let points = match part {
                    Line(points) | Closed(points) => points.to_vec(),
                    Curve(points) => points.to_vec(),
                    Circle((x, y), r) => vec![(x - r, y - r), (x + r, y + r)],
                    Box(x, y, w, h, _) => vec![(*x, *y), (x + w, y + h)],
                };
                for (x, y) in points {
                    let position = pos2(x, y);
                    assert!(
                        Rect::from_min_max(pos2(1.0, 1.0), pos2(23.0, 23.0)).contains(position),
                        "{position}"
                    );
                }
            }
        }
    }
}
