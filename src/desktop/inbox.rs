//! Received faxes.
use super::{
    Environment, Shared, blocking,
    views::{confirmation, surface, transport_label},
};
use faxe_engine::{ExportStatus, ReceptionOutcome, ReceptionResult, Uuid};
use iced::{
    Element,
    Length::Fill,
    Task,
    widget::{button, column, container, row, scrollable, space, text},
};
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub enum Message {
    Cancel(Uuid),
    RetryExport(Uuid),
    /// Open a delivered PDF, or show it in its folder when the flag is set.
    Open(PathBuf, bool),
    Delete(Uuid),
    ConfirmDelete(Uuid),
    Keep,
    Deleted(Result<(), String>),
    Finished(Result<(), String>),
}

#[derive(Default)]
pub struct State {
    confirm_delete: Option<Uuid>,
}

/// Opens a delivered PDF in its default application, or reveals it in its folder.
pub fn open(path: PathBuf, reveal: bool) -> Task<Message> {
    blocking(
        move || {
            match reveal {
                true => crate::shell::reveal(&path),
                false => crate::shell::open(&path),
            }
            .map_err(|error| format!("Could not open the file in its default application: {error}"))
        },
        Message::Finished,
    )
}

impl State {
    pub fn update(&mut self, message: Message, shared: &mut Shared<'_>) -> Task<Message> {
        match message {
            Message::Cancel(id) => {
                return shared.call(
                    move |engine| async move { engine.cancel_reception(id).await },
                    Message::Finished,
                );
            }
            Message::RetryExport(id) => {
                return shared.call(
                    move |engine| async move { engine.retry_export(id).await },
                    Message::Finished,
                );
            }
            Message::Open(path, reveal) => return open(path, reveal),
            Message::Delete(id) => self.confirm_delete = Some(id),
            Message::Keep => self.confirm_delete = None,
            Message::ConfirmDelete(id) => {
                self.confirm_delete = None;
                return shared.call(
                    move |engine| async move { engine.remove_reception(id).await },
                    Message::Deleted,
                );
            }
            Message::Deleted(result) => {
                *shared.notice = Some(match result {
                    Ok(()) => "Fax removed from the inbox.".into(),
                    Err(error) => super::report_error(error),
                });
            }
            Message::Finished(result) => shared.finish(result),
        }
        Task::none()
    }

    pub fn view<'a>(&'a self, environment: Environment<'a>) -> Element<'a, Message> {
        let Environment { view, ready } = environment;
        let mut list = column![text("Inbox").size(26)].spacing(14);
        if view.inbox.is_empty() {
            list = list.push(text("Incoming faxes will appear here."));
        }
        for fax in view.inbox.iter() {
            let outcome = match &fax.outcome {
                ReceptionOutcome::Receiving => "Receiving".into(),
                ReceptionOutcome::Received => "Received".into(),
                ReceptionOutcome::Interrupted => "Interrupted".into(),
                ReceptionOutcome::Partial { reason } => format!("Partial · {reason}"),
                ReceptionOutcome::Failed { reason } => format!("Failed · {reason}"),
            };
            let mut card = column![
                text(&fax.caller).size(19),
                text(format!("{} · {}", fax.filename_stem, fax.profile_name)).size(12),
                text(outcome),
                text(format!(
                    "{} confirmed page(s) · {} recovered image(s) · {}",
                    fax.confirmed_pages,
                    fax.recovered_pages,
                    fax.transport
                        .map(|mode| format!("Transport: {}", transport_label(mode)))
                        .unwrap_or_else(|| "No media".into())
                ))
                .size(13)
            ]
            .spacing(8);
            if let Some(ReceptionResult::Failed { reason, .. }) = &fax.result {
                card = card.push(text(format!("Call result · {reason}")).size(13));
            }
            card = match &fax.export {
                ExportStatus::Published { path } => card.push(
                    row![
                        button("Open PDF").on_press(Message::Open(path.clone(), false)),
                        button("Show in folder")
                            .style(button::secondary)
                            .on_press(Message::Open(path.clone(), true))
                    ]
                    .spacing(8),
                ),
                ExportStatus::Failed { reason } => card
                    .push(text(format!("Export failed · {reason}")))
                    .push(button("Retry export").on_press(Message::RetryExport(fax.id))),
                ExportStatus::Publishing { error, .. } => card
                    .push(text(
                        error
                            .as_ref()
                            .map(|error| format!("Export failed · {error}"))
                            .unwrap_or_else(|| "Publishing PDF · internal copy retained".into()),
                    ))
                    .push(button("Retry export").on_press(Message::RetryExport(fax.id))),
                ExportStatus::NoContent => {
                    card.push(text("No readable image content was recovered"))
                }
                ExportStatus::Pending if !fax.outcome.is_active() => {
                    card.push(text("Preparing PDF…"))
                }
                _ => card,
            };
            if fax.outcome.is_active() {
                card = card.push(button("Cancel reception").on_press(Message::Cancel(fax.id)));
            } else if self.confirm_delete == Some(fax.id) {
                card = card.push(confirmation(
                    "Delete this fax from the inbox? A PDF already saved to the receive folder is kept.",
                    ("Keep fax", Message::Keep),
                    ("Delete fax", Message::ConfirmDelete(fax.id)),
                ));
            } else {
                // Kept apart from the actions above so it is not hit by accident.
                card = card.push(row![
                    space().width(Fill),
                    button(text("Delete…").size(13))
                        .style(button::text)
                        .on_press_maybe(ready.then_some(Message::Delete(fax.id))),
                ]);
            }
            list = list.push(container(card).padding(16).width(Fill).style(surface));
        }
        scrollable(list).height(Fill).into()
    }
}
