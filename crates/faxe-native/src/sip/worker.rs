//! The service worker: one thread that owns the endpoint, every connection
//! and every call, and multiplexes them over PJSIP's event loop.
use super::*;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// How long a finished session is kept so its BYE/un-REGISTER can complete.
const LINGER: Duration = Duration::from_secs(2);
/// The event loop failing this long without one good pass is unrecoverable.
const EVENT_LOOP_FAILURE_LIMIT: Duration = Duration::from_secs(10);

/// Seconds between attempts for failures that waiting cannot fix. Saving the
/// profile (`Configure`) or an explicit reconnect retries immediately, so
/// these only pace unattended retries: slow enough not to trip registrar
/// brute-force bans, frequent enough to recover from a server-side fix.
const AUTHENTICATION_RETRY: Duration = Duration::from_secs(30 * 60);
const CONFIGURATION_RETRY: Duration = Duration::from_secs(60 * 60);

/// The reconnect delay follows the failure's category, never its wording.
/// `backoff` is the current exponential step in seconds for transient faults.
fn retry_delay(error: &Error, backoff: u64) -> Duration {
    match error {
        Error::Authentication { .. } => AUTHENTICATION_RETRY,
        // Neither changes until an operator renews a certificate or the user
        // edits the profile.
        Error::Certificate(_) | Error::Invalid(_) => CONFIGURATION_RETRY,
        Error::Io(_)
        | Error::Sip(_)
        | Error::Cancelled
        | Error::Fax(_)
        | Error::Dsp(_)
        | Error::RegistrationRejected { .. }
        | Error::Tls(_)
        | Error::Network(_)
        | Error::Timeout(_) => Duration::from_secs(backoff),
    }
}

/// Exponential backoff in whole seconds, 1 s doubling to a minute.
pub(super) struct Backoff(u64);
impl Backoff {
    pub(super) const fn new() -> Self {
        Self(1)
    }
    pub(super) fn reset(&mut self) {
        self.0 = 1;
    }
    /// The delay for a failure that just happened; later ones wait longer.
    pub(super) fn next(&mut self, error: &Error) -> Duration {
        let delay = retry_delay(error, self.0);
        self.0 = (self.0 * 2).min(60);
        delay
    }
}

/// A call in progress, outgoing or admitted incoming.
pub(super) struct ActiveCall {
    pub(super) sip: Sip,
    pub(super) sockets: Sockets,
    pub(super) request: ServiceSend,
    pub(super) pump: CallPump,
    pub(super) cancelled: Arc<AtomicBool>,
    pub(super) reply: Option<mpsc::Sender<SendUpdate>>,
    pub(super) incoming: Option<Uuid>,
}
impl ActiveCall {
    fn tick(&mut self, events: &mpsc::Sender<ReceiveEvent>) -> Result<Option<TransferStats>> {
        let request = SendRequest {
            account: self.request.account.borrowed(),
            destination: &self.request.destination,
            file: &self.request.file,
            station_id: &self.request.station_id,
            mode: self.request.mode,
        };
        let id = self.incoming;
        let reply = &self.reply;
        self.pump.step(
            &mut self.sip,
            &self.sockets,
            &request,
            &|| self.cancelled.load(Ordering::Acquire),
            &mut |event| {
                if let Some(id) = id {
                    let _ = events.send(ReceiveEvent::Progress { id, event });
                } else if let Some(reply) = reply {
                    let _ = reply.send(SendUpdate::Progress(event));
                }
            },
        )
    }

    /// Ends the call and reports `outcome` to whoever is waiting for it.
    /// The session is returned so its BYE can complete before it is dropped.
    fn finish(
        mut self,
        outcome: Result<TransferStats>,
        events: &mpsc::Sender<ReceiveEvent>,
    ) -> Sip {
        let transport = self.pump.remote.as_ref().map(|remote| {
            if remote.kind() == Kind::T38 {
                Mode::T38
            } else {
                Mode::G711
            }
        });
        // Callbacks remain alive until explicit finalization returns. Drop native
        // state before notifying the exporter, including on cancellation/failure.
        if let Err(error) = self.pump.drain_audio() {
            tracing::warn!(%error, "Could not drain buffered fax audio at call end");
        }
        let recovery = self.incoming.and_then(|_| {
            self.pump.fax.as_mut().map(|fax| match fax {
                FaxMedia::Audio(modem) => modem.finalize_receive(),
                FaxMedia::Packets(modem) => modem.finalize_receive(),
            })
        });
        self.pump.fax.take();
        self.sip.end_call();
        if let Some(id) = self.incoming {
            let _ = events.send(ReceiveEvent::Finished {
                id,
                outcome,
                transport,
                recovery,
            });
        } else if let Some(reply) = self.reply {
            let _ = reply.send(SendUpdate::Finished(outcome));
        }
        self.sip
    }
}

/// An outgoing fax waiting for its connection and media sockets.
struct PendingSend {
    fax: ServiceSend,
    cancelled: Arc<AtomicBool>,
    reply: mpsc::Sender<SendUpdate>,
    media: Option<(Sockets, LocalMedia)>,
}
impl PendingSend {
    /// Places the call once everything it needs is ready; `None` means wait.
    fn prepare(
        &mut self,
        links: &mut Links,
        endpoint: &Rc<Endpoint>,
    ) -> Result<Option<ActiveCall>> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        links.ensure(&self.fax.account)?;
        let Some(connection) = links.connections.get(&self.fax.account.id) else {
            return Ok(None);
        };
        if connection.account != self.fax.account {
            return Err(Error::Invalid(
                "Queued profile differs from the active account; requeue with the current profile"
                    .into(),
            ));
        }
        // A connection with a fault carries its existing calls to their end
        // but takes no new ones; this fax waits for its replacement.
        if !connection.usable() {
            return Ok(None);
        }
        if self.media.is_none() {
            self.media = Some(media(
                endpoint,
                &self.fax.account,
                connection.local_ip,
                connection.stun,
            )?);
        }
        let Some((sockets, local)) = self.media.take_if(|(sockets, _)| {
            sockets.poll_mappings();
            !sockets.mapping_pending()
        }) else {
            return Ok(None);
        };
        let mut sip = connection
            .sip
            .child(sockets.mapped_local(local), self.fax.mode)?;
        sip.invite(
            &SendRequest {
                account: self.fax.account.borrowed(),
                destination: &self.fax.destination,
                file: &self.fax.file,
                station_id: &self.fax.station_id,
                mode: self.fax.mode,
            },
            if self.fax.mode == Mode::T38 {
                Kind::T38
            } else {
                Kind::Audio
            },
        )?;
        Ok(Some(ActiveCall {
            sip,
            sockets,
            request: ServiceSend {
                account: self.fax.account.clone(),
                destination: self.fax.destination.clone(),
                file: self.fax.file.clone(),
                station_id: self.fax.station_id.clone(),
                mode: self.fax.mode,
            },
            pump: CallPump::new(false, true),
            cancelled: self.cancelled.clone(),
            reply: Some(self.reply.clone()),
            incoming: None,
        }))
    }

    fn fail(self, error: Error) {
        let _ = self.reply.send(SendUpdate::Finished(Err(error)));
    }
}

type Status = (Option<Uuid>, ReceiveState);

struct Worker<'a> {
    endpoint: Rc<Endpoint>,
    commands: mpsc::Receiver<Command>,
    events: &'a mpsc::Sender<ReceiveEvent>,
    options: ServiceOptions,
    /// Incoming-call state shared with the INVITE callback.
    inbound: Rc<Inbound>,
    links: Links,
    /// The receive configuration the application asked for, if any.
    desired: Option<Rc<ReceiveConfig>>,
    listener: Option<ListenerConfig>,
    /// Outgoing calls under a fresh id, incoming ones under their admission id.
    calls: HashMap<Uuid, ActiveCall>,
    pending: VecDeque<PendingSend>,
    /// Finished sessions lingering while their last transactions complete.
    retired: Vec<(Instant, Sip)>,
    /// When the receiver's connection may next be attempted.
    retry_at: Instant,
    backoff: Backoff,
    /// When a failed attempt to prepare incoming slots may be repeated.
    slot_retry_at: Instant,
    slot_backoff: Backoff,
    /// Why no incoming slot could be prepared, for the application's status.
    slot_error: Option<String>,
    last_status: Option<Status>,
    stopping: bool,
    reconnect_requested: bool,
    /// A command received while blocked idle, to be handled first.
    next_command: Option<Command>,
    clock: SuspendClock,
    event_loop_failing_since: Option<Instant>,
}

/// Runs the service on the current thread until it is stopped or its
/// endpoint fails beyond recovery.
pub(super) fn run(
    commands: mpsc::Receiver<Command>,
    events: &mpsc::Sender<ReceiveEvent>,
    command_sender: Commands,
    wake_reader: UdpSocket,
    options: ServiceOptions,
    ready: mpsc::Sender<std::result::Result<(), String>>,
) -> Result<()> {
    let endpoint = Endpoint::acquire()?;
    let _wake = wake::Registration::new(endpoint.clone(), wake_reader)?;
    let wake = command_sender.wake.clone();
    let inbound = Rc::new(Inbound::new(command_sender, options.limits.incoming));
    endpoint.set_inbound(&inbound);
    let mut worker = Worker {
        links: Links::new(endpoint.clone(), wake),
        endpoint,
        commands,
        events,
        options,
        inbound,
        desired: None,
        listener: None,
        calls: HashMap::new(),
        pending: VecDeque::new(),
        retired: Vec::new(),
        retry_at: Instant::now(),
        backoff: Backoff::new(),
        slot_retry_at: Instant::now(),
        slot_backoff: Backoff::new(),
        slot_error: None,
        last_status: None,
        stopping: false,
        reconnect_requested: false,
        next_command: None,
        clock: SuspendClock::start(),
        event_loop_failing_since: None,
    };
    let _ = ready.send(Ok(()));
    let outcome = worker.serve();
    worker.shutdown(&outcome);
    outcome
}

impl Worker<'_> {
    /// The service loop. Faults of a call, a slot or a connection are
    /// handled where they occur and never end the loop; it returns an error
    /// only when the endpoint itself stops working.
    fn serve(&mut self) -> Result<()> {
        loop {
            if self.clock.lap() {
                self.resume_after_suspend();
            }
            self.handle_commands();
            if self.stopping {
                return Ok(());
            }
            self.reconnect_when_idle();
            self.poll_connections();
            self.maintain_receiver();
            self.start_sends();
            self.inbound.poll_slots();
            self.expire_admissions();
            self.tick_calls();
            self.publish_status();
            self.release_unused_connections();
            self.reap_retired();
            if self.idle() {
                // Nothing to drive: sleep until the application wants something.
                match self.commands.recv() {
                    Ok(command) => self.next_command = Some(command),
                    Err(_) => return Ok(()),
                }
                self.clock = SuspendClock::start();
                continue;
            }
            let timeout = self.next_wait();
            self.wait(timeout)?;
        }
    }

    fn retire(&mut self, sip: Sip) {
        self.retired.push((Instant::now(), sip));
    }

    fn finish_call(&mut self, id: Uuid, outcome: Result<TransferStats>) {
        if let Some(call) = self.calls.remove(&id) {
            self.inbound.forget(id);
            let sip = call.finish(outcome, self.events);
            self.retire(sip);
        }
    }

    fn reject_admissions(&mut self, code: i32, select: impl Fn(&PendingAdmission) -> bool) {
        for (id, admission) in self.inbound.take_admissions(select) {
            let sip = admission.reject(code);
            self.inbound.forget(id);
            self.retire(sip);
        }
    }

    /// Calls cannot survive a suspend: the peer's T.30 timers ran on.
    fn resume_after_suspend(&mut self) {
        tracing::info!("Host resumed from suspend; restarting SIP connections");
        for id in self.calls.keys().copied().collect::<Vec<_>>() {
            self.finish_call(
                id,
                Err(Error::Network(
                    "Transfer interrupted while the computer was asleep".into(),
                )),
            );
        }
        self.reject_admissions(480, |_| true);
        self.reconnect_requested = true;
    }

    fn handle_commands(&mut self) {
        // A command burst must leave time for media and native socket polling.
        let burst: Vec<Command> = self
            .next_command
            .take()
            .into_iter()
            .chain(self.commands.try_iter())
            .take(64)
            .collect();
        for command in burst {
            match command {
                Command::Configure(config, direct) => {
                    self.desired = config.map(Rc::new);
                    self.listener = direct;
                    self.inbound.clear_slots();
                    self.retry_at = Instant::now();
                    self.backoff.reset();
                    self.slot_retry_at = Instant::now();
                    self.slot_backoff.reset();
                    self.slot_error = None;
                }
                Command::CancelIncoming(id) => {
                    if let Some(call) = self.calls.get(&id) {
                        call.cancelled.store(true, Ordering::Release);
                    }
                }
                Command::Reject(id) => {
                    if let Some(admission) = self.inbound.take_admission(id) {
                        let sip = admission.reject(603);
                        self.inbound.forget(id);
                        self.retire(sip);
                    }
                }
                Command::Admit(id, result) => self.admit(id, result),
                Command::Reconnect => self.reconnect_requested = true,
                Command::Stop => self.stopping = true,
                Command::Send(fax, cancelled, reply) => self.queue_send(fax, cancelled, reply),
            }
        }
    }

    /// The application decided on a ringing call: answer it and start
    /// receiving into the file it chose, or decline.
    fn admit(&mut self, id: Uuid, result: Result<PathBuf>) {
        let Some(mut admission) = self.inbound.take_admission(id) else {
            if result.is_ok() {
                // Persistence raced a timeout/CANCEL; close the persisted record.
                let _ = self.events.send(ReceiveEvent::Finished {
                    id,
                    outcome: Err(Error::Cancelled),
                    transport: None,
                    recovery: None,
                });
            }
            return;
        };
        admission.invalidate();
        let persisted = result.is_ok();
        let answered = result.and_then(|path| {
            if Instant::now() >= admission.deadline || admission.call.sip.disconnected() {
                return Err(Error::Cancelled);
            }
            admission.call.request.file = path;
            admission.call.sip.answer(200)
        });
        match answered {
            Ok(()) => {
                self.calls.insert(id, admission.call);
            }
            Err(error) => {
                admission.call.sip.reject(500);
                let sip = if persisted {
                    admission.call.finish(Err(error), self.events)
                } else {
                    admission.call.sip
                };
                self.inbound.forget(id);
                self.retire(sip);
            }
        }
    }

    fn queue_send(
        &mut self,
        fax: ServiceSend,
        cancelled: Arc<AtomicBool>,
        reply: mpsc::Sender<SendUpdate>,
    ) {
        let outgoing = self
            .calls
            .values()
            .filter(|call| call.incoming.is_none())
            .count()
            + self.pending.len();
        if outgoing >= self.options.limits.outgoing {
            let _ = reply.send(SendUpdate::Finished(Err(Error::Sip(
                "Outgoing call capacity reached".into(),
            ))));
        } else {
            self.pending.push_back(PendingSend {
                fax,
                cancelled,
                reply,
                media: None,
            });
        }
    }

    /// A requested reconnect waits for calls to finish, then replaces every
    /// connection.
    fn reconnect_when_idle(&mut self) {
        if !self.reconnect_requested
            || !self.calls.is_empty()
            || self.inbound.any_admission(|_| true)
        {
            return;
        }
        self.reconnect_requested = false;
        self.links.cancel_connectors();
        self.inbound.clear_slots();
        for id in self.links.connections.keys().copied().collect::<Vec<_>>() {
            self.close_connection(id);
        }
        self.retry_at = Instant::now();
        self.backoff.reset();
    }

    /// Unregisters and retires a connection nothing depends on any more.
    fn close_connection(&mut self, account: Uuid) {
        if let Some(mut connection) = self.links.connections.remove(&account) {
            connection.sip.unregister();
            self.retire(connection.sip);
        }
    }

    /// Polls every connection and acts on what it reports.
    ///
    /// Registration state and call lifetime are separate things. A dead
    /// transport (`poll` fails) ends the calls on it, because they cannot
    /// continue. A fault that leaves the transport working (a rejected
    /// registration refresh, a changed route) does not: the calls run to
    /// their end, the connection takes no new ones and retries its
    /// registration in place, and it is replaced as soon as it is unused.
    fn poll_connections(&mut self) {
        let mut failed = HashMap::new();
        for (&id, connection) in &mut self.links.connections {
            if let Err(error) = connection.poll() {
                failed.insert(id, error);
            }
        }
        let replaceable: Vec<Uuid> = self
            .links
            .connections
            .iter()
            .filter(|(id, connection)| {
                connection.fault().is_some()
                    && !failed.contains_key(*id)
                    && !self.uses_account(**id)
            })
            .map(|(&id, _)| id)
            .collect();
        for id in replaceable {
            if let Some(fault) = self
                .links
                .connections
                .get_mut(&id)
                .and_then(Connection::take_fault)
            {
                failed.insert(id, fault);
            }
        }
        for (account, error) in failed {
            self.connection_failed(account, error);
        }
    }

    /// The connection of `account` is finished, because its transport is
    /// gone or because it had a fault and nothing is using it any more.
    /// Whatever still depends on it ends with `error`; the receiver retries
    /// with backoff.
    fn connection_failed(&mut self, account: Uuid, error: Error) {
        tracing::warn!(%error, %account, "SIP connection failed");
        let (failed, waiting): (VecDeque<_>, VecDeque<_>) = std::mem::take(&mut self.pending)
            .into_iter()
            .partition(|send| send.fax.account.id == account);
        self.pending = waiting;
        for send in failed {
            send.fail(error.replicate());
        }
        let affected: Vec<Uuid> = self
            .calls
            .iter()
            .filter(|(_, call)| call.request.account.id == account)
            .map(|(&id, _)| id)
            .collect();
        for id in affected {
            self.finish_call(id, Err(error.replicate()));
        }
        self.reject_admissions(480, |admission| {
            admission.call.request.account.id == account
        });
        if let Some(connection) = self.links.connections.remove(&account) {
            self.retire(connection.sip);
        }
        if self
            .desired
            .as_ref()
            .is_some_and(|config| config.account.id == account)
        {
            self.inbound.clear_slots();
            let profile = self.listener.is_none().then_some(account);
            self.receiver_failed(profile, &error);
        }
    }

    /// Schedules the receiver's next attempt and tells the application why.
    fn receiver_failed(&mut self, profile: Option<Uuid>, error: &Error) {
        self.retry_at = Instant::now() + self.backoff.next(error);
        self.slot_error = None;
        let state = ReceiveState::Error(error.to_string());
        self.last_status = Some((profile, state.clone()));
        let _ = self.events.send(ReceiveEvent::Status { profile, state });
    }

    fn uses_account(&self, account: Uuid) -> bool {
        self.calls
            .values()
            .any(|call| call.request.account.id == account)
            || self
                .inbound
                .any_admission(|admission| admission.call.request.account.id == account)
    }

    /// Keeps the desired receive configuration connected and supplied with
    /// slots for incoming calls.
    fn maintain_receiver(&mut self) {
        let Some(config) = self.desired.clone() else {
            return;
        };
        let account = config.account.id;
        // Incoming calls of a previous configuration finish before the
        // receiver moves to the new one.
        if Instant::now() < self.retry_at
            || self
                .calls
                .values()
                .any(|call| call.incoming.is_some() && call.request.account.id != account)
            || self
                .inbound
                .any_admission(|admission| admission.call.request.account.id != account)
        {
            return;
        }
        let held = self.uses_account(account);
        let changed = self
            .links
            .connections
            .get(&account)
            .is_some_and(|connection| !connection.serves(&config.account, &self.listener));
        if changed && !held {
            self.inbound.clear_slots();
            self.close_connection(account);
        }
        let connected = if changed && held {
            Ok(())
        } else if let Some(direct) = &self.listener {
            self.links.listen(&config.account, direct)
        } else {
            self.links.ensure(&config.account)
        };
        if let Err(error) = connected {
            let profile = self.listener.is_none().then_some(account);
            self.receiver_failed(profile, &error);
        }
        if self
            .links
            .connections
            .get(&account)
            .is_some_and(|connection| {
                connection.usable() && connection.serves(&config.account, &self.listener)
            })
        {
            self.refill_slots(&config);
            self.backoff.reset();
        }
    }

    /// Prepares media sockets and sessions for further incoming calls. A
    /// failure (no ports, no memory) leaves the service running with the
    /// slots it has and is retried with backoff.
    fn refill_slots(&mut self, config: &ReceiveConfig) {
        if Instant::now() < self.slot_retry_at {
            return;
        }
        let Some(connection) = self.links.connections.get(&config.account.id) else {
            return;
        };
        for _ in 0..self.inbound.missing_slots() {
            let bind_ip = self
                .listener
                .as_ref()
                .map(|listener| listener.bind.ip())
                .unwrap_or(connection.local_ip);
            let slot = media(&self.endpoint, &config.account, bind_ip, connection.stun).and_then(
                |(sockets, mut local)| {
                    local.ip = connection.local_ip;
                    Ok(IncomingSlot {
                        direct: self.listener.is_some(),
                        admission_timeout: self.options.admission_timeout,
                        sip: connection.sip.child(local, config.mode)?,
                        sockets,
                        config: config.clone(),
                    })
                },
            );
            match slot {
                Ok(slot) => self.inbound.add_slot(slot),
                Err(error) => {
                    let delay = self.slot_backoff.next(&error);
                    tracing::warn!(%error, retry_in = ?delay, "Could not prepare an incoming call slot");
                    self.slot_retry_at = Instant::now() + delay;
                    self.slot_error = Some(error.to_string());
                    return;
                }
            }
        }
        self.slot_backoff.reset();
        self.slot_error = None;
    }

    fn start_sends(&mut self) {
        for mut send in std::mem::take(&mut self.pending) {
            match send.prepare(&mut self.links, &self.endpoint) {
                Ok(Some(call)) => {
                    self.calls.insert(Uuid::new_v4(), call);
                }
                Ok(None) => self.pending.push_back(send),
                Err(error) => send.fail(error),
            }
        }
    }

    /// Ringing calls the application did not decide on in time, or whose
    /// caller gave up, are declined.
    fn expire_admissions(&mut self) {
        let now = Instant::now();
        self.reject_admissions(480, |admission| {
            now >= admission.deadline || admission.call.sip.disconnected()
        });
    }

    fn tick_calls(&mut self) {
        let mut finished = Vec::new();
        for (&id, call) in &mut self.calls {
            match call.tick(self.events) {
                Ok(None) => (),
                Ok(Some(stats)) => finished.push((id, Ok(stats))),
                Err(error) => finished.push((id, Err(error))),
            }
        }
        for (id, outcome) in finished {
            self.finish_call(id, outcome);
        }
    }

    /// Tells the application when the receiver's state changes.
    fn publish_status(&mut self) {
        let profile = self.desired.as_ref().map(|config| config.account.id);
        let active_profile = self
            .calls
            .values()
            .find(|call| call.incoming.is_some())
            .map(|call| call.request.account.id)
            .or_else(|| self.inbound.ringing_account());
        let status_profile = active_profile.or(profile).filter(|id| !id.is_nil());
        let state = if self.inbound.occupied() > 0 {
            ReceiveState::Receiving
        } else if self.desired.is_none() {
            ReceiveState::Off
        } else if Instant::now() < self.retry_at {
            self.last_status
                .as_ref()
                .map(|(_, state)| state.clone())
                .unwrap_or(ReceiveState::Registering)
        } else if let Some(fault) = self.receiver_fault() {
            ReceiveState::Error(fault)
        } else if self.inbound.slot_ready() {
            ReceiveState::Ready
        } else if let Some(error) = &self.slot_error {
            ReceiveState::Error(error.clone())
        } else {
            ReceiveState::Registering
        };
        let status = (status_profile, state);
        if self.last_status.as_ref() != Some(&status) {
            let _ = self.events.send(ReceiveEvent::Status {
                profile: status.0,
                state: status.1.clone(),
            });
            self.last_status = Some(status);
        }
    }

    /// The fault, if any, of the receiver's connection while calls keep it alive.
    fn receiver_fault(&self) -> Option<String> {
        let config = self.desired.as_ref()?;
        let connection = self.links.connections.get(&config.account.id)?;
        connection.fault().map(Error::to_string)
    }

    /// Drops connection attempts and connections nobody needs any more.
    fn release_unused_connections(&mut self) {
        let profile = self.desired.as_ref().map(|config| config.account.id);
        let pending = &self.pending;
        let queued = |id: Uuid| pending.iter().any(|send| send.fax.account.id == id);
        self.links
            .retain_connectors(|id| Some(id) == profile || queued(id));
        let unused: Vec<Uuid> = self
            .links
            .connections
            .keys()
            .copied()
            .filter(|&id| Some(id) != profile && !queued(id) && !self.uses_account(id))
            .collect();
        for id in unused {
            self.close_connection(id);
        }
    }

    /// Lets lingering sessions finish their goodbyes, then frees them.
    fn reap_retired(&mut self) {
        for (_, sip) in &self.retired {
            if let Some(tls) = &sip.tls {
                let _ = tls.poll();
            }
        }
        self.retired.retain(|(at, _)| at.elapsed() < LINGER);
        self.endpoint
            .tls_owners
            .borrow_mut()
            .retain(|transport| !transport.destroyed());
    }

    fn idle(&self) -> bool {
        self.desired.is_none()
            && self.pending.is_empty()
            && self.calls.is_empty()
            && self.links.connections.is_empty()
            && !self.links.connecting()
            && self.retired.is_empty()
            && !self.inbound.any_admission(|_| true)
    }

    /// Whether a released incoming slot can be replaced right away.
    fn slots_refillable(&self) -> bool {
        let now = Instant::now();
        now >= self.retry_at
            && now >= self.slot_retry_at
            && self.inbound.missing_slots() > 0
            && self.desired.as_ref().is_some_and(|config| {
                self.links
                    .connections
                    .get(&config.account.id)
                    .is_some_and(|connection| {
                        connection.usable() && connection.serves(&config.account, &self.listener)
                    })
            })
    }

    /// How long the endpoint may block before something here is due.
    fn next_wait(&self) -> Duration {
        let now = Instant::now();
        let mut deadline = self
            .links
            .connections
            .values()
            .map(Connection::next_deadline)
            .min();
        let mut due = |at: Option<Instant>| {
            if let Some(at) = at {
                deadline = Some(deadline.map_or(at, |old| old.min(at)));
            }
        };
        for call in self.calls.values() {
            due(Some(call.pump.next_frame));
            due(call.sockets.next_deadline());
        }
        for send in &self.pending {
            if let Some((sockets, _)) = &send.media {
                due(sockets.next_deadline());
            }
        }
        due(self.inbound.next_deadline());
        for (at, sip) in &self.retired {
            due(Some(*at + LINGER));
            if let Some(tls) = &sip.tls {
                due(Some(tls.next_deadline()));
            }
        }
        if self.desired.is_some() {
            if self.retry_at > now {
                due(Some(self.retry_at));
            }
            if self.slot_retry_at > now && self.inbound.missing_slots() > 0 {
                due(Some(self.slot_retry_at));
            }
        }
        // Refill a released incoming slot before sleeping for the next INVITE.
        if self.slots_refillable() || !self.commands.is_empty() {
            due(Some(now));
        }
        match deadline {
            Some(deadline) => deadline.saturating_duration_since(now) + Duration::from_millis(1),
            None => Duration::from_secs(86400),
        }
    }

    /// Blocks in the endpoint until I/O arrives, the doorbell rings or
    /// `timeout` passes. Transient failures of the event loop (an
    /// interrupted poll, for one) are tolerated; persistent ones are fatal.
    fn wait(&mut self, timeout: Duration) -> Result<()> {
        self.clock.expect_wait(timeout);
        match self.endpoint.handle_events(timeout) {
            Ok(()) => self.event_loop_failing_since = None,
            Err(error) => {
                let since = *self.event_loop_failing_since.get_or_insert_with(|| {
                    tracing::warn!(%error, "SIP event loop error; continuing");
                    Instant::now()
                });
                if since.elapsed() >= EVENT_LOOP_FAILURE_LIMIT {
                    return Err(error);
                }
                // Never spin on an error that returns immediately.
                std::thread::sleep(Duration::from_millis(10));
                self.clock.expect_wait(timeout + Duration::from_millis(10));
            }
        }
        Ok(())
    }

    /// Ends everything in an orderly way: calls and waiting faxes are
    /// reported as cancelled (or failed with the loop's error), peers get
    /// their BYE and un-REGISTER, helper threads are joined.
    fn shutdown(&mut self, outcome: &Result<()>) {
        self.links.cancel_connectors();
        self.reject_admissions(480, |_| true);
        self.inbound.clear_slots();
        for id in self.calls.keys().copied().collect::<Vec<_>>() {
            self.finish_call(
                id,
                Err(match outcome {
                    Ok(()) => Error::Cancelled,
                    Err(error) => error.replicate(),
                }),
            );
        }
        for send in std::mem::take(&mut self.pending) {
            send.fail(Error::Cancelled);
        }
        for command in self.commands.try_iter() {
            if let Command::Send(_, _, reply) = command {
                let _ = reply.send(SendUpdate::Finished(Err(Error::Cancelled)));
            }
        }
        for id in self.links.connections.keys().copied().collect::<Vec<_>>() {
            self.close_connection(id);
        }
        let deadline = Instant::now() + LINGER;
        while !self.retired.is_empty() && Instant::now() < deadline {
            for (_, sip) in &self.retired {
                if let Some(tls) = &sip.tls {
                    let _ = tls.poll();
                }
            }
            let _ = self.endpoint.handle_events(Duration::from_millis(20));
            self.retired.retain(|(at, _)| at.elapsed() < LINGER);
        }
        self.inbound.forget_all();
        self.links.join_workers();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_delay_is_chosen_by_error_category_not_message_text() {
        let step = Duration::from_secs(4);
        for transient in [
            // Wording that the old substring policy would have misread.
            Error::Sip("401 certificate 403".into()),
            Error::Network("Local network address changed".into()),
            Error::Timeout("Registration timed out".into()),
            Error::Tls("TLS: peer sent a certificate_expired alert".into()),
            Error::RegistrationRejected {
                code: 503,
                reason: "Service Unavailable (was 401)".into(),
            },
            Error::Io(std::io::ErrorKind::ConnectionRefused.into()),
        ] {
            assert_eq!(retry_delay(&transient, 4), step, "{transient}");
        }
        for code in [401, 403, 407] {
            assert_eq!(
                retry_delay(&registration_error(code, "Denied".into()), 4),
                AUTHENTICATION_RETRY
            );
        }
        assert_eq!(
            retry_delay(&Error::Certificate("TLS: UnknownIssuer".into()), 4),
            CONFIGURATION_RETRY
        );
        assert!(AUTHENTICATION_RETRY < Duration::from_secs(86400));
    }

    #[test]
    fn transient_failures_back_off_exponentially_to_a_minute() {
        let error = Error::Network("unreachable".into());
        let mut backoff = Backoff::new();
        let delays: Vec<u64> = (0..8).map(|_| backoff.next(&error).as_secs()).collect();
        assert_eq!(delays, [1, 2, 4, 8, 16, 32, 60, 60]);
        backoff.reset();
        assert_eq!(backoff.next(&error), Duration::from_secs(1));
    }

    #[test]
    fn registration_failures_are_categorised_by_status() {
        assert!(matches!(
            registration_error(403, "Forbidden".into()),
            Error::Authentication { code: 403, .. }
        ));
        assert!(matches!(
            registration_error(503, "Service Unavailable".into()),
            Error::RegistrationRejected { code: 503, .. }
        ));
        assert!(matches!(
            registration_error(408, "Request Timeout".into()),
            Error::Timeout(_)
        ));
        assert!(matches!(
            registration_error(0, "Network is unreachable".into()),
            Error::Network(_)
        ));
        // The text shown to users is unchanged by the categorisation.
        assert_eq!(
            registration_error(403, "Forbidden".into()).to_string(),
            "SIP: Registration failed: 403 Forbidden"
        );
        assert_eq!(
            registration_error(408, "Request Timeout".into()).to_string(),
            "SIP: Registration failed: 408 Request Timeout"
        );
    }
}
