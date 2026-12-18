// Copyright (c) 2026 zhongzhaorui
// SPDX-License-Identifier: MIT OR Apache-2.0

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BusKind {
    Sata,
    Sas,
    Nvme,
    Usb,
    Raid,
    Virtual,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskInfo {
    pub disk_number: u32,
    pub model: String,
    pub serial: String,
    pub size_bytes: u64,
    pub logical_sector_size: u32,
    pub physical_sector_size: u32,
    pub bus_kind: BusKind,
    pub is_online: bool,
    pub is_read_only: bool,
    pub is_system_or_boot: bool,
    pub has_pagefile: bool,
    pub smart_lba_written: Option<u64>,
}

impl DiskInfo {
    /// Stable hardware identity string (`MODEL|SERIAL`) used to bind L2 cache ledgers.
    pub fn identity_string(&self) -> Option<String> {
        let s = self.serial.trim();
        if s.is_empty() {
            return None;
        }
        Some(format!("{}|{}", self.model.trim(), s))
    }

    pub fn sector_count(&self) -> u64 {
        if self.logical_sector_size == 0 {
            0
        } else {
            self.size_bytes / (self.logical_sector_size as u64)
        }
    }

    /// Return a human-readable block reason if this disk MUST NOT be accelerated.
    pub fn safety_block_reason(&self) -> Option<String> {
        if self.is_system_or_boot {
            return Some("contains Windows OS / boot partition".to_string());
        }
        if self.has_pagefile {
            return Some("contains Windows pagefile.sys (offlining causes BSOD 0x7A)".to_string());
        }
        if self.is_read_only {
            return Some("disk is read-only".to_string());
        }
        if self.size_bytes == 0 || self.logical_sector_size == 0 {
            return Some("disk geometry unavailable or zero-sized".to_string());
        }
        None
    }

    pub fn sector_format_label(&self) -> &'static str {
        match (self.logical_sector_size, self.physical_sector_size) {
            (512, 512) => "512n",
            (512, 4096) => "512e",
            (4096, 4096) => "4Kn",
            _ => "Custom",
        }
    }
}
