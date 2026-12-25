use chrono::Local;
use serde::Deserialize;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

const MAX_LOG_SIZE_BYTES: u64 = 10 * 1024 * 1024; // 10MB 日志轮转

#[derive(Debug, Deserialize)]
struct Config {
    remote_host: String,
    username: String,
    remote_jar: String,
    private_key: String,
    local_jar: String,
    backup_dir: String,
    #[serde(default = "default_max_backups")]
    max_backups: usize,
    #[serde(default = "default_interval")]
    check_interval_secs: u64,
    #[serde(default = "default_stability_wait")]
    stability_wait_secs: u64,
    #[serde(default)]
    start_cmd: String,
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

fn get_local_md5(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    Some(format!("{:x}", md5::compute(bytes)))
}

fn get_remote_md5(cfg: &Config) -> Result<String, String> {
    let target = format!("{}@{}", cfg.username, cfg.remote_host);
    let remote_cmd = format!("md5sum \"{}\"", cfg.remote_jar);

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

fn download_jar(cfg: &Config, tmp_path: &Path) -> Result<(), String> {
    let remote = format!("{}@{}:{}", cfg.username, cfg.remote_host, cfg.remote_jar);
    let tmp_str = tmp_path.to_string_lossy().to_string();

    let output = new_hidden_command("scp")
        .args([
            "-i",
            &cfg.private_key,
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=15",
            "-o",
            "StrictHostKeyChecking=no",
            &remote,
            &tmp_str,
        ])
        .output()
        .map_err(|e| format!("执行 scp 命令失败: {}", e))?;

    if output.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&output.stderr);
        Err(format!(
            "scp 下载失败（退出码 {:?}）: {}",
            output.status.code(),
            err.trim()
        ))
    }
}

fn stop_java_process(base_dir: &Path, jar_name: &str) {
    // 1. 优先尝试 jps + taskkill（与原 download-plt.bat 逻辑一致）
    let mut killed = false;
    if let Ok(output) = new_hidden_command("jps").arg("-l").output() {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let target_lower = jar_name.to_lowercase();
            for line in stdout.lines() {
                if line.to_lowercase().contains(&target_lower) {
                    if let Some(pid) = line.split_whitespace().next() {
                        log(base_dir, &format!("  通过 jps 结束 PID {}", pid));
                        let _ = new_hidden_command("taskkill")
                            .args(["/F", "/PID", pid])
                            .status();
                        killed = true;
                    }
                }
            }
        }
    }

    // 2. 兜底使用 PowerShell 精准匹配命令行（覆盖 java.exe 和 javaw.exe）
    if !killed {
        let ps_script = format!(
            "$procs = Get-CimInstance Win32_Process | Where-Object {{ ($_.Name -eq 'java.exe' -or $_.Name -eq 'javaw.exe') -and $_.CommandLine -like '*{}*' }}; foreach ($p in $procs) {{ Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue }}",
            jar_name
        );
        let _ = new_hidden_command("powershell")
            .args(["-NoProfile", "-Command", &ps_script])
            .status();
    }

    // 等待操作系统释放 jar 文件句柄
    thread::sleep(Duration::from_secs(2));
}

fn start_java_process(base_dir: &Path, start_cmd: &str) -> Result<(), String> {
    if start_cmd.trim().is_empty() {
        return Ok(());
    }
    new_hidden_command("cmd")
        .current_dir(base_dir)
        .args(["/C", "start", "", "/B", start_cmd])
        .spawn()
        .map_err(|e| format!("启动新进程失败: {}", e))?;
    Ok(())
}

fn cleanup_old_backups(base_dir: &Path, backup_dir: &Path, max_backups: usize) {
    if max_backups == 0 {
        return;
    }
    let Ok(entries) = fs::read_dir(backup_dir) else {
        return;
    };

    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension().and_then(|s| s.to_str()) == Some("jar")
        })
        .collect();

    if files.len() <= max_backups {
        return;
    }

    // 文件名包含 yyyyMMdd_HHmmss，按文件名降序排序，最新在前
    files.sort_by(|a, b| b.file_name().cmp(&a.file_name()));

    for old_file in files.into_iter().skip(max_backups) {
        if fs::remove_file(&old_file).is_ok() {
            log(
                base_dir,
                &format!("已清理历史旧备份: {}", old_file.display()),
            );
        }
    }
}

fn check_and_upgrade(base_dir: &Path, cfg: &Config) {
    let remote_md5 = match get_remote_md5(cfg) {
        Ok(m) => m,
        Err(e) => {
            log(base_dir, &format!("检查跳过: {}", e));
            return;
        }
    };

    let local_jar_path = base_dir.join(&cfg.local_jar);
    let local_md5 = get_local_md5(&local_jar_path);

    if local_md5.as_deref() == Some(remote_md5.as_str()) {
        return; // 版本一致，静默跳过
    }

    log(
        base_dir,
        &format!(
            "检测到新版本！本地 MD5: {:?} -> 远端 MD5: {}",
            local_md5, remote_md5
        ),
    );

    // 防半包保护：等待几秒后再次确认远端 MD5 稳定
    if cfg.stability_wait_secs > 0 {
        thread::sleep(Duration::from_secs(cfg.stability_wait_secs));
        match get_remote_md5(cfg) {
            Ok(recheck) if recheck == remote_md5 => {}
            _ => {
                log(base_dir, "远端文件仍在上传变化中，本次跳过，等待下一轮检查。");
                return;
            }
        }
    }

    // 1. 先下载到临时文件（避免下载失败导致现网服务中断）
    let tmp_jar_path = base_dir.join(format!("{}.tmp", cfg.local_jar));
    log(base_dir, "开始下载新版本到临时文件...");
    if let Err(e) = download_jar(cfg, &tmp_jar_path) {
        log(base_dir, &e);
        let _ = fs::remove_file(&tmp_jar_path);
        return;
    }

    // 2. 校验临时文件 MD5 完整性
    if get_local_md5(&tmp_jar_path).as_deref() != Some(remote_md5.as_str()) {
        log(base_dir, "下载后的文件 MD5 校验不通过，放弃本次升级。");
        let _ = fs::remove_file(&tmp_jar_path);
        return;
    }

    // 3. 停止本机旧进程
    log(base_dir, &format!("停止运行中的 {} ...", cfg.local_jar));
    stop_java_process(base_dir, &cfg.local_jar);

    // 4. 备份旧 jar 到 version\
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
                &format!("备份旧文件失败（可能 Java 进程未完全退出）: {}", e),
            );
            let _ = fs::remove_file(&tmp_jar_path);
            return;
        }
        log(
            base_dir,
            &format!("已备份旧版本至: {}", target_backup.display()),
        );
        backup_file_path = Some(target_backup);
    }

    // 5. 替换为新 jar（失败则自动回滚旧包）
    if let Err(e) = fs::rename(&tmp_jar_path, &local_jar_path) {
        log(base_dir, &format!("替换新文件失败: {}，尝试回滚旧版本...", e));
        if let Some(bak) = backup_file_path {
            let _ = fs::rename(bak, &local_jar_path);
        }
        return;
    }

    // 6. 清理超出保留数量的旧备份
    cleanup_old_backups(base_dir, &backup_dir_path, cfg.max_backups);

    // 7. 启动新版本
    if !cfg.start_cmd.trim().is_empty() {
        log(base_dir, &format!("正在启动新版本: {}", cfg.start_cmd));
        match start_java_process(base_dir, &cfg.start_cmd) {
            Ok(_) => log(base_dir, "升级并重启完成！"),
            Err(e) => log(base_dir, &e),
        }
    } else {
        log(base_dir, "升级完成（未配置 start_cmd，跳过自动启动）。");
    }
}

fn main() {
    // 锁定基准目录为 exe 所在目录，避免任务计划程序启动时路径错乱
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
            std::process::exit(1);
        }
    };

    let cfg: Config = match toml::from_str(&cfg_text) {
        Ok(c) => c,
        Err(e) => {
            log(&base_dir, &format!("启动失败：config.toml 格式错误: {}", e));
            std::process::exit(1);
        }
    };

    log(
        &base_dir,
        &format!(
            "ktg-updater 自动升级服务已启动 | 目标: {}@{}:{} | 轮询间隔: {} 秒",
            cfg.username, cfg.remote_host, cfg.remote_jar, cfg.check_interval_secs
        ),
    );

    loop {
        check_and_upgrade(&base_dir, &cfg);
        thread::sleep(Duration::from_secs(cfg.check_interval_secs));
    }
}
