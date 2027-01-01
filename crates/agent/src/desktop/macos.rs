//! macOS: ScreenCaptureKit for the screen and Core Graphics events for input.
//!
//! The user has to allow both in System Settings, under Screen Recording and System & App Protection
//! Override. The programming interface still calls the second one Accessibility, its old name. macOS
//! remembers that for the app's signature, so the agent runs from a signed bundle (see
//! `packaging/macos`).

use std::any::Any;
use std::cell::RefCell;
use std::process::{Child, Command, Stdio};
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use block2::RcBlock;
use cleandesk_proto::{InputEvent, MouseButton, Screen, keys};
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::*;
use objc2_core_foundation::*;
use objc2_core_graphics::*;
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::*;
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol, NSString};
use objc2_screen_capture_kit::*;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{info, warn};

use super::macos_lock::{MacLocker, OURS};
use super::macos_outline::Outline;
use super::macos_overlay::Overlay;
use super::tray::Tray;
use super::{
    Answer, Clipboard, Desktop, Frame, InputLock, Question, ScreenId, Screens, ScreensBackend, marks,
    polled_clipboard,
};
use crate::video::frame_channel;

const FPS: i32 = 30;
/// macOS draws scaled Retina modes with more pixels than the panel has, so larger is only slower.
const MAX_SIDE: usize = 2560;
const ASK_SECONDS: f64 = 30.0;
/// How long to keep trying when capture does not work. Covers a display that is waking up.
const GIVE_UP_AFTER: Duration = Duration::from_secs(10);
/// macOS sends the first picture right away, even if nothing on the screen moves.
const FIRST_FRAME: Duration = Duration::from_secs(5);

pub async fn open() -> Result<Desktop> {
    if !CGPreflightScreenCaptureAccess() {
        // A running program does not notice being allowed. Let launchd start a new one.
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(2));
            std::process::exit(1);
        });
        bail!("this Mac has not allowed CleanDesk Agent under Privacy & Security > Screen Recording");
    }
    if !controls_input(false) {
        warn!("input will not work until CleanDesk Agent is allowed under System & App Protection Override");
    }

    let awake = Awake::start();
    // macOS does not list sleeping displays, so the main one is only known once they are awake.
    let waking = Instant::now();
    while displays().is_empty() && waking.elapsed() < GIVE_UP_AFTER {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (frame_tx, frames) = frame_channel();
    let (started_tx, started) = oneshot::channel();
    let (capturing, capture_ended) = oneshot::channel::<()>();
    let (screens, backend) = Screens::new(Some(CGMainDisplayID().into()));
    let screen_for_input = backend.clone();
    let marks = Box::new({
        let screens = backend.clone();
        move |who: &str| {
            let screens = screens.clone();
            let area = move || shown_display(&screens).map(|display| CGDisplayBounds(display));
            marks::start(who.to_owned(), move || Ok(Overlay::new(area)))
        }
    });
    std::thread::Builder::new().name("capture".into()).spawn(move || {
        let _awake = awake;
        let _capturing = capturing;
        capture(&frame_tx, backend, started_tx);
    })?;
    started.await.context("screen capture stopped")??;
    let (input, mut events) = mpsc::channel(256);
    let runtime = tokio::runtime::Handle::current();
    std::thread::Builder::new().name("input".into()).spawn(move || {
        let mut injector = Injector::new(screen_for_input);
        let mut capture_ended = capture_ended;
        // When the user stops sharing, control has to end right away too, whatever the viewer does.
        while let Some(event) = runtime.block_on(async {
            tokio::select! {
                biased;
                _ = &mut capture_ended => None,
                event = events.recv() => event,
            }
        }) {
            injector.inject(event);
        }
        injector.release_all();
    })?;
    let (clipboard, backend) = Clipboard::new();
    polled_clipboard::start(backend);
    let lock = InputLock::new(MacLocker);
    Ok(Desktop { frames, input, clipboard, screens, marks, lock })
}

/// Makes macOS show its permission dialogs, if it has not asked before.
pub fn request_permissions() {
    if !CGPreflightScreenCaptureAccess() {
        warn!("not allowed to record the screen yet");
        CGRequestScreenCaptureAccess();
    }
    if !controls_input(false) {
        warn!("not allowed to control the mouse and keyboard yet");
        controls_input(true);
    }
}

/// Whether we are allowed to send input. With `ask`, macOS adds us to that list and tells the
/// user, unless we already are.
pub(super) fn controls_input(ask: bool) -> bool {
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        static kAXTrustedCheckOptionPrompt: &'static CFString;
        fn AXIsProcessTrustedWithOptions(options: &CFDictionary) -> u8;
    }
    // SAFETY: the dictionary has the documented key and value types.
    unsafe {
        let options = CFDictionary::<CFString, CFBoolean>::from_slices(
            &[kAXTrustedCheckOptionPrompt],
            &[CFBoolean::new(ask)],
        );
        AXIsProcessTrustedWithOptions(options.as_opaque()) != 0
    }
}

/// Runs the interface that [`announce`] needs. macOS only allows that on the main thread.
pub fn run_main_loop() {
    let main = MainThreadMarker::new().expect("called from the main thread");
    let app = NSApplication::sharedApplication(main);
    // No Dock icon or menu bar.
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.run();
}

pub fn show_tray(tray: Tray) {
    super::macos_tray::show(tray);
}

pub async fn ask(asked: String, origin: Option<String>) -> Result<Answer> {
    let message = with_origin(asked, origin);
    question(message, ["Decline", "Allow"], Some("Always allow")).await
}

pub(super) async fn confirm(asked: Question) -> Result<bool> {
    let message = with_origin(asked.text, asked.origin);
    Ok(question(message, [asked.no, asked.yes], None).await? == Answer::Once)
}

fn with_origin(text: String, origin: Option<String>) -> String {
    match origin {
        Some(origin) => format!("{text}\n\n{origin}"),
        None => text,
    }
}

/// `buttons` are for no and yes, and `always` is for that.
async fn question(
    message: String,
    buttons: [&'static str; 2],
    always: Option<&'static str>,
) -> Result<Answer> {
    let (answer_tx, answer) = oneshot::channel();
    std::thread::spawn(move || {
        let answer = show_question(&message, buttons, always, || answer_tx.is_closed());
        let _ = answer_tx.send(answer);
    });
    answer.await?.context("could not ask at the computer")
}

/// Waits for an answer, and takes the question away if `cancelled` says it no longer matters. `None`
/// if it could not be shown.
fn show_question(
    message: &str,
    [no, yes]: [&str; 2],
    always: Option<&str>,
    cancelled: impl Fn() -> bool,
) -> Option<Answer> {
    const ALTERNATE_BUTTON: usize = 1;
    const OTHER_BUTTON: usize = 2;
    // SAFETY: the dictionary has the documented key and value types, and the pointers are valid.
    unsafe {
        // The default button is for no, so that pressing Return by accident does nothing.
        let mut keys = vec![
            kCFUserNotificationAlertHeaderKey?,
            kCFUserNotificationAlertMessageKey?,
            kCFUserNotificationDefaultButtonTitleKey?,
            kCFUserNotificationAlternateButtonTitleKey?,
        ];
        let mut texts = vec!["CleanDesk", message, no, yes];
        if let Some(always) = always {
            keys.push(kCFUserNotificationOtherButtonTitleKey?);
            texts.push(always);
        }
        let texts: Vec<_> = texts.into_iter().map(CFString::from_str).collect();
        let texts: Vec<&CFString> = texts.iter().map(|text| &**text).collect();
        let options = CFDictionary::<CFString, CFString>::from_slices(&keys, &texts);
        let mut error = 0;
        let question = CFUserNotification::new(None, ASK_SECONDS, 0, &mut error, Some(options.as_opaque()))?;
        let mut response = 0;
        let asked = Instant::now();
        while question.receive_response(0.25, &mut response) != 0 {
            // The question has a time limit of its own. This is in case its answer gets lost.
            if cancelled() || asked.elapsed().as_secs_f64() > ASK_SECONDS + 2.0 {
                question.cancel();
                return Some(Answer::No);
            }
        }
        Some(match response & 0b11 {
            ALTERNATE_BUTTON => Answer::Once,
            OTHER_BUTTON => Answer::Always,
            _ => Answer::No,
        })
    }
}

thread_local! {
    /// The one that is shown, and its number. Only used on the main thread.
    static BANNER: RefCell<Option<(u64, Retained<NSPanel>)>> = const { RefCell::new(None) };
}

pub async fn announce(text: String) -> Box<dyn Any + Send> {
    static BANNERS: AtomicU64 = AtomicU64::new(0);
    let number = BANNERS.fetch_add(1, Ordering::Relaxed);
    DispatchQueue::main().exec_async(move || {
        let main = MainThreadMarker::new().expect("the main queue runs on the main thread");
        let panel = show_banner(main, &text).map(|panel| (number, panel));
        if let Some((_, before)) = BANNER.replace(panel) {
            // Only dropping it would leave it on the screen.
            before.close();
        }
    });
    Box::new(Banner(number))
}

/// Takes the one with this number away when dropped, unless another one has taken its place.
struct Banner(u64);

impl Drop for Banner {
    fn drop(&mut self) {
        let number = self.0;
        DispatchQueue::main().exec_async(move || {
            if let Some((_, panel)) =
                BANNER.with_borrow_mut(|banner| banner.take_if(|(shown, _)| *shown == number))
            {
                panel.close();
            }
        });
    }
}

/// A small window in the bottom right corner that clicks pass through.
fn show_banner(main: MainThreadMarker, text: &str) -> Option<Retained<NSPanel>> {
    let area = NSScreen::mainScreen(main)?.visibleFrame();
    let height = 18.0 * text.lines().count() as f64;
    let size = CGSize::new(320.0, height + 10.0);
    let origin = CGPoint::new(area.origin.x + area.size.width - size.width - 12.0, area.origin.y + 12.0);
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(main),
        CGRect::new(origin, size),
        NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
        NSBackingStoreType::Buffered,
        false,
    );
    // SAFETY: we keep a reference of our own, so closing must not release it as well.
    unsafe { panel.setReleasedWhenClosed(false) };
    panel.setLevel(NSStatusWindowLevel);
    panel.setIgnoresMouseEvents(true);
    panel.setHidesOnDeactivate(false);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    let label = NSTextField::labelWithString(&NSString::from_str(text), main);
    label.setAlignment(NSTextAlignment::Center);
    label.setFrame(CGRect::new(CGPoint::new(8.0, 5.0), CGSize::new(size.width - 16.0, height)));
    panel.contentView()?.addSubview(&label);
    panel.orderFrontRegardless();
    Some(panel)
}

/// Wakes the display, and keeps it and the Mac from going to sleep by themselves until dropped.
struct Awake(Option<Child>);

impl Awake {
    fn start() -> Self {
        let child = Command::new("/usr/bin/caffeinate")
            // Counts as user activity once, then prevents display sleep. That also keeps the Mac awake, but only
            // while the display is on, so it needs `-i` too. Ends with us even if we are killed.
            .args(["-u", "-d", "-i", "-w", &std::process::id().to_string()])
            .stdin(Stdio::null())
            .spawn();
        if let Err(e) = &child {
            warn!("could not keep this Mac awake: {e}");
        }
        Self(child.ok())
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

type FrameSender = watch::Sender<Option<Arc<Frame>>>;

/// Publishes the screen until nobody is watching. Starts over when macOS ends the stream, which it
/// does when displays change, but gives up if that keeps failing. Reports how the first start went.
fn capture(frames: &FrameSender, screens: ScreensBackend, started: oneshot::Sender<Result<()>>) {
    let mut started = Some(started);
    let mut failing_since = Instant::now();
    let mut outline = Outline::new();
    while !frames.is_closed() {
        let mut worked = false;
        let result = stream(frames, &screens, &mut outline, || {
            worked = true;
            if let Some(started) = started.take() {
                let _ = started.send(Ok(()));
            }
        });
        let e = match result {
            Ok(End::NobodyWatching) => return,
            Ok(End::OtherScreen) => {
                failing_since = Instant::now();
                continue;
            }
            // From the menu bar. Starting again would ignore what they just decided.
            Ok(End::StoppedByUser) => {
                info!("the user stopped screen sharing");
                return;
            }
            Err(e) => e,
        };
        warn!("screen capture stopped: {e:#}");
        if worked {
            failing_since = Instant::now();
        } else if failing_since.elapsed() > GIVE_UP_AFTER {
            if let Some(started) = started.take() {
                let _ = started.send(Err(e.context("could not capture the screen")));
            }
            return;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

enum End {
    NobodyWatching,
    OtherScreen,
    StoppedByUser,
}

/// Calls `on_start` once the first picture has arrived.
fn stream(
    frames: &FrameSender,
    screens: &ScreensBackend,
    outline: &mut Outline,
    on_start: impl FnOnce(),
) -> Result<End> {
    // Before the first picture, which would be dropped if its screen was not in the list yet.
    report_screens(screens);
    let wanted = shown_display(screens).context("no display is available")?;
    let position = screens.position();
    // First, so that it can be left out of the picture.
    let window = outline.show(CGDisplayBounds(wanted));
    let (display, left_out) = find(wanted, window)?;
    let (events_tx, events) = channel();
    let output = Output::new(wanted.into(), screens.clone(), frames.clone(), events_tx);
    // SAFETY: the configuration is only ours until the stream gets it. macOS calls `output` on the queue and on threads of
    // its own, and everything in it can be used from any thread. It can go while macOS is still about to call it, because we
    // do not wait for the end of the stream. Apple does not say what happens then. But the stream has weak references to
    // it, which find nothing in that case, as the class itself says at run time on macOS 27.3. We have not
    // looked at older ones. Any queue will do, and this one takes one call after the other.
    let stream = unsafe {
        let mode = CGDisplayCopyDisplayMode(display.displayID());
        let (width, height) = match &mode {
            // Real pixels rather than the scaled size.
            Some(mode) => (CGDisplayMode::pixel_width(Some(mode)), CGDisplayMode::pixel_height(Some(mode))),
            None => (display.width() as usize, display.height() as usize),
        };
        let longest = width.max(height).max(MAX_SIDE);
        let (width, height) = (width * MAX_SIDE / longest, height * MAX_SIDE / longest);
        let config = SCStreamConfiguration::new();
        config.setWidth(width);
        config.setHeight(height);
        config.setPixelFormat(kCVPixelFormatType_32BGRA);
        config.setMinimumFrameInterval(CMTime::new(1, FPS));
        // The viewer shows its own pointer.
        config.setShowsCursor(false);
        let filter =
            SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &left_out);
        let stream = SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &config,
            Some(ProtocolObject::from_ref(&*output)),
        );
        let queue = DispatchQueue::new("cleandesk.capture", None);
        stream
            .addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
            .map_err(|e| anyhow!("{e}"))?;
        info!("capturing {width}x{height}");
        stream
    };

    let _running = start(&stream)?;
    let mut on_start = Some(on_start);
    let started = Instant::now();
    loop {
        report_screens(screens);
        report_pointer(screens, wanted);
        outline.show(CGDisplayBounds(wanted));
        match events.recv_timeout(Duration::from_millis(33)) {
            Ok(StreamEvent::FirstFrame) => _ = on_start.take().map(|on_start| on_start()),
            Ok(StreamEvent::Stopped { by_user: true, .. }) => return Ok(End::StoppedByUser),
            Ok(StreamEvent::Stopped { reason, .. }) => bail!(reason),
            Err(RecvTimeoutError::Timeout) if frames.is_closed() => break Ok(End::NobodyWatching),
            // Also when its position has changed, because the pictures say it.
            Err(RecvTimeoutError::Timeout)
                if screens.shown() != Some(wanted.into()) || screens.position() != position =>
            {
                break Ok(End::OtherScreen);
            }
            Err(RecvTimeoutError::Timeout) if on_start.is_some() && started.elapsed() > FIRST_FRAME => {
                break Err(anyhow!("macOS did not send a picture"));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break Err(anyhow!("the stream ended")),
        }
    }
}

/// Starts a stream, which then runs until the result is dropped.
pub(super) fn start(stream: &Retained<SCStream>) -> Result<Running> {
    // Before `started`, so that it is dropped after that. Then a start is either noticed there, or comes before this one
    // stops the stream.
    let running = Running(stream.clone());
    let (started_tx, started) = channel();
    let late = stream.clone();
    let on_result = RcBlock::new(move |error: *mut NSError| {
        // SAFETY: macOS passes a valid error or null.
        let error = unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string());
        if started_tx.send(error).is_err() {
            // We have given up already, and the stream may not have listened to `Running` before it had started.
            // SAFETY: `late` keeps the stream. Apple does not say which threads may stop it, but gives no thread that it
            // would have to be either, and calls us on one of its own choice. To stop it twice only gives an error.
            unsafe { late.stopCaptureWithCompletionHandler(None) };
        }
    });
    // SAFETY: macOS keeps a copy of the block until it has called it, from another thread. What the block has can go there,
    // except that Apple does not say so for the stream, see above. Its argument is the one that macOS passes.
    unsafe { stream.startCaptureWithCompletionHandler(Some(&on_result)) };
    match started.recv_timeout(Duration::from_secs(10)).context("the capture did not start")? {
        Some(error) => bail!(error),
        None => Ok(running),
    }
}

/// Stops the stream when dropped. That does nothing if it has stopped already.
pub(super) struct Running(Retained<SCStream>);

impl Drop for Running {
    fn drop(&mut self) {
        // SAFETY: the stream is there for as long as we have it. Without a handler, there is nothing else to look after.
        unsafe { self.0.stopCaptureWithCompletionHandler(None) };
    }
}

/// The displays in use, from left to right.
fn displays() -> Vec<CGDirectDisplayID> {
    let mut ids = [0; 16];
    let mut count = 0;
    // SAFETY: there is room for as many as we say.
    unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    let mut ids = ids[..count as usize].to_vec();
    ids.sort_by_key(|id| {
        let area = CGDisplayBounds(*id);
        (area.origin.x as i64, area.origin.y as i64)
    });
    ids
}

/// The display to capture and to point at.
fn shown_display(screens: &ScreensBackend) -> Option<CGDirectDisplayID> {
    let all: Vec<_> = displays().into_iter().map(|display| (display.into(), display)).collect();
    screens.pick(&all).map(|(_, display)| display)
}

fn report_screens(screens: &ScreensBackend) {
    let size = |area: CGRect| Screen { width: area.size.width as u32, height: area.size.height as u32 };
    screens.report(displays().into_iter().map(|id| (id.into(), size(CGDisplayBounds(id)))).collect());
}

fn report_pointer(screens: &ScreensBackend, shown: CGDirectDisplayID) {
    let area = CGDisplayBounds(shown);
    let pointer = CGEvent::location(CGEvent::new(None).as_deref());
    let position = (pointer.x - area.origin.x, pointer.y - area.origin.y);
    screens.report_pointer(shown.into(), Some(position), (area.size.width, area.size.height));
}

/// The display, and the window in a list, which is empty if there is none.
fn find(
    display: CGDirectDisplayID,
    window: Option<CGWindowID>,
) -> Result<(Retained<SCDisplay>, Retained<NSArray<SCWindow>>)> {
    let mut attempts = 5;
    let mut content = shareable_content(Duration::from_secs(10))?;
    loop {
        // SAFETY: a list that cannot be changed, and that does not change any more once macOS has handed it over.
        let displays = unsafe { content.displays() };
        // SAFETY: a number that stays the same.
        let found = displays.iter().find(|other| unsafe { other.displayID() } == display);
        let found = found.context("this display is not available")?;
        // SAFETY: the same as for the displays.
        let windows = unsafe { content.windows() };
        // SAFETY: a number that stays the same.
        let ours = windows.iter().find(|other| Some(unsafe { other.windowID() }) == window);
        attempts -= 1;
        if ours.is_none() && window.is_some() {
            // It can take a moment until macOS lists a new window.
            if attempts > 0 {
                std::thread::sleep(Duration::from_millis(50));
                // The display is there already, so the picture does not depend on this.
                match shareable_content(Duration::from_millis(500)) {
                    Ok(newer) => content = newer,
                    Err(_) => attempts = 0,
                }
                continue;
            }
            warn!("the viewer sees the outline around the screen as well: macOS does not list it");
        }
        return Ok((found, NSArray::from_retained_slice(ours.as_slice())));
    }
}

pub(super) fn shareable_content(patience: Duration) -> Result<Retained<SCShareableContent>> {
    /// ScreenCaptureKit hands this over on another thread.
    struct Handover(Retained<SCShareableContent>);
    // SAFETY: nothing in it can be changed, and references are counted in a way that works from any thread. Apple does not
    // say whether the rest does too. But it makes the object on a thread of its own choice and only hands it over there,
    // so nobody could use it if it belonged to that one.
    unsafe impl Send for Handover {}

    let (tx, rx) = channel();
    let on_content = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        // SAFETY: macOS passes a valid object or null.
        let _ = tx.send(match unsafe { Retained::retain(content) } {
            Some(content) => Ok(Handover(content)),
            // SAFETY: the same goes for the error.
            None => Err(unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string())),
        });
    });
    // SAFETY: macOS keeps a copy of the block until it has called it, from another thread. What the block has can go there,
    // and its arguments are those that macOS passes.
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&on_content) };
    let content = rx
        .recv_timeout(patience)
        .context("macOS did not list the displays")?
        .map_err(|e| anyhow!(e.unwrap_or_else(|| "macOS did not list the displays".into())))?;
    Ok(content.0)
}

enum StreamEvent {
    FirstFrame,
    Stopped { by_user: bool, reason: String },
}

struct OutputState {
    screen: ScreenId,
    screens: ScreensBackend,
    frames: FrameSender,
    events: Sender<StreamEvent>,
    has_frame: AtomicBool,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and there is no Drop implementation.
    #[unsafe(super(NSObject))]
    #[ivars = OutputState]
    struct Output;

    // SAFETY: NSObject has all that this asks for.
    unsafe impl NSObjectProtocol for Output {}

    // SAFETY: the method has the signature that Apple gives it.
    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, _kind: SCStreamOutputType) {
            // Samples without an image only say that nothing changed.
            // SAFETY: the sample is there until we return, and the image for as long as we have it.
            if let Some(image) = unsafe { sample.image_buffer() }
                && let Some(frame) = copy_frame(&image)
            {
                let state = self.ivars();
                state.screens.publish(&state.frames, state.screen, frame);
                if !state.has_frame.swap(true, Ordering::Relaxed) {
                    let _ = state.events.send(StreamEvent::FirstFrame);
                }
            }
        }
    }

    // SAFETY: the method has the signature that Apple gives it.
    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            let by_user = error.code() == SCStreamErrorCode::UserStopped.0;
            let reason = error.localizedDescription().to_string();
            let _ = self.ivars().events.send(StreamEvent::Stopped { by_user, reason });
        }
    }
);

impl Output {
    fn new(
        screen: ScreenId,
        screens: ScreensBackend,
        frames: FrameSender,
        events: Sender<StreamEvent>,
    ) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputState {
            screen,
            screens,
            frames,
            events,
            has_frame: AtomicBool::new(false),
        });
        // SAFETY: the signature of NSObject's `init`.
        unsafe { msg_send![super(this), init] }
    }
}

fn copy_frame(image: &CVImageBuffer) -> Option<Frame> {
    // SAFETY: the pixels stay where they are until we unlock them. All of them are in one piece with this many rows of
    // `stride` bytes, because that is how it is with the format that the stream was asked for. Apple does not promise that
    // nobody writes to them meanwhile. We count on it that the stream does not use this memory for another picture while
    // the sample is there, which the caller still has.
    unsafe {
        if CVPixelBufferLockBaseAddress(image, CVPixelBufferLockFlags::ReadOnly) != kCVReturnSuccess {
            return None;
        }
        let (width, height) = (CVPixelBufferGetWidth(image), CVPixelBufferGetHeight(image));
        let stride = CVPixelBufferGetBytesPerRow(image);
        let frame = NonNull::new(CVPixelBufferGetBaseAddress(image)).and_then(|base| {
            let bytes = std::slice::from_raw_parts(base.cast::<u8>().as_ptr(), stride * height);
            Frame::from_rows(bytes, width, height, stride)
        });
        CVPixelBufferUnlockBaseAddress(image, CVPixelBufferLockFlags::ReadOnly);
        frame
    }
}

/// macOS leaves it to the sender to say which modifiers are down, whether a movement is a drag, and
/// whether a click is a double click.
struct Injector {
    screens: ScreensBackend,
    /// Whether anything was sent at all. Watching must not leave a trace.
    used: bool,
    /// Keys rather than flags, because the left and right ones share a flag.
    held_modifiers: Vec<u16>,
    held_keys: Vec<u16>,
    /// Caps Lock on the Mac itself when the session started.
    caps_before: bool,
    /// Caps Lock as the viewer sees it. A simulated press does not switch the real one.
    caps: bool,
    /// Where the viewer points, and on which display. A button that is let go after another screen was chosen
    /// still belongs to the display before.
    pointer: (u16, u16),
    display: Option<CGDirectDisplayID>,
    /// Where that was on the desktop at the last event.
    position: CGPoint,
    /// With the number of the press, in the order they were pressed. A drag belongs to the first.
    held_buttons: Vec<(MouseButton, i64)>,
    last_click: Option<Click>,
    clicks: i64,
    /// Goes up with every press. macOS uses it to tell that a press, a drag and a release belong
    /// together.
    press: i64,
}

struct Click {
    button: MouseButton,
    position: CGPoint,
    time: Instant,
}

impl Injector {
    fn new(screens: ScreensBackend) -> Self {
        let state = CGEventSource::flags_state(CGEventSourceStateID::HIDSystemState);
        let caps = state.contains(CGEventFlags::MaskAlphaShift);
        Self {
            screens,
            used: false,
            held_modifiers: Vec::new(),
            held_keys: Vec::new(),
            caps_before: caps,
            caps,
            pointer: (0, 0),
            display: None,
            position: CGPoint::ZERO,
            held_buttons: Vec::new(),
            last_click: None,
            clicks: 1,
            press: 0,
        }
    }

    fn inject(&mut self, event: InputEvent) {
        self.used |= event != InputEvent::ReleaseAll;
        let mut flags = CGEventFlags::empty();
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState);
        let source = source.as_deref();
        let event = match event {
            InputEvent::PointerMove { x, y } => {
                self.pointer = (x, y);
                self.display = shown_display(&self.screens);
                self.position = self.locate(self.pointer);
                let dragging = self.held_buttons.first().copied();
                let kind = match dragging.map(|(button, _)| button) {
                    None => CGEventType::MouseMoved,
                    Some(MouseButton::Left) => CGEventType::LeftMouseDragged,
                    Some(MouseButton::Right) => CGEventType::RightMouseDragged,
                    Some(_) => CGEventType::OtherMouseDragged,
                };
                let event = CGEvent::new_mouse_event(
                    source,
                    kind,
                    self.position,
                    number(dragging.map(|(button, _)| button)),
                );
                if let Some((_, press)) = dragging {
                    set_field(event.as_deref(), CGEventField::MouseEventNumber, press);
                }
                event
            }
            InputEvent::PointerButton { button, pressed } => {
                if pressed {
                    // Another display can have taken its place since the pointer last moved.
                    self.display = shown_display(&self.screens);
                }
                // The resolution may have changed too.
                self.position = self.locate(self.pointer);
                if pressed {
                    self.count_click(button);
                }
                let press = self.press_number(button, pressed);
                let kind = match (button, pressed) {
                    (MouseButton::Left, true) => CGEventType::LeftMouseDown,
                    (MouseButton::Left, false) => CGEventType::LeftMouseUp,
                    (MouseButton::Right, true) => CGEventType::RightMouseDown,
                    (MouseButton::Right, false) => CGEventType::RightMouseUp,
                    (_, true) => CGEventType::OtherMouseDown,
                    (_, false) => CGEventType::OtherMouseUp,
                };
                let event = CGEvent::new_mouse_event(source, kind, self.position, number(Some(button)));
                set_field(event.as_deref(), CGEventField::MouseEventClickState, self.clicks);
                set_field(event.as_deref(), CGEventField::MouseEventNumber, press);
                event
            }
            InputEvent::Scroll { dx, dy } => {
                // macOS counts up and left as positive.
                let pixels = |notches: f32| (-notches * 40.0).round() as i32;
                CGEvent::new_scroll_wheel_event2(
                    source,
                    CGScrollEventUnit::Pixel,
                    2,
                    pixels(dy),
                    pixels(dx),
                    0,
                )
            }
            InputEvent::Key { code, pressed } => {
                let Some(key) = virtual_key(code) else { return };
                if !modifier(code).is_empty() {
                    set_held(&mut self.held_modifiers, code, pressed);
                }
                // macOS does not repeat keys for us. The viewer sends a press again instead.
                let repeat = pressed && self.held_keys.contains(&code);
                set_held(&mut self.held_keys, code, pressed);
                if code == keys::CAPS_LOCK {
                    self.caps ^= pressed && !repeat;
                    return;
                }
                let event = CGEvent::new_keyboard_event(source, key, pressed);
                set_field(event.as_deref(), CGEventField::KeyboardEventAutorepeat, repeat.into());
                if pressed {
                    flags = own_flags(code);
                }
                event
            }
            InputEvent::ReleaseAll => return,
        };
        let Some(event) = event else {
            warn!("macOS did not create an input event");
            return;
        };
        // Replaces the flags that macOS filled in. Those include leftovers of earlier events, such as
        // the Fn flag of an arrow key, which would turn Command-A into something else.
        CGEvent::set_flags(Some(&event), flags | self.modifiers());
        // So that it still works while the Mac's own keyboard and mouse are locked.
        set_field(Some(&event), CGEventField::EventSourceUserData, OURS);
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
    }

    /// The point on the desktop for a position on the display that the viewer points at.
    fn locate(&self, (x, y): (u16, u16)) -> CGPoint {
        let there = self.display.filter(|display| displays().contains(display));
        let display = there.or_else(|| shown_display(&self.screens));
        let area = CGDisplayBounds(display.unwrap_or_else(|| CGMainDisplayID()));
        let scale = |v: u16, size: f64| f64::from(v) / f64::from(u16::MAX) * (size - 1.0);
        CGPoint::new(area.origin.x + scale(x, area.size.width), area.origin.y + scale(y, area.size.height))
    }

    /// Lets go of whatever is still down.
    fn release_all(&mut self) {
        if !self.used {
            return;
        }
        for code in self.held_keys.clone() {
            self.inject(InputEvent::Key { code, pressed: false });
        }
        for (button, _) in self.held_buttons.clone() {
            self.inject(InputEvent::PointerButton { button, pressed: false });
        }
        // macOS remembers the flags of the last event. This one puts them back, and does nothing else.
        self.caps = self.caps_before;
        self.inject(InputEvent::Key { code: keys::LEFT_META, pressed: false });
    }

    /// Updates which buttons are held. A release gets the number of its own press.
    fn press_number(&mut self, button: MouseButton, pressed: bool) -> i64 {
        let earlier = self.held_buttons.iter().position(|(held, _)| *held == button);
        let earlier = earlier.map(|index| self.held_buttons.remove(index).1);
        if pressed {
            self.press += 1;
            self.held_buttons.push((button, self.press));
            return self.press;
        }
        earlier.unwrap_or(self.press)
    }

    fn modifiers(&self) -> CGEventFlags {
        let caps = if self.caps { CGEventFlags::MaskAlphaShift } else { CGEventFlags::empty() };
        self.held_modifiers.iter().fold(caps, |flags, code| flags | modifier(*code))
    }

    fn count_click(&mut self, button: MouseButton) {
        let repeated = self.last_click.as_ref().is_some_and(|last| {
            last.button == button
                && last.time.elapsed() < Duration::from_millis(500)
                && (last.position.x - self.position.x).abs() < 4.0
                && (last.position.y - self.position.y).abs() < 4.0
        });
        self.clicks = if repeated { self.clicks + 1 } else { 1 };
        self.last_click = Some(Click { button, position: self.position, time: Instant::now() });
    }
}

fn set_field(event: Option<&CGEvent>, field: CGEventField, value: i64) {
    CGEvent::set_integer_value_field(event, field, value);
}

fn set_held<T: PartialEq>(held: &mut Vec<T>, item: T, pressed: bool) {
    held.retain(|other| *other != item);
    if pressed {
        held.push(item);
    }
}

fn number(button: Option<MouseButton>) -> CGMouseButton {
    CGMouseButton(match button {
        None | Some(MouseButton::Left) => 0,
        Some(MouseButton::Right) => 1,
        Some(MouseButton::Middle) => 2,
        Some(MouseButton::Back) => 3,
        Some(MouseButton::Forward) => 4,
    })
}

/// Flags that belong to the key itself, as on an Apple keyboard. Only for the press: macOS would keep
/// those of a release for later events.
fn own_flags(code: u16) -> CGEventFlags {
    match code {
        keys::UP | keys::DOWN | keys::LEFT | keys::RIGHT => {
            CGEventFlags::MaskSecondaryFn | CGEventFlags::MaskNumericPad
        }
        keys::HOME | keys::END | keys::PAGE_UP | keys::PAGE_DOWN | keys::INSERT | keys::DELETE => {
            CGEventFlags::MaskSecondaryFn
        }
        keys::F1..=keys::F10 | keys::F11 | keys::F12 | keys::F13..=keys::F20 => CGEventFlags::MaskSecondaryFn,
        keys::KP_7..=keys::KP_DOT
        | keys::KP_ASTERISK
        | keys::KP_SLASH
        | keys::KP_ENTER
        | keys::KP_EQUAL
        | keys::KP_COMMA => CGEventFlags::MaskNumericPad,
        _ => CGEventFlags::empty(),
    }
}

fn modifier(code: u16) -> CGEventFlags {
    match code {
        keys::LEFT_SHIFT | keys::RIGHT_SHIFT => CGEventFlags::MaskShift,
        keys::LEFT_CTRL | keys::RIGHT_CTRL => CGEventFlags::MaskControl,
        keys::LEFT_ALT | keys::RIGHT_ALT => CGEventFlags::MaskAlternate,
        keys::LEFT_META | keys::RIGHT_META => CGEventFlags::MaskCommand,
        _ => CGEventFlags::empty(),
    }
}

/// The `kVK_*` code for a key, which is its position on an Apple keyboard.
#[rustfmt::skip]
fn virtual_key(code: u16) -> Option<u16> {
    Some(match code {
        keys::A => 0x00, keys::S => 0x01, keys::D => 0x02, keys::F => 0x03, keys::H => 0x04,
        keys::G => 0x05, keys::Z => 0x06, keys::X => 0x07, keys::C => 0x08, keys::V => 0x09,
        keys::INTL_BACKSLASH => 0x0a, keys::B => 0x0b, keys::Q => 0x0c, keys::W => 0x0d,
        keys::E => 0x0e, keys::R => 0x0f, keys::Y => 0x10, keys::T => 0x11, keys::NUM_1 => 0x12,
        keys::NUM_2 => 0x13, keys::NUM_3 => 0x14, keys::NUM_4 => 0x15, keys::NUM_6 => 0x16,
        keys::NUM_5 => 0x17, keys::EQUAL => 0x18, keys::NUM_9 => 0x19, keys::NUM_7 => 0x1a,
        keys::MINUS => 0x1b, keys::NUM_8 => 0x1c, keys::NUM_0 => 0x1d, keys::RIGHT_BRACE => 0x1e,
        keys::O => 0x1f, keys::U => 0x20, keys::LEFT_BRACE => 0x21, keys::I => 0x22,
        keys::P => 0x23, keys::ENTER => 0x24, keys::L => 0x25, keys::J => 0x26,
        keys::APOSTROPHE => 0x27, keys::K => 0x28, keys::SEMICOLON => 0x29,
        keys::BACKSLASH => 0x2a, keys::COMMA => 0x2b, keys::SLASH => 0x2c, keys::N => 0x2d,
        keys::M => 0x2e, keys::DOT => 0x2f, keys::TAB => 0x30, keys::SPACE => 0x31,
        keys::GRAVE => 0x32, keys::BACKSPACE => 0x33, keys::ESC => 0x35, keys::RIGHT_META => 0x36,
        keys::LEFT_META => 0x37, keys::LEFT_SHIFT => 0x38, keys::CAPS_LOCK => 0x39,
        keys::LEFT_ALT => 0x3a, keys::LEFT_CTRL => 0x3b, keys::RIGHT_SHIFT => 0x3c,
        keys::RIGHT_ALT => 0x3d, keys::RIGHT_CTRL => 0x3e, keys::F17 => 0x40, keys::KP_DOT => 0x41,
        keys::KP_ASTERISK => 0x43, keys::KP_PLUS => 0x45, keys::NUM_LOCK => 0x47,
        keys::VOLUME_UP => 0x48, keys::VOLUME_DOWN => 0x49, keys::MUTE => 0x4a,
        keys::KP_SLASH => 0x4b, keys::KP_ENTER => 0x4c, keys::KP_MINUS => 0x4e, keys::F18 => 0x4f,
        keys::F19 => 0x50, keys::KP_EQUAL => 0x51, keys::KP_0 => 0x52, keys::KP_1 => 0x53,
        keys::KP_2 => 0x54, keys::KP_3 => 0x55, keys::KP_4 => 0x56, keys::KP_5 => 0x57,
        keys::KP_6 => 0x58, keys::KP_7 => 0x59, keys::F20 => 0x5a, keys::KP_8 => 0x5b,
        keys::KP_9 => 0x5c, keys::INTL_YEN => 0x5d, keys::INTL_RO => 0x5e, keys::KP_COMMA => 0x5f,
        keys::F5 => 0x60, keys::F6 => 0x61, keys::F7 => 0x62, keys::F3 => 0x63, keys::F8 => 0x64,
        keys::F9 => 0x65, keys::F11 => 0x67, keys::F13 | keys::PRINT_SCREEN => 0x69,
        keys::F16 => 0x6a, keys::F14 | keys::SCROLL_LOCK => 0x6b, keys::F10 => 0x6d,
        keys::MENU => 0x6e, keys::F12 => 0x6f, keys::F15 | keys::PAUSE => 0x71,
        keys::INSERT => 0x72, keys::HOME => 0x73, keys::PAGE_UP => 0x74, keys::DELETE => 0x75,
        keys::F4 => 0x76, keys::END => 0x77, keys::F2 => 0x78, keys::PAGE_DOWN => 0x79,
        keys::F1 => 0x7a, keys::LEFT => 0x7b, keys::RIGHT => 0x7c, keys::DOWN => 0x7d,
        keys::UP => 0x7e,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_codes() {
        assert_eq!(virtual_key(keys::A), Some(0));
        assert_eq!(virtual_key(keys::LEFT_META), Some(0x37));
        assert_eq!(virtual_key(0), None);
        assert_eq!(modifier(keys::LEFT_META), CGEventFlags::MaskCommand);
        assert!(modifier(keys::A).is_empty());
    }

    #[test]
    fn a_click_during_a_drag_does_not_change_its_number() {
        let mut injector = Injector::new(Screens::new(None).1);
        let drag = injector.press_number(MouseButton::Left, true);
        let click = injector.press_number(MouseButton::Right, true);
        assert_ne!(drag, click);
        assert_eq!(injector.press_number(MouseButton::Right, false), click);
        assert_eq!(injector.held_buttons, [(MouseButton::Left, drag)]);
        assert_eq!(injector.press_number(MouseButton::Left, false), drag);
    }

    #[test]
    fn releasing_one_shift_keeps_the_other() {
        let mut injector = Injector::new(Screens::new(None).1);
        set_held(&mut injector.held_modifiers, keys::LEFT_SHIFT, true);
        set_held(&mut injector.held_modifiers, keys::RIGHT_SHIFT, true);
        set_held(&mut injector.held_modifiers, keys::LEFT_SHIFT, false);
        assert_eq!(injector.modifiers() - CGEventFlags::MaskAlphaShift, CGEventFlags::MaskShift);
        set_held(&mut injector.held_modifiers, keys::RIGHT_SHIFT, false);
        assert!((injector.modifiers() - CGEventFlags::MaskAlphaShift).is_empty());
    }

    #[test]
    #[ignore = "shows a dialog for a second, and needs a signed-in user"]
    fn cancelled_question_goes_away() {
        let started = Instant::now();
        let answer = show_question("This is a test.", ["No", "Yes"], None, || {
            started.elapsed() > Duration::from_secs(1)
        });
        assert_eq!(answer, Some(Answer::No));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn double_clicks() {
        let mut injector = Injector::new(Screens::new(None).1);
        let mut click = |button| {
            injector.count_click(button);
            injector.clicks
        };
        assert_eq!([click(MouseButton::Left), click(MouseButton::Left)], [1, 2]);
        assert_eq!(click(MouseButton::Right), 1);
    }
}
