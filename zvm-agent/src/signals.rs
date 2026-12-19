// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! SIGINT and SIGTERM set one flag. The handler does not allocate.
//! The run loop sees the flag and flushes the OTLP queue.

use std::sync::atomic::{AtomicBool, Ordering};

static STOP: AtomicBool = AtomicBool::new(false);

const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;

pub fn stop_requested() -> bool {
    STOP.load(Ordering::SeqCst)
}

pub fn request_stop() {
    STOP.store(true, Ordering::SeqCst);
}

pub fn clear_stop() {
    STOP.store(false, Ordering::SeqCst);
}

extern "C" fn handle(_signal: i32) {
    STOP.store(true, Ordering::SeqCst);
}

extern "C" {
    fn signal(signum: i32, handler: extern "C" fn(i32)) -> usize;
}

pub fn install() {
    unsafe {
        signal(SIGINT, handle);
        signal(SIGTERM, handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_handler_only_sets_the_flag() {
        clear_stop();
        assert!(!stop_requested());
        handle(SIGTERM);
        assert!(stop_requested());
        clear_stop();
        assert!(!stop_requested());
        request_stop();
        assert!(stop_requested());
        clear_stop();
    }
}
