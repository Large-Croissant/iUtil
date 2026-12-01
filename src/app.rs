use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    time::Duration,
};

use anyhow::Context;
use eframe::egui;

use crate::{
    backup::BackupSource,
    device::{self, DeviceSummary},
    export::{ExportSummary, Formats, export_all},
    messages::{build_bundle, list_chats},
    model::{ChatSummary, Progress},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceMode {
    BackupFolder,
    UsbDevice,
}

enum WorkerMessage {
    Progress(Progress),
    Devices(Vec<DeviceSummary>),
    Chats {
        key: String,
        dir: PathBuf,
        temp: Option<tempfile::TempDir>,
        chats: Vec<ChatSummary>,
        label: String,
    },
    Done(ExportSummary),
    Failed(String),
}

/// A backup that has been opened once so single conversations can be exported
/// without backing up or decrypting it again.
struct LoadedBackup {
    key: String,
    dir: PathBuf,
    /// Keeps a temporary USB backup alive while the app is open.
    _temp: Option<tempfile::TempDir>,
    chats: Vec<ChatSummary>,
    label: String,
}

pub struct IUtilApp {
    source_mode: SourceMode,
    backup_path: String,
    output_path: String,
    password: String,
    show_password: bool,
    formats: Formats,
    devices: Vec<DeviceSummary>,
    selected_udid: Option<String>,
    status: String,
    progress: Option<(f32, String)>,
    worker: Option<Receiver<WorkerMessage>>,
    scanning: bool,
    loading_chats: bool,
    loaded: Option<LoadedBackup>,
    selected_chat: Option<i32>,
    chat_filter: String,
    summary: Option<ExportSummary>,
}

impl IUtilApp {
    pub fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        let output_path = std::env::current_dir()
            .unwrap_or_default()
            .join("exports")
            .to_string_lossy()
            .to_string();

        Self {
            source_mode: SourceMode::BackupFolder,
            backup_path: String::new(),
            output_path,
            password: String::new(),
            show_password: false,
            formats: Formats {
                json: true,
                csv: true,
                html: true,
            },
            devices: Vec::new(),
            selected_udid: None,
            status: "Choose an iOS backup folder, or connect an iPhone over USB.".to_owned(),
            progress: None,
            worker: None,
            scanning: false,
            loading_chats: false,
            loaded: None,
            selected_chat: None,
            chat_filter: String::new(),
            summary: None,
        }
    }

    fn busy(&self) -> bool {
        self.worker.is_some()
    }

    fn can_start(&self) -> bool {
        if self.busy()
            || self.output_path.trim().is_empty()
            || !(self.formats.json || self.formats.csv || self.formats.html)
            || self.usb_needs_password()
        {
            return false;
        }

        match self.source_mode {
            SourceMode::BackupFolder => !self.backup_path.trim().is_empty(),
            SourceMode::UsbDevice => self.selected_udid.is_some(),
        }
    }

    fn can_load_chats(&self) -> bool {
        if self.busy() || self.usb_needs_password() {
            return false;
        }

        match self.source_mode {
            SourceMode::BackupFolder => !self.backup_path.trim().is_empty(),
            SourceMode::UsbDevice => self.selected_udid.is_some(),
        }
    }

    fn can_export_selected(&self) -> bool {
        self.can_start() && self.loaded().is_some() && self.selected_chat.is_some()
    }

    fn selected_device(&self) -> Option<&DeviceSummary> {
        let udid = self.selected_udid.as_deref()?;
        self.devices.iter().find(|device| device.udid == udid)
    }

    fn usb_needs_password(&self) -> bool {
        self.source_mode == SourceMode::UsbDevice
            && self.password.is_empty()
            && self
                .selected_device()
                .and_then(|device| device.encrypted_backups)
                == Some(true)
    }

    fn source_key(&self) -> String {
        match self.source_mode {
            SourceMode::BackupFolder => format!("folder:{}", self.backup_path.trim()),
            SourceMode::UsbDevice => {
                format!("usb:{}", self.selected_udid.as_deref().unwrap_or_default())
            }
        }
    }

    fn loaded(&self) -> Option<&LoadedBackup> {
        self.loaded
            .as_ref()
            .filter(|loaded| loaded.key == self.source_key())
    }

    fn refresh_devices(&mut self) {
        if self.busy() {
            return;
        }

        let (sender, receiver) = mpsc::channel();
        self.worker = Some(receiver);
        self.scanning = true;
        self.loading_chats = false;
        self.progress = None;
        self.status = "Looking for connected iPhones...".to_owned();

        std::thread::spawn(move || match device::list_devices() {
            Ok(devices) => {
                let _ = sender.send(WorkerMessage::Devices(devices));
            }
            Err(error) => {
                let _ = sender.send(WorkerMessage::Failed(format!("{error:#}")));
            }
        });
    }

    fn load_conversations(&mut self) {
        if !self.can_load_chats() {
            return;
        }

        let mode = self.source_mode;
        let backup_path = self.backup_path.trim().to_owned();
        let udid = self.selected_udid.clone();
        let password = self.password.clone();
        let key = self.source_key();
        let label = match mode {
            SourceMode::BackupFolder => backup_path.clone(),
            SourceMode::UsbDevice => format!(
                "iPhone {}",
                udid.as_deref()
                    .map(|udid| udid.chars().take(8).collect::<String>())
                    .unwrap_or_default()
            ),
        };

        let (sender, receiver) = mpsc::channel();
        self.progress = Some((0.0, "Opening the backup...".to_owned()));
        self.status = "Loading conversations...".to_owned();
        self.summary = None;
        self.worker = Some(receiver);
        self.scanning = false;
        self.loading_chats = true;

        std::thread::spawn(move || {
            let result =
                (|| -> anyhow::Result<(PathBuf, Option<tempfile::TempDir>, Vec<ChatSummary>)> {
                    let password = if password.is_empty() {
                        None
                    } else {
                        Some(password.as_str())
                    };

                    let mut temp = None;
                    let dir = match mode {
                        SourceMode::BackupFolder => PathBuf::from(&backup_path),
                        SourceMode::UsbDevice => {
                            let udid = udid.as_deref().context("No iPhone is selected")?;
                            let temp_dir = tempfile::Builder::new()
                                .prefix("iutil-backup-")
                                .tempdir()
                                .context("Unable to create a temporary backup folder")?;
                            let backup_sender = sender.clone();
                            let mut report_backup = move |progress: Progress| {
                                let _ = backup_sender.send(WorkerMessage::Progress(progress));
                            };
                            device::backup_device(
                                udid,
                                password,
                                temp_dir.path(),
                                &mut report_backup,
                            )?;
                            let dir = temp_dir.path().join(udid);
                            temp = Some(temp_dir);
                            dir
                        }
                    };

                    let source = BackupSource::open(&dir, password)?;
                    let _ = sender.send(WorkerMessage::Progress(Progress {
                        fraction: 0.99,
                        message: "Reading conversations...".to_owned(),
                    }));
                    let chats = list_chats(&source)?;
                    Ok((dir, temp, chats))
                })();

            match result {
                Ok((dir, temp, chats)) => {
                    let _ = sender.send(WorkerMessage::Chats {
                        key,
                        dir,
                        temp,
                        chats,
                        label,
                    });
                }
                Err(error) => {
                    let _ = sender.send(WorkerMessage::Failed(format!("{error:#}")));
                }
            }
        });
    }

    fn start_export(&mut self, selected_only: bool) {
        if selected_only {
            if !self.can_export_selected() {
                return;
            }
        } else if !self.can_start() {
            return;
        }

        let mode = self.source_mode;
        let backup_path = self.backup_path.trim().to_owned();
        let output_path = self.output_path.trim().to_owned();
        let udid = self.selected_udid.clone();
        let password = self.password.clone();
        let formats = self.formats;
        let reuse_dir = self.loaded().map(|loaded| loaded.dir.clone());

        let selected_chat = if selected_only {
            let id = self.selected_chat.expect("checked above");
            let name = self
                .loaded()
                .and_then(|loaded| loaded.chats.iter().find(|chat| chat.id == id))
                .map(|chat| chat.name.clone())
                .unwrap_or_else(|| format!("conversation {id}"));
            Some((id, name))
        } else {
            None
        };

        let output_dir = match &selected_chat {
            Some((id, name)) => Path::new(&output_path).join(conversation_folder(name, *id)),
            None => PathBuf::from(&output_path),
        };
        let filter: Option<BTreeSet<i32>> =
            selected_chat.as_ref().map(|(id, _)| BTreeSet::from([*id]));

        let (sender, receiver) = mpsc::channel();
        self.progress = Some((0.0, "Starting export...".to_owned()));
        self.status = "Exporting...".to_owned();
        self.summary = None;
        self.worker = Some(receiver);
        self.scanning = false;
        self.loading_chats = false;

        std::thread::spawn(move || {
            let result = (|| -> anyhow::Result<ExportSummary> {
                let password = if password.is_empty() {
                    None
                } else {
                    Some(password.as_str())
                };

                // A backup gets the first 15% of the bar so it does not reset
                // when reading the Messages database begins. A backup that was
                // already loaded does not need that span.
                let backup_span: f32 = if reuse_dir.is_some() {
                    0.0
                } else {
                    match mode {
                        SourceMode::BackupFolder => 0.0,
                        SourceMode::UsbDevice => 0.15,
                    }
                };

                let mut temp_backup: Option<tempfile::TempDir> = None;
                let backup_dir = match reuse_dir {
                    Some(dir) => dir,
                    None => match mode {
                        SourceMode::BackupFolder => PathBuf::from(&backup_path),
                        SourceMode::UsbDevice => {
                            let udid = udid.as_deref().context("No iPhone is selected")?;
                            let temp = tempfile::Builder::new()
                                .prefix("iutil-backup-")
                                .tempdir()
                                .context("Unable to create a temporary backup folder")?;
                            let backup_sender = sender.clone();
                            let mut report_backup = move |progress: Progress| {
                                let _ = backup_sender.send(WorkerMessage::Progress(Progress {
                                    fraction: progress.fraction * backup_span,
                                    message: progress.message,
                                }));
                            };
                            device::backup_device(udid, password, temp.path(), &mut report_backup)?;
                            let dir = temp.path().join(udid);
                            temp_backup = Some(temp);
                            dir
                        }
                    },
                };

                let source = BackupSource::open(&backup_dir, password)?;

                let mut send_export_progress = |progress: Progress| {
                    let _ = sender.send(WorkerMessage::Progress(Progress {
                        fraction: backup_span + progress.fraction * (1.0 - backup_span),
                        message: progress.message,
                    }));
                };
                let mut bundle = build_bundle(&source, filter.as_ref(), &mut send_export_progress)?;
                let summary = export_all(
                    &source,
                    &mut bundle,
                    &output_dir,
                    formats,
                    &mut send_export_progress,
                )?;

                drop(source);
                drop(temp_backup);
                Ok(summary)
            })();

            match result {
                Ok(summary) => {
                    let _ = sender.send(WorkerMessage::Done(summary));
                }
                Err(error) => {
                    let _ = sender.send(WorkerMessage::Failed(format!("{error:#}")));
                }
            }
        });
    }

    fn poll_worker(&mut self, ctx: &egui::Context) {
        let Some(receiver) = &self.worker else {
            return;
        };

        loop {
            match receiver.try_recv() {
                Ok(WorkerMessage::Progress(progress)) => {
                    self.progress = Some((progress.fraction, progress.message.clone()));
                    self.status = progress.message;
                }
                Ok(WorkerMessage::Devices(devices)) => {
                    self.status = if devices.is_empty() {
                        "No iPhone found. Connect one with a USB cable, unlock it, and try again."
                            .to_owned()
                    } else {
                        format!(
                            "Found {} iPhone{}. Unlock it and tap Trust if asked.",
                            devices.len(),
                            if devices.len() == 1 { "" } else { "s" }
                        )
                    };

                    if let Some(selected) = &self.selected_udid
                        && !devices.iter().any(|device| &device.udid == selected)
                    {
                        self.selected_udid = None;
                    }
                    if self.selected_udid.is_none() {
                        self.selected_udid = devices.first().map(|device| device.udid.clone());
                    }

                    self.devices = devices;
                    self.progress = None;
                    self.worker = None;
                    self.scanning = false;
                    self.loading_chats = false;
                    break;
                }
                Ok(WorkerMessage::Chats {
                    key,
                    dir,
                    temp,
                    chats,
                    label,
                }) => {
                    if key == self.source_key() {
                        self.selected_chat = chats.first().map(|chat| chat.id);
                        self.chat_filter.clear();
                        self.status = format!(
                            "Loaded {} conversation{} from {}. Choose one to export, or export everything.",
                            chats.len(),
                            if chats.len() == 1 { "" } else { "s" },
                            label
                        );
                        self.loaded = Some(LoadedBackup {
                            key,
                            dir,
                            _temp: temp,
                            chats,
                            label,
                        });
                    } else {
                        self.status = "The message source changed while conversations were \
                                       loading. Load them again."
                            .to_owned();
                    }

                    self.progress = None;
                    self.worker = None;
                    self.scanning = false;
                    self.loading_chats = false;
                    break;
                }
                Ok(WorkerMessage::Done(summary)) => {
                    self.status = format!(
                        "Exported {} messages from {} conversations ({} attachments copied).",
                        summary.message_count, summary.chat_count, summary.copied_attachments
                    );
                    self.summary = Some(summary);
                    self.progress = None;
                    self.worker = None;
                    self.loading_chats = false;
                    break;
                }
                Ok(WorkerMessage::Failed(error)) => {
                    self.status = if self.scanning {
                        format!("Could not find iPhones: {error}")
                    } else if self.loading_chats {
                        format!("Could not load conversations: {error}")
                    } else {
                        format!("Export failed: {error}")
                    };
                    self.progress = None;
                    self.worker = None;
                    self.scanning = false;
                    self.loading_chats = false;
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.status = "The background worker stopped unexpectedly.".to_owned();
                    self.progress = None;
                    self.worker = None;
                    self.scanning = false;
                    self.loading_chats = false;
                    break;
                }
            }
        }

        if self.worker.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
}

impl eframe::App for IUtilApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_worker(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let source_key = self.source_key();
        if !self.busy()
            && self
                .loaded
                .as_ref()
                .is_some_and(|loaded| loaded.key != source_key)
        {
            self.loaded = None;
            self.selected_chat = None;
        }

        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.set_max_width(880.0);
            ui.add_space(18.0);
            ui.heading("iUtil");
            ui.label("Export your iPhone data to open, portable formats.");
            ui.add_space(14.0);

            ui.group(|ui| {
                ui.heading("1. Where are the messages?");
                ui.add_space(6.0);
                ui.radio_value(
                    &mut self.source_mode,
                    SourceMode::BackupFolder,
                    "Existing iOS backup folder",
                );
                if ui
                    .radio_value(
                        &mut self.source_mode,
                        SourceMode::UsbDevice,
                        "Connected iPhone over USB",
                    )
                    .clicked()
                    && self.devices.is_empty()
                    && !self.busy()
                {
                    self.refresh_devices();
                }

                ui.add_space(10.0);
                match self.source_mode {
                    SourceMode::BackupFolder => {
                        ui.horizontal(|ui| {
                            ui.label("Backup folder:");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.backup_path)
                                    .hint_text("C:\\Users\\...\\Apple\\MobileSync\\Backup\\<device>")
                                    .desired_width(460.0),
                            );
                            if ui.button("Browse...").clicked()
                                && let Some(folder) = rfd::FileDialog::new().pick_folder()
                            {
                                self.backup_path = folder.to_string_lossy().to_string();
                            }
                        });
                    }
                    SourceMode::UsbDevice => {
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(!self.busy(), egui::Button::new("Find iPhones"))
                                .clicked()
                            {
                                self.refresh_devices();
                            }
                            ui.label(
                                egui::RichText::new(
                                    "Unlock the iPhone and tap Trust when it asks.",
                                )
                                .small()
                                .weak(),
                            );
                        });

                        ui.add_space(6.0);
                        if self.devices.is_empty() {
                            ui.label("No iPhone detected yet.");
                        } else {
                            let devices = self.devices.clone();
                            for device in &devices {
                                let mut label = format!(
                                    "iPhone {} ({})",
                                    device.short_udid(),
                                    device.connection
                                );
                                match (device.paired, device.encrypted_backups) {
                                    (false, _) => {
                                        label.push_str(" - will ask you to trust this computer");
                                    }
                                    (true, Some(true)) => {
                                        label.push_str(" - encrypted backups, password required");
                                    }
                                    (true, Some(false)) => {
                                        label.push_str(" - backups are not encrypted");
                                    }
                                    (true, None) => {}
                                }
                                ui.radio_value(
                                    &mut self.selected_udid,
                                    Some(device.udid.clone()),
                                    label,
                                );
                            }
                        }
                    }
                }

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label("Backup password:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.password)
                            .password(!self.show_password)
                            .hint_text("Only needed for encrypted backups")
                            .desired_width(260.0),
                    );
                    ui.checkbox(&mut self.show_password, "Show");
                });
                ui.label(
                    egui::RichText::new(match self.source_mode {
                        SourceMode::BackupFolder => {
                            "Passwords are kept in memory while iUtil is open and are never saved."
                        }
                        SourceMode::UsbDevice => {
                            "Only needed if the iPhone has encrypted backups turned on. The password is used to read the temporary backup, is kept in memory, and is never saved. iUtil never changes your iPhone's encryption settings."
                        }
                    })
                    .small()
                    .weak(),
                );

                if self.usb_needs_password() {
                    ui.label(
                        egui::RichText::new(
                            "This iPhone has encrypted backups turned on. Enter its backup password to continue.",
                        )
                        .small()
                        .color(ui.visuals().warn_fg_color),
                    );
                }
            });

            ui.add_space(12.0);

            ui.group(|ui| {
                ui.heading("2. Where should the export go?");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label("Output folder:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.output_path).desired_width(520.0),
                    );
                    if ui.button("Browse...").clicked()
                        && let Some(folder) = rfd::FileDialog::new().pick_folder()
                    {
                        self.output_path = folder.to_string_lossy().to_string();
                    }
                });

                ui.add_space(8.0);
                ui.label("Formats:");
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.formats.json, "JSON (complete data)");
                    ui.checkbox(&mut self.formats.csv, "CSV (related tables)");
                    ui.checkbox(&mut self.formats.html, "HTML (readable archive)");
                });
            });

            ui.add_space(12.0);

            ui.group(|ui| {
                ui.heading("3. Browse conversations (optional)");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let load_label = if self.loaded().is_some() {
                        "Reload conversations"
                    } else {
                        "Load conversations"
                    };
                    if ui
                        .add_enabled(self.can_load_chats(), egui::Button::new(load_label))
                        .clicked()
                    {
                        self.load_conversations();
                    }
                    let hint = if let Some(loaded) = self.loaded() {
                        format!(
                            "{} conversation{} from {}.",
                            loaded.chats.len(),
                            if loaded.chats.len() == 1 { "" } else { "s" },
                            loaded.label
                        )
                    } else {
                        match self.source_mode {
                            SourceMode::BackupFolder => {
                                "Load the conversation list, then export just one chat.".to_owned()
                            }
                            SourceMode::UsbDevice => {
                                "This backs up the iPhone once; later single-chat exports reuse it."
                                    .to_owned()
                            }
                        }
                    };
                    ui.label(egui::RichText::new(hint).small().weak());
                });

                if self
                    .loaded
                    .as_ref()
                    .is_some_and(|loaded| loaded.key == self.source_key())
                {
                    ui.add_space(6.0);

                    let can_export_selected = self.can_export_selected();
                    let mut export_selected = false;
                    let filter = self.chat_filter.trim().to_lowercase();
                    {
                        let loaded = self.loaded.as_ref().expect("checked above");
                        let selected_chat = &mut self.selected_chat;

                        ui.add(
                            egui::TextEdit::singleline(&mut self.chat_filter)
                                .hint_text("Search conversations by name, number, or handle")
                                .desired_width(420.0),
                        );
                        ui.add_space(4.0);

                        let visible: Vec<&ChatSummary> = loaded
                            .chats
                            .iter()
                            .filter(|chat| {
                                filter.is_empty()
                                    || chat.name.to_lowercase().contains(&filter)
                                    || chat.identifier.to_lowercase().contains(&filter)
                                    || chat
                                        .participants
                                        .iter()
                                        .any(|handle| handle.to_lowercase().contains(&filter))
                            })
                            .collect();

                        if visible.len() != loaded.chats.len() {
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} of {} conversations match.",
                                    visible.len(),
                                    loaded.chats.len()
                                ))
                                .small()
                                .weak(),
                            );
                        }

                        egui::ScrollArea::vertical()
                            .max_height(240.0)
                            .id_salt("conversations")
                            .show(ui, |ui| {
                                for chat in &visible {
                                    let messages = match chat.message_count {
                                        1 => "1 message".to_owned(),
                                        count => format!("{count} messages"),
                                    };
                                    let label = format!("{}  ·  {messages}", chat.name);
                                    let response =
                                        ui.radio(*selected_chat == Some(chat.id), label);
                                    if response.clicked() {
                                        *selected_chat = Some(chat.id);
                                    }
                                    if !chat.identifier.is_empty() {
                                        response.on_hover_text(format!(
                                            "Chat identifier: {}",
                                            chat.identifier
                                        ));
                                    }

                                    let mut details = chat.service.clone().unwrap_or_default();
                                    if !chat.participants.is_empty() {
                                        if !details.is_empty() {
                                            details.push_str("  ·  ");
                                        }
                                        details.push_str(&chat.participants.join(", "));
                                    }
                                    if let Some(date) = &chat.last_activity {
                                        if !details.is_empty() {
                                            details.push_str("  ·  ");
                                        }
                                        details.push_str("last message ");
                                        details.push_str(date);
                                    }
                                    if !details.is_empty() {
                                        ui.label(egui::RichText::new(details).small().weak());
                                    }
                                }

                                if visible.is_empty() {
                                    ui.label("No conversation matches that search.");
                                }
                            });

                        if ui
                            .add_enabled(
                                can_export_selected,
                                egui::Button::new("Export selected conversation"),
                            )
                            .clicked()
                        {
                            export_selected = true;
                        }
                    }

                    if export_selected {
                        self.start_export(true);
                    }
                }
            });

            ui.add_space(12.0);

            ui.horizontal(|ui| {
                let button = egui::Button::new(if self.busy() {
                    "Working..."
                } else {
                    "Export all messages"
                });
                if ui.add_enabled(self.can_start(), button).clicked() {
                    self.start_export(false);
                }

                if ui
                    .add_enabled(!self.busy(), egui::Button::new("Open output folder"))
                    .clicked()
                {
                    open_folder(Path::new(self.output_path.trim()));
                }
            });

            if let Some((fraction, message)) = &self.progress {
                ui.add_space(10.0);
                ui.add(
                    egui::ProgressBar::new(*fraction)
                        .show_percentage()
                        .text(message.clone()),
                );
            }

            ui.add_space(10.0);
            ui.label(&self.status);

            if let Some(summary) = &self.summary {
                ui.add_space(6.0);
                ui.group(|ui| {
                    ui.label(format!(
                        "Messages: {}   Conversations: {}   Attachments: {} ({} copied)",
                        summary.message_count,
                        summary.chat_count,
                        summary.attachment_count,
                        summary.copied_attachments
                    ));
                    ui.label(
                        egui::RichText::new(format!(
                            "Saved to {}",
                            summary.output_dir.display()
                        ))
                        .small()
                        .weak(),
                    );
                    for file in &summary.files {
                        ui.label(
                            egui::RichText::new(file.display().to_string())
                                .small()
                                .weak(),
                        );
                    }
                });
            }

            ui.add_space(18.0);
            ui.label(
                egui::RichText::new(
                    "iUtil reads a copy of your backup. It does not modify the phone or the backup, and it does not send data anywhere.",
                )
                .small()
                .weak(),
            );
            ui.add_space(18.0);
        });
    }
}

fn conversation_folder(name: &str, id: i32) -> String {
    let safe: String = name
        .chars()
        .take(60)
        .map(|character| {
            if character.is_alphanumeric() || matches!(character, ' ' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    let safe = safe.trim().trim_matches('.').trim();

    if safe.is_empty() {
        format!("conversation-{id}")
    } else {
        format!("{safe} ({id})")
    }
}

fn open_folder(path: &Path) {
    if path.as_os_str().is_empty() {
        return;
    }

    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer").arg(path).spawn();
    }

    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(path).spawn();
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::conversation_folder;

    #[test]
    fn conversation_folder_is_safe_and_unique() {
        assert_eq!(conversation_folder("Alice", 7), "Alice (7)");
        assert_eq!(conversation_folder("a/b:c", 8), "a_b_c (8)");
        assert_eq!(conversation_folder("   ", 9), "conversation-9");
    }
}
