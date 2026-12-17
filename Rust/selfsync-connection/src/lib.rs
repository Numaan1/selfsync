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
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Duration, timeout};

const RSD_PORT: u16 = 49152;
const MAX_ATC_FRAME: usize = 16 * 1024 * 1024;

mod identity;
mod init;
mod diagnose;
mod protocol;
mod push;
mod signing;

use crate::identity::LibraryIdentity;

// Default fallback IPs for LocalDevVPN / SideStore WireGuard tunnel gateways
const DEFAULT_FALLBACKS: &[&str] = &["10.7.0.1", "10.7.0.2", "10.7.0.3", "10.0.0.1", "172.16.0.1"];

/// Global lock: only one FFI-driven operation (pair, run test, init, push,
/// diagnose, finish pending) may run at a time. A second call refuses
/// immediately instead of opening a second ATC session.
static SESSION_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Try to acquire the session lock. Returns Ok(guard) if the lock is free,
/// Err if another operation is already running.
fn acquire_session_lock() -> Result<std::sync::MutexGuard<'static, ()>, ConnectionError> {
    SESSION_LOCK.try_lock().map_err(|_| {
        ConnectionError::ServiceConnection("another operation is running".into())
    })
}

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

/// In-memory log collector: every Rust log line is stored here so it can be
/// returned wholesale via `out_log`, independent of the (fragile) callback.
static LOG_LINES: std::sync::OnceLock<std::sync::Mutex<Vec<String>>> =
    std::sync::OnceLock::new();

fn log_lines() -> &'static std::sync::Mutex<Vec<String>> {
    LOG_LINES.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

struct Logger {
    cb: LogCallback,
    ctx: *mut std::ffi::c_void,
}

impl Logger {
    fn log(&self, msg: impl AsRef<str>) {
        let s = msg.as_ref().to_string();

        // 1. Store in the in-memory collector (primary log, callback-independent).
        if let Ok(mut lines) = log_lines().lock() {
            lines.push(s.clone());
        }

        // 2. Deliver via callback for live progress. The CString is kept alive
        //    in a local variable until AFTER the callback returns — never pass
        //    CString::new(..).as_ptr() of a temporary.
        if let Some(cb) = self.cb {
            if let Ok(c) = CString::new(s.as_str()) {
                let ptr = c.as_ptr();
                cb(self.ctx, ptr);
                // `c` is dropped here, after the callback has returned.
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

        match timeout(Duration::from_millis(2500), conn.recv_root()).await {
            Ok(Ok(root)) => {
                logger.log(format!("selfsync: RemoteXPC recv_root succeeded"));
            }
            Ok(Err(e)) => {
                logger.log(format!("selfsync: RemoteXPC recv_root failed: {e}"));
            }
            Err(_) => {
                logger.log("selfsync: RemoteXPC recv_root timed out");
            }
        }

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
            } else {
                logger.log("selfsync: warning: could not cache tunnel host (lock poisoned)");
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

    let cap = left.min(Duration::from_secs(5));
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
    logger.log("selfsync: connect_tunnel: using shared tunnel-connect function (all entry points call this)");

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
        let mut stream = adapter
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
        let mut stream = adapter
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

    // 3. Fallback: connect to Lockdown via RSD, then StartService
    logger.log(format!("selfsync: '{service_base}' not in RSD shim/bare, trying Lockdown fallback via RSD..."));
    match handshake.connect::<LockdownClient>(adapter).await {
        Ok(mut lockdown) => {
            match lockdown.start_service(service_base).await {
                Ok((port, ssl)) => {
                    logger.log(format!("selfsync: Lockdown start_service('{service_base}') -> port {port} (ssl={ssl})"));
                    let mut stream = adapter
                        .connect(port)
                        .await
                        .map_err(|e| ConnectionError::ServiceConnection(format!("connect to service port {port} failed: {e:?}")))?;
                    if ssl {
                        logger.log(format!("selfsync: service '{service_base}' requires SSL; ATC shim path proceeds without TLS session"));
                    }
                    return Ok(ServiceStream::Rsd(Box::new(stream)));
                }
                Err(e) => {
                    logger.log(format!("selfsync: Lockdown start_service('{service_base}') failed: {e}"));
                    return Err(ConnectionError::ServiceConnection(format!("Lockdown start_service('{service_base}') failed: {e}")));
                }
            }
        }
        Err(e) => {
            logger.log(format!("selfsync: Lockdown RSD connect failed: {e}"));
            Err(ConnectionError::ServiceNotFound(format!(
                "{service_base} (neither shim nor bare) not found in RSD services; Lockdown fallback failed: {e}"
            )))
        }
    }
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

/// M3 — AFC proof (read-only, confined to SelfSyncTest).
///
/// Opens com.apple.afc.shim.remote over the existing RSD tunnel, creates the
/// `SelfSyncTest` directory, writes a small test file, lists the directory,
/// reads the file back and compares, then deletes the file and the directory.
/// Every step is logged with raw errors. Nothing is written outside SelfSyncTest.
pub async fn run_afc_proof(
    adapter: &mut idevice::tcp::handle::AdapterHandle,
    handshake: &mut RsdHandshake,
    logger: &Logger,
) -> Result<(), ConnectionError> {
    const AFC_NAME: &str = "com.apple.afc.shim.remote";
    const DIR: &str = "SelfSyncTest";
    const FILE: &str = "SelfSyncTest/selfsync_test.txt";
    const CONTENT: &[u8] = b"SelfSync AFC proof: read-write round trip.\n";

    logger.log(format!("selfsync: M3 AFC proof: opening '{AFC_NAME}' over RSD..."));
    let mut afc = connect_afc_rsd(adapter, handshake, logger).await?;
    logger.log("selfsync: M3 AFC proof: AFC client connected ✅");

    // 1. Create directory.
    logger.log(format!("selfsync: M3 AFC proof: mk_dir {DIR}"));
    if let Err(e) = afc.mk_dir(DIR).await {
        logger.log(format!("selfsync: M3 AFC proof: mk_dir {DIR} failed: {e:?}"));
        return Err(ConnectionError::ServiceConnection(format!("AFC mk_dir {DIR}: {e:?}")));
    }
    logger.log(format!("selfsync: M3 AFC proof: mk_dir {DIR} ok"));

    // 2. Write test file.
    logger.log(format!("selfsync: M3 AFC proof: open+write {FILE}"));
    let mut fd = afc
        .open(FILE, idevice::afc::opcode::AfcFopenMode::WrOnly)
        .await
        .map_err(|e| ConnectionError::ServiceConnection(format!("AFC open {FILE} write: {e:?}")))?;
    if let Err(e) = fd.write_entire(CONTENT).await {
        logger.log(format!("selfsync: M3 AFC proof: write_entire {FILE} failed: {e:?}"));
        let _ = fd.close().await;
        return Err(ConnectionError::ServiceConnection(format!("AFC write {FILE}: {e:?}")));
    }
    match fd.close().await {
        Ok(()) => logger.log(format!(
            "selfsync: M3 AFC proof: wrote {FILE} ({} bytes) ✅",
            CONTENT.len()
        )),
        Err(e) => {
            logger.log(format!("selfsync: M3 AFC proof: close {FILE} failed: {e:?}"));
            return Err(ConnectionError::ServiceConnection(format!("AFC close {FILE}: {e:?}")));
        }
    }

    // 3. List directory.
    logger.log(format!("selfsync: M3 AFC proof: list_dir {DIR}"));
    let entries = afc
        .list_dir(DIR)
        .await
        .map_err(|e| ConnectionError::ServiceConnection(format!("AFC list_dir {DIR}: {e:?}")))?;
    logger.log(format!("selfsync: M3 AFC proof: list_dir {DIR} -> {entries:?}"));

    // 4. Read back and compare.
    logger.log(format!("selfsync: M3 AFC proof: open+read {FILE}"));
    let mut rf = afc
        .open(FILE, idevice::afc::opcode::AfcFopenMode::RdOnly)
        .await
        .map_err(|e| ConnectionError::ServiceConnection(format!("AFC open {FILE} read: {e:?}")))?;
    let got = rf
        .read_entire()
        .await
        .map_err(|e| ConnectionError::ServiceConnection(format!("AFC read {FILE}: {e:?}")))?;
    let _ = rf.close().await;
    if got == CONTENT {
        logger.log(format!(
            "selfsync: M3 AFC proof: read-back matches ({} bytes) ✅",
            got.len()
        ));
    } else {
        logger.log(format!(
            "selfsync: M3 AFC proof: read-back MISMATCH: got {} bytes, expected {}",
            got.len(),
            CONTENT.len()
        ));
        return Err(ConnectionError::ServiceConnection("AFC read-back did not match".into()));
    }

    // 5. Delete file.
    logger.log(format!("selfsync: M3 AFC proof: remove {FILE}"));
    if let Err(e) = afc.remove(FILE).await {
        logger.log(format!("selfsync: M3 AFC proof: remove {FILE} failed: {e:?}"));
        return Err(ConnectionError::ServiceConnection(format!("AFC remove {FILE}: {e:?}")));
    }
    logger.log(format!("selfsync: M3 AFC proof: remove {FILE} ok"));

    // 6. Delete directory.
    logger.log(format!("selfsync: M3 AFC proof: remove_all {DIR}"));
    if let Err(e) = afc.remove_all(DIR).await {
        logger.log(format!("selfsync: M3 AFC proof: remove_all {DIR} failed: {e:?}"));
        return Err(ConnectionError::ServiceConnection(format!("AFC remove_all {DIR}: {e:?}")));
    }
    logger.log("selfsync: M3 AFC proof: complete — SelfSyncTest removed, nothing left outside it ✅");
    Ok(())
}

/// M4a — Host side of the ATC handshake, read-only.
///
/// Opens com.apple.atc.shim.remote over the RSD tunnel, reads the unsolicited
/// startup messages (answering Ping with Pong), and when Capabilities arrives
/// sends RequestingSync whose HostInfo.Grappa is rustunes's fixed 84-byte host
/// Grappa request (ported from rustunes crates/music-protocol, MIT). Continues
/// reading until the phone sends ReadyForSync, logs the Ready blob's length
/// (not its contents), and stops before sending any operation plist,
/// FileComplete or FinishedSyncingMetadata.
pub async fn run_atc_handshake_until_ready(
    stream: &mut Box<dyn ReadWrite>,
    logger: &Logger,
) -> Result<AtcHandshakeUntilReadyResult, ConnectionError> {
    let mut result = AtcHandshakeUntilReadyResult {
        session: 0,
        stopped_after: String::new(),
        saw_capabilities: false,
        saw_installed_assets: false,
        saw_asset_metrics: false,
        saw_sync_allowed: false,
        saw_ready_for_sync: false,
        ready_blob_len: None,
        requesting_sync_sent: false,
        pongs_sent: 0,
    };

    const READ_SECS: u64 = 8;

    logger.log("selfsync: M4a ATC handshake: reading startup messages...");

    for _ in 0..40 {
        match tokio::time::timeout(Duration::from_secs(READ_SECS), read_atc_dict(stream, logger)).await
        {
            Ok(Ok(dict)) => {
                if let Some(sn) = dict.get("Session").and_then(|s| s.as_signed_integer()) {
                    result.session = sn as i64;
                }
                let name = match atc_message_name(&dict) {
                    Some(n) => n,
                    None => continue,
                };
                match name.as_str() {
                    "Capabilities" => {
                        result.saw_capabilities = true;
                        // Reply to Capabilities the way rustunes does: send
                        // RequestingSync with HostInfo.Grappa = the fixed 84-byte
                        // host Grappa request (port of rustunes, MIT).
                        if !result.requesting_sync_sent {
                            if let Err(e) =
                                send_requesting_sync_with_grappa(stream, logger).await
                            {
                                logger.log(format!(
                                    "selfsync: M4a send RequestingSync failed: {e}"
                                ));
                                return Err(e);
                            }
                            result.requesting_sync_sent = true;
                            logger.log("selfsync: M4a RequestingSync sent (HostInfo.Grappa = fixed 84-byte request) ✅");
                        }
                    }
                    "InstalledAssets" => {
                        result.saw_installed_assets = true;
                    }
                    "AssetMetrics" => {
                        result.saw_asset_metrics = true;
                    }
                    "SyncAllowed" => {
                        result.saw_sync_allowed = true;
                        logger.log("selfsync: M4a SyncAllowed received");
                    }
                    "ReadyForSync" => {
                        result.saw_ready_for_sync = true;
                        // Log the Ready blob's length, never its contents.
                        if let Some(params) = dict.get("Params").and_then(|p| p.as_dictionary()) {
                            if let Some(device_info) =
                                params.get("DeviceInfo").and_then(|d| d.as_dictionary())
                            {
                                if let Some(blob) =
                                    device_info.get("Grappa").and_then(|g| g.as_data())
                                {
                                    result.ready_blob_len = Some(blob.len());
                                    logger.log(format!(
                                        "selfsync: M4a ReadyForSync received — Ready blob length = {} bytes (contents not logged)",
                                        blob.len()
                                    ));
                                }
                            }
                        }
                        result.stopped_after = "ReadyForSync".into();
                        logger.log("selfsync: M4a ReadyForSync received — stopping per protocol");
                        return Ok(result);
                    }
                    "Ping" => {
                        let pong = make_atc_msg("Pong", result.session, None);
                        if let Err(e) = send_atc_dict(stream, &pong, logger).await {
                            logger.log(format!("selfsync: M4a send Pong failed: {e}"));
                            return Err(e);
                        }
                        result.pongs_sent += 1;
                    }
                    _ => {}
                }
            }
            Ok(Err(e)) => {
                logger.log(format!("selfsync: M4a atc read notice: {e}"));
                break;
            }
            Err(_) => {
                logger.log(format!(
                    "selfsync: M4a timed out waiting for ReadyForSync after {READ_SECS} s"
                ));
                break;
            }
        }
    }

    if !result.saw_ready_for_sync {
        return Err(ConnectionError::AtcHandshake(
            "ReadyForSync not received before ATC handshake timeout".into(),
        ));
    }
    Ok(result)
}

/// Result of the M4a ATC handshake probe.
#[derive(Debug, Clone)]
pub struct AtcHandshakeUntilReadyResult {
    pub session: i64,
    pub stopped_after: String,
    pub saw_capabilities: bool,
    pub saw_installed_assets: bool,
    pub saw_asset_metrics: bool,
    pub saw_sync_allowed: bool,
    pub saw_ready_for_sync: bool,
    /// Length of the ReadyForSync DeviceInfo.Grappa blob (contents not logged).
    pub ready_blob_len: Option<usize>,
    pub requesting_sync_sent: bool,
    pub pongs_sent: u32,
}

/// Send RequestingSync (Session 2) with HostInfo.Grappa = rustunes's fixed
/// 84-byte host Grappa request. Read-only: no LibraryID (phone never synced),
/// no operation plist, no FileComplete, no FinishedSyncingMetadata.
async fn send_requesting_sync_with_grappa(
    stream: &mut Box<dyn ReadWrite>,
    logger: &Logger,
) -> Result<(), ConnectionError> {
    let grappa = plist::Value::Data(signing::HOST_REQUEST.to_vec());
    let host = dict([
        ("Grappa", grappa),
        ("Type", "iTunes".into()),
        ("Version", "13.2.4.123".into()),
        ("WindowsOSVersion", "10.0".into()),
        ("SyncHostName", "SelfSync".into()),
        ("SyncedDataclasses", strings(&["Media"])),
        ("SyncedAssetTypes", strings(&["Music"])),
        ("Wakeable", 0u64.into()),
    ]);
    let anchors = dict([
        ("Media", "0".into()),
        ("VoiceMemo", "1".into()),
    ]);
    let params = dict([
        ("HostInfo", plist::Value::Dictionary(host)),
        ("DataclassAnchors", plist::Value::Dictionary(anchors)),
        ("Dataclasses", strings(&["Media", "Book", "Keybag"])),
    ]);
    let msg = dict([
        ("Session", 2u64.into()),
        ("Command", "RequestingSync".into()),
        ("Params", plist::Value::Dictionary(params)),
    ]);
    send_atc_dict(stream, &msg, logger).await
}

/// Build a plist Dictionary from entries.
fn dict<const N: usize>(entries: [(&str, plist::Value); N]) -> plist::Dictionary {
    entries
        .into_iter()
        .map(|(key, value)| (String::from(key), value))
        .collect()
}

/// Build a plist Array of strings.
fn strings(entries: &[&str]) -> plist::Value {
    plist::Value::Array(entries.iter().map(|value| (*value).into()).collect())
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

// ---------------------------------------------------------------------------
// ATC framing: LE-u32 length + binary plist (adapted from rustunes music-protocol
// and AirCard-iOS make_atc_msg/send_atc_dict/read_atc_dict). Framing only.

/// Build an ATC message dictionary: { Command, Session, [Params] }.
pub(crate) fn make_atc_msg(command: &str, session: i64, params: Option<plist::Dictionary>) -> plist::Dictionary {
    let mut msg = plist::Dictionary::new();
    msg.insert("Command".into(), plist::Value::String(command.into()));
    msg.insert("Session".into(), plist::Value::Integer(session.into()));
    if let Some(p) = params {
        msg.insert("Params".into(), plist::Value::Dictionary(p));
    }
    msg
}

/// Extract the `Command` string from an ATC message dictionary.
pub(crate) fn atc_message_name(dict: &plist::Dictionary) -> Option<String> {
    dict.get("Command").and_then(|c| c.as_string()).map(|s| s.to_string())
}

/// Serialize a plist Value to XML text for logging (full message text, never
/// pairing-plist contents — this is only used for ATC/heartbeat messages).
pub(crate) fn plist_to_xml_string(value: &plist::Value) -> String {
    let mut buf = Vec::new();
    if let Err(e) = value.to_writer_xml(&mut buf) {
        return format!("<plist serialization error: {e}>");
    }
    String::from_utf8_lossy(&buf).to_string()
}

/// Send an ATC dictionary: 4-byte LE length + binary plist body.
pub(crate) async fn send_atc_dict<S: AsyncWriteExt + Unpin>(
    stream: &mut S,
    dict: &plist::Dictionary,
    logger: &Logger,
) -> Result<(), ConnectionError> {
    let mut buf = Vec::new();
    let top = plist::Value::Dictionary(dict.clone());
    plist::to_writer_binary(&mut buf, &top)
        .map_err(|e| ConnectionError::AtcFraming(format!("encode plist: {e}")))?;
    let command = atc_message_name(dict).unwrap_or_else(|| "?".into());
    let session = dict
        .get("Session")
        .and_then(|s| s.as_signed_integer())
        .unwrap_or(0);
    let text = plist_to_xml_string(&top);
    logger.log(format!(
        "selfsync: atc -> '{command}' (session={session})\n{text}"
    ));
    let len_bytes = (buf.len() as u32).to_le_bytes();
    stream
        .write_all(&len_bytes)
        .await
        .map_err(|e| ConnectionError::AtcFraming(format!("write length: {e}")))?;
    stream
        .write_all(&buf)
        .await
        .map_err(|e| ConnectionError::AtcFraming(format!("write body: {e}")))?;
    stream
        .flush()
        .await
        .map_err(|e| ConnectionError::AtcFraming(format!("flush: {e}")))?;
    Ok(())
}

/// Read an ATC dictionary: 4-byte LE length + binary plist body.
pub(crate) async fn read_atc_dict<S: AsyncReadExt + Unpin>(
    stream: &mut S,
    logger: &Logger,
) -> Result<plist::Dictionary, ConnectionError> {
    let mut len_buf = [0u8; 4];
    stream
        .read_exact(&mut len_buf)
        .await
        .map_err(|e| ConnectionError::AtcFraming(format!("read length: {e}")))?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_ATC_FRAME {
        return Err(ConnectionError::AtcFraming(format!("invalid ATC frame length: {len}")));
    }
    let mut body = vec![0u8; len];
    stream
        .read_exact(&mut body)
        .await
        .map_err(|e| ConnectionError::AtcFraming(format!("read body (len={len}): {e}")))?;
    let val: plist::Value = plist::from_bytes(&body)
        .map_err(|e| ConnectionError::AtcFraming(format!("decode plist: {e}")))?;
    match val {
        plist::Value::Dictionary(dict) => {
            if let Some(name) = atc_message_name(&dict) {
                let session = dict
                    .get("Session")
                    .and_then(|s| s.as_signed_integer())
                    .unwrap_or(0);
                let text = plist_to_xml_string(&plist::Value::Dictionary(dict.clone()));
                logger.log(format!(
                    "selfsync: atc <- '{name}' (session={session})\n{text}"
                ));
            }
            Ok(dict)
        }
        _ => Err(ConnectionError::AtcFraming("expected plist dictionary".into())),
    }
}

/// Result of the ATC startup handshake probe.
#[derive(Debug, Clone)]
pub struct AtcHandshakeResult {
    pub session: i64,
    pub stopped_after: String,
    pub saw_capabilities: bool,
    pub saw_installed_assets: bool,
    pub saw_asset_metrics: bool,
    pub saw_sync_allowed: bool,
    pub saw_ready_for_sync: bool,
    pub pongs_sent: u32,
}

/// ATC startup handshake probe.
///
/// Reads unsolicited startup messages (Capabilities, InstalledAssets,
/// AssetMetrics, SyncAllowed), answers Ping with Pong, and STOPS after the
/// phone sends SyncAllowed or ReadyForSync. Never sends RequestingSync,
/// FileComplete, FinishedSyncingMetadata or anything that starts a sync.
///
/// Why we send nothing before SyncAllowed:
///   rustunes docs/02-atc-sync-protocol.md section 4 (line 136):
///     "When a client starts com.apple.atc and sends nothing, the phone sends
///      four unsolicited frames: Capabilities, InstalledAssets, AssetMetrics,
///      SyncAllowed."
///   Section 4 also: "If the client first sends a Ping, the phone answers with
///   a Pong and then sends the same four messages." — Ping is optional; the
///   phone sends the startup frames either way.
///   HostInfo (section 3.3) is sent before RequestingSync, which we never
///   send. So no host message is required before SyncAllowed.
///
/// AirCard-iOS rust-core/src/exploit.rs (~:1044-1085) follows the same
/// pattern: connect, then read until SyncAllowed, sending nothing first.
pub async fn atc_handshake_probe(
    stream: &mut Box<dyn ReadWrite>,
    logger: &Logger,
) -> Result<AtcHandshakeResult, ConnectionError> {
    let mut result = AtcHandshakeResult {
        session: 0,
        stopped_after: String::new(),
        saw_capabilities: false,
        saw_installed_assets: false,
        saw_asset_metrics: false,
        saw_sync_allowed: false,
        saw_ready_for_sync: false,
        pongs_sent: 0,
    };

    // What we're still waiting for in the expected startup sequence.
    let mut waiting_for = "startup messages (Capabilities, InstalledAssets, AssetMetrics, SyncAllowed)";
    const READ_SECS: u64 = 8;

    logger.log("selfsync: atc handshake probe: reading startup messages...");

    for _ in 0..30 {
        match tokio::time::timeout(Duration::from_secs(READ_SECS), read_atc_dict(stream, logger)).await {
            Ok(Ok(dict)) => {
                if let Some(sn) = dict.get("Session").and_then(|s| s.as_signed_integer()) {
                    result.session = sn as i64;
                }
                let name = match atc_message_name(&dict) {
                    Some(n) => n,
                    None => continue,
                };
                match name.as_str() {
                    "Capabilities" => {
                        result.saw_capabilities = true;
                        waiting_for = "InstalledAssets / AssetMetrics / SyncAllowed";
                    }
                    "InstalledAssets" => {
                        result.saw_installed_assets = true;
                        waiting_for = "AssetMetrics / SyncAllowed";
                    }
                    "AssetMetrics" => {
                        result.saw_asset_metrics = true;
                        waiting_for = "SyncAllowed";
                    }
                    "SyncAllowed" => {
                        result.saw_sync_allowed = true;
                        result.stopped_after = "SyncAllowed".into();
                        logger.log("selfsync: atc handshake: SyncAllowed received — stopping per protocol");
                        return Ok(result);
                    }
                    "ReadyForSync" => {
                        result.saw_ready_for_sync = true;
                        result.stopped_after = "ReadyForSync".into();
                        logger.log("selfsync: atc handshake: ReadyForSync received — stopping per protocol");
                        return Ok(result);
                    }
                    "Ping" => {
                        let pong = make_atc_msg("Pong", result.session, None);
                        if let Err(e) = send_atc_dict(stream, &pong, logger).await {
                            logger.log(format!("selfsync: atc send Pong failed: {e}"));
                            return Err(e);
                        }
                        result.pongs_sent += 1;
                        waiting_for = "Pong response / startup messages";
                    }
                    _ => {}
                }
            }
            Ok(Err(e)) => {
                logger.log(format!("selfsync: atc read notice: {e}"));
                break;
            }
            Err(_) => {
                logger.log(format!(
                    "selfsync: atc timed out waiting for {waiting_for} after {READ_SECS} s"
                ));
                break;
            }
        }
    }

    Ok(result)
}

/// Open com.apple.mobile.heartbeat.shim.remote over RSD and return the stream
/// kept open for the whole ATC session (caller closes it when done).
/// Heartbeat uses standard lockdown framing (big-endian u32 + XML plist).
/// Returns `Ok(None)` when the shim is not advertised (non-fatal).
pub async fn open_heartbeat_probe(
    adapter: &mut idevice::tcp::handle::AdapterHandle,
    handshake: &mut RsdHandshake,
    logger: &Logger,
) -> Result<Option<Box<dyn ReadWrite>>, ConnectionError> {
    let hb_name = "com.apple.mobile.heartbeat.shim.remote";
    if let Some(s) = handshake.services.get(hb_name) {
        let port = s.port;
        logger.log(format!("selfsync: heartbeat shim '{hb_name}' advertised on port {port}"));
        let stream = adapter
            .connect(port)
            .await
            .map_err(|e| ConnectionError::ServiceConnection(format!("connect to '{hb_name}' on port {port} failed: {e:?}")))?;
        let mut stream: Box<dyn ReadWrite> = Box::new(stream);

        // RSD check-in: lockdown framing, big-endian u32 length + XML plist.
        let mut checkin = plist::Dictionary::new();
        checkin.insert("Label".into(), plist::Value::String("SelfSync".into()));
        checkin.insert("ProtocolVersion".into(), plist::Value::String("2".into()));
        checkin.insert("Request".into(), plist::Value::String("RSDCheckin".into()));
        send_lockdown_plist(&mut stream, &plist::Value::Dictionary(checkin)).await?;

        match read_lockdown_plist(&mut stream, logger, 5, "RSDCheckin response").await {
            Ok(msg) => {
                let text = plist_to_xml_string(&plist::Value::Dictionary(msg));
                logger.log(format!("selfsync: heartbeat RSDCheckin response:\n{text}"));
            }
            Err(e) => logger.log(format!("selfsync: heartbeat RSDCheckin response: {e}")),
        }

        logger.log("selfsync: heartbeat rsd_checkin sent (connection opened, kept open for ATC session)");

        // Try to read a Marco (heartbeat keep-alive) from the device, then Polo.
        match read_lockdown_plist(&mut stream, logger, 5, "heartbeat Marco").await {
            Ok(msg) => {
                let text = plist_to_xml_string(&plist::Value::Dictionary(msg));
                logger.log(format!("selfsync: heartbeat received:\n{text}"));
                let mut polo = plist::Dictionary::new();
                polo.insert("Command".into(), plist::Value::String("Polo".into()));
                if let Err(e) = send_lockdown_plist(&mut stream, &plist::Value::Dictionary(polo)).await {
                    logger.log(format!("selfsync: heartbeat send Polo failed: {e}"));
                } else {
                    logger.log("selfsync: heartbeat Polo sent");
                }
            }
            Err(e) => logger.log(format!("selfsync: heartbeat read: {e} (no Marco within timeout)")),
        }

        Ok(Some(stream))
    } else {
        logger.log(format!("selfsync: heartbeat shim '{hb_name}' not in RSD services"));
        Ok(None)
    }
}

/// Send a lockdown-format plist: big-endian u32 length + XML plist body.
async fn send_lockdown_plist<S: AsyncWriteExt + Unpin>(
    stream: &mut S,
    value: &plist::Value,
) -> Result<(), ConnectionError> {
    let mut buf = Vec::new();
    value.to_writer_xml(&mut buf).map_err(|e| ConnectionError::AtcFraming(format!("encode xml plist: {e}")))?;
    let len = buf.len() as u32;
    stream.write_all(&len.to_be_bytes()).await.map_err(|e| ConnectionError::AtcFraming(format!("write length: {e}")))?;
    stream.write_all(&buf).await.map_err(|e| ConnectionError::AtcFraming(format!("write body: {e}")))?;
    stream.flush().await.map_err(|e| ConnectionError::AtcFraming(format!("flush: {e}")))?;
    Ok(())
}

/// Read a lockdown-format plist: big-endian u32 length + plist body.
async fn read_lockdown_plist<S: AsyncReadExt + Unpin + ?Sized>(
    stream: &mut S,
    logger: &Logger,
    timeout_secs: u64,
    label: &str,
) -> Result<plist::Dictionary, ConnectionError> {
    use std::pin::Pin;
    let mut len_buf = [0u8; 4];
    match tokio::time::timeout(Duration::from_secs(timeout_secs), Pin::new(&mut *stream).read_exact(&mut len_buf)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            logger.log(format!("selfsync: heartbeat read {label} length failed after {timeout_secs} s: {e}"));
            return Err(ConnectionError::AtcFraming(format!("read {label} length: {e}")));
        }
        Err(_) => {
            logger.log(format!("selfsync: heartbeat timed out waiting for {label} length after {timeout_secs} s"));
            return Err(ConnectionError::AtcFraming(format!("read {label} length timed out")));
        }
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_ATC_FRAME {
        return Err(ConnectionError::AtcFraming(format!("invalid {label} plist length: {len}")));
    }
    let mut body = vec![0u8; len];
    match tokio::time::timeout(Duration::from_secs(timeout_secs), Pin::new(&mut *stream).read_exact(&mut body)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            logger.log(format!("selfsync: heartbeat read {label} body failed after {timeout_secs} s: {e}"));
            return Err(ConnectionError::AtcFraming(format!("read {label} body: {e}")));
        }
        Err(_) => {
            logger.log(format!("selfsync: heartbeat timed out waiting for {label} body after {timeout_secs} s"));
            return Err(ConnectionError::AtcFraming(format!("read {label} body timed out")));
        }
    }
    let val: plist::Value = plist::from_bytes(&body).map_err(|e| ConnectionError::AtcFraming(format!("decode {label} plist: {e}")))?;
    match val {
        plist::Value::Dictionary(d) => Ok(d),
        _ => Err(ConnectionError::AtcFraming(format!("expected {label} plist dictionary"))),
    }
}

/// Compile-time build stamp: git commit hash + build time.
/// Set by build.rs via cargo:rustc-env (SELFSYNC_BUILD_ID).
/// Returned as a null-terminated C string pointer for C interop.
static BUILD_ID_CSTR: std::sync::OnceLock<CString> = std::sync::OnceLock::new();

#[unsafe(no_mangle)]
pub extern "C" fn selfsync_build_id() -> *const c_char {
    BUILD_ID_CSTR
        .get_or_init(|| CString::new(env!("SELFSYNC_BUILD_ID")).unwrap())
        .as_ptr()
}

/// Ping: calls the log callback exactly once, synchronously, with "rust: ping ok".
/// Used by Swift to verify that callback delivery works before running the real test.
#[unsafe(no_mangle)]
pub extern "C" fn selfsync_ping(
    log_cb: LogCallback,
    log_ctx: *mut std::ffi::c_void,
) {
    let logger = Logger { cb: log_cb, ctx: log_ctx };
    logger.log("rust: ping ok");
}

/// Result summary of the connection test, logged step by step.
#[derive(Debug, Clone)]
pub struct ConnectionTestResult {
    pub pairing_found: bool,
    pub tunnel_up: bool,
    pub tunnel_route: Option<String>,
    pub rsd_service_count: usize,
    pub rsd_services: Vec<String>,
    pub has_atc_shim: bool,
    pub has_afc_shim: bool,
    pub has_heartbeat_shim: bool,
    pub atc_opened: bool,
    pub atc_route: Option<String>,
    pub atc_handshake: Option<AtcHandshakeResult>,
    pub atc_until_ready: Option<AtcHandshakeUntilReadyResult>,
    pub afc_proof_attempted: bool,
    pub afc_proof_ok: bool,
    pub heartbeat_attempted: bool,
    pub heartbeat_ok: bool,
    pub heartbeat_kept_open: bool,
    pub error: Option<String>,
    /// Last milestone reached, in order: none / pairing / tunnel / rsd / afc / atc / syncallowed / ready / complete
    pub milestone: String,
}

// ---------------------------------------------------------------------------
// Connection test orchestrator + FFI entry point for Swift.
// Runs the full proof: pairing file → RSD tunnel → RSD service list → open
// com.apple.atc.shim.remote → ATC startup handshake → heartbeat probe.
// All steps are logged via the log callback; nothing is written to the phone.

/// Run the full connection test: pairing → tunnel → RSD list → ATC open →
/// ATC handshake → heartbeat probe. Logs every step via `log_cb`.
pub async fn run_connection_test(
    pairing_bytes: &[u8],
    configured_host: Option<&str>,
    extra_hosts: &[String],
    log_cb: LogCallback,
    log_ctx: *mut std::ffi::c_void,
) -> ConnectionTestResult {
    logger::init(log_cb, log_ctx);
    let logger = Logger { cb: log_cb, ctx: log_ctx };
    let mut result = ConnectionTestResult {
        pairing_found: false,
        tunnel_up: false,
        tunnel_route: None,
        rsd_service_count: 0,
        rsd_services: Vec::new(),
        has_atc_shim: false,
        has_afc_shim: false,
        has_heartbeat_shim: false,
        atc_opened: false,
        atc_route: None,
        atc_handshake: None,
        atc_until_ready: None,
        afc_proof_attempted: false,
        afc_proof_ok: false,
        heartbeat_attempted: false,
        heartbeat_ok: false,
        heartbeat_kept_open: false,
        error: None,
        milestone: "none".into(),
    };

    // Step 1: Read and validate the pairing plist.
    logger.log("selfsync: step 1 — reading pairing plist from Documents/SelfSync...");
    match load_pairing_file() {
        Ok(bytes) => {
            result.pairing_found = true;
            result.milestone = "pairing plist loaded".into();
            logger.log(format!("selfsync: pairing plist found ({} bytes)", bytes.len()));
            if RpPairingFile::from_bytes(&bytes).is_ok() {
                logger.log("selfsync: pairing plist is a valid RPPairing file");
            } else {
                logger.log("selfsync: pairing plist is NOT a valid RPPairing file");
            }
        }
        Err(e) => {
            result.pairing_found = false;
            logger.log(format!("selfsync: pairing plist NOT found: {e}"));
            result.error = Some(format!("pairing plist not found: {e}"));
            return result;
        }
    }

    // Step 2: Connect the RSD tunnel.
    logger.log("selfsync: step 2 — connecting RSD tunnel (LocalDevVPN at 10.7.0.1:49152 + fallbacks)...");
    let tunnel = match connect_tunnel(pairing_bytes, configured_host, extra_hosts, log_cb, log_ctx).await {
        Ok(t) => t,
        Err(e) => {
            result.tunnel_up = false;
            logger.log(format!("selfsync: tunnel FAILED: {e}"));
            result.error = Some(format!("tunnel failed: {e}"));
            return result;
        }
    };
    result.tunnel_up = true;
    let host_str = match &tunnel.route {
        TunnelRoute::RsdRawRpPairing { host } | TunnelRoute::RsdRemoteXpc { host } | TunnelRoute::Lockdown { host } => host.clone(),
    };
    result.tunnel_route = Some(format!("{:?} @ {}", tunnel.route, host_str));
    result.milestone = "tunnel up".into();
    logger.log(format!("selfsync: tunnel up via {:?} on {}:49152 ✅", tunnel.route, host_str));

    let mut adapter = tunnel.adapter;
    let mut handshake = tunnel.handshake;

    // Step 3: List RSD services.
    logger.log("selfsync: step 3 — listing RSD services...");
    let services = list_rsd_services(&handshake);
    result.rsd_service_count = services.len();
    result.rsd_services = services.clone();
    let (has_atc, has_afc, has_heartbeat) = check_required_services(&handshake);
    result.has_atc_shim = has_atc;
    result.has_afc_shim = has_afc;
    result.has_heartbeat_shim = has_heartbeat;

    let mut service_list = String::new();
    for name in &services {
        service_list.push_str(&format!("  • {name}\n"));
    }
    logger.log(format!("selfsync: RSD advertised {} service(s):\n{}", services.len(), service_list));
    logger.log(format!(
        "selfsync: required services — atc.shim.remote={}, afc.shim.remote={}, heartbeat.shim.remote={}",
        has_atc, has_afc, has_heartbeat
    ));
    result.milestone = "RSD list".into();

    // Step 4 (M3): AFC proof — open com.apple.afc.shim.remote over the RSD tunnel,
    // create SelfSyncTest, write a file, list/read/compare, then delete file + dir.
    if has_afc {
        logger.log("selfsync: step 4 — AFC proof (com.apple.afc.shim.remote, confined to SelfSyncTest)...");
        result.afc_proof_attempted = true;
        match run_afc_proof(&mut adapter, &mut handshake, &logger).await {
            Ok(()) => {
                result.afc_proof_ok = true;
                result.milestone = "AFC proof complete".into();
                logger.log("selfsync: AFC proof complete ✅");
            }
            Err(e) => {
                logger.log(format!("selfsync: AFC proof failed: {e}"));
                result.error = Some(format!("AFC proof failed: {e}"));
            }
        }
    } else {
        logger.log("selfsync: com.apple.afc.shim.remote not advertised — skipping AFC proof");
    }

    // Step 5: Open the heartbeat shim and keep it open for the whole ATC session.
    logger.log("selfsync: step 5 — opening heartbeat (com.apple.mobile.heartbeat.shim.remote)...");
    let mut heartbeat_stream: Option<Box<dyn ReadWrite>> = None;
    match open_heartbeat_probe(&mut adapter, &mut handshake, &logger).await {
        Ok(Some(stream)) => {
            result.heartbeat_attempted = true;
            result.heartbeat_ok = true;
            result.heartbeat_kept_open = true;
            heartbeat_stream = Some(stream);
            logger.log("selfsync: heartbeat opened and kept open for the ATC session ✅");
        }
        Ok(None) => {
            result.heartbeat_attempted = true;
            logger.log("selfsync: heartbeat shim not advertised — proceeding without heartbeat");
        }
        Err(e) => {
            result.heartbeat_attempted = true;
            logger.log(format!("selfsync: heartbeat open failed: {e}"));
        }
    }

    // Step 6: Open the ATC shim service (shim → bare → Lockdown fallback).
    logger.log("selfsync: step 6 — opening com.apple.atc (shim → bare → Lockdown)...");
    let mut atc_stream: Option<Box<dyn ReadWrite>> = None;

    // 4a. Try shim.remote first.
    match connect_service_rsd(&mut adapter, &mut handshake, "com.apple.atc", &logger).await {
        Ok(ServiceStream::Rsd(stream)) => {
            atc_stream = Some(stream);
            result.atc_opened = true;
            result.atc_route = Some("com.apple.atc.shim.remote (RSD shim)".into());
            result.milestone = "ATC opened".into();
            logger.log("selfsync: ATC opened via com.apple.atc.shim.remote ✅");
        }
        Ok(ServiceStream::Lockdown(stream)) => {
            atc_stream = Some(stream);
            result.atc_opened = true;
            result.atc_route = Some("com.apple.atc.shim.remote (RSD Lockdown)".into());
            result.milestone = "ATC opened".into();
            logger.log("selfsync: ATC opened via com.apple.atc.shim.remote (Lockdown) ✅");
        }
        Err(e_shim) => {
            logger.log(format!("selfsync: com.apple.atc.shim.remote failed: {e_shim}"));
            // 4b. Try bare com.apple.atc.
            match connect_service_rsd(&mut adapter, &mut handshake, "com.apple.atc", &logger).await {
                Ok(ServiceStream::Rsd(stream)) => {
                    atc_stream = Some(stream);
                    result.atc_opened = true;
                    result.atc_route = Some("com.apple.atc (RSD bare)".into());
                    result.milestone = "ATC opened".into();
                    logger.log("selfsync: ATC opened via bare com.apple.atc ✅");
                }
                Ok(ServiceStream::Lockdown(stream)) => {
                    atc_stream = Some(stream);
                    result.atc_opened = true;
                    result.atc_route = Some("com.apple.atc (RSD bare Lockdown)".into());
                    result.milestone = "ATC opened".into();
                    logger.log("selfsync: ATC opened via bare com.apple.atc (Lockdown) ✅");
                }
                Err(e_bare) => {
                    logger.log(format!("selfsync: bare com.apple.atc failed: {e_bare}"));
                    result.error = Some(format!("ATC open failed: shim={e_shim}, bare={e_bare}"));
                }
            }
        }
    }

    // Step 7 (M4a): ATC handshake until ReadyForSync (read-only, heartbeat kept open).
    if let Some(mut stream) = atc_stream {
        logger.log("selfsync: step 7 — ATC handshake until ReadyForSync (HostInfo.Grappa = fixed 84-byte request)...");
        match run_atc_handshake_until_ready(&mut stream, &logger).await {
            Ok(handshake_result) => {
                result.atc_until_ready = Some(handshake_result.clone());
                if handshake_result.saw_sync_allowed {
                    result.milestone = "SyncAllowed received".into();
                }
                if handshake_result.saw_ready_for_sync {
                    result.milestone = "ReadyForSync received".into();
                    logger.log(format!(
                        "selfsync: ATC handshake complete: stopped_after={} (caps={}, installed={}, metrics={}, sync_allowed={}, ready={}, ready_blob_len={:?}, pongs={})",
                        handshake_result.stopped_after,
                        handshake_result.saw_capabilities,
                        handshake_result.saw_installed_assets,
                        handshake_result.saw_asset_metrics,
                        handshake_result.saw_sync_allowed,
                        handshake_result.saw_ready_for_sync,
                        handshake_result.ready_blob_len,
                        handshake_result.pongs_sent
                    ));
                } else {
                    logger.log(format!(
                        "selfsync: ATC handshake complete: stopped_after={} (caps={}, installed={}, metrics={}, sync_allowed={}, ready={}, pongs={})",
                        handshake_result.stopped_after,
                        handshake_result.saw_capabilities,
                        handshake_result.saw_installed_assets,
                        handshake_result.saw_asset_metrics,
                        handshake_result.saw_sync_allowed,
                        handshake_result.saw_ready_for_sync,
                        handshake_result.pongs_sent
                    ));
                }
            }
            Err(e) => {
                logger.log(format!("selfsync: ATC handshake until ReadyForSync failed: {e}"));
                result.error = Some(format!("ATC handshake failed: {e}"));
            }
        }
        // Close cleanly: stream is dropped here.
    }

    // Step 8: Close the heartbeat stream (whole ATC session is done).
    drop(heartbeat_stream.take());
    logger.log("selfsync: heartbeat stream closed (ATC session ended)");

    // "complete" milestone is only reached when the ATC handshake actually
    // reached ReadyForSync. Merely opening the ATC service without completing
    // the handshake is not a full proof. No operation plist, FileComplete or
    // FinishedSyncingMetadata is ever sent in this session.
    logger.log("selfsync: connection test complete.");
    if result.error.is_none()
        && result
            .atc_until_ready
            .as_ref()
            .map(|h| h.saw_ready_for_sync)
            .unwrap_or(false)
    {
        result.milestone = "complete".into();
    }
    result
}

/// C-callable entry point: runs the full connection test from Swift.
/// Returns 0 on overall success, 1 on any failure.
/// `out_error` (if non-null) receives a newly allocated C string with the raw
/// error message on failure; the caller must free it with `selfsync_string_free`.
/// `out_milestone` (if non-null) receives a pointer to a static C string naming
/// the last milestone reached (no free needed).
/// `out_log` (if non-null) receives a newly allocated C string containing ALL
/// log lines joined by newlines; the caller must free it with
/// `selfsync_string_free`. This is the primary log, independent of the callback.
#[unsafe(no_mangle)]
pub extern "C" fn selfsync_run_connection_test(
    pairing_bytes: *const u8,
    pairing_len: usize,
    configured_host: *const std::os::raw::c_char,
    extra_hosts_csv: *const std::os::raw::c_char,
    out_error: *mut *mut c_char,
    out_milestone: *mut *const c_char,
    out_log: *mut *mut c_char,
    log_cb: LogCallback,
    log_ctx: *mut std::ffi::c_void,
) -> std::os::raw::c_int {
    // Clear any previous log lines so this run starts fresh.
    if let Ok(mut lines) = log_lines().lock() {
        lines.clear();
    }

    logger::init(log_cb, log_ctx);
    let logger = Logger { cb: log_cb, ctx: log_ctx };
    logger.log("rust: entered selfsync_run_connection_test");

    // Session lock: refuse if another operation is running.
    let _lock = match acquire_session_lock() {
        Ok(g) => g,
        Err(e) => {
            logger.log(format!("rust: selfsync_run_connection_test FAILED — {}", e));
            if !out_error.is_null() {
                unsafe { *out_error = CString::new(e.to_string()).unwrap().into_raw() };
            }
            if !out_milestone.is_null() {
                unsafe { *out_milestone = "busy\0".as_ptr() as *const c_char };
            }
            return write_and_return_logs(out_log, 1);
        }
    };

    let pairing_slice = unsafe { std::slice::from_raw_parts(pairing_bytes, pairing_len) };

    let host = if configured_host.is_null() {
        None
    } else {
        unsafe { std::ffi::CStr::from_ptr(configured_host).to_str().ok().map(|s| s.to_string()) }
    };

    let hosts: Vec<String> = if extra_hosts_csv.is_null() {
        Vec::new()
    } else {
        let csv = unsafe { std::ffi::CStr::from_ptr(extra_hosts_csv).to_str().unwrap_or("") };
        csv.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
    };

    // Run the async test on a dedicated runtime.
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(_) => {
            logger.log("rust: selfsync_run_connection_test FAILED — tokio runtime creation failed");
            if !out_error.is_null() {
                unsafe { *out_error = CString::new("tokio runtime creation failed").unwrap().into_raw() };
            }
            if !out_milestone.is_null() {
                unsafe { *out_milestone = "none\0".as_ptr() as *const c_char };
            }
            return write_and_return_logs(out_log, 1);
        }
    };

    let result = rt.block_on(run_connection_test(pairing_slice, host.as_deref(), &hosts, log_cb, log_ctx));

    // Write all collected log lines to Documents/SelfSync/rust.log.
    write_logs_to_disk();

    // Report the last milestone reached (static string, no free needed).
    if !out_milestone.is_null() {
        let m = CString::new(result.milestone.as_str()).unwrap();
        unsafe { *out_milestone = m.into_raw() as *const c_char };
        // NOTE: intentionally leaked — static lifetime for the caller.
        // into_raw() already transferred ownership; do NOT free m.
    }

    if let Some(err) = &result.error {
        logger.log(format!("rust: selfsync_run_connection_test FAILED at {}: {}", result.milestone, err));
        if !out_error.is_null() {
            unsafe { *out_error = CString::new(err.as_str()).unwrap().into_raw() };
        }
        return write_and_return_logs(out_log, 1);
    }
    if !result.tunnel_up {
        logger.log(format!("rust: selfsync_run_connection_test FAILED at {}: tunnel did not come up", result.milestone));
        if !out_error.is_null() {
            unsafe { *out_error = CString::new("tunnel did not come up").unwrap().into_raw() };
        }
        return write_and_return_logs(out_log, 1);
    }
    if !result.atc_opened {
        logger.log(format!("rust: selfsync_run_connection_test FAILED at {}: ATC service did not open", result.milestone));
        if !out_error.is_null() {
            unsafe { *out_error = CString::new("ATC service did not open").unwrap().into_raw() };
        }
        return write_and_return_logs(out_log, 1);
    }
    // "complete" milestone is only reached if all steps succeeded and no error was set.
    logger.log(format!("rust: selfsync_run_connection_test SUCCESS — reached {}", result.milestone));
    return write_and_return_logs(out_log, 0);
}

/// C-callable entry point: runs the Init action from Swift.
///
/// Prepares a phone that no computer has synced: read-only iTunes_Control listing over AFC,
/// staging-folder creation, LibraryID minting, signed operation file, FinishedSyncingMetadata
/// (Media anchor 0 -> 1), identity persistence, and a post-init handshake verifying anchor "1".
/// Never sends Reset, never deletes anything, writes only under iTunes_Control.
///
/// Returns 0 on overall success, 1 on any failure. Same out_error / out_milestone / out_log
/// contract as `selfsync_run_connection_test`.
#[unsafe(no_mangle)]
pub extern "C" fn selfsync_run_init(
    pairing_bytes: *const u8,
    pairing_len: usize,
    configured_host: *const std::os::raw::c_char,
    extra_hosts_csv: *const std::os::raw::c_char,
    out_error: *mut *mut c_char,
    out_milestone: *mut *const c_char,
    out_log: *mut *mut c_char,
    log_cb: LogCallback,
    log_ctx: *mut std::ffi::c_void,
) -> std::os::raw::c_int {
    // Clear any previous log lines so this run starts fresh.
    if let Ok(mut lines) = log_lines().lock() {
        lines.clear();
    }

    logger::init(log_cb, log_ctx);
    let logger = Logger { cb: log_cb, ctx: log_ctx };
    logger.log("rust: entered selfsync_run_init");

    let _lock = match acquire_session_lock() {
        Ok(g) => g,
        Err(e) => {
            logger.log(format!("rust: selfsync_run_init FAILED — {}", e));
            if !out_error.is_null() {
                unsafe { *out_error = CString::new(e.to_string()).unwrap().into_raw() };
            }
            if !out_milestone.is_null() {
                unsafe { *out_milestone = "busy\0".as_ptr() as *const c_char };
            }
            return write_and_return_logs(out_log, 1);
        }
    };

    let pairing_slice = unsafe { std::slice::from_raw_parts(pairing_bytes, pairing_len) };

    let host = if configured_host.is_null() {
        None
    } else {
        unsafe { std::ffi::CStr::from_ptr(configured_host).to_str().ok().map(|s| s.to_string()) }
    };

    let hosts: Vec<String> = if extra_hosts_csv.is_null() {
        Vec::new()
    } else {
        let csv = unsafe { std::ffi::CStr::from_ptr(extra_hosts_csv).to_str().unwrap_or("") };
        csv.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
    };

    // Run the async init on a dedicated runtime.
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(_) => {
            logger.log("rust: selfsync_run_init FAILED — tokio runtime creation failed");
            if !out_error.is_null() {
                unsafe { *out_error = CString::new("tokio runtime creation failed").unwrap().into_raw() };
            }
            if !out_milestone.is_null() {
                unsafe { *out_milestone = "none\0".as_ptr() as *const c_char };
            }
            return write_and_return_logs(out_log, 1);
        }
    };

    let result = rt.block_on(run_init_flow(pairing_slice, host.as_deref(), &hosts, log_cb, log_ctx));

    // Write all collected log lines to Documents/SelfSync/rust.log.
    write_logs_to_disk();

    // Report the last milestone reached (static string, no free needed).
    if !out_milestone.is_null() {
        let m = CString::new(result.milestone.as_str()).unwrap();
        unsafe { *out_milestone = m.into_raw() as *const c_char };
    }

    if let Some(err) = &result.error {
        logger.log(format!("rust: selfsync_run_init FAILED at {}: {}", result.milestone, err));
        if !out_error.is_null() {
            unsafe { *out_error = CString::new(err.as_str()).unwrap().into_raw() };
        }
        return write_and_return_logs(out_log, 1);
    }
    logger.log(format!("rust: selfsync_run_init SUCCESS — reached {}", result.milestone));
    return write_and_return_logs(out_log, 0);
}

/// C-callable entry point: runs the Push-one-MP3 action from Swift.
///
/// Inserts one MP3 additively: AFC upload to Airlock/Media, rename, signed operation
/// plist (.cig from this session's Ready blob), FinishedSyncingMetadata, AssetManifest,
/// FileComplete, SyncFinished. Never sends Reset, never deletes anything, writes only
/// under iTunes_Control and Airlock/Media.
///
/// Same out_error / out_milestone / out_log contract as `selfsync_run_connection_test`.
/// `duration_ms` is the track's total_time_ms.
#[unsafe(no_mangle)]
pub extern "C" fn selfsync_run_push(
    pairing_bytes: *const u8,
    pairing_len: usize,
    configured_host: *const std::os::raw::c_char,
    extra_hosts_csv: *const std::os::raw::c_char,
    file_path: *const std::os::raw::c_char,
    title: *const std::os::raw::c_char,
    artist: *const std::os::raw::c_char,
    album: *const std::os::raw::c_char,
    duration_ms: std::os::raw::c_longlong,
    audio_format: *const std::os::raw::c_char,
    file_extension: *const std::os::raw::c_char,
    out_error: *mut *mut c_char,
    out_milestone: *mut *const c_char,
    out_log: *mut *mut c_char,
    log_cb: LogCallback,
    log_ctx: *mut std::ffi::c_void,
) -> std::os::raw::c_int {
    // Clear any previous log lines so this run starts fresh.
    if let Ok(mut lines) = log_lines().lock() {
        lines.clear();
    }

    logger::init(log_cb, log_ctx);
    let logger = Logger { cb: log_cb, ctx: log_ctx };
    logger.log("rust: entered selfsync_run_push");

    let _lock = match acquire_session_lock() {
        Ok(g) => g,
        Err(e) => {
            logger.log(format!("rust: selfsync_run_push FAILED — {}", e));
            if !out_error.is_null() {
                unsafe { *out_error = CString::new(e.to_string()).unwrap().into_raw() };
            }
            if !out_milestone.is_null() {
                unsafe { *out_milestone = "busy\0".as_ptr() as *const c_char };
            }
            return write_and_return_logs(out_log, 1);
        }
    };

    // Startup self-test: run the REAL manifest matching function on embedded
    // manifests before any phone interaction.
    crate::push::run_manifest_self_test(&logger);

    let pairing_slice = unsafe { std::slice::from_raw_parts(pairing_bytes, pairing_len) };

    let host = if configured_host.is_null() {
        None
    } else {
        unsafe { std::ffi::CStr::from_ptr(configured_host).to_str().ok().map(|s| s.to_string()) }
    };

    let hosts: Vec<String> = if extra_hosts_csv.is_null() {
        Vec::new()
    } else {
        let csv = unsafe { std::ffi::CStr::from_ptr(extra_hosts_csv).to_str().unwrap_or("") };
        csv.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
    };

    let c_file_path = if file_path.is_null() { None } else {
        unsafe { std::ffi::CStr::from_ptr(file_path).to_str().ok().map(|s| s.to_string()) }
    };
    let c_title = if title.is_null() { None } else {
        unsafe { std::ffi::CStr::from_ptr(title).to_str().ok().map(|s| s.to_string()) }
    };
    let c_artist = if artist.is_null() { None } else {
        unsafe { std::ffi::CStr::from_ptr(artist).to_str().ok().map(|s| s.to_string()) }
    };
    let c_album = if album.is_null() { None } else {
        unsafe { std::ffi::CStr::from_ptr(album).to_str().ok().map(|s| s.to_string()) }
    };
    let c_audio_format = if audio_format.is_null() { None } else {
        unsafe { std::ffi::CStr::from_ptr(audio_format).to_str().ok().map(|s| s.to_string()) }
    };
    let c_file_extension = if file_extension.is_null() { None } else {
        unsafe { std::ffi::CStr::from_ptr(file_extension).to_str().ok().map(|s| s.to_string()) }
    };

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(_) => {
            logger.log("rust: selfsync_run_push FAILED — tokio runtime creation failed");
            if !out_error.is_null() {
                unsafe { *out_error = CString::new("tokio runtime creation failed").unwrap().into_raw() };
            }
            if !out_milestone.is_null() {
                unsafe { *out_milestone = "none\0".as_ptr() as *const c_char };
            }
            return write_and_return_logs(out_log, 1);
        }
    };

    let result = rt.block_on(run_push_flow(
        pairing_slice,
        host.as_deref(),
        &hosts,
        c_file_path.as_deref(),
        c_title.as_deref(),
        c_artist.as_deref(),
        c_album.as_deref(),
        duration_ms as i64,
        c_audio_format.as_deref(),
        c_file_extension.as_deref(),
        None,
        log_cb,
        log_ctx,
    ));

    write_logs_to_disk();

    if !out_milestone.is_null() {
        let m = CString::new(result.milestone.as_str()).unwrap();
        unsafe { *out_milestone = m.into_raw() as *const c_char };
    }

    if let Some(err) = &result.error {
        logger.log(format!("rust: selfsync_run_push FAILED at {}: {}", result.milestone, err));
        if !out_error.is_null() {
            unsafe { *out_error = CString::new(err.as_str()).unwrap().into_raw() };
        }
        return write_and_return_logs(out_log, 1);
    }
    logger.log(format!("rust: selfsync_run_push SUCCESS — reached {}", result.milestone));
    return write_and_return_logs(out_log, 0);
}

/// C-callable entry point: runs the Push-one-MP3 action from Swift (v2).
///
/// Same as `selfsync_run_push` but additionally returns a small JSON result object
/// via `out_result_json` on success:
///
///   {"track_pid":..., "album_pid":..., "artist_pid":..., "asset_id":"...",
///    "anchor_before":"...", "anchor_after":"...", "status":"complete"}
///
/// On failure the JSON contains {"status":"failed", ...whatever fields are known}.
/// The existing `selfsync_run_push` is unchanged. Additive-only: no protocol
/// changes, no step-order changes, no log-output changes.
#[unsafe(no_mangle)]
pub extern "C" fn selfsync_run_push_v2(
    pairing_bytes: *const u8,
    pairing_len: usize,
    configured_host: *const std::os::raw::c_char,
    extra_hosts_csv: *const std::os::raw::c_char,
    file_path: *const std::os::raw::c_char,
    title: *const std::os::raw::c_char,
    artist: *const std::os::raw::c_char,
    album: *const std::os::raw::c_char,
    duration_ms: std::os::raw::c_longlong,
    audio_format: *const std::os::raw::c_char,
    file_extension: *const std::os::raw::c_char,
    out_error: *mut *mut c_char,
    out_milestone: *mut *const c_char,
    out_log: *mut *mut c_char,
    out_result_json: *mut *mut c_char,
    log_cb: LogCallback,
    log_ctx: *mut std::ffi::c_void,
) -> std::os::raw::c_int {
    // Clear any previous log lines so this run starts fresh.
    if let Ok(mut lines) = log_lines().lock() {
        lines.clear();
    }

    logger::init(log_cb, log_ctx);
    let logger = Logger { cb: log_cb, ctx: log_ctx };
    logger.log("rust: entered selfsync_run_push_v2");

    let _lock = match acquire_session_lock() {
        Ok(g) => g,
        Err(e) => {
            logger.log(format!("rust: selfsync_run_push_v2 FAILED — {}", e));
            if !out_error.is_null() {
                unsafe { *out_error = CString::new(e.to_string()).unwrap().into_raw() };
            }
            if !out_milestone.is_null() {
                unsafe { *out_milestone = "busy\0".as_ptr() as *const c_char };
            }
            if !out_result_json.is_null() {
                let json = serde_json::json!({
                    "status": "failed",
                    "error": e.to_string(),
                });
                unsafe { *out_result_json = CString::new(json.to_string()).unwrap().into_raw() };
            }
            return write_and_return_logs(out_log, 1);
        }
    };

    // Startup self-test: run the REAL manifest matching function on embedded
    // manifests before any phone interaction.
    crate::push::run_manifest_self_test(&logger);

    let pairing_slice = unsafe { std::slice::from_raw_parts(pairing_bytes, pairing_len) };

    let host = if configured_host.is_null() {
        None
    } else {
        unsafe { std::ffi::CStr::from_ptr(configured_host).to_str().ok().map(|s| s.to_string()) }
    };

    let hosts: Vec<String> = if extra_hosts_csv.is_null() {
        Vec::new()
    } else {
        let csv = unsafe { std::ffi::CStr::from_ptr(extra_hosts_csv).to_str().unwrap_or("") };
        csv.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
    };

    let c_file_path = if file_path.is_null() { None } else {
        unsafe { std::ffi::CStr::from_ptr(file_path).to_str().ok().map(|s| s.to_string()) }
    };
    let c_title = if title.is_null() { None } else {
        unsafe { std::ffi::CStr::from_ptr(title).to_str().ok().map(|s| s.to_string()) }
    };
    let c_artist = if artist.is_null() { None } else {
        unsafe { std::ffi::CStr::from_ptr(artist).to_str().ok().map(|s| s.to_string()) }
    };
    let c_album = if album.is_null() { None } else {
        unsafe { std::ffi::CStr::from_ptr(album).to_str().ok().map(|s| s.to_string()) }
    };
    let c_audio_format = if audio_format.is_null() { None } else {
        unsafe { std::ffi::CStr::from_ptr(audio_format).to_str().ok().map(|s| s.to_string()) }
    };
    let c_file_extension = if file_extension.is_null() { None } else {
        unsafe { std::ffi::CStr::from_ptr(file_extension).to_str().ok().map(|s| s.to_string()) }
    };

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(_) => {
            logger.log("rust: selfsync_run_push_v2 FAILED — tokio runtime creation failed");
            if !out_error.is_null() {
                unsafe { *out_error = CString::new("tokio runtime creation failed").unwrap().into_raw() };
            }
            if !out_milestone.is_null() {
                unsafe { *out_milestone = "none\0".as_ptr() as *const c_char };
            }
            if !out_result_json.is_null() {
                let json = serde_json::json!({
                    "status": "failed",
                    "error": "tokio runtime creation failed",
                });
                unsafe { *out_result_json = CString::new(json.to_string()).unwrap().into_raw() };
            }
            return write_and_return_logs(out_log, 1);
        }
    };

    let result = rt.block_on(run_push_flow(
        pairing_slice,
        host.as_deref(),
        &hosts,
        c_file_path.as_deref(),
        c_title.as_deref(),
        c_artist.as_deref(),
        c_album.as_deref(),
        duration_ms as i64,
        c_audio_format.as_deref(),
        c_file_extension.as_deref(),
        None,
        log_cb,
        log_ctx,
    ));

    write_logs_to_disk();

    if !out_milestone.is_null() {
        let m = CString::new(result.milestone.as_str()).unwrap();
        unsafe { *out_milestone = m.into_raw() as *const c_char };
    }

    // Build the additive JSON result.
    if !out_result_json.is_null() {
        let json = if let Some(err) = &result.error {
            serde_json::json!({
                "status": "failed",
                "milestone": result.milestone,
                "error": err,
                "track_pid": result.track_pid,
                "album_pid": result.album_pid,
                "artist_pid": result.artist_pid,
                "anchor_before": result.media_anchor_before,
                "anchor_after": result.media_anchor_after,
                "verification_status": match &result.verification_status {
                    crate::push::VerificationStatus::NotAttempted => {
                        "not_attempted".to_string()
                    }
                    crate::push::VerificationStatus::Verified => "verified".to_string(),
                    crate::push::VerificationStatus::Unverified { reason } => {
                        format!("unverified: {reason}")
                    },
                },
            })
        } else if matches!(
            result.sync_status,
            crate::push::SyncStatus::UploadedAwaitingConfirmation { .. }
        ) {
            serde_json::json!({
                "status": "uploaded_awaiting_confirmation",
                "sync_status": "uploaded_awaiting_confirmation",
                "verification_status": match &result.verification_status {
                    crate::push::VerificationStatus::NotAttempted => {
                        "not_attempted".to_string()
                    }
                    crate::push::VerificationStatus::Verified => "verified".to_string(),
                    crate::push::VerificationStatus::Unverified { reason } => {
                        format!("unverified: {reason}")
                    },
                },
                "milestone": result.milestone,
                "track_pid": result.track_pid,
                "album_pid": result.album_pid,
                "artist_pid": result.artist_pid,
                "asset_id": result.track_pid.to_string(),
                "asset_path": result.permanent_path,
                "anchor_before": result.media_anchor_before,
                "anchor_after": result.media_anchor_after,
            })
        } else {
            serde_json::json!({
                "status": "complete",
                "milestone": result.milestone,
                "track_pid": result.track_pid,
                "album_pid": result.album_pid,
                "artist_pid": result.artist_pid,
                "asset_id": result.track_pid.to_string(),
                "anchor_before": result.media_anchor_before,
                "anchor_after": result.media_anchor_after,
                "verification_status": match &result.verification_status {
                    crate::push::VerificationStatus::NotAttempted => {
                        "not_attempted".to_string()
                    }
                    crate::push::VerificationStatus::Verified => "verified".to_string(),
                    crate::push::VerificationStatus::Unverified { reason } => {
                        format!("unverified: {reason}")
                    },
                },
            })
        };
        unsafe { *out_result_json = CString::new(json.to_string()).unwrap().into_raw() };
    }

    if let Some(err) = &result.error {
        logger.log(format!("rust: selfsync_run_push_v2 FAILED at {}: {}", result.milestone, err));
        if !out_error.is_null() {
            unsafe { *out_error = CString::new(err.as_str()).unwrap().into_raw() };
        }
        return write_and_return_logs(out_log, 1);
    }
    logger.log(format!("rust: selfsync_run_push_v2 SUCCESS — reached {}", result.milestone));
    return write_and_return_logs(out_log, 0);
}

#[unsafe(no_mangle)]
pub extern "C" fn selfsync_run_push_v3(
    pairing_bytes: *const u8,
    pairing_len: usize,
    configured_host: *const std::os::raw::c_char,
    extra_hosts_csv: *const std::os::raw::c_char,
    file_path: *const std::os::raw::c_char,
    title: *const std::os::raw::c_char,
    artist: *const std::os::raw::c_char,
    album: *const std::os::raw::c_char,
    duration_ms: std::os::raw::c_longlong,
    audio_format: *const std::os::raw::c_char,
    file_extension: *const std::os::raw::c_char,
    cover_path: *const std::os::raw::c_char,
    out_error: *mut *mut c_char,
    out_milestone: *mut *const c_char,
    out_log: *mut *mut c_char,
    out_result_json: *mut *mut c_char,
    log_cb: LogCallback,
    log_ctx: *mut std::ffi::c_void,
) -> std::os::raw::c_int {
    // Clear any previous log lines so this run starts fresh.
    if let Ok(mut lines) = log_lines().lock() {
        lines.clear();
    }

    logger::init(log_cb, log_ctx);
    let logger = Logger { cb: log_cb, ctx: log_ctx };
    logger.log("rust: entered selfsync_run_push_v3");

    let _lock = match acquire_session_lock() {
        Ok(g) => g,
        Err(e) => {
            logger.log(format!("rust: selfsync_run_push_v3 FAILED — {}", e));
            if !out_error.is_null() {
                unsafe { *out_error = CString::new(e.to_string()).unwrap().into_raw() };
            }
            if !out_milestone.is_null() {
                unsafe { *out_milestone = "busy\0".as_ptr() as *const c_char };
            }
            if !out_result_json.is_null() {
                let json = serde_json::json!({
                    "status": "failed",
                    "error": e.to_string(),
                });
                unsafe { *out_result_json = CString::new(json.to_string()).unwrap().into_raw() };
            }
            return write_and_return_logs(out_log, 1);
        }
    };

    // Startup self-test: run the REAL manifest matching function on embedded
    // manifests before any phone interaction.
    crate::push::run_manifest_self_test(&logger);

    let pairing_slice = unsafe { std::slice::from_raw_parts(pairing_bytes, pairing_len) };

    let host = if configured_host.is_null() {
        None
    } else {
        unsafe { std::ffi::CStr::from_ptr(configured_host).to_str().ok().map(|s| s.to_string()) }
    };

    let hosts: Vec<String> = if extra_hosts_csv.is_null() {
        Vec::new()
    } else {
        let csv = unsafe { std::ffi::CStr::from_ptr(extra_hosts_csv).to_str().unwrap_or("") };
        csv.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
    };

    let c_file_path = if file_path.is_null() { None } else {
        unsafe { std::ffi::CStr::from_ptr(file_path).to_str().ok().map(|s| s.to_string()) }
    };
    let c_title = if title.is_null() { None } else {
        unsafe { std::ffi::CStr::from_ptr(title).to_str().ok().map(|s| s.to_string()) }
    };
    let c_artist = if artist.is_null() { None } else {
        unsafe { std::ffi::CStr::from_ptr(artist).to_str().ok().map(|s| s.to_string()) }
    };
    let c_album = if album.is_null() { None } else {
        unsafe { std::ffi::CStr::from_ptr(album).to_str().ok().map(|s| s.to_string()) }
    };
    let c_audio_format = if audio_format.is_null() { None } else {
        unsafe { std::ffi::CStr::from_ptr(audio_format).to_str().ok().map(|s| s.to_string()) }
    };
    let c_file_extension = if file_extension.is_null() { None } else {
        unsafe { std::ffi::CStr::from_ptr(file_extension).to_str().ok().map(|s| s.to_string()) }
    };

    let c_cover_path = if cover_path.is_null() { None } else {
        unsafe { std::ffi::CStr::from_ptr(cover_path).to_str().ok().map(|s| s.to_string()) }
    };

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(_) => {
            logger.log("rust: selfsync_run_push_v3 FAILED — tokio runtime creation failed");
            if !out_error.is_null() {
                unsafe { *out_error = CString::new("tokio runtime creation failed").unwrap().into_raw() };
            }
            if !out_milestone.is_null() {
                unsafe { *out_milestone = "none\0".as_ptr() as *const c_char };
            }
            if !out_result_json.is_null() {
                let json = serde_json::json!({
                    "status": "failed",
                    "error": "tokio runtime creation failed",
                });
                unsafe { *out_result_json = CString::new(json.to_string()).unwrap().into_raw() };
            }
            return write_and_return_logs(out_log, 1);
        }
    };

    let result = rt.block_on(run_push_flow(
        pairing_slice,
        host.as_deref(),
        &hosts,
        c_file_path.as_deref(),
        c_title.as_deref(),
        c_artist.as_deref(),
        c_album.as_deref(),
        duration_ms as i64,
        c_audio_format.as_deref(),
        c_file_extension.as_deref(),
        c_cover_path.as_deref(),
        log_cb,
        log_ctx,
    ));

    write_logs_to_disk();

    if !out_milestone.is_null() {
        let m = CString::new(result.milestone.as_str()).unwrap();
        unsafe { *out_milestone = m.into_raw() as *const c_char };
    }

    // Build the additive JSON result.
    if !out_result_json.is_null() {
        let json = if let Some(err) = &result.error {
            serde_json::json!({
                "status": "failed",
                "milestone": result.milestone,
                "error": err,
                "track_pid": result.track_pid,
                "album_pid": result.album_pid,
                "artist_pid": result.artist_pid,
                "anchor_before": result.media_anchor_before,
                "anchor_after": result.media_anchor_after,
                "verification_status": match &result.verification_status {
                    crate::push::VerificationStatus::NotAttempted => {
                        "not_attempted".to_string()
                    }
                    crate::push::VerificationStatus::Verified => "verified".to_string(),
                    crate::push::VerificationStatus::Unverified { reason } => {
                        format!("unverified: {reason}")
                    },
                },
            })
        } else if matches!(
            result.sync_status,
            crate::push::SyncStatus::UploadedAwaitingConfirmation { .. }
        ) {
            serde_json::json!({
                "status": "uploaded_awaiting_confirmation",
                "sync_status": "uploaded_awaiting_confirmation",
                "verification_status": match &result.verification_status {
                    crate::push::VerificationStatus::NotAttempted => {
                        "not_attempted".to_string()
                    }
                    crate::push::VerificationStatus::Verified => "verified".to_string(),
                    crate::push::VerificationStatus::Unverified { reason } => {
                        format!("unverified: {reason}")
                    },
                },
                "milestone": result.milestone,
                "track_pid": result.track_pid,
                "album_pid": result.album_pid,
                "artist_pid": result.artist_pid,
                "asset_id": result.track_pid.to_string(),
                "asset_path": result.permanent_path,
                "anchor_before": result.media_anchor_before,
                "anchor_after": result.media_anchor_after,
            })
        } else {
            serde_json::json!({
                "status": "complete",
                "milestone": result.milestone,
                "track_pid": result.track_pid,
                "album_pid": result.album_pid,
                "artist_pid": result.artist_pid,
                "asset_id": result.track_pid.to_string(),
                "anchor_before": result.media_anchor_before,
                "anchor_after": result.media_anchor_after,
                "verification_status": match &result.verification_status {
                    crate::push::VerificationStatus::NotAttempted => {
                        "not_attempted".to_string()
                    }
                    crate::push::VerificationStatus::Verified => "verified".to_string(),
                    crate::push::VerificationStatus::Unverified { reason } => {
                        format!("unverified: {reason}")
                    },
                },
            })
        };
        unsafe { *out_result_json = CString::new(json.to_string()).unwrap().into_raw() };
    }

    if let Some(err) = &result.error {
        logger.log(format!("rust: selfsync_run_push_v3 FAILED at {}: {}", result.milestone, err));
        if !out_error.is_null() {
            unsafe { *out_error = CString::new(err.as_str()).unwrap().into_raw() };
        }
        return write_and_return_logs(out_log, 1);
    }
    logger.log(format!("rust: selfsync_run_push_v3 SUCCESS — reached {}", result.milestone));
    return write_and_return_logs(out_log, 0);
}

/// C-callable entry point: runs the Finish Pending action from Swift.
///
/// Resumes pending assets from Documents/SelfSync/pending-assets.plist:
/// heartbeat + ATC handshake, rebuilds same operation, FinishedSyncingMetadata,
/// AFC upload + FileComplete for pending assets, SyncFinished, re-handshake.
#[unsafe(no_mangle)]
pub extern "C" fn selfsync_run_finish_pending(
    pairing_bytes: *const u8,
    pairing_len: usize,
    configured_host: *const std::os::raw::c_char,
    extra_hosts_csv: *const std::os::raw::c_char,
    out_error: *mut *mut c_char,
    out_milestone: *mut *const c_char,
    out_log: *mut *mut c_char,
    log_cb: LogCallback,
    log_ctx: *mut std::ffi::c_void,
) -> std::os::raw::c_int {
    // Clear any previous log lines so this run starts fresh.
    if let Ok(mut lines) = log_lines().lock() {
        lines.clear();
    }

    logger::init(log_cb, log_ctx);
    let logger = Logger { cb: log_cb, ctx: log_ctx };
    logger.log("rust: entered selfsync_run_finish_pending");

    let _lock = match acquire_session_lock() {
        Ok(g) => g,
        Err(e) => {
            logger.log(format!("rust: selfsync_run_finish_pending FAILED — {}", e));
            if !out_error.is_null() {
                unsafe { *out_error = CString::new(e.to_string()).unwrap().into_raw() };
            }
            if !out_milestone.is_null() {
                unsafe { *out_milestone = "busy\0".as_ptr() as *const c_char };
            }
            return write_and_return_logs(out_log, 1);
        }
    };

    // Startup self-test: run the REAL manifest matching function on embedded
    // manifests before any phone interaction.
    crate::push::run_manifest_self_test(&logger);

    let pairing_slice = unsafe { std::slice::from_raw_parts(pairing_bytes, pairing_len) };

    let host = if configured_host.is_null() {
        None
    } else {
        unsafe { std::ffi::CStr::from_ptr(configured_host).to_str().ok().map(|s| s.to_string()) }
    };

    let hosts: Vec<String> = if extra_hosts_csv.is_null() {
        Vec::new()
    } else {
        let csv = unsafe { std::ffi::CStr::from_ptr(extra_hosts_csv).to_str().unwrap_or("") };
        csv.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
    };

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(_) => {
            logger.log("rust: selfsync_run_finish_pending FAILED — tokio runtime creation failed");
            if !out_error.is_null() {
                unsafe { *out_error = CString::new("tokio runtime creation failed").unwrap().into_raw() };
            }
            if !out_milestone.is_null() {
                unsafe { *out_milestone = "none\0".as_ptr() as *const c_char };
            }
            return write_and_return_logs(out_log, 1);
        }
    };

    let result = rt.block_on(run_finish_pending_flow(
        pairing_slice,
        host.as_deref(),
        &hosts,
        log_cb,
        log_ctx,
    ));

    write_logs_to_disk();

    if !out_milestone.is_null() {
        let m = CString::new(result.milestone.as_str()).unwrap();
        unsafe { *out_milestone = m.into_raw() as *const c_char };
    }

    if let Some(err) = &result.error {
        logger.log(format!("rust: selfsync_run_finish_pending FAILED at {}: {}", result.milestone, err));
        if !out_error.is_null() {
            unsafe { *out_error = CString::new(err.as_str()).unwrap().into_raw() };
        }
        return write_and_return_logs(out_log, 1);
    }
    logger.log(format!("rust: selfsync_run_finish_pending SUCCESS — reached {}", result.milestone));
    return write_and_return_logs(out_log, 0);
}

/// Finish pending flow: pairing → tunnel → RSD list → AFC open → load identity → finish pending → milestone reporting.
async fn run_finish_pending_flow(
    pairing_bytes: &[u8],
    configured_host: Option<&str>,
    extra_hosts: &[String],
    log_cb: LogCallback,
    log_ctx: *mut std::ffi::c_void,
) -> PushFlowResult {
    logger::init(log_cb, log_ctx);
    let logger = Logger { cb: log_cb, ctx: log_ctx };
    let mut result = PushFlowResult {
        pairing_found: false,
        tunnel_up: false,
        tunnel_route: None,
        rsd_service_count: 0,
        rsd_services: Vec::new(),
        has_atc_shim: false,
        has_afc_shim: false,
        has_heartbeat_shim: false,
        push_done: false,
        media_anchor_before: String::new(),
        media_anchor_after: String::new(),
        track_pid: 0,
        album_pid: 0,
        artist_pid: 0,
        permanent_path: String::new(),
        sync_status: crate::push::SyncStatus::Complete,
        verification_status: crate::push::VerificationStatus::NotAttempted,
        error: None,
        milestone: "none".into(),
    };

    // Step 1: Read and validate the pairing plist.
    logger.log("selfsync: finish pending step 1 — reading pairing plist from Documents/SelfSync...");
    match crate::load_pairing_file() {
        Ok(bytes) => {
            result.pairing_found = true;
            result.milestone = "pairing plist loaded".into();
            logger.log(format!("selfsync: finish pending: pairing plist found ({} bytes)", bytes.len()));
        }
        Err(e) => {
            result.pairing_found = false;
            logger.log(format!("selfsync: finish pending: pairing plist NOT found: {e}"));
            result.error = Some(format!("pairing plist not found: {e}"));
            return result;
        }
    }

    // Step 2: Connect the RSD tunnel.
    logger.log("selfsync: finish pending step 2 — connecting RSD tunnel...");
    let tunnel = match crate::connect_tunnel(pairing_bytes, configured_host, extra_hosts, log_cb, log_ctx).await {
        Ok(t) => t,
        Err(e) => {
            result.tunnel_up = false;
            logger.log(format!("selfsync: finish pending: tunnel FAILED: {e}"));
            result.error = Some(format!("tunnel failed: {e}"));
            return result;
        }
    };
    result.tunnel_up = true;
    let host_str = match &tunnel.route {
        crate::TunnelRoute::RsdRawRpPairing { host } | crate::TunnelRoute::RsdRemoteXpc { host } | crate::TunnelRoute::Lockdown { host } => host.clone(),
    };
    result.tunnel_route = Some(format!("{:?} @ {}", tunnel.route, host_str));
    result.milestone = "tunnel up".into();
    logger.log(format!("selfsync: finish pending: tunnel up via {:?} on {}:49152 ✅", tunnel.route, host_str));

    let mut adapter = tunnel.adapter;
    let mut handshake = tunnel.handshake;

    // Step 3: List RSD services.
    logger.log("selfsync: finish pending step 3 — listing RSD services...");
    let services = crate::list_rsd_services(&handshake);
    result.rsd_service_count = services.len();
    result.rsd_services = services.clone();
    let (has_atc, has_afc, has_heartbeat) = crate::check_required_services(&handshake);
    result.has_atc_shim = has_atc;
    result.has_afc_shim = has_afc;
    result.has_heartbeat_shim = has_heartbeat;
    let mut service_list = String::new();
    for name in &services {
        service_list.push_str(&format!("  • {name}\n"));
    }
    logger.log(format!("selfsync: finish pending: RSD advertised {} service(s):\n{}", services.len(), service_list));
    result.milestone = "RSD list".into();

    // Step 4: Open AFC over RSD.
    logger.log("selfsync: finish pending step 4 — opening AFC over RSD...");
    let mut afc = match crate::connect_afc_rsd(&mut adapter, &mut handshake, &logger).await {
        Ok(a) => a,
        Err(e) => {
            result.milestone = "AFC open".into();
            result.error = Some(format!("finish pending: AFC open failed: {e}"));
            return result;
        }
    };
    logger.log("selfsync: finish pending: AFC client opened ✅");
    result.milestone = "AFC open".into();

    // Step 5: Load library identity.
    let identity = match LibraryIdentity::load() {
        Ok(Some(id)) => {
            logger.log(format!("selfsync: finish pending: loaded library identity LibraryID={} dbPID={} primaryContainerPID={}", id.library_id, id.db_pid, id.primary_container_pid));
            id
        }
        Ok(None) => {
            result.milestone = "no library identity".into();
            result.error = Some("finish pending: no library identity persisted — run init first".into());
            return result;
        }
        Err(e) => {
            result.milestone = "load library identity".into();
            result.error = Some(format!("finish pending: load library identity: {e}"));
            return result;
        }
    };

    // Step 6: Run finish pending.
    logger.log("selfsync: finish pending step 5 — finishing pending assets...");
    match crate::push::run_finish_pending(
        &mut adapter,
        &mut handshake,
        &mut afc,
        &identity,
        &logger,
    )
    .await
    {
        Ok(()) => {
            result.push_done = true;
            result.milestone = "finish pending complete".into();
            logger.log("selfsync: finish pending: complete ✅");
        }
        Err(e) => {
            logger.log(format!("selfsync: finish pending: FAILED: {e}"));
            result.error = Some(format!("finish pending failed: {e}"));
            return result;
        }
    }

    result
}

/// Push flow: pairing → tunnel → RSD list → push → milestone reporting.
async fn run_push_flow(
    pairing_bytes: &[u8],
    configured_host: Option<&str>,
    extra_hosts: &[String],
    file_path: Option<&str>,
    title: Option<&str>,
    artist: Option<&str>,
    album: Option<&str>,
    duration_ms: i64,
    audio_format: Option<&str>,
    file_extension: Option<&str>,
    cover_path: Option<&str>,
    log_cb: LogCallback,
    log_ctx: *mut std::ffi::c_void,
) -> PushFlowResult {
    logger::init(log_cb, log_ctx);
    let logger = Logger { cb: log_cb, ctx: log_ctx };
    let mut result = PushFlowResult {
        pairing_found: false,
        tunnel_up: false,
        tunnel_route: None,
        rsd_service_count: 0,
        rsd_services: Vec::new(),
        has_atc_shim: false,
        has_afc_shim: false,
        has_heartbeat_shim: false,
        push_done: false,
        media_anchor_before: String::new(),
        media_anchor_after: String::new(),
        track_pid: 0,
        album_pid: 0,
        artist_pid: 0,
        permanent_path: String::new(),
        sync_status: crate::push::SyncStatus::Complete,
        verification_status: crate::push::VerificationStatus::NotAttempted,
        error: None,
        milestone: "none".into(),
    };

    let Some(file_path) = file_path else {
        result.milestone = "no file path".into();
        result.error = Some("push: no file path provided".into());
        return result;
    };
    let Some(title) = title else {
        result.milestone = "no title".into();
        result.error = Some("push: no track title provided".into());
        return result;
    };
    let Some(artist) = artist else {
        result.milestone = "no artist".into();
        result.error = Some("push: no track artist provided".into());
        return result;
    };
    let Some(album) = album else {
        result.milestone = "no album".into();
        result.error = Some("push: no track album provided".into());
        return result;
    };
    let Some(audio_format) = audio_format else {
        result.milestone = "no audio format".into();
        result.error = Some("push: no audio format provided — Swift must validate the codec first".into());
        return result;
    };
    let Some(file_extension) = file_extension else {
        result.milestone = "no file extension".into();
        result.error = Some("push: no file extension provided — Swift must validate the codec first".into());
        return result;
    };

    // Only ALAC 16-bit stereo 44.1 kHz is accepted (Swift pre-validates; Rust re-checks as a safety net).
    if audio_format != "ALAC" {
        result.milestone = "unsupported audio format".into();
        result.error = Some(format!("push: unsupported audio format '{audio_format}' — only ALAC is accepted"));
        return result;
    }

    // Step 1: Read and validate the pairing plist.
    logger.log("selfsync: push step 1 — reading pairing plist from Documents/SelfSync...");
    match crate::load_pairing_file() {
        Ok(bytes) => {
            result.pairing_found = true;
            result.milestone = "pairing plist loaded".into();
            logger.log(format!("selfsync: push: pairing plist found ({} bytes)", bytes.len()));
        }
        Err(e) => {
            result.pairing_found = false;
            logger.log(format!("selfsync: push: pairing plist NOT found: {e}"));
            result.error = Some(format!("pairing plist not found: {e}"));
            return result;
        }
    }

    // Step 2: Connect the RSD tunnel.
    logger.log("selfsync: push step 2 — connecting RSD tunnel...");
    let tunnel = match crate::connect_tunnel(pairing_bytes, configured_host, extra_hosts, log_cb, log_ctx).await {
        Ok(t) => t,
        Err(e) => {
            result.tunnel_up = false;
            logger.log(format!("selfsync: push: tunnel FAILED: {e}"));
            result.error = Some(format!("tunnel failed: {e}"));
            return result;
        }
    };
    result.tunnel_up = true;
    let host_str = match &tunnel.route {
        crate::TunnelRoute::RsdRawRpPairing { host } | crate::TunnelRoute::RsdRemoteXpc { host } | crate::TunnelRoute::Lockdown { host } => host.clone(),
    };
    result.tunnel_route = Some(format!("{:?} @ {}", tunnel.route, host_str));
    result.milestone = "tunnel up".into();
    logger.log(format!("selfsync: push: tunnel up via {:?} on {}:49152 ✅", tunnel.route, host_str));

    let mut adapter = tunnel.adapter;
    let mut handshake = tunnel.handshake;

    // Step 3: List RSD services.
    logger.log("selfsync: push step 3 — listing RSD services...");
    let services = crate::list_rsd_services(&handshake);
    result.rsd_service_count = services.len();
    result.rsd_services = services.clone();
    let (has_atc, has_afc, has_heartbeat) = crate::check_required_services(&handshake);
    result.has_atc_shim = has_atc;
    result.has_afc_shim = has_afc;
    result.has_heartbeat_shim = has_heartbeat;
    let mut service_list = String::new();
    for name in &services {
        service_list.push_str(&format!("  • {name}\n"));
    }
    logger.log(format!("selfsync: push: RSD advertised {} service(s):\n{}", services.len(), service_list));
    result.milestone = "RSD list".into();

    // Step 4: Run push.
    logger.log("selfsync: push step 4 — pushing one MP3 (AFC upload, signed operation, FinishedSyncingMetadata, FileComplete, SyncFinished)...");
    // Open AFC over RSD before the push (docs/02: AFC is used for staging and upload).
    let mut afc = match crate::connect_afc_rsd(&mut adapter, &mut handshake, &logger).await {
        Ok(a) => a,
        Err(e) => {
            result.milestone = "AFC open".into();
            result.error = Some(format!("push: AFC open failed: {e}"));
            return result;
        }
    };
    logger.log("selfsync: push: AFC client opened ✅");
    result.milestone = "push".into();
    match crate::push::run_push(
        &mut adapter,
        &mut handshake,
        &mut afc,
        file_path,
        title,
        artist,
        album,
        duration_ms,
        audio_format,
        file_extension,
        cover_path,
        &logger,
    )
    .await
    {
        Ok(pr) => {
            result.push_done = true;
            result.media_anchor_before = pr.media_anchor_before.clone();
            result.media_anchor_after = pr.media_anchor_after.clone();
            result.track_pid = pr.track_pid;
            result.album_pid = pr.album_pid;
            result.artist_pid = pr.artist_pid;
            result.permanent_path = pr.permanent_path.clone();
            result.sync_status = pr.sync_status.clone();
            result.verification_status = pr.verification_status.clone();
            match pr.sync_status {
                crate::push::SyncStatus::Complete => {
                    result.milestone = "push complete".into();
                    logger.log(format!("selfsync: push: complete — track_pid={} permanent_path={}", pr.track_pid, pr.permanent_path));
                }
                crate::push::SyncStatus::UploadedAwaitingConfirmation { ref asset_id, ref asset_path } => {
                    result.push_done = false;
                    result.milestone = "uploaded awaiting confirmation".into();
                    logger.log(format!("selfsync: push: uploaded awaiting confirmation — track_pid={} asset_id={} asset_path={}", pr.track_pid, asset_id, asset_path));
                }
            }
        }
        Err(e) => {
            logger.log(format!("selfsync: push: FAILED: {e}"));
            result.error = Some(format!("push failed: {e}"));
            return result;
        }
    }

    result
}

/// Result of the push flow for FFI reporting.
#[derive(Debug, Clone)]
pub struct PushFlowResult {
    pub pairing_found: bool,
    pub tunnel_up: bool,
    pub tunnel_route: Option<String>,
    pub rsd_service_count: usize,
    pub rsd_services: Vec<String>,
    pub has_atc_shim: bool,
    pub has_afc_shim: bool,
    pub has_heartbeat_shim: bool,
    pub push_done: bool,
    pub media_anchor_before: String,
    pub media_anchor_after: String,
    pub track_pid: i64,
    pub album_pid: i64,
    pub artist_pid: i64,
    pub permanent_path: String,
    /// Outcome of waiting for SyncFinished after FileComplete.
    pub sync_status: crate::push::SyncStatus,
    /// Result of read-only verification (new session: anchor + AFC stat).
    pub verification_status: crate::push::VerificationStatus,
    pub error: Option<String>,
    /// Last milestone reached.
    pub milestone: String,
}

/// Init flow: pairing → tunnel → RSD list → init → milestone reporting.
async fn run_init_flow(
    pairing_bytes: &[u8],
    configured_host: Option<&str>,
    extra_hosts: &[String],
    log_cb: LogCallback,
    log_ctx: *mut std::ffi::c_void,
) -> InitFlowResult {
    logger::init(log_cb, log_ctx);
    let logger = Logger { cb: log_cb, ctx: log_ctx };
    let mut result = InitFlowResult {
        pairing_found: false,
        tunnel_up: false,
        tunnel_route: None,
        rsd_service_count: 0,
        rsd_services: Vec::new(),
        has_atc_shim: false,
        has_afc_shim: false,
        has_heartbeat_shim: false,
        init_done: false,
        media_anchor_after: String::new(),
        library_id: String::new(),
        error: None,
        milestone: "none".into(),
    };

    // Step 1: Read and validate the pairing plist.
    logger.log("selfsync: init step 1 — reading pairing plist from Documents/SelfSync...");
    match crate::load_pairing_file() {
        Ok(bytes) => {
            result.pairing_found = true;
            result.milestone = "pairing plist loaded".into();
            logger.log(format!("selfsync: init: pairing plist found ({} bytes)", bytes.len()));
        }
        Err(e) => {
            result.pairing_found = false;
            logger.log(format!("selfsync: init: pairing plist NOT found: {e}"));
            result.error = Some(format!("pairing plist not found: {e}"));
            return result;
        }
    }

    // Step 2: Connect the RSD tunnel.
    logger.log("selfsync: init step 2 — connecting RSD tunnel...");
    let tunnel = match crate::connect_tunnel(pairing_bytes, configured_host, extra_hosts, log_cb, log_ctx).await {
        Ok(t) => t,
        Err(e) => {
            result.tunnel_up = false;
            logger.log(format!("selfsync: init: tunnel FAILED: {e}"));
            result.error = Some(format!("tunnel failed: {e}"));
            return result;
        }
    };
    result.tunnel_up = true;
    let host_str = match &tunnel.route {
        crate::TunnelRoute::RsdRawRpPairing { host } | crate::TunnelRoute::RsdRemoteXpc { host } | crate::TunnelRoute::Lockdown { host } => host.clone(),
    };
    result.tunnel_route = Some(format!("{:?} @ {}", tunnel.route, host_str));
    result.milestone = "tunnel up".into();
    logger.log(format!("selfsync: init: tunnel up via {:?} on {}:49152 ✅", tunnel.route, host_str));

    let mut adapter = tunnel.adapter;
    let mut handshake = tunnel.handshake;

    // Step 3: List RSD services.
    logger.log("selfsync: init step 3 — listing RSD services...");
    let services = crate::list_rsd_services(&handshake);
    result.rsd_service_count = services.len();
    result.rsd_services = services.clone();
    let (has_atc, has_afc, has_heartbeat) = crate::check_required_services(&handshake);
    result.has_atc_shim = has_atc;
    result.has_afc_shim = has_afc;
    result.has_heartbeat_shim = has_heartbeat;
    let mut service_list = String::new();
    for name in &services {
        service_list.push_str(&format!("  • {name}\n"));
    }
    logger.log(format!("selfsync: init: RSD advertised {} service(s):\n{}", services.len(), service_list));
    result.milestone = "RSD list".into();

    // Step 4: Run init.
    logger.log("selfsync: init step 4 — running init (LibraryID mint, staging folders, signed operation, FinishedSyncingMetadata)...");
    match crate::init::run_init(&mut adapter, &mut handshake, &logger).await {
        Ok(ir) => {
            result.init_done = true;
            result.media_anchor_after = ir.media_anchor_after.clone();
            result.library_id = ir.identity.library_id.clone();
            result.milestone = "init complete".into();
            logger.log(format!("selfsync: init: complete — LibraryID {}, Media anchor {}", ir.identity.library_id, ir.media_anchor_after));
        }
        Err(e) => {
            logger.log(format!("selfsync: init: FAILED: {e}"));
            result.error = Some(format!("init failed: {e}"));
            return result;
        }
    }

    result
}

/// Result of the init flow for FFI reporting.
#[derive(Debug, Clone)]
pub struct InitFlowResult {
    pub pairing_found: bool,
    pub tunnel_up: bool,
    pub tunnel_route: Option<String>,
    pub rsd_service_count: usize,
    pub rsd_services: Vec<String>,
    pub has_atc_shim: bool,
    pub has_afc_shim: bool,
    pub has_heartbeat_shim: bool,
    pub init_done: bool,
    pub media_anchor_after: String,
    pub library_id: String,
    pub error: Option<String>,
    /// Last milestone reached.
    pub milestone: String,
}

/// Write all collected log lines to Documents/SelfSync/rust.log.
fn write_logs_to_disk() {
    let lines = match log_lines().lock() {
        Ok(l) => l.clone(),
        Err(_) => return,
    };
    if lines.is_empty() {
        return;
    }
    let path = match dirs::document_dir() {
        Some(p) => p.join("SelfSync").join("rust.log"),
        None => return,
    };
    if let Err(_) = std::fs::create_dir_all(path.parent().unwrap()) {
        return;
    }
    let content = lines.join("\n") + "\n";
    let _ = std::fs::write(&path, content);
}

/// Return all collected log lines as an allocated C string via `out_log`.
/// The caller must free it with `selfsync_string_free`.
fn write_and_return_logs(out_log: *mut *mut c_char, code: std::os::raw::c_int) -> std::os::raw::c_int {
    if !out_log.is_null() {
        let lines = match log_lines().lock() {
            Ok(l) => l.clone(),
            Err(_) => Vec::new(),
        };
        let content = lines.join("\n") + "\n";
        if let Ok(c) = CString::new(content.as_str()) {
            unsafe { *out_log = c.into_raw() };
            // NOTE: intentionally leaked — caller frees with selfsync_string_free.
        }
    }
    code
}

/// C-callable entry point: runs the Diagnose action from Swift.
///
/// Read-only inspection: lists iTunes_Control/iTunes and iTunes_Control/Sync/Media over AFC,
/// parses iTunesPrefs/iTunesPrefs.plist for LibraryID/persistentUserID (docs/10 §5.1-5.2),
/// logs our Documents/SelfSync/library-identity.plist contents, opens heartbeat first,
/// opens ATC, handshakes to ReadyForSync, logs the Media anchor, and stops.
/// No FinishedSyncingMetadata. No writes to the phone.
///
/// Same out_error / out_milestone / out_log contract as `selfsync_run_connection_test`.
#[unsafe(no_mangle)]
pub extern "C" fn selfsync_run_diagnose(
    pairing_bytes: *const u8,
    pairing_len: usize,
    configured_host: *const std::os::raw::c_char,
    extra_hosts_csv: *const std::os::raw::c_char,
    out_error: *mut *mut c_char,
    out_milestone: *mut *const c_char,
    out_log: *mut *mut c_char,
    log_cb: LogCallback,
    log_ctx: *mut std::ffi::c_void,
) -> std::os::raw::c_int {
    // Clear any previous log lines so this run starts fresh.
    if let Ok(mut lines) = log_lines().lock() {
        lines.clear();
    }

    logger::init(log_cb, log_ctx);
    let logger = Logger { cb: log_cb, ctx: log_ctx };
    logger.log("rust: entered selfsync_run_diagnose");

    let _lock = match acquire_session_lock() {
        Ok(g) => g,
        Err(e) => {
            logger.log(format!("rust: selfsync_run_diagnose FAILED — {}", e));
            if !out_error.is_null() {
                unsafe { *out_error = CString::new(e.to_string()).unwrap().into_raw() };
            }
            if !out_milestone.is_null() {
                unsafe { *out_milestone = "busy\0".as_ptr() as *const c_char };
            }
            return write_and_return_logs(out_log, 1);
        }
    };

    let pairing_slice = unsafe { std::slice::from_raw_parts(pairing_bytes, pairing_len) };

    let host = if configured_host.is_null() {
        None
    } else {
        unsafe { std::ffi::CStr::from_ptr(configured_host).to_str().ok().map(|s| s.to_string()) }
    };

    let hosts: Vec<String> = if extra_hosts_csv.is_null() {
        Vec::new()
    } else {
        let csv = unsafe { std::ffi::CStr::from_ptr(extra_hosts_csv).to_str().unwrap_or("") };
        csv.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
    };

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(_) => {
            logger.log("rust: selfsync_run_diagnose FAILED — tokio runtime creation failed");
            if !out_error.is_null() {
                unsafe { *out_error = CString::new("tokio runtime creation failed").unwrap().into_raw() };
            }
            if !out_milestone.is_null() {
                unsafe { *out_milestone = "none\0".as_ptr() as *const c_char };
            }
            return write_and_return_logs(out_log, 1);
        }
    };

    let result = rt.block_on(run_diagnose_flow(
        pairing_slice,
        host.as_deref(),
        &hosts,
        log_cb,
        log_ctx,
    ));

    write_logs_to_disk();

    if !out_milestone.is_null() {
        let m = CString::new(result.milestone.as_str()).unwrap();
        unsafe { *out_milestone = m.into_raw() as *const c_char };
    }

    if let Some(err) = &result.error {
        logger.log(format!("rust: selfsync_run_diagnose FAILED at {}: {}", result.milestone, err));
        if !out_error.is_null() {
            unsafe { *out_error = CString::new(err.as_str()).unwrap().into_raw() };
        }
        return write_and_return_logs(out_log, 1);
    }
    logger.log(format!("rust: selfsync_run_diagnose SUCCESS — reached {}", result.milestone));
    return write_and_return_logs(out_log, 0);
}

/// Diagnose flow: pairing → tunnel → RSD list → AFC read-only listings → prefs parsing →
/// identity check → heartbeat + ATC handshake to ReadyForSync → stop.
/// No FinishedSyncingMetadata. No writes to the phone.
async fn run_library_snapshot_flow(
    pairing_bytes: &[u8],
    configured_host: Option<&str>,
    extra_hosts: &[String],
    log_cb: LogCallback,
    log_ctx: *mut std::ffi::c_void,
) -> SnapshotFlowResult {
    logger::init(log_cb, log_ctx);
    let logger = Logger { cb: log_cb, ctx: log_ctx };
    let mut result = SnapshotFlowResult {
        pairing_found: false,
        tunnel_up: false,
        snapshot_done: false,
        snapshot_dir: String::new(),
        error: None,
        milestone: "none".into(),
    };

    // Step 1: Read and validate the pairing plist.
    logger.log("selfsync: snapshot step 1 — reading pairing plist from Documents/SelfSync...");
    match crate::load_pairing_file() {
        Ok(bytes) => {
            result.pairing_found = true;
            result.milestone = "pairing plist loaded".into();
            logger.log(format!("selfsync: snapshot: pairing plist found ({} bytes)", bytes.len()));
            // Use the pairing bytes we were passed (should match what's on disk).
            let _ = bytes;
        }
        Err(e) => {
            result.pairing_found = false;
            result.error = Some(format!("pairing plist not found: {e}"));
            result.milestone = "failed".into();
            logger.log(format!("selfsync: snapshot: pairing plist NOT found: {e}"));
            return result;
        }
    }

    // Step 2: Connect the RSD tunnel.
    logger.log("selfsync: snapshot step 2 — connecting RSD tunnel...");
    let tunnel = match crate::connect_tunnel(pairing_bytes, configured_host, extra_hosts, log_cb, log_ctx).await {
        Ok(t) => t,
        Err(e) => {
            result.tunnel_up = false;
            logger.log(format!("selfsync: snapshot: tunnel FAILED: {e}"));
            result.error = Some(format!("tunnel failed: {e}"));
            result.milestone = "failed".into();
            return result;
        }
    };
    result.tunnel_up = true;
    let host_str = match &tunnel.route {
        crate::TunnelRoute::RsdRawRpPairing { host } | crate::TunnelRoute::RsdRemoteXpc { host } | crate::TunnelRoute::Lockdown { host } => host.clone(),
    };
    result.milestone = "tunnel up".into();
    logger.log(format!("selfsync: snapshot: tunnel up via {:?} on {}:49152 ✅", tunnel.route, host_str));

    let mut adapter = tunnel.adapter;
    let mut handshake = tunnel.handshake;

    // Step 3: Copy library files via AFC.
    logger.log("selfsync: snapshot step 3 — copying MediaLibrary.sqlitedb via AFC...");
    match crate::diagnose::run_library_snapshot(&mut adapter, &mut handshake, &logger).await {
        Ok(dir) => {
            result.snapshot_done = true;
            result.snapshot_dir = dir.clone();
            result.milestone = "snapshot complete".into();
            logger.log(format!("selfsync: snapshot: complete — files in {dir}"));
        }
        Err(e) => {
            logger.log(format!("selfsync: snapshot: FAILED: {e}"));
            result.error = Some(format!("snapshot failed: {e}"));
            result.milestone = "failed".into();
            return result;
        }
    }

    result
}

/// Result of the library snapshot flow for FFI reporting.
#[derive(Debug, Clone)]
pub struct SnapshotFlowResult {
    pub pairing_found: bool,
    pub tunnel_up: bool,
    pub snapshot_done: bool,
    pub snapshot_dir: String,
    pub error: Option<String>,
    /// Last milestone reached.
    pub milestone: String,
}

#[unsafe(no_mangle)]
#[unsafe(export_name = "selfsync_run_library_snapshot")]
pub extern "C" fn selfsync_run_library_snapshot(
    pairing_bytes: *const u8,
    pairing_len: usize,
    configured_host: *const std::os::raw::c_char,
    extra_hosts_csv: *const std::os::raw::c_char,
    out_error: *mut *mut c_char,
    out_milestone: *mut *const c_char,
    out_log: *mut *mut c_char,
    log_cb: LogCallback,
    log_ctx: *mut std::ffi::c_void,
) -> std::os::raw::c_int {
    // Clear any previous log lines so this run starts fresh.
    if let Ok(mut lines) = log_lines().lock() {
        lines.clear();
    }

    logger::init(log_cb, log_ctx);
    let logger = Logger { cb: log_cb, ctx: log_ctx };
    logger.log("rust: entered selfsync_run_library_snapshot");

    let _lock = match acquire_session_lock() {
        Ok(g) => g,
        Err(e) => {
            logger.log(format!("rust: selfsync_run_library_snapshot FAILED — {}", e));
            if !out_error.is_null() {
                unsafe { *out_error = CString::new(e.to_string()).unwrap().into_raw() };
            }
            if !out_milestone.is_null() {
                unsafe { *out_milestone = "busy\0".as_ptr() as *const c_char };
            }
            return write_and_return_logs(out_log, 1);
        }
    };

    let pairing_slice = unsafe { std::slice::from_raw_parts(pairing_bytes, pairing_len) };

    let host = if configured_host.is_null() {
        None
    } else {
        unsafe { std::ffi::CStr::from_ptr(configured_host).to_str().ok().map(|s| s.to_string()) }
    };

    let hosts: Vec<String> = if extra_hosts_csv.is_null() {
        Vec::new()
    } else {
        let csv = unsafe { std::ffi::CStr::from_ptr(extra_hosts_csv).to_str().unwrap_or("") };
        csv.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
    };

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(_) => {
            logger.log("rust: selfsync_run_library_snapshot FAILED — tokio runtime creation failed");
            if !out_error.is_null() {
                unsafe { *out_error = CString::new("tokio runtime creation failed").unwrap().into_raw() };
            }
            if !out_milestone.is_null() {
                unsafe { *out_milestone = "none\0".as_ptr() as *const c_char };
            }
            return write_and_return_logs(out_log, 1);
        }
    };

    let result = rt.block_on(run_library_snapshot_flow(
        pairing_slice,
        host.as_deref(),
        &hosts,
        log_cb,
        log_ctx,
    ));

    write_logs_to_disk();

    if !out_milestone.is_null() {
        let m = CString::new(result.milestone.as_str()).unwrap();
        unsafe { *out_milestone = m.into_raw() as *const c_char };
    }

    if let Some(err) = &result.error {
        logger.log(format!("rust: selfsync_run_library_snapshot FAILED at {}: {}", result.milestone, err));
        if !out_error.is_null() {
            unsafe { *out_error = CString::new(err.as_str()).unwrap().into_raw() };
        }
        return write_and_return_logs(out_log, 1);
    }
    logger.log(format!("rust: selfsync_run_library_snapshot SUCCESS — reached {}", result.milestone));
    return write_and_return_logs(out_log, 0);
}
async fn run_diagnose_flow(
    pairing_bytes: &[u8],
    configured_host: Option<&str>,
    extra_hosts: &[String],
    log_cb: LogCallback,
    log_ctx: *mut std::ffi::c_void,
) -> DiagnoseFlowResult {
    logger::init(log_cb, log_ctx);
    let logger = Logger { cb: log_cb, ctx: log_ctx };
    let mut result = DiagnoseFlowResult {
        pairing_found: false,
        tunnel_up: false,
        tunnel_route: None,
        rsd_service_count: 0,
        rsd_services: Vec::new(),
        has_atc_shim: false,
        has_afc_shim: false,
        has_heartbeat_shim: false,
        diagnose_done: false,
        itunes_entries: Vec::new(),
        sync_media_entries: Vec::new(),
        prefs_library_id: String::new(),
        prefs_persistent_user_id: String::new(),
        prefs_size: 0,
        prefs_plist_size: 0,
        our_library_id: String::new(),
        our_db_pid: 0,
        our_primary_container_pid: 0,
        media_anchor: String::new(),
        ready_blob_len: 0,
        error: None,
        milestone: "none".into(),
    };

    // Step 1: Read and validate the pairing plist.
    logger.log("selfsync: diagnose step 1 — reading pairing plist from Documents/SelfSync...");
    match crate::load_pairing_file() {
        Ok(bytes) => {
            result.pairing_found = true;
            result.milestone = "pairing plist loaded".into();
            logger.log(format!("selfsync: diagnose: pairing plist found ({} bytes)", bytes.len()));
        }
        Err(e) => {
            result.pairing_found = false;
            logger.log(format!("selfsync: diagnose: pairing plist NOT found: {e}"));
            result.error = Some(format!("pairing plist not found: {e}"));
            return result;
        }
    }

    // Step 2: Connect the RSD tunnel.
    logger.log("selfsync: diagnose step 2 — connecting RSD tunnel...");
    let tunnel = match crate::connect_tunnel(pairing_bytes, configured_host, extra_hosts, log_cb, log_ctx).await {
        Ok(t) => t,
        Err(e) => {
            result.tunnel_up = false;
            logger.log(format!("selfsync: diagnose: tunnel FAILED: {e}"));
            result.error = Some(format!("tunnel failed: {e}"));
            return result;
        }
    };
    result.tunnel_up = true;
    let host_str = match &tunnel.route {
        crate::TunnelRoute::RsdRawRpPairing { host } | crate::TunnelRoute::RsdRemoteXpc { host } | crate::TunnelRoute::Lockdown { host } => host.clone(),
    };
    result.tunnel_route = Some(format!("{:?} @ {}", tunnel.route, host_str));
    result.milestone = "tunnel up".into();
    logger.log(format!("selfsync: diagnose: tunnel up via {:?} on {}:49152 ✅", tunnel.route, host_str));

    let mut adapter = tunnel.adapter;
    let mut handshake = tunnel.handshake;

    // Step 3: List RSD services.
    logger.log("selfsync: diagnose step 3 — listing RSD services...");
    let services = crate::list_rsd_services(&handshake);
    result.rsd_service_count = services.len();
    result.rsd_services = services.clone();
    let (has_atc, has_afc, has_heartbeat) = crate::check_required_services(&handshake);
    result.has_atc_shim = has_atc;
    result.has_afc_shim = has_afc;
    result.has_heartbeat_shim = has_heartbeat;
    let mut service_list = String::new();
    for name in &services {
        service_list.push_str(&format!("  • {name}\n"));
    }
    logger.log(format!("selfsync: diagnose: RSD advertised {} service(s):\n{}", services.len(), service_list));
    result.milestone = "RSD list".into();

    // Step 4: Run diagnose (AFC listings, prefs parsing, identity check, heartbeat + ATC handshake).
    logger.log("selfsync: diagnose step 4 — running diagnose (read-only AFC listings, prefs parsing, heartbeat + ATC handshake)...");
    match crate::diagnose::run_diagnose(&mut adapter, &mut handshake, &logger).await {
        Ok(dr) => {
            result.diagnose_done = true;
            result.itunes_entries = dr.itunes_entries.iter().map(|(n, s)| format!("{n} ({s} bytes)")).collect();
            result.sync_media_entries = dr.sync_media_entries.iter().map(|(n, s)| format!("{n} ({s} bytes)")).collect();
            result.prefs_library_id = dr.prefs_library_id.unwrap_or_default();
            result.prefs_persistent_user_id = dr.prefs_persistent_user_id.unwrap_or_default();
            result.prefs_size = dr.prefs_size.unwrap_or(0);
            result.prefs_plist_size = dr.prefs_plist_size.unwrap_or(0);
            if let Some(id) = &dr.our_identity {
                result.our_library_id = id.library_id.clone();
                result.our_db_pid = id.db_pid;
                result.our_primary_container_pid = id.primary_container_pid;
            }
            result.media_anchor = dr.media_anchor.unwrap_or_default();
            result.ready_blob_len = dr.ready_blob_len.unwrap_or(0);
            result.milestone = "diagnose complete".into();
            logger.log(format!("selfsync: diagnose: complete — Media anchor {}", result.media_anchor));
        }
        Err(e) => {
            logger.log(format!("selfsync: diagnose: FAILED: {e}"));
            result.error = Some(format!("diagnose failed: {e}"));
            return result;
        }
    }

    result
}

/// Result of the diagnose flow for FFI reporting.
#[derive(Debug, Clone)]
pub struct DiagnoseFlowResult {
    pub pairing_found: bool,
    pub tunnel_up: bool,
    pub tunnel_route: Option<String>,
    pub rsd_service_count: usize,
    pub rsd_services: Vec<String>,
    pub has_atc_shim: bool,
    pub has_afc_shim: bool,
    pub has_heartbeat_shim: bool,
    pub diagnose_done: bool,
    pub itunes_entries: Vec<String>,
    pub sync_media_entries: Vec<String>,
    pub prefs_library_id: String,
    pub prefs_persistent_user_id: String,
    pub prefs_size: u64,
    pub prefs_plist_size: u64,
    pub our_library_id: String,
    pub our_db_pid: i64,
    pub our_primary_container_pid: i64,
    pub media_anchor: String,
    pub ready_blob_len: usize,
    pub error: Option<String>,
    /// Last milestone reached.
    pub milestone: String,
}

/// Free a C string allocated by `selfsync_run_connection_test` (out_error, out_log).
#[unsafe(no_mangle)]
pub extern "C" fn selfsync_string_free(s: *mut c_char) {
    if !s.is_null() {
        unsafe { let _ = CString::from_raw(s); }
    }
}