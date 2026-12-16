//! On-demand `cloudflared` binary detection, SHA-256 verified official GitHub download,
//! supervised child-process lifecycle (with Windows Job Object & env-only token injection),
//! and end-to-end dedicated channel connectivity probing.

use parking_lot::Mutex;
use rd_core::{CloudflareTunnelProtocol, ProxyMode, RdError, Result};
use rd_platform_windows::process::ChildJobGuard;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use zeroize::Zeroizing;

pub const CLOUDFLARED_LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/cloudflare/cloudflared/releases/latest";

const MAX_RELEASE_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_CLOUDFLARED_BYTES: u64 = 160 * 1024 * 1024;
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(120);
const PROGRESS_EMIT_MIN_BYTES: u64 = 128 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CloudflaredBinarySource {
    CustomPath,
    ManagedDir,
    SystemPath,
    #[default]
    NotFound,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CloudflaredBinaryInfo {
    pub installed: bool,
    pub path: Option<String>,
    pub version: Option<String>,
    pub source: CloudflaredBinarySource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CloudflaredDownloadPhase {
    #[default]
    Idle,
    Checking,
    Downloading,
    Verifying,
    Ready,
    Error,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CloudflaredDownloadState {
    pub phase: CloudflaredDownloadPhase,
    pub version: Option<String>,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub progress_percent: f32,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TunnelRuntimePhase {
    #[default]
    Stopped,
    WaitingBinary,
    WaitingToken,
    Starting,
    Connected,
    Reconnecting,
    Error,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TunnelRuntimeStatus {
    pub phase: TunnelRuntimePhase,
    pub registered_connections: u32,
    pub restart_count: u64,
    pub last_error: Option<String>,
    pub last_log_hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DedicatedChannelProbeResult {
    pub local_relay_ok: bool,
    pub local_relay_message: String,
    pub public_url: String,
    pub public_ws_ok: bool,
    pub public_status_code: Option<u16>,
    pub public_rtt_ms: Option<u64>,
    pub public_message: String,
}

#[derive(Clone, Copy)]
enum DownloadUrlPolicy {
    GitHubHttpsOnly,
    #[cfg(test)]
    AllowLoopbackHttpForTest,
}

#[derive(Debug, Deserialize)]
struct GithubReleaseResponse {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GithubReleaseAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubReleaseAsset {
    name: String,
    browser_download_url: String,
    size: u64,
    #[serde(default)]
    digest: Option<String>,
}

pub fn managed_cloudflared_path(data_dir: &Path) -> PathBuf {
    let bin_name = if cfg!(target_os = "windows") {
        "cloudflared.exe"
    } else {
        "cloudflared"
    };
    data_dir.join("bin").join(bin_name)
}

fn validate_github_https_url(raw: &str, policy: DownloadUrlPolicy) -> Result<url::Url> {
    let parsed = url::Url::parse(raw.trim())
        .map_err(|e| RdError::Network(format!("解析下载 URL 失败: {e}")))?;

    #[cfg(test)]
    if matches!(policy, DownloadUrlPolicy::AllowLoopbackHttpForTest)
        && parsed.scheme() == "http"
        && parsed.host_str() == Some("127.0.0.1")
    {
        return Ok(parsed);
    }

    let _ = policy;
    if parsed.scheme() != "https" {
        return Err(RdError::Security("cloudflared 下载链接必须使用 HTTPS 协议".into()));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(RdError::Security("下载链接不允许携带认证凭据".into()));
    }
    if parsed.port().is_some() {
        return Err(RdError::Security("下载链接不允许使用非标准端口".into()));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| RdError::Security("下载链接缺少主机名".into()))?
        .to_ascii_lowercase();
    let allowed = host == "github.com"
        || host == "api.github.com"
        || (host.ends_with(".github.com") && !host.starts_with('.'))
        || (host.ends_with(".githubusercontent.com") && !host.starts_with('.'));
    if !allowed {
        return Err(RdError::Security(format!(
            "下载链接域名不在 GitHub 官方白名单内: {host}"
        )));
    }
    Ok(parsed)
}

fn validate_sha256_hex(raw: &str) -> Result<String> {
    let trimmed = raw
        .trim()
        .strip_prefix("sha256:")
        .or_else(|| raw.trim().strip_prefix("SHA256:"))
        .unwrap_or(raw.trim())
        .trim();
    if trimmed.len() != 64 || !trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(RdError::Security("SHA-256 校验和格式无效".into()));
    }
    Ok(trimmed.to_ascii_lowercase())
}

/// Parses `SHA256 Checksums:` lines from `cloudflare/cloudflared` GitHub release notes.
/// Supports both `<filename>: <64-hex>` and `<64-hex> <filename>` formats.
pub fn parse_cloudflared_release_checksums(body: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in body.lines() {
        let trimmed = line.trim().trim_start_matches(['-', '*', ' ']);
        if trimmed.is_empty() {
            continue;
        }
        if let Some((left, right)) = trimmed.split_once(':') {
            let name = left.trim().trim_matches('`');
            if let Ok(hash) = validate_sha256_hex(right.trim().trim_matches('`')) {
                if !name.is_empty() && !name.contains(char::is_whitespace) {
                    map.insert(name.to_string(), hash);
                }
            }
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        if let (Some(a), Some(b)) = (parts.next(), parts.next()) {
            if let Ok(hash) = validate_sha256_hex(a) {
                let name = b.trim_start_matches('*').trim_matches('`');
                if !name.is_empty() {
                    map.insert(name.to_string(), hash);
                }
            }
        }
    }
    map
}

fn preferred_asset_names() -> Result<&'static [&'static str]> {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Ok(&["cloudflared-windows-amd64.exe"])
    }
    #[cfg(all(target_os = "windows", target_arch = "x86"))]
    {
        Ok(&["cloudflared-windows-386.exe"])
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        Ok(&[
            "cloudflared-windows-arm64.exe",
            "cloudflared-windows-amd64.exe",
        ])
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Ok(&["cloudflared-linux-amd64"])
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        Ok(&["cloudflared-linux-arm64"])
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86"),
        all(target_os = "windows", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
    )))]
    {
        Err(RdError::Config(
            "当前操作系统暂不支持内置单文件直下，请通过包管理器安装 cloudflared（如 brew install cloudflared）后点击「重新检测」"
                .into(),
        ))
    }
}

fn verify_executable_magic(prefix: &[u8]) -> bool {
    #[cfg(target_os = "windows")]
    {
        prefix.len() >= 2 && &prefix[..2] == b"MZ"
    }
    #[cfg(target_os = "linux")]
    {
        prefix.len() >= 4 && &prefix[..4] == b"\x7fELF"
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        !prefix.is_empty()
    }
}

fn build_http_client(
    proxy_mode: ProxyMode,
    policy: DownloadUrlPolicy,
    timeout: Duration,
) -> Result<reqwest::Client> {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let redirect_policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("下载重定向次数过多");
        }
        match validate_github_https_url(attempt.url().as_str(), policy) {
            Ok(_) => attempt.follow(),
            Err(e) => attempt.error(format!("拦截不安全的重定向目标: {e}")),
        }
    });

    let mut builder = reqwest::Client::builder()
        .user_agent(format!("RemoteDesktop/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .timeout(timeout)
        .redirect(redirect_policy);

    if proxy_mode == ProxyMode::Direct {
        builder = builder.no_proxy();
    }

    builder
        .build()
        .map_err(|e| RdError::Network(format!("初始化 HTTP 客户端失败: {e}")))
}

/// Parses the version token from `cloudflared --version` output, e.g.:
/// `cloudflared version 2026.12.0 (built 2026-12-01-...)` -> `Some("2026.12.0")`.
pub fn parse_cloudflared_version_output(raw: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    if !lower.contains("cloudflared") {
        return None;
    }
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(pos) = trimmed.to_ascii_lowercase().find("version") {
            let after = trimmed[pos + "version".len()..].trim();
            if let Some(ver) = after.split_whitespace().next() {
                if !ver.is_empty() {
                    return Some(ver.to_string());
                }
            }
        }
    }
    Some(raw.lines().next().unwrap_or("cloudflared").trim().to_string())
}

async fn probe_cloudflared_version(path: &Path) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let mut cmd = Command::new(path);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(rd_platform_windows::process::CREATE_NO_WINDOW_FLAG);
    }

    let output = tokio::time::timeout(Duration::from_secs(4), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    parse_cloudflared_version_output(&combined)
}

fn collect_system_cloudflared_candidates() -> Vec<PathBuf> {
    let bin_name = if cfg!(target_os = "windows") {
        "cloudflared.exe"
    } else {
        "cloudflared"
    };
    let mut out = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(bin_name);
            if cand.is_file() && !out.contains(&cand) {
                out.push(cand);
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        for env_key in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(base) = std::env::var_os(env_key) {
                let cand = PathBuf::from(base).join("cloudflared").join(bin_name);
                if cand.is_file() && !out.contains(&cand) {
                    out.push(cand);
                }
            }
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let cand = PathBuf::from(local)
                .join("Microsoft")
                .join("WinGet")
                .join("Links")
                .join(bin_name);
            if cand.is_file() && !out.contains(&cand) {
                out.push(cand);
            }
        }
    }
    out
}

/// Detects an available `cloudflared` executable across custom path, app-managed bin dir, and PATH.
pub async fn detect_cloudflared_binary(
    data_dir: &Path,
    custom_path: &str,
) -> CloudflaredBinaryInfo {
    let custom_trimmed = custom_path.trim();
    if !custom_trimmed.is_empty() {
        let p = PathBuf::from(custom_trimmed);
        if let Some(ver) = probe_cloudflared_version(&p).await {
            return CloudflaredBinaryInfo {
                installed: true,
                path: Some(p.to_string_lossy().into_owned()),
                version: Some(ver),
                source: CloudflaredBinarySource::CustomPath,
            };
        }
    }

    let managed = managed_cloudflared_path(data_dir);
    if let Some(ver) = probe_cloudflared_version(&managed).await {
        return CloudflaredBinaryInfo {
            installed: true,
            path: Some(managed.to_string_lossy().into_owned()),
            version: Some(ver),
            source: CloudflaredBinarySource::ManagedDir,
        };
    }

    for cand in collect_system_cloudflared_candidates() {
        if let Some(ver) = probe_cloudflared_version(&cand).await {
            return CloudflaredBinaryInfo {
                installed: true,
                path: Some(cand.to_string_lossy().into_owned()),
                version: Some(ver),
                source: CloudflaredBinarySource::SystemPath,
            };
        }
    }

    CloudflaredBinaryInfo::default()
}

/// Downloads the official `cloudflared` binary from Cloudflare's GitHub Releases into
/// `<data_dir>/bin/cloudflared(.exe)`, strictly enforcing HTTPS allowlist, executable magic bytes,
/// and SHA-256 digest verification before atomic installation.
pub async fn download_cloudflared_binary<F>(
    data_dir: &Path,
    proxy_mode: ProxyMode,
    on_progress: F,
) -> Result<CloudflaredBinaryInfo>
where
    F: Fn(CloudflaredDownloadState) + Send + Sync + 'static,
{
    download_cloudflared_binary_from_api(
        data_dir,
        CLOUDFLARED_LATEST_RELEASE_API,
        proxy_mode,
        DownloadUrlPolicy::GitHubHttpsOnly,
        on_progress,
    )
    .await
}

async fn download_cloudflared_binary_from_api<F>(
    data_dir: &Path,
    release_api_url: &str,
    proxy_mode: ProxyMode,
    policy: DownloadUrlPolicy,
    on_progress: F,
) -> Result<CloudflaredBinaryInfo>
where
    F: Fn(CloudflaredDownloadState) + Send + Sync + 'static,
{
    let asset_candidates = preferred_asset_names()?;
    validate_github_https_url(release_api_url, policy)?;

    on_progress(CloudflaredDownloadState {
        phase: CloudflaredDownloadPhase::Checking,
        ..Default::default()
    });

    let client = build_http_client(proxy_mode, policy, Duration::from_secs(600))?;
    let resp = client
        .get(release_api_url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| RdError::Network(format!("获取 cloudflared 最新版本信息失败: {e}")))?;

    if !resp.status().is_success() {
        return Err(RdError::Network(format!(
            "GitHub Releases API 返回异常状态码: {}",
            resp.status()
        )));
    }

    let api_bytes = read_bounded_bytes(resp, MAX_RELEASE_JSON_BYTES).await?;
    let release: GithubReleaseResponse = serde_json::from_slice(&api_bytes)
        .map_err(|e| RdError::Protocol(format!("解析 cloudflared 发布元数据失败: {e}")))?;

    if release.draft || release.prerelease {
        return Err(RdError::Network("最新 cloudflared 发布为草稿或预发布版本，已跳过".into()));
    }

    let body_checksums = release
        .body
        .as_deref()
        .map(parse_cloudflared_release_checksums)
        .unwrap_or_default();

    let asset = asset_candidates
        .iter()
        .find_map(|wanted| release.assets.iter().find(|a| a.name == *wanted))
        .ok_or_else(|| {
            RdError::Network(format!(
                "在 cloudflared {} 发布中未找到适配当前平台的二进制 ({:?})",
                release.tag_name, asset_candidates
            ))
        })?;

    if asset.size == 0 || asset.size > MAX_CLOUDFLARED_BYTES {
        return Err(RdError::Security(format!(
            "cloudflared 二进制体积异常 ({} bytes)",
            asset.size
        )));
    }

    validate_github_https_url(&asset.browser_download_url, policy)?;

    let expected_sha256 = asset
        .digest
        .as_deref()
        .and_then(|d| validate_sha256_hex(d).ok())
        .or_else(|| body_checksums.get(&asset.name).cloned())
        .ok_or_else(|| {
            RdError::Security(format!(
                "官方发布未提供 {} 的 SHA-256 校验摘要，为确保安全拒绝自动下载",
                asset.name
            ))
        })?;

    let target_path = managed_cloudflared_path(data_dir);
    if let Some(parent) = target_path.parent() {
        rd_platform_windows::sysinfo::ensure_private_dir(parent)?;
    }
    let part_path = target_path.with_extension("part");
    let _ = std::fs::remove_file(&part_path);

    let version_tag = release.tag_name.clone();
    on_progress(CloudflaredDownloadState {
        phase: CloudflaredDownloadPhase::Downloading,
        version: Some(version_tag.clone()),
        downloaded_bytes: 0,
        total_bytes: Some(asset.size),
        progress_percent: 0.0,
        error: None,
    });

    let mut dl_resp = client
        .get(&asset.browser_download_url)
        .send()
        .await
        .map_err(|e| RdError::Network(format!("下载 cloudflared 失败: {e}")))?;
    if !dl_resp.status().is_success() {
        return Err(RdError::Network(format!(
            "下载 cloudflared 返回 HTTP {}",
            dl_resp.status()
        )));
    }

    let total_bytes = dl_resp.content_length().or(Some(asset.size));
    if let Some(len) = total_bytes {
        if len > MAX_CLOUDFLARED_BYTES {
            return Err(RdError::Security("cloudflared 下载内容超出体积安全上限".into()));
        }
    }

    let mut file = tokio::fs::File::create(&part_path)
        .await
        .map_err(|e| RdError::Storage(format!("创建临时下载文件失败: {e}")))?;

    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut magic_prefix: Vec<u8> = Vec::with_capacity(8);
    let mut last_emit = Instant::now();
    let mut last_emit_bytes: u64 = 0;

    while let Some(chunk) = dl_resp
        .chunk()
        .await
        .map_err(|e| RdError::Network(format!("读取 cloudflared 下载数据流失败: {e}")))?
    {
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > MAX_CLOUDFLARED_BYTES {
            drop(file);
            let _ = std::fs::remove_file(&part_path);
            return Err(RdError::Security("下载体积超出上限，已中止".into()));
        }
        if magic_prefix.len() < 8 {
            let need = 8 - magic_prefix.len();
            let take = need.min(chunk.len());
            magic_prefix.extend_from_slice(&chunk[..take]);
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|e| RdError::Storage(format!("写入临时下载文件失败: {e}")))?;

        let should_emit = last_emit.elapsed() >= PROGRESS_EMIT_INTERVAL
            || downloaded.saturating_sub(last_emit_bytes) >= PROGRESS_EMIT_MIN_BYTES;
        if should_emit {
            let pct = total_bytes
                .filter(|&t| t > 0)
                .map(|t| ((downloaded as f64 / t as f64) * 100.0).clamp(0.0, 100.0) as f32)
                .unwrap_or(0.0);
            on_progress(CloudflaredDownloadState {
                phase: CloudflaredDownloadPhase::Downloading,
                version: Some(version_tag.clone()),
                downloaded_bytes: downloaded,
                total_bytes,
                progress_percent: pct,
                error: None,
            });
            last_emit = Instant::now();
            last_emit_bytes = downloaded;
        }
    }

    file.flush()
        .await
        .map_err(|e| RdError::Storage(format!("刷新下载文件失败: {e}")))?;
    drop(file);

    on_progress(CloudflaredDownloadState {
        phase: CloudflaredDownloadPhase::Verifying,
        version: Some(version_tag.clone()),
        downloaded_bytes: downloaded,
        total_bytes,
        progress_percent: 100.0,
        error: None,
    });

    if !verify_executable_magic(&magic_prefix) {
        let _ = std::fs::remove_file(&part_path);
        return Err(RdError::Security(
            "下载的 cloudflared 文件头魔数不合法，已自动清理".into(),
        ));
    }

    let actual_sha256 = hex::encode(hasher.finalize());
    if actual_sha256 != expected_sha256 {
        let _ = std::fs::remove_file(&part_path);
        return Err(RdError::Security(format!(
            "cloudflared SHA-256 校验失败（期望 {}，实际 {}），已自动删除",
            &expected_sha256[..12],
            &actual_sha256[..12]
        )));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&part_path, std::fs::Permissions::from_mode(0o755));
    }

    if target_path.exists() {
        let _ = std::fs::remove_file(&target_path);
    }
    std::fs::rename(&part_path, &target_path)
        .map_err(|e| RdError::Storage(format!("安装 cloudflared 到目标目录失败: {e}")))?;

    let detected_ver = probe_cloudflared_version(&target_path)
        .await
        .unwrap_or_else(|| version_tag.clone());

    info!(
        path = %target_path.display(),
        version = %detected_ver,
        bytes = downloaded,
        "cloudflared binary downloaded, SHA-256 verified, and installed"
    );

    on_progress(CloudflaredDownloadState {
        phase: CloudflaredDownloadPhase::Ready,
        version: Some(detected_ver.clone()),
        downloaded_bytes: downloaded,
        total_bytes: Some(downloaded),
        progress_percent: 100.0,
        error: None,
    });

    Ok(CloudflaredBinaryInfo {
        installed: true,
        path: Some(target_path.to_string_lossy().into_owned()),
        version: Some(detected_ver),
        source: CloudflaredBinarySource::ManagedDir,
    })
}

async fn read_bounded_bytes(mut resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(RdError::Security("响应体积超出安全上限".into()));
        }
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| RdError::Network(format!("读取响应失败: {e}")))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(RdError::Security("响应体积超出安全上限".into()));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn sanitize_tunnel_log_line(line: &str, token: &str) -> String {
    let mut clean = line.trim().to_string();
    if !token.is_empty() && clean.contains(token) {
        clean = clean.replace(token, "<REDACTED>");
    }
    if clean.len() > 220 {
        let mut end = 220;
        while !clean.is_char_boundary(end) && end > 0 {
            end -= 1;
        }
        clean.truncate(end);
        clean.push_str("...");
    }
    clean
}

fn detect_permanent_token_error(lower_line: &str) -> bool {
    lower_line.contains("provided tunnel token is not valid")
        || lower_line.contains("invalid tunnel token")
        || lower_line.contains("failed to decode token")
        || lower_line.contains("unauthorized")
        || lower_line.contains("credentials are invalid")
}

/// Supervises a managed `cloudflared` child process with exponential backoff restart,
/// environment-only `TUNNEL_TOKEN` injection, and Windows `ChildJobGuard` cleanup.
pub struct CloudflaredSupervisor {
    cancel: CancellationToken,
    status: Arc<Mutex<TunnelRuntimeStatus>>,
    job_guard: Arc<Mutex<Option<ChildJobGuard>>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl CloudflaredSupervisor {
    pub fn spawn(
        binary_path: PathBuf,
        token: Zeroizing<String>,
        protocol: CloudflareTunnelProtocol,
    ) -> Self {
        let cancel = CancellationToken::new();
        let status = Arc::new(Mutex::new(TunnelRuntimeStatus {
            phase: TunnelRuntimePhase::Starting,
            registered_connections: 0,
            restart_count: 0,
            last_error: None,
            last_log_hint: Some("正在启动 cloudflared 隧道...".into()),
        }));
        let job_guard: Arc<Mutex<Option<ChildJobGuard>>> =
            Arc::new(Mutex::new(ChildJobGuard::new()));

        let cancel_bg = cancel.clone();
        let status_bg = Arc::clone(&status);
        let job_bg = Arc::clone(&job_guard);

        let task = tokio::spawn(async move {
            let mut backoff = Duration::from_secs(2);
            let max_backoff = Duration::from_secs(30);

            loop {
                if cancel_bg.is_cancelled() {
                    break;
                }

                // Refresh job guard per run so dropping/replacing kills any stray child
                *job_bg.lock() = ChildJobGuard::new();

                let mut cmd = Command::new(&binary_path);
                cmd.args([
                    "tunnel",
                    "--no-autoupdate",
                    "--protocol",
                    protocol.as_cli_flag(),
                    "run",
                ])
                // Security invariant: NEVER pass token via CLI args; pass strictly via child env!
                .env("TUNNEL_TOKEN", token.as_str())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);

                #[cfg(target_os = "windows")]
                {
                    cmd.creation_flags(rd_platform_windows::process::CREATE_NO_WINDOW_FLAG);
                }

                let mut child = match cmd.spawn() {
                    Ok(c) => c,
                    Err(e) => {
                        let msg = format!("启动 cloudflared 进程失败: {e}");
                        warn!(error = %e, path = %binary_path.display(), "failed to spawn cloudflared");
                        let mut st = status_bg.lock();
                        st.phase = TunnelRuntimePhase::Error;
                        st.last_error = Some(msg);
                        break;
                    }
                };

                if let Some(pid) = child.id() {
                    if let Some(ref guard) = *job_bg.lock() {
                        if let Err(e) = guard.assign_pid(pid) {
                            debug!(error = %e, pid, "unable to assign cloudflared pid to JobObject");
                        }
                    }
                }

                {
                    let mut st = status_bg.lock();
                    st.registered_connections = 0;
                    if st.restart_count == 0 {
                        st.phase = TunnelRuntimePhase::Starting;
                    } else {
                        st.phase = TunnelRuntimePhase::Reconnecting;
                    }
                }

                let permanent_auth_error = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let mut reader_handles = Vec::new();

                if let Some(stderr) = child.stderr.take() {
                    let st_c = Arc::clone(&status_bg);
                    let tok_c = token.clone();
                    let perm_c = Arc::clone(&permanent_auth_error);
                    reader_handles.push(tokio::spawn(async move {
                        let mut lines = BufReader::new(stderr).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            process_cloudflared_log_line(&line, &tok_c, &st_c, &perm_c);
                        }
                    }));
                }
                if let Some(stdout) = child.stdout.take() {
                    let st_c = Arc::clone(&status_bg);
                    let tok_c = token.clone();
                    let perm_c = Arc::clone(&permanent_auth_error);
                    reader_handles.push(tokio::spawn(async move {
                        let mut lines = BufReader::new(stdout).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            process_cloudflared_log_line(&line, &tok_c, &st_c, &perm_c);
                        }
                    }));
                }

                let started_at = Instant::now();
                let exit_status = tokio::select! {
                    _ = cancel_bg.cancelled() => {
                        let _ = child.start_kill();
                        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                        for h in reader_handles {
                            h.abort();
                        }
                        break;
                    }
                    res = child.wait() => {
                        for h in reader_handles {
                            let _ = tokio::time::timeout(Duration::from_millis(200), h).await;
                        }
                        res
                    }
                };

                if cancel_bg.is_cancelled() {
                    break;
                }

                if permanent_auth_error.load(std::sync::atomic::Ordering::Acquire) {
                    warn!("cloudflared exited due to invalid Tunnel Token; halting automatic restarts");
                    break;
                }

                if started_at.elapsed() >= Duration::from_secs(30) {
                    backoff = Duration::from_secs(2);
                }

                {
                    let mut st = status_bg.lock();
                    st.registered_connections = 0;
                    st.restart_count = st.restart_count.saturating_add(1);
                    st.phase = TunnelRuntimePhase::Reconnecting;
                    st.last_error = Some(match exit_status {
                        Ok(code) => format!(
                            "cloudflared 异常退出 ({code})，{} 秒后自动重连...",
                            backoff.as_secs()
                        ),
                        Err(e) => format!(
                            "监听 cloudflared 进程失败 ({e})，{} 秒后自动重连...",
                            backoff.as_secs()
                        ),
                    });
                }

                tokio::select! {
                    _ = cancel_bg.cancelled() => break,
                    _ = tokio::time::sleep(backoff) => {
                        backoff = (backoff * 2).min(max_backoff);
                    }
                }
            }

            // Ensure OS job guard is released when supervisor terminates
            let _ = job_bg.lock().take();
            let mut st = status_bg.lock();
            if cancel_bg.is_cancelled() {
                st.phase = TunnelRuntimePhase::Stopped;
                st.registered_connections = 0;
            }
        });

        Self {
            cancel,
            status,
            job_guard,
            task: Mutex::new(Some(task)),
        }
    }

    pub fn status(&self) -> TunnelRuntimeStatus {
        self.status.lock().clone()
    }

    /// Synchronously cancels supervision and drops the Job Object so `cloudflared` terminates immediately.
    pub fn stop_sync(&self) {
        self.cancel.cancel();
        let _ = self.job_guard.lock().take();
        if let Some(h) = self.task.lock().take() {
            h.abort();
        }
        let mut st = self.status.lock();
        st.phase = TunnelRuntimePhase::Stopped;
        st.registered_connections = 0;
    }

    pub async fn shutdown(self) {
        self.cancel.cancel();
        let handle = self.task.lock().take();
        if let Some(h) = handle {
            let _ = tokio::time::timeout(Duration::from_secs(3), h).await;
        }
        let _ = self.job_guard.lock().take();
    }
}

impl Drop for CloudflaredSupervisor {
    fn drop(&mut self) {
        self.stop_sync();
    }
}

fn process_cloudflared_log_line(
    line: &str,
    token: &str,
    status: &Mutex<TunnelRuntimeStatus>,
    permanent_auth_error: &std::sync::atomic::AtomicBool,
) {
    let clean = sanitize_tunnel_log_line(line, token);
    if clean.is_empty() {
        return;
    }
    let lower = clean.to_ascii_lowercase();
    let mut st = status.lock();
    st.last_log_hint = Some(clean.clone());

    if lower.contains("registered tunnel connection") {
        st.registered_connections = st.registered_connections.saturating_add(1).min(8);
        st.phase = TunnelRuntimePhase::Connected;
        st.last_error = None;
        info!(
            connections = st.registered_connections,
            "cloudflared registered tunnel connection"
        );
    } else if lower.contains("unregistered tunnel connection") {
        st.registered_connections = st.registered_connections.saturating_sub(1);
        if st.registered_connections == 0 && st.phase == TunnelRuntimePhase::Connected {
            st.phase = TunnelRuntimePhase::Reconnecting;
        }
    } else if detect_permanent_token_error(&lower) {
        permanent_auth_error.store(true, std::sync::atomic::Ordering::Release);
        st.phase = TunnelRuntimePhase::Error;
        st.registered_connections = 0;
        st.last_error = Some(
            "Cloudflare Tunnel Token 无效或已被撤销，请在 Zero Trust 重新复制并保存".into(),
        );
    } else if (lower.contains("err ") || lower.contains("error=") || lower.contains("failed to dial"))
        && st.phase != TunnelRuntimePhase::Connected
    {
        st.last_error = Some(clean);
    }
}

/// Probes both the local embedded loopback `iroh-relay` (`/healthz`) and the public HTTPS URL
/// via an HTTP/1.1 WebSocket upgrade to `/relay` (verifying Cloudflare Tunnel end-to-end reachability).
pub async fn probe_dedicated_channel(
    local_port: u16,
    public_url: &str,
    proxy_mode: ProxyMode,
) -> DedicatedChannelProbeResult {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let local_client = reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(3))
        .build();

    let (local_relay_ok, local_relay_message) = match local_client {
        Ok(client) => {
            let health_url = format!("http://127.0.0.1:{local_port}/healthz");
            match client.get(&health_url).send().await {
                Ok(resp) if resp.status().is_success() => (
                    true,
                    format!("本地内嵌 iroh-relay 正常响应 ({health_url}, HTTP {})", resp.status().as_u16()),
                ),
                Ok(resp) => (
                    false,
                    format!("本地端口 127.0.0.1:{local_port} 返回异常 HTTP {}", resp.status().as_u16()),
                ),
                Err(e) => (
                    false,
                    format!("本地内嵌 iroh-relay 未监听或无响应 (127.0.0.1:{local_port}): {e}"),
                ),
            }
        }
        Err(e) => (false, format!("初始化本地探活客户端失败: {e}")),
    };

    let trimmed_pub = public_url.trim().trim_end_matches('/').to_string();
    if trimmed_pub.is_empty() {
        return DedicatedChannelProbeResult {
            local_relay_ok,
            local_relay_message,
            public_url: String::new(),
            public_ws_ok: false,
            public_status_code: None,
            public_rtt_ms: None,
            public_message: "尚未配置对外公开域名 URL".into(),
        };
    }

    let parsed_pub = match url::Url::parse(&trimmed_pub) {
        Ok(u) => u,
        Err(e) => {
            return DedicatedChannelProbeResult {
                local_relay_ok,
                local_relay_message,
                public_url: trimmed_pub,
                public_ws_ok: false,
                public_status_code: None,
                public_rtt_ms: None,
                public_message: format!("对外公开域名 URL 格式无效: {e}"),
            };
        }
    };
    let is_loopback_http = parsed_pub.scheme() == "http"
        && matches!(
            parsed_pub.host_str(),
            Some("127.0.0.1") | Some("localhost") | Some("[::1]")
        );
    if (parsed_pub.scheme() != "https" && !is_loopback_http)
        || !parsed_pub.username().is_empty()
        || parsed_pub.password().is_some()
        || parsed_pub.host_str().is_none()
    {
        return DedicatedChannelProbeResult {
            local_relay_ok,
            local_relay_message,
            public_url: trimmed_pub,
            public_ws_ok: false,
            public_status_code: None,
            public_rtt_ms: None,
            public_message: "对外公开域名必须为有效的 https:// 地址且不能携带认证凭据".into(),
        };
    }

    let mut pub_builder = reqwest::Client::builder()
        .user_agent(format!("RemoteDesktop/{}", env!("CARGO_PKG_VERSION")))
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(12));
    if proxy_mode == ProxyMode::Direct {
        pub_builder = pub_builder.no_proxy();
    }

    let probe_url = format!("{trimmed_pub}/relay");
    let started = Instant::now();
    let (public_ws_ok, public_status_code, public_rtt_ms, public_message) = match pub_builder.build() {
        Ok(client) => {
            let res = client
                .get(&probe_url)
                .header("Connection", "Upgrade")
                .header("Upgrade", "websocket")
                .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
                .header("Sec-WebSocket-Version", "13")
                .header("Sec-WebSocket-Protocol", "iroh-relay-v2, iroh-relay-v1")
                .send()
                .await;
            let rtt = started.elapsed().as_millis() as u64;
            match res {
                Ok(resp) => {
                    let code = resp.status().as_u16();
                    if code == 101 {
                        (
                            true,
                            Some(code),
                            Some(rtt),
                            format!("公网专用通道 WebSocket 升级成功（HTTP 101，耗时 {rtt} ms）"),
                        )
                    } else if (300..400).contains(&code) {
                        (
                            false,
                            Some(code),
                            Some(rtt),
                            format!(
                                "对外地址返回重定向 HTTP {code}（预期 101）：请勿对该域名启用 Cloudflare Access 登录拦截或页面重定向规则"
                            ),
                        )
                    } else if code == 502 || code == 503 || code == 530 {
                        (
                            false,
                            Some(code),
                            Some(rtt),
                            format!(
                                "Cloudflare 边缘可达（HTTP {code}），但隧道无法回源本地：请检查 Public Hostname 是否指向 HTTP 127.0.0.1:{local_port} 且 cloudflared 已在线"
                            ),
                        )
                    } else {
                        (
                            false,
                            Some(code),
                            Some(rtt),
                            format!(
                                "对外地址返回 HTTP {code}（预期 101 Switching Protocols），请检查域名解析与 Tunnel 路由配置"
                            ),
                        )
                    }
                }
                Err(e) => (
                    false,
                    None,
                    None,
                    format!("访问对外通道 {probe_url} 失败（请检查 DNS 解析或网络连通性）: {e}"),
                ),
            }
        }
        Err(e) => (false, None, None, format!("初始化公网探测客户端失败: {e}")),
    };

    DedicatedChannelProbeResult {
        local_relay_ok,
        local_relay_message,
        public_url: trimmed_pub,
        public_ws_ok,
        public_status_code,
        public_rtt_ms,
        public_message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn checksum_and_version_parsers_and_url_security_work() {
        let body = r#"
Release 2026.12.0

SHA256 Checksums:
cloudflared-windows-amd64.exe: d0e5ea55d46d0d28e5b55029f5a960b08751594634eb75e43652aeeb0082bcba
cloudflared-linux-amd64: 485da512910b1ab3df3d35bbb49693458e15ae783098af30d1f31045fa1d1e3a
"#;
        let map = parse_cloudflared_release_checksums(body);
        assert_eq!(
            map.get("cloudflared-windows-amd64.exe").map(String::as_str),
            Some("d0e5ea55d46d0d28e5b55029f5a960b08751594634eb75e43652aeeb0082bcba")
        );
        assert_eq!(
            map.get("cloudflared-linux-amd64").map(String::as_str),
            Some("485da512910b1ab3df3d35bbb49693458e15ae783098af30d1f31045fa1d1e3a")
        );

        assert_eq!(
            parse_cloudflared_version_output(
                "cloudflared version 2026.12.0 (built 2026-12-01-1200 UTC)"
            ),
            Some("2026.12.0".to_string())
        );
        assert_eq!(parse_cloudflared_version_output("unrelated tool 1.0"), None);

        assert!(validate_github_https_url(
            "https://github.com/cloudflare/cloudflared/releases/download/2026.12.0/cloudflared-windows-amd64.exe",
            DownloadUrlPolicy::GitHubHttpsOnly
        )
        .is_ok());
        assert!(validate_github_https_url(
            "http://github.com/cloudflare/cloudflared",
            DownloadUrlPolicy::GitHubHttpsOnly
        )
        .is_err());
        assert!(validate_github_https_url(
            "https://evil.example.com/cloudflared.exe",
            DownloadUrlPolicy::GitHubHttpsOnly
        )
        .is_err());

        let redacted = sanitize_tunnel_log_line("using token secret_abc_1234567890 here", "secret_abc_1234567890");
        assert!(!redacted.contains("secret_abc_1234567890"));
        assert!(redacted.contains("<REDACTED>"));
    }

    #[tokio::test]
    async fn download_verifies_sha256_and_rejects_corrupted_payload() {
        let asset_name = preferred_asset_names().unwrap()[0];
        let mut fake_binary = if cfg!(target_os = "windows") {
            b"MZfake-cloudflared-binary-payload-123456".to_vec()
        } else {
            b"\x7fELFfake-cloudflared-binary-payload-123456".to_vec()
        };
        fake_binary.extend_from_slice(&[0x90; 128]);
        let good_sha = hex::encode(Sha256::digest(&fake_binary));
        let bad_sha = "0".repeat(64);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let payload_good = fake_binary.clone();
        let asset_str = asset_name.to_string();

        let srv = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut req_buf = [0u8; 2048];
                let n = sock.read(&mut req_buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                if path == "/good-api" {
                    let body = serde_json::json!({
                        "tag_name": "2026.12.0",
                        "draft": false,
                        "prerelease": false,
                        "body": format!("SHA256 Checksums:\n{asset_str}: {good_sha}\n"),
                        "assets": [{
                            "name": asset_str,
                            "browser_download_url": format!("http://{addr}/bin"),
                            "size": payload_good.len(),
                            "digest": format!("sha256:{good_sha}")
                        }]
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else if path == "/bad-api" {
                    let body = serde_json::json!({
                        "tag_name": "2026.12.0",
                        "draft": false,
                        "prerelease": false,
                        "body": "",
                        "assets": [{
                            "name": asset_str,
                            "browser_download_url": format!("http://{addr}/bin"),
                            "size": payload_good.len(),
                            "digest": format!("sha256:{bad_sha}")
                        }]
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else if path == "/bin" {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload_good.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&payload_good).await;
                }
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "rd_cf_dl_test_{}_{}",
            std::process::id(),
            rd_core::unix_ms()
        ));

        // 1. Corrupted/mismatched SHA-256 MUST fail and remove temp file
        let bad_res = download_cloudflared_binary_from_api(
            &dir,
            &format!("http://{addr}/bad-api"),
            ProxyMode::Direct,
            DownloadUrlPolicy::AllowLoopbackHttpForTest,
            |_| {},
        )
        .await;
        assert!(bad_res.is_err());
        assert!(!managed_cloudflared_path(&dir).exists());

        // 2. Valid SHA-256 installs atomically
        let good_res = download_cloudflared_binary_from_api(
            &dir,
            &format!("http://{addr}/good-api"),
            ProxyMode::Direct,
            DownloadUrlPolicy::AllowLoopbackHttpForTest,
            |_| {},
        )
        .await
        .unwrap();
        assert!(good_res.installed);
        assert!(managed_cloudflared_path(&dir).is_file());

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn probe_rejects_unsafe_public_urls() {
        let res_http = probe_dedicated_channel(
            3340,
            "http://169.254.169.254",
            ProxyMode::Direct,
        )
        .await;
        assert!(!res_http.public_ws_ok);
        assert!(res_http.public_status_code.is_none());
        assert!(res_http.public_message.contains("https://"));

        let res_cred = probe_dedicated_channel(
            3340,
            "https://user:pass@relay.example.com",
            ProxyMode::Direct,
        )
        .await;
        assert!(!res_cred.public_ws_ok);
        assert!(res_cred.public_status_code.is_none());
        assert!(res_cred.public_message.contains("凭据"));
    }
}
