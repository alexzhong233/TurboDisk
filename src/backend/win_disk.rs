// Copyright (c) 2026 zhongzhaorui
// SPDX-License-Identifier: MIT OR Apache-2.0

#![cfg(windows)]

use crate::backend::disk_info::{BusKind, DiskInfo};
use crate::backend::BlockDevice;
use crate::cache::aligned_buf::{align_down_u64, align_up, align_up_u64, AlignedBuf};
use crate::error::{Result, TurboError};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_IO_PENDING, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FlushFileBuffers, ReadFile, WriteFile, FILE_FLAG_NO_BUFFERING,
    FILE_FLAG_OVERLAPPED, FILE_FLAG_WRITE_THROUGH, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Ioctl::{
    DISK_ATTRIBUTE_OFFLINE, DISK_ATTRIBUTE_READ_ONLY, DISK_GEOMETRY_EX,
    GET_DISK_ATTRIBUTES, IOCTL_DISK_GET_DISK_ATTRIBUTES, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
    IOCTL_DISK_SET_DISK_ATTRIBUTES, IOCTL_DISK_UPDATE_PROPERTIES, IOCTL_STORAGE_QUERY_PROPERTY,
    SET_DISK_ATTRIBUTES, STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR,
    STORAGE_DEVICE_DESCRIPTOR, STORAGE_PROPERTY_QUERY, VOLUME_DISK_EXTENTS,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY_LOCAL_MACHINE, KEY_READ,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
use windows_sys::Win32::System::IO::{DeviceIoControl, GetOverlappedResult, OVERLAPPED};

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
// CTL_CODE('V' (0x56), 0, METHOD_BUFFERED (0), FILE_ANY_ACCESS (0))
const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x0056_0000;

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn open_probe_handle(path: &str, access: u32) -> io::Result<HANDLE> {
    let wpath = to_wide(path);
    let h = unsafe {
        CreateFileW(
            wpath.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(h)
    }
}

struct HandleGuard(HANDLE);
impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

fn volume_to_disk_numbers(drive_letter: char) -> Vec<u32> {
    let path = format!(r"\\.\{}:", drive_letter.to_ascii_uppercase());
    let Ok(h) = open_probe_handle(&path, 0) else {
        return Vec::new();
    };
    let _g = HandleGuard(h);

    let mut buf = vec![0u8; 4096];
    let mut returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
            null(),
            0,
            buf.as_mut_ptr() as *mut _,
            buf.len() as u32,
            &mut returned,
            null_mut(),
        )
    };
    if ok == 0 || (returned as usize) < size_of::<VOLUME_DISK_EXTENTS>() {
        return Vec::new();
    }

    let extents = unsafe { &*(buf.as_ptr() as *const VOLUME_DISK_EXTENTS) };
    let count = extents.NumberOfDiskExtents as usize;
    let mut out = Vec::with_capacity(count);
    let base_ptr = extents.Extents.as_ptr();
    for i in 0..count {
        let ext = unsafe { &*base_ptr.add(i) };
        out.push(ext.DiskNumber);
    }
    out
}

fn detect_system_disk_numbers() -> HashSet<u32> {
    let mut set = HashSet::new();
    let mut sys_dir = [0u16; 260];
    let len = unsafe { GetSystemDirectoryW(sys_dir.as_mut_ptr(), sys_dir.len() as u32) } as usize;
    if len >= 2 {
        let s = String::from_utf16_lossy(&sys_dir[..len]);
        if let Some(ch) = s.chars().next() {
            for d in volume_to_disk_numbers(ch) {
                set.insert(d);
            }
        }
    }
    set
}

fn detect_pagefile_disk_numbers() -> HashSet<u32> {
    let mut set = HashSet::new();
    let subkey = to_wide(r"SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management");
    let mut hkey = null_mut();
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            0,
            KEY_READ,
            &mut hkey,
        )
    };
    if rc != 0 {
        return set;
    }

    for val_name in ["ExistingPageFiles", "PagingFiles"] {
        let wname = to_wide(val_name);
        let mut buf = vec![0u16; 4096];
        let mut byte_len = (buf.len() * 2) as u32;
        let mut reg_type = 0u32;
        let qrc = unsafe {
            RegQueryValueExW(
                hkey,
                wname.as_ptr(),
                null_mut(),
                &mut reg_type,
                buf.as_mut_ptr() as *mut u8,
                &mut byte_len,
            )
        };
        if qrc == 0 && byte_len >= 4 {
            let slice = &buf[..(byte_len as usize / 2)];
            for entry in slice.split(|&c| c == 0) {
                if entry.is_empty() {
                    continue;
                }
                let s = String::from_utf16_lossy(entry);
                let trimmed = s.trim().trim_start_matches(r"\??\");
                let bytes = trimmed.as_bytes();
                if bytes.len() >= 2 && bytes[1] == b':' {
                    let ch = bytes[0] as char;
                    if ch.is_ascii_alphabetic() {
                        for d in volume_to_disk_numbers(ch) {
                            set.insert(d);
                        }
                    }
                }
            }
        }
    }

    unsafe {
        RegCloseKey(hkey);
    }
    set
}

fn map_bus_type(raw: u32) -> BusKind {
    match raw {
        11 => BusKind::Sata,
        10 => BusKind::Sas,
        17 => BusKind::Nvme,
        7 => BusKind::Usb,
        8 => BusKind::Raid,
        14 | 15 => BusKind::Virtual,
        _ => BusKind::Unknown,
    }
}

fn read_cstr_at(buf: &[u8], offset: u32) -> String {
    let off = offset as usize;
    if off == 0 || off >= buf.len() {
        return String::new();
    }
    let slice = &buf[off..];
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    String::from_utf8_lossy(&slice[..end]).trim().to_string()
}

/// Probe a single physical drive (`\\.\PhysicalDrive{n}`).
pub fn probe_physical_disk(disk_number: u32) -> Option<DiskInfo> {
    let path = format!(r"\\.\PhysicalDrive{disk_number}");
    let h = open_probe_handle(&path, GENERIC_READ)
        .or_else(|_| open_probe_handle(&path, 0))
        .ok()?;
    let _g = HandleGuard(h);

    // 1. Geometry (capacity + logical sector size)
    let mut geo_buf = vec![0u8; 256];
    let mut ret = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
            null(),
            0,
            geo_buf.as_mut_ptr() as *mut _,
            geo_buf.len() as u32,
            &mut ret,
            null_mut(),
        )
    };
    if ok == 0 || (ret as usize) < size_of::<DISK_GEOMETRY_EX>() {
        return None;
    }
    let geo = unsafe { &*(geo_buf.as_ptr() as *const DISK_GEOMETRY_EX) };
    let size_bytes = geo.DiskSize.max(0) as u64;
    let logical_sector_size = geo.Geometry.BytesPerSector.max(512);

    // 2. StorageDeviceProperty (model, serial, bus type)
    let mut model = String::new();
    let mut serial = String::new();
    let mut bus_kind = BusKind::Unknown;
    {
        let mut query: STORAGE_PROPERTY_QUERY = unsafe { zeroed() };
        query.PropertyId = 0; // StorageDeviceProperty
        query.QueryType = 0; // PropertyStandardQuery
        let mut out = vec![0u8; 4096];
        let mut out_len = 0u32;
        let qok = unsafe {
            DeviceIoControl(
                h,
                IOCTL_STORAGE_QUERY_PROPERTY,
                &query as *const _ as *const _,
                size_of::<STORAGE_PROPERTY_QUERY>() as u32,
                out.as_mut_ptr() as *mut _,
                out.len() as u32,
                &mut out_len,
                null_mut(),
            )
        };
        if qok != 0 && (out_len as usize) >= size_of::<STORAGE_DEVICE_DESCRIPTOR>() {
            let desc = unsafe { &*(out.as_ptr() as *const STORAGE_DEVICE_DESCRIPTOR) };
            let vendor = read_cstr_at(&out[..out_len as usize], desc.VendorIdOffset);
            let prod = read_cstr_at(&out[..out_len as usize], desc.ProductIdOffset);
            model = if vendor.is_empty() {
                prod
            } else {
                format!("{vendor} {prod}")
            };
            serial = read_cstr_at(&out[..out_len as usize], desc.SerialNumberOffset);
            bus_kind = map_bus_type(desc.BusType as u32);
        }
    }

    // 3. StorageAccessAlignmentProperty (physical sector size: 512n vs 512e vs 4Kn)
    let mut physical_sector_size = logical_sector_size;
    {
        let mut query: STORAGE_PROPERTY_QUERY = unsafe { zeroed() };
        query.PropertyId = 6; // StorageAccessAlignmentProperty
        query.QueryType = 0;
        let mut align_desc: STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR = unsafe { zeroed() };
        let mut out_len = 0u32;
        let aok = unsafe {
            DeviceIoControl(
                h,
                IOCTL_STORAGE_QUERY_PROPERTY,
                &query as *const _ as *const _,
                size_of::<STORAGE_PROPERTY_QUERY>() as u32,
                &mut align_desc as *mut _ as *mut _,
                size_of::<STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR>() as u32,
                &mut out_len,
                null_mut(),
            )
        };
        if aok != 0 && align_desc.BytesPerPhysicalSector >= logical_sector_size {
            physical_sector_size = align_desc.BytesPerPhysicalSector;
        }
    }

    // 4. Online / Read-Only attributes
    let mut is_online = true;
    let mut is_read_only = false;
    {
        let mut attrs: GET_DISK_ATTRIBUTES = unsafe { zeroed() };
        let mut out_len = 0u32;
        let dok = unsafe {
            DeviceIoControl(
                h,
                IOCTL_DISK_GET_DISK_ATTRIBUTES,
                null(),
                0,
                &mut attrs as *mut _ as *mut _,
                size_of::<GET_DISK_ATTRIBUTES>() as u32,
                &mut out_len,
                null_mut(),
            )
        };
        if dok != 0 {
            is_online = (attrs.Attributes & (DISK_ATTRIBUTE_OFFLINE as u64)) == 0;
            is_read_only = (attrs.Attributes & (DISK_ATTRIBUTE_READ_ONLY as u64)) != 0;
        }
    }

    let sys_disks = detect_system_disk_numbers();
    let page_disks = detect_pagefile_disk_numbers();

    Some(DiskInfo {
        disk_number,
        model: if model.is_empty() {
            format!("PhysicalDrive{disk_number}")
        } else {
            model
        },
        serial,
        size_bytes,
        logical_sector_size,
        physical_sector_size,
        bus_kind,
        is_online,
        is_read_only,
        is_system_or_boot: sys_disks.contains(&disk_number),
        has_pagefile: page_disks.contains(&disk_number),
        smart_lba_written: None,
    })
}

pub fn enumerate_physical_disks() -> Vec<DiskInfo> {
    let mut out = Vec::new();
    for n in 0..32u32 {
        if let Some(info) = probe_physical_disk(n) {
            out.push(info);
        }
    }
    out
}

/// Set a physical disk OFFLINE or ONLINE via `IOCTL_DISK_SET_DISK_ATTRIBUTES`.
pub fn set_disk_offline(disk_number: u32, offline: bool, persist: bool) -> Result<()> {
    let path = format!(r"\\.\PhysicalDrive{disk_number}");
    let h = open_probe_handle(&path, GENERIC_READ | GENERIC_WRITE)?;
    let _g = HandleGuard(h);

    let mut req: SET_DISK_ATTRIBUTES = unsafe { zeroed() };
    req.Version = size_of::<SET_DISK_ATTRIBUTES>() as u32;
    req.Persist = if persist { 1 } else { 0 };
    req.AttributesMask = DISK_ATTRIBUTE_OFFLINE as u64;
    req.Attributes = if offline {
        DISK_ATTRIBUTE_OFFLINE as u64
    } else {
        0
    };

    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_DISK_SET_DISK_ATTRIBUTES,
            &req as *const _ as *const _,
            size_of::<SET_DISK_ATTRIBUTES>() as u32,
            null_mut(),
            0,
            &mut returned,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(TurboError::Io(io::Error::last_os_error()));
    }

    unsafe {
        DeviceIoControl(
            h,
            IOCTL_DISK_UPDATE_PROPERTIES,
            null(),
            0,
            null_mut(),
            0,
            &mut returned,
            null_mut(),
        );
    }
    Ok(())
}

/// Exclusive, Direct I/O, Write-Through, Overlapped (concurrent) handle to a Windows physical disk.
pub struct WinPhysicalDisk {
    handle: HANDLE,
    info: DiskInfo,
    was_online_before_open: bool,
}

unsafe impl Send for WinPhysicalDisk {}
unsafe impl Sync for WinPhysicalDisk {}

impl WinPhysicalDisk {
    pub fn open_exclusive(disk_number: u32) -> Result<Self> {
        let info = probe_physical_disk(disk_number).ok_or_else(|| {
            TurboError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                format!("PhysicalDrive{disk_number} not found"),
            ))
        })?;

        if let Some(reason) = info.safety_block_reason() {
            return Err(TurboError::SafetyBlocked {
                disk_number,
                reason,
            });
        }

        let was_online = info.is_online;
        if was_online {
            tracing::info!(disk_number, "Setting physical disk offline before exclusive open");
            set_disk_offline(disk_number, true, true)?;
        }

        let path = format!(r"\\.\PhysicalDrive{disk_number}");
        let wpath = to_wide(&path);
        let h = unsafe {
            CreateFileW(
                wpath.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0, // Exclusive lock!
                null(),
                OPEN_EXISTING,
                FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH | FILE_FLAG_OVERLAPPED,
                null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            let err = io::Error::last_os_error();
            if was_online {
                let _ = set_disk_offline(disk_number, false, true);
            }
            return Err(TurboError::Io(err));
        }

        Ok(Self {
            handle: h,
            info,
            was_online_before_open: was_online,
        })
    }

    pub fn was_online_before_open(&self) -> bool {
        self.was_online_before_open
    }

    fn overlapped_read_aligned(&self, offset: u64, dst: &mut [u8]) -> Result<()> {
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        if event.is_null() {
            return Err(TurboError::Io(io::Error::last_os_error()));
        }
        let _ev = HandleGuard(event);

        let mut ov: OVERLAPPED = unsafe { zeroed() };
        ov.Anonymous.Anonymous.Offset = (offset & 0xFFFF_FFFF) as u32;
        ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
        ov.hEvent = event;

        let mut bytes_read = 0u32;
        let ok = unsafe {
            ReadFile(
                self.handle,
                dst.as_mut_ptr(),
                dst.len() as u32,
                &mut bytes_read,
                &mut ov,
            )
        };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                return Err(TurboError::Io(io::Error::from_raw_os_error(err as i32)));
            }
            unsafe {
                WaitForSingleObject(event, INFINITE);
            }
            let got = unsafe { GetOverlappedResult(self.handle, &ov, &mut bytes_read, 1) };
            if got == 0 {
                return Err(TurboError::Io(io::Error::last_os_error()));
            }
        }
        if (bytes_read as usize) != dst.len() {
            return Err(TurboError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("short read: got {bytes_read}, expected {}", dst.len()),
            )));
        }
        Ok(())
    }

    fn overlapped_write_aligned(&self, offset: u64, src: &[u8]) -> Result<()> {
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        if event.is_null() {
            return Err(TurboError::Io(io::Error::last_os_error()));
        }
        let _ev = HandleGuard(event);

        let mut ov: OVERLAPPED = unsafe { zeroed() };
        ov.Anonymous.Anonymous.Offset = (offset & 0xFFFF_FFFF) as u32;
        ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
        ov.hEvent = event;

        let mut bytes_written = 0u32;
        let ok = unsafe {
            WriteFile(
                self.handle,
                src.as_ptr(),
                src.len() as u32,
                &mut bytes_written,
                &mut ov,
            )
        };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                return Err(TurboError::Io(io::Error::from_raw_os_error(err as i32)));
            }
            unsafe {
                WaitForSingleObject(event, INFINITE);
            }
            let got = unsafe { GetOverlappedResult(self.handle, &ov, &mut bytes_written, 1) };
            if got == 0 {
                return Err(TurboError::Io(io::Error::last_os_error()));
            }
        }
        if (bytes_written as usize) != src.len() {
            return Err(TurboError::Io(io::Error::new(
                io::ErrorKind::WriteZero,
                format!("short write: wrote {bytes_written}, expected {}", src.len()),
            )));
        }
        Ok(())
    }
}

impl Drop for WinPhysicalDisk {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

impl BlockDevice for WinPhysicalDisk {
    fn info(&self) -> &DiskInfo {
        &self.info
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let sector = self.info.logical_sector_size as usize;
        let ptr_aligned = (buf.as_ptr() as usize) % sector == 0;
        let off_aligned = offset % (sector as u64) == 0;
        let len_aligned = buf.len() % sector == 0;

        if ptr_aligned && off_aligned && len_aligned {
            return self.overlapped_read_aligned(offset, buf);
        }

        // Transparent aligned bounce buffer for FILE_FLAG_NO_BUFFERING compatibility
        let aligned_start = align_down_u64(offset, sector as u64);
        let aligned_end = align_up_u64(offset + buf.len() as u64, sector as u64);
        let aligned_len = (aligned_end - aligned_start) as usize;
        let mut tmp = AlignedBuf::new_zeroed(align_up(aligned_len, sector), sector);
        self.overlapped_read_aligned(aligned_start, &mut tmp.as_mut_slice()[..aligned_len])?;

        let head = (offset - aligned_start) as usize;
        buf.copy_from_slice(&tmp.as_slice()[head..head + buf.len()]);
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let sector = self.info.logical_sector_size as usize;
        let ptr_aligned = (buf.as_ptr() as usize) % sector == 0;
        let off_aligned = offset % (sector as u64) == 0;
        let len_aligned = buf.len() % sector == 0;

        if ptr_aligned && off_aligned && len_aligned {
            return self.overlapped_write_aligned(offset, buf);
        }

        // Read-Modify-Write for unaligned sector boundaries
        let aligned_start = align_down_u64(offset, sector as u64);
        let aligned_end = align_up_u64(offset + buf.len() as u64, sector as u64);
        let aligned_len = (aligned_end - aligned_start) as usize;
        let mut tmp = AlignedBuf::new_zeroed(align_up(aligned_len, sector), sector);

        if !off_aligned || !len_aligned {
            self.overlapped_read_aligned(aligned_start, &mut tmp.as_mut_slice()[..aligned_len])?;
        }
        let head = (offset - aligned_start) as usize;
        tmp.as_mut_slice()[head..head + buf.len()].copy_from_slice(buf);
        self.overlapped_write_aligned(aligned_start, &tmp.as_slice()[..aligned_len])
    }

    fn flush(&self) -> Result<()> {
        let ok = unsafe { FlushFileBuffers(self.handle) };
        if ok == 0 {
            return Err(TurboError::Io(io::Error::last_os_error()));
        }
        Ok(())
    }
}
