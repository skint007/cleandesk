//! Shows marks on a Mac, in a window that covers the screen and that clicks pass through.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::*;
use objc2_core_foundation::*;
use objc2_core_graphics::*;
use tiny_skia::Pixmap;

use super::marks::{Area, Place, Surface};
use crate::lock;

/// The window itself, and what shows the picture in it.
type Window = (Retained<NSPanel>, Retained<NSImageView>);

thread_local! {
    /// By the number of the overlay. Only used on the main thread.
    static WINDOWS: RefCell<HashMap<u64, Window>> = RefCell::default();
}

pub(super) struct Overlay<F> {
    /// Another one for each.
    number: u64,
    /// Where the selected screen is, with the main one at the origin and going down.
    selected: F,
    /// That, and the height of the main screen, on which positions depend.
    shown: Option<(CGRect, f64)>,
    /// Counts the windows.
    windows: u32,
    /// The newest picture that the main thread has not shown yet.
    next: Arc<Mutex<Option<Picture>>>,
}

/// Red, green, blue and alpha of each pixel.
struct Picture {
    data: Vec<u8>,
    width: usize,
    height: usize,
}

impl<F: FnMut() -> Option<CGRect>> Overlay<F> {
    pub fn new(selected: F) -> Self {
        static OVERLAYS: AtomicU64 = AtomicU64::new(0);
        let number = OVERLAYS.fetch_add(1, Ordering::Relaxed);
        Self { number, selected, shown: None, windows: 0, next: Arc::default() }
    }
}

impl<F: FnMut() -> Option<CGRect>> Surface for Overlay<F> {
    fn prepare(&mut self) -> Option<Place> {
        let Some(area) = (self.selected)() else {
            self.hide();
            return None;
        };
        let main_height = CGDisplayBounds(CGMainDisplayID()).size.height;
        if self.shown != Some((area, main_height)) {
            self.shown = Some((area, main_height));
            self.windows += 1;
            // What is still on its way was meant for the window before.
            self.next = Arc::default();
            let number = self.number;
            DispatchQueue::main().exec_async(move || {
                let main = MainThreadMarker::new().expect("the main queue runs on the main thread");
                close(number);
                let window = open(main, area, main_height);
                WINDOWS.with_borrow_mut(|windows| windows.insert(number, window));
            });
        }
        Some(Place {
            screen: (area.origin.x as i32, area.origin.y as i32),
            window: self.windows,
            // Not the finest resolution of a Retina display. That would be four times the work for each
            // picture, and makes little difference for thick lines.
            width: area.size.width as u32,
            height: area.size.height as u32,
            scale: 1.0,
        })
    }

    fn present(&mut self, canvas: &Pixmap, _changed: &[Area]) {
        let picture = Picture {
            data: canvas.data().to_vec(),
            width: canvas.width() as usize,
            height: canvas.height() as usize,
        };
        // If the last one was not shown yet, this one takes its place.
        if lock(&self.next).replace(picture).is_none() {
            let (next, number) = (self.next.clone(), self.number);
            DispatchQueue::main().exec_async(move || {
                let picture = lock(&next).take();
                if let Some(image) = picture.and_then(|p| to_image(&p.data, p.width, p.height)) {
                    WINDOWS.with_borrow(|windows| {
                        if let Some((_, view)) = windows.get(&number) {
                            view.setImage(Some(&image));
                        }
                    });
                }
            });
        }
    }

    fn poll(&mut self, _canvas: &Pixmap) {}

    fn hide(&mut self) {
        self.shown = None;
        lock(&self.next).take();
        let number = self.number;
        DispatchQueue::main().exec_async(move || close(number));
    }
}

fn close(number: u64) {
    if let Some((panel, _)) = WINDOWS.with_borrow_mut(|windows| windows.remove(&number)) {
        panel.close();
    }
}

fn open(main: MainThreadMarker, area: CGRect, main_height: f64) -> Window {
    let panel = cover(main, frame(area, main_height));
    let view = NSImageView::new(main);
    view.setFrame(CGRect::new(CGPoint::ZERO, area.size));
    view.setImageScaling(NSImageScaling::ScaleAxesIndependently);
    panel.setContentView(Some(&view));
    panel.orderFrontRegardless();
    (panel, view)
}

/// Where a window has to be to cover this display. Windows are placed by their bottom left corner, going up from that
/// of the main screen.
pub(super) fn frame(area: CGRect, main_height: f64) -> CGRect {
    CGRect::new(CGPoint::new(area.origin.x, main_height - area.origin.y - area.size.height), area.size)
}

/// An empty window on top of everything else that clicks pass through. Not visible yet.
pub(super) fn cover(main: MainThreadMarker, frame: CGRect) -> Retained<NSPanel> {
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(main),
        frame,
        NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
        NSBackingStoreType::Buffered,
        false,
    );
    // SAFETY: we keep a reference of our own, so closing must not release it as well.
    unsafe { panel.setReleasedWhenClosed(false) };
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setHasShadow(false);
    panel.setIgnoresMouseEvents(true);
    panel.setHidesOnDeactivate(false);
    // Over the menu bar and the Dock too.
    panel.setLevel(NSScreenSaverWindowLevel);
    // Again, because at the level before that, macOS moves windows out from under the menu bar.
    panel.setFrame_display(frame, false);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::IgnoresCycle,
    );
    panel
}

/// Makes an image from the red, green, blue and alpha of each pixel, with the colors multiplied by alpha.
pub(super) fn to_image(pixels: &[u8], width: usize, height: usize) -> Option<Retained<NSImage>> {
    if pixels.len() < width * height * 4 {
        return None;
    }
    let data = CFData::from_bytes(pixels);
    let provider = CGDataProvider::with_cf_data(Some(&data))?;
    let colors = CGColorSpace::new_device_rgb()?;
    // SAFETY: the data has this many rows and columns, and there is no decoding table.
    let image = unsafe {
        CGImage::new(
            width,
            height,
            8,
            32,
            width * 4,
            Some(&colors),
            CGBitmapInfo(CGImageAlphaInfo::PremultipliedLast.0),
            Some(&provider),
            std::ptr::null(),
            false,
            CGColorRenderingIntent::RenderingIntentDefault,
        )
    }?;
    let size = CGSize::new(width as f64, height as f64);
    Some(NSImage::initWithCGImage_size(NSImage::alloc(), &image, size))
}
