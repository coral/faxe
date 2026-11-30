//! Queue & history, and the progress of the fax being sent.
use super::{
    Shared,
    views::{confirmation, surface},
};
use faxe_engine::{EngineView, Job, JobState, Uuid};
use iced::{
    Element,
    Length::Fill,
    Subscription, Task,
    alignment::Vertical,
    widget::{button, column, container, progress_bar, row, scrollable, space, text},
};
use std::time::{Duration, Instant};

/// How long a finished fax stays in the progress footer.
const LINGER: Duration = Duration::from_secs(8);

#[derive(Debug, Clone)]
pub enum Message {
    Clear,
    ConfirmClear,
    KeepQueue,
    Cleared(Result<usize, String>),
    Details(Uuid),
    Cancel(Uuid),
    Retry(Uuid),
    Retried(Result<Box<Job>, String>),
    Remove(Uuid),
    ConfirmRemove(Uuid),
    KeepJob,
    Removed(Uuid, Result<(), String>),
    DismissProgress,
    Tick,
    Animate(Instant),
    Finished(Result<(), String>),
}

pub struct State {
    confirm_clear: bool,
    confirm_remove: Option<Uuid>,
    expanded_job: Option<Uuid>,
    progress_job: Option<Job>,
    progress_visible: bool,
    /// How far the progress footer has slid into view, from 0 to 1.
    reveal: f32,
    animation_time: Instant,
    finished_at: Option<Instant>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            confirm_clear: false,
            confirm_remove: None,
            expanded_job: None,
            progress_job: None,
            progress_visible: false,
            reveal: 0.0,
            animation_time: Instant::now(),
            finished_at: None,
        }
    }
}

impl State {
    pub fn subscription(&self, window_open: bool) -> Subscription<Message> {
        let mut subscriptions = Vec::new();
        if self.progress_visible
            && let Some(at) = self.finished_at
        {
            subscriptions.push(Subscription::run_with(at, |at| {
                let deadline = *at + LINGER;
                iced::futures::stream::once(async move {
                    tokio::time::sleep_until(deadline.into()).await;
                    Message::Tick
                })
            }));
        }
        if window_open
            && match self.progress_visible {
                true => self.reveal < 1.0,
                false => self.reveal > 0.0,
            }
        {
            subscriptions.push(iced::time::every(Duration::from_millis(16)).map(Message::Animate));
        }
        Subscription::batch(subscriptions)
    }

    pub fn update(&mut self, message: Message, shared: &mut Shared<'_>) -> Task<Message> {
        match message {
            Message::Animate(now) => {
                let movement = now.duration_since(self.animation_time).as_secs_f32() / 0.26;
                self.animation_time = now;
                self.reveal = match self.progress_visible {
                    true => (self.reveal + movement).min(1.0),
                    false => (self.reveal - movement).max(0.0),
                };
            }
            Message::Tick => {
                if self.progress_visible
                    && self.finished_at.is_some_and(|at| at.elapsed() >= LINGER)
                {
                    self.hide_progress();
                }
            }
            Message::DismissProgress => self.hide_progress(),
            Message::Details(id) => {
                self.expanded_job = match self.expanded_job {
                    Some(current) if current == id => None,
                    _ => Some(id),
                }
            }
            Message::Clear => self.confirm_clear = true,
            Message::KeepQueue => self.confirm_clear = false,
            Message::ConfirmClear => {
                self.confirm_clear = false;
                return shared.call(
                    |engine| async move { engine.clear_queue().await },
                    Message::Cleared,
                );
            }
            Message::Cleared(result) => {
                *shared.notice = Some(match result {
                    Ok(count) => format!(
                        "Cleared {count} queue/history entries. Spool files remain recoverable."
                    ),
                    Err(error) => super::report_error(error),
                });
                self.hide_progress();
            }
            Message::Cancel(id) => {
                return shared.call(
                    move |engine| async move { engine.cancel(id).await },
                    Message::Finished,
                );
            }
            Message::Retry(id) => {
                return shared.call(
                    move |engine| async move { engine.retry(id).await },
                    |result| Message::Retried(result.map(Box::new)),
                );
            }
            Message::Retried(result) => match result {
                Ok(job) => {
                    self.show_progress(*job);
                    *shared.notice = None;
                }
                Err(error) => shared.report(error),
            },
            Message::Remove(id) => self.confirm_remove = Some(id),
            Message::KeepJob => self.confirm_remove = None,
            Message::ConfirmRemove(id) => {
                self.confirm_remove = None;
                return shared.call(
                    move |engine| async move { engine.remove_job(id).await },
                    move |result| Message::Removed(id, result),
                );
            }
            Message::Removed(id, result) => match result {
                Ok(()) => {
                    if self.expanded_job == Some(id) {
                        self.expanded_job = None;
                    }
                    if self.progress_job.as_ref().is_some_and(|job| job.id == id) {
                        self.hide_progress();
                    }
                }
                Err(error) => shared.report(error),
            },
            Message::Finished(result) => shared.finish(result),
        }
        Task::none()
    }

    /// Follows the active job, or the final state of the one last shown.
    pub fn sync(&mut self, view: &EngineView) {
        let active = view.jobs.iter().find(|job| job.state.is_active()).cloned();
        match active {
            Some(job) => {
                if self
                    .progress_job
                    .as_ref()
                    .is_none_or(|current| current.id != job.id)
                {
                    self.show_progress(job);
                } else {
                    self.progress_job = Some(job);
                }
            }
            None => {
                if let Some(previous) = &self.progress_job
                    && let Some(job) = view.jobs.iter().find(|job| job.id == previous.id).cloned()
                {
                    if job.state.is_finished() && self.finished_at.is_none() {
                        self.finished_at = Some(Instant::now());
                    }
                    self.progress_job = Some(job);
                }
            }
        }
    }

    pub fn show_progress(&mut self, job: Job) {
        self.progress_job = Some(job);
        self.progress_visible = true;
        self.finished_at = None;
        self.animation_time = Instant::now();
    }

    fn hide_progress(&mut self) {
        self.progress_visible = false;
        self.animation_time = Instant::now();
    }

    /// The job to show in the progress footer and how much of the footer is
    /// revealed, eased for display.
    pub fn progress(&self) -> Option<(&Job, f32)> {
        let job = self.progress_job.as_ref()?;
        (self.reveal > 0.0).then(|| (job, 1.0 - (1.0 - self.reveal).powi(3)))
    }

    pub fn view<'a>(&'a self, view: &'a EngineView) -> Element<'a, Message> {
        let mut list = column![
            row![
                text("Queue & history").size(26),
                space().width(Fill),
                button("Clear queue")
                    .style(button::secondary)
                    .on_press_maybe((!view.jobs.is_empty()).then_some(Message::Clear))
            ]
            .align_y(Vertical::Center)
        ]
        .spacing(16);
        if self.confirm_clear {
            list = list.push(
                container(
                    column![
                        text("Clear the queue and history?").size(18),
                        text(
                            "Pending faxes will be removed and the active fax will be cancelled. \
                             Prepared documents and SIP profiles are kept."
                        )
                        .size(14),
                        row![
                            button("Keep queue")
                                .style(button::secondary)
                                .on_press(Message::KeepQueue),
                            button("Clear and cancel")
                                .style(button::danger)
                                .on_press(Message::ConfirmClear)
                        ]
                        .spacing(10)
                    ]
                    .spacing(12),
                )
                .padding(18)
                .width(Fill)
                .style(surface),
            );
        }
        if view.jobs.is_empty() {
            list = list.push(text(
                "No faxes yet. Prepare a document to create your first job.",
            ));
        }
        for job in view.jobs.iter() {
            list = list.push(job_row(
                job,
                self.expanded_job == Some(job.id),
                self.confirm_remove == Some(job.id),
            ));
        }
        scrollable(list).height(Fill).into()
    }
}

fn job_row(job: &Job, expanded: bool, confirm_remove: bool) -> Element<'_, Message> {
    let action = match job.state.is_finished() {
        true => button(match job.state {
            JobState::Succeeded { .. } => "Send again",
            _ => "Retry",
        })
        .style(button::secondary)
        .on_press(Message::Retry(job.id)),
        false => button("Cancel")
            .style(button::secondary)
            .on_press(Message::Cancel(job.id)),
    };
    let mut card = column![
        row![
            text(&job.request.destination).size(22),
            space().width(Fill),
            text(format!(
                "{} · {}",
                job.profile.name,
                job.created_at.format("%b %d, %H:%M UTC")
            ))
            .size(12),
            action
        ]
        .spacing(14)
        .align_y(Vertical::Center),
        row![
            text(status(job)).size(15).width(Fill),
            text(page_status(job)).size(13)
        ]
        .spacing(12),
        transfer_bar(job, 5),
        row![
            text("Connection  ›  Calling  ›  Negotiation  ›  Sending  ›  Delivery")
                .size(12)
                .width(Fill),
            // Kept away from the primary action above so it is not hit by accident.
            button("Remove").style(button::text).on_press_maybe(
                (job.state.is_finished() && !confirm_remove).then_some(Message::Remove(job.id))
            ),
            button(match expanded {
                true => "Hide details",
                false => "Details",
            })
            .style(button::text)
            .on_press(Message::Details(job.id))
        ]
        .spacing(4)
        .align_y(Vertical::Center)
    ]
    .spacing(12);
    if expanded {
        for step in &job.steps {
            card = card.push(
                row![
                    text(step.at.format("%H:%M:%S").to_string()).size(12),
                    text(step.stage.to_string()).size(13)
                ]
                .spacing(14),
            );
        }
        card = card.push(text(format!("Requested mode: {}", job.request.mode)).size(12));
    }
    if confirm_remove {
        card = card.push(confirmation(
            "Remove this fax from the history?",
            ("Keep", Message::KeepJob),
            ("Remove", Message::ConfirmRemove(job.id)),
        ));
    }
    container(card)
        .padding(20)
        .width(Fill)
        .style(surface)
        .into()
}

pub fn status(job: &Job) -> String {
    match &job.state {
        JobState::Succeeded { .. } => "Delivered".into(),
        state if state.is_active() => job
            .steps
            .last()
            .map(|s| s.stage.to_string())
            .unwrap_or_else(|| "Setting up connection".into()),
        state => state.to_string(),
    }
}

pub fn page_status(job: &Job) -> String {
    let pages = format!(
        "{} / {} {} confirmed",
        job.state.acknowledged_pages(),
        job.request.document.pages,
        match job.request.document.pages {
            1 => "page",
            _ => "pages",
        }
    );
    if job.page_progress.is_some() {
        format!(
            "{:.0}% transmitted · {pages}",
            (transmitted_fraction(job) * 100.0).floor()
        )
    } else {
        pages
    }
}

pub fn transfer_bar<'a, M: 'a>(job: &'a Job, girth: u32) -> Element<'a, M> {
    progress_bar(0.0..=1.0, progress(job))
        .girth(girth)
        .style(move |theme| progress_style(theme, job))
        .into()
}

fn transmitted_fraction(job: &Job) -> f32 {
    let acknowledged = job.state.acknowledged_pages() as f32;
    let transmitted = job.page_progress.map_or(0.0, |page| {
        page.page as f32 + page.rows as f32 / page.total_rows.max(1) as f32
    });
    (acknowledged.max(transmitted) / job.request.document.pages.max(1) as f32).clamp(0.0, 1.0)
}

fn progress(job: &Job) -> f32 {
    match job.state {
        JobState::Succeeded { .. } => 1.0,
        JobState::Queued => 0.0,
        // Keep completion distinct from transmitting the last row.
        _ => transmitted_fraction(job).min(0.99),
    }
}

fn progress_style(theme: &iced::Theme, job: &Job) -> progress_bar::Style {
    match job.state {
        JobState::Failed { .. } => progress_bar::danger(theme),
        JobState::Cancelled { .. } | JobState::Interrupted => progress_bar::secondary(theme),
        _ => progress_bar::primary(theme),
    }
}
