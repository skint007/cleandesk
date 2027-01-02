//! What happens in the window when several people want to control the same computer. Without a real window.

use cleandesk_proto::{ControlRequest, InputEvent, MouseButton, ViewerToAgent};
use eframe::egui::{
    ColorImage, Context, Event, Key, Modifiers, PointerButton, Pos2, RawInput, Shape, ViewportId,
};
use tokio::sync::mpsc::UnboundedReceiver;

use super::*;
use crate::control_panel::Answer;
use crate::people::tests::person;

const YOU: u64 = 1;
const BEN: u64 = 2;
const CLEO: u64 = 3;
/// Longer than a button has to be there.
const LONG: Duration = Duration::from_millis(750);

struct Test {
    ctx: Context,
    remote: Remote,
    window: Rect,
    focused: bool,
    quality: Quality,
    input: UnboundedReceiver<InputEvent>,
    messages: UnboundedReceiver<ViewerToAgent>,
    /// All texts that were drawn the last time.
    texts: Vec<String>,
    icon: egui::CursorIcon,
}

impl Test {
    /// The user has control, and Ben and Cleo watch.
    fn new(window: egui::Vec2) -> Self {
        let ctx = Context::default();
        crate::theme::apply(&ctx);
        let (session, input, messages) = Session::imagined();
        let mut remote = Remote::new("den".into(), session, Arc::new(|| {}));
        let picture = ColorImage::filled([160, 90], Color32::GRAY);
        remote.texture = Some(ctx.load_texture("remote", picture, TextureOptions::LINEAR));
        remote.set_mode(Mode::Controlling);
        let window = Rect::from_min_size(Pos2::ZERO, window);
        let (texts, icon) = (Vec::new(), egui::CursorIcon::Default);
        let mut test =
            Self { ctx, remote, window, focused: true, quality: Quality::Auto, input, messages, texts, icon };
        test.hear(Some(YOU), &[], None);
        test.sent();
        test
    }

    /// The computer says who controls, and who asks for it.
    fn hear(&mut self, controls: Option<u64>, requests: &[(u64, u64)], why: Option<NoControl>) {
        let people =
            vec![person(YOU, "Me", None), person(BEN, "Ben", Some("mallory")), person(CLEO, "Cleo", None)];
        let request = |&(number, by)| ControlRequest { number, by, left: 9000, takes_over: false };
        let requests = requests.iter().map(request).collect();
        let everyone = Everyone { people, you: YOU, controls, requests, ..Everyone::default() };
        self.remote.session.pretend(everyone, why);
        self.run(vec![]);
    }

    fn run(&mut self, events: Vec<Event>) {
        // The second one is for what the first has asked for.
        for events in [events, vec![]] {
            let mut input = RawInput { screen_rect: Some(self.window), events, ..RawInput::default() };
            input.focused = self.focused;
            input.viewports.entry(ViewportId::ROOT).or_default().focused = Some(self.focused);
            let mut options = Options {
                share_clipboard: true,
                send_shortcuts: true,
                can_send_shortcuts: true,
                shortcuts_released: false,
                pinned: false,
                quality: self.quality,
            };
            let frame = eframe::Frame::_new_kittest();
            let mut output = self.ctx.clone().run_ui(input, |ui| {
                self.remote.follow_control(ui.ctx());
                self.remote.show(ui, &Phase::Active, &mut options, &frame);
            });
            output.textures_delta.clear();
            self.texts.clear();
            for clipped in &output.shapes {
                collect(&clipped.shape, &mut self.texts);
            }
            self.icon = output.platform_output.cursor_icon;
        }
    }

    fn wait(&mut self) {
        // A frame in between, as in a window that is visible.
        self.run(vec![]);
        std::thread::sleep(LONG);
        self.run(vec![]);
    }

    fn press(&mut self, pos: Pos2, pressed: bool) {
        let (button, modifiers) = (PointerButton::Primary, Modifiers::NONE);
        self.run(vec![Event::PointerMoved(pos), Event::PointerButton { pos, button, pressed, modifiers }]);
    }

    fn click(&mut self, pos: Pos2) {
        self.press(pos, true);
        self.press(pos, false);
    }

    fn key(&mut self, key: Key) {
        for pressed in [true, false] {
            let modifiers = Modifiers::NONE;
            self.run(vec![Event::Key { key, physical_key: None, pressed, repeat: false, modifiers }]);
        }
    }

    fn button(&self, answer: Answer) -> Pos2 {
        let buttons = self.remote.control_panel.buttons();
        buttons.iter().find(|(other, _)| *other == answer).expect("no such button").1.center()
    }

    /// What the user has said about control since the last time.
    fn sent(&mut self) -> Vec<ControlWish> {
        let all = std::iter::from_fn(|| self.messages.try_recv().ok());
        all.filter_map(|message| match message {
            ViewerToAgent::Control(wish) => Some(wish),
            _ => None,
        })
        .collect()
    }

    /// How many clicks have reached the other computer since the last time.
    fn clicks(&mut self) -> usize {
        let down = InputEvent::PointerButton { button: MouseButton::Left, pressed: true };
        std::iter::from_fn(|| self.input.try_recv().ok()).filter(|event| *event == down).count()
    }

    fn says(&self, text: &str) -> bool {
        self.texts.iter().any(|shown| shown.contains(text))
    }
}

fn collect(shape: &Shape, texts: &mut Vec<String>) {
    match shape {
        Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect(shape, texts)),
        Shape::Text(text) => texts.push(text.galley.text().to_owned()),
        _ => {}
    }
}

const WINDOW: egui::Vec2 = vec2(960.0, 640.0);
/// Somewhere on the picture where nothing ever is.
const ELSEWHERE: Pos2 = pos2(200.0, 330.0);

#[tokio::test]
async fn the_computer_hears_once_how_good_the_picture_should_be() {
    let mut test = Test::new(vec2(960.0, 640.0));
    let mut told = |quality| {
        test.quality = quality;
        for _ in 0..3 {
            test.run(vec![]);
        }
        let all = std::iter::from_fn(|| test.messages.try_recv().ok());
        all.filter(|message| matches!(message, ViewerToAgent::Quality(other) if *other == quality)).count()
    };
    // It was told the first one at the start, before this looked.
    assert_eq!((told(Quality::Auto), told(Quality::Low), told(Quality::Low)), (0, 1, 0));
    assert_eq!(told(Quality::Best), 1);
}

#[tokio::test]
async fn a_request_is_not_answered_by_accident() {
    for window in [WINDOW, vec2(680.0, 420.0)] {
        let mut test = Test::new(window);
        test.click(ELSEWHERE);
        assert_eq!(test.clicks(), 1);
        test.hear(Some(YOU), &[(7, BEN)], None);
        // With the name that can be trusted.
        assert!(test.says("Ben wants control") && test.says("From mallory"));
        let yes = test.button(Answer::HandOver(7));
        assert!(test.window.contains(yes));
        // Right away, and again and again. That only makes it take longer.
        for _ in 0..3 {
            test.click(yes);
            std::thread::sleep(Duration::from_millis(300));
        }
        assert_eq!((test.sent(), test.clicks()), (vec![], 0));
        // No key does it either, also not while the keys are for the chat.
        test.remote.chat.toggle();
        test.wait();
        for key in [Key::Tab, Key::Enter, Key::Tab, Key::Space, Key::Tab, Key::Enter, Key::Escape] {
            test.key(key);
        }
        assert_eq!(test.sent(), []);
        test.remote.chat.toggle();
        test.wait();

        // A drag on the picture that ends there, and the other way around.
        let (yes, no) = (test.button(Answer::HandOver(7)), test.button(Answer::NotNow(7)));
        test.press(ELSEWHERE, true);
        test.press(yes, false);
        assert_eq!((test.sent(), test.clicks()), (vec![], 1));
        test.press(yes, true);
        test.press(ELSEWHERE, false);
        assert_eq!((test.sent(), test.clicks()), (vec![], 0));
        // The click that brings the window to the front.
        test.focused = false;
        test.wait();
        test.focused = true;
        test.click(no);
        assert_eq!(test.sent(), []);

        test.wait();
        test.click(no);
        assert_eq!(test.sent(), [ControlWish::Answer { request: 7, hand_over: false }]);
        assert!(test.remote.controls());
        // It is gone. A second click there is still meant for it.
        test.hear(Some(YOU), &[], None);
        test.click(no);
        assert_eq!(test.clicks(), 0);
        test.wait();
        test.click(no);
        assert_eq!(test.clicks(), 1);
    }
}

#[tokio::test]
async fn another_request_does_not_get_the_answer_to_the_first_one() {
    let mut test = Test::new(WINDOW);
    test.hear(Some(YOU), &[(7, BEN), (8, CLEO), (9, CLEO)], None);
    test.wait();
    let yes = test.button(Answer::HandOver(7));
    // Ben changes his mind while the button is held down. Cleo's question is there now.
    test.press(yes, true);
    test.hear(Some(YOU), &[(8, CLEO), (9, CLEO)], None);
    test.press(yes, false);
    assert!(test.button(Answer::HandOver(8)).distance(yes) < 12.0);
    test.click(yes);
    assert_eq!((test.sent(), test.clicks()), (vec![], 0));
    // It has come to where the pointer is, so it has to wait until the user goes to it.
    test.wait();
    test.click(yes);
    assert_eq!((test.sent(), test.clicks()), (vec![], 0));
    test.run(vec![Event::PointerMoved(ELSEWHERE)]);
    test.click(test.button(Answer::HandOver(8)));
    assert_eq!(test.sent(), [ControlWish::Answer { request: 8, hand_over: true }]);

    // From then on, nothing goes there any more. The computer does not say why, because the user knows.
    test.click(ELSEWHERE);
    assert!(!test.remote.controls() && test.clicks() == 0);
    test.hear(Some(CLEO), &[], None);
    assert_eq!(test.remote.mode, Mode::Viewing);
    assert!(test.says("You have handed over control") && test.says("Cleo controls it now."));
    assert_eq!(test.sent(), []);
}

#[tokio::test]
async fn everybody_can_be_answered_in_a_small_window() {
    for chat in [false, true] {
        let mut test = Test::new(vec2(680.0, 420.0));
        if chat {
            test.remote.chat.toggle();
        }
        let name = "Maximiliana Konstantinopoulou-Oberhauser";
        let viewer = "the-computer-in-the-office-on-the-second-floor-next-to-the-window";
        let people = [2, 3, 4].map(|number| person(number, name, Some(viewer))).into_iter();
        let people = std::iter::once(person(YOU, "Me", None)).chain(people).collect();
        let request = |by| ControlRequest { number: by, by, left: 10_000, takes_over: by == 4 };
        let requests = [2, 3, 4].map(request).into();
        let everyone = Everyone { people, you: YOU, controls: Some(YOU), requests, ..Everyone::default() };
        test.remote.session.pretend(everyone, None);
        for _ in 0..3 {
            test.run(vec![]);
        }
        let buttons = test.remote.control_panel.buttons();
        // Next to the chat there is no room for all of them. The admin has to be there.
        assert!(buttons.iter().any(|(answer, _)| *answer == Answer::NotNow(4)));
        let is_missing = test.says("more want control");
        assert_eq!((buttons.len() == 6, is_missing), (!chat, chat), "{}", buttons.len());
        for (answer, area) in buttons {
            assert!(test.window.contains_rect(area), "{chat} {answer:?} {area}");
        }
    }
}

#[tokio::test]
async fn does_not_come_where_the_user_is_clicking() {
    let mut test = Test::new(WINDOW);
    let busy = pos2(480.0, 110.0);
    test.click(busy);
    test.hear(Some(YOU), &[(7, BEN)], None);
    test.wait();
    for _ in 0..5 {
        test.click(busy);
    }
    assert_eq!((test.sent(), test.clicks()), (vec![], 6));
}

#[tokio::test]
async fn losing_control_is_noticed_at_once() {
    let mut test = Test::new(WINDOW);
    test.press(ELSEWHERE, true);
    assert!(test.remote.controls() && test.clicks() == 1);
    let taken = NoControl::TakenOver { by: "Cleo".into() };
    test.hear(Some(CLEO), &[], Some(taken));
    assert!(!test.remote.controls() && test.remote.mode == Mode::Viewing);
    assert!(test.says("You no longer control den"));
    assert!(test.says("Cleo has taken over control, because you did not answer."));
    assert_eq!(test.icon, egui::CursorIcon::Default);
    test.press(ELSEWHERE, false);
    test.click(ELSEWHERE);
    assert_eq!(test.clicks(), 0);
    // The computer knows it already.
    assert_eq!(test.sent(), []);
    // Asking for it again takes the note away, and says who is asked.
    test.remote.set_mode(Mode::Controlling);
    test.hear(Some(CLEO), &[(9, YOU)], None);
    assert!(!test.says("You no longer control den"));
    assert!(test.says("Waiting for Cleo") && !test.says("Controlling"));
    test.wait();
    test.sent();
    test.click(test.button(Answer::Cancel));
    assert_eq!((test.sent(), test.remote.mode), (vec![ControlWish::GiveUp], Mode::Viewing));
}

#[tokio::test]
async fn whoever_asked_gets_control_or_hears_why_not() {
    let mut test = Test::new(WINDOW);
    test.remote.set_mode(Mode::Viewing);
    test.hear(Some(CLEO), &[], None);
    test.click(ELSEWHERE);
    assert!(test.says("Cleo has control") && test.says("to ask for it"));
    test.remote.set_mode(Mode::Controlling);
    test.hear(Some(CLEO), &[(9, YOU)], None);
    test.hear(Some(CLEO), &[], Some(NoControl::Declined));
    assert!(test.says("Cleo has said \"not now\".") && test.remote.mode == Mode::Viewing);

    test.remote.set_mode(Mode::Controlling);
    test.hear(Some(CLEO), &[(10, YOU)], None);
    test.hear(Some(YOU), &[], None);
    assert!(test.says("You control den now.") && test.remote.controls());
}

#[tokio::test]
async fn nothing_is_different_for_one_person() {
    let mut test = Test::new(WINDOW);
    let alone = Everyone { people: vec![person(YOU, "Me", None)], you: YOU, ..Everyone::default() };
    for controls in [None, Some(YOU)] {
        test.remote.session.pretend(Everyone { controls, ..alone.clone() }, None);
        test.remote.set_mode(if controls.is_some() { Mode::Controlling } else { Mode::Viewing });
        test.remote.notes = Notes::default();
        // Also before the computer has answered.
        test.run(vec![]);
        // Everything that there is to read.
        let (mode, name) = (if controls.is_some() { "Controlling" } else { "Viewing" }, "den");
        assert!(test.texts.iter().all(|text| text == mode || text == name), "{:?}", test.texts);
    }
}
