//! Global speed limit: one token bucket shared by every connection.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct Limiter {
    /// Bytes per second; 0 means unlimited.
    rate: AtomicU64,
    /// (available bytes, last refill). The balance may go negative: that is debt to sleep off.
    bucket: Mutex<(f64, Instant)>,
}

impl Limiter {
    pub fn new(rate: u64) -> Limiter {
        Limiter { rate: AtomicU64::new(rate), bucket: Mutex::new((0.0, Instant::now())) }
    }

    pub fn set_rate(&self, rate: u64) {
        self.rate.store(rate, Ordering::Relaxed);
    }

    pub fn limited(&self) -> bool {
        self.rate.load(Ordering::Relaxed) > 0
    }

    /// Account for `n` bytes, sleeping as long as needed to stay under the limit.
    pub async fn acquire(&self, n: u64) {
        let rate = self.rate.load(Ordering::Relaxed);
        if rate == 0 {
            return;
        }
        let wait = {
            let mut b = self.bucket.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let rate = rate as f64;
            // Allow a fifth of a second of burst so short stalls don't waste the allowance.
            let burst = (rate * 0.2).max(16.0 * 1024.0);
            b.0 = (b.0 + now.duration_since(b.1).as_secs_f64() * rate).min(burst);
            b.1 = now;
            b.0 -= n as f64;
            if b.0 < 0.0 {
                -b.0 / rate
            } else {
                0.0
            }
        };
        if wait > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(wait.min(5.0))).await;
        }
    }
}
