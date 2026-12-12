use parking_lot::Mutex;
use rd_core::{
    unix_ms, AppConfig, QualityPresetId, RdError, Result, SessionPermissions, TrustStatus,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::{Path, PathBuf};
use tracing::info;

use crate::models::{
    FileTransferRecord, QualityProfileRow, RelayConfigRow, SecurityAuditRow,
    SessionHistoryRow, TrustedDeviceRow,
};

const CURRENT_SCHEMA_VERSION: i64 = 1;

pub struct Storage {
    conn: Mutex<Connection>,
    data_dir: PathBuf,
    config_path: PathBuf,
}

impl Storage {
    pub fn open(data_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| RdError::Storage(format!("创建数据目录失败: {e}")))?;
        let db_path = data_dir.join("remote_desktop.db");
        let conn = Connection::open(&db_path)
            .map_err(|e| RdError::Storage(format!("打开 SQLite 数据库失败: {e}")))?;

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )
        .map_err(|e| RdError::Storage(format!("设置 SQLite WAL 模式失败: {e}")))?;

        let storage = Self {
            conn: Mutex::new(conn),
            data_dir: data_dir.to_path_buf(),
            config_path: data_dir.join("config.toml"),
        };
        storage.migrate()?;
        info!(?db_path, "SQLite WAL storage initialized");
        Ok(storage)
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    fn migrate(&self) -> Result<()> {
        let mut conn = self.conn.lock();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                version INTEGER PRIMARY KEY,
                applied_at INTEGER NOT NULL
            );",
        )
        .map_err(|e| RdError::Storage(format!("初始化迁移表失败: {e}")))?;

        let applied: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
                [],
                |row| row.get(0),
            )
            .map_err(|e| RdError::Storage(format!("查询迁移版本失败: {e}")))?;

        if applied < CURRENT_SCHEMA_VERSION {
            let tx = conn
                .transaction()
                .map_err(|e| RdError::Storage(format!("开启迁移事务失败: {e}")))?;

            // Spec Chapter 13: all 9 required tables (no plaintext secrets / private keys)
            tx.execute_batch(
                "
                CREATE TABLE IF NOT EXISTS local_device (
                    endpoint_id TEXT PRIMARY KEY,
                    device_name TEXT NOT NULL,
                    created_at INTEGER NOT NULL
                );

                CREATE TABLE IF NOT EXISTS trusted_device (
                    endpoint_id TEXT PRIMARY KEY,
                    alias TEXT NOT NULL,
                    trust_level TEXT NOT NULL,
                    favorite INTEGER NOT NULL DEFAULT 0,
                    platform TEXT NOT NULL DEFAULT 'unknown',
                    last_seen INTEGER NOT NULL
                );

                CREATE TABLE IF NOT EXISTS device_permission (
                    endpoint_id TEXT NOT NULL,
                    permission TEXT NOT NULL,
                    enabled INTEGER NOT NULL,
                    PRIMARY KEY (endpoint_id, permission),
                    FOREIGN KEY (endpoint_id) REFERENCES trusted_device(endpoint_id) ON DELETE CASCADE
                );

                CREATE TABLE IF NOT EXISTS session_history (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    session_id TEXT NOT NULL,
                    peer_id TEXT NOT NULL,
                    peer_name TEXT NOT NULL DEFAULT '',
                    direction TEXT NOT NULL,
                    path_kind TEXT NOT NULL DEFAULT 'unknown',
                    started_at INTEGER NOT NULL,
                    duration_ms INTEGER NOT NULL,
                    result TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS relay_config (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    relay_url TEXT NOT NULL UNIQUE,
                    enabled INTEGER NOT NULL,
                    profile TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS app_settings (
                    setting_key TEXT PRIMARY KEY,
                    setting_value TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS quality_profile (
                    id TEXT PRIMARY KEY,
                    label TEXT NOT NULL,
                    width INTEGER NOT NULL,
                    height INTEGER NOT NULL,
                    fps INTEGER NOT NULL,
                    bitrate_kbps INTEGER NOT NULL
                );

                CREATE TABLE IF NOT EXISTS file_transfer (
                    transfer_id TEXT PRIMARY KEY,
                    peer_id TEXT NOT NULL,
                    file_name TEXT NOT NULL,
                    direction TEXT NOT NULL DEFAULT 'download',
                    total_bytes INTEGER NOT NULL DEFAULT 0,
                    hash TEXT NOT NULL,
                    offset INTEGER NOT NULL,
                    status TEXT NOT NULL,
                    updated_at INTEGER NOT NULL
                );

                CREATE TABLE IF NOT EXISTS security_audit (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    event_type TEXT NOT NULL,
                    peer_id TEXT NOT NULL,
                    detail TEXT NOT NULL DEFAULT '',
                    event_time INTEGER NOT NULL
                );
                ",
            )
            .map_err(|e| RdError::Storage(format!("创建数据库表结构失败: {e}")))?;

            let presets = [
                (QualityPresetId::UltraLowBandwidth, "极低带宽 (540p15)", 1000u32),
                (QualityPresetId::Smooth, "流畅 (720p30)", 3000),
                (QualityPresetId::Balanced, "均衡 (1080p30)", 6000),
                (QualityPresetId::Hd60, "高清 (1080p60)", 15000),
                (QualityPresetId::Uhd2k60, "超清 (1440p60)", 25000),
                (QualityPresetId::HighRefresh144, "高帧率 (1440p144)", 60000),
                (QualityPresetId::Uhd4k60, "4K 高清 (2160p60)", 50000),
                (QualityPresetId::Uhd4k120, "4K 高帧率 (2160p120)", 100000),
            ];
            for (preset, label, max_kbps) in presets {
                let (w, h, fps, _, _) = preset.target_spec();
                tx.execute(
                    "INSERT OR IGNORE INTO quality_profile (id, label, width, height, fps, bitrate_kbps)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![preset.as_str(), label, w, h, fps, max_kbps],
                )
                .map_err(|e| RdError::Storage(format!("写入默认画质预设失败: {e}")))?;
            }

            tx.execute(
                "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
                params![CURRENT_SCHEMA_VERSION, unix_ms() as i64],
            )
            .map_err(|e| RdError::Storage(format!("记录迁移版本失败: {e}")))?;
            tx.commit()
                .map_err(|e| RdError::Storage(format!("提交迁移事务失败: {e}")))?;
        }
        Ok(())
    }

    pub fn load_or_init_config(&self) -> Result<AppConfig> {
        if self.config_path.exists() {
            let text = std::fs::read_to_string(&self.config_path)
                .map_err(|e| RdError::Storage(format!("读取配置文件失败: {e}")))?;
            return AppConfig::from_toml_str(&text);
        }
        let cfg = AppConfig::default();
        self.save_config(&cfg)?;
        Ok(cfg)
    }

    pub fn save_config(&self, cfg: &AppConfig) -> Result<()> {
        cfg.validate()?;
        let toml_text = cfg.to_toml_string()?;
        std::fs::write(&self.config_path, toml_text)
            .map_err(|e| RdError::Storage(format!("写入配置文件失败: {e}")))
    }

    pub fn upsert_local_device(&self, endpoint_id: &str, device_name: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO local_device (endpoint_id, device_name, created_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(endpoint_id) DO UPDATE SET device_name = excluded.device_name",
            params![endpoint_id, device_name, unix_ms() as i64],
        )
        .map_err(|e| RdError::Storage(format!("保存 local_device 失败: {e}")))?;
        Ok(())
    }

    pub fn get_local_device_name(&self, endpoint_id: &str) -> Result<Option<String>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT device_name FROM local_device WHERE endpoint_id = ?1",
            params![endpoint_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| RdError::Storage(format!("查询本机设备名失败: {e}")))
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        let lower_key = key.trim().to_ascii_lowercase();
        if matches!(
            lower_key.as_str(),
            "password"
                | "host_password"
                | "unattended_password"
                | "private_key"
                | "secret_key"
                | "resume_token"
                | "invite_token"
        ) {
            return Err(RdError::Security(format!(
                "安全策略禁止在 app_settings 中明文存储敏感凭据键: {key}"
            )));
        }
        if lower_key == "host_password_hash" && !value.is_empty() && !value.starts_with("$argon2") {
            return Err(RdError::Security(
                "host_password_hash 必须为有效的 Argon2id PHC 哈希格式".into(),
            ));
        }
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO app_settings (setting_key, setting_value)
             VALUES (?1, ?2)
             ON CONFLICT(setting_key) DO UPDATE SET setting_value = excluded.setting_value",
            params![key, value],
        )
        .map_err(|e| RdError::Storage(format!("写入 app_settings 失败: {e}")))?;
        Ok(())
    }

    /// Reserves a monotonically increasing `session_epoch` base across process restarts
    /// so a restarted host never reuses a recently active `session_epoch`.
    pub fn reserve_epoch_base(&self, step: u32) -> Result<u32> {
        let prev = self
            .get_setting("last_session_epoch")?
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        let inc = step.clamp(1, 1024);
        let next_reserved = prev.saturating_add(inc).min(u32::MAX - 65_536);
        self.set_setting("last_session_epoch", &next_reserved.to_string())?;
        Ok(prev.saturating_add(1).max(1))
    }

    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT setting_value FROM app_settings WHERE setting_key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| RdError::Storage(format!("查询 app_settings 失败: {e}")))
    }

    pub fn upsert_trusted_device(&self, row: &TrustedDeviceRow) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction()
            .map_err(|e| RdError::Storage(format!("开启设备事务失败: {e}")))?;

        let trust_str = trust_to_str(row.trust_level);
        tx.execute(
            "INSERT INTO trusted_device (endpoint_id, alias, trust_level, favorite, platform, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(endpoint_id) DO UPDATE SET
                alias = excluded.alias,
                trust_level = excluded.trust_level,
                favorite = excluded.favorite,
                platform = excluded.platform,
                last_seen = excluded.last_seen",
            params![
                row.endpoint_id,
                row.alias,
                trust_str,
                row.favorite as i64,
                row.platform,
                row.last_seen
            ],
        )
        .map_err(|e| RdError::Storage(format!("写入 trusted_device 失败: {e}")))?;

        let perms = permissions_pairs(&row.permissions);
        for (name, enabled) in perms {
            tx.execute(
                "INSERT INTO device_permission (endpoint_id, permission, enabled)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(endpoint_id, permission) DO UPDATE SET enabled = excluded.enabled",
                params![row.endpoint_id, name, enabled as i64],
            )
            .map_err(|e| RdError::Storage(format!("写入 device_permission 失败: {e}")))?;
        }
        tx.commit()
            .map_err(|e| RdError::Storage(format!("提交设备事务失败: {e}")))?;
        Ok(())
    }

    pub fn get_trusted_device(&self, endpoint_id: &str) -> Result<Option<TrustedDeviceRow>> {
        let conn = self.conn.lock();
        let basic = conn
            .query_row(
                "SELECT endpoint_id, alias, trust_level, favorite, platform, last_seen
                 FROM trusted_device WHERE endpoint_id = ?1",
                params![endpoint_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)? != 0,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| RdError::Storage(format!("查询设备失败: {e}")))?;

        let Some((id, alias, trust_str, favorite, platform, last_seen)) = basic else {
            return Ok(None);
        };
        let perms = load_device_permissions(&conn, &id)?;
        Ok(Some(TrustedDeviceRow {
            endpoint_id: id,
            alias,
            trust_level: str_to_trust(&trust_str),
            favorite,
            platform,
            last_seen,
            permissions: perms,
        }))
    }

    pub fn list_trusted_devices(&self) -> Result<Vec<TrustedDeviceRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT endpoint_id, alias, trust_level, favorite, platform, last_seen
                 FROM trusted_device ORDER BY favorite DESC, last_seen DESC",
            )
            .map_err(|e| RdError::Storage(format!("准备设备列表查询失败: {e}")))?;

        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)? != 0,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })
            .map_err(|e| RdError::Storage(format!("读取设备列表失败: {e}")))?;

        let mut out = Vec::new();
        for item in rows {
            let (id, alias, trust_str, favorite, platform, last_seen) =
                item.map_err(|e| RdError::Storage(format!("解析设备行失败: {e}")))?;
            let perms = load_device_permissions(&conn, &id)?;
            out.push(TrustedDeviceRow {
                endpoint_id: id,
                alias,
                trust_level: str_to_trust(&trust_str),
                favorite,
                platform,
                last_seen,
                permissions: perms,
            });
        }
        Ok(out)
    }

    pub fn remove_trusted_device(&self, endpoint_id: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM trusted_device WHERE endpoint_id = ?1",
            params![endpoint_id],
        )
        .map_err(|e| RdError::Storage(format!("删除设备失败: {e}")))?;
        Ok(())
    }

    pub fn clear_all_trust_relations(&self) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute("UPDATE trusted_device SET trust_level = 'untrusted'", [])
            .map_err(|e| RdError::Storage(format!("重置设备信任关系失败: {e}")))?;
        Ok(())
    }

    pub fn record_session_history(&self, row: &SessionHistoryRow) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO session_history (session_id, peer_id, peer_name, direction, path_kind, started_at, duration_ms, result)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                row.session_id,
                row.peer_id,
                row.peer_name,
                row.direction,
                row.path_kind,
                row.started_at,
                row.duration_ms,
                row.result
            ],
        )
        .map_err(|e| RdError::Storage(format!("写入会话历史失败: {e}")))?;
        Ok(())
    }

    pub fn list_session_history(&self, limit: usize) -> Result<Vec<SessionHistoryRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, session_id, peer_id, peer_name, direction, path_kind, started_at, duration_ms, result
                 FROM session_history ORDER BY id DESC LIMIT ?1",
            )
            .map_err(|e| RdError::Storage(format!("准备会话历史查询失败: {e}")))?;
        let rows = stmt
            .query_map(params![limit as i64], |r| {
                Ok(SessionHistoryRow {
                    id: r.get(0)?,
                    session_id: r.get(1)?,
                    peer_id: r.get(2)?,
                    peer_name: r.get(3)?,
                    direction: r.get(4)?,
                    path_kind: r.get(5)?,
                    started_at: r.get(6)?,
                    duration_ms: r.get(7)?,
                    result: r.get(8)?,
                })
            })
            .map_err(|e| RdError::Storage(format!("查询会话历史失败: {e}")))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| RdError::Storage(format!("解析会话历史失败: {e}")))
    }

    pub fn append_security_audit(&self, event_type: &str, peer_id: &str, detail: &str) -> Result<()> {
        let safe_detail = sanitize_audit_detail(detail, 1024);
        let safe_peer = truncate_utf8(peer_id, 128);
        let safe_event = truncate_utf8(event_type, 96);
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO security_audit (event_type, peer_id, detail, event_time)
             VALUES (?1, ?2, ?3, ?4)",
            params![safe_event, safe_peer, safe_detail, unix_ms() as i64],
        )
        .map_err(|e| RdError::Storage(format!("写入安全审计失败: {e}")))?;
        Ok(())
    }

    pub fn list_security_audit(&self, limit: usize) -> Result<Vec<SecurityAuditRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, event_type, peer_id, detail, event_time
                 FROM security_audit ORDER BY id DESC LIMIT ?1",
            )
            .map_err(|e| RdError::Storage(format!("准备安全审计查询失败: {e}")))?;
        let rows = stmt
            .query_map(params![limit as i64], |r| {
                Ok(SecurityAuditRow {
                    id: r.get(0)?,
                    event_type: r.get(1)?,
                    peer_id: r.get(2)?,
                    detail: r.get(3)?,
                    event_time: r.get(4)?,
                })
            })
            .map_err(|e| RdError::Storage(format!("查询安全审计失败: {e}")))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| RdError::Storage(format!("解析安全审计失败: {e}")))
    }

    pub fn upsert_file_transfer(&self, rec: &FileTransferRecord) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO file_transfer (transfer_id, peer_id, file_name, direction, total_bytes, hash, offset, status, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(transfer_id) DO UPDATE SET
                offset = excluded.offset,
                status = excluded.status,
                updated_at = excluded.updated_at",
            params![
                rec.transfer_id,
                rec.peer_id,
                rec.file_name,
                rec.direction,
                rec.total_bytes as i64,
                rec.hash,
                rec.offset as i64,
                rec.status,
                rec.updated_at
            ],
        )
        .map_err(|e| RdError::Storage(format!("保存断点续传状态失败: {e}")))?;
        Ok(())
    }

    pub fn get_file_transfer(&self, transfer_id: &str) -> Result<Option<FileTransferRecord>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT transfer_id, peer_id, file_name, direction, total_bytes, hash, offset, status, updated_at
             FROM file_transfer WHERE transfer_id = ?1",
            params![transfer_id],
            |r| {
                Ok(FileTransferRecord {
                    transfer_id: r.get(0)?,
                    peer_id: r.get(1)?,
                    file_name: r.get(2)?,
                    direction: r.get(3)?,
                    total_bytes: r.get::<_, i64>(4)? as u64,
                    hash: r.get(5)?,
                    offset: r.get::<_, i64>(6)? as u64,
                    status: r.get(7)?,
                    updated_at: r.get(8)?,
                })
            },
        )
        .optional()
        .map_err(|e| RdError::Storage(format!("查询断点续传记录失败: {e}")))
    }

    pub fn list_file_transfers(&self, limit: usize) -> Result<Vec<FileTransferRecord>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT transfer_id, peer_id, file_name, direction, total_bytes, hash, offset, status, updated_at
                 FROM file_transfer ORDER BY updated_at DESC LIMIT ?1",
            )
            .map_err(|e| RdError::Storage(format!("查询文件传输记录失败: {e}")))?;
        let rows = stmt
            .query_map(params![limit as i64], |r| {
                Ok(FileTransferRecord {
                    transfer_id: r.get(0)?,
                    peer_id: r.get(1)?,
                    file_name: r.get(2)?,
                    direction: r.get(3)?,
                    total_bytes: r.get::<_, i64>(4)? as u64,
                    hash: r.get(5)?,
                    offset: r.get::<_, i64>(6)? as u64,
                    status: r.get(7)?,
                    updated_at: r.get(8)?,
                })
            })
            .map_err(|e| RdError::Storage(format!("读取文件传输记录失败: {e}")))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| RdError::Storage(format!("解析文件传输记录失败: {e}")))
    }

    pub fn list_quality_profiles(&self) -> Result<Vec<QualityProfileRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare("SELECT id, label, width, height, fps, bitrate_kbps FROM quality_profile")
            .map_err(|e| RdError::Storage(format!("查询画质预设失败: {e}")))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(QualityProfileRow {
                    id: r.get(0)?,
                    label: r.get(1)?,
                    width: r.get(2)?,
                    height: r.get(3)?,
                    fps: r.get(4)?,
                    bitrate_kbps: r.get(5)?,
                })
            })
            .map_err(|e| RdError::Storage(format!("读取画质预设失败: {e}")))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| RdError::Storage(format!("解析画质预设失败: {e}")))
    }

    pub fn list_relay_configs(&self) -> Result<Vec<RelayConfigRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare("SELECT id, relay_url, enabled, profile FROM relay_config ORDER BY id ASC")
            .map_err(|e| RdError::Storage(format!("查询 Relay 配置失败: {e}")))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(RelayConfigRow {
                    id: r.get(0)?,
                    relay_url: r.get(1)?,
                    enabled: r.get::<_, i64>(2)? != 0,
                    profile: r.get(3)?,
                })
            })
            .map_err(|e| RdError::Storage(format!("读取 Relay 配置失败: {e}")))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| RdError::Storage(format!("解析 Relay 配置失败: {e}")))
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn sanitize_audit_detail(detail: &str, max_bytes: usize) -> String {
    if detail.contains("$argon2")
        || detail.contains("rd-invite://v1/")
        || detail.contains("-----BEGIN ")
    {
        return "<REDACTED_SENSITIVE_DETAIL>".to_string();
    }
    truncate_utf8(detail, max_bytes).to_string()
}

fn trust_to_str(t: TrustStatus) -> &'static str {
    match t {
        TrustStatus::Untrusted => "untrusted",
        TrustStatus::AskEachTime => "ask_each_time",
        TrustStatus::Trusted => "trusted",
        TrustStatus::Blocked => "blocked",
    }
}

fn str_to_trust(s: &str) -> TrustStatus {
    match s {
        "trusted" => TrustStatus::Trusted,
        "ask_each_time" => TrustStatus::AskEachTime,
        "blocked" => TrustStatus::Blocked,
        _ => TrustStatus::Untrusted,
    }
}

fn permissions_pairs(p: &SessionPermissions) -> [(&'static str, bool); 10] {
    [
        ("view_desktop", p.view_desktop),
        ("control_mouse", p.control_mouse),
        ("control_keyboard", p.control_keyboard),
        ("receive_audio", p.receive_audio),
        ("clipboard_read", p.clipboard_read),
        ("clipboard_write", p.clipboard_write),
        ("file_upload", p.file_upload),
        ("file_download", p.file_download),
        ("switch_display", p.switch_display),
        ("unattended", p.unattended),
    ]
}

fn load_device_permissions(conn: &Connection, endpoint_id: &str) -> Result<SessionPermissions> {
    let mut perms = SessionPermissions::default();
    let mut stmt = conn
        .prepare("SELECT permission, enabled FROM device_permission WHERE endpoint_id = ?1")
        .map_err(|e| RdError::Storage(format!("查询设备权限失败: {e}")))?;
    let rows = stmt
        .query_map(params![endpoint_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0))
        })
        .map_err(|e| RdError::Storage(format!("读取设备权限失败: {e}")))?;

    for row in rows {
        let (name, enabled) = row.map_err(|e| RdError::Storage(format!("解析权限行失败: {e}")))?;
        match name.as_str() {
            "view_desktop" => perms.view_desktop = enabled,
            "control_mouse" => perms.control_mouse = enabled,
            "control_keyboard" => perms.control_keyboard = enabled,
            "receive_audio" => perms.receive_audio = enabled,
            "clipboard_read" => perms.clipboard_read = enabled,
            "clipboard_write" => perms.clipboard_write = enabled,
            "file_upload" => perms.file_upload = enabled,
            "file_download" => perms.file_download = enabled,
            "switch_display" => perms.switch_display = enabled,
            "unattended" => perms.unattended = enabled,
            _ => {}
        }
    }
    Ok(perms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_wal_creates_9_tables_and_crud_works() {
        let tmp = std::env::temp_dir().join(format!("rd_storage_test_{}", unix_ms()));
        let _ = std::fs::remove_dir_all(&tmp);
        let storage = Storage::open(&tmp).unwrap();

        storage.upsert_local_device("ep-local", "DevHost").unwrap();
        assert_eq!(
            storage.get_local_device_name("ep-local").unwrap().as_deref(),
            Some("DevHost")
        );

        let dev = TrustedDeviceRow {
            endpoint_id: "ep-peer-1".into(),
            alias: "Workstation".into(),
            trust_level: TrustStatus::Trusted,
            favorite: true,
            platform: "windows".into(),
            last_seen: 1000,
            permissions: SessionPermissions::from_preset(rd_core::PermissionPreset::StandardControl),
        };
        storage.upsert_trusted_device(&dev).unwrap();
        let loaded = storage.get_trusted_device("ep-peer-1").unwrap().unwrap();
        assert_eq!(loaded.alias, "Workstation");
        assert!(loaded.permissions.control_mouse);
        assert!(!loaded.permissions.file_upload);

        storage
            .append_security_audit("auth_granted", "ep-peer-1", "standard_control")
            .unwrap();
        assert_eq!(storage.list_security_audit(10).unwrap().len(), 1);
        assert_eq!(storage.list_quality_profiles().unwrap().len(), 8);

        // Security guard: plaintext password / secret keys must be rejected by set_setting
        assert!(storage.set_setting("host_password", "PlainSecret").is_err());
        assert!(storage.set_setting("resume_token", "tok123").is_err());
        assert!(storage.set_setting("host_password_hash", "not_argon2").is_err());
        storage
            .set_setting("host_password_hash", "$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA")
            .unwrap();
        storage.set_setting("host_password_hash", "").unwrap();

        // Security audit redaction guard
        storage
            .append_security_audit("leak_probe", "ep-peer-1", "bad $argon2id$v=19$secret")
            .unwrap();
        let audits = storage.list_security_audit(5).unwrap();
        assert!(!audits[0].detail.contains("$argon2"));

        // Monotonic epoch base reservation across simulated restarts
        let e1 = storage.reserve_epoch_base(16).unwrap();
        let e2 = storage.reserve_epoch_base(16).unwrap();
        assert!(e2 > e1);

        drop(storage);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
