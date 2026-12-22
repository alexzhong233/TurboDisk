// Copyright (c) 2026 zhongzhaorui
// SPDX-License-Identifier: MIT OR Apache-2.0

pub mod aligned_buf;
pub mod l2_store;
pub mod s3fifo;
pub mod stream_detector;

use crate::backend::BlockDevice;
use crate::cache::l2_store::L2Store;
use crate::cache::s3fifo::S3FifoCache;
use crate::cache::stream_detector::{IoPattern, MultiStreamDetector};
use crate::config::CacheConfig;
use crate::error::{Result, TurboError};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const MAX_MERGED_READ_BYTES: usize = 1024 * 1024;

#[derive(Debug, Default)]
pub struct CacheStats {
    pub read_ops: AtomicU64,
    pub write_ops: AtomicU64,
    pub l1_block_hits: AtomicU64,
    pub l2_block_hits: AtomicU64,
    pub block_misses: AtomicU64,
    pub seq_read_bypasses: AtomicU64,
    pub seq_write_bypasses: AtomicU64,
    pub l2_writes: AtomicU64,
    pub read_bytes: AtomicU64,
    pub write_bytes: AtomicU64,
}

#[derive(Debug, Clone, Copy)]
pub struct CacheStatsSnapshot {
    pub read_ops: u64,
    pub write_ops: u64,
    pub l1_block_hits: u64,
    pub l2_block_hits: u64,
    pub block_misses: u64,
    pub seq_read_bypasses: u64,
    pub seq_write_bypasses: u64,
    pub l2_writes: u64,
    pub read_bytes: u64,
    pub write_bytes: u64,
}

impl CacheStats {
    pub fn snapshot(&self) -> CacheStatsSnapshot {
        CacheStatsSnapshot {
            read_ops: self.read_ops.load(Ordering::Relaxed),
            write_ops: self.write_ops.load(Ordering::Relaxed),
            l1_block_hits: self.l1_block_hits.load(Ordering::Relaxed),
            l2_block_hits: self.l2_block_hits.load(Ordering::Relaxed),
            block_misses: self.block_misses.load(Ordering::Relaxed),
            seq_read_bypasses: self.seq_read_bypasses.load(Ordering::Relaxed),
            seq_write_bypasses: self.seq_write_bypasses.load(Ordering::Relaxed),
            l2_writes: self.l2_writes.load(Ordering::Relaxed),
            read_bytes: self.read_bytes.load(Ordering::Relaxed),
            write_bytes: self.write_bytes.load(Ordering::Relaxed),
        }
    }
}

/// Core block-level cache engine.
///
/// Key guarantees:
/// 1. **Write-Through**: Every write hits the physical HDD directly before completing.
/// 2. **Game-Update / Sequential Immunity**: Multi-stream sequential reads & writes bypass
///    cache insertion so large Steam/game patches never evict hot blocks or thrash L2 SSDs.
/// 3. **S3-FIFO Admission**: Only blocks proven hot (re-accessed via Ghost or Small->Main)
///    are persisted to L2 SSD.
pub struct CacheEngine {
    source: Arc<dyn BlockDevice>,
    block_size: usize,
    disk_size: u64,
    l1: S3FifoCache,
    l2: Option<L2Store>,
    detector: MultiStreamDetector,
    pub stats: CacheStats,
}

impl CacheEngine {
    pub fn new(
        source: Arc<dyn BlockDevice>,
        config: &CacheConfig,
        l2: Option<L2Store>,
    ) -> Result<Self> {
        config.validate()?;
        let info = source.info();
        let disk_size = info.size_bytes;
        let block_size = config.block_size.max(info.physical_sector_size as usize);
        if !block_size.is_power_of_two() || block_size < 4096 || block_size > 1024 * 1024 {
            return Err(TurboError::InvalidConfig(format!(
                "effective block_size must be power of two in [4096, 1048576], got {block_size}"
            )));
        }

        let l1 = S3FifoCache::new(config.l1_block_capacity());
        let detector = MultiStreamDetector::new(
            config.seq_stream_slots,
            config.seq_read_threshold_bytes,
            config.seq_write_threshold_bytes,
            config.large_io_bypass_bytes,
            config.seq_stride_tolerance_bytes,
        );

        Ok(Self {
            source,
            block_size,
            disk_size,
            l1,
            l2,
            detector,
            stats: CacheStats::default(),
        })
    }

    pub fn source(&self) -> &Arc<dyn BlockDevice> {
        &self.source
    }

    pub fn block_size(&self) -> usize {
        self.block_size
    }

    pub fn l1_entries(&self) -> usize {
        self.l1.len()
    }

    pub fn l2_entries(&self) -> usize {
        self.l2.as_ref().map_or(0, |s| s.entry_count())
    }

    pub fn read(&self, offset: u64, dst: &mut [u8]) -> Result<()> {
        if dst.is_empty() {
            return Ok(());
        }
        let end = offset
            .checked_add(dst.len() as u64)
            .ok_or(TurboError::OutOfBounds {
                offset,
                len: dst.len(),
                disk_size: self.disk_size,
            })?;
        if end > self.disk_size {
            return Err(TurboError::OutOfBounds {
                offset,
                len: dst.len(),
                disk_size: self.disk_size,
            });
        }

        self.stats.read_ops.fetch_add(1, Ordering::Relaxed);
        self.stats
            .read_bytes
            .fetch_add(dst.len() as u64, Ordering::Relaxed);

        let pattern = self.detector.classify(offset, dst.len(), false);

        // Fast path for sequential streams (game patching, large file copies, hashing):
        // Serve directly from HDD without populating L1/L2, preserving native helium HDD throughput
        // and keeping hot L1/L2 blocks completely untouched.
        if pattern == IoPattern::Sequential {
            self.stats.seq_read_bypasses.fetch_add(1, Ordering::Relaxed);
            return self.source.read_at(offset, dst);
        }

        let bs = self.block_size as u64;
        let first_block = offset / bs;
        let last_block = (end - 1) / bs;
        let max_merged_blocks = (MAX_MERGED_READ_BYTES / self.block_size).max(1) as u64;

        let mut miss_start: Option<u64> = None;
        let mut miss_count: u64 = 0;

        for bidx in first_block..=last_block {
            // 1. Probe L1
            if let Some(block_data) = self.l1.get(bidx, true) {
                if let Some(ms) = miss_start.take() {
                    self.fetch_and_fill_run(ms, miss_count, offset, dst)?;
                    miss_count = 0;
                }
                self.stats.l1_block_hits.fetch_add(1, Ordering::Relaxed);
                copy_block_slice(&block_data, bidx, bs, offset, dst);
                continue;
            }

            // 2. Probe L2 (only for full-sized blocks within disk_size)
            let block_byte_start = bidx * bs;
            let is_full_block = block_byte_start + bs <= self.disk_size;
            if is_full_block {
                if let Some(l2) = &self.l2 {
                    let mut tmp = vec![0u8; self.block_size];
                    if l2.read_block(bidx, &mut tmp).is_some() {
                        if let Some(ms) = miss_start.take() {
                            self.fetch_and_fill_run(ms, miss_count, offset, dst)?;
                            miss_count = 0;
                        }
                        self.stats.l2_block_hits.fetch_add(1, Ordering::Relaxed);
                        let arc_data: Arc<[u8]> = Arc::from(tmp.into_boxed_slice());
                        copy_block_slice(&arc_data, bidx, bs, offset, dst);
                        // Promote L2 hit into L1 (do not re-write back to L2)
                        let _ = self.l1.insert(bidx, arc_data);
                        continue;
                    }
                }
            }

            // 3. Coalesce consecutive misses into a single large HDD read
            if miss_start.is_none() {
                miss_start = Some(bidx);
            }
            miss_count += 1;

            if miss_count >= max_merged_blocks {
                let ms = miss_start.take().unwrap();
                self.fetch_and_fill_run(ms, miss_count, offset, dst)?;
                miss_count = 0;
            }
        }

        if let Some(ms) = miss_start {
            self.fetch_and_fill_run(ms, miss_count, offset, dst)?;
        }

        Ok(())
    }

    fn fetch_and_fill_run(
        &self,
        start_block: u64,
        block_count: u64,
        req_offset: u64,
        dst: &mut [u8],
    ) -> Result<()> {
        let bs = self.block_size as u64;
        let run_byte_start = start_block * bs;
        let run_byte_end = (run_byte_start + block_count * bs).min(self.disk_size);
        let run_len = (run_byte_end - run_byte_start) as usize;

        let mut buf = vec![0u8; run_len];
        self.source.read_at(run_byte_start, &mut buf)?;
        self.stats
            .block_misses
            .fetch_add(block_count, Ordering::Relaxed);

        for i in 0..block_count {
            let bidx = start_block + i;
            let slice_start = (i * bs) as usize;
            let slice_end = (slice_start + self.block_size).min(run_len);
            let slice = &buf[slice_start..slice_end];

            copy_block_slice(slice, bidx, bs, req_offset, dst);

            // Only cache full-sized aligned blocks
            if slice.len() == self.block_size {
                let arc_data: Arc<[u8]> = Arc::from(slice.to_vec().into_boxed_slice());
                let (admitted_hot, promoted) = self.l1.insert(bidx, Arc::clone(&arc_data));
                if let Some(l2) = &self.l2 {
                    if admitted_hot {
                        l2.write_block(bidx, &arc_data);
                        self.stats.l2_writes.fetch_add(1, Ordering::Relaxed);
                    }
                    for (pbidx, pdata) in promoted {
                        l2.write_block(pbidx, &pdata);
                        self.stats.l2_writes.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }

        Ok(())
    }

    pub fn write(&self, offset: u64, src: &[u8]) -> Result<()> {
        if src.is_empty() {
            return Ok(());
        }
        let end = offset
            .checked_add(src.len() as u64)
            .ok_or(TurboError::OutOfBounds {
                offset,
                len: src.len(),
                disk_size: self.disk_size,
            })?;
        if end > self.disk_size {
            return Err(TurboError::OutOfBounds {
                offset,
                len: src.len(),
                disk_size: self.disk_size,
            });
        }

        self.stats.write_ops.fetch_add(1, Ordering::Relaxed);
        self.stats
            .write_bytes
            .fetch_add(src.len() as u64, Ordering::Relaxed);

        let bs = self.block_size as u64;
        let first_block = offset / bs;
        let last_block = (end - 1) / bs;

        // 1. Always write straight through to physical disk first (crash-safe).
        if let Err(e) = self.source.write_at(offset, src) {
            // Partial write may have occurred on hardware: invalidate entire range to stay coherent.
            self.l1.invalidate_range(first_block, last_block);
            if let Some(l2) = &self.l2 {
                l2.invalidate_range(first_block, last_block);
            }
            return Err(e);
        }

        let pattern = self.detector.classify(offset, src.len(), true);

        // 2. Sequential / bulk writes (game downloads, updates, extraction):
        //    Invalidate any stale cached blocks, NEVER write-allocate into L1/L2.
        if pattern == IoPattern::Sequential {
            self.stats
                .seq_write_bypasses
                .fetch_add(1, Ordering::Relaxed);
            self.l1.invalidate_range(first_block, last_block);
            if let Some(l2) = &self.l2 {
                l2.invalidate_range(first_block, last_block);
            }
            return Ok(());
        }

        // 3. Random writes: update fully overwritten blocks in L1 if already cached;
        //    invalidate partial edge blocks and invalidate L2 (zero extra SSD wear on writes).
        if let Some(l2) = &self.l2 {
            l2.invalidate_range(first_block, last_block);
        }

        for bidx in first_block..=last_block {
            let block_start = bidx * bs;
            let block_end = block_start + bs;
            if offset <= block_start && end >= block_end {
                let src_off = (block_start - offset) as usize;
                let data: Arc<[u8]> =
                    Arc::from(src[src_off..src_off + self.block_size].to_vec().into_boxed_slice());
                self.l1.update_if_present(bidx, data);
            } else {
                self.l1.invalidate(bidx);
            }
        }

        Ok(())
    }

    pub fn flush(&self) -> Result<()> {
        self.source.flush()
    }

    pub fn unmap(&self, offset: u64, len: u64) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let end = offset.saturating_add(len).min(self.disk_size);
        if end > offset {
            let bs = self.block_size as u64;
            let first_block = offset / bs;
            let last_block = (end - 1) / bs;
            self.l1.invalidate_range(first_block, last_block);
            if let Some(l2) = &self.l2 {
                l2.invalidate_range(first_block, last_block);
            }
        }
        self.source.unmap(offset, len)
    }

    /// Gracefully flush source disk and persist CLEAN L2 ledger with latest SMART write count.
    pub fn shutdown(&self) -> Result<()> {
        let _ = self.source.flush();
        if let Some(l2) = &self.l2 {
            let smart = self.source.query_smart_written();
            l2.commit_clean(smart)?;
        }
        Ok(())
    }
}

#[inline]
fn copy_block_slice(block_data: &[u8], bidx: u64, bs: u64, req_offset: u64, dst: &mut [u8]) {
    let block_start = bidx * bs;
    let block_end = block_start + (block_data.len() as u64);
    let req_end = req_offset + (dst.len() as u64);

    let copy_start = block_start.max(req_offset);
    let copy_end = block_end.min(req_end);
    if copy_start >= copy_end {
        return;
    }

    let len = (copy_end - copy_start) as usize;
    let src_off = (copy_start - block_start) as usize;
    let dst_off = (copy_start - req_offset) as usize;
    dst[dst_off..dst_off + len].copy_from_slice(&block_data[src_off..src_off + len]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::MockFileDisk;
    use crate::cache::l2_store::hash_disk_identity;
    use tempfile::tempdir;

    #[test]
    fn unaligned_read_write_coherence() {
        let dir = tempdir().unwrap();
        let disk_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(dir.path().join("mock_hdd.bin"))
            .unwrap();
        // 8 MiB mock disk, 4Kn sector size
        let mock = Arc::new(MockFileDisk::new(disk_file, 8 * 1024 * 1024, 4096, 4096, 0).unwrap());

        let cfg = CacheConfig {
            block_size: 64 * 1024,
            l1_size_mib: 2,
            ..Default::default()
        };
        let engine = CacheEngine::new(mock.clone(), &cfg, None).unwrap();

        // Write 512 bytes at MBR offset 0 and unaligned cross-block write at 65000..66000
        let mbr = vec![0xAAu8; 512];
        engine.write(0, &mbr).unwrap();
        let cross = vec![0x55u8; 1000];
        engine.write(65000, &cross).unwrap();

        let mut out1 = vec![0u8; 512];
        engine.read(0, &mut out1).unwrap();
        assert_eq!(out1, mbr);

        let mut out2 = vec![0u8; 1000];
        engine.read(65000, &mut out2).unwrap();
        assert_eq!(out2, cross);

        // Overwrite cross-block and verify no stale cache is served
        let cross2 = vec![0x77u8; 1000];
        engine.write(65000, &cross2).unwrap();
        engine.read(65000, &mut out2).unwrap();
        assert_eq!(out2, cross2);
    }

    #[test]
    fn game_update_sequential_io_does_not_pollute_hot_cache() {
        let dir = tempdir().unwrap();
        let disk_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(dir.path().join("mock_hdd.bin"))
            .unwrap();
        // 32 MiB mock disk
        let mock = Arc::new(MockFileDisk::new(disk_file, 32 * 1024 * 1024, 512, 4096, 0).unwrap());

        let l2_dir = dir.path().join("l2");
        let id_hash = hash_disk_identity("MockHeliumHDD-8TB|MOCK-HELIUM-0001");
        let l2 = L2Store::open(&l2_dir, 64 * 1024, 256, id_hash, true, Some(12345), true).unwrap();

        let cfg = CacheConfig {
            block_size: 64 * 1024,
            l1_size_mib: 2, // 32 blocks total
            seq_read_threshold_bytes: 256 * 1024,
            seq_write_threshold_bytes: 128 * 1024,
            large_io_bypass_bytes: 256 * 1024,
            ..Default::default()
        };
        let engine = CacheEngine::new(mock.clone(), &cfg, Some(l2)).unwrap();

        // 1. Seed 8 random hot blocks in [0..14 MiB] (disjoint from the 16..24 MiB game patch region)
        //    and read each 3 times so they promote into Main/L2.
        let hot_offsets: Vec<u64> = (0..8).map(|i| (i * 3 + 1) * 512 * 1024).collect();
        for (idx, &off) in hot_offsets.iter().enumerate() {
            let payload = vec![(idx as u8) + 1; 64 * 1024];
            mock.write_at(off, &payload).unwrap();
        }
        let mut buf = vec![0u8; 64 * 1024];
        for _ in 0..3 {
            for &off in &hot_offsets {
                engine.read(off, &mut buf).unwrap();
            }
        }
        let l2_writes_before_update = engine.stats.l2_writes.load(Ordering::Relaxed);

        // 2. Simulate a 16 MiB sequential Steam game update (sequential read + sequential write).
        let patch_chunk = vec![0xEEu8; 64 * 1024];
        for step in 0..128u64 {
            let off = 16 * 1024 * 1024 + step * 64 * 1024;
            engine.read(off, &mut buf).unwrap();
            engine.write(off, &patch_chunk).unwrap();
        }

        let snap = engine.stats.snapshot();
        assert!(
            snap.seq_read_bypasses > 100,
            "expected sequential reads to bypass cache, got {}",
            snap.seq_read_bypasses
        );
        assert!(
            snap.seq_write_bypasses > 100,
            "expected sequential writes to bypass cache, got {}",
            snap.seq_write_bypasses
        );
        // L2 SSD should not be flooded by the sequential game update!
        assert!(
            snap.l2_writes <= l2_writes_before_update + 16,
            "L2 SSD suffered write amplification during game update: before={l2_writes_before_update}, after={}",
            snap.l2_writes
        );

        // 3. Re-read hot blocks: must still be served from L1/L2 with 0 HDD misses!
        let misses_before = engine.stats.block_misses.load(Ordering::Relaxed);
        for (idx, &off) in hot_offsets.iter().enumerate() {
            engine.read(off, &mut buf).unwrap();
            assert!(buf.iter().all(|&b| b == (idx as u8) + 1));
        }
        let misses_after = engine.stats.block_misses.load(Ordering::Relaxed);
        assert_eq!(
            misses_before, misses_after,
            "hot blocks were evicted by game update!"
        );

        // 4. Clean shutdown persists L2 ledger, and reopening offline disk loads it cleanly.
        engine.shutdown().unwrap();
        let l2_reopened =
            L2Store::open(&l2_dir, 64 * 1024, 256, id_hash, true, Some(12345), false).unwrap();
        assert_eq!(l2_reopened.block_size(), 64 * 1024);

        // If disk was online externally (source_was_offline = false), ledger MUST be rejected!
        let err = L2Store::open(&l2_dir, 64 * 1024, 256, id_hash, false, Some(12345), false);
        assert!(err.is_err());
    }
}
