// Copyright (c) 2026 zhongzhaorui
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::backend::disk_info::DiskInfo;
use crate::cache::CacheEngine;
use crate::config::{CacheConfig, FrontendKind};
use crate::frontend::ActiveFrontend;
use eframe::egui;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct RunningSession {
    disk_number: u32,
    disk_model: String,
    has_l2: bool,
    frontend_summary: String,
    engine: Arc<CacheEngine>,
    frontend: Option<ActiveFrontend>,
    #[cfg(windows)]
    _phys: Arc<crate::backend::win_disk::WinPhysicalDisk>,
}

pub struct TurboDiskApp {
    disks: Vec<DiskInfo>,
    selected_disk: Option<u32>,
    wnbd_ready: bool,

    // Beginner-friendly settings
    l1_gib: usize,
    enable_l2: bool,
    l2_dir: Option<PathBuf>,
    l2_gib: usize,
    reset_l2_if_untrusted: bool,
    game_update_guard: bool,

    // Advanced settings (collapsed by default)
    block_kib: usize,
    frontend_kind: FrontendKind,
    dispatcher_threads: u32,

    // Runtime state
    session: Option<RunningSession>,
    status_banner: Option<(bool, String)>, // (is_error, message)
    logs: Vec<String>,
    last_repaint: Instant,
}

impl TurboDiskApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_cjk_fonts(&cc.egui_ctx);
        apply_clean_style(&cc.egui_ctx);

        let mut app = Self {
            disks: Vec::new(),
            selected_disk: None,
            wnbd_ready: detect_wnbd_ready(),
            l1_gib: 4,
            enable_l2: false,
            l2_dir: None,
            l2_gib: 64,
            reset_l2_if_untrusted: true,
            game_update_guard: true,
            block_kib: 64,
            frontend_kind: FrontendKind::Auto,
            dispatcher_threads: 16,
            session: None,
            status_banner: None,
            logs: Vec::new(),
            last_repaint: Instant::now(),
        };
        app.log("欢迎使用 TurboDisk 机械硬盘加速器（写直透安全模式）。");
        app.refresh_disks();
        app
    }

    fn log(&mut self, msg: impl Into<String>) {
        self.logs.push(msg.into());
        if self.logs.len() > 200 {
            self.logs.drain(0..50);
        }
    }

    fn refresh_disks(&mut self) {
        self.wnbd_ready = detect_wnbd_ready();
        #[cfg(windows)]
        {
            self.disks = crate::backend::win_disk::enumerate_physical_disks();
            if self.disks.is_empty() {
                self.status_banner = Some((
                    true,
                    "未扫描到物理硬盘，请确认已以“管理员身份”运行本程序。".to_string(),
                ));
            } else {
                // Auto-select the first eligible non-system disk if none selected
                if self.selected_disk.is_none() {
                    self.selected_disk = self
                        .disks
                        .iter()
                        .find(|d| d.safety_block_reason().is_none())
                        .map(|d| d.disk_number);
                }
            }
            self.log(format!("已刷新硬盘列表：共发现 {} 块物理硬盘。", self.disks.len()));
        }
        #[cfg(not(windows))]
        {
            use crate::backend::disk_info::BusKind;
            self.disks = vec![
                DiskInfo {
                    disk_number: 0,
                    model: "System NVMe SSD (Demo)".to_string(),
                    serial: "DEMO-SYS-0".to_string(),
                    size_bytes: 1000 * 1024 * 1024 * 1024,
                    logical_sector_size: 512,
                    physical_sector_size: 4096,
                    bus_kind: BusKind::Nvme,
                    is_online: true,
                    is_read_only: false,
                    is_system_or_boot: true,
                    has_pagefile: true,
                    smart_lba_written: None,
                },
                DiskInfo {
                    disk_number: 1,
                    model: "8TB Helium Enterprise HDD (Demo)".to_string(),
                    serial: "DEMO-HELIUM-8T".to_string(),
                    size_bytes: 8000 * 1024 * 1024 * 1024,
                    logical_sector_size: 4096,
                    physical_sector_size: 4096,
                    bus_kind: BusKind::Sata,
                    is_online: true,
                    is_read_only: false,
                    is_system_or_boot: false,
                    has_pagefile: false,
                    smart_lba_written: None,
                },
            ];
            if self.selected_disk.is_none() {
                self.selected_disk = Some(1);
            }
            self.log("当前处于非 Windows 预览模式（展示示例硬盘列表）。");
        }
    }

    fn build_config(&self) -> CacheConfig {
        CacheConfig {
            block_size: self.block_kib * 1024,
            l1_size_mib: self.l1_gib * 1024,
            l2_dir: if self.enable_l2 {
                self.l2_dir.clone()
            } else {
                None
            },
            l2_size_mib: self.l2_gib * 1024,
            seq_read_threshold_bytes: if self.game_update_guard {
                512 * 1024
            } else {
                u64::MAX / 2
            },
            seq_write_threshold_bytes: if self.game_update_guard {
                256 * 1024
            } else {
                u64::MAX / 2
            },
            large_io_bypass_bytes: if self.game_update_guard {
                256 * 1024
            } else {
                usize::MAX
            },
            frontend: self.frontend_kind,
            dispatcher_threads: self.dispatcher_threads,
            ..Default::default()
        }
    }

    fn start_acceleration(&mut self) {
        let Some(_disk_num) = self.selected_disk else {
            self.status_banner = Some((true, "请先在上方选择一块要加速的机械硬盘。".to_string()));
            return;
        };
        if self.enable_l2 && self.l2_dir.is_none() {
            self.status_banner = Some((
                true,
                "已开启 L2 固态缓存，请先点击“选择文件夹”指定固态硬盘上的缓存目录。".to_string(),
            ));
            return;
        }

        let cfg = self.build_config();
        if let Err(e) = cfg.validate() {
            self.status_banner = Some((true, format!("参数校验失败：{e}")));
            return;
        }

        #[cfg(windows)]
        {
            let disk_num = _disk_num;
            use crate::backend::win_disk::WinPhysicalDisk;
            use crate::backend::BlockDevice;
            use crate::cache::l2_store::{hash_disk_identity, L2Store};

            self.log(format!("正在接管 PhysicalDrive{disk_num} ..."));
            let phys = match WinPhysicalDisk::open_exclusive(disk_num) {
                Ok(p) => Arc::new(p),
                Err(e) => {
                    let msg = format!(
                        "无法独占打开硬盘 {disk_num}（请先关闭正在访问该盘的程序或文件夹）：{e}"
                    );
                    self.log(msg.clone());
                    self.status_banner = Some((true, msg));
                    return;
                }
            };

            let info = phys.info().clone();
            let was_online = phys.was_online_before_open();

            let l2 = if let Some(ref l2_dir) = cfg.l2_dir {
                match info.identity_string() {
                    None => {
                        let msg = "该硬盘无硬件序列号，为防止串盘已自动禁用 L2，仅开启 L1 内存加速。".to_string();
                        self.log(msg);
                        None
                    }
                    Some(identity) => {
                        let disk_hash = hash_disk_identity(&identity);
                        let sub_dir = l2_dir.join(format!("{disk_hash:016x}"));
                        match L2Store::open(
                            &sub_dir,
                            cfg.block_size,
                            cfg.l2_block_capacity() as u32,
                            disk_hash,
                            !was_online,
                            info.smart_lba_written,
                            self.reset_l2_if_untrusted,
                        ) {
                            Ok(store) => Some(store),
                            Err(e) => {
                                let msg = format!("打开 L2 固态缓存失败：{e}");
                                self.log(msg.clone());
                                self.status_banner = Some((true, msg));
                                drop(phys);
                                if was_online {
                                    let _ = crate::backend::win_disk::set_disk_offline(
                                        disk_num, false, true,
                                    );
                                }
                                return;
                            }
                        }
                    }
                }
            } else {
                None
            };

            let has_l2 = l2.is_some();
            let engine = match CacheEngine::new(phys.clone(), &cfg, l2) {
                Ok(e) => Arc::new(e),
                Err(e) => {
                    let msg = format!("初始化缓存引擎失败：{e}");
                    self.log(msg.clone());
                    self.status_banner = Some((true, msg));
                    return;
                }
            };

            let frontend = match ActiveFrontend::start(Arc::clone(&engine), &cfg, disk_num) {
                Ok(f) => f,
                Err(e) => {
                    let msg = format!("启动虚拟磁盘前端失败：{e}");
                    self.log(msg.clone());
                    self.status_banner = Some((true, msg));
                    let _ = engine.shutdown();
                    drop(engine);
                    drop(phys);
                    if !has_l2 && was_online {
                        let _ = crate::backend::win_disk::set_disk_offline(disk_num, false, true);
                    }
                    return;
                }
            };

            let summary = frontend.summary();
            self.log(format!(
                "✅ 加速已启动！硬盘 {}（{}）已通过 {} 重新挂载，原有盘符将自动出现。",
                info.disk_number, info.model, summary
            ));
            self.status_banner = Some((
                false,
                format!("加速运行中：{}（打开“此电脑”即可照常使用原盘符）", info.model),
            ));

            self.session = Some(RunningSession {
                disk_number: disk_num,
                disk_model: info.model,
                has_l2,
                frontend_summary: summary,
                engine,
                frontend: Some(frontend),
                _phys: phys,
            });
            self.refresh_disks();
        }

        #[cfg(not(windows))]
        {
            self.status_banner = Some((
                true,
                "当前为非 Windows 系统，仅提供界面预览。请在 Windows 电脑上运行 turbodisk.exe 启用真实加速。"
                    .to_string(),
            ));
        }
    }

    fn stop_acceleration(&mut self) {
        let Some(mut sess) = self.session.take() else {
            return;
        };
        self.log(format!("正在安全停止硬盘 {} 的加速...", sess.disk_number));

        if let Some(frontend) = sess.frontend.take() {
            if let Err(e) = frontend.stop() {
                self.log(format!("卸载虚拟盘警告：{e}"));
            }
        }
        if let Err(e) = sess.engine.shutdown() {
            self.log(format!("提交 L2 账本警告：{e}"));
        }

        let disk_num = sess.disk_number;
        let has_l2 = sess.has_l2;
        drop(sess);

        #[cfg(windows)]
        {
            if !has_l2 {
                let _ = crate::backend::win_disk::set_disk_offline(disk_num, false, true);
                self.log(format!("✅ 已停止加速，硬盘 {disk_num} 已自动恢复联机。"));
                self.status_banner = Some((
                    false,
                    format!("已安全停止加速，硬盘 {disk_num} 已归还给 Windows。"),
                ));
            } else {
                self.log(format!(
                    "✅ 已停止加速并安全保存 L2 缓存。硬盘 {disk_num} 保持脱机以保护缓存一致性；如需直接访问请点击该盘旁的“恢复联机”。"
                ));
                self.status_banner = Some((
                    false,
                    format!(
                        "已安全停止并保存 L2 缓存（下次开机可直接复用）。如需还原普通硬盘请点“恢复联机”。"
                    ),
                ));
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (disk_num, has_l2);
        }

        self.refresh_disks();
    }

    fn reonline_disk(&mut self, disk_num: u32) {
        #[cfg(windows)]
        {
            match crate::backend::win_disk::set_disk_offline(disk_num, false, true) {
                Ok(()) => {
                    self.log(format!("✅ 硬盘 {disk_num} 已恢复联机，盘符已归还给 Windows。"));
                    self.status_banner = Some((false, format!("硬盘 {disk_num} 已恢复联机。")));
                    self.refresh_disks();
                }
                Err(e) => {
                    let msg = format!("恢复联机失败：{e}");
                    self.log(msg.clone());
                    self.status_banner = Some((true, msg));
                }
            }
        }
        #[cfg(not(windows))]
        {
            self.log(format!("预览模式：恢复联机硬盘 {disk_num}"));
        }
    }
}

impl Drop for TurboDiskApp {
    fn drop(&mut self) {
        if self.session.is_some() {
            self.stop_acceleration();
        }
    }
}

impl eframe::App for TurboDiskApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.session.is_some() && self.last_repaint.elapsed() >= Duration::from_millis(500) {
            self.last_repaint = Instant::now();
            ctx.request_repaint_after(Duration::from_millis(500));
        }

        let is_running = self.session.is_some();

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                // Header
                ui.horizontal(|ui| {
                    ui.heading(
                        egui::RichText::new("TurboDisk 机械硬盘加速器")
                            .size(22.0)
                            .strong(),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                                .weak(),
                        );
                    });
                });
                ui.label(
                    egui::RichText::new(
                        "写直透断电安全 · S3-FIFO 内存/固态两级缓存 · 自动跳过游戏更新防污染",
                    )
                    .weak()
                    .size(13.0),
                );
                ui.add_space(8.0);

                // Driver readiness bar
                egui::Frame::group(ui.style())
                    .corner_radius(8.0)
                    .inner_margin(10.0)
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            if self.wnbd_ready {
                                ui.label(
                                    egui::RichText::new("✅ WNBD 高速驱动已就绪（极速内核直通模式）")
                                        .color(egui::Color32::from_rgb(80, 210, 120))
                                        .strong(),
                                );
                            } else {
                                ui.label(
                                    egui::RichText::new(
                                        "⚠ 未检测到 WNBD 高速驱动（Win10 1809+/Win11 强烈建议安装，也可直接用兼容模式）",
                                    )
                                    .color(egui::Color32::from_rgb(245, 190, 65)),
                                );
                                if ui.button("🌐 下载签名版 WNBD 驱动").clicked() {
                                    open_url("https://cloudbase.it/ceph-for-windows/");
                                    self.log("已打开 Cloudbase 官方签名版 WNBD 下载页，安装后重启本程序即可。");
                                }
                            }
                        });
                    });

                // Feedback banner
                if let Some((is_err, ref msg)) = self.status_banner {
                    ui.add_space(6.0);
                    let color = if is_err {
                        egui::Color32::from_rgb(235, 95, 95)
                    } else {
                        egui::Color32::from_rgb(80, 210, 120)
                    };
                    egui::Frame::group(ui.style())
                        .corner_radius(8.0)
                        .inner_margin(8.0)
                        .show(ui, |ui| {
                            ui.label(egui::RichText::new(msg).color(color).strong());
                        });
                }

                ui.add_space(10.0);

                // Step 1: Select HDD
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("第一步：选择你要加速的机械硬盘").size(16.0).strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(!is_running, egui::Button::new("🔄 刷新硬盘"))
                            .clicked()
                        {
                            self.refresh_disks();
                        }
                    });
                });
                ui.add_space(4.0);

                let mut reonline_req: Option<u32> = None;
                let disks_snapshot = self.disks.clone();
                egui::Frame::group(ui.style())
                    .corner_radius(8.0)
                    .inner_margin(8.0)
                    .show(ui, |ui| {
                        if disks_snapshot.is_empty() {
                            ui.label("暂无可用硬盘，请确认已以管理员身份运行并点击“刷新硬盘”。");
                        }
                        for d in &disks_snapshot {
                            let block_reason = d.safety_block_reason();
                            let eligible = block_reason.is_none();
                            let size_str = format_disk_size(d.size_bytes);
                            let state_str = if d.is_online { "联机" } else { "脱机" };

                            ui.horizontal(|ui| {
                                let selected = self.selected_disk == Some(d.disk_number);
                                let label = format!(
                                    "硬盘 {}  |  {}  |  {}  ({:?} · {} · {})",
                                    d.disk_number,
                                    d.model,
                                    size_str,
                                    d.bus_kind,
                                    d.sector_format_label(),
                                    state_str
                                );

                                let resp = ui.add_enabled(
                                    eligible && !is_running,
                                    egui::RadioButton::new(selected, label),
                                );
                                if resp.clicked() {
                                    self.selected_disk = Some(d.disk_number);
                                }

                                if let Some(reason) = block_reason {
                                    ui.label(
                                        egui::RichText::new(format!("🔒 已保护: {reason}"))
                                            .color(egui::Color32::from_rgb(200, 110, 110))
                                            .size(12.0),
                                    );
                                } else if !d.is_online && !is_running {
                                    if ui.small_button("恢复联机").clicked() {
                                        reonline_req = Some(d.disk_number);
                                    }
                                }
                            });
                        }
                    });
                if let Some(n) = reonline_req {
                    self.reonline_disk(n);
                }

                ui.add_space(10.0);

                // Step 2: Simple configuration
                ui.label(egui::RichText::new("第二步：加速配置（默认参数已针对 8T 氦气盘优化）").size(16.0).strong());
                ui.add_space(4.0);

                egui::Frame::group(ui.style())
                    .corner_radius(8.0)
                    .inner_margin(10.0)
                    .show(ui, |ui| {
                        ui.add_enabled_ui(!is_running, |ui| {
                            // L1 RAM
                            ui.horizontal(|ui| {
                                ui.label("内存加速 (L1):");
                                ui.add(egui::Slider::new(&mut self.l1_gib, 1..=16).suffix(" GB"));
                                ui.label(egui::RichText::new("推荐 2~8 GB，极速响应常读文件").weak().size(12.0));
                            });

                            ui.add_space(6.0);

                            // L2 SSD
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut self.enable_l2, "开启固态硬盘缓存 (L2，重启后保留热数据)");
                            });
                            if self.enable_l2 {
                                ui.indent("l2_opts", |ui| {
                                    ui.horizontal(|ui| {
                                        if ui.button("📁 选择 SSD 缓存文件夹").clicked() {
                                            if let Some(folder) =
                                                rfd::FileDialog::new().set_title("选择位于固态硬盘(SSD)上的缓存文件夹").pick_folder()
                                            {
                                                self.l2_dir = Some(folder);
                                            }
                                        }
                                        let path_text = self
                                            .l2_dir
                                            .as_ref()
                                            .map(|p| p.display().to_string())
                                            .unwrap_or_else(|| "未选择（务必选在 SSD 上，切勿选在被加速的机械盘上）".to_string());
                                        ui.label(egui::RichText::new(path_text).weak());
                                    });
                                    ui.horizontal(|ui| {
                                        ui.label("L2 缓存上限:");
                                        ui.add(egui::Slider::new(&mut self.l2_gib, 16..=256).suffix(" GB"));
                                    });
                                    ui.checkbox(
                                        &mut self.reset_l2_if_untrusted,
                                        "若上次异常断电或硬盘被外部修改，自动清空重建 L2（防脏数据）",
                                    );
                                });
                            }

                            ui.add_space(6.0);

                            // Game update protection
                            ui.checkbox(
                                &mut self.game_update_guard,
                                "🎮 游戏更新与大文件防污染保护（强烈建议保持开启）",
                            );
                            ui.label(
                                egui::RichText::new(
                                    "   自动识别 Steam / 游戏更新、解压和大文件拷贝，直接旁路走机械盘原生速度，不冲掉热游戏、不白白磨损 SSD。",
                                )
                                .weak()
                                .size(12.0),
                            );

                            ui.add_space(6.0);

                            // Advanced collapsible
                            egui::CollapsingHeader::new("高级设置（小白无需修改）")
                                .default_open(false)
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.label("缓存块大小:");
                                        for kb in [4usize, 16, 64, 128] {
                                            ui.selectable_value(
                                                &mut self.block_kib,
                                                kb,
                                                format!("{kb} KiB"),
                                            );
                                        }
                                    });
                                    ui.horizontal(|ui| {
                                        ui.label("驱动前端:");
                                        ui.selectable_value(
                                            &mut self.frontend_kind,
                                            FrontendKind::Auto,
                                            "自动（推荐）",
                                        );
                                        ui.selectable_value(
                                            &mut self.frontend_kind,
                                            FrontendKind::Wnbd,
                                            "强制 WNBD",
                                        );
                                        ui.selectable_value(
                                            &mut self.frontend_kind,
                                            FrontendKind::Iscsi,
                                            "兼容模式 (iSCSI)",
                                        );
                                    });
                                    ui.horizontal(|ui| {
                                        ui.label("并发线程数:");
                                        ui.add(egui::Slider::new(&mut self.dispatcher_threads, 4..=64));
                                    });
                                });
                        });
                    });

                ui.add_space(12.0);

                // Big Action Button
                ui.vertical_centered(|ui| {
                    if !is_running {
                        let btn = egui::Button::new(
                            egui::RichText::new("🚀 一键开始加速")
                                .size(18.0)
                                .strong()
                                .color(egui::Color32::WHITE),
                        )
                        .fill(egui::Color32::from_rgb(38, 155, 86))
                        .min_size(egui::vec2(260.0, 44.0));
                        if ui.add(btn).clicked() {
                            self.start_acceleration();
                        }
                    } else {
                        let btn = egui::Button::new(
                            egui::RichText::new("⏹ 停止加速（安全退出）")
                                .size(18.0)
                                .strong()
                                .color(egui::Color32::WHITE),
                        )
                        .fill(egui::Color32::from_rgb(205, 62, 62))
                        .min_size(egui::vec2(260.0, 44.0));
                        if ui.add(btn).clicked() {
                            self.stop_acceleration();
                        }
                    }
                });

                // Live Stats Dashboard when running
                if let Some(ref sess) = self.session {
                    ui.add_space(12.0);
                    let s = sess.engine.stats.snapshot();
                    let total_blk = s.l1_block_hits + s.l2_block_hits + s.block_misses;
                    let hit_ratio = if total_blk > 0 {
                        (s.l1_block_hits + s.l2_block_hits) as f32 / total_blk as f32
                    } else {
                        0.0
                    };

                    egui::Frame::group(ui.style())
                        .corner_radius(8.0)
                        .inner_margin(10.0)
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "📊 实时加速状态 — {} ({})",
                                    sess.disk_model, sess.frontend_summary
                                ))
                                .strong(),
                            );
                            ui.add_space(6.0);
                            ui.add(
                                egui::ProgressBar::new(hit_ratio)
                                    .text(format!("综合缓存命中率：{:.1}%", hit_ratio * 100.0)),
                            );
                            ui.add_space(6.0);
                            ui.columns(4, |cols| {
                                cols[0].label(format!("⚡ L1 内存命中\n{} 块", s.l1_block_hits));
                                cols[1].label(format!("💾 L2 固态命中\n{} 块", s.l2_block_hits));
                                cols[2].label(format!(
                                    "🛡 游戏更新已旁路\n读 {} / 写 {}",
                                    s.seq_read_bypasses, s.seq_write_bypasses
                                ));
                                cols[3].label(format!(
                                    "📦 缓存块占用\nL1 {} / L2 {}",
                                    sess.engine.l1_entries(),
                                    sess.engine.l2_entries()
                                ));
                            });
                        });
                }

                ui.add_space(10.0);

                // Collapsible Log panel
                egui::CollapsingHeader::new("运行日志")
                    .default_open(true)
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(110.0)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                for line in &self.logs {
                                    ui.label(egui::RichText::new(line).size(12.0).weak());
                                }
                            });
                    });
            });
        });
    }
}

pub fn run_gui() -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("TurboDisk — 机械硬盘加速器")
            .with_inner_size([720.0, 680.0])
            .with_min_inner_size([620.0, 540.0]),
        ..Default::default()
    };

    eframe::run_native(
        "TurboDisk",
        options,
        Box::new(|cc| Ok(Box::new(TurboDiskApp::new(cc)))),
    )
    .map_err(|e| anyhow::anyhow!("GUI error: {e}"))
}

fn detect_wnbd_ready() -> bool {
    #[cfg(windows)]
    {
        crate::frontend::wnbd_ffi::is_wnbd_available()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn format_disk_size(bytes: u64) -> String {
    let gib = (bytes as f64) / (1024.0 * 1024.0 * 1024.0);
    if gib >= 1024.0 {
        format!("{:.2} TiB", gib / 1024.0)
    } else {
        format!("{:.1} GiB", gib)
    }
}

fn open_url(url: &str) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

/// Load system CJK fonts (Microsoft YaHei on Windows, PingFang on macOS) so Chinese renders crisply.
fn install_cjk_fonts(ctx: &egui::Context) {
    let candidates: &[&str] = if cfg!(windows) {
        &[
            r"C:\Windows\Fonts\msyh.ttc",
            r"C:\Windows\Fonts\msyh.ttf",
            r"C:\Windows\Fonts\simhei.ttf",
            r"C:\Windows\Fonts\simsun.ttc",
        ]
    } else if cfg!(target_os = "macos") {
        &[
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/STHeiti Medium.ttc",
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
        ]
    } else {
        &[
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        ]
    };

    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert(
                "cjk_system".to_owned(),
                Arc::new(egui::FontData::from_owned(bytes)),
            );
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "cjk_system".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("cjk_system".to_owned());
            ctx.set_fonts(fonts);
            return;
        }
    }
}

fn apply_clean_style(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_corner_radius = egui::CornerRadius::same(10);
    ctx.set_visuals(visuals);
}
