//! One SIP user agent session: an account's transport and registration, or a
//! single call on it. PJSIP callbacks find their session through the user
//! data PJSIP carries for us, never through a "current call" global.
use super::*;

/// What PJSIP reported about a session since it was last polled.
pub(super) enum Event {
    Ringing,
    Connected,
    Disconnected(i32, String),
    PeerHangup(String),
    Media(String),
    MediaError(String),
    InviteStarted(i32),
    InviteFinal(i32, i32),
    Registered(i32, String),
    Flow(TransportRef, Option<(String, u16)>, pj::pj_sockaddr),
}

/// The part of a session that PJSIP callbacks read and write.
///
/// Callbacks run re-entrantly inside PJSIP calls made by the owning [`Sip`],
/// so this lives in a `RefCell` of its own and is only ever borrowed for a
/// few field accesses: never across a call into PJSIP.
pub(super) struct CallState {
    local: LocalMedia,
    mode: Mode,
    /// Until fax media starts, the peer may move the call between G.711 and T.38.
    switch_allowed: bool,
    current: Kind,
    events: VecDeque<Event>,
}
type SharedCall = Rc<RefCell<CallState>>;

pub(super) struct Sip {
    pub(super) network: Option<Rc<NetworkOwner>>,
    pub(super) flow: Option<TransportRef>,
    pub(super) endpoint: Rc<Endpoint>,
    state: SharedCall,
    pub(super) endpt: *mut pj::pjsip_endpoint,
    pub(super) pool: *mut pj::pj_pool_t,
    pub(super) inv: *mut pj::pjsip_inv_session,
    pub(super) registration: *mut pj::pjsip_regc,
    pub(super) selector: pj::pjsip_tpselector,
    pub(super) contact: String,
    identity: String,
    pub(super) registered: bool,
    pub(super) tls: Option<Rc<std::pin::Pin<Box<crate::tls::Transport>>>>,
}

fn call_state(local: LocalMedia, mode: Mode) -> SharedCall {
    Rc::new(RefCell::new(CallState {
        local,
        mode,
        switch_allowed: mode == Mode::Auto,
        current: match mode {
            Mode::T38 => Kind::T38,
            _ => Kind::Audio,
        },
        events: VecDeque::new(),
    }))
}

fn transport_parameter(transport: SignalingTransport) -> &'static str {
    match transport {
        SignalingTransport::Udp => "udp",
        SignalingTransport::Tcp => "tcp",
        SignalingTransport::Tls => "tls",
    }
}

impl Sip {
    /// Opens the account's signaling transport. `prepared` is a TLS session
    /// already verified off-thread; `bind` pins the local socket (listeners).
    pub(super) fn new(
        endpoint: Rc<Endpoint>,
        account: &Account<'_>,
        local: LocalMedia,
        mode: Mode,
        cancelled: &impl Fn() -> bool,
        prepared: Option<crate::tls::Prepared>,
        bind: Option<std::net::SocketAddr>,
    ) -> Result<Self> {
        unsafe {
            let mut sip = Self {
                network: None,
                flow: None,
                endpt: endpoint.endpt,
                endpoint,
                state: call_state(local.clone(), mode),
                pool: ptr::null_mut(),
                inv: ptr::null_mut(),
                registration: ptr::null_mut(),
                selector: pj::pjsip_tpselector::default(),
                contact: String::new(),
                identity: String::new(),
                registered: false,
                tls: None,
            };
            sip.pool = pj::pjsip_endpt_create_pool(sip.endpt, c"faxe-account".as_ptr(), 4096, 4096);
            if sip.pool.is_null() {
                return Err(Error::Sip("Cannot allocate account pool".into()));
            }
            let port = sip.open_transport(account, &local, cancelled, prepared, bind)?;
            let held = if sip.selector.type_ == pj::pjsip_tpselector_type_PJSIP_TPSELECTOR_TRANSPORT
            {
                let transport = sip.selector.u.transport;
                // Rustls connect already creates the owning reference.
                if account.transport != SignalingTransport::Tls {
                    check(pj::pjsip_transport_add_ref(transport))?;
                }
                Some(TransportRef(transport))
            } else {
                None
            };
            sip.network = Some(Rc::new(NetworkOwner {
                selector: sip.selector,
                held,
                _endpoint: sip.endpoint.clone(),
            }));
            sip.contact = format!(
                "<sip:{}@{}:{port};transport={}>",
                account.username,
                local.ip,
                transport_parameter(account.transport)
            );
            sip.identity = format!(
                "sip:{}@{}:{}",
                account.username, account.server, account.port
            );
            Ok(sip)
        }
    }

    /// Starts the UDP socket, TCP connector or TLS transport and selects it
    /// for this session. Returns the local port to advertise in Contact.
    unsafe fn open_transport(
        &mut self,
        account: &Account<'_>,
        local: &LocalMedia,
        cancelled: &impl Fn() -> bool,
        prepared: Option<crate::tls::Prepared>,
        bind: Option<std::net::SocketAddr>,
    ) -> Result<i32> {
        unsafe {
            let mut address = pj::pj_sockaddr::default();
            let ip = bind.map(|a| a.ip()).unwrap_or(local.ip).to_string();
            check(pj::pj_sockaddr_init(
                pj::PJ_AF_INET as i32,
                &mut address,
                &pjstr(&ip),
                bind.map(|a| a.port()).unwrap_or(0),
            ))?;
            match account.transport {
                SignalingTransport::Udp => {
                    let mut transport = ptr::null_mut();
                    check(pj::pjsip_udp_transport_start(
                        self.endpt,
                        &address.ipv4,
                        ptr::null(),
                        1,
                        &mut transport,
                    ))?;
                    self.selector.type_ = pj::pjsip_tpselector_type_PJSIP_TPSELECTOR_TRANSPORT;
                    self.selector.u.transport = transport;
                    Ok((*transport).local_name.port)
                }
                SignalingTransport::Tcp => {
                    let mut factory = ptr::null_mut();
                    check(pj::pjsip_tcp_transport_start(
                        self.endpt,
                        &address.ipv4,
                        1,
                        &mut factory,
                    ))?;
                    self.selector.type_ = pj::pjsip_tpselector_type_PJSIP_TPSELECTOR_LISTENER;
                    self.selector.u.listener = factory;
                    Ok((*factory).addr_name.port)
                }
                SignalingTransport::Tls => {
                    let (host, port) = tls_peer(account)?;
                    let transport = match prepared {
                        Some(prepared) => crate::tls::Transport::install(self.endpt, prepared)?,
                        None => crate::tls::Transport::connect(self.endpt, &host, port, cancelled)?,
                    };
                    self.selector = transport.selector();
                    let port = transport.port();
                    let transport = Rc::new(Box::into_pin(transport));
                    self.endpoint
                        .tls_owners
                        .borrow_mut()
                        .push(Rc::clone(&transport));
                    self.tls = Some(transport);
                    Ok(port as i32)
                }
            }
        }
    }

    /// A call session sharing this account session's transport and identity.
    pub(super) fn child(&self, local: LocalMedia, mode: Mode) -> Result<Self> {
        let pool =
            unsafe { pj::pjsip_endpt_create_pool(self.endpt, c"faxe-call".as_ptr(), 4096, 4096) };
        if pool.is_null() {
            return Err(Error::Sip("Could not allocate call pool".into()));
        }
        Ok(Self {
            network: self.network.clone(),
            flow: self.flow.clone(),
            endpoint: self.endpoint.clone(),
            endpt: self.endpt,
            state: call_state(local, mode),
            pool,
            inv: ptr::null_mut(),
            registration: ptr::null_mut(),
            selector: self.selector,
            contact: self.contact.clone(),
            identity: self.identity.clone(),
            registered: false,
            tls: self.tls.clone(),
        })
    }

    /// Events queued by callbacks since the last call, oldest first.
    pub(super) fn take_events(&self) -> Vec<Event> {
        self.state.borrow_mut().events.drain(..).collect()
    }

    pub(super) fn push_event(&self, event: Event) {
        self.state.borrow_mut().events.push_back(event);
    }

    /// Once fax media runs, a peer offer may no longer change the media kind.
    pub(super) fn lock_media_kind(&self) {
        self.state.borrow_mut().switch_allowed = false;
    }

    pub(super) fn with_local<R>(&self, read: impl FnOnce(&LocalMedia) -> R) -> R {
        read(&self.state.borrow().local)
    }

    /// Replaces the advertised media address, e.g. once STUN has answered.
    pub(super) fn update_local(&self, update: impl FnOnce(LocalMedia) -> LocalMedia) {
        let mut state = self.state.borrow_mut();
        state.local = update(state.local.clone());
    }

    /// The user-data pointer under which callbacks find this session.
    fn token(&self) -> *mut std::ffi::c_void {
        Rc::as_ptr(&self.state).cast_mut().cast()
    }

    /// Takes a reference on `self.inv` and routes its callbacks to this session.
    pub(super) unsafe fn adopt_invite(&mut self) -> Result<()> {
        let slot = self
            .endpoint
            .module_id()
            .ok_or_else(|| Error::Sip("SIP module is not registered".into()))?;
        unsafe {
            check(pj::pjsip_inv_add_ref(self.inv))?;
            (*self.inv).mod_data[slot] = self.token();
        }
        Ok(())
    }

    pub(super) fn start_registration(&mut self, account: &Account<'_>) -> Result<()> {
        unsafe {
            check(pj::pjsip_regc_create(
                self.endpt,
                self.token(),
                Some(on_registration),
                &mut self.registration,
            ))?;
            let server = format!(
                "sip:{}:{};transport={}",
                account.server,
                account.port,
                transport_parameter(account.transport)
            );
            check(pj::pjsip_regc_init(
                self.registration,
                &pjstr(&server),
                &pjstr(&self.identity),
                &pjstr(&self.identity),
                1,
                &pjstr(&self.contact),
                300,
            ))?;
            check(pj::pjsip_regc_set_transport(
                self.registration,
                &self.selector,
            ))?;
            if let Some(credential) = credential(account) {
                check(pj::pjsip_regc_set_credentials(
                    self.registration,
                    1,
                    &credential,
                ))?;
            }
            if let Some(proxy) = account.outbound_proxy {
                let route = route_set(self.pool, &route_uri(account, proxy)?)?;
                check(pj::pjsip_regc_set_route_set(self.registration, route))?;
            }
        }
        self.send_register()
    }

    /// Sends a (re-)REGISTER on the existing registration client.
    pub(super) fn send_register(&mut self) -> Result<()> {
        unsafe {
            let mut data = ptr::null_mut();
            check(pj::pjsip_regc_register(self.registration, 1, &mut data))?;
            check(pj::pjsip_regc_send(self.registration, data))
        }
    }

    /// Registers and waits for the outcome; for the one-shot `send` path.
    pub(super) fn register(
        &mut self,
        account: &Account<'_>,
        cancelled: &impl Fn() -> bool,
    ) -> Result<()> {
        self.start_registration(account)?;
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if cancelled() {
                return Err(Error::Cancelled);
            }
            self.poll()?;
            for event in self.take_events() {
                if let Event::Registered(code, reason) = event {
                    tracing::debug!(code, %reason, "SIP registration response");
                    match code {
                        200..300 => {
                            self.registered = true;
                            return Ok(());
                        }
                        _ => return Err(registration_error(code, reason)),
                    }
                }
            }
        }
        Err(Error::Timeout("SIP registration timed out".into()))
    }

    pub(super) fn invite(&mut self, request: &SendRequest<'_>, kind: Kind) -> Result<()> {
        let account = &request.account;
        let target = match request.destination.starts_with("sip:")
            || request.destination.starts_with("sips:")
        {
            true => request.destination.to_owned(),
            false => format!(
                "sip:{}@{}:{};transport={}",
                request.destination.replace('#', "%23"),
                account.server,
                account.port,
                transport_parameter(account.transport)
            ),
        };
        let target = route_uri(account, &target)?;
        unsafe {
            let mut dialog = ptr::null_mut();
            check(pj::pjsip_dlg_create_uac(
                pj::pjsip_ua_instance(),
                &pjstr(&self.identity),
                &pjstr(&self.contact),
                &pjstr(&target),
                &pjstr(&target),
                &mut dialog,
            ))?;
            pj::pjsip_dlg_inc_lock(dialog);
            let outcome = (|| {
                check(pj::pjsip_dlg_set_transport(dialog, &self.selector))?;
                if let Some(credential) = credential(account) {
                    check(pj::pjsip_auth_clt_set_credentials(
                        &mut (*dialog).auth_sess,
                        1,
                        &credential,
                    ))?;
                }
                if let Some(proxy) = account.outbound_proxy {
                    check(pj::pjsip_dlg_set_route_set(
                        dialog,
                        route_set(self.pool, &route_uri(account, proxy)?)?,
                    ))?;
                }
                let offer = {
                    let mut state = self.state.borrow_mut();
                    state.current = kind;
                    state.local.version += 1;
                    state.local.offer(kind)
                };
                let sdp = parse_sdp((*dialog).pool, &offer)?;
                check(pj::pjsip_inv_create_uac(dialog, sdp, 0, &mut self.inv))?;
                self.adopt_invite()?;
                let mut data = ptr::null_mut();
                check(pj::pjsip_inv_invite(self.inv, &mut data))?;
                check(pj::pjsip_inv_send_msg(self.inv, data))
            })();
            pj::pjsip_dlg_dec_lock(dialog);
            outcome
        }
    }

    /// Offers `kind` on the established dialog; returns the re-INVITE's CSeq.
    pub(super) fn reinvite(&mut self, kind: Kind) -> Result<i32> {
        let offer = {
            let mut state = self.state.borrow_mut();
            state.local.version += 1;
            state.local.offer(kind)
        };
        unsafe {
            let sdp = parse_sdp((*self.inv).pool_prov, &offer)?;
            let mut data = ptr::null_mut();
            check(pj::pjsip_inv_reinvite(
                self.inv,
                ptr::null(),
                sdp,
                &mut data,
            ))?;
            let header =
                pj::pjsip_msg_find_hdr((*data).msg, pj::pjsip_hdr_e_PJSIP_H_CSEQ, ptr::null())
                    .cast::<pj::pjsip_cseq_hdr>();
            let cseq = (*header).cseq;
            check(pj::pjsip_inv_send_msg(self.inv, data))?;
            Ok(cseq)
        }
    }

    pub(super) fn cancel_reinvite(&mut self, cseq: i32) -> Result<()> {
        unsafe {
            let transaction = (*self.inv).invite_tsx.as_ref();
            if transaction.is_none_or(|transaction| {
                transaction.role != pj::pjsip_role_e_PJSIP_ROLE_UAC
                    || transaction.cseq != cseq
                    || transaction.status_code >= 200
            }) {
                return Err(Error::Sip("No matching pending re-INVITE to cancel".into()));
            }
            let mut data = ptr::null_mut();
            check(pj::pjsip_inv_cancel_reinvite(self.inv, &mut data))?;
            if !data.is_null() {
                check(pj::pjsip_inv_send_msg(self.inv, data))?;
            }
        }
        Ok(())
    }

    /// Whether the invite session has ended (or never existed).
    pub(super) fn disconnected(&self) -> bool {
        self.inv.is_null()
            || unsafe { (*self.inv).state == pj::pjsip_inv_state_PJSIP_INV_STATE_DISCONNECTED }
    }

    /// Sends a final or provisional answer to the pending incoming INVITE.
    pub(super) fn answer(&mut self, code: i32) -> Result<()> {
        if self.inv.is_null() {
            return Err(Error::Sip("No incoming call to answer".into()));
        }
        unsafe {
            let mut response = ptr::null_mut();
            check(pj::pjsip_inv_answer(
                self.inv,
                code,
                ptr::null(),
                ptr::null(),
                &mut response,
            ))?;
            check(pj::pjsip_inv_send_msg(self.inv, response))
        }
    }

    /// Drives the endpoint for the one-shot `send` path.
    pub(super) fn poll(&self) -> Result<()> {
        self.endpoint.handle_events(Duration::from_millis(10))?;
        if let Some(tls) = &self.tls {
            tls.poll()?;
        }
        Ok(())
    }

    pub(super) fn release_invite(&mut self) {
        if self.inv.is_null() {
            return;
        }
        unsafe {
            // From here on no callback may reach this session's state, even
            // if PJSIP keeps the invite session alive for its transactions.
            if let Some(slot) = self.endpoint.module_id() {
                (*self.inv).mod_data[slot] = ptr::null_mut();
            }
            pj::pjsip_inv_terminate(self.inv, 487, 0);
            pj::pjsip_inv_dec_ref(self.inv);
        }
        self.inv = ptr::null_mut();
    }

    pub(super) fn end_call(&mut self) {
        unsafe {
            if !self.disconnected() {
                let mut data = ptr::null_mut();
                if pj::pjsip_inv_end_session(self.inv, 603, ptr::null(), &mut data) == 0
                    && !data.is_null()
                {
                    pj::pjsip_inv_send_msg(self.inv, data);
                }
            }
        }
    }

    pub(super) fn unregister(&mut self) {
        unsafe {
            if self.registered {
                let mut data = ptr::null_mut();
                if pj::pjsip_regc_unregister(self.registration, &mut data) == 0 {
                    pj::pjsip_regc_send(self.registration, data);
                }
            }
        }
    }

    pub(super) fn finish(&mut self) {
        self.end_call();
        self.unregister();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if self.poll().is_err() {
                break;
            }
        }
    }
}

impl Drop for Sip {
    fn drop(&mut self) {
        self.release_invite();
        unsafe {
            if !self.registration.is_null() {
                // Also silences the registration callback, which holds `token()`.
                pj::pjsip_regc_destroy2(self.registration, 1);
            }
            if !self.pool.is_null() {
                pj::pj_pool_release(self.pool);
            }
            // Undelivered events can hold transport references. Release them
            // now, while the endpoint this session keeps alive still exists;
            // the callbacks that could queue more are detached above.
            let events = std::mem::take(&mut self.state.borrow_mut().events);
            drop(events);
            // Transports reference endpoint pools. Shutdown and release the account's
            // TLS transport before releasing the shared endpoint owner.
            self.tls.take();
            self.flow.take();
            self.network.take();
        }
    }
}

pub(super) fn invite_callbacks() -> pj::pjsip_inv_callback {
    pj::pjsip_inv_callback {
        on_state_changed: Some(on_state),
        on_media_update: Some(on_media),
        on_rx_offer: Some(on_offer),
        on_tsx_state_changed: Some(on_transaction),
        ..Default::default()
    }
}

/// Recovers a strong handle from a pointer stored by [`Sip::token`].
///
/// Safety: `token` is null or was stored by a `Sip` that has not yet cleared
/// it. `Sip` clears the invite slot in `release_invite` and destroys its
/// registration client in `drop`, both before its state can be freed, and
/// everything happens on the endpoint's thread.
unsafe fn session(token: *mut std::ffi::c_void) -> Option<SharedCall> {
    let state = token.cast_const().cast::<RefCell<CallState>>();
    if state.is_null() {
        return None;
    }
    unsafe {
        Rc::increment_strong_count(state);
        Some(Rc::from_raw(state))
    }
}

/// The session an invite callback is about, from the invite's `mod_data`
/// slot. `None` once the session has let go of the invite: such late
/// callbacks are dropped instead of landing on whichever call ran last.
unsafe fn invite_session(inv: *mut pj::pjsip_inv_session) -> Option<SharedCall> {
    let slot = Endpoint::current()?.module_id()?;
    unsafe { session(inv.as_ref()?.mod_data[slot]) }
}

unsafe fn peer_hangup(event: *const pj::pjsip_event) -> Option<String> {
    unsafe {
        let event = event.as_ref()?;
        let data = match event.type_ {
            pj::pjsip_event_id_e_PJSIP_EVENT_RX_MSG => event.body.rx_msg.rdata,
            pj::pjsip_event_id_e_PJSIP_EVENT_TSX_STATE
                if event.body.tsx_state.type_ == pj::pjsip_event_id_e_PJSIP_EVENT_RX_MSG =>
            {
                event.body.tsx_state.src.rdata
            }
            _ => return None,
        };
        let message = data.as_ref()?.msg_info.msg.as_ref()?;
        if message.type_ != pj::pjsip_msg_type_e_PJSIP_REQUEST_MSG
            || message.line.req.method.id != pj::pjsip_method_e_PJSIP_BYE_METHOD
        {
            return None;
        }
        let mut reasons = Vec::new();
        let mut start = ptr::null();
        loop {
            let header = pj::pjsip_msg_find_hdr_by_name(message, &pjstr("Reason"), start)
                .cast::<pj::pjsip_hdr>();
            if header.is_null() {
                break;
            }
            let mut buffer = [0_u8; 4096];
            let length =
                pj::pjsip_hdr_print_on(header.cast(), buffer.as_mut_ptr().cast(), buffer.len());
            match length {
                0.. => reasons.push(
                    String::from_utf8_lossy(&buffer[..length as usize])
                        .chars()
                        .map(|ch| match ch.is_control() {
                            true => ' ',
                            false => ch,
                        })
                        .collect::<String>(),
                ),
                _ => reasons.push("Reason: [header exceeds diagnostic limit]".into()),
            }
            start = (*header).next.cast();
        }
        Some(match reasons.is_empty() {
            true => "BYE received without a Reason header".into(),
            false => reasons.join("; "),
        })
    }
}

unsafe extern "C" fn on_state(inv: *mut pj::pjsip_inv_session, event: *mut pj::pjsip_event) {
    unsafe {
        let Some(session) = invite_session(inv) else {
            return;
        };
        let event = match (*inv).state {
            pj::pjsip_inv_state_PJSIP_INV_STATE_EARLY => Event::Ringing,
            pj::pjsip_inv_state_PJSIP_INV_STATE_CONFIRMED => Event::Connected,
            pj::pjsip_inv_state_PJSIP_INV_STATE_DISCONNECTED => match peer_hangup(event) {
                Some(reason) => Event::PeerHangup(reason),
                None => Event::Disconnected((*inv).cause as i32, string((*inv).cause_text)),
            },
            _ => return,
        };
        session.borrow_mut().events.push_back(event);
    }
}

unsafe extern "C" fn on_media(inv: *mut pj::pjsip_inv_session, status: pj::pj_status_t) {
    let Some(session) = (unsafe { invite_session(inv) }) else {
        return;
    };
    let result: Result<String> = (|| unsafe {
        check(status)?;
        let mut remote = ptr::null();
        check(pj::pjmedia_sdp_neg_get_active_remote(
            (*inv).neg,
            &mut remote,
        ))?;
        print_sdp(remote)
    })();
    let mut state = session.borrow_mut();
    let event = match result {
        Ok(description) => {
            if let Ok(media) = sdp::remote(&description) {
                state.current = media.kind();
            }
            Event::Media(description)
        }
        Err(error) => Event::MediaError(format!("SDP negotiation failed: {error}")),
    };
    state.events.push_back(event);
}

unsafe extern "C" fn on_offer(
    inv: *mut pj::pjsip_inv_session,
    offer: *const pj::pjmedia_sdp_session,
) {
    let result = (|| unsafe {
        let session = invite_session(inv).ok_or_else(|| Error::Sip("No active call".into()))?;
        let description = print_sdp(offer)?;
        let answer = {
            let mut state = session.borrow_mut();
            state.local.version += 1;
            let audio =
                state.mode != Mode::T38 && (state.switch_allowed || state.current == Kind::Audio);
            let t38 =
                state.mode != Mode::G711 && (state.switch_allowed || state.current == Kind::T38);
            state.local.answer(&description, audio, t38)?
        };
        check(pj::pjsip_inv_set_sdp_answer(
            inv,
            parse_sdp((*inv).pool_prov, &answer)?,
        ))
    })();
    if let Err(error) = result {
        tracing::warn!(%error, "Rejecting incompatible re-INVITE");
    }
}

unsafe extern "C" fn on_transaction(
    inv: *mut pj::pjsip_inv_session,
    transaction: *mut pj::pjsip_transaction,
    _: *mut pj::pjsip_event,
) {
    unsafe {
        let Some(session) = invite_session(inv) else {
            return;
        };
        let transaction = &*transaction;
        if transaction.role != pj::pjsip_role_e_PJSIP_ROLE_UAC
            || transaction.method.id != pj::pjsip_method_e_PJSIP_INVITE_METHOD
        {
            return;
        }
        let event = match transaction.state {
            pj::pjsip_tsx_state_e_PJSIP_TSX_STATE_CALLING => Event::InviteStarted(transaction.cseq),
            pj::pjsip_tsx_state_e_PJSIP_TSX_STATE_COMPLETED
            | pj::pjsip_tsx_state_e_PJSIP_TSX_STATE_TERMINATED => {
                Event::InviteFinal(transaction.cseq, transaction.status_code)
            }
            _ => return,
        };
        session.borrow_mut().events.push_back(event);
    }
}

unsafe extern "C" fn on_registration(param: *mut pj::pjsip_regc_cbparam) {
    unsafe {
        let param = &*param;
        let Some(session) = session(param.token) else {
            return;
        };
        let code = match param.status {
            0 => param.code,
            _ => 0,
        };
        let mut flow = None;
        if (200..300).contains(&code) && !param.rdata.is_null() {
            let transport = (*param.rdata).tp_info.transport;
            if !transport.is_null() && pj::pjsip_transport_add_ref(transport) == 0 {
                let via = (*param.rdata).msg_info.via;
                let observed = if !via.is_null() && (*via).rport_param > 0 {
                    let host = string((*via).recvd_param);
                    host.parse::<std::net::Ipv4Addr>()
                        .ok()
                        .map(|_| (host, (*via).rport_param as u16))
                } else {
                    None
                };
                flow = Some(Event::Flow(
                    TransportRef(transport),
                    observed,
                    (*param.rdata).pkt_info.src_addr,
                ));
            }
        }
        let mut state = session.borrow_mut();
        state.events.extend(flow);
        state
            .events
            .push_back(Event::Registered(code, string(param.reason)));
    }
}
