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

/// Checks whether a given `RelayUrl` is permitted under the active security/network policy.
pub fn is_relay_url_allowed(url: &RelayUrl, policy: &EffectivePolicy) -> bool {
    let matches_custom = || {
        policy
            .active_custom_relays
            .iter()
            .filter_map(|u| normalize_relay_url(u).ok())
            .any(|allowed| &allowed == url)
    };

    match policy.mode {
        NetworkMode::LanOnly | NetworkMode::DirectOnly => false,
        NetworkMode::Private => matches_custom(),
        NetworkMode::Auto => {
            if policy.official_relay_active {
                true
            } else if policy.custom_relay_active {
                matches_custom()
            } else {
                false
            }
        }
    }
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
        if is_relay_url_allowed(&url, policy) && !out.contains(&url) {
            out.push(url);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rd_core::AppConfig;

    #[test]
    fn relay_policy_strictly_isolates_modes_and_whitelists_private_relays() {
        let mut cfg = AppConfig::default();
        cfg.network.mode = NetworkMode::LanOnly;
        let lan_policy = cfg.effective_policy();
        assert!(filter_relay_urls_by_policy(
            &["https://relay.example.com".to_string()],
            &lan_policy
        )
        .is_empty());

        cfg.network.mode = NetworkMode::DirectOnly;
        let direct_policy = cfg.effective_policy();
        assert!(filter_relay_urls_by_policy(
            &["https://relay.example.com".to_string()],
            &direct_policy
        )
        .is_empty());

        cfg.network.mode = NetworkMode::Private;
        cfg.network.relay.custom_enabled = true;
        cfg.network.relay.custom_urls = vec!["https://private-relay.corp.local".to_string()];
        let priv_policy = cfg.effective_policy();
        let filtered = filter_relay_urls_by_policy(
            &[
                "https://euc1-1.relay.n0.iroh-canary.iroh.link/".to_string(),
                "https://private-relay.corp.local/".to_string(),
            ],
            &priv_policy,
        );
        assert_eq!(filtered.len(), 1);
        assert_eq!(
            filtered[0],
            normalize_relay_url("https://private-relay.corp.local").unwrap()
        );
    }
}
