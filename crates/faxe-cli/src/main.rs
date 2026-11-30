use clap::{Parser, Subcommand, ValueEnum};
use faxe_engine::{
    Binarization, Cancellation, Client, Credentials, DocumentInput, DocumentOptions, Documents,
    Engine, EngineEvent, Error, ExportStatus, FaxMode, FaxRequest, Job, PaperSize, Password,
    ReceiveSettings, ReceivedFax, Resolution, Result, SipProfile, SipSender, Uuid,
};
use std::{path::PathBuf, sync::Arc, time::Duration};

#[derive(Parser)]
#[command(
    about = "Headless Faxe document preparation and queue management",
    long_about = "Headless Faxe document preparation and queue management.\n\n\
        Every command except `run` also works while the desktop app or another \
        `faxe-cli run` is using the data directory: changes are handed to that \
        running engine."
)]
struct Arguments {
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Prepare {
        #[arg(required = true)]
        files: Vec<PathBuf>,
        #[arg(long)]
        letter: bool,
        #[arg(long)]
        standard: bool,
        /// Use photo processing (the default).
        #[arg(long, conflicts_with = "text")]
        photo: bool,
        /// Use text processing instead of photo processing.
        #[arg(long)]
        text: bool,
    },
    Profiles,
    ImportProfile {
        file: PathBuf,
    },
    /// Delete a profile, its address book entries and its stored password.
    RemoveProfile {
        profile: Uuid,
    },
    Jobs,
    Inbox,
    ReceiveSettings,
    /// Configure receiving; only `run` registers and answers calls.
    Receive {
        #[arg(long, conflicts_with = "disable")]
        profile: Option<Uuid>,
        #[arg(long)]
        disable: bool,
        #[arg(long)]
        folder: Option<PathBuf>,
        #[arg(long, value_enum)]
        mode: Option<Mode>,
        #[arg(long)]
        ecm: Option<bool>,
        #[arg(long)]
        notifications: Option<bool>,
    },
    RetryExport {
        fax: Uuid,
    },
    /// Forget a received fax. A PDF already delivered to the folder is kept.
    RemoveFax {
        fax: Uuid,
    },
    /// Process queued faxes until interrupted with Ctrl-C.
    Run,
    Queue {
        #[arg(long)]
        profile: Uuid,
        #[arg(long)]
        document: Uuid,
        destination: String,
        /// Override the selected profile's sending mode for this fax.
        #[arg(long, value_enum)]
        mode: Option<Mode>,
    },
    Cancel {
        job: Uuid,
    },
    Retry {
        job: Uuid,
    },
    /// Remove a finished or cancelled fax from the history.
    RemoveJob {
        job: Uuid,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Mode {
    Auto,
    T38,
    G711,
}
impl From<Mode> for FaxMode {
    fn from(mode: Mode) -> Self {
        match mode {
            Mode::Auto => FaxMode::Auto,
            Mode::T38 => FaxMode::T38,
            Mode::G711 => FaxMode::G711,
        }
    }
}

/// The data directory, either owned by this process or by a running engine.
enum Access {
    Owner(Engine),
    Client(Client),
}

impl Access {
    fn open(directory: PathBuf) -> Result<Self> {
        match Engine::open(directory.clone(), Arc::new(EnvironmentCredentials), None) {
            Ok(engine) => Ok(Self::Owner(engine)),
            Err(Error::InUse) => Client::open(&directory).map(Self::Client),
            Err(error) => Err(error),
        }
    }
    fn profiles(&self) -> Result<Vec<SipProfile>> {
        match self {
            Self::Owner(engine) => Ok(engine.snapshot()?.profiles),
            Self::Client(client) => client.profiles(),
        }
    }
    fn jobs(&self) -> Result<Vec<Job>> {
        match self {
            Self::Owner(engine) => Ok(engine.snapshot()?.jobs),
            Self::Client(client) => client.jobs(),
        }
    }
    fn inbox(&self) -> Result<Vec<ReceivedFax>> {
        match self {
            Self::Owner(engine) => Ok(engine.snapshot()?.inbox),
            Self::Client(client) => client.inbox(),
        }
    }
    fn receive_settings(&self) -> Result<ReceiveSettings> {
        match self {
            Self::Owner(engine) => Ok(engine.snapshot()?.receive_settings),
            Self::Client(client) => client.receive_settings(),
        }
    }
    fn save_profile(&mut self, profile: &SipProfile) -> Result<()> {
        match self {
            Self::Owner(engine) => engine.save_profile(profile),
            Self::Client(client) => client.save_profile(profile),
        }
    }
    fn remove_profile(&mut self, id: Uuid) -> Result<()> {
        match self {
            Self::Owner(engine) => engine.remove_profile(id),
            Self::Client(client) => client.remove_profile(id),
        }
    }
    fn configure_receiver(&mut self, settings: ReceiveSettings) -> Result<()> {
        match self {
            Self::Owner(engine) => engine.configure_receiver(settings),
            Self::Client(client) => client.configure_receiver(settings),
        }
    }
    fn retry_export(&mut self, id: Uuid) -> Result<()> {
        match self {
            Self::Owner(engine) => engine.retry_export(id),
            Self::Client(client) => client.retry_export(id),
        }
    }
    fn remove_reception(&mut self, id: Uuid) -> Result<()> {
        match self {
            Self::Owner(engine) => engine.remove_reception(id),
            Self::Client(client) => client.remove_reception(id),
        }
    }
    fn enqueue(&mut self, request: FaxRequest) -> Result<Job> {
        match self {
            Self::Owner(engine) => engine.enqueue(request),
            Self::Client(client) => client.enqueue(request),
        }
    }
    fn cancel(&mut self, id: Uuid) -> Result<()> {
        match self {
            Self::Owner(engine) => engine.cancel(id),
            Self::Client(client) => client.cancel(id),
        }
    }
    fn retry(&mut self, id: Uuid) -> Result<Job> {
        match self {
            Self::Owner(engine) => engine.retry(id),
            Self::Client(client) => client.retry(id),
        }
    }
    fn remove_job(&mut self, id: Uuid) -> Result<()> {
        match self {
            Self::Owner(engine) => engine.remove_job(id),
            Self::Client(client) => client.remove_job(id),
        }
    }
    /// Whether queued work will be picked up without starting another process.
    fn engine_is_running(&self) -> bool {
        matches!(self, Self::Client(_))
    }
    fn close(self) -> Result<()> {
        match self {
            Self::Owner(mut engine) => engine.shutdown(),
            Self::Client(_) => Ok(()),
        }
    }
}

/// Resolves on Ctrl-C, or on SIGTERM from a service manager or container runtime.
async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

fn print<T: serde::Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

/// Processes the queue and answers calls until asked to stop.
async fn serve(directory: PathBuf) -> Result<()> {
    let backend = Arc::new(SipSender::new()?) as Arc<dyn faxe_engine::FaxBackend>;
    let mut engine = Engine::open(directory, Arc::new(EnvironmentCredentials), Some(backend))
        .map_err(|error| match error {
            Error::InUse => Error::Invalid(
                "Another Faxe engine (the desktop app or `faxe-cli run`) is already \
                 processing this data directory"
                    .into(),
            ),
            error => error,
        })?;
    let mut events = engine.subscribe();
    let mut signal = std::pin::pin!(shutdown_signal());
    // One JSON object per line, tagged with what it describes.
    let line = |kind: &str, value: serde_json::Value| {
        println!("{}", serde_json::json!({ "event": kind, "data": value }));
    };
    loop {
        tokio::select! {
            result = &mut signal => { result?; break; }
            event = events.recv() => match event {
                Ok(EngineEvent::JobChanged(job)) => line("job", serde_json::to_value(&*job)?),
                Ok(EngineEvent::ReceivedFaxChanged(fax)) => line("received_fax", serde_json::to_value(&*fax)?),
                Ok(EngineEvent::JobRemoved(id)) => line("job_removed", serde_json::to_value(id)?),
                Ok(EngineEvent::ReceivedFaxRemoved(id)) => line("received_fax_removed", serde_json::to_value(id)?),
                Ok(EngineEvent::ReceiverStatus(status)) => line("receiver", serde_json::to_value(&status)?),
                Ok(EngineEvent::Error(error)) => eprintln!("{error}"),
                // Events were dropped; restate everything they could have described.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let snapshot = engine.snapshot()?;
                    for job in &snapshot.jobs {
                        line("job", serde_json::to_value(job)?);
                    }
                    for fax in &snapshot.inbox {
                        line("received_fax", serde_json::to_value(fax)?);
                    }
                    line("receiver", serde_json::to_value(&snapshot.receiver_status)?);
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return Err(Error::WorkerStopped),
            }
        }
    }
    engine.shutdown()
}

struct EnvironmentCredentials;

impl Credentials for EnvironmentCredentials {
    fn password(&self, profile: Uuid) -> Result<Option<Password>> {
        let key = format!("FAXE_SIP_PASSWORD_{}", profile.simple());
        match std::env::var(key) {
            Ok(value) => Ok(Some(Password::new(value))),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(_) => Err(Error::Credentials(
                "SIP password environment variable is not valid Unicode".into(),
            )),
        }
    }
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt()
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "faxe=info".into()),
        )
        .init();
    match run(Arguments::parse()).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run(arguments: Arguments) -> Result<()> {
    let directory = match arguments.data_dir {
        Some(path) => path,
        None => Engine::data_directory()?,
    };
    match arguments.command {
        Command::Run => return serve(directory).await,
        // Preparing only writes a new document; it needs no engine at all.
        Command::Prepare {
            files,
            letter,
            standard,
            photo: _,
            text,
        } => {
            let documents = Documents::new(directory.join("spool"))?;
            let options = DocumentOptions {
                paper: match letter {
                    true => PaperSize::Letter,
                    false => PaperSize::A4,
                },
                resolution: match standard {
                    true => Resolution::Standard,
                    false => Resolution::Fine,
                },
                binarization: match text {
                    true => Binarization::Text,
                    false => Binarization::Photo,
                },
                ..DocumentOptions::default()
            };
            let document = documents.prepare(
                DocumentInput {
                    paths: files,
                    options,
                },
                &Cancellation::default(),
                |pages| eprintln!("Prepared {pages} page(s)"),
            )?;
            print(&document)?;
            eprintln!("TIFF: {}", documents.fax_path(document.id).display());
            return Ok(());
        }
        _ => (),
    }
    let mut access = Access::open(directory.clone())?;
    match arguments.command {
        Command::Run | Command::Prepare { .. } => unreachable!("handled above"),
        Command::Inbox => print(&access.inbox()?)?,
        Command::ReceiveSettings => print(&access.receive_settings()?)?,
        Command::Receive {
            profile,
            disable,
            folder,
            mode,
            ecm,
            notifications,
        } => {
            let mut settings = access.receive_settings()?;
            if disable {
                settings.profile = None;
            } else if profile.is_some() {
                settings.profile = profile;
            }
            if let Some(folder) = folder {
                settings.folder = Some(std::path::absolute(folder)?);
            }
            if let Some(mode) = mode {
                settings.mode = mode.into();
            }
            if let Some(ecm) = ecm {
                settings.ecm = ecm;
            }
            if let Some(notifications) = notifications {
                settings.notifications = notifications;
            }
            access.configure_receiver(settings)?;
            print(&access.receive_settings()?)?;
        }
        Command::RetryExport { fax } => {
            let find = |access: &Access| -> Result<ReceivedFax> {
                access
                    .inbox()?
                    .into_iter()
                    .find(|record| record.id == fax)
                    .ok_or_else(|| Error::NotFound(fax.to_string()))
            };
            find(&access)?;
            // Retrying clears the previous attempt's error, so any error seen
            // from here on belongs to this attempt.
            access.retry_export(fax)?;
            loop {
                let record = find(&access)?;
                match &record.export {
                    ExportStatus::Published { .. } | ExportStatus::NoContent => {
                        print(&record)?;
                        break;
                    }
                    ExportStatus::Failed { reason }
                    | ExportStatus::Publishing {
                        error: Some(reason),
                        ..
                    } => return Err(Error::Invalid(reason.clone())),
                    _ => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        }
        Command::RemoveFax { fax } => access.remove_reception(fax)?,
        Command::Profiles => print(&access.profiles()?)?,
        Command::ImportProfile { file } => {
            let profile: SipProfile = serde_json::from_slice(&std::fs::read(file)?)?;
            access.save_profile(&profile)?;
            println!("{}", profile.id);
        }
        Command::RemoveProfile { profile } => access.remove_profile(profile)?,
        Command::Jobs => print(&access.jobs()?)?,
        Command::Queue {
            profile,
            document,
            destination,
            mode,
        } => {
            let mode = match mode {
                Some(mode) => mode.into(),
                None => {
                    access
                        .profiles()?
                        .iter()
                        .find(|candidate| candidate.id == profile)
                        .ok_or_else(|| Error::NotFound(profile.to_string()))?
                        .sending_mode
                }
            };
            let job = access.enqueue(FaxRequest {
                profile_id: profile,
                document: Documents::new(directory.join("spool"))?.load(document)?,
                destination,
                mode,
            })?;
            print(&job)?;
            if access.engine_is_running() {
                eprintln!("Queued; the running Faxe engine will send it.");
            } else {
                eprintln!("Queued. Start the desktop or use `faxe-cli run` to process the queue.");
            }
        }
        Command::Cancel { job } => access.cancel(job)?,
        Command::Retry { job } => print(&access.retry(job)?)?,
        Command::RemoveJob { job } => access.remove_job(job)?,
    }
    access.close()
}
