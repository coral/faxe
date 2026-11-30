//! Access to a data directory whose engine runs in another process.
//!
//! One engine owns the queue and the SIP stack. A second process (the CLI
//! while the desktop app is open) reads the database directly and leaves its
//! changes in the `requests` table, which the owner serves from its own loop.

use crate::{
    Destination, Error, FaxRequest, Job, ReceiveSettings, ReceivedFax, Result, SipProfile, Uuid,
    runtime::Actor, store::Store,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    path::Path,
    time::{Duration, Instant},
};

/// How often the owning engine looks for requests while otherwise idle.
pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(500);
const RESPONSE_POLL: Duration = Duration::from_millis(50);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Serialize, Deserialize)]
enum Command {
    SaveProfile(SipProfile),
    RemoveProfile(Uuid),
    SaveDestination(Destination),
    RemoveDestination(Uuid),
    Enqueue(FaxRequest),
    Cancel(Uuid),
    Retry(Uuid),
    RemoveJob(Uuid),
    ClearQueue,
    ConfigureReceiver(ReceiveSettings),
    ReconnectReceiver,
    CancelReception(Uuid),
    RetryExport(Uuid),
    RemoveReception(Uuid),
}

#[derive(Debug, Serialize, Deserialize)]
enum Response {
    Done(serde_json::Value),
    Failed(String),
}

/// Runs one client request inside the owning engine and encodes its answer.
pub(crate) fn respond(actor: &mut Actor, command: &str) -> String {
    let result = serde_json::from_str::<Command>(command)
        .map_err(Error::from)
        .and_then(|command| {
            tracing::debug!(?command, "Serving a client request");
            execute(actor, command)
        });
    let response = match result {
        Ok(value) => Response::Done(value),
        Err(error) => Response::Failed(error.to_string()),
    };
    serde_json::to_string(&response)
        .unwrap_or_else(|_| r#"{"Failed":"Unencodable response"}"#.into())
}

fn execute(actor: &mut Actor, command: Command) -> Result<serde_json::Value> {
    fn done<T: Serialize>(value: T) -> Result<serde_json::Value> {
        Ok(serde_json::to_value(value)?)
    }
    match command {
        Command::SaveProfile(profile) => done(actor.save_profile(profile)?),
        Command::RemoveProfile(id) => done(actor.remove_profile(id)?),
        Command::SaveDestination(destination) => done(actor.save_destination(destination)?),
        Command::RemoveDestination(id) => done(actor.remove_destination(id)?),
        Command::Enqueue(request) => done(actor.enqueue(request)?),
        Command::Cancel(id) => done(actor.cancel(id)?),
        Command::Retry(id) => done(actor.retry(id)?),
        Command::RemoveJob(id) => done(actor.remove_job(id)?),
        Command::ClearQueue => done(actor.clear_queue()?),
        Command::ConfigureReceiver(settings) => done(actor.configure_receiver(settings)?),
        Command::ReconnectReceiver => done(actor.reconnect_receiver()?),
        Command::CancelReception(id) => done(actor.cancel_reception(id)?),
        Command::RetryExport(id) => done(actor.retry_export(id)?),
        Command::RemoveReception(id) => done(actor.remove_reception(id)?),
    }
}

/// A blocking handle on a data directory that a running engine owns.
pub struct Client {
    store: Store,
}

impl Client {
    /// Fails with [`Error::NotFound`] if no engine has ever used the directory.
    pub fn open(directory: &Path) -> Result<Self> {
        Ok(Self {
            store: Store::attach(directory)?,
        })
    }

    pub fn profiles(&self) -> Result<Vec<SipProfile>> {
        self.store.profiles()
    }
    pub fn destinations(&self) -> Result<Vec<Destination>> {
        self.store.destinations()
    }
    pub fn jobs(&self) -> Result<Vec<Job>> {
        self.store.jobs()
    }
    pub fn job(&self, id: Uuid) -> Result<Job> {
        self.store.job(id)
    }
    pub fn inbox(&self) -> Result<Vec<ReceivedFax>> {
        self.store.received_faxes()
    }
    pub fn reception(&self, id: Uuid) -> Result<ReceivedFax> {
        self.store.received_fax(id)
    }
    pub fn receive_settings(&self) -> Result<ReceiveSettings> {
        self.store.receive_settings()
    }

    pub fn save_profile(&mut self, profile: &SipProfile) -> Result<()> {
        self.call(Command::SaveProfile(profile.clone()))
    }
    pub fn remove_profile(&mut self, id: Uuid) -> Result<()> {
        self.call(Command::RemoveProfile(id))
    }
    pub fn save_destination(&mut self, destination: &Destination) -> Result<()> {
        self.call(Command::SaveDestination(destination.clone()))
    }
    pub fn remove_destination(&mut self, id: Uuid) -> Result<()> {
        self.call(Command::RemoveDestination(id))
    }
    pub fn enqueue(&mut self, request: FaxRequest) -> Result<Job> {
        self.call(Command::Enqueue(request))
    }
    pub fn cancel(&mut self, id: Uuid) -> Result<()> {
        self.call(Command::Cancel(id))
    }
    pub fn retry(&mut self, id: Uuid) -> Result<Job> {
        self.call(Command::Retry(id))
    }
    pub fn remove_job(&mut self, id: Uuid) -> Result<()> {
        self.call(Command::RemoveJob(id))
    }
    pub fn clear_queue(&mut self) -> Result<usize> {
        self.call(Command::ClearQueue)
    }
    pub fn configure_receiver(&mut self, settings: ReceiveSettings) -> Result<()> {
        self.call(Command::ConfigureReceiver(settings))
    }
    pub fn reconnect_receiver(&mut self) -> Result<()> {
        self.call(Command::ReconnectReceiver)
    }
    pub fn cancel_reception(&mut self, id: Uuid) -> Result<()> {
        self.call(Command::CancelReception(id))
    }
    pub fn retry_export(&mut self, id: Uuid) -> Result<()> {
        self.call(Command::RetryExport(id))
    }
    pub fn remove_reception(&mut self, id: Uuid) -> Result<()> {
        self.call(Command::RemoveReception(id))
    }

    fn call<T: DeserializeOwned>(&mut self, command: Command) -> Result<T> {
        let id = self
            .store
            .submit_request(&serde_json::to_string(&command)?)?;
        let deadline = Instant::now() + RESPONSE_TIMEOUT;
        loop {
            if let Some(response) = self.store.take_response(id)? {
                return match serde_json::from_str(&response)? {
                    Response::Done(value) => Ok(serde_json::from_value(value)?),
                    Response::Failed(reason) => Err(Error::Invalid(reason)),
                };
            }
            if Instant::now() >= deadline {
                self.store.withdraw_request(id)?;
                return Err(Error::Invalid(
                    "The running Faxe engine did not answer; it may have exited".into(),
                ));
            }
            std::thread::sleep(RESPONSE_POLL);
        }
    }
}
