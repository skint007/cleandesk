use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio::sync::{Semaphore, watch};

use crate::lock;

const MIN_IN_FLIGHT: usize = 3;
const MAX_IN_FLIGHT: usize = 30;
const FRAME_TIME: Duration = Duration::from_nanos(1_000_000_000 / 60);

/// Limits how many frames are on their way to the viewer.
///
/// Allows just enough to fill the time a frame takes to be acknowledged on an idle link. A longer
/// wait than that means frames are queueing somewhere, and sending more would only add delay.
pub(crate) struct Flow {
    credits: Semaphore,
    closed: watch::Sender<bool>,
    state: Mutex<State>,
}

struct State {
    sent: VecDeque<Instant>,
    fastest: Duration,
}

impl Flow {
    pub fn new() -> Self {
        let state = State { sent: VecDeque::new(), fastest: Duration::MAX };
        Self {
            credits: Semaphore::new(MIN_IN_FLIGHT),
            closed: watch::Sender::new(false),
            state: Mutex::new(state),
        }
    }

    /// Waits until another frame may be sent. `None` once closed.
    pub async fn ready(&self) -> Option<Permit<'_>> {
        Some(Permit { flow: self, credit: self.credits.acquire().await.ok()? })
    }

    pub fn acknowledged(&self) {
        let mut state = lock(&self.state);
        // Nothing outstanding: the viewer is making acknowledgements up.
        let Some(sent) = state.sent.pop_front() else { return };
        state.fastest = state.fastest.min(sent.elapsed());
        let allowed = in_flight_limit(state.fastest).saturating_sub(state.sent.len());
        self.credits.add_permits(allowed.saturating_sub(self.credits.available_permits()));
    }

    /// Ends the session's video, whatever it is waiting for.
    pub fn close(&self) {
        self.credits.close();
        self.closed.send_replace(true);
    }

    pub async fn closed(&self) {
        // Fails only if the sender is gone, and we own it.
        let _ = self.closed.subscribe().wait_for(|closed| *closed).await;
    }
}

/// Dropping this without sending lets another frame use the slot.
pub(crate) struct Permit<'a> {
    flow: &'a Flow,
    credit: tokio::sync::SemaphorePermit<'a>,
}

impl Permit<'_> {
    /// The slot comes back when the viewer acknowledges.
    pub fn sent(self) {
        lock(&self.flow.state).sent.push_back(Instant::now());
        self.credit.forget();
    }
}

fn in_flight_limit(round_trip: Duration) -> usize {
    let frames = round_trip.as_nanos().div_ceil(FRAME_TIME.as_nanos());
    usize::try_from(frames).unwrap_or(usize::MAX).saturating_add(1).clamp(MIN_IN_FLIGHT, MAX_IN_FLIGHT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_follows_latency() {
        assert_eq!(in_flight_limit(Duration::from_millis(1)), MIN_IN_FLIGHT);
        assert_eq!(in_flight_limit(Duration::from_millis(164)), 11);
        assert_eq!(in_flight_limit(Duration::from_secs(5)), MAX_IN_FLIGHT);
    }

    #[tokio::test]
    async fn waits_for_acknowledgements() {
        let flow = Flow::new();
        // Made-up acknowledgements do not raise the limit.
        flow.acknowledged();
        for _ in 0..MIN_IN_FLIGHT {
            flow.ready().await.unwrap().sent();
        }
        assert_eq!(flow.credits.available_permits(), 0);
        flow.acknowledged();
        flow.ready().await.unwrap().sent();
        flow.close();
        assert!(flow.ready().await.is_none());
    }
}
