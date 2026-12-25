# ktg-updater 自动升级工具（技术方案与编译交付说明）

## 一、需求背景与技术方案

本工具基于原有 `download-plt.bat` 升级为 Windows 后台常驻自动升级程序（单文件 `.exe`），采用 **Rust** 编写，零第三方运行时依赖，体积约 1~2 MB，常驻内存约 5 MB。

### 核心流程（每 60 秒轮询一次）
1. **静默比对 MD5**：通过 Windows 自带 `ssh` 获取远端服务器 `/home/tuan/web/ktg-admin.jar` 的 MD5，与本地 `ktg-admin.jar` 比对。一致则静默跳过，不触发下载和停服。
2. **防半包保护**：检测到远端 MD5 变化后，等待 3 秒再次核对远端 MD5，确认服务器上传完毕后才开始拉取。
3. **先下载后停服**：先通过 `scp` 下载至临时文件 `ktg-admin.jar.tmp`，并对临时文件进行 MD5 完整性校验。下载失败或校验失败直接清理临时文件，不影响正在运行的旧服务。
4. **精准停服**：优先调用 `jps -l` + `taskkill`，兜底通过 PowerShell 匹配 `java.exe` / `javaw.exe` 命令行参数停止 `ktg-admin.jar` 进程，避免误杀其他 Java 服务。
5. **自动备份与清理**：将旧版 `ktg-admin.jar` 移动至 `version\ktg-admin.yyyyMMdd_HHmmss.jar`，并按配置自动保留最近 N 份备份（默认 10 份）。
6. **替换与失败回滚**：将临时文件重命名为 `ktg-admin.jar`；若替换失败自动回滚备份文件。
7. **自动重启与日志轮转**：按 `config.toml` 中的 `start_cmd` 拉起新版本，运行日志写入同目录 `updater.log`（超过 10MB 自动轮转）。
8. **无黑框闪烁**：所有子进程（`ssh`/`scp`/`powershell`/`cmd`）均设置 `CREATE_NO_WINDOW`，每分钟轮询不会弹窗干扰桌面。

---

## 二、给编译人员的编译步骤

### 方式 A：Windows 本机编译（推荐，约 1 分钟）
1. 确保本机已安装 Rust 工具链（如未安装，访问 https://rustup.rs/ 或在终端执行 `winget install Rustlang.Rustup`）。
2. 解压本源码包，直接双击运行 **`build.bat`**（或在终端执行 `cargo build --release`）。
3. 编译完成后，将 **`release_dist\`** 目录下的两个文件打包交付即可：
   - `ktg-updater.exe`
   - `config.toml`

> **提示（若需要纯后台无控制台窗口版）**：
> 在 `src/main.rs` 第一行取消注释或添加 `#![windows_subsystem = "windows"]` 后重新编译，双击运行时连主窗口也会隐藏（仅通过任务管理器和 `updater.log` 查看状态）。默认保留主窗口方便调试观察，或配合 NSSM 注册为系统服务。

### 方式 B：免装环境（GitHub Actions 云端编译）
项目已内置 `.github/workflows/build.yml`，推送到任意 GitHub 仓库后，在 **Actions** 页面即可直接下载编译好的 `ktg-updater-windows-x64` 成品包。

---

## 三、部署与运行说明

1. **前置条件**：部署机器需具备 Windows 自带 OpenSSH 客户端（Win10/Win11 默认自带），且配置的 SSH 私钥可免密登录远端服务器。
2. **放置文件**：将 `ktg-updater.exe` 和 `config.toml` 放到 `ktg-admin.jar` 所在目录。
3. **检查配置**：打开 `config.toml`，核对 `private_key` 路径和 `start_cmd`（JVM 启动参数）。
4. **启动方式**：
   - 调试运行：直接双击 `ktg-updater.exe`，查看实时输出与 `updater.log`。
   - 生产常驻（推荐）：使用 `NSSM` 注册为 Windows 服务，或配置 Windows 任务计划程序开机启动。
