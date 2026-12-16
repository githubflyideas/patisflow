//! The record every input produces.

use std::net::IpAddr;
use std::time::SystemTime;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Source {
    #[default]
    Unknown = 0,
    SFlow = 1,
    // 2..4 reserved; persisted values must not be renumbered.
    Capture = 5,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Source::SFlow => "sFlow v5",
            Source::Capture => "capture",
            Source::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Encap {
    #[default]
    None = 0,
    Gre,
    IpIp,
    SixIn4,
    Ip6In6,
    Vxlan,
    Geneve,
    Mpls,
}

impl Encap {
    pub fn name(self) -> &'static str {
        ["", "GRE", "IPIP", "6in4", "IPv6-in-IPv6", "VXLAN", "GENEVE", "MPLS"][self as usize]
    }
}

/// One flow observation. bytes and packets are what the exporter observed;
/// multiply by mult to estimate the real traffic.
#[derive(Clone, Debug)]
pub struct Record {
    pub start: SystemTime,
    pub end: SystemTime,
    pub src: Option<IpAddr>,
    pub dst: Option<IpAddr>,
    pub src_port: u16,
    pub dst_port: u16,
    pub proto: u8,
    pub tcp_flags: u8,
    pub tos: u8,
    pub bytes: u64,
    pub packets: u64,
    /// bytes already counts link-layer frames (FCS included).
    pub l2: bool,
    pub sampling: u32,
    pub mult: f64,
    pub sampling_known: bool,
    pub in_if: u32,
    pub out_if: u32,
    pub vlan: u16,
    pub encap: Encap,
    /// 0 ingress, 1 egress, 255 unknown.
    pub direction: u8,
    /// 1 the source sent the SYN, -1 it answered with SYN+ACK, 0 unknown.
    pub opener: i8,
    pub exporter: Option<IpAddr>,
    pub domain: u32,
    /// sFlow data source (type<<32|index).
    pub observation: u64,
    pub source: Source,
}

impl Default for Record {
    fn default() -> Self {
        Record {
            start: SystemTime::UNIX_EPOCH,
            end: SystemTime::UNIX_EPOCH,
            src: None,
            dst: None,
            src_port: 0,
            dst_port: 0,
            proto: 0,
            tcp_flags: 0,
            tos: 0,
            bytes: 0,
            packets: 0,
            l2: false,
            sampling: 0,
            mult: 0.0,
            sampling_known: false,
            in_if: 0,
            out_if: 0,
            vlan: 0,
            encap: Encap::None,
            direction: 0,
            opener: 0,
            exporter: None,
            domain: 0,
            observation: 0,
            source: Source::Unknown,
        }
    }
}

/// One interface counter snapshot (octets cumulative).
#[derive(Clone, Debug)]
pub struct IfCounters {
    pub time: SystemTime,
    pub exporter: Option<IpAddr>,
    pub if_index: u32,
    pub speed: u64,
    pub in_octets: u64,
    pub out_octets: u64,
    pub in_pkts: u64,
    pub out_pkts: u64,
}
