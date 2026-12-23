// Copyright (c) 2026 zhongzhaorui
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::backend::BlockDevice;
use crate::error::{Result, TurboError};
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const LEDGER_MAGIC: &[u8; 4] = b"TDL2";
const LEDGER_VERSION: u32 = 1;
const FLAG_CLEAN: u32 = 1;
const FLAG_DIRTY: u32 = 0;

struct L2State {
    /// block_idx -> slot_idx in cache.dat
    map: HashMap<u64, u32>,
    /// FIFO eviction order of occupied slots: (slot_idx, block_idx)
    fifo: VecDeque<(u32, u64)>,
    /// Free slots available for reuse
    free_slots: Vec<u32>,
    /// High-water mark of allocated slots in cache.dat (grows on demand, no slow pre-allocation)
    next_slot: u32,
    max_slots: u32,
    container_id: u64,
    disabled: bool,
}

/// Persistent L2 SSD block cache with crash-safe ledger and source-disk identity/SMART validation.
pub struct L2Store {
    dir: PathBuf,
    ledger_path: PathBuf,
    block_size: usize,
    disk_identity_hash: u64,
    data_file: Mutex<File>,
    state: Mutex<L2State>,
}

#[derive(Debug, Clone)]
pub struct L2VerifyReport {
    pub total_entries: usize,
    pub matched: usize,
    pub mismatched_invalidated: usize,
}

impl L2Store {
    /// Open or initialize an L2 cache directory for a specific physical disk.
    ///
    /// Safety rule:
    /// - If a previous ledger exists and is CLEAN + matches `disk_identity_hash` + `block_size`
    ///   + `source_was_offline` + (optional SMART baseline matches), we trust and load it.
    /// - Otherwise, if `auto_reset_if_untrusted` is true we reset cleanly; if false we return
    ///   `TurboError::L2Invalid` so the user can explicitly choose verify or reset.
    pub fn open(
        dir: &Path,
        block_size: usize,
        max_slots: u32,
        disk_identity_hash: u64,
        source_was_offline: bool,
        current_smart_written: Option<u64>,
        auto_reset_if_untrusted: bool,
    ) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let data_path = dir.join("cache.dat");
        let ledger_path = dir.join("ledger.bin");

        let data_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&data_path)?;

        let mut loaded_map = HashMap::new();
        let mut loaded_fifo = VecDeque::new();
        let mut loaded_free = Vec::new();
        let mut loaded_next_slot = 0u32;
        let mut container_id = Self::new_container_id();

        if ledger_path.exists() {
            match Self::try_load_ledger(
                &ledger_path,
                block_size as u32,
                disk_identity_hash,
                source_was_offline,
                current_smart_written,
            ) {
                Ok((cid, entries, high_water)) => {
                    container_id = cid.wrapping_add(1).max(1);
                    let capped_hw = high_water.min(max_slots);
                    let mut occupied = vec![false; capped_hw as usize];
                    for (bidx, slot) in entries {
                        if slot < max_slots {
                            loaded_map.insert(bidx, slot);
                            loaded_fifo.push_back((slot, bidx));
                            if (slot as usize) < occupied.len() {
                                occupied[slot as usize] = true;
                            }
                        }
                    }
                    for (s, &used) in occupied.iter().enumerate() {
                        if !used {
                            loaded_free.push(s as u32);
                        }
                    }
                    loaded_next_slot = capped_hw;
                    tracing::info!(
                        entries = loaded_map.len(),
                        max_slots,
                        "Loaded trusted L2 SSD cache ledger"
                    );
                }
                Err(reason) => {
                    if !auto_reset_if_untrusted {
                        return Err(TurboError::L2Invalid(reason));
                    }
                    tracing::warn!("L2 ledger untrusted ({reason}); resetting L2 cache cleanly");
                    data_file.set_len(0)?;
                    let _ = fs::remove_file(&ledger_path);
                }
            }
        }

        let store = Self {
            dir: dir.to_path_buf(),
            ledger_path,
            block_size,
            disk_identity_hash,
            data_file: Mutex::new(data_file),
            state: Mutex::new(L2State {
                map: loaded_map,
                fifo: loaded_fifo,
                free_slots: loaded_free,
                next_slot: loaded_next_slot,
                max_slots,
                container_id,
                disabled: false,
            }),
        };

        // Immediately mark ledger DIRTY on disk while session is active.
        store.write_ledger_header_dirty()?;
        Ok(store)
    }

    pub fn block_size(&self) -> usize {
        self.block_size
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Read a block from L2 SSD into `dst` (must be `self.block_size` bytes).
    pub fn read_block(&self, block_idx: u64, dst: &mut [u8]) -> Option<bool> {
        debug_assert_eq!(dst.len(), self.block_size);
        let slot = {
            let st = self.state.lock();
            if st.disabled {
                return None;
            }
            *st.map.get(&block_idx)?
        };

        let offset = (slot as u64) * (self.block_size as u64);
        let mut f = self.data_file.lock();
        if f.seek(SeekFrom::Start(offset)).is_err() || f.read_exact(dst).is_err() {
            drop(f);
            self.disable_on_io_error("L2 read_block failed");
            return None;
        }
        Some(true)
    }

    /// Write a hot block into L2 SSD (only called for blocks admitted by S3-FIFO / Ghost).
    pub fn write_block(&self, block_idx: u64, src: &[u8]) {
        debug_assert_eq!(src.len(), self.block_size);
        let slot = {
            let mut st = self.state.lock();
            if st.disabled {
                return;
            }
            if let Some(&existing) = st.map.get(&block_idx) {
                existing
            } else if let Some(free) = st.free_slots.pop() {
                st.map.insert(block_idx, free);
                st.fifo.push_back((free, block_idx));
                free
            } else if st.next_slot < st.max_slots {
                let s = st.next_slot;
                st.next_slot += 1;
                st.map.insert(block_idx, s);
                st.fifo.push_back((s, block_idx));
                s
            } else {
                // Evict oldest FIFO entry
                let mut reused = None;
                while let Some((old_slot, old_bidx)) = st.fifo.pop_front() {
                    if st.map.get(&old_bidx) == Some(&old_slot) {
                        st.map.remove(&old_bidx);
                        st.map.insert(block_idx, old_slot);
                        st.fifo.push_back((old_slot, block_idx));
                        reused = Some(old_slot);
                        break;
                    }
                }
                match reused {
                    Some(s) => s,
                    None => return,
                }
            }
        };

        let offset = (slot as u64) * (self.block_size as u64);
        let mut f = self.data_file.lock();
        if f.seek(SeekFrom::Start(offset)).is_err() || f.write_all(src).is_err() {
            drop(f);
            self.invalidate(block_idx);
            self.disable_on_io_error("L2 write_block failed");
        }
    }

    pub fn invalidate(&self, block_idx: u64) {
        let mut st = self.state.lock();
        if let Some(slot) = st.map.remove(&block_idx) {
            st.free_slots.push(slot);
        }
    }

    pub fn invalidate_range(&self, first_block: u64, last_block: u64) {
        if first_block > last_block {
            return;
        }
        let mut st = self.state.lock();
        if (last_block - first_block) as usize > st.map.len() {
            let mut freed = Vec::new();
            st.map.retain(|&b, &mut slot| {
                if b >= first_block && b <= last_block {
                    freed.push(slot);
                    false
                } else {
                    true
                }
            });
            st.free_slots.extend(freed);
        } else {
            for b in first_block..=last_block {
                if let Some(slot) = st.map.remove(&b) {
                    st.free_slots.push(slot);
                }
            }
        }
    }

    pub fn entry_count(&self) -> usize {
        self.state.lock().map.len()
    }

    /// Gracefully flush data container and atomically commit CLEAN ledger on shutdown.
    pub fn commit_clean(&self, smart_lba_written: Option<u64>) -> Result<()> {
        let st = self.state.lock();
        if st.disabled {
            return Ok(());
        }
        {
            let f = self.data_file.lock();
            f.sync_all()?;
        }

        let mut buf = Vec::with_capacity(64 + st.map.len() * 12);
        buf.extend_from_slice(LEDGER_MAGIC);
        buf.extend_from_slice(&LEDGER_VERSION.to_le_bytes());
        buf.extend_from_slice(&FLAG_CLEAN.to_le_bytes());
        buf.extend_from_slice(&(self.block_size as u32).to_le_bytes());
        buf.extend_from_slice(&self.disk_identity_hash.to_le_bytes());
        buf.extend_from_slice(&st.container_id.to_le_bytes());
        buf.extend_from_slice(&st.next_slot.to_le_bytes());
        buf.extend_from_slice(&(st.map.len() as u32).to_le_bytes());
        let has_smart: u32 = if smart_lba_written.is_some() { 1 } else { 0 };
        buf.extend_from_slice(&has_smart.to_le_bytes());
        buf.extend_from_slice(&smart_lba_written.unwrap_or(0).to_le_bytes());

        for (&bidx, &slot) in &st.map {
            buf.extend_from_slice(&bidx.to_le_bytes());
            buf.extend_from_slice(&slot.to_le_bytes());
        }

        let crc = crc32fast::hash(&buf);
        buf.extend_from_slice(&crc.to_le_bytes());

        let tmp_path = self.dir.join("ledger.bin.tmp");
        {
            let mut tf = File::create(&tmp_path)?;
            tf.write_all(&buf)?;
            tf.sync_all()?;
        }
        fs::rename(&tmp_path, &self.ledger_path)?;
        tracing::info!(entries = st.map.len(), "Committed CLEAN L2 ledger");
        Ok(())
    }

    /// Verify every L2 entry against the physical source disk and invalidate any mismatch.
    pub fn verify_against_source(&self, source: &dyn BlockDevice) -> Result<L2VerifyReport> {
        let entries: Vec<(u64, u32)> = {
            let st = self.state.lock();
            st.map.iter().map(|(&b, &s)| (b, s)).collect()
        };

        let mut l2_buf = vec![0u8; self.block_size];
        let mut src_buf = vec![0u8; self.block_size];
        let mut matched = 0usize;
        let mut mismatched = 0usize;

        for (bidx, slot) in &entries {
            let l2_off = (*slot as u64) * (self.block_size as u64);
            {
                let mut f = self.data_file.lock();
                f.seek(SeekFrom::Start(l2_off))?;
                f.read_exact(&mut l2_buf)?;
            }
            let src_off = (*bidx) * (self.block_size as u64);
            source.read_at(src_off, &mut src_buf)?;
            if l2_buf == src_buf {
                matched += 1;
            } else {
                self.invalidate(*bidx);
                mismatched += 1;
            }
        }

        Ok(L2VerifyReport {
            total_entries: entries.len(),
            matched,
            mismatched_invalidated: mismatched,
        })
    }

    fn write_ledger_header_dirty(&self) -> Result<()> {
        let st = self.state.lock();
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(LEDGER_MAGIC);
        buf.extend_from_slice(&LEDGER_VERSION.to_le_bytes());
        buf.extend_from_slice(&FLAG_DIRTY.to_le_bytes());
        buf.extend_from_slice(&(self.block_size as u32).to_le_bytes());
        buf.extend_from_slice(&self.disk_identity_hash.to_le_bytes());
        buf.extend_from_slice(&st.container_id.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());
        let crc = crc32fast::hash(&buf);
        buf.extend_from_slice(&crc.to_le_bytes());

        let mut f = File::create(&self.ledger_path)?;
        f.write_all(&buf)?;
        f.sync_all()?;
        Ok(())
    }

    fn try_load_ledger(
        path: &Path,
        expected_block_size: u32,
        expected_disk_hash: u64,
        source_was_offline: bool,
        current_smart_written: Option<u64>,
    ) -> std::result::Result<(u64, Vec<(u64, u32)>, u32), String> {
        let raw = fs::read(path).map_err(|e| format!("read ledger failed: {e}"))?;
        if raw.len() < 56 {
            return Err("ledger truncated".to_string());
        }
        let body = &raw[..raw.len() - 4];
        let stored_crc = u32::from_le_bytes(raw[raw.len() - 4..].try_into().unwrap());
        if crc32fast::hash(body) != stored_crc {
            return Err("ledger CRC32 mismatch".to_string());
        }
        if &body[0..4] != LEDGER_MAGIC {
            return Err("ledger magic mismatch".to_string());
        }
        let version = u32::from_le_bytes(body[4..8].try_into().unwrap());
        if version != LEDGER_VERSION {
            return Err(format!("unsupported ledger version {version}"));
        }
        let flags = u32::from_le_bytes(body[8..12].try_into().unwrap());
        if flags != FLAG_CLEAN {
            return Err("previous session did not shut down cleanly (DIRTY)".to_string());
        }
        let bs = u32::from_le_bytes(body[12..16].try_into().unwrap());
        if bs != expected_block_size {
            return Err(format!(
                "block size changed ({bs} != {expected_block_size})"
            ));
        }
        let disk_hash = u64::from_le_bytes(body[16..24].try_into().unwrap());
        if disk_hash != expected_disk_hash {
            return Err("source disk identity mismatch".to_string());
        }
        let container_id = u64::from_le_bytes(body[24..32].try_into().unwrap());
        let next_slot = u32::from_le_bytes(body[32..36].try_into().unwrap());
        let count = u32::from_le_bytes(body[36..40].try_into().unwrap()) as usize;
        let has_smart = u32::from_le_bytes(body[40..44].try_into().unwrap()) != 0;
        let saved_smart = u64::from_le_bytes(body[44..52].try_into().unwrap());

        if !source_was_offline {
            return Err("source disk was ONLINE before start (may have been modified externally)".to_string());
        }
        if has_smart {
            match current_smart_written {
                Some(now) if now == saved_smart => {}
                Some(now) => {
                    return Err(format!(
                        "SMART write counter changed ({saved_smart} -> {now})"
                    ));
                }
                None => {
                    return Err("SMART write counter unavailable to verify baseline".to_string());
                }
            }
        }

        let expected_len = count
            .checked_mul(12)
            .and_then(|n| n.checked_add(52))
            .ok_or_else(|| "ledger entry count overflow".to_string())?;
        if body.len() != expected_len {
            return Err("ledger entry length mismatch".to_string());
        }

        let mut entries = Vec::with_capacity(count);
        let mut cursor = 52;
        for _ in 0..count {
            let bidx = u64::from_le_bytes(body[cursor..cursor + 8].try_into().unwrap());
            let slot = u32::from_le_bytes(body[cursor + 8..cursor + 12].try_into().unwrap());
            entries.push((bidx, slot));
            cursor += 12;
        }
        Ok((container_id, entries, next_slot))
    }

    fn disable_on_io_error(&self, msg: &str) {
        let mut st = self.state.lock();
        if !st.disabled {
            tracing::error!("{msg}; disabling L2 for remainder of session");
            st.disabled = true;
        }
    }

    fn new_container_id() -> u64 {
        use std::time::{SystemTime, UNIX_EPOCH};
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1)
    }
}

pub fn hash_disk_identity(identity: &str) -> u64 {
    // Stable FNV-1a 64-bit hash
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in identity.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}
