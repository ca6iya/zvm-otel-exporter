// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! Bounded queue of OTLP batches and the backoff between collector failures.
//!
//! A full queue drops the oldest batch. A failed send leaves the batch at
//! the front. Nothing here opens a device or reads a monitor record.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::error::Result;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch {
    pub body: String,
    pub samples: u64,
}

#[derive(Debug)]
pub struct Ring {
    cap: usize,
    items: VecDeque<Batch>,
    dropped: u64,
}

impl Ring {
    pub fn new(cap: usize) -> Self {
        assert!(cap >= 1, "queue capacity must be at least 1");
        Self {
            cap,
            items: VecDeque::new(),
            dropped: 0,
        }
    }

    /// Push `batch`. Returns the number of samples dropped to make room.
    pub fn push(&mut self, batch: Batch) -> u64 {
        if self.items.len() > self.cap {
            let samples = batch.samples;
            self.dropped = self.dropped.saturating_add(samples);
            return samples;
        }
        let mut dropped: u64 = 0;
        while self.items.len() >= self.cap {
            if let Some(old) = self.items.pop_front() {
                dropped = dropped.saturating_add(old.samples);
                self.dropped = self.dropped.saturating_add(old.samples);
            }
        }
        self.items.push_back(batch);
        dropped
    }

    pub fn front(&self) -> Option<&Batch> {
        self.items.front()
    }

    pub fn pop(&mut self) -> Option<Batch> {
        self.items.pop_front()
    }

    /// Change how many batches future pushes may hold.
    ///
    /// Batches already queued stay there. While the queue is above the new
    /// capacity, further pushes are dropped instead of evicting those batches.
    pub fn set_capacity(&mut self, cap: usize) {
        assert!(cap >= 1, "queue capacity must be at least 1");
        self.cap = cap;
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Remove every queued batch and return how many samples that was.
    pub fn take_samples(&mut self) -> u64 {
        let total = self
            .items
            .iter()
            .fold(0_u64, |sum, batch| sum.saturating_add(batch.samples));
        self.items.clear();
        total
    }
}

#[derive(Clone, Debug)]
pub struct Backoff {
    initial: Duration,
    max: Duration,
    current: Duration,
}

impl Backoff {
    pub fn new(initial: Duration, max: Duration) -> Self {
        assert!(
            !initial.is_zero() && max >= initial,
            "backoff initial must be positive and not above the maximum"
        );
        Self {
            initial,
            max,
            current: initial,
        }
    }

    /// Delay to wait after a failure. The next failure waits twice as long,
    /// capped at the maximum.
    pub fn next(&mut self) -> Duration {
        let delay = self.current;
        self.current = self.current.saturating_mul(2).min(self.max);
        delay
    }

    pub fn reset(&mut self) {
        self.current = self.initial;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExportProgress {
    pub exported: u64,
    pub dropped: u64,
    pub failed: bool,
}

/// Send queued batches until the queue is empty, `stop` is true, `deadline`
/// passes, or a retryable send fails. A retryable failure leaves that batch
/// at the front. A partial success or other final response removes the batch.
pub fn export_queued(
    ring: &mut Ring,
    mut send: impl FnMut(&str) -> Result<()>,
    mut stop: impl FnMut() -> bool,
    deadline: Instant,
) -> ExportProgress {
    let mut exported: u64 = 0;
    let mut dropped: u64 = 0;
    while !stop() && Instant::now() < deadline {
        let Some(batch) = ring.front() else {
            break;
        };
        let body = batch.body.clone();
        let samples = batch.samples;
        match send(&body) {
            Ok(()) => {
                ring.pop();
                exported = exported.saturating_add(samples);
            }
            Err(err) if err.retryable() => {
                return ExportProgress {
                    exported,
                    dropped,
                    failed: true,
                };
            }
            Err(err) => {
                ring.pop();
                let rejected = if err.rejected() > 0 {
                    err.rejected().min(samples)
                } else {
                    samples
                };
                dropped = dropped.saturating_add(rejected);
                exported = exported.saturating_add(samples.saturating_sub(rejected));
            }
        }
    }
    ExportProgress {
        exported,
        dropped,
        failed: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;

    fn batch(body: &str, samples: u64) -> Batch {
        Batch {
            body: body.to_string(),
            samples,
        }
    }

    #[test]
    fn overflow_drops_the_oldest_batch() {
        let mut ring = Ring::new(2);
        assert_eq!(ring.push(batch("oldest", 3)), 0);
        assert_eq!(ring.push(batch("middle", 5)), 0);
        assert_eq!(ring.push(batch("newest", 7)), 3);
        assert_eq!(ring.len(), 2);
        assert_eq!(ring.dropped(), 3);
        assert_eq!(ring.front().unwrap().body, "middle");
        assert_eq!(ring.pop().unwrap().samples, 5);
        assert_eq!(ring.pop().unwrap().samples, 7);
        assert!(ring.is_empty());
    }

    #[test]
    fn shrinking_capacity_keeps_batches_already_queued() {
        let mut ring = Ring::new(4);
        ring.push(batch("a", 1));
        ring.push(batch("b", 1));
        ring.push(batch("c", 1));
        ring.set_capacity(1);
        assert_eq!(ring.len(), 3);
        assert_eq!(ring.push(batch("d", 5)), 5);
        assert_eq!(ring.dropped(), 5);
        assert_eq!(ring.len(), 3);
        assert_eq!(ring.front().unwrap().body, "a");
        assert_eq!(ring.pop().unwrap().body, "a");
        assert_eq!(ring.len(), 2);
    }

    #[test]
    fn backoff_doubles_until_the_cap_and_resets() {
        let mut backoff = Backoff::new(Duration::from_millis(10), Duration::from_millis(40));
        assert_eq!(backoff.next(), Duration::from_millis(10));
        assert_eq!(backoff.next(), Duration::from_millis(20));
        assert_eq!(backoff.next(), Duration::from_millis(40));
        assert_eq!(backoff.next(), Duration::from_millis(40));
        backoff.reset();
        assert_eq!(backoff.next(), Duration::from_millis(10));
    }

    #[test]
    fn export_retries_then_sends_the_same_batch() {
        let mut ring = Ring::new(4);
        ring.push(batch("monitor", 2));
        let mut failures = 2;
        let mut seen = Vec::new();
        let progress = export_queued(
            &mut ring,
            |body| {
                seen.push(body.to_string());
                if failures > 0 {
                    failures -= 1;
                    Err(Error::new("collector down"))
                } else {
                    Ok(())
                }
            },
            || false,
            Instant::now() + Duration::from_secs(2),
        );
        assert!(progress.failed);
        assert_eq!(progress.exported, 0);
        assert_eq!(ring.len(), 1);
        assert_eq!(seen, vec!["monitor".to_string()]);

        let progress = export_queued(
            &mut ring,
            |body| {
                seen.push(body.to_string());
                if failures > 0 {
                    failures -= 1;
                    Err(Error::new("collector down"))
                } else {
                    Ok(())
                }
            },
            || false,
            Instant::now() + Duration::from_secs(2),
        );
        assert!(progress.failed);
        assert_eq!(ring.len(), 1);

        let progress = export_queued(
            &mut ring,
            |body| {
                seen.push(body.to_string());
                if failures > 0 {
                    failures -= 1;
                    Err(Error::new("collector down"))
                } else {
                    Ok(())
                }
            },
            || false,
            Instant::now() + Duration::from_secs(2),
        );
        assert!(!progress.failed);
        assert_eq!(progress.exported, 2);
        assert_eq!(progress.dropped, 0);
        assert!(ring.is_empty());
        assert_eq!(seen.len(), 3);
    }

    #[test]
    fn partial_success_is_not_retried() {
        let mut ring = Ring::new(2);
        ring.push(batch("partial", 4));
        ring.push(batch("next", 1));
        let progress = export_queued(
            &mut ring,
            |body| {
                if body == "partial" {
                    Err(Error::partial(1))
                } else {
                    Ok(())
                }
            },
            || false,
            Instant::now() + Duration::from_secs(1),
        );
        assert!(!progress.failed);
        assert_eq!(progress.exported, 4);
        assert_eq!(progress.dropped, 1);
        assert!(ring.is_empty());
    }
}
