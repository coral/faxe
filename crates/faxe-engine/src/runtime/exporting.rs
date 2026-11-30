//! Delivery of received faxes as PDFs.
use super::*;

impl Actor {
    pub(crate) fn retry_export(&mut self, id: Uuid) -> Result<()> {
        let mut fax = self.store.received_fax(id)?;
        if fax.outcome.is_active() {
            return Err(Error::Conflict("Wait for reception to finish".into()));
        }
        if matches!(
            fax.export,
            ExportStatus::Published { .. } | ExportStatus::NoContent
        ) || self.exporting == Some(id)
            || self.exports.contains(&id)
        {
            return Ok(());
        }
        // The folder was recorded when the fax arrived. If it has gone (an
        // unplugged drive, a renamed share), deliver to the folder in use now.
        let current = self.view.receive_settings.folder.clone();
        let before = fax.clone();
        if fax.options.folder != current
            && current.as_ref().is_some_and(|folder| folder.is_dir())
            && fax
                .options
                .folder
                .as_ref()
                .is_none_or(|folder| !folder.is_dir())
        {
            if let ExportStatus::Publishing { staging, .. } = &fax.export {
                let _ = std::fs::remove_file(staging);
            }
            fax.options.folder = current;
            fax.export = ExportStatus::Pending;
        }
        // Clear the previous attempt's error so watchers can tell the new
        // attempt's outcome from the old one.
        match &mut fax.export {
            ExportStatus::Failed { .. } => fax.export = ExportStatus::Pending,
            ExportStatus::Publishing { error, .. } => *error = None,
            _ => (),
        }
        if fax != before {
            self.store.save_received(&fax)?;
            self.received_changed(fax);
        }
        self.exports.push_back(id);
        Ok(())
    }
    /// Forgets a received fax and its internal copy. A PDF already delivered
    /// to the receive folder is the user's file and stays where it is.
    pub(crate) fn remove_reception(&mut self, id: Uuid) -> Result<()> {
        let fax = self.store.received_fax(id)?;
        if fax.outcome.is_active() {
            return Err(Error::Conflict(
                "Cancel the reception before deleting it".into(),
            ));
        }
        if self.exporting == Some(id) {
            return Err(Error::Conflict(
                "Wait for the PDF export to finish before deleting".into(),
            ));
        }
        self.exports.retain(|queued| *queued != id);
        self.store.remove_received(id)?;
        if let ExportStatus::Publishing { staging, .. } = &fax.export {
            let _ = std::fs::remove_file(staging);
        }
        let spool = self.directory.join("inbox").join(id.to_string());
        if let Err(error) = std::fs::remove_dir_all(&spool)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%id, %error, "Could not remove received fax spool");
        }
        Arc::make_mut(&mut self.view.inbox).retain(|fax| fax.id != id);
        self.emit(EngineEvent::ReceivedFaxRemoved(id));
        Ok(())
    }
    pub(super) fn start_export(&mut self) -> Result<()> {
        if self.exporting.is_some() {
            return Ok(());
        }
        let Some(id) = self.exports.pop_front() else {
            return Ok(());
        };
        let mut fax = self.store.received_fax(id)?;
        let spool = self.directory.join("inbox").join(id.to_string());
        let send = self.completion.clone();
        self.exporting = Some(id);
        let result = self.spawn("faxe-export", move || {
            let result = guarded(|| {
                crate::export::export(&spool, &mut fax, |fax| {
                    let fax = fax.clone();
                    let (reply, ack) = channel::bounded(1);
                    send.send(Internal::Message(Box::new(move |a| {
                        let result = a.store.save_received(&fax);
                        if result.is_ok() {
                            a.received_changed(fax);
                        }
                        let _ = reply.send(result);
                    })))
                    .map_err(|_| Error::WorkerStopped)?;
                    ack.recv().map_err(|_| Error::WorkerStopped)?
                })
            });
            Box::new(move |a| {
                a.exporting = None;
                if let Err(error) = result {
                    match &mut fax.export {
                        ExportStatus::Publishing { error: detail, .. } => {
                            *detail = Some(error.to_string())
                        }
                        _ => {
                            fax.export = ExportStatus::Failed {
                                reason: error.to_string(),
                            }
                        }
                    }
                    if let Err(save) = a.store.save_received(&fax) {
                        a.error(save);
                    } else {
                        a.received_changed(fax);
                    }
                    a.error(error);
                }
            })
        });
        if result.is_err() {
            self.exporting = None;
        }
        result
    }
}
