use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Fixed-window sliding rate limiter (`max_requests` per 1-second window).
#[derive(Debug)]
pub struct RateLimiter {
    max_per_sec: usize,
    window: Duration,
    stamps: Mutex<VecDeque<Instant>>,
}

impl RateLimiter {
    pub fn per_second(max_per_sec: usize) -> Self {
        Self {
            max_per_sec,
            window: Duration::from_secs(1),
            stamps: Mutex::new(VecDeque::with_capacity(max_per_sec)),
        }
    }

    /// Attempt to consume one slot; returns `Err(retry_after)` if exceeded.
    pub fn try_acquire(&self) -> Result<(), Duration> {
        let now = Instant::now();
        let mut stamps = self.stamps.lock().expect("rate limiter mutex poisoned");
        while let Some(&front) = stamps.front() {
            if now.duration_since(front) >= self.window {
                stamps.pop_front();
            } else {
                break;
            }
        }
        if stamps.len() >= self.max_per_sec {
            let oldest = *stamps.front().expect("non-empty window");
            let wait = self.window.saturating_sub(now.duration_since(oldest));
            return Err(wait);
        }
        stamps.push_back(now);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sliding_window_enforces_cap() {
        let rl = RateLimiter::per_second(2);
        assert!(rl.try_acquire().is_ok());
        assert!(rl.try_acquire().is_ok());
        assert!(rl.try_acquire().is_err());
    }
}
