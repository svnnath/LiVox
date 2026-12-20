//! Live streaming beyond the main target: multistreaming (one encode sent to several servers,
//! each target failing, retried and stopped on its own), the stream delay and its flush when the
//! stream stops, auto-record and the auto-started replay buffer, and the floating Stats window.

use std::collections::HashMap;

use super::*;
use crate::config::{DELAY_RANGE, ExtraStreamTarget, MAX_EXTRA_TARGETS};
use crate::rtmp::{StreamHealth, StreamStatus};

/// The id of the main target among the stream targets (`media::Outputs`).
pub(super) const PRIMARY: u64 = 0;

/// One of the other targets of a live: its connection while it runs, or why it does not.
pub(super) struct LiveTarget {
    pub id: u64,
    pub name: String,
    pub client: Option<StreamClient>,
    pub error: Option<String>,
}

/// What the window keeps about the live besides the settings.
#[derive(Default)]
pub(super) struct StreamUi {
    pub stats_open: bool,
    /// The counters when Reset Stats was last pressed.
    pub baseline: StatsBaseline,
    /// Stop Streaming was pressed while the delay held something: it is still being sent.
    pub flushing: bool,
    /// The recording was started by the stream (auto-record).
    pub auto_recording: bool,
    /// The replay buffer is to start once there is a source (Settings › General).
    pub auto_replay_pending: bool,
    /// The main target failed while other targets go on.
    pub primary_error: Option<String>,
}

/// Counters as they were at Reset Stats: shown figures count from them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct StatsBaseline {
    pub encoded: u64,
    pub lagged: u64,
    /// By target: frames sent and dropped.
    pub targets: HashMap<u64, (u64, u64)>,
}

/// Whether a stream that started should start a recording: auto-record is on and nothing is
/// recorded yet.
pub(super) fn auto_record_on_stream_start(auto_record: bool, recording: bool) -> bool {
    auto_record && !recording
}

/// Whether stopping the stream stops the recording: the stream started it, it is to stop with
/// it, and it still runs.
pub(super) fn auto_record_stops_with_stream(started_by_stream: bool, keep_recording: bool, recording: bool) -> bool {
    started_by_stream && !keep_recording && recording
}

/// A counter since `base`; a counter lower than its base started again (a new session).
pub(super) fn counter_delta(now: u64, base: u64) -> u64 {
    if now >= base { now - base } else { now }
}

/// `part` as a percentage of `whole`.
pub(super) fn share(part: u64, whole: u64) -> f64 {
    if whole == 0 { 0.0 } else { part as f64 * 100.0 / whole as f64 }
}

/// How long `bytes` last at `bits_per_second`, as "3 h 12 min".
pub(super) fn time_left(bytes: u64, bits_per_second: u64) -> Option<String> {
    let secs = bytes.checked_mul(8)?.checked_div(bits_per_second)?;
    Some(format!("{} h {:02} min", secs / 3600, secs / 60 % 60))
}

/// "01:02:03".
fn clock_text(secs: u64) -> String {
    format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

/// A target's state, as a colour and a word.
fn state_look(state: &StreamConnectionState) -> (Color32, String) {
    match state {
        StreamConnectionState::Live => (pal().green, "LIVE".to_owned()),
        StreamConnectionState::Connecting => (pal().amber, tr!("Conectando…", "Connecting…").to_owned()),
        StreamConnectionState::Reconnecting(n) => (pal().amber, format!("{} (#{n})", tr!("Reconectando…", "Reconnecting…"))),
        StreamConnectionState::Failed(_) => (pal().red, tr!("Error de transmisión", "Stream error").to_owned()),
        StreamConnectionState::Stopped => (pal().text_faint, tr!("Detenido", "Stopped").to_owned()),
    }
}

/// A target still sending, or trying to.
fn healthy(state: &StreamConnectionState) -> bool {
    matches!(state, StreamConnectionState::Live | StreamConnectionState::Connecting | StreamConnectionState::Reconnecting(_))
}

/// What the Stats window shows of one target.
struct TargetRow {
    id: u64,
    name: String,
    status: Option<StreamStatus>,
    error: Option<String>,
}

impl App {
    /// Starts every enabled extra target of the live that just started.
    pub(super) fn start_extra_targets(&mut self, ctx: &egui::Context) {
        let targets: Vec<ExtraStreamTarget> = self.config.stream.extra_targets.iter().filter(|t| t.enabled).cloned().collect();
        for target in targets {
            self.start_extra(ctx, &target);
        }
    }

    /// Starts (or starts again) the extra target `target` while live; one that cannot start
    /// (no server or key) is listed with why.
    fn start_extra(&mut self, ctx: &egui::Context, target: &ExtraStreamTarget) {
        let meta = self.stream_meta();
        let auto_reconnect = self.config.stream.auto_reconnect;
        let RecState::Active { session, extras, stream: Some(_), .. } = &mut self.rec else { return };
        let mut live = LiveTarget { id: target.id, name: target.label(), client: None, error: None };
        match (parse_rtmp_url(&target.effective_server(), &target.key), meta) {
            (Ok(rtmp), Some(meta)) => {
                let (client, sink) = StreamClient::start(rtmp, meta, auto_reconnect, Some(ctx.clone()));
                if session.shared.outputs.lock().unwrap().add_stream(target.id, sink) {
                    live.client = Some(client);
                } else {
                    thread::spawn(move || client.stop());
                    live.error = Some(not_streamable());
                }
            }
            (Err(e), _) => live.error = Some(e),
            (_, None) => {}
        }
        match extras.iter_mut().find(|t| t.id == target.id) {
            Some(slot) => {
                if let Some(old) = slot.client.take() {
                    thread::spawn(move || old.stop());
                }
                *slot = live;
            }
            None => extras.push(live),
        }
    }

    /// Stops one extra target; the main one and the others go on.
    pub(super) fn stop_extra(&mut self, id: u64) {
        let RecState::Active { session, extras, .. } = &mut self.rec else { return };
        session.shared.outputs.lock().unwrap().remove_stream(id);
        if let Some(target) = extras.iter_mut().find(|t| t.id == id) {
            target.error = None;
            if let Some(client) = target.client.take() {
                thread::spawn(move || client.stop());
            }
        }
    }

    /// Retry (or Start) a target while live: an extra one from its settings, or the main one
    /// after it failed while others went on.
    pub(super) fn retry_target(&mut self, ctx: &egui::Context, id: u64) {
        if self.stream_ui.flushing {
            return;
        }
        if id != PRIMARY {
            if let Some(target) = self.config.stream.extra_targets.iter().find(|t| t.id == id).cloned() {
                self.start_extra(ctx, &target);
            }
            return;
        }
        let target = match parse_rtmp_url(&self.config.stream.effective_server(), &self.config.stream.key) {
            Ok(target) => target,
            Err(e) => return self.set_status(e, None, true),
        };
        let Some(meta) = self.stream_meta() else { return };
        let auto_reconnect = self.config.stream.auto_reconnect;
        let RecState::Active { session, stream: Some(client), .. } = &mut self.rec else { return };
        let (new, sink) = StreamClient::start(target, meta, auto_reconnect, Some(ctx.clone()));
        if !session.shared.outputs.lock().unwrap().add_stream(PRIMARY, sink) {
            thread::spawn(move || new.stop());
            return self.set_status(not_streamable(), None, true);
        }
        let old = std::mem::replace(client, new);
        thread::spawn(move || old.stop());
        self.stream_ui.primary_error = None;
    }

    /// Each target failing on its own, and the delay flushed when the stream stops. True if the
    /// stream stopped (the rest of `poll` waits for the next pass).
    pub(super) fn stream_upkeep(&mut self, ctx: &egui::Context) -> bool {
        let RecState::Active { session, stream, extras, .. } = &mut self.rec else { return false };
        if self.stream_ui.flushing {
            let mut outputs = session.shared.outputs.lock().unwrap();
            let now = session.shared.clock.elapsed().as_nanos() as i64 / 100;
            outputs.pump_delay(now);
            let done = outputs.delay_flushed();
            drop(outputs);
            ctx.request_repaint_after(Duration::from_millis(250));
            if done {
                self.finish_stop_streaming(ctx);
                return true;
            }
        }
        // An extra target that failed stops being fed; the others go on.
        for target in extras.iter_mut() {
            if let Some(client) = &target.client
                && let StreamConnectionState::Failed(e) = client.status().state
            {
                session.shared.outputs.lock().unwrap().remove_stream(target.id);
                target.error = Some(e);
                let client = target.client.take().expect("checked");
                thread::spawn(move || client.stop());
            }
        }
        let others_live = extras.iter().any(|t| t.client.as_ref().is_some_and(|c| healthy(&c.status().state)));
        let Some(client) = stream else { return false };
        let StreamConnectionState::Failed(err) = client.status().state else { return false };
        // Already told: the live goes on while another target still sends.
        if self.stream_ui.primary_error.is_some() && others_live {
            return false;
        }
        if others_live {
            // The main target failed: the other targets of the live keep going.
            session.shared.outputs.lock().unwrap().remove_stream(PRIMARY);
            self.set_status(tr!("Error de transmisión (principal): {}", "Stream error (main target): {}", err), None, true);
            self.stream_ui.primary_error = Some(err);
            return false;
        }
        if let RecState::Active { session, .. } = &self.rec {
            session.shared.outputs.lock().unwrap().discard_delay();
        }
        self.finish_stop_streaming(ctx);
        self.set_status(format!("Stream error: {err}"), None, true);
        true
    }

    /// Starts the replay buffer once LiVox has started and has something to record.
    pub(super) fn auto_start_replay(&mut self, ctx: &egui::Context) {
        if !self.stream_ui.auto_replay_pending || self.settings.is_some() || !matches!(self.rec, RecState::Idle) {
            return;
        }
        let layers = cfg!(windows) && self.config.scene().items.iter().any(|i| i.visible);
        if self.selected.is_none() && !layers {
            return;
        }
        self.stream_ui.auto_replay_pending = false;
        self.start_replay(ctx);
    }

    /// "Flushing stream delay (12 s)…", while the delay is still sent.
    pub(super) fn flush_text(&self) -> String {
        let remaining = self.active_session().and_then(|s| s.shared.outputs.lock().unwrap().delay_status()).map_or(0.0, |d| d.remaining_flush_secs);
        tr!("Vaciando el retraso de la transmisión ({} s)…", "Flushing stream delay ({} s)…", remaining.ceil() as u64)
    }

    /// In the status bar after the main target: the other targets, and the delay.
    pub(super) fn multistream_indicator(&self, ui: &mut egui::Ui) {
        let RecState::Active { session, extras, .. } = &self.rec else { return };
        if !extras.is_empty() {
            let states: Vec<Option<StreamStatus>> = extras.iter().map(|t| t.client.as_ref().map(|c| c.status())).collect();
            let now = Instant::now();
            // Healthy: live and bytes going out, not just connected.
            let live = states.iter().filter(|s| s.as_ref().is_some_and(|s| matches!(s.health(now), Some(StreamHealth::Flowing(k)) if k > 0))).count();
            let color = if states.iter().any(|s| s.as_ref().is_none_or(|s| matches!(s.state, StreamConnectionState::Failed(_)))) {
                pal().red
            } else if live < states.len() {
                pal().amber
            } else {
                pal().green
            };
            let text = format!("+{live}/{}", states.len());
            let label = ui.add(egui::Label::new(RichText::new(text).small().color(color)).sense(Sense::click()));
            if label.on_hover_text(tr!("Destinos adicionales en directo (clic para ver las estadísticas)", "Extra targets live (click to show the stats)")).clicked() {
                // Opened from the status bar: the window shows each target and its buttons.
                ui.ctx().data_mut(|d| d.insert_temp(egui::Id::unique("open stats"), true));
            }
        }
        if self.stream_ui.flushing {
            ui.label(RichText::new(self.flush_text()).small().color(pal().amber));
        } else if let Some(delay) = session.shared.outputs.lock().unwrap().delay_status() {
            ui.label(RichText::new(tr!("Retraso {} s", "Delay {} s", delay.target_secs)).small().color(pal().text_secondary));
        }
    }

    /// The targets shown in the Stats window: the main one, then the extra ones.
    fn target_rows(&self) -> Vec<TargetRow> {
        let RecState::Active { stream: Some(client), extras, .. } = &self.rec else { return Vec::new() };
        let main = TargetRow {
            id: PRIMARY,
            name: format!("{} ({})", self.config.stream.service.label(), tr!("principal", "main")),
            status: Some(client.status()),
            error: self.stream_ui.primary_error.clone(),
        };
        let others = extras.iter().map(|t| TargetRow { id: t.id, name: t.name.clone(), status: t.client.as_ref().map(StreamClient::status), error: t.error.clone() });
        std::iter::once(main).chain(others).collect()
    }

    /// The counters Reset Stats counts from.
    fn current_counters(&self) -> StatsBaseline {
        let (encoded, lagged) = self.active_session().and_then(|s| s.shared.encoder.lock().unwrap().as_ref().map(|e| e.stats())).unwrap_or((0, 0));
        let targets = self.target_rows().into_iter().filter_map(|r| r.status.map(|s| (r.id, (s.sent_frames, s.dropped_frames)))).collect();
        StatsBaseline { encoded, lagged, targets }
    }

    /// The floating Stats window (View › Stats, or a click on the status bar's figures).
    pub(super) fn stats_window(&mut self, ctx: &egui::Context) {
        if ctx.data_mut(|d| d.remove_temp::<bool>(egui::Id::unique("open stats"))).is_some() {
            self.stream_ui.stats_open = true;
        }
        if !self.stream_ui.stats_open {
            return;
        }
        let mut open = true;
        let mut reset = false;
        let mut retry = None;
        let mut stop = None;
        let rows = self.target_rows();
        let base = self.stream_ui.baseline.clone();
        egui::Window::new(tr!("Estadísticas", "Stats"))
            .id(egui::Id::unique("stats window"))
            .open(&mut open)
            .collapsible(true)
            .resizable(false)
            .default_width(420.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().max_height(ctx.content_rect().height() * 0.75).show(ui, |ui| {
                    self.stats_system(ui);
                    ui.add_space(6.0);
                    self.stats_video(ui, &base);
                    ui.add_space(6.0);
                    group_title(ui, tr!("Destinos de transmisión", "Streaming Targets"));
                    if rows.is_empty() {
                        ui.label(RichText::new(tr!("Sin transmisión", "Not streaming")).color(pal().text_secondary));
                    }
                    for row in &rows {
                        if let Some(action) = self.stats_target(ui, row, &base) {
                            match action {
                                true => retry = Some(row.id),
                                false => stop = Some(row.id),
                            }
                        }
                    }
                    ui.add_space(6.0);
                    self.stats_recording(ui);
                    ui.add_space(8.0);
                    if ui.button(tr!("Restablecer estadísticas", "Reset Stats")).clicked() {
                        reset = true;
                    }
                });
            });
        self.stream_ui.stats_open = open;
        if reset {
            self.stream_ui.baseline = self.current_counters();
        }
        if let Some(id) = retry {
            self.retry_target(ctx, id);
        }
        if let Some(id) = stop {
            self.stop_extra(id);
        }
        // Figures move while it is open.
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    fn stats_system(&self, ui: &mut egui::Ui) {
        group_title(ui, tr!("Sistema", "System"));
        egui::Grid::new("stats system").num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
            ui.label("CPU");
            ui.label(format!("{:.1} %", self.cpu.percent));
            ui.end_row();
            ui.label("RAM");
            ui.label(self.telemetry.memory.map_or("-".to_owned(), |b| format!("{:.1} MB", b as f64 / (1024.0 * 1024.0))));
            ui.end_row();
            let free = *self.telemetry.disk_free.lock().unwrap();
            ui.label(tr!("Espacio libre", "Free Disk Space"));
            ui.label(free.map_or("-".to_owned(), format_bytes));
            ui.end_row();
            if let (Some(free), RecState::Active { session, encoding, recording: Some(_), .. }) = (free, &self.rec) {
                let tracks = session.shared.outputs.lock().unwrap().audio_tracks() as u64;
                let bits = u64::from(encoding.video_bitrate(self.output_size(session))) + u64::from(encoding.audio_bitrate) * tracks;
                ui.label(tr!("Tiempo de grabación restante", "Recording Time Left"));
                ui.label(time_left(free, bits).unwrap_or_else(|| "-".to_owned()));
                ui.end_row();
            }
        });
    }

    fn stats_video(&self, ui: &mut egui::Ui, base: &StatsBaseline) {
        group_title(ui, tr!("Vídeo y codificación", "Video & Encoding"));
        egui::Grid::new("stats video").num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
            let session = self.active_session();
            let target_fps = match &self.rec {
                RecState::Active { encoding, .. } => encoding.fps,
                _ => self.config.fps,
            };
            ui.label(tr!("FPS de salida", "Output FPS"));
            ui.label(match self.telemetry.fps {
                Some(fps) => format!("{fps:.1} / {target_fps}"),
                None => format!("- / {target_fps}"),
            });
            ui.end_row();
            if let Some((canvas, output)) = session.and_then(|s| *s.shared.sizes.lock().unwrap()) {
                ui.label(tr!("Lienzo » salida", "Canvas » Output"));
                ui.label(format!("{}×{} » {}×{}", canvas.0, canvas.1, output.0, output.1));
                ui.end_row();
            }
            ui.label(tr!("Codificador", "Encoder"));
            ui.label(self.telemetry.encoder.clone().unwrap_or_else(|| "-".to_owned()));
            ui.end_row();
            let (encoded, lagged) = session.and_then(|s| s.shared.encoder.lock().unwrap().as_ref().map(|e| e.stats())).unwrap_or((0, 0));
            let (encoded, lagged) = (counter_delta(encoded, base.encoded), counter_delta(lagged, base.lagged));
            ui.label(tr!("Fotogramas codificados", "Encoded Frames"));
            ui.label(encoded.to_string());
            ui.end_row();
            ui.label(tr!("Fotogramas omitidos (retraso de codificación)", "Skipped Frames (encoding lag)"));
            let pct = share(lagged, encoded + lagged);
            ui.label(RichText::new(format!("{lagged} ({pct:.1} %)")).color(if lagged > 0 { pal().amber } else { pal().text }));
            ui.end_row();
        });
    }

    /// One target's figures, with Retry and Stop for the extra ones (and Retry for the main one
    /// after it failed): `Some(true)` for Retry, `Some(false)` for Stop.
    fn stats_target(&self, ui: &mut egui::Ui, row: &TargetRow, base: &StatsBaseline) -> Option<bool> {
        let mut action = None;
        inset_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let (color, state) = match (&row.status, &row.error) {
                (_, Some(_)) => (pal().red, tr!("Error de transmisión", "Stream error").to_owned()),
                (Some(s), None) => {
                    let (color, text) = state_look(&s.state);
                    // Live, but not sending (yet): amber, like the status bar.
                    let waiting = matches!(s.health(Instant::now()), Some(StreamHealth::Starting | StreamHealth::Stalled(_)));
                    (if waiting { pal().amber } else { color }, text)
                }
                (None, None) => (pal().text_faint, tr!("Detenido", "Stopped").to_owned()),
            };
            ui.horizontal(|ui| {
                let (dot, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                ui.painter().circle_filled(dot.center(), 5.0, color);
                ui.label(RichText::new(&row.name).strong());
                ui.label(RichText::new(state).color(color));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let running = row.status.as_ref().is_some_and(|s| healthy(&s.state)) && row.error.is_none();
                    if row.id != PRIMARY && running && ui.button(tr!("Detener", "Stop")).clicked() {
                        action = Some(false);
                    }
                    let can_retry = !running && !self.stream_ui.flushing && (row.id != PRIMARY || row.error.is_some());
                    if can_retry {
                        let text = if row.error.is_some() { tr!("Reintentar", "Retry") } else { tr!("Iniciar", "Start") };
                        if ui.button(text).clicked() {
                            action = Some(true);
                        }
                    }
                });
            });
            if let Some(e) = &row.error {
                ui.add(egui::Label::new(RichText::new(e).small().color(pal().red)).wrap());
            }
            let Some(status) = &row.status else { return };
            let (sent0, dropped0) = base.targets.get(&row.id).copied().unwrap_or((0, 0));
            let (sent, dropped) = (counter_delta(status.sent_frames, sent0), counter_delta(status.dropped_frames, dropped0));
            let live = status.live_since.map_or(0, |t| t.elapsed().as_secs());
            ui.label(
                RichText::new(tr!(
                    "{} · {} · fotogramas perdidos (red) {} ({:.1} %)",
                    "{} · {} · network dropped frames {} ({:.1} %)",
                    clock_text(live),
                    status.health(Instant::now()).map_or_else(|| format!("{} kb/s", status.bitrate_kbps), rate_text),
                    dropped,
                    share(dropped, sent + dropped)
                ))
                .small()
                .color(if dropped > 0 || color == pal().amber { pal().amber } else { pal().text_secondary }),
            );
        });
        // The delay is the same for every target: shown once, under the main one.
        if row.id == PRIMARY
            && let Some(delay) = self.active_session().and_then(|s| s.shared.outputs.lock().unwrap().delay_status())
        {
            let text = if delay.flushing {
                self.flush_text()
            } else {
                tr!("Retraso de la transmisión: {} s (en búfer {:.1} s)", "Stream delay: {} s ({:.1} s buffered)", delay.target_secs, delay.buffered_secs)
            };
            ui.label(RichText::new(text).small().color(if delay.flushing { pal().amber } else { pal().text_secondary }));
        }
        ui.add_space(3.0);
        action
    }

    fn stats_recording(&self, ui: &mut egui::Ui) {
        group_title(ui, tr!("Grabación y repetición", "Recording & Replay"));
        egui::Grid::new("stats recording").num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
            ui.label(tr!("Grabación", "Recording"));
            match (&self.rec, self.active_session()) {
                (RecState::Active { recording: Some(_), .. }, Some(session)) => {
                    let (recorded, paused, tracks) = {
                        let outputs = session.shared.outputs.lock().unwrap();
                        (outputs.recorded(), outputs.file_paused(), outputs.audio_tracks())
                    };
                    let state = if paused { tr!("En pausa", "Paused") } else { tr!("Grabando", "Recording") };
                    ui.label(RichText::new(format!("{state} · {}", clock_text(recorded.as_secs()))).color(if paused { pal().amber } else { pal().red }));
                    ui.end_row();
                    ui.label(tr!("Pistas de audio", "Audio Tracks"));
                    ui.label(tracks.to_string());
                }
                _ => {
                    ui.label(RichText::new(tr!("Detenido", "Stopped")).color(pal().text_secondary));
                }
            }
            ui.end_row();
            ui.label(tr!("Búfer de repetición", "Replay Buffer"));
            if self.is_replaying() {
                ui.label(RichText::new(tr!("Activo ({} s)", "Active ({} s)", self.config.replay_seconds)).color(pal().accent_bright));
            } else {
                ui.label(RichText::new(tr!("Detenido", "Stopped")).color(pal().text_secondary));
            }
            ui.end_row();
        });
    }
}

/// The stream delay's row in Settings › Stream › Live Encoding.
pub(super) fn delay_settings(ui: &mut egui::Ui, stream: &mut StreamConfig) {
    ui.label(tr!("Retraso de la transmisión", "Stream Delay"));
    ui.horizontal(|ui| {
        ui.checkbox(&mut stream.delay_enabled, tr!("Activar", "Enable"));
        ui.add_enabled(stream.delay_enabled, egui::DragValue::new(&mut stream.delay_secs).range(DELAY_RANGE).suffix(" s"));
    })
    .response
    .on_hover_text(tr!(
        "Los espectadores ven la transmisión con este retraso (contra el stream sniping). Al detenerla se envía lo que queda.",
        "Viewers see the stream this much later (against stream sniping). Stopping sends what is left."
    ));
    ui.end_row();
}

/// Settings › Stream › Multistream: the other servers sent the same stream at the same time.
pub(super) fn multistream_settings(ui: &mut egui::Ui, stream: &mut StreamConfig, show_keys: bool) {
    group_title(ui, tr!("Multistream (destinos adicionales)", "Multistream (extra targets)"));
    ui.label(
        RichText::new(tr!(
            "Una sola codificación enviada a la vez a cada destino activado. Si uno falla, los demás siguen.",
            "One encode sent at once to every enabled target. If one fails, the others go on."
        ))
        .small()
        .color(pal().text_secondary),
    );
    let services: Vec<StreamService> = StreamService::ALL.into_iter().filter(|s| *s != StreamService::TikTokLive).collect();
    let mut remove = None;
    for (n, target) in stream.extra_targets.iter_mut().enumerate() {
        ui.add_space(4.0);
        inset_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.checkbox(&mut target.enabled, "");
                ui.add(egui::TextEdit::singleline(&mut target.name).hint_text(tr!("Nombre", "Name")).desired_width(110.0));
                let mut selected = target.service;
                combo(ui, &format!("extra service {n}"), &mut selected, &services, |s| s.label().into(), 190.0);
                if selected != target.service {
                    target.switch_service(selected);
                    target.server = selected.default_server().unwrap_or("").to_owned();
                }
                if ui.button("×").on_hover_text(tr!("Quitar destino", "Remove target")).clicked() {
                    remove = Some(n);
                }
            });
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut target.server).hint_text("rtmps://... or rtmp://...").desired_width(200.0));
                ui.add(egui::TextEdit::singleline(&mut target.key).password(!show_keys).hint_text(tr!("Clave de transmisión", "Stream Key")).desired_width(ui.available_width()));
            });
        });
    }
    if let Some(n) = remove {
        stream.extra_targets.remove(n);
    }
    ui.add_space(4.0);
    let full = stream.extra_targets.len() >= MAX_EXTRA_TARGETS;
    let add = ui.add_enabled(!full, Button::new(tr!("+ Añadir destino", "+ Add Target")));
    if full {
        add.on_disabled_hover_text(tr!("Máximo {} destinos adicionales.", "At most {} extra targets.", MAX_EXTRA_TARGETS));
    } else if add.clicked() {
        stream.add_extra_target();
    }
}

/// Why a target was not started: the session's video is HEVC or AV1, which FLV cannot carry.
pub(super) fn not_streamable() -> String {
    tr!(
        "El video de esta sesión no es H.264, que un stream necesita: detén la grabación y el búfer de repetición y vuelve a emitir.",
        "This session's video is not H.264, which a stream needs: stop the recording and the replay buffer, then go live again."
    )
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_record_starts_with_the_stream_and_stops_with_it_unless_kept() {
        assert!(auto_record_on_stream_start(true, false));
        assert!(!auto_record_on_stream_start(true, true), "a recording already running is left alone");
        assert!(!auto_record_on_stream_start(false, false));
        assert!(auto_record_stops_with_stream(true, false, true));
        assert!(!auto_record_stops_with_stream(true, true, true), "kept going when asked to");
        assert!(!auto_record_stops_with_stream(false, false, true), "a recording started by hand goes on");
        assert!(!auto_record_stops_with_stream(true, false, false), "already stopped");
    }

    #[test]
    fn stats_count_from_their_reset_and_a_new_session() {
        assert_eq!(counter_delta(150, 100), 50);
        assert_eq!(counter_delta(30, 100), 30, "a new session counts from zero again");
        assert_eq!(counter_delta(7, 0), 7);
        assert_eq!(share(0, 0), 0.0);
        assert!((share(5, 200) - 2.5).abs() < 1e-9);
        assert_eq!(time_left(3_600 * 1_000_000 / 8, 1_000_000).as_deref(), Some("1 h 00 min"));
        assert_eq!(time_left(1, 0), None);
        assert_eq!(clock_text(3_723), "01:02:03");
    }

    #[test]
    fn a_target_counts_as_healthy_until_it_fails_or_stops() {
        assert!(healthy(&StreamConnectionState::Reconnecting(2)));
        assert!(healthy(&StreamConnectionState::Connecting));
        assert!(!healthy(&StreamConnectionState::Failed("x".into())));
        assert!(!healthy(&StreamConnectionState::Stopped));
    }

    #[test]
    fn reset_stats_takes_the_counters_of_the_moment() {
        let mut app = super::super::tests::test_app();
        app.stream_ui.baseline = StatsBaseline { encoded: 9, lagged: 9, targets: HashMap::from([(1, (1, 1))]) };
        // Idle: nothing counted, nothing to count from.
        assert_eq!(app.current_counters(), StatsBaseline::default());
        assert!(app.target_rows().is_empty());
    }
}
