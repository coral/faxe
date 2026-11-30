//! Receive settings: the folder, notifications, and which profile answers.
use super::{Environment, Request, Shared, views::surface};
use faxe_engine::{EngineView, FaxMode, ReceiveSettings, Settings, Uuid};
use iced::{
    Element,
    Length::Fill,
    Task,
    alignment::Vertical,
    widget::{button, checkbox, column, container, pick_list, row, text},
};
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub enum Message {
    Enable(Uuid, bool),
    Folder,
    FolderSelected(Option<PathBuf>),
    Ecm(bool),
    Mode(FaxMode),
    Notifications(bool),
    Configured(Result<(), String>),
    /// Whether to open each received PDF as soon as it is delivered.
    OpenReceived(bool),
}

#[derive(Default)]
pub struct State {
    /// The settings as last edited here, until the engine reports them back.
    draft: Option<ReceiveSettings>,
    /// Edits sent to the engine that it has not answered yet.
    in_flight: u32,
    /// The engine accepted the draft but its view did not show it yet.
    settling: bool,
    open_received: bool,
}

impl State {
    pub fn opens_received(&self) -> bool {
        self.open_received
    }

    /// Adopts the saved preferences once the engine has started.
    pub fn restore(&mut self, settings: &Settings) {
        self.open_received = settings.open_received_faxes;
    }

    /// The settings to show and to base the next edit on.
    fn settings<'a>(&'a self, view: &'a EngineView) -> &'a ReceiveSettings {
        self.draft.as_ref().unwrap_or(&view.receive_settings)
    }

    /// Drops the draft once the engine's view has caught up with it.
    pub fn sync(&mut self, view: &EngineView) {
        if self.in_flight == 0
            && (self.settling || self.draft.as_ref() == Some(&view.receive_settings))
        {
            self.draft = None;
            self.settling = false;
        }
    }

    /// Applies one edit on top of any the engine has not reported back yet,
    /// so that quick successive edits compose instead of reverting each other.
    fn edit(
        &mut self,
        view: &EngineView,
        edit: impl FnOnce(&mut ReceiveSettings),
    ) -> ReceiveSettings {
        let mut settings = self.settings(view).clone();
        edit(&mut settings);
        self.draft = Some(settings.clone());
        self.settling = false;
        settings
    }

    fn configure(
        &mut self,
        shared: &Shared<'_>,
        edit: impl FnOnce(&mut ReceiveSettings),
    ) -> Task<Message> {
        if shared.engine.is_none() {
            return Task::none();
        }
        let settings = self.edit(shared.view, edit);
        self.in_flight += 1;
        shared.call(
            |engine| async move { engine.configure_receiver(settings).await },
            Message::Configured,
        )
    }

    pub fn update(&mut self, message: Message, shared: &mut Shared<'_>) -> Task<Message> {
        match message {
            Message::Enable(id, enabled) => {
                return self.configure(shared, |settings| settings.profile = enabled.then_some(id));
            }
            Message::Ecm(ecm) => return self.configure(shared, |settings| settings.ecm = ecm),
            Message::Mode(mode) => return self.configure(shared, |settings| settings.mode = mode),
            Message::Notifications(notifications) => {
                return self.configure(shared, |settings| settings.notifications = notifications);
            }
            Message::Folder => {
                return Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .pick_folder()
                            .await
                            .map(|folder| folder.path().to_owned())
                    },
                    Message::FolderSelected,
                );
            }
            Message::FolderSelected(folder) => {
                if folder.is_some() {
                    return self.configure(shared, |settings| settings.folder = folder);
                }
            }
            Message::Configured(result) => {
                self.in_flight = self.in_flight.saturating_sub(1);
                match result {
                    Err(error) => {
                        // Later edits were built on this one; fall back to what
                        // the engine actually holds.
                        self.draft = None;
                        self.settling = false;
                        shared.report(error);
                    }
                    Ok(()) if self.in_flight == 0 => {
                        // The engine may answer before it publishes its view.
                        let current = shared.engine.map(|engine| engine.view());
                        match current {
                            Some(view) if Some(&view.receive_settings) == self.draft.as_ref() => {
                                self.draft = None;
                                shared.requests.push(Request::Refresh);
                            }
                            _ => self.settling = self.draft.is_some(),
                        }
                    }
                    Ok(()) => (),
                }
            }
            Message::OpenReceived(open) => {
                self.open_received = open;
                shared.requests.push(Request::SaveSettings);
            }
        }
        Task::none()
    }

    /// The settings that apply whichever profile receives.
    pub fn general<'a>(&'a self, view: &'a EngineView) -> Element<'a, Message> {
        let settings = self.settings(view);
        container(
            column![
                row![
                    column![
                        text("Receive folder"),
                        text(
                            settings
                                .folder
                                .as_ref()
                                .map(|path| path.display().to_string())
                                .unwrap_or_else(|| "Not selected".into())
                        )
                        .size(13)
                    ]
                    .spacing(4)
                    .width(Fill),
                    button("Change folder").on_press(Message::Folder)
                ]
                .spacing(16)
                .align_y(Vertical::Center),
                checkbox(settings.notifications)
                    .label("Desktop notifications")
                    .on_toggle(Message::Notifications),
                checkbox(self.open_received)
                    .label("Open received faxes automatically")
                    .on_toggle(Message::OpenReceived),
            ]
            .spacing(16),
        )
        .padding(18)
        .width(Fill)
        .style(surface)
        .into()
    }

    /// Whether and how the profile in the editor receives faxes.
    pub fn profile<'a>(
        &'a self,
        environment: Environment<'a>,
        profile_id: Uuid,
    ) -> Element<'a, Message> {
        let Environment { view, ready } = environment;
        let settings = self.settings(view);
        let saved_profile = view
            .profiles
            .iter()
            .find(|profile| profile.id == profile_id);
        let enabled = settings.profile == Some(profile_id);
        let can_enable = ready
            && saved_profile.is_some_and(|profile| profile.register)
            && settings.folder.is_some();
        let mut receiving =
            column![
                checkbox(enabled).label("Enable receiving").on_toggle_maybe(
                    (enabled || can_enable)
                        .then_some(move |enabled| Message::Enable(profile_id, enabled))
                )
            ]
            .spacing(10);
        if enabled {
            receiving = receiving
                .push(
                    row![
                        text("Receiving mode").width(Fill),
                        pick_list(FaxMode::ALL, Some(settings.mode), Message::Mode)
                    ]
                    .spacing(16)
                    .align_y(Vertical::Center),
                )
                .push(
                    checkbox(settings.ecm)
                        .label("Error correction (ECM)")
                        .on_toggle(Message::Ecm),
                );
        } else if saved_profile.is_none() {
            receiving = receiving.push(text("Save this profile to enable receiving.").size(13));
        } else if !saved_profile.is_some_and(|profile| profile.register) {
            receiving = receiving
                .push(text("Enable registration and save this profile to receive faxes.").size(13));
        }
        if view.receiver_status.profile == Some(profile_id) {
            receiving = receiving.push(text(view.receiver_status.to_string()).size(13));
        }
        receiving.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_edits_build_on_each_other() {
        let view = EngineView::default();
        let original = view.receive_settings.clone();
        let mut state = State::default();
        let first = state.edit(&view, |settings| settings.ecm = !original.ecm);
        // No view update has arrived in between.
        let second = state.edit(&view, |settings| {
            settings.notifications = !original.notifications
        });
        assert_eq!(first.notifications, original.notifications);
        assert_eq!(second.ecm, !original.ecm);
        assert_eq!(second.notifications, !original.notifications);
        assert_eq!(state.settings(&view), &second);
        // The draft goes once the engine reports the same settings.
        state.sync(&view);
        assert!(state.draft.is_some());
        let caught_up = EngineView {
            receive_settings: second.clone(),
            ..EngineView::default()
        };
        state.sync(&caught_up);
        assert!(state.draft.is_none());
    }
}
