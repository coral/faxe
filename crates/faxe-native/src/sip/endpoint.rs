//! The PJSIP endpoint and the transports it owns. Everything here is confined
//! to the thread that created the endpoint.
use super::*;

thread_local! {
    /// The only ambient state in this crate, and only for C callbacks.
    ///
    /// PJSIP hands some callbacks nothing that leads back to Rust state: a
    /// module's `on_rx_request` receives just the message, and invite-session
    /// callbacks need our module id to find their `mod_data` slot. Those
    /// callbacks reach the endpoint of the thread they run on through this
    /// cell. Everything else receives its endpoint as an explicit argument.
    ///
    /// It is a `Weak`: the endpoint's lifetime is decided by its owners (the
    /// service worker, or the `Sip` of a one-shot send), never by this cell.
    static CURRENT: RefCell<std::rc::Weak<Endpoint>> = const { RefCell::new(std::rc::Weak::new()) };
}

pub(crate) struct Endpoint {
    pub(super) tls_owners: RefCell<Vec<Rc<std::pin::Pin<Box<crate::tls::Transport>>>>>,
    caching_pool: Box<pj::pj_caching_pool>,
    pub(crate) endpt: *mut pj::pjsip_endpoint,
    log_module: Box<pj::pjsip_module>,
    /// Receives out-of-dialog requests; its id also names our `mod_data` slot.
    module: Box<pj::pjsip_module>,
    /// Where new INVITEs go while a service worker runs. Weak, because the
    /// worker owns that state and it in turn owns sessions on this endpoint.
    inbound: RefCell<std::rc::Weak<Inbound>>,
    _logging: PjLogging,
    _thread: PhantomData<Rc<()>>,
}

impl Endpoint {
    /// The endpoint of this thread, created on first use. Only one can exist
    /// per process (`ENDPOINT_OWNER`), so a live one is always the right one.
    pub(super) fn acquire() -> Result<Rc<Self>> {
        if let Some(endpoint) = Self::current() {
            return Ok(endpoint);
        }
        unsafe {
            let logging = PjLogging::install();
            check(pj::pj_init())?;
            let mut caching_pool = Box::<pj::pj_caching_pool>::default();
            pj::pj_caching_pool_init(
                caching_pool.as_mut(),
                &raw const pj::pj_pool_factory_default_policy,
                0,
            );
            let mut endpoint = Self {
                tls_owners: RefCell::new(Vec::new()),
                caching_pool,
                endpt: ptr::null_mut(),
                log_module: logging::sip_module(),
                module: Box::new(pj::pjsip_module {
                    name: pjstr("faxe-incoming"),
                    id: -1,
                    priority: pj::pjsip_module_priority_PJSIP_MOD_PRIORITY_UA_PROXY_LAYER as i32
                        - 1,
                    on_rx_request: Some(on_request),
                    ..Default::default()
                }),
                inbound: RefCell::new(std::rc::Weak::new()),
                _logging: logging,
                _thread: PhantomData,
            };
            check(pj::pjlib_util_init())?;
            pj::pjsip_sip_cfg_var.tcp.keep_alive_interval = 15;
            pj::pjsip_sip_cfg_var.endpt.req_has_via_alias = 1;
            check(pj::pjsip_endpt_create(
                &mut endpoint.caching_pool.factory,
                c"faxe".as_ptr(),
                &mut endpoint.endpt,
            ))?;
            check(pj::pjsip_endpt_register_module(
                endpoint.endpt,
                endpoint.log_module.as_mut(),
            ))?;
            check(pj::pjsip_tsx_layer_init_module(endpoint.endpt))?;
            check(pj::pjsip_ua_init_module(endpoint.endpt, ptr::null()))?;
            check(pj::pjsip_inv_usage_init(
                endpoint.endpt,
                &session::invite_callbacks(),
            ))?;
            check(pj::pjsip_100rel_init_module(endpoint.endpt))?;
            check(pj::pjsip_endpt_register_module(
                endpoint.endpt,
                endpoint.module.as_mut(),
            ))?;
            let endpoint = Rc::new(endpoint);
            CURRENT.with(|slot| *slot.borrow_mut() = Rc::downgrade(&endpoint));
            Ok(endpoint)
        }
    }

    /// For C callbacks only; see [`CURRENT`].
    pub(super) fn current() -> Option<Rc<Self>> {
        CURRENT.with(|slot| slot.borrow().upgrade())
    }

    /// Index of this crate's slot in PJSIP `mod_data` arrays.
    pub(super) fn module_id(&self) -> Option<usize> {
        usize::try_from(self.module.id)
            .ok()
            .filter(|id| *id < pj::PJSIP_MAX_MODULE as usize)
    }

    pub(super) fn set_inbound(&self, inbound: &Rc<Inbound>) {
        *self.inbound.borrow_mut() = Rc::downgrade(inbound);
    }

    pub(super) fn inbound(&self) -> Option<Rc<Inbound>> {
        self.inbound.borrow().upgrade()
    }

    /// One pass over network I/O and timers, blocking for at most `timeout`.
    pub(super) fn handle_events(&self, timeout: Duration) -> Result<()> {
        let millis = timeout.as_millis().min(86_400_000);
        unsafe {
            check(pj::pjsip_endpt_handle_events(
                self.endpt,
                &pj::pj_time_val {
                    sec: (millis / 1000) as _,
                    msec: (millis % 1000) as _,
                },
            ))
        }
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        unsafe {
            for transport in self.tls_owners.get_mut().iter() {
                transport.close_io();
            }
            if !self.endpt.is_null() {
                pj::pjsip_endpt_destroy(self.endpt);
            }
            self.tls_owners.get_mut().clear();
            pj::pj_caching_pool_destroy(self.caching_pool.as_mut());
            pj::pj_shutdown();
        }
    }
}

/// A counted reference to a PJSIP transport.
pub(super) struct TransportRef(pub(super) *mut pj::pjsip_transport);
impl TransportRef {
    /// Whether PJSIP has closed the transport underneath this reference.
    pub(super) fn closed(&self) -> bool {
        unsafe { (*self.0).is_shutdown != 0 || (*self.0).is_destroying != 0 }
    }
}
impl Clone for TransportRef {
    fn clone(&self) -> Self {
        unsafe {
            pj::pjsip_transport_add_ref(self.0);
        }
        Self(self.0)
    }
}
impl Drop for TransportRef {
    fn drop(&mut self) {
        unsafe {
            pj::pjsip_transport_dec_ref(self.0);
        }
    }
}

/// The signaling socket of one account, shared by its registration and calls
/// and shut down when the last of them is gone.
pub(super) struct NetworkOwner {
    pub(super) selector: pj::pjsip_tpselector,
    pub(super) held: Option<TransportRef>,
    pub(super) _endpoint: Rc<Endpoint>,
}
impl Drop for NetworkOwner {
    fn drop(&mut self) {
        unsafe {
            if let Some(held) = &self.held {
                pj::pjsip_transport_shutdown2(held.0, 1);
            }
            if self.selector.type_ == pj::pjsip_tpselector_type_PJSIP_TPSELECTOR_LISTENER {
                let listener = self.selector.u.listener;
                if !listener.is_null()
                    && let Some(destroy) = (*listener).destroy
                {
                    destroy(listener);
                }
            }
        }
        self.held.take();
    }
}

/// Out-of-dialog requests: new INVITEs go to the service, OPTIONS probes are
/// answered here, and anything else is left to PJSIP.
unsafe extern "C" fn on_request(data: *mut pj::pjsip_rx_data) -> pj::pj_bool_t {
    unsafe {
        let method = (*(*data).msg_info.msg).line.req.method.id;
        if method == pj::pjsip_method_e_PJSIP_INVITE_METHOD && (*(*data).msg_info.to).tag.slen == 0
        {
            let inbound = Endpoint::current().and_then(|endpoint| endpoint.inbound());
            return incoming::on_invite(inbound.as_deref(), data);
        }
        if method != pj::pjsip_method_e_PJSIP_OPTIONS_METHOD {
            return 0;
        }
        match respond_stateless(data, 200) {
            Ok(()) => tracing::debug!("Answered SIP OPTIONS probe"),
            Err(error) => tracing::warn!(%error, "Could not answer SIP OPTIONS probe"),
        }
        1
    }
}

/// Answers a request without creating transaction or dialog state.
pub(super) unsafe fn respond_stateless(data: *mut pj::pjsip_rx_data, code: i32) -> Result<()> {
    unsafe {
        check(pj::pjsip_endpt_respond_stateless(
            (*(*data).tp_info.transport).endpt,
            data,
            code,
            ptr::null(),
            ptr::null(),
            ptr::null(),
        ))
    }
}
