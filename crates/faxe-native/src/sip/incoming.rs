//! Incoming calls, from the first INVITE to the application's admission
//! decision. PJSIP delivers INVITEs in a callback while the service worker
//! is inside the endpoint's event loop, so the state both sides touch lives
//! in [`Inbound`]: interior mutability, short borrows, nothing held across a
//! call into PJSIP.
use super::*;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

/// Media sockets and a call session prepared ahead of time, so an INVITE can
/// be answered from inside the receive callback without blocking work.
pub(super) struct IncomingSlot {
    pub(super) direct: bool,
    pub(super) admission_timeout: Duration,
    pub(super) sip: Sip,
    pub(super) sockets: Sockets,
    pub(super) config: ReceiveConfig,
}

/// A ringing call waiting for the application to accept or reject it.
pub(super) struct PendingAdmission {
    pub(super) call: ActiveCall,
    pub(super) deadline: Instant,
    valid: Arc<AtomicBool>,
}
impl PendingAdmission {
    /// The application's handle to this request is no longer answerable.
    pub(super) fn invalidate(&self) {
        self.valid.store(false, Ordering::Release);
    }

    /// Declines the call; the session is returned for a graceful teardown.
    pub(super) fn reject(mut self, code: i32) -> Sip {
        self.invalidate();
        self.call.sip.reject(code);
        self.call.sip
    }
}

impl Sip {
    /// Declines a still-pending incoming INVITE with a final response.
    pub(super) fn reject(&mut self, code: i32) {
        if !self.disconnected() {
            let _ = self.answer(code);
        }
    }
}

/// Incoming-call state shared by the service worker and the INVITE callback.
pub(super) struct Inbound {
    commands: Commands,
    /// Concurrent incoming calls allowed, ringing ones included.
    limit: usize,
    available: RefCell<VecDeque<IncomingSlot>>,
    admissions: RefCell<HashMap<Uuid, PendingAdmission>>,
    /// SIP Call-ID of every incoming call from INVITE until it is forgotten.
    call_ids: RefCell<HashMap<Uuid, String>>,
}

impl Inbound {
    pub(super) fn new(commands: Commands, limit: usize) -> Self {
        Self {
            commands,
            limit,
            available: RefCell::new(VecDeque::new()),
            admissions: RefCell::new(HashMap::new()),
            call_ids: RefCell::new(HashMap::new()),
        }
    }

    // Slots.

    pub(super) fn add_slot(&self, slot: IncomingSlot) {
        self.available.borrow_mut().push_back(slot);
    }

    pub(super) fn clear_slots(&self) {
        // Dropping a slot calls into PJSIP; release the borrow first.
        let slots = std::mem::take(&mut *self.available.borrow_mut());
        drop(slots);
    }

    /// Slots that would have to be added to serve `limit` concurrent calls.
    pub(super) fn missing_slots(&self) -> usize {
        self.limit
            .saturating_sub(self.occupied() + self.available.borrow().len())
    }

    /// Whether an INVITE arriving now could be answered.
    pub(super) fn slot_ready(&self) -> bool {
        self.available
            .borrow()
            .iter()
            .any(|slot| !slot.sockets.mapping_pending())
    }

    /// Advances STUN discovery of idle slots and advertises its results.
    pub(super) fn poll_slots(&self) {
        for slot in self.available.borrow().iter() {
            slot.sockets.poll_mappings();
            slot.sip
                .update_local(|local| slot.sockets.mapped_local(local));
        }
    }

    // Calls.

    /// Incoming calls in any stage, including ringing ones.
    pub(super) fn occupied(&self) -> usize {
        self.call_ids.borrow().len()
    }

    pub(super) fn forget(&self, id: Uuid) {
        self.call_ids.borrow_mut().remove(&id);
    }

    pub(super) fn forget_all(&self) {
        self.call_ids.borrow_mut().clear();
    }

    // Admissions.

    pub(super) fn take_admission(&self, id: Uuid) -> Option<PendingAdmission> {
        self.admissions.borrow_mut().remove(&id)
    }

    /// Removes and returns the admissions `select` picks. The caller then
    /// answers them with no borrow of this state outstanding.
    pub(super) fn take_admissions(
        &self,
        select: impl Fn(&PendingAdmission) -> bool,
    ) -> Vec<(Uuid, PendingAdmission)> {
        let mut admissions = self.admissions.borrow_mut();
        let ids: Vec<Uuid> = admissions
            .iter()
            .filter(|(_, admission)| select(admission))
            .map(|(&id, _)| id)
            .collect();
        ids.into_iter()
            .filter_map(|id| admissions.remove(&id).map(|admission| (id, admission)))
            .collect()
    }

    pub(super) fn any_admission(&self, select: impl Fn(&PendingAdmission) -> bool) -> bool {
        self.admissions.borrow().values().any(select)
    }

    /// The account of some ringing call, if there is one.
    pub(super) fn ringing_account(&self) -> Option<Uuid> {
        self.admissions
            .borrow()
            .values()
            .next()
            .map(|admission| admission.call.request.account.id)
    }

    /// Earliest instant at which a slot or admission needs attention.
    pub(super) fn next_deadline(&self) -> Option<Instant> {
        let slots = self.available.borrow();
        let admissions = self.admissions.borrow();
        slots
            .iter()
            .filter_map(|slot| slot.sockets.next_deadline())
            .chain(admissions.values().map(|admission| admission.deadline))
            .min()
    }
}

/// Handles a new INVITE inside PJSIP's receive callback. Returns whether the
/// request was consumed. `inbound` is `None` when no service is running.
pub(super) unsafe fn on_invite(
    inbound: Option<&Inbound>,
    data: *mut pj::pjsip_rx_data,
) -> pj::pj_bool_t {
    unsafe {
        let refuse = |code| {
            let _ = respond_stateless(data, code);
            1
        };
        let Some(inbound) = inbound else {
            return refuse(480);
        };
        let call_id = string((*(*data).msg_info.cid).id);
        if inbound.call_ids.borrow().values().any(|id| id == &call_id) {
            // A retransmission or loop of a call we already hold.
            return 0;
        }
        if inbound.occupied() >= inbound.limit {
            return refuse(486);
        }
        let Some(slot) = inbound.available.borrow_mut().pop_front() else {
            return refuse(480);
        };
        let target = request_uri(data);
        let user = target
            .split_once(':')
            .and_then(|(_, value)| value.split_once('@'))
            .map(|(user, _)| user);
        let refusal = if !slot.direct && user != Some(slot.config.account.username.as_str()) {
            Some(404)
        } else if slot.sockets.mapping_pending() {
            Some(480)
        } else {
            None
        };
        if let Some(code) = refusal {
            inbound.available.borrow_mut().push_front(slot);
            return refuse(code);
        }
        let admission_timeout = slot.admission_timeout;
        match ring(inbound, slot, data, target) {
            Ok((call, request, offer)) => {
                inbound.call_ids.borrow_mut().insert(request.id, call_id);
                inbound.admissions.borrow_mut().insert(
                    request.id,
                    PendingAdmission {
                        call,
                        deadline: Instant::now() + admission_timeout,
                        valid: request.pending.clone(),
                    },
                );
                offer(request);
                1
            }
            Err(error) => {
                tracing::warn!(%error, "Incoming fax rejected");
                refuse(488)
            }
        }
    }
}

/// Request URI, printed through PJSIP to avoid assumptions about URI layout.
unsafe fn request_uri(data: *mut pj::pjsip_rx_data) -> String {
    unsafe {
        let mut buffer = [0_u8; 2048];
        let uri = (*(*data).msg_info.msg).line.req.uri;
        let length = ((*(*uri).vptr).p_print.unwrap())(
            pj::pjsip_uri_context_e_PJSIP_URI_IN_REQ_URI,
            uri.cast(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        );
        if length > 0 {
            String::from_utf8_lossy(&buffer[..length as usize]).into_owned()
        } else {
            String::new()
        }
    }
}

/// The From header as shown to the user, stripped of control characters.
unsafe fn caller(data: *mut pj::pjsip_rx_data) -> String {
    unsafe {
        let mut buffer = [0_u8; 2048];
        let length = pj::pjsip_hdr_print_on(
            (*data).msg_info.from.cast(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        );
        if length > 0 {
            String::from_utf8_lossy(&buffer[..length as usize])
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .collect()
        } else {
            "Unknown caller".into()
        }
    }
}

/// Our SDP for the INVITE: an answer to its offer, or an offer of our own
/// when the caller sent none.
unsafe fn local_description(
    slot: &IncomingSlot,
    data: *mut pj::pjsip_rx_data,
) -> Result<*mut pj::pjmedia_sdp_session> {
    unsafe {
        let info = pj::pjsip_rdata_get_sdp_info(data);
        if !info.is_null() {
            check((*info).sdp_err)?;
        }
        let offer = if info.is_null() || (*info).sdp.is_null() {
            None
        } else {
            Some(print_sdp((*info).sdp)?)
        };
        let mode = slot.config.mode;
        let description = slot.sip.with_local(|local| match &offer {
            Some(offer) => local.answer(offer, mode != Mode::T38, mode != Mode::G711),
            None => Ok(local.offer(if mode == Mode::T38 {
                Kind::T38
            } else {
                Kind::Audio
            })),
        })?;
        parse_sdp(slot.sip.pool, &description)
    }
}

/// Creates the UAS dialog and invite session for `data` on the slot's session.
unsafe fn create_session(
    slot: &mut IncomingSlot,
    data: *mut pj::pjsip_rx_data,
    answer: *mut pj::pjmedia_sdp_session,
) -> Result<()> {
    unsafe {
        let mut options = 0;
        check(pj::pjsip_inv_verify_request(
            data,
            &mut options,
            answer,
            ptr::null_mut(),
            (*(*data).tp_info.transport).endpt,
            ptr::null_mut(),
        ))?;
        let mut dialog = ptr::null_mut();
        check(pj::pjsip_dlg_create_uas_and_inc_lock(
            pj::pjsip_ua_instance(),
            data,
            &pjstr(&slot.sip.contact),
            &mut dialog,
        ))?;
        let setup = (|| -> Result<()> {
            check(pj::pjsip_dlg_set_transport(dialog, &slot.sip.selector))?;
            if let Some(credential) = credential(&slot.config.account.borrowed()) {
                check(pj::pjsip_auth_clt_set_credentials(
                    &mut (*dialog).auth_sess,
                    1,
                    &credential,
                ))?;
            }
            check(pj::pjsip_inv_create_uas(
                dialog,
                data,
                answer,
                options,
                &mut slot.sip.inv,
            ))?;
            slot.sip.adopt_invite()
        })();
        pj::pjsip_dlg_dec_lock(dialog);
        setup
    }
}

/// Turns a slot into a ringing call (100 Trying sent) and the admission
/// request for the application to decide on.
unsafe fn ring(
    inbound: &Inbound,
    mut slot: IncomingSlot,
    data: *mut pj::pjsip_rx_data,
    target: String,
) -> Result<(ActiveCall, AdmissionRequest, AdmissionCallback)> {
    unsafe {
        let answer = local_description(&slot, data)?;
        create_session(&mut slot, data, answer)?;
        let id = Uuid::new_v4();
        let peer = std::ffi::CStr::from_ptr((*data).pkt_info.src_name.as_ptr()).to_string_lossy();
        let admission = AdmissionRequest {
            id,
            caller: caller(data),
            destination: target,
            peer: format!("{}:{}", peer, (*data).pkt_info.src_port),
            arrived: SystemTime::now(),
            pending: Arc::new(AtomicBool::new(true)),
            commands: inbound.commands.clone(),
        };
        let mut response = ptr::null_mut();
        let trying = check(pj::pjsip_inv_initial_answer(
            slot.sip.inv,
            data,
            100,
            ptr::null(),
            ptr::null(),
            &mut response,
        ))
        .and_then(|_| check(pj::pjsip_inv_send_msg(slot.sip.inv, response)));
        if let Err(error) = trying {
            slot.sip.push_event(Event::MediaError(error.to_string()));
        }
        let call = ActiveCall {
            sip: slot.sip,
            sockets: slot.sockets,
            request: ServiceSend {
                account: slot.config.account,
                destination: String::new(),
                file: PathBuf::new(),
                station_id: slot.config.station_id,
                mode: slot.config.mode,
            },
            pump: CallPump::new(true, slot.config.ecm),
            cancelled: Arc::new(AtomicBool::new(false)),
            reply: None,
            incoming: Some(id),
        };
        Ok((call, admission, slot.config.offer))
    }
}
