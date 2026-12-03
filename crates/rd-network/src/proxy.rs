use iroh::dns::{
    BoxIter, DnsError, DnsResolver, FallbackMode, NameserverConfig, Resolver, TxtRecordData,
    DNS_TIMEOUT,
};
use n0_future::boxed::BoxFuture;
use parking_lot::Mutex;
use rd_core::ProxyMode;
use rd_platform_windows::network::is_proxy_tun_ip;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::OnceLock;
use tracing::{debug, info, warn};

const PROXY_ENV_KEYS: [&str; 6] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];

const NO_PROXY_ENV_KEYS: [&str; 2] = ["NO_PROXY", "no_proxy"];

static ENV_MUTEX: Mutex<()> = Mutex::new(());
static ORIGINAL_PROXY_ENV: OnceLock<Vec<(&'static str, Option<String>)>> = OnceLock::new();

#[derive(Debug, Clone)]
pub struct ProxyPolicyReport {
    pub mode: ProxyMode,
    pub env_proxy_detected_originally: bool,
    pub env_vars_cleared: Vec<String>,
    pub no_proxy_forced: bool,
}

fn capture_original_env_locked() -> &'static [(&'static str, Option<String>)] {
    ORIGINAL_PROXY_ENV
        .get_or_init(|| {
            PROXY_ENV_KEYS
                .iter()
                .chain(NO_PROXY_ENV_KEYS.iter())
                .map(|&k| (k, std::env::var(k).ok()))
                .collect()
        })
        .as_slice()
}

/// Returns true if the process originally inherited any HTTP/HTTPS/ALL proxy environment variables,
/// even after [`apply_process_proxy_policy`] cleared them in `ProxyMode::Direct`.
pub fn original_env_proxy_detected() -> bool {
    let _guard = ENV_MUTEX.lock();
    let orig = capture_original_env_locked();
    orig.iter().any(|(k, v)| {
        PROXY_ENV_KEYS.contains(k)
            && v.as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
    })
}

/// Applies the process-wide proxy policy.
///
/// In `ProxyMode::Direct`, removes `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` (upper and lower case)
/// inside the current process and sets `NO_PROXY=*` so dependencies like Iroh 1.5's
/// `PkarrRelayClient` (which constructs a `reqwest::Client` with default system env proxy enabled)
/// bypass local HTTP/SOCKS proxies completely.
///
/// In `ProxyMode::SystemEnv`, restores the original inherited environment snapshot.
/// Never logs proxy values because they may contain credentials.
pub fn apply_process_proxy_policy(mode: ProxyMode) -> ProxyPolicyReport {
    let _guard = ENV_MUTEX.lock();
    let orig = capture_original_env_locked();
    let env_proxy_detected_originally = orig.iter().any(|(k, v)| {
        PROXY_ENV_KEYS.contains(k)
            && v.as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
    });

    match mode {
        ProxyMode::Direct => {
            let mut cleared = Vec::new();
            for key in PROXY_ENV_KEYS {
                if std::env::var_os(key).is_some() {
                    std::env::remove_var(key);
                    cleared.push(key.to_string());
                }
            }
            for key in NO_PROXY_ENV_KEYS {
                std::env::set_var(key, "*");
            }
            if !cleared.is_empty() {
                info!(
                    cleared_vars = ?cleared,
                    "ProxyMode::Direct active: bypassed inherited process proxy env vars"
                );
            }
            ProxyPolicyReport {
                mode,
                env_proxy_detected_originally,
                env_vars_cleared: cleared,
                no_proxy_forced: true,
            }
        }
        ProxyMode::SystemEnv => {
            for (key, orig_val) in orig {
                match orig_val {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
            info!(
                env_proxy_detected_originally,
                "ProxyMode::SystemEnv active: restored inherited proxy env vars"
            );
            ProxyPolicyReport {
                mode,
                env_proxy_detected_originally,
                env_vars_cleared: Vec::new(),
                no_proxy_forced: false,
            }
        }
    }
}

fn filter_fake_ipv4(addrs: impl IntoIterator<Item = Ipv4Addr>) -> Vec<Ipv4Addr> {
    addrs
        .into_iter()
        .filter(|ip| !is_proxy_tun_ip(IpAddr::V4(*ip)))
        .collect()
}

fn build_dot_resolver() -> DnsResolver {
    DnsResolver::builder()
        .add_nameserver_configs([
            NameserverConfig::tls(IpAddr::V4(Ipv4Addr::new(223, 5, 5, 5)))
                .with_tls_server_name("dns.alidns.com"),
            NameserverConfig::tls(IpAddr::V4(Ipv4Addr::new(1, 12, 12, 12)))
                .with_tls_server_name("dot.pub"),
            NameserverConfig::tls(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)))
                .with_tls_server_name("cloudflare-dns.com"),
            NameserverConfig::tls(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)))
                .with_tls_server_name("dns.google"),
        ])
        .with_fallback_mode(FallbackMode::Deferred)
        .fallback_nameserver_configs([
            NameserverConfig::tcp(IpAddr::V4(Ipv4Addr::new(223, 5, 5, 5))),
            NameserverConfig::tcp(IpAddr::V4(Ipv4Addr::new(119, 29, 29, 29))),
            NameserverConfig::tcp(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))),
            NameserverConfig::tcp(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))),
        ])
        .build()
}

/// DNS resolver wrapper that rejects Clash/Mihomo Fake-IP (`198.18.0.0/15`) answers
/// and uses DoT (DNS-over-TLS on port 853) to bypass port-53 TUN DNS hijacking.
#[derive(Debug)]
struct AntiFakeIpResolver {
    dot: DnsResolver,
    sys: DnsResolver,
    prefer_dot_first: bool,
}

impl AntiFakeIpResolver {
    fn new(prefer_dot_first: bool) -> Self {
        Self {
            dot: build_dot_resolver(),
            sys: DnsResolver::new(),
            prefer_dot_first,
        }
    }
}

impl Resolver for AntiFakeIpResolver {
    fn lookup_ipv4(&self, host: String) -> BoxFuture<Result<BoxIter<Ipv4Addr>, DnsError>> {
        let dot = self.dot.clone();
        let sys = self.sys.clone();
        let prefer_dot = self.prefer_dot_first;
        Box::pin(async move {
            let (first, second, first_name) = if prefer_dot {
                (&dot, &sys, "dot")
            } else {
                (&sys, &dot, "sys")
            };

            let first_res = first.lookup_ipv4(&host, DNS_TIMEOUT).await;
            let first_err = match first_res {
                Ok(iter) => {
                    let raw: Vec<Ipv4Addr> = iter
                        .filter_map(|ip| match ip {
                            IpAddr::V4(v4) => Some(v4),
                            IpAddr::V6(_) => None,
                        })
                        .collect();
                    let real = filter_fake_ipv4(raw.iter().copied());
                    if !real.is_empty() {
                        return Ok(Box::new(real.into_iter()) as BoxIter<Ipv4Addr>);
                    }
                    if !raw.is_empty() {
                        warn!(
                            %host,
                            resolver = first_name,
                            ?raw,
                            "DNS lookup returned only proxy Fake-IP (198.18.0.0/15); falling back"
                        );
                    }
                    None
                }
                Err(err) => {
                    debug!(%host, resolver = first_name, error = %err, "primary DNS IPv4 lookup failed; trying fallback");
                    Some(err)
                }
            };

            match second.lookup_ipv4(&host, DNS_TIMEOUT).await {
                Ok(iter) => {
                    let real = filter_fake_ipv4(iter.filter_map(|ip| match ip {
                        IpAddr::V4(v4) => Some(v4),
                        IpAddr::V6(_) => None,
                    }));
                    if !real.is_empty() {
                        return Ok(Box::new(real.into_iter()) as BoxIter<Ipv4Addr>);
                    }
                    if let Some(err) = first_err {
                        Err(err)
                    } else {
                        Ok(Box::new(std::iter::empty()) as BoxIter<Ipv4Addr>)
                    }
                }
                Err(second_err) => Err(first_err.unwrap_or(second_err)),
            }
        })
    }

    fn lookup_ipv6(&self, host: String) -> BoxFuture<Result<BoxIter<Ipv6Addr>, DnsError>> {
        let dot = self.dot.clone();
        let sys = self.sys.clone();
        let prefer_dot = self.prefer_dot_first;
        Box::pin(async move {
            let (first, second) = if prefer_dot {
                (&dot, &sys)
            } else {
                (&sys, &dot)
            };
            match first.lookup_ipv6(&host, DNS_TIMEOUT).await {
                Ok(iter) => {
                    let addrs: Vec<Ipv6Addr> = iter
                        .filter_map(|ip| match ip {
                            IpAddr::V6(v6) => Some(v6),
                            IpAddr::V4(_) => None,
                        })
                        .collect();
                    if !addrs.is_empty() {
                        return Ok(Box::new(addrs.into_iter()) as BoxIter<Ipv6Addr>);
                    }
                    match second.lookup_ipv6(&host, DNS_TIMEOUT).await {
                        Ok(iter2) => {
                            let addrs2: Vec<Ipv6Addr> = iter2
                                .filter_map(|ip| match ip {
                                    IpAddr::V6(v6) => Some(v6),
                                    IpAddr::V4(_) => None,
                                })
                                .collect();
                            Ok(Box::new(addrs2.into_iter()) as BoxIter<Ipv6Addr>)
                        }
                        Err(_) => Ok(Box::new(std::iter::empty()) as BoxIter<Ipv6Addr>),
                    }
                }
                Err(err1) => match second.lookup_ipv6(&host, DNS_TIMEOUT).await {
                    Ok(iter2) => {
                        let addrs2: Vec<Ipv6Addr> = iter2
                            .filter_map(|ip| match ip {
                                IpAddr::V6(v6) => Some(v6),
                                IpAddr::V4(_) => None,
                            })
                            .collect();
                        Ok(Box::new(addrs2.into_iter()) as BoxIter<Ipv6Addr>)
                    }
                    Err(_) => Err(err1),
                },
            }
        })
    }

    fn lookup_txt(&self, host: String) -> BoxFuture<Result<BoxIter<TxtRecordData>, DnsError>> {
        let dot = self.dot.clone();
        let sys = self.sys.clone();
        let prefer_dot = self.prefer_dot_first;
        Box::pin(async move {
            let (first, second) = if prefer_dot {
                (&dot, &sys)
            } else {
                (&sys, &dot)
            };
            match first.lookup_txt(&host, DNS_TIMEOUT).await {
                Ok(iter) => {
                    let items: Vec<TxtRecordData> = iter.collect();
                    if !items.is_empty() {
                        return Ok(Box::new(items.into_iter()) as BoxIter<TxtRecordData>);
                    }
                    match second.lookup_txt(&host, DNS_TIMEOUT).await {
                        Ok(iter2) => {
                            let items2: Vec<TxtRecordData> = iter2.collect();
                            Ok(Box::new(items2.into_iter()) as BoxIter<TxtRecordData>)
                        }
                        Err(_) => Ok(Box::new(std::iter::empty()) as BoxIter<TxtRecordData>),
                    }
                }
                Err(err1) => match second.lookup_txt(&host, DNS_TIMEOUT).await {
                    Ok(iter2) => {
                        let items2: Vec<TxtRecordData> = iter2.collect();
                        Ok(Box::new(items2.into_iter()) as BoxIter<TxtRecordData>)
                    }
                    Err(_) => Err(err1),
                },
            }
        })
    }

    fn clear_cache(&self) {
        self.dot.clear_cache();
        self.sys.clear_cache();
    }

    fn reset(&self) -> Box<dyn Resolver> {
        Box::new(AntiFakeIpResolver::new(self.prefer_dot_first))
    }
}

/// Builds a direct [`DnsResolver`] that strips Fake-IP `198.18.0.0/15` records and,
/// when a proxy TUN adapter is detected, prefers DoT (port 853) ahead of port-53 system DNS.
pub fn build_direct_dns_resolver(proxy_tun_detected: bool) -> DnsResolver {
    DnsResolver::custom(AntiFakeIpResolver::new(proxy_tun_detected))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_fake_ipv4_strips_clash_range_and_preserves_real_ips() {
        let input = vec![
            Ipv4Addr::new(198, 18, 0, 42),
            Ipv4Addr::new(198, 19, 255, 1),
            Ipv4Addr::new(1, 1, 1, 1),
            Ipv4Addr::new(192, 168, 50, 18),
        ];
        assert_eq!(
            filter_fake_ipv4(input),
            vec![Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(192, 168, 50, 18)]
        );
    }

    #[test]
    fn process_proxy_policy_direct_clears_and_system_env_restores() {
        // Ensure snapshot is initialized first, then exercise Direct -> SystemEnv roundtrip
        let _ = apply_process_proxy_policy(ProxyMode::SystemEnv);
        {
            let _g = ENV_MUTEX.lock();
            std::env::set_var("HTTP_PROXY", "http://127.0.0.1:7890");
            std::env::set_var("HTTPS_PROXY", "http://127.0.0.1:7890");
        }

        let rep = apply_process_proxy_policy(ProxyMode::Direct);
        assert!(rep.no_proxy_forced);
        assert!(std::env::var("HTTP_PROXY").is_err());
        assert!(std::env::var("HTTPS_PROXY").is_err());
        assert_eq!(std::env::var("NO_PROXY").as_deref(), Ok("*"));
        assert_eq!(std::env::var("no_proxy").as_deref(), Ok("*"));

        // Restore original process env so other tests are unaffected
        let _ = apply_process_proxy_policy(ProxyMode::SystemEnv);
    }
}
