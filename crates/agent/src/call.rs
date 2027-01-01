//! Talking between the viewer and whoever is at the computer.
//!
//! The microphone here is only ever on after someone at the computer has said yes to exactly this call. The viewer can
//! control the computer, so it must not be able to do that itself. That is why the session ignores its input while
//! such a question is open, see [`News::Ask`]. The same question comes if a call is started from the tray, or if the
//! microphone was turned off and should come back, because the viewer can click there too.
//!
//! The microphone belongs to the window that shows that it is on, see [`window`]. If that goes, so does the microphone.

pub mod window;

use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use cleandesk_audio::MAX_IN_FLIGHT;
use cleandesk_proto::net::{Halves, Place, read_live, spawn_writer};
use cleandesk_proto::{
    CallRequest, CallState, Microphone, SOUND_LIMIT, Secret, SoundMsg, shortened, write_msg,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tracing::info;

use crate::desktop::{Backend, Caller, Question};
use crate::shared::Turns;
use crate::window::Missing;
use crate::{Agent, lock};
use window::{FromWindow, Start, ToWindow, Window};

/// How long the window can take to be there.
const OPEN_TIME: Duration = Duration::from_secs(20);
/// How long the viewer has to accept.
const ANSWER_TIME: Duration = Duration::from_secs(30);
/// How long the viewer can take for its connection.
const CONNECT_TIME: Duration = Duration::from_secs(15);

/// How long it can take until a click has reached a window. Windows does not say when.
pub(crate) const SETTLE: Duration = Duration::from_millis(500);

/// The call of one session. Dropping it ends the call. There is one at a time, which the session makes sure of when it gets
/// [`News::Ask`], because no call gets further without that.
pub(crate) struct Call {
    requests: mpsc::Sender<Request>,
    news: mpsc::UnboundedReceiver<News>,
}

/// What others have to know about the call.
#[derive(Default)]
pub(crate) struct Lines {
    /// The key of the call that waits for its connection for the voices, and where that goes.
    waiting: Mutex<Option<(Secret, oneshot::Sender<Halves>)>>,
    /// Whether both sides want to talk.
    pub is_on: watch::Sender<bool>,
}

enum Request {
    Viewer(CallRequest),
    /// Someone at the computer wants to talk, or the viewer has clicked on that.
    Open,
    /// The question with this number can be asked once it is its turn.
    Ask(u64, Arc<Turns>),
    /// It cannot be, and why.
    CannotAsk(u64, &'static str),
}

/// What the session has to do.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum News {
    Tell(CallState),
    /// Something has to be asked at the computer, and the viewer must not be able to answer. So it may do nothing from
    /// now on until [`Self::Answered`]. Call [`Call::ask`] once that is so and everything has happened that it did, or
    /// [`Call::cannot_ask`].
    Ask(u64),
    Answered,
}

impl Call {
    /// `caller` is who is connected.
    pub fn new(lines: Arc<Lines>, backend: Backend, caller: Caller) -> Self {
        let (requests, requests_rx) = mpsc::channel(32);
        let (news_tx, news) = mpsc::unbounded_channel();
        let room = Room {
            backend,
            caller,
            stage: Stage::Off,
            question: None,
            questions: 0,
            window: None,
            line: None,
            awaited: None,
            key: None,
            lines,
            deadline: None,
            microphone: Microphone::default(),
            news: news_tx,
        };
        tokio::spawn(room.run(requests_rx));
        Self { requests, news }
    }

    pub fn request(&self, request: CallRequest) {
        // If there are that many already, nobody can mean them.
        let _ = self.requests.try_send(Request::Viewer(request));
    }

    /// Someone at the computer wants to talk.
    pub fn open(&self) {
        let _ = self.requests.try_send(Request::Open);
    }

    /// Nothing that the viewer does counts any more, see [`News::Ask`].
    /// `turns` is what all questions at the computer wait for.
    pub async fn ask(&self, question: u64, turns: Arc<Turns>) {
        let _ = self.requests.send(Request::Ask(question, turns)).await;
    }

    pub async fn cannot_ask(&self, question: u64, reason: &'static str) {
        let _ = self.requests.send(Request::CannotAsk(question, reason)).await;
    }

    pub async fn news(&mut self) -> News {
        match self.news.recv().await {
            Some(news) => news,
            None => std::future::pending().await,
        }
    }
}

/// Takes a connection for the voices of the call that has this key.
pub(crate) async fn serve(
    agent: &Agent,
    key: &Secret,
    (reader, mut writer): Halves,
    place: Place<IpAddr>,
) -> Result<()> {
    let call = lock(&agent.lines.waiting).take_if(|(expected, _)| expected == key);
    if let Some((_, call)) = call {
        // Only now, because anyone can get that far with a wrong key.
        drop(place);
        // The call has it from here on, if it is not over.
        match call.send((reader, writer)) {
            Ok(()) => return Ok(()),
            Err(halves) => writer = halves.1,
        }
        return write_msg(&mut writer, &SoundMsg::Failed(NO_CALL.into())).await;
    }
    write_msg(&mut writer, &SoundMsg::Failed(NO_CALL.into())).await
}

const NO_CALL: &str = "there is no call that this belongs to";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Off,
    /// Someone at the computer has to say yes first.
    Asking,
    /// They have. The window is about to be there. `offer` says whether the viewer still has to agree.
    Opening {
        offer: bool,
    },
    /// The viewer has to say yes. The microphone is still off.
    Offered,
    On,
}

/// What the microphone would be turned on for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    /// The viewer wants to talk.
    Viewer,
    /// It was chosen in the tray.
    Here,
    /// It was turned off during the call.
    Again,
}

struct Asked {
    number: u64,
    why: Why,
    /// Only once the viewer cannot do anything any more.
    answer: Option<Pin<Box<dyn Future<Output = Result<bool>> + Send>>>,
}

struct Room {
    backend: Backend,
    caller: Caller,
    stage: Stage,
    question: Option<Asked>,
    /// Counts them.
    questions: u64,
    window: Option<Window>,
    line: Option<Line>,
    /// The connection that the viewer is about to make.
    awaited: Option<oneshot::Receiver<Halves>>,
    /// What it needs for that, while the call is on.
    key: Option<Secret>,
    lines: Arc<Lines>,
    /// When the next step has to have happened.
    deadline: Option<Instant>,
    /// What the window last said about the one here.
    microphone: Microphone,
    /// Never waits, because the session can be waiting for us. It does not get long, because the session also passes on
    /// what the viewer wants.
    news: mpsc::UnboundedSender<News>,
}

/// The session is over.
struct Over;

impl Room {
    async fn run(mut self, mut requests: mpsc::Receiver<Request>) {
        loop {
            let answer = async {
                match self.question.as_mut().and_then(|question| question.answer.as_mut()) {
                    Some(answer) => answer.await,
                    None => std::future::pending().await,
                }
            };
            let said = async {
                match &mut self.window {
                    Some(window) => window.said.recv().await,
                    None => std::future::pending().await,
                }
            };
            let (heard, connected) = match &mut self.line {
                Some(line) => (Some(&mut line.heard), Some((&line.queue, &mut line.ended))),
                None => (None, None),
            };
            let heard = async {
                match heard {
                    Some(heard) => heard.recv().await,
                    None => std::future::pending().await,
                }
            };
            let lost = async {
                match connected {
                    // It can also only show when we send something.
                    Some((queue, ended)) => tokio::select! {
                        _ = ended => {}
                        () = queue.closed() => {}
                    },
                    None => std::future::pending().await,
                }
            };
            let connection = async {
                match &mut self.awaited {
                    Some(awaited) => awaited.await,
                    None => std::future::pending().await,
                }
            };
            let late = async {
                match self.deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            let done = tokio::select! {
                biased;
                // What ends the call comes first. The viewer decides how much there is of the rest.
                () = late => match self.stage {
                    Stage::Opening { .. } => self.end("the window for the call did not open there"),
                    Stage::Offered => self.end("nobody has answered on your side"),
                    _ => self.end("the viewer did not connect"),
                },
                said = said => match said {
                    Some(said) => self.hear_window(said),
                    None => self.end("the window that shows the call there was closed"),
                },
                () = lost => self.end("the connection for the voices was lost"),
                request = requests.recv() => match request {
                    Some(Request::Viewer(request)) => self.hear_viewer(request),
                    Some(Request::Open) if self.stage == Stage::Off => self.prepare(Why::Here),
                    Some(Request::Open) => Ok(()),
                    Some(Request::Ask(number, turns)) => {
                        self.ask(number, turns);
                        Ok(())
                    }
                    Some(Request::CannotAsk(number, reason)) if self.is_open(number) => self.end(reason),
                    Some(Request::CannotAsk(..)) => Ok(()),
                    None => Err(Over),
                },
                connection = connection => {
                    self.awaited = None;
                    if let Ok(halves) = connection {
                        self.connected(halves);
                    }
                    Ok(())
                }
                answer = answer => self.answered(answer).await,
                Some(msg) = heard => match msg {
                    SoundMsg::Failed(reason) => self.end(&shortened(reason)),
                    msg => {
                        self.tell_window(ToWindow::Sound(msg));
                        Ok(())
                    }
                },
            };
            if done.is_err() {
                return;
            }
        }
    }

    fn hear_viewer(&mut self, request: CallRequest) -> Result<(), Over> {
        match (request, self.stage) {
            (CallRequest::Start, Stage::Off) => self.prepare(Why::Viewer),
            // Both have had the same idea.
            (CallRequest::Accept | CallRequest::Start, Stage::Offered) => self.connect(),
            (CallRequest::Microphone(theirs), _) => {
                self.tell_window(ToWindow::Theirs(theirs.shortened()));
                Ok(())
            }
            (CallRequest::End, Stage::Off) => Ok(()),
            (CallRequest::End, _) => self.end_with(CallState::Off),
            // From before the last change.
            (CallRequest::Start | CallRequest::Accept, _) => Ok(()),
        }
    }

    /// The microphone may only go on after a yes to this. The question comes once the viewer cannot answer it.
    fn prepare(&mut self, why: Why) -> Result<(), Over> {
        if self.question.is_some() {
            return Ok(());
        }
        self.questions += 1;
        self.question = Some(Asked { number: self.questions, why, answer: None });
        self.tell(News::Ask(self.questions))?;
        if why != Why::Again {
            self.stage = Stage::Asking;
            self.tell(News::Tell(CallState::Asking))?;
        }
        Ok(())
    }

    fn ask(&mut self, number: u64, turns: Arc<Turns>) {
        // Otherwise it is about one that nobody wants to have answered any more. The viewer can do things again by the
        // time that the next one is open, until the session has heard of that.
        if let Some(question) = self.question.as_mut().filter(|question| question.number == number) {
            let backend = self.backend.clone();
            let text = match question.why {
                Why::Viewer => Question::call_from(&self.caller),
                Why::Here => Question::call_to(&self.caller),
                Why::Again => Question::microphone_again(&self.caller),
            };
            question.answer = Some(Box::pin(async move {
                let _turn = turns.lock().await;
                tokio::time::sleep(SETTLE).await;
                backend.confirm(text).await
            }));
        }
    }

    /// Whether this is the question that waits for an answer now.
    fn is_open(&self, number: u64) -> bool {
        self.question.as_ref().is_some_and(|question| question.number == number)
    }

    async fn answered(&mut self, answer: Result<bool>) -> Result<(), Over> {
        let Some(question) = self.question.take() else { return Ok(()) };
        self.tell(News::Answered)?;
        match (answer, question.why) {
            (Ok(true), Why::Again) => {
                info!("someone at the computer has turned the microphone on again");
                self.tell_window(ToWindow::TurnOn);
                Ok(())
            }
            (Ok(true), why) => {
                info!("someone at the computer has agreed to a call");
                self.open_window(why == Why::Here).await
            }
            (_, Why::Again) => Ok(()),
            (Ok(false), Why::Viewer) => self.end("they have declined, or nobody has answered"),
            (Ok(false), Why::Here) => self.end_with(CallState::Off),
            (Err(e), _) => self.end(&format!("nobody could be asked there: {e:#}")),
        }
    }

    async fn open_window(&mut self, offer: bool) -> Result<(), Over> {
        self.microphone = Microphone::default();
        match self.backend.call_window(Start { viewer: self.caller.who().to_owned() }).await {
            Ok(window) => {
                self.window = Some(window);
                self.stage = Stage::Opening { offer };
                self.deadline = Some(Instant::now() + OPEN_TIME);
                Ok(())
            }
            Err(Missing::NobodySignedIn) => self.end("nobody is signed in there"),
            Err(Missing::Failed) => self.end("the window for the call did not open there"),
        }
    }

    /// Both sides have agreed.
    fn connect(&mut self) -> Result<(), Over> {
        self.stage = Stage::On;
        self.deadline = Some(Instant::now() + CONNECT_TIME);
        // A connection that comes late for another call must not get into this one.
        let key = Secret::generate();
        let (connection, awaited) = oneshot::channel();
        *lock(&self.lines.waiting) = Some((key.clone(), connection));
        (self.awaited, self.key) = (Some(awaited), Some(key));
        self.lines.is_on.send_replace(true);
        self.tell_window(ToWindow::Accepted);
        self.tell_on()
    }

    fn tell_on(&mut self) -> Result<(), Over> {
        let Some(key) = self.key.clone() else { return Ok(()) };
        self.tell(News::Tell(CallState::On { key, microphone: self.microphone.clone() }))
    }

    fn connected(&mut self, halves: Halves) {
        self.line = Some(Line::new(halves));
        self.deadline = None;
        // Only now, because before that nobody would hear anything.
        self.tell_window(ToWindow::Connected);
    }

    fn hear_window(&mut self, said: FromWindow) -> Result<(), Over> {
        match (said, self.stage) {
            (FromWindow::Sound(msg), _) => {
                if let Some(line) = &self.line {
                    line.send(msg);
                }
                Ok(())
            }
            (FromWindow::Shown, Stage::Opening { offer: false }) => self.connect(),
            (FromWindow::Shown, Stage::Opening { offer: true }) => {
                self.stage = Stage::Offered;
                self.deadline = Some(Instant::now() + ANSWER_TIME);
                self.tell(News::Tell(CallState::Offered))
            }
            (FromWindow::Shown, _) => Ok(()),
            (FromWindow::Microphone(microphone), _) => {
                let microphone = microphone.shortened();
                if microphone == self.microphone {
                    return Ok(());
                }
                self.microphone = microphone;
                self.tell_on()
            }
            (FromWindow::TurnOn, Stage::On) => self.prepare(Why::Again),
            (FromWindow::TurnOn, _) => Ok(()),
            (FromWindow::HangUp, _) => self.end("someone there has hung up"),
            (FromWindow::Failed(reason), _) => self.end(&shortened(reason)),
        }
    }

    fn end(&mut self, reason: &str) -> Result<(), Over> {
        self.end_with(CallState::Over(reason.to_owned()))
    }

    /// The microphone is off after this.
    fn end_with(&mut self, state: CallState) -> Result<(), Over> {
        info!("no call any more: {state:?}");
        self.clear();
        // The question goes away with it.
        if self.question.take().is_some() {
            self.tell(News::Answered)?;
        }
        self.tell(News::Tell(state))
    }

    fn clear(&mut self) {
        (self.window, self.line, self.deadline, self.stage) = (None, None, None, Stage::Off);
        self.awaited = None;
        // Another session can have a call now, and this one only takes its own away.
        if let Some(key) = self.key.take() {
            lock(&self.lines.waiting).take_if(|(other, _)| *other == key);
            self.lines.is_on.send_replace(false);
        }
    }

    fn tell_window(&self, msg: ToWindow) {
        let Some(window) = &self.window else { return };
        match msg {
            // There can be any number of these, as the viewer likes.
            ToWindow::Sound(_) | ToWindow::Theirs(_) => window.tell(msg),
            ToWindow::Accepted | ToWindow::Connected | ToWindow::TurnOn => window.tell_surely(msg),
        }
    }

    fn tell(&mut self, news: News) -> Result<(), Over> {
        self.news.send(news).map_err(|_| Over)
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        self.clear();
    }
}

/// The connection for the voices, until dropped.
struct Line {
    queue: mpsc::Sender<SoundMsg>,
    heard: mpsc::Receiver<SoundMsg>,
    /// Is done when nothing can be heard any more, also if there is something left in `heard`.
    ended: oneshot::Receiver<()>,
}

impl Line {
    fn new((mut reader, writer): Halves) -> Self {
        // Enough for all that can be unconfirmed on both sides, and for the pauses.
        const WAITING: usize = 4 * MAX_IN_FLIGHT;
        let (queue, queued) = mpsc::channel(WAITING);
        spawn_writer(writer, queued, SoundMsg::Ping);
        let (heard_tx, heard) = mpsc::channel(WAITING);
        let (until_the_end, ended) = oneshot::channel();
        tokio::spawn(async move {
            let _until_the_end = until_the_end;
            // Would wait for the next message otherwise, although nobody listens any more.
            let work = async {
                while let Ok(msg) = read_live(&mut reader, SOUND_LIMIT).await {
                    if !matches!(msg, SoundMsg::Ping) && heard_tx.send(msg).await.is_err() {
                        return;
                    }
                }
            };
            tokio::select! {
                () = heard_tx.closed() => {}
                () = work => {}
            }
        });
        Self { queue, heard, ended }
    }

    /// Does not wait. There is room for everything, unless the viewer is gone.
    fn send(&self, msg: SoundMsg) {
        let _ = self.queue.try_send(msg);
    }
}
