//! New fax: documents, tone options with their live preview, and the destination.
use super::{Environment, Request, Shared, blocking, views::surface};
use faxe_engine::{
    Binarization, Cancellation, Destination, DocumentInput, DocumentOptions, EngineView,
    FaxRequest, Job, PaperSize, PreparedDocument, PreviewSource, Resolution, Settings, SipProfile,
    Uuid,
};
use iced::{
    Element,
    Length::{Fill, FillPortion},
    Subscription, Task,
    alignment::Vertical,
    widget::{
        button, column, container, image, pick_list, row, rule, scrollable, slider, space, text,
        text_input,
    },
};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Debug, Clone)]
pub enum Message {
    Browse,
    Files(Vec<PathBuf>),
    #[cfg(target_os = "windows")]
    FilesPicked(Result<Vec<PathBuf>, String>),
    Remove(usize),
    Move(usize, isize),
    Destination(String),
    DestinationName(String),
    NameDestination(bool),
    ManageDestinations(bool),
    SaveDestination,
    DestinationSaved(Result<(), String>),
    UseDestination(Uuid),
    RemoveDestination(Uuid),
    DestinationRemoved(Result<(), String>),
    Profile(SipProfile),
    Paper(PaperSize),
    Resolution(Resolution),
    Binarization(Binarization),
    Contrast(i16),
    ContrastSettled(u64),
    ApplyContrast,
    Prepare,
    Prepared(u64, Result<PreparedDocument, String>),
    CancelPreparation,
    Preview(u32),
    PreviewSourceLoaded(Uuid, u32, Result<Arc<PreviewSource>, String>),
    TonePreviewLoaded(Uuid, u32, u64, Result<image::Handle, String>),
    Enqueue,
    Enqueued(Result<Box<Job>, String>),
}

pub struct State {
    /// Identifies the latest preparation; results of older ones are dropped.
    operation: u64,
    paths: Vec<PathBuf>,
    selected_profile: Option<SipProfile>,
    destination: String,
    destination_name: String,
    naming_destination: bool,
    managing_destinations: bool,
    saving_destination: bool,
    options: DocumentOptions,
    prepared: Option<PreparedDocument>,
    preparing: Option<Cancellation>,
    preview: u32,
    preview_image: Option<image::Handle>,
    preview_source: Option<Arc<PreviewSource>>,
    preview_revision: u64,
    preview_displayed_revision: u64,
    preview_rendering: bool,
    contrast_change: Option<(Instant, u64)>,
    contrast_apply_pending: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            operation: 0,
            paths: Vec::new(),
            selected_profile: None,
            destination: String::new(),
            destination_name: String::new(),
            naming_destination: false,
            managing_destinations: false,
            saving_destination: false,
            options: DocumentOptions::default(),
            prepared: None,
            preparing: None,
            preview: 1,
            preview_image: None,
            preview_source: None,
            preview_revision: 0,
            preview_displayed_revision: 0,
            preview_rendering: false,
            contrast_change: None,
            contrast_apply_pending: false,
        }
    }
}

impl State {
    pub fn options(&self) -> DocumentOptions {
        self.options
    }

    /// The profile new faxes are sent through.
    pub fn profile(&self) -> Option<&SipProfile> {
        self.selected_profile.as_ref()
    }

    /// Adopts the saved preferences once the engine has started.
    pub fn restore(&mut self, settings: &Settings, view: &EngineView) {
        self.options = settings.document_options;
        self.selected_profile = view
            .profiles
            .iter()
            .find(|profile| Some(profile.id) == settings.default_profile)
            .cloned()
            .or_else(|| view.profiles.first().cloned());
    }

    /// Follows changes to the profiles and saved destinations.
    pub fn sync(&mut self, view: &EngineView) {
        if let Some(selected) = &self.selected_profile {
            self.selected_profile = view
                .profiles
                .iter()
                .find(|profile| profile.id == selected.id)
                .cloned();
        }
        if view.destinations.is_empty() {
            self.managing_destinations = false;
        }
        if self.selected_profile.is_none() {
            self.selected_profile = view.profiles.first().cloned();
        }
    }

    /// Stops work in progress when the application quits.
    pub fn abort(&mut self) {
        self.operation += 1;
        if let Some(cancellation) = &self.preparing {
            cancellation.cancel();
        }
    }

    pub fn subscription(&self) -> Subscription<Message> {
        match self.contrast_change {
            Some(change) => Subscription::run_with(change, |&(at, revision)| {
                iced::futures::stream::once(async move {
                    tokio::time::sleep_until((at + Duration::from_millis(350)).into()).await;
                    Message::ContrastSettled(revision)
                })
            }),
            None => Subscription::none(),
        }
    }

    pub fn update(&mut self, message: Message, shared: &mut Shared<'_>) -> Task<Message> {
        match message {
            Message::Browse => {
                #[cfg(target_os = "windows")]
                if windows::ApplicationModel::Package::Current().is_ok()
                    && let Some(window) = shared.window
                {
                    return crate::windows_picker::documents(window).map(Message::FilesPicked);
                }
                return Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .add_filter("Fax documents", &["pdf", "jpg", "jpeg", "png"])
                            .pick_files()
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .map(|file| file.path().to_owned())
                            .collect()
                    },
                    Message::Files,
                );
            }
            Message::Files(paths) => {
                if self.preparing.is_none() && !paths.is_empty() {
                    self.paths.extend(paths);
                    self.invalidate_document();
                }
            }
            #[cfg(target_os = "windows")]
            Message::FilesPicked(result) => match result {
                Ok(paths) => return self.update(Message::Files(paths), shared),
                Err(error) => shared.report(error),
            },
            Message::Remove(index) => {
                if self.preparing.is_none() && index < self.paths.len() {
                    self.paths.remove(index);
                    self.invalidate_document();
                }
            }
            Message::Move(index, offset) => {
                if let Some(target) = index.checked_add_signed(offset)
                    && self.preparing.is_none()
                    && index < self.paths.len()
                    && target < self.paths.len()
                {
                    self.paths.swap(index, target);
                    self.invalidate_document();
                }
            }
            Message::Destination(value) => self.destination = value,
            Message::DestinationName(value) => self.destination_name = value,
            Message::ManageDestinations(managing) => {
                self.managing_destinations = managing;
                if managing && !self.saving_destination {
                    self.naming_destination = false;
                }
            }
            Message::NameDestination(naming) => {
                if !self.saving_destination {
                    self.naming_destination = naming;
                    self.destination_name.clear();
                    if naming {
                        self.managing_destinations = false;
                        return iced::widget::operation::focus("destination-name");
                    }
                }
            }
            Message::SaveDestination => {
                if self.can_save_destination(shared.engine.is_some(), shared.view)
                    && let Some(profile) = &self.selected_profile
                {
                    self.saving_destination = true;
                    let destination = Destination {
                        id: Uuid::new_v4(),
                        name: self.destination_name.trim().into(),
                        address: self.destination.trim().into(),
                        profile_id: profile.id,
                    };
                    return shared.call(
                        |engine| async move { engine.save_destination(destination).await },
                        Message::DestinationSaved,
                    );
                }
            }
            Message::DestinationSaved(result) => {
                self.saving_destination = false;
                *shared.notice = Some(match result {
                    Ok(()) => {
                        self.naming_destination = false;
                        self.destination_name.clear();
                        "Destination saved.".into()
                    }
                    Err(error) => super::report_error(error),
                });
            }
            Message::RemoveDestination(id) => {
                return shared.call(
                    move |engine| async move { engine.remove_destination(id).await },
                    Message::DestinationRemoved,
                );
            }
            Message::DestinationRemoved(result) => {
                *shared.notice = Some(match result {
                    Ok(()) => "Saved destination removed.".into(),
                    Err(error) => super::report_error(error),
                });
            }
            Message::UseDestination(id) => {
                if let Some(destination) = shared
                    .view
                    .destinations
                    .iter()
                    .find(|destination| destination.id == id)
                {
                    self.managing_destinations = false;
                    if !self.saving_destination {
                        self.naming_destination = false;
                        self.destination_name.clear();
                    }
                    self.destination = destination.address.clone();
                    self.selected_profile = shared
                        .view
                        .profiles
                        .iter()
                        .find(|profile| profile.id == destination.profile_id)
                        .cloned();
                    shared.requests.push(Request::SaveSettings);
                }
            }
            Message::Profile(profile) => {
                self.selected_profile = Some(profile);
                shared.requests.push(Request::SaveSettings);
            }
            Message::Paper(value) => {
                if self.preparing.is_none() {
                    self.options.paper = value;
                    self.invalidate_document();
                    shared.requests.push(Request::SaveSettings);
                }
            }
            Message::Resolution(value) => {
                if self.preparing.is_none() {
                    self.options.resolution = value;
                    self.invalidate_document();
                    shared.requests.push(Request::SaveSettings);
                }
            }
            Message::Binarization(value) => {
                if self.preparing.is_none() || self.prepared.is_some() {
                    self.options.binarization = value;
                    let preview = self.refresh_preview();
                    let apply = self.update(Message::ApplyContrast, shared);
                    return Task::batch([preview, apply]);
                }
            }
            Message::Contrast(value) => {
                if self.preparing.is_none() || self.prepared.is_some() {
                    self.options.contrast = value.clamp(-100, 100);
                    let preview = self.refresh_preview();
                    self.contrast_change = Some((Instant::now(), self.preview_revision));
                    return preview;
                }
            }
            Message::ContrastSettled(revision) => {
                if self
                    .contrast_change
                    .is_some_and(|(_, current)| current == revision)
                {
                    return self.update(Message::ApplyContrast, shared);
                }
            }
            Message::ApplyContrast => {
                self.contrast_change = None;
                shared.requests.push(Request::SaveSettings);
                if self.preparing.is_some() && self.prepared.is_some() {
                    self.contrast_apply_pending = true;
                } else if self
                    .prepared
                    .as_ref()
                    .is_some_and(|document| document.options != self.options)
                {
                    return self.update(Message::Prepare, shared);
                }
            }
            Message::Prepare => {
                if self.preparing.is_none() && shared.engine.is_some() {
                    let cancellation = Cancellation::default();
                    self.operation += 1;
                    let operation = self.operation;
                    self.preparing = Some(cancellation.clone());
                    let original = self.prepared.as_ref().map(|document| document.id);
                    *shared.notice = None;
                    let input = DocumentInput {
                        paths: self.paths.clone(),
                        options: self.options,
                    };
                    return shared.call(
                        move |engine| async move {
                            match original {
                                Some(id) => {
                                    engine
                                        .adjust_document(id, input.options, cancellation)
                                        .await
                                }
                                None => engine.prepare(input, cancellation).await,
                            }
                        },
                        move |result| Message::Prepared(operation, result),
                    );
                }
            }
            Message::Prepared(operation, result) => {
                if operation != self.operation {
                    return Task::none();
                }
                self.preparing = None;
                let apply_pending = std::mem::take(&mut self.contrast_apply_pending);
                match result {
                    Ok(document) => {
                        let adjusting = self.prepared.is_some();
                        self.prepared = Some(document);
                        let preview = if adjusting && self.preview_source.is_some() {
                            // The cached grayscale page is unchanged by tone edits.
                            self.refresh_preview()
                        } else {
                            if !adjusting {
                                self.preview = 1;
                            }
                            self.load_preview(shared)
                        };
                        let apply = if apply_pending {
                            self.update(Message::ApplyContrast, shared)
                        } else {
                            Task::none()
                        };
                        return Task::batch([preview, apply]);
                    }
                    Err(error) => shared.report(error),
                }
            }
            Message::CancelPreparation => {
                self.contrast_apply_pending = false;
                self.contrast_change = None;
                if let Some(cancellation) = &self.preparing {
                    cancellation.cancel();
                }
            }
            Message::Preview(page) => {
                self.preview = page;
                return self.load_preview(shared);
            }
            Message::PreviewSourceLoaded(id, page, result) => {
                if self.prepared.as_ref().is_some_and(|d| d.id == id) && self.preview == page {
                    match result {
                        Ok(source) => {
                            self.preview_source = Some(source);
                            return self.refresh_preview();
                        }
                        Err(error) => {
                            tracing::error!(document_id = %id, page, %error, "Document preview failed");
                            shared.report(error);
                        }
                    }
                }
            }
            Message::TonePreviewLoaded(id, page, revision, result) => {
                self.preview_rendering = false;
                let current_page = self
                    .prepared
                    .as_ref()
                    .is_some_and(|document| document.id == id)
                    && self.preview == page;
                if current_page && revision > self.preview_displayed_revision {
                    match result {
                        Ok(image) => {
                            self.preview_image = Some(image);
                            self.preview_displayed_revision = revision;
                        }
                        Err(error) if revision == self.preview_revision => shared.report(error),
                        Err(_) => (),
                    }
                }
                // Show each newer completed frame while coalescing to the latest
                // setting. Requiring an exact revision would starve Photo previews
                // when slider events arrive faster than a frame can be rendered.
                if !current_page || revision != self.preview_revision {
                    return self.render_preview();
                }
            }
            Message::Enqueue => {
                if let (Some(profile), Some(document)) = (&self.selected_profile, &self.prepared)
                    && self.preparing.is_none()
                    && document.options == self.options
                {
                    let request = FaxRequest {
                        profile_id: profile.id,
                        destination: self.destination.trim().into(),
                        mode: profile.sending_mode,
                        document: document.clone(),
                    };
                    return shared.call(
                        |engine| async move { engine.enqueue(request).await },
                        |result| Message::Enqueued(result.map(Box::new)),
                    );
                }
            }
            Message::Enqueued(result) => match result {
                Ok(job) => {
                    shared.requests.push(Request::ShowProgress(job));
                    *shared.notice = None;
                }
                Err(error) => shared.report(error),
            },
        }
        Task::none()
    }

    fn load_preview(&mut self, shared: &Shared<'_>) -> Task<Message> {
        self.preview_image = None;
        self.preview_source = None;
        self.preview_revision += 1;
        self.preview_displayed_revision = self.preview_revision;
        let (Some(engine), Some(document)) = (shared.engine.cloned(), self.prepared.as_ref())
        else {
            return Task::none();
        };
        let id = document.id;
        let page = self.preview;
        blocking(
            move || {
                engine
                    .documents()
                    .preview_source(id, page)
                    .map(Arc::new)
                    .map_err(|error| error.to_string())
            },
            move |result| Message::PreviewSourceLoaded(id, page, result),
        )
    }

    fn invalidate_document(&mut self) {
        self.prepared = None;
        self.preview_source = None;
        self.preview_image = None;
        self.preview_revision += 1;
        self.preview_displayed_revision = self.preview_revision;
        self.contrast_change = None;
        self.contrast_apply_pending = false;
    }

    fn refresh_preview(&mut self) -> Task<Message> {
        self.preview_revision += 1;
        self.render_preview()
    }

    fn render_preview(&mut self) -> Task<Message> {
        if self.preview_rendering {
            return Task::none();
        }
        let (Some(document), Some(source)) = (&self.prepared, self.preview_source.clone()) else {
            return Task::none();
        };
        self.preview_rendering = true;
        let (id, page, revision) = (document.id, self.preview, self.preview_revision);
        let options = self.options;
        blocking(
            move || {
                let preview = source
                    .render(options.binarization, options.contrast)
                    .map_err(|error| error.to_string())?;
                Ok(image::Handle::from_rgba(
                    preview.width,
                    preview.height,
                    preview.pixels,
                ))
            },
            move |result| Message::TonePreviewLoaded(id, page, revision, result),
        )
    }

    fn saved_destination<'a>(&self, view: &'a EngineView) -> Option<&'a Destination> {
        let profile = self.selected_profile.as_ref()?;
        view.destinations.iter().find(|destination| {
            destination.profile_id == profile.id && destination.address == self.destination.trim()
        })
    }

    fn can_save_destination(&self, ready: bool, view: &EngineView) -> bool {
        ready
            && self.selected_profile.is_some()
            && !self.destination.trim().is_empty()
            && !self.destination_name.trim().is_empty()
            && self.saved_destination(view).is_none()
            && !self.saving_destination
    }

    pub fn view<'a>(&'a self, environment: Environment<'a>) -> Element<'a, Message> {
        let mut attachments = column![
            text("Documents").size(24),
            text("Drop PDFs, JPEGs or PNGs here. Files send in the order below.").size(14)
        ]
        .spacing(10);
        for (index, path) in self.paths.iter().enumerate() {
            attachments = attachments.push(
                row![
                    text(format!(
                        "{}. {}",
                        index + 1,
                        path.file_name().unwrap_or_default().to_string_lossy()
                    ))
                    .width(Fill),
                    button("↑").on_press_maybe(
                        (index > 0 && self.preparing.is_none()).then_some(Message::Move(index, -1))
                    ),
                    button("↓").on_press_maybe(
                        (index + 1 < self.paths.len() && self.preparing.is_none())
                            .then_some(Message::Move(index, 1))
                    ),
                    button("Remove")
                        .on_press_maybe(self.preparing.is_none().then_some(Message::Remove(index))),
                ]
                .spacing(6)
                .align_y(Vertical::Center),
            );
        }
        attachments = attachments.push(
            button("Add documents…")
                .on_press_maybe(self.preparing.is_none().then_some(Message::Browse)),
        );
        let options = row![
            pick_list(PaperSize::ALL, Some(self.options.paper), Message::Paper),
            pick_list(
                Resolution::ALL,
                Some(self.options.resolution),
                Message::Resolution
            ),
            pick_list(
                Binarization::ALL,
                Some(self.options.binarization),
                Message::Binarization
            ),
            column![
                text(format!("Contrast {:+}", self.options.contrast)).size(12),
                slider(-100..=100, self.options.contrast, Message::Contrast)
                    .default(0_i16)
                    .on_release(Message::ApplyContrast)
                    .width(120),
            ]
            .spacing(3),
        ]
        .spacing(8)
        .align_y(Vertical::Center);
        let prepare: Element<'_, Message> = match &self.preparing {
            Some(_) => row![
                text("Preparing pages…"),
                button("Cancel").on_press(Message::CancelPreparation)
            ]
            .spacing(12)
            .into(),
            None => button("Prepare & preview")
                .on_press_maybe(
                    (!self.paths.is_empty() && environment.ready).then_some(Message::Prepare),
                )
                .into(),
        };
        let route = self.destination_form(environment);
        let left = scrollable(
            column![
                attachments,
                options,
                row![space().width(Fill), prepare],
                rule::horizontal(1),
                route
            ]
            .spacing(20),
        )
        .width(FillPortion(3));
        let preview: Element<'_, Message> = match &self.prepared {
            Some(document) if environment.ready => column![
                row![
                    button("←").on_press_maybe(
                        (self.preview > 1).then(|| Message::Preview(self.preview - 1))
                    ),
                    text(format!("Page {} of {}", self.preview, document.pages)),
                    button("→").on_press_maybe(
                        (self.preview < document.pages).then(|| Message::Preview(self.preview + 1))
                    )
                ]
                .spacing(12)
                .align_y(Vertical::Center),
                scrollable(match &self.preview_image {
                    Some(handle) => Element::from(image(handle.clone()).width(Fill)),
                    None => Element::from(text("Loading preview…")),
                }),
            ]
            .spacing(12)
            .into(),
            _ => container(column![text("Preview").size(24),].spacing(12))
                .padding(30)
                .center_y(Fill)
                .into(),
        };
        row![
            left,
            container(preview)
                .padding(20)
                .width(FillPortion(2))
                .height(Fill)
                .style(surface)
        ]
        .spacing(28)
        .height(Fill)
        .into()
    }

    fn destination_form<'a>(&'a self, environment: Environment<'a>) -> Element<'a, Message> {
        let Environment { view, ready } = environment;
        let saved = self.saved_destination(view);
        let can_save = self.can_save_destination(ready, view);
        let mut heading = row![text("Send to").size(24), space().width(Fill)]
            .spacing(10)
            .align_y(Vertical::Center);
        if !view.destinations.is_empty() {
            heading = heading
                .push(
                    pick_list(
                        view.destinations
                            .iter()
                            .cloned()
                            .map(DestinationChoice)
                            .collect::<Vec<_>>(),
                        saved.cloned().map(DestinationChoice),
                        |choice| Message::UseDestination(choice.0.id),
                    )
                    .placeholder("Saved destinations")
                    .text_size(14)
                    .width(180),
                )
                .push(
                    button(
                        text(if self.managing_destinations {
                            "Done"
                        } else {
                            "Manage"
                        })
                        .size(13),
                    )
                    .style(button::text)
                    .on_press(Message::ManageDestinations(!self.managing_destinations)),
                );
        }
        let mut route = column![heading].spacing(12);
        if self.managing_destinations && !view.destinations.is_empty() {
            let mut destinations = column![].spacing(8);
            for destination in view.destinations.iter() {
                destinations = destinations.push(
                    row![
                        column![
                            text(&destination.name).size(14),
                            text(&destination.address).size(12).style(text::secondary),
                        ]
                        .spacing(2)
                        .width(Fill),
                        button(text("Remove").size(13))
                            .style(button::text)
                            .on_press_maybe(
                                ready.then_some(Message::RemoveDestination(destination.id))
                            ),
                    ]
                    .spacing(12)
                    .align_y(Vertical::Center),
                );
            }
            route = route.push(
                container(scrollable(destinations).height(iced::Length::Shrink))
                    .padding(12)
                    .max_height(160)
                    .width(Fill)
                    .style(container::bordered_box),
            );
        }
        route = route.push(
            text_input("Fax number or SIP address", &self.destination)
                .on_input(Message::Destination)
                .padding(12),
        );
        let mut details = row![
            text("Via").size(13).style(text::secondary),
            pick_list(
                view.profiles.as_ref().clone(),
                self.selected_profile.clone(),
                Message::Profile,
            )
            .placeholder("Choose a profile")
            .text_size(13)
            .padding([4, 8])
            .width(160),
            space().width(Fill),
        ]
        .spacing(6)
        .align_y(Vertical::Center);
        if !self.naming_destination
            && saved.is_none()
            && ready
            && self.selected_profile.is_some()
            && !self.destination.trim().is_empty()
        {
            details = details.push(
                button(text("Save destination…").size(13))
                    .style(button::text)
                    .on_press(Message::NameDestination(true)),
            );
        }
        route = route.push(details);
        if self.naming_destination {
            route = route.push(
                row![
                    text_input("Name this destination", &self.destination_name)
                        .id("destination-name")
                        .on_input_maybe(
                            (!self.saving_destination).then_some(Message::DestinationName)
                        )
                        .on_submit_maybe(can_save.then_some(Message::SaveDestination)),
                    button(text("Cancel").size(13))
                        .style(button::text)
                        .on_press_maybe(
                            (!self.saving_destination).then_some(Message::NameDestination(false))
                        ),
                    button(if self.saving_destination {
                        "Saving…"
                    } else {
                        "Save"
                    })
                    .style(button::secondary)
                    .on_press_maybe(can_save.then_some(Message::SaveDestination)),
                ]
                .spacing(8)
                .align_y(Vertical::Center),
            );
        }
        route = route.push(row![
            space().width(Fill),
            button("Send fax").padding([10, 20]).on_press_maybe(
                (self
                    .prepared
                    .as_ref()
                    .is_some_and(|document| document.options == self.options)
                    && self.selected_profile.is_some()
                    && !self.destination.trim().is_empty()
                    && self.preparing.is_none())
                .then_some(Message::Enqueue),
            ),
        ]);
        route.into()
    }
}

#[derive(Clone, PartialEq, Eq)]
struct DestinationChoice(Destination);

impl std::fmt::Display for DestinationChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_slider_results_and_idle_events_do_not_replace_newer_edits() {
        let view = EngineView::default();
        let mut notice = None;
        let mut shared = Shared {
            engine: None,
            view: &view,
            #[cfg(target_os = "windows")]
            window: None,
            notice: &mut notice,
            requests: Vec::new(),
        };
        let mut state = State::default();
        let id = Uuid::new_v4();
        state.prepared = Some(PreparedDocument {
            id,
            pages: 2,
            source_names: vec!["image.png".into()],
            options: DocumentOptions::default(),
        });
        state.preview_rendering = true;
        let old_revision = state.preview_revision;
        let _ = state.update(Message::Contrast(25), &mut shared);
        let revision = state.preview_revision;
        let _ = state.update(Message::Contrast(50), &mut shared);
        assert!(state.preview_rendering);
        let _ = state.update(Message::ContrastSettled(revision), &mut shared);
        assert_eq!(state.contrast_change.unwrap().1, state.preview_revision);
        let image = image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]);
        let loaded = |revision| Message::TonePreviewLoaded(id, 1, revision, Ok(image.clone()));
        let _ = state.update(loaded(old_revision), &mut shared);
        assert!(state.preview_image.is_none());
        assert!(!state.preview_rendering);
        // A completed intermediate frame must appear during continuous dragging,
        // even when a more recent setting is already waiting to be rendered.
        let _ = state.update(loaded(revision), &mut shared);
        assert!(state.preview_image.is_some());
        assert_eq!(state.preview_displayed_revision, revision);
        let _ = state.update(loaded(state.preview_revision), &mut shared);
        assert!(state.preview_image.is_some());
        let _ = state.update(loaded(revision), &mut shared);
        assert_eq!(state.preview_displayed_revision, state.preview_revision);
        state.preview = 2;
        state.preview_image = None;
        let _ = state.update(loaded(state.preview_revision), &mut shared);
        assert!(state.preview_image.is_none());
        state.preparing = Some(Cancellation::default());
        let _ = state.update(Message::Contrast(0), &mut shared);
        assert_eq!(state.options.contrast, 0);
        // Returning to the old setting while another setting is being saved
        // must still apply the latest value after that save finishes.
        let _ = state.update(Message::ApplyContrast, &mut shared);
        assert!(state.contrast_apply_pending);
        let _ = state.update(Message::CancelPreparation, &mut shared);
        assert!(!state.contrast_apply_pending);
        state.invalidate_document();
        assert!(state.prepared.is_none() && state.contrast_change.is_none());
    }
}
