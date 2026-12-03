use parking_lot::Mutex;
use rd_core::{unix_ms, AppConfig, NetworkMode, ProxyMode};
use rd_platform_windows::sysinfo::{launch_windows_installer, WindowsInstallerKind};
use rd_session::RemoteDesktopNode;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tokio::io::AsyncWriteExt;
use tracing::{info, warn};

pub const GITHUB_REPO: &str = "wy32428011/remote-desktop";
pub const DEFAULT_MANIFEST_URL: &str =
    "https://github.com/wy32428011/remote-desktop/releases/latest/download/latest.json";
pub const DEFAULT_GITHUB_API_URL: &str =
    "https://api.github.com/repos/wy32428011/remote-desktop/releases/latest";
pub const DEFAULT_RELEASES_PAGE_URL: &str =
    "https://github.com/wy32428011/remote-desktop/releases";

const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
const MAX_INSTALLER_BYTES: u64 = 512 * 1024 * 1024;
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(120);
const PROGRESS_EMIT_MIN_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdatePhase {
    Idle,
    Checking,
    UpToDate,
    Available,
    Downloading,
    Verifying,
    Installing,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailableUpdateInfo {
    pub version: String,
    pub tag: String,
    pub pub_date: Option<String>,
    pub release_url: String,
    pub notes: String,
    pub filename: String,
    pub download_url: String,
    pub sha256: String,
    pub size: u64,
    pub installer_kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateStateSnapshot {
    pub phase: UpdatePhase,
    pub current_version: String,
    pub installed_bundle_kind: String,
    pub last_checked_unix_ms: Option<u64>,
    pub available: Option<AvailableUpdateInfo>,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub progress_percent: f32,
    pub cached_installer_ready: bool,
    pub error: Option<String>,
    pub is_auto_prompt_suppressed: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct ReleaseManifest {
    #[serde(default)]
    schema_version: Option<u32>,
    version: String,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    pub_date: Option<String>,
    #[serde(default)]
    release_url: Option<String>,
    #[serde(default)]
    notes: Option<String>,
    platforms: HashMap<String, ReleasePlatformAsset>,
}

#[derive(Debug, Clone, Deserialize)]
struct ReleasePlatformAsset {
    url: String,
    sha256: String,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    installer_kind: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct GithubReleaseApi {
    tag_name: String,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GithubReleaseAsset>,
}

#[derive(Debug, Clone, Deserialize)]
struct GithubReleaseAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

#[derive(Clone, Copy)]
enum UrlSecurityPolicy {
    GitHubHttpsOnly,
    #[cfg(test)]
    AllowLoopbackHttpForTest,
}

struct InFlightGuard<'a>(&'a AtomicBool);

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub fn detect_installed_bundle_kind() -> &'static str {
    #[cfg(target_os = "android")]
    {
        return "apk";
    }
    #[cfg(target_os = "ios")]
    {
        return "ipa";
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        match tauri::utils::platform::bundle_type() {
            Some(tauri::utils::config::BundleType::Msi) => "msi",
            Some(tauri::utils::config::BundleType::Nsis) => "nsis",
            Some(tauri::utils::config::BundleType::App) => "dmg",
            Some(tauri::utils::config::BundleType::Deb) => "deb",
            Some(tauri::utils::config::BundleType::Rpm) => "rpm",
            Some(tauri::utils::config::BundleType::AppImage) => "appimage",
            _ => {
                if cfg!(target_os = "macos") {
                    "dmg"
                } else if cfg!(target_os = "linux") {
                    "appimage"
                } else {
                    "portable"
                }
            }
        }
    }
}

pub fn validate_github_https_url(raw: &str) -> anyhow::Result<url::Url> {
    let parsed = url::Url::parse(raw.trim())
        .map_err(|e| anyhow::anyhow!("解析更新 URL 失败: {e}"))?;
    if parsed.scheme() != "https" {
        return Err(anyhow::anyhow!("更新链接必须使用 HTTPS 协议"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(anyhow::anyhow!("更新链接不允许携带认证凭据"));
    }
    if parsed.port().is_some() {
        return Err(anyhow::anyhow!("更新链接不允许指定非标准端口"));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("更新链接缺少主机名"))?
        .to_ascii_lowercase();
    let allowed = host == "github.com"
        || host == "api.github.com"
        || (host.ends_with(".github.com") && !host.starts_with('.'))
        || (host.ends_with(".githubusercontent.com") && !host.starts_with('.'));
    if !allowed {
        return Err(anyhow::anyhow!("更新链接域名不在 GitHub 白名单中: {host}"));
    }
    Ok(parsed)
}

pub fn validate_release_page_url(raw: &str) -> anyhow::Result<url::Url> {
    let parsed = validate_github_https_url(raw)?;
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    if host != "github.com" {
        return Err(anyhow::anyhow!("仅允许打开 github.com 发布页面"));
    }
    let expected = format!("/{GITHUB_REPO}/releases");
    let path = parsed.path();
    if path != expected && !path.starts_with(&format!("{expected}/")) {
        return Err(anyhow::anyhow!("目标链接不属于当前仓库的 Releases 页面"));
    }
    Ok(parsed)
}

fn validate_url_with_policy(raw: &str, policy: UrlSecurityPolicy) -> anyhow::Result<url::Url> {
    match policy {
        UrlSecurityPolicy::GitHubHttpsOnly => validate_github_https_url(raw),
        #[cfg(test)]
        UrlSecurityPolicy::AllowLoopbackHttpForTest => {
            let parsed = url::Url::parse(raw.trim())
                .map_err(|e| anyhow::anyhow!("解析测试 URL 失败: {e}"))?;
            if parsed.scheme() == "http" && parsed.host_str() == Some("127.0.0.1") {
                return Ok(parsed);
            }
            validate_github_https_url(raw)
        }
    }
}

pub fn validate_installer_filename(name: &str, kind: &str) -> anyhow::Result<()> {
    if name.is_empty() || name.len() > 200 {
        return Err(anyhow::anyhow!("安装包文件名长度非法"));
    }
    if name.contains("..")
        || name
            .chars()
            .any(|c| matches!(c, '/' | '\\' | ':' | '"' | '\0') || c.is_control())
    {
        return Err(anyhow::anyhow!("安装包文件名包含非法路径或控制字符"));
    }
    let lower = name.to_ascii_lowercase();
    match kind {
        "nsis" if lower.ends_with(".exe") => Ok(()),
        "msi" if lower.ends_with(".msi") => Ok(()),
        "dmg" if lower.ends_with(".dmg") => Ok(()),
        "appimage" if lower.ends_with(".appimage") => Ok(()),
        "deb" if lower.ends_with(".deb") => Ok(()),
        "rpm" if lower.ends_with(".rpm") => Ok(()),
        "apk" if lower.ends_with(".apk") => Ok(()),
        "aab" if lower.ends_with(".aab") => Ok(()),
        "ipa" if lower.ends_with(".ipa") => Ok(()),
        "nsis" => Err(anyhow::anyhow!("NSIS 安装包文件名必须以 .exe 结尾")),
        "msi" => Err(anyhow::anyhow!("MSI 安装包文件名必须以 .msi 结尾")),
        other => Err(anyhow::anyhow!("不支持的安装包类型: {other}")),
    }
}

pub fn validate_sha256_hex(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.len() != 64 || !trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(anyhow::anyhow!("SHA-256 摘要格式无效"));
    }
    Ok(trimmed.to_ascii_lowercase())
}

pub fn verify_installer_magic(prefix: &[u8], kind: WindowsInstallerKind) -> bool {
    match kind {
        WindowsInstallerKind::Nsis => prefix.len() >= 2 && &prefix[..2] == b"MZ",
        WindowsInstallerKind::Msi => {
            prefix.len() >= 8
                && prefix[..8] == [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]
        }
    }
}

pub fn parse_release_version(raw: &str) -> anyhow::Result<semver::Version> {
    let normalized = raw.trim().trim_start_matches(['v', 'V']);
    semver::Version::parse(normalized)
        .map_err(|e| anyhow::anyhow!("版本号格式无效 ({raw}): {e}"))
}

fn installer_kind_from_str(raw: &str) -> anyhow::Result<WindowsInstallerKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "nsis" => Ok(WindowsInstallerKind::Nsis),
        "msi" => Ok(WindowsInstallerKind::Msi),
        other => Err(anyhow::anyhow!("不支持的安装包类型: {other}")),
    }
}

fn build_http_client(proxy_mode: ProxyMode, policy: UrlSecurityPolicy) -> anyhow::Result<reqwest::Client> {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let redirect_policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("更新请求重定向次数过多");
        }
        match validate_url_with_policy(attempt.url().as_str(), policy) {
            Ok(_) => attempt.follow(),
            Err(e) => attempt.error(format!("拦截不安全的重定向目标: {e}")),
        }
    });

    let mut builder = reqwest::Client::builder()
        .user_agent(format!("RemoteDesktop/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600))
        .redirect(redirect_policy);

    if proxy_mode == ProxyMode::Direct {
        builder = builder.no_proxy();
    }

    builder
        .build()
        .map_err(|e| anyhow::anyhow!("初始化 HTTP 更新客户端失败: {e}"))
}

async fn read_bounded_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(anyhow::anyhow!("响应体积超出上限 ({len} bytes)"));
        }
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| anyhow::anyhow!("读取响应内容失败: {e}"))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(anyhow::anyhow!("响应体积超出 {max_bytes} 字节限制"));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

pub fn parse_sha256sums(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let Some(hash_part) = parts.next() else {
            continue;
        };
        let Some(rest) = parts.next() else {
            continue;
        };
        let Ok(hash) = validate_sha256_hex(hash_part) else {
            continue;
        };
        let filename = rest.trim().trim_start_matches('*').trim();
        let lower = filename.to_ascii_lowercase();
        let kind = if lower.ends_with(".exe") {
            "nsis"
        } else if lower.ends_with(".msi") {
            "msi"
        } else {
            continue;
        };
        if validate_installer_filename(filename, kind).is_ok() {
            map.insert(filename.to_string(), hash);
        }
    }
    map
}

fn build_manifest_from_github_api(
    api: GithubReleaseApi,
    sums: &HashMap<String, String>,
    policy: UrlSecurityPolicy,
) -> anyhow::Result<ReleaseManifest> {
    if api.draft || api.prerelease {
        return Err(anyhow::anyhow!("跳过草稿或预发布版本"));
    }
    let parsed_ver = parse_release_version(&api.tag_name)?;
    let version = parsed_ver.to_string();
    let tag = if api.tag_name.trim().starts_with('v') {
        api.tag_name.trim().to_string()
    } else {
        format!("v{version}")
    };

    let mut platforms = HashMap::new();
    let mut fallback_nsis: Option<ReleasePlatformAsset> = None;
    let mut fallback_msi: Option<ReleasePlatformAsset> = None;

    for asset in api.assets {
        let lower = asset.name.to_ascii_lowercase();
        let kind = if lower.ends_with("-setup.exe") || lower.ends_with(".exe") {
            "nsis"
        } else if lower.ends_with(".msi") {
            "msi"
        } else {
            continue;
        };
        if validate_installer_filename(&asset.name, kind).is_err() {
            continue;
        }
        if validate_url_with_policy(&asset.browser_download_url, policy).is_err() {
            continue;
        }
        let Some(sha256) = sums.get(&asset.name) else {
            continue;
        };
        if asset.size == 0 || asset.size > MAX_INSTALLER_BYTES {
            continue;
        }
        let item = ReleasePlatformAsset {
            url: asset.browser_download_url,
            sha256: sha256.clone(),
            filename: Some(asset.name),
            size: Some(asset.size),
            installer_kind: Some(kind.to_string()),
        };
        if kind == "nsis" && fallback_nsis.is_none() {
            fallback_nsis = Some(item.clone());
        } else if kind == "msi" && fallback_msi.is_none() {
            fallback_msi = Some(item.clone());
        }
    }

    if let Some(ref nsis) = fallback_nsis {
        platforms.insert("windows-x86_64-nsis".to_string(), nsis.clone());
    }
    if let Some(ref msi) = fallback_msi {
        platforms.insert("windows-x86_64-msi".to_string(), msi.clone());
    }
    if let Some(default_asset) = fallback_nsis.or(fallback_msi) {
        platforms.insert("windows-x86_64".to_string(), default_asset);
    }

    if platforms.is_empty() {
        return Err(anyhow::anyhow!(
            "GitHub Release 中缺少经过 SHA256SUMS.txt 校验的 Windows 安装包"
        ));
    }

    Ok(ReleaseManifest {
        schema_version: Some(1),
        version,
        tag: Some(tag),
        pub_date: api.published_at,
        release_url: api.html_url,
        notes: api.body,
        platforms,
    })
}

fn select_platform_asset<'a>(
    manifest: &'a ReleaseManifest,
    installed_bundle_kind: &str,
) -> Option<(&'static str, &'a ReleasePlatformAsset)> {
    let candidates: &[&str] = if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            &["macos-aarch64-dmg", "macos-universal-dmg", "macos-aarch64"]
        } else {
            &["macos-x86_64-dmg", "macos-universal-dmg", "macos-x86_64"]
        }
    } else if cfg!(target_os = "linux") {
        match installed_bundle_kind {
            "deb" => &["linux-x86_64-deb", "linux-x86_64-appimage", "linux-x86_64"],
            "rpm" => &["linux-x86_64-rpm", "linux-x86_64-appimage", "linux-x86_64"],
            _ => &["linux-x86_64-appimage", "linux-x86_64-deb", "linux-x86_64"],
        }
    } else if cfg!(target_os = "android") {
        &["android-universal-apk", "android-aarch64-apk", "android-universal-aab"]
    } else if cfg!(target_os = "ios") {
        &["ios-arm64-ipa", "ios-arm64"]
    } else {
        match installed_bundle_kind {
            "msi" => &["windows-x86_64-msi", "windows-x86_64"],
            "nsis" => &["windows-x86_64-nsis", "windows-x86_64"],
            _ => &["windows-x86_64", "windows-x86_64-nsis", "windows-x86_64-msi"],
        }
    };
    for key in candidates {
        if let Some(asset) = manifest.platforms.get(*key) {
            return Some((*key, asset));
        }
    }
    None
}

fn normalize_available_update(
    manifest: ReleaseManifest,
    installed_bundle_kind: &str,
    policy: UrlSecurityPolicy,
) -> anyhow::Result<Option<AvailableUpdateInfo>> {
    if let Some(sv) = manifest.schema_version {
        if sv != 1 {
            return Err(anyhow::anyhow!("不支持的更新清单格式版本: {sv}"));
        }
    }
    let current_ver = parse_release_version(env!("CARGO_PKG_VERSION"))?;
    let remote_ver = parse_release_version(&manifest.version)?;
    if remote_ver <= current_ver {
        return Ok(None);
    }

    let (platform_key, asset) = select_platform_asset(&manifest, installed_bundle_kind)
        .ok_or_else(|| anyhow::anyhow!("远端更新清单未提供适用于 Windows x64 的安装包"))?;

    let download_url = validate_url_with_policy(&asset.url, policy)?.to_string();
    let sha256 = validate_sha256_hex(&asset.sha256)?;

    let derived_filename = asset
        .filename
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            url::Url::parse(&download_url).ok().and_then(|u| {
                u.path_segments()
                    .and_then(|mut segs| segs.next_back())
                    .map(str::to_string)
            })
        })
        .ok_or_else(|| anyhow::anyhow!("更新清单缺少安装包文件名"))?;

    let kind = if let Some(ref explicit_kind) = asset.installer_kind {
        match explicit_kind.trim().to_ascii_lowercase().as_str() {
            "nsis" => "nsis",
            "msi" => "msi",
            "dmg" => "dmg",
            "appimage" => "appimage",
            "deb" => "deb",
            "rpm" => "rpm",
            "apk" => "apk",
            "aab" => "aab",
            "ipa" => "ipa",
            other => return Err(anyhow::anyhow!("更新清单包含未知安装包类型: {other}")),
        }
    } else if platform_key.ends_with("-msi")
        || derived_filename.to_ascii_lowercase().ends_with(".msi")
    {
        "msi"
    } else if platform_key.ends_with("-dmg")
        || derived_filename.to_ascii_lowercase().ends_with(".dmg")
    {
        "dmg"
    } else if platform_key.ends_with("-appimage")
        || derived_filename.to_ascii_lowercase().ends_with(".appimage")
    {
        "appimage"
    } else if platform_key.ends_with("-deb")
        || derived_filename.to_ascii_lowercase().ends_with(".deb")
    {
        "deb"
    } else if platform_key.ends_with("-rpm")
        || derived_filename.to_ascii_lowercase().ends_with(".rpm")
    {
        "rpm"
    } else if platform_key.ends_with("-apk")
        || derived_filename.to_ascii_lowercase().ends_with(".apk")
    {
        "apk"
    } else if platform_key.ends_with("-ipa")
        || derived_filename.to_ascii_lowercase().ends_with(".ipa")
    {
        "ipa"
    } else {
        "nsis"
    };

    validate_installer_filename(&derived_filename, kind)?;
    let size = asset.size.unwrap_or(0);
    if size > MAX_INSTALLER_BYTES {
        return Err(anyhow::anyhow!("声明的安装包体积超出安全限制"));
    }

    let tag = manifest
        .tag
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| format!("v{remote_ver}"));
    let release_url = match manifest.release_url {
        Some(ref raw) if !raw.trim().is_empty() => {
            if matches!(policy, UrlSecurityPolicy::GitHubHttpsOnly) {
                validate_release_page_url(raw)?.to_string()
            } else {
                raw.trim().to_string()
            }
        }
        _ => format!("{DEFAULT_RELEASES_PAGE_URL}/tag/{tag}"),
    };

    Ok(Some(AvailableUpdateInfo {
        version: remote_ver.to_string(),
        tag,
        pub_date: manifest.pub_date,
        release_url,
        notes: manifest.notes.unwrap_or_default(),
        filename: derived_filename,
        download_url,
        sha256,
        size,
        installer_kind: kind.to_string(),
    }))
}

fn verify_installer_file_sync(path: &Path, info: &AvailableUpdateInfo) -> anyhow::Result<bool> {
    if !path.is_file() {
        return Ok(false);
    }
    let meta = std::fs::metadata(path)?;
    let len = meta.len();
    if len == 0 || len > MAX_INSTALLER_BYTES {
        return Ok(false);
    }
    if info.size > 0 && len != info.size {
        return Ok(false);
    }
    let kind = installer_kind_from_str(&info.installer_kind)?;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut prefix = Vec::with_capacity(8);
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if prefix.len() < 8 {
            let take = (8 - prefix.len()).min(n);
            prefix.extend_from_slice(&buf[..take]);
        }
        hasher.update(&buf[..n]);
    }
    if !verify_installer_magic(&prefix, kind) {
        return Ok(false);
    }
    let actual_sha = hex::encode(hasher.finalize());
    Ok(actual_sha == info.sha256)
}

fn cleanup_stale_updates(dir: &Path, keep_filename: Option<&str>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if keep_filename == Some(name) {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".exe") || lower.ends_with(".msi") || lower.ends_with(".part") {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub struct UpdateManager {
    data_dir: PathBuf,
    state: Mutex<UpdateStateSnapshot>,
    operation_in_flight: AtomicBool,
}

impl UpdateManager {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            state: Mutex::new(UpdateStateSnapshot {
                phase: UpdatePhase::Idle,
                current_version: env!("CARGO_PKG_VERSION").to_string(),
                installed_bundle_kind: detect_installed_bundle_kind().to_string(),
                last_checked_unix_ms: None,
                available: None,
                downloaded_bytes: 0,
                total_bytes: None,
                progress_percent: 0.0,
                cached_installer_ready: false,
                error: None,
                is_auto_prompt_suppressed: false,
            }),
            operation_in_flight: AtomicBool::new(false),
        }
    }

    pub fn snapshot(&self) -> UpdateStateSnapshot {
        self.state.lock().clone()
    }

    fn update_and_emit(
        &self,
        app: Option<&AppHandle>,
        mutator: impl FnOnce(&mut UpdateStateSnapshot),
    ) -> UpdateStateSnapshot {
        let snap = {
            let mut guard = self.state.lock();
            mutator(&mut guard);
            guard.clone()
        };
        if let Some(app_handle) = app {
            let _ = app_handle.emit("updater:state", &snap);
        }
        snap
    }

    pub fn sync_skipped_version(
        &self,
        app: Option<&AppHandle>,
        skipped_version: &str,
    ) -> UpdateStateSnapshot {
        self.update_and_emit(app, |st| {
            st.is_auto_prompt_suppressed = !skipped_version.is_empty()
                && st
                    .available
                    .as_ref()
                    .is_some_and(|info| info.version == skipped_version);
        })
    }

    pub async fn check_for_updates(
        &self,
        app: &AppHandle,
        config: &AppConfig,
        manual: bool,
    ) -> Result<UpdateStateSnapshot, String> {
        self.check_with_endpoints(
            Some(app),
            config,
            manual,
            DEFAULT_MANIFEST_URL,
            DEFAULT_GITHUB_API_URL,
            UrlSecurityPolicy::GitHubHttpsOnly,
        )
        .await
    }

    async fn check_with_endpoints(
        &self,
        app: Option<&AppHandle>,
        config: &AppConfig,
        manual: bool,
        manifest_url: &str,
        github_api_url: &str,
        policy: UrlSecurityPolicy,
    ) -> Result<UpdateStateSnapshot, String> {
        if config.network.mode == NetworkMode::LanOnly {
            if manual {
                return Err(
                    "当前网络模式为仅局域网 (lan_only)，已禁止在线检查更新；如需检查请先在系统设置切换网络模式"
                        .to_string(),
                );
            }
            return Ok(self.snapshot());
        }

        if self
            .operation_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return if manual {
                Err("正在检查或下载更新，请稍候".to_string())
            } else {
                Ok(self.snapshot())
            };
        }
        let _guard = InFlightGuard(&self.operation_in_flight);

        let previous_snapshot = self.snapshot();
        self.update_and_emit(app, |st| {
            st.phase = UpdatePhase::Checking;
            st.error = None;
        });

        let check_res = self
            .fetch_manifest(
                config.network.proxy_mode,
                manifest_url,
                github_api_url,
                policy,
            )
            .await
            .and_then(|manifest| {
                normalize_available_update(manifest, &previous_snapshot.installed_bundle_kind, policy)
            });

        let now = unix_ms();
        match check_res {
            Ok(Some(info)) => {
                let updates_dir = self.data_dir.join("updates");
                let final_path = updates_dir.join(&info.filename);
                let info_for_verify = info.clone();
                let cached_ready = tokio::task::spawn_blocking(move || {
                    let ok = verify_installer_file_sync(&final_path, &info_for_verify)
                        .unwrap_or(false);
                    if !ok && final_path.exists() {
                        let _ = std::fs::remove_file(&final_path);
                    }
                    ok
                })
                .await
                .unwrap_or(false);

                let skipped = config.application.skipped_update_version.trim();
                let suppressed = !manual && !skipped.is_empty() && skipped == info.version;
                let total = if info.size > 0 { Some(info.size) } else { None };
                let snap = self.update_and_emit(app, |st| {
                    st.phase = UpdatePhase::Available;
                    st.last_checked_unix_ms = Some(now);
                    st.downloaded_bytes = if cached_ready { info.size } else { 0 };
                    st.total_bytes = total;
                    st.progress_percent = if cached_ready { 100.0 } else { 0.0 };
                    st.cached_installer_ready = cached_ready;
                    st.available = Some(info);
                    st.error = None;
                    st.is_auto_prompt_suppressed = suppressed;
                });
                info!(
                    version = %snap.available.as_ref().map(|a| a.version.as_str()).unwrap_or(""),
                    cached_ready,
                    "discovered newer RemoteDesktop release"
                );
                Ok(snap)
            }
            Ok(None) => {
                let updates_dir = self.data_dir.join("updates");
                tokio::task::spawn_blocking(move || cleanup_stale_updates(&updates_dir, None))
                    .await
                    .ok();
                let snap = self.update_and_emit(app, |st| {
                    st.phase = UpdatePhase::UpToDate;
                    st.last_checked_unix_ms = Some(now);
                    st.available = None;
                    st.downloaded_bytes = 0;
                    st.total_bytes = None;
                    st.progress_percent = 0.0;
                    st.cached_installer_ready = false;
                    st.error = None;
                    st.is_auto_prompt_suppressed = false;
                });
                Ok(snap)
            }
            Err(err) => {
                let msg = format!("检查更新失败: {err}");
                if manual {
                    self.update_and_emit(app, |st| {
                        st.phase = UpdatePhase::Error;
                        st.last_checked_unix_ms = Some(now);
                        st.error = Some(msg.clone());
                    });
                    Err(msg)
                } else {
                    warn!(error = %err, "background update check failed");
                    let snap = self.update_and_emit(app, |st| {
                        st.phase = if previous_snapshot.available.is_some() {
                            UpdatePhase::Available
                        } else {
                            UpdatePhase::Idle
                        };
                        st.last_checked_unix_ms = Some(now);
                        st.error = None;
                    });
                    Ok(snap)
                }
            }
        }
    }

    async fn fetch_manifest(
        &self,
        proxy_mode: ProxyMode,
        manifest_url: &str,
        github_api_url: &str,
        policy: UrlSecurityPolicy,
    ) -> anyhow::Result<ReleaseManifest> {
        let client = build_http_client(proxy_mode, policy)?;
        let validated_manifest = validate_url_with_policy(manifest_url, policy)?;
        let resp = client
            .get(validated_manifest)
            .header(reqwest::header::ACCEPT, "application/json")
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("无法连接 GitHub Releases: {e}"))?;

        if resp.status().is_success() {
            let bytes = read_bounded_bytes(resp, MAX_MANIFEST_BYTES).await?;
            let manifest: ReleaseManifest = serde_json::from_slice(&bytes)
                .map_err(|e| anyhow::anyhow!("解析 latest.json 更新清单失败: {e}"))?;
            return Ok(manifest);
        }

        if resp.status() != reqwest::StatusCode::NOT_FOUND {
            return Err(anyhow::anyhow!(
                "获取更新清单返回异常状态码: HTTP {}",
                resp.status().as_u16()
            ));
        }

        // Fallback for older releases without latest.json (must still provide SHA256SUMS.txt).
        let validated_api = validate_url_with_policy(github_api_url, policy)?;
        let api_resp = client
            .get(validated_api)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("请求 GitHub Releases API 失败: {e}"))?;

        if !api_resp.status().is_success() {
            return Err(anyhow::anyhow!(
                "GitHub Releases API 返回异常状态码: HTTP {}",
                api_resp.status().as_u16()
            ));
        }
        let api_bytes = read_bounded_bytes(api_resp, MAX_MANIFEST_BYTES).await?;
        let api_release: GithubReleaseApi = serde_json::from_slice(&api_bytes)
            .map_err(|e| anyhow::anyhow!("解析 GitHub Releases API 响应失败: {e}"))?;

        let sums_asset = api_release
            .assets
            .iter()
            .find(|a| a.name == "SHA256SUMS.txt")
            .ok_or_else(|| anyhow::anyhow!("当前 GitHub Release 缺少 latest.json 与 SHA256SUMS.txt"))?;
        let sums_url = validate_url_with_policy(&sums_asset.browser_download_url, policy)?;
        let sums_resp = client
            .get(sums_url)
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("下载 SHA256SUMS.txt 失败: {e}"))?;
        if !sums_resp.status().is_success() {
            return Err(anyhow::anyhow!(
                "下载 SHA256SUMS.txt 返回 HTTP {}",
                sums_resp.status().as_u16()
            ));
        }
        let sums_bytes = read_bounded_bytes(sums_resp, MAX_MANIFEST_BYTES).await?;
        let sums_text = String::from_utf8(sums_bytes)
            .map_err(|e| anyhow::anyhow!("SHA256SUMS.txt 编码无效: {e}"))?;
        let sums_map = parse_sha256sums(&sums_text);

        build_manifest_from_github_api(api_release, &sums_map, policy)
    }

    pub async fn download_and_install(
        &self,
        app: &AppHandle,
        node: &Arc<RemoteDesktopNode>,
    ) -> Result<(), String> {
        let cfg = node.get_config();
        if cfg.network.mode == NetworkMode::LanOnly {
            return Err(
                "当前网络模式为仅局域网 (lan_only)，已禁止下载更新安装包".to_string(),
            );
        }

        if self
            .operation_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("已有更新任务正在进行中，请勿重复操作".to_string());
        }
        let _guard = InFlightGuard(&self.operation_in_flight);

        let info = self
            .state
            .lock()
            .available
            .clone()
            .ok_or_else(|| "当前没有可安装的新版本，请先检查更新".to_string())?;

        let kind = installer_kind_from_str(&info.installer_kind).map_err(|e| e.to_string())?;
        let final_path = self
            .prepare_verified_installer(
                Some(app),
                &info,
                cfg.network.proxy_mode,
                UrlSecurityPolicy::GitHubHttpsOnly,
            )
            .await?;

        self.update_and_emit(Some(app), |st| {
            st.phase = UpdatePhase::Installing;
            st.cached_installer_ready = true;
            st.progress_percent = 100.0;
            st.error = None;
        });

        // Gracefully close active remote desktop sessions, release all injected inputs,
        // and stop the SYSTEM helper service if elevated so the installer can overwrite binaries cleanly.
        node.disconnect();
        let _ = tokio::task::spawn_blocking(
            rd_platform_windows::system_service::stop_system_service_if_running,
        )
        .await;
        tokio::time::sleep(Duration::from_millis(150)).await;

        if let Err(err) = launch_windows_installer(&final_path, kind) {
            let msg = err.to_string();
            self.update_and_emit(Some(app), |st| {
                st.phase = UpdatePhase::Available;
                st.cached_installer_ready = true;
                st.error = Some(msg.clone());
            });
            return Err(msg);
        }

        app.exit(0);
        Ok(())
    }

    async fn prepare_verified_installer(
        &self,
        app: Option<&AppHandle>,
        info: &AvailableUpdateInfo,
        proxy_mode: ProxyMode,
        policy: UrlSecurityPolicy,
    ) -> Result<PathBuf, String> {
        validate_installer_filename(&info.filename, &info.installer_kind)
            .map_err(|e| e.to_string())?;
        let kind = installer_kind_from_str(&info.installer_kind).map_err(|e| e.to_string())?;
        let updates_dir = self.data_dir.join("updates");
        tokio::fs::create_dir_all(&updates_dir)
            .await
            .map_err(|e| format!("创建更新缓存目录失败: {e}"))?;

        let keep = info.filename.clone();
        let dir_for_cleanup = updates_dir.clone();
        tokio::task::spawn_blocking(move || cleanup_stale_updates(&dir_for_cleanup, Some(&keep)))
            .await
            .ok();

        let final_path = updates_dir.join(&info.filename);
        let check_path = final_path.clone();
        let check_info = info.clone();
        let already_cached = tokio::task::spawn_blocking(move || {
            let ok = verify_installer_file_sync(&check_path, &check_info).unwrap_or(false);
            if !ok && check_path.exists() {
                let _ = std::fs::remove_file(&check_path);
            }
            ok
        })
        .await
        .unwrap_or(false);

        if already_cached {
            let cached_len = tokio::fs::metadata(&final_path)
                .await
                .map(|m| m.len())
                .unwrap_or(info.size);
            self.update_and_emit(app, |st| {
                st.downloaded_bytes = cached_len;
                st.total_bytes = Some(cached_len);
                st.progress_percent = 100.0;
                st.cached_installer_ready = true;
                st.error = None;
            });
            return Ok(final_path);
        }

        let part_path = updates_dir.join(format!("{}.part", info.filename));
        let _ = tokio::fs::remove_file(&part_path).await;

        let expected_total = if info.size > 0 { Some(info.size) } else { None };
        self.update_and_emit(app, |st| {
            st.phase = UpdatePhase::Downloading;
            st.downloaded_bytes = 0;
            st.total_bytes = expected_total;
            st.progress_percent = 0.0;
            st.cached_installer_ready = false;
            st.error = None;
        });

        let fail = |err_msg: String| {
            self.update_and_emit(app, |st| {
                st.phase = UpdatePhase::Error;
                st.cached_installer_ready = false;
                st.error = Some(err_msg.clone());
            });
            err_msg
        };

        let client = build_http_client(proxy_mode, policy).map_err(|e| fail(e.to_string()))?;
        let url =
            validate_url_with_policy(&info.download_url, policy).map_err(|e| fail(e.to_string()))?;

        let mut resp = client
            .get(url)
            .send()
            .await
            .map_err(|e| fail(format!("下载安装包失败: {e}")))?;

        if !resp.status().is_success() {
            return Err(fail(format!(
                "下载安装包返回异常状态码: HTTP {}",
                resp.status().as_u16()
            )));
        }

        let total_bytes = expected_total.or_else(|| resp.content_length().filter(|&n| n > 0));
        if let Some(len) = resp.content_length() {
            if len > MAX_INSTALLER_BYTES {
                return Err(fail(format!("安装包体积超出安全限制 ({len} 字节)")));
            }
            if info.size > 0 && len != info.size {
                return Err(fail(format!(
                    "远端响应长度 ({len}) 与清单声明 ({}) 不一致",
                    info.size
                )));
            }
        }

        let mut file = tokio::fs::File::create(&part_path)
            .await
            .map_err(|e| fail(format!("创建临时安装包文件失败: {e}")))?;

        let mut hasher = Sha256::new();
        let mut downloaded: u64 = 0;
        let mut prefix = Vec::with_capacity(8);
        let mut last_emit_at = Instant::now();
        let mut last_emit_bytes: u64 = 0;

        while let Some(chunk) = match resp.chunk().await {
            Ok(c) => c,
            Err(e) => {
                drop(file);
                let _ = tokio::fs::remove_file(&part_path).await;
                return Err(fail(format!("下载数据流中断: {e}")));
            }
        } {
            let next_total = downloaded.saturating_add(chunk.len() as u64);
            if next_total > MAX_INSTALLER_BYTES
                || (info.size > 0 && next_total > info.size)
            {
                drop(file);
                let _ = tokio::fs::remove_file(&part_path).await;
                return Err(fail("下载数据量超出预期安装包大小，已中止".to_string()));
            }

            if let Err(e) = file.write_all(&chunk).await {
                drop(file);
                let _ = tokio::fs::remove_file(&part_path).await;
                return Err(fail(format!("写入临时安装包失败: {e}")));
            }

            if prefix.len() < 8 {
                let take = (8 - prefix.len()).min(chunk.len());
                prefix.extend_from_slice(&chunk[..take]);
            }
            hasher.update(&chunk);
            downloaded = next_total;

            if last_emit_at.elapsed() >= PROGRESS_EMIT_INTERVAL
                || downloaded.saturating_sub(last_emit_bytes) >= PROGRESS_EMIT_MIN_BYTES
            {
                let pct = total_bytes
                    .filter(|&t| t > 0)
                    .map(|t| ((downloaded as f64 / t as f64) * 100.0).min(100.0) as f32)
                    .unwrap_or(0.0);
                self.update_and_emit(app, |st| {
                    st.downloaded_bytes = downloaded;
                    st.total_bytes = total_bytes;
                    st.progress_percent = pct;
                });
                last_emit_at = Instant::now();
                last_emit_bytes = downloaded;
            }
        }

        if let Err(e) = file.flush().await {
            drop(file);
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(fail(format!("刷新安装包磁盘缓存失败: {e}")));
        }
        drop(file);

        self.update_and_emit(app, |st| {
            st.phase = UpdatePhase::Verifying;
            st.downloaded_bytes = downloaded;
            st.total_bytes = Some(downloaded);
            st.progress_percent = 100.0;
        });

        if downloaded == 0 || (info.size > 0 && downloaded != info.size) {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(fail(format!(
                "安装包体积校验失败：期望 {} 字节，实际 {downloaded} 字节",
                info.size
            )));
        }

        if !verify_installer_magic(&prefix, kind) {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(fail(
                "安装包文件头魔数校验失败，已拒绝非法的二进制文件".to_string(),
            ));
        }

        let actual_sha = hex::encode(hasher.finalize());
        if actual_sha != info.sha256 {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(fail(format!(
                "安装包 SHA-256 校验失败：期望 {}，实际 {actual_sha}",
                info.sha256
            )));
        }

        if final_path.exists() {
            let _ = tokio::fs::remove_file(&final_path).await;
        }
        tokio::fs::rename(&part_path, &final_path)
            .await
            .map_err(|e| fail(format!("保存已校验安装包失败: {e}")))?;

        Ok(final_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    fn test_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rd_updater_test_{label}_{}_{}",
            std::process::id(),
            unix_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn url_filename_and_magic_validators_enforce_security_boundaries() {
        assert!(validate_github_https_url(
            "https://github.com/wy32428011/remote-desktop/releases/latest/download/latest.json"
        )
        .is_ok());
        assert!(validate_github_https_url(
            "https://objects.githubusercontent.com/github-production-release-asset/123"
        )
        .is_ok());
        assert!(validate_github_https_url(
            "https://release-assets.githubusercontent.com/foo/bar.exe"
        )
        .is_ok());
        assert!(validate_github_https_url("http://github.com/a/b").is_err());
        assert!(validate_github_https_url("https://evilgithub.com/a/b").is_err());
        assert!(validate_github_https_url("https://github.com.evil.com/a/b").is_err());
        assert!(validate_github_https_url("https://user:pass@github.com/a/b").is_err());
        assert!(validate_github_https_url("https://github.com:8443/a/b").is_err());

        assert!(validate_release_page_url(
            "https://github.com/wy32428011/remote-desktop/releases/tag/v1.0.2"
        )
        .is_ok());
        assert!(validate_release_page_url("https://github.com/other/repo/releases").is_err());

        assert!(validate_installer_filename("RemoteDesktop_1.0.2_x64-setup.exe", "nsis").is_ok());
        assert!(validate_installer_filename("../evil.exe", "nsis").is_err());
        assert!(validate_installer_filename("sub/evil.exe", "nsis").is_err());
        assert!(validate_installer_filename("wrong.msi", "nsis").is_err());
        assert!(validate_installer_filename("RemoteDesktop_1.0.2_x64.msi", "msi").is_ok());

        assert!(verify_installer_magic(b"MZ\x90\x00", WindowsInstallerKind::Nsis));
        assert!(!verify_installer_magic(b"PK\x03\x04", WindowsInstallerKind::Nsis));
        assert!(verify_installer_magic(
            &[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0x00],
            WindowsInstallerKind::Msi
        ));
    }

    #[test]
    fn semver_and_platform_selection_match_bundle_types() {
        let sha = "a".repeat(64);
        let mut platforms = HashMap::new();
        platforms.insert(
            "windows-x86_64-nsis".to_string(),
            ReleasePlatformAsset {
                url: "https://github.com/wy32428011/remote-desktop/releases/download/v9.9.9/RemoteDesktop_9.9.9_x64-setup.exe".to_string(),
                sha256: sha.clone(),
                filename: Some("RemoteDesktop_9.9.9_x64-setup.exe".to_string()),
                size: Some(1024),
                installer_kind: Some("nsis".to_string()),
            },
        );
        platforms.insert(
            "windows-x86_64-msi".to_string(),
            ReleasePlatformAsset {
                url: "https://github.com/wy32428011/remote-desktop/releases/download/v9.9.9/RemoteDesktop_9.9.9_x64_zh-CN.msi".to_string(),
                sha256: sha.clone(),
                filename: Some("RemoteDesktop_9.9.9_x64_zh-CN.msi".to_string()),
                size: Some(2048),
                installer_kind: Some("msi".to_string()),
            },
        );

        let newer = ReleaseManifest {
            schema_version: Some(1),
            version: "9.9.9".to_string(),
            tag: Some("v9.9.9".to_string()),
            pub_date: None,
            release_url: None,
            notes: Some("Release notes".to_string()),
            platforms: platforms.clone(),
        };
        let picked_msi = normalize_available_update(
            newer.clone(),
            "msi",
            UrlSecurityPolicy::GitHubHttpsOnly,
        )
        .unwrap()
        .unwrap();
        assert_eq!(picked_msi.installer_kind, "msi");
        assert_eq!(picked_msi.filename, "RemoteDesktop_9.9.9_x64_zh-CN.msi");

        let picked_nsis =
            normalize_available_update(newer, "nsis", UrlSecurityPolicy::GitHubHttpsOnly)
                .unwrap()
                .unwrap();
        assert_eq!(picked_nsis.installer_kind, "nsis");
        assert_eq!(picked_nsis.filename, "RemoteDesktop_9.9.9_x64-setup.exe");

        let downgrade = ReleaseManifest {
            schema_version: Some(1),
            version: "0.9.0".to_string(),
            tag: Some("v0.9.0".to_string()),
            pub_date: None,
            release_url: None,
            notes: None,
            platforms: platforms.clone(),
        };
        assert!(normalize_available_update(
            downgrade,
            "nsis",
            UrlSecurityPolicy::GitHubHttpsOnly
        )
        .unwrap()
        .is_none());

        let same_ver = ReleaseManifest {
            schema_version: Some(1),
            version: env!("CARGO_PKG_VERSION").to_string(),
            tag: None,
            pub_date: None,
            release_url: None,
            notes: None,
            platforms,
        };
        assert!(normalize_available_update(
            same_ver,
            "nsis",
            UrlSecurityPolicy::GitHubHttpsOnly
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn sha256sums_parser_and_github_api_fallback_work() {
        let exe_hash = "1".repeat(64);
        let msi_hash = "2".repeat(64);
        let raw_sums = format!(
            "{exe_hash}  RemoteDesktop_9.9.9_x64-setup.exe\n{msi_hash} *RemoteDesktop_9.9.9_x64_zh-CN.msi\ninvalid line\n"
        );
        let parsed = parse_sha256sums(&raw_sums);
        assert_eq!(
            parsed.get("RemoteDesktop_9.9.9_x64-setup.exe"),
            Some(&exe_hash)
        );
        assert_eq!(
            parsed.get("RemoteDesktop_9.9.9_x64_zh-CN.msi"),
            Some(&msi_hash)
        );

        let api = GithubReleaseApi {
            tag_name: "v9.9.9".to_string(),
            html_url: Some(
                "https://github.com/wy32428011/remote-desktop/releases/tag/v9.9.9".to_string(),
            ),
            published_at: Some("2026-12-03T00:00:00Z".to_string()),
            body: Some("Notes".to_string()),
            draft: false,
            prerelease: false,
            assets: vec![
                GithubReleaseAsset {
                    name: "RemoteDesktop_9.9.9_x64-setup.exe".to_string(),
                    browser_download_url: "https://github.com/wy32428011/remote-desktop/releases/download/v9.9.9/RemoteDesktop_9.9.9_x64-setup.exe".to_string(),
                    size: 1234,
                },
                GithubReleaseAsset {
                    name: "RemoteDesktop_9.9.9_x64_zh-CN.msi".to_string(),
                    browser_download_url: "https://github.com/wy32428011/remote-desktop/releases/download/v9.9.9/RemoteDesktop_9.9.9_x64_zh-CN.msi".to_string(),
                    size: 5678,
                },
            ],
        };
        let manifest =
            build_manifest_from_github_api(api, &parsed, UrlSecurityPolicy::GitHubHttpsOnly)
                .unwrap();
        assert_eq!(manifest.version, "9.9.9");
        assert!(manifest.platforms.contains_key("windows-x86_64-nsis"));
        assert!(manifest.platforms.contains_key("windows-x86_64-msi"));
        assert!(manifest.platforms.contains_key("windows-x86_64"));
    }

    #[tokio::test]
    async fn mock_http_check_and_verified_download_handle_valid_and_tampered_payloads() {
        let tmp = test_temp_dir("flow");
        let valid_payload = b"MZ\x90\x00RemoteDesktopInstallerTestBytes".to_vec();
        let valid_sha = hex::encode(Sha256::digest(&valid_payload));
        let bad_magic_payload = b"NOT_AN_EXE_PAYLOAD_BYTES_123456".to_vec();
        let bad_magic_sha = hex::encode(Sha256::digest(&bad_magic_payload));

        let mgr = UpdateManager::new(tmp.clone());
        let mut cfg = AppConfig::default();
        cfg.network.proxy_mode = ProxyMode::Direct;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let dynamic_base = format!("http://127.0.0.1:{port}");
        let dyn_manifest = serde_json::json!({
            "schema_version": 1,
            "version": "9.9.9",
            "tag": "v9.9.9",
            "pub_date": "2026-12-03T06:00:00Z",
            "release_url": "https://github.com/wy32428011/remote-desktop/releases/tag/v9.9.9",
            "notes": "Test update notes",
            "platforms": {
                "windows-x86_64-nsis": {
                    "url": format!("{dynamic_base}/valid-setup.exe"),
                    "filename": "RemoteDesktop_9.9.9_x64-setup.exe",
                    "sha256": valid_sha,
                    "size": valid_payload.len(),
                    "installer_kind": "nsis"
                },
                "windows-x86_64": {
                    "url": format!("{dynamic_base}/valid-setup.exe"),
                    "filename": "RemoteDesktop_9.9.9_x64-setup.exe",
                    "sha256": valid_sha,
                    "size": valid_payload.len(),
                    "installer_kind": "nsis"
                }
            }
        });
        let dyn_api = serde_json::json!({
            "tag_name": "v9.9.9",
            "html_url": "https://github.com/wy32428011/remote-desktop/releases/tag/v9.9.9",
            "published_at": "2026-12-03T06:00:00Z",
            "body": "Fallback notes",
            "draft": false,
            "prerelease": false,
            "assets": [
                {
                    "name": "RemoteDesktop_9.9.9_x64-setup.exe",
                    "browser_download_url": format!("{dynamic_base}/valid-setup.exe"),
                    "size": valid_payload.len()
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": format!("{dynamic_base}/SHA256SUMS.txt"),
                    "size": 120
                }
            ]
        });
        let dyn_sums = format!("{valid_sha}  RemoteDesktop_9.9.9_x64-setup.exe\n").into_bytes();
        let dyn_valid = valid_payload.clone();
        let mut dyn_tampered = valid_payload.clone();
        dyn_tampered[8] ^= 0xFF;
        let dyn_bad_magic = bad_magic_payload.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let manifest_bytes = serde_json::to_vec(&dyn_manifest).unwrap();
                let api_bytes = serde_json::to_vec(&dyn_api).unwrap();
                let sums_bytes = dyn_sums.clone();
                let valid_bytes = dyn_valid.clone();
                let tampered_bytes = dyn_tampered.clone();
                let bad_magic_bytes = dyn_bad_magic.clone();

                tokio::spawn(async move {
                    let mut req_buf = [0u8; 4096];
                    let n = stream.read(&mut req_buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, ct, body) = match path {
                        "/latest.json" => (200, "application/json", manifest_bytes),
                        "/api/latest" => (200, "application/json", api_bytes),
                        "/SHA256SUMS.txt" => (200, "text/plain", sums_bytes),
                        "/valid-setup.exe" => (200, "application/octet-stream", valid_bytes),
                        "/tampered-setup.exe" => (200, "application/octet-stream", tampered_bytes),
                        "/badmagic-setup.exe" => (200, "application/octet-stream", bad_magic_bytes),
                        _ => (404, "text/plain", b"not found".to_vec()),
                    };
                    let reason = if status == 200 { "OK" } else { "Not Found" };
                    let hdr = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                });
            }
        });

        // Test primary latest.json check + valid download
        let snap = mgr
            .check_with_endpoints(
                None,
                &cfg,
                true,
                &format!("{dynamic_base}/latest.json"),
                &format!("{dynamic_base}/api/latest"),
                UrlSecurityPolicy::AllowLoopbackHttpForTest,
            )
            .await
            .unwrap();
        assert_eq!(snap.phase, UpdatePhase::Available);
        let avail = snap.available.clone().unwrap();
        let downloaded = mgr
            .prepare_verified_installer(
                None,
                &avail,
                ProxyMode::Direct,
                UrlSecurityPolicy::AllowLoopbackHttpForTest,
            )
            .await
            .unwrap();
        assert!(downloaded.is_file());
        assert_eq!(std::fs::read(&downloaded).unwrap(), valid_payload);

        // Test 404 fallback to GitHub API + SHA256SUMS.txt
        let fallback_snap = mgr
            .check_with_endpoints(
                None,
                &cfg,
                true,
                &format!("{dynamic_base}/missing-latest.json"),
                &format!("{dynamic_base}/api/latest"),
                UrlSecurityPolicy::AllowLoopbackHttpForTest,
            )
            .await
            .unwrap();
        assert_eq!(fallback_snap.phase, UpdatePhase::Available);
        assert!(fallback_snap.cached_installer_ready);

        // Test tampered bytes rejection and .part cleanup
        let tampered_info = AvailableUpdateInfo {
            filename: "Tampered_9.9.9_x64-setup.exe".to_string(),
            download_url: format!("{dynamic_base}/tampered-setup.exe"),
            sha256: valid_sha,
            size: valid_payload.len() as u64,
            ..avail.clone()
        };
        let err_tamper = mgr
            .prepare_verified_installer(
                None,
                &tampered_info,
                ProxyMode::Direct,
                UrlSecurityPolicy::AllowLoopbackHttpForTest,
            )
            .await
            .unwrap_err();
        assert!(err_tamper.contains("SHA-256"));
        assert!(!tmp
            .join("updates")
            .join("Tampered_9.9.9_x64-setup.exe")
            .exists());
        assert!(!tmp
            .join("updates")
            .join("Tampered_9.9.9_x64-setup.exe.part")
            .exists());

        // Test invalid magic rejection even when SHA-256 matches
        let bad_magic_info = AvailableUpdateInfo {
            filename: "BadMagic_9.9.9_x64-setup.exe".to_string(),
            download_url: format!("{dynamic_base}/badmagic-setup.exe"),
            sha256: bad_magic_sha,
            size: bad_magic_payload.len() as u64,
            ..avail
        };
        let err_magic = mgr
            .prepare_verified_installer(
                None,
                &bad_magic_info,
                ProxyMode::Direct,
                UrlSecurityPolicy::AllowLoopbackHttpForTest,
            )
            .await
            .unwrap_err();
        assert!(err_magic.contains("魔数"));
        assert!(!tmp
            .join("updates")
            .join("BadMagic_9.9.9_x64-setup.exe")
            .exists());

        // Test lan_only blocks online check cleanly
        cfg.network.mode = NetworkMode::LanOnly;
        let lan_err = mgr
            .check_with_endpoints(
                None,
                &cfg,
                true,
                &format!("{dynamic_base}/latest.json"),
                &format!("{dynamic_base}/api/latest"),
                UrlSecurityPolicy::AllowLoopbackHttpForTest,
            )
            .await
            .unwrap_err();
        assert!(lan_err.contains("lan_only"));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
