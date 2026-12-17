//! Reverse DNS for the address lists in the UI: cached, rate limited and
//! bounded in concurrency, through /etc/hosts and the resolv.conf servers.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

struct State {
    cache: HashMap<String, (String, Instant)>,
    inflight: HashMap<String, Arc<(Mutex<bool>, Condvar)>>,
    tokens: f64,
    last: Instant,
    running: usize,
}

pub struct Resolver {
    ttl: Duration,
    rate: f64,
    max_conc: usize,
    st: Mutex<State>,
    pub queries: AtomicU64,
    pub hits: AtomicU64,
    pub skipped: AtomicU64,
}

/// The name for ip within Go's 3-second lookup budget.
fn reverse(ip: IpAddr) -> Option<String> {
    crate::dnsptr::reverse(ip, Duration::from_secs(3))
}

impl Resolver {
    pub fn new(per_second: f64, max_conc: usize, ttl: Duration) -> Arc<Resolver> {
        Arc::new(Resolver {
            ttl,
            rate: per_second,
            max_conc,
            st: Mutex::new(State { cache: HashMap::new(), inflight: HashMap::new(), tokens: per_second, last: Instant::now(), running: 0 }),
            queries: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
        })
    }

    pub fn upstream(&self) -> String {
        "system".into()
    }

    fn take(&self, st: &mut State, now: Instant) -> bool {
        st.tokens += now.duration_since(st.last).as_secs_f64() * self.rate;
        if st.tokens > self.rate {
            st.tokens = self.rate;
        }
        st.last = now;
        if st.tokens < 1.0 || st.running >= self.max_conc {
            return false;
        }
        st.tokens -= 1.0;
        true
    }

    pub fn lookup(self: &Arc<Self>, ips: &[String], wait: Duration) -> HashMap<String, String> {
        let mut out = HashMap::new();
        let mut waits = Vec::new();
        let now = Instant::now();
        {
            let mut st = self.st.lock().unwrap();
            for ip in ips {
                let Some(a) = crate::netaddr::parse_addr(ip) else { continue };
                if let Some((name, exp)) = st.cache.get(ip) {
                    if now < *exp {
                        self.hits.fetch_add(1, Ordering::Relaxed);
                        if !name.is_empty() {
                            out.insert(ip.clone(), name.clone());
                        }
                        continue;
                    }
                }
                if let Some(ch) = st.inflight.get(ip) {
                    waits.push(ch.clone());
                    continue;
                }
                if !self.take(&mut st, now) {
                    self.skipped.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let ch = Arc::new((Mutex::new(false), Condvar::new()));
                st.inflight.insert(ip.clone(), ch.clone());
                st.running += 1;
                self.queries.fetch_add(1, Ordering::Relaxed);
                waits.push(ch.clone());
                let me = self.clone();
                let ip2 = ip.clone();
                std::thread::spawn(move || {
                    let name = reverse(a).unwrap_or_default();
                    let mut st = me.st.lock().unwrap();
                    st.cache.insert(ip2.clone(), (name, Instant::now() + me.ttl));
                    st.inflight.remove(&ip2);
                    st.running -= 1;
                    if st.cache.len() > 200000 {
                        let now = Instant::now();
                        st.cache.retain(|_, (_, e)| *e > now);
                    }
                    drop(st);
                    let (m, c) = &*ch;
                    *m.lock().unwrap() = true;
                    c.notify_all();
                });
            }
        }
        let deadline = Instant::now() + wait;
        for ch in waits {
            let (m, c) = &*ch;
            let mut done = m.lock().unwrap();
            while !*done {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                done = c.wait_timeout(done, deadline - now).unwrap().0;
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        let st = self.st.lock().unwrap();
        for ip in ips {
            if let Some((name, _)) = st.cache.get(ip) {
                if !name.is_empty() {
                    out.insert(ip.clone(), name.clone());
                }
            }
        }
        out
    }
}
