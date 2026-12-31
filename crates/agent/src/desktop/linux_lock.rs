//! Locks the computer's own keyboard and mouse on Linux, by taking their events away from the desktop.
//!
//! The kernel gives the events of a device to a single program that asks for it (`EVIOCGRAB`), and goes back to normal
//! when that program closes the device, also if it crashes or is killed. What the viewer does is not affected, because
//! it goes to the desktop directly. So any Esc that we read from a device is one of the computer's own.
//!
//! This needs read access to `/dev/input`. There is nothing safe to fall back to without it. KDE can turn off a mouse,
//! but it saves that in its settings. If we were killed in the meantime, or the power failed, the mouse would stay off,
//! also after a restart. And without access, we could not tell the computer's own Esc from that of the viewer.

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use cleandesk_proto::{Lockable, keys};
use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::{Access, OFlags, access};
use rustix::io::Errno;
use rustix::ioctl::{IntegerSetter, Updater, ioctl, opcode};
use tracing::warn;
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::Anchor;

use super::input_lock::{EscHold, Locker, Over, Report};
use super::linux_overlay::{Layer, Layers, Memory};
use super::{ScreenId, lock_note};
use crate::lock;

const SYSTEM: &str = "/sys/class/input";
/// How often to look for devices that were connected in the meantime.
const SEARCH: Duration = Duration::from_millis(500);
/// How long a device may take until we have it. Someone can be holding a key down.
const PATIENCE: Duration = Duration::from_secs(2);
/// How often to ask whether the note is visible, and how long it may be missing.
const LOOK: Duration = Duration::from_millis(250);
const MISSING: Duration = Duration::from_secs(2);

pub(super) struct LinuxLocker {
    /// Who the note says it was.
    pub who: String,
}

impl Locker for LinuxLocker {
    fn can(&self) -> Lockable {
        let can = Devices::check()
            .and_then(|()| open_layers().map(|_| ()).context("this desktop cannot show how to unlock them"));
        match can {
            Ok(()) => Lockable::KeyboardAndMouse,
            Err(e) => Lockable::Nothing(format!("{e:#}")),
        }
    }

    fn hold(&self, report: &Report, over: &Over) -> Result<()> {
        let note = Note::show(self.who.clone());
        let started = Instant::now();
        while !note.is_visible() {
            if over.is_over() {
                return Ok(());
            }
            ensure!(started.elapsed() < MISSING, HIDDEN);
            std::thread::sleep(Duration::from_millis(20));
        }
        hold_devices(Devices::default(), || note.is_visible(), report, over)
    }
}

const HIDDEN: &str = "the screen there does not show how to unlock them, for example because it is locked";

/// Everything but the note. The devices are free again when this returns or panics.
fn hold_devices(
    mut devices: Devices,
    is_note_visible: impl Fn() -> bool,
    report: &Report,
    over: &Over,
) -> Result<()> {
    while !devices.take()? {
        if over.is_over() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if over.is_over() {
        return Ok(());
    }
    report.locked();
    let mut searched = Instant::now();
    loop {
        if over.is_over() {
            return Ok(());
        }
        if devices.is_unlocked()? {
            drop(devices);
            report.unlocked_here();
            return Ok(());
        }
        ensure!(is_note_visible(), HIDDEN);
        if searched.elapsed() >= SEARCH {
            devices.take()?;
            searched = Instant::now();
        }
        devices.wait(Duration::from_millis(50))?;
    }
}

/// The names of the keys and buttons that are down, one bit for each.
type Keys = [u8; 96];

fn has(keys: &[u8], code: u16) -> bool {
    keys.get(usize::from(code / 8)).is_some_and(|byte| byte & 1 << (code % 8) != 0)
}

/// What the system says about a device, which we can read without opening it.
#[derive(Debug, Clone)]
struct Device {
    /// Such as `event3`. Another device can have it later.
    name: String,
    /// Never used for another one.
    place: PathBuf,
    /// The keys and buttons that it has.
    keys: Vec<u8>,
    moves: bool,
    /// Made by a program, such as one that gives keys another meaning.
    is_virtual: bool,
}

impl Device {
    /// `None` if it is gone.
    fn read(name: &str) -> Option<Self> {
        let folder = PathBuf::from(SYSTEM).join(name);
        let text = |file: &str| std::fs::read_to_string(folder.join("device").join(file)).ok();
        let place = std::fs::canonicalize(&folder).ok()?;
        // Bluetooth keyboards are in another folder for virtual devices.
        let is_virtual = place.starts_with("/sys/devices/virtual/input");
        let keys = bits(&text("capabilities/key")?);
        let moves = text("capabilities/rel")?.trim() != "0";
        Some(Self { name: name.to_owned(), place, keys, moves, is_virtual })
    }

    /// Not only something with a few special keys, some of which say that they have an Esc too.
    fn is_keyboard(&self) -> bool {
        [keys::ESC, keys::Q, keys::M, keys::SPACE].iter().all(|key| has(&self.keys, *key))
    }

    /// Everything that can get in the way. Not the computer's power button, which is another way out.
    fn matters(&self) -> bool {
        /// Power, sleep and wake up. Some keyboards have these together with others, such as those for the volume.
        const POWER: [u16; 3] = [116, 142, 143];
        let count = self.keys.len() as u16 * 8;
        self.moves || (0..count).any(|key| has(&self.keys, key) && !POWER.contains(&key))
    }

    fn path(&self) -> PathBuf {
        PathBuf::from("/dev/input").join(&self.name)
    }
}

/// The size of the kernel's `input_event`: the time, two numbers of 16 bits for the kind and the key, and one of 32 bits.
const EVENT: usize = size_of::<rustix::time::Timespec>() + 8;

fn is_esc_release(event: &[u8; EVENT]) -> bool {
    let [.., kind, kind_high, code, code_high, a, b, c, d] = *event;
    const KEY: u16 = 1;
    let (kind, code) = (u16::from_ne_bytes([kind, kind_high]), u16::from_ne_bytes([code, code_high]));
    (kind, code, i32::from_ne_bytes([a, b, c, d])) == (KEY, keys::ESC, 0)
}

/// From the system's way of writing them: groups of 64 as hexadecimal numbers, with the last group first.
fn bits(text: &str) -> Vec<u8> {
    let groups =
        text.split_whitespace().rev().map(|group| u64::from_str_radix(group, 16).unwrap_or_default());
    groups.flat_map(u64::to_le_bytes).collect()
}

/// A device whose events only we get, until this is dropped.
struct Taken {
    device: Device,
    file: File,
    esc: EscHold,
}

enum Attempt {
    Taken(File),
    /// Another program has it. Such a program makes a virtual device instead, which we take too.
    Elsewhere,
    Gone,
    Later(&'static str),
}

/// Takes a device if nothing on it is down. Otherwise the desktop would never hear that it is let go.
fn take(device: &Device) -> Result<Attempt> {
    let flags = (OFlags::NONBLOCK | OFlags::CLOEXEC).bits() as i32;
    let file = match OpenOptions::new().read(true).custom_flags(flags).open(device.path()) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            // Normal for a moment after it was connected.
            return Ok(Attempt::Later("a device was connected that this user may not read"));
        }
        Err(e) if is_gone(Errno::from_io_error(&e)) => return Ok(Attempt::Gone),
        // It could still work for the desktop.
        Err(e) => return Err(e).context(UNREADABLE),
    };
    const HELD: Attempt = Attempt::Later("a key or mouse button is held down there");
    let down = match keys_down(&file) {
        Ok(down) => down,
        Err(e) if is_gone(Some(e)) => return Ok(Attempt::Gone),
        Err(e) => return Err(e).context(UNREADABLE),
    };
    if down != [0; _] {
        return Ok(HELD);
    }
    // SAFETY: the kernel takes a number here, and changes nothing in our memory.
    match unsafe { ioctl(&file, IntegerSetter::<{ opcode::write::<i32>(b'E', 0x90) }>::new_usize(1)) } {
        Ok(()) => {}
        Err(Errno::BUSY) => return Ok(Attempt::Elsewhere),
        Err(e) if is_gone(Some(e)) => return Ok(Attempt::Gone),
        Err(e) => return Err(e).context("a device does not let us lock it"),
    }
    // In case that something was pressed just before. It cannot have been let go again so quickly.
    match keys_down(&file) {
        Ok(down) if down == [0; _] => Ok(Attempt::Taken(file)),
        Ok(_) => Ok(HELD),
        Err(e) if is_gone(Some(e)) => Ok(Attempt::Gone),
        Err(e) => Err(e).context(UNREADABLE),
    }
}

const UNREADABLE: &str = "cannot read a keyboard or mouse there";

/// Whether the error means that there is no such device any more.
fn is_gone(error: Option<Errno>) -> bool {
    matches!(error, Some(Errno::NOENT | Errno::NODEV | Errno::NXIO))
}

fn keys_down(file: &File) -> rustix::io::Result<Keys> {
    let mut down: Keys = [0; _];
    // SAFETY: this is what the kernel calls `EVIOCGKEY`. It writes at most as many bytes as its number says.
    unsafe { ioctl(file, Updater::<{ opcode::read::<Keys>(b'E', 0x18) }, _>::new(&mut down)) }?;
    Ok(down)
}

/// The keyboards, mice and the like that we have taken. All of them are free again when this is dropped.
#[derive(Default)]
struct Devices {
    taken: Vec<Taken>,
    /// Since when we could not take one, although we should.
    waiting: Option<Instant>,
    /// Tests only touch the virtual device with this place, and count it as a real one.
    only: Option<PathBuf>,
}

impl Devices {
    /// Everything that matters right now.
    fn find(&self) -> Result<Vec<Device>> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(SYSTEM).context("cannot see the devices")? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name.starts_with("event")
                && let Some(mut device) = Device::read(&name)
                && device.matters()
            {
                if let Some(only) = &self.only {
                    if device.place != *only {
                        continue;
                    }
                    device.is_virtual = false;
                }
                found.push(device);
            }
        }
        Ok(found)
    }

    /// Whether it could work, without opening any device.
    fn check() -> Result<()> {
        let all = Self::default().find()?;
        ensure!(
            all.iter().all(|device| access(device.path(), Access::READ_OK) != Err(Errno::ACCESS)),
            "the user there would have to be in the group \"input\""
        );
        ensure!(all.iter().any(|device| device.is_keyboard() && !device.is_virtual), NO_KEYBOARD);
        Ok(())
    }

    /// Takes everything that we do not have yet. Returns whether that is all of them now, and fails if it takes too long
    /// or if there is no Esc key to unlock them with.
    fn take(&mut self) -> Result<bool> {
        let found = self.find()?;
        self.taken.retain(|taken| found.iter().any(|device| device.place == taken.device.place));
        let mut problem = None;
        // Whether a program has the real keyboard, and gives us its keys through a virtual one.
        let mut is_forwarded = false;
        for device in found {
            if self.taken.iter().any(|taken| taken.device.place == device.place) {
                continue;
            }
            match take(&device)? {
                Attempt::Taken(file) => self.taken.push(Taken { device, file, esc: EscHold::default() }),
                Attempt::Elsewhere => is_forwarded |= device.is_keyboard() && !device.is_virtual,
                Attempt::Gone => {}
                Attempt::Later(reason) => problem = Some(reason),
            }
        }
        if let Some(problem) = problem {
            if self.waiting.get_or_insert_with(Instant::now).elapsed() >= PATIENCE {
                bail!(problem);
            }
            return Ok(false);
        }
        self.waiting = None;
        let mut keyboards = self.taken.iter().filter(|taken| taken.device.is_keyboard());
        ensure!(keyboards.any(|taken| !taken.device.is_virtual || is_forwarded), NO_KEYBOARD);
        Ok(true)
    }

    /// Whether someone has held Esc for long enough on one of the keyboards.
    fn is_unlocked(&mut self) -> Result<bool> {
        let now = Instant::now();
        let mut is_unlocked = false;
        for taken in self.taken.iter_mut().filter(|taken| taken.device.is_keyboard()) {
            let mut events = [0; EVENT * 64];
            loop {
                let length = match taken.file.read(&mut events) {
                    Ok(0) => break,
                    Ok(length) => length,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) if is_gone(Errno::from_io_error(&e)) => break,
                    // We would not notice Esc any more.
                    Err(e) => return Err(e).context(UNREADABLE),
                };
                // It can be down again already.
                if events[..length].as_chunks::<EVENT>().0.iter().any(is_esc_release) {
                    taken.esc.update(false, now);
                }
            }
            // Some events get lost if there are too many, but not the state. If the device is gone, nothing is held on
            // it.
            let down = match keys_down(&taken.file) {
                Ok(down) => has(&down, keys::ESC),
                Err(e) if is_gone(Some(e)) => false,
                Err(e) => return Err(e).context(UNREADABLE),
            };
            taken.esc.update(down, now);
            is_unlocked |= taken.esc.is_done(now);
        }
        Ok(is_unlocked)
    }

    /// Until something happens on a keyboard, but not longer than this.
    fn wait(&self, time: Duration) -> Result<()> {
        let keyboards = self.taken.iter().filter(|taken| taken.device.is_keyboard());
        let mut files: Vec<_> = keyboards.map(|taken| PollFd::new(&taken.file, PollFlags::IN)).collect();
        let started = Instant::now();
        match poll(&mut files, Some(&time.try_into()?)) {
            Ok(_) | Err(Errno::INTR) => {}
            Err(e) => return Err(e).context("cannot read the keyboard"),
        }
        // One that is gone answers at once, every time.
        if files.iter().any(|file| file.revents().intersects(PollFlags::HUP | PollFlags::ERR)) {
            std::thread::sleep(time.saturating_sub(started.elapsed()));
        }
        Ok(())
    }
}

const NO_KEYBOARD: &str = "there is no keyboard with an Esc key, which is needed to unlock them";

fn open_layers() -> Result<Layers<impl Fn() -> Option<ScreenId>>> {
    Layers::open(&[], || None)
}

/// Says on every screen who has locked the keyboard and how to unlock it, until this is dropped. On a thread of its own,
/// so that Esc still works if the desktop does not answer.
struct Note {
    /// When the desktop last drew it.
    drawn: Arc<Mutex<Option<Instant>>>,
    _over: Sender<()>,
}

impl Note {
    fn show(who: String) -> Self {
        let (sender, over) = channel::<()>();
        let drawn = Arc::new(Mutex::new(None));
        std::thread::spawn({
            let drawn = drawn.clone();
            move || {
                let show = || -> Result<()> {
                    let mut layers = open_layers()?;
                    let mut shown = Vec::new();
                    let mut screens = Vec::new();
                    loop {
                        if screens != layers.all_screens() || layers.is_closed() {
                            shown.clear();
                            screens = layers.all_screens();
                            for (screen, _) in &screens {
                                shown.push(put(&mut layers, *screen, &who)?);
                            }
                        }
                        for (layer, _) in &shown {
                            layers.ask_if_drawn(layer)?;
                        }
                        let wait = over.recv_timeout(LOOK);
                        if wait != Err(RecvTimeoutError::Timeout) {
                            return Ok(());
                        }
                        layers.roundtrip()?;
                        if layers.was_drawn() {
                            *lock(&drawn) = Some(Instant::now());
                        }
                    }
                };
                if let Err(e) = show() {
                    warn!("cannot show how to unlock the keyboard and mouse: {e:#}");
                }
            }
        });
        Self { drawn, _over: sender }
    }

    fn is_visible(&self) -> bool {
        lock(&self.drawn).is_some_and(|at| at.elapsed() < MISSING)
    }
}

/// Puts the note on a screen.
fn put(
    layers: &mut Layers<impl Fn() -> Option<ScreenId>>,
    screen: u32,
    who: &str,
) -> Result<(Layer, Memory)> {
    let scale = layers.all_screens().iter().find(|(name, _)| *name == screen).map_or(1, |(_, scale)| *scale);
    let scale = scale.max(1) as u32;
    let picture = lock_note::picture(who, scale as f32).context("no memory for it")?;
    // A whole number of the desktop's own pixels.
    let size = (picture.width().div_ceil(scale), picture.height().div_ceil(scale));
    let (mut added, _) = layers.add(screen, &[(Anchor::Top, size)])?;
    let layer = added.pop().context("the desktop did not answer")?;
    let (width, height) = (size.0 * scale, size.1 * scale);
    let memory = layers.memory((width as i32, height as i32), 1)?;
    for (y, line) in picture.data().chunks_exact(picture.width() as usize * 4).enumerate() {
        let line: Vec<u8> =
            line.as_chunks::<4>().0.iter().flat_map(|[r, g, b, a]| [*b, *g, *r, *a]).collect();
        memory.write(&line, y as u64 * u64::from(width) * 4)?;
    }
    layer.surface.attach(Some(&memory.buffers[0]), 0, 0);
    layer.surface.damage_buffer(0, 0, width as i32, height as i32);
    layer.surface.commit();
    Ok((layer, memory))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use rustix::ioctl::NoArg;

    use super::super::InputLock;
    use super::*;

    /// Means nothing to any program.
    const UNKNOWN: u16 = 240;

    /// A keyboard that does not exist, until this is dropped. The desktop sees it as well.
    struct Keyboard {
        file: File,
        place: PathBuf,
    }

    impl Keyboard {
        fn new() -> Self {
            const SET_KIND: u32 = opcode::write::<i32>(b'U', 100);
            const SET_KEY: u32 = opcode::write::<i32>(b'U', 101);
            const SET_UP: u32 = opcode::write::<[u8; 92]>(b'U', 3);
            const CREATE: u32 = opcode::none(b'U', 1);
            const GET_NAME: u32 = opcode::read::<[u8; 64]>(b'U', 44);
            let file = OpenOptions::new().write(true).open("/dev/uinput").unwrap();
            // The numbers of the maker and so on, and the name.
            let mut description = [0; 92];
            description[8..30].copy_from_slice(b"CleanDesk lock test ke");
            let mut name = [0; 64];
            // SAFETY: each has the kind of argument that the kernel wants.
            unsafe {
                ioctl(&file, IntegerSetter::<SET_KIND>::new_usize(1)).unwrap();
                for key in [keys::ESC, keys::Q, keys::M, keys::SPACE, UNKNOWN] {
                    ioctl(&file, IntegerSetter::<SET_KEY>::new_usize(key.into())).unwrap();
                }
                ioctl(&file, rustix::ioctl::Setter::<SET_UP, _>::new(description)).unwrap();
                ioctl(&file, NoArg::<CREATE>::new()).unwrap();
                ioctl(&file, Updater::<GET_NAME, [u8; 64]>::new(&mut name)).unwrap();
            }
            let name = String::from_utf8_lossy(&name).trim_end_matches('\0').to_owned();
            let folder = PathBuf::from("/sys/devices/virtual/input").join(name);
            let mut entries = std::fs::read_dir(folder).unwrap().map(|entry| entry.unwrap().path());
            let place = entries.find(|path| path.to_string_lossy().contains("/event")).unwrap();
            // Until the system has set who may read it, and the desktop has opened it.
            std::thread::sleep(Duration::from_secs(1));
            Self { file, place }
        }

        /// Reads it like the desktop does.
        fn open(&self) -> File {
            let flags = OFlags::NONBLOCK.bits() as i32;
            let path = PathBuf::from("/dev/input").join(self.place.file_name().unwrap());
            OpenOptions::new().read(true).custom_flags(flags).open(path).unwrap()
        }

        fn press(&mut self, key: u16, is_down: bool) {
            for (kind, code, value) in [(1, key, i32::from(is_down)), (0, 0, 0)] {
                let mut event = [0; 24];
                event[16..18].copy_from_slice(&u16::to_ne_bytes(kind));
                event[18..20].copy_from_slice(&code.to_ne_bytes());
                event[20..].copy_from_slice(&value.to_ne_bytes());
                self.file.write_all(&event).unwrap();
            }
        }
    }

    /// Whether anything has arrived.
    fn hears(mut desktop: &File) -> bool {
        std::thread::sleep(Duration::from_millis(50));
        let mut events = [0; 4096];
        desktop.read(&mut events).is_ok_and(|length| length > 0)
    }

    /// Never touches any other device.
    struct Only(PathBuf);

    impl Locker for Only {
        fn can(&self) -> Lockable {
            Lockable::KeyboardAndMouse
        }

        fn hold(&self, report: &Report, over: &Over) -> Result<()> {
            let devices = Devices { only: Some(self.0.clone()), ..Devices::default() };
            hold_devices(devices, || true, report, over)
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs access to /dev/uinput and /dev/input"]
    async fn locks_only_until_esc_is_held() {
        // Without a keyboard to unlock it with, it does not start.
        let mut lock = InputLock::new(Only("/nowhere".into()));
        assert!(!lock.changed().await.locked);
        lock.set(true);
        assert!(lock.changed().await.reason.unwrap().contains("no keyboard"));

        let mut keyboard = Keyboard::new();
        let desktop = keyboard.open();
        let mut lock = InputLock::new(Only(keyboard.place.clone()));
        assert!(!lock.changed().await.locked);

        // While a key is down, it waits. The desktop hears of the release.
        keyboard.press(UNKNOWN, true);
        assert!(hears(&desktop));
        lock.set(true);
        std::thread::sleep(Duration::from_millis(300));
        keyboard.press(UNKNOWN, false);
        assert!(hears(&desktop));
        assert!(lock.changed().await.locked);
        for is_down in [true, false] {
            keyboard.press(UNKNOWN, is_down);
            assert!(!hears(&desktop));
        }

        lock.set(false);
        assert!(!lock.changed().await.locked);
        keyboard.press(UNKNOWN, true);
        assert!(hears(&desktop));
        keyboard.press(UNKNOWN, false);
        assert!(hears(&desktop));

        lock.set(true);
        assert!(lock.changed().await.locked);
        // Too short.
        keyboard.press(keys::ESC, true);
        std::thread::sleep(Duration::from_millis(2500));
        keyboard.press(keys::ESC, false);
        let started = Instant::now();
        keyboard.press(keys::ESC, true);
        let state = lock.changed().await;
        assert!(!state.locked && state.reason.unwrap().contains("someone at the computer"));
        assert!(started.elapsed() > Duration::from_millis(2900) && !hears(&desktop));
        keyboard.press(keys::ESC, false);
        assert!(hears(&desktop));
        // The viewer cannot lock them again right away.
        lock.set(true);
        assert!(lock.changed().await.reason.unwrap().contains("just unlocked"));
    }
}
