//! Characters that someone types on Windows with Alt and digits on the number pad, such as é with Alt+0233.
//!
//! Windows sends such a character when Alt is released, and without a key that it belongs to. winit only knows
//! characters that belong to a key, and drops the others. So the programs look at the messages before winit does, and put
//! these characters into the text themselves.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use egui::{Context, Event, Key, Plugin, RawInput};

// The same numbers as in Windows, so that this can be tested everywhere.
const WM_KEYFIRST: u32 = 0x100;
const WM_KEYUP: u32 = 0x101;
const WM_CHAR: u32 = 0x102;
const WM_SYSKEYUP: u32 = 0x105;
const WM_KEYLAST: u32 = 0x109;
/// The Alt key.
const VK_MENU: usize = 0x12;

/// Finds them among the messages to our windows.
#[derive(Default)]
pub struct AltNumbers {
    /// The window where Alt was released, if that was the last thing that happened on the keyboard.
    released: Option<isize>,
    /// Some characters come in two halves.
    first_half: Option<u16>,
}

impl AltNumbers {
    /// To be called with every message. Returns what was typed, and then nobody else may get this message.
    pub fn hear(&mut self, window: isize, message: u32, key: usize) -> Option<char> {
        match message {
            WM_KEYUP | WM_SYSKEYUP if key == VK_MENU => self.released = Some(window),
            WM_CHAR if self.released == Some(window) => return self.complete(u16::try_from(key).ok()?),
            WM_KEYFIRST..=WM_KEYLAST => self.released = None,
            _ => {}
        }
        None
    }

    fn complete(&mut self, half: u16) -> Option<char> {
        let first = self.first_half.take();
        if (0xd800..0xdc00).contains(&half) {
            self.first_half = Some(half);
            return None;
        }
        // A second half needs its first one. Everything else is complete.
        let halves = first.filter(|_| (0xdc00..0xe000).contains(&half)).into_iter().chain([half]);
        let typed = char::decode_utf16(halves).next()?.ok()?;
        // Alt+013 is no way to press Enter.
        (!typed.is_control()).then_some(typed)
    }
}

/// Puts what was typed into the text field that has the keyboard.
#[derive(Clone, Default)]
pub struct Typed {
    waiting: Arc<Mutex<String>>,
    window: Arc<OnceLock<Context>>,
}

impl Typed {
    /// To be called once there is a window.
    pub fn install(&self, ctx: &Context) {
        ctx.add_plugin(Insert(self.waiting.clone()));
        let _ = self.window.set(ctx.clone());
    }

    pub fn add(&self, typed: char) {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner).push(typed);
        if let Some(window) = self.window.get() {
            window.request_repaint();
        }
    }
}

/// Does not have the window, which would never go away otherwise.
struct Insert(Arc<Mutex<String>>);

impl Plugin for Insert {
    fn debug_name(&self) -> &'static str {
        "alt numbers"
    }

    fn input_hook(&mut self, _: &Context, input: &mut RawInput) {
        let typed = std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner));
        if typed.is_empty() {
            return;
        }
        // Something else can have been typed since. If the release of Alt is not here any more, all of this came later.
        let is_release = |event: &Event| {
            matches!(event, Event::Key { key: Key::AltLeft | Key::AltRight, pressed: false, .. })
        };
        let place = input.events.iter().rposition(is_release).map_or(0, |release| release + 1);
        input.events.insert(place, Event::Text(typed));
    }
}

#[cfg(test)]
mod tests {
    use egui::{CentralPanel, Modifiers, TextEdit};

    use super::*;

    const WM_KEYDOWN: u32 = 0x100;
    const WM_SYSKEYDOWN: u32 = 0x104;
    const WM_TIMER: u32 = 0x113;
    const NUMPAD_2: usize = 0x62;

    /// What is heard after Alt was held for some digits and Windows has made this of them.
    fn alt(numbers: &mut AltNumbers, made: &[u16]) -> Vec<Option<char>> {
        let keys = [
            (WM_SYSKEYDOWN, VK_MENU),
            (WM_SYSKEYDOWN, NUMPAD_2),
            (WM_SYSKEYUP, NUMPAD_2),
            (WM_KEYUP, VK_MENU),
            (WM_TIMER, 1),
        ];
        for (message, key) in keys {
            assert_eq!(numbers.hear(1, message, key), None);
        }
        made.iter().map(|half| numbers.hear(1, WM_CHAR, (*half).into())).collect()
    }

    #[test]
    fn only_what_comes_after_alt() {
        let numbers = &mut AltNumbers::default();
        assert_eq!(alt(numbers, &[0xe9]), [Some('é')]);
        // Keys that type something have a message of their own before that. winit takes care of these.
        for (message, key) in [(WM_KEYDOWN, 0x41), (WM_CHAR, 0x61), (WM_KEYUP, 0x41), (WM_CHAR, 0x61)] {
            assert_eq!(numbers.hear(1, message, key), None);
        }
        // Alt alone, which can be meant for a menu.
        assert_eq!(alt(numbers, &[]), []);
        assert_eq!(numbers.hear(1, WM_KEYDOWN, 0x41), None);
        assert_eq!(numbers.hear(1, WM_CHAR, 0x61), None);
        // Another window.
        assert_eq!(alt(numbers, &[]), []);
        assert_eq!(numbers.hear(2, WM_CHAR, 0xe9), None);
    }

    #[test]
    fn characters_can_have_two_halves() {
        let numbers = &mut AltNumbers::default();
        let [first, second] = ['😊'].iter().collect::<String>().encode_utf16().collect::<Vec<_>>()[..]
        else {
            panic!("it has two");
        };
        assert_eq!(alt(numbers, &[first, second]), [None, Some('😊')]);
        // Each with its own number.
        assert_eq!(alt(numbers, &[first]), [None]);
        assert_eq!(alt(numbers, &[second]), [Some('😊')]);
        // Half a character is none.
        assert_eq!(alt(numbers, &[second]), [None]);
        assert_eq!(alt(numbers, &[first, 0xe9, second]), [None, Some('é'), None]);
        // Enter and Tab.
        assert_eq!(alt(numbers, &[13, 9]), [None, None]);
    }

    #[test]
    fn it_gets_into_the_text_once_and_in_order() {
        let (ctx, typed, mut text) = (Context::default(), Typed::default(), String::new());
        typed.install(&ctx);
        let mut frame = |events| {
            let input = RawInput { events, ..RawInput::default() };
            let mut output = ctx.run_ui(input, |ui| {
                CentralPanel::default()
                    .show(ui, |ui| ui.add(TextEdit::singleline(&mut text)).request_focus());
            });
            output.textures_delta.clear();
            text.clone()
        };
        let letter = |letter: &str| Event::Text(letter.into());
        let release = || {
            let (key, modifiers) = (Key::AltLeft, Modifiers::NONE);
            Event::Key { key, physical_key: None, pressed: false, repeat: false, modifiers }
        };
        frame(vec![]);
        typed.add('é');
        assert_eq!(frame(vec![letter("a"), release(), letter("b")]), "aéb");
        assert_eq!(frame(vec![release()]), "aéb");
        // Alt was released in the frame before.
        typed.add('😊');
        assert_eq!(frame(vec![letter("c")]), "aéb😊c");
    }
}
