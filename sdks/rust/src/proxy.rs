//! Proxy URL parsing + SOCKS5 UDP_ASSOCIATE probe. Mirrors the launcher's
//! pre-launch UDP check that gates QUIC + WebRTC policy.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::task::JoinSet;
use tokio::time::{sleep_until, timeout_at, Instant};
use url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyScheme {
    Socks5,
    Http,
    Https,
}

impl ProxyScheme {
    pub fn as_str(self) -> &'static str {
        match self {
            ProxyScheme::Socks5 => "socks5",
            ProxyScheme::Http => "http",
            ProxyScheme::Https => "https",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ParsedProxy {
    pub scheme: ProxyScheme,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
}

pub fn parse_proxy(url: &str) -> Result<ParsedProxy> {
    let u = Url::parse(url).with_context(|| format!("bad proxy URL: {url}"))?;
    let scheme = match u.scheme() {
        "socks5" | "socks5h" => ProxyScheme::Socks5,
        "http" => ProxyScheme::Http,
        "https" => ProxyScheme::Https,
        other => return Err(anyhow!("Unsupported proxy scheme: {other}")),
    };
    let host = u
        .host_str()
        .ok_or_else(|| anyhow!("proxy URL missing host"))?;
    let port = u.port().ok_or_else(|| anyhow!("proxy URL missing port"))?;
    let decode = |s: &str| percent_decode(s);
    Ok(ParsedProxy {
        scheme,
        host: host.to_string(),
        port,
        username: decode(u.username()),
        password: decode(u.password().unwrap_or("")),
    })
}

fn percent_decode(s: &str) -> String {
    url::form_urlencoded::parse(format!("x={s}").as_bytes())
        .next()
        .map(|(_, v)| v.to_string())
        .unwrap_or_else(|| s.to_string())
}

fn encode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// Format as the ShardX engine's `--proxy-server` argument (URL-encoded
/// `user:pass@` when present). Mirrors the launcher's
/// `ProxyEntry::to_proxy_server_arg`.
pub fn proxy_to_arg(p: &ParsedProxy) -> String {
    let host_port = format!("{}:{}", p.host, p.port);
    if p.username.is_empty() && p.password.is_empty() {
        format!("{}://{host_port}", p.scheme.as_str())
    } else {
        format!(
            "{}://{}:{}@{host_port}",
            p.scheme.as_str(),
            encode(&p.username),
            encode(&p.password)
        )
    }
}

const STUN_TARGETS: [(&str, u16); 3] = [
    ("stun.l.google.com", 19302),
    ("stun1.l.google.com", 19302),
    ("stun.cloudflare.com", 3478),
];
const STUN_MAGIC: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];
const ASSOCIATE_REQUEST: [u8; 10] = [5, 3, 0, 1, 0, 0, 0, 0, 0, 0];

/// Total SOCKS5 UDP probe time (ms). Err when unavailable (caller maps to `None`).
pub async fn probe_udp(entry: &ParsedProxy, timeout_ms: u64) -> Result<u128> {
    let budget = Duration::from_millis(timeout_ms);
    let stagger = Duration::from_millis(1500).min(budget / STUN_TARGETS.len() as u32);
    probe_udp_with_targets(entry, &STUN_TARGETS, stagger, budget).await
}

#[derive(Debug)]
enum ProbeError {
    Protocol(anyhow::Error),
    Transport(anyhow::Error),
    Target(anyhow::Error),
    Deadline(Option<anyhow::Error>),
}

fn serial_cutover_delay(
    stagger: Duration,
    remaining_budget: Duration,
    remaining_targets: usize,
) -> Duration {
    stagger.min(remaining_budget / (remaining_targets as u32 + 1))
}

async fn probe_udp_with_targets(
    entry: &ParsedProxy,
    targets: &[(&'static str, u16)],
    stagger: Duration,
    budget: Duration,
) -> Result<u128> {
    ensure!(
        entry.scheme == ProxyScheme::Socks5,
        "UDP probe only supported for SOCKS5"
    );
    ensure!(!budget.is_zero(), "UDP probe timeout must be positive");
    ensure!(!targets.is_empty(), "no STUN targets configured");
    ensure!(
        entry.username.len() <= 255 && entry.password.len() <= 255,
        "SOCKS5 credentials exceed 255 bytes"
    );
    ensure!(
        !entry.username.is_empty() || entry.password.is_empty(),
        "SOCKS5 password requires a username"
    );
    let started = Instant::now();
    let deadline = started
        .checked_add(budget)
        .context("UDP probe timeout is too large")?;
    let mut next_start = started;
    let mut targets = targets.iter();
    let mut sessions = JoinSet::new();
    let mut concurrent_allowed = true;
    let mut has_associated = false;
    let mut last_error = None;
    let mut unexpected = None;
    let mut cutover: Option<Instant> = None;

    // A relay may pin an association to its first destination. Keep each
    // association alive while the next one starts on its own connection.
    loop {
        if let Some(at) = cutover {
            if Instant::now() >= at {
                cutover = None;
                if !concurrent_allowed && !sessions.is_empty() && !targets.as_slice().is_empty() {
                    sessions.abort_all();
                    while let Some(joined) = sessions.join_next().await {
                        match joined {
                            Ok(Ok(())) => {
                                let elapsed = started.elapsed().as_millis();
                                sessions.shutdown().await;
                                return Ok(elapsed);
                            }
                            Ok(Err(ProbeError::Protocol(error))) => {
                                sessions.shutdown().await;
                                return Err(error);
                            }
                            Ok(Err(ProbeError::Transport(error))) => {
                                last_error = Some(error);
                            }
                            Ok(Err(ProbeError::Target(error))) => {
                                has_associated = true;
                                last_error = Some(error);
                            }
                            Ok(Err(ProbeError::Deadline(error))) => {
                                if error.is_some() {
                                    unexpected = error;
                                }
                            }
                            Err(error) if error.is_cancelled() => {}
                            Err(error) => return Err(error.into()),
                        }
                    }
                    next_start = Instant::now();
                }
            }
        }
        let can_start = (concurrent_allowed || sessions.is_empty())
            && !targets.as_slice().is_empty()
            && next_start.max(Instant::now()) < deadline;
        let cutover_deadline = cutover.unwrap_or(deadline);
        let result = tokio::select! {
            biased;
            Some(result) = sessions.join_next(), if !sessions.is_empty() => result?,
            _ = sleep_until(next_start), if can_start => {
                let now = Instant::now();
                if now < deadline {
                    if sessions.is_empty() {
                        cutover = None;
                    }
                    let target = *targets.next().expect("pending STUN target");
                    let entry = entry.clone();
                    sessions.spawn(async move { probe_target(&entry, target, deadline).await });
                    next_start = now + stagger;
                    if !concurrent_allowed && cutover.is_none() && !targets.as_slice().is_empty() {
                        let remaining_budget = deadline.saturating_duration_since(now);
                        cutover = Some(
                            now + serial_cutover_delay(
                                stagger,
                                remaining_budget,
                                targets.as_slice().len(),
                            ),
                        );
                    }
                }
                continue;
            }
            _ = sleep_until(cutover_deadline), if cutover.is_some() => continue,
            else => break,
        };
        match result {
            Ok(()) => {
                let elapsed = started.elapsed().as_millis();
                sessions.shutdown().await;
                return Ok(elapsed);
            }
            Err(ProbeError::Protocol(error)) => {
                sessions.shutdown().await;
                return Err(error);
            }
            Err(ProbeError::Transport(error)) => {
                if sessions.is_empty() && !has_associated {
                    return Err(error);
                }
                // A proxy may limit concurrent connections. Continue one at a time.
                if !sessions.is_empty() {
                    concurrent_allowed = false;
                    if cutover.is_none() && !targets.as_slice().is_empty() {
                        let now = Instant::now();
                        let remaining_budget = deadline.saturating_duration_since(now);
                        cutover = Some(
                            now + serial_cutover_delay(
                                stagger,
                                remaining_budget,
                                targets.as_slice().len(),
                            ),
                        );
                    }
                } else if !concurrent_allowed {
                    next_start = Instant::now();
                }
                last_error = Some(error);
            }
            Err(ProbeError::Target(error)) => {
                has_associated = true;
                last_error = Some(error);
                next_start = Instant::now();
            }
            Err(ProbeError::Deadline(error)) => {
                if error.is_some() {
                    unexpected = error;
                }
            }
        }
        if sessions.is_empty() {
            cutover = None;
        }
    }
    Err(unexpected
        .or(last_error)
        .unwrap_or_else(|| anyhow!("SOCKS5 UDP probe timed out")))
}

async fn open_association(entry: &ParsedProxy) -> Result<(TcpStream, SocketAddr), ProbeError> {
    let host = entry
        .host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(&entry.host);
    let mut tcp = TcpStream::connect((host, entry.port))
        .await
        .context("SOCKS5 connect failed")
        .map_err(ProbeError::Transport)?;

    let auth_method = if entry.username.is_empty() { 0 } else { 2 };
    tcp.write_all(&[0x05, 0x01, auth_method])
        .await
        .context("SOCKS5 greeting write failed")
        .map_err(ProbeError::Transport)?;
    let mut response = [0; 2];
    tcp.read_exact(&mut response)
        .await
        .context("SOCKS5 greeting read failed")
        .map_err(ProbeError::Transport)?;
    if response[0] != 5 {
        return Err(ProbeError::Protocol(anyhow!("not SOCKS5")));
    }
    if response[1] != auth_method {
        return Err(ProbeError::Protocol(anyhow!(
            "SOCKS5 authentication method rejected (method={:#x})",
            response[1]
        )));
    }
    if auth_method == 0x02 {
        let mut buf = vec![1, entry.username.len() as u8];
        buf.extend_from_slice(entry.username.as_bytes());
        buf.push(entry.password.len() as u8);
        buf.extend_from_slice(entry.password.as_bytes());
        tcp.write_all(&buf)
            .await
            .context("SOCKS5 auth write failed")
            .map_err(ProbeError::Transport)?;
        tcp.read_exact(&mut response)
            .await
            .context("SOCKS5 auth read failed")
            .map_err(ProbeError::Transport)?;
        if response != [1, 0] {
            return Err(ProbeError::Protocol(anyhow!("SOCKS5 auth failed")));
        }
    }

    tcp.write_all(&ASSOCIATE_REQUEST)
        .await
        .context("UDP_ASSOCIATE request write failed")
        .map_err(ProbeError::Transport)?;
    let mut hdr = [0; 4];
    tcp.read_exact(&mut hdr)
        .await
        .context("UDP_ASSOCIATE reply read failed")
        .map_err(ProbeError::Transport)?;
    if hdr[0] != 5 || hdr[2] != 0 {
        return Err(ProbeError::Protocol(anyhow!(
            "invalid SOCKS5 UDP_ASSOCIATE reply"
        )));
    }
    if hdr[1] != 0 {
        return Err(ProbeError::Protocol(anyhow!(
            "UDP_ASSOCIATE refused (rep={:#x})",
            hdr[1]
        )));
    }
    let ip = match hdr[3] {
        0x01 => {
            let mut ip = [0; 4];
            tcp.read_exact(&mut ip)
                .await
                .context("UDP relay IPv4 read failed")
                .map_err(ProbeError::Transport)?;
            IpAddr::from(ip)
        }
        0x04 => {
            let mut ip = [0; 16];
            tcp.read_exact(&mut ip)
                .await
                .context("UDP relay IPv6 read failed")
                .map_err(ProbeError::Transport)?;
            IpAddr::from(ip)
        }
        _ => {
            return Err(ProbeError::Protocol(anyhow!(
                "unsupported ATYP in UDP reply"
            )))
        }
    };
    let port = tcp
        .read_u16()
        .await
        .context("UDP relay port read failed")
        .map_err(ProbeError::Transport)?;
    let relay = resolve_udp_relay(SocketAddr::new(ip, port), || tcp.peer_addr())
        .context("SOCKS5 peer address unavailable")
        .map_err(ProbeError::Transport)?;
    Ok((tcp, relay))
}

fn resolve_udp_relay(
    mut relay: SocketAddr,
    tcp_peer: impl FnOnce() -> std::io::Result<SocketAddr>,
) -> std::io::Result<SocketAddr> {
    let port = relay.port();
    if relay.ip().is_unspecified() {
        relay = tcp_peer()?;
        relay.set_port(port);
    }
    if let IpAddr::V6(ip) = relay.ip() {
        if let Some(mapped) = ip.to_ipv4_mapped() {
            relay = SocketAddr::new(mapped.into(), port);
        }
    }
    Ok(relay)
}

fn stun_request(host: &str, port: u16, txid: &[u8; 12]) -> Result<Vec<u8>> {
    ensure!(
        !host.is_empty() && host.len() <= 255 && port != 0,
        "invalid STUN target"
    );
    // ATYP=DOMAIN leaves destination DNS resolution to the proxy.
    let mut pkt = Vec::with_capacity(27 + host.len());
    pkt.extend_from_slice(&[0, 0, 0, 3, host.len() as u8]);
    pkt.extend_from_slice(host.as_bytes());
    pkt.extend_from_slice(&port.to_be_bytes());
    pkt.extend_from_slice(&[0, 1, 0, 0]);
    pkt.extend_from_slice(&STUN_MAGIC);
    pkt.extend_from_slice(txid);
    Ok(pkt)
}

fn valid_stun_reply(packet: &[u8], txid: &[u8; 12]) -> bool {
    let offset = match packet {
        [0, 0, 0, 1, ..] => 10,
        [0, 0, 0, 4, ..] => 22,
        [0, 0, 0, 3, len, ..] if *len != 0 => 7 + usize::from(*len),
        _ => return false,
    };
    let Some(stun) = packet.get(offset..) else {
        return false;
    };
    if stun.len() < 20 || stun[..2] != [1, 1] || stun[4..8] != STUN_MAGIC || stun[8..20] != txid[..]
    {
        return false;
    }
    let len = usize::from(u16::from_be_bytes([stun[2], stun[3]]));
    if len % 4 != 0 || stun.len() != 20 + len {
        return false;
    }
    let mut attrs = &stun[20..];
    let mut mapped = false;
    while !attrs.is_empty() {
        if attrs.len() < 4 {
            return false;
        }
        let kind = u16::from_be_bytes([attrs[0], attrs[1]]);
        let len = usize::from(u16::from_be_bytes([attrs[2], attrs[3]]));
        let padded = (len + 3) & !3;
        if attrs.len() < 4 + padded {
            return false;
        }
        if matches!(kind, 0x0001 | 0x0020) {
            let value = &attrs[4..4 + len];
            if !matches!((value.get(1), len), (Some(1), 8) | (Some(2), 20)) {
                return false;
            }
            mapped = true;
        }
        attrs = &attrs[4 + padded..];
    }
    mapped
}

async fn probe_target(
    entry: &ParsedProxy,
    (host, port): (&str, u16),
    deadline: Instant,
) -> std::result::Result<(), ProbeError> {
    let (mut control, relay) = timeout_at(deadline, open_association(entry))
        .await
        .map_err(|_| ProbeError::Deadline(None))??;
    let mut unexpected = false;
    let exchange = async {
        ensure!(relay.port() != 0, "invalid UDP relay port");
        let txid = rand::random();
        let packet = stun_request(host, port, &txid)?;
        let local = if relay.is_ipv6() {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        };
        let udp = UdpSocket::bind(local).await.context("UDP bind failed")?;
        udp.connect(relay)
            .await
            .context("UDP relay connect failed")?;
        if Instant::now() >= deadline {
            return Ok(false);
        }
        udp.send(&packet).await.context("UDP send failed")?;
        let mut response = vec![0; 65_535];
        while Instant::now() < deadline {
            let received = tokio::select! {
                biased;
                _ = control.read_u8() => return Err(anyhow!("SOCKS5 UDP control connection closed or sent unexpected data")),
                result = udp.recv(&mut response) => result.context("UDP receive failed")?,
            };
            if valid_stun_reply(&response[..received], &txid) {
                return Ok(Instant::now() < deadline);
            }
            unexpected = true;
        }
        Ok(false)
    };
    match timeout_at(deadline, exchange).await {
        Ok(Ok(true)) => Ok(()),
        Ok(Err(error)) => Err(ProbeError::Target(
            error.context(format!("STUN target {host}:{port}")),
        )),
        _ => {
            Err(ProbeError::Deadline(unexpected.then(|| {
                anyhow!("unexpected UDP payload from {host}:{port}")
            })))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use tokio::net::TcpListener;
    use tokio::time::timeout;

    const BUDGET: Duration = Duration::from_millis(900);
    const STAGGER: Duration = Duration::from_millis(120);

    async fn mock_proxy(host: IpAddr) -> (ParsedProxy, TcpListener) {
        let listener = TcpListener::bind((host, 0)).await.unwrap();
        let entry = parse_proxy(&format!("socks5://{}", listener.local_addr().unwrap())).unwrap();
        (entry, listener)
    }

    async fn run(
        probe: impl Future<Output = Result<u128>>,
        server: impl Future<Output = ()>,
    ) -> Result<u128> {
        timeout(Duration::from_secs(3), async {
            tokio::join!(probe, server).0
        })
        .await
        .expect("probe and mock proxy must both finish")
    }

    async fn greeting(listener: &TcpListener, method: u8) -> TcpStream {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut message = [0; 3];
        tcp.read_exact(&mut message).await.unwrap();
        assert_eq!(message, [5, 1, method]);
        tcp
    }

    async fn associate_request(tcp: &mut TcpStream) {
        let mut message = [0; 10];
        tcp.read_exact(&mut message).await.unwrap();
        assert_eq!(message, [5, 3, 0, 1, 0, 0, 0, 0, 0, 0]);
    }

    async fn expect_close(tcp: &mut TcpStream) {
        assert_eq!(tcp.read(&mut [0]).await.unwrap(), 0);
    }

    struct Relay {
        tcp: TcpStream,
        udp: UdpSocket,
        peer: SocketAddr,
        txid: [u8; 12],
    }

    impl Relay {
        async fn accept(
            listener: &TcpListener,
            advertised: IpAddr,
            target: (&str, u16),
            auth: bool,
        ) -> Self {
            let method = if auth { 2 } else { 0 };
            let mut tcp = greeting(listener, method).await;
            tcp.write_all(&[5, method]).await.unwrap();
            if auth {
                let mut credentials = [0; 11];
                tcp.read_exact(&mut credentials).await.unwrap();
                assert_eq!(&credentials, b"\x01\x04user\x04pass");
                tcp.write_all(&[1, 0]).await.unwrap();
            }
            associate_request(&mut tcp).await;
            let udp = UdpSocket::bind((listener.local_addr().unwrap().ip(), 0))
                .await
                .unwrap();
            let mut response = vec![5, 0, 0];
            match advertised {
                IpAddr::V4(ip) => {
                    response.push(1);
                    response.extend_from_slice(&ip.octets());
                }
                IpAddr::V6(ip) => {
                    response.push(4);
                    response.extend_from_slice(&ip.octets());
                }
            }
            response.extend_from_slice(&udp.local_addr().unwrap().port().to_be_bytes());
            tcp.write_all(&response[..4]).await.unwrap();
            tokio::task::yield_now().await;
            tcp.write_all(&response[4..]).await.unwrap();
            let mut packet = [0; 512];
            let (size, peer) = udp.recv_from(&mut packet).await.unwrap();
            let domain_end = 5 + target.0.len();
            assert_eq!(&packet[..5], &[0, 0, 0, 3, target.0.len() as u8]);
            assert_eq!(&packet[5..domain_end], target.0.as_bytes());
            assert_eq!(&packet[domain_end..domain_end + 2], &target.1.to_be_bytes());
            let stun = &packet[domain_end + 2..size];
            assert_eq!(stun.len(), 20);
            assert_eq!(&stun[..8], b"\x00\x01\x00\x00\x21\x12\xa4\x42");
            Self {
                tcp,
                udp,
                peer,
                txid: stun[8..20].try_into().unwrap(),
            }
        }

        fn expect_open(&self) {
            let error = self
                .tcp
                .try_read(&mut [0])
                .expect_err("control must be open and idle");
            assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        }

        async fn send(&self, packet: &[u8]) {
            self.udp.send_to(packet, self.peer).await.unwrap();
        }

        async fn expect_udp_closed(&self) {
            UdpSocket::bind(self.peer)
                .await
                .expect("probe released its UDP port");
        }
    }

    const MAPPED_V4: &[u8] = b"\x00\x20\x00\x08\x00\x01\x12\x34\x7f\x00\x00\x01";

    fn stun_reply(wrapper: &[u8], txid: &[u8; 12], attrs: &[u8]) -> Vec<u8> {
        let mut reply = wrapper.to_vec();
        reply.extend_from_slice(&[1, 1]);
        reply.extend_from_slice(&(attrs.len() as u16).to_be_bytes());
        reply.extend_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
        reply.extend_from_slice(txid);
        reply.extend_from_slice(attrs);
        reply
    }

    const IPV4_WRAPPER: &[u8] = b"\x00\x00\x00\x01\x7f\x00\x00\x01\x0d\x96";

    async fn two_relays(reply_from_first: bool) {
        let (entry, listener) = mock_proxy(Ipv4Addr::LOCALHOST.into()).await;
        let server = async {
            let mut first = Relay::accept(
                &listener,
                Ipv4Addr::UNSPECIFIED.into(),
                STUN_TARGETS[0],
                false,
            )
            .await;
            first.expect_open();
            let mut second = tokio::select! {
                biased;
                read = first.tcp.read_u8() => panic!("first control became readable while waiting for the second request: {read:?}"),
                relay = Relay::accept(&listener, Ipv4Addr::LOCALHOST.into(), STUN_TARGETS[1], false) => relay,
            };
            assert_ne!(first.peer, second.peer);
            assert_ne!(first.txid, second.txid);
            first.expect_open();
            second.expect_open();
            let winner = if reply_from_first { &first } else { &second };
            winner
                .send(&stun_reply(IPV4_WRAPPER, &winner.txid, MAPPED_V4))
                .await;
            tokio::join!(expect_close(&mut first.tcp), expect_close(&mut second.tcp));
            first.expect_udp_closed().await;
            second.expect_udp_closed().await;
        };
        let elapsed = run(
            probe_udp_with_targets(&entry, &STUN_TARGETS, STAGGER, BUDGET),
            server,
        )
        .await
        .unwrap();
        assert!(elapsed >= STAGGER.as_millis() && elapsed < BUDGET.as_millis());
    }

    #[tokio::test]
    async fn falls_back_to_a_second_association_when_first_is_silent() {
        two_relays(false).await;
    }

    #[tokio::test]
    async fn accepts_late_response_after_second_association_starts() {
        two_relays(true).await;
    }

    async fn probe_after_second_connection_drops(reply_from_first: bool) {
        let (entry, listener) = mock_proxy(Ipv4Addr::LOCALHOST.into()).await;
        let stagger = Duration::from_millis(200);
        let budget = Duration::from_millis(1600);
        let server = async {
            let mut first = Relay::accept(
                &listener,
                Ipv4Addr::LOCALHOST.into(),
                STUN_TARGETS[0],
                false,
            )
            .await;
            first.expect_open();
            let (second, _) = listener.accept().await.unwrap();
            drop(second);

            // Stay inside the serial cutover window: no third connection and no EOF on the first.
            assert!(timeout(stagger / 2, async {
                tokio::select! {
                    _ = listener.accept() => panic!("opened a third connection after the transport failure"),
                    result = first.tcp.read_u8() => panic!("first control became readable: {result:?}"),
                }
            }).await.is_err());
            first.expect_open();
            if reply_from_first {
                first
                    .send(&stun_reply(IPV4_WRAPPER, &first.txid, MAPPED_V4))
                    .await;
                expect_close(&mut first.tcp).await;
                first.expect_udp_closed().await;
            } else {
                drop(first.tcp);
                let mut third = timeout(
                    stagger,
                    Relay::accept(
                        &listener,
                        Ipv4Addr::LOCALHOST.into(),
                        STUN_TARGETS[2],
                        false,
                    ),
                )
                .await
                .expect("third association must start as soon as the first closes");
                third
                    .send(&stun_reply(IPV4_WRAPPER, &third.txid, MAPPED_V4))
                    .await;
                expect_close(&mut third.tcp).await;
                UdpSocket::bind(first.peer)
                    .await
                    .expect("probe released the first UDP port");
                third.expect_udp_closed().await;
            }
        };
        run(
            probe_udp_with_targets(&entry, &STUN_TARGETS, stagger, budget),
            server,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn second_connection_dropped_before_reply_preserves_first_association() {
        probe_after_second_connection_drops(true).await;
    }

    #[tokio::test]
    async fn serial_fallback_resumes_after_first_association_closes() {
        probe_after_second_connection_drops(false).await;
    }

    #[tokio::test]
    async fn serial_cutover_replaces_silent_session_within_budget() {
        let (entry, listener) = mock_proxy(Ipv4Addr::LOCALHOST.into()).await;
        let stagger = Duration::from_millis(200);
        let budget = Duration::from_millis(1500);
        let started = Instant::now();
        let server = async {
            let mut first = Relay::accept(
                &listener,
                Ipv4Addr::LOCALHOST.into(),
                STUN_TARGETS[0],
                false,
            )
            .await;
            first.expect_open();
            let (second, _) = listener.accept().await.unwrap();
            drop(second);
            timeout(stagger * 2, expect_close(&mut first.tcp))
                .await
                .expect("silent first association must be cut over");
            first.expect_udp_closed().await;
            let mut third = Relay::accept(
                &listener,
                Ipv4Addr::LOCALHOST.into(),
                STUN_TARGETS[2],
                false,
            )
            .await;
            third
                .send(&stun_reply(IPV4_WRAPPER, &third.txid, MAPPED_V4))
                .await;
            expect_close(&mut third.tcp).await;
            third.expect_udp_closed().await;
        };
        let elapsed = run(
            probe_udp_with_targets(&entry, &STUN_TARGETS, stagger, budget),
            server,
        )
        .await
        .unwrap();
        assert!(started.elapsed() >= stagger);
        assert!(started.elapsed() < budget);
        assert!(elapsed < budget.as_millis());
    }

    #[tokio::test]
    async fn first_connection_dropped_before_reply_does_not_retry() {
        let (entry, listener) = mock_proxy(Ipv4Addr::LOCALHOST.into()).await;
        let server = async {
            let first = greeting(&listener, 0).await;
            drop(first);
        };
        let error = run(probe_udp(&entry, 900), server).await.unwrap_err();
        assert!(error.to_string().contains("greeting read failed"));
        assert!(timeout(Duration::from_millis(40), listener.accept())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn second_association_refusal_closes_the_first_association() {
        let (entry, listener) = mock_proxy(Ipv4Addr::LOCALHOST.into()).await;
        let server = async {
            let mut first = Relay::accept(
                &listener,
                Ipv4Addr::LOCALHOST.into(),
                STUN_TARGETS[0],
                false,
            )
            .await;
            let mut second = greeting(&listener, 0).await;
            first.expect_open();
            second.write_all(&[5, 0]).await.unwrap();
            associate_request(&mut second).await;
            second.write_all(&[5, 7, 0, 1]).await.unwrap();
            timeout(Duration::from_millis(400), async {
                tokio::join!(expect_close(&mut first.tcp), expect_close(&mut second));
            })
            .await
            .expect("protocol refusal must promptly close both controls");
            first.expect_udp_closed().await;
        };
        let started = Instant::now();
        let error = run(
            probe_udp_with_targets(
                &entry,
                &STUN_TARGETS,
                Duration::from_millis(150),
                Duration::from_secs(3),
            ),
            server,
        )
        .await
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(error.to_string().contains("UDP_ASSOCIATE refused"));
        assert!(timeout(Duration::from_millis(40), listener.accept())
            .await
            .is_err());
    }

    #[test]
    fn mapped_relay_address_and_fallback_resolve_to_native_ipv4() {
        let port = 3478;
        let mapped = IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped());
        let expected = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port);
        let explicit = resolve_udp_relay(SocketAddr::new(mapped, port), || {
            panic!("an explicit relay must not use the TCP peer")
        })
        .unwrap();
        assert!(explicit.is_ipv4());
        assert_eq!(explicit, expected);

        let peer = SocketAddr::new(mapped, 1080);
        for unspecified in [Ipv4Addr::UNSPECIFIED.into(), Ipv6Addr::UNSPECIFIED.into()] {
            let relay = resolve_udp_relay(SocketAddr::new(unspecified, port), || Ok(peer)).unwrap();
            assert!(relay.is_ipv4());
            assert_eq!(relay, expected);
        }
    }

    #[tokio::test]
    async fn ipv4_mapped_ipv6_relay_uses_a_native_ipv4_socket() {
        let (entry, listener) = mock_proxy(Ipv4Addr::LOCALHOST.into()).await;
        let server = async {
            let advertised = Ipv4Addr::LOCALHOST.to_ipv6_mapped().into();
            let mut relay = Relay::accept(&listener, advertised, STUN_TARGETS[0], false).await;
            assert_eq!(relay.peer.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
            relay
                .send(&stun_reply(IPV4_WRAPPER, &relay.txid, MAPPED_V4))
                .await;
            expect_close(&mut relay.tcp).await;
            relay.expect_udp_closed().await;
        };
        run(probe_udp(&entry, 900), server).await.unwrap();
    }

    #[tokio::test]
    async fn rejects_malformed_packets_and_keeps_listening() {
        for recover in [false, true] {
            let (entry, listener) = mock_proxy(Ipv4Addr::LOCALHOST.into()).await;
            let server = async {
                let mut relay = Relay::accept(
                    &listener,
                    Ipv4Addr::LOCALHOST.into(),
                    STUN_TARGETS[0],
                    false,
                )
                .await;
                let mut wrong = relay.txid;
                wrong[0] ^= 1;
                let valid = stun_reply(IPV4_WRAPPER, &relay.txid, MAPPED_V4);
                let mut extra = valid.clone();
                extra.extend_from_slice(&[0; 4]);
                let mut fragmented = valid.clone();
                fragmented[2] = 1;
                for packet in [
                    stun_reply(IPV4_WRAPPER, &wrong, MAPPED_V4),
                    stun_reply(IPV4_WRAPPER, &relay.txid, &[]),
                    extra,
                    fragmented,
                    stun_reply(IPV4_WRAPPER, &relay.txid, &[0, 32, 0, 8]),
                    stun_reply(IPV4_WRAPPER, &relay.txid, &[0, 1, 0, 4, 0, 1, 0, 0]),
                ] {
                    assert!(!valid_stun_reply(&packet, &relay.txid));
                    relay.send(&packet).await;
                }
                if recover {
                    relay
                        .send(&stun_reply(
                            b"\x00\x00\x00\x03\x01x\x0d\x96",
                            &relay.txid,
                            MAPPED_V4,
                        ))
                        .await;
                }
                expect_close(&mut relay.tcp).await;
            };
            let outcome = run(
                probe_udp_with_targets(
                    &entry,
                    &STUN_TARGETS[..1],
                    STAGGER,
                    Duration::from_millis(300),
                ),
                server,
            )
            .await;
            if recover {
                assert!(outcome.is_ok());
            } else {
                assert!(outcome
                    .unwrap_err()
                    .to_string()
                    .contains("unexpected UDP payload"));
            }
        }
    }

    #[tokio::test]
    async fn proxy_rejections_close_after_one_connection() {
        for (hello, auth, association, expected) in [
            ([4, 0], None, None, "not SOCKS5"),
            ([5, 2], None, None, "authentication method rejected"),
            ([5, 2], Some([1, 1]), None, "auth failed"),
            ([5, 2], Some([2, 0]), None, "auth failed"),
            ([5, 0], None, Some([5, 7, 0, 1]), "UDP_ASSOCIATE refused"),
            (
                [5, 0],
                None,
                Some([4, 0, 0, 1]),
                "invalid SOCKS5 UDP_ASSOCIATE",
            ),
            ([5, 0], None, Some([5, 0, 0, 3]), "unsupported ATYP"),
        ] {
            let (mut entry, listener) = mock_proxy(Ipv4Addr::LOCALHOST.into()).await;
            if auth.is_some() {
                entry.username = "a".into();
                entry.password = "b".into();
            }
            let server = async {
                let mut tcp = greeting(&listener, if auth.is_some() { 2 } else { 0 }).await;
                tcp.write_all(&hello).await.unwrap();
                if let Some(auth) = auth {
                    let mut credentials = [0; 5];
                    tcp.read_exact(&mut credentials).await.unwrap();
                    assert_eq!(&credentials, b"\x01\x01a\x01b");
                    tcp.write_all(&auth).await.unwrap();
                }
                if let Some(association) = association {
                    associate_request(&mut tcp).await;
                    tcp.write_all(&association).await.unwrap();
                }
                expect_close(&mut tcp).await;
            };
            let error = run(probe_udp(&entry, 1200), server).await.unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
            assert!(timeout(Duration::from_millis(40), listener.accept())
                .await
                .is_err());
        }
    }

    #[tokio::test]
    async fn target_failure_bypasses_stagger() {
        let (entry, listener) = mock_proxy(Ipv4Addr::LOCALHOST.into()).await;
        let server = async {
            let mut first = greeting(&listener, 0).await;
            first.write_all(&[5, 0]).await.unwrap();
            associate_request(&mut first).await;
            first
                .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
                .await
                .unwrap();
            expect_close(&mut first).await;
            let mut second = Relay::accept(
                &listener,
                Ipv4Addr::LOCALHOST.into(),
                STUN_TARGETS[1],
                false,
            )
            .await;
            second
                .send(&stun_reply(IPV4_WRAPPER, &second.txid, MAPPED_V4))
                .await;
            expect_close(&mut second.tcp).await;
        };
        run(
            probe_udp_with_targets(&entry, &STUN_TARGETS, BUDGET * 2, BUDGET),
            server,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn accepts_credentials_and_ipv6_relays() {
        for advertised in [Ipv6Addr::LOCALHOST, Ipv6Addr::UNSPECIFIED] {
            let (mut entry, listener) = mock_proxy(Ipv6Addr::LOCALHOST.into()).await;
            entry.username = "user".into();
            entry.password = "pass".into();
            let server = async {
                let mut relay =
                    Relay::accept(&listener, advertised.into(), STUN_TARGETS[0], true).await;
                let mut wrapper = vec![0, 0, 0, 4];
                wrapper.extend_from_slice(&Ipv6Addr::LOCALHOST.octets());
                wrapper.extend_from_slice(&3478u16.to_be_bytes());
                let mut attrs = vec![0, 1, 0, 20, 0, 2, 0x12, 0x34];
                attrs.extend_from_slice(&Ipv6Addr::LOCALHOST.octets());
                relay.send(&stun_reply(&wrapper, &relay.txid, &attrs)).await;
                expect_close(&mut relay.tcp).await;
            };
            run(probe_udp(&entry, 1200), server).await.unwrap();
        }
    }

    #[tokio::test]
    async fn single_deadline_closes_all_connections_even_when_handshake_stalls() {
        let (entry, listener) = mock_proxy(Ipv4Addr::LOCALHOST.into()).await;
        let started = Instant::now();
        let server = async {
            let mut first = Relay::accept(
                &listener,
                Ipv4Addr::LOCALHOST.into(),
                STUN_TARGETS[0],
                false,
            )
            .await;
            let mut second = greeting(&listener, 0).await;
            second.write_all(&[5]).await.unwrap();
            let mut third = greeting(&listener, 0).await;
            tokio::join!(
                expect_close(&mut first.tcp),
                expect_close(&mut second),
                expect_close(&mut third)
            );
            first.expect_udp_closed().await;
        };
        let error = run(probe_udp(&entry, 450), server).await.unwrap_err();
        assert!(error.to_string().contains("timed out"));
        assert!(
            (Duration::from_millis(400)..Duration::from_millis(700)).contains(&started.elapsed())
        );
    }

    #[tokio::test]
    async fn invalid_input_is_rejected_before_connecting() {
        let (mut entry, listener) = mock_proxy(Ipv4Addr::LOCALHOST.into()).await;
        assert!(probe_udp(&entry, 0)
            .await
            .unwrap_err()
            .to_string()
            .contains("positive"));
        entry.scheme = ProxyScheme::Http;
        assert!(probe_udp(&entry, 900)
            .await
            .unwrap_err()
            .to_string()
            .contains("only supported for SOCKS5"));
        entry.scheme = ProxyScheme::Socks5;
        entry.password = "password".into();
        assert!(probe_udp(&entry, 900)
            .await
            .unwrap_err()
            .to_string()
            .contains("requires a username"));
        entry.username = "é".repeat(128);
        assert!(probe_udp(&entry, 900)
            .await
            .unwrap_err()
            .to_string()
            .contains("255 bytes"));
        entry.username = "a".into();
        entry.password = "p".repeat(256);
        assert!(probe_udp(&entry, 900)
            .await
            .unwrap_err()
            .to_string()
            .contains("255 bytes"));
        assert!(timeout(Duration::from_millis(40), listener.accept())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn connection_failure_reports_proxy_error() {
        let (entry, listener) = mock_proxy(Ipv4Addr::LOCALHOST.into()).await;
        drop(listener);
        // Windows can take about one second to reject a closed loopback port.
        // Keep the fallback beyond the probe budget to isolate the connect error.
        let budget = Duration::from_secs(3);
        let error = probe_udp_with_targets(&entry, &STUN_TARGETS, budget, budget)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("connect failed"), "{error:#}");
    }
}
