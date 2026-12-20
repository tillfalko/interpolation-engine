use std::time::{Duration, Instant};

pub const MAX_IDLE_WAIT: Duration = Duration::from_millis(10);
const MIN_FRAME_INTERVAL: Duration = Duration::from_nanos(8_333_334);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameRequest {
    Immediate,
    Coalesced,
}

#[derive(Debug, Default)]
pub struct FrameScheduler {
    next_deadline: Option<Instant>,
    last_emitted_at: Option<Instant>,
}

impl FrameScheduler {
    pub fn request(&mut self, request: FrameRequest) {
        let now = Instant::now();
        let target = match request {
            FrameRequest::Immediate => now,
            FrameRequest::Coalesced => self.clamp_deadline(now),
        };
        self.next_deadline = Some(
            self.next_deadline
                .map_or(target, |current| current.min(target)),
        );
    }

    pub fn wait_timeout(&self, now: Instant) -> Duration {
        match self.next_deadline {
            Some(deadline) => deadline.saturating_duration_since(now).min(MAX_IDLE_WAIT),
            None => MAX_IDLE_WAIT,
        }
    }

    pub fn should_draw(&self, now: Instant) -> bool {
        self.next_deadline.is_some_and(|deadline| deadline <= now)
    }

    pub fn mark_emitted(&mut self, now: Instant) {
        self.last_emitted_at = Some(now);
        self.next_deadline = None;
    }

    fn clamp_deadline(&self, requested: Instant) -> Instant {
        let Some(last_emitted_at) = self.last_emitted_at else {
            return requested;
        };
        let min_allowed = last_emitted_at
            .checked_add(MIN_FRAME_INTERVAL)
            .unwrap_or(last_emitted_at);
        requested.max(min_allowed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesced_requests_are_clamped_after_last_emit() {
        let base = Instant::now();
        let scheduler = FrameScheduler {
            next_deadline: None,
            last_emitted_at: Some(base),
        };
        let clamped = scheduler.clamp_deadline(base + Duration::from_millis(1));
        assert_eq!(clamped, base + MIN_FRAME_INTERVAL);
    }

    #[test]
    fn immediate_request_preempts_coalesced_deadline() {
        let mut scheduler = FrameScheduler::default();
        scheduler.last_emitted_at = Some(Instant::now());
        scheduler.request(FrameRequest::Coalesced);
        let delayed = scheduler.next_deadline.expect("deadline");

        scheduler.request(FrameRequest::Immediate);
        let immediate = scheduler.next_deadline.expect("deadline");
        assert!(immediate <= delayed);
    }

    #[test]
    fn wait_timeout_defaults_to_max_idle_without_deadline() {
        let scheduler = FrameScheduler::default();
        assert_eq!(scheduler.wait_timeout(Instant::now()), MAX_IDLE_WAIT);
    }

    #[test]
    fn wait_timeout_is_capped_by_max_idle() {
        let scheduler = FrameScheduler {
            next_deadline: Some(Instant::now() + Duration::from_secs(10)),
            last_emitted_at: None,
        };
        assert_eq!(scheduler.wait_timeout(Instant::now()), MAX_IDLE_WAIT);
    }

    #[test]
    fn should_draw_when_deadline_reached() {
        let now = Instant::now();
        let scheduler = FrameScheduler {
            next_deadline: Some(now),
            last_emitted_at: None,
        };
        assert!(scheduler.should_draw(now));
    }
}
