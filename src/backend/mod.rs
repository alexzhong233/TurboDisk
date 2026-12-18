// Copyright (c) 2026 zhongzhaorui
// SPDX-License-Identifier: MIT OR Apache-2.0

pub mod disk_info;
#[cfg(windows)]
pub mod win_disk;

use crate::error::{Result, TurboError};
use disk_info::{BusKind, DiskInfo};
use parking_lot::Mutex;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicU64, Ordering};

/// Unified block device abstraction implemented by:
/// - `WinPhysicalDisk` on Windows (`\\.\PhysicalDriveN` with Direct I/O + Overlapped)
/// - `MockFileDisk` for cross-platform testing and simulation benchmarks
pub trait BlockDevice: Send + Sync {
    fn info(&self) -> &DiskInfo;

    /// Read exact `buf.len()` bytes starting at byte `offset`.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;

    /// Write exact `buf.len()` bytes starting at byte `offset` (Write-Through).
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()>;

    /// Flush disk write buffers to non-volatile media.
    fn flush(&self) -> Result<()>;

    /// Optional UNMAP / TRIM hint (default no-op for HDDs).
    fn unmap(&self, _offset: u64, _len: u64) -> Result<()> {
        Ok(())
    }

    /// Re-query SMART cumulative write counter if supported.
    fn query_smart_written(&self) -> Option<u64> {
        self.info().smart_lba_written
    }
}

/// Cross-platform file-backed mock disk for unit tests and local simulation benchmarks.
pub struct MockFileDisk {
    file: Mutex<File>,
    info: DiskInfo,
    pub read_ops: AtomicU64,
    pub write_ops: AtomicU64,
    pub read_bytes: AtomicU64,
    pub write_bytes: AtomicU64,
    pub simulated_seek_us: u64,
}

impl MockFileDisk {
    pub fn new(
        file: File,
        size_bytes: u64,
        logical_sector_size: u32,
        physical_sector_size: u32,
        simulated_seek_us: u64,
    ) -> Result<Self> {
        file.set_len(size_bytes)?;
        Ok(Self {
            file: Mutex::new(file),
            info: DiskInfo {
                disk_number: 99,
                model: "MockHeliumHDD-8TB".to_string(),
                serial: "MOCK-HELIUM-0001".to_string(),
                size_bytes,
                logical_sector_size,
                physical_sector_size,
                bus_kind: BusKind::Sata,
                is_online: false,
                is_read_only: false,
                is_system_or_boot: false,
                has_pagefile: false,
                smart_lba_written: Some(12345),
            },
            read_ops: AtomicU64::new(0),
            write_ops: AtomicU64::new(0),
            read_bytes: AtomicU64::new(0),
            write_bytes: AtomicU64::new(0),
            simulated_seek_us,
        })
    }
}

impl BlockDevice for MockFileDisk {
    fn info(&self) -> &DiskInfo {
        &self.info
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        if offset
            .checked_add(buf.len() as u64)
            .map_or(true, |end| end > self.info.size_bytes)
        {
            return Err(TurboError::OutOfBounds {
                offset,
                len: buf.len(),
                disk_size: self.info.size_bytes,
            });
        }
        if self.simulated_seek_us > 0 {
            std::thread::sleep(std::time::Duration::from_micros(self.simulated_seek_us));
        }
        let mut f = self.file.lock();
        f.seek(SeekFrom::Start(offset))?;
        f.read_exact(buf)?;
        self.read_ops.fetch_add(1, Ordering::Relaxed);
        self.read_bytes
            .fetch_add(buf.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        if offset
            .checked_add(buf.len() as u64)
            .map_or(true, |end| end > self.info.size_bytes)
        {
            return Err(TurboError::OutOfBounds {
                offset,
                len: buf.len(),
                disk_size: self.info.size_bytes,
            });
        }
        let mut f = self.file.lock();
        f.seek(SeekFrom::Start(offset))?;
        f.write_all(buf)?;
        self.write_ops.fetch_add(1, Ordering::Relaxed);
        self.write_bytes
            .fetch_add(buf.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    fn flush(&self) -> Result<()> {
        self.file.lock().sync_all()?;
        Ok(())
    }
}
