//! What the viewers show on top of the screen: a pointer with their name, ripples and drawings, each person in a color
//! of their own.
//!
//! [`Scene`] knows what there is of one person, and [`Board`] draws them all. Each platform has a [`Surface`] that puts
//! the result on the screen in a window that clicks pass through. One for all, because each of these windows covers the
//! whole screen, which costs the system memory and work.

use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TryRecvError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ab_glyph::{Font, FontRef, OutlineCurve, PxScale, ScaleFont};
use cleandesk_proto::{Mark, MarkColor, Point, Shape};
use tiny_skia::{Color, FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, Stroke, Transform};
use tracing::warn;

use crate::lock;

/// How long a finished drawing stays, and how long it then takes to disappear.
const STAY: Duration = Duration::from_millis(3200);
const FADE: Duration = Duration::from_millis(800);
const PING: Duration = Duration::from_millis(1100);
const FRAME_TIME: Duration = Duration::from_millis(16);
/// Limits what each viewer can make us remember and draw.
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
    /// Shows the canvas. Only these parts of it are different from the last time.
    fn present(&mut self, canvas: &Pixmap, changed: &[Area]);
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

/// Sends the marks of one person to the thread that draws them. They go away when this is dropped.
pub struct Marks {
    sender: SyncSender<Mark>,
    /// One did not fit.
    lost: Arc<AtomicBool>,
    /// After the sender, so that the thread can already see that it is gone.
    bell: Bell,
}

/// The other end of [`Marks`].
pub(crate) struct Queue {
    pub marks: Receiver<Mark>,
    lost: Arc<AtomicBool>,
}

/// Wakes the thread that draws, also when it is dropped.
#[derive(Clone)]
pub(crate) struct Bell(SyncSender<()>);

impl Bell {
    pub fn new() -> (Self, Receiver<()>) {
        let (sender, rings) = sync_channel(1);
        (Self(sender), rings)
    }

    fn ring(&self) {
        // If it has not heard the last one yet, one is enough.
        let _ = self.0.try_send(());
    }
}

impl Drop for Bell {
    fn drop(&mut self) {
        self.ring();
    }
}

impl Marks {
    pub(crate) fn new(bell: Bell) -> (Self, Queue) {
        let (sender, marks) = sync_channel(MAX_WAITING);
        let lost = Arc::new(AtomicBool::new(false));
        (Self { sender, lost: lost.clone(), bell }, Queue { marks, lost })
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
        self.bell.ring();
    }
}

impl Queue {
    /// Brings the scene up to date with everything that has arrived. Returns `false` if that person is gone.
    fn apply(&self, scene: &mut Scene, now: Instant) -> bool {
        // Read first. What is sent after a loss can still be waiting, and must not survive it either.
        let lost = self.lost.swap(false, Ordering::Acquire);
        let is_there = loop {
            match self.marks.try_recv() {
                Ok(mark) => scene.apply(mark, now),
                Err(TryRecvError::Empty) => break true,
                Err(TryRecvError::Disconnected) => break false,
            }
        };
        if lost {
            // It could have been the one that takes everything away. Better nothing than something that stays.
            scene.reset();
        }
        is_there
    }
}

/// Shows the marks of several people. The result adds one, with their name and color. It all ends when that and all
/// [`Marks`] are dropped. `open` runs on a new thread.
pub(crate) fn start<S: Surface>(
    open: impl FnOnce() -> anyhow::Result<S> + Send + 'static,
) -> impl Fn(&str, MarkColor) -> Marks + Send + Sync {
    let (bell, rings) = Bell::new();
    let arrivals = Arc::<Mutex<Vec<(Queue, Scene)>>>::default();
    std::thread::spawn({
        let arrivals = arrivals.clone();
        move || match open() {
            Ok(mut surface) => {
                run(&arrivals, &rings, &mut surface);
                surface.hide();
            }
            Err(e) => {
                warn!("cannot show anything on top of the screen: {e:#}");
                // Nobody has to keep what nobody will see.
                while rings.recv().is_ok() {
                    lock(&arrivals).clear();
                }
            }
        }
    });
    move |name, color| {
        let (marks, queue) = Marks::new(bell.clone());
        lock(&arrivals).push((queue, Scene::new(name.to_owned(), color)));
        marks
    }
}

fn run(arrivals: &Mutex<Vec<(Queue, Scene)>>, rings: &Receiver<()>, surface: &mut impl Surface) {
    let mut people: Vec<Queue> = Vec::new();
    let mut board = Board::default();
    let mut shown: Option<(Place, Pixmap)> = None;
    loop {
        let started = Instant::now();
        for (queue, scene) in lock(arrivals).drain(..) {
            people.push(queue);
            board.scenes.push(scene);
        }
        for index in (0..people.len()).rev() {
            if !people[index].apply(&mut board.scenes[index], started) {
                people.remove(index);
                board.remove(index);
            }
        }
        board.expire(started);
        if board.is_empty() {
            if shown.take().is_some() {
                surface.hide();
            }
            board.forget_canvas();
        } else if let Some(place) = surface.prepare() {
            if shown.as_ref().is_some_and(|(before, _)| before.screen != place.screen) {
                // They belong to the screen before.
                board.scenes.iter_mut().for_each(Scene::clear);
            }
            if shown.as_ref().is_none_or(|(before, _)| *before != place) {
                board.forget_canvas();
                shown = Pixmap::new(place.width, place.height).map(|canvas| (place, canvas));
            }
            if let Some((place, canvas)) = &mut shown {
                let changed = board.draw(canvas, place.scale, started);
                if !changed.is_empty() {
                    surface.present(canvas, &changed);
                }
                surface.poll(canvas);
            }
        } else if shown.take().is_some() {
            surface.hide();
        }
        let wait = match (&shown, board.is_moving()) {
            (_, true) => FRAME_TIME,
            // The system still wants answers now and then.
            (Some(_), false) => Duration::from_millis(100),
            (None, false) if !board.is_empty() => RETRY,
            (None, false) => Duration::from_secs(3600),
        };
        if rings.recv_timeout(wait) == Err(RecvTimeoutError::Disconnected) {
            return;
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

    fn size(&self) -> u64 {
        u64::from(self.width()) * u64::from(self.height())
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

/// Several parts of the canvas. Two people can draw at opposite ends of the screen, and then what is between them must not
/// cost anything.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Areas(Vec<Area>);

impl Areas {
    /// More than that is put together, because each one costs a little too.
    const MOST: usize = 8;

    pub fn add(&mut self, mut area: Area) {
        while let Some((index, more)) = self
            .0
            .iter()
            .enumerate()
            .map(|(index, other)| (index, grows(other, &area)))
            .min_by_key(|(_, more)| *more)
            && (more <= 0 || self.0.len() == Self::MOST)
        {
            area = area.union(self.0.swap_remove(index));
        }
        self.0.push(area);
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// Makes every part that touches this one cover all of it.
    fn take_in(&mut self, whole: Area) {
        while let Some(index) =
            self.0.iter().position(|area| area.touches(&whole) && area.union(whole) != *area)
        {
            let area = self.0.swap_remove(index);
            self.add(area.union(whole));
        }
    }
}

/// How much larger one area for both is than two.
fn grows(a: &Area, b: &Area) -> i64 {
    a.union(*b).size() as i64 - a.size() as i64 - b.size() as i64
}

impl Extend<Area> for Areas {
    fn extend<T: IntoIterator<Item = Area>>(&mut self, areas: T) {
        areas.into_iter().for_each(|area| self.add(area));
    }
}

impl Deref for Areas {
    type Target = [Area];

    fn deref(&self) -> &[Area] {
        &self.0
    }
}

#[cfg_attr(test, derive(Clone))]
enum Kind {
    Pointer,
    Ping,
    Drawing { shape: Shape, fades: bool },
}

#[cfg_attr(test, derive(Clone))]
struct Item {
    kind: Kind,
    points: Vec<Point>,
    /// When it appeared, or was finished.
    since: Option<Instant>,
    /// From which point on it is different from what is on the canvas, if it is.
    changed: Option<usize>,
    /// Where it is on the canvas.
    drawn: Option<Area>,
}

/// What one person shows.
#[cfg_attr(test, derive(Clone))]
pub(crate) struct Scene {
    name: String,
    color: MarkColor,
    /// The name as it is drawn at this scale, and how wide it is.
    label: Option<(f32, Option<Path>, f32)>,
    /// Where it is: left, top, width and height.
    label_at: Option<Label>,
    /// From the back to the front. The pointer, if there is one, is not in here.
    items: Vec<Item>,
    pointer: Option<Item>,
    /// What removed items have left on the canvas.
    leftover: Areas,
}

type Label = (f32, f32, f32, f32);

impl Scene {
    pub fn new(name: String, color: MarkColor) -> Self {
        let (items, leftover) = (Vec::new(), Areas::default());
        Self { name, color, label: None, label_at: None, items, pointer: None, leftover }
    }

    pub fn apply(&mut self, mark: Mark, now: Instant) {
        let new = |kind, points, since| Item { kind, points, since, changed: Some(0), drawn: None };
        match mark {
            Mark::Pointer(None) => {
                if let Some(pointer) = self.pointer.take() {
                    self.discard(&pointer);
                }
            }
            Mark::Pointer(Some(at)) => {
                let pointer = self.pointer.get_or_insert_with(|| new(Kind::Pointer, vec![], None));
                pointer.points = vec![at];
                pointer.changed = Some(0);
            }
            Mark::Ping(at) => self.add(new(Kind::Ping, vec![at], Some(now))),
            Mark::Start { shape, fades, at } => {
                self.finish(now);
                self.add(new(Kind::Drawing { shape, fades }, vec![at], None));
            }
            Mark::Extend(points) => {
                if let Some(item) = self.unfinished() {
                    let from = if !matches!(item.kind, Kind::Drawing { shape: Shape::Pen, .. }) {
                        item.points.truncate(1);
                        item.points.extend(points.last());
                        0
                    } else {
                        let before = item.points.len();
                        item.points.extend(points.into_iter().take(MAX_POINTS.saturating_sub(before)));
                        // The line ended at the last one, and now has a curve there, which starts before it.
                        before.saturating_sub(2)
                    };
                    item.changed = Some(item.changed.map_or(from, |other| other.min(from)));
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
        self.leftover.extend(item.drawn);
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

    fn forget_canvas(&mut self) {
        self.leftover.clear();
        for item in self.items.iter_mut().chain(&mut self.pointer) {
            item.changed = Some(0);
            item.drawn = None;
        }
    }

    /// Removes what is over.
    fn expire(&mut self, now: Instant) {
        let leftover = &mut self.leftover;
        self.items.retain(|item| {
            let over = item.age(now) >= item.lifetime();
            if over {
                leftover.extend(item.drawn);
            }
            !over
        });
    }

    /// Finds out where things are now. Adds what is different on the canvas.
    fn place(&mut self, damage: &mut Areas, canvas: &Pixmap, scale: f32, now: Instant) {
        damage.extend(std::mem::take(&mut self.leftover).0);
        for item in self.items.iter_mut().chain(&mut self.pointer) {
            // Those that move by themselves.
            let is_moving = match item.kind {
                Kind::Ping => true,
                Kind::Drawing { .. } => item.opacity(now) < 1.0,
                Kind::Pointer => false,
            };
            let changed = item.changed.take();
            match if is_moving { Some(0) } else { changed } {
                None => {}
                Some(0) => {
                    let before = item.drawn;
                    item.drawn = item.area(0, canvas, scale, self.label_at);
                    damage.extend(before.into_iter().chain(item.drawn));
                }
                // A long line can go across the whole screen, where drawing everything again takes too long.
                Some(from) => {
                    let end = item.area(from, canvas, scale, None);
                    item.drawn = item.drawn.into_iter().chain(end).reduce(Area::union);
                    damage.extend(end);
                }
            }
        }
    }

    /// Where the pointer is on the canvas.
    fn tip(&self, canvas: &Pixmap) -> Option<(f32, f32)> {
        self.pointer.as_ref().map(|pointer| place_on(canvas)(&pointer.points[0]))
    }
}

/// Everything that is on top of the screen.
#[cfg_attr(test, derive(Clone))]
#[derive(Default)]
pub(crate) struct Board {
    font: Option<FontRef<'static>>,
    /// Of each person.
    scenes: Vec<Scene>,
    /// What those who are gone have left on the canvas.
    leftover: Areas,
}

impl Board {
    fn remove(&mut self, index: usize) {
        let mut scene = self.scenes.remove(index);
        scene.reset();
        self.leftover.extend(scene.leftover.0);
    }

    /// Nothing to show, now or later.
    fn is_empty(&self) -> bool {
        self.scenes.iter().all(Scene::is_empty)
    }

    /// Whether it changes by itself.
    fn is_moving(&self) -> bool {
        self.scenes.iter().any(Scene::is_moving)
    }

    /// Has to be called when the next canvas is a new one.
    fn forget_canvas(&mut self) {
        self.leftover.clear();
        self.scenes.iter_mut().for_each(Scene::forget_canvas);
    }

    fn expire(&mut self, now: Instant) {
        self.scenes.iter_mut().for_each(|scene| scene.expire(now));
    }

    /// Finds a place for each name where no other name and no other pointer is.
    fn place_names(&mut self, canvas: &Pixmap, scale: f32) {
        let font = self.font.get_or_insert_with(|| {
            FontRef::try_from_slice(epaint_default_fonts::UBUNTU_LIGHT).expect("it is a font")
        });
        let tips: Vec<_> = self.scenes.iter().map(|scene| scene.tip(canvas)).collect();
        let mut taken: Vec<Label> = Vec::new();
        for (index, scene) in self.scenes.iter_mut().enumerate() {
            let at = tips[index].map(|tip| {
                if scene.label.as_ref().is_none_or(|(at, ..)| *at != scale) {
                    let (path, width) = match label(font, &scene.name, scale) {
                        // None of its letters is in the font.
                        (None, _) => label(font, "?", scale),
                        found => found,
                    };
                    scene.label = Some((scale, path, width));
                }
                let width = scene.label.as_ref().map_or(0.0, |(.., width)| *width);
                let others = tips.iter().enumerate().filter(|(other, _)| *other != index);
                let arrows =
                    others.filter_map(|(_, tip)| tip.map(|(x, y)| (x, y, 12.0 * scale, 17.0 * scale)));
                let occupied: Vec<_> = taken.iter().copied().chain(arrows).collect();
                label_place(tip, width, scale, size_of(canvas), &occupied)
            });
            taken.extend(at);
            if scene.label_at != at {
                scene.label_at = at;
                // Also if it only makes room for somebody else.
                scene.pointer.iter_mut().for_each(|pointer| pointer.changed = Some(0));
            }
        }
    }

    /// Brings the canvas up to date. Returns which parts of it are different now.
    fn draw(&mut self, canvas: &mut Pixmap, scale: f32, now: Instant) -> Areas {
        self.expire(now);
        self.place_names(canvas, scale);
        let mut damage = std::mem::take(&mut self.leftover);
        for scene in &mut self.scenes {
            scene.place(&mut damage, canvas, scale, now);
        }
        // The soft edge of something is not quite the same if only a part of it is drawn, which one could see on a name.
        // Making one part larger can make it touch the next name.
        for _ in &self.scenes {
            for pointer in self.scenes.iter().filter_map(|scene| scene.pointer.as_ref()) {
                pointer.drawn.into_iter().for_each(|whole| damage.take_in(whole));
            }
        }
        for area in damage.iter() {
            // Drawing on a piece of its own size cuts everything off at the edges of the damage.
            let Some(mut piece) = Pixmap::new(area.width(), area.height()) else { continue };
            let shift = Transform::from_translate(-(area.left as f32), -(area.top as f32));
            let is_here = |item: &&Item| item.drawn.is_some_and(|drawn| drawn.touches(area));
            for scene in &self.scenes {
                for item in scene.items.iter().filter(is_here) {
                    item.paint(&mut piece, shift, canvas, scale, now, scene.color);
                }
            }
            // On top of everybody's drawings, and the names last, because they say who it is.
            let pointers =
                || self.scenes.iter().filter(|scene| scene.pointer.as_ref().is_some_and(|p| is_here(&p)));
            for scene in pointers() {
                scene.paint_arrow(&mut piece, shift, canvas, scale);
            }
            for scene in pointers() {
                scene.paint_name(&mut piece, shift, scale);
            }
            let (row, width) = (canvas.width() as usize * 4, area.width() as usize * 4);
            for (y, line) in piece.data().chunks_exact(width).enumerate() {
                let start = (area.top as usize + y) * row + area.left as usize * 4;
                canvas.data_mut()[start..start + width].copy_from_slice(line);
            }
        }
        damage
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
/// somewhere else around it where the screen ends, or where something is already.
fn label_place(
    (x, y): (f32, f32),
    name: f32,
    scale: f32,
    (canvas_width, canvas_height): (f32, f32),
    occupied: &[Label],
) -> Label {
    let (width, height) = (name + 2.0 * LABEL_PADDING * scale, LABEL_HEIGHT * scale);
    let (right, left) = (x + 14.0 * scale, x - 4.0 * scale - width);
    let (below, above) = (y + 18.0 * scale, y - 4.0 * scale - height);
    // With its edge, and a little space.
    let space = 2.0 * LABEL_EDGE * scale;
    let fits = |&(left, top): &(f32, f32)| {
        left >= 0.0 && top >= 0.0 && left + width <= canvas_width && top + height <= canvas_height
    };
    let is_free = |&(left, top): &(f32, f32)| {
        occupied.iter().all(|other| {
            left + width + space <= other.0
                || other.0 + other.2 + space <= left
                || top + height + space <= other.1
                || other.1 + other.3 + space <= top
        })
    };
    // Further and further away.
    let places = (0..2 * MarkColor::ALL.len()).flat_map(|step| {
        let away = step as f32 * (height + space);
        [(right, below + away), (left, below + away), (right, above - away), (left, above - away)]
    });
    let places: Vec<_> = places.filter(fits).collect();
    let place = places.iter().find(|place| is_free(place)).or(places.first());
    // A name can be wider than the screen.
    let (left, top) = place.copied().unwrap_or((right.min(canvas_width - width).max(0.0), above.max(0.0)));
    (left, top, width, height)
}

const LABEL_HEIGHT: f32 = 24.0;
const LABEL_PADDING: f32 = 8.0;
/// How far the edge of something goes around it, which makes it visible on any background.
const LABEL_EDGE: f32 = 1.5;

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

    /// Where it is from this point on. `label` belongs to a pointer.
    fn area(&self, from: usize, canvas: &Pixmap, scale: f32, label: Option<Label>) -> Option<Area> {
        let points: Vec<_> = self.points[from..].iter().map(place_on(canvas)).collect();
        match self.kind {
            Kind::Pointer => {
                let (x, y) = points[0];
                let mut corners = vec![(x, y), (x + 12.0 * scale, y + 17.0 * scale)];
                if let Some((left, top, width, height)) = label {
                    corners.extend([(left, top), (left + width, top + height)]);
                }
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
        color: MarkColor,
    ) {
        let points: Vec<_> = self.points.iter().map(place_on(canvas)).collect();
        let mut line = |path: &Path, width: f32, opacity: f32| {
            for (width, color) in [(width + 2.0 * LABEL_EDGE, color.edge()), (width, color.rgb())] {
                let stroke = Stroke {
                    width: width * scale,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    ..Stroke::default()
                };
                piece.stroke_path(path, &paint(with_opacity(color, opacity)), &stroke, shift, None);
            }
        };
        match self.kind {
            Kind::Pointer => {}
            Kind::Ping => {
                let progress = self.age(now).div_duration_f32(PING);
                for delay in [0.0, 0.25] {
                    let part = progress - delay;
                    let (x, y) = points[0];
                    if (0.0..1.0).contains(&part)
                        && let Some(circle) = PathBuilder::from_circle(x, y, (6.0 + part * 34.0) * scale)
                    {
                        line(&circle, 3.5, 1.0 - part);
                    }
                }
            }
            Kind::Drawing { shape, .. } => {
                if let Some(path) = outline(shape, &points, scale) {
                    line(&path, 4.0, self.opacity(now));
                }
            }
        }
    }
}

impl Scene {
    fn paint_arrow(&self, piece: &mut Pixmap, shift: Transform, canvas: &Pixmap, scale: f32) {
        let Some((x, y)) = self.tip(canvas) else { return };
        let mut arrow = PathBuilder::new();
        arrow.move_to(x, y);
        for (right, down) in [(0.0, 17.0), (4.4, 13.0), (11.8, 12.2)] {
            arrow.line_to(x + right * scale, y + down * scale);
        }
        arrow.close();
        if let Some(arrow) = arrow.finish() {
            let stroke =
                Stroke { width: 2.0 * LABEL_EDGE * scale, line_join: LineJoin::Round, ..Stroke::default() };
            piece.stroke_path(&arrow, &paint(with_opacity(self.color.edge(), 1.0)), &stroke, shift, None);
            piece.fill_path(
                &arrow,
                &paint(with_opacity(self.color.rgb(), 1.0)),
                FillRule::Winding,
                shift,
                None,
            );
        }
    }

    fn paint_name(&self, piece: &mut Pixmap, shift: Transform, scale: f32) {
        let (Some((_, Some(name), _)), Some((left, top, width, height))) = (&self.label, self.label_at)
        else {
            return;
        };
        let (fill, edge) =
            (paint(with_opacity(self.color.rgb(), 1.0)), paint(with_opacity(self.color.edge(), 1.0)));
        // A thick outline rounds the corners.
        let radius = 6.0 * scale;
        if let Some(inner) = tiny_skia::Rect::from_xywh(
            left + radius,
            top + radius,
            width - 2.0 * radius,
            height - 2.0 * radius,
        ) {
            let inner = PathBuilder::from_rect(inner);
            for (paint, more) in [(&edge, LABEL_EDGE * scale), (&fill, 0.0)] {
                let width = 2.0 * (radius + more);
                let stroke = Stroke { width, line_join: LineJoin::Round, ..Stroke::default() };
                piece.stroke_path(&inner, paint, &stroke, shift, None);
            }
            piece.fill_path(&inner, &fill, FillRule::Winding, shift, None);
        }
        let shift = shift.pre_translate(left + LABEL_PADDING * scale, top + 17.0 * scale);
        piece.fill_path(name, &edge, FillRule::Winding, shift, None);
        // The font is a light one.
        let stroke = Stroke { width: 0.5 * scale, ..Stroke::default() };
        piece.stroke_path(name, &edge, &stroke, shift, None);
    }
}

fn with_opacity([r, g, b]: [u8; 3], opacity: f32) -> Color {
    Color::from_rgba8(r, g, b, (opacity * 255.0) as u8)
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

    const END: u16 = u16::MAX;
    const MIDDLE: Point = (END / 2, END / 2);
    const ANNA: usize = 0;
    const BEN: usize = 1;
    const NAMES: [&str; 4] = ["Anna", "Ben", "Cleo", "Maximilian"];

    struct Test {
        board: Board,
        canvas: Pixmap,
        now: Instant,
        /// How different a pixel may be if only a part is drawn.
        rounding: u8,
    }

    impl Test {
        /// With so many people.
        fn new(people: usize) -> Self {
            let scene = |(name, color): (&str, MarkColor)| Scene::new(name.to_owned(), color);
            let scenes = NAMES.into_iter().zip(MarkColor::ALL).take(people).map(scene).collect();
            Self {
                board: Board { scenes, ..Board::default() },
                canvas: Pixmap::new(400, 300).unwrap(),
                now: Instant::now(),
                rounding: 2,
            }
        }

        fn apply(&mut self, person: usize, mark: Mark) -> &mut Self {
            self.board.scenes[person].apply(mark, self.now);
            self
        }

        fn after(&mut self, milliseconds: u64) -> &mut Self {
            self.now += Duration::from_millis(milliseconds);
            self
        }

        fn draw(&mut self) -> Areas {
            let before = self.canvas.clone();
            let changed = self.board.draw(&mut self.canvas, 1.0, self.now);
            // Nothing else is different, which the surface has to know.
            for (index, (old, new)) in before.pixels().iter().zip(self.canvas.pixels()).enumerate() {
                let (x, y) = (index as u32 % 400, index as u32 / 400);
                let is_in = |area: &Area| {
                    (area.left..area.right).contains(&x) && (area.top..area.bottom).contains(&y)
                };
                assert!(old == new || changed.iter().any(is_in), "{x} {y}");
            }
            // Drawing only what has changed gives the same as drawing everything.
            let (mut board, mut fresh) = (self.board.clone(), Pixmap::new(400, 300).unwrap());
            board.forget_canvas();
            board.draw(&mut fresh, 1.0, self.now);
            let mut pairs = self.canvas.data().iter().zip(fresh.data());
            assert!(pairs.all(|(now, fresh)| now.abs_diff(*fresh) <= self.rounding));
            changed
        }

        fn alpha(&self, x: u32, y: u32) -> u8 {
            self.canvas.pixel(x, y).unwrap().alpha()
        }

        fn is_blank(&self) -> bool {
            self.canvas.data().iter().all(|byte| *byte == 0)
        }

        /// How much of the picture has the color of this person.
        fn count(&self, person: usize) -> usize {
            let [r, g, b] = MarkColor::ALL[person].rgb();
            let pixels = self.canvas.pixels().iter();
            pixels
                .filter(|pixel| [pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()] == [r, g, b, 255])
                .count()
        }
    }

    fn start(shape: Shape, fades: bool) -> Mark {
        Mark::Start { shape, fades, at: (0, 0) }
    }

    #[test]
    fn drawings_fade() {
        let mut test = Test::new(1);
        test.apply(ANNA, start(Shape::Line, true)).apply(ANNA, Mark::Extend(vec![(9, 9), (END, END)]));
        test.draw();
        assert_eq!(test.alpha(200, 150), 255);
        // Not while it is being drawn.
        test.after(60_000).draw();
        assert_eq!(test.alpha(200, 150), 255);
        test.apply(ANNA, Mark::Finish).after(3000).draw();
        assert_eq!(test.alpha(200, 150), 255);
        test.after(600).draw();
        assert!((100..240).contains(&test.alpha(200, 150)));
        test.after(500).draw();
        assert!(test.is_blank() && test.board.is_empty());
    }

    #[test]
    fn others_stay_until_removed() {
        let mut test = Test::new(1);
        for shape in [Shape::Pen, Shape::Arrow, Shape::Box, Shape::Circle] {
            test.apply(ANNA, start(shape, false))
                .apply(ANNA, Mark::Extend(vec![MIDDLE]))
                .apply(ANNA, Mark::Finish);
            test.draw();
        }
        assert!(test.after(60_000).draw().is_empty());
        // The pointer is not a drawing.
        test.apply(ANNA, Mark::Pointer(Some(MIDDLE))).draw();
        test.apply(ANNA, Mark::Undo).draw();
        assert_eq!(test.board.scenes[ANNA].items.len(), 3);
        test.apply(ANNA, Mark::Clear).draw();
        assert!(!test.is_blank());
        test.apply(ANNA, Mark::Pointer(None)).draw();
        assert!(test.is_blank() && test.board.is_empty());
    }

    #[test]
    fn the_pointer_has_a_name_and_leaves_no_trace() {
        let mut test = Test::new(1);
        let first = test.apply(ANNA, Mark::Pointer(Some(MIDDLE))).draw();
        assert!(first.len() == 1 && (51..100).contains(&first[0].width()), "{first:?}");
        for x in (0..=END).step_by(5000) {
            test.apply(ANNA, Mark::Pointer(Some((x, END - x)))).draw();
        }
        assert_eq!(test.alpha(210, 160), 0);
    }

    #[test]
    fn nobody_hides_the_name_of_somebody_else() {
        let mut test = Test::new(NAMES.len());
        let mut alone = [0; NAMES.len()];
        for (person, seen) in alone.iter_mut().enumerate() {
            test.apply(person, Mark::Pointer(Some(MIDDLE))).draw();
            *seen = test.count(person);
            test.apply(person, Mark::Pointer(None)).draw();
        }
        for x in [0, END / 2, END] {
            for y in [0, END / 2, END] {
                for person in 0..NAMES.len() {
                    // All at the same point, and somebody else draws all over it.
                    test.apply(person, Mark::Pointer(Some((x, y))));
                    for height in (0..=END).step_by(900) {
                        let at = (0, height);
                        test.apply(person, Mark::Start { shape: Shape::Line, fades: false, at });
                        test.apply(person, Mark::Extend(vec![(END, height)]));
                    }
                }
                test.draw();
                let labels: Vec<_> = test.board.scenes.iter().map(|scene| scene.label_at.unwrap()).collect();
                for (index, (left, top, width, height)) in labels.iter().enumerate() {
                    assert!(*left >= 0.0 && *top >= 0.0 && left + width <= 400.0 && top + height <= 300.0);
                    for other in &labels[index + 1..] {
                        let is_apart = left + width <= other.0
                            || other.0 + other.2 <= *left
                            || top + height <= other.1
                            || other.1 + other.3 <= *top;
                        assert!(is_apart, "{labels:?}");
                    }
                }
                for person in 0..NAMES.len() {
                    test.apply(person, Mark::Clear);
                }
                test.draw();
                for (person, alone) in alone.iter().enumerate() {
                    // Without the arrow, which can be under that of somebody else, or outside.
                    assert!(test.count(person) + 130 > *alone, "{person} at {x} {y}");
                }
            }
        }
    }

    #[test]
    fn whoever_leaves_takes_everything_along() {
        let mut test = Test::new(2);
        for person in [ANNA, BEN] {
            // Across each other.
            test.apply(person, Mark::Pointer(Some(MIDDLE))).apply(person, Mark::Ping(MIDDLE));
            test.apply(person, start(Shape::Box, false)).apply(person, Mark::Extend(vec![MIDDLE]));
        }
        test.after(100).draw();
        assert!(test.count(ANNA) > 0 && test.count(BEN) > 0);
        // Each only undoes and clears their own.
        test.apply(BEN, Mark::Undo).apply(BEN, Mark::Clear).draw();
        assert_eq!(test.board.scenes[ANNA].items.len(), 2);
        test.board.remove(ANNA);
        test.draw();
        assert_eq!(test.count(ANNA), 0);
        test.board.remove(ANNA);
        test.draw();
        assert!(test.is_blank() && test.board.is_empty());
    }

    #[test]
    fn what_is_between_two_people_costs_nothing() {
        let mut test = Test::new(2);
        let (here, there) = ((2000, 2000), (END - 2000, END - 2000));
        test.apply(ANNA, Mark::Pointer(Some(here))).apply(BEN, Mark::Pointer(Some(there)));
        let changed = test.draw();
        assert_eq!(changed.len(), 2);
        assert!(changed.iter().map(Area::size).sum::<u64>() < 400 * 300 / 10, "{changed:?}");
        // Nothing has to be drawn for the one who does not move.
        assert_eq!(test.apply(ANNA, Mark::Pointer(Some((2100, 2000)))).draw().len(), 1);
    }

    #[test]
    fn a_long_line_only_costs_what_is_new() {
        let mut test = Test::new(1);
        // The soft edge of a curve is not quite the same if it goes out of the part that is drawn.
        test.rounding = 64;
        // Goes across itself again and again.
        let point = |step: u16| {
            let angle = f32::from(step) / 6.0;
            let at = |part: f32| ((0.5 + 0.4 * part) * f32::from(END)) as u16;
            (at((angle * 1.9).sin()), at((angle * 2.3).cos()))
        };
        test.apply(ANNA, Mark::Start { shape: Shape::Pen, fades: false, at: point(0) }).draw();
        for step in 1..200 {
            let changed = test.apply(ANNA, Mark::Extend(vec![point(step)])).draw();
            assert!(changed.iter().map(Area::size).sum::<u64>() < 400 * 300 / 4, "{changed:?}");
        }
        test.apply(ANNA, Mark::Undo).draw();
        assert!(test.is_blank());
    }

    #[test]
    fn names_are_never_cut() {
        let mut test = Test::new(NAMES.len());
        for step in 0..300_u16 {
            for person in 0..NAMES.len() {
                let angle = f32::from(step) / 15.0 + person as f32;
                let at = |part: f32| ((0.5 + 0.3 * part) * f32::from(END)) as u16;
                let at = (at((angle * 1.9).sin()), at((angle * 2.3).cos()));
                // Not all of them each time.
                if (usize::from(step) + person) % 3 > 0 {
                    test.apply(person, Mark::Pointer(Some(at)));
                }
            }
            // Compares it with the whole.
            test.draw();
        }
    }

    #[test]
    fn areas_stay_few() {
        let area = |left, top, size| Area { left, top, right: left + size, bottom: top + size };
        let mut areas = Areas::default();
        areas.extend([area(0, 0, 10), area(2, 2, 3), area(100, 100, 10)]);
        assert_eq!(*areas, [area(0, 0, 10), area(100, 100, 10)]);
        // One that covers both.
        areas.add(area(0, 0, 200));
        assert_eq!(*areas, [area(0, 0, 200)]);
        areas.extend((0..50).map(|index| area(300 + index * 20, index * 20, 10)));
        assert_eq!(areas.len(), Areas::MOST);
        for index in 0..50 {
            let all = area(300 + index * 20, index * 20, 10);
            assert!(areas.iter().any(|area| area.union(all) == *area));
        }
    }

    #[test]
    fn the_name_is_visible_at_every_edge() {
        let mut test = Test::new(1);
        for x in [0, END / 2, END] {
            for y in [0, END / 2, END] {
                test.apply(ANNA, Mark::Pointer(Some((x, y)))).draw();
                let solid = test.canvas.pixels().iter().filter(|pixel| pixel.alpha() == 255).count();
                assert!(solid > 1000, "{solid} at {x} {y}");
            }
        }
    }

    #[test]
    fn a_ping_ends_by_itself() {
        let mut test = Test::new(1);
        test.apply(ANNA, Mark::Ping(MIDDLE));
        test.after(300).draw();
        assert!(!test.is_blank() && test.board.is_moving());
        test.after(1000).draw();
        assert!(test.is_blank() && test.board.is_empty());
    }

    #[test]
    fn nothing_stays_if_marks_get_lost() {
        let (marks, queue) = Marks::new(Bell::new().0);
        let mut test = Test::new(1);
        marks.send(Mark::Pointer(Some(MIDDLE)));
        marks.send(start(Shape::Pen, false));
        for _ in 0..2 * MAX_WAITING {
            marks.send(Mark::Extend(vec![MIDDLE]));
        }
        marks.send(Mark::Clear);
        assert!(queue.apply(&mut test.board.scenes[ANNA], test.now));
        test.draw();
        assert!(test.is_blank() && test.board.is_empty());
        // And it goes on working.
        marks.send(Mark::Ping(MIDDLE));
        assert!(queue.apply(&mut test.board.scenes[ANNA], test.now));
        assert_eq!(test.board.scenes[ANNA].items.len(), 1);
        drop(marks);
        assert!(!queue.apply(&mut test.board.scenes[ANNA], test.now));
    }

    #[test]
    fn a_viewer_cannot_send_too_much() {
        let mut test = Test::new(2);
        test.apply(ANNA, Mark::Extend(vec![MIDDLE])).apply(ANNA, Mark::Finish).apply(ANNA, Mark::Undo);
        test.apply(BEN, start(Shape::Line, false));
        for _ in 0..300 {
            test.apply(ANNA, start(Shape::Pen, false)).apply(ANNA, Mark::Extend(vec![MIDDLE; 6000]));
        }
        let items = &test.board.scenes[ANNA].items;
        assert_eq!(items.last().unwrap().points.len(), MAX_POINTS);
        assert!(items.iter().map(|item| item.points.len()).sum::<usize>() <= MAX_POINTS_IN_ALL);
        for _ in 0..300 {
            test.apply(ANNA, start(Shape::Line, false));
        }
        assert_eq!(test.board.scenes[ANNA].items.len(), MAX_DRAWINGS);
        // That is not at the expense of others.
        assert_eq!(test.board.scenes[BEN].items.len(), 1);
    }
}
