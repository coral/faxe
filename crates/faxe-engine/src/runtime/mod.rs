//! Application state and persistence have one owner. Handles only exchange values.
use crate::*;
use crossbeam_channel as channel;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

mod actor;
mod catalog;
mod exporting;
mod pool;
mod receiving;
mod sending;

pub(crate) use actor::Actor;
use actor::{ActorChannels, native_error, upsert};
use pool::{BlockingPool, complete, guarded};
use receiving::PendingIncoming;

type Request = Box<dyn FnOnce(&mut Actor) + Send>;
enum Internal {
    Finished(Request),
    Message(Request),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifecycle {
    Starting,
    Running,
    Stopping,
    Stopped,
}

/// A cached read model. Unchanged collections are shared across revisions.
#[derive(Debug, Clone)]
pub struct EngineView {
    pub revision: u64,
    pub lifecycle: Lifecycle,
    pub profiles: Arc<Vec<SipProfile>>,
    pub destinations: Arc<Vec<Destination>>,
    pub jobs: Arc<Vec<Job>>,
    pub sending_available: bool,
    pub receive_settings: ReceiveSettings,
    pub receiver_status: ReceiverStatus,
    pub inbox: Arc<Vec<ReceivedFax>>,
    pub error: Option<String>,
}
impl Default for EngineView {
    fn default() -> Self {
        Self {
            revision: 0,
            lifecycle: Lifecycle::Starting,
            profiles: Default::default(),
            destinations: Default::default(),
            jobs: Default::default(),
            sending_available: false,
            receive_settings: Default::default(),
            receiver_status: Default::default(),
            inbox: Default::default(),
            error: None,
        }
    }
}
#[derive(Debug, Clone)]
pub enum EngineEffect {
    Error(String),
    ReceptionFinished {
        id: Uuid,
        caller: String,
        pages: u32,
    },
    ReceivedPdfReady {
        id: Uuid,
        path: PathBuf,
    },
}
pub struct Preview {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// Owns the worker lifetime. Client handles never own or join workers.
pub struct EngineRuntime {
    handle: EngineHandle,
    stop: channel::Sender<()>,
    worker: Option<thread::JoinHandle<Result<()>>>,
    effects: Option<mpsc::UnboundedReceiver<EngineEffect>>,
    incoming: Option<mpsc::Receiver<IncomingFax>>,
}
#[derive(Clone)]
pub struct EngineHandle {
    requests: channel::Sender<Request>,
    view: watch::Receiver<Arc<EngineView>>,
    events: Arc<broadcast::Receiver<EngineEvent>>,
    documents: Documents,
    stopped: Arc<AtomicBool>,
    document_slots: Arc<tokio::sync::Semaphore>,
}
impl EngineRuntime {
    /// Blocking startup; call from a blocking worker, never the window thread.
    pub fn open(
        directory: PathBuf,
        credentials: Arc<dyn Credentials>,
        backend: Option<Arc<dyn FaxBackend>>,
    ) -> Result<Self> {
        Self::open_with_options(directory, credentials, backend, EngineOptions::default())
    }
    pub fn open_with_options(
        directory: PathBuf,
        credentials: Arc<dyn Credentials>,
        backend: Option<Arc<dyn FaxBackend>>,
        options: EngineOptions,
    ) -> Result<Self> {
        options.validate()?;
        let document_slots = Arc::new(tokio::sync::Semaphore::new(options.document_workers));
        let (incoming, incoming_receiver) = mpsc::channel(options.limits.incoming);
        let (requests, inbox) = channel::bounded::<Request>(64);
        let (completion, completed) = channel::unbounded::<Internal>();
        let (stop, stopping) = channel::bounded(1);
        let (views, view) = watch::channel(Arc::new(EngineView::default()));
        let (events, event_receiver) = broadcast::channel(128);
        let (effects, effect_receiver) = mpsc::unbounded_channel();
        let (ready, opened) = channel::bounded(1);
        let stopped = Arc::new(AtomicBool::new(false));
        let worker_events = events.clone();
        let worker_stopped = stopped.clone();
        let worker = thread::Builder::new()
            .name("faxe-engine".into())
            .spawn(move || {
                let start = Actor::open(
                    directory,
                    credentials,
                    backend,
                    options,
                    ActorChannels {
                        completion,
                        views,
                        events: worker_events,
                        effects,
                        incoming,
                    },
                );
                match start {
                    Ok(mut actor) => {
                        actor.publish();
                        let _ = ready.send(Ok(actor.documents.clone()));
                        let result = actor.run(inbox, completed, stopping);
                        worker_stopped.store(true, Ordering::Release);
                        result
                    }
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        worker_stopped.store(true, Ordering::Release);
                        Ok(())
                    }
                }
            })?;
        match opened.recv() {
            Ok(Ok(documents)) => Ok(Self {
                handle: EngineHandle {
                    requests,
                    view,
                    events: Arc::new(event_receiver),
                    documents,
                    stopped,
                    document_slots,
                },
                stop,
                worker: Some(worker),
                effects: Some(effect_receiver),
                incoming: Some(incoming_receiver),
            }),
            result => {
                let _ = stop.try_send(());
                let _ = worker.join();
                Err(match result {
                    Ok(Err(error)) => error,
                    _ => Error::WorkerStopped,
                })
            }
        }
    }
    pub fn handle(&self) -> EngineHandle {
        self.handle.clone()
    }
    pub fn take_effects(&mut self) -> Option<mpsc::UnboundedReceiver<EngineEffect>> {
        self.effects.take()
    }
    pub fn take_incoming(&mut self) -> Option<mpsc::Receiver<IncomingFax>> {
        self.incoming.take()
    }
    pub fn request_shutdown(&self) {
        self.handle.document_slots.close();
        self.handle.stopped.store(true, Ordering::Release);
        let _ = self.stop.try_send(());
    }
    pub fn shutdown_blocking(&mut self) -> Result<()> {
        self.request_shutdown();
        match self.worker.take() {
            Some(worker) => worker.join().map_err(|_| Error::WorkerStopped)?,
            None => Ok(()),
        }
    }
    pub async fn shutdown(mut self) -> Result<()> {
        self.request_shutdown();
        tokio::task::spawn_blocking(move || self.shutdown_blocking())
            .await
            .map_err(|_| Error::WorkerStopped)?
    }
}
impl Drop for EngineRuntime {
    fn drop(&mut self) {
        self.request_shutdown();
    }
}
impl EngineHandle {
    pub async fn job(&self, id: Uuid) -> Result<Job> {
        self.request(move |a| a.store.job(id)).await
    }
    pub async fn reception(&self, id: Uuid) -> Result<ReceivedFax> {
        self.request(move |a| a.store.received_fax(id)).await
    }
    pub async fn accept_incoming(&self, id: Uuid) -> Result<ReceivedFax> {
        self.request(move |a| a.accept_incoming(id)).await
    }
    pub async fn reject_incoming(&self, id: Uuid) -> Result<()> {
        self.request(move |a| a.reject_incoming(id)).await
    }
    pub async fn wait_job(&self, id: Uuid) -> Result<Job> {
        let mut view = self.observe();
        loop {
            view.borrow_and_update();
            let job = self.job(id).await?;
            if job.state.is_finished() {
                return Ok(job);
            }
            view.changed().await.map_err(|_| Error::WorkerStopped)?;
        }
    }
    pub async fn wait_reception(&self, id: Uuid) -> Result<ReceivedFax> {
        let mut view = self.observe();
        loop {
            view.borrow_and_update();
            let fax = self.reception(id).await?;
            if fax.is_finished() {
                return Ok(fax);
            }
            view.changed().await.map_err(|_| Error::WorkerStopped)?;
        }
    }
    pub async fn save_settings(&self, settings: Settings) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.request(move |actor| actor.queue_settings(settings, reply))
            .await?;
        result.await.map_err(|_| Error::WorkerStopped)?
    }
    pub async fn preview(&self, id: Uuid, page: u32) -> Result<Preview> {
        let (send, recv) = oneshot::channel();
        self.request(move |a| {
            let path = a.documents.preview_path(id, page);
            a.spawn_pooled(move || {
                let result = guarded(|| {
                    let image = image::ImageReader::open(path)?.decode()?.into_rgba8();
                    Ok(Preview {
                        width: image.width(),
                        height: image.height(),
                        pixels: image.into_raw(),
                    })
                });
                Box::new(move |_| {
                    let _ = send.send(result);
                })
            })
        })
        .await?;
        recv.await.map_err(|_| Error::WorkerStopped)?
    }
    pub fn documents(&self) -> Documents {
        self.documents.clone()
    }
    pub fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.events.resubscribe()
    }
    pub fn observe(&self) -> watch::Receiver<Arc<EngineView>> {
        self.view.clone()
    }
    pub fn view(&self) -> Arc<EngineView> {
        self.view.borrow().clone()
    }
    pub(crate) fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Actor) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (send, recv) = channel::bounded(1);
        self.submit(Box::new(move |a| {
            let result = f(a);
            a.publish();
            let _ = send.send(result);
        }))?;
        recv.recv().map_err(|_| Error::WorkerStopped)?
    }
    fn submit(&self, request: Request) -> Result<()> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(Error::WorkerStopped);
        }
        self.requests
            .send(request)
            .map_err(|_| Error::WorkerStopped)
    }
    async fn request<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Actor) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (send, recv) = oneshot::channel();
        let handle = self.clone();
        tokio::task::spawn_blocking(move || {
            handle.submit(Box::new(move |a| {
                if a.stopping {
                    let _ = send.send(Err(Error::WorkerStopped));
                    return;
                }
                let result = f(a);
                a.publish();
                let _ = send.send(result);
            }))
        })
        .await
        .map_err(|_| Error::WorkerStopped)??;
        recv.await.map_err(|_| Error::WorkerStopped)?
    }
    pub async fn save_profile_with_password(
        &self,
        profile: SipProfile,
        password: Option<Password>,
    ) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.request(move |actor| {
            profile.validate()?;
            let credentials = actor.credentials.clone();
            actor.spawn_pooled(move || {
                let saved = guarded(|| match password {
                    Some(password) => credentials.save_password(profile.id, &password),
                    None => Ok(()),
                });
                Box::new(move |actor| {
                    let result = saved.and_then(|_| {
                        if actor.stopping {
                            Err(Error::WorkerStopped)
                        } else {
                            actor.save_profile(profile)
                        }
                    });
                    // The caller may read the view as soon as it has the answer.
                    actor.publish();
                    let _ = reply.send(result);
                })
            })
        })
        .await?;
        result.await.map_err(|_| Error::WorkerStopped)?
    }
    pub async fn save_profile(&self, profile: SipProfile) -> Result<()> {
        self.request(move |a| a.save_profile(profile)).await
    }
    pub async fn save_destination(&self, destination: Destination) -> Result<()> {
        self.request(move |a| a.save_destination(destination)).await
    }
    pub async fn remove_destination(&self, id: Uuid) -> Result<()> {
        self.request(move |a| a.remove_destination(id)).await
    }
    pub async fn configure_receiver(&self, settings: ReceiveSettings) -> Result<()> {
        self.request(move |a| a.configure_receiver(settings)).await
    }
    pub async fn reconnect_receiver(&self) -> Result<()> {
        self.request(|a| a.reconnect_receiver()).await
    }
    pub async fn cancel_reception(&self, id: Uuid) -> Result<()> {
        self.request(move |a| a.cancel_reception(id)).await
    }
    pub async fn retry_export(&self, id: Uuid) -> Result<()> {
        self.request(move |a| a.retry_export(id)).await
    }
    pub async fn remove_reception(&self, id: Uuid) -> Result<()> {
        self.request(move |a| a.remove_reception(id)).await
    }
    pub async fn remove_job(&self, id: Uuid) -> Result<()> {
        self.request(move |a| a.remove_job(id)).await
    }
    pub async fn remove_profile(&self, id: Uuid) -> Result<()> {
        self.request(move |a| a.remove_profile(id)).await
    }
    pub async fn clear_queue(&self) -> Result<usize> {
        self.request(|a| a.clear_queue()).await
    }
    pub async fn enqueue(&self, request: FaxRequest) -> Result<Job> {
        self.request(move |a| a.enqueue(request)).await
    }
    pub async fn retry(&self, id: Uuid) -> Result<Job> {
        self.request(move |a| a.retry(id)).await
    }
    pub async fn cancel(&self, id: Uuid) -> Result<()> {
        self.request(move |a| a.cancel(id)).await
    }
    pub async fn prepare(
        &self,
        input: DocumentInput,
        cancellation: Cancellation,
    ) -> Result<PreparedDocument> {
        self.prepare_document(cancellation, move |documents, cancellation| {
            tracing::info!(sources = input.paths.len(), "Preparing document");
            documents.prepare(input, cancellation, |_| {})
        })
        .await
    }

    pub async fn adjust_document(
        &self,
        id: Uuid,
        options: crate::DocumentOptions,
        cancellation: Cancellation,
    ) -> Result<PreparedDocument> {
        self.prepare_document(cancellation, move |documents, cancellation| {
            documents.adjust(id, options, cancellation, |_| {})
        })
        .await
    }

    async fn prepare_document(
        &self,
        cancellation: Cancellation,
        prepare: impl FnOnce(Documents, &Cancellation) -> Result<PreparedDocument> + Send + 'static,
    ) -> Result<PreparedDocument> {
        let permit = tokio::select! {
            permit = self.document_slots.clone().acquire_owned() => permit.map_err(|_| Error::WorkerStopped)?,
            _ = cancellation.cancelled() => return Err(Error::Cancelled),
        };
        cancellation.check()?;
        let (send, recv) = oneshot::channel();
        let id = Uuid::new_v4();
        self.request(move |a| {
            a.preparing.insert(id, cancellation.clone());
            let documents = a.documents.clone();
            let result = a.spawn("faxe-document", move || {
                let _permit = permit;
                let result = guarded(|| prepare(documents, &cancellation));
                Box::new(move |a| {
                    a.preparing.remove(&id);
                    let _ = send.send(result);
                })
            });
            if result.is_err() {
                a.preparing.remove(&id);
            }
            result
        })
        .await?;
        recv.await.map_err(|_| Error::WorkerStopped)?
    }
}

#[cfg(test)]
mod reception_effect_tests {
    use super::*;

    struct NoCredentials;
    impl Credentials for NoCredentials {
        fn password(&self, _: Uuid) -> Result<Option<Password>> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn received_pdf_opens_once_after_publication_even_with_notifications_disabled()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut runtime =
            EngineRuntime::open(directory.path().into(), Arc::new(NoCredentials), None)?;
        let handle = runtime.handle();
        let mut effects = runtime.take_effects().unwrap();
        let id = Uuid::new_v4();
        handle
            .request(move |actor| {
                actor.reserve_incoming(
                    IncomingFax {
                        id,
                        caller: "Caller".into(),
                        arrived_at: chrono::Utc::now(),
                        destination: String::new(),
                        peer: String::new(),
                    },
                    Some(Uuid::new_v4()),
                    "Fixture".into(),
                    ReceiveSettings {
                        notifications: false,
                        ..Default::default()
                    },
                )?;
                let mut fax = actor.store.received_fax(id)?;
                fax.outcome = ReceptionOutcome::Received;
                for export in [
                    ExportStatus::NoContent,
                    ExportStatus::Failed {
                        reason: "Folder unavailable".into(),
                    },
                ] {
                    fax.export = export;
                    actor.received_changed(fax.clone());
                }
                actor.store.save_received(&fax)
            })
            .await?;
        assert!(effects.try_recv().is_err(), "no PDF exists to open yet");

        let path = directory.path().join("received fax.pdf");
        let published_path = path.clone();
        handle
            .request(move |actor| {
                let mut fax = actor.store.received_fax(id)?;
                fax.export = ExportStatus::Published {
                    path: published_path,
                };
                actor.store.save_received(&fax)?;
                actor.received_changed(fax.clone());
                actor.received_changed(fax.clone());
                fax.caller = "Updated caller".into();
                actor.store.save_received(&fax)?;
                actor.received_changed(fax);
                Ok(())
            })
            .await?;
        assert!(
            matches!(effects.try_recv(), Ok(EngineEffect::ReceivedPdfReady { id: received_id, path: received_path }) if received_id == id && received_path == path)
        );
        assert!(
            effects.try_recv().is_err(),
            "duplicate and metadata updates must not reopen the PDF"
        );
        runtime.shutdown().await?;

        let mut reopened =
            EngineRuntime::open(directory.path().into(), Arc::new(NoCredentials), None)?;
        let mut effects = reopened.take_effects().unwrap();
        assert_eq!(reopened.handle().view().inbox.len(), 1);
        assert!(
            effects.try_recv().is_err(),
            "existing inbox PDFs must not open at startup"
        );
        reopened.shutdown().await
    }
}
