//! The icon in the menu bar on a Mac. All of it happens on the main thread.

use std::cell::RefCell;

use cleandesk_proto::Access;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::*;
use objc2_core_foundation::CGSize;
use objc2_foundation::{NSObject, NSObjectProtocol, NSString};
use tokio::sync::mpsc;

use super::macos_overlay::to_image;
use super::tray::{Choice, Entry, PROGRAM, Status, Tray};

/// In points. The menu bar has room for a little more.
const SIZE: f64 = 18.0;

thread_local! {
    static ICON: RefCell<Option<(Retained<NSStatusItem>, Retained<Chooser>)>> = const { RefCell::new(None) };
}

/// Shows the icon for as long as there is a status.
pub(super) fn show(mut tray: Tray) {
    tokio::spawn(async move {
        loop {
            let status = tray.status.borrow_and_update().clone();
            let choices = tray.choices.clone();
            DispatchQueue::main().exec_async(move || {
                let main = MainThreadMarker::new().expect("the main queue runs on the main thread");
                update(main, &status, choices);
            });
            if tray.status.changed().await.is_err() {
                break;
            }
        }
        DispatchQueue::main().exec_async(|| {
            if let Some((item, _)) = ICON.take() {
                NSStatusBar::systemStatusBar().removeStatusItem(&item);
            }
        });
    });
}

fn update(main: MainThreadMarker, status: &Status, choices: mpsc::UnboundedSender<Choice>) {
    ICON.with_borrow_mut(|icon| {
        let (item, chooser) = icon.get_or_insert_with(|| {
            let bar = NSStatusBar::systemStatusBar();
            (bar.statusItemWithLength(NSVariableStatusItemLength), Chooser::new(main, choices))
        });
        if let Some(button) = item.button(main) {
            // Twice as fine, for Retina displays.
            let image = status.icon(2 * SIZE as u32).and_then(|icon| to_image(icon.data(), 36, 36));
            if let Some(image) = &image {
                image.setSize(CGSize::new(SIZE, SIZE));
            }
            button.setImage(image.as_deref());
            button.setToolTip(Some(&NSString::from_str(&format!("{PROGRAM}: {}", status.title()))));
        }
        item.setMenu(Some(&menu(main, status, chooser)));
    });
}

fn menu(main: MainThreadMarker, status: &Status, chooser: &Chooser) -> Retained<NSMenu> {
    let menu = NSMenu::new(main);
    // We say ourselves what is possible.
    menu.setAutoenablesItems(false);
    for entry in status.menu() {
        let item = match entry {
            Entry::Separator => NSMenuItem::separatorItem(main),
            Entry::Text(label) => {
                let item = NSMenuItem::new(main);
                item.setTitle(&NSString::from_str(&label));
                item.setEnabled(false);
                item
            }
            Entry::Action { label, chosen, choice } => {
                let item = NSMenuItem::new(main);
                item.setTitle(&NSString::from_str(&label));
                item.setEnabled(choice.is_some());
                if chosen == Some(true) {
                    item.setState(NSControlStateValueOn);
                }
                if let Some(choice) = choice {
                    item.setTag(tag(choice));
                    // SAFETY: the chooser has this method, and stays as long as the icon.
                    unsafe {
                        item.setTarget(Some(chooser));
                        item.setAction(Some(sel!(choose:)));
                    }
                }
                item
            }
        };
        menu.addItem(&item);
    }
    menu
}

/// Choices as numbers, because that is what an item of a menu can carry.
fn tag(choice: Choice) -> isize {
    match choice {
        Choice::Access(Access::Ask) => 0,
        Choice::Access(Access::Unattended) => 1,
        Choice::OpenViewer => 2,
        Choice::Quit => 3,
        // These take turns.
        Choice::Disconnect(session) => session as isize * 4 + 4,
        Choice::AskAgain(number) => number as isize * 4 + 5,
        Choice::Chat(session) => session as isize * 4 + 6,
        Choice::Call(session) => session as isize * 4 + 7,
    }
}

fn choice(tag: isize) -> Option<Choice> {
    match tag {
        0 => Some(Choice::Access(Access::Ask)),
        1 => Some(Choice::Access(Access::Unattended)),
        2 => Some(Choice::OpenViewer),
        3 => Some(Choice::Quit),
        _ => {
            let rest = u64::try_from(tag.checked_sub(4)?).ok()?;
            Some(match rest % 4 {
                0 => Choice::Disconnect(rest / 4),
                1 => Choice::AskAgain(rest / 4),
                2 => Choice::Chat(rest / 4),
                _ => Choice::Call(rest / 4),
            })
        }
    }
}

define_class!(
    /// Hears of it when the user chooses something from the menu.
    // SAFETY: NSObject has no requirements for subclasses, and this one has no `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = mpsc::UnboundedSender<Choice>]
    struct Chooser;

    unsafe impl NSObjectProtocol for Chooser {}

    impl Chooser {
        #[unsafe(method(choose:))]
        fn choose(&self, item: &NSMenuItem) {
            if let Some(choice) = choice(item.tag()) {
                let _ = self.ivars().send(choice);
            }
        }
    }
);

impl Chooser {
    fn new(main: MainThreadMarker, choices: mpsc::UnboundedSender<Choice>) -> Retained<Self> {
        let this = Self::alloc(main).set_ivars(choices);
        // SAFETY: the signature of NSObject's `init`.
        unsafe { msg_send![super(this), init] }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_survive_as_numbers() {
        for original in [
            Choice::Access(Access::Ask),
            Choice::Access(Access::Unattended),
            Choice::OpenViewer,
            Choice::Quit,
            Choice::Disconnect(0),
            Choice::Disconnect(41),
            Choice::AskAgain(0),
            Choice::AskAgain(41),
            Choice::Chat(0),
            Choice::Chat(41),
        ] {
            assert_eq!(choice(tag(original)), Some(original));
        }
        assert_eq!(choice(-1), None);
    }
}
