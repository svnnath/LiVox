//! Phone Mirroring's Android Pro tab (scrcpy over USB or Wi-Fi, with adb) and iOS tab (AirPlay
//! through UxPlay, or an HDMI capture card). scrcpy and UxPlay run as programs of their own
//! (`phone_tools`); their window joins the active scene and their sound the mixer once it opens.
//! adb, the download and the unpacking run on threads of their own, never on the UI's.

use std::sync::mpsc::TryRecvError;

use super::*;
use crate::config::{PhoneTab, ScrcpyConfig, UxPlayResolution};
use crate::phone::{self, AndroidDevice, DeviceStatus, MirrorWindow, ScrcpyProblem, Transport};
use crate::phone_tools::{self, DownloadStage, MirrorProcess, ScrcpyTools};

/// How long scrcpy's window is looked for once it starts.
const ATTACH_TIME: Duration = Duration::from_secs(12);
/// The phones adb sees are listed again this often while the Android tab shows.
const DEVICES_EVERY: Duration = Duration::from_secs(4);
const UXPLAY_RELEASES: &str = "https://github.com/leapbtw/uxplay-windows/releases";
const UXPLAY_WINGET: &str = "winget install leapbtw.uxplay";

/// How a message reads: done, worth a look, or failed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Level {
    Ok,
    Warn,
    Error,
}

/// What an adb task found.
struct TaskDone {
    /// What to tell the user (nothing when empty).
    result: Result<String, String>,
    devices: Option<Vec<AndroidDevice>>,
    /// A phone now reached over Wi-Fi, at this address.
    wifi: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MirrorKind {
    Scrcpy,
    /// `app`: uxplay-windows, the tray app (its arguments are in a file).
    UxPlay { app: bool },
}

/// A mirror running: its program (none while watching a uxplay-windows that was already
/// running), and what has been done with its window and sound.
struct Mirror {
    process: Option<MirrorProcess>,
    kind: MirrorKind,
    /// The window's title (scrcpy) and the program's file name (for its sound).
    title: String,
    exe: String,
    /// The phone's name, as shown.
    device: String,
    started: Instant,
    looked: Option<Instant>,
    /// The window put into the scene.
    attached: Option<SourceId>,
    audio_done: bool,
    audio_notice: bool,
    gave_up: bool,
}

/// The state of the Android Pro and iOS tabs.
#[derive(Default)]
pub(super) struct ProUi {
    /// scrcpy and adb, once looked for.
    scrcpy: Option<ScrcpyTools>,
    uxplay: Option<PathBuf>,
    looked: bool,
    devices: Vec<AndroidDevice>,
    task: Option<Receiver<TaskDone>>,
    last_devices: Option<Instant>,
    download: Option<Arc<Mutex<DownloadStage>>>,
    message: Option<(String, Level)>,
    mirror: Option<Mirror>,
    pair_address: String,
    pair_code: String,
    connect_address: String,
    cameras_listed: bool,
}

fn level_color(level: Level) -> Color32 {
    match level {
        Level::Ok => pal().green,
        Level::Warn => pal().amber,
        Level::Error => pal().red,
    }
}

fn transport_label(t: Transport) -> &'static str {
    match t {
        Transport::Usb => "USB",
        Transport::Wifi => "Wi-Fi",
    }
}

fn status_label(s: DeviceStatus) -> (&'static str, Color32) {
    match s {
        DeviceStatus::Ready => (tr!("Listo", "Ready"), pal().green),
        DeviceStatus::Unauthorized => (tr!("Sin autorizar", "Unauthorized"), pal().amber),
        DeviceStatus::Offline => (tr!("Desconectado", "Offline"), pal().red),
    }
}

fn device_text(d: &AndroidDevice) -> String {
    let name = d.name();
    let serial = if name == d.serial { String::new() } else { format!("  ·  {}", d.serial) };
    format!("{name}{serial}  ·  {}  ·  {}", transport_label(d.transport), status_label(d.status).0)
}

fn wrapped(ui: &mut egui::Ui, text: impl Into<String>, color: Color32) {
    ui.add(egui::Label::new(RichText::new(text.into()).color(color)).wrap());
}

fn numbered(ui: &mut egui::Ui, lines: &[&str]) {
    for (n, line) in lines.iter().enumerate() {
        wrapped(ui, format!("{}.  {line}", n + 1), pal().text_secondary);
    }
}

fn path_label(ui: &mut egui::Ui, path: &Path) {
    let text = path.display().to_string();
    ui.add(egui::Label::new(RichText::new(&text).small().monospace().color(pal().text_faint)).truncate()).on_hover_text(text);
}

fn pick_exe(name: &str) -> Option<PathBuf> {
    rfd::FileDialog::new().add_filter(name, &["exe"]).pick_file()
}

impl App {
    /// The phone picked for scrcpy: the one chosen last if adb still sees it, else the first
    /// that is ready.
    fn android_device(&self) -> Option<&AndroidDevice> {
        let devices = &self.phone.pro.devices;
        self.config.phone.scrcpy.serial.as_ref().and_then(|s| devices.iter().find(|d| &d.serial == s)).or_else(|| devices.iter().find(|d| d.status == DeviceStatus::Ready))
    }

    fn look_for_tools(&mut self) {
        let p = &mut self.phone.pro;
        p.scrcpy = phone_tools::find_scrcpy(self.config.phone.scrcpy.path.as_deref());
        p.uxplay = phone_tools::find_uxplay(self.config.phone.uxplay.path.as_deref());
        p.looked = true;
        if p.connect_address.is_empty() {
            p.connect_address = self.config.phone.last_android_wifi.clone().unwrap_or_default();
        }
    }

    fn say(&mut self, text: impl Into<String>, level: Level) {
        self.phone.pro.message = Some((text.into(), level));
    }

    /// Runs `work` with adb on a thread of its own; the phones are listed again after it.
    fn adb_task(&mut self, work: impl FnOnce(&Path) -> (Result<String, String>, Option<String>) + Send + 'static) {
        let Some(tools) = &self.phone.pro.scrcpy else { return };
        if self.phone.pro.task.is_some() {
            return;
        }
        let adb = tools.adb.clone();
        let (tx, rx) = mpsc::channel();
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            let (result, wifi) = work(&adb);
            let devices = phone_tools::adb_devices(&adb).ok();
            let _ = tx.send(TaskDone { result, devices, wifi });
            ctx.request_repaint();
        });
        self.phone.pro.task = Some(rx);
        self.phone.pro.last_devices = Some(Instant::now());
    }

    fn refresh_android_devices(&mut self) {
        self.adb_task(|adb| (phone_tools::adb_devices(adb).map(|_| String::new()), None));
    }

    fn start_scrcpy_download(&mut self) {
        if self.phone.pro.download.is_some() {
            return;
        }
        let stage = Arc::new(Mutex::new(DownloadStage::Checking));
        let ctx = self.ctx.clone();
        let shared = stage.clone();
        thread::spawn(move || {
            let set = |s: DownloadStage| {
                *shared.lock().unwrap() = s;
                ctx.request_repaint();
            };
            if let Err(e) = phone_tools::download_scrcpy(&set) {
                set(DownloadStage::Error(e));
            }
        });
        self.phone.pro.download = Some(stage);
    }

    /// Every frame: adb's answers, the download, and the mirror's process, window and sound.
    pub(super) fn phone_pro_upkeep(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.phone.pro.task {
            match rx.try_recv() {
                Ok(done) => {
                    self.phone.pro.task = None;
                    self.task_done(done);
                }
                Err(TryRecvError::Disconnected) => self.phone.pro.task = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        let stage = self.phone.pro.download.as_ref().map(|d| d.lock().unwrap().clone());
        match stage {
            Some(DownloadStage::Ready(path)) => {
                self.phone.pro.download = None;
                self.look_for_tools();
                self.say(tr!("scrcpy está listo: {}", "scrcpy is ready: {}", path.display()), Level::Ok);
                self.refresh_android_devices();
            }
            Some(DownloadStage::Error(e)) => {
                self.phone.pro.download = None;
                self.say(tr!("No se pudo descargar scrcpy: {}", "Could not download scrcpy: {}", e), Level::Error);
            }
            _ => {}
        }
        let android_shown = self.phone.open && self.config.phone.tab == PhoneTab::AndroidPro;
        if android_shown && self.phone.pro.scrcpy.is_some() && self.phone.pro.download.is_none() {
            if self.phone.pro.last_devices.is_none_or(|t| t.elapsed() >= DEVICES_EVERY) {
                self.refresh_android_devices();
            }
            ctx.request_repaint_after(DEVICES_EVERY);
        }
        self.mirror_upkeep(ctx);
    }

    fn task_done(&mut self, done: TaskDone) {
        if let Some(devices) = done.devices {
            self.phone.pro.devices = devices;
        }
        if let Some(endpoint) = done.wifi {
            self.config.phone.last_android_wifi = Some(endpoint.clone());
            self.config.phone.scrcpy.serial = Some(endpoint.clone());
            self.phone.pro.connect_address = endpoint;
        }
        match done.result {
            Ok(text) if text.is_empty() => {}
            Ok(text) => self.say(text, Level::Ok),
            Err(e) => self.say(e, Level::Error),
        }
    }

    fn mirror_upkeep(&mut self, ctx: &egui::Context) {
        let Some(mut m) = self.phone.pro.mirror.take() else { return };
        ctx.request_repaint_after(Duration::from_millis(500));
        let alive = m.process.as_mut().is_none_or(MirrorProcess::alive);
        let lines = m.process.as_ref().map(MirrorProcess::lines).unwrap_or_default();
        if !alive {
            let code = m.process.as_mut().and_then(MirrorProcess::exit_code);
            let last = lines.iter().rev().find(|l| !l.trim().is_empty()).cloned().unwrap_or_default();
            match m.kind {
                MirrorKind::Scrcpy => match lines.iter().find_map(|l| phone::scrcpy_problem([l.as_str()]).filter(|p| *p != ScrcpyProblem::NoAudio)) {
                    Some(ScrcpyProblem::Unauthorized) => self.say(tr!("El teléfono no está autorizado: toca Permitir en su pantalla.", "The phone is not authorized: tap Allow on its screen."), Level::Error),
                    Some(ScrcpyProblem::NoDevice) => self.say(tr!("scrcpy no encontró el teléfono. Revisa el cable o la conexión Wi-Fi.", "scrcpy did not find the phone. Check the cable or the Wi-Fi connection."), Level::Error),
                    _ if code.is_some_and(|c| c != 0) => self.say(tr!("scrcpy se cerró: {}", "scrcpy closed: {}", last), Level::Error),
                    _ => self.say(tr!("La duplicación terminó.", "Mirroring ended."), Level::Warn),
                },
                // A uxplay-windows already running took over and this one left: its window is
                // watched for all the same.
                MirrorKind::UxPlay { app: true } if code == Some(0) && m.started.elapsed() < Duration::from_secs(8) => {
                    self.say(
                        tr!(
                            "uxplay-windows ya estaba abierto: se usa ese. Reinícialo desde su icono de la bandeja para aplicar el nombre.",
                            "uxplay-windows was already open: that one is used. Restart it from its tray icon to apply the name."
                        ),
                        Level::Warn,
                    );
                    m.process = None;
                    self.phone.pro.mirror = Some(m);
                    return;
                }
                MirrorKind::UxPlay { .. } => self.say(tr!("UxPlay se cerró: {}", "UxPlay closed: {}", last), if code == Some(0) { Level::Warn } else { Level::Error }),
            }
            return;
        }
        if m.kind == MirrorKind::Scrcpy && self.config.phone.scrcpy.audio && !m.audio_notice && phone::scrcpy_problem(lines.iter().map(String::as_str)) == Some(ScrcpyProblem::NoAudio) {
            m.audio_notice = true;
            self.say(
                tr!(
                    "Este teléfono no puede duplicar su sonido (Android 10 o anterior, o bloqueado en Android 11): solo se duplica la imagen.",
                    "This phone cannot mirror its sound (Android 10 or older, or locked on Android 11): mirroring the picture only."
                ),
                Level::Warn,
            );
        }
        let (capture, audio) = match m.kind {
            MirrorKind::Scrcpy => (self.config.phone.scrcpy.auto_capture, self.config.phone.scrcpy.auto_audio && self.config.phone.scrcpy.audio),
            MirrorKind::UxPlay { .. } => (self.config.phone.uxplay.auto_capture, self.config.phone.uxplay.auto_audio),
        };
        // scrcpy's window opens within seconds; UxPlay's each time an iPhone starts mirroring.
        let (every, looking) = match m.kind {
            MirrorKind::Scrcpy => (Duration::from_millis(500), m.attached.is_none() && m.started.elapsed() < ATTACH_TIME),
            MirrorKind::UxPlay { .. } => (Duration::from_secs(1), true),
        };
        if (capture || audio) && looking && m.looked.is_none_or(|t| t.elapsed() >= every) {
            m.looked = Some(Instant::now());
            self.refresh_source_list();
            let want = match m.kind {
                MirrorKind::Scrcpy => MirrorWindow::Titled(&m.title),
                MirrorKind::UxPlay { .. } => MirrorWindow::UxPlay,
            };
            if let Some(id) = phone::find_mirror_window(&self.sources, want)
                && m.attached != Some(id)
            {
                m.attached = Some(id);
                if capture {
                    self.select_source(ctx, id);
                }
                if audio && !m.audio_done {
                    m.audio_done = true;
                    self.capture_mirror_audio(&m.exe);
                }
            }
        }
        if m.kind == MirrorKind::Scrcpy && capture && m.attached.is_none() && !m.gave_up && m.started.elapsed() >= ATTACH_TIME {
            m.gave_up = true;
            self.say(tr!("No se encontró la ventana de scrcpy: añádela con Fuentes › Captura de ventana.", "scrcpy's window was not found: add it with Sources › Window Capture."), Level::Warn);
        }
        self.phone.pro.mirror = Some(m);
    }

    /// The mirror's program as an application channel of the mixer (once its window is up).
    fn capture_mirror_audio(&mut self, exe: &str) {
        if self.config.app_audios.iter().any(|a| a.exe.eq_ignore_ascii_case(exe)) {
            // Added before, while it was not running: started now that it is.
            self.restart_app_audios();
        } else if !self.add_app_audio(exe.to_owned()) {
            self.say(tr!("Ya hay {} aplicaciones en el mezclador: el sonido de {} no se añadió.", "The mixer already has {} applications: {}'s sound was not added.", crate::config::MAX_APP_AUDIO, exe), Level::Warn);
        }
    }

    fn start_scrcpy(&mut self) {
        let Some(tools) = self.phone.pro.scrcpy.clone() else { return };
        let Some(device) = self.android_device().filter(|d| d.status == DeviceStatus::Ready).cloned() else {
            self.say(tr!("Elige un teléfono que esté Listo.", "Pick a phone that is Ready."), Level::Warn);
            return;
        };
        self.stop_mirror();
        let title = phone::scrcpy_window_title(&device.serial);
        let args = phone::scrcpy_args(&self.config.phone.scrcpy, &device.serial, &title);
        match MirrorProcess::spawn(&tools.scrcpy, &args) {
            Ok(process) => {
                self.config.phone.scrcpy.serial = Some(device.serial.clone());
                self.phone.pro.message = None;
                self.phone.pro.mirror = Some(Mirror {
                    process: Some(process),
                    kind: MirrorKind::Scrcpy,
                    title,
                    exe: "scrcpy.exe".into(),
                    device: device.name().to_owned(),
                    started: Instant::now(),
                    looked: None,
                    attached: None,
                    audio_done: false,
                    audio_notice: false,
                    gave_up: false,
                });
            }
            Err(e) => self.say(tr!("No se pudo iniciar scrcpy: {}", "Could not start scrcpy: {}", e), Level::Error),
        }
    }

    fn start_uxplay(&mut self) {
        let Some(exe) = self.phone.pro.uxplay.clone() else { return };
        self.stop_mirror();
        let app = phone_tools::is_uxplay_windows(&exe);
        let args = phone::uxplay_args(&self.config.phone.uxplay);
        let spawned = if app {
            // uxplay-windows reads its arguments from a file, not from its command line.
            if let Err(e) = phone_tools::write_uxplay_windows_arguments(&args) {
                self.say(tr!("No se pudo escribir la configuración de uxplay-windows: {}", "Could not write uxplay-windows' settings: {}", e), Level::Warn);
            }
            MirrorProcess::spawn(&exe, &[])
        } else {
            MirrorProcess::spawn(&exe, &args)
        };
        match spawned {
            Ok(process) => {
                if !matches!(self.phone.pro.message, Some((_, Level::Warn))) {
                    self.phone.pro.message = None;
                }
                let name = exe.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "uxplay.exe".into());
                self.phone.pro.mirror = Some(Mirror {
                    process: Some(process),
                    kind: MirrorKind::UxPlay { app },
                    title: String::new(),
                    exe: name,
                    device: "iPhone".into(),
                    started: Instant::now(),
                    looked: None,
                    attached: None,
                    audio_done: false,
                    audio_notice: false,
                    gave_up: false,
                });
            }
            Err(e) => self.say(tr!("No se pudo iniciar UxPlay: {}", "Could not start UxPlay: {}", e), Level::Error),
        }
    }

    /// Stops scrcpy or UxPlay (its job ends it and all it started).
    pub(super) fn stop_mirror(&mut self) {
        self.phone.pro.mirror = None;
    }

    fn message_line(&self, ui: &mut egui::Ui) {
        if let Some((text, level)) = &self.phone.pro.message {
            wrapped(ui, text, level_color(*level));
        }
    }

    pub(super) fn android_tab(&mut self, ui: &mut egui::Ui) {
        if !self.phone.pro.looked {
            self.look_for_tools();
        }
        let busy = self.phone.pro.task.is_some();
        // scrcpy itself: found, or downloaded in one click.
        ui.horizontal(|ui| match self.phone.pro.scrcpy.clone() {
            Some(tools) => {
                ui.label(RichText::new(tr!("•  scrcpy encontrado", "•  scrcpy found")).color(pal().green));
                path_label(ui, &tools.scrcpy);
            }
            None => {
                ui.label(RichText::new(tr!("•  scrcpy no está instalado", "•  scrcpy is not installed")).color(pal().amber));
            }
        });
        ui.horizontal(|ui| {
            let downloading = self.phone.pro.download.is_some();
            let label = if self.phone.pro.scrcpy.is_some() { tr!("Actualizar scrcpy", "Update scrcpy") } else { tr!("Descargar scrcpy (1 clic)", "Download scrcpy (1-click)") };
            let tone = if self.phone.pro.scrcpy.is_some() { Tone::Quiet } else { Tone::Primary };
            if ui.add_enabled_ui(!downloading && self.phone.pro.mirror.is_none(), |ui| toned_button(ui, tone, label, vec2(0.0, 24.0))).inner.clicked() {
                self.start_scrcpy_download();
            }
            if ui.button(tr!("Buscar scrcpy.exe…", "Browse scrcpy.exe…")).clicked()
                && let Some(path) = pick_exe("scrcpy.exe")
            {
                self.config.phone.scrcpy.path = Some(path);
                self.look_for_tools();
            }
            if let Some(stage) = self.phone.pro.download.as_ref().map(|d| d.lock().unwrap().clone()) {
                let text = match stage {
                    DownloadStage::Checking => tr!("Buscando la última versión…", "Checking the latest release…").to_owned(),
                    DownloadStage::Downloading(v) => tr!("Descargando scrcpy {}…", "Downloading scrcpy {}…", v),
                    DownloadStage::Verifying => tr!("Verificando SHA-256…", "Verifying SHA-256…").to_owned(),
                    DownloadStage::Extracting => tr!("Extrayendo…", "Extracting…").to_owned(),
                    DownloadStage::Ready(_) | DownloadStage::Error(_) => String::new(),
                };
                ui.spinner();
                ui.label(RichText::new(text).color(pal().text_secondary));
            }
        });
        ui.label(RichText::new(tr!("Se descarga de GitHub (Genymobile/scrcpy, Apache 2.0) a %APPDATA%\\livox\\tools\\scrcpy.", "Downloaded from GitHub (Genymobile/scrcpy, Apache 2.0) into %APPDATA%\\livox\\tools\\scrcpy.")).small().color(pal().text_faint));
        self.message_line(ui);
        ui.add_space(4.0);
        egui::CollapsingHeader::new(tr!("Cómo activar la depuración USB (3 pasos)", "How to turn on USB debugging (3 steps)"))
            .id_salt("usb debugging guide")
            .default_open(self.phone.pro.devices.is_empty())
            .show(ui, |ui| {
                numbered(
                    ui,
                    &[
                        tr!("Ajustes › Información del teléfono › toca Número de compilación 7 veces.", "Settings › About phone › tap Build number 7 times."),
                        tr!("Opciones de desarrollador › activa Depuración USB.", "Developer options › turn on USB debugging."),
                        tr!("Conecta el cable USB › toca Permitir en la pantalla del teléfono.", "Plug in the USB cable › tap Allow on the phone's screen."),
                    ],
                );
            });
        let Some(_) = self.phone.pro.scrcpy else { return };

        ui.add_space(6.0);
        group_title(ui, tr!("Teléfonos", "Phones"));
        ui.horizontal(|ui| {
            let shown = self.android_device().map(device_text).unwrap_or_else(|| tr!("Ningún teléfono encontrado", "No phone found").to_owned());
            let mut picked = None;
            ComboBox::from_id_salt("android device").width(380.0).selected_text(shown).show_ui(ui, |ui| {
                for d in &self.phone.pro.devices {
                    let selected = self.config.phone.scrcpy.serial.as_deref() == Some(&d.serial);
                    if ui.selectable_label(selected, RichText::new(device_text(d)).color(status_label(d.status).1)).clicked() {
                        picked = Some(d.serial.clone());
                    }
                }
            });
            if let Some(serial) = picked {
                self.config.phone.scrcpy.serial = Some(serial);
            }
            if ui.add_enabled(!busy, Button::new(tr!("Actualizar", "Refresh")).small()).clicked() {
                self.refresh_android_devices();
            }
            if busy {
                ui.spinner();
            }
        });
        let device = self.android_device().cloned();
        if device.as_ref().is_some_and(|d| d.status == DeviceStatus::Unauthorized) {
            wrapped(ui, tr!("Toca Permitir en la pantalla del teléfono (marca Permitir siempre desde este ordenador).", "Tap Allow on the phone's screen (tick Always allow from this computer)."), pal().amber);
        }

        ui.add_space(6.0);
        group_title(ui, tr!("Inalámbrico (Wi-Fi)", "Wireless (Wi-Fi)"));
        let usb_ready = device.as_ref().filter(|d| d.transport == Transport::Usb && d.status == DeviceStatus::Ready).cloned();
        ui.horizontal(|ui| {
            let switch = ui.add_enabled(!busy && usb_ready.is_some(), Button::new(tr!("Cambiar de USB a Wi-Fi (1 clic)", "Switch USB › Wi-Fi (1-click)")));
            if switch.on_hover_text(tr!("El teléfono por USB y en la misma Wi-Fi que el ordenador.", "The phone on USB and on the same Wi-Fi as the computer.")).clicked()
                && let Some(d) = usb_ready
            {
                self.adb_task(move |adb| match phone_tools::adb_switch_to_wifi(adb, &d.serial) {
                    Ok(endpoint) => (Ok(tr!("Conectado por Wi-Fi en {}: ya puedes desconectar el cable USB.", "Connected over Wi-Fi at {}: the USB cable can be unplugged now.", endpoint)), Some(endpoint)),
                    Err(e) => (Err(e), None),
                });
            }
        });
        egui::Grid::new("android wireless").num_columns(2).spacing([8.0, 6.0]).show(ui, |ui| {
            ui.label(tr!("IP:Puerto", "IP:Port"));
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.phone.pro.connect_address).hint_text("192.168.1.23:5555").font(egui::TextStyle::Monospace).desired_width(170.0).char_limit(21));
                let endpoint = phone::parse_endpoint(&self.phone.pro.connect_address, Some(5555));
                if ui.add_enabled(!busy && endpoint.is_some(), Button::new(tr!("Conectar", "Connect"))).clicked()
                    && let Some(endpoint) = endpoint
                {
                    let endpoint = endpoint.to_string();
                    self.adb_task(move |adb| match phone_tools::adb_connect(adb, &endpoint) {
                        Ok(e) => (Ok(tr!("Conectado a {}.", "Connected to {}.", e)), Some(e)),
                        Err(e) => (Err(e), None),
                    });
                }
                if ui.add_enabled(!busy && endpoint.is_some(), Button::new(tr!("Desconectar", "Disconnect"))).clicked()
                    && let Some(endpoint) = endpoint
                {
                    let endpoint = endpoint.to_string();
                    self.adb_task(move |adb| (phone_tools::adb_disconnect(adb, &endpoint).map(|()| tr!("Desconectado de {}.", "Disconnected from {}.", endpoint)), None));
                }
            });
            ui.end_row();
        });
        egui::CollapsingHeader::new(tr!("Android 11+: emparejar con Depuración inalámbrica (sin cable)", "Android 11+: pair with Wireless debugging (no cable)")).id_salt("android pairing").show(ui, |ui| {
            wrapped(
                ui,
                tr!(
                    "Opciones de desarrollador › Depuración inalámbrica › Vincular dispositivo con código. Escribe la IP:Puerto y el código que muestra el teléfono.",
                    "Developer options › Wireless debugging › Pair device with pairing code. Type the IP:Port and the code the phone shows."
                ),
                pal().text_secondary,
            );
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.phone.pro.pair_address).hint_text("192.168.1.23:37155").font(egui::TextStyle::Monospace).desired_width(170.0).char_limit(21));
                ui.add(egui::TextEdit::singleline(&mut self.phone.pro.pair_code).hint_text("123456").font(egui::TextStyle::Monospace).desired_width(70.0).char_limit(6));
                let pair = phone::parse_endpoint(&self.phone.pro.pair_address, None).filter(|_| phone::valid_pair_code(&self.phone.pro.pair_code));
                if ui.add_enabled(!busy && pair.is_some(), Button::new(tr!("Emparejar", "Pair"))).clicked()
                    && let Some(pair) = pair
                {
                    let code = self.phone.pro.pair_code.clone();
                    let connect = phone::parse_endpoint(&self.phone.pro.connect_address, None).map(|e| e.to_string());
                    self.adb_task(move |adb| {
                        if let Err(e) = phone_tools::adb_pair(adb, &pair.to_string(), &code) {
                            return (Err(e), None);
                        }
                        match connect {
                            Some(endpoint) => match phone_tools::adb_connect(adb, &endpoint) {
                                Ok(e) => (Ok(tr!("Conectado a {}.", "Connected to {}.", e)), Some(e)),
                                Err(e) => (Err(e), None),
                            },
                            None => (
                                Ok(tr!(
                                    "Emparejado. Escribe en IP:Puerto la dirección que muestra Depuración inalámbrica y pulsa Conectar.",
                                    "Paired. Type the IP address & Port shown under Wireless debugging into IP:Port and press Connect."
                                )
                                .to_owned()),
                                None,
                            ),
                        }
                    });
                }
            });
        });

        ui.add_space(6.0);
        group_title(ui, tr!("Duplicación", "Mirroring"));
        let running = self.phone.pro.mirror.as_ref().is_some_and(|m| m.kind == MirrorKind::Scrcpy);
        ui.add_enabled_ui(!running, |ui| scrcpy_settings(ui, &mut self.config.phone.scrcpy));
        ui.checkbox(&mut self.config.phone.scrcpy.auto_capture, tr!("Capturar en la escena activa automáticamente", "Auto-capture into active Scene"));
        ui.checkbox(&mut self.config.phone.scrcpy.auto_audio, tr!("Capturar el audio del teléfono automáticamente", "Auto-capture phone audio"));
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if running {
                if toned_button(ui, Tone::Live, tr!("Detener duplicación", "Stop Mirroring"), vec2(150.0, 26.0)).clicked() {
                    self.stop_mirror();
                }
                let name = self.phone.pro.mirror.as_ref().map(|m| m.device.clone()).unwrap_or_default();
                ui.label(RichText::new(tr!("•  Duplicando {}", "•  Mirroring {}", name)).color(pal().green));
            } else {
                let ready = device.as_ref().is_some_and(|d| d.status == DeviceStatus::Ready);
                if ui.add_enabled_ui(ready, |ui| toned_button(ui, Tone::Primary, tr!("Iniciar duplicación", "Start Mirroring"), vec2(150.0, 26.0))).inner.clicked() {
                    self.start_scrcpy();
                }
            }
        });
        ui.label(RichText::new(tr!("No minimices la ventana de scrcpy: puede quedar detrás de otras ventanas.", "Don't minimize scrcpy's window: it can sit behind other windows.")).small().color(pal().text_secondary));
    }

    pub(super) fn ios_tab(&mut self, ui: &mut egui::Ui) {
        if !self.phone.pro.looked {
            self.look_for_tools();
        }
        group_title(ui, tr!("iPhone y iPad por Wi-Fi (AirPlay)", "iPhone & iPad over Wi-Fi (AirPlay)"));
        match self.phone.pro.uxplay.clone() {
            None => {
                wrapped(
                    ui,
                    tr!(
                        "Duplicación de pantalla nativa del iPhone, sin ninguna app en él, con el receptor AirPlay gratuito UxPlay. Instala uxplay-windows y vuelve aquí.",
                        "The iPhone's own Screen Mirroring, no app on it, through the free UxPlay AirPlay receiver. Install uxplay-windows and come back here."
                    ),
                    pal().text,
                );
                ui.horizontal_wrapped(|ui| {
                    if toned_button(ui, Tone::Primary, tr!("Abrir la página de UxPlay para Windows", "Open UxPlay for Windows releases"), vec2(0.0, 24.0)).clicked() {
                        open_url(UXPLAY_RELEASES);
                    }
                    if ui.button(tr!("Copiar «winget install leapbtw.uxplay»", "Copy 'winget install leapbtw.uxplay'")).clicked() {
                        ui.ctx().copy_text(UXPLAY_WINGET.to_owned());
                        self.say(tr!("Copiado: pégalo en Terminal y vuelve a buscar.", "Copied: paste it into Terminal, then look again."), Level::Ok);
                    }
                });
                ui.horizontal(|ui| {
                    if ui.button(tr!("Buscar uxplay.exe…", "Browse uxplay.exe…")).clicked()
                        && let Some(path) = pick_exe("uxplay.exe")
                    {
                        self.config.phone.uxplay.path = Some(path);
                        self.look_for_tools();
                    }
                    if ui.button(tr!("Buscar de nuevo", "Look again")).clicked() {
                        self.look_for_tools();
                    }
                });
                self.message_line(ui);
            }
            Some(exe) => {
                let running = self.phone.pro.mirror.as_ref().is_some_and(|m| matches!(m.kind, MirrorKind::UxPlay { .. }));
                ui.horizontal(|ui| {
                    ui.label(RichText::new(tr!("•  UxPlay encontrado", "•  UxPlay found")).color(pal().green));
                    path_label(ui, &exe);
                });
                ui.add_enabled_ui(!running, |ui| {
                    egui::Grid::new("uxplay settings").num_columns(2).spacing([8.0, 6.0]).show(ui, |ui| {
                        ui.label(tr!("Nombre del receptor", "Receiver name"));
                        ui.horizontal(|ui| {
                            ui.add(egui::TextEdit::singleline(&mut self.config.phone.uxplay.name).desired_width(160.0).char_limit(40));
                            if ui.small_button(tr!("Buscar…", "Browse…")).clicked()
                                && let Some(path) = pick_exe("uxplay.exe")
                            {
                                self.config.phone.uxplay.path = Some(path);
                                self.look_for_tools();
                            }
                        });
                        ui.end_row();
                        ui.label(tr!("Resolución", "Resolution"));
                        let label = |r: UxPlayResolution| match r {
                            UxPlayResolution::Auto => tr!("Automática", "Automatic").to_owned(),
                            UxPlayResolution::P720 => "1280×720 · 60".to_owned(),
                            UxPlayResolution::P1080 => "1920×1080 · 60".to_owned(),
                            UxPlayResolution::P1440 => "2560×1440 · 60".to_owned(),
                        };
                        combo(ui, "uxplay resolution", &mut self.config.phone.uxplay.resolution, &UxPlayResolution::ALL, label, 160.0);
                        ui.end_row();
                    });
                    ui.checkbox(&mut self.config.phone.uxplay.nohold, tr!("Otro dispositivo puede tomar el relevo (-nohold)", "Another device can take over (-nohold)"));
                });
                if phone_tools::is_uxplay_windows(&exe) {
                    let text = match phone_tools::uxplay_windows_arguments().1 {
                        Some(_) => tr!("uxplay-windows usa el archivo de argumentos del administrador: el nombre y la resolución se fijan allí.", "uxplay-windows uses the administrator's arguments file: the name and resolution are set there."),
                        None => tr!("LiVox guarda estos ajustes en el archivo arguments.txt de uxplay-windows.", "LiVox saves these settings into uxplay-windows' arguments.txt."),
                    };
                    ui.label(RichText::new(text).small().color(pal().text_faint));
                }
                ui.checkbox(&mut self.config.phone.uxplay.auto_capture, tr!("Capturar en la escena activa automáticamente", "Auto-capture into active Scene"));
                ui.checkbox(&mut self.config.phone.uxplay.auto_audio, tr!("Capturar el audio del teléfono automáticamente", "Auto-capture phone audio"));
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if running {
                        if toned_button(ui, Tone::Live, tr!("Detener receptor AirPlay", "Stop AirPlay Receiver"), vec2(170.0, 26.0)).clicked() {
                            self.stop_mirror();
                        }
                        let attached = self.phone.pro.mirror.as_ref().is_some_and(|m| m.attached.is_some());
                        let (text, color) = if attached { (tr!("•  Duplicando", "•  Mirroring"), pal().green) } else { (tr!("•  Esperando al iPhone…", "•  Waiting for the iPhone…"), pal().amber) };
                        ui.label(RichText::new(text).color(color));
                    } else if toned_button(ui, Tone::Primary, tr!("Iniciar receptor AirPlay", "Start AirPlay Receiver"), vec2(170.0, 26.0)).clicked() {
                        self.start_uxplay();
                    }
                });
                self.message_line(ui);
                let name = phone::receiver_name(&self.config.phone.uxplay.name);
                wrapped(ui, tr!("En el iPhone: Centro de control › Duplicar pantalla › «{}».", "On the iPhone: Control Center › Screen Mirroring › '{}'.", name), pal().accent_bright);
                wrapped(ui, tr!("El iPhone y el ordenador en la misma Wi-Fi; permite UxPlay en el Firewall de Windows.", "The iPhone and the computer on the same Wi-Fi; allow UxPlay in Windows Firewall."), pal().text_secondary);
            }
        }

        ui.add_space(8.0);
        group_title(ui, tr!("iPhone por cable (USB)", "iPhone over a cable (USB)"));
        ui.label(RichText::new(tr!("Capturadora HDMI con adaptador USB-C / Lightning a HDMI", "HDMI capture card with a USB-C / Lightning to HDMI adapter")).color(pal().text));
        if !self.phone.pro.cameras_listed {
            self.phone.pro.cameras_listed = true;
            self.cameras = camera::list_devices();
        }
        let mut chosen = None;
        egui::Frame::new().show(ui, |ui| {
            if self.cameras.is_empty() {
                ui.label(RichText::new(tr!("No se ha encontrado ninguna cámara", "No camera found")).color(pal().text_secondary));
            }
            for device in &self.cameras {
                ui.horizontal(|ui| {
                    ui.add(egui::Label::new(RichText::new(&device.name).color(pal().text_secondary)).truncate());
                    if ui.small_button(tr!("Añadir a la escena", "Add to Scene")).clicked() {
                        chosen = Some(device.clone());
                    }
                });
            }
        });
        if ui.small_button(tr!("Actualizar", "Refresh")).clicked() {
            self.cameras = camera::list_devices();
        }
        if let Some(device) = chosen {
            let ctx = self.ctx.clone();
            self.set_scene_camera(&ctx, device);
        }
        ui.add_space(4.0);
        wrapped(
            ui,
            tr!(
                "Apple reserva la duplicación por USB de QuickTime para macOS. En Windows, sin capturadora, usa el modo Fácil con el Punto de acceso personal por USB del iPhone.",
                "Apple keeps QuickTime's USB mirroring to macOS. On Windows without a capture card, use Easy mode with the iPhone's Personal Hotspot over USB."
            ),
            pal().text_secondary,
        );
        if ui.button(tr!("Abrir el modo Fácil", "Open Easy mode")).clicked() {
            self.config.phone.tab = PhoneTab::Easy;
        }
    }
}

/// scrcpy's picture and control settings.
fn scrcpy_settings(ui: &mut egui::Ui, s: &mut ScrcpyConfig) {
    egui::Grid::new("scrcpy settings").num_columns(2).spacing([8.0, 6.0]).show(ui, |ui| {
        ui.label(tr!("Tamaño máximo", "Max size"));
        let size = |v: u32| if v == 0 { tr!("Original", "Original").to_owned() } else { format!("{v} px") };
        combo(ui, "scrcpy size", &mut s.max_size, &ScrcpyConfig::MAX_SIZES, size, 120.0);
        ui.end_row();
        ui.label(tr!("FPS máximos", "Max FPS"));
        combo(ui, "scrcpy fps", &mut s.max_fps, &ScrcpyConfig::MAX_FPS, |v| v.to_string(), 120.0);
        ui.end_row();
        ui.label(tr!("Tasa de bits", "Bitrate"));
        ui.add(egui::DragValue::new(&mut s.bitrate_mbps).range(1..=100).suffix(" Mbps").speed(0.2));
        ui.end_row();
    });
    ui.checkbox(&mut s.audio, tr!("Audio del teléfono (Android 11+)", "Phone audio (Android 11+)"));
    ui.checkbox(&mut s.no_control, tr!("Solo duplicar (sin ratón ni teclado)", "Mirror only (no mouse or keyboard)"));
    ui.checkbox(&mut s.borderless, tr!("Ventana sin bordes", "Borderless window"));
    ui.add_enabled_ui(!s.no_control, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut s.turn_screen_off, tr!("Apagar la pantalla del teléfono", "Turn the phone's screen off"));
            ui.checkbox(&mut s.stay_awake, tr!("Mantener despierto", "Stay awake"));
            ui.checkbox(&mut s.show_touches, tr!("Mostrar toques", "Show touches"));
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::test_app;
    use crate::i18n::TEST_LOCK as LANGUAGE;

    /// Each tab of the Phone Mirroring window, with phones listed and the tools found, in every
    /// language: drawn without a panic, no wider than the Settings dialog's 660 px.
    #[test]
    fn the_phone_window_fits_in_every_language() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let devices = phone::parse_adb_devices("List of devices attached\nR58N123ABC device model:SM_A525F\n192.168.1.23:5555 device model:Pixel_8_Pro\n0123456789ABCDEF unauthorized\n");
        for language in i18n::Language::ALL {
            i18n::set(language);
            for tab in [PhoneTab::Easy, PhoneTab::AndroidPro, PhoneTab::IosAirPlay] {
                for found in [false, true] {
                    let mut app = test_app();
                    app.config.phone.tab = tab;
                    app.phone.open = true;
                    let pro = &mut app.phone.pro;
                    (pro.looked, pro.cameras_listed) = (true, true);
                    if found {
                        pro.scrcpy = Some(ScrcpyTools { scrcpy: PathBuf::from(r"C:\Users\someone\AppData\Roaming\livox\tools\scrcpy\scrcpy.exe"), adb: PathBuf::from("adb.exe") });
                        pro.uxplay = Some(PathBuf::from(r"C:\Program Files\uxplay-windows\uxplay-windows.exe"));
                        pro.devices = devices.clone();
                        pro.message = Some((tr!("Ya hay {} aplicaciones en el mezclador: el sonido de {} no se añadió.", "The mixer already has {} applications: {}'s sound was not added.", 8, "scrcpy.exe"), Level::Warn));
                    }
                    let ctx = egui::Context::default();
                    apply_theme(&ctx, crate::config::Theme::ModernDark);
                    for _ in 0..4 {
                        let input = egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1366.0, 768.0))), ..Default::default() };
                        let mut output = ctx.run_ui(input, |ui| app.phone_window(ui.ctx()));
                        output.textures_delta.clear();
                    }
                    let rect = ctx.memory(|m| m.area_rect(egui::Id::unique("phone mirroring"))).expect("the window was shown");
                    assert!(rect.width() <= 660.0, "{language:?} {tab:?} found={found}: {} px", rect.width());
                }
            }
        }
        i18n::set(i18n::Language::Spanish);
    }
}
