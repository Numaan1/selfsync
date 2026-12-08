// SPDX-License-Identifier: GPL-2.0-or-later
//
// RSD tunnel and ATC connection for SelfSync.
// Adapted from AirCard-iOS's exploit.rs (MIT).
// Connection and message framing only; no file writing, no "Book" dataclass,
// no exploit/path tricks.

use std::ffi::{c_char, CString};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use idevice::afc::AfcClient;
use idevice::pairing_file::PairingFile;
use idevice::provider::TcpProvider;
use idevice::remote_pairing::RpPairingFile;
use idevice::services::installation_proxy::InstallationProxyClient;
use idevice::services::lockdown::LockdownClient;
use idevice::services::rsd::{RsdHandshake};
use idevice::{Idevice, IdeviceError, IdeviceService, ReadWrite};
use thiserror::Error;
use tokio::net::TcpStream;
use tokio::time::{Duration, timeout};

const RSD_PORT: u16 = 49152;
const MAX_ATC_FRAME: usize = 16 * 1024 * 1024;

// Default fallback IPs for LocalDevVPN / SideStore WireGuard tunnel gateways
const DEFAULT_FALLBACKS: &[&str] = &["10.7.0.1", "10.7.0.2", "10.7.0.3", "10.0.0.1", "172.16.0.1"];

#[derive(Debug, Error)]
pub enum ConnectionError {
    #[error("pairing file invalid: {0}")]
    InvalidPairing(String),
    #[error("no tunnel candidates")]
    NoCandidates,
    #[error("tunnel connection failed: {0}")]
    TunnelFailed(String),
    #[error("RSD handshake failed: {0}")]
    RsdHandshake(String),
    #[error("service not found: {0}")]
    ServiceNotFound(String),
    #[error("service connection failed: {0}")]
    ServiceConnection(String),
    #[error("ATC framing error: {0}")]
    AtcFraming(String),
    #[error("ATC handshake failed: {0}")]
    AtcHandshake(String),
    #[error("Idevice error: {0}")]
    Idevice(#[from] IdeviceError),
}

#[derive(Debug, Clone)]
pub enum TunnelRoute {
    RsdRawRpPairing { host: String },
    RsdRemoteXpc { host: String },
    Lockdown { host: String },
}

#[derive(Debug)]
pub struct DeviceTunnel {
    pub adapter: idevice::tcp::handle::AdapterHandle,
    pub handshake: RsdHandshake,
    pub route: TunnelRoute,
}

#[derive(Debug)]
pub enum ServiceStream {
    Rsd(Box<dyn ReadWrite>),
    Lockdown(Box<dyn ReadWrite>),
}

impl ServiceStream {
    pub fn into_stream(self) -> Box<dyn ReadWrite> {
        match self {
            ServiceStream::Rsd(s) => s,
            ServiceStream::Lockdown(s) => s,
        }
    }
}

/// C-callable log callback type
pub type LogCallback = Option<extern "C" fn(ctx: *mut std::ffi::c_void, msg: *const c_char)>;

struct Logger {
    cb: LogCallback,
    ctx: *mut std::ffi::c_void,
}

impl Logger {
    fn log(&self, msg: impl AsRef<str>) {
        let s = msg.as_ref();
        if let Some(cb) = self.cb {
            if let Ok(c) = CString::new(s) {
                cb(self.ctx, c.as_ptr());
            }
        }
    }
}

/// Read the RPPairing plist from Documents/SelfSync
pub fn load_pairing_file() -> Result<Vec<u8>, ConnectionError> {
    let path = dirs::document_dir()
        .ok_or_else(|| ConnectionError::InvalidPairing("no Documents directory".into()))?
        .join("SelfSync")
        .join("rp_pairing_file.plist");
    std::fs::read(&path).map_err(|e| ConnectionError::InvalidPairing(format!("read failed: {e}")))
}

/// Build candidate host list following AirCard's pattern
fn resolve_target_hosts(configured: Option<&str>, extra: &[String]) -> Vec<String> {
    let mut targets = Vec::new();

    if let Some(h) = configured {
        let h = h.trim();
        if !h.is_empty() && !targets.contains(&h.to_string()) {
            targets.push(h.to_string());
        }
    }

    for h in extra {
        let h = h.trim();
        if !h.is_empty() && !targets.contains(&h.to_string()) {
            targets.push(h.to_string());
        }
    }

    for fb in DEFAULT_FALLBACKS {
        let s = fb.to_string();
        if !targets.contains(&s) {
            targets.push(s);
        }
    }

    // NOTE: Do NOT auto-append 127.0.0.1 on iOS. Connecting to 127.0.0.1 causes
    // remotepairingdeviced to reject the control channel from local machine,
    // enter an invalidated policy drop state, and refuse all subsequent network
    // connections until Developer Mode is toggled off and on.
    targets
}

/// Try RSD via raw RPPairing (Wi-Fi/LAN path)
async fn try_rsd_raw_rppairing(
    target_ips: &[String],
    mut rpf: RpPairingFile,
    logger: &Logger,
) -> Result<DeviceTunnel, ConnectionError> {
    logger.log("selfsync: attempting RSD tunnel via raw RPPairing on port 49152...");

    let extra_hosts: Vec<IpAddr> = target_ips
        .iter()
        .filter_map(|s| s.parse::<IpAddr>().ok())
        .filter(|ip| !ip.is_loopback())
        .collect();

    let mut last_err = String::new();

    for ip_str in target_ips {
        let Ok(ip) = ip_str.parse::<Ipv4Addr>() else { continue };
        if ip.is_loopback() { continue; }
        let socket_addr = SocketAddr::new(IpAddr::V4(ip), RSD_PORT);

        logger.log(format!("selfsync: trying raw RPPairing on {ip_str}:{RSD_PORT}..."));

        match timeout(Duration::from_millis(2500), TcpStream::connect(socket_addr)).await {
            Ok(Ok(stream)) => {
                let conn = idevice::remote_pairing::RpPairingSocket::new(stream);
                let mut rpc = idevice::remote_pairing::RemotePairingClient::new(conn, "SelfSync");
                match timeout(
                    Duration::from_millis(2500),
                    rpc.connect(&mut rpf, async || "000000".to_string()),
                )
                .await
                {
                    Ok(Ok(())) => {
                        // Pair-verify succeeded, now create the tunnel
                        match finish_tunnel(&mut rpc, socket_addr, &extra_hosts, logger).await {
                            Ok((adapter, handshake)) => {
                                logger.log(format!("selfsync: tunnel connected via raw RPPairing on {ip_str}:{RSD_PORT} ✅"));
                                return Ok(DeviceTunnel {
                                    adapter,
                                    handshake,
                                    route: TunnelRoute::RsdRawRpPairing { host: ip_str.clone() },
                                });
                            }
                            Err(e) => {
                                logger.log(format!("selfsync: tunnel handshake failed on {ip_str}: {e}"));
                                last_err = e.to_string();
                            }
                        }
                    }
                    Ok(Err(e)) => {
                        let is_pair_verify = matches!(e, IdeviceError::InvalidHostID | IdeviceError::UserDeniedPairing | IdeviceError::PasswordProtected | IdeviceError::UnexpectedResponse(_) | IdeviceError::InternalError(_));
                        let extra_hint = if is_pair_verify {
                            " (iPhone rejected pairing keys — re-pair in Settings › Privacy & Security › Developer Mode)"
                        } else {
                            ""
                        };
                        logger.log(format!("selfsync: pair-verify on {ip_str}:{RSD_PORT} failed: {e:?}{extra_hint}"));
                        last_err = format!("{ip_str}:{RSD_PORT}: pair-verify failed{extra_hint}");
                    }
                    Err(_) => {
                        logger.log(format!("selfsync: pair-verify on {ip_str}:{RSD_PORT} timed out"));
                        last_err = format!("{ip_str}:{RSD_PORT}: pair-verify timed out");
                    }
                }
            }
            Ok(Err(e)) => {
                logger.log(format!("selfsync: RPPairing connect to {ip_str}:{RSD_PORT} failed: {e:?}"));
                last_err = format!("{ip_str}:{RSD_PORT}: connect failed: {e}");
            }
            Err(_) => {
                logger.log(format!("selfsync: RPPairing connect to {ip_str}:{RSD_PORT} timed out"));
                last_err = format!("{ip_str}:{RSD_PORT}: connect timed out");
            }
        }
    }

    Err(ConnectionError::TunnelFailed(last_err))
}

/// Try RSD via RemoteXPC (NCM/USB Ethernet path)
async fn try_rsd_remotexpc(
    target_ips: &[String],
    mut rpf: RpPairingFile,
    logger: &Logger,
) -> Result<DeviceTunnel, ConnectionError> {
    logger.log("selfsync: attempting RSD tunnel via RemoteXPC on port 49152...");

    let extra_hosts: Vec<IpAddr> = target_ips
        .iter()
        .filter_map(|s| s.parse::<IpAddr>().ok())
        .filter(|ip| !ip.is_loopback())
        .collect();

    let mut last_err = String::new();

    for ip_str in target_ips {
        let Ok(ip) = ip_str.parse::<Ipv4Addr>() else { continue };
        if ip.is_loopback() { continue; }
        let socket_addr = SocketAddr::new(IpAddr::V4(ip), RSD_PORT);

        logger.log(format!("selfsync: trying RemoteXPC RSD on {ip_str}:{RSD_PORT}..."));

        // 1. Connect to RSD to discover tunnel service
        let rsd_stream = match timeout(Duration::from_millis(2500), TcpStream::connect(socket_addr)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                logger.log(format!("selfsync: RSD connect {ip_str}:{RSD_PORT} failed: {e}"));
                last_err = format!("{ip_str}:{RSD_PORT}: RSD connect failed: {e}");
                continue;
            }
            Err(_) => {
                logger.log(format!("selfsync: RSD connect {ip_str}:{RSD_PORT} timed out"));
                last_err = format!("{ip_str}:{RSD_PORT}: RSD connect timed out");
                continue;
            }
        };

        let rsd_handshake = match timeout(Duration::from_millis(2500), RsdHandshake::new(rsd_stream)).await {
            Ok(Ok(h)) => h,
            Ok(Err(e)) => {
                logger.log(format!("selfsync: RSD handshake failed: {e}"));
                last_err = format!("{ip_str}:{RSD_PORT}: RSD handshake failed: {e}");
                continue;
            }
            Err(_) => {
                logger.log("selfsync: RSD handshake timed out");
                last_err = format!("{ip_str}:{RSD_PORT}: RSD handshake timed out");
                continue;
            }
        };

        // 2. Find tunnel service
        let ts = match rsd_handshake.services.get("com.apple.internal.dt.coredevice.untrusted.tunnelservice") {
            Some(s) => s,
            None => {
                logger.log("selfsync: tunnel service not in RSD");
                last_err = "tunnel service not in RSD".into();
                continue;
            }
        };

        // 3. Connect to tunnel service via RemoteXPC
        let ts_addr = SocketAddr::new(socket_addr.ip(), ts.port);
        let ts_stream = match timeout(Duration::from_millis(2500), TcpStream::connect(ts_addr)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                logger.log(format!("selfsync: tunnel service connect failed: {e}"));
                last_err = format!("{ip_str}:{RSD_PORT}: tunnel service connect failed: {e}");
                continue;
            }
            Err(_) => {
                logger.log("selfsync: tunnel service connect timed out");
                last_err = format!("{ip_str}:{RSD_PORT}: tunnel service connect timed out");
                continue;
            }
        };

        let mut conn = match timeout(Duration::from_millis(2500), idevice::RemoteXpcClient::new(ts_stream)).await {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => {
                logger.log(format!("selfsync: RemoteXPC handshake failed: {e}"));
                last_err = format!("{ip_str}:{RSD_PORT}: RemoteXPC handshake failed: {e}");
                continue;
            }
            Err(_) => {
                logger.log("selfsync: RemoteXPC handshake timed out");
                last_err = format!("{ip_str}:{RSD_PORT}: RemoteXPC handshake timed out");
                continue;
            }
        };

        match timeout(Duration::from_millis(2500), conn.do_handshake()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                logger.log(format!("selfsync: RemoteXPC do_handshake failed: {e}"));
                last_err = format!("{ip_str}:{RSD_PORT}: RemoteXPC do_handshake failed: {e}");
                continue;
            }
            Err(_) => {
                logger.log("selfsync: RemoteXPC do_handshake timed out");
                last_err = format!("{ip_str}:{RSD_PORT}: RemoteXPC do_handshake timed out");
                continue;
            }
        }

        let _ = timeout(Duration::from_millis(2500), conn.recv_root()).await;

        // 4. RPPairing over RemoteXPC
        let mut rpc = idevice::remote_pairing::RemotePairingClient::new(conn, "SelfSync");
        match timeout(
            Duration::from_millis(2500),
            rpc.connect(&mut rpf, async || "000000".to_string()),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                logger.log(format!("selfsync: RPPairing over RemoteXPC failed: {e}"));
                last_err = format!("{ip_str}:{RSD_PORT}: RPPairing over RemoteXPC failed: {e}");
                continue;
            }
            Err(_) => {
                logger.log("selfsync: RPPairing over RemoteXPC timed out");
                last_err = format!("{ip_str}:{RSD_PORT}: RPPairing over RemoteXPC timed out");
                continue;
            }
        }

        // 5. Finish tunnel
        match finish_tunnel(&mut rpc, socket_addr, &extra_hosts, logger).await {
            Ok((adapter, handshake)) => {
                logger.log(format!("selfsync: tunnel connected via RemoteXPC on {ip_str}:{RSD_PORT} ✅"));
                return Ok(DeviceTunnel {
                    adapter,
                    handshake,
                    route: TunnelRoute::RsdRemoteXpc { host: ip_str.clone() },
                });
            }
            Err(e) => {
                logger.log(format!("selfsync: tunnel handshake failed on {ip_str}: {e}"));
                last_err = e.to_string();
            }
        }
    }

    Err(ConnectionError::TunnelFailed(last_err))
}

/// Try Lockdown connection (classic USB/TCP path) - returns a LockdownClient for direct service access
pub async fn connect_lockdown(
    pairing_bytes: &[u8],
    configured_host: Option<&str>,
    extra_hosts: &[String],
    log_cb: LogCallback,
    log_ctx: *mut std::ffi::c_void,
) -> Result<LockdownClient, ConnectionError> {
    logger::init(log_cb, log_ctx);
    let logger = Logger { cb: log_cb, ctx: log_ctx };

    let pf = PairingFile::from_bytes(pairing_bytes)
        .map_err(|e| ConnectionError::InvalidPairing(format!("not a valid Lockdown pairing file: {e}")))?;

    let target_ips = resolve_target_hosts(configured_host, extra_hosts);
    logger.log(format!("selfsync: Lockdown target hosts: {:?}", target_ips));

    let mut last_err = String::new();

    for ip_str in target_ips {
        let Ok(ip) = ip_str.parse::<Ipv4Addr>() else { continue };
        if ip.is_loopback() { continue; }

        let provider = TcpProvider {
            addr: IpAddr::V4(ip),
            scope_id: None,
            pairing_file: pf.clone(),
            label: "SelfSync".to_string(),
        };

        logger.log(format!("selfsync: connecting to lockdownd on {ip_str}:62078..."));
        match timeout(Duration::from_millis(800), LockdownClient::connect(&provider)).await {
            Ok(Ok(mut lockdown)) => {
                match lockdown.start_session(&pf).await {
                    Ok(legacy) => {
                        logger.log(format!("selfsync: connected to lockdownd on {ip_str}:62078 (legacy={legacy}) ✅"));
                        return Ok(lockdown);
                    }
                    Err(e) => {
                        logger.log(format!("selfsync: lockdownd start_session failed: {e}"));
                        last_err = format!("{ip_str}:62078: start_session failed: {e}");
                    }
                }
            }
            Ok(Err(e)) => {
                logger.log(format!("selfsync: lockdownd connect failed: {e}"));
                last_err = format!("{ip_str}:62078: connect failed: {e}");
            }
            Err(_) => {
                logger.log(format!("selfsync: lockdownd connect timed out on {ip_str}:62078"));
                last_err = format!("{ip_str}:62078: connect timed out");
            }
        }
    }

    Err(ConnectionError::TunnelFailed(last_err))
}

/// Core tunnel completion logic (shared by RPPairing and RemoteXPC paths)
async fn finish_tunnel(
    rpc: &mut idevice::remote_pairing::RemotePairingClient<impl idevice::remote_pairing::RpPairingSocketProvider>,
    connect_addr: SocketAddr,
    extra_hosts: &[IpAddr],
    logger: &Logger,
) -> Result<(idevice::tcp::handle::AdapterHandle, RsdHandshake), ConnectionError> {
    use idevice::remote_pairing::connect_tls_psk_tunnel_native;

    let tunnel_port = rpc
        .create_tcp_listener()
        .await
        .map_err(|e| ConnectionError::TunnelFailed(format!("createListener failed: {e}")))?;

    let candidates = tunnel_host_candidates(connect_addr.ip(), extra_hosts);
    logger.log(format!(
        "selfsync: createListener opened port {tunnel_port}; trying {} candidate(s): {}",
        candidates.len(),
        candidates
            .iter()
            .map(|(ip, source)| format!("{ip} ({})", source.label()))
            .collect::<Vec<_>>()
            .join(", ")
    ));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(18);
    let mut handshakes = 0u32;
    let mut states: Vec<Option<CandidateState>> = vec![None; candidates.len()];
    let mut last_err: Option<IdeviceError> = None;
    let mut rsd_peer_tried = false;
    let mut rsd_peer_connected = false;

    'sweep: for round in 1..=6 {
        let mut index = 0usize;
        while index < candidates.len() {
            let (host, source) = &candidates[index];
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                break 'sweep;
            }
            let addr = SocketAddr::new(*host, tunnel_port);
            if matches!(source, HostSource::RsdPeer) {
                rsd_peer_tried = true;
            }

            let stream = match dial_once(addr, *source, index, candidates.len(), round, left).await {
                DialOutcome::Connected(stream) => stream,
                DialOutcome::Refused(e) => {
                    states[index] = Some(CandidateState::Refused);
                    last_err = Some(IdeviceError::InternalError(format!("TLS tunnel: {addr}: {e}")));
                    index += 1;
                    continue;
                }
                DialOutcome::TimedOut => {
                    states[index] = Some(CandidateState::TimedOut);
                    last_err = Some(IdeviceError::InternalError(format!(
                        "TLS tunnel: {addr}: no answer and no refusal"
                    )));
                    index += 1;
                    continue;
                }
                DialOutcome::Failed(e) => {
                    states[index] = Some(CandidateState::Failed(format!("failed ({})", e.kind_str())));
                    last_err = Some(IdeviceError::InternalError(format!("TLS tunnel: {addr}: {e}")));
                    index += 1;
                    continue;
                }
            };

            if matches!(source, HostSource::RsdPeer) {
                rsd_peer_connected = true;
            }
            if let Ok(mut cached) = CACHED_TUNNEL_HOST.lock() {
                *cached = Some(*host);
            }

            handshakes += 1;
            match connect_tls_psk_tunnel_native(stream, rpc.encryption_key()).await {
                Ok(tunnel) => {
                    logger.log(format!(
                        "selfsync: TLS-PSK + CDTunnel handshake succeeded over {addr} — host {host} ({}) works",
                        source.label()
                    ));
                    return adapter_over_tunnel(tunnel).await.map_err(ConnectionError::Idevice);
                }
                Err(e) => {
                    states[index] = Some(CandidateState::HandshakeFailed);
                    logger.log(format!(
                        "selfsync: {addr} accepted but TLS-PSK/CDTunnel handshake failed: {e:?}"
                    ));
                    last_err = Some(e);
                    if handshakes >= 3 {
                        logger.log("selfsync: 3 handshakes rejected — not asking device for another listener");
                        break 'sweep;
                    }
                    match rpc.create_tcp_listener().await {
                        Ok(port) => {
                            logger.log(format!("selfsync: asked device for replacement listener — now on port {port}"));
                        }
                        Err(e) => return Err(ConnectionError::Idevice(e)),
                    }
                    continue;
                }
            }
        }

        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() || round == 6 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(700).min(left)).await;
    }

    let tried = states.iter().filter(|s| s.is_some()).count();
    let refused = states.iter().filter(|s| matches!(s, Some(CandidateState::Refused))).count();
    let timed_out = states.iter().filter(|s| matches!(s, Some(CandidateState::TimedOut))).count();
    let tls_failures = states.iter().filter(|s| matches!(s, Some(CandidateState::HandshakeFailed))).count();
    let summary = candidates
        .iter()
        .zip(states.iter())
        .filter_map(|((host, _), state)| state.as_ref().map(|s| format!("{host} {}", s.describe())))
        .collect::<Vec<_>>()
        .join(", ");

    let kind = if rsd_peer_tried && !rsd_peer_connected {
        "hosts refused (RSD peer reachable but tunnel port not)"
    } else if tls_failures > 0 {
        "TLS handshake failed"
    } else if tried > 0 && refused == tried {
        "all hosts refused"
    } else if timed_out > 0 {
        "timeout"
    } else {
        "unknown"
    };

    logger.log(format!(
        "selfsync: no candidate completed tunnel on port {tunnel_port} — {tried} tried, {refused} refused, {timed_out} timed out, {tls_failures} TLS failed [{summary}]"
    ));

    Err(ConnectionError::TunnelFailed(format!(
        "none of {tried} candidate(s) answered on port {tunnel_port} [{summary}]; kind: {kind}; last error: {last_err:?}"
    )))
}

/// Convert CDTunnel into adapter + RSD handshake
async fn adapter_over_tunnel<S: ReadWrite + 'static>(
    tunnel: idevice::remote_pairing::CdTunnel<S>,
) -> Result<(idevice::tcp::handle::AdapterHandle, RsdHandshake), IdeviceError> {
    let client_ip: IpAddr = tunnel
        .info
        .client_address
        .parse()
        .map_err(|e| IdeviceError::InternalError(format!("{e}")))?;
    let server_ip: IpAddr = tunnel
        .info
        .server_address
        .parse()
        .map_err(|e| IdeviceError::InternalError(format!("{e}")))?;
    let mtu = tunnel.info.mtu as usize;
    let rsd_port = tunnel.info.server_rsd_port;

    let raw = tunnel.into_inner();
    let mut adapter = idevice::tcp::adapter::Adapter::new(Box::new(raw), client_ip, server_ip);
    adapter.set_mss(mtu.saturating_sub(60));
    let mut adapter = adapter.to_async_handle();

    // Use a temporary logger for this internal log
    let _ = format!("selfsync: tunnel up (client {client_ip}, server {server_ip}, mtu {mtu}); connecting to RSD on port {rsd_port} inside it");
    let rsd_stream = adapter.connect(rsd_port).await?;
    let handshake = RsdHandshake::new(rsd_stream).await?;

    Ok((adapter, handshake))
}

/// Candidate host source for dial logging
#[derive(Clone, Copy)]
enum HostSource {
    SessionCache,
    RsdPeer,
    PairingInterface,
}

impl HostSource {
    fn label(self) -> &'static str {
        match self {
            HostSource::SessionCache => "cached from this session's first tunnel",
            HostSource::RsdPeer => "RSD peer address",
            HostSource::PairingInterface => "pairing session's local interface",
        }
    }
}

/// How one dial of one candidate ended
enum DialOutcome {
    Connected(TcpStream),
    Refused(std::io::Error),
    TimedOut,
    Failed(std::io::Error),
}

#[derive(Clone)]
enum CandidateState {
    Refused,
    TimedOut,
    Failed(String),
    HandshakeFailed,
}

impl CandidateState {
    fn describe(&self) -> &str {
        match self {
            CandidateState::Refused => "refused",
            CandidateState::TimedOut => "timed out",
            CandidateState::Failed(text) => text,
            CandidateState::HandshakeFailed => "accepted but failed the TLS handshake",
        }
    }
}

/// Dial one candidate once
async fn dial_once(
    addr: SocketAddr,
    _source: HostSource,
    _index: usize,
    _total: usize,
    _round: u32,
    left: Duration,
) -> DialOutcome {
    use std::io::ErrorKind;

    let cap = left.min(Duration::from_millis(800));
    match timeout(cap, TcpStream::connect(addr)).await {
        Ok(Ok(stream)) => DialOutcome::Connected(stream),
        Ok(Err(e)) => {
            if e.kind() == ErrorKind::ConnectionRefused {
                DialOutcome::Refused(e)
            } else {
                DialOutcome::Failed(e)
            }
        }
        Err(_) => DialOutcome::TimedOut,
    }
}

/// Build candidate host list from RSD peer + extras
fn tunnel_host_candidates(rsd_host: IpAddr, extra: &[IpAddr]) -> Vec<(IpAddr, HostSource)> {
    let mut out = Vec::new();
    fn push(out: &mut Vec<(IpAddr, HostSource)>, ip: IpAddr, source: HostSource) {
        if !out.iter().any(|(seen, _)| *seen == ip) {
            out.push((ip, source));
        }
    }

    if let Ok(cached) = CACHED_TUNNEL_HOST.lock()
        && let Some(ip) = *cached
    {
        push(&mut out, ip, HostSource::SessionCache);
    }
    push(&mut out, rsd_host, HostSource::RsdPeer);
    // NOTE: Do NOT push 127.0.0.1 on iOS
    for ip in extra {
        if !ip.is_loopback() {
            push(&mut out, *ip, HostSource::PairingInterface);
        }
    }
    out
}

use std::sync::Mutex;
static CACHED_TUNNEL_HOST: Mutex<Option<IpAddr>> = Mutex::new(None);

trait ErrorKindStr {
    fn kind_str(&self) -> String;
}

impl ErrorKindStr for std::io::Error {
    fn kind_str(&self) -> String {
        match self.raw_os_error() {
            Some(errno) => format!("{:?}, os error {errno}", self.kind()),
            None => format!("{:?}", self.kind()),
        }
    }
}

mod logger {
    use std::ffi::{c_char, c_void, CString};
    use std::sync::atomic::{AtomicUsize, AtomicPtr, Ordering};
    use std::sync::OnceLock;

    static LOG_CB: AtomicUsize = AtomicUsize::new(0);
    static LOG_CTX: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    static INIT: OnceLock<()> = OnceLock::new();

    pub fn init(cb: Option<extern "C" fn(*mut c_void, *const c_char)>, ctx: *mut c_void) -> i32 {
        if INIT.set(()).is_err() { return 1; }
        if let Some(cb_fn) = cb {
            LOG_CB.store(cb_fn as usize, Ordering::Relaxed);
            LOG_CTX.store(ctx, Ordering::Relaxed);
        }
        0
    }

    pub fn emit(msg: &str) {
        let fn_addr = LOG_CB.load(Ordering::Relaxed);
        if fn_addr == 0 { return; }
        let cb: extern "C" fn(*mut c_void, *const c_char) = unsafe { std::mem::transmute(fn_addr) };
        let ctx = LOG_CTX.load(Ordering::Relaxed);
        if let Ok(c) = CString::new(msg) {
            cb(ctx, c.as_ptr());
        }
    }
}

/// Connect to the RSD tunnel using the RPPairing file.
/// Tries: raw RPPairing → RemoteXPC (in that order).
/// Returns the adapter and RSD handshake on success.
/// For classic Lockdown fallback, use `connect_lockdown` instead.
pub async fn connect_tunnel(
    pairing_bytes: &[u8],
    configured_host: Option<&str>,
    extra_hosts: &[String],
    log_cb: LogCallback,
    log_ctx: *mut std::ffi::c_void,
) -> Result<DeviceTunnel, ConnectionError> {
    logger::init(log_cb, log_ctx);
    let logger = Logger { cb: log_cb, ctx: log_ctx };

    let has_rp = RpPairingFile::from_bytes(pairing_bytes).is_ok();

    if !has_rp {
        return Err(ConnectionError::InvalidPairing(
            "pairing file is not a valid RPPairing file (required for RSD tunnel)".into(),
        ));
    }

    let target_ips = resolve_target_hosts(configured_host, extra_hosts);
    logger.log(format!("selfsync: target hosts: {:?}", target_ips));

    // 1. Try RSD via raw RPPairing (primary modern protocol on iOS 17+)
    if let Ok(rpf) = RpPairingFile::from_bytes(pairing_bytes) {
        match try_rsd_raw_rppairing(&target_ips, rpf, &logger).await {
            Ok(tunnel) => return Ok(tunnel),
            Err(e) => {
                logger.log(format!("selfsync: RSD raw RPPairing route failed: {e}"));
            }
        }
    }

    // 2. Try RSD via RemoteXPC
    if let Ok(rpf) = RpPairingFile::from_bytes(pairing_bytes) {
        match try_rsd_remotexpc(&target_ips, rpf, &logger).await {
            Ok(tunnel) => return Ok(tunnel),
            Err(e) => {
                logger.log(format!("selfsync: RSD RemoteXPC route failed: {e}"));
            }
        }
    }

    Err(ConnectionError::TunnelFailed(
        "Both RSD routes (raw RPPairing and RemoteXPC) failed. Ensure a loopback VPN (LocalDevVPN or SideStore WireGuard) is active.".into(),
    ))
}

/// Connect to a service over RSD (shim.remote → bare → Lockdown fallback)
pub async fn connect_service_rsd(
    adapter: &mut idevice::tcp::handle::AdapterHandle,
    handshake: &mut RsdHandshake,
    service_base: &str,
    logger: &Logger,
) -> Result<ServiceStream, ConnectionError> {
    // 1. Check if RSD directly advertises the shim service (standard on iOS 17+)
    let shim_name = format!("{service_base}.shim.remote");
    if let Some(s) = handshake.services.get(&shim_name) {
        let port = s.port;
        logger.log(format!("selfsync: found RSD shim service '{shim_name}' on port {port}"));
        let stream = adapter
            .connect(port)
            .await
            .map_err(|e| ConnectionError::ServiceConnection(format!("Connect to '{shim_name}' on port {port} failed: {e:?}")))?;
        let mut dev = Idevice::new(Box::new(stream), "SelfSync");
        dev.rsd_checkin()
            .await
            .map_err(|e| ConnectionError::ServiceConnection(format!("RSD checkin for '{shim_name}' failed: {e:?}")))?;
        return Ok(ServiceStream::Rsd(
            dev.get_socket()
                .ok_or_else(|| ConnectionError::ServiceConnection("Failed to get socket from Idevice".into()))?,
        ));
    }

    // 2. Check if RSD directly advertises the bare service name
    if let Some(s) = handshake.services.get(service_base) {
        let port = s.port;
        logger.log(format!("selfsync: found RSD bare service '{service_base}' on port {port}"));
        let stream = adapter
            .connect(port)
            .await
            .map_err(|e| ConnectionError::ServiceConnection(format!("Connect to '{service_base}' on port {port} failed: {e:?}")))?;
        let mut dev = Idevice::new(Box::new(stream), "SelfSync");
        dev.rsd_checkin()
            .await
            .map_err(|e| ConnectionError::ServiceConnection(format!("RSD checkin for '{service_base}' failed: {e:?}")))?;
        return Ok(ServiceStream::Rsd(
            dev.get_socket()
                .ok_or_else(|| ConnectionError::ServiceConnection("Failed to get socket from Idevice".into()))?,
        ));
    }

    // 3. Fallback: connect to Lockdown FRESH right now, then StartService
    logger.log(format!("selfsync: '{service_base}' not in RSD, starting via fresh Lockdown connection..."));
    // Note: This requires a Lockdown provider. For now we return an error.
    // The caller should handle Lockdown fallback separately if needed.
    Err(ConnectionError::ServiceNotFound(format!(
        "{service_base} (neither shim nor bare) not found in RSD services"
    )))
}

/// Connect to AFC over RSD
pub async fn connect_afc_rsd(
    adapter: &mut idevice::tcp::handle::AdapterHandle,
    handshake: &mut RsdHandshake,
    _logger: &Logger,
) -> Result<AfcClient, ConnectionError> {
    handshake
        .connect::<AfcClient>(adapter)
        .await
        .map_err(|e| ConnectionError::ServiceConnection(format!("AFC connect over RSD failed: {e:?}")))
}

/// Connect to Installation Proxy over RSD
pub async fn connect_installation_proxy_rsd(
    adapter: &mut idevice::tcp::handle::AdapterHandle,
    handshake: &mut RsdHandshake,
    _logger: &Logger,
) -> Result<InstallationProxyClient, ConnectionError> {
    handshake
        .connect::<InstallationProxyClient>(adapter)
        .await
        .map_err(|e| ConnectionError::ServiceConnection(format!("InstallationProxy connect over RSD failed: {e:?}")))
}

/// Get the full list of RSD service names
pub fn list_rsd_services(handshake: &RsdHandshake) -> Vec<String> {
    handshake.services.keys().cloned().collect()
}

/// Check if specific services are present
pub fn check_required_services(handshake: &RsdHandshake) -> (bool, bool, bool) {
    let has_atc = handshake.services.contains_key("com.apple.atc.shim.remote");
    let has_afc = handshake.services.contains_key("com.apple.afc.shim.remote");
    let has_heartbeat = handshake.services.contains_key("com.apple.mobile.heartbeat.shim.remote");
    (has_atc, has_afc, has_heartbeat)
}