// Copyright (c) 2026 zhongzhaorui
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Built-in minimal loopback iSCSI Target (RFC 3720 / 7143) fallback frontend.
//!
//! Provides compatibility with Windows 7 / 8 / early Windows 10 or hosts where
//! the WNBD driver is not installed, using Windows' native `MSiSCSI` initiator.
//! Supports 64-bit LBA (`READ CAPACITY(16)`, `READ(16)`, `WRITE(16)`) for >2 TB drives (e.g. 8 TB HDDs).

use crate::cache::CacheEngine;
use crate::error::{Result, TurboError};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

const BHS_LEN: usize = 48;
const MAX_PDU_DATA_LEN: usize = 16 * 1024 * 1024;
const MAX_TRANSFER_BYTES: usize = 16 * 1024 * 1024;

// iSCSI Initiator opcodes (masked with 0x3F)
const OP_NOP_OUT: u8 = 0x00;
const OP_SCSI_CMD: u8 = 0x01;
const OP_LOGIN_REQ: u8 = 0x03;
const OP_TEXT_REQ: u8 = 0x04;
const OP_LOGOUT_REQ: u8 = 0x06;

// iSCSI Target opcodes
const OP_NOP_IN: u8 = 0x20;
const OP_SCSI_RSP: u8 = 0x21;
const OP_LOGIN_RSP: u8 = 0x23;
const OP_TEXT_RSP: u8 = 0x24;
const OP_SCSI_DATA_IN: u8 = 0x25;
const OP_LOGOUT_RSP: u8 = 0x26;

pub struct IscsiFallbackSession {
    stop_flag: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    pub port: u16,
    pub target_iqn: String,
}

impl IscsiFallbackSession {
    pub fn start(engine: Arc<CacheEngine>, port: u16, target_iqn: String) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .map_err(|e| TurboError::Iscsi(format!("bind 127.0.0.1:{port} failed: {e}")))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| TurboError::Iscsi(e.to_string()))?;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);
        let iqn_clone = target_iqn.clone();

        let handle = thread::Builder::new()
            .name(format!("turbodisk-iscsi-{port}"))
            .spawn(move || {
                tracing::info!(
                    port,
                    iqn = %iqn_clone,
                    "Loopback iSCSI fallback target listening on 127.0.0.1:{port}"
                );
                let mut conn_handles: Vec<JoinHandle<()>> = Vec::new();
                while !stop_clone.load(Ordering::Relaxed) {
                    conn_handles.retain(|h| !h.is_finished());
                    match listener.accept() {
                        Ok((stream, addr)) => {
                            let _ = stream.set_nodelay(true);
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                            let eng = Arc::clone(&engine);
                            let stop_c = Arc::clone(&stop_clone);
                            let iqn = iqn_clone.clone();
                            tracing::info!(%addr, "iSCSI initiator connected");
                            let h = thread::spawn(move || {
                                if let Err(e) = handle_connection(stream, eng, &iqn, port, stop_c) {
                                    tracing::debug!("iSCSI connection closed: {e}");
                                }
                            });
                            conn_handles.push(h);
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(25));
                        }
                        Err(e) => {
                            tracing::warn!("iSCSI accept error: {e}");
                            thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
                for h in conn_handles {
                    let _ = h.join();
                }
            })
            .map_err(|e| TurboError::Iscsi(e.to_string()))?;

        Ok(Self {
            stop_flag,
            handle: Some(handle),
            port,
            target_iqn,
        })
    }

    pub fn stop(mut self) -> Result<()> {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        Ok(())
    }
}

impl Drop for IscsiFallbackSession {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_pdu(stream: &mut TcpStream) -> std::io::Result<([u8; BHS_LEN], Vec<u8>)> {
    let mut bhs = [0u8; BHS_LEN];
    stream.read_exact(&mut bhs)?;
    let ahs_len = (bhs[4] as usize) * 4;
    let data_len = ((bhs[5] as usize) << 16) | ((bhs[6] as usize) << 8) | (bhs[7] as usize);
    if data_len > MAX_PDU_DATA_LEN {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("iSCSI PDU data length {data_len} exceeds limit {MAX_PDU_DATA_LEN}"),
        ));
    }
    let pad = (4 - (data_len % 4)) % 4;
    let total = ahs_len
        .checked_add(data_len)
        .and_then(|v| v.checked_add(pad))
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "iSCSI PDU length overflow")
        })?;
    let mut payload = vec![0u8; total];
    if total > 0 {
        stream.read_exact(&mut payload)?;
    }
    let data = payload[ahs_len..ahs_len + data_len].to_vec();
    Ok((bhs, data))
}

fn write_pdu(stream: &mut TcpStream, bhs: &mut [u8; BHS_LEN], data: &[u8]) -> std::io::Result<()> {
    let len = data.len();
    bhs[4] = 0;
    bhs[5] = ((len >> 16) & 0xFF) as u8;
    bhs[6] = ((len >> 8) & 0xFF) as u8;
    bhs[7] = (len & 0xFF) as u8;
    stream.write_all(bhs)?;
    if !data.is_empty() {
        stream.write_all(data)?;
        let pad = (4 - (len % 4)) % 4;
        if pad > 0 {
            let zeros = [0u8; 3];
            stream.write_all(&zeros[..pad])?;
        }
    }
    Ok(())
}

fn handle_connection(
    mut stream: TcpStream,
    engine: Arc<CacheEngine>,
    target_iqn: &str,
    port: u16,
    stop_flag: Arc<AtomicBool>,
) -> std::io::Result<()> {
    let mut stat_sn: u32 = 0;
    let mut exp_cmd_sn: u32 = 0;

    while !stop_flag.load(Ordering::Relaxed) {
        let (bhs, data) = match read_pdu(&mut stream) {
            Ok(v) => v,
            Err(ref e)
                if e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::WouldBlock =>
            {
                continue;
            }
            Err(e) => return Err(e),
        };
        let opcode = bhs[0] & 0x3F;
        let itt = u32::from_be_bytes(bhs[16..20].try_into().unwrap());
        let cmd_sn = u32::from_be_bytes(bhs[24..28].try_into().unwrap());
        // RFC 3720 serial number arithmetic (RFC 1982) for wrapping 32-bit CmdSN.
        if (cmd_sn.wrapping_sub(exp_cmd_sn) as i32) >= 0 {
            exp_cmd_sn = cmd_sn.wrapping_add(1);
        }

        match opcode {
            OP_LOGIN_REQ => {
                let csg = (bhs[1] >> 2) & 0x03;
                let nsg = bhs[1] & 0x03;
                let transit = (bhs[1] & 0x80) != 0;

                let mut rsp_text = Vec::new();
                if csg == 0 && transit {
                    rsp_text.extend_from_slice(b"AuthMethod=None\0");
                } else {
                    rsp_text.extend_from_slice(b"HeaderDigest=None\0DataDigest=None\0MaxRecvDataSegmentLength=262144\0InitialR2T=No\0ImmediateData=Yes\0FirstBurstLength=262144\0MaxBurstLength=1048576\0MaxConnections=1\0DataPDUInOrder=Yes\0DataSequenceInOrder=Yes\0ErrorRecoveryLevel=0\0");
                }

                let mut rbhs = [0u8; BHS_LEN];
                rbhs[0] = OP_LOGIN_RSP;
                rbhs[1] = (if transit { 0x80 } else { 0 }) | (csg << 2) | nsg;
                rbhs[8..14].copy_from_slice(&bhs[8..14]); // ISID
                rbhs[14..16].copy_from_slice(&1u16.to_be_bytes()); // TSIH
                rbhs[16..20].copy_from_slice(&itt.to_be_bytes());
                rbhs[24..28].copy_from_slice(&stat_sn.to_be_bytes());
                stat_sn = stat_sn.wrapping_add(1);
                rbhs[28..32].copy_from_slice(&exp_cmd_sn.to_be_bytes());
                rbhs[32..36].copy_from_slice(&exp_cmd_sn.wrapping_add(64).to_be_bytes());
                write_pdu(&mut stream, &mut rbhs, &rsp_text)?;
            }
            OP_TEXT_REQ => {
                let text_rsp = format!("TargetName={target_iqn}\0TargetAddress=127.0.0.1:{port},1\0");
                let mut rbhs = [0u8; BHS_LEN];
                rbhs[0] = OP_TEXT_RSP;
                rbhs[1] = 0x80; // Final
                rbhs[16..20].copy_from_slice(&itt.to_be_bytes());
                rbhs[20..24].copy_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
                rbhs[24..28].copy_from_slice(&stat_sn.to_be_bytes());
                stat_sn = stat_sn.wrapping_add(1);
                rbhs[28..32].copy_from_slice(&exp_cmd_sn.to_be_bytes());
                rbhs[32..36].copy_from_slice(&exp_cmd_sn.wrapping_add(64).to_be_bytes());
                write_pdu(&mut stream, &mut rbhs, text_rsp.as_bytes())?;
            }
            OP_NOP_OUT => {
                let mut rbhs = [0u8; BHS_LEN];
                rbhs[0] = OP_NOP_IN;
                rbhs[1] = 0x80;
                rbhs[16..20].copy_from_slice(&itt.to_be_bytes());
                rbhs[20..24].copy_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
                rbhs[24..28].copy_from_slice(&stat_sn.to_be_bytes());
                stat_sn = stat_sn.wrapping_add(1);
                rbhs[28..32].copy_from_slice(&exp_cmd_sn.to_be_bytes());
                rbhs[32..36].copy_from_slice(&exp_cmd_sn.wrapping_add(64).to_be_bytes());
                write_pdu(&mut stream, &mut rbhs, &data)?;
            }
            OP_LOGOUT_REQ => {
                let mut rbhs = [0u8; BHS_LEN];
                rbhs[0] = OP_LOGOUT_RSP;
                rbhs[1] = 0x80;
                rbhs[16..20].copy_from_slice(&itt.to_be_bytes());
                rbhs[24..28].copy_from_slice(&stat_sn.to_be_bytes());
                stat_sn = stat_sn.wrapping_add(1);
                rbhs[28..32].copy_from_slice(&exp_cmd_sn.to_be_bytes());
                rbhs[32..36].copy_from_slice(&exp_cmd_sn.wrapping_add(64).to_be_bytes());
                write_pdu(&mut stream, &mut rbhs, &[])?;
                break;
            }
            OP_SCSI_CMD => {
                let cdb = &bhs[32..48];
                let expected_len = u32::from_be_bytes(bhs[20..24].try_into().unwrap()) as usize;
                handle_scsi_cmd(
                    &mut stream,
                    &engine,
                    itt,
                    &mut stat_sn,
                    exp_cmd_sn,
                    cdb,
                    expected_len,
                    &data,
                )?;
            }
            _ => {
                tracing::debug!(opcode, "Ignoring unsupported iSCSI opcode");
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle_scsi_cmd(
    stream: &mut TcpStream,
    engine: &CacheEngine,
    itt: u32,
    stat_sn: &mut u32,
    exp_cmd_sn: u32,
    cdb: &[u8],
    expected_len: usize,
    imm_data: &[u8],
) -> std::io::Result<()> {
    let info = engine.source().info();
    let sector_size = info.logical_sector_size as u64;
    let total_sectors = info.sector_count();
    let scsi_op = cdb[0];

    match scsi_op {
        0x00 => {
            // TEST UNIT READY
            send_scsi_rsp(stream, itt, stat_sn, exp_cmd_sn, 0)?;
        }
        0x12 => {
            // INQUIRY
            let mut resp = vec![0u8; 36];
            resp[0] = 0x00; // Direct-access block device
            resp[2] = 0x05; // SPC-3
            resp[3] = 0x02;
            resp[4] = 31;
            resp[8..16].copy_from_slice(b"TURBODSK");
            resp[16..32].copy_from_slice(b"TurboDisk Cache ");
            resp[32..36].copy_from_slice(b"0100");
            let n = expected_len.min(resp.len());
            send_data_in_with_status(stream, itt, stat_sn, exp_cmd_sn, &resp[..n])?;
        }
        0xA0 => {
            // REPORT LUNS (1 LUN: LUN 0)
            let mut resp = vec![0u8; 16];
            resp[0..4].copy_from_slice(&8u32.to_be_bytes());
            let n = expected_len.min(resp.len());
            send_data_in_with_status(stream, itt, stat_sn, exp_cmd_sn, &resp[..n])?;
        }
        0x25 => {
            // READ CAPACITY (10)
            let last_lba = total_sectors.saturating_sub(1);
            let lba32 = if last_lba > u32::MAX as u64 {
                u32::MAX
            } else {
                last_lba as u32
            };
            let mut resp = [0u8; 8];
            resp[0..4].copy_from_slice(&lba32.to_be_bytes());
            resp[4..8].copy_from_slice(&(sector_size as u32).to_be_bytes());
            let n = expected_len.min(resp.len());
            send_data_in_with_status(stream, itt, stat_sn, exp_cmd_sn, &resp[..n])?;
        }
        0x9E if (cdb[1] & 0x1F) == 0x10 => {
            // READ CAPACITY (16) — required for >2TB (e.g. 8TB helium HDD)
            let last_lba = total_sectors.saturating_sub(1);
            let mut resp = [0u8; 32];
            resp[0..8].copy_from_slice(&last_lba.to_be_bytes());
            resp[8..12].copy_from_slice(&(sector_size as u32).to_be_bytes());
            let n = expected_len.min(resp.len());
            send_data_in_with_status(stream, itt, stat_sn, exp_cmd_sn, &resp[..n])?;
        }
        0x1A | 0x5A => {
            // MODE SENSE (6 / 10)
            let resp = [0x03u8, 0, 0, 0];
            let n = expected_len.min(resp.len());
            send_data_in_with_status(stream, itt, stat_sn, exp_cmd_sn, &resp[..n])?;
        }
        0x35 | 0x91 => {
            // SYNCHRONIZE CACHE (10 / 16)
            let status = if engine.flush().is_ok() { 0 } else { 0x02 };
            send_scsi_rsp(stream, itt, stat_sn, exp_cmd_sn, status)?;
        }
        0x28 | 0x88 => {
            // READ (10 / 16)
            let (lba, count) = if scsi_op == 0x28 {
                (
                    u32::from_be_bytes(cdb[2..6].try_into().unwrap()) as u64,
                    u16::from_be_bytes(cdb[7..9].try_into().unwrap()) as usize,
                )
            } else {
                (
                    u64::from_be_bytes(cdb[2..10].try_into().unwrap()),
                    u32::from_be_bytes(cdb[10..14].try_into().unwrap()) as usize,
                )
            };
            let Some(offset) = lba.checked_mul(sector_size) else {
                return send_scsi_rsp(stream, itt, stat_sn, exp_cmd_sn, 0x02);
            };
            let Some(byte_len) = count.checked_mul(sector_size as usize) else {
                return send_scsi_rsp(stream, itt, stat_sn, exp_cmd_sn, 0x02);
            };
            if byte_len > MAX_TRANSFER_BYTES {
                return send_scsi_rsp(stream, itt, stat_sn, exp_cmd_sn, 0x02);
            }
            let mut buf = vec![0u8; byte_len];
            match engine.read(offset, &mut buf) {
                Ok(()) => send_data_in_with_status(stream, itt, stat_sn, exp_cmd_sn, &buf)?,
                Err(_) => send_scsi_rsp(stream, itt, stat_sn, exp_cmd_sn, 0x02)?,
            }
        }
        0x2A | 0x8A => {
            // WRITE (10 / 16) — immediate / single-PDU path
            let (lba, count) = if scsi_op == 0x2A {
                (
                    u32::from_be_bytes(cdb[2..6].try_into().unwrap()) as u64,
                    u16::from_be_bytes(cdb[7..9].try_into().unwrap()) as usize,
                )
            } else {
                (
                    u64::from_be_bytes(cdb[2..10].try_into().unwrap()),
                    u32::from_be_bytes(cdb[10..14].try_into().unwrap()) as usize,
                )
            };
            let Some(offset) = lba.checked_mul(sector_size) else {
                return send_scsi_rsp(stream, itt, stat_sn, exp_cmd_sn, 0x02);
            };
            let Some(byte_len) = count.checked_mul(sector_size as usize) else {
                return send_scsi_rsp(stream, itt, stat_sn, exp_cmd_sn, 0x02);
            };
            // Refuse partial/non-immediate multi-PDU writes rather than silently returning GOOD
            // and truncating data until Data-Out/R2T assembly is implemented.
            if byte_len != imm_data.len() {
                tracing::warn!(
                    lba,
                    expected_bytes = byte_len,
                    imm_bytes = imm_data.len(),
                    "Rejecting incomplete/multi-PDU iSCSI WRITE to prevent silent data loss"
                );
                return send_scsi_rsp(stream, itt, stat_sn, exp_cmd_sn, 0x02);
            }
            let status = if engine.write(offset, imm_data).is_ok() {
                0
            } else {
                0x02
            };
            send_scsi_rsp(stream, itt, stat_sn, exp_cmd_sn, status)?;
        }
        _ => {
            send_scsi_rsp(stream, itt, stat_sn, exp_cmd_sn, 0x02)?;
        }
    }
    Ok(())
}

fn send_scsi_rsp(
    stream: &mut TcpStream,
    itt: u32,
    stat_sn: &mut u32,
    exp_cmd_sn: u32,
    scsi_status: u8,
) -> std::io::Result<()> {
    let mut rbhs = [0u8; BHS_LEN];
    rbhs[0] = OP_SCSI_RSP;
    rbhs[1] = 0x80;
    rbhs[3] = scsi_status;
    rbhs[16..20].copy_from_slice(&itt.to_be_bytes());
    rbhs[24..28].copy_from_slice(&stat_sn.to_be_bytes());
    *stat_sn = stat_sn.wrapping_add(1);
    rbhs[28..32].copy_from_slice(&exp_cmd_sn.to_be_bytes());
    rbhs[32..36].copy_from_slice(&exp_cmd_sn.wrapping_add(64).to_be_bytes());
    write_pdu(stream, &mut rbhs, &[])
}

fn send_data_in_with_status(
    stream: &mut TcpStream,
    itt: u32,
    stat_sn: &mut u32,
    exp_cmd_sn: u32,
    data: &[u8],
) -> std::io::Result<()> {
    let mut rbhs = [0u8; BHS_LEN];
    rbhs[0] = OP_SCSI_DATA_IN;
    rbhs[1] = 0x81; // Final + Status present (GOOD)
    rbhs[3] = 0x00; // SCSI GOOD
    rbhs[16..20].copy_from_slice(&itt.to_be_bytes());
    rbhs[20..24].copy_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
    rbhs[24..28].copy_from_slice(&stat_sn.to_be_bytes());
    *stat_sn = stat_sn.wrapping_add(1);
    rbhs[28..32].copy_from_slice(&exp_cmd_sn.to_be_bytes());
    rbhs[32..36].copy_from_slice(&exp_cmd_sn.wrapping_add(64).to_be_bytes());
    write_pdu(stream, &mut rbhs, data)
}
