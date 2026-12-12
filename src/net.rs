//! Downloads over several network adapters at once.
//!
//! librqbit cannot bind a peer connection to an adapter on Windows, but it can send every outgoing
//! peer connection through a SOCKS5 proxy. This module is that proxy, inside the app, on 127.0.0.1.
//! For each connection it picks one of the adapters the user ticked and binds the outgoing socket
//! to that adapter's IPv4 address before it connects, which makes Windows send it out through that
//! adapter. Nothing in the Windows network configuration is changed.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream},
};

/// One network adapter as Windows reports it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Adapter {
    pub name: String,
    /// "Ethernet", "Wi-Fi", "Mobile" or "Other".
    pub kind: &'static str,
    pub ip: Option<Ipv4Addr>,
    /// The link is up (cable in, Wi-Fi connected).
    pub up: bool,
    /// Has a default gateway, so it can reach the internet side.
    pub gateway: bool,
}

/// Adapters with an IPv4 address, loopback left out. Read-only query (GetAdaptersAddresses).
pub fn adapters() -> Vec<Adapter> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH};
    use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
    let flags = GAA_FLAG_INCLUDE_GATEWAYS | GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 32 * 1024;
    let mut buf: Vec<u64> = Vec::new();
    let mut out = Vec::new();
    for _ in 0..4 {
        buf.resize(size as usize / 8 + 1, 0);
        // SAFETY: the buffer is at least `size` bytes and aligned for the structure.
        let rc = unsafe { GetAdaptersAddresses(AF_INET as u32, flags, std::ptr::null(), buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH, &mut size) };
        if rc == 111 {
            continue; // ERROR_BUFFER_OVERFLOW: `size` now holds what is needed
        }
        if rc != 0 {
            return out;
        }
        let mut p = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        // SAFETY: Windows filled a linked list inside `buf`; every pointer in it points into `buf`.
        unsafe {
            while !p.is_null() {
                let a = &*p;
                p = a.Next;
                if a.IfType == 24 {
                    continue; // loopback
                }
                let mut ip = None;
                let mut u = a.FirstUnicastAddress;
                while !u.is_null() {
                    let sa = (*u).Address.lpSockaddr;
                    if !sa.is_null() && (*sa).sa_family == AF_INET {
                        let v4 = Ipv4Addr::from((*(sa as *const SOCKADDR_IN)).sin_addr.S_un.S_addr.to_ne_bytes());
                        if !v4.is_loopback() && !v4.is_link_local() && ip.is_none() {
                            ip = Some(v4);
                        }
                    }
                    u = (*u).Next;
                }
                let mut name = String::new();
                if !a.FriendlyName.is_null() {
                    let mut n = 0;
                    while *a.FriendlyName.add(n) != 0 {
                        n += 1;
                    }
                    name = String::from_utf16_lossy(std::slice::from_raw_parts(a.FriendlyName, n));
                }
                let kind = match a.IfType {
                    6 => "Ethernet",
                    71 => "Wi-Fi",
                    243 | 244 => "Mobile",
                    _ => "Other",
                };
                if ip.is_some() {
                    out.push(Adapter { name, kind, ip, up: a.OperStatus == 1, gateway: !a.FirstGatewayAddress.is_null() });
                }
            }
        }
        break;
    }
    out
}

/// Live numbers of one adapter, shared between the proxy and the backend.
#[derive(Default, Debug)]
pub struct Counters {
    pub down: AtomicU64,
    pub up: AtomicU64,
    pub active: AtomicUsize,
    pub failed: AtomicU64,
    /// Set when the adapter is taken out of use: its connections close.
    pub stop: AtomicBool,
}

/// An adapter the proxy may use.
#[derive(Clone, Debug)]
pub struct Link {
    pub ip: Ipv4Addr,
    /// Measured download rate in bytes per second.
    pub rate: f64,
    pub c: Arc<Counters>,
}

/// Which adapter gets the next connection: the one with the fewest open connections for its
/// measured speed. An adapter with no measurement yet counts as 50 kB/s, so it gets tried.
/// Input per adapter: (download rate in bytes per second, open connections).
pub fn pick(links: &[(f64, usize)]) -> Option<usize> {
    let score = |(rate, active): &(f64, usize)| (*active as f64 + 1.0) / rate.max(50_000.0);
    (0..links.len()).min_by(|a, b| score(&links[*a]).total_cmp(&score(&links[*b])))
}

/// A metered adapter is dropped once it has moved its daily allowance. 0 GB means no allowance set.
pub fn cap_reached(metered: bool, cap_gb: f64, used: u64) -> bool {
    metered && cap_gb > 0.0 && used as f64 >= cap_gb * 1e9
}

#[derive(Default)]
pub struct Shared {
    pub links: Mutex<Vec<Link>>,
    /// The user ticked at least one adapter. When none of them is usable, connections are refused
    /// rather than sent over the default route, so a capped adapter is never used by accident.
    pub strict: AtomicBool,
    /// Connections that went out without a chosen adapter (nothing ticked).
    pub direct: Arc<Counters>,
}

pub struct Proxy {
    pub port: u16,
    pub shared: Arc<Shared>,
}

/// Starts the proxy on a free port of 127.0.0.1. It accepts connections from this computer only.
pub async fn start() -> std::io::Result<Proxy> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let port = listener.local_addr()?.port();
    let shared = Arc::new(Shared::default());
    let s = shared.clone();
    tokio::spawn(async move {
        loop {
            let Ok((client, _)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            };
            let s = s.clone();
            tokio::spawn(async move {
                let _ = serve(client, s).await;
            });
        }
    });
    Ok(Proxy { port, shared })
}

fn bad(text: &str) -> std::io::Error {
    std::io::Error::other(text.to_string())
}

/// One SOCKS5 client: no authentication, CONNECT only.
async fn serve(mut client: TcpStream, shared: Arc<Shared>) -> std::io::Result<()> {
    let _ = client.set_nodelay(true);
    let mut head = [0u8; 2];
    client.read_exact(&mut head).await?;
    if head[0] != 5 {
        return Err(bad("not SOCKS5"));
    }
    let mut methods = vec![0u8; head[1] as usize];
    client.read_exact(&mut methods).await?;
    client.write_all(&[5, 0]).await?;
    let mut req = [0u8; 4];
    client.read_exact(&mut req).await?;
    let target: Option<SocketAddr> = match req[3] {
        1 => {
            let mut b = [0u8; 6];
            client.read_exact(&mut b).await?;
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(b[0], b[1], b[2], b[3])), u16::from_be_bytes([b[4], b[5]])))
        }
        3 => {
            let mut len = [0u8; 1];
            client.read_exact(&mut len).await?;
            let mut b = vec![0u8; len[0] as usize + 2];
            client.read_exact(&mut b).await?;
            let port = u16::from_be_bytes([b[b.len() - 2], b[b.len() - 1]]);
            let host = String::from_utf8_lossy(&b[..b.len() - 2]).into_owned();
            let found: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port)).await.map(|i| i.collect()).unwrap_or_default();
            found.iter().find(|a| a.is_ipv4()).or(found.first()).copied()
        }
        4 => {
            let mut b = [0u8; 18];
            client.read_exact(&mut b).await?;
            let mut ip = [0u8; 16];
            ip.copy_from_slice(&b[..16]);
            Some(SocketAddr::new(IpAddr::from(ip), u16::from_be_bytes([b[16], b[17]])))
        }
        _ => None,
    };
    let out = match (req[1], target) {
        (1, Some(addr)) => connect(addr, &shared).await,
        _ => Err(bad("unsupported request")),
    };
    match out {
        Ok((remote, counters)) => {
            client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
            let r = relay(client, remote, &counters).await;
            counters.active.fetch_sub(1, Ordering::Relaxed);
            r
        }
        Err(e) => {
            // 5 = connection refused: the peer is skipped
            let _ = client.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await;
            Err(e)
        }
    }
}

/// Opens the outgoing connection, bound to the chosen adapter. The adapter's open-connection
/// count is raised here and lowered by the caller when the connection ends.
async fn connect(addr: SocketAddr, shared: &Shared) -> std::io::Result<(TcpStream, Arc<Counters>)> {
    let strict = shared.strict.load(Ordering::Relaxed);
    let choice = {
        let links = shared.links.lock().unwrap();
        let stats: Vec<(f64, usize)> = links.iter().map(|l| (l.rate, l.c.active.load(Ordering::Relaxed))).collect();
        pick(&stats).map(|i| (links[i].ip, links[i].c.clone()))
    };
    let (socket, counters) = match (choice, addr) {
        (Some((ip, c)), SocketAddr::V4(_)) => {
            let s = TcpSocket::new_v4()?;
            s.bind(SocketAddr::new(IpAddr::V4(ip), 0))?;
            (s, c)
        }
        // an IPv6 peer cannot be tied to one of the chosen IPv4 addresses
        (Some(_), SocketAddr::V6(_)) => return Err(bad("IPv6 peer skipped while adapters are chosen")),
        (None, _) if strict => return Err(bad("no chosen adapter is usable")),
        (None, SocketAddr::V4(_)) => (TcpSocket::new_v4()?, shared.direct.clone()),
        (None, SocketAddr::V6(_)) => (TcpSocket::new_v6()?, shared.direct.clone()),
    };
    counters.active.fetch_add(1, Ordering::Relaxed);
    match tokio::time::timeout(Duration::from_secs(10), socket.connect(addr)).await {
        Ok(Ok(stream)) => {
            let _ = stream.set_nodelay(true);
            Ok((stream, counters))
        }
        other => {
            counters.active.fetch_sub(1, Ordering::Relaxed);
            counters.failed.fetch_add(1, Ordering::Relaxed);
            Err(other.err().map(|_| bad("timed out")).unwrap_or_else(|| bad("connect failed")))
        }
    }
}

/// Copies both directions and counts the bytes. Ends when either side closes or the adapter is dropped.
async fn relay(mut client: TcpStream, mut remote: TcpStream, c: &Counters) -> std::io::Result<()> {
    let (mut cr, mut cw) = client.split();
    let (mut rr, mut rw) = remote.split();
    let up = async {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            let n = cr.read(&mut buf).await?;
            if n == 0 || c.stop.load(Ordering::Relaxed) {
                return Err::<(), _>(bad("closed"));
            }
            rw.write_all(&buf[..n]).await?;
            c.up.fetch_add(n as u64, Ordering::Relaxed);
        }
    };
    let down = async {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = rr.read(&mut buf).await?;
            if n == 0 || c.stop.load(Ordering::Relaxed) {
                return Err::<(), _>(bad("closed"));
            }
            cw.write_all(&buf[..n]).await?;
            c.down.fetch_add(n as u64, Ordering::Relaxed);
        }
    };
    tokio::try_join!(up, down).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_follows_speed_and_load() {
        assert_eq!(pick(&[]), None);
        // nothing measured: the adapter with fewer connections
        assert_eq!(pick(&[(0.0, 3), (0.0, 1)]), Some(1));
        // a 4 MB/s adapter with 10 connections is still a better place than a 200 kB/s one with 2
        assert_eq!(pick(&[(4e6, 10), (2e5, 2)]), Some(0));
        // connections spread in proportion to speed
        let mut load = [(3e6, 0usize), (1e6, 0usize)];
        for _ in 0..40 {
            let i = pick(&load).unwrap();
            load[i].1 += 1;
        }
        assert_eq!((load[0].1, load[1].1), (30, 10));
    }

    #[test]
    fn daily_allowance() {
        assert!(!cap_reached(false, 1.0, 5_000_000_000));
        assert!(!cap_reached(true, 0.0, 5_000_000_000));
        assert!(!cap_reached(true, 2.0, 1_999_999_999));
        assert!(cap_reached(true, 2.0, 2_000_000_000));
    }

    /// Every adapter with an address: a connection through the proxy arrives at a local listener
    /// from that adapter's address, and the bytes are counted on it.
    #[tokio::test]
    async fn proxy_binds_to_the_chosen_adapter() {
        let list = adapters();
        let proxy = start().await.unwrap();
        for a in list.iter().filter(|a| a.up) {
            let ip = a.ip.unwrap();
            let Ok(listener) = TcpListener::bind((ip, 0)).await else { continue };
            let target = listener.local_addr().unwrap();
            let c = Arc::new(Counters::default());
            *proxy.shared.links.lock().unwrap() = vec![Link { ip, rate: 0.0, c: c.clone() }];
            proxy.shared.strict.store(true, Ordering::Relaxed);
            let server = tokio::spawn(async move {
                let (mut s, from) = listener.accept().await.unwrap();
                s.write_all(b"hello").await.unwrap();
                from
            });
            let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, proxy.port)).await.unwrap();
            let SocketAddr::V4(t) = target else { unreachable!() };
            let mut req = vec![5, 1, 0, 5, 1, 0, 1];
            req.extend_from_slice(&t.ip().octets());
            req.extend_from_slice(&t.port().to_be_bytes());
            s.write_all(&req).await.unwrap();
            let mut reply = [0u8; 12];
            s.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply[..4], &[5, 0, 5, 0], "{}", a.name);
            let mut hello = [0u8; 5];
            s.read_exact(&mut hello).await.unwrap();
            assert_eq!(&hello, b"hello");
            assert_eq!(server.await.unwrap().ip(), IpAddr::V4(ip), "{}", a.name);
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(c.down.load(Ordering::Relaxed), 5);
        }
        // nothing usable while adapters are chosen: refused, never the default route
        proxy.shared.links.lock().unwrap().clear();
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, proxy.port)).await.unwrap();
        s.write_all(&[5, 1, 0, 5, 1, 0, 1, 127, 0, 0, 1, 0, 9]).await.unwrap();
        let mut reply = [0u8; 4];
        s.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [5, 0, 5, 5]);
    }
}
