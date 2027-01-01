//! The icon in the menu bar on a Mac. All of it happens on the main thread.

use std::cell::{Cell, RefCell};

use cleandesk_proto::Access;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::*;
use objc2_core_foundation::CGSize;
use objc2_foundation::{NSObject, NSObjectProtocol, NSString};
use tokio::sync::mpsc;

use super::macos_overlay::to_image;
use super::tray::{Choice, Entry, PROGRAM, Status, Tray};

/// In points. The menu bar has room for a little more.
const SIZE: f64 = 18.0;

/// What is in the menu bar.
struct Icon {
    item: Retained<NSStatusItem>,
    chooser: Retained<Chooser>,
    status: Status,
    menu: Retained<NSMenu>,
    /// What the menu shows, in the same order.
    entries: Vec<Entry>,
}

thread_local! {
    static ICON: RefCell<Option<Icon>> = const { RefCell::new(None) };
}

/// Shows the icon for as long as there is a status.
pub(super) fn show(mut tray: Tray) {
    tokio::spawn(async move {
        loop {
            let status = tray.status.borrow_and_update().clone();
            let choices = tray.choices.clone();
            DispatchQueue::main().exec_async(move || {
                let main = MainThreadMarker::new().expect("the main queue runs on the main thread");
                update(main, status, choices);
            });
            if tray.status.changed().await.is_err() {
                break;
            }
        }
        DispatchQueue::main().exec_async(|| {
            if let Some(icon) = ICON.take() {
                NSStatusBar::systemStatusBar().removeStatusItem(&icon.item);
            }
        });
    });
}

fn update(main: MainThreadMarker, status: Status, choices: mpsc::UnboundedSender<Choice>) {
    ICON.with_borrow_mut(|icon| {
        let icon = icon.get_or_insert_with(|| {
            let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
            let (chooser, menu) = (Chooser::new(main, choices), NSMenu::new(main));
            Icon { item, chooser, status: Status::default(), menu, entries: Vec::new() }
        });
        if let Some(button) = icon.item.button(main) {
            // Twice as fine, for Retina displays.
            let image = status.icon(2 * SIZE as u32).and_then(|icon| to_image(icon.data(), 36, 36));
            if let Some(image) = &image {
                image.setSize(CGSize::new(SIZE, SIZE));
            }
            button.setImage(image.as_deref());
            button.setToolTip(Some(&NSString::from_str(&format!("{PROGRAM}: {}", status.title()))));
        }
        icon.status = status;
        icon.update_menu(main);
    });
}

impl Icon {
    fn update_menu(&mut self, main: MainThreadMarker) {
        let entries = self.status.menu();
        if self.chooser.ivars().is_open.get() {
            // Another menu would only show the next time.
            self.entries = revise(&self.entries, &entries);
            for (item, entry) in self.menu.itemArray().iter().zip(&self.entries) {
                fill(&item, entry);
            }
            return;
        }
        // Another one, because macOS can still be about to tell us what was chosen in the one before.
        self.menu = menu(main, &entries, &self.chooser);
        self.entries = entries;
        self.item.setMenu(Some(&self.menu));
    }
}

/// What a menu that is open shows from now on. Everything stays where it is, because someone can be about to click. What
/// is not possible any more cannot be chosen, and what is new comes when the menu is opened the next time.
fn revise(shown: &[Entry], now: &[Entry]) -> Vec<Entry> {
    // Both are always there and in this order, also while one of them is not possible.
    let mut access = now.iter().filter(|entry| matches!(entry, Entry::Action { chosen: Some(_), .. }));
    let revised = shown.iter().enumerate().map(|(place, entry)| match entry {
        // Says who is connected.
        Entry::Text(_) if place == 0 => now.first().unwrap_or(entry).clone(),
        Entry::Text(_) | Entry::Separator => entry.clone(),
        Entry::Action { label, chosen, choice } => {
            let same = match (chosen, choice) {
                (Some(_), _) => access.next(),
                // The next session and the next person have other numbers.
                (None, Some(shown)) => now
                    .iter()
                    .find(|entry| matches!(entry, Entry::Action { choice: Some(now), .. } if now == shown)),
                (None, None) => None,
            };
            let gone = Entry::Action { label: label.clone(), chosen: *chosen, choice: None };
            same.cloned().unwrap_or(gone)
        }
    });
    revised.collect()
}

fn menu(main: MainThreadMarker, entries: &[Entry], chooser: &Chooser) -> Retained<NSMenu> {
    let menu = NSMenu::new(main);
    // We say ourselves what is possible.
    menu.setAutoenablesItems(false);
    menu.setDelegate(Some(ProtocolObject::from_ref(chooser)));
    for entry in entries {
        let item = match entry {
            Entry::Separator => NSMenuItem::separatorItem(main),
            Entry::Text(_) => NSMenuItem::new(main),
            Entry::Action { .. } => {
                let item = NSMenuItem::new(main);
                // SAFETY: the chooser has this method, and stays as long as the icon.
                unsafe {
                    item.setTarget(Some(chooser));
                    item.setAction(Some(sel!(choose:)));
                }
                item
            }
        };
        fill(&item, entry);
        menu.addItem(&item);
    }
    menu
}

/// Makes the item show this entry, which has to be of the same kind as the one before.
fn fill(item: &NSMenuItem, entry: &Entry) {
    match entry {
        Entry::Separator => {}
        Entry::Text(label) => {
            item.setTitle(&NSString::from_str(label));
            item.setEnabled(false);
        }
        Entry::Action { label, chosen, choice } => {
            item.setTitle(&NSString::from_str(label));
            item.setEnabled(choice.is_some());
            let is_on = *chosen == Some(true);
            item.setState(if is_on { NSControlStateValueOn } else { NSControlStateValueOff });
            item.setTag(choice.map_or(NOTHING, tag));
        }
    }
}

/// Not the number of any choice.
const NOTHING: isize = -1;

/// Choices as numbers, because that is what an item of a menu can carry.
fn tag(choice: Choice) -> isize {
    match choice {
        Choice::Access(Access::Ask) => 0,
        Choice::Access(Access::Unattended) => 1,
        Choice::OpenViewer => 2,
        Choice::Quit => 3,
        Choice::DisconnectAll => 4,
        Choice::ChatWithAll => 5,
        // These take turns.
        Choice::Disconnect(session) => session as isize * 4 + 6,
        Choice::AskAgain(number) => number as isize * 4 + 7,
        Choice::Chat(session) => session as isize * 4 + 8,
        Choice::Call(session) => session as isize * 4 + 9,
    }
}

fn choice(tag: isize) -> Option<Choice> {
    match tag {
        0 => Some(Choice::Access(Access::Ask)),
        1 => Some(Choice::Access(Access::Unattended)),
        2 => Some(Choice::OpenViewer),
        3 => Some(Choice::Quit),
        4 => Some(Choice::DisconnectAll),
        5 => Some(Choice::ChatWithAll),
        _ => {
            let rest = u64::try_from(tag.checked_sub(6)?).ok()?;
            Some(match rest % 4 {
                0 => Choice::Disconnect(rest / 4),
                1 => Choice::AskAgain(rest / 4),
                2 => Choice::Chat(rest / 4),
                _ => Choice::Call(rest / 4),
            })
        }
    }
}

struct Ears {
    choices: mpsc::UnboundedSender<Choice>,
    /// Whether the menu is open.
    is_open: Cell<bool>,
}

define_class!(
    /// Hears of it when the user opens the menu or chooses something from it.
    // SAFETY: NSObject has no requirements for subclasses, and this one has no `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ears]
    struct Chooser;

    // SAFETY: NSObject has all that this asks for.
    unsafe impl NSObjectProtocol for Chooser {}

    impl Chooser {
        #[unsafe(method(choose:))]
        fn choose(&self, item: &NSMenuItem) {
            if let Some(choice) = choice(item.tag()) {
                let _ = self.ivars().choices.send(choice);
            }
        }
    }

    // SAFETY: the methods have the signatures that Apple gives them.
    unsafe impl NSMenuDelegate for Chooser {
        #[unsafe(method(menuWillOpen:))]
        fn opens(&self, _: &NSMenu) {
            self.ivars().is_open.set(true);
        }

        #[unsafe(method(menuDidClose:))]
        fn closes(&self, _: &NSMenu) {
            self.ivars().is_open.set(false);
            // For what is new. Not right now, because macOS is not done with this one yet.
            DispatchQueue::main().exec_async(|| {
                let main = MainThreadMarker::new().expect("the main queue runs on the main thread");
                ICON.with_borrow_mut(|icon| icon.as_mut().map(|icon| icon.update_menu(main)));
            });
        }
    }
);

impl Chooser {
    fn new(main: MainThreadMarker, choices: mpsc::UnboundedSender<Choice>) -> Retained<Self> {
        let this = Self::alloc(main).set_ivars(Ears { choices, is_open: Cell::new(false) });
        // SAFETY: the signature of NSObject's `init`.
        unsafe { msg_send![super(this), init] }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tray::{Allowed, person as connected};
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
            Choice::Call(0),
            Choice::Call(41),
            Choice::DisconnectAll,
            Choice::ChatWithAll,
        ] {
            assert_eq!(choice(tag(original)), Some(original));
        }
        assert_eq!(choice(NOTHING), None);
    }

    /// The choices of a menu, and whether they are marked.
    fn choices(menu: &[Entry]) -> Vec<(Option<bool>, Option<Choice>)> {
        let choices = menu.iter().filter_map(|entry| match entry {
            Entry::Action { chosen, choice, .. } => Some((*chosen, *choice)),
            _ => None,
        });
        choices.collect()
    }

    #[test]
    fn nothing_moves_in_an_open_menu() {
        let (ask, let_in) = (Some(Choice::Access(Access::Ask)), Some(Choice::Access(Access::Unattended)));
        let quit = (None, Some(Choice::Quit));
        let person = |number, name: &str| Allowed { number, id: name.into(), name: name.into() };
        let free = Status { online: true, access: Some(Access::Ask), ..Status::default() };

        // Someone connects.
        let with_anna = Status { connected: vec![connected(7, "Anna")], ..free.clone() };
        let open = revise(&free.menu(), &with_anna.menu());
        assert_eq!(open[0], Entry::Text("Anna is connected".into()));
        assert_eq!(choices(&open), [(Some(true), ask), (Some(false), None), quit]);
        // And leaves.
        let open = revise(&open, &free.menu());
        assert_eq!(open, free.menu());

        // The next one is not who the menu was about.
        let with_ben = Status { connected: vec![connected(8, "Ben")], ..free.clone() };
        let open = revise(&with_anna.menu(), &with_ben.menu());
        assert_eq!(open[0], Entry::Text("Ben is connected".into()));
        let gone = Entry::Action { label: "Disconnect Anna".into(), chosen: None, choice: None };
        assert_eq!(open[1], gone);
        let nothing = (None, None);
        assert_eq!(choices(&open), [nothing, nothing, nothing, (Some(true), ask), (Some(false), None), quit]);
        assert_eq!(revise(&open, &with_ben.menu()), open);

        // Somebody comes to Anna. What was about her alone is not any more, and writing would reach both.
        let both = Status { connected: vec![connected(7, "Anna"), connected(8, "Ben")], ..free.clone() };
        let open = revise(&with_anna.menu(), &both.menu());
        assert_eq!(open[0], Entry::Text("2 people are connected".into()));
        let (end, call) = ((None, Some(Choice::Disconnect(7))), (None, Some(Choice::Call(7))));
        assert_eq!(choices(&open), [end, nothing, call, (Some(true), ask), (Some(false), None), quit]);
        // And one of several leaves. Nobody else gets the place under the pointer.
        let open = revise(&both.menu(), &with_ben.menu());
        assert_eq!(open.len(), both.menu().len());
        let bens = [(None, Some(Choice::Disconnect(8))), (None, Some(Choice::Call(8)))];
        assert_eq!(choices(&open)[..6], [nothing, nothing, bens[0], bens[1], nothing, nothing]);

        // Someone else chooses for this computer, and one of those who are always allowed goes away.
        let before = Status { always_allowed: vec![person(1, "Carl"), person(2, "Dora")], ..free };
        let after = Status {
            access: Some(Access::Unattended),
            always_allowed: vec![person(2, "Dora"), person(3, "Carl")],
            ..before.clone()
        };
        let open = revise(&before.menu(), &after.menu());
        let dora = (None, Some(Choice::AskAgain(2)));
        assert_eq!(choices(&open), [(Some(false), ask), (Some(true), let_in), nothing, dora, quit]);
    }
}
