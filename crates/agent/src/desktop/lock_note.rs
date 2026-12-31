//! What the screen says while the computer's own keyboard and mouse are locked. Each platform puts it at the top of every
//! screen, in a window that clicks pass through.

use ab_glyph::{Font, FontRef};
use tiny_skia::{Color, FillRule, LineJoin, PathBuilder, Pixmap, Rect, Stroke, Transform};

use super::marks::{label, paint};

#[cfg(not(windows))]
const HOW: &str = "Hold Esc for 3 seconds to unlock them.";
#[cfg(windows)]
const HOW: &str = "Hold Esc for 3 seconds to unlock them, or press Ctrl+Alt+Del.";

/// Transparent, so that it is not right at the edge.
const ABOVE: f32 = 14.0;
const PADDING: f32 = 20.0;
const HEIGHT: f32 = 72.0;

/// The text for a screen with this scale. `None` only if there is no memory for it.
pub(super) fn picture(who: &str, scale: f32) -> Option<Pixmap> {
    let font = FontRef::try_from_slice(epaint_default_fonts::UBUNTU_LIGHT).ok()?;
    // Better no name than one with holes in it.
    let is_readable = who.chars().all(|c| c == ' ' || font.glyph_id(c).0 != 0);
    let who = if is_readable { who } else { "Whoever is connected" };
    let (title, title_width) =
        label(&font, &format!("{who} has locked this keyboard and mouse."), scale * 1.15);
    let (how, how_width) = label(&font, HOW, scale);
    let width = title_width.max(how_width) + 2.0 * PADDING * scale;
    let mut picture = Pixmap::new(width.ceil() as u32, ((ABOVE + HEIGHT) * scale).ceil() as u32)?;

    // A thick outline rounds the corners.
    let radius = 10.0 * scale;
    let inner =
        Rect::from_xywh(radius, ABOVE * scale + radius, width - 2.0 * radius, HEIGHT * scale - 2.0 * radius)?;
    let inner = PathBuilder::from_rect(inner);
    let background = paint(Color::from_rgba8(27, 30, 35, 255));
    let stroke = Stroke { width: 2.0 * radius, line_join: LineJoin::Round, ..Stroke::default() };
    picture.stroke_path(&inner, &background, &stroke, Transform::identity(), None);
    picture.fill_path(&inner, &background, FillRule::Winding, Transform::identity(), None);

    let lines = [
        (title, title_width, 30.0, Color::WHITE),
        (how, how_width, 55.0, Color::from_rgba8(255, 190, 120, 255)),
    ];
    for (text, text_width, below, color) in lines {
        let place = Transform::from_translate((width - text_width) / 2.0, (ABOVE + below) * scale);
        if let Some(text) = text {
            picture.fill_path(&text, &paint(color), FillRule::Winding, place, None);
            // The font is a light one.
            let stroke = Stroke { width: 0.4 * scale, ..Stroke::default() };
            picture.stroke_path(&text, &paint(color), &stroke, place, None);
        }
    }
    Some(picture)
}
