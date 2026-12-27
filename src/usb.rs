//! Wired USB network detection (`cdc_ncm`, `cdc_ether`, `rndis_host` on Linux; built-in
//! CDC-NCM / USB Ethernet drivers on macOS).
//!
//! Keeps all platform network inspection (`/sys/class/net`, `/proc/net/*` on Linux;
//! `system_profiler` + `netstat`/`arp` on macOS) isolated here so the rest of the daemon stays
//! transport- and OS-agnostic.

use std::net::{IpAddr, Ipv4Addr};

/// Motorola Mobility USB Vendor ID (`0x22b8`) and Android Open Accessory (`0x18d1`).
pub const VID_MOTOROLA: u16 = 0x22b8;
pub const VID_GOOGLE: u16 = 0x18d1;

/// Subnet used by stock `com.motorola.mobiledesktop` `setNcmFunction` on USB NCM.
pub const MOTO_USB_PHONE_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 201, 161);
pub const MOTO_USB_PC_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 201, 162);

/// One active USB-attached network interface on this host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbLink {
    pub iface: String,
    pub local_ip: Ipv4Addr,
    pub prefix_len: u8,
    pub gateway_ip: Option<Ipv4Addr>,
    pub neighbor_ip: Option<Ipv4Addr>,
    pub driver: Option<String>,
    pub vendor_id: Option<u16>,
    pub speed_mbps: Option<u32>,
    pub carrier: bool,
}

impl UsbLink {
    /// Whether `ip` falls within this USB link's configured subnet or equals a learned peer IP.
    pub fn contains_ip(&self, ip: IpAddr) -> bool {
        let IpAddr::V4(v4) = ip else { return false };
        if v4 == self.local_ip || self.gateway_ip == Some(v4) || self.neighbor_ip == Some(v4) {
            return true;
        }
        if self.prefix_len == 0 {
            return false;
        }
        let mask = u32::MAX.checked_shl(32 - u32::from(self.prefix_len.min(32))).unwrap_or(0);
        (u32::from(v4) & mask) == (u32::from(self.local_ip) & mask)
    }

    /// True if this looks like Motorola's dedicated NCM link or a Motorola USB vendor device.
    pub fn is_motorola_smartconnect(&self) -> bool {
        self.local_ip == MOTO_USB_PC_IP || self.vendor_id == Some(VID_MOTOROLA)
    }

    /// Ordered candidate phone IPs reachable over this USB link (`192.168.201.161`, gateway, ARP).
    pub fn candidate_phone_ips(&self) -> Vec<Ipv4Addr> {
        let mut out = Vec::new();
        let mut push_unique = |ip: Ipv4Addr| {
            if !ip.is_unspecified() && ip != self.local_ip && !out.contains(&ip) {
                out.push(ip);
            }
        };
        if self.local_ip == MOTO_USB_PC_IP {
            push_unique(MOTO_USB_PHONE_IP);
        }
        if let Some(gw) = self.gateway_ip {
            push_unique(gw);
        }
        if let Some(nb) = self.neighbor_ip {
            push_unique(nb);
        }
        out
    }
}

/// Counts prefix bits in an IPv4 netmask.
pub fn ipv4_prefix_len(mask: Ipv4Addr) -> u8 {
    u32::from(mask).leading_ones() as u8
}

fn rank_key(link: &UsbLink) -> (bool, bool, bool, std::cmp::Reverse<u32>, &str) {
    (
        !link.carrier,
        link.local_ip != MOTO_USB_PC_IP,
        link.vendor_id != Some(VID_MOTOROLA),
        std::cmp::Reverse(link.speed_mbps.unwrap_or(0)),
        link.iface.as_str(),
    )
}

pub fn best_link(links: &[UsbLink]) -> Option<&UsbLink> {
    links.iter().min_by(|a, b| rank_key(a).cmp(&rank_key(b)))
}

pub fn find_link_for_ip(ip: IpAddr, links: &[UsbLink]) -> Option<&UsbLink> {
    let IpAddr::V4(v4) = ip else { return None };
    links.iter().find(|l| l.local_ip == v4 || l.gateway_ip == Some(v4) || l.neighbor_ip == Some(v4) || l.contains_ip(ip))
}

pub fn is_usb_ip(ip: IpAddr, links: &[UsbLink]) -> bool {
    find_link_for_ip(ip, links).is_some()
}

/// Dedicated private subnet used by stock Smart Connect USB NCM/RNDIS links
/// (`192.168.201.0/24`). Persisted endpoint files from older builds may contain an address here
/// after USB traffic was misclassified as Wi-Fi; such entries are stale and must not be dialed
/// as Wi-Fi/Bluetooth endpoints.
pub fn is_stock_usb_subnet(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, host] = v4.octets();
            [a, b, c] == [192, 168, 201] && host != 0 && host != 255
        }
        IpAddr::V6(_) => false,
    }
}

#[cfg(target_os = "linux")]
pub use linux::{
    ArpEntry, RouteEntry, UsbSysInfo, build_usb_links, build_usb_links_with_nm, classify_usb_iface_in,
    detect_usb_links, is_usb_net_iface_in, parse_proc_net_arp, parse_proc_net_route,
};

#[cfg(target_os = "macos")]
pub use macos::{
    MacArp, MacEthernetInfo, MacRoute, build_macos_links, detect_usb_links, include_feth_infos,
    is_feth_iface, parse_arp_an, parse_ethernet_profiler, parse_ifconfig_running,
    parse_ipconfig_server, parse_netstat_routes,
};

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn detect_usb_links() -> Vec<UsbLink> {
    Vec::new()
}

#[cfg(target_os = "linux")]
mod linux {
    //! Linux sysfs/procfs inspection (`cdc_ncm`, `cdc_ether`, `rndis_host`).

    use std::collections::HashSet;
    use std::fs;
    use std::net::Ipv4Addr;
    use std::path::Path;

    use tracing::debug;

    use super::*;

    const USB_NET_DRIVERS: &[&str] = &[
        "cdc_ncm", "cdc_ether", "rndis_host", "cdc_mbim", "ipheth", "cdc_subset",
        "ax88179_178a", "r8152", "asix", "plusb",
    ];
    const MAX_SYSFS_DEPTH: usize = 6;

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct RouteEntry {
        pub iface: String,
        pub destination: Ipv4Addr,
        pub gateway: Ipv4Addr,
        pub flags: u32,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ArpEntry {
        pub ip: Ipv4Addr,
        pub flags: u32,
        pub hw_addr: String,
        pub iface: String,
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct UsbSysInfo {
        pub driver: Option<String>,
        pub vendor_id: Option<u16>,
        pub speed_mbps: Option<u32>,
        pub carrier: bool,
    }

    const NM_DEVICES_DIR: &str = "/run/NetworkManager/devices";

    /// Detects live USB-tethered/NCM IPv4 links using `if_addrs`, `/sys/class/net`, `/proc/net/{route,arp}`.
    pub fn detect_usb_links() -> Vec<UsbLink> {
        let Ok(ifaces) = if_addrs::get_if_addrs() else {
            return Vec::new();
        };
        let routes = fs::read_to_string("/proc/net/route").map(|s| parse_proc_net_route(&s)).unwrap_or_default();
        let arps = fs::read_to_string("/proc/net/arp").map(|s| parse_proc_net_arp(&s)).unwrap_or_default();
        let iface_addrs: Vec<(String, Ipv4Addr, u8)> = ifaces
            .into_iter()
            .filter_map(|i| match i.addr {
                if_addrs::IfAddr::V4(v4)
                    if v4.ip.is_private() && !v4.ip.is_loopback() && !v4.ip.is_link_local() =>
                {
                    Some((i.name, v4.ip, ipv4_prefix_len(v4.netmask)))
                }
                _ => None,
            })
            .collect();
        build_usb_links_with_nm(&iface_addrs, Path::new("/sys/class/net"), Path::new(NM_DEVICES_DIR), &routes, &arps)
    }

    /// Pure testable assembly of [`UsbLink`] records from interfaces, sysfs, route table, and ARP cache.
    pub fn build_usb_links(
        ifaces: &[(String, Ipv4Addr, u8)],
        sys_net_root: &Path,
        routes: &[RouteEntry],
        arps: &[ArpEntry],
    ) -> Vec<UsbLink> {
        let missing_nm = Path::new("/nonexistent");
        build_usb_links_with_nm(ifaces, sys_net_root, missing_nm, routes, arps)
    }

    /// Like [`build_usb_links`], also consulting NetworkManager's per-ifindex state files so the phone's
    /// DHCP server IP is known before any ARP exchange takes place on the host.
    pub fn build_usb_links_with_nm(
        ifaces: &[(String, Ipv4Addr, u8)],
        sys_net_root: &Path,
        nm_devices_root: &Path,
        routes: &[RouteEntry],
        arps: &[ArpEntry],
    ) -> Vec<UsbLink> {
        let mut links = Vec::new();
        let mut seen = HashSet::new();
        for &(ref iface, local_ip, prefix_len) in ifaces {
            if !seen.insert((iface.clone(), local_ip)) {
                continue;
            }
            let iface_dir = sys_net_root.join(iface);
            let Some(info) = classify_usb_iface_in(&iface_dir) else {
                continue;
            };
            let gateway_ip = gateway_for_iface(iface, routes);
            let neighbor_ip = arps
                .iter()
                .find(|a| a.iface == *iface && a.ip != local_ip && is_usable_arp(a))
                .map(|a| a.ip)
                .or_else(|| nm_dhcp_server_for_iface(&iface_dir, nm_devices_root, local_ip));
            links.push(UsbLink {
                iface: iface.clone(),
                local_ip,
                prefix_len,
                gateway_ip,
                neighbor_ip,
                driver: info.driver,
                vendor_id: info.vendor_id,
                speed_mbps: info.speed_mbps,
                carrier: info.carrier,
            });
        }
        links.sort_by(|a, b| rank_key(a).cmp(&rank_key(b)));
        debug!(count = links.len(), "usb: scanned host USB NICs");
        links
    }

    /// Checks whether `<sys_net_root>/<iface>` is a wired USB network interface (excluding USB Wi-Fi).
    pub fn is_usb_net_iface_in(iface_dir: &Path) -> bool {
        classify_usb_iface_in(iface_dir).is_some()
    }

    /// Extracts driver, USB vendor ID, link speed, and carrier from a sysfs net directory.
    pub fn classify_usb_iface_in(iface_dir: &Path) -> Option<UsbSysInfo> {
        if !iface_dir.exists() || iface_dir.join("wireless").exists() || iface_dir.join("phy80211").exists() {
            return None;
        }
        let dev_dir = iface_dir.join("device");
        if !dev_dir.exists() {
            return None;
        }
        let driver = read_driver(&dev_dir);
        let canon_dev = fs::canonicalize(&dev_dir).unwrap_or(dev_dir);
        let (is_usb, vendor_id, usb_speed) = inspect_usb_ancestors(&canon_dev);
        let driver_looks_usb = driver.as_deref().is_some_and(|d| USB_NET_DRIVERS.contains(&d));
        if !is_usb && !driver_looks_usb {
            return None;
        }
        let speed_mbps = usb_speed.or_else(|| read_positive_u32(&iface_dir.join("speed")));
        let carrier = read_carrier(iface_dir);
        Some(UsbSysInfo { driver, vendor_id, speed_mbps, carrier })
    }

    fn read_driver(dev_dir: &Path) -> Option<String> {
        if let Ok(target) = fs::read_link(dev_dir.join("driver")) {
            if let Some(name) = target.file_name().and_then(|s| s.to_str()) {
                return Some(name.to_owned());
            }
        }
        let uevent = fs::read_to_string(dev_dir.join("uevent")).ok()?;
        uevent.lines().find_map(|l| l.strip_prefix("DRIVER=")).map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
    }

    fn inspect_usb_ancestors(start: &Path) -> (bool, Option<u16>, Option<u32>) {
        let mut is_usb = false;
        let mut vendor_id = None;
        let mut usb_speed = None;
        let mut cur = Some(start);
        for _ in 0..MAX_SYSFS_DEPTH {
            let Some(dir) = cur else { break };
            if let Ok(subsys) = fs::read_link(dir.join("subsystem")) {
                if subsys.file_name().and_then(|s| s.to_str()) == Some("usb") {
                    is_usb = true;
                }
            }
            if let Ok(uevent) = fs::read_to_string(dir.join("uevent")) {
                if uevent.lines().any(|l| {
                    matches!(l.trim(), "SUBSYSTEM=usb" | "DEVTYPE=usb_device" | "DEVTYPE=usb_interface")
                }) {
                    is_usb = true;
                }
            }
            if vendor_id.is_none() {
                if let Ok(hex) = fs::read_to_string(dir.join("idVendor")) {
                    if let Ok(vid) = u16::from_str_radix(hex.trim(), 16) {
                        vendor_id = Some(vid);
                        is_usb = true;
                        if usb_speed.is_none() {
                            usb_speed = read_positive_u32(&dir.join("speed"));
                        }
                    }
                }
            }
            cur = dir.parent();
        }
        (is_usb, vendor_id, usb_speed)
    }

    fn read_positive_u32(path: &Path) -> Option<u32> {
        let raw = fs::read_to_string(path).ok()?;
        let n: i64 = raw.trim().parse().ok()?;
        (n > 0).then_some(n as u32)
    }

    fn read_carrier(iface_dir: &Path) -> bool {
        if let Ok(c) = fs::read_to_string(iface_dir.join("carrier")) {
            return c.trim() == "1";
        }
        fs::read_to_string(iface_dir.join("operstate"))
            .map(|s| matches!(s.trim(), "up" | "unknown"))
            .unwrap_or(false)
    }

    fn gateway_for_iface(iface: &str, routes: &[RouteEntry]) -> Option<Ipv4Addr> {
        const RTF_UP: u32 = 0x1;
        const RTF_GATEWAY: u32 = 0x2;
        let is_gw = |r: &&RouteEntry| {
            r.iface == iface && (r.flags & (RTF_UP | RTF_GATEWAY)) == (RTF_UP | RTF_GATEWAY) && !r.gateway.is_unspecified()
        };
        routes
            .iter()
            .find(|r| is_gw(r) && r.destination.is_unspecified())
            .or_else(|| routes.iter().find(|r| is_gw(r)))
            .map(|r| r.gateway)
    }

    fn is_usable_arp(a: &ArpEntry) -> bool {
        const ATF_COM: u32 = 0x2;
        (a.flags & ATF_COM) != 0 && !a.ip.is_unspecified() && a.hw_addr != "00:00:00:00:00:00"
    }

    fn nm_dhcp_server_for_iface(iface_dir: &Path, nm_devices_root: &Path, local_ip: Ipv4Addr) -> Option<Ipv4Addr> {
        let ifindex = fs::read_to_string(iface_dir.join("ifindex")).ok()?;
        let ifindex: u32 = ifindex.trim().parse().ok()?;
        let state = fs::read_to_string(nm_devices_root.join(ifindex.to_string())).ok()?;
        parse_nm_dhcp_server(&state, local_ip)
    }

    fn parse_nm_dhcp_server(contents: &str, local_ip: Ipv4Addr) -> Option<Ipv4Addr> {
        for prefix in ["dhcp4.dhcp_server_identifier=", "dhcp4.next_server=", "next-server="] {
            for line in contents.lines() {
                if let Some(val) = line.trim().strip_prefix(prefix) {
                    if let Ok(ip) = val.trim().parse::<Ipv4Addr>() {
                        if !ip.is_unspecified() && ip != local_ip {
                            return Some(ip);
                        }
                    }
                }
            }
        }
        None
    }

    /// Parses Linux `/proc/net/route`.
    pub fn parse_proc_net_route(contents: &str) -> Vec<RouteEntry> {
        let mut out = Vec::new();
        for line in contents.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 4 {
                continue;
            }
            let (Some(dst), Some(gw), Ok(flags)) = (
                parse_proc_hex_ip(cols[1]),
                parse_proc_hex_ip(cols[2]),
                u32::from_str_radix(cols[3], 16),
            ) else {
                continue;
            };
            out.push(RouteEntry { iface: cols[0].to_owned(), destination: dst, gateway: gw, flags });
        }
        out
    }

    /// Parses Linux `/proc/net/arp`.
    pub fn parse_proc_net_arp(contents: &str) -> Vec<ArpEntry> {
        let mut out = Vec::new();
        for line in contents.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 6 {
                continue;
            }
            let Ok(ip) = cols[0].parse::<Ipv4Addr>() else { continue };
            let Ok(flags) = u32::from_str_radix(cols[2].trim_start_matches("0x"), 16) else { continue };
            out.push(ArpEntry { ip, flags, hw_addr: cols[3].to_owned(), iface: cols[5].to_owned() });
        }
        out
    }

    fn parse_proc_hex_ip(hex: &str) -> Option<Ipv4Addr> {
        let raw = u32::from_str_radix(hex.trim(), 16).ok()?;
        Some(Ipv4Addr::from(raw.to_ne_bytes()))
    }
}

#[cfg(target_os = "macos")]
mod macos {
    //! macOS USB NIC detection through System Profiler (`SPEthernetDataType`), `feth` virtual
    //! Ethernet pairs created by userspace RNDIS drivers, `netstat`, `arp`, `ipconfig` and
    //! `ifconfig`. macOS natively drives CDC-NCM/ECM/USB Ethernet devices; RNDIS needs a
    //! userspace RNDIS driver exposing a `feth` pair. Without one, RNDIS devices simply won't
    //! appear as an Ethernet interface.

    use std::collections::HashMap;
    use std::net::Ipv4Addr;
    use std::process::Command;

    use serde_json::Value;
    use tracing::debug;

    use super::*;

    /// One wired Ethernet interface reported by `system_profiler SPEthernetDataType -json`.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct MacEthernetInfo {
        pub iface: String,
        pub usb: bool,
        pub driver: Option<String>,
        pub vendor_id: Option<u16>,
        pub speed_mbps: Option<u32>,
    }

    /// One IPv4 route parsed from `netstat -rn -f inet`.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct MacRoute {
        pub iface: String,
        pub destination: String,
        pub gateway: Ipv4Addr,
        pub flags: String,
    }

    /// One ARP entry parsed from `arp -an`.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct MacArp {
        pub iface: String,
        pub ip: Ipv4Addr,
        pub hw_addr: String,
    }

    /// Detects live USB network interfaces using `if_addrs`, System Profiler, route/ARP tables,
    /// `ipconfig` DHCP server hints and `ifconfig` carrier flags.
    pub fn detect_usb_links() -> Vec<UsbLink> {
        let Ok(ifaces) = if_addrs::get_if_addrs() else {
            return Vec::new();
        };
        let iface_addrs: Vec<(String, Ipv4Addr, u8)> = ifaces
            .into_iter()
            .filter_map(|i| match i.addr {
                if_addrs::IfAddr::V4(v4)
                    if v4.ip.is_private() && !v4.ip.is_loopback() && !v4.ip.is_link_local() =>
                {
                    Some((i.name, v4.ip, ipv4_prefix_len(v4.netmask)))
                }
                _ => None,
            })
            .collect();
        if iface_addrs.is_empty() {
            return Vec::new();
        }

        let profiled = Command::new("system_profiler")
            .args(["-json", "-detailLevel", "full", "SPEthernetDataType"])
            .output()
            .ok()
            .map(|o| parse_ethernet_profiler(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default();
        let infos = include_feth_infos(profiled, &iface_addrs);
        let usb_ifaces: Vec<&str> =
            infos.iter().filter(|i| i.usb).map(|i| i.iface.as_str()).collect();
        if usb_ifaces.is_empty() {
            return Vec::new();
        }

        let routes = Command::new("netstat")
            .args(["-rn", "-f", "inet"])
            .output()
            .ok()
            .map(|o| parse_netstat_routes(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default();
        let arps = Command::new("arp")
            .arg("-an")
            .output()
            .ok()
            .map(|o| parse_arp_an(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default();
        let running = Command::new("ifconfig")
            .arg("-a")
            .output()
            .ok()
            .map(|o| parse_ifconfig_running(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default();

        let mut dhcp_neighbors = HashMap::new();
        for &(ref iface, local_ip, _) in &iface_addrs {
            if !usb_ifaces.contains(&iface.as_str()) {
                continue;
            }
            if let Ok(out) = Command::new("ipconfig").args(["getpacket", iface]).output() {
                if let Some(ip) = parse_ipconfig_server(&String::from_utf8_lossy(&out.stdout), local_ip) {
                    dhcp_neighbors.insert(iface.clone(), ip);
                }
            }
        }

        let links = build_macos_links(&iface_addrs, &infos, &routes, &arps, &running, &dhcp_neighbors);
        debug!(count = links.len(), "usb: scanned host USB NICs");
        links
    }

    /// `fethN` is a macOS virtual Ethernet pair used by userspace USB RNDIS drivers such as
    /// TetherKitNext. System Profiler does not list these interfaces, so detect them by name when
    /// they have an IPv4 address.
    pub fn is_feth_iface(name: &str) -> bool {
        name.strip_prefix("feth").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    }

    /// Adds USB Ethernet records for `fethN` interfaces that System Profiler omits.
    pub fn include_feth_infos(
        mut profiled: Vec<MacEthernetInfo>,
        ifaces: &[(String, Ipv4Addr, u8)],
    ) -> Vec<MacEthernetInfo> {
        for (iface, _, _) in ifaces {
            if is_feth_iface(iface) && !profiled.iter().any(|i| i.iface == *iface) {
                profiled.push(MacEthernetInfo {
                    iface: iface.clone(),
                    usb: true,
                    driver: Some("feth (userspace RNDIS)".into()),
                    vendor_id: None,
                    speed_mbps: None,
                });
            }
        }
        profiled
    }

    /// Pure testable assembly of [`UsbLink`] records on macOS.
    pub fn build_macos_links(
        ifaces: &[(String, Ipv4Addr, u8)],
        infos: &[MacEthernetInfo],
        routes: &[MacRoute],
        arps: &[MacArp],
        running: &HashMap<String, bool>,
        dhcp_neighbors: &HashMap<String, Ipv4Addr>,
    ) -> Vec<UsbLink> {
        let mut links = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (iface, local_ip, prefix_len) in ifaces {
            if !seen.insert((iface.clone(), *local_ip)) {
                continue;
            }
            let Some(info) = infos.iter().find(|i| i.iface == *iface && i.usb) else { continue };
            let gateway_ip = gateway_for_iface_mac(iface, routes);
            let neighbor_ip = arps
                .iter()
                .find(|a| a.iface == *iface && a.ip != *local_ip && is_usable_mac_arp(a))
                .map(|a| a.ip)
                .or_else(|| dhcp_neighbors.get(iface).copied().filter(|ip| *ip != *local_ip && !ip.is_unspecified()));
            links.push(UsbLink {
                iface: iface.clone(),
                local_ip: *local_ip,
                prefix_len: *prefix_len,
                gateway_ip,
                neighbor_ip,
                driver: info.driver.clone(),
                vendor_id: info.vendor_id,
                speed_mbps: info.speed_mbps,
                carrier: running.get(iface).copied().unwrap_or(true),
            });
        }
        links.sort_by(|a, b| rank_key(a).cmp(&rank_key(b)));
        links
    }

    fn gateway_for_iface_mac(iface: &str, routes: &[MacRoute]) -> Option<Ipv4Addr> {
        let usable = |r: &&MacRoute| {
            r.iface == iface
                && r.flags.contains('U')
                && r.flags.contains('G')
                && !r.gateway.is_unspecified()
        };
        routes
            .iter()
            .find(|r| usable(r) && r.destination == "default")
            .or_else(|| routes.iter().find(usable))
            .map(|r| r.gateway)
    }

    fn is_usable_mac_arp(a: &MacArp) -> bool {
        let hw = a.hw_addr.to_ascii_lowercase();
        !a.ip.is_unspecified()
            && !a.ip.is_broadcast()
            && !a.ip.is_multicast()
            && hw != "0:0:0:0:0:0"
            && hw != "00:00:00:00:00:00"
            && hw != "ff:ff:ff:ff:ff:ff"
    }

    /// Parses `system_profiler -json SPEthernetDataType` into wired interface records.
    pub fn parse_ethernet_profiler(json: &str) -> Vec<MacEthernetInfo> {
        let Ok(root) = serde_json::from_str::<Value>(json) else { return Vec::new() };
        let Some(items) = root.get("SPEthernetDataType").and_then(Value::as_array) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for top in items {
            if let Some(sub) = top.get("_items").and_then(Value::as_array) {
                for item in sub {
                    if let Some(info) = parse_ethernet_item(item) {
                        out.push(info);
                    }
                }
            } else if let Some(info) = parse_ethernet_item(top) {
                out.push(info);
            }
        }
        out
    }

    fn parse_ethernet_item(item: &Value) -> Option<MacEthernetInfo> {
        let obj = item.as_object()?;
        let iface = value_string(obj, &["spethernet_BSD_Device_Name", "spethernet_bsd_device_name"])?;
        let bus = value_string(obj, &["spethernet_bus"]).unwrap_or_default();
        let has_usb_marker = obj.keys().any(|k| {
            k == "spethernet_usb_device" || k == "spethernet_usb_device_speed"
        });
        let usb = bus.eq_ignore_ascii_case("usb") || has_usb_marker;
        let driver = value_string(obj, &["spethernet_driver"]);
        let vendor_id = obj
            .get("spethernet_vendor-id")
            .or_else(|| obj.get("spethernet_vendor_id"))
            .and_then(parse_usb_id);
        let speed_mbps = value_string(obj, &["spethernet_usb_device_speed"])
            .and_then(|s| parse_speed_mbps(&s))
            .or_else(|| {
                value_string(obj, &["spethernet_max_link_speed"]).and_then(|s| parse_speed_mbps(&s))
            });
        Some(MacEthernetInfo { iface, usb, driver, vendor_id, speed_mbps })
    }

    fn value_string(
        obj: &serde_json::Map<String, Value>,
        keys: &[&str],
    ) -> Option<String> {
        for key in keys {
            if let Some(v) = obj.get(*key) {
                if let Some(s) = v.as_str() {
                    return Some(s.trim().to_owned());
                }
                if v.is_number() || v.is_boolean() {
                    return Some(v.to_string());
                }
            }
        }
        None
    }

    fn parse_usb_id(v: &Value) -> Option<u16> {
        match v {
            Value::String(s) => parse_hex_u16(s),
            Value::Number(n) => n.as_u64().and_then(|x| u16::try_from(x).ok()),
            _ => None,
        }
    }

    fn parse_hex_u16(s: &str) -> Option<u16> {
        let s = s.trim().strip_prefix("0x").or_else(|| s.trim().strip_prefix("0X")).unwrap_or(s.trim());
        u16::from_str_radix(s, 16).or_else(|_| s.parse::<u16>()).ok()
    }

    /// Parses strings like `Up to 480 Mb/s`, `Up to 5 Gb/s`, `2.5 Gb/s` into Mbps.
    pub fn parse_speed_mbps(text: &str) -> Option<u32> {
        let lower = text.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return None;
        }
        let start = lower.find(|c: char| c.is_ascii_digit())?;
        let nums: String = lower[start..]
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let value: f64 = nums.parse().ok()?;
        let mbps = if lower.contains("gb") || lower.contains("gbit") {
            value * 1000.0
        } else if lower.contains("kb") {
            value / 1000.0
        } else {
            value
        };
        (mbps > 0.0).then_some(mbps.round() as u32)
    }

    /// Parses `netstat -rn -f inet` IPv4 routes.
    pub fn parse_netstat_routes(text: &str) -> Vec<MacRoute> {
        let mut out = Vec::new();
        for line in text.lines() {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 4 {
                continue;
            }
            let (destination, gateway, flags, iface) = (cols[0], cols[1], cols[2], cols[3]);
            if destination == "Destination" || gateway == "Gateway" {
                continue;
            }
            let Ok(gateway) = gateway.parse::<Ipv4Addr>() else { continue };
            out.push(MacRoute {
                iface: iface.to_owned(),
                destination: destination.to_owned(),
                gateway,
                flags: flags.to_owned(),
            });
        }
        out
    }

    /// Parses macOS `arp -an` lines (`? (192.168.1.2) at aa:bb:cc:dd:ee:ff on en0 ifscope [ethernet]`).
    pub fn parse_arp_an(text: &str) -> Vec<MacArp> {
        let mut out = Vec::new();
        for line in text.lines() {
            if line.contains("(incomplete)") {
                continue;
            }
            let Some(open) = line.find('(') else { continue };
            let Some(close) = line[open + 1..].find(')') else { continue };
            let ip = line[open + 1..open + 1 + close].trim();
            let Ok(ip) = ip.parse::<Ipv4Addr>() else { continue };
            let cols: Vec<&str> = line.split_whitespace().collect();
            let Some(at) = cols.iter().position(|c| *c == "at") else { continue };
            let Some(on) = cols.iter().position(|c| *c == "on") else { continue };
            let (Some(hw), Some(iface)) = (cols.get(at + 1), cols.get(on + 1)) else { continue };
            out.push(MacArp { iface: (*iface).to_owned(), ip, hw_addr: (*hw).to_owned() });
        }
        out
    }

    /// Parses `ifconfig -a` into `iface -> link running` (RUNNING flag).
    pub fn parse_ifconfig_running(text: &str) -> HashMap<String, bool> {
        let mut out = HashMap::new();
        let mut current: Option<String> = None;
        for line in text.lines() {
            if !line.starts_with(char::is_whitespace) {
                if let Some((name, rest)) = line.split_once(':') {
                    let name = name.trim();
                    if name.is_empty() {
                        continue;
                    }
                    let flags = rest
                        .split('<')
                        .nth(1)
                        .and_then(|s| s.split('>').next())
                        .unwrap_or("");
                    let running = flags.split(',').any(|f| f.trim() == "RUNNING");
                    out.insert(name.to_owned(), running);
                    current = Some(name.to_owned());
                } else {
                    current = None;
                }
            } else if let Some(name) = current.as_deref() {
                if let Some(status) = line.trim().strip_prefix("status:") {
                    let active = status.trim() == "active";
                    out.insert(name.to_owned(), active);
                }
            }
        }
        out
    }

    /// Parses `ipconfig getpacket <iface>` for a DHCP server/router hint.
    pub fn parse_ipconfig_server(text: &str, local_ip: Ipv4Addr) -> Option<Ipv4Addr> {
        for line in text.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("server_identifier (ip):") {
                if let Ok(ip) = rest.trim().parse::<Ipv4Addr>() {
                    if !ip.is_unspecified() && ip != local_ip {
                        return Some(ip);
                    }
                }
            }
        }
        for line in text.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("router (ip_mult):") {
                let rest = rest.trim().trim_start_matches('{').trim_end_matches('}');
                if let Some(first) = rest.split(',').next() {
                    if let Ok(ip) = first.trim().parse::<Ipv4Addr>() {
                        if !ip.is_unspecified() && ip != local_ip {
                            return Some(ip);
                        }
                    }
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn stock_usb_subnet_detection() {
        let link = UsbLink {
            iface: "usb0".into(),
            local_ip: Ipv4Addr::new(192, 168, 201, 162),
            prefix_len: 24,
            gateway_ip: None,
            neighbor_ip: None,
            driver: None,
            vendor_id: None,
            speed_mbps: None,
            carrier: true,
        };
        assert!(is_usb_ip("192.168.201.161".parse().unwrap(), &[link.clone()]));
        assert!(is_usb_ip("192.168.201.65".parse().unwrap(), &[link]));
        assert!(!is_usb_ip("192.168.202.161".parse().unwrap(), &[]));
        assert!(is_stock_usb_subnet("192.168.201.65".parse().unwrap()));
        assert!(is_stock_usb_subnet("192.168.201.1".parse().unwrap()));
        assert!(!is_stock_usb_subnet("192.168.201.0".parse().unwrap()));
        assert!(!is_stock_usb_subnet("192.168.201.255".parse().unwrap()));
        assert!(!is_stock_usb_subnet("192.168.1.21".parse().unwrap()));
        assert!(!is_stock_usb_subnet("::1".parse().unwrap()));
    }

    #[test]
    fn moto_ncm_subnet_puts_phone_161_first_in_candidates() {
        let link = UsbLink {
            iface: "usb0".into(),
            local_ip: MOTO_USB_PC_IP,
            prefix_len: 24,
            gateway_ip: None,
            neighbor_ip: Some(Ipv4Addr::new(192, 168, 201, 161)),
            driver: Some("cdc_ncm".into()),
            vendor_id: Some(VID_MOTOROLA),
            speed_mbps: Some(5000),
            carrier: true,
        };
        assert_eq!(link.candidate_phone_ips(), vec![MOTO_USB_PHONE_IP]);
        assert!(link.contains_ip(IpAddr::V4(MOTO_USB_PHONE_IP)));
        assert!(link.is_motorola_smartconnect());
    }

    #[test]
    fn rank_prefers_carrier_moto_subnet_and_speed() {
        let base = UsbLink {
            iface: "en9".into(),
            local_ip: Ipv4Addr::new(192, 168, 201, 162),
            prefix_len: 24,
            gateway_ip: None,
            neighbor_ip: None,
            driver: Some("AppleUserECM".into()),
            vendor_id: Some(VID_MOTOROLA),
            speed_mbps: Some(480),
            carrier: true,
        };
        let other = UsbLink {
            iface: "en8".into(),
            local_ip: Ipv4Addr::new(10, 0, 0, 5),
            vendor_id: Some(0x0bda),
            speed_mbps: Some(5000),
            ..base.clone()
        };
        let down = UsbLink { iface: "en7".into(), carrier: false, ..base.clone() };
        assert_eq!(best_link(&[other, down, base]).unwrap().iface, "en9");
    }

    #[test]
    fn usb_ip_subnet_membership() {
        let link = UsbLink {
            iface: "en8".into(),
            local_ip: Ipv4Addr::new(192, 168, 201, 162),
            prefix_len: 24,
            gateway_ip: None,
            neighbor_ip: None,
            driver: None,
            vendor_id: Some(VID_MOTOROLA),
            speed_mbps: None,
            carrier: true,
        };
        let links = vec![link];
        assert!(is_usb_ip("192.168.201.161".parse().unwrap(), &links));
        assert!(!is_usb_ip("192.168.1.20".parse().unwrap(), &links));
        assert!(find_link_for_ip("192.168.201.161".parse().unwrap(), &links).is_some());
    }

    #[test]
    fn ipv4_prefix_len_counts_leading_bits() {
        assert_eq!(ipv4_prefix_len(Ipv4Addr::new(255, 255, 255, 0)), 24);
        assert_eq!(ipv4_prefix_len(Ipv4Addr::new(255, 255, 255, 255)), 32);
        assert_eq!(ipv4_prefix_len(Ipv4Addr::new(0, 0, 0, 0)), 0);
    }

    #[cfg(target_os = "linux")]
    mod linux_tests {
        use super::*;
        use std::fs;
        use std::time::{SystemTime, UNIX_EPOCH};

        struct TempDir(std::path::PathBuf);
        impl TempDir {
            fn new(tag: &str) -> Self {
                let n = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
                let p = std::env::temp_dir().join(format!("sc-usb-test-{tag}-{}-{n}", std::process::id()));
                fs::create_dir_all(&p).unwrap();
                Self(p)
            }
        }
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        #[test]
        fn classifies_usb_nic_and_rejects_usb_wifi() {
            let tmp = TempDir::new("sysfs");
            let sys_net = tmp.0.join("sys_class_net");
            let usb_dev = tmp.0.join("devices/usb1/1-2");
            let usb_if = usb_dev.join("1-2:1.0");
            fs::create_dir_all(&usb_if).unwrap();
            fs::write(usb_dev.join("idVendor"), "22b8\n").unwrap();
            fs::write(usb_dev.join("speed"), "480\n").unwrap();
            fs::write(usb_if.join("uevent"), "DEVTYPE=usb_interface\nDRIVER=cdc_ncm\n").unwrap();

            let ncm_net = sys_net.join("enp4s0f3u2");
            fs::create_dir_all(&ncm_net).unwrap();
            std::os::unix::fs::symlink(&usb_if, ncm_net.join("device")).unwrap();
            fs::write(ncm_net.join("carrier"), "1\n").unwrap();

            let wifi_net = sys_net.join("wlx001122");
            fs::create_dir_all(wifi_net.join("wireless")).unwrap();
            std::os::unix::fs::symlink(&usb_if, wifi_net.join("device")).unwrap();

            let eth_dev = tmp.0.join("devices/pci0/0000:02:00.0");
            fs::create_dir_all(&eth_dev).unwrap();
            fs::write(eth_dev.join("uevent"), "DRIVER=r8169\n").unwrap();
            let eth_net = sys_net.join("eth0");
            fs::create_dir_all(&eth_net).unwrap();
            std::os::unix::fs::symlink(&eth_dev, eth_net.join("device")).unwrap();

            let routes = parse_proc_net_route(
                "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n\
                 enp4s0f3u2\t00000000\tD206EF0A\t0003\t0\t0\t100\t00000000\n",
            );
            let arps = parse_proc_net_arp(
                "IP address       HW type     Flags       HW address            Mask     Device\n\
                 192.168.1.22     0x1         0x2         aa:bb:cc:dd:ee:ff     *        enp4s0f3u2\n",
            );
            let ifaces = vec![
                ("enp4s0f3u2".into(), Ipv4Addr::new(10, 239, 6, 59), 24),
                ("wlx001122".into(), Ipv4Addr::new(192, 168, 1, 50), 24),
                ("eth0".into(), Ipv4Addr::new(192, 168, 1, 20), 24),
            ];
            let links = build_usb_links(&ifaces, &sys_net, &routes, &arps);
            assert_eq!(links.len(), 1);
            assert_eq!(links[0].iface, "enp4s0f3u2");
            assert_eq!(links[0].driver.as_deref(), Some("cdc_ncm"));
            assert_eq!(links[0].vendor_id, Some(VID_MOTOROLA));
            assert_eq!(links[0].speed_mbps, Some(480));
            assert_eq!(links[0].gateway_ip, Some(Ipv4Addr::new(10, 239, 6, 210)));
            assert_eq!(links[0].neighbor_ip, Some(Ipv4Addr::new(10, 239, 6, 210)));
            assert!(links[0].carrier);
            assert!(is_usb_ip(IpAddr::V4(Ipv4Addr::new(10, 239, 6, 210)), &links));
            assert!(!is_usb_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)), &links));
        }
    }

    #[cfg(target_os = "macos")]
    mod macos_tests {
        use super::*;
        use crate::usb::macos::parse_speed_mbps;
        use std::collections::HashMap;

        #[test]
        fn parses_system_profiler_ethernet_entries() {
            let json = r#"{
              "SPEthernetDataType": [
                {
                  "_name": "USB LAN",
                  "_items": [
                    {
                      "_name": "USB 10/100 LAN",
                      "spethernet_BSD_Device_Name": "en7",
                      "spethernet_bus": "USB",
                      "spethernet_vendor-id": "0x22b8",
                      "spethernet_driver": "com.apple.driver.usb.cdc.ncm",
                      "spethernet_usb_device_speed": "Up to 480 Mb/s"
                    }
                  ]
                },
                {
                  "_name": "Wi-Fi",
                  "_items": [
                    {
                      "_name": "Wi-Fi",
                      "spethernet_BSD_Device_Name": "en0"
                    }
                  ]
                }
              ]
            }"#;
            let infos = parse_ethernet_profiler(json);
            assert_eq!(infos.len(), 2);
            let usb = infos.iter().find(|i| i.iface == "en7").unwrap();
            assert!(usb.usb);
            assert_eq!(usb.vendor_id, Some(VID_MOTOROLA));
            assert_eq!(usb.speed_mbps, Some(480));
            assert_eq!(usb.driver.as_deref(), Some("com.apple.driver.usb.cdc.ncm"));
            assert!(!infos.iter().find(|i| i.iface == "en0").unwrap().usb);
        }

        #[test]
        fn parses_speed_strings() {
            assert_eq!(parse_speed_mbps("Up to 480 Mb/s"), Some(480));
            assert_eq!(parse_speed_mbps("Up to 5 Gb/s"), Some(5000));
            assert_eq!(parse_speed_mbps("2.5 Gb/s"), Some(2500));
            assert_eq!(parse_speed_mbps("Up to 100 Mb/s"), Some(100));
            assert_eq!(parse_speed_mbps(""), None);
        }

        #[test]
        fn parses_netstat_and_arp_and_builds_link() {
            let routes = parse_netstat_routes(
                "Routing tables\n\nInternet:\n\
                 Destination        Gateway            Flags               Netif Expire\n\
                 default            192.168.201.161    UGScg                 en7\n\
                 192.168.201        link#14            UCS                   en7\n",
            );
            assert_eq!(routes.len(), 1);
            assert_eq!(routes[0].iface, "en7");
            let arps = parse_arp_an(
                "? (192.168.201.161) at aa:bb:cc:dd:ee:ff on en7 ifscope [ethernet]\n\
                 ? (192.168.201.162) at aa:bb:cc:dd:ee:00 on en7 ifscope [ethernet]\n",
            );
            assert_eq!(arps.len(), 2);
            let infos = vec![MacEthernetInfo {
                iface: "en7".into(),
                usb: true,
                driver: Some("com.apple.driver.usb.cdc.ncm".into()),
                vendor_id: Some(VID_MOTOROLA),
                speed_mbps: Some(480),
            }];
            let mut running = HashMap::new();
            running.insert("en7".into(), true);
            let links = build_macos_links(
                &[("en7".into(), Ipv4Addr::new(192, 168, 201, 162), 24)],
                &infos,
                &routes,
                &arps,
                &running,
                &HashMap::new(),
            );
            assert_eq!(links.len(), 1);
            assert_eq!(links[0].iface, "en7");
            assert_eq!(links[0].gateway_ip, Some(Ipv4Addr::new(192, 168, 201, 161)));
            assert_eq!(links[0].neighbor_ip, Some(Ipv4Addr::new(192, 168, 201, 161)));
            assert!(links[0].carrier);
            assert!(is_motorola(links[0].vendor_id));
        }

        fn is_motorola(v: Option<u16>) -> bool {
            v == Some(VID_MOTOROLA)
        }

        #[test]
        fn detects_feth_interfaces_as_user_space_rndis_links() {
            assert!(is_feth_iface("feth0"));
            assert!(is_feth_iface("feth12"));
            assert!(!is_feth_iface("feth"));
            assert!(!is_feth_iface("feth0x"));
            assert!(!is_feth_iface("en7"));
            let ifaces = vec![
                ("en0".into(), Ipv4Addr::new(192, 168, 1, 41), 24),
                ("feth0".into(), Ipv4Addr::new(192, 168, 201, 162), 24),
            ];
            let profiled = vec![MacEthernetInfo {
                iface: "en0".into(),
                usb: false,
                driver: Some("AirPort".into()),
                vendor_id: None,
                speed_mbps: None,
            }];
            let infos = include_feth_infos(profiled, &ifaces);
            assert_eq!(infos.len(), 2);
            assert!(infos.iter().any(|i| i.iface == "feth0" && i.usb));
            let mut running = HashMap::new();
            running.insert("feth0".into(), true);
            let links = build_macos_links(
                &ifaces,
                &infos,
                &[],
                &[MacArp {
                    iface: "feth0".into(),
                    ip: Ipv4Addr::new(192, 168, 201, 161),
                    hw_addr: "aa:bb:cc:dd:ee:ff".into(),
                }],
                &running,
                &HashMap::new(),
            );
            assert_eq!(links.len(), 1);
            assert_eq!(links[0].iface, "feth0");
            assert_eq!(links[0].local_ip, Ipv4Addr::new(192, 168, 201, 162));
            assert_eq!(links[0].driver.as_deref(), Some("feth (userspace RNDIS)"));
            assert_eq!(links[0].neighbor_ip, Some(Ipv4Addr::new(192, 168, 201, 161)));
            assert!(links[0].is_motorola_smartconnect());
            assert!(links[0].carrier);
        }

        #[test]
        fn parses_ipconfig_and_ifconfig() {
            let packet = "op = BOOTREPLY\nserver_identifier (ip): 192.168.201.161\nrouter (ip_mult): {192.168.201.161}\n";
            assert_eq!(
                parse_ipconfig_server(packet, Ipv4Addr::new(192, 168, 201, 162)),
                Some(Ipv4Addr::new(192, 168, 201, 161))
            );
            let ifconfig = "en7: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500\n\ten7: down\nlo0: flags=8049<UP,LOOPBACK,RUNNING,MULTICAST>\n";
            let running = parse_ifconfig_running(ifconfig);
            assert_eq!(running.get("en7"), Some(&true));
            assert_eq!(running.get("lo0"), Some(&true));
        }
    }
}
