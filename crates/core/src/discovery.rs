//! Finds uulan hosts on the LAN by UDP broadcast (port = control port + 2).

use crate::proto::*;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct Found {
    pub addr: Ipv4Addr,
    pub port: u16,
    pub version: u16,
    pub name: String,
    pub displays: Vec<DisplayInfo>,
    /// How this PC reaches the host ("有线" / "Wi-Fi"), when known.
    pub via: &'static str,
    /// How the Mac is attached on this address ("有线" / "Wi-Fi"), when the host reports it.
    pub mac_via: &'static str,
    /// OS_MAC / OS_WINDOWS.
    #[allow(dead_code)]
    pub os: u8,
}

/// This machine's IPv4 addresses with their link kind (1 wired, 2 Wi-Fi, 0 other), for the
/// host's discovery reply.
#[allow(dead_code)]
pub fn local_links() -> Vec<(Ipv4Addr, u8)> {
    local_nets()
        .into_iter()
        .map(|n| (Ipv4Addr::from(n.ip), if n.kind == "有线" { 1 } else if n.kind == "Wi-Fi" { 2 } else { 0 }))
        .collect()
}

/// Local IPv4 networks: (address, prefix mask, link kind).
#[derive(Clone, Copy)]
struct LocalNet {
    ip: u32,
    mask: u32,
    kind: &'static str,
}

/// Labels a host address with the kind of local link that reaches it: the interface on the
/// same subnet, or for a routed address the interface Windows would send through.
fn link_kind(host: Ipv4Addr, nets: &[LocalNet]) -> &'static str {
    let h = u32::from(host);
    if let Some(n) = nets.iter().find(|n| n.ip & n.mask == h & n.mask) {
        return n.kind;
    }
    let local = UdpSocket::bind("0.0.0.0:0")
        .ok()
        .and_then(|s| s.connect(SocketAddrV4::new(host, 9)).ok().and_then(|_| s.local_addr().ok()));
    match local {
        Some(SocketAddr::V4(a)) => nets.iter().find(|n| n.ip == u32::from(*a.ip())).map(|n| n.kind).unwrap_or(""),
        _ => "",
    }
}

fn kind_name(k: u8) -> &'static str {
    match k {
        1 => "有线",
        2 => "Wi-Fi",
        _ => "",
    }
}

/// Broadcast addresses of every up IPv4 interface, plus the limited broadcast.
fn targets() -> Vec<Ipv4Addr> {
    let mut v = vec![Ipv4Addr::BROADCAST, Ipv4Addr::LOCALHOST];
    let nets = local_nets();
    v.extend(nets.iter().map(|n| Ipv4Addr::from(n.ip | !n.mask)));
    if nets.is_empty() {
        // Primary interface, assuming a /24 (good enough for home LANs, e.g. Android if getifaddrs is empty).
        if let Ok(s) = UdpSocket::bind("0.0.0.0:0") {
            if s.connect("192.168.255.255:9").is_ok()
                || s.connect("10.255.255.255:9").is_ok()
                || s.connect("172.31.255.255:9").is_ok()
            {
                if let Ok(SocketAddr::V4(a)) = s.local_addr() {
                    let o = a.ip().octets();
                    v.push(Ipv4Addr::new(o[0], o[1], o[2], 255));
                }
            }
        }
    }
    v.sort();
    v.dedup();
    v
}

static IFACE_KINDS: std::sync::OnceLock<Vec<(String, u8)>> = std::sync::OnceLock::new();

/// Unix: which interfaces are wired (1) or Wi-Fi (2), by BSD name ("en0"). getifaddrs can't
/// tell; the macOS platform layer asks SystemConfiguration once at startup.
pub fn set_interface_kinds(kinds: Vec<(String, u8)>) {
    let _ = IFACE_KINDS.set(kinds);
}

#[cfg(unix)]
fn local_nets() -> Vec<LocalNet> {
    let kinds = IFACE_KINDS.get();
    let mut out = Vec::new();
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) != 0 {
            return out;
        }
        let mut p = ifap;
        while !p.is_null() {
            let ifa = &*p;
            p = ifa.ifa_next;
            let flags = ifa.ifa_flags as i32;
            if ifa.ifa_addr.is_null()
                || ifa.ifa_netmask.is_null()
                || (*ifa.ifa_addr).sa_family as i32 != libc::AF_INET
                || flags & libc::IFF_UP == 0
                || flags & (libc::IFF_LOOPBACK | libc::IFF_POINTOPOINT) != 0
            {
                continue;
            }
            let ip = u32::from_be((*(ifa.ifa_addr as *const libc::sockaddr_in)).sin_addr.s_addr);
            let mask = u32::from_be((*(ifa.ifa_netmask as *const libc::sockaddr_in)).sin_addr.s_addr);
            // Skip link-local, proxy TUN (198.18.0.0/15), and CGNAT/Tailscale (100.64.0.0/10).
            if mask == 0
                || mask == u32::MAX
                || ip >> 16 == 0xA9FE
                || ip >> 17 == 0xC612 >> 1
                || (ip & 0xFFC0_0000) == 0x6440_0000
            {
                continue;
            }
            let name = std::ffi::CStr::from_ptr(ifa.ifa_name).to_string_lossy();
            let kind = kinds.and_then(|k| k.iter().find(|(n, _)| *n == name)).map(|(_, k)| *k).unwrap_or(0);
            out.push(LocalNet { ip, mask, kind: kind_name(kind) });
        }
        libc::freeifaddrs(ifap);
    }
    out
}

/// Every host address on this device's local IPv4 networks, for asking each one in turn where
/// broadcasts can't be sent: an iOS app needs Apple's multicast entitlement for those, and
/// without it a broadcast just fails. Only private (RFC 1918) networks on broadcast-capable
/// interfaces, so a cellular or VPN link is never swept; a network bigger than `max_per_net`
/// addresses is swept only around this device's own address (its /24).
#[cfg(unix)]
pub fn local_subnet_hosts(max_per_net: u32) -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) != 0 {
            return out;
        }
        let mut p = ifap;
        while !p.is_null() {
            let ifa = &*p;
            p = ifa.ifa_next;
            let flags = ifa.ifa_flags as i32;
            if ifa.ifa_addr.is_null()
                || ifa.ifa_netmask.is_null()
                || (*ifa.ifa_addr).sa_family as i32 != libc::AF_INET
                || flags & libc::IFF_UP == 0
                || flags & libc::IFF_BROADCAST == 0
                || flags & (libc::IFF_LOOPBACK | libc::IFF_POINTOPOINT) != 0
            {
                continue;
            }
            let ip = Ipv4Addr::from(u32::from_be((*(ifa.ifa_addr as *const libc::sockaddr_in)).sin_addr.s_addr));
            let mut mask = u32::from_be((*(ifa.ifa_netmask as *const libc::sockaddr_in)).sin_addr.s_addr);
            if !ip.is_private() || mask == 0 || mask >= 0xFFFF_FFFE {
                continue;
            }
            if !mask > max_per_net {
                mask = 0xFFFF_FF00;
            }
            let net = u32::from(ip) & mask;
            for h in net + 1..net | !mask {
                if h != u32::from(ip) {
                    out.push(Ipv4Addr::from(h));
                }
            }
        }
        libc::freeifaddrs(ifap);
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(not(any(windows, unix)))]
fn local_nets() -> Vec<LocalNet> {
    Vec::new()
}

#[cfg(windows)]
fn local_nets() -> Vec<LocalNet> {
    use windows::Win32::NetworkManagement::IpHelper::*;
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
    let mut out = Vec::new();
    unsafe {
        let mut size = 32 * 1024u32;
        let mut buf = vec![0u8; size as usize];
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut r = GetAdaptersAddresses(AF_INET.0 as u32, flags, None, Some(buf.as_mut_ptr() as *mut _), &mut size);
        if r == 111 {
            // ERROR_BUFFER_OVERFLOW
            buf = vec![0u8; size as usize];
            r = GetAdaptersAddresses(AF_INET.0 as u32, flags, None, Some(buf.as_mut_ptr() as *mut _), &mut size);
        }
        if r != 0 {
            return out;
        }
        let mut a = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !a.is_null() {
            // IF_TYPE_TUNNEL = 131, IF_TYPE_PPP = 23: skip VPN/tunnel adapters.
            if (*a).OperStatus == IfOperStatusUp && (*a).IfType != 131 && (*a).IfType != 23 {
                let mut u = (*a).FirstUnicastAddress;
                while !u.is_null() {
                    let sa = (*u).Address.lpSockaddr;
                    if !sa.is_null() && (*sa).sa_family == AF_INET {
                        let sin = &*(sa as *const SOCKADDR_IN);
                        let ip = u32::from_be(sin.sin_addr.S_un.S_addr);
                        let prefix = (*u).OnLinkPrefixLength as u32;
                        if prefix > 0
                            && prefix < 31
                            && (ip >> 24) != 127
                            && (ip >> 16) != 0xA9FE
                            && (ip & 0xFFC0_0000) != 0x6440_0000
                        {
                            let mask = u32::MAX << (32 - prefix);
                            // IF_TYPE_IEEE80211 = 71, IF_TYPE_ETHERNET_CSMACD = 6
                            let kind = match (*a).IfType {
                                71 => "Wi-Fi",
                                6 => "有线",
                                _ => "",
                            };
                            out.push(LocalNet { ip, mask, kind });
                        }
                    }
                    u = (*u).Next;
                }
            }
            a = (*a).Next;
        }
    }
    out
}

fn parse_reply(p: &[u8], from: Ipv4Addr) -> Option<Found> {
    let mut r = Reader::new(p);
    let (magic, ty, _, _) = (r.u16()?, r.u8()?, r.u8()?, r.u32()?);
    if magic != MAGIC || ty != D_REPLY {
        return None;
    }
    let (version, port, name, displays) = (r.u16()?, r.u16()?, r.str8()?, read_displays(&mut r)?);
    // Optional trailer from newer hosts: u8 count, then (4 address octets, u8 kind).
    let mut links = Vec::new();
    if let Some(n) = r.u8() {
        for _ in 0..n {
            let (a, b, c, d, k) = (r.u8()?, r.u8()?, r.u8()?, r.u8()?, r.u8()?);
            links.push((Ipv4Addr::new(a, b, c, d), k));
        }
    }
    // Then the host OS (absent from Mac hosts that predate it).
    let os = r.u8().unwrap_or(OS_MAC);
    let mac_via = links.iter().find(|(ip, _)| *ip == from).map(|(_, k)| kind_name(*k)).unwrap_or("");
    Some(Found { addr: from, version, port, name, displays, via: "", mac_via, os })
}

fn request() -> Vec<u8> {
    let mut w = Writer::with_capacity(16);
    w.udp_header(D_REQUEST, 0, 0).u16(VERSION);
    w.0
}

/// Asks one host directly (unicast) for its name and displays.
pub fn probe(host: &str, port: u16, wait: Duration) -> Option<Found> {
    use std::net::ToSocketAddrs;
    let ip = match (host, port + 2).to_socket_addrs().ok()?.find(|a| a.is_ipv4())? {
        SocketAddr::V4(a) => *a.ip(),
        _ => return None,
    };
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    let _ = sock.set_read_timeout(Some(Duration::from_millis(50)));
    let req = request();
    let target = SocketAddrV4::new(ip, port + 2);
    let start = Instant::now();
    let mut sent = 0;
    let mut buf = [0u8; 2048];
    while start.elapsed() < wait {
        if sent < 3 && start.elapsed() >= wait / 3 * sent {
            let _ = sock.send_to(&req, target);
            sent += 1;
        }
        if let Ok((n, SocketAddr::V4(from))) = sock.recv_from(&mut buf) {
            if *from.ip() == ip || ip.is_loopback() {
                if let Some(f) = parse_reply(&buf[..n], ip) {
                    return Some(f);
                }
            }
        }
    }
    None
}

/// Broadcasts a request and collects replies for `wait`.
pub fn discover(port: u16, wait: Duration) -> Vec<Found> {
    discover_with_hosts(port, &[], wait)
}

fn is_broadcast_ipv4(ip: Ipv4Addr) -> bool {
    ip == Ipv4Addr::BROADCAST || ip.octets()[3] == 255
}

/// Broadcasts on `port + 2` and also unicast-probes `saved_hosts` `(host, control_port)` in parallel.
/// Uses both an unbound `0.0.0.0:0` socket (for saved/VPN hosts like Tailscale) and one socket per
/// physical local IPv4 interface (so LAN broadcasts still go out each physical NIC when a VPN is active).
/// Large unicast sweeps (e.g. Android/iOS `/24` probes) are split across multiple sockets and paced
/// so ARP-pending packets never exhaust a single socket's `SO_SNDBUF` or flood the Wi-Fi TX ring.
pub fn discover_with_hosts(port: u16, saved_hosts: &[(&str, u16)], wait: Duration) -> Vec<Found> {
    use std::net::ToSocketAddrs;
    let mut found: Vec<Found> = Vec::new();
    let Ok(default_sock) = UdpSocket::bind("0.0.0.0:0") else { return found };
    let _ = default_sock.set_broadcast(true);
    let _ = default_sock.set_nonblocking(true);
    let req = request();

    let mut seen = std::collections::HashSet::<SocketAddrV4>::new();
    let mut priority_dests: Vec<SocketAddrV4> = Vec::new();
    let mut sweep_dests: Vec<SocketAddrV4> = Vec::new();
    let mut hostnames: Vec<(&str, u16)> = Vec::new();

    // Broadcasts and localhost always go first (zero ARP needed).
    for t in targets() {
        let addr = SocketAddrV4::new(t, port + 2);
        if seen.insert(addr) {
            priority_dests.push(addr);
        }
    }
    let mut saved_unicast_count = 0usize;
    for &(host, hport) in saved_hosts {
        let p = if hport == 0 { port } else { hport }.saturating_add(2);
        if let Ok(ip) = host.trim().parse::<Ipv4Addr>() {
            let addr = SocketAddrV4::new(ip, p);
            if !seen.insert(addr) {
                continue;
            }
            // Keep broadcasts and the first 16 saved unicast hosts in the immediate priority list;
            // larger sweeps (e.g. /24 subnet probes) go into chunked, paced sockets below.
            if is_broadcast_ipv4(ip) {
                priority_dests.insert(0, addr);
            } else if saved_unicast_count < 16 {
                priority_dests.push(addr);
                saved_unicast_count += 1;
            } else {
                sweep_dests.push(addr);
            }
        } else {
            hostnames.push((host, p));
        }
    }

    let mut channels: Vec<(UdpSocket, Vec<SocketAddrV4>)> = vec![(default_sock, priority_dests)];
    for n in local_nets() {
        if let Ok(s) = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::from(n.ip), 0)) {
            let _ = s.set_broadcast(true);
            let _ = s.set_nonblocking(true);
            let mut dests = vec![
                SocketAddrV4::new(Ipv4Addr::BROADCAST, port + 2),
                SocketAddrV4::new(Ipv4Addr::from(n.ip | !n.mask), port + 2),
            ];
            dests.sort_by_key(|a| (u32::from(*a.ip()), a.port()));
            dests.dedup();
            channels.push((s, dests));
        }
    }

    // Spread large unicast sweeps across chunks of 32 targets per socket so ARP-queued skbs
    // stay well below Linux/Android's per-socket SO_SNDBUF limit (~90 skbs).
    let sweep_start = channels.len();
    for chunk in sweep_dests.chunks(32) {
        if let Ok(s) = UdpSocket::bind("0.0.0.0:0") {
            let _ = s.set_nonblocking(true);
            channels.push((s, chunk.to_vec()));
        }
    }

    let mut buf = [0u8; 2048];
    let drain = |channels: &[(UdpSocket, Vec<SocketAddrV4>)], found: &mut Vec<Found>, buf: &mut [u8; 2048]| -> bool {
        let mut got_any = false;
        for (sock, _) in channels {
            while let Ok((n, SocketAddr::V4(from))) = sock.recv_from(buf) {
                got_any = true;
                if let Some(f) = parse_reply(&buf[..n], *from.ip()) {
                    // The same Mac answers once per network it shares with us (e.g. wired and Wi-Fi):
                    // keep every LAN address, but drop loopback when a LAN address exists.
                    let same = |x: &Found| x.name == f.name && x.port == f.port;
                    if found.iter().any(|x| same(x) && x.addr == f.addr) {
                        continue;
                    }
                    if f.addr.is_loopback() && found.iter().any(same) {
                        continue;
                    }
                    if !f.addr.is_loopback() {
                        found.retain(|x| !(same(x) && x.addr.is_loopback()));
                    }
                    found.push(f);
                }
            }
        }
        got_any
    };

    let start = Instant::now();

    // 1. Send broadcasts, per-interface NIC probes, and saved hosts immediately.
    for (sock, dests) in &channels[..sweep_start] {
        for &t in dests {
            let _ = sock.send_to(&req, t);
        }
    }
    for (host, p) in hostnames {
        if let Ok(addrs) = (host, p).to_socket_addrs() {
            for a in addrs {
                if let SocketAddr::V4(v4) = a {
                    if seen.insert(v4) {
                        let (ref sock, ref mut dests) = channels[0];
                        let _ = sock.send_to(&req, v4);
                        dests.push(v4);
                    }
                }
            }
        }
    }

    // 2. Pace large unicast sweeps (16 packets per 8ms) while draining replies so Wi-Fi ARP
    // queues are never overwhelmed.
    let send_sweep = |channels: &[(UdpSocket, Vec<SocketAddrV4>)],
                      found: &mut Vec<Found>,
                      buf: &mut [u8; 2048],
                      skip_found: bool| {
        let mut sent_in_batch = 0usize;
        for (sock, dests) in &channels[sweep_start..] {
            for &t in dests {
                if start.elapsed() >= wait {
                    return;
                }
                if skip_found && found.iter().any(|f| f.addr == *t.ip()) {
                    continue;
                }
                if sock.send_to(&req, t).is_err() {
                    let _ = drain(channels, found, buf);
                    std::thread::sleep(Duration::from_millis(8));
                    let _ = sock.send_to(&req, t);
                }
                sent_in_batch += 1;
                if sent_in_batch >= 16 {
                    sent_in_batch = 0;
                    let _ = drain(channels, found, buf);
                    std::thread::sleep(Duration::from_millis(8));
                }
            }
        }
    };
    send_sweep(&channels, &mut found, &mut buf, false);

    let mut resent = false;
    while start.elapsed() < wait {
        if !resent && start.elapsed() > wait / 2 {
            for (sock, dests) in &channels[..sweep_start] {
                for &t in dests {
                    let _ = sock.send_to(&req, t); // one retry for lossy Wi-Fi
                }
            }
            send_sweep(&channels, &mut found, &mut buf, true);
            resent = true;
        }
        if !drain(&channels, &mut found, &mut buf) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    finish(&mut found);
    found
}

/// Labels each host with the local link that reaches it and sorts wired first.
/// `ip` is this computer: loopback or one of its addresses (connecting to it shows its own
/// screen inside itself, endlessly).
pub fn is_this_computer(ip: Ipv4Addr) -> bool {
    ip.is_loopback() || ip.is_unspecified() || local_nets().iter().any(|n| n.ip == u32::from(ip))
}

pub fn finish(found: &mut Vec<Found>) {
    let nets = local_nets();
    // This computer answers too when it is a host itself: not a device to connect to.
    found.retain(|f| !f.addr.is_loopback() && !nets.iter().any(|n| n.ip == u32::from(f.addr)));
    for f in found.iter_mut() {
        f.via = link_kind(f.addr, &nets);
    }
    // Wired on both ends first: it is the low-latency path when a Mac is reachable several ways.
    let rank = |v: &str| match v {
        "有线" => 0,
        "" => 1,
        _ => 2,
    };
    let score = |f: &Found| rank(f.via) + rank(f.mac_via);
    found.sort_by(|a, b| a.name.cmp(&b.name).then(score(a).cmp(&score(b))).then(a.addr.cmp(&b.addr)));
}
