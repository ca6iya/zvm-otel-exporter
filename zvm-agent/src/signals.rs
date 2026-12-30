// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! SIGINT and SIGTERM set the stop flag. SIGHUP sets the reload flag.
//! The handler does not allocate. The run loop flushes on stop and reloads
//! the config file on SIGHUP.

use std::sync::atomic::{AtomicBool, Ordering};

static STOP: AtomicBool = AtomicBool::new(false);
static RELOAD: AtomicBool = AtomicBool::new(false);

const SIGHUP: i32 = 1;
const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;

pub fn stop_requested() -> bool {
    STOP.load(Ordering::SeqCst)
}

pub fn reload_requested() -> bool {
    RELOAD.load(Ordering::SeqCst)
}

/// Returns whether a reload was requested and clears the flag.
pub fn take_reload() -> bool {
    RELOAD.swap(false, Ordering::SeqCst)
}

pub fn request_stop() {
    STOP.store(true, Ordering::SeqCst);
}

pub fn clear_stop() {
    STOP.store(false, Ordering::SeqCst);
}

extern "C" fn handle(signal: i32) {
    if signal == SIGHUP {
        RELOAD.store(true, Ordering::SeqCst);
    } else {
        STOP.store(true, Ordering::SeqCst);
    }
}

extern "C" {
    fn signal(signum: i32, handler: extern "C" fn(i32)) -> usize;
}

pub fn install() {
    unsafe {
        signal(SIGINT, handle);
        signal(SIGTERM, handle);
        signal(SIGHUP, handle);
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
        assert!(!reload_requested());
        clear_stop();
        assert!(!stop_requested());
        request_stop();
        assert!(stop_requested());
        clear_stop();
        handle(SIGHUP);
        assert!(reload_requested());
        assert!(!stop_requested());
        assert!(take_reload());
        assert!(!reload_requested());
    }
}
