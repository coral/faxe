//! SIP signaling. All native (PJSIP) state is confined to one thread.
//!
//! * `endpoint` – the PJSIP endpoint and its transports
//! * `session`  – an account's or call's SIP session and its PJSIP callbacks
//! * `call`     – one fax call: media negotiation and the T.30 exchange
//! * `service`  – the public long-running service API
//! * `worker`   – the service's thread: its state and event loop
//! * `connection`, `incoming`, `suspend`, `wake`, `io` – parts of the worker
mod call;
mod connection;
mod endpoint;
mod incoming;
pub(crate) mod io;
mod pjutil;
mod service;
mod session;
mod suspend;
mod wake;
mod worker;

use crate::{
    AudioFax, Error, FRAME_SAMPLES, FaxEvent, FaxStage, PacketFax, Result, TransferStats,
    logging::{self, PjLogging},
    network::{AudioNetwork, PacketNetwork, Sockets},
    sdp::{self, Kind, LocalMedia, RemoteMedia},
};
use crossbeam_channel as mpsc;
use faxe_pj_sys as pj;
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    marker::PhantomData,
    net::{ToSocketAddrs, UdpSocket},
    path::Path,
    ptr,
    rc::Rc,
    sync::Mutex,
    time::{Duration, Instant},
};
use uuid::Uuid;

use call::{CallPump, FaxMedia, run_call};
use connection::{Connection, Links, media};
pub(crate) use endpoint::Endpoint;
use endpoint::{NetworkOwner, TransportRef, respond_stateless};
use incoming::{Inbound, IncomingSlot, PendingAdmission};
pub(crate) use pjutil::{check, pjstr};
use pjutil::{credential, parse_sdp, print_sdp, route_set, string};
pub use service::*;
use session::{Event, Sip};
use suspend::SuspendClock;
use worker::{ActiveCall, Backoff};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SignalingTransport {
    Udp,
    Tcp,
    Tls,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Auto,
    G711,
    T38,
}

pub struct Account<'a> {
    pub server: &'a str,
    pub port: u16,
    pub transport: SignalingTransport,
    pub username: &'a str,
    pub auth_username: Option<&'a str>,
    pub password: Option<&'a str>,
    pub register: bool,
    pub outbound_proxy: Option<&'a str>,
    /// G.711 receive playout delay, 40–1000 ms; normally 200 ms.
    pub audio_playout_delay_ms: u16,
}

pub struct SendRequest<'a> {
    pub account: Account<'a>,
    pub destination: &'a str,
    pub file: &'a Path,
    pub station_id: &'a str,
    pub mode: Mode,
}

static ENDPOINT_OWNER: Mutex<()> = Mutex::new(());

fn tls_peer(account: &Account<'_>) -> Result<(String, u16)> {
    match account.outbound_proxy {
        None => Ok((account.server.into(), account.port)),
        Some(proxy) => {
            let uri = proxy
                .strip_prefix("sips:")
                .or_else(|| proxy.strip_prefix("sip:"))
                .ok_or_else(|| Error::Invalid("Invalid TLS proxy URI".into()))?;
            let mut parts = uri.split(';');
            let authority = parts
                .next()
                .unwrap_or_default()
                .rsplit('@')
                .next()
                .unwrap_or_default();
            if parts.any(|part| part.starts_with("transport=") && part != "transport=tls") {
                return Err(Error::Invalid(
                    "TLS profiles require a TLS outbound proxy".into(),
                ));
            }
            match authority.rsplit_once(':') {
                Some((host, port)) => Ok((
                    host.into(),
                    port.parse()
                        .map_err(|_| Error::Invalid("Invalid TLS proxy port".into()))?,
                )),
                None => Ok((authority.into(), 5061)),
            }
        }
    }
}

fn route_uri(account: &Account<'_>, uri: &str) -> Result<String> {
    match account.transport {
        SignalingTransport::Tls => {
            if uri
                .split(';')
                .any(|part| part.starts_with("transport=") && part != "transport=tls")
            {
                return Err(Error::Invalid(
                    "TLS profiles cannot use a plaintext SIP route".into(),
                ));
            }
            match uri.starts_with("sips:") || uri.contains(";transport=tls") {
                true => Ok(uri.to_owned()),
                false => Ok(format!("{uri};transport=tls")),
            }
        }
        _ => Ok(uri.to_owned()),
    }
}

/// Runs a complete call on the current thread. No native handle escapes this function.
pub fn send(
    request: SendRequest<'_>,
    cancelled: impl Fn() -> bool,
    mut progress: impl FnMut(FaxEvent),
) -> Result<TransferStats> {
    crate::validate_audio_playout_delay(request.account.audio_playout_delay_ms)?;
    progress(FaxEvent::Stage(FaxStage::Connecting));
    let _owner = loop {
        if cancelled() {
            return Err(Error::Cancelled);
        }
        match ENDPOINT_OWNER.try_lock() {
            Ok(owner) => break owner,
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(_) => return Err(Error::Sip("Native endpoint owner is poisoned".into())),
        }
    };
    if request.account.transport != SignalingTransport::Tls
        && (request.destination.starts_with("sips:")
            || request
                .account
                .outbound_proxy
                .is_some_and(|proxy| proxy.starts_with("sips:")))
    {
        return Err(Error::Invalid(
            "A sips: destination requires a TLS SIP profile".into(),
        ));
    }
    for value in [
        request.account.server,
        request.account.username,
        request.destination,
    ] {
        if value.is_empty() || value.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(Error::Invalid(
                "Invalid SIP server, username, or destination".into(),
            ));
        }
    }
    let server = (request.account.server, request.account.port)
        .to_socket_addrs()?
        .find(|address| address.is_ipv4())
        .ok_or_else(|| Error::Network("No IPv4 SIP server address found".into()))?;
    let routing = UdpSocket::bind("0.0.0.0:0")?;
    routing.connect(server)?;
    let ip = routing.local_addr()?.ip();
    // Bound before the endpoint exists: this path polls its media sockets.
    let sockets = Sockets::bind(ip, None)?;
    let local = LocalMedia {
        ip,
        audio_port: sockets.audio.local_addr()?.port(),
        fax_port: sockets.fax.local_addr()?.port(),
        session: uuid::Uuid::new_v4().as_u128() as u64 & 0x7fff_ffff,
        version: 1,
    };
    tracing::debug!(mode = ?request.mode, transport = ?request.account.transport, local_ip = %ip, audio_port = local.audio_port, fax_port = local.fax_port, "Starting fax call");
    if request.account.transport == SignalingTransport::Tls {
        progress(FaxEvent::Stage(FaxStage::Securing));
    }
    let mut sip = Sip::new(
        Endpoint::acquire()?,
        &request.account,
        local,
        request.mode,
        &cancelled,
        None,
        None,
    )?;
    let outcome = (|| {
        if request.account.register {
            progress(FaxEvent::Stage(FaxStage::Registering));
            sip.register(&request.account, &cancelled)?;
        }
        let initial = match request.mode {
            Mode::T38 => Kind::T38,
            _ => Kind::Audio,
        };
        progress(FaxEvent::Stage(FaxStage::Calling));
        sip.invite(&request, initial)?;
        run_call(&mut sip, &sockets, &request, &cancelled, &mut progress)
    })();
    match &outcome {
        Ok(stats) => tracing::info!(?stats, "Fax transmission completed"),
        Err(error) => tracing::error!(%error, "Fax transmission failed"),
    }
    sip.finish();
    outcome
}

/// Categorises a final REGISTER outcome. `code` is 0 when the request never
/// produced a SIP response (the transport failed underneath it).
fn registration_error(code: i32, reason: String) -> Error {
    match code {
        401 | 403 | 407 => Error::Authentication {
            code: code as u16,
            reason,
        },
        408 => Error::Timeout(format!("Registration failed: {code} {reason}")),
        1..=699 => Error::RegistrationRejected {
            code: code as u16,
            reason,
        },
        _ => Error::Network(format!("Registration failed: {reason}")),
    }
}
