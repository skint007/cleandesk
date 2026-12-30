//! Keeps strangers from finding a code by trying many.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::lock;

/// Wrong codes that one address can try within [`WINDOW`].
const MAX: u32 = 10;
const WINDOW: Duration = Duration::from_secs(10 * 60);

/// The wrong codes of each address, and when the first of them was tried.
#[derive(Default)]
pub struct Guesses(Mutex<HashMap<IpAddr, (u32, Instant)>>);

impl Guesses {
    /// Counts an attempt before it is made, so that many at once do not get past the limit. Returns whether it may
    /// be made.
    pub fn attempt(&self, from: IpAddr) -> bool {
        let mut guesses = lock(&self.0);
        guesses.retain(|_, (_, since)| since.elapsed() < WINDOW);
        let (count, _) = guesses.entry(from).or_insert((0, Instant::now()));
        let allowed = *count < MAX;
        *count += u32::from(allowed);
        allowed
    }

    /// The last attempt was not a wrong code.
    pub fn was_right(&self, from: IpAddr) {
        if let Some((count, _)) = lock(&self.0).get_mut(&from) {
            *count = count.saturating_sub(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_wrong_codes_count() {
        let guesses = Guesses::default();
        let [one, other] = ["100.64.0.1", "100.64.0.2"].map(|ip| ip.parse().unwrap());
        for _ in 0..50 {
            assert!(guesses.attempt(one));
            guesses.was_right(one);
        }
        for _ in 0..MAX {
            assert!(guesses.attempt(one));
        }
        assert!(!guesses.attempt(one));
        assert!(guesses.attempt(other));
    }
}
