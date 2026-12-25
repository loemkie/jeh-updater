use chrono::Local;
use serde::Deserialize;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;
#[cfg(windows)]
const CREATE_NEW_CONSOLE: u32 = 0x00000010;

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn SetConsoleOutputCP(wCodePageID: u32) -> i32;
    fn SetConsoleCP(wCodePageID: u32) -> i32;
}

const MAX_LOG_SIZE_BYTES: u64 = 10 * 1024 * 1024; // 10MB 日志轮转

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

fn new_hidden_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn log(base_dir: &Path, msg: &str) {
    let ts = Local::now().format("%Y-%m-%d %H:%M:%S");
    let line = format!("[{}] {}", ts, msg);
    println!("{}", line);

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

fn pause_before_exit() {
    println!("\n按回车键退出...");
    let mut input = String::new();
    let _ = io::stdin().read_line(&mut input);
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
        .map_err(|e| format!("执行 ssh 命令失败（请确认本机已安装 OpenSSH）: {}", e))?;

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

fn print_progress(label: &str, downloaded: u64, total: Option<u64>) {
    let dl_mb = downloaded as f64 / (1024.0 * 1024.0);
    if let Some(total_bytes) = total.filter(|&t| t > 0) {
        let total_mb = total_bytes as f64 / (1024.0 * 1024.0);
        let pct = (downloaded as f64 / total_bytes as f64 * 100.0).min(100.0);
        let bar_len = 28usize;
        let filled = ((pct / 100.0) * bar_len as f64).round() as usize;
        let bar = format!("{}{}", "#".repeat(filled), "-".repeat(bar_len - filled));
        print!(
            "\r[{}] 下载进度: [{}] {:5.1}% ({:.2} / {:.2} MB)   ",
            label, bar, pct, dl_mb, total_mb
        );
    } else {
        print!("\r[{}] 已下载: {:.2} MB ...   ", label, dl_mb);
    }
    let _ = io::stdout().flush();
}

fn download_file(cfg: &Config, remote_path: &str, tmp_path: &Path, label: &str) -> Result<(), String> {
    let total_size = get_remote_size(cfg, remote_path);
    let remote = format!("{}@{}:{}", cfg.username, cfg.remote_host, remote_path);
    let tmp_str = tmp_path.to_string_lossy().to_string();
    let private_key = cfg.private_key.clone();
    let label_owned = label.to_string();

    let done = Arc::new(AtomicBool::new(false));
    let done_flag = Arc::clone(&done);
    let watch_path = tmp_path.to_path_buf();
    let label_thread = label_owned.clone();

    let progress_handle = thread::spawn(move || {
        while !done_flag.load(Ordering::Relaxed) {
            let current = fs::metadata(&watch_path).map(|m| m.len()).unwrap_or(0);
            print_progress(&label_thread, current, total_size);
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
            print_progress(&label_owned, final_size, total_size.or(Some(final_size)));
            println!();
            Ok(())
        }
        Ok(out) => {
            println!();
            let err = String::from_utf8_lossy(&out.stderr);
            Err(format!(
                "scp 下载失败（退出码 {:?}）: {}",
                out.status.code(),
                err.trim()
            ))
        }
        Err(e) => {
            println!();
            Err(format!("执行 scp 命令失败: {}", e))
        }
    }
}

fn stop_java_process(base_dir: &Path, jar_name: &str) {
    let mut killed = false;
    if let Ok(output) = new_hidden_command("jps").arg("-l").output() {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let target_lower = jar_name.to_lowercase();
            for line in stdout.lines() {
                if line.to_lowercase().contains(&target_lower) {
                    if let Some(pid) = line.split_whitespace().next() {
                        log(base_dir, &format!("[后端] 通过 jps 结束 PID {}", pid));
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

fn cleanup_old_jar_backups(base_dir: &Path, backup_dir: &Path, max_backups: usize) {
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
            log(
                base_dir,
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
            log(
                base_dir,
                &format!("[前端] 已清理历史旧备份: {}", old_dir.display()),
            );
        }
    }
}

fn check_and_upgrade_backend(base_dir: &Path, cfg: &Config) {
    if !cfg.enable_backend {
        return;
    }

    let remote_md5 = match get_remote_md5(cfg, &cfg.remote_jar) {
        Ok(m) => m,
        Err(e) => {
            log(base_dir, &format!("[后端] 检查跳过: {}", e));
            return;
        }
    };

    let local_jar_path = base_dir.join(&cfg.local_jar);
    let local_md5 = get_local_md5(&local_jar_path);

    if local_md5.as_deref() == Some(remote_md5.as_str()) {
        return;
    }

    log(
        base_dir,
        &format!(
            "[后端] 检测到新版本！本地: {:?} -> 远端: {}",
            local_md5, remote_md5
        ),
    );

    if cfg.stability_wait_secs > 0 {
        thread::sleep(Duration::from_secs(cfg.stability_wait_secs));
        match get_remote_md5(cfg, &cfg.remote_jar) {
            Ok(recheck) if recheck == remote_md5 => {}
            _ => {
                log(
                    base_dir,
                    "[后端] 远端文件仍在上传变化中，本次跳过，等待下一轮检查。",
                );
                return;
            }
        }
    }

    let tmp_jar_path = base_dir.join(format!("{}.tmp", cfg.local_jar));
    log(base_dir, "[后端] 开始下载新版本到临时文件...");
    if let Err(e) = download_file(cfg, &cfg.remote_jar, &tmp_jar_path, "后端 jar") {
        log(base_dir, &format!("[后端] {}", e));
        let _ = fs::remove_file(&tmp_jar_path);
        return;
    }

    if get_local_md5(&tmp_jar_path).as_deref() != Some(remote_md5.as_str()) {
        log(base_dir, "[后端] 下载后的文件 MD5 校验不通过，放弃本次升级。");
        let _ = fs::remove_file(&tmp_jar_path);
        return;
    }

    log(base_dir, &format!("[后端] 停止运行中的 {} ...", cfg.local_jar));
    stop_java_process(base_dir, &cfg.local_jar);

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
            log(
                base_dir,
                &format!("[后端] 备份旧文件失败（可能 Java 进程未完全退出）: {}", e),
            );
            let _ = fs::remove_file(&tmp_jar_path);
            return;
        }
        log(
            base_dir,
            &format!("[后端] 已备份旧版本至: {}", target_backup.display()),
        );
        backup_file_path = Some(target_backup);
    }

    if let Err(e) = fs::rename(&tmp_jar_path, &local_jar_path) {
        log(
            base_dir,
            &format!("[后端] 替换新文件失败: {}，尝试回滚旧版本...", e),
        );
        if let Some(bak) = backup_file_path {
            let _ = fs::rename(bak, &local_jar_path);
        }
        return;
    }

    cleanup_old_jar_backups(base_dir, &backup_dir_path, cfg.max_backups);

    if !cfg.start_cmd.trim().is_empty() {
        log(base_dir, &format!("[后端] 正在打开新窗口启动: {}", cfg.start_cmd));
        match start_java_process(base_dir, cfg) {
            Ok(_) => log(base_dir, "[后端] 升级并重启完成！"),
            Err(e) => log(base_dir, &format!("[后端] {}", e)),
        }
    } else {
        log(base_dir, "[后端] 升级完成（未配置 start_cmd）。");
    }
}

fn check_and_upgrade_frontend(base_dir: &Path, cfg: &Config) {
    if !cfg.enable_frontend {
        return;
    }

    let front_dir = if cfg.frontend_base_dir.trim().is_empty() {
        base_dir.to_path_buf()
    } else {
        PathBuf::from(cfg.frontend_base_dir.trim())
    };

    let remote_md5 = match get_remote_md5(cfg, &cfg.remote_zip) {
        Ok(m) => m,
        Err(e) => {
            log(base_dir, &format!("[前端] 检查跳过: {}", e));
            return;
        }
    };

    let local_zip_path = front_dir.join(&cfg.local_zip);
    let local_dist_path = front_dir.join(&cfg.local_dist_dir);
    let local_md5 = get_local_md5(&local_zip_path);

    if local_md5.as_deref() == Some(remote_md5.as_str()) && local_dist_path.exists() {
        return;
    }

    log(
        base_dir,
        &format!(
            "[前端] 检测到新版本！本地: {:?} -> 远端: {}",
            local_md5, remote_md5
        ),
    );

    if cfg.stability_wait_secs > 0 {
        thread::sleep(Duration::from_secs(cfg.stability_wait_secs));
        match get_remote_md5(cfg, &cfg.remote_zip) {
            Ok(recheck) if recheck == remote_md5 => {}
            _ => {
                log(
                    base_dir,
                    "[前端] 远端文件仍在上传变化中，本次跳过，等待下一轮检查。",
                );
                return;
            }
        }
    }

    let tmp_zip_path = front_dir.join("dist.downloading.zip");
    log(base_dir, "[前端] 开始下载 dist.zip 到临时文件...");
    if let Err(e) = download_file(cfg, &cfg.remote_zip, &tmp_zip_path, "前端 zip") {
        log(base_dir, &format!("[前端] {}", e));
        let _ = fs::remove_file(&tmp_zip_path);
        return;
    }

    if get_local_md5(&tmp_zip_path).as_deref() != Some(remote_md5.as_str()) {
        log(base_dir, "[前端] 下载后的 dist.zip MD5 校验不通过，放弃本次升级。");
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
            log(
                base_dir,
                &format!("[前端] 备份旧 dist 目录失败（可能文件被占用）: {}", e),
            );
            let _ = fs::remove_file(&tmp_zip_path);
            return;
        }
        log(
            base_dir,
            &format!("[前端] 已备份旧目录至: {}", target_backup.display()),
        );
        backup_dist_path = Some(target_backup);
    }

    if local_zip_path.exists() {
        let _ = fs::remove_file(&local_zip_path);
    }
    if let Err(e) = fs::rename(&tmp_zip_path, &local_zip_path) {
        log(base_dir, &format!("[前端] 替换 dist.zip 失败: {}", e));
        if let Some(bak) = backup_dist_path {
            let _ = fs::rename(bak, &local_dist_path);
        }
        return;
    }

    log(base_dir, "[前端] 正在解压 dist.zip ...");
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
            log(
                base_dir,
                &format!(
                    "[前端] 解压失败或解压后未找到 {} 目录: {}",
                    cfg.local_dist_dir,
                    err.trim()
                ),
            );
        }
        Err(e) => {
            log(base_dir, &format!("[前端] 调用 PowerShell 解压失败: {}", e));
        }
    }

    if !unzip_ok {
        log(base_dir, "[前端] 尝试回滚旧版 dist 目录...");
        let _ = fs::remove_dir_all(&local_dist_path);
        if let Some(bak) = backup_dist_path {
            let _ = fs::rename(bak, &local_dist_path);
        }
        return;
    }

    cleanup_old_dist_backups(base_dir, &backup_dir_path, &cfg.local_dist_dir, cfg.max_backups);
    log(
        base_dir,
        &format!("[前端] 升级完成: {}", local_dist_path.display()),
    );
}

fn main() {
    #[cfg(windows)]
    unsafe {
        SetConsoleOutputCP(65001);
        SetConsoleCP(65001);
    }

    let base_dir = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let cfg_path = base_dir.join("config.toml");
    let cfg_text = match fs::read_to_string(&cfg_path) {
        Ok(t) => t,
        Err(e) => {
            log(
                &base_dir,
                &format!("启动失败：无法读取配置文件 {} ({})", cfg_path.display(), e),
            );
            pause_before_exit();
            std::process::exit(1);
        }
    };

    let cfg: Config = match toml::from_str(&cfg_text) {
        Ok(c) => c,
        Err(e) => {
            log(&base_dir, &format!("启动失败：config.toml 格式错误: {}", e));
            pause_before_exit();
            std::process::exit(1);
        }
    };

    log(
        &base_dir,
        &format!(
            "ktg-updater 命令行自动升级服务已启动 | 服务器: {}@{} | 后端: {} | 前端: {} | 轮询间隔: {} 秒",
            cfg.username,
            cfg.remote_host,
            if cfg.enable_backend { "开" } else { "关" },
            if cfg.enable_frontend { "开" } else { "关" },
            cfg.check_interval_secs
        ),
    );

    let interval = cfg.check_interval_secs.max(5);
    loop {
        check_and_upgrade_backend(&base_dir, &cfg);
        check_and_upgrade_frontend(&base_dir, &cfg);
        thread::sleep(Duration::from_secs(interval));
    }
}
