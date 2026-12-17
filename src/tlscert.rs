//! The web UI's certificate: the pair given with -tls-cert and -tls-key.

use std::sync::Arc;

#[derive(Clone, Debug, Default)]
pub struct Info {
    pub self_signed: bool,
    pub names: Vec<String>,
    pub not_after_unix: i64,
    pub fingerprint: String,
    pub cert_path: String,
}

pub struct Pair {
    pub certs: Vec<rustls::pki_types::CertificateDer<'static>>,
    pub key: rustls::pki_types::PrivateKeyDer<'static>,
}

fn read(path: &str) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| crate::goerr::path_err("open", path, &e))
}

/// tls.LoadX509KeyPair, with its error wording where it matters.
pub fn load_pair(cert: &str, key: &str) -> Result<Pair, String> {
    let cb = read(cert)?;
    let kb = read(key)?;
    let mut certs = Vec::new();
    let mut saw_other = false;
    for item in rustls_pemfile::read_all(&mut &cb[..]) {
        match item {
            Ok(rustls_pemfile::Item::X509Certificate(c)) => certs.push(c),
            Ok(_) => saw_other = true,
            Err(_) => break,
        }
    }
    if certs.is_empty() {
        if saw_other {
            return Err("tls: failed to find certificate PEM data in certificate input, but did find a private key; PEM inputs may have been switched".into());
        }
        return Err("tls: failed to find any PEM data in certificate input".into());
    }
    let mut keyder = None;
    let mut saw_cert = false;
    for item in rustls_pemfile::read_all(&mut &kb[..]) {
        match item {
            Ok(rustls_pemfile::Item::Pkcs1Key(k)) => {
                keyder = Some(rustls::pki_types::PrivateKeyDer::Pkcs1(k));
                break;
            }
            Ok(rustls_pemfile::Item::Pkcs8Key(k)) => {
                keyder = Some(rustls::pki_types::PrivateKeyDer::Pkcs8(k));
                break;
            }
            Ok(rustls_pemfile::Item::Sec1Key(k)) => {
                keyder = Some(rustls::pki_types::PrivateKeyDer::Sec1(k));
                break;
            }
            Ok(rustls_pemfile::Item::X509Certificate(_)) => saw_cert = true,
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let Some(key) = keyder else {
        if saw_cert {
            return Err("tls: found a certificate rather than a key in the PEM for the private key".into());
        }
        return Err("tls: failed to find any PEM data in key input".into());
    };
    let provider = rustls::crypto::ring::default_provider();
    let signing = provider.key_provider.load_private_key(key.clone_key()).map_err(|_| "tls: failed to parse private key".to_string())?;
    if x509_parser::parse_x509_certificate(&certs[0]).is_err() {
        return Err("x509: malformed certificate".into());
    }
    let ck = rustls::sign::CertifiedKey::new(certs.clone(), signing);
    match ck.keys_match() {
        Ok(()) => {}
        Err(rustls::Error::InconsistentKeys(rustls::InconsistentKeys::KeyMismatch)) => return Err("tls: private key does not match public key".into()),
        Err(_) => {}
    }
    Ok(Pair { certs, key })
}

pub fn describe(p: &Pair, self_signed: bool, path: &str) -> Info {
    let mut info = Info { self_signed, cert_path: path.to_string(), ..Default::default() };
    let der = &p.certs[0];
    if let Ok((_, c)) = x509_parser::parse_x509_certificate(der) {
        info.not_after_unix = c.validity().not_after.timestamp();
        let mut dns = Vec::new();
        let mut ips = Vec::new();
        if let Ok(Some(san)) = c.subject_alternative_name() {
            for n in &san.value.general_names {
                match n {
                    x509_parser::extensions::GeneralName::DNSName(d) => dns.push(d.to_string()),
                    x509_parser::extensions::GeneralName::IPAddress(b) => {
                        if b.len() == 4 {
                            ips.push(std::net::Ipv4Addr::new(b[0], b[1], b[2], b[3]).to_string());
                        } else if b.len() == 16 {
                            let mut a = [0u8; 16];
                            a.copy_from_slice(b);
                            let v6 = std::net::Ipv6Addr::from(a);
                            // net.IP.String prints a v4-mapped address as IPv4
                            match v6.to_ipv4_mapped() {
                                Some(v4) => ips.push(v4.to_string()),
                                None => ips.push(v6.to_string()),
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        info.names = dns;
        info.names.extend(ips);
    }
    use sha2::Digest;
    let sum = sha2::Sha256::digest(der.as_ref());
    info.fingerprint = sum.iter().map(|b| format!("{:02X}", b)).collect::<Vec<_>>().join(":");
    info
}

/// The server configuration for a pair: TLS 1.2 and later.
pub fn config(p: &Pair) -> Result<Arc<rustls::ServerConfig>, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let c = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|e| format!("tls: {}", e))?
        .with_no_client_auth()
        .with_single_cert(p.certs.clone(), p.key.clone_key())
        .map_err(|e| format!("tls: {}", e))?;
    let mut c = c;
    Ok(Arc::new(c))
}

pub fn load(cert: &str, key: &str) -> Result<(Arc<rustls::ServerConfig>, Info), String> {
    if cert.is_empty() != key.is_empty() {
        return Err("tls: give both a certificate and a key, or neither".into());
    }
    let p = load_pair(cert, key).map_err(|e| if e.starts_with("tls: ") { e } else { format!("tls: {}", e) })?;
    let conf = config(&p)?;
    Ok((conf, describe(&p, false, cert)))
}
