use iroh::{RelayMode, RelayUrl};
use rd_core::{EffectivePolicy, NetworkMode, RdError, Result};
use std::str::FromStr;

pub fn normalize_relay_url(raw: &str) -> Result<RelayUrl> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(RdError::Config("Relay URL 不能为空".into()));
    }
    RelayUrl::from_str(trimmed)
        .map_err(|e| RdError::Config(format!("无效的 Relay URL ({trimmed}): {e}")))
}

pub fn build_relay_mode(policy: &EffectivePolicy) -> Result<RelayMode> {
    match policy.mode {
        NetworkMode::LanOnly | NetworkMode::DirectOnly => Ok(RelayMode::Disabled),
        NetworkMode::Private => {
            let mut urls = Vec::new();
            for raw in &policy.active_custom_relays {
                urls.push(normalize_relay_url(raw)?);
            }
            if urls.is_empty() {
                Ok(RelayMode::Disabled)
            } else {
                Ok(RelayMode::custom(urls))
            }
        }
        NetworkMode::Auto => {
            if policy.custom_relay_active && !policy.official_relay_active {
                let mut urls = Vec::new();
                for raw in &policy.active_custom_relays {
                    urls.push(normalize_relay_url(raw)?);
                }
                if urls.is_empty() {
                    Ok(RelayMode::Disabled)
                } else {
                    Ok(RelayMode::custom(urls))
                }
            } else if policy.custom_relay_active && policy.official_relay_active {
                let map = iroh::defaults::prod::default_relay_map();
                for raw in &policy.active_custom_relays {
                    let url = normalize_relay_url(raw)?;
                    map.insert(url.clone(), std::sync::Arc::new(iroh::RelayConfig::from(url)));
                }
                Ok(RelayMode::Custom(map))
            } else if policy.official_relay_active {
                Ok(RelayMode::Default)
            } else {
                Ok(RelayMode::Disabled)
            }
        }
    }
}

pub fn filter_relay_urls_by_policy(urls: &[String], policy: &EffectivePolicy) -> Vec<RelayUrl> {
    let mut out = Vec::new();
    for raw in urls {
        let Ok(url) = normalize_relay_url(raw) else {
            continue;
        };
        let allowed = match policy.mode {
            NetworkMode::LanOnly | NetworkMode::DirectOnly => false,
            NetworkMode::Private => policy
                .active_custom_relays
                .iter()
                .any(|u| u.trim_end_matches('/') == raw.trim().trim_end_matches('/')),
            NetworkMode::Auto => true,
        };
        if allowed {
            out.push(url);
        }
    }
    out
}
