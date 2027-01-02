use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use cleandesk_proto::Quality;
use tokio::sync::{Notify, watch};

use crate::lock;

/// Always allowed, because one alone would leave the connection idle while it is decoded.
const MIN_IN_FLIGHT: usize = 2;
const MAX_IN_FLIGHT: usize = 30;
/// Small pictures add up to less than this, so they never wait.
const MIN_BUDGET: usize = 24 * 1024;
/// How much later than on an idle connection a picture may arrive because of those before it.
const QUEUE: Duration = Duration::from_millis(60);
/// How often the rate can change.
const LOOK: Duration = Duration::from_secs(1);
/// After this time, a connection that has got slower for good counts as normal.
const FORGET: Duration = Duration::from_secs(10);
/// If less than this is on its way, a delay is not our fault.
const OWN_QUEUE: usize = 16 * 1024;
const SLOWEST: u32 = 400_000;

/// Limits how much video is on its way to the viewer, and finds out how much the connection can take.
///
/// It goes by the size of the pictures and not by their number. Radio links often stop for a moment. Small changes, such as
/// a pointer that moves, have to go on then, or the viewer would see them stutter. Large ones would only pile up.
pub(crate) struct Flow {
    state: Mutex<State>,
    acknowledged: Notify,
    closed: watch::Sender<bool>,
    quality: watch::Sender<Quality>,
}

/// How to make the next picture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Target {
    /// In bits per second.
    pub rate: u32,
    /// The longest side, in pixels.
    pub side: usize,
    /// The least time from one picture to the next. Nothing at the highest speed, where waiting would only add a delay:
    /// the screen does not change more often anyway.
    pub pause: Duration,
}

struct Sent {
    at: Instant,
    bytes: usize,
}

struct State {
    sent: VecDeque<Sent>,
    /// The sum of those.
    bytes: usize,
    /// The fastest answer in this period and in the one before, and when this one began.
    fastest: [Duration; 2],
    period: Instant,
    quality: Quality,
    rate: u32,
    /// How far the picture is reduced because of the rate, as a position in [`STEPS`].
    step: usize,
    look: Look,
}

/// What has happened since the last look at the rate.
struct Look {
    began: Instant,
    answers: u32,
    bytes: usize,
    /// The shortest delay. Single late ones say nothing, because radio links have those without being full.
    least_delay: Duration,
    /// The least that was on its way when something arrived.
    least_queue: usize,
}

impl Look {
    fn new(began: Instant) -> Self {
        Self { began, answers: 0, bytes: 0, least_delay: Duration::MAX, least_queue: usize::MAX }
    }
}

/// Below the rate, no side is longer than this, and it takes so many milliseconds from one picture to the next.
const STEPS: [(u32, usize, u64); 3] = [(u32::MAX, 3840, 0), (2_500_000, 1920, 33), (1_200_000, 1280, 50)];

/// The rate at first, the lowest and the highest one, and the first of [`STEPS`] that counts.
fn limits(quality: Quality) -> (u32, u32, u32, usize) {
    match quality {
        Quality::Auto => (8_000_000, SLOWEST, 20_000_000, 0),
        Quality::Best => (25_000_000, 25_000_000, 25_000_000, 0),
        Quality::Balanced => (5_000_000, SLOWEST, 5_000_000, 1),
        Quality::Low => (1_000_000, SLOWEST, 1_000_000, 2),
    }
}

impl State {
    fn new(now: Instant) -> Self {
        let quality = Quality::default();
        let (rate, .., step) = limits(quality);
        Self {
            sent: VecDeque::new(),
            bytes: 0,
            fastest: [Duration::MAX; 2],
            period: now,
            quality,
            rate,
            step,
            look: Look::new(now),
        }
    }

    fn fastest(&self) -> Duration {
        self.fastest[0].min(self.fastest[1])
    }

    fn is_ready(&self) -> bool {
        // Before the first answer, nothing is known about the connection.
        let time = if self.fastest() == Duration::MAX { QUEUE } else { self.fastest() + QUEUE };
        let budget = (f64::from(self.rate) / 8.0 * time.as_secs_f64()) as usize;
        self.sent.len() < MIN_IN_FLIGHT
            || (self.sent.len() < MAX_IN_FLIGHT && self.bytes < budget.max(MIN_BUDGET))
    }

    fn sent(&mut self, bytes: usize, now: Instant) {
        self.sent.push_back(Sent { at: now, bytes });
        self.bytes += bytes;
    }

    fn acknowledged(&mut self, now: Instant) {
        // Nothing outstanding: the viewer is making acknowledgements up.
        let Some(sent) = self.sent.pop_front() else { return };
        let (queue, time) = (self.bytes, now - sent.at);
        self.bytes -= sent.bytes;
        if now - self.period > FORGET {
            self.fastest = [Duration::MAX, self.fastest[0]];
            self.period = now;
        }
        self.fastest[0] = self.fastest[0].min(time);
        let look = &mut self.look;
        look.answers += 1;
        look.bytes += sent.bytes;
        look.least_queue = look.least_queue.min(queue);
        look.least_delay = look.least_delay.min(time - self.fastest[0].min(self.fastest[1]));
        // The first picture is a large one, and there was nothing to compare it with.
        if look.answers >= 2 && now - look.began >= LOOK {
            self.adjust(now);
        }
    }

    fn adjust(&mut self, now: Instant) {
        let look = std::mem::replace(&mut self.look, Look::new(now));
        let arrived = look.bytes as f64 * 8.0 / (now - look.began).as_secs_f64();
        let rate = f64::from(self.rate);
        let wanted = if look.least_delay > QUEUE && look.least_queue >= OWN_QUEUE {
            // Everything had to wait for what we have sent before. So this is all that the connection can take.
            (arrived * 0.85).min(rate * 0.85)
        } else if look.least_delay < QUEUE / 2 && arrived > rate * 0.5 {
            rate * 1.25
        } else {
            return;
        };
        let (_, lowest, highest, first) = limits(self.quality);
        self.rate = (wanted as u32).clamp(lowest, highest);
        // A new size needs a whole new picture, so it does not go back and forth.
        while self.step + 1 < STEPS.len() && self.rate < STEPS[self.step + 1].0 {
            self.step += 1;
        }
        while self.step > first && f64::from(self.rate) > f64::from(STEPS[self.step].0) * 1.6 {
            self.step -= 1;
        }
    }

    fn choose(&mut self, quality: Quality, now: Instant) {
        self.quality = quality;
        (self.rate, .., self.step) = limits(quality);
        self.look = Look::new(now);
    }

    fn target(&self) -> Target {
        let (_, side, pause) = STEPS[self.step];
        Target { rate: self.rate, side, pause: Duration::from_millis(pause) }
    }
}

impl Flow {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State::new(Instant::now())),
            acknowledged: Notify::new(),
            closed: watch::Sender::new(false),
            quality: watch::Sender::new(Quality::default()),
        }
    }

    /// Waits until another picture may be sent. `false` once closed. Only one may wait.
    pub async fn ready(&self) -> bool {
        let is_ready = async {
            while !lock(&self.state).is_ready() {
                // Remembers one that comes before we wait.
                self.acknowledged.notified().await;
            }
        };
        tokio::select! {
            biased;
            () = self.closed() => false,
            () = is_ready => true,
        }
    }

    /// To be called before the picture goes out, so that no answer can be faster than that.
    pub fn sent(&self, bytes: usize) {
        lock(&self.state).sent(bytes, Instant::now());
    }

    pub fn acknowledged(&self) {
        lock(&self.state).acknowledged(Instant::now());
        self.acknowledged.notify_one();
    }

    /// What the viewer wants.
    pub fn choose(&self, quality: Quality) {
        self.quality.send_if_modified(|chosen| {
            let is_new = *chosen != quality;
            if is_new {
                *chosen = quality;
                lock(&self.state).choose(quality, Instant::now());
            }
            is_new
        });
        self.acknowledged.notify_one();
    }

    /// Changes whenever [`Self::choose`] has changed something.
    pub fn quality(&self) -> watch::Receiver<Quality> {
        self.quality.subscribe()
    }

    pub fn target(&self) -> Target {
        lock(&self.state).target()
    }

    /// Ends the session's video, whatever it is waiting for.
    pub fn close(&self) {
        self.closed.send_replace(true);
    }

    pub async fn closed(&self) {
        // Fails only if the sender is gone, and we own it.
        let _ = self.closed.subscribe().wait_for(|closed| *closed).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KB: usize = 1024;

    /// A connection with a queue, as in a router. Time only passes here.
    struct Link {
        state: State,
        now: Instant,
        /// In bits per second.
        speed: f64,
        delay: Duration,
        /// When it has sent everything, and when what it has sent arrives.
        free: Instant,
        arrivals: VecDeque<Instant>,
        slowest: Duration,
    }

    impl Link {
        fn new(speed: f64, delay: u64) -> Self {
            let now = Instant::now();
            let delay = Duration::from_millis(delay);
            let (arrivals, slowest) = (VecDeque::new(), Duration::ZERO);
            Self { state: State::new(now), now, speed, delay, free: now, arrivals, slowest }
        }

        /// Shows something that moves for so long, and needs all of the rate. Returns how many pictures went out.
        fn run(&mut self, seconds: u64) -> usize {
            self.slowest = Duration::ZERO;
            let (end, mut next, mut count) = (self.now + Duration::from_secs(seconds), self.now, 0);
            while self.now < end {
                self.now += Duration::from_millis(1);
                while self.arrivals.front().is_some_and(|at| *at <= self.now) {
                    self.arrivals.pop_front();
                    self.slowest = self.slowest.max(self.now - self.state.sent[0].at);
                    self.state.acknowledged(self.now);
                }
                let target = self.state.target();
                let pause = target.pause.max(Duration::from_millis(16));
                if self.now >= next && self.state.is_ready() {
                    let bytes = (f64::from(target.rate) / 8.0 * pause.as_secs_f64()) as usize;
                    self.free =
                        self.free.max(self.now) + Duration::from_secs_f64(bytes as f64 * 8.0 / self.speed);
                    self.arrivals.push_back(self.free + self.delay);
                    self.state.sent(bytes, self.now);
                    (next, count) = (self.now + pause, count + 1);
                }
            }
            count
        }
    }

    #[test]
    fn small_pictures_go_on_while_the_connection_stops() {
        let now = Instant::now();
        let mut state = State::new(now);
        state.sent(KB, now);
        state.acknowledged(now + Duration::from_millis(5));
        let mut small = 0;
        while state.is_ready() {
            state.sent(300, now);
            small += 1;
        }
        assert_eq!(small, MAX_IN_FLIGHT);
        let mut state = State::new(now);
        let mut large = 0;
        while state.is_ready() {
            state.sent(200 * KB, now);
            large += 1;
        }
        assert_eq!(large, MIN_IN_FLIGHT);
    }

    #[test]
    fn automatic_quality_follows_the_connection() {
        let mut link = Link::new(100e6, 5);
        link.run(20);
        assert_eq!(link.state.target(), Target { rate: 20_000_000, side: 3840, pause: Duration::ZERO });
        // It gets a lot worse.
        link.speed = 1e6;
        link.run(20);
        let pictures = link.run(10);
        let target = link.state.target();
        assert!((500_000..1_250_000).contains(&target.rate) && target.side < 3840, "{target:?}");
        assert!(link.slowest < Duration::from_millis(400) && pictures > 100, "{:?} {pictures}", link.slowest);
        // And better again.
        link.speed = 50e6;
        link.run(30);
        assert!(link.state.target().rate > 15_000_000 && link.state.target().side == 3840);
    }

    #[test]
    fn a_radio_link_with_pauses_is_not_a_slow_one() {
        let mut link = Link::new(100e6, 5);
        for _ in 0..40 {
            link.run(1);
            // Nothing gets through for a moment.
            link.free = link.free.max(link.now + Duration::from_millis(150));
        }
        assert_eq!(link.state.target().rate, 20_000_000);
    }

    #[test]
    fn a_long_way_is_not_a_slow_one() {
        let mut link = Link::new(100e6, 5);
        link.run(5);
        link.delay = Duration::from_millis(200);
        link.run(40);
        assert!(link.state.target().rate > 15_000_000, "{:?}", link.state.target());
    }

    #[test]
    fn a_chosen_quality_is_the_most_there_is() {
        let mut link = Link::new(100e6, 5);
        for (quality, rate, side) in [
            (Quality::Low, 1_000_000, 1280),
            (Quality::Balanced, 5_000_000, 1920),
            (Quality::Best, 25_000_000, 3840),
        ] {
            link.state.choose(quality, link.now);
            link.run(5);
            assert_eq!((link.state.target().rate, link.state.target().side), (rate, side));
        }
        link.speed = 2e6;
        link.run(10);
        assert_eq!(link.state.target().rate, 25_000_000, "they want it to look good, whatever it takes");
        link.state.choose(Quality::Balanced, link.now);
        link.run(20);
        assert!(link.state.target().rate < 2_500_000);
    }

    #[tokio::test]
    async fn waits_for_acknowledgements() {
        let flow = Flow::new();
        // Made-up acknowledgements do not change anything.
        flow.acknowledged();
        for _ in 0..MIN_IN_FLIGHT {
            assert!(flow.ready().await);
            flow.sent(200 * KB);
        }
        let wait = tokio::time::timeout(Duration::from_millis(50), flow.ready());
        assert!(wait.await.is_err());
        flow.acknowledged();
        assert!(flow.ready().await);
        flow.sent(200 * KB);
        flow.close();
        assert!(!flow.ready().await);
    }
}
