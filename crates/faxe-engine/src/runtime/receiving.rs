//! The receiver: configuration, call admission and reception records.
use super::*;

pub(super) struct PendingIncoming {
    pub(super) request: faxe_native::AdmissionRequest,
    pub(super) profile_id: Option<Uuid>,
    pub(super) profile_name: String,
    pub(super) options: ReceiveSettings,
}

impl Actor {
    pub(crate) fn configure_receiver(&mut self, mut settings: ReceiveSettings) -> Result<()> {
        let previous = &self.view.receive_settings;
        if settings.folder.is_none() {
            settings.folder = previous.folder.clone();
        }
        settings.validate(&self.view.profiles)?;
        if (settings.profile.is_some() || settings.listener.is_some())
            && (settings.profile != previous.profile
                || settings.listener != previous.listener
                || settings.folder != previous.folder)
            && settings.folder.as_ref().is_none_or(|f| !f.is_dir())
        {
            return Err(Error::Invalid("Receive folder is unavailable".into()));
        }
        self.store.save_receive_settings(&settings)?;
        self.view.receive_settings = settings;
        self.dirty = true;
        self.refresh_receiver()
    }
    pub(crate) fn reconnect_receiver(&mut self) -> Result<()> {
        self.refresh_receiver()?;
        if let Some(service) = &self.service {
            service.reconnect().map_err(native_error)?;
        }
        Ok(())
    }
    pub(crate) fn cancel_reception(&mut self, id: Uuid) -> Result<()> {
        if !self.store.received_fax(id)?.outcome.is_active() {
            return Err(Error::Conflict("Reception is no longer active".into()));
        }
        self.service
            .as_ref()
            .ok_or(Error::WorkerStopped)?
            .cancel_incoming(id)
            .map_err(native_error)
    }
    pub(super) fn refresh_receiver(&mut self) -> Result<()> {
        self.generation += 1;
        let generation = self.generation;
        let Some(service) = self.service.clone() else {
            return Ok(());
        };
        let settings = self.view.receive_settings.clone();
        if let Some(listener) = &settings.listener {
            let profile = SipProfile {
                id: Uuid::nil(),
                name: "Direct listener".into(),
                server: listener.bind.ip().to_string(),
                port: listener.bind.port().max(1),
                transport: match listener.transport {
                    SignalingTransport::Udp => SipTransport::Udp,
                    SignalingTransport::Tcp => SipTransport::Tcp,
                    SignalingTransport::Tls => SipTransport::Tls,
                },
                username: "faxe".into(),
                auth_username: None,
                register: false,
                outbound_proxy: None,
                station_id: "FAXE".into(),
                sending_mode: settings.mode,
                automatic_nat: false,
                stun_server: None,
                audio_playout_delay_ms: 200,
            };
            return self.install_receiver(service, profile, settings, None);
        }
        let Some(id) = settings.profile else {
            return service.configure(None).map_err(native_error);
        };
        settings.validate(&self.view.profiles)?;
        if self.configuring {
            return Ok(());
        }
        let profile = self.store.profile(id)?;
        let credentials = self.credentials.clone();
        self.configuring = true;
        let result = self.spawn_pooled(move || {
            let password = guarded(|| credentials.password(id));
            Box::new(move |a| {
                a.configuring = false;
                if a.stopping {
                    return;
                }
                if a.generation != generation {
                    if let Err(error) = a.refresh_receiver() {
                        a.error(error);
                    }
                    return;
                }
                let result = password
                    .and_then(|password| a.install_receiver(service, profile, settings, password));
                if let Err(error) = result {
                    a.view.receiver_status = ReceiverStatus {
                        profile: Some(id),
                        state: ReceiverState::Error {
                            reason: error.to_string(),
                        },
                    };
                    a.error(error);
                }
            })
        });
        if result.is_err() {
            self.configuring = false;
        }
        result
    }
    pub(super) fn install_receiver(
        &mut self,
        service: faxe_native::SipService,
        profile: SipProfile,
        settings: ReceiveSettings,
        password: Option<Password>,
    ) -> Result<()> {
        let completion = self.completion.clone();
        let profile_name = profile.name.clone();
        let profile_id = settings.profile;
        let options = settings.clone();
        let config = faxe_native::ReceiveConfig {
            account: crate::sender::account(&profile, password.as_ref().map(Password::expose)),
            station_id: profile.station_id,
            mode: crate::sender::mode(settings.mode),
            ecm: settings.ecm,
            offer: Arc::new(move |request| {
                let pending = PendingIncoming {
                    request,
                    profile_id,
                    profile_name: profile_name.clone(),
                    options: options.clone(),
                };
                let _ = completion.send(Internal::Message(Box::new(move |a| {
                    a.offer_incoming(pending)
                })));
            }),
        };
        if let Some(listener) = settings.listener {
            service
                .configure_listener(config, listener)
                .map_err(native_error)
        } else {
            service.configure(Some(config)).map_err(native_error)
        }
    }
    pub(super) fn offer_incoming(&mut self, pending: PendingIncoming) {
        self.admissions.retain(|_, p| p.request.is_pending());
        if self.stopping || !pending.request.is_pending() {
            let _ = pending.request.reject();
            return;
        }
        let id = pending.request.id;
        let manual = pending.options.manual;
        let offer = IncomingFax {
            id,
            caller: pending.request.caller.clone(),
            destination: pending.request.destination.clone(),
            peer: pending.request.peer.clone(),
            arrived_at: pending.request.arrived.into(),
        };
        self.admissions.insert(id, pending);
        if manual {
            if self.incoming.try_send(offer).is_err() {
                let _ = self.reject_incoming(id);
            }
        } else if let Err(error) = self.accept_incoming(id) {
            self.error(error);
        }
    }
    pub(super) fn reject_incoming(&mut self, id: Uuid) -> Result<()> {
        let pending = self
            .admissions
            .remove(&id)
            .ok_or_else(|| Error::NotFound(id.to_string()))?;
        if !pending.request.is_pending() {
            return Err(Error::Conflict("Incoming offer expired".into()));
        }
        pending.request.reject().map_err(native_error)
    }
    pub(super) fn accept_incoming(&mut self, id: Uuid) -> Result<ReceivedFax> {
        let pending = self
            .admissions
            .remove(&id)
            .ok_or_else(|| Error::NotFound(id.to_string()))?;
        if !pending.request.is_pending() {
            return Err(Error::Conflict("Incoming offer expired".into()));
        }
        let request = pending.request;
        let result = self.reserve_incoming(
            IncomingFax {
                id,
                caller: request.caller.clone(),
                arrived_at: request.arrived.into(),
                destination: request.destination.clone(),
                peer: request.peer.clone(),
            },
            pending.profile_id,
            pending.profile_name,
            pending.options,
        );
        match result {
            Ok(path) => {
                if request.respond(Ok(path)).is_err() {
                    let mut fax = self.store.received_fax(id)?;
                    fax.outcome = ReceptionOutcome::Interrupted;
                    fax.result = Some(ReceptionResult::Interrupted);
                    fax.finished_at = Some(chrono::Utc::now());
                    self.store.save_received(&fax)?;
                    self.received_changed(fax);
                    self.retry_export(id)?;
                }
                self.store.received_fax(id)
            }
            Err(error) => {
                let _ = request.respond(Err(faxe_native::Error::Invalid(error.to_string())));
                Err(error)
            }
        }
    }
    pub(super) fn reserve_incoming(
        &mut self,
        incoming: IncomingFax,
        profile_id: Option<Uuid>,
        profile_name: String,
        options: ReceiveSettings,
    ) -> Result<PathBuf> {
        if self.stopping {
            return Err(Error::WorkerStopped);
        }
        let IncomingFax {
            id,
            caller,
            arrived_at,
            destination,
            peer,
        } = incoming;
        let spool = self.directory.join("inbox").join(id.to_string());
        std::fs::create_dir_all(&spool)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&spool, std::fs::Permissions::from_mode(0o700))?;
        }
        let fax = ReceivedFax {
            id,
            profile_id,
            profile_name,
            caller,
            destination,
            peer,
            tiff_path: Some(spool.join("fax.tiff")),
            arrived_at,
            filename_stem: arrived_at
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d_%H-%M-%S")
                .to_string(),
            finished_at: None,
            options,
            confirmed_pages: 0,
            recovered_pages: 0,
            transport: None,
            outcome: ReceptionOutcome::Receiving,
            result: None,
            export: ExportStatus::Pending,
            partial_page_preservation_available: true,
            recovery: None,
        };
        self.store.save_received(&fax)?;
        self.received_changed(fax);
        Ok(spool.join("fax.tiff"))
    }
    pub(super) fn received(&mut self, event: faxe_native::ReceiveEvent) -> Result<()> {
        use faxe_native::ReceiveEvent;
        match event {
            ReceiveEvent::Status { profile, state } => {
                self.receiver_status_changed(profile, state);
                Ok(())
            }
            ReceiveEvent::Progress { id, event } => self.reception_progressed(id, event),
            ReceiveEvent::Finished {
                id,
                outcome,
                transport,
                recovery,
            } => self.reception_finished(id, outcome, transport, recovery),
        }
    }

    fn receiver_status_changed(&mut self, profile: Option<Uuid>, state: faxe_native::ReceiveState) {
        use faxe_native::ReceiveState;
        let status = ReceiverStatus {
            profile,
            state: match state {
                ReceiveState::Off => ReceiverState::Off,
                ReceiveState::Registering => ReceiverState::Registering,
                ReceiveState::Ready => ReceiverState::Ready,
                ReceiveState::Receiving => ReceiverState::Receiving,
                ReceiveState::Error(reason) => ReceiverState::Error { reason },
            },
        };
        if self.view.receiver_status != status {
            self.view.receiver_status = status.clone();
            self.emit(EngineEvent::ReceiverStatus(status));
        }
    }

    fn reception_progressed(&mut self, id: Uuid, event: faxe_native::FaxEvent) -> Result<()> {
        use faxe_native::FaxEvent;
        let mut fax = self.store.received_fax(id)?;
        match event {
            FaxEvent::PageAcknowledged(stats) => {
                fax.confirmed_pages = fax.confirmed_pages.max(stats.received_pages)
            }
            FaxEvent::Stage(FaxStage::SendingT38) => fax.transport = Some(FaxMode::T38),
            FaxEvent::Stage(FaxStage::SendingG711) => fax.transport = Some(FaxMode::G711),
            _ => return Ok(()),
        }
        self.store.save_received(&fax)?;
        self.received_changed(fax);
        Ok(())
    }

    fn reception_finished(
        &mut self,
        id: Uuid,
        outcome: faxe_native::Result<faxe_native::TransferStats>,
        transport: Option<faxe_native::Mode>,
        recovery: Option<ReceiveReport>,
    ) -> Result<()> {
        let mut fax = self.store.received_fax(id)?;
        fax.finished_at = Some(chrono::Utc::now());
        fax.transport = transport.map(|mode| match mode {
            faxe_native::Mode::T38 => FaxMode::T38,
            faxe_native::Mode::G711 => FaxMode::G711,
            faxe_native::Mode::Auto => FaxMode::Auto,
        });
        // A call cancelled by our own shutdown was interrupted, not refused.
        let interrupted = self.stopping && matches!(outcome, Err(faxe_native::Error::Cancelled));
        fax.result = Some(match &outcome {
            Ok(_) => ReceptionResult::Succeeded,
            Err(_) if interrupted => ReceptionResult::Interrupted,
            Err(error) => ReceptionResult::Failed {
                reason: error.to_string(),
                t30_code: match error {
                    faxe_native::Error::Fax(failure) => Some(failure.code),
                    _ => None,
                },
            },
        });
        fax.outcome = match outcome {
            Ok(stats) => {
                fax.confirmed_pages = stats.received_pages;
                if stats.received_pages > 0 {
                    ReceptionOutcome::Received
                } else {
                    ReceptionOutcome::Failed {
                        reason: "Call completed without a received page".into(),
                    }
                }
            }
            Err(_) if interrupted => ReceptionOutcome::Interrupted,
            Err(error) => {
                if let faxe_native::Error::Fax(failure) = &error {
                    fax.confirmed_pages = fax.confirmed_pages.max(failure.stats.received_pages);
                }
                ReceptionOutcome::Failed {
                    reason: error.to_string(),
                }
            }
        };
        if let Some(report) = &recovery {
            fax.confirmed_pages = report.confirmed_complete_pages;
            if let Some(reason) = report.incomplete_reason()
                && fax.outcome.is_complete()
            {
                fax.outcome = ReceptionOutcome::Failed { reason };
            }
            if matches!(fax.result, Some(ReceptionResult::Succeeded)) {
                fax.result = Some(match report.completion {
                    ReceiveCompletion::Completed { code: 0 } => ReceptionResult::Succeeded,
                    ReceiveCompletion::Completed { code } => ReceptionResult::Failed {
                        reason: format!("T.30 failed with code {code}"),
                        t30_code: Some(code),
                    },
                    ReceiveCompletion::Interrupted { .. } => ReceptionResult::Interrupted,
                });
            }
        }
        fax.recovery = recovery;
        self.store.save_received(&fax)?;
        self.received_changed(fax);
        self.retry_export(id)
    }
}
