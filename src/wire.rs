//! Bounds-checked big-endian reader for protocol decoding. After the first
//! short read every further read returns zero and `err()` is true.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub struct Reader<'a> {
    b: &'a [u8],
    err: bool,
}

impl<'a> Reader<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Reader { b, err: false }
    }
    pub fn err(&self) -> bool {
        self.err
    }
    pub fn len(&self) -> usize {
        self.b.len()
    }
    pub fn rest(&self) -> &'a [u8] {
        self.b
    }
    fn need(&mut self, n: usize) -> bool {
        if self.err {
            return false;
        }
        if self.b.len() < n {
            self.err = true;
            self.b = &[];
            return false;
        }
        true
    }
    pub fn u8(&mut self) -> u8 {
        if !self.need(1) {
            return 0;
        }
        let v = self.b[0];
        self.b = &self.b[1..];
        v
    }
    pub fn u16(&mut self) -> u16 {
        if !self.need(2) {
            return 0;
        }
        let v = u16::from_be_bytes([self.b[0], self.b[1]]);
        self.b = &self.b[2..];
        v
    }
    pub fn u32(&mut self) -> u32 {
        if !self.need(4) {
            return 0;
        }
        let v = u32::from_be_bytes(self.b[..4].try_into().unwrap());
        self.b = &self.b[4..];
        v
    }
    pub fn u64(&mut self) -> u64 {
        if !self.need(8) {
            return 0;
        }
        let v = u64::from_be_bytes(self.b[..8].try_into().unwrap());
        self.b = &self.b[8..];
        v
    }
    /// The next n bytes without copying; None when short.
    pub fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        if !self.need(n) {
            return None;
        }
        let v = &self.b[..n];
        self.b = &self.b[n..];
        Some(v)
    }
    pub fn skip(&mut self, n: usize) {
        let _ = self.bytes(n);
    }
    pub fn ipv4(&mut self) -> Option<IpAddr> {
        self.bytes(4).map(|b| IpAddr::V4(Ipv4Addr::new(b[0], b[1], b[2], b[3])))
    }
    pub fn ipv6(&mut self) -> Option<IpAddr> {
        self.bytes(16).map(|b| {
            let a: [u8; 16] = b.try_into().unwrap();
            IpAddr::V6(Ipv6Addr::from(a))
        })
    }
}

/// Unsigned big-endian integer of 1..8 bytes (longer input keeps the last 8).
pub fn uint(b: &[u8]) -> u64 {
    let b = if b.len() > 8 { &b[b.len() - 8..] } else { b };
    b.iter().fold(0u64, |v, &c| v << 8 | c as u64)
}
