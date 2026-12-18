# TurboDisk

用 **Rust** 编写的超轻量、高性能 Windows 机械硬盘（HDD）块级缓存加速器：采用 **WNBD（Storport 虚拟块设备）主前端 + 异步回环 iSCSI 自动回退前端**，内置 **S3-FIFO** 淘汰算法与 **多流顺序读写旁路**，专为大容量机械盘（如 8TB 企业级氦气盘）优化，彻底规避“游戏更新/大文件拷贝冲垮热缓存与写爆 SSD”的经典副作用。

> [!WARNING]
> 本项目仍处于早期迭代阶段。虽然写路径严格采用 **Write-Through（写直透）** 以保证断电不丢写入数据，但首次使用前仍建议先在非关键数据盘或做好备份的情况下验证。

## 核心特性

- **原生单文件、零 GC、极低延迟**：Rust 编译为独立 `turbodisk.exe`，无运行时依赖，支持多线程并发 I/O。
- **全 Windows 版本适配（双前端自动切换）**：
  - **Windows 10 1809+ / Windows 11 / Server 2019+**：优先使用 WHQL 签名的 [cloudbase/wnbd](https://github.com/cloudbase/wnbd) Storport 驱动，通过 `DeviceIoControl` 直连内核块层，完全绕过 TCP/IP 与 iSCSI 协议栈，原生支持高队列深度（最高 255 并发）、FUA、Flush 与 UNMAP。
  - **Windows 7 / 8 / 早期 Win10 或未安装 WNBD 驱动**：自动降级到内置**回环 iSCSI Target**（复用 Windows 原生 `MSiSCSI` 服务，支持 64-bit LBA `READ/WRITE(16)` 适配 >2TB 硬盘）。
- **全硬盘类型适配**：
  - 自动识别 **512n / 512e / 4Kn（企业级氦气盘）** 与 >2TB GPT 分区，按物理盘原始扇区大小透传；
  - 兼容 SATA / SAS / NVMe / USB / RAID；对无硬件序列号的设备自动禁用跨重启 L2 防串盘；
  - **安全硬拦**：禁止接管系统盘与含 `pagefile.sys` 的盘（防脱机导致蓝屏 `0x7A`）。
- **游戏更新 / 顺序读写免疫（解决 PrimoCache 痛点）**：
  - **32 槽位多流顺序 I/O 识别器**：即使 Steam / 游戏更新器同时读写多个 `.pak` 文件（交错顺序流），也能准确识别并**旁路缓存写入**，保住氦气盘原生 250+ MB/s 顺序带宽，且不浪费 SSD 寿命；
  - **顺序写仅作废不回填（Invalidate-Only）**：杜绝更新/下载几十 GB 游戏时把热缓存冲空；
  - **S3-FIFO 抗扫描**：一次性随机扫描数据会被隔离在 10% Small 队列，只有被二次命中的真正热块才晋升 Main 并写入 L2 SSD。
- **崩溃安全的 L2 SSD 持久化**：
  - 正常退出时落盘带 `CRC32` + 容器身份戳 + 源盘脱机状态 + SMART 写入基线的 `CLEAN` 账本；
  - 若异常断电或源盘被外部系统联机修改，下次启动会拒绝加载脏账本（可显式重建）。

## Windows 开箱即用指南

### 1. 获取可执行文件
- 直接在 GitHub Actions / Releases 下载最新编译好的 `TurboDisk-win-x64.zip` 解压即可（含 `turbodisk.exe` 和 `scripts/`）。
- 或在 Windows 本机安装 Rust 后执行：`cargo build --release`。

### 2. 安装签名版 WNBD 驱动（Win10 1809+ / Win11 强烈推荐）
右键以**管理员身份**打开 PowerShell，运行：
```powershell
.\scripts\install-wnbd.ps1
```
脚本会自动检测 Windows 版本，并引导安装 Cloudbase 官方微软签名版 WNBD 驱动（支持 Secure Boot，无需开启测试模式），装完后会自动把 `libwnbd.dll` 复制到 `turbodisk.exe` 同目录。

随后运行体检确认就绪：
```powershell
.\turbodisk.exe doctor
```

### 3. 查看物理盘并启动加速（以 8TB 氦气盘为例）
```powershell
# 1) 查看所有物理盘号、扇区格式 (512n/512e/4Kn) 与安全状态
.\turbodisk.exe list

# 2) 启动加速（假设 8T 盘是 Disk 1，用 4GB 内存做 L1，SSD 上的 C:\TurboDiskCache 做 64GB L2）
.\turbodisk.exe start `
  --disk 1 `
  --l1-mib 4096 `
  --l2-dir C:\TurboDiskCache `
  --l2-mib 65536 `
  --block-kib 64 `
  --frontend auto `
  --threads 16
```
> 也可以直接编辑 `scripts\start-8t-example.ps1` 中的 `$DiskNumber` 和 `$L2CacheDir` 后右键管理员运行。

### 4. 优雅停止与归还硬盘
- 在运行窗口按 **`Ctrl+C`** 即可优雅卸载虚拟盘并提交 `CLEAN` L2 账本。
- **仅使用 L1 时**：停止后会自动把物理盘重新联机还给 Windows。
- **启用 L2 时**：停止后物理盘会保持脱机（确保离线期间不被其他程序修改，从而跨重启安全复用 L2）。如需直接还给 Windows，运行：
  ```powershell
  .\turbodisk.exe online --disk 1
  ```

## 本地模拟压测（跨平台）

在 macOS / Linux / Windows 均可运行内置模拟器，验证随机热读加速与游戏更新顺序旁路效果：
```bash
cargo run --release -- bench-sim --seek-us 2000
```

## 常用命令行参数

| 命令 / 参数 | 说明 |
| :--- | :--- |
| `turbodisk list` | 列出本机物理盘、容量、扇区格式（`512n/512e/4Kn`）及是否可安全加速 |
| `turbodisk doctor` | 检测 WNBD 驱动状态与运行环境 |
| `turbodisk start --disk <N>` | 启动加速（支持 `--l1-mib`、`--l2-dir`、`--l2-mib`、`--block-kib`、`--seq-read-kib`、`--seq-write-kib`、`--frontend auto\|wnbd\|iscsi`、`--reset-l2-if-untrusted`） |
| `turbodisk online --disk <N>` | 将脱机的物理盘重新联机还给 Windows |
| `turbodisk bench-sim` | 运行跨平台模拟压测（含游戏更新防污染测试） |

## 许可证

MIT OR Apache-2.0（Copyright © 2026 zhongzhaorui）。
运行时动态加载的 `libwnbd.dll` / `wnbd.sys` 遵循上游 `cloudbase/wnbd` 的 LGPL-2.1 许可证。
