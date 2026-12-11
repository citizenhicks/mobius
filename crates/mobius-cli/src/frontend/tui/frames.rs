//! Coalesce token/event bursts into frames without adding a typewriter backlog.
//! Ordinary updates share a 16ms frame; sustained bursts catch up within 4ms. A completed
//! draw resets pressure, so idle sessions never maintain a frame timer.
use std::time::{Duration, Instant};

pub(super) struct Pacer {
    deadline: Instant,
    last: Instant,
    requests: usize,
}

impl Pacer {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            deadline: now,
            last: now,
            requests: 0,
        }
    }
    pub(super) fn request(&mut self, now: Instant) {
        self.requests = self.requests.saturating_add(1);
        let interval = if self.requests >= 32 {
            Duration::from_millis(4)
        } else {
            Duration::from_millis(16)
        };
        self.deadline = (self.last + interval).max(now.min(self.deadline));
    }
    pub(super) fn deadline(&self) -> Instant {
        self.deadline
    }
    pub(super) fn presented(&mut self, now: Instant) {
        self.last = now;
        self.requests = 0;
        self.deadline = now + Duration::from_millis(16);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn coalesces_bursts_catches_up_and_resets_after_draw() {
        let now = Instant::now();
        let mut pacer = Pacer::new(now);
        pacer.presented(now);
        for _ in 0..31 {
            pacer.request(now);
        }
        assert_eq!(pacer.deadline(), now + Duration::from_millis(16));
        pacer.request(now);
        assert_eq!(pacer.deadline(), now + Duration::from_millis(4));
        pacer.presented(now + Duration::from_millis(4));
        pacer.request(now + Duration::from_millis(5));
        assert_eq!(pacer.deadline(), now + Duration::from_millis(20));
    }
}
