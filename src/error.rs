// Copyright (c) 2026 zhongzhaorui
// SPDX-License-Identifier: MIT OR Apache-2.0

use thiserror::Error;

#[derive(Debug, Error)]
pub enum TurboError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("out of bounds: offset={offset}, len={len}, disk_size={disk_size}")]
    OutOfBounds {
        offset: u64,
        len: usize,
        disk_size: u64,
    },

    #[error("invalid alignment: offset={offset}, len={len}, sector_size={sector_size}")]
    Alignment {
        offset: u64,
        len: usize,
        sector_size: u32,
    },

    #[error("safety check blocked disk {disk_number}: {reason}")]
    SafetyBlocked { disk_number: u32, reason: String },

    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    #[error("L2 cache verification required or ledger invalid: {0}")]
    L2Invalid(String),

    #[error("WNBD driver error: {0}")]
    Wnbd(String),

    #[error("iSCSI fallback error: {0}")]
    Iscsi(String),

    #[error("platform unsupported: {0}")]
    Unsupported(String),
}

pub type Result<T> = std::result::Result<T, TurboError>;
