// Copyright (c) 2026 zhongzhaorui
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Exact ABI bindings for `cloudbase/wnbd` (`libwnbd.dll` + `wnbd.sys` Storport miniport driver).
//!
//! All struct sizes are statically verified at compile time against `wnbd.h` / `wnbd_ioctl.h`.
//! `libwnbd.dll` is loaded dynamically at runtime so `turbodisk.exe` has zero hard DLL
//! dependencies and can gracefully fall back to loopback iSCSI on older Windows versions.

#![cfg(windows)]
#![allow(non_camel_case_types, non_snake_case, dead_code)]

use crate::cache::CacheEngine;
use crate::error::{Result, TurboError};
use std::ffi::{c_char, c_int, c_void, OsStr};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::{Arc, RwLock};
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

pub const WNBD_MAX_NAME_LENGTH: usize = 256;
pub const WNBD_MAX_OWNER_LENGTH: usize = 16;
pub const WNBD_NAA_ID_LENGTH: usize = 16;
pub const WNBD_MAX_VERSION_STR_LENGTH: usize = 128;

pub const WNBD_REQ_TYPE_READ: i32 = 1;
pub const WNBD_REQ_TYPE_WRITE: i32 = 2;
pub const WNBD_REQ_TYPE_FLUSH: i32 = 3;
pub const WNBD_REQ_TYPE_UNMAP: i32 = 4;

// SCSI Sense Keys
const SCSI_SENSE_MEDIUM_ERROR: u8 = 0x03;
const SCSI_SENSE_ILLEGAL_REQUEST: u8 = 0x05;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WNBD_STATUS {
    pub ScsiStatus: u8,
    pub SenseKey: u8,
    pub ASC: u8,
    pub ASCQ: u8,
    pub Information: u64,
    pub ReservedCSI: u64,
    pub ReservedSKS: u32,
    pub BitFields: u32, // ReservedFRU:8 + InformationValid:1
}
const _: () = assert!(size_of::<WNBD_STATUS>() == 32);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct NBD_CONNECTION_PROPERTIES {
    pub Hostname: [c_char; WNBD_MAX_NAME_LENGTH],
    pub PortNumber: u32,
    pub ExportName: [c_char; WNBD_MAX_NAME_LENGTH],
    pub Flags: u32,
    pub Reserved: [u8; 32],
}
const _: () = assert!(size_of::<NBD_CONNECTION_PROPERTIES>() == 552);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WNBD_PROPERTIES {
    pub InstanceName: [c_char; WNBD_MAX_NAME_LENGTH],
    pub SerialNumber: [c_char; WNBD_MAX_NAME_LENGTH],
    pub Owner: [c_char; WNBD_MAX_OWNER_LENGTH],
    pub Flags: u32, // ReadOnly:1 | FlushSupported:1 | FUASupported:1 | UnmapSupported:1 ...
    pub BlockCount: u64,
    pub BlockSize: u32,
    pub MaxUnmapDescCount: u32,
    pub Pid: c_int,
    pub NbdProperties: NBD_CONNECTION_PROPERTIES,
    pub NaaIdentifier: [u8; WNBD_NAA_ID_LENGTH],
    pub Reserved: [u8; 240],
}
const _: () = assert!(size_of::<WNBD_PROPERTIES>() == 1368);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WNBD_REMOVE_OPTIONS {
    pub Flags: u32, // HardRemove:1 | HardRemoveFallback:1
    pub SoftRemoveTimeoutMs: u32,
    pub SoftRemoveRetryIntervalMs: u32,
    pub Reserved: [u8; 64],
}
const _: () = assert!(size_of::<WNBD_REMOVE_OPTIONS>() == 76);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WNBD_UNMAP_DESCRIPTOR {
    pub BlockAddress: u64,
    pub BlockCount: u32,
    pub Reserved: u32,
}
const _: () = assert!(size_of::<WNBD_UNMAP_DESCRIPTOR>() == 16);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WNBD_IO_RESPONSE {
    pub RequestHandle: u64,
    pub RequestType: i32,
    pub Status: WNBD_STATUS,
    pub Reserved: [u8; 32],
}
const _: () = assert!(size_of::<WNBD_IO_RESPONSE>() == 80);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WNBD_VERSION {
    pub Major: u32,
    pub Minor: u32,
    pub Patch: u32,
    pub Description: [c_char; WNBD_MAX_VERSION_STR_LENGTH],
    pub Reserved: [u8; 256],
}
const _: () = assert!(size_of::<WNBD_VERSION>() == 396);

pub type PWNBD_DISK = *mut c_void;

pub type ReadFunc = extern "C" fn(
    disk: PWNBD_DISK,
    request_handle: u64,
    buffer: *mut c_void,
    block_address: u64,
    block_count: u32,
    force_unit_access: u8,
);

pub type WriteFunc = extern "C" fn(
    disk: PWNBD_DISK,
    request_handle: u64,
    buffer: *mut c_void,
    block_address: u64,
    block_count: u32,
    force_unit_access: u8,
);

pub type FlushFunc = extern "C" fn(
    disk: PWNBD_DISK,
    request_handle: u64,
    block_address: u64,
    block_count: u32,
);

pub type UnmapFunc = extern "C" fn(
    disk: PWNBD_DISK,
    request_handle: u64,
    descriptors: *const WNBD_UNMAP_DESCRIPTOR,
    count: u32,
);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WNBD_INTERFACE {
    pub Read: Option<ReadFunc>,
    pub Write: Option<WriteFunc>,
    pub Flush: Option<FlushFunc>,
    pub Unmap: Option<UnmapFunc>,
    pub PersistResIn: *const c_void,
    pub PersistResOut: *const c_void,
    pub Reserved: [*const c_void; 13],
}
const _: () = assert!(size_of::<WNBD_INTERFACE>() == 152);

type FnWnbdCreate = unsafe extern "C" fn(
    *const WNBD_PROPERTIES,
    *const WNBD_INTERFACE,
    *mut c_void,
    *mut PWNBD_DISK,
) -> u32;
type FnWnbdStartDispatcher = unsafe extern "C" fn(PWNBD_DISK, u32) -> u32;
type FnWnbdStopDispatcher = unsafe extern "C" fn(PWNBD_DISK, *const WNBD_REMOVE_OPTIONS) -> u32;
type FnWnbdWaitDispatcher = unsafe extern "C" fn(PWNBD_DISK) -> u32;
type FnWnbdClose = unsafe extern "C" fn(PWNBD_DISK);
type FnWnbdSendResponse =
    unsafe extern "C" fn(PWNBD_DISK, *const WNBD_IO_RESPONSE, *mut c_void, u32) -> u32;
type FnWnbdPollDiskNumber =
    unsafe extern "C" fn(*const c_char, u8, u8, u32, u32, *mut u32) -> u32;
type FnWnbdGetUserContext = unsafe extern "C" fn(PWNBD_DISK, *mut *mut c_void) -> u32;
type FnWnbdGetDriverVersion = unsafe extern "C" fn(*mut WNBD_VERSION) -> u32;
type FnWnbdSetSense = unsafe extern "C" fn(*mut WNBD_STATUS, u8, u8);

pub struct WnbdLibrary {
    module: HMODULE,
    create: FnWnbdCreate,
    start_dispatcher: FnWnbdStartDispatcher,
    stop_dispatcher: FnWnbdStopDispatcher,
    wait_dispatcher: FnWnbdWaitDispatcher,
    close: FnWnbdClose,
    send_response: FnWnbdSendResponse,
    poll_disk_number: FnWnbdPollDiskNumber,
    get_user_context: FnWnbdGetUserContext,
    get_driver_version: FnWnbdGetDriverVersion,
    set_sense: FnWnbdSetSense,
}

unsafe impl Send for WnbdLibrary {}
unsafe impl Sync for WnbdLibrary {}

impl Drop for WnbdLibrary {
    fn drop(&mut self) {
        if !self.module.is_null() {
            unsafe {
                FreeLibrary(self.module);
            }
        }
    }
}

fn candidate_dll_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            paths.push(dir.join("libwnbd.dll"));
        }
    }
    if let Ok(pf) = std::env::var("ProgramFiles") {
        paths.push(PathBuf::from(pf).join("Ceph").join("bin").join("libwnbd.dll"));
    }
    paths
}

impl WnbdLibrary {
    pub fn load() -> Result<Arc<Self>> {
        let mut module: HMODULE = null_mut();
        for p in candidate_dll_paths() {
            let wide: Vec<u16> = OsStr::new(&p).encode_wide().chain(Some(0)).collect();
            let h = unsafe { LoadLibraryW(wide.as_ptr()) };
            if !h.is_null() {
                tracing::info!(path = %p.display(), "Loaded libwnbd.dll");
                module = h;
                break;
            }
        }
        if module.is_null() {
            return Err(TurboError::Wnbd(
                "libwnbd.dll not found. Run scripts\\install-wnbd.ps1 to install the signed WNBD driver."
                    .to_string(),
            ));
        }

        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                let cname = concat!($name, "\0");
                let p = unsafe { GetProcAddress(module, cname.as_ptr()) };
                match p {
                    Some(f) => unsafe { std::mem::transmute::<_, $ty>(f) },
                    None => {
                        unsafe { FreeLibrary(module) };
                        return Err(TurboError::Wnbd(format!("missing symbol {} in libwnbd.dll", $name)));
                    }
                }
            }};
        }

        Ok(Arc::new(Self {
            module,
            create: sym!("WnbdCreate", FnWnbdCreate),
            start_dispatcher: sym!("WnbdStartDispatcher", FnWnbdStartDispatcher),
            stop_dispatcher: sym!("WnbdStopDispatcher", FnWnbdStopDispatcher),
            wait_dispatcher: sym!("WnbdWaitDispatcher", FnWnbdWaitDispatcher),
            close: sym!("WnbdClose", FnWnbdClose),
            send_response: sym!("WnbdSendResponse", FnWnbdSendResponse),
            poll_disk_number: sym!("WnbdPollDiskNumber", FnWnbdPollDiskNumber),
            get_user_context: sym!("WnbdGetUserContext", FnWnbdGetUserContext),
            get_driver_version: sym!("WnbdGetDriverVersion", FnWnbdGetDriverVersion),
            set_sense: sym!("WnbdSetSense", FnWnbdSetSense),
        }))
    }

    pub fn driver_version(&self) -> Result<(u32, u32, u32)> {
        let mut ver: WNBD_VERSION = unsafe { zeroed() };
        let rc = unsafe { (self.get_driver_version)(&mut ver) };
        if rc != 0 {
            return Err(TurboError::Wnbd(format!(
                "WnbdGetDriverVersion failed with Win32 error {rc}"
            )));
        }
        Ok((ver.Major, ver.Minor, ver.Patch))
    }
}

struct CallbackContext {
    engine: Arc<CacheEngine>,
    lib: Arc<WnbdLibrary>,
    sector_size: u64,
}

static ACTIVE_LIB: RwLock<Option<Arc<WnbdLibrary>>> = RwLock::new(None);

fn active_lib() -> Option<Arc<WnbdLibrary>> {
    ACTIVE_LIB.read().ok().and_then(|g| g.clone())
}

unsafe fn get_ctx<'a>(disk: PWNBD_DISK, lib_hint: Option<&WnbdLibrary>) -> Option<&'a CallbackContext> {
    // We store Box<CallbackContext> raw pointer in WNBD_DISK->Context.
    // Prefer the exported WnbdGetUserContext when available.
    let mut ptr: *mut c_void = null_mut();
    if let Some(lib) = lib_hint {
        if (lib.get_user_context)(disk, &mut ptr) == 0 && !ptr.is_null() {
            return Some(&*(ptr as *const CallbackContext));
        }
    }
    // Documented fallback if WnbdGetUserContext is unavailable or fails:
    // WNBD_DISK's first two fields are `HANDLE Handle; PVOID Context;` on x64/x86.
    let slots = disk as *const *mut c_void;
    let ctx_ptr = *slots.add(1);
    if ctx_ptr.is_null() {
        None
    } else {
        Some(&*(ctx_ptr as *const CallbackContext))
    }
}

extern "C" fn wnbd_on_read(
    disk: PWNBD_DISK,
    request_handle: u64,
    buffer: *mut c_void,
    block_address: u64,
    block_count: u32,
    _fua: u8,
) {
    let lib = active_lib();
    let Some(ctx) = (unsafe { get_ctx(disk, lib.as_deref()) }) else {
        return;
    };
    let mut rsp: WNBD_IO_RESPONSE = unsafe { zeroed() };
    rsp.RequestHandle = request_handle;
    rsp.RequestType = WNBD_REQ_TYPE_READ;

    let Some(offset) = block_address.checked_mul(ctx.sector_size) else {
        unsafe {
            (ctx.lib.set_sense)(&mut rsp.Status, SCSI_SENSE_ILLEGAL_REQUEST, 0x21);
            (ctx.lib.send_response)(disk, &rsp, null_mut(), 0);
        }
        return;
    };
    let Some(len) = (block_count as usize).checked_mul(ctx.sector_size as usize) else {
        unsafe {
            (ctx.lib.set_sense)(&mut rsp.Status, SCSI_SENSE_ILLEGAL_REQUEST, 0x21);
            (ctx.lib.send_response)(disk, &rsp, null_mut(), 0);
        }
        return;
    };
    let Ok(len_u32) = u32::try_from(len) else {
        unsafe {
            (ctx.lib.set_sense)(&mut rsp.Status, SCSI_SENSE_ILLEGAL_REQUEST, 0x21);
            (ctx.lib.send_response)(disk, &rsp, null_mut(), 0);
        }
        return;
    };
    if len == 0 {
        unsafe {
            (ctx.lib.send_response)(disk, &rsp, null_mut(), 0);
        }
        return;
    }
    if buffer.is_null() {
        unsafe {
            (ctx.lib.set_sense)(&mut rsp.Status, SCSI_SENSE_ILLEGAL_REQUEST, 0x24);
            (ctx.lib.send_response)(disk, &rsp, null_mut(), 0);
        }
        return;
    }

    let slice = unsafe { std::slice::from_raw_parts_mut(buffer as *mut u8, len) };
    let send_len = match ctx.engine.read(offset, slice) {
        Ok(()) => len_u32,
        Err(e) => {
            tracing::error!(offset, len, error = %e, "WNBD read error");
            unsafe { (ctx.lib.set_sense)(&mut rsp.Status, SCSI_SENSE_MEDIUM_ERROR, 0x11) };
            0
        }
    };

    unsafe {
        (ctx.lib.send_response)(disk, &rsp, buffer, send_len);
    }
}

extern "C" fn wnbd_on_write(
    disk: PWNBD_DISK,
    request_handle: u64,
    buffer: *mut c_void,
    block_address: u64,
    block_count: u32,
    _fua: u8,
) {
    let lib = active_lib();
    let Some(ctx) = (unsafe { get_ctx(disk, lib.as_deref()) }) else {
        return;
    };
    let mut rsp: WNBD_IO_RESPONSE = unsafe { zeroed() };
    rsp.RequestHandle = request_handle;
    rsp.RequestType = WNBD_REQ_TYPE_WRITE;

    let Some(offset) = block_address.checked_mul(ctx.sector_size) else {
        unsafe {
            (ctx.lib.set_sense)(&mut rsp.Status, SCSI_SENSE_ILLEGAL_REQUEST, 0x21);
            (ctx.lib.send_response)(disk, &rsp, null_mut(), 0);
        }
        return;
    };
    let Some(len) = (block_count as usize).checked_mul(ctx.sector_size as usize) else {
        unsafe {
            (ctx.lib.set_sense)(&mut rsp.Status, SCSI_SENSE_ILLEGAL_REQUEST, 0x21);
            (ctx.lib.send_response)(disk, &rsp, null_mut(), 0);
        }
        return;
    };
    if len == 0 {
        unsafe {
            (ctx.lib.send_response)(disk, &rsp, null_mut(), 0);
        }
        return;
    }
    if buffer.is_null() {
        unsafe {
            (ctx.lib.set_sense)(&mut rsp.Status, SCSI_SENSE_ILLEGAL_REQUEST, 0x24);
            (ctx.lib.send_response)(disk, &rsp, null_mut(), 0);
        }
        return;
    }

    let slice = unsafe { std::slice::from_raw_parts(buffer as *const u8, len) };
    if let Err(e) = ctx.engine.write(offset, slice) {
        tracing::error!(offset, len, error = %e, "WNBD write error");
        unsafe { (ctx.lib.set_sense)(&mut rsp.Status, SCSI_SENSE_MEDIUM_ERROR, 0x0C) };
    }

    unsafe {
        (ctx.lib.send_response)(disk, &rsp, null_mut(), 0);
    }
}

extern "C" fn wnbd_on_flush(
    disk: PWNBD_DISK,
    request_handle: u64,
    _block_address: u64,
    _block_count: u32,
) {
    let lib = active_lib();
    let Some(ctx) = (unsafe { get_ctx(disk, lib.as_deref()) }) else {
        return;
    };
    let mut rsp: WNBD_IO_RESPONSE = unsafe { zeroed() };
    rsp.RequestHandle = request_handle;
    rsp.RequestType = WNBD_REQ_TYPE_FLUSH;

    if let Err(e) = ctx.engine.flush() {
        tracing::error!(error = %e, "WNBD flush error");
        unsafe { (ctx.lib.set_sense)(&mut rsp.Status, SCSI_SENSE_MEDIUM_ERROR, 0x0C) };
    }

    unsafe {
        (ctx.lib.send_response)(disk, &rsp, null_mut(), 0);
    }
}

extern "C" fn wnbd_on_unmap(
    disk: PWNBD_DISK,
    request_handle: u64,
    descriptors: *const WNBD_UNMAP_DESCRIPTOR,
    count: u32,
) {
    let lib = active_lib();
    let Some(ctx) = (unsafe { get_ctx(disk, lib.as_deref()) }) else {
        return;
    };
    let mut rsp: WNBD_IO_RESPONSE = unsafe { zeroed() };
    rsp.RequestHandle = request_handle;
    rsp.RequestType = WNBD_REQ_TYPE_UNMAP;

    if !descriptors.is_null() && count > 0 {
        let descs = unsafe { std::slice::from_raw_parts(descriptors, count as usize) };
        for d in descs {
            let off = d.BlockAddress.saturating_mul(ctx.sector_size);
            let len = (d.BlockCount as u64).saturating_mul(ctx.sector_size);
            if let Err(e) = ctx.engine.unmap(off, len) {
                tracing::error!(off, len, error = %e, "WNBD unmap error");
                unsafe { (ctx.lib.set_sense)(&mut rsp.Status, SCSI_SENSE_ILLEGAL_REQUEST, 0x20) };
                break;
            }
        }
    }

    unsafe {
        (ctx.lib.send_response)(disk, &rsp, null_mut(), 0);
    }
}

fn copy_cstr(dst: &mut [c_char], src: &str) {
    let bytes = src.as_bytes();
    let n = bytes.len().min(dst.len().saturating_sub(1));
    for i in 0..n {
        dst[i] = bytes[i] as c_char;
    }
    if !dst.is_empty() {
        dst[n] = 0;
    }
}

/// Active WNBD virtual block device session.
pub struct WnbdSession {
    lib: Arc<WnbdLibrary>,
    disk: PWNBD_DISK,
    ctx_raw: *mut CallbackContext,
    pub instance_name: String,
    pub virtual_disk_number: Option<u32>,
}

unsafe impl Send for WnbdSession {}

impl WnbdSession {
    pub fn start(
        engine: Arc<CacheEngine>,
        instance_name: String,
        dispatcher_threads: u32,
    ) -> Result<Self> {
        let lib = WnbdLibrary::load()?;
        let (maj, min, pat) = lib.driver_version()?;
        tracing::info!("Connected to WNBD driver v{maj}.{min}.{pat}");

        let info = engine.source().info();
        let sector_size = info.logical_sector_size;
        let block_count = info.sector_count();

        let mut props: WNBD_PROPERTIES = unsafe { zeroed() };
        copy_cstr(&mut props.InstanceName, &instance_name);
        let serial = if info.serial.is_empty() {
            instance_name.as_str()
        } else {
            info.serial.as_str()
        };
        copy_cstr(&mut props.SerialNumber, serial);
        copy_cstr(&mut props.Owner, "TurboDisk");
        // Flags: FlushSupported (bit 1) | FUASupported (bit 2) | UnmapSupported (bit 3)
        props.Flags = (1 << 1) | (1 << 2) | (1 << 3);
        props.BlockCount = block_count;
        props.BlockSize = sector_size;
        props.MaxUnmapDescCount = 64;
        props.Pid = std::process::id() as c_int;

        let iface = WNBD_INTERFACE {
            Read: Some(wnbd_on_read),
            Write: Some(wnbd_on_write),
            Flush: Some(wnbd_on_flush),
            Unmap: Some(wnbd_on_unmap),
            PersistResIn: null(),
            PersistResOut: null(),
            Reserved: [null(); 13],
        };

        let ctx_box = Box::new(CallbackContext {
            engine: Arc::clone(&engine),
            lib: Arc::clone(&lib),
            sector_size: sector_size as u64,
        });
        let ctx_raw = Box::into_raw(ctx_box);

        if let Ok(mut active) = ACTIVE_LIB.write() {
            *active = Some(Arc::clone(&lib));
        }

        let mut disk: PWNBD_DISK = null_mut();
        let rc = unsafe { (lib.create)(&props, &iface, ctx_raw as *mut c_void, &mut disk) };
        if rc != 0 || disk.is_null() {
            unsafe { drop(Box::from_raw(ctx_raw)) };
            if let Ok(mut active) = ACTIVE_LIB.write() {
                if matches!(active.as_ref(), Some(a) if Arc::ptr_eq(a, &lib)) {
                    *active = None;
                }
            }
            return Err(TurboError::Wnbd(format!(
                "WnbdCreate failed with Win32 error {rc}"
            )));
        }

        let start_rc = unsafe { (lib.start_dispatcher)(disk, dispatcher_threads) };
        if start_rc != 0 {
            let rm_opts: WNBD_REMOVE_OPTIONS = unsafe { zeroed() };
            unsafe {
                (lib.stop_dispatcher)(disk, &rm_opts);
                (lib.close)(disk);
                drop(Box::from_raw(ctx_raw));
            }
            if let Ok(mut active) = ACTIVE_LIB.write() {
                if matches!(active.as_ref(), Some(a) if Arc::ptr_eq(a, &lib)) {
                    *active = None;
                }
            }
            return Err(TurboError::Wnbd(format!(
                "WnbdStartDispatcher failed with Win32 error {start_rc}"
            )));
        }

        let cname = std::ffi::CString::new(instance_name.clone())
            .map_err(|e| TurboError::Wnbd(format!("invalid instance name: {e}")))?;
        let mut vdisk_num = 0u32;
        let poll_rc = unsafe {
            (lib.poll_disk_number)(cname.as_ptr(), 1, 0, 10_000, 200, &mut vdisk_num)
        };
        let virtual_disk_number = if poll_rc == 0 { Some(vdisk_num) } else { None };

        tracing::info!(
            instance = %instance_name,
            virtual_disk_number = ?virtual_disk_number,
            dispatcher_threads,
            sector_size,
            block_count,
            "WNBD accelerated virtual disk is ONLINE"
        );

        Ok(Self {
            lib,
            disk,
            ctx_raw,
            instance_name,
            virtual_disk_number,
        })
    }

    pub fn stop(mut self) -> Result<()> {
        self.stop_inner();
        Ok(())
    }

    fn stop_inner(&mut self) {
        if !self.disk.is_null() {
            let mut opts: WNBD_REMOVE_OPTIONS = unsafe { zeroed() };
            // HardRemoveFallback = 1 so graceful unmount won't hang forever on shutdown
            opts.Flags = 1 << 1;
            opts.SoftRemoveTimeoutMs = 15_000;
            opts.SoftRemoveRetryIntervalMs = 500;

            tracing::info!(instance = %self.instance_name, "Stopping WNBD dispatcher and removing virtual disk");
            unsafe {
                (self.lib.stop_dispatcher)(self.disk, &opts);
                (self.lib.wait_dispatcher)(self.disk);
                (self.lib.close)(self.disk);
            }
            self.disk = null_mut();
        }
        if !self.ctx_raw.is_null() {
            unsafe {
                drop(Box::from_raw(self.ctx_raw));
            }
            self.ctx_raw = null_mut();
        }
        if let Ok(mut active) = ACTIVE_LIB.write() {
            if matches!(active.as_ref(), Some(a) if Arc::ptr_eq(a, &self.lib)) {
                *active = None;
            }
        }
    }
}

impl Drop for WnbdSession {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

pub fn is_wnbd_available() -> bool {
    WnbdLibrary::load()
        .and_then(|lib| lib.driver_version())
        .is_ok()
}
