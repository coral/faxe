//! The single owner of engine state, and its event loop.
use super::*;

pub(super) struct ActorChannels {
    pub(super) completion: channel::Sender<Internal>,
    pub(super) views: watch::Sender<Arc<EngineView>>,
    pub(super) events: broadcast::Sender<EngineEvent>,
    pub(super) effects: mpsc::UnboundedSender<EngineEffect>,
    pub(super) incoming: mpsc::Sender<IncomingFax>,
}

pub(crate) struct Actor {
    pub(super) store: Store,
    pub(super) directory: PathBuf,
    pub(super) documents: Documents,
    pub(super) credentials: Arc<dyn Credentials>,
    pub(super) backend: Option<Arc<dyn FaxBackend>>,
    pub(super) service: Option<faxe_native::SipService>,
    pub(super) native: channel::Receiver<faxe_native::ReceiveEvent>,
    pub(super) completion: channel::Sender<Internal>,
    pub(super) workers: Vec<thread::JoinHandle<()>>,
    pub(super) pool: BlockingPool,
    pub(super) configuring: bool,
    pub(super) settings_saving: bool,
    pub(super) settings_pending: Option<(Settings, Vec<oneshot::Sender<Result<()>>>)>,
    pub(super) working: usize,
    pub(super) active: HashMap<Uuid, (Job, Cancellation)>,
    pub(super) options: EngineOptions,
    pub(super) incoming: mpsc::Sender<IncomingFax>,
    pub(super) admissions: HashMap<Uuid, PendingIncoming>,
    pub(super) preparing: HashMap<Uuid, Cancellation>,
    pub(super) exports: VecDeque<Uuid>,
    pub(super) exporting: Option<Uuid>,
    pub(super) generation: u64,
    pub(super) stopping: bool,
    pub(super) clear_active: HashSet<Uuid>,
    /// SQLite's change counter for other connections, as last seen.
    pub(super) data_version: i64,
    pub(super) dirty: bool,
    pub(super) view: EngineView,
    pub(super) views: watch::Sender<Arc<EngineView>>,
    pub(super) events: broadcast::Sender<EngineEvent>,
    pub(super) effects: mpsc::UnboundedSender<EngineEffect>,
}
impl Actor {
    pub(super) fn open(
        directory: PathBuf,
        credentials: Arc<dyn Credentials>,
        backend: Option<Arc<dyn FaxBackend>>,
        options: EngineOptions,
        channels: ActorChannels,
    ) -> Result<Self> {
        let ActorChannels {
            completion,
            views,
            events,
            effects,
            incoming,
        } = channels;
        let store = Store::open(&directory).map_err(|error| match error {
            Error::InUse => Error::InUse,
            error => Error::Invalid(format!(
                "Opening fax database at {}: {error}",
                directory.display()
            )),
        })?;
        let mut documents = Documents::new(directory.join("spool")).map_err(|error| {
            Error::Invalid(format!(
                "Opening document spool at {}: {error}",
                directory.display()
            ))
        })?;
        if let Ok(dirs) = AppDirectories::resolve()
            && directory == dirs.data
        {
            documents = documents.with_cache(dirs.cache);
        }
        Self::sweep(&store, &directory, &documents);
        let service = backend.as_ref().and_then(|b| b.receive_service());
        let native = backend
            .as_ref()
            .and_then(|b| b.take_receive_events())
            .unwrap_or_else(channel::never);
        let view = EngineView {
            profiles: Arc::new(store.profiles()?),
            destinations: Arc::new(store.destinations()?),
            jobs: Arc::new(store.jobs()?),
            inbox: Arc::new(store.received_faxes()?),
            receive_settings: store.receive_settings()?,
            sending_available: backend.is_some(),
            lifecycle: Lifecycle::Running,
            ..Default::default()
        };
        let exports = view
            .inbox
            .iter()
            .filter(|fax| {
                !fax.outcome.is_active()
                    && matches!(
                        fax.export,
                        // A failed export waits for the user to retry it,
                        // rather than failing again at every launch.
                        ExportStatus::Pending | ExportStatus::Publishing { error: None, .. }
                    )
            })
            .map(|fax| fax.id)
            .collect();
        let pool = BlockingPool::new(completion.clone())?;
        Ok(Self {
            store,
            directory,
            documents,
            credentials,
            backend,
            service,
            native,
            pool,
            configuring: false,
            settings_saving: false,
            settings_pending: None,
            completion,
            workers: vec![],
            working: 0,
            active: HashMap::new(),
            options,
            incoming,
            admissions: HashMap::new(),
            preparing: HashMap::new(),
            exports,
            exporting: None,
            generation: 0,
            stopping: false,
            clear_active: HashSet::new(),
            data_version: 0,
            dirty: true,
            view,
            views,
            events,
            effects,
        })
    }
    /// Reclaims disk space nothing refers to any more. Best effort: a failure
    /// here must never stop the engine from starting.
    pub(super) fn sweep(store: &Store, directory: &std::path::Path, documents: &Documents) {
        const WEEK: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);
        match store.referenced_documents() {
            Ok(referenced) => documents.sweep(&referenced, WEEK),
            Err(error) => tracing::warn!(%error, "Skipping prepared document cleanup"),
        }
        let (Ok(known), Ok(entries)) = (
            store.received_ids(),
            std::fs::read_dir(directory.join("inbox")),
        ) else {
            return;
        };
        for entry in entries.flatten() {
            // Spools without a record are left by a deletion that was interrupted.
            if entry
                .file_name()
                .to_string_lossy()
                .parse::<Uuid>()
                .is_ok_and(|id| !known.contains(&id))
                && let Err(error) = std::fs::remove_dir_all(entry.path())
            {
                tracing::warn!(%error, "Could not remove an orphaned reception spool");
            }
        }
    }
    pub(super) fn run(
        &mut self,
        mut requests: channel::Receiver<Request>,
        completed: channel::Receiver<Internal>,
        mut stop: channel::Receiver<()>,
    ) -> Result<()> {
        if let Err(error) = self.refresh_receiver() {
            self.error(error);
        }
        self.publish();
        loop {
            if !self.stopping {
                while self.active.len() < self.options.limits.outgoing {
                    let before = self.active.len();
                    if let Err(error) = self.start_send() {
                        self.error(error);
                        break;
                    }
                    if self.active.len() == before {
                        break;
                    }
                }
                if let Err(error) = self.start_export() {
                    self.error(error);
                }
            }
            self.publish();
            if self.stopping && self.working == 0 {
                for event in self.native.try_iter().collect::<Vec<_>>() {
                    if let Err(error) = self.received(event) {
                        self.error(error);
                    }
                }
                break;
            }
            channel::select! {
                recv(stop) -> _ => {
                    self.stop();
                    stop = channel::never();
                    requests = channel::never();
                }
                recv(requests) -> request => match request {
                    Ok(request) => request(self),
                    Err(_) => {
                        self.stop();
                        requests = channel::never();
                    }
                },
                recv(completed) -> message => match message {
                    Ok(Internal::Finished(request)) => {
                        self.working -= 1;
                        request(self);
                    }
                    Ok(Internal::Message(request)) => request(self),
                    Err(_) => (),
                },
                recv(self.native) -> event => match event {
                    Ok(event) => {
                        if let Err(error) = self.received(event) {
                            self.error(error);
                        }
                    }
                    Err(_) => {
                        self.native = channel::never();
                        if !self.stopping {
                            self.error(Error::WorkerStopped);
                        }
                    }
                },
                // Other processes (the CLI) leave their requests in the database.
                default(crate::client::POLL_INTERVAL) => (),
            }
            if !self.stopping {
                self.serve_clients();
            }
            let mut i = 0;
            while i < self.workers.len() {
                if self.workers[i].is_finished() {
                    let _ = self.workers.swap_remove(i).join();
                } else {
                    i += 1;
                }
            }
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        self.view.lifecycle = Lifecycle::Stopped;
        self.dirty = true;
        self.publish();
        Ok(())
    }
    /// Short blocking work (keychain, settings, previews) shares two threads.
    pub(super) fn spawn_pooled(
        &mut self,
        work: impl FnOnce() -> Request + Send + 'static,
    ) -> Result<()> {
        self.pool
            .sender
            .as_ref()
            .ok_or(Error::WorkerStopped)?
            .try_send(Box::new(work))
            .map_err(|_| Error::Busy("Background work queue is full"))?;
        self.working += 1;
        Ok(())
    }
    /// Long work (a call, a document, an export) gets its own named thread.
    pub(super) fn spawn(
        &mut self,
        name: &str,
        work: impl FnOnce() -> Request + Send + 'static,
    ) -> Result<()> {
        let send = self.completion.clone();
        let worker = thread::Builder::new().name(name.into()).spawn(move || {
            let completed = complete(work);
            let _ = send.send(Internal::Finished(completed));
        })?;
        self.workers.push(worker);
        self.working += 1;
        Ok(())
    }
    pub(super) fn serve_clients(&mut self) {
        let pending = match self.store.data_version() {
            Ok(version) if version == self.data_version => return,
            Ok(version) => {
                self.data_version = version;
                self.store.pending_requests()
            }
            Err(error) => Err(error),
        };
        let pending = match pending {
            Ok(pending) => pending,
            Err(error) => {
                tracing::warn!(%error, "Could not read client requests");
                return;
            }
        };
        for request in pending {
            let response = crate::client::respond(self, &request.command);
            if let Err(error) = self.store.answer_request(request.id, &response) {
                tracing::warn!(%error, "Could not answer a client request");
            }
        }
    }
    pub(super) fn stop(&mut self) {
        if self.stopping {
            return;
        }
        self.stopping = true;
        self.generation += 1;
        self.view.lifecycle = Lifecycle::Stopping;
        self.dirty = true;
        for (_, cancellation) in self.active.values() {
            cancellation.cancel();
        }
        for cancellation in self.preparing.values() {
            cancellation.cancel();
        }
        for (_, pending) in self.admissions.drain() {
            let _ = pending.request.reject();
        }
        if let Some(service) = self.service.take()
            && let Err(error) = self.spawn("faxe-stop", move || {
                service.shutdown();
                Box::new(|_| {})
            })
        {
            self.error(error);
        }
    }
    pub(super) fn publish(&mut self) {
        if self.dirty {
            self.view.revision += 1;
            self.views.send_replace(Arc::new(self.view.clone()));
            self.dirty = false;
        }
    }
    pub(super) fn emit(&mut self, event: EngineEvent) {
        let _ = self.events.send(event);
        self.dirty = true;
    }
    pub(super) fn error(&mut self, error: Error) {
        let message = error.to_string();
        self.view.error = Some(message.clone());
        let _ = self.effects.send(EngineEffect::Error(message.clone()));
        self.emit(EngineEvent::Error(message));
    }
    pub(crate) fn snapshot(&self) -> Snapshot {
        Snapshot {
            profiles: (*self.view.profiles).clone(),
            destinations: (*self.view.destinations).clone(),
            jobs: (*self.view.jobs).clone(),
            sending_available: self.view.sending_available,
            receive_settings: self.view.receive_settings.clone(),
            receiver_status: self.view.receiver_status.clone(),
            inbox: (*self.view.inbox).clone(),
        }
    }
    pub(super) fn job_changed(&mut self, job: Job) {
        if self.view.jobs.iter().any(|old| old == &job) {
            return;
        }
        upsert(Arc::make_mut(&mut self.view.jobs), job.clone(), |j| j.id);
        self.emit(EngineEvent::JobChanged(Arc::new(job)));
    }
    pub(super) fn received_changed(&mut self, fax: ReceivedFax) {
        if self.view.inbox.iter().any(|old| old == &fax) {
            return;
        }
        if let ExportStatus::Published { path } = &fax.export
            && self.view.inbox.iter().any(|old| {
                old.id == fax.id && !matches!(old.export, ExportStatus::Published { .. })
            })
        {
            let _ = self.effects.send(EngineEffect::ReceivedPdfReady {
                id: fax.id,
                path: path.clone(),
            });
        }
        let terminal = |fax: &ReceivedFax| {
            matches!(
                fax.export,
                ExportStatus::Published { .. }
                    | ExportStatus::Failed { .. }
                    | ExportStatus::NoContent
            )
        };
        if fax.options.notifications
            && terminal(&fax)
            && self
                .view
                .inbox
                .iter()
                .any(|old| old.id == fax.id && !terminal(old))
        {
            let _ = self.effects.send(EngineEffect::ReceptionFinished {
                id: fax.id,
                caller: fax.caller.clone(),
                pages: fax.recovered_pages,
            });
        }
        upsert(Arc::make_mut(&mut self.view.inbox), fax.clone(), |f| f.id);
        self.emit(EngineEvent::ReceivedFaxChanged(Arc::new(fax)));
    }
}
pub(super) fn upsert<T>(items: &mut Vec<T>, value: T, id: impl Fn(&T) -> Uuid) {
    if let Some(item) = items.iter_mut().find(|item| id(item) == id(&value)) {
        *item = value;
    } else {
        items.insert(0, value);
    }
}
pub(super) fn native_error(error: faxe_native::Error) -> Error {
    error.into()
}
