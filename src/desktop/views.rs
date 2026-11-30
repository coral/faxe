//! The window's frame around the sections, and the styles they share.
use super::{App, Message, Tab, history, inbox};
use faxe_engine::{FaxMode, JobState, ReceiverState};
use iced::{
    Element,
    Length::{Fill, FillPortion},
    alignment::Vertical,
    widget::{button, column, container, row, rule, scrollable, space, text},
    window,
};

impl App {
    pub fn view(&self, _window: window::Id) -> Element<'_, Message> {
        let environment = self.environment();
        let mut navigation = row![
            text("FAXE").size(30).font(iced::Font {
                weight: iced::font::Weight::Bold,
                ..Default::default()
            }),
            space().width(28),
            nav("New fax", Tab::Compose, self.tab),
            nav("Queue & history", Tab::History, self.tab),
        ]
        .spacing(8)
        .align_y(Vertical::Center);
        if self.snapshot.receive_settings.profile.is_some() {
            navigation = navigation.push(nav("Inbox", Tab::Inbox, self.tab));
        }
        navigation = navigation
            .push(nav("Settings", Tab::Settings, self.tab))
            .push(space().width(Fill))
            .push(
                button(text(self.receiver_label()).size(13))
                    .style(button::text)
                    .on_press(Message::Tab(Tab::Settings)),
            );
        let mut content = column![navigation, rule::horizontal(1)].spacing(18);
        if !self.snapshot.sending_available {
            content = content.push(
                container(text(
                    "Fax engine unavailable. Resolve the startup error before sending.",
                ))
                .padding(12)
                .width(Fill)
                .style(container::rounded_box),
            );
        }
        if let Some(notice) = &self.notice {
            content = content.push(text(notice).size(14));
        }
        content = content.push(match self.tab {
            Tab::Compose => self.compose.view(environment).map(Message::Compose),
            Tab::History => self.history.view(&self.snapshot).map(Message::History),
            Tab::Inbox => self.inbox.view(environment).map(Message::Inbox),
            Tab::Settings => self.settings(),
        });
        if let Some((job, revealed)) = self.history.progress() {
            let footer = column![
                row![
                    text(format!("Sending · {}", job.request.destination)).size(18),
                    space().width(Fill),
                    button("View queue")
                        .style(button::text)
                        .on_press(Message::Tab(Tab::History)),
                    button("×")
                        .style(button::text)
                        .on_press(Message::History(history::Message::DismissProgress))
                ]
                .align_y(Vertical::Center),
                row![
                    text(match job.state {
                        JobState::Failed { .. } => "Fax failed · view queue for details".into(),
                        _ => history::status(job),
                    })
                    .size(14)
                    .width(Fill),
                    text(history::page_status(job)).size(13)
                ]
                .spacing(12),
                history::transfer_bar(job, 6),
            ]
            .spacing(9);
            content = content.push(
                scrollable(
                    container(footer)
                        .padding(16)
                        .width(Fill)
                        .height(124)
                        .style(surface),
                )
                .height(124.0 * revealed)
                .width(Fill)
                .direction(scrollable::Direction::Vertical(
                    scrollable::Scrollbar::new().width(0).scroller_width(0),
                )),
            );
        }
        if let Some(fax) = self
            .snapshot
            .inbox
            .iter()
            .find(|fax| fax.outcome.is_active())
        {
            content = content.push(
                container(
                    row![
                        column![
                            text(format!("Receiving · {}", fax.caller)).size(18),
                            text(format!(
                                "{} received page(s) · {}",
                                fax.confirmed_pages,
                                fax.transport
                                    .map(|mode| format!("Transport: {}", transport_label(mode)))
                                    .unwrap_or_else(|| "Negotiating fax".into())
                            ))
                            .size(14)
                        ]
                        .spacing(8)
                        .width(Fill),
                        button("Inbox")
                            .style(button::text)
                            .on_press(Message::Tab(Tab::Inbox)),
                        button("Cancel")
                            .style(button::secondary)
                            .on_press(Message::Inbox(inbox::Message::Cancel(fax.id)))
                    ]
                    .spacing(12)
                    .align_y(Vertical::Center),
                )
                .padding(16)
                .width(Fill)
                .style(surface),
            );
        }
        container(content)
            .padding(24)
            .width(Fill)
            .height(Fill)
            .into()
    }

    fn settings(&self) -> Element<'_, Message> {
        let environment = self.environment();
        let editor = column![
            self.profiles.heading().map(Message::Profiles),
            self.receive
                .profile(environment, self.profiles.editing())
                .map(Message::Receive),
            self.profiles.fields(environment).map(Message::Profiles),
        ]
        .spacing(12)
        .max_width(620);
        let settings = column![
            text("Settings").size(26),
            self.receive.general(&self.snapshot).map(Message::Receive),
            rule::horizontal(1),
            row![
                container(self.profiles.list(&self.snapshot).map(Message::Profiles))
                    .width(FillPortion(1)),
                container(editor).width(FillPortion(3))
            ]
            .spacing(30),
            rule::horizontal(1),
            button("Acknowledgments")
                .style(button::text)
                .on_press(Message::Acknowledgments)
        ]
        .spacing(22);
        scrollable(settings).height(Fill).into()
    }

    fn receiver_label(&self) -> String {
        let status = &self.snapshot.receiver_status;
        let profile = self
            .snapshot
            .profiles
            .iter()
            .find(|profile| Some(profile.id) == status.profile);
        let label = if matches!(status.state, ReceiverState::Error { .. }) {
            "Error".into()
        } else {
            status.to_string()
        };
        match profile {
            Some(profile) => format!("{label} · {}", profile.name),
            None => label,
        }
    }
}

/// An inline second step for a destructive action.
pub fn confirmation<'a, M: Clone + 'a>(
    question: &'a str,
    keep: (&'a str, M),
    proceed: (&'a str, M),
) -> Element<'a, M> {
    row![
        text(question).size(14).width(Fill),
        button(text(keep.0).size(13))
            .style(button::secondary)
            .on_press(keep.1),
        button(text(proceed.0).size(13))
            .style(button::danger)
            .on_press(proceed.1),
    ]
    .spacing(10)
    .align_y(Vertical::Center)
    .into()
}

pub fn surface(_: &iced::Theme) -> container::Style {
    container::Style {
        background: Some(iced::color!(0x31363F).into()),
        border: iced::border::rounded(12),
        ..Default::default()
    }
}

fn list_item(theme: &iced::Theme, state: button::Status, selected: bool) -> button::Style {
    let mut style = button::text(theme, state);
    style.text_color = iced::color!(0xEEEEEE);
    if selected || matches!(state, button::Status::Hovered) {
        style.background = Some(iced::color!(0x31363F).into());
    }
    if selected {
        style.border = iced::Border {
            color: iced::color!(0x76ABAE),
            width: 1.0,
            radius: 8.into(),
        };
    }
    style
}

pub fn transport_label(mode: FaxMode) -> &'static str {
    match mode {
        FaxMode::G711 => "G.711",
        FaxMode::T38 => "T.38",
        FaxMode::Auto => "Auto",
    }
}

fn nav(label: &'static str, tab: Tab, current: Tab) -> Element<'static, Message> {
    button(label)
        .padding([10, 14])
        .style(move |theme, state| list_item(theme, state, tab == current))
        .on_press(Message::Tab(tab))
        .into()
}
