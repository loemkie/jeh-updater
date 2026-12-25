#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use chrono::Local;
use eframe::egui;
use serde::Deserialize;
use std::collections::VecDeque;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;
#[cfg(windows)]
const CREATE_NEW_CONSOLE: u32 = 0x00000010;

const MAX_LOG_SIZE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_UI_LOGS: usize = 300;

#[derive(Debug, Clone, Deserialize)]
struct Config {
    remote_host: String,
    username: String,
    private_key: String,
    #[serde(default = "default_backup_dir")]
    backup_dir: String,
    #[serde(default = "default_max_backups")]
    max_backups: usize,
    #[serde(default = "default_interval")]
    check_interval_secs: u64,
    #[serde(default = "default_stability_wait")]
    stability_wait_secs: u64,

    // 后端配置
    #[serde(default = "default_true")]
    enable_backend: bool,
    #[serde(default = "default_remote_jar")]
    remote_jar: String,
    #[serde(default = "default_local_jar")]
    local_jar: String,
    #[serde(default = "default_window_title")]
    window_title: String,
    #[serde(default)]
    start_cmd: String,

    // 前端配置
    #[serde(default = "default_true")]
    enable_frontend: bool,
    #[serde(default = "default_remote_zip")]
    remote_zip: String,
    #[serde(default = "default_local_zip")]
    local_zip: String,
    #[serde(default = "default_local_dist_dir")]
    local_dist_dir: String,
    #[serde(default)]
    frontend_base_dir: String,
}

fn default_true() -> bool {
    true
}
fn default_backup_dir() -> String {
    "version".to_string()
}
fn default_max_backups() -> usize {
    10
}
fn default_interval() -> u64 {
    60
}
fn default_stability_wait() -> u64 {
    3
}
fn default_remote_jar() -> String {
    "/home/tuan/web/ktg-admin.jar".to_string()
}
fn default_local_jar() -> String {
    "ktg-admin.jar".to_string()
}
fn default_window_title() -> String {
    "mes".to_string()
}
fn default_remote_zip() -> String {
    "/home/tuan/web/dist.zip".to_string()
}
fn default_local_zip() -> String {
    "dist.zip".to_string()
}
fn default_local_dist_dir() -> String {
    "dist".to_string()
}

enum WorkerCmd {
    CheckAllNow,
    CheckBackendNow,
    CheckFrontendNow,
    StartService,
    StopService,
}

struct SharedState {
    status: String,
    is_busy: bool,
    auto_enabled: bool,
    backend_local_md5: String,
    backend_remote_md5: String,
    frontend_local_md5: String,
    frontend_remote_md5: String,
    download_progress: f32,
    download_text: String,
    is_downloading: bool,
    next_check_in: u64,
    logs: VecDeque<String>,
}

impl Default for SharedState {
    fn default() -> Self {
        Self {
            status: "初始化中...".to_string(),
            is_busy: false,
            auto_enabled: true,
            backend_local_md5: "-".to_string(),
            backend_remote_md5: "-".to_string(),
            frontend_local_md5: "-".to_string(),
            frontend_remote_md5: "-".to_string(),
            download_progress: 0.0,
            download_text: String::new(),
            is_downloading: false,
            next_check_in: 0,
            logs: VecDeque::with_capacity(MAX_UI_LOGS),
        }
    }
}

fn new_hidden_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn push_log(base_dir: &Path, state: &Arc<Mutex<SharedState>>, ctx: &egui::Context, msg: &str) {
    let ts = Local::now().format("%Y-%m-%d %H:%M:%S");
    let line = format!("[{}] {}", ts, msg);

    if let Ok(mut s) = state.lock() {
        if s.logs.len() >= MAX_UI_LOGS {
            s.logs.pop_front();
        }
        s.logs.push_back(line.clone());
    }
    ctx.request_repaint();

    let log_path = base_dir.join("updater.log");
    if let Ok(meta) = fs::metadata(&log_path) {
        if meta.len() >= MAX_LOG_SIZE_BYTES {
            let bak_path = base_dir.join("updater.log.bak");
            let _ = fs::remove_file(&bak_path);
            let _ = fs::rename(&log_path, &bak_path);
        }
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&log_path) {
        let _ = writeln!(file, "{}", line);
    }
}

fn set_status(state: &Arc<Mutex<SharedState>>, ctx: &egui::Context, text: &str) {
    if let Ok(mut s) = state.lock() {
        s.status = text.to_string();
    }
    ctx.request_repaint();
}

fn get_local_md5(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    Some(format!("{:x}", md5::compute(bytes)))
}

fn get_remote_md5(cfg: &Config, remote_path: &str) -> Result<String, String> {
    let target = format!("{}@{}", cfg.username, cfg.remote_host);
    let remote_cmd = format!("md5sum \"{}\"", remote_path);

    let output = new_hidden_command("ssh")
        .args([
            "-i",
            &cfg.private_key,
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "StrictHostKeyChecking=no",
            &target,
            &remote_cmd,
        ])
        .output()
        .map_err(|e| format!("执行 ssh 失败: {}", e))?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(format!("获取远端 MD5 失败: {}", err.trim()));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .split_whitespace()
        .next()
        .map(|s| s.to_lowercase())
        .ok_or_else(|| "无法解析远端 md5sum 输出".to_string())
}

fn get_remote_size(cfg: &Config, remote_path: &str) -> Option<u64> {
    let target = format!("{}@{}", cfg.username, cfg.remote_host);
    let remote_cmd = format!("stat -c%s \"{}\"", remote_path);

    let output = new_hidden_command("ssh")
        .args([
            "-i",
            &cfg.private_key,
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "StrictHostKeyChecking=no",
            &target,
            &remote_cmd,
        ])
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
        .ok()
}

fn download_file(
    cfg: &Config,
    remote_path: &str,
    tmp_path: &Path,
    label: &str,
    state: &Arc<Mutex<SharedState>>,
    ctx: &egui::Context,
) -> Result<(), String> {
    let total_size = get_remote_size(cfg, remote_path);
    let remote = format!("{}@{}:{}", cfg.username, cfg.remote_host, remote_path);
    let tmp_str = tmp_path.to_string_lossy().to_string();
    let private_key = cfg.private_key.clone();
    let label_owned = label.to_string();

    if let Ok(mut s) = state.lock() {
        s.is_downloading = true;
        s.download_progress = 0.0;
        s.download_text = format!("正在准备下载 {}...", label_owned);
    }
    ctx.request_repaint();

    let done = Arc::new(AtomicBool::new(false));
    let done_flag = Arc::clone(&done);
    let watch_path = tmp_path.to_path_buf();
    let state_clone = Arc::clone(state);
    let ctx_clone = ctx.clone();
    let label_thread = label_owned.clone();

    let progress_handle = thread::spawn(move || {
        while !done_flag.load(Ordering::Relaxed) {
            let current = fs::metadata(&watch_path).map(|m| m.len()).unwrap_or(0);
            let dl_mb = current as f64 / (1024.0 * 1024.0);
            if let Ok(mut s) = state_clone.lock() {
                if let Some(total) = total_size.filter(|&t| t > 0) {
                    let total_mb = total as f64 / (1024.0 * 1024.0);
                    let pct = (current as f64 / total as f64).min(1.0) as f32;
                    s.download_progress = pct;
                    s.download_text = format!(
                        "{}: {:.1}% ({:.2} / {:.2} MB)",
                        label_thread,
                        pct * 100.0,
                        dl_mb,
                        total_mb
                    );
                } else {
                    s.download_progress = 0.5;
                    s.download_text = format!("{}: 已下载 {:.2} MB...", label_thread, dl_mb);
                }
            }
            ctx_clone.request_repaint();
            thread::sleep(Duration::from_millis(200));
        }
    });

    let output = new_hidden_command("scp")
        .args([
            "-i",
            &private_key,
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=15",
            "-o",
            "StrictHostKeyChecking=no",
            &remote,
            &tmp_str,
        ])
        .output();

    done.store(true, Ordering::Relaxed);
    let _ = progress_handle.join();

    match output {
        Ok(out) if out.status.success() => {
            let final_size = fs::metadata(tmp_path).map(|m| m.len()).unwrap_or(0);
            let mb = final_size as f64 / (1024.0 * 1024.0);
            if let Ok(mut s) = state.lock() {
                s.download_progress = 1.0;
                s.download_text = format!("{}: 100.0% ({:.2} MB) 下载完成", label_owned, mb);
                s.is_downloading = false;
            }
            ctx.request_repaint();
            Ok(())
        }
        Ok(out) => {
            if let Ok(mut s) = state.lock() {
                s.is_downloading = false;
                s.download_text = format!("{}: 下载失败", label_owned);
            }
            ctx.request_repaint();
            let err = String::from_utf8_lossy(&out.stderr);
            Err(format!(
                "scp 下载失败（退出码 {:?}）: {}",
                out.status.code(),
                err.trim()
            ))
        }
        Err(e) => {
            if let Ok(mut s) = state.lock() {
                s.is_downloading = false;
                s.download_text = format!("{}: 下载失败", label_owned);
            }
            ctx.request_repaint();
            Err(format!("执行 scp 失败: {}", e))
        }
    }
}

fn stop_java_process(
    base_dir: &Path,
    jar_name: &str,
    state: &Arc<Mutex<SharedState>>,
    ctx: &egui::Context,
) {
    let mut killed = false;
    if let Ok(output) = new_hidden_command("jps").arg("-l").output() {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let target_lower = jar_name.to_lowercase();
            for line in stdout.lines() {
                if line.to_lowercase().contains(&target_lower) {
                    if let Some(pid) = line.split_whitespace().next() {
                        push_log(base_dir, state, ctx, &format!("[后端] 通过 jps 结束 PID {}", pid));
                        let _ = new_hidden_command("taskkill")
                            .args(["/F", "/PID", pid])
                            .status();
                        killed = true;
                    }
                }
            }
        }
    }

    if !killed {
        let ps_script = format!(
            "$procs = Get-CimInstance Win32_Process | Where-Object {{ ($_.Name -eq 'java.exe' -or $_.Name -eq 'javaw.exe') -and $_.CommandLine -like '*{}*' }}; foreach ($p in $procs) {{ Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue }}",
            jar_name
        );
        let _ = new_hidden_command("powershell")
            .args(["-NoProfile", "-Command", &ps_script])
            .status();
    }

    thread::sleep(Duration::from_secs(2));
}

fn start_java_process(base_dir: &Path, cfg: &Config) -> Result<(), String> {
    if cfg.start_cmd.trim().is_empty() {
        return Ok(());
    }

    #[cfg(windows)]
    {
        let cmd_line = format!(
            "/K \"title {} & chcp 65001 >nul & {}\"",
            cfg.window_title, cfg.start_cmd
        );
        Command::new("cmd")
            .current_dir(base_dir)
            .creation_flags(CREATE_NEW_CONSOLE)
            .raw_arg(&cmd_line)
            .spawn()
            .map_err(|e| format!("启动新进程失败: {}", e))?;
    }

    #[cfg(not(windows))]
    {
        Command::new("sh")
            .current_dir(base_dir)
            .args(["-c", &cfg.start_cmd])
            .spawn()
            .map_err(|e| format!("启动新进程失败: {}", e))?;
    }

    Ok(())
}

fn cleanup_old_jar_backups(
    base_dir: &Path,
    backup_dir: &Path,
    max_backups: usize,
    state: &Arc<Mutex<SharedState>>,
    ctx: &egui::Context,
) {
    if max_backups == 0 {
        return;
    }
    let Ok(entries) = fs::read_dir(backup_dir) else {
        return;
    };

    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("jar"))
        .collect();

    if files.len() <= max_backups {
        return;
    }

    files.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    for old_file in files.into_iter().skip(max_backups) {
        if fs::remove_file(&old_file).is_ok() {
            push_log(
                base_dir,
                state,
                ctx,
                &format!("[后端] 已清理历史旧备份: {}", old_file.display()),
            );
        }
    }
}

fn cleanup_old_dist_backups(
    base_dir: &Path,
    backup_dir: &Path,
    dist_prefix: &str,
    max_backups: usize,
    state: &Arc<Mutex<SharedState>>,
    ctx: &egui::Context,
) {
    if max_backups == 0 {
        return;
    }
    let Ok(entries) = fs::read_dir(backup_dir) else {
        return;
    };

    let prefix = format!("{}.", dist_prefix);
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|s| s.to_str())
                    .map(|n| n.starts_with(&prefix))
                    .unwrap_or(false)
        })
        .collect();

    if dirs.len() <= max_backups {
        return;
    }

    dirs.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    for old_dir in dirs.into_iter().skip(max_backups) {
        if fs::remove_dir_all(&old_dir).is_ok() {
            push_log(
                base_dir,
                state,
                ctx,
                &format!("[前端] 已清理历史旧备份: {}", old_dir.display()),
            );
        }
    }
}

fn check_and_upgrade_backend(
    base_dir: &Path,
    cfg: &Config,
    state: &Arc<Mutex<SharedState>>,
    ctx: &egui::Context,
    manual: bool,
) {
    if !cfg.enable_backend {
        return;
    }

    set_status(state, ctx, "[后端] 正在检查远端版本...");

    let remote_md5 = match get_remote_md5(cfg, &cfg.remote_jar) {
        Ok(m) => m,
        Err(e) => {
            push_log(base_dir, state, ctx, &format!("[后端] 检查跳过: {}", e));
            return;
        }
    };

    let local_jar_path = base_dir.join(&cfg.local_jar);
    let local_md5 = get_local_md5(&local_jar_path);

    if let Ok(mut s) = state.lock() {
        s.backend_remote_md5 = remote_md5.clone();
        s.backend_local_md5 = local_md5.clone().unwrap_or_else(|| "无本地文件".to_string());
    }
    ctx.request_repaint();

    if local_md5.as_deref() == Some(remote_md5.as_str()) {
        if manual {
            push_log(base_dir, state, ctx, "[后端] 当前已是最新版本，无需升级。");
        }
        return;
    }

    push_log(
        base_dir,
        state,
        ctx,
        &format!(
            "[后端] 检测到新版本！本地: {:?} -> 远端: {}",
            local_md5, remote_md5
        ),
    );

    if cfg.stability_wait_secs > 0 {
        set_status(state, ctx, "[后端] 等待确认远端上传完成...");
        thread::sleep(Duration::from_secs(cfg.stability_wait_secs));
        match get_remote_md5(cfg, &cfg.remote_jar) {
            Ok(recheck) if recheck == remote_md5 => {}
            _ => {
                push_log(
                    base_dir,
                    state,
                    ctx,
                    "[后端] 远端文件仍在上传变化中，本次跳过，等待下一轮检查。",
                );
                return;
            }
        }
    }

    let tmp_jar_path = base_dir.join(format!("{}.tmp", cfg.local_jar));
    set_status(state, ctx, "[后端] 正在下载新版本...");
    push_log(base_dir, state, ctx, "[后端] 开始下载新版本到临时文件...");
    if let Err(e) = download_file(cfg, &cfg.remote_jar, &tmp_jar_path, "后端 jar", state, ctx) {
        push_log(base_dir, state, ctx, &format!("[后端] {}", e));
        let _ = fs::remove_file(&tmp_jar_path);
        return;
    }

    set_status(state, ctx, "[后端] 正在校验文件完整性...");
    if get_local_md5(&tmp_jar_path).as_deref() != Some(remote_md5.as_str()) {
        push_log(
            base_dir,
            state,
            ctx,
            "[后端] 下载后的文件 MD5 校验不通过，放弃本次升级。",
        );
        let _ = fs::remove_file(&tmp_jar_path);
        return;
    }

    set_status(state, ctx, "[后端] 正在停止旧进程...");
    push_log(
        base_dir,
        state,
        ctx,
        &format!("[后端] 停止运行中的 {} ...", cfg.local_jar),
    );
    stop_java_process(base_dir, &cfg.local_jar, state, ctx);

    let backup_dir_path = base_dir.join(&cfg.backup_dir);
    let mut backup_file_path: Option<PathBuf> = None;

    if local_jar_path.exists() {
        let _ = fs::create_dir_all(&backup_dir_path);
        let stamp = Local::now().format("%Y%m%d_%H%M%S");
        let stem = Path::new(&cfg.local_jar)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("ktg-admin");
        let target_backup = backup_dir_path.join(format!("{}.{}.jar", stem, stamp));

        if let Err(e) = fs::rename(&local_jar_path, &target_backup) {
            push_log(
                base_dir,
                state,
                ctx,
                &format!("[后端] 备份旧文件失败（可能 Java 进程未完全退出）: {}", e),
            );
            let _ = fs::remove_file(&tmp_jar_path);
            return;
        }
        push_log(
            base_dir,
            state,
            ctx,
            &format!("[后端] 已备份旧版本至: {}", target_backup.display()),
        );
        backup_file_path = Some(target_backup);
    }

    if let Err(e) = fs::rename(&tmp_jar_path, &local_jar_path) {
        push_log(
            base_dir,
            state,
            ctx,
            &format!("[后端] 替换新文件失败: {}，尝试回滚旧版本...", e),
        );
        if let Some(bak) = backup_file_path {
            let _ = fs::rename(bak, &local_jar_path);
        }
        return;
    }

    cleanup_old_jar_backups(base_dir, &backup_dir_path, cfg.max_backups, state, ctx);

    if let Ok(mut s) = state.lock() {
        s.backend_local_md5 = remote_md5;
    }

    if !cfg.start_cmd.trim().is_empty() {
        set_status(state, ctx, "[后端] 正在启动新版本...");
        push_log(
            base_dir,
            state,
            ctx,
            &format!("[后端] 正在打开新窗口启动: {}", cfg.start_cmd),
        );
        match start_java_process(base_dir, cfg) {
            Ok(_) => push_log(base_dir, state, ctx, "[后端] 升级并重启完成！"),
            Err(e) => push_log(base_dir, state, ctx, &format!("[后端] {}", e)),
        }
    } else {
        push_log(base_dir, state, ctx, "[后端] 升级完成（未配置 start_cmd）。");
    }
}

fn check_and_upgrade_frontend(
    base_dir: &Path,
    cfg: &Config,
    state: &Arc<Mutex<SharedState>>,
    ctx: &egui::Context,
    manual: bool,
) {
    if !cfg.enable_frontend {
        return;
    }

    let front_dir = if cfg.frontend_base_dir.trim().is_empty() {
        base_dir.to_path_buf()
    } else {
        PathBuf::from(cfg.frontend_base_dir.trim())
    };

    set_status(state, ctx, "[前端] 正在检查远端版本...");

    let remote_md5 = match get_remote_md5(cfg, &cfg.remote_zip) {
        Ok(m) => m,
        Err(e) => {
            push_log(base_dir, state, ctx, &format!("[前端] 检查跳过: {}", e));
            return;
        }
    };

    let local_zip_path = front_dir.join(&cfg.local_zip);
    let local_dist_path = front_dir.join(&cfg.local_dist_dir);
    let local_md5 = get_local_md5(&local_zip_path);

    if let Ok(mut s) = state.lock() {
        s.frontend_remote_md5 = remote_md5.clone();
        s.frontend_local_md5 = local_md5.clone().unwrap_or_else(|| "无本地文件".to_string());
    }
    ctx.request_repaint();

    if local_md5.as_deref() == Some(remote_md5.as_str()) && local_dist_path.exists() {
        if manual {
            push_log(base_dir, state, ctx, "[前端] 当前已是最新版本，无需升级。");
        }
        return;
    }

    push_log(
        base_dir,
        state,
        ctx,
        &format!(
            "[前端] 检测到新版本！本地: {:?} -> 远端: {}",
            local_md5, remote_md5
        ),
    );

    if cfg.stability_wait_secs > 0 {
        set_status(state, ctx, "[前端] 等待确认远端上传完成...");
        thread::sleep(Duration::from_secs(cfg.stability_wait_secs));
        match get_remote_md5(cfg, &cfg.remote_zip) {
            Ok(recheck) if recheck == remote_md5 => {}
            _ => {
                push_log(
                    base_dir,
                    state,
                    ctx,
                    "[前端] 远端文件仍在上传变化中，本次跳过，等待下一轮检查。",
                );
                return;
            }
        }
    }

    let tmp_zip_path = front_dir.join("dist.downloading.zip");
    set_status(state, ctx, "[前端] 正在下载 dist.zip...");
    push_log(base_dir, state, ctx, "[前端] 开始下载 dist.zip 到临时文件...");
    if let Err(e) = download_file(cfg, &cfg.remote_zip, &tmp_zip_path, "前端 zip", state, ctx) {
        push_log(base_dir, state, ctx, &format!("[前端] {}", e));
        let _ = fs::remove_file(&tmp_zip_path);
        return;
    }

    set_status(state, ctx, "[前端] 正在校验 dist.zip 完整性...");
    if get_local_md5(&tmp_zip_path).as_deref() != Some(remote_md5.as_str()) {
        push_log(
            base_dir,
            state,
            ctx,
            "[前端] 下载后的 dist.zip MD5 校验不通过，放弃本次升级。",
        );
        let _ = fs::remove_file(&tmp_zip_path);
        return;
    }

    let backup_dir_path = front_dir.join(&cfg.backup_dir);
    let mut backup_dist_path: Option<PathBuf> = None;

    if local_dist_path.exists() {
        let _ = fs::create_dir_all(&backup_dir_path);
        let stamp = Local::now().format("%Y%m%d_%H%M%S");
        let target_backup = backup_dir_path.join(format!("{}.{}", cfg.local_dist_dir, stamp));

        if let Err(e) = fs::rename(&local_dist_path, &target_backup) {
            push_log(
                base_dir,
                state,
                ctx,
                &format!("[前端] 备份旧 dist 目录失败（可能文件被占用）: {}", e),
            );
            let _ = fs::remove_file(&tmp_zip_path);
            return;
        }
        push_log(
            base_dir,
            state,
            ctx,
            &format!("[前端] 已备份旧目录至: {}", target_backup.display()),
        );
        backup_dist_path = Some(target_backup);
    }

    if local_zip_path.exists() {
        let _ = fs::remove_file(&local_zip_path);
    }
    if let Err(e) = fs::rename(&tmp_zip_path, &local_zip_path) {
        push_log(base_dir, state, ctx, &format!("[前端] 替换 dist.zip 失败: {}", e));
        if let Some(bak) = backup_dist_path {
            let _ = fs::rename(bak, &local_dist_path);
        }
        return;
    }

    set_status(state, ctx, "[前端] 正在解压 dist.zip...");
    push_log(base_dir, state, ctx, "[前端] 正在解压 dist.zip ...");

    let zip_esc = local_zip_path.to_string_lossy().replace('\'', "''");
    let dest_esc = front_dir.to_string_lossy().replace('\'', "''");
    let ps_cmd = format!(
        "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
        zip_esc, dest_esc
    );

    let unzip_result = new_hidden_command("powershell")
        .args(["-NoProfile", "-Command", &ps_cmd])
        .output();

    let mut unzip_ok = false;
    match unzip_result {
        Ok(out) if out.status.success() && local_dist_path.exists() => {
            unzip_ok = true;
        }
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr);
            push_log(
                base_dir,
                state,
                ctx,
                &format!(
                    "[前端] 解压失败或解压后未找到 {} 目录: {}",
                    cfg.local_dist_dir,
                    err.trim()
                ),
            );
        }
        Err(e) => {
            push_log(base_dir, state, ctx, &format!("[前端] 调用 PowerShell 解压失败: {}", e));
        }
    }

    if !unzip_ok {
        push_log(base_dir, state, ctx, "[前端] 尝试回滚旧版 dist 目录...");
        let _ = fs::remove_dir_all(&local_dist_path);
        if let Some(bak) = backup_dist_path {
            let _ = fs::rename(bak, &local_dist_path);
        }
        return;
    }

    cleanup_old_dist_backups(
        base_dir,
        &backup_dir_path,
        &cfg.local_dist_dir,
        cfg.max_backups,
        state,
        ctx,
    );

    if let Ok(mut s) = state.lock() {
        s.frontend_local_md5 = remote_md5;
    }
    push_log(
        base_dir,
        state,
        ctx,
        &format!("[前端] 升级完成: {}", local_dist_path.display()),
    );
}

fn run_check_cycle(
    base_dir: &Path,
    cfg: &Config,
    state: &Arc<Mutex<SharedState>>,
    ctx: &egui::Context,
    check_backend: bool,
    check_frontend: bool,
    manual: bool,
) {
    if let Ok(mut s) = state.lock() {
        s.is_busy = true;
    }
    ctx.request_repaint();

    if check_backend {
        check_and_upgrade_backend(base_dir, cfg, state, ctx, manual);
    }
    if check_frontend {
        check_and_upgrade_frontend(base_dir, cfg, state, ctx, manual);
    }

    set_status(state, ctx, "空闲（等待下次轮询）");
    if let Ok(mut s) = state.lock() {
        s.is_busy = false;
    }
    ctx.request_repaint();
}

fn setup_chinese_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let font_candidates = [
        "C:\\Windows\\Fonts\\msyh.ttc",
        "C:\\Windows\\Fonts\\msyh.ttf",
        "C:\\Windows\\Fonts\\simhei.ttf",
        "C:\\Windows\\Fonts\\simsun.ttc",
    ];

    for path in font_candidates {
        if let Ok(data) = fs::read(path) {
            fonts
                .font_data
                .insert("chinese".to_owned(), egui::FontData::from_owned(data));
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "chinese".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .insert(0, "chinese".to_owned());
            ctx.set_fonts(fonts);
            break;
        }
    }
}

struct UpdaterApp {
    cfg: Option<Config>,
    state: Arc<Mutex<SharedState>>,
    tx: Option<mpsc::Sender<WorkerCmd>>,
}

impl UpdaterApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        setup_chinese_fonts(&cc.egui_ctx);

        let base_dir = env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        let state = Arc::new(Mutex::new(SharedState::default()));
        let cfg_path = base_dir.join("config.toml");

        let cfg = match fs::read_to_string(&cfg_path) {
            Ok(text) => match toml::from_str::<Config>(&text) {
                Ok(c) => Some(c),
                Err(e) => {
                    push_log(
                        &base_dir,
                        &state,
                        &cc.egui_ctx,
                        &format!("config.toml 格式错误: {}", e),
                    );
                    set_status(&state, &cc.egui_ctx, "配置文件格式错误");
                    None
                }
            },
            Err(e) => {
                push_log(
                    &base_dir,
                    &state,
                    &cc.egui_ctx,
                    &format!("无法读取 {}: {}", cfg_path.display(), e),
                );
                set_status(&state, &cc.egui_ctx, "未找到 config.toml");
                None
            }
        };

        let tx = if let Some(ref c) = cfg {
            let (tx, rx) = mpsc::channel::<WorkerCmd>();
            let worker_cfg = c.clone();
            let worker_state = Arc::clone(&state);
            let worker_ctx = cc.egui_ctx.clone();
            let worker_dir = base_dir.clone();

            push_log(
                &worker_dir,
                &worker_state,
                &worker_ctx,
                &format!(
                    "自动升级服务已启动 | 服务器: {}@{} | 后端: {} | 前端: {} | 间隔: {} 秒",
                    worker_cfg.username,
                    worker_cfg.remote_host,
                    if worker_cfg.enable_backend { "开" } else { "关" },
                    if worker_cfg.enable_frontend { "开" } else { "关" },
                    worker_cfg.check_interval_secs
                ),
            );

            thread::spawn(move || {
                run_check_cycle(
                    &worker_dir,
                    &worker_cfg,
                    &worker_state,
                    &worker_ctx,
                    true,
                    true,
                    false,
                );
                let mut last_check = Instant::now();

                loop {
                    let interval = Duration::from_secs(worker_cfg.check_interval_secs.max(5));
                    let elapsed = last_check.elapsed();
                    let remaining = interval.saturating_sub(elapsed).as_secs();

                    let auto_enabled = worker_state
                        .lock()
                        .map(|mut s| {
                            s.next_check_in = remaining;
                            s.auto_enabled
                        })
                        .unwrap_or(true);
                    worker_ctx.request_repaint();

                    if auto_enabled && elapsed >= interval {
                        run_check_cycle(
                            &worker_dir,
                            &worker_cfg,
                            &worker_state,
                            &worker_ctx,
                            true,
                            true,
                            false,
                        );
                        last_check = Instant::now();
                        continue;
                    }

                    match rx.recv_timeout(Duration::from_millis(500)) {
                        Ok(WorkerCmd::CheckAllNow) => {
                            run_check_cycle(
                                &worker_dir,
                                &worker_cfg,
                                &worker_state,
                                &worker_ctx,
                                true,
                                true,
                                true,
                            );
                            last_check = Instant::now();
                        }
                        Ok(WorkerCmd::CheckBackendNow) => {
                            run_check_cycle(
                                &worker_dir,
                                &worker_cfg,
                                &worker_state,
                                &worker_ctx,
                                true,
                                false,
                                true,
                            );
                        }
                        Ok(WorkerCmd::CheckFrontendNow) => {
                            run_check_cycle(
                                &worker_dir,
                                &worker_cfg,
                                &worker_state,
                                &worker_ctx,
                                false,
                                true,
                                true,
                            );
                        }
                        Ok(WorkerCmd::StartService) => {
                            push_log(
                                &worker_dir,
                                &worker_state,
                                &worker_ctx,
                                &format!("[后端] 手动启动服务: {}", worker_cfg.start_cmd),
                            );
                            match start_java_process(&worker_dir, &worker_cfg) {
                                Ok(_) => push_log(
                                    &worker_dir,
                                    &worker_state,
                                    &worker_ctx,
                                    "[后端] 已弹出服务窗口。",
                                ),
                                Err(e) => push_log(&worker_dir, &worker_state, &worker_ctx, &e),
                            }
                        }
                        Ok(WorkerCmd::StopService) => {
                            push_log(
                                &worker_dir,
                                &worker_state,
                                &worker_ctx,
                                &format!("[后端] 手动停止 {} ...", worker_cfg.local_jar),
                            );
                            stop_java_process(
                                &worker_dir,
                                &worker_cfg.local_jar,
                                &worker_state,
                                &worker_ctx,
                            );
                            push_log(
                                &worker_dir,
                                &worker_state,
                                &worker_ctx,
                                "[后端] 停止命令已执行。",
                            );
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            });

            Some(tx)
        } else {
            None
        };

        Self { cfg, state, tx }
    }
}

impl eframe::App for UpdaterApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("MES 前后端自动升级监控台");
            ui.add_space(6.0);

            if let Some(ref cfg) = self.cfg {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    if let Ok(s) = self.state.lock() {
                        ui.horizontal(|ui| {
                            ui.label("当前状态:");
                            ui.strong(&s.status);
                            ui.separator();
                            if s.auto_enabled {
                                ui.label(format!("下次自动检查: {} 秒后", s.next_check_in));
                            } else {
                                ui.colored_label(
                                    egui::Color32::from_rgb(200, 120, 0),
                                    "自动检查已暂停",
                                );
                            }
                        });

                        ui.separator();

                        ui.horizontal(|ui| {
                            ui.label("后端 (jar):");
                            ui.monospace(format!(
                                "本地 {} | 远端 {}",
                                &s.backend_local_md5.chars().take(10).collect::<String>(),
                                &s.backend_remote_md5.chars().take(10).collect::<String>()
                            ));
                            ui.separator();
                            ui.label(&cfg.remote_jar);
                        });

                        ui.horizontal(|ui| {
                            ui.label("前端 (zip):");
                            ui.monospace(format!(
                                "本地 {} | 远端 {}",
                                &s.frontend_local_md5.chars().take(10).collect::<String>(),
                                &s.frontend_remote_md5.chars().take(10).collect::<String>()
                            ));
                            ui.separator();
                            ui.label(&cfg.remote_zip);
                        });
                    }
                });
            }

            ui.add_space(8.0);

            let (is_busy, auto_enabled) = self
                .state
                .lock()
                .map(|s| (s.is_busy, s.auto_enabled))
                .unwrap_or((false, true));

            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(
                        !is_busy && self.tx.is_some(),
                        egui::Button::new("立即检查全部"),
                    )
                    .clicked()
                {
                    if let Some(ref tx) = self.tx {
                        let _ = tx.send(WorkerCmd::CheckAllNow);
                    }
                }

                if ui
                    .add_enabled(
                        !is_busy && self.tx.is_some(),
                        egui::Button::new("仅查后端"),
                    )
                    .clicked()
                {
                    if let Some(ref tx) = self.tx {
                        let _ = tx.send(WorkerCmd::CheckBackendNow);
                    }
                }

                if ui
                    .add_enabled(
                        !is_busy && self.tx.is_some(),
                        egui::Button::new("仅查前端"),
                    )
                    .clicked()
                {
                    if let Some(ref tx) = self.tx {
                        let _ = tx.send(WorkerCmd::CheckFrontendNow);
                    }
                }

                let toggle_text = if auto_enabled {
                    "暂停自动轮询"
                } else {
                    "恢复自动轮询"
                };
                if ui.button(toggle_text).clicked() {
                    if let Ok(mut s) = self.state.lock() {
                        s.auto_enabled = !s.auto_enabled;
                    }
                }

                ui.separator();

                if ui
                    .add_enabled(
                        !is_busy && self.tx.is_some(),
                        egui::Button::new("启动 MES"),
                    )
                    .clicked()
                {
                    if let Some(ref tx) = self.tx {
                        let _ = tx.send(WorkerCmd::StartService);
                    }
                }

                if ui
                    .add_enabled(
                        !is_busy && self.tx.is_some(),
                        egui::Button::new("停止 MES"),
                    )
                    .clicked()
                {
                    if let Some(ref tx) = self.tx {
                        let _ = tx.send(WorkerCmd::StopService);
                    }
                }

                if ui.button("清空日志").clicked() {
                    if let Ok(mut s) = self.state.lock() {
                        s.logs.clear();
                    }
                }
            });

            if let Ok(s) = self.state.lock() {
                if s.is_downloading || !s.download_text.is_empty() {
                    ui.add_space(8.0);
                    ui.add(
                        egui::ProgressBar::new(s.download_progress)
                            .text(&s.download_text)
                            .animate(s.is_downloading),
                    );
                }
            }

            ui.add_space(8.0);
            ui.label("运行日志:");

            egui::Frame::group(ui.style()).show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false; 2])
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        if let Ok(s) = self.state.lock() {
                            for line in &s.logs {
                                ui.label(egui::RichText::new(line).monospace().size(12.5));
                            }
                        }
                    });
            });
        });
    }
}

fn write_raw_log(base_dir: &Path, msg: &str) {
    let ts = Local::now().format("%Y-%m-%d %H:%M:%S");
    let log_path = base_dir.join("updater.log");
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&log_path) {
        let _ = writeln!(file, "[{}] {}", ts, msg);
    }
}

fn main() {
    let base_dir = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let panic_dir = base_dir.clone();
    std::panic::set_hook(Box::new(move |info| {
        write_raw_log(&panic_dir, &format!("程序发生致命异常 (Panic): {}", info));
    }));

    write_raw_log(&base_dir, "正在初始化图形界面 (wgpu/DirectX)...");

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([760.0, 520.0])
            .with_min_inner_size([600.0, 380.0]),
        ..Default::default()
    };

    if let Err(e) = eframe::run_native(
        "MES 前后端自动升级监控台",
        options,
        Box::new(|cc| Ok(Box::new(UpdaterApp::new(cc)))),
    ) {
        write_raw_log(&base_dir, &format!("图形界面启动失败: {}", e));
    }
}
