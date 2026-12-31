// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

use std::fmt;

/// Recoverable reader or export failure. The message is safe to print.
#[derive(Debug)]
pub struct Error {
    message: String,
    retryable: bool,
    rejected: u64,
}

impl Error {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
            rejected: 0,
        }
    }

    /// The collector answered, and sending this batch again is not allowed.
    pub fn terminal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
            rejected: 0,
        }
    }

    /// HTTP 200 with `rejectedDataPoints`. Those points were not stored.
    pub fn partial(rejected: u64) -> Self {
        Self {
            message: format!("OTLP export rejected {rejected} data points"),
            retryable: false,
            rejected,
        }
    }

    pub fn retryable(&self) -> bool {
        self.retryable
    }

    pub fn rejected(&self) -> u64 {
        self.rejected
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;
