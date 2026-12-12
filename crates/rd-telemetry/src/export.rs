use rd_core::{unix_ms, AppConfig, RdError, Result};
use serde_json::{json, Value};

use crate::metrics::TelemetryHub;

const REDACTED_KEYS: &[&str] = &[
    "secret_key",
    "private_key",
    "invite_token",
    "resume_token",
    "password",
    "password_hash",
    "clipboard_text",
    "credential",
    "auth_secret",
    "phc",
    "token",
];

fn looks_like_secret_value(s: &str) -> bool {
    let trimmed = s.trim();
    trimmed.starts_with("$argon2")
        || trimmed.contains("$argon2id$")
        || trimmed.contains("rd-invite://v1/")
        || trimmed.contains("-----BEGIN ")
}

fn redact_value(v: &mut Value) {
    match v {
        Value::Object(map) => {
            for (k, val) in map.iter_mut() {
                let lower = k.to_ascii_lowercase();
                if REDACTED_KEYS.iter().any(|s| lower.contains(s)) {
                    *val = Value::String("<REDACTED>".into());
                } else {
                    redact_value(val);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                redact_value(item);
            }
        }
        Value::String(s) if looks_like_secret_value(s) => {
            *s = "<REDACTED>".into();
        }
        _ => {}
    }
}

/// Produces a sanitized diagnostic bundle distinguishing network, capture, codec, and render bottlenecks.
pub fn export_sanitized_diagnostics(
    hub: &TelemetryHub,
    config: &AppConfig,
    local_endpoint_id: &str,
    network_diag: Value,
) -> Result<String> {
    let snap = hub.snapshot();
    let (rtt_p, enc_p, dec_p) = hub.percentiles();

    let bottleneck = if snap.path_kind == crate::snapshot::PathKind::Relay && snap.relay_traffic_ratio > 0.5 {
        "当前主传输路径为 Relay 中继，受限于中继 WebSocket/TCP 队列与带宽限流"
    } else if snap.encode_p95_ms.unwrap_or(0.0) > 10.0 {
        "编码耗时偏高（P95 > 10ms），请核查 GPU 硬件编码器负载或降低分辨率"
    } else if snap.decode_p95_ms.unwrap_or(0.0) > 10.0 {
        "解码耗时偏高（P95 > 10ms），请核查 D3D11VA 硬解状态"
    } else if snap.rtt_p95_ms.unwrap_or(0.0) > 50.0 {
        "网络 RTT 较高或波动明显，建议检查链路质量与丢包"
    } else {
        "各环节运行在低延迟健康区间"
    };

    let mut payload = json!({
        "exported_at_unix_ms": unix_ms(),
        "local_endpoint_id": local_endpoint_id,
        "effective_policy": config.effective_policy(),
        "bottleneck_hint": bottleneck,
        "telemetry": snap,
        "percentiles": {
            "rtt": rtt_p,
            "encode": enc_p,
            "decode": dec_p,
        },
        "network_diagnostics": network_diag,
    });
    redact_value(&mut payload);

    serde_json::to_string_pretty(&payload)
        .map_err(|e| RdError::Other(anyhow::anyhow!("导出诊断 JSON 失败: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_export_redacts_secret_keys_and_secret_value_patterns() {
        let hub = TelemetryHub::new(500);
        let cfg = AppConfig::default();
        let diag = json!({
            "bound_sockets": ["127.0.0.1:4433"],
            "leaked_password": "plain-password",
            "leaked_phc_note": "hash=$argon2id$v=19$m=19456,t=2,p=1$salt$hash",
            "leaked_invite": "rd-invite://v1/secret_payload"
        });
        let out = export_sanitized_diagnostics(&hub, &cfg, "ep-123", diag).unwrap();
        assert!(!out.contains("plain-password"));
        assert!(!out.contains("$argon2"));
        assert!(!out.contains("rd-invite://v1/"));
        assert!(out.contains("<REDACTED>"));
    }
}
