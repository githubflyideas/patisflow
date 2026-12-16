//! sFlow version 5 datagrams (sflow.org, July 2004). Only the structures the
//! product uses are decoded; everything else is skipped by its length.

use crate::flow::{IfCounters, Record, Source};
use crate::packet;
use crate::wire::Reader;
use std::net::IpAddr;
use std::time::SystemTime;

const FMT_FLOW_SAMPLE: u32 = 1;
const FMT_COUNTER_SAMPLE: u32 = 2;
const FMT_FLOW_SAMPLE_EXP: u32 = 3;
const FMT_COUNTER_SAMPLE_EXP: u32 = 4;
const REC_RAW_HEADER: u32 = 1;
const REC_IPV4_DATA: u32 = 3;
const REC_IPV6_DATA: u32 = 4;
const REC_EXT_SWITCH: u32 = 1001;
const CTR_GENERIC_INTERFACE: u32 = 1;
const HEADER_PROTO_ETHERNET: u32 = 1;
const HEADER_PROTO_IPV4: u32 = 11;
const HEADER_PROTO_IPV6: u32 = 12;

/// Largest frame_length accepted: GRO and BIG TCP build packets up to 512 KiB.
const MAX_FRAME: u32 = 512 << 10;

#[derive(Clone, Debug, Default)]
pub struct FlowSample {
    /// type<<32 | index, compact and expanded normalised.
    pub source_id: u64,
    pub seq: u32,
    pub rate: u32,
    pub pool: u32,
    pub drops: u32,
    pub record: Record,
    /// A packet header was found and parsed.
    pub decoded: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Datagram {
    pub agent: Option<IpAddr>,
    pub sub_agent: u32,
    pub seq: u32,
    pub uptime: u32,
    pub flows: Vec<FlowSample>,
    pub counters: Vec<IfCounters>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DecodeError {
    Version,
    Other(String),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            DecodeError::Version => write!(f, "sflow: not version 5"),
            DecodeError::Other(s) => write!(f, "{s}"),
        }
    }
}

fn other(s: impl Into<String>) -> DecodeError {
    DecodeError::Other(s.into())
}

/// Parse one UDP payload. On an error after the header, the datagram decoded
/// so far comes back with it (Go returns both).
pub fn decode(b: &[u8], now: SystemTime) -> (Option<Datagram>, Option<DecodeError>) {
    let mut r = Reader::new(b);
    if r.u32() != 5 {
        return (None, Some(DecodeError::Version));
    }
    let mut d = Datagram::default();
    match r.u32() {
        1 => d.agent = r.ipv4(),
        2 => d.agent = r.ipv6(),
        _ => return (None, Some(other("sflow: bad agent address type"))),
    }
    d.sub_agent = r.u32();
    d.seq = r.u32();
    d.uptime = r.u32();
    let n = r.u32();
    if r.err() {
        return (None, Some(other("wire: short buffer")));
    }
    if n > 4096 {
        return (None, Some(other(format!("sflow: implausible sample count {n}"))));
    }
    for i in 0..n {
        let format = r.u32();
        let length = r.u32();
        let body = r.bytes(length as usize);
        let Some(body) = body else {
            return (Some(d), Some(other(format!("sflow: sample {i} truncated"))));
        };
        if r.err() {
            return (Some(d), Some(other(format!("sflow: sample {i} truncated"))));
        }
        if format >> 12 != 0 {
            continue;
        }
        let res = match format & 0xFFF {
            FMT_FLOW_SAMPLE => d.flow_sample(body, false, now),
            FMT_FLOW_SAMPLE_EXP => d.flow_sample(body, true, now),
            FMT_COUNTER_SAMPLE => d.counter_sample(body, false, now),
            FMT_COUNTER_SAMPLE_EXP => d.counter_sample(body, true, now),
            _ => Ok(()),
        };
        if let Err(e) = res {
            return (Some(d), Some(e));
        }
    }
    (Some(d), None)
}

/// A flow sample interface field: only format 0 is an ifIndex (1 is a
/// discard reason, 2 a count of interfaces), anything else is "unknown".
fn if_value(format: u32, value: u32) -> u32 {
    if format != 0 {
        0
    } else {
        value
    }
}

impl Datagram {
    fn flow_sample(&mut self, b: &[u8], expanded: bool, now: SystemTime) -> Result<(), DecodeError> {
        let mut r = Reader::new(b);
        let mut s = FlowSample { seq: r.u32(), ..Default::default() };
        if expanded {
            let typ = r.u32();
            let idx = r.u32();
            s.source_id = (typ as u64) << 32 | idx as u64;
        } else {
            let v = r.u32();
            s.source_id = ((v >> 24) as u64) << 32 | (v & 0xFFFFFF) as u64;
        }
        s.rate = r.u32();
        s.pool = r.u32();
        s.drops = r.u32();
        let (inp, out);
        if expanded {
            let (f, v) = (r.u32(), r.u32());
            inp = if_value(f, v);
            let (f, v) = (r.u32(), r.u32());
            out = if_value(f, v);
        } else {
            let w = r.u32();
            inp = if_value(w >> 30, w & 0x3FFFFFFF);
            let w = r.u32();
            out = if_value(w >> 30, w & 0x3FFFFFFF);
        }
        let nrec = r.u32();
        if r.err() {
            return Err(other("sflow: flow sample truncated"));
        }
        let rec = &mut s.record;
        rec.start = now;
        rec.end = now;
        rec.in_if = inp;
        rec.out_if = out;
        rec.packets = 1;
        rec.sampling = s.rate;
        rec.sampling_known = s.rate > 0;
        rec.mult = s.rate as f64;
        rec.exporter = self.agent;
        rec.domain = self.sub_agent;
        rec.source = Source::SFlow;
        rec.observation = s.source_id;
        rec.direction = 255;
        let mut i = 0;
        while i < nrec && !r.err() {
            i += 1;
            let format = r.u32();
            let length = r.u32();
            let body = match r.bytes(length as usize) {
                Some(b) if !r.err() => b,
                _ => return Err(other("sflow: flow record truncated")),
            };
            if format >> 12 != 0 {
                continue;
            }
            match format & 0xFFF {
                REC_RAW_HEADER => {
                    if raw_header(body, rec) {
                        s.decoded = true;
                    }
                }
                REC_IPV4_DATA | REC_IPV6_DATA => {
                    if !s.decoded && ip_data(body, format & 0xFFF == REC_IPV6_DATA, rec) {
                        s.decoded = true;
                    }
                }
                REC_EXT_SWITCH => {
                    let mut er = Reader::new(body);
                    let src_vlan = er.u32();
                    if !er.err() && rec.vlan == 0 {
                        rec.vlan = (src_vlan & 0x0FFF) as u16;
                    }
                }
                _ => {}
            }
        }
        self.flows.push(s);
        Ok(())
    }

    fn counter_sample(&mut self, b: &[u8], expanded: bool, now: SystemTime) -> Result<(), DecodeError> {
        let mut r = Reader::new(b);
        r.u32();
        r.u32();
        if expanded {
            r.u32();
        }
        let n = r.u32();
        if r.err() {
            return Err(other("sflow: counter sample truncated"));
        }
        let mut i = 0;
        while i < n && !r.err() {
            i += 1;
            let format = r.u32();
            let length = r.u32();
            let body = match r.bytes(length as usize) {
                Some(b) if !r.err() => b,
                _ => return Err(other("sflow: counter record truncated")),
            };
            if format == CTR_GENERIC_INTERFACE {
                let mut c = Reader::new(body);
                let if_index = c.u32();
                c.u32();
                let speed = c.u64();
                c.u32();
                c.u32();
                let in_oct = c.u64();
                let (iu, im, ib) = (c.u32(), c.u32(), c.u32());
                c.u32();
                c.u32();
                c.u32();
                let out_oct = c.u64();
                let (ou, om, ob) = (c.u32(), c.u32(), c.u32());
                c.u32();
                c.u32();
                c.u32();
                if c.err() {
                    return Err(other("sflow: generic interface counters truncated"));
                }
                self.counters.push(IfCounters {
                    time: now,
                    exporter: self.agent,
                    if_index,
                    speed,
                    in_octets: in_oct,
                    out_octets: out_oct,
                    in_pkts: iu as u64 + im as u64 + ib as u64,
                    out_pkts: ou as u64 + om as u64 + ob as u64,
                });
            }
        }
        Ok(())
    }
}

fn raw_header(b: &[u8], rec: &mut Record) -> bool {
    let mut r = Reader::new(b);
    let proto = r.u32();
    let frame_len = r.u32();
    if frame_len > MAX_FRAME {
        return false;
    }
    let _stripped = r.u32();
    let hlen = r.u32();
    let hdr = match r.bytes(hlen as usize) {
        Some(h) if !r.err() => h,
        _ => return false,
    };
    let ok = match proto {
        HEADER_PROTO_ETHERNET => {
            let ok = packet::ethernet(hdr, rec);
            rec.l2 = true;
            ok
        }
        HEADER_PROTO_IPV4 => packet::ipv4(hdr, rec),
        HEADER_PROTO_IPV6 => packet::ipv6(hdr, rec),
        _ => false,
    };
    rec.bytes = frame_len as u64;
    ok
}

fn ip_data(b: &[u8], v6: bool, rec: &mut Record) -> bool {
    let mut r = Reader::new(b);
    let length = r.u32();
    let proto = r.u32();
    let (src, dst) = if v6 { (r.ipv6(), r.ipv6()) } else { (r.ipv4(), r.ipv4()) };
    let sp = r.u32();
    let dp = r.u32();
    let flags = r.u32();
    let tos = r.u32();
    if r.err() {
        return false;
    }
    rec.bytes = length as u64;
    rec.proto = proto as u8;
    rec.src = src;
    rec.dst = dst;
    rec.src_port = sp as u16;
    rec.dst_port = dp as u16;
    rec.tcp_flags = flags as u8;
    rec.tos = tos as u8;
    packet::encap_from_tuple(rec);
    true
}
