use std::time::{Duration, Instant};

/// How long to try again.
const GIVE_UP_AFTER: Duration = Duration::from_secs(10);
/// What stops sooner than this has not worked.
const A_MOMENT: Duration = Duration::from_secs(2);

/// Decides how often to try again with a device that does not work, for example while a headset connects.
pub struct Patience {
    /// How long to wait for the very first start.
    first: Duration,
    started: bool,
    running_since: Option<Instant>,
    /// Or when this began.
    last_worked: Instant,
}

impl Patience {
    pub fn new(first: Duration) -> Self {
        Self { first, started: false, running_since: None, last_worked: Instant::now() }
    }

    /// It runs. Has to be called again and again while it does.
    pub fn runs(&mut self) {
        self.started = true;
        if self.running_since.get_or_insert_with(Instant::now).elapsed() >= A_MOMENT {
            self.last_worked = Instant::now();
        }
    }

    /// It does not run, or has stopped. Returns whether it is time to give up.
    pub fn is_over(&mut self) -> bool {
        self.running_since = None;
        self.last_worked.elapsed() >= if self.started { GIVE_UP_AFTER } else { self.first }
    }
}
