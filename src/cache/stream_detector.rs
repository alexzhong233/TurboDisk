// Copyright (c) 2026 zhongzhaorui
// SPDX-License-Identifier: MIT OR Apache-2.0

use parking_lot::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoPattern {
    /// Random or small hot I/O — eligible for L1/L2 caching.
    Random,
    /// Sequential / bulk I/O (e.g., Steam game patching, archive extraction, file copy, AV scan).
    /// Must bypass cache insertion to prevent cache pollution and SSD write amplification.
    Sequential,
}

#[derive(Debug, Clone, Copy)]
struct StreamSlot {
    last_end: u64,
    contiguous_bytes: u64,
    last_tick: u64,
    is_write: bool,
    active: bool,
}

impl Default for StreamSlot {
    fn default() -> Self {
        Self {
            last_end: 0,
            contiguous_bytes: 0,
            last_tick: 0,
            is_write: false,
            active: false,
        }
    }
}

struct DetectorState {
    slots: Vec<StreamSlot>,
    tick: u64,
}

/// Multi-stream sequential I/O detector.
///
/// Unlike naive single-stream detectors (which break whenever Steam or a game updater
/// reads/writes multiple `.pak` files concurrently), this tracks `N` (default 32)
/// interleaved sequential streams simultaneously with configurable stride tolerance.
pub struct MultiStreamDetector {
    read_threshold: u64,
    write_threshold: u64,
    large_io_bypass: usize,
    stride_tolerance: u64,
    state: Mutex<DetectorState>,
}

impl MultiStreamDetector {
    pub fn new(
        num_slots: usize,
        read_threshold: u64,
        write_threshold: u64,
        large_io_bypass: usize,
        stride_tolerance: u64,
    ) -> Self {
        Self {
            read_threshold,
            write_threshold,
            large_io_bypass,
            stride_tolerance,
            state: Mutex::new(DetectorState {
                slots: vec![StreamSlot::default(); num_slots.max(4)],
                tick: 0,
            }),
        }
    }

    /// Classify an incoming I/O request and update active stream state.
    pub fn classify(&self, offset: u64, len: usize, is_write: bool) -> IoPattern {
        if len >= self.large_io_bypass {
            // Still record/update stream so subsequent smaller tail chunks stay classified as sequential.
            self.record_stream(offset, len as u64, is_write);
            return IoPattern::Sequential;
        }

        let contiguous = self.record_stream(offset, len as u64, is_write);
        let threshold = if is_write {
            self.write_threshold
        } else {
            self.read_threshold
        };

        if contiguous >= threshold {
            IoPattern::Sequential
        } else {
            IoPattern::Random
        }
    }

    fn record_stream(&self, offset: u64, len: u64, is_write: bool) -> u64 {
        let mut st = self.state.lock();
        st.tick = st.tick.wrapping_add(1);
        let now = st.tick;
        let end = offset.saturating_add(len);

        // 1. Look for a matching active stream (same direction, offset near last_end).
        let mut best_idx: Option<usize> = None;
        let mut best_gap = u64::MAX;

        for (i, s) in st.slots.iter().enumerate() {
            if !s.active || s.is_write != is_write {
                continue;
            }
            if offset >= s.last_end {
                let gap = offset - s.last_end;
                if gap <= self.stride_tolerance && gap < best_gap {
                    best_gap = gap;
                    best_idx = Some(i);
                }
            } else if end > s.last_end && s.last_end - offset <= self.stride_tolerance {
                // Slight overlap (e.g. re-read boundary) extending forward.
                best_gap = 0;
                best_idx = Some(i);
            }
        }

        if let Some(idx) = best_idx {
            let slot = &mut st.slots[idx];
            slot.last_end = end;
            slot.contiguous_bytes = slot.contiguous_bytes.saturating_add(len);
            slot.last_tick = now;
            return slot.contiguous_bytes;
        }

        // 2. No matching stream: pick an empty slot or evict the least-recently-used slot.
        let mut victim = 0;
        let mut oldest_tick = u64::MAX;
        for (i, s) in st.slots.iter().enumerate() {
            if !s.active {
                victim = i;
                break;
            }
            if s.last_tick < oldest_tick {
                oldest_tick = s.last_tick;
                victim = i;
            }
        }

        st.slots[victim] = StreamSlot {
            last_end: end,
            contiguous_bytes: len,
            last_tick: now,
            is_write,
            active: true,
        };
        len
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_interleaved_game_update_streams() {
        let det = MultiStreamDetector::new(16, 512 * 1024, 256 * 1024, 256 * 1024, 128 * 1024);

        // Simulate 4 concurrent game .pak files being read sequentially in 64 KiB chunks.
        let bases = [0u64, 100 << 20, 200 << 20, 300 << 20];
        let chunk = 64 * 1024usize;

        for step in 0..12u64 {
            for &base in &bases {
                let pat = det.classify(base + step * chunk as u64, chunk, false);
                if step >= 7 {
                    assert_eq!(pat, IoPattern::Sequential);
                }
            }
        }
    }

    #[test]
    fn keeps_random_hot_reads_as_random() {
        let det = MultiStreamDetector::new(16, 512 * 1024, 256 * 1024, 256 * 1024, 128 * 1024);
        let offsets = [
            10 << 20,
            900 << 20,
            42 << 20,
            512 << 20,
            7 << 20,
            300 << 20,
        ];
        for &off in &offsets {
            assert_eq!(det.classify(off, 64 * 1024, false), IoPattern::Random);
        }
    }

    #[test]
    fn large_single_io_immediately_bypasses() {
        let det = MultiStreamDetector::new(16, 512 * 1024, 256 * 1024, 256 * 1024, 128 * 1024);
        assert_eq!(det.classify(0, 512 * 1024, true), IoPattern::Sequential);
    }
}
