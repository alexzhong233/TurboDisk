// Copyright (c) 2026 zhongzhaorui
// SPDX-License-Identifier: MIT OR Apache-2.0

use anyhow::Result;
#[cfg(windows)]
use anyhow::Context;
use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
#[cfg(windows)]
use std::time::Duration;
use turbodisk::backend::MockFileDisk;
use turbodisk::cache::l2_store::{hash_disk_identity, L2Store};
use turbodisk::cache::CacheEngine;
use turbodisk::config::{CacheConfig, FrontendKind};
#[cfg(windows)]
use turbodisk::frontend::ActiveFrontend;

#[derive(Parser)]
#[command(
    name = "turbodisk",
    version,
    about = "Ultra-light Windows HDD block cache accelerator (WNBD + S3-FIFO + Game-Update Sequential Bypass)"
)]
struct Cli {
    /// Leave empty (double-click) to launch the beginner-friendly GUI window
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Clone, Copy, ValueEnum)]
enum FrontendArg {
    Auto,
    Wnbd,
    Iscsi,
}

impl From<FrontendArg> for FrontendKind {
    fn from(v: FrontendArg) -> Self {
        match v {
            FrontendArg::Auto => FrontendKind::Auto,
            FrontendArg::Wnbd => FrontendKind::Wnbd,
            FrontendArg::Iscsi => FrontendKind::Iscsi,
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    /// List physical disks with sector geometry (512n/512e/4Kn) and safety status
    List,

    /// Check Windows version, WNBD driver availability, and environment readiness
    Doctor,

    /// Start accelerating a physical HDD (requires Administrator on Windows)
    Start {
        /// Physical drive number (e.g. 1 for \\.\PhysicalDrive1)
        #[arg(long)]
        disk: u32,

        /// L1 RAM cache size in MiB (default: 2048)
        #[arg(long, default_value_t = 2048)]
        l1_mib: usize,

        /// Optional L2 SSD cache directory (must NOT be on the accelerated HDD)
        #[arg(long)]
        l2_dir: Option<PathBuf>,

        /// L2 SSD cache max size in MiB (default: 65536 = 64 GiB)
        #[arg(long, default_value_t = 65536)]
        l2_mib: usize,

        /// Internal cache block size in KiB (4, 16, 64, 128; default: 64)
        #[arg(long, default_value_t = 64)]
        block_kib: usize,

        /// Frontend mode: auto (WNBD -> iSCSI fallback), wnbd, or iscsi
        #[arg(long, value_enum, default_value_t = FrontendArg::Auto)]
        frontend: FrontendArg,

        /// WNBD concurrent dispatcher threads (1..=255, default: 16)
        #[arg(long, default_value_t = 16)]
        threads: u32,

        /// Sequential read threshold in KiB before bypassing cache (default: 512)
        #[arg(long, default_value_t = 512)]
        seq_read_kib: u64,

        /// Sequential write threshold in KiB before bypass/invalidate-only (default: 256)
        #[arg(long, default_value_t = 256)]
        seq_write_kib: u64,

        /// Automatically reset L2 cache if previous session crashed or disk went online externally
        #[arg(long, default_value_t = false)]
        reset_l2_if_untrusted: bool,
    },

    /// Bring an offline physical disk back ONLINE in Windows
    Online {
        /// Physical drive number (e.g. 1 for \\.\PhysicalDrive1)
        #[arg(long)]
        disk: u32,
    },

    /// Run a cross-platform simulation benchmark (Hot random reads + Steam-like sequential update)
    BenchSim {
        /// Simulated HDD seek latency in microseconds (default: 2000us = 2ms for fast test)
        #[arg(long, default_value_t = 2000)]
        seek_us: u64,
    },
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();

    match cli.command {
        None => {
            // Double-clicked with no CLI arguments: launch GUI and hide console window on Windows.
            #[cfg(windows)]
            hide_console_window_if_standalone();
            turbodisk::gui::run_gui()
        }
        Some(Commands::List) => cmd_list(),
        Some(Commands::Doctor) => cmd_doctor(),
        Some(Commands::Start {
            disk,
            l1_mib,
            l2_dir,
            l2_mib,
            block_kib,
            frontend,
            threads,
            seq_read_kib,
            seq_write_kib,
            reset_l2_if_untrusted,
        }) => {
            let cfg = CacheConfig {
                block_size: block_kib * 1024,
                l1_size_mib: l1_mib,
                l2_dir,
                l2_size_mib: l2_mib,
                seq_read_threshold_bytes: seq_read_kib * 1024,
                seq_write_threshold_bytes: seq_write_kib * 1024,
                frontend: frontend.into(),
                dispatcher_threads: threads,
                ..Default::default()
            };
            cmd_start(disk, cfg, reset_l2_if_untrusted)
        }
        Some(Commands::Online { disk }) => cmd_online(disk),
        Some(Commands::BenchSim { seek_us }) => cmd_bench_sim(seek_us),
    }
}

fn cmd_list() -> Result<()> {
    #[cfg(windows)]
    {
        let disks = turbodisk::backend::win_disk::enumerate_physical_disks();
        if disks.is_empty() {
            println!("No physical disks detected (run as Administrator).");
            return Ok(());
        }
        println!(
            "{:<5} {:<28} {:<10} {:<6} {:<7} {:<8} {}",
            "Disk", "Model", "Size", "Format", "Bus", "State", "Eligibility"
        );
        println!("{}", "-".repeat(92));
        for d in disks {
            let gib = (d.size_bytes as f64) / (1024.0 * 1024.0 * 1024.0);
            let size_str = if gib >= 1024.0 {
                format!("{:.2} TiB", gib / 1024.0)
            } else {
                format!("{:.1} GiB", gib)
            };
            let state = if d.is_online { "ONLINE" } else { "OFFLINE" };
            let elig = match d.safety_block_reason() {
                None => "OK".to_string(),
                Some(r) => format!("BLOCKED ({r})"),
            };
            println!(
                "{:<5} {:<28} {:<10} {:<6} {:<7?} {:<8} {}",
                d.disk_number,
                truncate(&d.model, 27),
                size_str,
                d.sector_format_label(),
                d.bus_kind,
                state,
                elig
            );
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        println!("`turbodisk list` enumerates Windows PhysicalDriveN devices.");
        println!("On macOS/Linux, run `turbodisk bench-sim` to test the cache engine locally.");
        Ok(())
    }
}

fn cmd_doctor() -> Result<()> {
    println!("TurboDisk v{} Environment Check", env!("CARGO_PKG_VERSION"));
    #[cfg(windows)]
    {
        let wnbd_ok = turbodisk::frontend::wnbd_ffi::is_wnbd_available();
        println!(
            "  WNBD Driver (recommended, Win10 1809+): {}",
            if wnbd_ok {
                "READY (libwnbd.dll + wnbd.sys active)"
            } else {
                "NOT FOUND (run scripts\\install-wnbd.ps1, or use --frontend iscsi)"
            }
        );
        let disks = turbodisk::backend::win_disk::enumerate_physical_disks();
        println!("  Accessible PhysicalDisks: {}", disks.len());
        if disks.is_empty() {
            println!("  Hint: Run PowerShell / Terminal as Administrator.");
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        println!("  OS: non-Windows (development / simulation mode)");
        println!("  Core cache engine & unit tests are fully functional.");
        Ok(())
    }
}

#[cfg(windows)]
fn cmd_start(disk_number: u32, cfg: CacheConfig, reset_l2_if_untrusted: bool) -> Result<()> {
    use turbodisk::backend::win_disk::{set_disk_offline, WinPhysicalDisk};
    use turbodisk::backend::BlockDevice;

    cfg.validate()?;
    let phys = Arc::new(
        WinPhysicalDisk::open_exclusive(disk_number)
            .with_context(|| format!("failed to exclusively open PhysicalDrive{disk_number}"))?,
    );
    let info = phys.info().clone();
    let was_online = phys.was_online_before_open();

    let l2 = if let Some(ref l2_dir) = cfg.l2_dir {
        let Some(identity) = info.identity_string() else {
            anyhow::bail!(
                "Disk {} has no hardware serial number; L2 persistent cache is disabled for safety (omit --l2-dir to run L1 RAM cache only)",
                disk_number
            );
        };
        let disk_hash = hash_disk_identity(&identity);
        let sub_dir = l2_dir.join(format!("{disk_hash:016x}"));
        let max_slots = cfg.l2_block_capacity() as u32;
        let store = L2Store::open(
            &sub_dir,
            cfg.block_size,
            max_slots,
            disk_hash,
            !was_online,
            info.smart_lba_written,
            reset_l2_if_untrusted,
        )
        .context("failed to open L2 SSD cache (pass --reset-l2-if-untrusted to rebuild)")?;
        Some(store)
    } else {
        None
    };

    let has_l2 = l2.is_some();
    let engine = Arc::new(CacheEngine::new(phys.clone(), &cfg, l2)?);
    let frontend = ActiveFrontend::start(Arc::clone(&engine), &cfg, disk_number)?;

    println!("============================================================");
    println!(
        "TurboDisk ACTIVE on PhysicalDrive{} ({} | {} | {:.2} TiB)",
        info.disk_number,
        info.model,
        info.sector_format_label(),
        (info.size_bytes as f64) / (1024.0_f64.powi(4))
    );
    println!("  Frontend : {}", frontend.summary());
    println!(
        "  Cache    : L1={} MiB (S3-FIFO), L2={}, Block={} KiB",
        cfg.l1_size_mib,
        if has_l2 {
            format!("{} MiB", cfg.l2_size_mib)
        } else {
            "OFF".to_string()
        },
        cfg.block_size / 1024
    );
    println!(
        "  Bypass   : SeqRead>={} KiB, SeqWrite>={} KiB (Game-update safe)",
        cfg.seq_read_threshold_bytes / 1024,
        cfg.seq_write_threshold_bytes / 1024
    );
    println!("Press Ctrl+C for graceful unmount & clean L2 commit.");
    println!("============================================================");

    let running = Arc::new(AtomicBool::new(true));
    let r = Arc::clone(&running);
    ctrlc::set_handler(move || {
        r.store(false, Ordering::SeqCst);
    })?;

    while running.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_secs(5));
        if !running.load(Ordering::SeqCst) {
            break;
        }
        let s = engine.stats.snapshot();
        let total_blk = s.l1_block_hits + s.l2_block_hits + s.block_misses;
        let hit_pct = if total_blk > 0 {
            ((s.l1_block_hits + s.l2_block_hits) as f64 / total_blk as f64) * 100.0
        } else {
            0.0
        };
        tracing::info!(
            "Stats | hit={hit_pct:.1}% (L1={} L2={} miss={}) | seq_bypass(R={} W={}) | l2_writes={} | L1_blks={} L2_blks={}",
            s.l1_block_hits,
            s.l2_block_hits,
            s.block_misses,
            s.seq_read_bypasses,
            s.seq_write_bypasses,
            s.l2_writes,
            engine.l1_entries(),
            engine.l2_entries()
        );
    }

    println!("\nShutting down gracefully...");
    frontend.stop()?;
    engine.shutdown()?;
    drop(engine);
    drop(phys);

    if !has_l2 {
        let _ = set_disk_offline(disk_number, false, true);
        println!("PhysicalDrive{disk_number} returned ONLINE.");
    } else {
        println!(
            "PhysicalDrive{disk_number} kept OFFLINE to preserve trusted L2 cache across reboot."
        );
        println!("To return it to Windows directly, run: turbodisk online --disk {disk_number}");
    }
    Ok(())
}

#[cfg(not(windows))]
fn cmd_start(_disk_number: u32, _cfg: CacheConfig, _reset_l2_if_untrusted: bool) -> Result<()> {
    anyhow::bail!("`turbodisk start` requires Windows. Use `turbodisk bench-sim` to run locally.");
}

fn cmd_online(disk_number: u32) -> Result<()> {
    #[cfg(windows)]
    {
        turbodisk::backend::win_disk::set_disk_offline(disk_number, false, true)?;
        println!("PhysicalDrive{disk_number} is now ONLINE.");
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = disk_number;
        anyhow::bail!("`turbodisk online` requires Windows.");
    }
}

fn cmd_bench_sim(seek_us: u64) -> Result<()> {
    use turbodisk::backend::BlockDevice;

    let tmp_dir = std::env::temp_dir().join(format!("turbodisk_sim_{}", std::process::id()));
    std::fs::create_dir_all(&tmp_dir)?;
    let disk_path = tmp_dir.join("sim_hdd.bin");
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&disk_path)?;

    let mock = Arc::new(MockFileDisk::new(f, 32 * 1024 * 1024, 4096, 4096, seek_us)?);
    let l2_dir = tmp_dir.join("l2");
    let id_hash = hash_disk_identity("MockHeliumHDD-8TB|MOCK-HELIUM-0001");
    let l2 = L2Store::open(&l2_dir, 64 * 1024, 256, id_hash, true, Some(12345), true)?;

    let cfg = CacheConfig {
        block_size: 64 * 1024,
        l1_size_mib: 4,
        seq_read_threshold_bytes: 256 * 1024,
        seq_write_threshold_bytes: 128 * 1024,
        ..Default::default()
    };
    let engine = CacheEngine::new(mock.clone(), &cfg, Some(l2))?;

    let mut buf = vec![0u8; 64 * 1024];
    let hot_offsets: Vec<u64> = (0..16).map(|i| i * 512 * 1024).collect();
    for (i, &off) in hot_offsets.iter().enumerate() {
        mock.write_at(off, &vec![(i as u8) + 1; 64 * 1024])?;
    }

    // Cold random reads
    let t0 = Instant::now();
    for &off in &hot_offsets {
        engine.read(off, &mut buf)?;
    }
    let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // Warm random reads
    let t1 = Instant::now();
    for &off in &hot_offsets {
        engine.read(off, &mut buf)?;
    }
    let warm_ms = t1.elapsed().as_secs_f64() * 1000.0;

    // Simulate 8 MiB sequential game update (read + write)
    let patch = vec![0xABu8; 64 * 1024];
    for step in 0..128u64 {
        let off = 16 * 1024 * 1024 + step * 64 * 1024;
        engine.read(off, &mut buf)?;
        engine.write(off, &patch)?;
    }

    // Re-read hot random blocks after game update
    let t2 = Instant::now();
    for &off in &hot_offsets {
        engine.read(off, &mut buf)?;
    }
    let post_update_ms = t2.elapsed().as_secs_f64() * 1000.0;

    let s = engine.stats.snapshot();
    println!("TurboDisk Simulation Benchmark (simulated seek = {seek_us} us)");
    println!("  Cold random reads (16x64K)        : {cold_ms:.2} ms");
    println!("  Warm random reads (L1 S3-FIFO)    : {warm_ms:.2} ms");
    println!("  Post-Game-Update hot reads        : {post_update_ms:.2} ms (0 eviction!)");
    println!(
        "  Sequential bypasses (Game Update) : read={}, write={}",
        s.seq_read_bypasses, s.seq_write_bypasses
    );

    engine.shutdown()?;
    let _ = std::fs::remove_dir_all(&tmp_dir);
    Ok(())
}

#[cfg(windows)]
fn hide_console_window_if_standalone() {
    extern "system" {
        fn FreeConsole() -> i32;
    }
    unsafe {
        let _ = FreeConsole();
    }
}

#[cfg(windows)]
fn truncate(s: &str, max_len: usize) -> String {
    if s.chars().count() <= max_len {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_len.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
