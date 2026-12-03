use std::collections::HashSet;
use std::net::IpAddr;
#[cfg(any(target_os = "windows", test))]
use std::net::{Ipv4Addr, Ipv6Addr};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostInterfaceInfo {
    pub name: String,
    pub description: String,
    pub ip: IpAddr,
    pub prefix_len: u8,
    pub if_index: u32,
    pub has_gateway: bool,
    pub is_physical: bool,
    pub is_proxy_tun: bool,
    pub is_virtual_noise: bool,
    pub metric: u32,
}

#[derive(Debug, Clone, Default)]
pub struct DirectNetworkPlan {
    pub primary_ipv4: Option<HostInterfaceInfo>,
    pub primary_ipv6: Option<HostInterfaceInfo>,
    pub physical_interfaces: Vec<HostInterfaceInfo>,
    /// Non-physical, non-proxy-TUN, non-virtual-noise interfaces (e.g. corporate VPNs)
    /// kept as secondary direct candidates without stealing the primary default route.
    pub secondary_interfaces: Vec<HostInterfaceInfo>,
    pub excluded_ips: HashSet<IpAddr>,
    pub proxy_tun_detected: bool,
    pub proxy_tun_names: Vec<String>,
    pub env_proxy_detected: bool,
}

/// RFC 2544 benchmarking block `198.18.0.0/15`, commonly used by Clash/Mihomo/sing-box TUN & Fake-IP.
pub fn is_proxy_tun_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            a == 198 && (b == 18 || b == 19)
        }
        IpAddr::V6(_) => false,
    }
}

/// Returns true for non-routable junk addresses (APIPA `169.254.0.0/16`, unspecified, multicast, IPv6 link-local).
pub fn is_apipa_or_invalid_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_unspecified()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_loopback()
        }
        IpAddr::V6(v6) => {
            v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_loopback()
                || v6.is_unicast_link_local()
        }
    }
}

/// Returns true if an adapter name or description belongs to a local proxy TUN driver.
pub fn is_proxy_tun_name(name: &str, description: &str) -> bool {
    let n = name.to_ascii_lowercase();
    let d = description.to_ascii_lowercase();
    const KEYWORDS: &[&str] = &[
        "mihomo",
        "clash",
        "meta tunnel",
        "sing-box",
        "singbox",
        "tun2socks",
        "nekobox",
        "nekoray",
        "flclash",
        "v2ray",
        "xray",
        "shadowsocks",
        "proxifier",
        "surge",
        "stash",
        "wintun",
        "utun",
    ];
    KEYWORDS.iter().any(|kw| n.contains(kw) || d.contains(kw))
}

/// Returns true for local virtual switches / hypervisor / Bluetooth noise adapters
/// that should not pollute direct candidates or steal default routing.
pub fn is_virtual_noise_name(name: &str, description: &str) -> bool {
    let n = name.to_ascii_lowercase();
    let d = description.to_ascii_lowercase();
    const KEYWORDS: &[&str] = &[
        "vethernet",
        "hyper-v",
        "vmware",
        "virtualbox",
        "vbox",
        "wsl",
        "docker",
        "npcap",
        "bluetooth",
        "蓝牙",
        "teredo",
        "isatap",
        "6to4",
        "loopback",
        "km-test",
        "wi-fi direct",
        "microsoft kernel debug",
    ];
    KEYWORDS.iter().any(|kw| n.contains(kw) || d.contains(kw))
}

/// Returns true if any standard HTTP/HTTPS/ALL proxy environment variable is currently set.
pub fn detect_env_proxy() -> bool {
    for var in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        if std::env::var(var)
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn build_plan_from_interfaces(interfaces: Vec<HostInterfaceInfo>) -> DirectNetworkPlan {
    let mut plan = DirectNetworkPlan {
        env_proxy_detected: detect_env_proxy(),
        ..Default::default()
    };

    let mut tun_names = HashSet::new();
    let mut phys_v4: Vec<HostInterfaceInfo> = Vec::new();
    let mut phys_v6: Vec<HostInterfaceInfo> = Vec::new();

    for iface in interfaces {
        if iface.is_proxy_tun || is_proxy_tun_ip(iface.ip) {
            plan.proxy_tun_detected = true;
            if !iface.name.is_empty() {
                tun_names.insert(iface.name.clone());
            }
            plan.excluded_ips.insert(iface.ip);
            continue;
        }

        if is_apipa_or_invalid_ip(iface.ip) || iface.is_virtual_noise {
            plan.excluded_ips.insert(iface.ip);
            continue;
        }

        if iface.is_physical {
            match iface.ip {
                IpAddr::V4(_) => phys_v4.push(iface.clone()),
                IpAddr::V6(_) => phys_v6.push(iface.clone()),
            }
            plan.physical_interfaces.push(iface);
        } else {
            plan.secondary_interfaces.push(iface);
        }
    }

    phys_v4.sort_by_key(|i| (!i.has_gateway, i.metric));
    phys_v6.sort_by_key(|i| (!i.has_gateway, i.metric));
    plan.secondary_interfaces.sort_by_key(|i| i.metric);

    plan.primary_ipv4 = phys_v4.into_iter().next();
    plan.primary_ipv6 = phys_v6.into_iter().next();
    let mut names: Vec<String> = tun_names.into_iter().collect();
    names.sort();
    plan.proxy_tun_names = names;
    plan
}

#[cfg(target_os = "windows")]
pub fn probe_direct_network_plan() -> DirectNetworkPlan {
    use std::ptr;
    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_INCLUDE_PREFIX,
        IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6, SOCKET_ADDRESS,
    };

    const IF_TYPE_ETHERNET_CSMACD: u32 = 6;
    const IF_TYPE_IEEE80211: u32 = 71;
    const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
    const IF_TYPE_TUNNEL: u32 = 131;
    const IF_TYPE_PROP_VIRTUAL: u32 = 53;

    unsafe fn pwstr_to_string(p: windows::core::PWSTR) -> String {
        if p.is_null() {
            return String::new();
        }
        unsafe { p.to_string().unwrap_or_default() }
    }

    unsafe fn socket_address_to_ip(sa: &SOCKET_ADDRESS) -> Option<IpAddr> {
        if sa.lpSockaddr.is_null() || sa.iSockaddrLength <= 0 {
            return None;
        }
        let family = unsafe { (*sa.lpSockaddr).sa_family };
        if family == AF_INET {
            let sin = unsafe { &*(sa.lpSockaddr as *const SOCKADDR_IN) };
            let octets = unsafe { sin.sin_addr.S_un.S_addr.to_ne_bytes() };
            Some(IpAddr::V4(Ipv4Addr::from(octets)))
        } else if family == AF_INET6 {
            let sin6 = unsafe { &*(sa.lpSockaddr as *const SOCKADDR_IN6) };
            let bytes = unsafe { sin6.sin6_addr.u.Byte };
            Some(IpAddr::V6(Ipv6Addr::from(bytes)))
        } else {
            None
        }
    }

    let flags = GAA_FLAG_INCLUDE_PREFIX | GAA_FLAG_INCLUDE_GATEWAYS;
    let mut buf_len = 32 * 1024u32;
    let mut buf: Vec<u8> = vec![0u8; buf_len as usize];

    for _ in 0..3 {
        let ret = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC.0 as u32,
                flags,
                None,
                Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut buf_len,
            )
        };
        if ret == ERROR_BUFFER_OVERFLOW.0 {
            buf.resize(buf_len as usize + 1024, 0);
            continue;
        }
        if ret != NO_ERROR.0 {
            return DirectNetworkPlan {
                env_proxy_detected: detect_env_proxy(),
                ..Default::default()
            };
        }

        let mut results = Vec::new();
        let mut cur = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !cur.is_null() {
            let adapter = unsafe { &*cur };
            cur = adapter.Next as *const IP_ADAPTER_ADDRESSES_LH;

            if adapter.OperStatus != IfOperStatusUp {
                continue;
            }
            if adapter.IfType == IF_TYPE_SOFTWARE_LOOPBACK {
                continue;
            }

            let name = unsafe { pwstr_to_string(adapter.FriendlyName) };
            let desc = unsafe { pwstr_to_string(adapter.Description) };
            let if_index_v4 = unsafe { adapter.Anonymous1.Anonymous.IfIndex };
            let if_index_v6 = adapter.Ipv6IfIndex;

            let mut has_real_v4_gw = false;
            let mut has_real_v6_gw = false;
            let mut has_proxy_tun_gw = false;
            let mut gw = adapter.FirstGatewayAddress;
            while !gw.is_null() {
                let gw_entry = unsafe { &*gw };
                gw = gw_entry.Next;
                if let Some(gw_ip) = unsafe { socket_address_to_ip(&gw_entry.Address) } {
                    if is_proxy_tun_ip(gw_ip) {
                        has_proxy_tun_gw = true;
                    } else if !is_apipa_or_invalid_ip(gw_ip) {
                        match gw_ip {
                            IpAddr::V4(_) => has_real_v4_gw = true,
                            IpAddr::V6(_) => has_real_v6_gw = true,
                        }
                    }
                }
            }

            let proxy_tun = has_proxy_tun_gw || is_proxy_tun_name(&name, &desc);
            let virtual_noise = is_virtual_noise_name(&name, &desc);
            let is_vpn_or_tunnel =
                adapter.IfType == IF_TYPE_TUNNEL || adapter.IfType == IF_TYPE_PROP_VIRTUAL;
            let is_physical = !proxy_tun
                && !virtual_noise
                && !is_vpn_or_tunnel
                && (adapter.IfType == IF_TYPE_ETHERNET_CSMACD
                    || adapter.IfType == IF_TYPE_IEEE80211);

            let mut uni = adapter.FirstUnicastAddress;
            while !uni.is_null() {
                let u = unsafe { &*uni };
                uni = u.Next;
                let Some(ip) = (unsafe { socket_address_to_ip(&u.Address) }) else {
                    continue;
                };
                let (if_index, metric, has_gateway) = match ip {
                    IpAddr::V4(_) => (if_index_v4, adapter.Ipv4Metric, has_real_v4_gw),
                    IpAddr::V6(_) => (if_index_v6, adapter.Ipv6Metric, has_real_v6_gw),
                };
                results.push(HostInterfaceInfo {
                    name: name.clone(),
                    description: desc.clone(),
                    ip,
                    prefix_len: u.OnLinkPrefixLength,
                    if_index,
                    has_gateway,
                    is_physical,
                    is_proxy_tun: proxy_tun || is_proxy_tun_ip(ip),
                    is_virtual_noise: virtual_noise,
                    metric,
                });
            }
            let _ = ptr::null::<u8>();
        }

        return build_plan_from_interfaces(results);
    }

    DirectNetworkPlan {
        env_proxy_detected: detect_env_proxy(),
        ..Default::default()
    }
}

#[cfg(not(target_os = "windows"))]
pub fn probe_direct_network_plan() -> DirectNetworkPlan {
    DirectNetworkPlan {
        env_proxy_detected: detect_env_proxy(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_mihomo_tun_hyperv_apipa_and_selects_physical_nic() {
        let sample = vec![
            HostInterfaceInfo {
                name: "Mihomo".into(),
                description: "Meta Tunnel".into(),
                ip: IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1)),
                prefix_len: 30,
                if_index: 1,
                has_gateway: false,
                is_physical: false,
                is_proxy_tun: true,
                is_virtual_noise: false,
                metric: 0,
            },
            HostInterfaceInfo {
                name: "vEthernet (Default Switch)".into(),
                description: "Hyper-V Virtual Ethernet Adapter".into(),
                ip: IpAddr::V4(Ipv4Addr::new(172, 30, 192, 1)),
                prefix_len: 20,
                if_index: 2,
                has_gateway: false,
                is_physical: false,
                is_proxy_tun: false,
                is_virtual_noise: true,
                metric: 15,
            },
            HostInterfaceInfo {
                name: "以太网 3".into(),
                description: "Disconnected NIC".into(),
                ip: IpAddr::V4(Ipv4Addr::new(169, 254, 173, 86)),
                prefix_len: 16,
                if_index: 3,
                has_gateway: false,
                is_physical: true,
                is_proxy_tun: false,
                is_virtual_noise: false,
                metric: 25,
            },
            HostInterfaceInfo {
                name: "OrayBoxVpnEnt".into(),
                description: "OrayBoxVpnEnt Tunnel".into(),
                ip: IpAddr::V4(Ipv4Addr::new(172, 16, 3, 23)),
                prefix_len: 25,
                if_index: 4,
                has_gateway: false,
                is_physical: false,
                is_proxy_tun: false,
                is_virtual_noise: false,
                metric: 5,
            },
            HostInterfaceInfo {
                name: "以太网 2".into(),
                description: "Marvell 10G Ethernet connection".into(),
                ip: IpAddr::V4(Ipv4Addr::new(192, 168, 50, 18)),
                prefix_len: 24,
                if_index: 5,
                has_gateway: true,
                is_physical: true,
                is_proxy_tun: false,
                is_virtual_noise: false,
                metric: 10,
            },
        ];

        let plan = build_plan_from_interfaces(sample);
        assert!(plan.proxy_tun_detected);
        assert_eq!(plan.proxy_tun_names, vec!["Mihomo"]);
        assert_eq!(
            plan.primary_ipv4.as_ref().map(|i| i.ip),
            Some(IpAddr::V4(Ipv4Addr::new(192, 168, 50, 18)))
        );
        assert!(plan
            .excluded_ips
            .contains(&IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1))));
        assert!(plan
            .excluded_ips
            .contains(&IpAddr::V4(Ipv4Addr::new(172, 30, 192, 1))));
        assert!(plan
            .excluded_ips
            .contains(&IpAddr::V4(Ipv4Addr::new(169, 254, 173, 86))));
        // Non-proxy enterprise VPN stays allowed as secondary candidate (not excluded)
        assert!(!plan
            .excluded_ips
            .contains(&IpAddr::V4(Ipv4Addr::new(172, 16, 3, 23))));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_live_probe_succeeds() {
        let plan = probe_direct_network_plan();
        // Should cleanly inspect system adapters without panicking and never pick 198.18.x.x as primary
        if let Some(p4) = &plan.primary_ipv4 {
            assert!(!is_proxy_tun_ip(p4.ip));
            assert!(!is_apipa_or_invalid_ip(p4.ip));
        }
    }
}
