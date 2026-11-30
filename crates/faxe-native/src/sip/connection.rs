//! Signaling connections: one per account, carrying its registration and
//! shared by its calls. Slow setup (DNS, TCP, TLS) happens off the SIP thread.
use super::*;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

/// Everything a connection needs that had to be resolved or negotiated.
struct PreparedConnection {
    route_peer: std::net::SocketAddr,
    local_ip: std::net::IpAddr,
    stun: Option<std::net::SocketAddr>,
    tls: Option<crate::tls::Prepared>,
}

/// A connection being prepared on a helper thread.
struct Connector {
    result: mpsc::Receiver<Result<PreparedConnection>>,
    cancelled: Arc<AtomicBool>,
    account: ServiceAccount,
}
impl Drop for Connector {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

fn prepare(account: &ServiceAccount, stop: &AtomicBool) -> Result<PreparedConnection> {
    let peer = (account.server.as_str(), account.port)
        .to_socket_addrs()?
        .find(|a| a.is_ipv4())
        .ok_or_else(|| Error::Network("No IPv4 SIP server address".into()))?;
    let route = UdpSocket::bind("0.0.0.0:0")?;
    route.connect(peer)?;
    let local_ip = route.local_addr()?.ip();
    let stun = if account.automatic_nat {
        account
            .stun_server
            .as_deref()
            .map(crate::nat::stun_server)
            .transpose()?
    } else {
        None
    };
    if stop.load(Ordering::Acquire) {
        return Err(Error::Cancelled);
    }
    let tls = if account.transport == SignalingTransport::Tls {
        let (host, port) = tls_peer(&account.borrowed())?;
        Some(crate::tls::Transport::prepare(&host, port, &|| {
            stop.load(Ordering::Acquire)
        })?)
    } else {
        None
    };
    Ok(PreparedConnection {
        route_peer: peer,
        local_ip,
        stun,
        tls,
    })
}

/// The service's connections and the helper threads preparing new ones.
pub(super) struct Links {
    endpoint: Rc<Endpoint>,
    wake: wake::Wake,
    pub(super) connections: HashMap<Uuid, Connection>,
    connectors: HashMap<Uuid, Connector>,
    workers: Vec<thread::JoinHandle<()>>,
}

impl Links {
    pub(super) fn new(endpoint: Rc<Endpoint>, wake: wake::Wake) -> Self {
        Self {
            endpoint,
            wake,
            connections: HashMap::new(),
            connectors: HashMap::new(),
            workers: Vec::new(),
        }
    }

    /// Makes progress towards a connection for `account` without blocking:
    /// starts its setup, or installs the result once the helper is done.
    /// `Ok` with no connection yet means "still connecting".
    pub(super) fn ensure(&mut self, account: &ServiceAccount) -> Result<()> {
        self.reap_workers();
        if self.connections.contains_key(&account.id) {
            return Ok(());
        }
        if self
            .connectors
            .get(&account.id)
            .is_some_and(|connector| connector.account != *account)
        {
            self.connectors.remove(&account.id);
        }
        if !self.connectors.contains_key(&account.id) {
            if self.workers.len() >= 2 {
                return Ok(());
            }
            let connector = self.spawn_connector(account)?;
            self.connectors.insert(account.id, connector);
        }
        match self.connectors[&account.id].result.try_recv() {
            Ok(result) => {
                self.connectors.remove(&account.id);
                let connection = Connection::new(self.endpoint.clone(), account.clone(), result?)?;
                self.connections.insert(account.id, connection);
            }
            Err(mpsc::TryRecvError::Empty) => (),
            Err(_) => {
                self.connectors.remove(&account.id);
                return Err(Error::Sip("Connection setup stopped".into()));
            }
        }
        Ok(())
    }

    /// Opens the direct listener for `account` unless it already has a connection.
    pub(super) fn listen(
        &mut self,
        account: &ServiceAccount,
        listener: &ListenerConfig,
    ) -> Result<()> {
        if !self.connections.contains_key(&account.id) {
            let connection =
                Connection::listening(self.endpoint.clone(), account.clone(), listener.clone())?;
            self.connections.insert(account.id, connection);
        }
        Ok(())
    }

    fn reap_workers(&mut self) {
        let mut index = 0;
        while index < self.workers.len() {
            if self.workers[index].is_finished() {
                let _ = self.workers.swap_remove(index).join();
            } else {
                index += 1;
            }
        }
    }

    fn spawn_connector(&mut self, account: &ServiceAccount) -> Result<Connector> {
        let (send, result) = mpsc::unbounded();
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = cancelled.clone();
        let owned = account.clone();
        #[cfg(test)]
        let trust = crate::tls::tests::TRUST.with(|trust| trust.borrow().clone());
        let wake = self.wake.clone();
        let worker = thread::Builder::new()
            .name("faxe-connect".into())
            .spawn(move || {
                #[cfg(test)]
                crate::tls::tests::TRUST.with(|slot| *slot.borrow_mut() = trust);
                let _ = send.send(prepare(&owned, &stop));
                wake.notify();
            })?;
        self.workers.push(worker);
        Ok(Connector {
            result,
            cancelled,
            account: account.clone(),
        })
    }

    /// Abandons every connection attempt still in flight.
    pub(super) fn cancel_connectors(&mut self) {
        self.connectors.clear();
    }

    /// Keeps only the attempts some caller is still waiting for.
    pub(super) fn retain_connectors(&mut self, wanted: impl Fn(Uuid) -> bool) {
        self.connectors.retain(|id, _| wanted(*id));
    }

    pub(super) fn connecting(&self) -> bool {
        !self.connectors.is_empty()
    }

    pub(super) fn join_workers(&mut self) {
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

pub(super) struct Connection {
    pub(super) listener: Option<ListenerConfig>,
    route_peer: std::net::SocketAddr,
    route_check: Instant,
    pub(super) local_ip: std::net::IpAddr,
    pub(super) stun: Option<std::net::SocketAddr>,
    pub(super) sip: Sip,
    pub(super) account: ServiceAccount,
    /// Usable for calls: registered, or no registration required.
    pub(super) ready: bool,
    deadline: Instant,
    keepalive: Instant,
    registration_peer: Option<pj::pj_sockaddr>,
    /// The registrar rejected a refresh. Calls are unaffected; the
    /// registration is retried in place at `reregister_at`.
    registration_fault: Option<Error>,
    reregister_at: Option<Instant>,
    reregister_backoff: Backoff,
    /// The host no longer routes to the server from `local_ip`, although
    /// that address still exists. Clears itself if the route comes back.
    route_fault: Option<Error>,
}

impl Connection {
    fn listening(
        endpoint: Rc<Endpoint>,
        account: ServiceAccount,
        listener: ListenerConfig,
    ) -> Result<Self> {
        listener.validate()?;
        let ip = listener.advertised_ip.unwrap_or(listener.bind.ip());
        let local = LocalMedia {
            ip,
            audio_port: 0,
            fax_port: 0,
            session: 1,
            version: 1,
        };
        let sip = Sip::new(
            endpoint,
            &account.borrowed(),
            local,
            Mode::Auto,
            &|| false,
            None,
            Some(listener.bind),
        )?;
        Ok(Self {
            route_peer: listener.bind,
            local_ip: ip,
            listener: Some(listener),
            route_check: Instant::now(),
            stun: None,
            sip,
            account,
            ready: true,
            deadline: Instant::now(),
            keepalive: Instant::now(),
            registration_peer: None,
            registration_fault: None,
            reregister_at: None,
            reregister_backoff: Backoff::new(),
            route_fault: None,
        })
    }

    fn new(
        endpoint: Rc<Endpoint>,
        account: ServiceAccount,
        prepared: PreparedConnection,
    ) -> Result<Self> {
        let local = LocalMedia {
            ip: prepared.local_ip,
            audio_port: 0,
            fax_port: 0,
            session: Uuid::new_v4().as_u128() as u64 & 0x7fff_ffff,
            version: 1,
        };
        let mut sip = Sip::new(
            endpoint,
            &account.borrowed(),
            local,
            Mode::Auto,
            &|| false,
            prepared.tls,
            None,
        )?;
        if account.register {
            sip.start_registration(&account.borrowed())?;
        }
        Ok(Self {
            listener: None,
            route_peer: prepared.route_peer,
            route_check: Instant::now(),
            local_ip: prepared.local_ip,
            stun: prepared.stun,
            ready: !account.register,
            sip,
            account,
            deadline: Instant::now() + Duration::from_secs(25),
            keepalive: Instant::now(),
            registration_peer: None,
            registration_fault: None,
            reregister_at: None,
            reregister_backoff: Backoff::new(),
            route_fault: None,
        })
    }

    /// Whether `config`/`listener` still describe this connection.
    pub(super) fn serves(
        &self,
        account: &ServiceAccount,
        listener: &Option<ListenerConfig>,
    ) -> bool {
        self.account == *account && self.listener == *listener
    }

    /// A problem that leaves the transport (and so the calls on it) working
    /// but makes the connection unfit for new calls. The service replaces a
    /// faulty connection once nothing depends on it.
    pub(super) fn fault(&self) -> Option<&Error> {
        self.registration_fault
            .as_ref()
            .or(self.route_fault.as_ref())
    }

    pub(super) fn take_fault(&mut self) -> Option<Error> {
        self.registration_fault.take().or(self.route_fault.take())
    }

    /// Fit to carry a new call.
    pub(super) fn usable(&self) -> bool {
        self.ready && self.fault().is_none()
    }

    fn nat_keepalive(&self) -> bool {
        self.account.automatic_nat
            && self.account.transport == SignalingTransport::Udp
            && self.registration_peer.is_some()
    }

    pub(super) fn next_deadline(&self) -> Instant {
        let mut next = if self.listener.is_some() {
            Instant::now() + Duration::from_secs(86400)
        } else {
            self.route_check + Duration::from_secs(5)
        };
        if !self.ready {
            next = next.min(self.deadline);
        }
        if self.nat_keepalive() {
            next = next.min(self.keepalive + Duration::from_secs(15));
        }
        if let Some(tls) = &self.sip.tls {
            next = next.min(tls.next_deadline());
        }
        if let Some(at) = self.reregister_at {
            next = next.min(at);
        }
        next
    }

    /// Periodic upkeep.
    ///
    /// `Err` means the transport itself is gone and with it every call on
    /// this connection. Problems that leave the transport working are
    /// recorded as a [`fault`](Self::fault) instead and do not disturb calls.
    pub(super) fn poll(&mut self) -> Result<()> {
        self.check_route()?;
        if let Some(tls) = &self.sip.tls {
            tls.poll()?;
        }
        for event in self.sip.take_events() {
            match event {
                Event::Flow(flow, observed, peer) => {
                    if let Err(error) = self.adopt_flow(flow, observed, peer) {
                        if !self.ready {
                            return Err(error);
                        }
                        // The refresh itself succeeded; keep the flow we had.
                        tracing::warn!(%error, "Could not adopt the refreshed SIP flow");
                    }
                }
                Event::Registered(code, _) if (200..300).contains(&code) => {
                    self.ready = true;
                    self.sip.registered = true;
                    if self.registration_fault.take().is_some() {
                        tracing::info!("SIP registration restored");
                    }
                    self.reregister_at = None;
                    self.reregister_backoff.reset();
                }
                Event::Registered(code, reason) => {
                    let error = registration_error(code, reason);
                    if !self.ready {
                        // Nothing can depend on a connection that never registered.
                        return Err(error);
                    }
                    self.registration_failed(error);
                }
                _ => (),
            }
        }
        if let Some(flow) = &self.sip.flow {
            if flow.closed() {
                return Err(Error::Network("Registered SIP flow closed".into()));
            }
            self.send_keepalive();
        }
        self.retry_registration();
        if !self.ready && Instant::now() > self.deadline {
            return Err(Error::Timeout("Registration timed out".into()));
        }
        Ok(())
    }

    /// A refresh of an established registration failed. The dialogs on this
    /// transport are independent of it and carry on; try again with backoff.
    fn registration_failed(&mut self, error: Error) {
        let delay = self.reregister_backoff.next(&error);
        tracing::warn!(%error, retry_in = ?delay, "SIP registration refresh failed");
        self.reregister_at = Some(Instant::now() + delay);
        self.registration_fault = Some(error);
    }

    fn retry_registration(&mut self) {
        if self.reregister_at.is_none_or(|at| Instant::now() < at) {
            return;
        }
        self.reregister_at = None;
        // The outcome arrives as a `Registered` event either way.
        if let Err(error) = self.sip.send_register() {
            self.registration_failed(error);
        }
    }

    /// Detects that the host now reaches the server from another address.
    ///
    /// That alone does not break anything: our sockets stay bound to the old
    /// address, and established calls keep working for as long as it exists
    /// (a VPN coming up, a second interface, a brief loss of the default
    /// route). It is a fault to be resolved by reconnecting when idle. Only
    /// when the address itself has disappeared is the transport gone.
    fn check_route(&mut self) -> Result<()> {
        if self.listener.is_some() || self.route_check.elapsed() < Duration::from_secs(5) {
            return Ok(());
        }
        self.route_check = Instant::now();
        if current_route(self.route_peer).is_ok_and(|ip| ip == self.local_ip) {
            if self.route_fault.take().is_some() {
                tracing::info!("Route to the SIP server restored");
            }
            return Ok(());
        }
        if !address_assigned(self.local_ip) {
            return Err(Error::Network(
                "Local network address is no longer available".into(),
            ));
        }
        if self.route_fault.is_none() {
            tracing::warn!(local = %self.local_ip, "Route to the SIP server changed");
            self.route_fault = Some(Error::Network("Local network address changed".into()));
        }
        Ok(())
    }

    /// Pins the registration (and later calls) to the transport the
    /// registrar answered on, and advertises the NAT mapping it observed.
    fn adopt_flow(
        &mut self,
        flow: TransportRef,
        observed: Option<(String, u16)>,
        peer: pj::pj_sockaddr,
    ) -> Result<()> {
        unsafe {
            // Commit the selector only together with the reference that
            // keeps its transport alive.
            let mut selector = self.sip.selector;
            selector.type_ = pj::pjsip_tpselector_type_PJSIP_TPSELECTOR_TRANSPORT;
            selector.u.transport = flow.0;
            check(pj::pjsip_regc_set_transport(
                self.sip.registration,
                &selector,
            ))?;
            self.sip.selector = selector;
            self.sip.flow = Some(flow);
            self.registration_peer = Some(peer);
            if self.account.automatic_nat
                && self.account.transport == SignalingTransport::Udp
                && let Some((host, port)) = observed
            {
                let contact = format!(
                    "<sip:{}@{host}:{port};transport=udp>",
                    self.account.username
                );
                if contact != self.sip.contact {
                    self.sip.contact = contact;
                    check(pj::pjsip_regc_update_contact(
                        self.sip.registration,
                        1,
                        &pjstr(&self.sip.contact),
                    ))?;
                    self.sip.send_register()?;
                }
            }
        }
        Ok(())
    }

    /// Keeps the NAT binding of a registered UDP flow open with a CRLF.
    /// Best effort: a keepalive that cannot be sent is retried next interval.
    fn send_keepalive(&mut self) {
        if !self.nat_keepalive() || self.keepalive.elapsed() < Duration::from_secs(15) {
            return;
        }
        let Some(peer) = &self.registration_peer else {
            return;
        };
        let status = unsafe {
            pj::pjsip_endpt_send_raw(
                self.sip.endpt,
                pj::pjsip_transport_type_e_PJSIP_TRANSPORT_UDP,
                &self.sip.selector,
                c"\r\n".as_ptr().cast(),
                2,
                ptr::from_ref(peer).cast(),
                pj::pj_sockaddr_get_len(ptr::from_ref(peer).cast()) as i32,
                ptr::null_mut(),
                None,
            )
        };
        // PJ_EPENDING means the endpoint owns the queued send.
        if status != 70002
            && let Err(error) = check(status)
        {
            tracing::debug!(%error, "SIP NAT keepalive not sent");
        }
        self.keepalive = Instant::now();
    }
}

/// The local address the host would currently use to reach `peer`.
fn current_route(peer: std::net::SocketAddr) -> std::io::Result<std::net::IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.connect(peer)?;
    Ok(socket.local_addr()?.ip())
}

/// Whether `ip` is still configured on this host, i.e. sockets bound to it
/// can still work. Any doubt counts as "yes": the caller ends calls on "no".
fn address_assigned(ip: std::net::IpAddr) -> bool {
    match UdpSocket::bind((ip, 0)) {
        Ok(_) => true,
        Err(error) => error.kind() != std::io::ErrorKind::AddrNotAvailable,
    }
}

/// Binds the media sockets of one call and describes them for SDP.
pub(super) fn media(
    endpoint: &Rc<Endpoint>,
    account: &ServiceAccount,
    ip: std::net::IpAddr,
    stun: Option<std::net::SocketAddr>,
) -> Result<(Sockets, LocalMedia)> {
    let mut sockets = Sockets::bind(ip, Some(endpoint))?;
    sockets.configure_nat(account.automatic_nat, stun);
    let local = LocalMedia {
        ip,
        audio_port: sockets.audio.local_addr()?.port(),
        fax_port: sockets.fax.local_addr()?.port(),
        session: Uuid::new_v4().as_u128() as u64 & 0x7fff_ffff,
        version: 1,
    };
    Ok((sockets, local))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_vanished_local_address_counts_as_a_lost_transport() {
        assert!(address_assigned("127.0.0.1".parse().unwrap()));
        // TEST-NET-1 is never configured on a real interface.
        assert!(!address_assigned("192.0.2.123".parse().unwrap()));
        assert_eq!(
            current_route("127.0.0.1:5060".parse().unwrap()).unwrap(),
            "127.0.0.1".parse::<std::net::IpAddr>().unwrap()
        );
    }
}
