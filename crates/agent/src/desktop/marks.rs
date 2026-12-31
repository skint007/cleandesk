//! What a viewer shows on top of the screen: a pointer with their name, ripples and drawings.
//!
//! [`Scene`] knows what there is and draws it. Each platform has a [`Surface`] that puts the result on the
//! screen in a window that clicks pass through.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::time::{Duration, Instant};

use ab_glyph::{Font, FontRef, OutlineCurve, PxScale, ScaleFont};
use cleandesk_proto::{Mark, MarkColor, Point, Shape};
use tiny_skia::{Color, FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, Stroke, Transform};
use tracing::warn;

/// How long a finished drawing stays, and how long it then takes to disappear.
const STAY: Duration = Duration::from_millis(3200);
const FADE: Duration = Duration::from_millis(800);
const PING: Duration = Duration::from_millis(1100);
const FRAME_TIME: Duration = Duration::from_millis(16);
/// Limits what a viewer can make us remember and draw.
const MAX_DRAWINGS: usize = 200;
const MAX_POINTS: usize = 5000;
const MAX_POINTS_IN_ALL: usize = 20_000;
/// Marks that wait to be drawn. More than that means that drawing is stuck.
const MAX_WAITING: usize = 256;
/// How long to wait after it did not work. Windows and other systems do not allow it for a moment while they
/// show something of their own.
const RETRY: Duration = Duration::from_secs(2);

/// Puts pictures on top of the selected screen. Everything happens on one thread.
pub(crate) trait Surface {
    /// Gets ready to show something on the selected screen. `None` if that does not work right now.
    fn prepare(&mut self) -> Option<Place>;
    /// Shows the canvas. Only this part of it is different from the last time.
    fn present(&mut self, canvas: &Pixmap, changed: Area);
    /// Called regularly while something is shown, for what the system wants from us.
    fn poll(&mut self, canvas: &Pixmap);
    fn hide(&mut self);
}

/// What a surface covers. One that differs from the last one means that there is a new window, with nothing
/// on it yet.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Place {
    /// Something that is different for each screen.
    pub screen: (i32, i32),
    /// Counts the windows.
    pub window: u32,
    /// In pixels of the canvas.
    pub width: u32,
    pub height: u32,
    /// How many of those a line of normal thickness needs for each unit.
    pub scale: f32,
}

/// Says when to try again after something did not work.
#[cfg_attr(target_os = "macos", allow(dead_code))]
#[derive(Default)]
pub(crate) struct Attempts(Option<Instant>);

#[cfg_attr(target_os = "macos", allow(dead_code))]
impl Attempts {
    pub fn allowed(&self) -> bool {
        self.0.is_none_or(|failed| failed.elapsed() >= RETRY)
    }

    pub fn failed(&mut self, reason: &dyn std::fmt::Display) {
        // Once is enough for the log.
        if self.0.replace(Instant::now()).is_none() {
            warn!("cannot show anything on top of the screen for now: {reason}");
        }
    }

    pub fn worked(&mut self) {
        self.0 = None;
    }
}

/// Sends marks to the thread that draws them.
pub struct Marks {
    sender: SyncSender<Mark>,
    /// One did not fit.
    lost: Arc<AtomicBool>,
}

/// The other end of [`Marks`].
pub(crate) struct Queue {
    pub marks: Receiver<Mark>,
    lost: Arc<AtomicBool>,
}

impl Marks {
    pub(crate) fn new() -> (Self, Queue) {
        let (sender, marks) = sync_channel(MAX_WAITING);
        let lost = Arc::new(AtomicBool::new(false));
        (Self { sender, lost: lost.clone() }, Queue { marks, lost })
    }

    /// Never waits, because the session must not depend on whether drawing works.
    pub fn send(&self, mut mark: Mark) {
        if let Mark::Extend(points) = &mut mark {
            points.truncate(MAX_POINTS);
            points.shrink_to_fit();
        }
        if self.sender.try_send(mark).is_err() {
            self.lost.store(true, Ordering::Release);
        }
    }
}

impl Queue {
    /// Brings the scene up to date with everything that has arrived.
    pub fn apply(&self, scene: &mut Scene, now: Instant) {
        // Read first. What is sent after a loss can still be waiting, and must not survive it either.
        let lost = self.lost.swap(false, Ordering::Acquire);
        for mark in self.marks.try_iter() {
            scene.apply(mark, now);
        }
        if lost {
            // It could have been the one that takes everything away. Better nothing than something that stays.
            scene.reset();
        }
    }
}

/// Shows what arrives until the sender is dropped. `open` runs on a new thread.
pub(crate) fn start<S: Surface>(
    name: String,
    open: impl FnOnce() -> anyhow::Result<S> + Send + 'static,
) -> Marks {
    let (sender, queue) = Marks::new();
    std::thread::spawn(move || {
        match open() {
            Ok(mut surface) => {
                run(&queue, &mut surface, Scene::new(name));
                surface.hide();
            }
            Err(e) => {
                warn!("cannot show anything on top of the screen: {e:#}");
                // So that the sender does not fail.
                while queue.marks.recv().is_ok() {}
            }
        }
    });
    sender
}

fn run(queue: &Queue, surface: &mut impl Surface, mut scene: Scene) {
    let mut shown: Option<(Place, Pixmap)> = None;
    loop {
        let started = Instant::now();
        queue.apply(&mut scene, started);
        scene.expire(started);
        if scene.is_empty() {
            if shown.take().is_some() {
                surface.hide();
            }
            scene.forget_canvas();
        } else if let Some(place) = surface.prepare() {
            if shown.as_ref().is_some_and(|(before, _)| before.screen != place.screen) {
                // They belong to the screen before.
                scene.clear();
            }
            if shown.as_ref().is_none_or(|(before, _)| *before != place) {
                scene.forget_canvas();
                shown = Pixmap::new(place.width, place.height).map(|canvas| (place, canvas));
            }
            if let Some((place, canvas)) = &mut shown {
                if let Some(changed) = scene.draw(canvas, place.scale, started) {
                    surface.present(canvas, changed);
                }
                surface.poll(canvas);
            }
        } else if shown.take().is_some() {
            surface.hide();
        }
        let wait = match (&shown, scene.is_moving()) {
            (_, true) => FRAME_TIME,
            // The system still wants answers now and then.
            (Some(_), false) => Duration::from_millis(100),
            (None, false) if !scene.is_empty() => RETRY,
            (None, false) => Duration::from_secs(3600),
        };
        match queue.marks.recv_timeout(wait) {
            Ok(mark) => scene.apply(mark, Instant::now()),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        // Several movements in one go look the same and cost less.
        std::thread::sleep(FRAME_TIME.saturating_sub(started.elapsed()));
    }
}

/// A part of the canvas, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Area {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

impl Area {
    pub fn width(&self) -> u32 {
        self.right - self.left
    }

    pub fn height(&self) -> u32 {
        self.bottom - self.top
    }

    pub fn union(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    fn touches(&self, other: &Self) -> bool {
        self.left < other.right
            && other.left < self.right
            && self.top < other.bottom
            && other.top < self.bottom
    }

    /// Around these points with some space, but within the canvas. `None` if nothing is left.
    fn around(points: &[(f32, f32)], space: f32, canvas: &Pixmap) -> Option<Self> {
        let edge = |pick: fn(&(f32, f32)) -> f32, start: f32, choose: fn(f32, f32) -> f32| {
            points.iter().map(pick).fold(start, choose)
        };
        let limit = |v: f32, max: u32| v.clamp(0.0, max as f32) as u32;
        let area = Self {
            left: limit((edge(|p| p.0, f32::MAX, f32::min) - space).floor(), canvas.width()),
            top: limit((edge(|p| p.1, f32::MAX, f32::min) - space).floor(), canvas.height()),
            right: limit((edge(|p| p.0, f32::MIN, f32::max) + space).ceil(), canvas.width()),
            bottom: limit((edge(|p| p.1, f32::MIN, f32::max) + space).ceil(), canvas.height()),
        };
        (area.left < area.right && area.top < area.bottom).then_some(area)
    }
}

enum Kind {
    Pointer,
    Ping,
    Drawing { shape: Shape, fades: bool },
}

struct Item {
    kind: Kind,
    color: MarkColor,
    points: Vec<Point>,
    /// When it appeared, or was finished.
    since: Option<Instant>,
    /// Different from what is on the canvas.
    changed: bool,
    /// Where it is on the canvas.
    drawn: Option<Area>,
}

pub(crate) struct Scene {
    name: String,
    font: Option<FontRef<'static>>,
    /// From the back to the front. The pointer, if there is one, is not in here.
    items: Vec<Item>,
    pointer: Option<Item>,
    /// What removed items have left on the canvas.
    leftover: Option<Area>,
}

impl Scene {
    pub fn new(name: String) -> Self {
        let font = FontRef::try_from_slice(epaint_default_fonts::UBUNTU_LIGHT).ok();
        Self { name, font, items: Vec::new(), pointer: None, leftover: None }
    }

    pub fn apply(&mut self, mark: Mark, now: Instant) {
        let new =
            |kind, color, points, since| Item { kind, color, points, since, changed: true, drawn: None };
        match mark {
            Mark::Pointer { at: None, .. } => {
                if let Some(pointer) = self.pointer.take() {
                    self.discard(&pointer);
                }
            }
            Mark::Pointer { at: Some(at), color } => {
                let pointer = self.pointer.get_or_insert_with(|| new(Kind::Pointer, color, vec![], None));
                pointer.points = vec![at];
                pointer.color = color;
                pointer.changed = true;
            }
            Mark::Ping { at, color } => self.add(new(Kind::Ping, color, vec![at], Some(now))),
            Mark::Start { shape, color, fades, at } => {
                self.finish(now);
                self.add(new(Kind::Drawing { shape, fades }, color, vec![at], None));
            }
            Mark::Extend(points) => {
                if let Some(item) = self.unfinished() {
                    if !matches!(item.kind, Kind::Drawing { shape: Shape::Pen, .. }) {
                        item.points.truncate(1);
                        item.points.extend(points.last());
                    } else {
                        let room = MAX_POINTS.saturating_sub(item.points.len());
                        item.points.extend(points.into_iter().take(room));
                    }
                    item.changed = true;
                    self.limit_points();
                }
            }
            Mark::Finish => self.finish(now),
            Mark::Undo => {
                if let Some(index) = self.items.iter().rposition(Item::is_drawing) {
                    let item = self.items.remove(index);
                    self.discard(&item);
                }
            }
            Mark::Clear => self.clear(),
        }
    }

    /// Removes everything, including the pointer.
    pub fn reset(&mut self) {
        self.clear();
        if let Some(pointer) = self.pointer.take() {
            self.discard(&pointer);
        }
    }

    pub fn clear(&mut self) {
        for item in std::mem::take(&mut self.items) {
            self.discard(&item);
        }
    }

    fn add(&mut self, item: Item) {
        if self.items.len() == MAX_DRAWINGS {
            let oldest = self.items.remove(0);
            self.discard(&oldest);
        }
        self.items.push(item);
    }

    /// Every point costs time whenever its drawing is drawn again.
    fn limit_points(&mut self) {
        let mut points: usize = self.items.iter().map(|item| item.points.len()).sum();
        while points > MAX_POINTS_IN_ALL {
            let oldest = self.items.remove(0);
            points -= oldest.points.len();
            self.discard(&oldest);
        }
    }

    fn unfinished(&mut self) -> Option<&mut Item> {
        self.items.iter_mut().rfind(|item| item.is_drawing()).filter(|item| item.since.is_none())
    }

    fn finish(&mut self, now: Instant) {
        if let Some(item) = self.unfinished() {
            item.since = Some(now);
        }
    }

    fn discard(&mut self, item: &Item) {
        self.leftover = join(self.leftover, item.drawn);
    }

    /// Nothing to show, now or later.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty() && self.pointer.is_none()
    }

    /// Whether it changes by itself.
    pub fn is_moving(&self) -> bool {
        self.items.iter().any(|item| match item.kind {
            Kind::Ping => true,
            Kind::Drawing { fades, .. } => fades && item.since.is_some(),
            Kind::Pointer => false,
        })
    }

    /// Has to be called when the next canvas is a new one.
    pub fn forget_canvas(&mut self) {
        self.leftover = None;
        for item in self.items.iter_mut().chain(&mut self.pointer) {
            item.changed = true;
            item.drawn = None;
        }
    }

    /// Removes what is over.
    pub fn expire(&mut self, now: Instant) {
        let mut leftover = self.leftover;
        self.items.retain(|item| {
            let over = item.age(now) >= item.lifetime();
            if over {
                leftover = join(leftover, item.drawn);
            }
            !over
        });
        self.leftover = leftover;
    }

    /// Brings the canvas up to date. Returns which part of it is different now.
    pub fn draw(&mut self, canvas: &mut Pixmap, scale: f32, now: Instant) -> Option<Area> {
        self.expire(now);
        let mut damage = self.leftover.take();
        let label = self.font.as_ref().map(|font| label(font, &self.name, scale));
        let label_width = label.as_ref().map_or(0.0, |(_, width)| *width);
        for item in self.items.iter_mut().chain(&mut self.pointer) {
            // Those that move by themselves.
            item.changed |= match item.kind {
                Kind::Ping => true,
                Kind::Drawing { .. } => item.opacity(now) < 1.0,
                Kind::Pointer => false,
            };
            if std::mem::take(&mut item.changed) {
                let before = item.drawn;
                item.drawn = item.area(canvas, scale, label_width);
                damage = join(damage, join(before, item.drawn));
            }
        }
        let damage = damage?;
        // Drawing on a piece of its own size cuts everything off at the edges of the damage.
        let mut piece = Pixmap::new(damage.width(), damage.height())?;
        let shift = Transform::from_translate(-(damage.left as f32), -(damage.top as f32));
        for item in self.items.iter().chain(&self.pointer) {
            if item.drawn.is_some_and(|drawn| drawn.touches(&damage)) {
                item.paint(&mut piece, shift, canvas, scale, now, label.as_ref());
            }
        }
        let (row, width) = (canvas.width() as usize * 4, damage.width() as usize * 4);
        for (y, line) in piece.data().chunks_exact(width).enumerate() {
            let start = (damage.top as usize + y) * row + damage.left as usize * 4;
            canvas.data_mut()[start..start + width].copy_from_slice(line);
        }
        Some(damage)
    }
}

fn join(a: Option<Area>, b: Option<Area>) -> Option<Area> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.union(b)),
        (a, b) => a.or(b),
    }
}

/// Turns the viewer's positions into pixels.
fn place_on(canvas: &Pixmap) -> impl Fn(&Point) -> (f32, f32) + use<> {
    let scale = |v: u16, size: u32| f32::from(v) / f32::from(u16::MAX) * (size - 1) as f32;
    let (width, height) = (canvas.width(), canvas.height());
    move |(x, y)| (scale(*x, width), scale(*y, height))
}

/// The outline of a name, starting at the origin of its baseline, and how wide it is.
pub(super) fn label(font: &FontRef<'static>, name: &str, scale: f32) -> (Option<Path>, f32) {
    let size = PxScale::from(16.0 * scale);
    let scaled = font.as_scaled(size);
    let factor = scaled.h_scale_factor();
    let mut path = PathBuilder::new();
    let mut x = 0.0;
    for c in name.chars() {
        let id = font.glyph_id(c);
        // Not in this font.
        if id.0 == 0 {
            continue;
        }
        let at = |p: ab_glyph::Point| (x + p.x * factor, -p.y * factor);
        let mut end = None;
        for curve in font.outline(id).map(|outline| outline.curves).unwrap_or_default() {
            let (from, to) = match &curve {
                OutlineCurve::Line(from, to)
                | OutlineCurve::Quad(from, _, to)
                | OutlineCurve::Cubic(from, _, _, to) => (at(*from), at(*to)),
            };
            if end != Some(from) {
                path.move_to(from.0, from.1);
            }
            match curve {
                OutlineCurve::Line(..) => path.line_to(to.0, to.1),
                OutlineCurve::Quad(_, a, _) => path.quad_to(at(a).0, at(a).1, to.0, to.1),
                OutlineCurve::Cubic(_, a, b, _) => {
                    path.cubic_to(at(a).0, at(a).1, at(b).0, at(b).1, to.0, to.1);
                }
            }
            end = Some(to);
        }
        x += scaled.h_advance(id);
    }
    (path.finish(), x)
}

fn size_of(canvas: &Pixmap) -> (f32, f32) {
    (canvas.width() as f32, canvas.height() as f32)
}

/// Left, top, width and height of the label with a name of this width: below and to the right of the pointer, or
/// on the other side where the screen ends.
fn label_place(
    (x, y): (f32, f32),
    name: f32,
    scale: f32,
    (canvas_width, canvas_height): (f32, f32),
) -> (f32, f32, f32, f32) {
    let (width, height) = (name + 2.0 * LABEL_PADDING * scale, LABEL_HEIGHT * scale);
    let (right, below) = (x + 14.0 * scale, y + 18.0 * scale);
    let left = if right + width <= canvas_width { right } else { x - 4.0 * scale - width };
    let top = if below + height <= canvas_height { below } else { y - 4.0 * scale - height };
    (left.max(0.0), top.max(0.0), width, height)
}

const LABEL_HEIGHT: f32 = 24.0;
const LABEL_PADDING: f32 = 8.0;

impl Item {
    fn is_drawing(&self) -> bool {
        matches!(self.kind, Kind::Drawing { .. })
    }

    fn age(&self, now: Instant) -> Duration {
        self.since.map_or(Duration::ZERO, |since| now.saturating_duration_since(since))
    }

    fn lifetime(&self) -> Duration {
        match self.kind {
            Kind::Ping => PING,
            Kind::Drawing { fades: true, .. } => STAY + FADE,
            _ => Duration::MAX,
        }
    }

    fn opacity(&self, now: Instant) -> f32 {
        match self.kind {
            Kind::Drawing { fades: true, .. } => {
                1.0 - self.age(now).saturating_sub(STAY).div_duration_f32(FADE).min(1.0)
            }
            _ => 1.0,
        }
    }

    fn area(&self, canvas: &Pixmap, scale: f32, label: f32) -> Option<Area> {
        let points: Vec<_> = self.points.iter().map(place_on(canvas)).collect();
        match self.kind {
            Kind::Pointer => {
                let (x, y) = points[0];
                let (left, top, width, height) = label_place(points[0], label, scale, size_of(canvas));
                let arrow = (x + 12.0 * scale, y + 17.0 * scale);
                let corners = [(x, y), arrow, (left, top), (left + width, top + height)];
                Area::around(&corners, 3.0 * scale, canvas)
            }
            Kind::Ping => Area::around(&points, 46.0 * scale, canvas),
            // The head of an arrow sticks out.
            Kind::Drawing { .. } => Area::around(&points, 24.0 * scale, canvas),
        }
    }

    fn paint(
        &self,
        piece: &mut Pixmap,
        shift: Transform,
        canvas: &Pixmap,
        scale: f32,
        now: Instant,
        label: Option<&(Option<Path>, f32)>,
    ) {
        let points: Vec<_> = self.points.iter().map(place_on(canvas)).collect();
        let [r, g, b] = self.color.rgb();
        let color = |opacity: f32| Color::from_rgba8(r, g, b, (opacity * 255.0) as u8);
        let mut line = |path: &Path, width: f32, color: Color| {
            let stroke = Stroke {
                width: width * scale,
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Stroke::default()
            };
            piece.stroke_path(path, &paint(color), &stroke, shift, None);
        };
        match self.kind {
            Kind::Pointer => self.paint_pointer(piece, shift, points[0], scale, label, size_of(canvas)),
            Kind::Ping => {
                let progress = self.age(now).div_duration_f32(PING);
                for delay in [0.0, 0.25] {
                    let part = progress - delay;
                    let (x, y) = points[0];
                    if (0.0..1.0).contains(&part)
                        && let Some(circle) = PathBuilder::from_circle(x, y, (6.0 + part * 34.0) * scale)
                    {
                        line(&circle, 6.0, Color::from_rgba8(0, 0, 0, ((1.0 - part) * 90.0) as u8));
                        line(&circle, 3.5, color(1.0 - part));
                    }
                }
            }
            Kind::Drawing { shape, .. } => {
                if let Some(path) = outline(shape, &points, scale) {
                    let opacity = self.opacity(now);
                    // Visible on any background.
                    line(&path, 6.5, Color::from_rgba8(0, 0, 0, (opacity * 90.0) as u8));
                    line(&path, 4.0, color(opacity));
                }
            }
        }
    }

    fn paint_pointer(
        &self,
        piece: &mut Pixmap,
        shift: Transform,
        (x, y): (f32, f32),
        scale: f32,
        label: Option<&(Option<Path>, f32)>,
        canvas: (f32, f32),
    ) {
        let [r, g, b] = self.color.rgb();
        let fill = paint(Color::from_rgba8(r, g, b, 255));
        let mut arrow = PathBuilder::new();
        arrow.move_to(x, y);
        for (right, down) in [(0.0, 17.0), (4.4, 13.0), (11.8, 12.2)] {
            arrow.line_to(x + right * scale, y + down * scale);
        }
        arrow.close();
        if let Some(arrow) = arrow.finish() {
            let stroke = Stroke { width: 3.0 * scale, line_join: LineJoin::Round, ..Stroke::default() };
            piece.stroke_path(&arrow, &paint(Color::WHITE), &stroke, shift, None);
            piece.fill_path(&arrow, &fill, FillRule::Winding, shift, None);
        }
        let Some((Some(name), width)) = label else { return };
        let (left, top, width, height) = label_place((x, y), *width, scale, canvas);
        // A thick outline rounds the corners.
        let radius = 6.0 * scale;
        if let Some(inner) = tiny_skia::Rect::from_xywh(
            left + radius,
            top + radius,
            width - 2.0 * radius,
            height - 2.0 * radius,
        ) {
            let inner = PathBuilder::from_rect(inner);
            let stroke = Stroke { width: 2.0 * radius, line_join: LineJoin::Round, ..Stroke::default() };
            piece.stroke_path(&inner, &fill, &stroke, shift, None);
            piece.fill_path(&inner, &fill, FillRule::Winding, shift, None);
        }
        let light = matches!(self.color, MarkColor::Red | MarkColor::Blue);
        let text = paint(if light { Color::WHITE } else { Color::from_rgba8(20, 23, 27, 255) });
        let shift = shift.pre_translate(left + LABEL_PADDING * scale, top + 17.0 * scale);
        piece.fill_path(name, &text, FillRule::Winding, shift, None);
        // The font is a light one.
        let stroke = Stroke { width: 0.5 * scale, ..Stroke::default() };
        piece.stroke_path(name, &text, &stroke, shift, None);
    }
}

pub(super) fn paint(color: Color) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    paint
}

fn outline(shape: Shape, points: &[(f32, f32)], scale: f32) -> Option<Path> {
    let (start, end) = (*points.first()?, *points.last()?);
    let mut path = PathBuilder::new();
    match shape {
        Shape::Box | Shape::Circle => {
            // At least a point wide, because nothing has no outline.
            let (left, top) = (start.0.min(end.0), start.1.min(end.1));
            let (width, height) = ((end.0 - start.0).abs().max(1.0), (end.1 - start.1).abs().max(1.0));
            let area = tiny_skia::Rect::from_xywh(left, top, width, height)?;
            return match shape {
                Shape::Box => Some(PathBuilder::from_rect(area)),
                _ => PathBuilder::from_oval(area),
            };
        }
        Shape::Pen => {
            path.move_to(start.0, start.1);
            for pair in points.windows(2).skip(1) {
                // Through the middle between points, which rounds the corners.
                let middle = ((pair[0].0 + pair[1].0) / 2.0, (pair[0].1 + pair[1].1) / 2.0);
                path.quad_to(pair[0].0, pair[0].1, middle.0, middle.1);
            }
            path.line_to(end.0 + 0.01, end.1);
        }
        Shape::Line | Shape::Arrow => {
            path.move_to(start.0, start.1);
            path.line_to(end.0 + 0.01, end.1);
            if shape == Shape::Arrow {
                let angle = (end.1 - start.1).atan2(end.0 - start.0);
                for side in [2.6, -2.6] {
                    let (sin, cos) = (angle + side).sin_cos();
                    path.move_to(end.0, end.1);
                    path.line_to(end.0 + 16.0 * scale * cos, end.1 + 16.0 * scale * sin);
                }
            }
        }
    }
    path.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: MarkColor = MarkColor::Red;
    const MIDDLE: Point = (u16::MAX / 2, u16::MAX / 2);

    struct Test {
        scene: Scene,
        canvas: Pixmap,
        now: Instant,
    }

    impl Test {
        fn new() -> Self {
            Self {
                scene: Scene::new("Anna".into()),
                canvas: Pixmap::new(400, 300).unwrap(),
                now: Instant::now(),
            }
        }

        fn apply(&mut self, mark: Mark) -> &mut Self {
            self.scene.apply(mark, self.now);
            self
        }

        fn after(&mut self, milliseconds: u64) -> &mut Self {
            self.now += Duration::from_millis(milliseconds);
            self
        }

        fn draw(&mut self) -> Option<Area> {
            let changed = self.scene.draw(&mut self.canvas, 1.0, self.now);
            // Drawing only what has changed gives the same as drawing everything.
            let mut fresh = Pixmap::new(400, 300).unwrap();
            let drawn: Vec<_> = self.scene.items.iter().chain(&self.scene.pointer).map(|i| i.drawn).collect();
            self.scene.forget_canvas();
            self.scene.draw(&mut fresh, 1.0, self.now);
            for (item, drawn) in self.scene.items.iter_mut().chain(&mut self.scene.pointer).zip(drawn) {
                item.drawn = drawn;
            }
            assert!(self.canvas.data() == fresh.data());
            changed
        }

        fn alpha(&self, x: u32, y: u32) -> u8 {
            self.canvas.pixel(x, y).unwrap().alpha()
        }

        fn is_blank(&self) -> bool {
            self.canvas.data().iter().all(|byte| *byte == 0)
        }
    }

    fn start(shape: Shape, fades: bool) -> Mark {
        Mark::Start { shape, color: RED, fades, at: (0, 0) }
    }

    #[test]
    fn drawings_fade() {
        let mut test = Test::new();
        test.apply(start(Shape::Line, true)).apply(Mark::Extend(vec![(9, 9), (u16::MAX, u16::MAX)]));
        test.draw();
        assert_eq!(test.alpha(200, 150), 255);
        // Not while it is being drawn.
        test.after(60_000).draw();
        assert_eq!(test.alpha(200, 150), 255);
        test.apply(Mark::Finish).after(3000).draw();
        assert_eq!(test.alpha(200, 150), 255);
        test.after(600).draw();
        assert!((100..200).contains(&test.alpha(200, 150)));
        test.after(500).draw();
        assert!(test.is_blank() && test.scene.is_empty());
    }

    #[test]
    fn others_stay_until_removed() {
        let mut test = Test::new();
        for shape in [Shape::Pen, Shape::Arrow, Shape::Box, Shape::Circle] {
            test.apply(start(shape, false)).apply(Mark::Extend(vec![MIDDLE])).apply(Mark::Finish);
            test.draw();
        }
        assert_eq!(test.after(60_000).draw(), None);
        // The pointer is not a drawing.
        test.apply(Mark::Pointer { at: Some(MIDDLE), color: RED }).draw();
        test.apply(Mark::Undo).draw();
        assert_eq!(test.scene.items.len(), 3);
        test.apply(Mark::Clear).draw();
        assert!(!test.is_blank());
        test.apply(Mark::Pointer { at: None, color: RED }).draw();
        assert!(test.is_blank() && test.scene.is_empty());
    }

    #[test]
    fn the_pointer_has_a_name_and_leaves_no_trace() {
        let mut test = Test::new();
        let first = test.apply(Mark::Pointer { at: Some(MIDDLE), color: RED }).draw().unwrap();
        assert!(first.width() > 50 && first.width() < 100, "{first:?}");
        for x in (0..=u16::MAX).step_by(5000) {
            let at = Some((x, u16::MAX - x));
            test.apply(Mark::Pointer { at, color: RED }).draw();
        }
        assert_eq!(test.alpha(210, 160), 0);
    }

    #[test]
    fn the_name_is_visible_at_every_edge() {
        let mut test = Test::new();
        for x in [0, u16::MAX / 2, u16::MAX] {
            for y in [0, u16::MAX / 2, u16::MAX] {
                test.apply(Mark::Pointer { at: Some((x, y)), color: RED }).draw();
                let solid = test.canvas.pixels().iter().filter(|pixel| pixel.alpha() == 255).count();
                assert!(solid > 1000, "{solid} at {x} {y}");
            }
        }
    }

    #[test]
    fn a_ping_ends_by_itself() {
        let mut test = Test::new();
        test.apply(Mark::Ping { at: MIDDLE, color: RED });
        test.after(300).draw();
        assert!(!test.is_blank() && test.scene.is_moving());
        test.after(1000).draw();
        assert!(test.is_blank() && test.scene.is_empty());
    }

    #[test]
    fn nothing_stays_if_marks_get_lost() {
        let (marks, queue) = Marks::new();
        let mut test = Test::new();
        marks.send(Mark::Pointer { at: Some(MIDDLE), color: RED });
        marks.send(start(Shape::Pen, false));
        for _ in 0..2 * MAX_WAITING {
            marks.send(Mark::Extend(vec![MIDDLE]));
        }
        marks.send(Mark::Clear);
        queue.apply(&mut test.scene, test.now);
        test.draw();
        assert!(test.is_blank() && test.scene.is_empty());
        // And it goes on working.
        marks.send(Mark::Ping { at: MIDDLE, color: RED });
        queue.apply(&mut test.scene, test.now);
        assert_eq!(test.scene.items.len(), 1);
    }

    #[test]
    fn a_viewer_cannot_send_too_much() {
        let mut test = Test::new();
        test.apply(Mark::Extend(vec![MIDDLE])).apply(Mark::Finish).apply(Mark::Undo);
        for _ in 0..300 {
            test.apply(start(Shape::Pen, false)).apply(Mark::Extend(vec![MIDDLE; 6000]));
        }
        assert_eq!(test.scene.items.last().unwrap().points.len(), MAX_POINTS);
        assert!(test.scene.items.iter().map(|item| item.points.len()).sum::<usize>() <= MAX_POINTS_IN_ALL);
        for _ in 0..300 {
            test.apply(start(Shape::Line, false));
        }
        assert_eq!(test.scene.items.len(), MAX_DRAWINGS);
    }
}
