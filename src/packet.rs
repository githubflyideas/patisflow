//! Outer L2/L3/L4 headers of a (possibly truncated) packet into a flow
//! record, noting any tunnel encapsulation.

use crate::flow::{Encap, Record};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

const ETHER_IPV4: u16 = 0x0800;
const ETHER_IPV6: u16 = 0x86DD;
const ETHER_VLAN: u16 = 0x8100;
const ETHER_QINQ: u16 = 0x88A8;
const ETHER_QINQ2: u16 = 0x9100;
const ETHER_MPLS: u16 = 0x8847;
const ETHER_MPLS_MC: u16 = 0x8848;

const PROTO_ICMP: u8 = 1;
const PROTO_IPIP: u8 = 4;
const PROTO_TCP: u8 = 6;
const PROTO_UDP: u8 = 17;
const PROTO_IPV6: u8 = 41;
const PROTO_GRE: u8 = 47;
const PROTO_ICMPV6: u8 = 58;
const PROTO_SCTP: u8 = 132;

const PORT_VXLAN: u16 = 4789;
const PORT_GENEVE: u16 = 6081;

fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

/// Ethernet II frame from the destination MAC; true when an IP header was found.
pub fn ethernet(b: &[u8], r: &mut Record) -> bool {
    if b.len() < 14 {
        return false;
    }
    let mut et = be16(&b[12..14]);
    let mut b = &b[14..];
    while et == ETHER_VLAN || et == ETHER_QINQ || et == ETHER_QINQ2 {
        if b.len() < 4 {
            return false;
        }
        if r.vlan == 0 {
            r.vlan = be16(&b[0..2]) & 0x0FFF;
        }
        et = be16(&b[2..4]);
        b = &b[4..];
    }
    match et {
        ETHER_IPV4 => ipv4(b, r),
        ETHER_IPV6 => ipv6(b, r),
        ETHER_MPLS | ETHER_MPLS_MC => mpls(b, r),
        _ => false,
    }
}

fn mpls(mut b: &[u8], r: &mut Record) -> bool {
    loop {
        if b.len() < 4 {
            return false;
        }
        let bottom = b[2] & 0x01 != 0;
        b = &b[4..];
        if bottom {
            break;
        }
    }
    if r.encap == Encap::None {
        r.encap = Encap::Mpls;
    }
    ip(b, r)
}

/// IPv4 or IPv6 by the version nibble.
pub fn ip(b: &[u8], r: &mut Record) -> bool {
    if b.is_empty() {
        return false;
    }
    match b[0] >> 4 {
        4 => ipv4(b, r),
        6 => ipv6(b, r),
        _ => false,
    }
}

pub fn ipv4(b: &[u8], r: &mut Record) -> bool {
    if b.len() < 20 || b[0] >> 4 != 4 {
        return false;
    }
    let ihl = (b[0] & 0x0F) as usize * 4;
    if ihl < 20 {
        return false;
    }
    r.tos = b[1];
    r.proto = b[9];
    r.src = Some(IpAddr::V4(Ipv4Addr::new(b[12], b[13], b[14], b[15])));
    r.dst = Some(IpAddr::V4(Ipv4Addr::new(b[16], b[17], b[18], b[19])));
    let frag_off = be16(&b[6..8]) & 0x1FFF;
    if frag_off != 0 || b.len() < ihl {
        return true;
    }
    transport(&b[ihl..], r, false);
    true
}

pub fn ipv6(b: &[u8], r: &mut Record) -> bool {
    if b.len() < 40 || b[0] >> 4 != 6 {
        return false;
    }
    r.tos = (be16(&b[0..2]) >> 4) as u8;
    let s: [u8; 16] = b[8..24].try_into().unwrap();
    let d: [u8; 16] = b[24..40].try_into().unwrap();
    r.src = Some(IpAddr::V6(Ipv6Addr::from(s)));
    r.dst = Some(IpAddr::V6(Ipv6Addr::from(d)));
    let mut next = b[6];
    let mut b = &b[40..];
    for _ in 0..8 {
        match next {
            0 | 43 | 60 => {
                if b.len() < 8 {
                    r.proto = next;
                    return true;
                }
                let l = (b[1] as usize + 1) * 8;
                next = b[0];
                if b.len() < l {
                    r.proto = next;
                    return true;
                }
                b = &b[l..];
            }
            44 => {
                if b.len() < 8 {
                    r.proto = next;
                    return true;
                }
                let off = be16(&b[2..4]) >> 3;
                next = b[0];
                r.proto = next;
                if off != 0 {
                    return true;
                }
                b = &b[8..];
            }
            _ => break,
        }
    }
    r.proto = next;
    transport(b, r, true);
    true
}

fn transport(b: &[u8], r: &mut Record, outer_v6: bool) {
    match r.proto {
        PROTO_TCP => {
            if b.len() >= 4 {
                r.src_port = be16(&b[0..2]);
                r.dst_port = be16(&b[2..4]);
            }
            if b.len() >= 14 {
                r.tcp_flags |= b[13];
            }
        }
        PROTO_UDP | PROTO_SCTP => {
            if b.len() >= 4 {
                r.src_port = be16(&b[0..2]);
                r.dst_port = be16(&b[2..4]);
            }
            if r.proto == PROTO_UDP && r.encap == Encap::None {
                match r.dst_port {
                    PORT_VXLAN => r.encap = Encap::Vxlan,
                    PORT_GENEVE => r.encap = Encap::Geneve,
                    _ => {}
                }
            }
        }
        PROTO_ICMP | PROTO_ICMPV6 => {
            if b.len() >= 2 {
                r.dst_port = (b[0] as u16) << 8 | b[1] as u16;
            }
        }
        PROTO_GRE => {
            if r.encap == Encap::None {
                r.encap = Encap::Gre;
            }
        }
        PROTO_IPIP => {
            if r.encap == Encap::None {
                r.encap = Encap::IpIp;
            }
        }
        PROTO_IPV6 => {
            if r.encap == Encap::None {
                r.encap = if outer_v6 { Encap::Ip6In6 } else { Encap::SixIn4 };
            }
        }
        _ => {}
    }
}

/// Encapsulation from protocol and port when only the flow key is known.
pub fn encap_from_tuple(r: &mut Record) {
    if r.encap != Encap::None {
        return;
    }
    match r.proto {
        PROTO_GRE => r.encap = Encap::Gre,
        PROTO_IPIP => r.encap = Encap::IpIp,
        PROTO_IPV6 => {
            let v6 = matches!(r.src, Some(IpAddr::V6(a)) if a.to_ipv4_mapped().is_none());
            r.encap = if v6 { Encap::Ip6In6 } else { Encap::SixIn4 };
        }
        PROTO_UDP => match r.dst_port {
            PORT_VXLAN => r.encap = Encap::Vxlan,
            PORT_GENEVE => r.encap = Encap::Geneve,
            _ => {}
        },
        _ => {}
    }
}
