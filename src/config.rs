// Copyright (c) 2026 zhongzhaorui
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::error::{Result, TurboError};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FrontendKind {
    /// Prefer WNBD on Windows 10 1809+ when driver is installed; fall back to loopback iSCSI.
    Auto,
    /// Force WNBD Storport virtual block device driver (lowest latency, highest IOPS).
    Wnbd,
    /// Force built-in async loopback iSCSI target (compatible with Win7/Win8/no-driver).
    Iscsi,
}

impl Default for FrontendKind {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheConfig {
    /// Internal cache block size in bytes. Must be power-of-two in [4096, 1048576].
    /// Default: 65536 (64 KiB) — ideal balance for 8TB+ helium HDDs (16x smaller metadata than 4K).
    pub block_size: usize,

    /// L1 RAM cache capacity in MiB (S3-FIFO managed).
    pub l1_size_mib: usize,

    /// Optional L2 SSD cache directory (must NOT reside on the accelerated physical disk).
    pub l2_dir: Option<PathBuf>,

    /// L2 SSD cache maximum capacity in MiB.
    pub l2_size_mib: usize,

    /// Consecutive read bytes on a stream before marking it sequential and bypassing cache fill.
    /// Protects hot cache during Steam/game updates, hashing, and large file copies.
    pub seq_read_threshold_bytes: u64,

    /// Consecutive write bytes on a stream before marking it sequential (invalidate-only, never allocate).
    pub seq_write_threshold_bytes: u64,

    /// Single I/O request size at or above which it is immediately treated as sequential.
    pub large_io_bypass_bytes: usize,

    /// Maximum gap (in bytes) tolerated within an active sequential stream (handles mild fragmentation).
    pub seq_stride_tolerance_bytes: u64,

    /// Number of concurrent sequential streams tracked simultaneously (handles multi-file game patching).
    pub seq_stream_slots: usize,

    /// Preferred Windows block frontend.
    pub frontend: FrontendKind,

    /// Concurrent dispatcher threads for WNBD / backend IO.
    pub dispatcher_threads: u32,

    /// Loopback iSCSI listen port when using iSCSI fallback frontend.
    pub iscsi_port: u16,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            block_size: 64 * 1024,
            l1_size_mib: 2048,
            l2_dir: None,
            l2_size_mib: 64 * 1024,
            seq_read_threshold_bytes: 512 * 1024,
            seq_write_threshold_bytes: 256 * 1024,
            large_io_bypass_bytes: 256 * 1024,
            seq_stride_tolerance_bytes: 256 * 1024,
            seq_stream_slots: 32,
            frontend: FrontendKind::Auto,
            dispatcher_threads: 16,
            iscsi_port: 3260,
        }
    }
}

impl CacheConfig {
    pub fn validate(&self) -> Result<()> {
        if !self.block_size.is_power_of_two()
            || self.block_size < 4096
            || self.block_size > 1024 * 1024
        {
            return Err(TurboError::InvalidConfig(format!(
                "block_size must be power of two in [4096, 1048576], got {}",
                self.block_size
            )));
        }
        if self.l1_size_mib == 0 {
            return Err(TurboError::InvalidConfig(
                "l1_size_mib must be > 0".to_string(),
            ));
        }
        if self.l2_dir.is_some() && self.l2_size_mib < 64 {
            return Err(TurboError::InvalidConfig(
                "l2_size_mib must be >= 64 MiB when l2_dir is enabled".to_string(),
            ));
        }
        if self.dispatcher_threads == 0 || self.dispatcher_threads > 255 {
            return Err(TurboError::InvalidConfig(
                "dispatcher_threads must be in [1, 255]".to_string(),
            ));
        }
        Ok(())
    }

    pub fn l1_block_capacity(&self) -> usize {
        let total_bytes = self.l1_size_mib.saturating_mul(1024 * 1024);
        (total_bytes / self.block_size).max(16)
    }

    pub fn l2_block_capacity(&self) -> usize {
        let total_bytes = self.l2_size_mib.saturating_mul(1024 * 1024);
        (total_bytes / self.block_size).max(64)
    }
}
