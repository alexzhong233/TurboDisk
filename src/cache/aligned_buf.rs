// Copyright (c) 2026 zhongzhaorui
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::ptr::NonNull;

/// 4 KiB-aligned heap buffer required for Windows `FILE_FLAG_NO_BUFFERING` / Direct I/O
/// on both 512e and 4Kn physical disks.
pub struct AlignedBuf {
    ptr: NonNull<u8>,
    len: usize,
    align: usize,
}

unsafe impl Send for AlignedBuf {}
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    pub const DEFAULT_ALIGN: usize = 4096;

    pub fn new_zeroed(len: usize, align: usize) -> Self {
        let align = align.max(Self::DEFAULT_ALIGN).next_power_of_two();
        let alloc_len = len.max(align);
        let layout = Layout::from_size_align(alloc_len, align).expect("invalid aligned layout");
        // SAFETY: layout has non-zero size and power-of-two alignment.
        let raw = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(raw).expect("aligned allocation failed");
        Self {
            ptr,
            len: alloc_len,
            align,
        }
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: ptr is valid for `self.len` bytes for the lifetime of Self.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: exclusive mutable reference guarantees unique access.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        let layout = Layout::from_size_align(self.len, self.align).expect("valid layout");
        // SAFETY: allocated with the exact same layout.
        unsafe {
            dealloc(self.ptr.as_ptr(), layout);
        }
    }
}

/// Round `value` up to a multiple of `align` (must be power of two).
#[inline]
pub const fn align_up(value: usize, align: usize) -> usize {
    value.saturating_add(align - 1) & !(align - 1)
}

/// Round `value` down to a multiple of `align` (must be power of two).
#[inline]
pub const fn align_down_u64(value: u64, align: u64) -> u64 {
    value & !(align - 1)
}

/// Round `value` up to a multiple of `align` (must be power of two).
#[inline]
pub const fn align_up_u64(value: u64, align: u64) -> u64 {
    value.saturating_add(align - 1) & !(align - 1)
}
