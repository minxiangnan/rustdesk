#[cfg(not(target_os = "ios"))]
use hbb_common::whoami;
use hbb_common::{
    allow_err,
    anyhow::bail,
    config::Config,
    config::{self, RENDEZVOUS_PORT},
    log,
    protobuf::Message as _,
    rendezvous_proto::*,
    tokio::{
        self,
        sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender},
    },
    ResultType,
};

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket},
    time::Instant,
};

type Message = RendezvousMessage;

#[cfg(not(target_os = "ios"))]
pub(super) fn start_listening() -> ResultType<()> {
    let addr = SocketAddr::from(([0, 0, 0, 0], get_broadcast_port()));
    let socket = std::net::UdpSocket::bind(addr)?;
    socket.set_read_timeout(Some(std::time::Duration::from_millis(1000)))?;
    log::info!("lan discovery listener started");
    loop {
        let mut buf = [0; 2048];
        if let Ok((len, addr)) = socket.recv_from(&mut buf) {
            if let Ok(msg_in) = Message::parse_from_bytes(&buf[0..len]) {
                match msg_in.union {
                    Some(rendezvous_message::Union::PeerDiscovery(p)) => {
                        if p.cmd == "ping"
                            && config::option2bool(
                                "enable-lan-discovery",
                                &Config::get_option("enable-lan-discovery"),
                            )
                        {
                            let id = Config::get_id();
                            if p.id == id {
                                continue;
                            }
                            if let Some(self_addr) = get_ipaddr_by_peer(&addr) {
                                let mut msg_out = Message::new();
                                let mut hostname = crate::whoami_hostname();
                                // The default hostname is "localhost" which is a bit confusing
                                if hostname == "localhost" {
                                    hostname = "unknown".to_owned();
                                }
                                let peer = PeerDiscovery {
                                    cmd: "pong".to_owned(),
                                    mac: get_mac(&self_addr),
                                    id,
                                    hostname,
                                    username: crate::platform::get_active_username(),
                                    platform: whoami::platform().to_string(),
                                    ..Default::default()
                                };
                                msg_out.set_peer_discovery(peer);
                                socket.send_to(&msg_out.write_to_bytes()?, addr).ok();
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn discover() -> ResultType<()> {
    let sockets = send_query()?;
    let rx = spawn_wait_responses(sockets);
    handle_received_peers(rx).await?;

    log::info!("discover ping done");
    Ok(())
}

pub fn send_wol(id: String) {
    let interfaces = default_net::get_interfaces();
    for peer in &config::LanPeers::load().peers {
        if peer.id == id {
            for (_, mac) in peer.ip_mac.iter() {
                if let Ok(mac_addr) = mac.parse() {
                    for interface in &interfaces {
                        for ipv4 in &interface.ipv4 {
                            // remove below mask check to avoid unexpected bug
                            // if (u32::from(ipv4.addr) & u32::from(ipv4.netmask)) == (u32::from(peer_ip) & u32::from(ipv4.netmask))
                            log::info!("Send wol to {mac_addr} of {}", ipv4.addr);
                            allow_err!(wol::send_wol(mac_addr, None, Some(IpAddr::V4(ipv4.addr))));
                        }
                    }
                }
            }
            break;
        }
    }
}

#[inline]
fn get_broadcast_port() -> u16 {
    (RENDEZVOUS_PORT + 3) as _
}

fn get_mac(_ip: &IpAddr) -> String {
    #[cfg(not(target_os = "ios"))]
    if let Ok(mac) = get_mac_by_ip(_ip) {
        mac.to_string()
    } else {
        "".to_owned()
    }
    #[cfg(target_os = "ios")]
    "".to_owned()
}

#[cfg(not(target_os = "ios"))]
fn get_mac_by_ip(ip: &IpAddr) -> ResultType<String> {
    for interface in default_net::get_interfaces() {
        match ip {
            IpAddr::V4(local_ipv4) => {
                if interface.ipv4.iter().any(|x| x.addr == *local_ipv4) {
                    if let Some(mac_addr) = interface.mac_addr {
                        return Ok(mac_addr.address());
                    }
                }
            }
            IpAddr::V6(local_ipv6) => {
                if interface.ipv6.iter().any(|x| x.addr == *local_ipv6) {
                    if let Some(mac_addr) = interface.mac_addr {
                        return Ok(mac_addr.address());
                    }
                }
            }
        }
    }
    bail!("No interface found for ip: {:?}", ip);
}

// Mainly from https://github.com/shellrow/default-net/blob/cf7ca24e7e6e8e566ed32346c9cfddab3f47e2d6/src/interface/shared.rs#L4
fn get_ipaddr_by_peer<A: ToSocketAddrs>(peer: A) -> Option<IpAddr> {
    let socket = match UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(_) => return None,
    };

    match socket.connect(peer) {
        Ok(()) => (),
        Err(_) => return None,
    };

    match socket.local_addr() {
        Ok(addr) => return Some(addr.ip()),
        Err(_) => return None,
    };
}

fn create_broadcast_sockets() -> Vec<UdpSocket> {
    let mut ipv4s = Vec::new();
    // TODO: maybe we should use a better way to get ipv4 addresses.
    // But currently, it's ok to use `[Ipv4Addr::UNSPECIFIED]` for discovery.
    // `default_net::get_interfaces()` causes undefined symbols error when `flutter build` on iOS simulator x86_64
    #[cfg(not(any(target_os = "ios")))]
    for interface in default_net::get_interfaces() {
        for ipv4 in &interface.ipv4 {
            ipv4s.push(ipv4.addr.clone());
        }
    }
    ipv4s.push(Ipv4Addr::UNSPECIFIED); // for robustness
    let mut sockets = Vec::new();
    for v4_addr in ipv4s {
        // removing v4_addr.is_private() check, https://github.com/rustdesk/rustdesk/issues/4663
        if let Ok(s) = UdpSocket::bind(SocketAddr::from((v4_addr, 0))) {
            if s.set_broadcast(true).is_ok() {
                sockets.push(s);
            }
        }
    }
    sockets
}

fn send_query() -> ResultType<Vec<UdpSocket>> {
    let sockets = create_broadcast_sockets();
    if sockets.is_empty() {
        bail!("Found no bindable ipv4 addresses");
    }

    let mut msg_out = Message::new();
    // We may not be able to get the mac address on mobile platforms.
    // So we need to use the id to avoid discovering ourselves.
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let id = crate::ui_interface::get_id();
    // `crate::ui_interface::get_id()` will cause error:
    // `get_id()` uses async code with `current_thread`, which is not allowed in this context.
    //
    // No need to get id for desktop platforms.
    // We can use the mac address to identify the device.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let id = "".to_owned();
    let peer = PeerDiscovery {
        cmd: "ping".to_owned(),
        id,
        ..Default::default()
    };
    msg_out.set_peer_discovery(peer);
    let out = msg_out.write_to_bytes()?;
    let maddr = SocketAddr::from(([255, 255, 255, 255], get_broadcast_port()));
    for socket in &sockets {
        allow_err!(socket.send_to(&out, maddr));
    }
    log::info!("discover ping sent");
    Ok(sockets)
}

fn wait_response(
    socket: UdpSocket,
    timeout: Option<std::time::Duration>,
    tx: UnboundedSender<config::DiscoveryPeer>,
) -> ResultType<()> {
    let mut last_recv_time = Instant::now();

    let local_addr = socket.local_addr();
    let try_get_ip_by_peer = match local_addr.as_ref() {
        Err(..) => true,
        Ok(addr) => addr.ip().is_unspecified(),
    };
    let mut mac: Option<String> = None;

    socket.set_read_timeout(timeout)?;
    loop {
        let mut buf = [0; 2048];
        if let Ok((len, addr)) = socket.recv_from(&mut buf) {
            if let Ok(msg_in) = Message::parse_from_bytes(&buf[0..len]) {
                match msg_in.union {
                    Some(rendezvous_message::Union::PeerDiscovery(p)) => {
                        last_recv_time = Instant::now();
                        if p.cmd == "pong" {
                            if !crate::common::is_valid_untrusted_peer_id(&p.id) {
                                log::warn!(
                                    "Ignoring LAN discovery response from {} with invalid peer id",
                                    addr
                                );
                                continue;
                            }

                            let local_mac = if try_get_ip_by_peer {
                                if let Some(self_addr) = get_ipaddr_by_peer(&addr) {
                                    get_mac(&self_addr)
                                } else {
                                    "".to_owned()
                                }
                            } else {
                                match mac.as_ref() {
                                    Some(m) => m.clone(),
                                    None => {
                                        let m = if let Ok(local_addr) = local_addr {
                                            get_mac(&local_addr.ip())
                                        } else {
                                            "".to_owned()
                                        };
                                        mac = Some(m.clone());
                                        m
                                    }
                                }
                            };

                            if local_mac.is_empty() && p.mac.is_empty() || local_mac != p.mac {
                                allow_err!(tx.send(config::DiscoveryPeer {
                                    id: p.id.clone(),
                                    ip_mac: HashMap::from([
                                        (addr.ip().to_string(), p.mac.clone(),)
                                    ]),
                                    username: p.username.clone(),
                                    hostname: p.hostname.clone(),
                                    platform: p.platform.clone(),
                                    online: true,
                                }));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if last_recv_time.elapsed().as_millis() > 3_000 {
            break;
        }
    }
    Ok(())
}

fn spawn_wait_responses(sockets: Vec<UdpSocket>) -> UnboundedReceiver<config::DiscoveryPeer> {
    let (tx, rx) = unbounded_channel::<_>();
    for socket in sockets {
        let tx_clone = tx.clone();
        std::thread::spawn(move || {
            allow_err!(wait_response(
                socket,
                Some(std::time::Duration::from_millis(10)),
                tx_clone
            ));
        });
    }
    rx
}

async fn handle_received_peers(mut rx: UnboundedReceiver<config::DiscoveryPeer>) -> ResultType<()> {
    let mut peers = config::LanPeers::load().peers;
    peers.iter_mut().for_each(|peer| {
        peer.online = false;
    });

    let mut response_set = HashSet::new();
    let mut last_write_time: Option<Instant> = None;
    loop {
        tokio::select! {
            data = rx.recv() => match data {
                Some(mut peer) => {
                    let in_response_set = !response_set.insert(peer.id.clone());
                    if let Some(pos) = peers.iter().position(|x| x.is_same_peer(&peer) ) {
                        let peer1 = peers.remove(pos);
                        if in_response_set {
                            peer.ip_mac.extend(peer1.ip_mac);
                            peer.online = true;
                        }
                    }
                    peers.insert(0, peer);
                    if last_write_time.map(|t| t.elapsed().as_millis() > 300).unwrap_or(true)  {
                        config::LanPeers::store(&peers);
                        #[cfg(feature = "flutter")]
                        crate::flutter_ffi::main_load_lan_peers();
                        last_write_time = Some(Instant::now());
                    }
                }
                None => {
                    break
                }
            }
        }
    }

    config::LanPeers::store(&peers);
    #[cfg(feature = "flutter")]
    crate::flutter_ffi::main_load_lan_peers();
    Ok(())
}

/// Not this device's id: a probe that registered as ourselves would point hbbs at a socket
/// that is about to be closed.
const LAN_PROBE_ID: &str = "(:lan:)";

/// Public-server clients have no home hbbs on the LAN. A proxy or websocket endpoint cannot
/// be replaced by a raw private address.
pub fn lan_fallback_allowed() -> bool {
    !crate::using_public_server() && !Config::is_proxy() && !hbb_common::config::use_ws()
}

pub fn rendezvous_port_of(host: &str) -> u16 {
    let host = hbb_common::socket_client::check_port(host, RENDEZVOUS_PORT);
    hbb_common::socket_client::split_host_port(&host)
        .map(|(_, port)| port as u16)
        .filter(|port| *port > 0)
        .unwrap_or(RENDEZVOUS_PORT as u16)
}

fn is_lan_v4(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_private() || ip.is_loopback(),
        IpAddr::V6(_) => false,
    }
}

/// hbbs on a peer's own LAN, reached there directly or through the router's NAT loopback, sees
/// the peer at such an address. A punch from outside that LAN cannot reach it; from a network
/// that routes to it, the connection is made at once.
pub fn is_private_peer(addr: &SocketAddr) -> bool {
    match addr.ip() {
        IpAddr::V4(ip) => is_lan_v4(IpAddr::V4(ip)) || ip.is_link_local(),
        IpAddr::V6(ip) => ip
            .to_ipv4_mapped()
            .map_or(false, |v4| v4.is_private() || v4.is_loopback() || v4.is_link_local()),
    }
}

fn host_key(host: &str) -> String {
    let name = hbb_common::socket_client::split_host_port(host)
        .map(|(name, _)| name)
        .unwrap_or_else(|| host.to_owned());
    name.trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase()
}

fn relay_port_of(relay: &str) -> u16 {
    hbb_common::socket_client::split_host_port(relay)
        .map(|(_, port)| port as u16)
        .filter(|port| *port > 0)
        .unwrap_or(hbb_common::config::RELAY_PORT as u16)
}

/// A `RegisterPeerResponse` from a private address is hbbs on this LAN. The port is the one
/// we queried, not whatever a middlebox wrote on the reply.
pub fn lan_rendezvous_from_reply(bytes: &[u8], from: SocketAddr, port: u16) -> Option<SocketAddr> {
    if !is_lan_v4(from.ip()) {
        return None;
    }
    let msg = Message::parse_from_bytes(bytes).ok()?;
    match msg.union {
        Some(rendezvous_message::Union::RegisterPeerResponse(_)) => {
            Some(SocketAddr::new(from.ip(), port))
        }
        _ => None,
    }
}

/// hbbr listens on the same machine as hbbs. When that machine was reached on a private
/// address, and the configured relay name is the same host as the configured rendezvous
/// name, the relay port on that private address is the same hbbr. The name told to the
/// remote peer stays the configured relay string, so a DDNS name is still what it resolves.
pub fn lan_relay_target(
    relay_server: &str,
    configured_host: &str,
    connected_host: &str,
) -> Option<String> {
    let connected: SocketAddr = connected_host.parse().ok()?;
    if !is_lan_v4(connected.ip()) {
        return None;
    }
    let relay = host_key(relay_server);
    let configured = host_key(configured_host);
    let connected_ip = connected.ip().to_string();
    // Same configured name (both the DDNS host), or the ID server was filled in as this
    // private address and the relay is still the DDNS name of that machine.
    if relay.is_empty()
        || relay == connected_ip
        || (relay != configured && configured != connected_ip)
    {
        return None;
    }
    Some(SocketAddr::new(connected.ip(), relay_port_of(relay_server)).to_string())
}

pub async fn connect_tcp_trying_lan(
    public_target: String,
    lan_target: Option<String>,
) -> ResultType<hbb_common::Stream> {
    if let Some(lan) = lan_target {
        match hbb_common::socket_client::connect_tcp(lan.as_str(), config::CONNECT_TIMEOUT).await {
            Ok(stream) => return Ok(stream),
            Err(err) => log::info!("LAN relay {lan} failed ({err}), trying {public_target}"),
        }
    }
    hbb_common::socket_client::connect_tcp(public_target, config::CONNECT_TIMEOUT).await
}

fn probe_bytes() -> Option<Vec<u8>> {
    let mut msg = Message::new();
    msg.set_register_peer(RegisterPeer {
        id: LAN_PROBE_ID.to_owned(),
        ..Default::default()
    });
    msg.write_to_bytes().ok()
}

/// Ask one address. Used by the LAN search and by the regression test.
pub async fn query_rendezvous(target: SocketAddr) -> Option<SocketAddr> {
    let socket = hbb_common::tokio::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .await
        .ok()?;
    let bytes = probe_bytes()?;
    socket.send_to(&bytes, target).await.ok()?;
    let mut buf = vec![0u8; 2048];
    let (n, from) = hbb_common::timeout(800, socket.recv_from(&mut buf))
        .await
        .ok()?
        .ok()?;
    lan_rendezvous_from_reply(&buf[..n], from, target.port())
}

pub async fn discover_lan_rendezvous(port: u16) -> Option<SocketAddr> {
    hbb_common::tokio::task::spawn_blocking(move || discover_lan_rendezvous_blocking(port))
        .await
        .ok()
        .flatten()
}

fn discover_lan_rendezvous_blocking(port: u16) -> Option<SocketAddr> {
    let sockets = create_broadcast_sockets();
    if sockets.is_empty() {
        return None;
    }
    let bytes = probe_bytes()?;
    let dest = SocketAddr::from((Ipv4Addr::BROADCAST, port));
    for socket in &sockets {
        let _ = socket.send_to(&bytes, dest);
    }
    let deadline = Instant::now() + std::time::Duration::from_millis(800);
    let mut buf = [0u8; 2048];
    while Instant::now() < deadline {
        let slice = deadline.saturating_duration_since(Instant::now());
        let slice = slice.min(std::time::Duration::from_millis(50));
        for socket in &sockets {
            let _ = socket.set_read_timeout(Some(slice));
            if let Ok((n, from)) = socket.recv_from(&mut buf) {
                if let Some(addr) = lan_rendezvous_from_reply(&buf[..n], from, port) {
                    return Some(addr);
                }
            }
        }
    }
    None
}

const HOME_PROBE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// While registered through a hbbs found on the LAN, asks once a minute whether the
/// configured server answers again. A LAN hbbs that keeps answering would otherwise hold the
/// device there for good, offline on the configured server when the two are not the same.
pub struct HomeProbe {
    last: Option<Instant>,
    task: Option<tokio::task::JoinHandle<bool>>,
}

impl HomeProbe {
    pub fn new() -> Self {
        Self {
            last: None,
            task: None,
        }
    }

    /// Called on each tick spent on the LAN hbbs. `tcp` asks the way `start_tcp` connects.
    pub fn tick(&mut self, host: &str, tcp: bool) {
        if self.task.is_some() {
            return;
        }
        let now = Instant::now();
        let last = *self.last.get_or_insert(now);
        if now.duration_since(last) < HOME_PROBE_INTERVAL {
            return;
        }
        self.last = Some(now);
        let host = host.to_owned();
        self.task = Some(tokio::spawn(async move {
            if tcp {
                tcp_rendezvous_answers(&host).await
            } else {
                udp_rendezvous_answers(&host).await
            }
        }));
    }

    /// Resolves once a probe finds the configured server answering.
    pub async fn answered(&mut self) {
        loop {
            let Some(task) = self.task.as_mut() else {
                return std::future::pending().await;
            };
            let answered = task.await.unwrap_or(false);
            self.task = None;
            if answered {
                return;
            }
        }
    }
}

impl Drop for HomeProbe {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

fn is_register_peer_response(bytes: &[u8]) -> bool {
    matches!(
        Message::parse_from_bytes(bytes).map(|msg| msg.union),
        Ok(Some(rendezvous_message::Union::RegisterPeerResponse(_)))
    )
}

/// Any address `host` resolves to answers the LAN probe, public addresses included.
pub async fn udp_rendezvous_answers(host: &str) -> bool {
    let Some(bytes) = probe_bytes() else {
        return false;
    };
    let Ok(Ok(targets)) = hbb_common::timeout(3_000, tokio::net::lookup_host(host)).await else {
        return false;
    };
    for target in targets.take(4) {
        let local = if target.is_ipv4() {
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
        } else {
            SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 0))
        };
        let Ok(socket) = tokio::net::UdpSocket::bind(local).await else {
            continue;
        };
        if socket.connect(target).await.is_err() || socket.send(&bytes).await.is_err() {
            continue;
        }
        let mut buf = [0u8; 2048];
        if let Ok(Ok(n)) = hbb_common::timeout(800, socket.recv(&mut buf)).await {
            if is_register_peer_response(&buf[..n]) {
                return true;
            }
        }
    }
    false
}

/// `host` takes the connection and handshake `start_tcp` opens with.
async fn tcp_rendezvous_answers(host: &str) -> bool {
    let Ok(mut conn) = hbb_common::socket_client::connect_tcp(host, 3_000).await else {
        return false;
    };
    let key = crate::get_key(true).await;
    crate::secure_tcp(&mut conn, &key).await.is_ok()
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};

    use hbb_common::{protobuf::Message as _, rendezvous_proto::*};

    use super::*;

    fn register_peer_response() -> Vec<u8> {
        let mut msg = RendezvousMessage::new();
        msg.set_register_peer_response(RegisterPeerResponse::default());
        msg.write_to_bytes().unwrap()
    }

    #[test]
    fn a_private_register_response_is_the_rendezvous_address() {
        let bytes = register_peer_response();
        let from: SocketAddr = "192.168.1.5:40000".parse().unwrap();
        assert_eq!(
            lan_rendezvous_from_reply(&bytes, from, 21116),
            Some("192.168.1.5:21116".parse().unwrap())
        );
    }

    #[test]
    fn a_public_or_unrelated_reply_is_not_a_rendezvous() {
        let bytes = register_peer_response();
        let public: SocketAddr = "1.1.1.1:21116".parse().unwrap();
        assert!(lan_rendezvous_from_reply(&bytes, public, 21116).is_none());
        let mut other = RendezvousMessage::new();
        other.set_punch_hole(PunchHole::default());
        let other = other.write_to_bytes().unwrap();
        let lan: SocketAddr = "192.168.1.5:21116".parse().unwrap();
        assert!(lan_rendezvous_from_reply(&other, lan, 21116).is_none());
        assert!(lan_rendezvous_from_reply(b"nope", lan, 21116).is_none());
    }

    #[test]
    fn relay_uses_the_lan_address_only_for_the_same_host_name() {
        assert_eq!(
            lan_relay_target(
                "home.example:21117",
                "home.example:21116",
                "192.168.1.10:21116"
            ),
            Some("192.168.1.10:21117".to_owned())
        );
        assert_eq!(
            lan_relay_target(
                "Home.Example:21117",
                "home.example",
                "192.168.1.10:21116"
            ),
            Some("192.168.1.10:21117".to_owned())
        );
        assert!(lan_relay_target(
            "other.example:21117",
            "home.example:21116",
            "192.168.1.10:21116"
        )
        .is_none());
        assert!(lan_relay_target(
            "home.example:21117",
            "home.example:21116",
            "203.0.113.5:21116"
        )
        .is_none());
        assert!(lan_relay_target(
            "192.168.1.10:21117",
            "192.168.1.10:21116",
            "192.168.1.10:21116"
        )
        .is_none());
        assert_eq!(
            lan_relay_target(
                "home.example:21117",
                "192.168.1.10:21116",
                "192.168.1.10:21116"
            ),
            Some("192.168.1.10:21117".to_owned())
        );
    }

    #[test]
    fn a_peer_behind_its_own_hbbs_lan_is_not_punched_for_long() {
        for private in [
            "192.168.1.20:40000",
            "10.0.0.5:40000",
            "172.16.3.4:40000",
            "[::ffff:192.168.1.20]:40000",
        ] {
            assert!(is_private_peer(&private.parse().unwrap()), "{private}");
        }
        for public in ["203.0.113.5:40000", "[2001:db8::1]:40000"] {
            assert!(!is_private_peer(&public.parse().unwrap()), "{public}");
        }
    }

    #[test]
    fn the_configured_server_is_seen_answering_again() {
        hbb_common::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let answering = hbb_common::tokio::net::UdpSocket::bind("127.0.0.1:0")
                    .await
                    .unwrap();
                let answering_host = answering.local_addr().unwrap().to_string();
                let reply = register_peer_response();
                hbb_common::tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let (_, from) = answering.recv_from(&mut buf).await.unwrap();
                    answering.send_to(&reply, from).await.unwrap();
                });
                assert!(udp_rendezvous_answers(&answering_host).await);

                let silent = hbb_common::tokio::net::UdpSocket::bind("127.0.0.1:0")
                    .await
                    .unwrap();
                let silent_host = silent.local_addr().unwrap().to_string();
                assert!(!udp_rendezvous_answers(&silent_host).await);
            });
    }

    #[test]
    fn only_an_answering_probe_ends_the_lan_registration() {
        hbb_common::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut probe = HomeProbe::new();
                probe.task = Some(hbb_common::tokio::spawn(async { false }));
                assert!(hbb_common::timeout(300, probe.answered()).await.is_err());

                probe.task = Some(hbb_common::tokio::spawn(async { true }));
                assert!(hbb_common::timeout(300, probe.answered()).await.is_ok());
            });
    }

    #[test]
    fn query_rendezvous_reads_the_reply() {
        hbb_common::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let listener = hbb_common::tokio::net::UdpSocket::bind("127.0.0.1:0")
                    .await
                    .unwrap();
                let port = listener.local_addr().unwrap().port();
                let reply = register_peer_response();
                hbb_common::tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let (_, from) = listener.recv_from(&mut buf).await.unwrap();
                    listener.send_to(&reply, from).await.unwrap();
                });
                let found = query_rendezvous(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
                    .await
                    .unwrap();
                assert_eq!(found, SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
            });
    }
}
