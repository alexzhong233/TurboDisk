// Copyright (c) 2026 zhongzhaorui
// SPDX-License-Identifier: MIT OR Apache-2.0

use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueKind {
    Small,
    Main,
}

struct Entry {
    data: Arc<[u8]>,
    freq: u8,
    queue: QueueKind,
}

struct S3FifoInner {
    map: HashMap<u64, Entry>,
    small: VecDeque<u64>,
    main: VecDeque<u64>,
    ghost: VecDeque<u64>,
    ghost_set: HashMap<u64, ()>,
    small_cap: usize,
    main_cap: usize,
    ghost_cap: usize,
}

/// Thread-safe S3-FIFO block cache.
///
/// S3-FIFO naturally isolates one-hit wonders (such as game patch scans or antivirus passes)
/// inside the 10% Small queue so they never evict hot blocks from the 90% Main queue.
/// Moreover, `insert` returns whether the block is "hot" (admitted to Main via Ghost hit),
/// which acts as an admission filter for the L2 SSD cache to minimize SSD write amplification.
pub struct S3FifoCache {
    inner: Mutex<S3FifoInner>,
}

impl S3FifoCache {
    pub fn new(total_blocks: usize) -> Self {
        let total = total_blocks.max(16);
        let small_cap = (total / 10).max(2);
        let main_cap = (total - small_cap).max(4);
        let ghost_cap = main_cap;

        Self {
            inner: Mutex::new(S3FifoInner {
                map: HashMap::with_capacity(total),
                small: VecDeque::with_capacity(small_cap + 1),
                main: VecDeque::with_capacity(main_cap + 1),
                ghost: VecDeque::with_capacity(ghost_cap + 1),
                ghost_set: HashMap::with_capacity(ghost_cap),
                small_cap,
                main_cap,
                ghost_cap,
            }),
        }
    }

    /// Look up a cached block.
    /// When `bump_freq` is false (e.g. sequential stream read hit), we return the cached data
    /// without inflating its hotness.
    pub fn get(&self, block_idx: u64, bump_freq: bool) -> Option<Arc<[u8]>> {
        let mut inner = self.inner.lock();
        let entry = inner.map.get_mut(&block_idx)?;
        if bump_freq && entry.freq < 3 {
            entry.freq += 1;
        }
        Some(Arc::clone(&entry.data))
    }

    /// Insert a newly fetched block into L1.
    ///
    /// Returns `(admitted_hot, promoted_blocks)`:
    /// - `admitted_hot`: true if this block was in the Ghost queue (second access -> hot!).
    /// - `promoted_blocks`: any `(block_idx, data)` promoted from Small -> Main during eviction,
    ///   which are prime candidates to persist into L2 SSD.
    pub fn insert(&self, block_idx: u64, data: Arc<[u8]>) -> (bool, Vec<(u64, Arc<[u8]>)>) {
        let mut inner = self.inner.lock();
        let mut promoted = Vec::new();

        if let Some(existing) = inner.map.get_mut(&block_idx) {
            existing.data = data;
            if existing.freq < 3 {
                existing.freq += 1;
            }
            return (existing.queue == QueueKind::Main, promoted);
        }

        let in_ghost = inner.ghost_set.remove(&block_idx).is_some();
        if in_ghost {
            // Re-accessed after eviction: admit directly to Main!
            Self::evict_main_if_full(&mut inner);
            inner.map.insert(
                block_idx,
                Entry {
                    data,
                    freq: 0,
                    queue: QueueKind::Main,
                },
            );
            inner.main.push_back(block_idx);
            (true, promoted)
        } else {
            // First-time access: place into Small queue.
            Self::evict_small_if_full(&mut inner, &mut promoted);
            inner.map.insert(
                block_idx,
                Entry {
                    data,
                    freq: 0,
                    queue: QueueKind::Small,
                },
            );
            inner.small.push_back(block_idx);
            (false, promoted)
        }
    }

    /// Update an already-cached block in place (Write-Update for full-block random writes).
    /// Does NOT allocate a new slot if the block is not currently cached.
    pub fn update_if_present(&self, block_idx: u64, data: Arc<[u8]>) -> bool {
        let mut inner = self.inner.lock();
        if let Some(entry) = inner.map.get_mut(&block_idx) {
            entry.data = data;
            true
        } else {
            false
        }
    }

    /// Remove a block from L1 (and Ghost) so stale data can never be served.
    pub fn invalidate(&self, block_idx: u64) {
        let mut inner = self.inner.lock();
        inner.map.remove(&block_idx);
        inner.ghost_set.remove(&block_idx);
    }

    /// Invalidate an inclusive range of block indices `[first_block, last_block]`.
    pub fn invalidate_range(&self, first_block: u64, last_block: u64) {
        if first_block > last_block {
            return;
        }
        let mut inner = self.inner.lock();
        if (last_block - first_block) as usize > inner.map.len() {
            inner
                .map
                .retain(|&k, _| k < first_block || k > last_block);
            inner
                .ghost_set
                .retain(|&k, _| k < first_block || k > last_block);
        } else {
            for b in first_block..=last_block {
                inner.map.remove(&b);
                inner.ghost_set.remove(&b);
            }
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn evict_small_if_full(inner: &mut S3FifoInner, promoted: &mut Vec<(u64, Arc<[u8]>)>) {
        while inner.small.len() >= inner.small_cap {
            let Some(k) = inner.small.pop_front() else {
                break;
            };
            let Some(entry) = inner.map.get_mut(&k) else {
                continue; // already invalidated
            };
            if entry.queue != QueueKind::Small {
                continue;
            }
            if entry.freq > 0 {
                // Accessed while in Small -> promote to Main and mark eligible for L2!
                entry.freq = 0;
                entry.queue = QueueKind::Main;
                let data_clone = Arc::clone(&entry.data);
                Self::evict_main_if_full(inner);
                inner.main.push_back(k);
                promoted.push((k, data_clone));
            } else {
                // One-hit wonder -> evict from L1, record key in Ghost.
                inner.map.remove(&k);
                Self::push_ghost(inner, k);
            }
        }
    }

    fn evict_main_if_full(inner: &mut S3FifoInner) {
        while inner.main.len() >= inner.main_cap {
            let Some(k) = inner.main.pop_front() else {
                break;
            };
            let Some(entry) = inner.map.get_mut(&k) else {
                continue;
            };
            if entry.queue != QueueKind::Main {
                continue;
            }
            if entry.freq > 0 {
                entry.freq -= 1;
                inner.main.push_back(k);
            } else {
                inner.map.remove(&k);
                break;
            }
        }
    }

    fn push_ghost(inner: &mut S3FifoInner, key: u64) {
        if inner.ghost_set.contains_key(&key) {
            return;
        }
        while inner.ghost.len() >= inner.ghost_cap {
            if let Some(old) = inner.ghost.pop_front() {
                inner.ghost_set.remove(&old);
            }
        }
        inner.ghost.push_back(key);
        inner.ghost_set.insert(key, ());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_resistance_protects_hot_main_blocks() {
        let cache = S3FifoCache::new(100); // small=10, main=90
        let block = Arc::from(vec![1u8; 4096].into_boxed_slice());

        // Populate 20 hot blocks (access each twice so they promote to Main).
        for k in 0..20u64 {
            cache.insert(k, Arc::clone(&block));
            assert!(cache.get(k, true).is_some());
        }
        // Push 10 more to flush Small -> Main promotions.
        for k in 1000..1015u64 {
            cache.insert(k, Arc::clone(&block));
        }

        // Now simulate a massive 500-block sequential scan (one-hit wonders).
        for k in 10_000..10_500u64 {
            cache.insert(k, Arc::clone(&block));
        }

        // All 20 hot blocks must STILL survive in Main!
        let mut survived = 0;
        for k in 0..20u64 {
            if cache.get(k, false).is_some() {
                survived += 1;
            }
        }
        assert!(
            survived >= 18,
            "expected hot blocks to survive scan, only {survived}/20 survived"
        );
    }
}
