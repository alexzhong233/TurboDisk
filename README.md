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

## Windows 小白开箱即用指南（双击图形界面）

### 1. 下载解压
直接到本仓库右侧 **Releases** 下载 `TurboDisk-win-x64.zip` 解压到任意文件夹（内含单个 `turbodisk.exe` + 驱动安装脚本）。

### 2. 双击运行 `turbodisk.exe`
- 程序自带管理员提权清单，双击后在系统弹窗点「**是**」即可打开**中文图形界面**（无黑框）。
- 如果顶部提示「未检测到 WNBD 高速驱动」：
  - **Win10 1809+ / Win11（推荐）**：直接点界面里的「**下载签名版 WNBD 驱动**」（或运行 `scripts\install-wnbd.ps1`），装完重开程序即可获得最低延迟内核直通模式；
  - **老版本 Windows 或不想装驱动**：不用管，直接点启动，会自动使用内置兼容模式（回环 iSCSI）。

### 3. 三步完成加速（以 8TB 氦气盘为例）
1. **选硬盘**：在列表中勾选你的 8T 机械盘（系统盘和分页文件盘会自动锁死保护，防止误点）。
2. **调参数（也可直接用默认值）**：
   - **L1 内存加速**：默认开启 **4 GB**（无需 SSD 也能用纯内存极速加速热数据）；
   - **L2 固态缓存（可选）**：勾选后点「**选择 SSD 文件夹**」选一个固态盘目录，重启后依然保留热数据；
   - **🎮 游戏更新防污染保护**：默认开启，Steam/游戏更新和大文件拷贝自动旁路，不冲垮热缓存、不伤 SSD。
3. **点「🚀 一键开始加速」**：几秒后打开「此电脑」，原盘符照常出现，界面会实时显示缓存命中率与游戏更新旁路统计。
4. **安全退出**：点「**⏹ 停止加速**」或直接关窗口即可优雅落盘（纯内存加速会自动把硬盘恢复联机；开了 L2 缓存时会保持脱机以防外部篡改，如需还原点列表旁的「**恢复联机**」即可）。

---

## 高级：命令行（CLI）用法

保留完整 CLI 子命令供自动化/脚本使用：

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
