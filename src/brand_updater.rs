//! SecureDesk: 自建更新服务端的静默内嵌下载 + 自升级通道。
//!
//! 官方 1.5.5 的 verified update 依赖 GitHub release 上的
//! `rustdesk-update.json` / `.sig` 与官方 ed25519 签名，自建服务端不提供。
//! 这里在客户端内完成「拼文件名 → 跟随 302 下载 → 本地计算 sha256/size
//! → 复用官方静默安装基础设施」，全程不推 Flutter 事件、不弹任何 UI。
//! sha256/size 由本地下载结果计算，仅用于通过官方 `update_to_verified`
//! 的完整性校验（等价于 1.5.0 的本地校验），不是签名验证。

use hbb_common::{bail, log, ResultType};
use std::{
    io::{Read, Write},
    path::PathBuf,
    sync::Mutex,
};

use crate::common::BRAND_UPDATE_TAG_PREFIX;

const BRAND_DOWNLOAD_PREFIX: &str = "https://securedesk.vlanl.com/up/securedesk/version/download/";
const MAX_UPDATE_FILE_SIZE: u64 = 512 * 1024 * 1024;
const READ_BUFFER_SIZE: usize = 64 * 1024;

lazy_static::lazy_static! {
    /// 同一版本在进程内只尝试一次，避免 `check_software_update` 与
    /// `updater::check_update` 两条触发路径重复下载/安装。
    static ref ATTEMPTED_VERSION: Mutex<Option<String>> = Mutex::new(None);
}

/// 由 `process_software_update_check_response` 在确认有新版本后调用。
/// 只对自建服务端的品牌 tag URL 生效；官方 GitHub release URL 不走这里。
pub fn start_silent_update(update_url: &str, version: &str) {
    if !crate::is_custom_client() || !update_url.starts_with(BRAND_UPDATE_TAG_PREFIX) {
        return;
    }
    {
        let mut attempted = ATTEMPTED_VERSION.lock().unwrap();
        if attempted.as_deref() == Some(version) {
            return;
        }
        *attempted = Some(version.to_owned());
    }
    let version = version.to_owned();
    std::thread::spawn(move || {
        if let Err(err) = do_silent_update(&version) {
            log::error!("[silent-update] {err}");
        }
    });
}

fn do_silent_update(version: &str) -> ResultType<()> {
    let Some(file_name) = update_file_name(version) else {
        bail!("unsupported platform or arch for silent update");
    };
    let url = format!("{BRAND_DOWNLOAD_PREFIX}{version}/{file_name}");
    log::info!("[silent-update] downloading {url}");
    let (path, size, sha256) = download_update_file(&url, &file_name)?;
    log::info!("[silent-update] downloaded {size} bytes, sha256 {sha256}");
    let result = install_update_file(&path, size, &sha256);
    // 官方安装链已把文件复制到受保护副本并等待安装完成，原始临时文件可安全删除。
    if let Err(err) = std::fs::remove_file(&path) {
        log::warn!(
            "[silent-update] failed to remove temp file {:?}: {}",
            path,
            err
        );
    }
    result
}

/// 与 `flutter_ffi.rs` 的 `download-file-` 分支保持同一套命名规则，
/// 服务端 `download.php` 按文件名检测平台后 302 跳转到实际下载地址。
fn update_file_name(version: &str) -> Option<String> {
    let app = crate::common::get_app_name().to_lowercase();
    #[cfg(target_os = "windows")]
    {
        let arch = match std::env::consts::ARCH {
            "x86_64" => "x86_64",
            "aarch64" => "aarch64",
            _ => return None,
        };
        let ext = match crate::platform::windows::is_msi_installed() {
            Ok(true) => "msi",
            Ok(false) => "exe",
            Err(err) => {
                log::warn!("[silent-update] failed to detect msi install: {err}");
                return None;
            }
        };
        Some(format!("{app}-{version}-{arch}.{ext}"))
    }
    #[cfg(target_os = "macos")]
    {
        let arch = match std::env::consts::ARCH {
            "x86_64" => "x86_64",
            "aarch64" => "aarch64",
            _ => return None,
        };
        Some(format!("{app}-{version}-{arch}.dmg"))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (app, version);
        None
    }
}

fn download_update_file(url: &str, file_name: &str) -> ResultType<(PathBuf, u64, String)> {
    let client = crate::hbbs_http::create_http_client_with_url_strict(url)?;
    let mut response = client.get(url).send()?.error_for_status()?;
    let path = std::env::temp_dir().join(file_name);
    let mut file = std::fs::File::create(&path)?;
    let mut buffer = vec![0u8; READ_BUFFER_SIZE];
    let mut size = 0u64;
    loop {
        let count = response.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        size = size
            .checked_add(count as u64)
            .ok_or_else(|| hbb_common::anyhow::anyhow!("update file size overflow"))?;
        if size > MAX_UPDATE_FILE_SIZE {
            bail!("update file exceeds {MAX_UPDATE_FILE_SIZE} bytes");
        }
        file.write_all(&buffer[..count])?;
    }
    file.flush()?;
    drop(file);
    if size == 0 {
        let _ = std::fs::remove_file(&path);
        bail!("downloaded update file is empty");
    }
    let mut read_file = std::fs::File::open(&path)?;
    let sha256 = crate::update_hash::sha256_reader_hex(&mut read_file)?;
    Ok((path, size, sha256))
}

fn install_update_file(path: &PathBuf, size: u64, sha256: &str) -> ResultType<()> {
    let Some(p) = path.to_str() else {
        bail!("invalid update file path: {}", path.display());
    };
    #[cfg(target_os = "windows")]
    {
        if p.ends_with(".msi") {
            // `quiet=true` → msiexec /qn LAUNCH_TRAY_APP=N，无 UI。
            // 自定义客户端需先按官方流程处理暂存目录。
            let staging = crate::platform::windows::get_custom_client_staging_dir();
            crate::platform::windows::handle_custom_client_staging_dir_before_update(&staging)?;
            return crate::platform::update_me_msi(p, sha256, true);
        }
        // `--update` 静默安装 + 受保护副本，由官方 run_cmds 等待完成。
        return crate::platform::update_to_verified(p, sha256, size);
    }
    #[cfg(target_os = "macos")]
    {
        return crate::platform::macos::update_to_verified_dmg(p, sha256, Some(size));
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (p, size, sha256);
        bail!("silent update is only supported on Windows and macOS")
    }
}
