//! The public face of the long-running SIP service. The service owns every
//! native handle on one worker thread (see `worker`); commands contain values
//! only.
use super::*;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::SystemTime,
};

pub(super) type AdmissionCallback = Arc<dyn Fn(AdmissionRequest) + Send + Sync>;

/// Limits count connecting calls and pending admissions as well as active media.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct CallLimits {
    pub outgoing: usize,
    pub incoming: usize,
}
impl Default for CallLimits {
    fn default() -> Self {
        Self {
            outgoing: 1,
            incoming: 1,
        }
    }
}
impl CallLimits {
    pub const SERVER: Self = Self {
        outgoing: 100,
        incoming: 100,
    };
    pub fn validate(self) -> Result<()> {
        if self.outgoing == 0 || self.incoming == 0 {
            return Err(Error::Invalid("Call limits must be positive".into()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct ServiceOptions {
    pub limits: CallLimits,
    pub admission_timeout: Duration,
}
impl Default for ServiceOptions {
    fn default() -> Self {
        Self {
            limits: CallLimits::default(),
            admission_timeout: Duration::from_secs(5),
        }
    }
}

/// Direct SIP listening, currently IPv4 UDP or TCP. Wildcard binds require an
/// advertised address so neither Contact nor SDP contains an unspecified IP.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ListenerConfig {
    pub bind: std::net::SocketAddr,
    pub transport: SignalingTransport,
    #[serde(default)]
    pub advertised_ip: Option<std::net::IpAddr>,
}
impl ListenerConfig {
    pub fn validate(&self) -> Result<()> {
        let ip = self.advertised_ip.unwrap_or(self.bind.ip());
        if !self.bind.is_ipv4()
            || !ip.is_ipv4()
            || ip.is_unspecified()
            || self.transport == SignalingTransport::Tls
        {
            return Err(Error::Invalid(
                "Direct listeners require IPv4 UDP/TCP and a concrete advertised IP (or bind IP)"
                    .into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ServiceAccount {
    pub id: Uuid,
    pub server: String,
    pub port: u16,
    pub transport: SignalingTransport,
    pub username: String,
    pub auth_username: Option<String>,
    pub password: Option<String>,
    pub register: bool,
    pub outbound_proxy: Option<String>,
    /// G.711 receive playout delay, 40–1000 ms; normally 200 ms.
    pub audio_playout_delay_ms: u16,
    pub automatic_nat: bool,
    pub stun_server: Option<String>,
}
impl ServiceAccount {
    pub(super) fn borrowed(&self) -> Account<'_> {
        Account {
            server: &self.server,
            port: self.port,
            transport: self.transport,
            username: &self.username,
            auth_username: self.auth_username.as_deref(),
            password: self.password.as_deref(),
            register: self.register,
            outbound_proxy: self.outbound_proxy.as_deref(),
            audio_playout_delay_ms: self.audio_playout_delay_ms,
        }
    }
}
pub struct ServiceSend {
    pub account: ServiceAccount,
    pub destination: String,
    pub file: PathBuf,
    pub station_id: String,
    pub mode: Mode,
}
#[derive(Clone)]
pub struct ReceiveConfig {
    pub account: ServiceAccount,
    pub station_id: String,
    pub mode: Mode,
    pub ecm: bool,
    /// Enqueue an admission request. This callback must not perform I/O or block.
    pub offer: AdmissionCallback,
}
/// An owned, one-shot admission request; no native handles cross the boundary.
pub struct AdmissionRequest {
    pub id: Uuid,
    pub caller: String,
    pub destination: String,
    pub peer: String,
    pub arrived: SystemTime,
    pub(super) pending: Arc<AtomicBool>,
    pub(super) commands: Commands,
}
impl AdmissionRequest {
    pub fn is_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }
    pub fn respond(self, result: Result<PathBuf>) -> Result<()> {
        self.commands.send(Command::Admit(self.id, result))
    }
    pub fn reject(self) -> Result<()> {
        self.commands.send(Command::Reject(self.id))
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiveState {
    Off,
    Registering,
    Ready,
    Receiving,
    Error(String),
}
#[derive(Debug)]
pub enum ReceiveEvent {
    Status {
        profile: Option<Uuid>,
        state: ReceiveState,
    },
    Progress {
        id: Uuid,
        event: FaxEvent,
    },
    Finished {
        id: Uuid,
        outcome: Result<TransferStats>,
        transport: Option<Mode>,
        recovery: Option<crate::ReceiveReport>,
    },
}
pub enum SendUpdate {
    Progress(FaxEvent),
    Finished(Result<TransferStats>),
}
pub(super) enum Command {
    Configure(Option<ReceiveConfig>, Option<ListenerConfig>),
    Send(ServiceSend, Arc<AtomicBool>, mpsc::Sender<SendUpdate>),
    CancelIncoming(Uuid),
    Admit(Uuid, Result<PathBuf>),
    Reject(Uuid),
    Reconnect,
    Stop,
}
/// The way into the worker: enqueue a command, then ring its doorbell.
#[derive(Clone)]
pub(super) struct Commands {
    queue: mpsc::Sender<Command>,
    pub(super) wake: wake::Wake,
}
impl Commands {
    fn send(&self, command: Command) -> Result<()> {
        self.queue
            .send(command)
            .map_err(|_| Error::Sip("SIP service stopped".into()))?;
        self.wake.notify();
        Ok(())
    }
}
struct ServiceOwner {
    commands: Commands,
    worker: Mutex<Option<thread::JoinHandle<()>>>,
}
#[derive(Clone)]
pub struct SipService(Arc<ServiceOwner>);
impl SipService {
    pub fn start() -> Result<(Self, mpsc::Receiver<ReceiveEvent>)> {
        Self::start_with_options(ServiceOptions::default())
    }
    pub fn start_with_options(
        options: ServiceOptions,
    ) -> Result<(Self, mpsc::Receiver<ReceiveEvent>)> {
        options.limits.validate()?;
        if options.admission_timeout.is_zero() {
            return Err(Error::Invalid("Admission timeout must be positive".into()));
        }
        let (commands, receiver) = mpsc::unbounded();
        let (ready, started) = mpsc::bounded(1);
        let (events, inbox) = mpsc::unbounded();
        let (wake, reader) = wake::Wake::pair()?;
        let commands = Commands {
            queue: commands,
            wake,
        };
        let worker_commands = commands.clone();
        #[cfg(test)]
        let trust = crate::tls::tests::TRUST.with(|trust| trust.borrow().clone());
        let worker = thread::Builder::new()
            .name("faxe-sip".into())
            .spawn(move || {
                let owner = match ENDPOINT_OWNER.try_lock() {
                    Ok(owner) => owner,
                    Err(_) => {
                        let _ = ready.send(Err(
                            "A native SIP engine is already running in this process".to_string(),
                        ));
                        return;
                    }
                };
                #[cfg(test)]
                crate::tls::tests::TRUST.with(|slot| *slot.borrow_mut() = trust);
                if let Err(error) =
                    worker::run(receiver, &events, worker_commands, reader, options, ready)
                {
                    let _ = events.send(ReceiveEvent::Status {
                        profile: None,
                        state: ReceiveState::Error(error.to_string()),
                    });
                }
                drop(owner);
            })?;
        match started.recv() {
            Ok(Ok(())) => (),
            Ok(Err(error)) => {
                let _ = worker.join();
                return Err(Error::Sip(error));
            }
            Err(error) => {
                let _ = worker.join();
                return Err(Error::Sip(error.to_string()));
            }
        }
        Ok((
            Self(Arc::new(ServiceOwner {
                commands,
                worker: Mutex::new(Some(worker)),
            })),
            inbox,
        ))
    }
    pub fn configure(&self, config: Option<ReceiveConfig>) -> Result<()> {
        if let Some(config) = &config {
            crate::validate_audio_playout_delay(config.account.audio_playout_delay_ms)?;
        }
        self.command(Command::Configure(config, None))
    }
    pub fn configure_listener(
        &self,
        config: ReceiveConfig,
        listener: ListenerConfig,
    ) -> Result<()> {
        listener.validate()?;
        crate::validate_audio_playout_delay(config.account.audio_playout_delay_ms)?;
        self.command(Command::Configure(Some(config), Some(listener)))
    }
    pub fn reconnect(&self) -> Result<()> {
        self.command(Command::Reconnect)
    }
    pub fn cancel_incoming(&self, id: Uuid) -> Result<()> {
        self.command(Command::CancelIncoming(id))
    }
    pub fn submit(
        &self,
        fax: ServiceSend,
        cancelled: Arc<AtomicBool>,
    ) -> Result<mpsc::Receiver<SendUpdate>> {
        crate::validate_audio_playout_delay(fax.account.audio_playout_delay_ms)?;
        let (updates, receiver) = mpsc::unbounded();
        self.command(Command::Send(fax, cancelled, updates))?;
        Ok(receiver)
    }
    fn command(&self, command: Command) -> Result<()> {
        self.0
            .commands
            .send(command)
            .map_err(|_| Error::Sip("SIP service stopped".into()))
    }
    pub fn wake(&self) {
        self.0.commands.wake.notify();
    }
    pub fn shutdown(&self) {
        let _ = self.command(Command::Stop);
        if let Ok(mut worker) = self.0.worker.lock()
            && let Some(worker) = worker.take()
        {
            let _ = worker.join();
        }
    }
}
impl Drop for ServiceOwner {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Stop);
        if let Ok(worker) = self.worker.get_mut()
            && let Some(worker) = worker.take()
        {
            let _ = worker.join();
        }
    }
}
