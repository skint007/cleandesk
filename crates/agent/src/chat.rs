//! The chat between the viewer and whoever is at the computer. This side keeps what was written, because the window
//! for it only runs while someone wants to see it. Closing it ends its process, and the next message starts another.
//!
//! Nothing of what is written may ever get to the log.

pub mod window;

use std::time::Duration;

use cleandesk_chat::{History, Message, Pace, State};
use cleandesk_proto::{AgentToViewer, ChatProblem, ChatText};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::warn;

use crate::desktop::Backend;
use crate::window::Missing;
use window::{FromWindow, Start, ToWindow, Window};

/// How long the window can take to show a message. The first one has to wait for the program to start.
const SHOW_TIME: Duration = Duration::from_secs(30);

/// The chat of one session. Dropping it takes the window away.
pub(crate) struct Chat {
    requests: mpsc::Sender<Request>,
    news: mpsc::Receiver<AgentToViewer>,
    pace: Pace,
}

enum Request {
    /// The viewer has written this.
    Show(u32, ChatText),
    /// Someone at the computer wants to write.
    Open,
}

impl Chat {
    /// `viewer` is the name of who is connected.
    pub fn new(backend: Backend, viewer: String) -> Self {
        let (requests, requests_rx) = mpsc::channel(32);
        let (news_tx, news) = mpsc::channel(32);
        let room = Room {
            backend,
            viewer,
            history: History::default(),
            waiting: Vec::new(),
            deadline: Instant::now(),
            window: None,
            worked: false,
            restarted: false,
            pace: Pace::receiving(),
            news: news_tx,
        };
        tokio::spawn(room.run(requests_rx));
        Self { requests, news, pace: Pace::receiving() }
    }

    /// Shows what the viewer has written. Returns the answer if that is not possible. Otherwise it follows as news.
    pub fn show(&mut self, id: u32, text: ChatText) -> Option<AgentToViewer> {
        let taken = self.pace.take(std::time::Instant::now())
            && self.requests.try_send(Request::Show(id, text)).is_ok();
        (!taken).then_some(AgentToViewer::ChatAnswer { id, problem: Some(ChatProblem::TooFast) })
    }

    /// Shows the window in front, so that someone can write first.
    pub fn open(&self) {
        // If there are that many already, the window is about to come anyway.
        let _ = self.requests.try_send(Request::Open);
    }

    /// Waits for something to tell the viewer.
    pub async fn news(&mut self) -> AgentToViewer {
        match self.news.recv().await {
            Some(news) => news,
            None => std::future::pending().await,
        }
    }
}

struct Room {
    backend: Backend,
    viewer: String,
    /// `own` is what was written at the computer.
    history: History,
    /// The numbers of those from the viewer that the window has not shown yet.
    waiting: Vec<u32>,
    /// When the window has to have shown the next one.
    deadline: Instant,
    window: Option<Window>,
    /// Whether the window ever got as far as [`FromWindow::Ready`].
    worked: bool,
    /// Whether the window was started again since it last showed something.
    restarted: bool,
    /// The window belongs to the user, so it can be another program that pretends to be ours.
    pace: Pace,
    news: mpsc::Sender<AgentToViewer>,
}

/// The session is over.
struct Over;

impl Room {
    async fn run(mut self, mut requests: mpsc::Receiver<Request>) {
        loop {
            let said = async {
                match &mut self.window {
                    Some(window) => window.said.recv().await,
                    None => std::future::pending().await,
                }
            };
            let done = tokio::select! {
                request = requests.recv() => match request {
                    Some(Request::Show(id, text)) => self.show(id, text).await,
                    Some(Request::Open) => self.open().await,
                    None => Err(Over),
                },
                said = said => match said {
                    Some(said) => self.hear(said).await,
                    None => self.replace().await,
                },
                () = tokio::time::sleep_until(self.deadline), if !self.waiting.is_empty() => {
                    warn!("the chat window does not respond");
                    self.give_up(ChatProblem::NoWindow).await
                }
            };
            if done.is_err() {
                return;
            }
        }
    }

    async fn show(&mut self, id: u32, text: ChatText) -> Result<(), Over> {
        if text.is_empty() {
            return self.answer(id, None).await;
        }
        if self.waiting.is_empty() {
            self.deadline = Instant::now() + SHOW_TIME;
        }
        self.waiting.push(id);
        let message = Message { id, own: false, text, state: State::Shown };
        self.history.add(message.clone());
        match &mut self.window {
            Some(window) => {
                window.tell(ToWindow::Show(message));
                Ok(())
            }
            None => self.start(false).await,
        }
    }

    async fn open(&mut self) -> Result<(), Over> {
        match &mut self.window {
            Some(window) => {
                window.allow_front();
                window.tell(ToWindow::Front);
                Ok(())
            }
            None => self.start(true).await,
        }
    }

    async fn hear(&mut self, said: FromWindow) -> Result<(), Over> {
        match said {
            FromWindow::Ready => {
                self.worked = true;
                Ok(())
            }
            FromWindow::Shown(id) => {
                let Some(index) = self.waiting.iter().position(|waiting| *waiting == id) else {
                    return Ok(());
                };
                self.waiting.remove(index);
                self.restarted = false;
                self.deadline = Instant::now() + SHOW_TIME;
                self.answer(id, None).await
            }
            FromWindow::Wrote(text) => {
                if text.is_empty() || !self.pace.take(std::time::Instant::now()) {
                    return Ok(());
                }
                self.history.add(Message { id: 0, own: true, text: text.clone(), state: State::Shown });
                self.tell(AgentToViewer::Chat { by: None, text }).await
            }
            FromWindow::Failed(reason) => {
                // It can come from another program too. Quoted, it cannot look like more than one entry.
                warn!("the chat window did not open: {:?}", cleandesk_proto::shortened(reason));
                self.give_up(ChatProblem::NoWindow).await
            }
        }
    }

    /// The window has ended, most likely because someone has closed it.
    async fn replace(&mut self) -> Result<(), Over> {
        self.window = None;
        let worked = std::mem::take(&mut self.worked);
        if self.waiting.is_empty() {
            return Ok(());
        }
        // A message came just when they did that. Only once, because it could also be the message that ends it.
        if worked && !std::mem::replace(&mut self.restarted, true) {
            self.start(false).await
        } else {
            self.give_up(ChatProblem::NoWindow).await
        }
    }

    /// `front` says whether someone has asked for the window. Otherwise it must not get in the way.
    async fn start(&mut self, front: bool) -> Result<(), Over> {
        let history = self.history.iter().cloned().collect();
        match self.backend.chat_window(Start { viewer: self.viewer.clone(), front, history }).await {
            Ok(window) => {
                if front {
                    window.allow_front();
                }
                (self.window, self.worked) = (Some(window), false);
                Ok(())
            }
            Err(Missing::NobodySignedIn) => self.give_up(ChatProblem::NobodySignedIn).await,
            Err(Missing::Failed) => self.give_up(ChatProblem::NoWindow).await,
        }
    }

    /// Tells the viewer that nobody has seen what they wrote, and forgets it.
    async fn give_up(&mut self, problem: ChatProblem) -> Result<(), Over> {
        (self.window, self.restarted) = (None, false);
        for id in std::mem::take(&mut self.waiting) {
            self.history.withdraw(id);
            self.answer(id, Some(problem)).await?;
        }
        Ok(())
    }

    async fn answer(&mut self, id: u32, problem: Option<ChatProblem>) -> Result<(), Over> {
        self.tell(AgentToViewer::ChatAnswer { id, problem }).await
    }

    async fn tell(&mut self, news: AgentToViewer) -> Result<(), Over> {
        self.news.send(news).await.map_err(|_| Over)
    }
}
