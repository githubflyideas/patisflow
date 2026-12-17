//! This machine's interfaces and addresses (net.Interfaces / Addrs).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub struct IfAddr {
    pub name: String,
    pub up: bool,
    pub loopback: bool,
    pub ip: IpAddr,
    pub prefix: u8,
}

fn ones(b: &[u8]) -> u8 {
    b.iter().map(|x| x.count_ones() as u8).sum()
}

/// Every address of every interface, in the kernel's order.
pub fn addrs() -> Vec<IfAddr> {
    let mut out = Vec::new();
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 {
            return out;
        }
        let mut p = head;
        while !p.is_null() {
            let ifa = &*p;
            p = ifa.ifa_next;
            if ifa.ifa_addr.is_null() {
                continue;
            }
            let name = std::ffi::CStr::from_ptr(ifa.ifa_name).to_string_lossy().into_owned();
            let flags = ifa.ifa_flags;
            let fam = (*ifa.ifa_addr).sa_family as i32;
            let (ip, prefix) = if fam == libc::AF_INET {
                let sa = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                let ip = Ipv4Addr::from(u32::from_be(sa.sin_addr.s_addr));
                let pre = if ifa.ifa_netmask.is_null() { 32 } else { ones(&(*(ifa.ifa_netmask as *const libc::sockaddr_in)).sin_addr.s_addr.to_ne_bytes()) };
                (IpAddr::V4(ip), pre)
            } else if fam == libc::AF_INET6 {
                let sa = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                let ip = Ipv6Addr::from(sa.sin6_addr.s6_addr);
                let pre = if ifa.ifa_netmask.is_null() { 128 } else { ones(&(*(ifa.ifa_netmask as *const libc::sockaddr_in6)).sin6_addr.s6_addr) };
                (IpAddr::V6(ip), pre)
            } else {
                continue;
            };
            out.push(IfAddr { name, up: flags & libc::IFF_UP as u32 != 0, loopback: flags & libc::IFF_LOOPBACK as u32 != 0, ip, prefix });
        }
        libc::freeifaddrs(head);
    }
    out
}

pub fn is_private(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 10 || (o[0] == 172 && o[1] & 0xf0 == 16) || (o[0] == 192 && o[1] == 168)
}

fn virtual_iface(name: &str) -> bool {
    ["docker", "br-", "veth", "virbr", "cni", "flannel", "vmnet", "vEthernet"].iter().any(|p| name.starts_with(p))
}

/// The IPv4 addresses a device could send to: up interfaces, no loopback
/// or link-local, at most four, private ones first.
pub fn local_ips() -> Vec<String> {
    let mut out: Vec<Ipv4Addr> = Vec::new();
    for a in addrs() {
        if !a.up || a.loopback || virtual_iface(&a.name) {
            continue;
        }
        let v4 = match a.ip {
            IpAddr::V4(v) => v,
            IpAddr::V6(v) => match v.to_ipv4_mapped() {
                Some(v) => v,
                None => continue,
            },
        };
        if v4.is_link_local() || v4.is_loopback() {
            continue;
        }
        out.push(v4);
    }
    out.sort_by_key(|ip| !is_private(*ip));
    out.truncate(4);
    out.iter().map(|ip| ip.to_string()).collect()
}
