use std::net::{IpAddr, Ipv4Addr};

#[derive(Debug, Clone)]
pub struct LanInterface {
    pub name: String,
    pub ip: Ipv4Addr,
    pub if_index: u32,
    pub priority: u8,
}

const VIRTUAL_KEYWORDS: &[&str] = &[
    "wsl",
    "hyper-v",
    "vethernet",
    "docker",
    "vmware",
    "virtualbox",
    "vbox",
    "wintun",
    "tun",
    "tap",
    "clash",
    "mihomo",
    "wireguard",
    "tailscale",
    "zerotier",
    "vpn",
    "loopback",
    "npcap",
];

pub fn is_virtual_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    VIRTUAL_KEYWORDS.iter().any(|kw| lower.contains(kw))
}

pub fn is_usable_lan_ipv4(ip: Ipv4Addr) -> bool {
    let oct = ip.octets();
    let is_fake_ip_bench = oct[0] == 198 && (oct[1] == 18 || oct[1] == 19);
    !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !is_fake_ip_bench
}

/// Enumerates candidate LAN IPv4 addresses sorted with physical Ethernet/Wi-Fi adapters first.
pub fn enumerate_lan_interfaces() -> Vec<LanInterface> {
    #[cfg(windows)]
    {
        let mut list = enumerate_windows_adapters();
        list.sort_by_key(|a| (a.priority, a.name.clone()));
        list
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

pub fn prioritized_candidate_ips() -> Vec<IpAddr> {
    let mut ips: Vec<IpAddr> = enumerate_lan_interfaces()
        .into_iter()
        .map(|a| IpAddr::V4(a.ip))
        .collect();
    if ips.is_empty() {
        ips.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    ips
}

#[cfg(windows)]
fn enumerate_windows_adapters() -> Vec<LanInterface> {
    use std::ffi::CStr;
    use windows_sys::Win32::Foundation::ERROR_BUFFER_OVERFLOW;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_INCLUDE_PREFIX, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    const IF_OPER_STATUS_UP: i32 = 1;
    const IF_TYPE_ETHERNET_CSMACD: u32 = 6;
    const IF_TYPE_IEEE80211: u32 = 71;

    let mut size: u32 = 16 * 1024;
    let mut buf = vec![0u8; size as usize];
    let mut ret = unsafe {
        GetAdaptersAddresses(
            AF_INET as u32,
            GAA_FLAG_INCLUDE_PREFIX,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
            &mut size,
        )
    };
    if ret == ERROR_BUFFER_OVERFLOW {
        buf.resize(size as usize, 0);
        ret = unsafe {
            GetAdaptersAddresses(
                AF_INET as u32,
                GAA_FLAG_INCLUDE_PREFIX,
                std::ptr::null_mut(),
                buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut size,
            )
        };
    }
    if ret != 0 {
        return Vec::new();
    }

    let mut result = Vec::new();
    let mut ptr = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    while !ptr.is_null() {
        let adapter = unsafe { &*ptr };
        if adapter.OperStatus == IF_OPER_STATUS_UP {
            let desc = wide_ptr_to_string(adapter.Description);
            let friendly = wide_ptr_to_string(adapter.FriendlyName);
            let name = unsafe {
                if !adapter.AdapterName.is_null() {
                    CStr::from_ptr(adapter.AdapterName as *const i8)
                        .to_string_lossy()
                        .to_string()
                } else {
                    String::new()
                }
            };
            let combined = format!("{friendly} {desc} {name}");
            let is_virt = is_virtual_name(&combined);
            let if_type = adapter.IfType;
            let if_index = unsafe { adapter.Anonymous1.Anonymous.IfIndex };

            let mut uaddr = adapter.FirstUnicastAddress;
            while !uaddr.is_null() {
                let ua = unsafe { &*uaddr };
                let sa = ua.Address.lpSockaddr;
                if !sa.is_null() && unsafe { (*sa).sa_family } == AF_INET {
                    let sin = unsafe { &*(sa as *const SOCKADDR_IN) };
                    let raw_ip = u32::from_be(unsafe { sin.sin_addr.S_un.S_addr });
                    let ip = Ipv4Addr::from(raw_ip);
                    if is_usable_lan_ipv4(ip) {
                        let priority = if !is_virt
                            && (if_type == IF_TYPE_ETHERNET_CSMACD || if_type == IF_TYPE_IEEE80211)
                            && ip.is_private()
                        {
                            0
                        } else if !is_virt && ip.is_private() {
                            1
                        } else if !is_virt {
                            2
                        } else {
                            3
                        };
                        if priority <= 2 {
                            result.push(LanInterface {
                                name: friendly.clone(),
                                ip,
                                if_index,
                                priority,
                            });
                        }
                    }
                }
                uaddr = ua.Next;
            }
        }
        ptr = adapter.Next;
    }
    result
}

#[cfg(windows)]
fn wide_ptr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        String::from_utf16_lossy(slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_virtual_adapters() {
        assert!(is_virtual_name("vEthernet (WSL)"));
        assert!(is_virtual_name("Clash TUN Adapter"));
        assert!(is_virtual_name("Wintun Userspace Tunnel"));
        assert!(!is_virtual_name("Realtek Gaming 2.5GbE Family Controller"));
        assert!(!is_virtual_name("Intel(R) Wi-Fi 6 AX201"));
    }

    #[test]
    fn rejects_tun_fake_ip_subnet() {
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(198, 18, 0, 1)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(198, 19, 255, 254)));
        assert!(is_usable_lan_ipv4(Ipv4Addr::new(192, 168, 1, 10)));
        assert!(is_usable_lan_ipv4(Ipv4Addr::new(10, 0, 0, 5)));
    }
}
