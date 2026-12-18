//! The Audio Mixer's channels (Desktop Audio, Mic/Aux and each application captured on its
//! own), their Audio Filters window (filters, sync offset, monitoring and tracks), the monitor
//! and what keeps the inputs in step with the settings.

use super::*;
use crate::audio::{ChannelSettings, InputShared, MonitorMode, Monitor, TRACKS};
use crate::dsp::{CompressorConfig, DuckingConfig, SYNC_OFFSET_RANGE};

/// A mixer channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ChannelId {
    Desktop,
    Mic,
    /// An application captured on its own, by executable.
    App(String),
    /// Phone Mirroring's sound, while its receiver runs.
    Phone,
}

/// One channel's meter: its ballistics and peak hold, per side.
#[derive(Clone, Copy, Debug)]
pub(super) struct ChannelMeter {
    pub level: f32,
    pub db: [f32; 2],
    pub peak_db: [f32; 2],
    pub hold: [f32; 2],
}

impl Default for ChannelMeter {
    fn default() -> Self {
        Self { level: 0.0, db: [-60.0; 2], peak_db: [-60.0; 2], hold: [0.0; 2] }
    }
}

impl ChannelMeter {
    /// Follows `peaks` (linear, after the volume) over `dt` seconds, as OBS's meters do.
    fn update(&mut self, peaks: [f32; 2], dt: f32) {
        const ATTACK_TAU: f32 = 0.045;
        const RELEASE_TAU: f32 = 0.25;
        const PEAK_FALLOFF_DB_PER_SEC: f32 = 23.53;
        let mut active_db = -60.0f32;
        for (ch, &peak) in peaks.iter().enumerate() {
            let target_db = (20.0 * peak.max(1e-6).log10()).clamp(-60.0, 0.0);
            let tau = if target_db >= self.db[ch] { ATTACK_TAU } else { RELEASE_TAU };
            let alpha = 1.0 - (-dt / tau).exp();
            self.db[ch] = (self.db[ch] + (target_db - self.db[ch]) * alpha).clamp(-60.0, 0.0);
            if self.db[ch] < -59.9 && target_db <= -60.0 {
                self.db[ch] = -60.0;
            }
            if target_db >= self.peak_db[ch] {
                self.peak_db[ch] = target_db;
                self.hold[ch] = 1.5;
            } else if self.hold[ch] > 0.0 {
                self.hold[ch] = (self.hold[ch] - dt).max(0.0);
            } else {
                self.peak_db[ch] = (self.peak_db[ch] - PEAK_FALLOFF_DB_PER_SEC * dt).max(self.db[ch]).max(-60.0);
            }
            active_db = active_db.max(self.db[ch]).max(self.peak_db[ch]);
        }
        self.level = if active_db <= -60.0 { 0.0 } else { 10.0f32.powf(active_db / 20.0) };
    }
}

/// What a channel row shows, gathered before drawing it (so drawing borrows nothing).
struct Row {
    id: ChannelId,
    label: String,
    enabled: bool,
    /// The application is not running: nothing to capture yet.
    not_running: bool,
    device: Option<String>,
    devices: Vec<Device>,
    input: Option<Arc<InputShared>>,
    volume: f32,
    muted: bool,
    settings: ChannelSettings,
}

/// Desktop audio leaves out the applications captured on their own, which it would otherwise
/// repeat, or else LiVox's own monitor output (`exclude_self`), which it would record again
/// (an echo). Windows leaves out one process per stream: with several applications only the first
/// is left out (the mixer says so). Leaving a process out is not tied to an output device, so
/// with a chosen one (`system_device`) desktop audio stays that device's whole output.
pub(super) fn system_kind(apps: &[InputKind], system_device: Option<&str>, exclude_self: bool) -> InputKind {
    if system_device.is_some() {
        return InputKind::System;
    }
    match apps.first() {
        Some(InputKind::Application(pid)) => InputKind::SystemExcept(*pid),
        _ if exclude_self => InputKind::SystemExcept(std::process::id()),
        _ => InputKind::System,
    }
}

/// Whether monitoring on `monitor_device` (None: the default output) plays where desktop audio
/// captures from (`system_device`, None: the default output, whose id is `default_output`).
pub(super) fn same_output(monitor_device: Option<&str>, system_device: Option<&str>, default_output: Option<&str>) -> bool {
    let monitor = monitor_device.or(default_output);
    let desktop = system_device.or(default_output);
    match (monitor_device, system_device) {
        (None, None) => true,
        _ => monitor.is_some() && monitor == desktop,
    }
}

impl App {
    /// The live input of a channel.
    pub(super) fn channel_input(&self, id: &ChannelId) -> Option<&Input> {
        match id {
            ChannelId::Desktop => self.system.as_ref(),
            ChannelId::Mic => self.mic.as_ref(),
            ChannelId::App(exe) => self.app_inputs.iter().find(|(e, _)| e.eq_ignore_ascii_case(exe)).map(|(_, i)| i),
            ChannelId::Phone => self.phone_input(),
        }
    }

    fn channel_settings(&self, id: &ChannelId) -> Option<ChannelSettings> {
        match id {
            ChannelId::Desktop => Some(self.config.system_channel),
            ChannelId::Mic => Some(self.config.mic_channel),
            ChannelId::App(exe) => self.config.app_audios.iter().find(|a| a.exe.eq_ignore_ascii_case(exe)).map(|a| a.channel),
            ChannelId::Phone => Some(self.config.phone.channel),
        }
    }

    fn set_channel_settings(&mut self, id: &ChannelId, settings: ChannelSettings) {
        match id {
            ChannelId::Desktop => self.config.system_channel = settings,
            ChannelId::Mic => self.config.mic_channel = settings,
            ChannelId::App(exe) => {
                if let Some(app) = self.config.app_audio_mut(exe) {
                    app.channel = settings;
                }
            }
            ChannelId::Phone => self.config.phone.channel = settings,
        }
        self.audio_upkeep();
    }

    fn channel_label(&self, id: &ChannelId) -> String {
        match id {
            ChannelId::Desktop => tr!("Audio del escritorio", "Desktop Audio").to_owned(),
            ChannelId::Mic => "Mic/Aux".to_owned(),
            ChannelId::App(exe) => exe.clone(),
            ChannelId::Phone => tr!("Audio del teléfono", "Phone Audio").to_owned(),
        }
    }

    /// The application inputs running, as kinds (for desktop audio's exclusion).
    pub(super) fn app_kinds(&self) -> Vec<InputKind> {
        self.app_inputs.iter().map(|(_, i)| i.kind).collect()
    }

    /// Whether desktop audio has to leave LiVox's own monitor output out: something is
    /// monitored on the output desktop audio records.
    pub(super) fn monitor_echoes(&self) -> bool {
        self.config.monitoring() && same_output(self.config.monitor_device.as_deref(), self.system_device(), self.default_output.as_deref())
    }

    /// The kind desktop audio should run as now.
    pub(super) fn wanted_system_kind(&self) -> InputKind {
        system_kind(&self.app_kinds(), self.system_device(), self.monitor_echoes())
    }

    /// Monitoring may be heard again by desktop audio: it records the output monitored on and
    /// does not leave LiVox out (it leaves out an application, or records a chosen device).
    pub(super) fn echo_risk(&self) -> bool {
        self.monitor_echoes()
            && self.config.system_audio
            && self.system.as_ref().is_some_and(|s| s.kind != InputKind::SystemExcept(std::process::id()))
    }

    /// Several applications are captured on their own while desktop audio runs: Windows lets
    /// desktop audio leave out only one, so the others are heard twice.
    pub(super) fn apps_doubled(&self) -> bool {
        self.app_inputs.len() >= 2 && self.config.system_audio && !self.config.system_muted && self.system.is_some()
    }

    /// Keeps the inputs in step with the settings, every frame: each channel's filters,
    /// monitoring and tracks, the monitor, and what desktop audio leaves out.
    pub(super) fn audio_upkeep(&mut self) {
        let pairs: Vec<(Option<Arc<InputShared>>, ChannelSettings)> = [
            (self.system.as_ref().map(|i| i.shared.clone()), self.config.system_channel),
            (self.mic.as_ref().map(|i| i.shared.clone()), self.config.mic_channel),
        ]
        .into_iter()
        .chain(self.app_inputs.iter().filter_map(|(exe, input)| {
            let app = self.config.app_audios.iter().find(|a| a.exe.eq_ignore_ascii_case(exe))?;
            Some((Some(input.shared.clone()), app.channel))
        }))
        .chain(std::iter::once((self.phone_input().map(|i| i.shared.clone()), self.config.phone.channel)))
        .collect();
        for (input, settings) in pairs {
            if let Some(input) = input
                && input.settings() != settings.clamped()
            {
                input.set_settings(settings);
            }
        }
        self.refresh_monitor();
        // A session keeps the inputs it started with.
        if !self.is_session_active()
            && self.config.system_audio
            && self.system.as_ref().is_some_and(|s| s.kind != self.wanted_system_kind())
        {
            self.restart_input(InputKind::System);
        }
    }

    /// Starts, restarts or stops the monitor for the channels monitored now: no thread while
    /// nothing is.
    pub(super) fn refresh_monitor(&mut self) {
        let wanted: Vec<Arc<InputShared>> = [self.system.as_ref(), self.mic.as_ref()]
            .into_iter()
            .flatten()
            .chain(self.app_inputs.iter().map(|(_, i)| i))
            .chain(self.phone_input())
            .filter(|i| i.shared.settings().monitor.monitored())
            .map(|i| i.shared.clone())
            .collect();
        if wanted.is_empty() {
            self.monitor = None;
            return;
        }
        let same = self.monitor.as_ref().is_some_and(|m| {
            m.device == self.config.monitor_device
                && m.inputs().len() == wanted.len()
                && m.inputs().iter().zip(&wanted).all(|(a, b)| Arc::ptr_eq(a, b))
        });
        if !same {
            self.monitor = None;
            self.monitor = Some(Monitor::start(self.config.monitor_device.clone(), wanted));
        }
    }

    /// Adds an application to capture on its own; false if it is there or there are 8.
    pub(super) fn add_app_audio(&mut self, exe: String) -> bool {
        let added = self.config.add_app_audio(exe);
        if added {
            self.restart_app_audios();
        }
        added
    }

    pub(super) fn remove_app_audio(&mut self, exe: &str) {
        self.config.app_audios.retain(|a| !a.exe.eq_ignore_ascii_case(exe));
        if self.audio_filters.as_ref() == Some(&ChannelId::App(exe.to_owned())) {
            self.audio_filters = None;
        }
        self.restart_app_audios();
    }

    fn rows(&self) -> Vec<Row> {
        let c = &self.config;
        let mut rows = vec![
            Row {
                id: ChannelId::Desktop,
                label: self.channel_label(&ChannelId::Desktop),
                enabled: c.system_audio,
                not_running: false,
                device: c.system_device.clone(),
                devices: self.system_devices.clone(),
                input: self.system.as_ref().map(|i| i.shared.clone()),
                volume: c.system_volume,
                muted: c.system_muted,
                settings: c.system_channel,
            },
            Row {
                id: ChannelId::Mic,
                label: self.channel_label(&ChannelId::Mic),
                enabled: c.mic,
                not_running: false,
                device: c.mic_device.clone(),
                devices: self.mic_devices.clone(),
                input: self.mic.as_ref().map(|i| i.shared.clone()),
                volume: c.mic_volume,
                muted: c.mic_muted,
                settings: c.mic_channel,
            },
        ];
        for app in &c.app_audios {
            let id = ChannelId::App(app.exe.clone());
            let input = self.channel_input(&id).map(|i| i.shared.clone());
            rows.push(Row {
                label: app.exe.clone(),
                enabled: true,
                not_running: input.is_none(),
                device: None,
                devices: Vec::new(),
                input,
                volume: app.volume,
                muted: app.muted,
                settings: app.channel,
                id,
            });
        }
        if let Some(input) = self.phone_input() {
            rows.push(Row {
                id: ChannelId::Phone,
                label: self.channel_label(&ChannelId::Phone),
                enabled: true,
                not_running: false,
                device: None,
                devices: Vec::new(),
                input: Some(input.shared.clone()),
                volume: c.phone.volume,
                muted: c.phone.muted,
                settings: c.phone.channel,
            });
        }
        rows
    }

    pub(super) fn mixer_channels(&mut self, ui: &mut egui::Ui) {
        let dt = self.meter_last.elapsed().as_secs_f32().clamp(0.0, 0.1);
        self.meter_last = Instant::now();
        let rows = self.rows();
        self.meters.resize(rows.len(), ChannelMeter::default());
        let mut any = false;
        // A device picked from a channel's menu: applied once the loop's borrows end.
        let mut picked: Option<(ChannelId, Option<String>, bool)> = None;
        let mut open_filters = None;
        let busy = self.is_session_active();
        let mic_warning = self.telemetry.mic_warning;
        let waiting_to_talk = self.mic_waiting_to_talk();
        let multi_track = self.config.multi_track_audio;
        for (i, row) in rows.into_iter().enumerate() {
            // Waiting for the push-to-talk hotkey: shown and mixed as muted, but the mute button
            // keeps saying what it was set to.
            let waiting = row.id == ChannelId::Mic && waiting_to_talk;
            let (mut volume, mut muted) = (row.volume, row.muted);
            any |= row.enabled;
            let live = row.input.as_ref().filter(|_| row.enabled);
            let device_channel = matches!(row.id, ChannelId::Desktop | ChannelId::Mic);
            let vol_gain = channel_gain(volume, false);
            let vol_db_text = if vol_gain <= 1e-6 {
                "-inf dB".to_owned()
            } else {
                let db = 20.0 * vol_gain.log10();
                // A drag that ends a hair off 100 % is still 0.0 dB, not -0.0.
                if db.abs() < 0.05 { "0.0 dB".to_owned() } else if db > 0.0 { format!("+{db:.1} dB") } else { format!("{db:.1} dB") }
            };

            ui.horizontal(|ui| {
                ui.add(egui::Label::new(RichText::new(&row.label).color(pal().text)).truncate()).on_hover_text(&row.label);
                if device_channel {
                    if live.is_some() {
                        // Device and Default/Disabled, as in Settings › Audio, without leaving
                        // the mixer. A session keeps the inputs it started with, so while one
                        // runs the picker is disabled.
                        let menu = ui
                            .add_enabled_ui(!busy, |ui| {
                                tool_menu(ui, Tool::Dots, |ui| {
                                    if ui.selectable_label(row.device.is_none(), tr!("(Por defecto)", "Default")).clicked() {
                                        picked = Some((row.id.clone(), None, true));
                                        ui.close();
                                    }
                                    if ui.selectable_label(!row.enabled, tr!("Deshabilitado", "Disabled")).clicked() {
                                        picked = Some((row.id.clone(), row.device.clone(), false));
                                        ui.close();
                                    }
                                    ui.separator();
                                    for d in &row.devices {
                                        let selected = row.device.as_deref() == Some(d.id.as_str());
                                        if ui.selectable_label(selected, &d.name).clicked() {
                                            picked = Some((row.id.clone(), Some(d.id.clone()), true));
                                            ui.close();
                                        }
                                    }
                                })
                            })
                            .inner
                            .response;
                        if busy {
                            menu.on_disabled_hover_text(tr!(
                                "Detén la grabación y el búfer de repetición para cambiar estos ajustes.",
                                "Stop recording and the replay buffer to change these settings."
                            ));
                        } else {
                            menu.on_hover_text(tr!("Dispositivo de audio", "Audio device"));
                        }
                    } else {
                        // Disabled, one click from working: the default device, or the one it
                        // had before it was turned off.
                        let enable = ui.add_enabled(!busy, Button::new(tr!("Habilitar", "Enable")).small());
                        if enable.clicked() {
                            picked = Some((row.id.clone(), row.device.clone(), true));
                        }
                        if busy {
                            enable.on_disabled_hover_text(tr!(
                                "Detén la grabación y el búfer de repetición para cambiar estos ajustes.",
                                "Stop recording and the replay buffer to change these settings."
                            ));
                        }
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(vol_db_text).monospace().color(pal().text));
                    if let Some(e) = live.and_then(|input| input.error()) {
                        ui.label(RichText::new("Error").small().color(pal().red)).on_hover_text(e);
                    }
                    if row.not_running {
                        ui.label(RichText::new(tr!("(no se está ejecutando)", "(not running)")).small().color(pal().text_secondary));
                    }
                    if row.id == ChannelId::Mic && mic_warning {
                        ui.label(RichText::new(tr!("Mic silenciado mientras hablas", "Mic muted while talking")).small().color(pal().amber))
                            .on_hover_text(tr!("Mic/Aux está silenciado pero capta tu voz. Quita el silencio para que se te oiga.", "Mic/Aux is muted but picks up your voice. Unmute it to be heard."));
                    }
                    // What is on, in short: filters, monitoring, the tracks besides Track 1.
                    if row.settings.monitor.monitored() {
                        badge(ui, "MON", pal().accent_bright).on_hover_text(row.settings.monitor.label());
                    }
                    if row.settings.filters.any() {
                        badge(ui, "FX", pal().accent_bright).on_hover_text(tr!("Filtros activos", "Filters on"));
                    }
                    if multi_track && row.settings.tracks != crate::audio::TrackMask::default() {
                        let tracks: String = (0..TRACKS).filter(|&t| row.settings.tracks.has(t)).map(|t| (t + 1).to_string()).collect();
                        badge(ui, &format!("T{tracks}"), pal().text_secondary).on_hover_text(tr!("Pistas de audio", "Audio Tracks"));
                    }
                });
            });

            let meter_state = &mut self.meters[i];
            if let Some(input) = live {
                let gain = channel_gain(volume, muted || waiting);
                let (pl, pr) = input.stereo_peaks();
                meter_state.update([pl * gain, pr * gain], dt);
            } else {
                *meter_state = ChannelMeter::default();
            }
            let shown = *meter_state;
            meter(ui, shown.db, shown.peak_db, muted || waiting || live.is_none());
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 68.0).max(60.0);
                if let Some(input) = live {
                    let changed = volume_slider(ui, &mut volume, muted, width);
                    let tip = if muted { tr!("Quitar silencio", "Unmute") } else { tr!("Silenciar", "Mute") };
                    let toggled = mute_button(ui, muted).on_hover_text(tip).clicked();
                    if toggled {
                        muted = !muted;
                    }
                    if changed || toggled {
                        input.set_gain(channel_gain(volume, muted || waiting));
                    }
                } else {
                    ui.add_enabled_ui(false, |ui| {
                        volume_slider(ui, &mut volume, muted, width);
                        mute_button(ui, muted);
                    });
                }
                let title = tr!("Filtros de audio · {}", "Audio Filters · {}", row.label);
                if gear_button(ui).on_hover_text(title).clicked() {
                    open_filters = Some(row.id.clone());
                }
            });
            // Channels apart by a hairline, as the strips of a console.
            ui.add_space(4.0);
            let y = ui.cursor().min.y;
            ui.painter().hline(ui.max_rect().x_range(), y, Stroke::new(1.0, pal().hairline));
            ui.add_space(5.0);
            self.set_volume(&row.id, volume, muted);
        }
        if let Some((channel, device, enabled)) = picked {
            match channel {
                ChannelId::Desktop => {
                    self.config.system_audio = enabled;
                    self.config.system_device = device;
                    self.restart_input(InputKind::System);
                }
                ChannelId::Mic => {
                    self.config.mic = enabled;
                    self.config.mic_device = device;
                    self.restart_input(InputKind::Microphone);
                }
                ChannelId::App(_) | ChannelId::Phone => {}
            }
        }
        if open_filters.is_some() {
            self.audio_filters = open_filters;
        }
        let limiting = matches!(&self.rec, RecState::Active { mixer: Some(mixer), .. } if mixer.limiting());
        if limiting {
            ui.label(RichText::new(tr!("Mezcla al límite: baja algún volumen", "Mix at its limit: lower a volume")).small().color(pal().red)).on_hover_text(tr!(
                "Los canales juntos superan el máximo. Para que no se distorsione, la grabación baja el volumen en esos momentos.",
                "The channels add up to more than the maximum. To keep it from distorting, the recording lowers the volume at those moments."
            ));
        }
        if self.apps_doubled() {
            ui.add(egui::Label::new(
                RichText::new(tr!(
                    "Windows solo puede excluir una aplicación del audio del escritorio: las demás se oirán dos veces. Silencia el audio del escritorio al separar varias aplicaciones.",
                    "Windows can leave only one application out of Desktop Audio: the others are heard twice. Mute Desktop Audio while capturing several applications."
                ))
                .small()
                .color(pal().amber),
            ));
            if ui.add(Button::new(tr!("Silenciar audio del escritorio", "Mute Desktop Audio")).small()).clicked() {
                self.config.system_muted = true;
                if let Some(system) = &self.system {
                    system.shared.set_gain(0.0);
                }
            }
        }
        if self.echo_risk() {
            ui.add(egui::Label::new(
                RichText::new(tr!(
                    "El monitor suena en la salida que graba el audio del escritorio: puede oírse dos veces o hacer eco. Usa otro dispositivo de monitorización.",
                    "The monitor plays on the output Desktop Audio records: it may be heard twice or echo. Use another monitoring device."
                ))
                .small()
                .color(pal().amber),
            ));
        }
        if let Some(e) = self.monitor.as_ref().and_then(Monitor::error) {
            ui.add(egui::Label::new(RichText::new(tr!("Monitorización de audio: {}", "Audio monitoring: {}", e)).small().color(pal().red)));
        }
        if !any {
            ui.label(RichText::new(tr!("No hay dispositivos de audio activos.\nActívalos en Ajustes › Audio.", "No active audio devices.\nEnable them in Settings › Audio.")).color(pal().text_secondary));
        }
    }

    fn set_volume(&mut self, id: &ChannelId, volume: f32, muted: bool) {
        let c = &mut self.config;
        match id {
            ChannelId::Desktop => (c.system_volume, c.system_muted) = (volume, muted),
            ChannelId::Mic => (c.mic_volume, c.mic_muted) = (volume, muted),
            ChannelId::App(exe) => {
                if let Some(app) = c.app_audio_mut(exe) {
                    (app.volume, app.muted) = (volume, muted);
                }
            }
            ChannelId::Phone => (c.phone.volume, c.phone.muted) = (volume, muted),
        }
    }

    /// The Audio Filters window of the channel whose filters are open: every change applies at
    /// the next block (10 ms), while recording or live too.
    pub(super) fn audio_filters_window(&mut self, ctx: &egui::Context) {
        let Some(id) = self.audio_filters.clone() else { return };
        let Some(before) = self.channel_settings(&id) else {
            self.audio_filters = None;
            return;
        };
        let mut s = before;
        let mut denoise = self.config.mic_denoise;
        let input = self.channel_input(&id).map(|i| i.shared.clone());
        let multi_track = self.config.multi_track_audio;
        let mut open = true;
        egui::Window::new(tr!("Filtros de audio · {}", "Audio Filters · {}", self.channel_label(&id)))
            .id(egui::Id::unique("audio filters"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(380.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().max_height(ctx.content_rect().height() * 0.75).show(ui, |ui| {
                    let f = &mut s.filters;
                    ui.checkbox(&mut f.mono, tr!("Mezclar a mono", "Downmix to Mono"))
                        .on_hover_text(tr!("Para un micrófono de un canal que solo se oye por la izquierda.", "For a one-channel microphone heard only on the left."));
                    if id == ChannelId::Mic {
                        ui.checkbox(&mut denoise, tr!("Supresión de ruido del micrófono (RNNoise)", "Microphone noise suppression (RNNoise)"));
                    }
                    ui.add_space(6.0);
                    group_title(ui, tr!("Puerta de ruido", "Noise Gate"));
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut f.gate.enabled, tr!("Activar", "Enable"));
                        if f.gate.enabled {
                            let open = input.as_ref().is_none_or(|i| i.gate_open());
                            let (color, text) = if open { (pal().green, tr!("Abierta", "Open")) } else { (pal().text_secondary, tr!("Cerrada", "Closed")) };
                            ui.label(RichText::new(format!("• {text}")).color(color));
                        }
                    });
                    ui.add_enabled_ui(f.gate.enabled, |ui| {
                        grid("gate").show(ui, |ui| {
                            ui.label(tr!("Umbral de cierre", "Close Threshold"));
                            db_field(ui, &mut f.gate.close_threshold_db, -96.0..=0.0);
                            ui.end_row();
                            ui.label(tr!("Umbral de apertura", "Open Threshold"));
                            db_field(ui, &mut f.gate.open_threshold_db, -96.0..=0.0);
                            ui.end_row();
                            ms_row(ui, tr!("Ataque", "Attack"), &mut f.gate.attack_ms, 1000.0);
                            ms_row(ui, tr!("Retención", "Hold"), &mut f.gate.hold_ms, 5000.0);
                            ms_row(ui, tr!("Liberación", "Release"), &mut f.gate.release_ms, 5000.0);
                        });
                    });
                    ui.add_space(6.0);
                    group_title(ui, tr!("Compresor", "Compressor"));
                    ui.checkbox(&mut f.compressor.enabled, tr!("Activar", "Enable"));
                    ui.add_enabled_ui(f.compressor.enabled, |ui| {
                        grid("compressor").show(ui, |ui| {
                            ui.label(tr!("Proporción", "Ratio"));
                            ui.add(egui::DragValue::new(&mut f.compressor.ratio).range(CompressorConfig::RATIO).speed(0.05).max_decimals(1).suffix(":1"));
                            ui.end_row();
                            ui.label(tr!("Umbral", "Threshold"));
                            db_field(ui, &mut f.compressor.threshold_db, -60.0..=0.0);
                            ui.end_row();
                            ms_row(ui, tr!("Ataque", "Attack"), &mut f.compressor.attack_ms, 1000.0);
                            ms_row(ui, tr!("Liberación", "Release"), &mut f.compressor.release_ms, 5000.0);
                            ui.label(tr!("Ganancia de salida", "Output Gain"));
                            db_field(ui, &mut f.compressor.output_gain_db, CompressorConfig::OUTPUT_GAIN);
                            ui.end_row();
                            ui.label(tr!("Reducción de ganancia", "Gain Reduction"));
                            let reduction = if f.compressor.enabled { input.as_ref().map_or(0.0, |i| i.gain_reduction_db()) } else { 0.0 };
                            ui.add(egui::ProgressBar::new((reduction / 30.0).clamp(0.0, 1.0)).desired_width(fit(ui, 160.0, 0.0)).text(format!("-{reduction:.1} dB")));
                            ui.end_row();
                        });
                    });
                    if id != ChannelId::Mic {
                        ui.add_space(6.0);
                        group_title(ui, tr!("Atenuación por micrófono (ducking)", "Sidechain Ducking (Mic/Aux)"));
                        ui.checkbox(&mut f.ducking.enabled, tr!("Bajar este canal cuando hablas", "Lower this channel while you speak"));
                        ui.add_enabled_ui(f.ducking.enabled, |ui| {
                            grid("ducking").show(ui, |ui| {
                                ui.label(tr!("Umbral del micrófono", "Mic Threshold"));
                                db_field(ui, &mut f.ducking.threshold_db, -96.0..=0.0);
                                ui.end_row();
                                ui.label(tr!("Atenuación", "Amount"));
                                db_field(ui, &mut f.ducking.amount_db, DuckingConfig::AMOUNT);
                                ui.end_row();
                                ms_row(ui, tr!("Ataque", "Attack"), &mut f.ducking.attack_ms, 1000.0);
                                ms_row(ui, tr!("Retención", "Hold"), &mut f.ducking.hold_ms, 5000.0);
                                ms_row(ui, tr!("Liberación", "Release"), &mut f.ducking.release_ms, 5000.0);
                            });
                        });
                    }
                    ui.add_space(6.0);
                    group_title(ui, tr!("Propiedades avanzadas", "Advanced Audio Properties"));
                    grid("advanced").show(ui, |ui| {
                        ui.label(tr!("Desfase de sincronización", "Sync Offset"));
                        ui.add(egui::DragValue::new(&mut f.sync_offset_ms).range(SYNC_OFFSET_RANGE).speed(1.0).suffix(" ms"));
                        ui.end_row();
                        ui.label(tr!("Monitorización de audio", "Audio Monitoring"));
                        combo(ui, "monitoring", &mut s.monitor, &MonitorMode::ALL, |m| m.label().to_owned(), 220.0);
                        ui.end_row();
                        ui.label(tr!("Pistas", "Tracks"));
                        ui.horizontal(|ui| {
                            for t in 0..TRACKS {
                                let mut on = s.tracks.has(t);
                                if ui.checkbox(&mut on, (t + 1).to_string()).changed() {
                                    s.tracks.set(t, on);
                                }
                            }
                        });
                        ui.end_row();
                    });
                    ui.add(egui::Label::new(
                        RichText::new(tr!(
                            "La pista 1 es la de la transmisión y la que reproducen los reproductores.",
                            "Track 1 is the stream's, and the one players play by default."
                        ))
                        .small()
                        .color(pal().text_secondary),
                    ));
                    if !multi_track {
                        ui.add(egui::Label::new(
                            RichText::new(tr!(
                                "Las pistas 2 a 4 se graban con la grabación multipista (Ajustes › Audio).",
                                "Tracks 2 to 4 are recorded with multi-track recording (Settings › Audio)."
                            ))
                            .small()
                            .color(pal().text_secondary),
                        ));
                    }
                });
            });
        if !open {
            self.audio_filters = None;
        }
        if denoise != self.config.mic_denoise {
            self.config.mic_denoise = denoise;
            if let Some(mic) = &self.mic {
                mic.shared.set_denoise(denoise);
            }
        }
        if s != before {
            self.set_channel_settings(&id, s.clamped());
        }
    }
}

fn grid(id: &str) -> egui::Grid {
    egui::Grid::new(id).num_columns(2).spacing([16.0, 6.0])
}

/// A level in dB within `range`.
fn db_field(ui: &mut egui::Ui, value: &mut f32, range: std::ops::RangeInclusive<f32>) {
    ui.add(egui::DragValue::new(value).range(range).speed(0.2).max_decimals(1).suffix(" dB"));
}

/// A time in ms, up to `max`, as a grid row.
fn ms_row(ui: &mut egui::Ui, label: &str, value: &mut f32, max: f32) {
    ui.label(label);
    ui.add(egui::DragValue::new(value).range(0.0..=max).speed(1.0).max_decimals(0).suffix(" ms"));
    ui.end_row();
}

/// A small gear, for a channel's filters (the bundled fonts lack the glyph).
/// What is on in a channel (filters, monitoring, tracks), framed by a hairline.
fn badge(ui: &mut egui::Ui, text: &str, color: Color32) -> egui::Response {
    egui::Frame::new()
        .stroke(Stroke::new(1.0, pal().hairline_strong))
        .corner_radius(2)
        .inner_margin(Margin::symmetric(3, 0))
        .show(ui, |ui| ui.label(RichText::new(text).monospace().size(10.0).color(color)))
        .inner
}

fn gear_button(ui: &mut egui::Ui) -> egui::Response {
    tool_button(ui, Tool::Gear, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppAudioConfig, MAX_APP_AUDIO};

    #[test]
    fn desktop_audio_leaves_out_one_application_or_else_livox_itself() {
        let me = InputKind::SystemExcept(std::process::id());
        assert_eq!(system_kind(&[InputKind::Application(42)], None, false), InputKind::SystemExcept(42));
        assert_eq!(system_kind(&[], None, false), InputKind::System, "no application captured");
        assert_eq!(system_kind(&[InputKind::Application(42)], Some("speakers"), true), InputKind::System, "a chosen output device");
        // Monitoring on the output it records: LiVox's own sound is left out, no echo.
        assert_eq!(system_kind(&[], None, true), me);
        // Windows leaves out one process: the first application (the mixer warns of the rest).
        assert_eq!(system_kind(&[InputKind::Application(1), InputKind::Application(2)], None, true), InputKind::SystemExcept(1));
    }

    #[test]
    fn the_monitor_echoes_only_on_the_output_desktop_audio_records() {
        assert!(same_output(None, None, Some("speakers")), "both on the default output");
        assert!(same_output(None, None, None));
        assert!(same_output(Some("speakers"), None, Some("speakers")), "the default output, chosen by name");
        assert!(!same_output(Some("headphones"), None, Some("speakers")), "headphones apart: no echo");
        assert!(same_output(Some("usb"), Some("usb"), Some("speakers")));
        assert!(!same_output(None, Some("usb"), Some("speakers")));
    }

    #[test]
    fn a_meter_falls_back_to_silence() {
        let mut meter = ChannelMeter::default();
        meter.update([0.5, 0.25], 0.1);
        assert!(meter.level > 0.0 && meter.db[0] > meter.db[1]);
        for _ in 0..200 {
            meter.update([0.0, 0.0], 0.1);
        }
        assert_eq!((meter.level, meter.db), (0.0, [-60.0; 2]));
    }

    #[test]
    fn an_application_added_twice_or_past_eight_is_refused() {
        let mut config = Config::default();
        for n in 0..MAX_APP_AUDIO {
            assert!(config.add_app_audio(format!("app{n}.exe")));
        }
        assert!(!config.add_app_audio("ninth.exe".into()));
        assert!(!config.add_app_audio("APP0.EXE".into()));
        assert_eq!(config.app_audios.len(), MAX_APP_AUDIO);
        assert!(config.app_audios.iter().all(|a| *a == AppAudioConfig { exe: a.exe.clone(), ..AppAudioConfig::default() }));
    }
}
