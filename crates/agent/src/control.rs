//! The rules for who controls the computer, and what the others may do. Only one person controls at a time, and nobody
//! does at first.
//!
//! This only decides. It does not wait for anything and does not look at the clock. [`crate::shared`] tells it what
//! happens, and does what follows from it.

use std::time::Duration;

use cleandesk_proto::{ControlRequest, Everyone, MarkColor, NoControl, Participant, PersonId};
use tokio::time::Instant;

use crate::desktop::Caller;

/// How long whoever has control can take to answer.
pub(crate) const ANSWER_TIME: Duration = Duration::from_secs(10);
/// How long someone cannot ask again after a no, or after no answer.
const PAUSE: Duration = Duration::from_secs(30);

/// Why the keyboard and mouse there cannot be locked.
pub(crate) const CALL: &str =
    "whoever is there needs their keyboard and mouse to answer a call, or to end it";
pub(crate) const ASKED: &str =
    "whoever is there is asked something, and needs their keyboard and mouse for that";

/// Why there cannot be another call.
pub(crate) const ANOTHER_CALL: &str = "there is a call already";

/// What someone wants to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Right {
    Input,
    /// Show something on top of the screen.
    Mark,
    /// In both directions.
    Clipboard,
    /// Choose the one that everybody sees.
    Screen,
    /// The keyboard and mouse of the computer.
    Lock,
    SendFiles,
    /// Start a call.
    Call,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Control {
    /// In the order in which they came.
    people: Vec<Member>,
    /// The number of who controls.
    holder: Option<u64>,
    /// Counts how often somebody got control.
    turns: u64,
    /// The oldest first. Only while somebody controls.
    requests: Vec<Request>,
    /// Counts them.
    asked: u64,
    /// Who cannot ask again until then. Also after they have left, or they could just connect again.
    pauses: Vec<(PersonId, Instant)>,
    /// How many are open at the computer. Nobody who is connected may answer them, or cover them.
    questions: usize,
    /// Who has a call, or is about to have one.
    call: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
struct Member {
    number: u64,
    person: PersonId,
    name: String,
    /// The name that the server knows, see [`Caller::viewer`].
    viewer: Option<String>,
    color: MarkColor,
    /// How many times they have said what they want.
    wishes: u64,
    /// Gets control if nobody answers.
    takes_over: bool,
    /// Why they do not have control, until they were told. Only the newest matters.
    news: Option<NoControl>,
}

#[derive(Debug, Clone, PartialEq)]
struct Request {
    number: u64,
    by: u64,
    until: Instant,
}

impl Control {
    /// `number` is the one of the session. Returns what color they get.
    pub fn join(&mut self, number: u64, person: PersonId, caller: &Caller, takes_over: bool) -> MarkColor {
        let uses = |color: &MarkColor| self.people.iter().filter(|member| member.color == *color).count();
        // The first one that is free, if there is one.
        let color = MarkColor::ALL.into_iter().min_by_key(uses).unwrap_or_default();
        let (name, viewer) = (caller.who().to_owned(), caller.viewer().map(str::to_owned));
        self.people.push(Member { number, person, name, viewer, color, wishes: 0, takes_over, news: None });
        color
    }

    /// Counts what someone wants, so that their viewer can tell which state is the answer to that.
    pub fn hear(&mut self, number: u64) {
        if let Some(member) = self.people.iter_mut().find(|member| member.number == number) {
            member.wishes += 1;
        }
    }

    pub fn leave(&mut self, number: u64, now: Instant) {
        self.give_up(number, now);
        self.set_call(number, false);
        self.people.retain(|member| member.number != number);
    }

    /// Gives them control if it is free, and otherwise asks whoever has it.
    pub fn take(&mut self, number: u64, now: Instant) {
        self.expire(now);
        let Some(member) = self.member(number) else { return };
        let person = member.person.clone();
        if self.holder == Some(number) || self.requests.iter().any(|request| request.by == number) {
            return;
        }
        if self.holder.is_none() {
            return self.give(number);
        }
        // Nobody has to ask themselves. Their other viewer can be one that has lost its connection, and does not answer.
        if let Some(holder) = self.holder
            && self.member(holder).is_some_and(|holder| holder.person == person)
        {
            self.give(number);
            let to = self.member(number).map(|member| member.name.clone()).unwrap_or_default();
            return self.tell(holder, NoControl::Given { to });
        }
        if let Some((_, until)) = self.pauses.iter().find(|(other, until)| *other == person && *until > now) {
            let seconds = (*until - now).as_secs_f32().ceil() as u32;
            return self.tell(number, NoControl::TooSoon { seconds });
        }
        // Also if they change their mind, so that the question does not come and go all the time. And it is one at a
        // time for each person, also if they are connected twice.
        self.pause(person, now + ANSWER_TIME, now);
        self.asked += 1;
        self.requests.push(Request { number: self.asked, by: number, until: now + ANSWER_TIME });
    }

    /// Takes back what [`Self::take`] has done, whatever that was.
    pub fn give_up(&mut self, number: u64, now: Instant) {
        self.expire(now);
        self.requests.retain(|request| request.by != number);
        if self.holder == Some(number) {
            self.holder = None;
            // Whoever has asked first wants it still.
            if let Some(next) = self.requests.first() {
                self.give(next.by);
            }
        }
    }

    /// What `number` says to a request. Does nothing if they do not control, or if the request is over.
    pub fn answer(&mut self, number: u64, request: u64, hand_over: bool, now: Instant) {
        self.expire(now);
        if self.holder != Some(number) {
            return;
        }
        let Some(index) = self.requests.iter().position(|open| open.number == request) else { return };
        let by = self.requests.remove(index).by;
        if hand_over {
            self.give(by);
        } else {
            self.refuse(by, NoControl::Declined, now);
        }
    }

    /// Does what follows from the time. To be called at [`Self::deadline`].
    pub fn expire(&mut self, now: Instant) {
        while let Some(index) = self.requests.iter().position(|request| request.until <= now) {
            let by = self.requests.remove(index).by;
            match self.member(by).filter(|member| member.takes_over).map(|member| member.name.clone()) {
                Some(name) => {
                    if let Some(holder) = self.holder {
                        self.tell(holder, NoControl::TakenOver { by: name });
                    }
                    self.give(by);
                }
                None => self.refuse(by, NoControl::NoAnswer, now),
            }
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.requests.iter().map(|request| request.until).min()
    }

    /// Something is asked at the computer, until [`Self::answered`].
    pub fn ask(&mut self) {
        self.questions += 1;
    }

    pub fn answered(&mut self) {
        self.questions -= 1;
    }

    /// Whether they have a call, or are about to. It stays theirs if they lose control. Returns `false` if they want one
    /// and somebody else has it.
    pub fn set_call(&mut self, number: u64, is_on: bool) -> bool {
        match self.call {
            None if is_on => self.call = Some(number),
            Some(by) if by == number && !is_on => self.call = None,
            _ => {}
        }
        !is_on || self.call == Some(number)
    }

    /// Whether somebody has a call, or is about to have one.
    pub fn is_calling(&self) -> bool {
        self.call.is_some()
    }

    /// Whether somebody else has a call, or is about to have one.
    pub fn others_call(&self, number: u64) -> bool {
        self.call.is_some_and(|by| by != number)
    }

    /// Whether something is asked at the computer.
    pub fn is_asking(&self) -> bool {
        self.questions > 0
    }

    /// What the others see of someone.
    pub fn participant(&self, number: u64) -> Option<Participant> {
        let Member { number, name, viewer, color, .. } = self.member(number)?;
        Some(Participant { number: *number, name: name.clone(), viewer: viewer.clone(), color: *color })
    }

    /// Another one each time that somebody gets control, also if it is the same person again. `None` while it is free.
    pub fn turn(&self) -> Option<u64> {
        self.holder.map(|_| self.turns)
    }

    /// Fails with the reason.
    pub fn may(&self, number: u64, what: Right) -> Result<(), &'static str> {
        let is_holder = self.holder == Some(number);
        match what {
            Right::Input | Right::Mark if self.questions > 0 => Err(ASKED),
            // Everybody may point.
            Right::Mark => Ok(()),
            Right::Screen if self.holder.is_none() => Ok(()),
            Right::Lock if !is_holder => {
                Err("only whoever controls this computer can lock its keyboard and mouse")
            }
            Right::SendFiles if !is_holder => Err("only whoever controls this computer can send files there"),
            Right::Call if !is_holder => {
                Err("only whoever controls this computer can start a call; take control first")
            }
            Right::Input | Right::Clipboard | Right::Screen if !is_holder => {
                Err("only whoever controls this computer can do that")
            }
            Right::Lock if self.call.is_some() => Err(CALL),
            Right::Lock if self.questions > 0 => Err(ASKED),
            Right::Call if self.others_call(number) => Err(ANOTHER_CALL),
            _ => Ok(()),
        }
    }

    /// What the one with this number has to know.
    pub fn everyone(&self, you: u64, now: Instant) -> Everyone {
        let people = self.people.iter().filter_map(|member| self.participant(member.number));
        let requests = self.requests.iter().map(|request| ControlRequest {
            number: request.number,
            by: request.by,
            left: request.until.saturating_duration_since(now).as_millis() as u32,
            takes_over: self.member(request.by).is_some_and(|member| member.takes_over),
        });
        Everyone {
            people: people.collect(),
            you,
            controls: self.holder,
            requests: requests.collect(),
            call: self.call,
            wishes: self.member(you).map_or(0, |member| member.wishes),
        }
    }

    /// Why they do not have control, if they were not told yet.
    pub fn take_news(&mut self, number: u64) -> Option<NoControl> {
        self.people.iter_mut().find(|member| member.number == number)?.news.take()
    }

    fn member(&self, number: u64) -> Option<&Member> {
        self.people.iter().find(|member| member.number == number)
    }

    fn give(&mut self, number: u64) {
        let Some(member) = self.member(number) else { return };
        let to = member.name.clone();
        self.holder = Some(number);
        self.turns += 1;
        // Whoever has just got it should not be asked right away.
        for request in std::mem::take(&mut self.requests) {
            if request.by != number {
                self.tell(request.by, NoControl::Given { to: to.clone() });
            }
        }
    }

    fn refuse(&mut self, number: u64, why: NoControl, now: Instant) {
        if let Some(person) = self.member(number).map(|member| member.person.clone()) {
            self.pause(person, now + PAUSE, now);
        }
        self.tell(number, why);
    }

    fn pause(&mut self, person: PersonId, until: Instant, now: Instant) {
        self.pauses.retain(|(other, until)| *other != person && *until > now);
        self.pauses.push((person, until));
    }

    fn tell(&mut self, number: u64, news: NoControl) {
        if let Some(member) = self.people.iter_mut().find(|member| member.number == number) {
            member.news = Some(news);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANNA: u64 = 1;
    const BEN: u64 = 2;
    const CLEO: u64 = 3;
    /// An admin.
    const DORA: u64 = 4;

    struct Test {
        control: Control,
        now: Instant,
    }

    impl Test {
        /// Anna controls.
        fn new() -> Self {
            let mut test = Self { control: Control::default(), now: Instant::now() };
            for (number, name) in [(ANNA, "Anna"), (BEN, "Ben"), (CLEO, "Cleo"), (DORA, "Dora")] {
                test.control.join(number, format!("id of {name}"), &Caller::new(name, ""), number == DORA);
            }
            test.take(ANNA);
            test
        }

        /// In milliseconds.
        fn after(&mut self, time: u64) -> &mut Self {
            self.now += Duration::from_millis(time);
            self
        }

        fn take(&mut self, number: u64) -> &mut Self {
            self.control.take(number, self.now);
            self
        }

        fn give_up(&mut self, number: u64) -> &mut Self {
            self.control.give_up(number, self.now);
            self
        }

        /// What `number` says to the request of `by`.
        fn answer(&mut self, number: u64, by: u64, hand_over: bool) -> &mut Self {
            let request = self.request(by).unwrap();
            self.control.answer(number, request, hand_over, self.now);
            self
        }

        fn request(&self, by: u64) -> Option<u64> {
            self.control.requests.iter().find(|request| request.by == by).map(|request| request.number)
        }

        fn waiting(&self) -> Vec<u64> {
            self.control.requests.iter().map(|request| request.by).collect()
        }

        fn holder(&self) -> Option<u64> {
            self.control.holder
        }

        fn news(&mut self, number: u64) -> Option<NoControl> {
            self.control.take_news(number)
        }
    }

    #[test]
    fn whoever_comes_first_gets_it() {
        let mut test = Test::new();
        assert_eq!((test.holder(), test.waiting()), (Some(ANNA), vec![]));
        // Again changes nothing.
        test.take(ANNA).give_up(BEN);
        assert_eq!((test.holder(), test.waiting()), (Some(ANNA), vec![]));
        test.give_up(ANNA);
        assert_eq!(test.holder(), None);
        test.take(CLEO).take(BEN);
        assert_eq!((test.holder(), test.waiting()), (Some(CLEO), vec![BEN]));
        assert!([ANNA, BEN, CLEO].iter().all(|number| test.control.take_news(*number).is_none()));
        // The same person again is another turn.
        let turn = test.control.turn();
        test.give_up(CLEO).give_up(BEN).take(CLEO);
        assert!(turn.is_some() && test.control.turn().is_some_and(|next| Some(next) != turn));
        // Someone who is not there.
        test.give_up(CLEO).give_up(BEN).take(9);
        assert_eq!(test.holder(), None);
    }

    #[test]
    fn handing_over() {
        let mut test = Test::new();
        test.take(BEN).after(3000);
        // Only whoever controls can answer.
        test.answer(BEN, BEN, true).answer(CLEO, BEN, true);
        assert_eq!(test.holder(), Some(ANNA));
        let late = test.request(BEN).unwrap();
        test.answer(ANNA, BEN, true);
        assert_eq!((test.holder(), test.waiting()), (Some(BEN), vec![]));
        assert_eq!((test.news(ANNA), test.news(BEN)), (None, None));
        // The same answer once more.
        test.control.answer(ANNA, late, true, test.now);
        test.control.answer(BEN, late, false, test.now);
        assert_eq!(test.holder(), Some(BEN));
    }

    #[test]
    fn two_ask_at_the_same_moment() {
        let mut test = Test::new();
        test.take(BEN).take(CLEO);
        assert_eq!(test.waiting(), [BEN, CLEO]);
        test.answer(ANNA, CLEO, true);
        assert_eq!((test.holder(), test.waiting()), (Some(CLEO), vec![]));
        assert_eq!(test.news(BEN), Some(NoControl::Given { to: "Cleo".into() }));
        // One no does not count for the other.
        let mut test = Test::new();
        test.take(BEN).take(CLEO).answer(ANNA, BEN, false);
        assert_eq!((test.waiting(), test.news(BEN)), (vec![CLEO], Some(NoControl::Declined)));
        // An admin who has asked later gets it, and the other one has to ask again.
        let mut test = Test::new();
        test.take(DORA).take(CLEO).after(10_000);
        test.control.expire(test.now);
        assert_eq!((test.holder(), test.waiting()), (Some(DORA), vec![]));
        assert_eq!(test.news(CLEO), Some(NoControl::Given { to: "Dora".into() }));
        let mut test = Test::new();
        test.take(CLEO).take(DORA).after(10_000);
        test.control.expire(test.now);
        assert_eq!((test.holder(), test.news(CLEO)), (Some(DORA), Some(NoControl::NoAnswer)));
    }

    #[test]
    fn without_an_answer() {
        let mut test = Test::new();
        assert_eq!(test.control.deadline(), None);
        test.take(BEN).after(5000).take(DORA).after(4900);
        test.control.expire(test.now);
        assert_eq!(test.waiting(), [BEN, DORA]);
        assert_eq!(test.control.deadline(), Some(test.now + Duration::from_millis(100)));
        test.after(100);
        test.control.expire(test.now);
        assert_eq!((test.holder(), test.waiting()), (Some(ANNA), vec![DORA]));
        assert_eq!(test.news(BEN), Some(NoControl::NoAnswer));
        // The server has said that she is an admin.
        test.after(5000);
        test.control.expire(test.now);
        assert_eq!((test.holder(), test.waiting()), (Some(DORA), vec![]));
        assert_eq!(test.news(ANNA), Some(NoControl::TakenOver { by: "Dora".into() }));
        assert_eq!(test.news(DORA), None);
    }

    #[test]
    fn an_answer_that_comes_too_late() {
        // Nobody has called `expire` yet.
        for hand_over in [true, false] {
            let mut test = Test::new();
            test.take(BEN).after(10_000).answer(ANNA, BEN, hand_over);
            assert_eq!((test.holder(), test.news(BEN)), (Some(ANNA), Some(NoControl::NoAnswer)));
            let mut test = Test::new();
            test.take(DORA).after(10_000).answer(ANNA, DORA, hand_over);
            assert_eq!(test.holder(), Some(DORA));
            assert_eq!(test.news(ANNA), Some(NoControl::TakenOver { by: "Dora".into() }));
        }
        // Just in time, also against an admin.
        let mut test = Test::new();
        test.take(DORA).after(9900).answer(ANNA, DORA, false).after(60_000);
        test.control.expire(test.now);
        assert_eq!((test.holder(), test.news(DORA)), (Some(ANNA), Some(NoControl::Declined)));
    }

    #[test]
    fn nobody_can_be_annoyed() {
        let mut test = Test::new();
        for number in [BEN, DORA] {
            test.take(number).take(number);
            assert_eq!(test.waiting(), [number]);
            test.answer(ANNA, number, false).after(10_000).take(number);
            assert_eq!(test.news(number), Some(NoControl::TooSoon { seconds: 20 }));
            // Connecting again does not help, and neither does a second viewer.
            let person = test.control.member(number).unwrap().person.clone();
            test.control.join(number + 10, person, &Caller::new("other", ""), false);
            test.take(number + 10);
            assert!(test.waiting().is_empty());
            test.after(20_000).take(number + 10);
            assert_eq!(test.waiting(), [number + 10]);
            test.take(number);
            assert_eq!(test.waiting(), [number + 10]);
            test.give_up(number + 10).take(number);
            assert_eq!(
                (test.waiting(), test.news(number)),
                (vec![], Some(NoControl::TooSoon { seconds: 10 }))
            );
        }
        // It is only about asking.
        test.give_up(ANNA).take(BEN);
        assert_eq!(test.holder(), Some(BEN));
        // Those that are over are forgotten.
        test.after(60_000).take(CLEO);
        assert_eq!(test.control.pauses.len(), 1);
    }

    #[test]
    fn nobody_has_to_ask_themselves() {
        let mut test = Test::new();
        // Anna connects again, while the computer does not know yet that she has lost the connection.
        test.control.join(11, "id of Anna".into(), &Caller::new("Anna", ""), false);
        test.take(BEN).take(11);
        assert_eq!((test.holder(), test.waiting()), (Some(11), vec![]));
        let given = Some(NoControl::Given { to: "Anna".into() });
        assert_eq!((test.news(ANNA), test.news(BEN), test.news(11)), (given.clone(), given, None));
        // Somebody else with that name has to ask.
        test.control.join(12, "id of Eve".into(), &Caller::new("Anna", ""), false);
        test.take(12);
        assert_eq!((test.holder(), test.waiting()), (Some(11), vec![12]));
    }

    #[test]
    fn whoever_has_it_leaves_while_asked() {
        for leaves in [true, false] {
            let mut test = Test::new();
            test.take(CLEO).take(DORA);
            if leaves {
                test.control.leave(ANNA, test.now);
            } else {
                test.give_up(ANNA);
            }
            assert_eq!((test.holder(), test.waiting()), (Some(CLEO), vec![]));
            assert_eq!(test.news(DORA), Some(NoControl::Given { to: "Cleo".into() }));
        }
        // And whoever has asked.
        let mut test = Test::new();
        test.take(CLEO).take(BEN);
        test.control.leave(CLEO, test.now);
        assert_eq!((test.holder(), test.waiting()), (Some(ANNA), vec![BEN]));
        test.control.leave(ANNA, test.now);
        test.control.leave(BEN, test.now);
        assert_eq!((test.holder(), test.control.people.len()), (None, 1));
    }

    #[test]
    fn only_whoever_controls_may_do_something() {
        use Right::*;
        const ALL: [Right; 7] = [Input, Mark, Clipboard, Screen, Lock, SendFiles, Call];
        let may = |test: &Test, number| -> Vec<Right> {
            ALL.into_iter().filter(|right| test.control.may(number, *right).is_ok()).collect()
        };
        let mut test = Test::new();
        assert_eq!((may(&test, ANNA), may(&test, BEN)), (ALL.to_vec(), vec![Mark]));
        test.give_up(ANNA);
        assert_eq!((may(&test, ANNA), may(&test, BEN)), (vec![Mark, Screen], vec![Mark, Screen]));
        test.take(BEN);

        // Two questions are open, and one is answered.
        test.control.ask();
        test.control.ask();
        test.control.answered();
        assert_eq!((may(&test, ANNA), may(&test, BEN)), (vec![], vec![Clipboard, Screen, SendFiles, Call]));
        test.control.answered();
        assert_eq!(may(&test, BEN), ALL);

        // A call goes on if they hand over control. There is one at a time.
        assert!(test.control.set_call(BEN, true) && test.control.set_call(BEN, true));
        assert_eq!(may(&test, BEN), [Input, Mark, Clipboard, Screen, SendFiles, Call]);
        test.take(ANNA).answer(BEN, ANNA, true);
        assert!(!test.control.set_call(ANNA, true) && test.control.set_call(ANNA, false));
        assert_eq!(may(&test, ANNA), [Input, Mark, Clipboard, Screen, SendFiles]);
        assert_eq!(test.control.everyone(ANNA, test.now).call, Some(BEN));
        test.control.leave(BEN, test.now);
        assert_eq!(may(&test, ANNA), ALL);
    }

    #[test]
    fn everybody_has_another_color() {
        let mut test = Test::new();
        let colors = |test: &Test| -> Vec<MarkColor> {
            test.control.everyone(BEN, test.now).people.iter().map(|person| person.color).collect()
        };
        assert_eq!(colors(&test), MarkColor::ALL);
        // The one that gets free is used again.
        test.control.leave(BEN, test.now);
        test.control.join(5, "e".into(), &Caller::new("Emma", ""), false);
        assert_eq!(colors(&test), [0, 2, 3, 1].map(|index| MarkColor::ALL[index]));
        test.control.join(6, "f".into(), &Caller::new("Finn", ""), false);
        assert_eq!(colors(&test).len(), 5);
    }

    #[test]
    fn everybody_hears_the_same() {
        let mut test = Test::new();
        test.take(BEN).after(4000).take(DORA);
        let everyone = test.control.everyone(CLEO, test.now);
        assert_eq!((everyone.you, everyone.controls), (CLEO, Some(ANNA)));
        // Somebody else could call themselves Ben, so the name that the server knows is there too.
        assert_eq!(
            (everyone.people[1].name.as_str(), everyone.people[1].viewer.as_deref()),
            ("Ben", Some(""))
        );
        let requests: Vec<_> = everyone.requests.iter().map(|r| (r.by, r.left, r.takes_over)).collect();
        assert_eq!(requests, [(BEN, 6000, false), (DORA, 10_000, true)]);
    }
}
