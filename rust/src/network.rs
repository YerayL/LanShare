//! Addresses advertised by both the GUI and the CLI. This does not change binding.
use std::net::{IpAddr, UdpSocket};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LanAddress {
    pub ip: String,
    pub label: String,
    // Windows AdapterName is stable across interface renames and DHCP renewals.
    pub adapter: String,
}

fn default_route_ip() -> Option<String> {
    // UDP connect asks the OS for a route without sending any data.
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() => Some(ip.to_string()),
        _ => None,
    }
}

#[cfg(any(windows, test))]
fn is_hyper_v(description: &str, alias: &str) -> bool {
    [description, alias].iter().any(|s| {
        let name = s.trim().to_ascii_lowercase();
        name.contains("hyper-v")
            || name.contains("hyperv")
            || name.starts_with("vethernet")
            || name.starts_with("vswitch (")
            || name == "default switch"
    })
}

#[cfg(any(windows, test))]
fn prefer_route(items: &mut [LanAddress], route: &str) {
    // Never reinsert a Hyper-V, disconnected or unidentified default adapter.
    if let Some(index) = items.iter().position(|entry| entry.ip == route) {
        items[..=index].rotate_right(1);
    }
}

#[cfg(windows)]
pub(crate) fn local_ips() -> Vec<LanAddress> {
    let mut items = windows_adapters();
    if items.len() > 1 {
        if let Some(ip) = default_route_ip() {
            prefer_route(&mut items, &ip);
        }
    }
    items
}

#[cfg(not(windows))]
pub(crate) fn local_ips() -> Vec<LanAddress> {
    default_route_ip()
        .map(|ip| LanAddress {
            ip,
            label: "默认出口".into(),
            adapter: String::new(),
        })
        .into_iter()
        .collect()
}

#[cfg(windows)]
fn windows_adapters() -> Vec<LanAddress> {
    use std::ffi::CStr;
    use std::mem::{size_of, MaybeUninit};
    use std::net::Ipv4Addr;
    use windows_sys::Win32::{
        Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR},
        NetworkManagement::{IpHelper::*, Ndis::IfOperStatusUp},
        Networking::WinSock::{IpDadStatePreferred, AF_INET, SOCKADDR_IN},
    };

    // Both FriendlyName and Description are NUL-terminated UTF-16 strings.
    unsafe fn wide_name(ptr: *const u16) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }

    let mut items: Vec<LanAddress> = Vec::new();
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    // Use the actual structure's alignment. Retry if adapters changed during the call.
    let mut size: u32 = 15 * 1024;
    for _ in 0..3 {
        let count = (size as usize).div_ceil(size_of::<IP_ADAPTER_ADDRESSES_LH>());
        let mut buf = vec![MaybeUninit::<IP_ADAPTER_ADDRESSES_LH>::zeroed(); count];
        let mut node = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // All pointers from GetAdaptersAddresses are consumed while buf is alive.
        unsafe {
            match GetAdaptersAddresses(AF_INET as u32, flags, std::ptr::null(), node, &mut size) {
                ERROR_BUFFER_OVERFLOW => continue,
                NO_ERROR => {}
                _ => return items,
            }
            while let Some(info) = node.as_ref() {
                node = info.Next;
                if info.OperStatus != IfOperStatusUp || info.IfType == IF_TYPE_SOFTWARE_LOOPBACK {
                    continue;
                }
                let description = wide_name(info.Description);
                let alias = wide_name(info.FriendlyName);
                if is_hyper_v(&description, &alias) {
                    continue;
                }
                let adapter = if info.AdapterName.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(info.AdapterName.cast())
                        .to_string_lossy()
                        .into_owned()
                };
                let kind = match info.IfType {
                    IF_TYPE_ETHERNET_CSMACD => "有线",
                    IF_TYPE_IEEE80211 => "无线",
                    IF_TYPE_PPP | 243 => "虚拟",
                    IF_TYPE_TUNNEL => "隧道",
                    _ => "",
                };
                let name = if description.is_empty() {
                    alias
                } else {
                    description
                };
                let label = format!("{kind} {name}").trim().to_owned();
                let mut unicast = info.FirstUnicastAddress;
                while let Some(addr) = unicast.as_ref() {
                    unicast = addr.Next;
                    let socket = addr.Address;
                    if addr.DadState != IpDadStatePreferred
                        || socket.lpSockaddr.is_null()
                        || socket.iSockaddrLength < size_of::<SOCKADDR_IN>() as i32
                    {
                        continue;
                    }
                    let v4 = socket.lpSockaddr.cast::<SOCKADDR_IN>().read_unaligned();
                    if v4.sin_family != AF_INET {
                        continue;
                    }
                    let ip = Ipv4Addr::from(v4.sin_addr.S_un.S_addr.to_ne_bytes());
                    if ip.is_unspecified() || ip.is_loopback() || ip.is_link_local() {
                        continue;
                    }
                    let ip = ip.to_string();
                    if !items.iter().any(|entry| entry.ip == ip) {
                        items.push(LanAddress {
                            ip,
                            label: label.clone(),
                            adapter: adapter.clone(),
                        });
                    }
                }
            }
        }
        break;
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excludes_hyper_v_by_identity_not_subnet() {
        assert!(is_hyper_v("Hyper-V Virtual Ethernet Adapter #3", "以太网"));
        assert!(is_hyper_v("虚拟以太网适配器", "vEthernet (Default Switch)"));
        assert!(is_hyper_v("", "vEthernet (WSL)"));
        assert!(is_hyper_v("microsoft HYPER-V network adapter", "Renamed"));
        assert!(!is_hyper_v(
            "Realtek Gaming 2.5GbE Family Controller",
            "以太网 2"
        ));
        assert!(!is_hyper_v("Intel(R) Wi-Fi 6", "WLAN"));
        assert!(!is_hyper_v("VMware Virtual Ethernet Adapter", "VMnet8"));
    }

    #[test]
    fn default_route_can_only_promote_an_existing_address() {
        let mut items = ["172.20.1.25", "10.0.0.8", "192.168.2.7"].map(|ip| LanAddress {
            ip: ip.into(),
            label: "无线".into(),
            adapter: "{id}".into(),
        });
        let before = items.clone();
        prefer_route(&mut items, "172.20.1.1");
        assert_eq!(items, before);
        prefer_route(&mut items, "192.168.2.7");
        assert_eq!(
            items.map(|entry| entry.ip),
            ["192.168.2.7", "172.20.1.25", "10.0.0.8"]
        );
    }

    #[cfg(windows)]
    #[test]
    fn listed_lan_addresses() {
        let mut seen = std::collections::HashSet::new();
        for entry in local_ips() {
            println!("{}  {}", entry.ip, entry.label);
            assert!(!is_hyper_v(&entry.label, ""));
            assert!(seen.insert(entry.ip));
        }
    }
}
