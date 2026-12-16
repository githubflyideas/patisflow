//! Internal ranges, service names and which side of a flow is the client.

use crate::flow::Record;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::OnceLock;

fn in_v4(a: [u8; 4], net: [u8; 4], bits: u32) -> bool {
    let a = u32::from_be_bytes(a);
    let n = u32::from_be_bytes(net);
    let m = if bits == 0 { 0 } else { u32::MAX << (32 - bits) };
    a & m == n & m
}

fn in_v6(a: [u8; 16], net: [u8; 16], bits: u32) -> bool {
    let a = u128::from_be_bytes(a);
    let n = u128::from_be_bytes(net);
    let m = if bits == 0 { 0 } else { u128::MAX << (128 - bits) };
    a & m == n & m
}

pub fn internal(a: IpAddr) -> bool {
    match crate::blocklist::unmap(a) {
        IpAddr::V4(v) => {
            let o = v.octets();
            in_v4(o, [10, 0, 0, 0], 8) || in_v4(o, [172, 16, 0, 0], 12) || in_v4(o, [192, 168, 0, 0], 16) || in_v4(o, [100, 64, 0, 0], 10) || in_v4(o, [127, 0, 0, 0], 8) || in_v4(o, [169, 254, 0, 0], 16)
        }
        IpAddr::V6(v) => {
            let o = v.octets();
            let mut fc = [0u8; 16];
            fc[0] = 0xfc;
            let mut fe = [0u8; 16];
            fe[0] = 0xfe;
            fe[1] = 0x80;
            in_v6(o, fc, 7) || in_v6(o, fe, 10) || v == std::net::Ipv6Addr::LOCALHOST
        }
    }
}

fn services() -> &'static HashMap<(u8, u16), &'static str> {
    static S: OnceLock<HashMap<(u8, u16), &'static str>> = OnceLock::new();
    S.get_or_init(|| {
        let tcp: &[(u16, &str)] = &[
            (20, "FTP-data"), (21, "FTP"), (22, "SSH"), (23, "Telnet"), (25, "SMTP"), (53, "DNS"), (80, "HTTP"), (88, "Kerberos"),
            (110, "POP3"), (111, "RPC"), (135, "MS-RPC"), (139, "NetBIOS"), (143, "IMAP"), (179, "BGP"), (389, "LDAP"),
            (443, "HTTPS"), (445, "SMB"), (465, "SMTPS"), (514, "Syslog"), (548, "AFP"), (587, "SMTP-submission"), (636, "LDAPS"),
            (873, "rsync"), (993, "IMAPS"), (995, "POP3S"), (1080, "SOCKS"), (1194, "OpenVPN"), (1433, "MS-SQL"), (1521, "Oracle"),
            (1723, "PPTP"), (1883, "MQTT"), (2049, "NFS"), (2375, "Docker"), (2376, "Docker"), (3128, "HTTP-proxy"),
            (3260, "iSCSI"), (3306, "MySQL"), (3389, "RDP"), (5060, "SIP"), (5061, "SIP-TLS"), (5222, "XMPP"), (5432, "PostgreSQL"),
            (5671, "AMQPS"), (5672, "AMQP"), (5900, "VNC"), (5985, "WinRM"), (5986, "WinRM"), (6379, "Redis"), (6443, "Kubernetes"),
            (8080, "HTTP-alt"), (8443, "HTTPS-alt"), (8883, "MQTTS"), (9000, "HTTP-alt"), (9092, "Kafka"), (9100, "Printer"),
            (9200, "Elasticsearch"), (11211, "Memcached"), (27017, "MongoDB"),
        ];
        let udp: &[(u16, &str)] = &[
            (53, "DNS"), (67, "DHCP"), (68, "DHCP"), (69, "TFTP"), (123, "NTP"), (137, "NetBIOS"), (138, "NetBIOS"), (161, "SNMP"),
            (162, "SNMP-trap"), (443, "QUIC"), (500, "IPsec"), (514, "Syslog"), (520, "RIP"), (1194, "OpenVPN"), (1812, "RADIUS"),
            (1813, "RADIUS"), (1900, "SSDP"), (2055, "NetFlow"), (3478, "STUN"), (3479, "STUN"), (4500, "IPsec-NAT"),
            (4739, "IPFIX"), (4789, "VXLAN"), (5060, "SIP"), (5353, "mDNS"), (6081, "GENEVE"), (6343, "sFlow"), (8801, "Zoom"),
            (3480, "Teams"), (51820, "WireGuard"),
        ];
        let mut m = HashMap::new();
        for &(p, n) in tcp {
            m.insert((6, p), n);
        }
        for &(p, n) in udp {
            m.insert((17, p), n);
        }
        m
    })
}

pub fn proto_name(p: u8) -> String {
    match p {
        1 => "ICMP", 2 => "IGMP", 4 => "IPIP", 6 => "TCP", 17 => "UDP", 41 => "IPv6", 47 => "GRE", 50 => "ESP", 51 => "AH", 58 => "ICMPv6", 89 => "OSPF", 103 => "PIM", 112 => "VRRP", 132 => "SCTP",
        _ => return p.to_string(),
    }
    .to_string()
}

fn known(proto: u8, port: u16) -> bool {
    services().contains_key(&(proto, port))
}

/// True when the source is the client.
pub fn role(r: &Record) -> bool {
    match r.proto {
        6 => {
            if r.opener != 0 {
                return r.opener > 0;
            }
            if r.packets == 1 && r.tcp_flags & 0x12 == 0x02 {
                return true;
            }
            if r.packets == 1 && r.tcp_flags & 0x12 == 0x12 {
                return false;
            }
        }
        17 | 132 => {}
        _ => return true,
    }
    let (sk, dk) = (known(r.proto, r.src_port), known(r.proto, r.dst_port));
    if dk && !sk {
        return true;
    }
    if sk && !dk {
        return false;
    }
    if r.dst_port == r.src_port {
        return true;
    }
    r.dst_port < r.src_port
}

/// The service of a flow given its server port.
pub fn app(proto: u8, port: u16) -> String {
    if proto != 6 && proto != 17 && proto != 132 {
        return proto_name(proto);
    }
    if let Some(n) = services().get(&(proto, port)) {
        return n.to_string();
    }
    format!("{}/{}", proto_name(proto), port)
}
