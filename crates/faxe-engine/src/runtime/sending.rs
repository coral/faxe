//! The outgoing queue and its calls.
use super::*;

impl Actor {
    /// Removes one fax from the history; an active one must be cancelled first.
    pub(crate) fn remove_job(&mut self, id: Uuid) -> Result<()> {
        if self.active.contains_key(&id) {
            return Err(Error::Conflict("Cancel the fax before removing it".into()));
        }
        self.store.job(id)?;
        self.store.remove_job(id)?;
        Arc::make_mut(&mut self.view.jobs).retain(|job| job.id != id);
        self.emit(EngineEvent::JobRemoved(id));
        Ok(())
    }
    pub(crate) fn clear_queue(&mut self) -> Result<usize> {
        for (&id, (_, cancellation)) in &self.active {
            cancellation.cancel();
            self.clear_active.insert(id);
        }
        let count = self.store.clear_queue()?;
        self.view.jobs = Default::default();
        self.dirty = true;
        Ok(count)
    }
    pub(crate) fn enqueue(&mut self, mut request: FaxRequest) -> Result<Job> {
        request.document = self.documents.load(request.document.id)?;
        let job = self.store.enqueue(request, None)?;
        self.job_changed(job.clone());
        Ok(job)
    }
    pub(crate) fn retry(&mut self, id: Uuid) -> Result<Job> {
        let previous = self.store.job(id)?;
        if !previous.state.is_finished() {
            return Err(Error::Conflict(
                "Only a finished or interrupted fax can be retried".into(),
            ));
        }
        let mut request = previous.request;
        request.document = self.documents.load(request.document.id)?;
        let job = self.store.enqueue(request, Some(id))?;
        self.job_changed(job.clone());
        Ok(job)
    }
    pub(crate) fn cancel(&mut self, id: Uuid) -> Result<()> {
        if let Some((_, cancellation)) = self.active.get(&id) {
            cancellation.cancel();
            return Ok(());
        }
        let mut job = self.store.job(id)?;
        if !matches!(job.state, JobState::Queued) {
            return Err(Error::Conflict(
                "This fax is no longer queued or active".into(),
            ));
        }
        job.state = JobState::Cancelled {
            acknowledged_pages: 0,
        };
        self.store.update_job(&mut job)?;
        self.job_changed(job);
        Ok(())
    }
    pub(super) fn start_send(&mut self) -> Result<()> {
        if self.active.len() >= self.options.limits.outgoing
            || !self
                .view
                .jobs
                .iter()
                .any(|job| matches!(job.state, JobState::Queued))
        {
            return Ok(());
        }
        let Some(backend) = self.backend.clone() else {
            return Ok(());
        };
        let Some(job) = self.store.claim_next()? else {
            return Ok(());
        };
        let cancellation = Cancellation::default();
        self.active
            .insert(job.id, (job.clone(), cancellation.clone()));
        self.job_changed(job.clone());
        let credentials = self.credentials.clone();
        let path = self.documents.fax_path(job.request.document.id);
        let send = self.completion.clone();
        let id = job.id;
        let result = self.spawn("faxe-transmit", move || {
            let id = job.id;
            let outcome = guarded(|| {
                let password = credentials.password(job.profile.id)?;
                cancellation.check()?;
                backend.send(
                    OutgoingFax {
                        job: &job,
                        tiff_path: &path,
                        password: password.as_ref(),
                    },
                    &cancellation,
                    &mut |progress| {
                        let cancellation = cancellation.clone();
                        let (reply, ack) = channel::bounded(1);
                        if send
                            .send(Internal::Message(Box::new(move |a| {
                                if let Err(error) = a.progress(id, progress) {
                                    cancellation.cancel();
                                    a.error(error);
                                }
                                let _ = reply.send(());
                            })))
                            .is_ok()
                        {
                            let _ = ack.recv();
                        }
                    },
                )
            });
            Box::new(move |a| {
                if let Err(error) = a.sent(id, outcome) {
                    a.error(error);
                }
            })
        });
        if let Err(error) = result {
            self.sent(id, Err(error))?;
        }
        Ok(())
    }
    pub(super) fn progress(&mut self, id: Uuid, progress: TransmissionProgress) -> Result<()> {
        let activity_only = matches!(
            progress,
            TransmissionProgress::T38Activity { .. } | TransmissionProgress::PageProgress(_)
        );
        let Some((job, _)) = self.active.get_mut(&id) else {
            return Ok(());
        };
        let previous = job.clone();
        if let TransmissionProgress::Stage(stage) = progress
            && job.steps.last().is_none_or(|step| step.stage != stage)
        {
            job.steps.push(crate::JobStep {
                stage,
                at: chrono::Utc::now(),
            });
        }
        job.state = match progress {
            TransmissionProgress::Stage(stage) if job.state.acknowledged_pages() == 0 => {
                match stage {
                    FaxStage::Connecting
                    | FaxStage::Securing
                    | FaxStage::Registering
                    | FaxStage::Calling
                    | FaxStage::Ringing => JobState::Connecting,
                    FaxStage::SendingT38 | FaxStage::SendingG711 | FaxStage::Confirming => {
                        JobState::Sending {
                            acknowledged_pages: 0,
                        }
                    }
                    FaxStage::Connected
                    | FaxStage::OfferingT38
                    | FaxStage::FallingBack
                    | FaxStage::Negotiating => JobState::Negotiating,
                }
            }
            TransmissionProgress::Stage(_) => job.state.clone(),
            TransmissionProgress::T38Activity { transmitted_bytes } => {
                job.transmitted_bytes = job.transmitted_bytes.max(transmitted_bytes);
                job.state.clone()
            }
            TransmissionProgress::PageProgress(page) => {
                if page.total_rows > 0
                    && page.rows <= page.total_rows
                    && job.page_progress.is_none_or(|old| {
                        page.page > old.page
                            || (page.page == old.page
                                && page.rows as u64 * old.total_rows as u64
                                    >= old.rows as u64 * page.total_rows as u64)
                    })
                {
                    job.page_progress = Some(page);
                }
                job.state.clone()
            }
            TransmissionProgress::PageAcknowledged(acknowledged_pages) => {
                if acknowledged_pages >= job.request.document.pages
                    && job
                        .steps
                        .last()
                        .is_none_or(|step| step.stage != crate::FaxStage::Confirming)
                {
                    job.steps.push(crate::JobStep {
                        stage: crate::FaxStage::Confirming,
                        at: chrono::Utc::now(),
                    });
                }
                JobState::Sending {
                    acknowledged_pages: acknowledged_pages.max(job.state.acknowledged_pages()),
                }
            }
        };

        if *job == previous {
            return Ok(());
        }
        if !self.clear_active.contains(&id) && !activity_only {
            self.store.update_job(job)?;
        }
        let job = job.clone();
        if !self.clear_active.contains(&id) {
            self.job_changed(job);
        }
        Ok(())
    }
    pub(super) fn sent(&mut self, id: Uuid, outcome: Result<Receipt>) -> Result<()> {
        let Some((mut job, _)) = self.active.remove(&id) else {
            return Ok(());
        };
        let acknowledged_pages = job.state.acknowledged_pages();
        job.state = match outcome {
            Ok(receipt) if receipt.acknowledged_pages == job.request.document.pages => {
                JobState::Succeeded {
                    acknowledged_pages: receipt.acknowledged_pages,
                }
            }
            Ok(receipt) => JobState::Failed {
                reason: "T.30 completed with an unexpected page count".into(),
                acknowledged_pages: receipt.acknowledged_pages,
            },
            Err(Error::Cancelled) => JobState::Cancelled { acknowledged_pages },
            Err(error) => {
                tracing::error!(job_id = %job.id, %error, acknowledged_pages, "Fax job failed");
                JobState::Failed {
                    reason: error.to_string(),
                    acknowledged_pages,
                }
            }
        };

        if self.stopping && matches!(job.state, JobState::Cancelled { .. }) {
            job.state = JobState::Interrupted;
        }
        if self.clear_active.remove(&id) {
            self.store.remove_job(job.id)?;
        } else {
            self.store.update_job(&mut job)?;
            self.job_changed(job);
        }
        Ok(())
    }
}
