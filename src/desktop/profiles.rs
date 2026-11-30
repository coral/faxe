//! SIP profiles and the editor for one of them.
use super::{Environment, Request, Shared, views::confirmation};
use crate::credentials::SecretEdit;
use faxe_engine::{EngineView, FaxMode, Password, SipProfile, SipTransport, Uuid};
use iced::{
    Element,
    Length::Fill,
    Task,
    alignment::Vertical,
    widget::{button, checkbox, column, container, pick_list, row, rule, space, text, text_input},
};

#[derive(Debug, Clone)]
pub enum Message {
    Edit(Edit),
    Save,
    Saved(u64, Result<(), String>),
    Delete(Uuid),
    ConfirmDelete(Uuid),
    Keep,
    Removed(Uuid, Result<(), String>),
}

/// A change to what the editor shows.
#[derive(Debug, Clone)]
pub enum Edit {
    New,
    Open(SipProfile),
    Name(String),
    Server(String),
    Port(String),
    Transport(SipTransport),
    Username(String),
    AuthUsername(String),
    Password(SecretEdit),
    Register(bool),
    Proxy(String),
    Station(String),
    AutomaticNat(bool),
    Stun(String),
    AudioPlayoutDelay(String),
    SendingMode(FaxMode),
}

#[derive(Default)]
pub struct State {
    editor: Editor,
    saving: bool,
    /// Counts edits, so a finished save can tell whether the editor still
    /// holds what was saved.
    revision: u64,
    confirm_delete: Option<Uuid>,
}

struct Editor {
    id: Uuid,
    name: String,
    server: String,
    port: String,
    transport: SipTransport,
    username: String,
    auth_username: String,
    password: SecretEdit,
    register: bool,
    proxy: String,
    station: String,
    automatic_nat: bool,
    stun: String,
    audio_playout_delay_ms: String,
    sending_mode: FaxMode,
}

impl Default for Editor {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4(),
            name: String::new(),
            server: String::new(),
            port: "5060".into(),
            transport: SipTransport::Udp,
            username: String::new(),
            auth_username: String::new(),
            password: SecretEdit(String::new()),
            register: true,
            proxy: String::new(),
            station: "Faxe".into(),
            automatic_nat: true,
            stun: String::new(),
            audio_playout_delay_ms: "200".into(),
            sending_mode: FaxMode::Auto,
        }
    }
}

impl From<SipProfile> for Editor {
    fn from(profile: SipProfile) -> Self {
        Self {
            id: profile.id,
            name: profile.name,
            server: profile.server,
            port: profile.port.to_string(),
            transport: profile.transport,
            username: profile.username,
            auth_username: profile.auth_username.unwrap_or_default(),
            password: SecretEdit(String::new()),
            register: profile.register,
            proxy: profile.outbound_proxy.unwrap_or_default(),
            station: profile.station_id,
            automatic_nat: profile.automatic_nat,
            stun: profile.stun_server.unwrap_or_default(),
            audio_playout_delay_ms: profile.audio_playout_delay_ms.to_string(),
            sending_mode: profile.sending_mode,
        }
    }
}

impl Editor {
    fn apply(&mut self, edit: Edit) {
        match edit {
            Edit::New => *self = Self::default(),
            Edit::Open(profile) => *self = profile.into(),
            Edit::Name(value) => self.name = value,
            Edit::Server(value) => self.server = value,
            Edit::Port(value) => self.port = value,
            Edit::Transport(value) => {
                if self.port == self.transport.default_port().to_string() {
                    self.port = value.default_port().to_string();
                }
                self.transport = value;
            }
            Edit::Username(value) => self.username = value,
            Edit::AuthUsername(value) => self.auth_username = value,
            Edit::Password(value) => self.password = value,
            Edit::Register(value) => self.register = value,
            Edit::Proxy(value) => self.proxy = value,
            Edit::Station(value) => self.station = value,
            Edit::AutomaticNat(value) => self.automatic_nat = value,
            Edit::Stun(value) => self.stun = value,
            Edit::AudioPlayoutDelay(value) => self.audio_playout_delay_ms = value,
            Edit::SendingMode(mode) => self.sending_mode = mode,
        }
    }

    fn profile(&self) -> Result<SipProfile, String> {
        let profile = SipProfile {
            id: self.id,
            name: self.name.trim().into(),
            server: self.server.trim().into(),
            port: self
                .port
                .parse()
                .map_err(|_| "Enter a valid SIP port".to_owned())?,
            transport: self.transport,
            username: self.username.trim().into(),
            auth_username: nonempty(&self.auth_username),
            register: self.register,
            outbound_proxy: nonempty(&self.proxy),
            station_id: self.station.clone(),
            automatic_nat: self.automatic_nat,
            stun_server: nonempty(&self.stun),
            audio_playout_delay_ms: self
                .audio_playout_delay_ms
                .parse()
                .map_err(|_| "Enter an audio receive delay from 40 to 1000 ms".to_owned())?,
            sending_mode: self.sending_mode,
        };
        profile.validate().map_err(|e| e.to_string())?;
        Ok(profile)
    }
}

fn nonempty(value: &str) -> Option<String> {
    match value.trim() {
        "" => None,
        value => Some(value.into()),
    }
}

impl State {
    /// The profile in the editor, which need not have been saved yet.
    pub fn editing(&self) -> Uuid {
        self.editor.id
    }

    /// Shows a saved profile in the editor.
    pub fn open(&mut self, profile: SipProfile) {
        self.edit(Edit::Open(profile));
    }

    fn edit(&mut self, edit: Edit) {
        self.revision += 1;
        self.editor.apply(edit);
    }

    pub fn update(&mut self, message: Message, shared: &mut Shared<'_>) -> Task<Message> {
        match message {
            Message::Edit(edit) => self.edit(edit),
            Message::Save if self.saving => (),
            Message::Save => match self.editor.profile() {
                Ok(profile) => {
                    if shared.engine.is_some() {
                        self.saving = true;
                        let revision = self.revision;
                        let password = self.editor.password.clone();
                        return shared.call(
                            |engine| async move {
                                let password =
                                    (!password.0.is_empty()).then(|| Password::new(password.0));
                                engine.save_profile_with_password(profile, password).await
                            },
                            move |result| Message::Saved(revision, result),
                        );
                    }
                }
                Err(error) => shared.report(error),
            },
            Message::Saved(revision, result) => {
                self.saving = false;
                if revision == self.revision && result.is_ok() {
                    self.editor.password.0.clear();
                }
                *shared.notice = Some(match result {
                    Ok(()) => "SIP profile saved.".into(),
                    Err(error) => super::report_error(error),
                });
                // The first profile saved becomes the default one.
                shared.requests.push(Request::SaveSettings);
            }
            Message::Delete(id) => self.confirm_delete = Some(id),
            Message::Keep => self.confirm_delete = None,
            Message::ConfirmDelete(id) => {
                self.confirm_delete = None;
                return shared.call(
                    move |engine| async move { engine.remove_profile(id).await },
                    move |result| Message::Removed(id, result),
                );
            }
            Message::Removed(id, result) => match result {
                Ok(()) => {
                    *shared.notice = Some("SIP profile deleted.".into());
                    if self.editor.id == id {
                        let next = shared
                            .view
                            .profiles
                            .iter()
                            .find(|profile| profile.id != id)
                            .cloned();
                        self.edit(next.map_or(Edit::New, Edit::Open));
                    }
                    // The default profile may have been the deleted one.
                    shared.requests.push(Request::Refresh);
                    shared.requests.push(Request::SaveSettings);
                }
                Err(error) => shared.report(error),
            },
        }
        Task::none()
    }

    /// The saved profiles, with the one being edited marked.
    pub fn list<'a>(&'a self, view: &'a EngineView) -> Element<'a, Message> {
        let mut list = column![].spacing(0);
        for profile in view.profiles.iter() {
            let selected = self.editor.id == profile.id;
            list = list.push(
                button(
                    row![
                        container(space().width(3).height(36)).style(move |_| container::Style {
                            background: selected.then(|| iced::color!(0x76ABAE).into()),
                            ..Default::default()
                        }),
                        column![
                            text(&profile.name).size(16),
                            text(format!("{} · {}", profile.server, profile.transport)).size(12)
                        ]
                        .spacing(5)
                        .width(Fill)
                    ]
                    .spacing(12)
                    .align_y(Vertical::Center),
                )
                .width(Fill)
                .padding(14)
                .style(move |theme, state| {
                    let mut style = button::text(theme, state);
                    style.text_color = iced::color!(0xEEEEEE);
                    style.background = (selected || matches!(state, button::Status::Hovered))
                        .then(|| iced::color!(0x31363F).into());
                    style.border = iced::Border::default();
                    style
                })
                .on_press(Message::Edit(Edit::Open(profile.clone()))),
            );
        }
        column![
            text("SIP profiles").size(20),
            button("New profile").on_press(Message::Edit(Edit::New)),
            list
        ]
        .spacing(12)
        .into()
    }

    /// The top of the editor, above the profile's receive settings.
    pub fn heading(&self) -> Element<'_, Message> {
        column![
            text(match self.editor.name.is_empty() {
                true => "New SIP profile",
                false => &self.editor.name,
            })
            .size(24),
            row![
                text("Sending mode").width(Fill),
                pick_list(FaxMode::ALL, Some(self.editor.sending_mode), |mode| {
                    edit(Edit::SendingMode(mode))
                })
            ]
            .spacing(16)
            .align_y(Vertical::Center),
        ]
        .spacing(12)
        .into()
    }

    /// The rest of the editor, below the profile's receive settings.
    pub fn fields<'a>(&'a self, environment: Environment<'a>) -> Element<'a, Message> {
        let Environment { view, ready } = environment;
        let editor = &self.editor;
        let saved = view.profiles.iter().any(|profile| profile.id == editor.id);
        let confirm_delete = saved && self.confirm_delete == Some(editor.id);
        let mut fields = column![
            row![
                text("Audio receive delay (ms)").width(Fill),
                text_input("200", &editor.audio_playout_delay_ms)
                    .on_input(|value| edit(Edit::AudioPlayoutDelay(value)))
                    .width(90)
            ]
            .spacing(16)
            .align_y(Vertical::Center),
            text(
                "40–1000 ms. A larger delay helps G.711 fax tolerate uneven packet arrival. \
                 Applies to sending and receiving."
            )
            .size(13),
            rule::horizontal(1),
            text("Connection").size(14),
            text_input("Profile name", &editor.name).on_input(|value| edit(Edit::Name(value))),
            row![
                text_input("SIP server hostname or IP", &editor.server)
                    .on_input(|value| edit(Edit::Server(value))),
                text_input("Port", &editor.port)
                    .on_input(|value| edit(Edit::Port(value)))
                    .width(90),
                pick_list(SipTransport::ALL, Some(editor.transport), |value| {
                    edit(Edit::Transport(value))
                })
            ]
            .spacing(8),
            text_input("SIP username / local identity", &editor.username)
                .on_input(|value| edit(Edit::Username(value))),
            text_input("Authentication username (optional)", &editor.auth_username)
                .on_input(|value| edit(Edit::AuthUsername(value))),
            text_input("Password (blank keeps existing)", &editor.password.0)
                .secure(true)
                .on_input(|value| edit(Edit::Password(SecretEdit(value)))),
            checkbox(editor.register)
                .label("Register with this server")
                .on_toggle(|value| edit(Edit::Register(value))),
            text("Leave registration off for an IP-authenticated PBX route.").size(14),
            checkbox(editor.automatic_nat)
                .label("Automatic NAT handling")
                .on_toggle(|value| edit(Edit::AutomaticNat(value))),
            text_input("STUN server host:port (optional)", &editor.stun)
                .on_input(|value| edit(Edit::Stun(value))),
            text_input("Outbound proxy sip: URI (optional)", &editor.proxy)
                .on_input(|value| edit(Edit::Proxy(value))),
            text_input(
                "Fax station ID (up to 20 ASCII characters)",
                &editor.station
            )
            .on_input(|value| edit(Edit::Station(value))),
            text(
                "TLS uses the system trust store and verifies the server certificate. \
                 Fax media is not encrypted by SIP TLS."
            )
            .size(13),
            row![
                // Kept apart from saving so it is not hit by accident.
                button(text("Delete profile…").size(13))
                    .style(button::text)
                    .on_press_maybe(
                        (saved && ready && !self.saving && !confirm_delete)
                            .then_some(Message::Delete(editor.id))
                    ),
                space().width(Fill),
                button(match self.saving {
                    true => "Saving…",
                    false => "Save profile",
                })
                .on_press_maybe(
                    (!self.saving && ready && editor.profile().is_ok()).then_some(Message::Save)
                )
            ]
            .align_y(Vertical::Center),
        ]
        .spacing(12);
        if confirm_delete {
            fields = fields.push(confirmation(
                "Delete this profile, its saved destinations and its stored password?",
                ("Keep profile", Message::Keep),
                ("Delete profile", Message::ConfirmDelete(editor.id)),
            ));
        }
        fields.into()
    }
}

fn edit(edit: Edit) -> Message {
    Message::Edit(edit)
}
