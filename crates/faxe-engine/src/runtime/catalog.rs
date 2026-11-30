//! Profiles, the address book and saved preferences.
use super::*;

impl Actor {
    pub(crate) fn save_profile(&mut self, profile: SipProfile) -> Result<()> {
        self.store.save_profile(&profile)?;
        let receiving = self.view.receive_settings.profile == Some(profile.id);
        upsert(Arc::make_mut(&mut self.view.profiles), profile, |p| p.id);
        Arc::make_mut(&mut self.view.profiles).sort_by(|a, b| a.name.cmp(&b.name));
        self.dirty = true;
        if receiving {
            self.refresh_receiver()?;
        }
        Ok(())
    }
    pub(crate) fn save_destination(&mut self, destination: Destination) -> Result<()> {
        self.store.save_destination(&destination)?;
        upsert(
            Arc::make_mut(&mut self.view.destinations),
            destination,
            |d| d.id,
        );
        Arc::make_mut(&mut self.view.destinations).sort_by(|a, b| a.name.cmp(&b.name));
        self.dirty = true;
        Ok(())
    }
    pub(crate) fn remove_destination(&mut self, id: Uuid) -> Result<()> {
        self.store.remove_destination(id)?;
        Arc::make_mut(&mut self.view.destinations).retain(|destination| destination.id != id);
        self.dirty = true;
        Ok(())
    }
    /// Deletes a profile, its address book entries and its stored password.
    /// Faxes already sent or queued keep their own copy of the profile.
    pub(crate) fn remove_profile(&mut self, id: Uuid) -> Result<()> {
        self.store.profile(id)?;
        if self.view.receive_settings.profile == Some(id) {
            return Err(Error::Conflict(
                "Turn off receiving on this profile before deleting it".into(),
            ));
        }
        if self.view.jobs.iter().any(|job| {
            job.profile.id == id && (job.state.is_active() || matches!(job.state, JobState::Queued))
        }) {
            return Err(Error::Conflict(
                "Wait for or cancel this profile's queued faxes before deleting it".into(),
            ));
        }
        self.store.remove_profile(id)?;
        Arc::make_mut(&mut self.view.profiles).retain(|profile| profile.id != id);
        Arc::make_mut(&mut self.view.destinations).retain(|entry| entry.profile_id != id);
        self.dirty = true;
        let credentials = self.credentials.clone();
        self.spawn_pooled(move || {
            let result = guarded(|| credentials.delete_password(id));
            Box::new(move |actor| {
                if let Err(error) = result {
                    actor.error(error);
                }
            })
        })
    }
    pub(super) fn queue_settings(
        &mut self,
        settings: Settings,
        reply: oneshot::Sender<Result<()>>,
    ) -> Result<()> {
        if let Some((latest, replies)) = &mut self.settings_pending {
            if replies.len() >= 64 {
                return Err(Error::Busy("Settings queue is full"));
            }
            *latest = settings;
            replies.push(reply);
        } else {
            self.settings_pending = Some((settings, vec![reply]));
        }
        self.start_settings()
    }
    pub(super) fn start_settings(&mut self) -> Result<()> {
        if self.settings_saving {
            return Ok(());
        }
        let Some((settings, replies)) = self.settings_pending.take() else {
            return Ok(());
        };
        self.settings_saving = true;
        let result = self.spawn_pooled(move || {
            let result = guarded(|| settings.save()).map_err(|e| e.to_string());
            Box::new(move |actor| {
                actor.settings_saving = false;
                for reply in replies {
                    let _ = reply.send(
                        result
                            .as_ref()
                            .map(|_| ())
                            .map_err(|e| Error::Invalid(e.clone())),
                    );
                }
                // Flush accepted preferences even during shutdown, in submission order.
                if let Err(error) = actor.start_settings() {
                    actor.error(error);
                }
            })
        });
        if result.is_err() {
            self.settings_saving = false;
        }
        result
    }
}
