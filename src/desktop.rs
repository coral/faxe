//! The desktop application: window and engine lifecycle, with each screen's
//! state, messages and update logic in its own module.
mod compose;
mod history;
mod inbox;
mod profiles;
mod receive;
mod views;

use crate::{credentials::Keychain, tray};
use faxe_engine::{
    Engine, EngineEffect, EngineHandle, EngineRuntime, EngineView, Job, Settings, SipSender,
};
use iced::{Subscription, Task, window};
use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Compose,
    History,
    Inbox,
    Settings,
}

#[derive(Debug, Clone)]
pub enum Message {
    Opened(window::Id),
    TrayInstalled(Result<(), String>),
    WindowEvent(window::Id, window::Event),
    Started(Result<Startup, String>),
    EngineChanged(Arc<EngineView>),
    Effect(EngineEffect),
    Tray(tray::Action),
    Tab(Tab),
    Compose(compose::Message),
    History(history::Message),
    Inbox(inbox::Message),
    Profiles(profiles::Message),
    Receive(receive::Message),
    Acknowledgments,
    ActionFinished(Result<(), String>),
    Stopped(Shutdown),
    Hide,
    Quit,
}

pub struct App {
    runtime: Option<EngineRuntime>,
    starting: bool,
    closing: bool,
    engine: Option<EngineHandle>,
    snapshot: Arc<EngineView>,
    window: Option<window::Id>,
    tray_available: bool,
    tab: Tab,
    notice: Option<String>,
    compose: compose::State,
    history: history::State,
    inbox: inbox::State,
    profiles: profiles::State,
    receive: receive::State,
}

/// What the application lends a section while it handles one message.
struct Shared<'a> {
    engine: Option<&'a EngineHandle>,
    view: &'a EngineView,
    /// The packaged Windows file picker must be parented to the window.
    #[cfg(target_os = "windows")]
    window: Option<window::Id>,
    notice: &'a mut Option<String>,
    /// Work the section needs the application to do once it returns.
    requests: Vec<Request>,
}

/// Something a section cannot do with its own state alone.
enum Request {
    /// Persist the preferences, which span several sections.
    SaveSettings,
    /// Adopt the engine's current view now instead of waiting for its update.
    Refresh,
    /// Follow a newly queued fax in the progress footer.
    ShowProgress(Box<Job>),
}

impl Shared<'_> {
    /// Runs an engine call, or nothing while the engine is unavailable.
    fn call<T, F, M>(
        &self,
        request: impl FnOnce(EngineHandle) -> F,
        message: impl FnOnce(Result<T, String>) -> M + Send + 'static,
    ) -> Task<M>
    where
        F: Future<Output = faxe_engine::Result<T>> + Send + 'static,
        T: Send + 'static,
        M: Send + 'static,
    {
        match self.engine.cloned() {
            Some(engine) => call(request(engine), message),
            None => Task::none(),
        }
    }

    fn report(&mut self, error: String) {
        *self.notice = Some(report_error(error));
    }

    /// Surfaces the failure of an action that needs no other follow-up.
    fn finish(&mut self, result: Result<(), String>) {
        if let Err(error) = result {
            self.report(error);
        }
    }
}

/// The sections, borrowed separately from what [`Shared`] lends them.
struct Sections<'a> {
    compose: &'a mut compose::State,
    history: &'a mut history::State,
    inbox: &'a mut inbox::State,
    profiles: &'a mut profiles::State,
    receive: &'a mut receive::State,
}

/// What a section's view may read besides its own state.
#[derive(Clone, Copy)]
struct Environment<'a> {
    view: &'a EngineView,
    /// Whether the engine is running and can take requests.
    ready: bool,
}

/// Runs an engine call and reports its error as text.
fn call<T, M>(
    request: impl Future<Output = faxe_engine::Result<T>> + Send + 'static,
    message: impl FnOnce(Result<T, String>) -> M + Send + 'static,
) -> Task<M>
where
    T: Send + 'static,
    M: Send + 'static,
{
    Task::perform(
        async move { request.await.map_err(|error| error.to_string()) },
        message,
    )
}

/// Runs blocking work off the UI thread.
fn blocking<T, M>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
    message: impl FnOnce(Result<T, String>) -> M + Send + 'static,
) -> Task<M>
where
    T: Send + 'static,
    M: Send + 'static,
{
    Task::perform(
        async move {
            tokio::task::spawn_blocking(work)
                .await
                .map_err(|error| error.to_string())?
        },
        message,
    )
}

/// How the engine worker ended when quitting.
#[derive(Debug, Clone)]
pub enum Shutdown {
    Clean,
    Failed(String),
    TimedOut,
}

/// Quitting must not hang on a call that refuses to end.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(5);

async fn shut_down(runtime: EngineRuntime) -> Shutdown {
    match tokio::time::timeout(SHUTDOWN_LIMIT, runtime.shutdown()).await {
        Ok(Ok(())) => Shutdown::Clean,
        Ok(Err(error)) => Shutdown::Failed(error.to_string()),
        Err(_) => Shutdown::TimedOut,
    }
}

/// A startup result transfers its unique runtime owner into App exactly once.
#[derive(Clone)]
pub struct Startup(Arc<Mutex<Option<StartupState>>>);

struct StartupState {
    runtime: EngineRuntime,
    settings: Result<Settings, String>,
}
impl std::fmt::Debug for Startup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Startup")
    }
}

impl App {
    pub fn boot() -> (Self, Task<Message>) {
        let mut app = Self {
            runtime: None,
            starting: true,
            closing: false,
            engine: None,
            snapshot: Arc::new(EngineView::default()),
            window: None,
            tray_available: false,
            tab: Tab::Compose,
            notice: None,
            compose: compose::State::default(),
            history: history::State::default(),
            inbox: inbox::State::default(),
            profiles: profiles::State::default(),
            receive: receive::State::default(),
        };
        let open = app.open_window();
        let start = Task::perform(
            async {
                tokio::task::spawn_blocking(|| {
                    #[cfg(target_os = "windows")]
                    crate::windows_picker::sweep_imports();
                    let runtime = EngineRuntime::open(
                        Engine::data_directory()?,
                        Arc::new(Keychain),
                        Some(Arc::new(SipSender::new()?)),
                    )?;
                    let settings = Settings::load().map_err(|e| e.to_string());
                    Ok::<_, faxe_engine::Error>(Startup(Arc::new(Mutex::new(Some(StartupState {
                        runtime,
                        settings,
                    })))))
                })
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())
            },
            Message::Started,
        );
        (
            app,
            Task::batch([open, start, Task::run(tray::events(), Message::Tray)]),
        )
    }

    pub fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            iced::event::listen_with(|event, _, id| match event {
                iced::Event::Window(
                    event @ (window::Event::FileDropped(_) | window::Event::CloseRequested),
                ) => Some(Message::WindowEvent(id, event)),
                _ => None,
            }),
            self.compose.subscription().map(Message::Compose),
            self.history
                .subscription(self.window.is_some())
                .map(Message::History),
        ])
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        if self.closing && !matches!(&message, Message::Started(_) | Message::Stopped(_)) {
            return Task::none();
        }
        match message {
            Message::Compose(message) => self.section(
                |sections, shared| sections.compose.update(message, shared),
                Message::Compose,
            ),
            Message::History(message) => self.section(
                |sections, shared| sections.history.update(message, shared),
                Message::History,
            ),
            Message::Inbox(message) => self.section(
                |sections, shared| sections.inbox.update(message, shared),
                Message::Inbox,
            ),
            Message::Profiles(message) => self.section(
                |sections, shared| sections.profiles.update(message, shared),
                Message::Profiles,
            ),
            Message::Receive(message) => self.section(
                |sections, shared| sections.receive.update(message, shared),
                Message::Receive,
            ),
            Message::Started(result) => self.started(result),
            Message::EngineChanged(view) => {
                self.apply_view(view);
                Task::none()
            }
            Message::Effect(effect) => match effect {
                EngineEffect::Error(error) => {
                    self.notice = Some(report_error(error));
                    Task::none()
                }
                // Never launch a viewer unasked: the app may be hidden in the tray.
                EngineEffect::ReceivedPdfReady { path, .. } => {
                    match self.receive.opens_received() {
                        true => inbox::open(path, false).map(Message::Inbox),
                        false => Task::none(),
                    }
                }
                EngineEffect::ReceptionFinished { caller, pages, .. } => blocking(
                    move || crate::notifications::reception_finished(&caller, pages),
                    Message::ActionFinished,
                ),
            },
            Message::Opened(id) => match self.tray_available {
                true => Task::none(),
                false => window::run(id, |_| tray::install()).map(Message::TrayInstalled),
            },
            Message::TrayInstalled(result) => {
                match result {
                    Ok(()) => self.tray_available = true,
                    Err(error) => {
                        tracing::warn!(%error, "Tray unavailable; closing the window will quit")
                    }
                }
                Task::none()
            }
            Message::WindowEvent(_, window::Event::FileDropped(path)) => {
                self.update(Message::Compose(compose::Message::Files(vec![path])))
            }
            Message::WindowEvent(id, window::Event::CloseRequested) => {
                match self.window == Some(id) {
                    true => self.update(Message::Hide),
                    // Not the window being tracked, so nothing else can close it.
                    false => window::close(id),
                }
            }
            Message::WindowEvent(..) => Task::none(),
            Message::Tray(action) => match action {
                tray::Action::Show => match self.window {
                    Some(id) => window::gain_focus(id),
                    None => self.open_window(),
                },
                tray::Action::Quit => self.update(Message::Quit),
            },
            Message::Tab(tab) => {
                self.tab = tab;
                Task::none()
            }
            Message::Acknowledgments => {
                blocking(crate::acknowledgments::open_page, Message::ActionFinished)
            }
            Message::ActionFinished(result) => {
                if let Err(error) = result {
                    self.notice = Some(report_error(error));
                }
                Task::none()
            }
            Message::Stopped(shutdown) => {
                match shutdown {
                    Shutdown::Clean => (),
                    Shutdown::Failed(error) => tracing::error!(%error, "Engine shutdown failed"),
                    Shutdown::TimedOut => {
                        tracing::error!("Engine shutdown timed out; exiting anyway");
                        // The worker is still being joined on a blocking thread,
                        // which an orderly exit of the async runtime would wait for.
                        std::process::exit(1);
                    }
                }
                iced::exit()
            }
            Message::Hide => {
                if !self.tray_available {
                    return self.update(Message::Quit);
                }
                self.window.take().map_or_else(Task::none, window::close)
            }
            Message::Quit => {
                self.closing = true;
                self.compose.abort();
                self.engine.take();
                // Close the window first so quitting never looks like a hang.
                let close = self.window.take().map_or_else(Task::none, window::close);
                if let Some(runtime) = self.runtime.take() {
                    return Task::batch([
                        close,
                        Task::perform(shut_down(runtime), Message::Stopped),
                    ]);
                }
                match self.starting {
                    // Startup hands over the runtime, which is then shut down.
                    true => close,
                    false => iced::exit(),
                }
            }
        }
    }

    /// Lets one section handle its message, then does what it asked for.
    fn section<M: Send + 'static>(
        &mut self,
        update: impl FnOnce(Sections<'_>, &mut Shared<'_>) -> Task<M>,
        wrap: fn(M) -> Message,
    ) -> Task<Message> {
        let Self {
            engine,
            snapshot,
            #[cfg(target_os = "windows")]
            window,
            notice,
            compose,
            history,
            inbox,
            profiles,
            receive,
            ..
        } = self;
        let mut shared = Shared {
            engine: engine.as_ref(),
            view: snapshot,
            #[cfg(target_os = "windows")]
            window: *window,
            notice,
            requests: Vec::new(),
        };
        let sections = Sections {
            compose,
            history,
            inbox,
            profiles,
            receive,
        };
        let mut tasks = vec![update(sections, &mut shared).map(wrap)];
        for request in shared.requests {
            tasks.push(match request {
                Request::SaveSettings => self.save_settings(),
                Request::Refresh => {
                    if let Some(engine) = &self.engine {
                        let view = engine.view();
                        self.apply_view(view);
                    }
                    Task::none()
                }
                Request::ShowProgress(job) => {
                    self.history.show_progress(*job);
                    Task::none()
                }
            });
        }
        Task::batch(tasks)
    }

    fn started(&mut self, result: Result<Startup, String>) -> Task<Message> {
        self.starting = false;
        let startup = match result {
            Ok(startup) => startup,
            Err(error) => {
                if self.closing {
                    return iced::exit();
                }
                self.notice = Some(report_error(error));
                return Task::none();
            }
        };
        let Some(StartupState {
            mut runtime,
            settings,
        }) = startup.0.lock().ok().and_then(|mut slot| slot.take())
        else {
            return Task::none();
        };
        if self.closing {
            return Task::perform(shut_down(runtime), Message::Stopped);
        }
        let engine = runtime.handle();
        self.apply_view(engine.view());
        match settings {
            Ok(settings) => {
                self.compose.restore(&settings, &self.snapshot);
                self.receive.restore(&settings);
            }
            Err(error) => self.notice = Some(report_error(error)),
        }
        if let Some(profile) = self.compose.profile().cloned() {
            self.profiles.open(profile);
        }
        let views = iced::futures::stream::unfold(engine.observe(), |mut receiver| async move {
            receiver.changed().await.ok()?;
            let view = receiver.borrow_and_update().clone();
            Some((view, receiver))
        });
        let effects = runtime.take_effects().map_or_else(Task::none, |receiver| {
            Task::run(
                iced::futures::stream::unfold(receiver, |mut receiver| async move {
                    receiver.recv().await.map(|event| (event, receiver))
                }),
                Message::Effect,
            )
        });
        self.engine = Some(engine);
        self.runtime = Some(runtime);
        Task::batch([Task::run(views, Message::EngineChanged), effects])
    }

    fn apply_view(&mut self, view: Arc<EngineView>) {
        self.snapshot = view;
        self.compose.sync(&self.snapshot);
        self.receive.sync(&self.snapshot);
        self.history.sync(&self.snapshot);
        if self.snapshot.receive_settings.profile.is_none() && self.tab == Tab::Inbox {
            self.tab = Tab::Compose;
        }
    }

    fn save_settings(&mut self) -> Task<Message> {
        // A profile saved or deleted just now may have changed the default.
        self.compose.sync(&self.snapshot);
        let settings = Settings {
            document_options: self.compose.options(),
            default_profile: self.compose.profile().map(|profile| profile.id),
            open_received_faxes: self.receive.opens_received(),
        };
        match self.engine.clone() {
            Some(engine) => call(
                async move { engine.save_settings(settings).await },
                Message::ActionFinished,
            ),
            None => Task::none(),
        }
    }

    fn open_window(&mut self) -> Task<Message> {
        // Track the window from the moment it is requested: a second request
        // before it has opened must not create another one.
        let (id, task) = window::open(window::Settings {
            icon: Some(crate::icons::window()),
            size: iced::Size::new(1120.0, 820.0),
            min_size: Some(iced::Size::new(900.0, 650.0)),
            exit_on_close_request: false,
            #[cfg(target_os = "linux")]
            platform_specific: window::settings::PlatformSpecific {
                application_id: "com.coral.faxe".into(),
                ..Default::default()
            },
            ..window::Settings::default()
        });
        self.window = Some(id);
        task.map(Message::Opened)
    }

    fn environment(&self) -> Environment<'_> {
        Environment {
            view: &self.snapshot,
            ready: self.engine.is_some(),
        }
    }
}

pub fn theme() -> iced::Theme {
    iced::Theme::custom(
        "FAXE",
        iced::theme::Palette {
            background: iced::color!(0x222831),
            text: iced::color!(0xEEEEEE),
            primary: iced::color!(0x76ABAE),
            success: iced::color!(0x76ABAE),
            warning: iced::color!(0xD6BB86),
            danger: iced::color!(0xE59A9A),
        },
    )
}

// Keep user-visible errors available even when RUST_LOG suppresses tracing.
fn report_error(error: String) -> String {
    eprintln!("FAXE error: {error}");
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use faxe_engine::Uuid;

    #[test]
    fn received_pdfs_open_only_when_asked_to() {
        let (mut app, _) = App::boot();
        let ready = || {
            Message::Effect(EngineEffect::ReceivedPdfReady {
                id: Uuid::new_v4(),
                path: "received.pdf".into(),
            })
        };
        assert!(!app.receive.opens_received());
        assert_eq!(app.update(ready()).units(), 0);
        let _ = app.update(Message::Receive(receive::Message::OpenReceived(true)));
        assert_eq!(app.update(ready()).units(), 1);
    }

    #[test]
    fn a_second_window_request_reuses_the_pending_window() {
        let (mut app, _) = App::boot();
        let first = app.window.expect("boot requests a window");
        let _ = app.update(Message::Tray(tray::Action::Show));
        assert_eq!(app.window, Some(first));
        // A close request from any other window must not hide the tracked one.
        let _ = app.update(Message::WindowEvent(
            window::Id::unique(),
            window::Event::CloseRequested,
        ));
        assert_eq!(app.window, Some(first));
    }

    #[test]
    fn quitting_closes_the_window_and_ignores_later_messages() {
        let (mut app, _) = App::boot();
        let _ = app.update(Message::Quit);
        assert!(app.closing && app.window.is_none());
        let _ = app.update(Message::Tab(Tab::Settings));
        assert_eq!(app.tab, Tab::Compose);
    }
}
