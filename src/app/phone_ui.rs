//! The Phone Mirroring window: Easy mode (an RTMP app on the phone streams to LiVox's own
//! receiver over Wi-Fi or USB tethering, no ADB, Android and iPhone alike), and the Android Pro
//! (scrcpy) and iOS (AirPlay, capture card) tabs of `phone_pro_ui`. Also what keeps the scene's
//! Phone Mirroring layers (their shape, their black bars cut) and the Phone Audio channel in step
//! with the receiver.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};

use super::*;
use crate::config::PhoneTab;
use crate::overlay::Bitmap;
use crate::phone::{self, InterfaceKind, LocalInterface, Notice, PhoneMirrorReceiver};
use crate::qr::{Ecc, QrCode};
use crate::scene::{LayerKind, PhoneMirrorItem};

/// Phone Mirroring's state in the app: the receiver while it runs, and the window's.
#[derive(Default)]
pub(super) struct PhoneUi {
    pub open: bool,
    pub receiver: Option<PhoneMirrorReceiver>,
    /// The Phone Audio channel, while the receiver runs.
    pub audio: Option<Input>,
    /// Why the receiver could not start.
    error: Option<String>,
    /// The receiver started during a session: its sound joins the next one.
    pub late_audio: bool,
    interfaces: Vec<LocalInterface>,
    /// The QR code shown, and the text it says.
    qr: Option<(String, TextureHandle, usize)>,
    /// The size of the picture each Phone Mirroring layer last showed (black bars cut).
    shapes: HashMap<u64, (u32, u32)>,
    /// The Android Pro and iOS tabs.
    pub pro: super::phone_pro_ui::ProUi,
}

impl PhoneUi {
    /// The phone's last picture, while one mirrors.
    pub fn frame(&self) -> Option<Arc<Bitmap>> {
        self.receiver.as_ref().and_then(PhoneMirrorReceiver::frame)
    }

    /// The share of the phone's picture its black bars take, for the layers that cut them.
    pub fn bars(&self) -> Option<crate::scene::Crop> {
        let (frame, bars) = self.receiver.as_ref()?.frame_and_bars()?;
        bars_share(frame.width, frame.height, bars?)
    }
}

/// A crop in pixels of a `width` × `height` picture as shares of it; `None` if it does not fit.
fn bars_share(width: u32, height: u32, c: phone::Crop) -> Option<crate::scene::Crop> {
    if width == 0 || height == 0 || c.width == 0 || c.height == 0 || c.x + c.width > width || c.y + c.height > height {
        return None;
    }
    let (w, h) = (width as f32, height as f32);
    Some(crate::scene::Crop { left: c.x as f32 / w, top: c.y as f32 / h, right: (width - c.x - c.width) as f32 / w, bottom: (height - c.y - c.height) as f32 / h })
}

/// A QR code as an image: a dark module a black pixel, with the 4-module white quiet zone.
fn qr_image(code: &QrCode) -> egui::ColorImage {
    const QUIET: usize = 4;
    let n = code.size + 2 * QUIET;
    let mut pixels = Vec::with_capacity(n * n);
    for y in 0..n {
        for x in 0..n {
            let dark = x >= QUIET && y >= QUIET && code.dark(x - QUIET, y - QUIET);
            pixels.push(if dark { Color32::BLACK } else { Color32::WHITE });
        }
    }
    egui::ColorImage::new([n, n], pixels)
}

fn kind_label(kind: InterfaceKind) -> &'static str {
    match kind {
        InterfaceKind::UsbTethering => tr!("Anclaje USB", "USB tethering"),
        InterfaceKind::WiFi => "Wi-Fi",
        InterfaceKind::Ethernet => "Ethernet",
        InterfaceKind::Other => tr!("Otra", "Other"),
    }
}

fn interface_text(i: &LocalInterface) -> String {
    format!("{}  ·  {}  ·  {}", i.ip, kind_label(i.kind), i.name)
}

/// What a notice from the receiver says, and whether it is an error (red) or a warning.
fn notice_text(notice: &Notice) -> (String, bool) {
    match notice {
        Notice::UnsupportedVideo(codec) => (
            tr!("Códec de vídeo no compatible ({}): cambia la app del teléfono a H.264", "Unsupported video codec ({}) — switch the phone app to H.264", codec),
            true,
        ),
        Notice::UnsupportedAudio(codec) => (
            tr!("Códec de audio no compatible ({}): cambia la app del teléfono a AAC", "Unsupported audio codec ({}) — switch the phone app to AAC", codec),
            false,
        ),
        Notice::Rejected { wrong_key: true } => {
            (tr!("Un teléfono usó una clave de transmisión incorrecta.", "A phone used a wrong Stream Key.").to_owned(), true)
        }
        Notice::Rejected { wrong_key: false } => {
            (tr!("Otro teléfono ya está duplicando: solo se acepta uno a la vez.", "Another phone is already mirroring: one at a time.").to_owned(), false)
        }
        Notice::Decoder(e) => (tr!("Error del decodificador: {}", "Decoder error: {}", e), true),
        Notice::Disconnected(None) => (tr!("El teléfono dejó de transmitir.", "The phone stopped streaming.").to_owned(), false),
        Notice::Disconnected(Some(e)) => (tr!("El teléfono se desconectó: {}", "The phone disconnected: {}", e), false),
        Notice::TooLarge(w, h) => (
            tr!("La imagen del teléfono ({}×{}) supera 3840×2160: baja la resolución en la app.", "The phone's picture ({}×{}) is larger than 3840×2160: lower the resolution in the app.", w, h),
            true,
        ),
    }
}

/// A value to copy: shown in monospace, selectable, with a Copy button.
fn copy_row(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.label(label);
    ui.horizontal(|ui| {
        ui.add(egui::Label::new(RichText::new(value).monospace().color(pal().text)).selectable(true).truncate()).on_hover_text(value);
        if ui.small_button(tr!("Copiar", "Copy")).clicked() {
            ui.ctx().copy_text(value.to_owned());
        }
    });
    ui.end_row();
}

impl App {
    /// The Phone Audio channel's input, while the receiver runs.
    pub(super) fn phone_input(&self) -> Option<&Input> {
        self.phone.audio.as_ref()
    }

    /// Whether some scene has a Phone Mirroring layer.
    pub(super) fn scenes_have_phone(&self) -> bool {
        self.config.scenes.iter().flat_map(|s| &s.items).any(|i| matches!(i.kind, LayerKind::PhoneMirror(_)))
    }

    /// Adds a Phone Mirroring layer to the scene shown, in a portrait phone's box.
    pub(super) fn add_phone_layer(&mut self) -> Option<u64> {
        let rect = crate::scene::phone_box(self.composition_canvas(), (1080, 1920));
        let item = PhoneMirrorItem { auto_crop_black_bars: self.config.phone.auto_crop_black_bars, ..PhoneMirrorItem::default() };
        self.add_item(LayerKind::PhoneMirror(item), rect)
    }

    /// Starts the receiver on the port and key set, and the Phone Audio channel with it.
    pub(super) fn start_phone(&mut self) {
        if self.phone.receiver.is_some() {
            return;
        }
        let p = &mut self.config.phone;
        if !phone::valid_key(&p.stream_key) {
            p.stream_key = phone::DEFAULT_KEY.to_owned();
        }
        let (port, key) = (p.port, p.stream_key.clone());
        let audio = Input::external(InputKind::Phone, channel_gain(p.volume, p.muted), Some(self.ctx.clone()));
        audio.shared.set_settings(p.channel);
        let bind = SocketAddr::from((Ipv4Addr::UNSPECIFIED, port));
        match PhoneMirrorReceiver::start(bind, &key, Some(audio.shared.clone()), Some(self.ctx.clone())) {
            Ok(receiver) => {
                self.phone.receiver = Some(receiver);
                self.phone.audio = Some(audio);
                self.phone.error = None;
                self.phone.late_audio = self.is_session_active();
                if self.config.phone.auto_add && !self.config.scene().items.iter().any(|i| matches!(i.kind, LayerKind::PhoneMirror(_))) {
                    self.add_phone_layer();
                }
                self.refresh_monitor();
            }
            Err(e) => {
                self.phone.error = Some(tr!("No se pudo iniciar el receptor en el puerto {}: {}", "Could not start the receiver on port {}: {}", port, e));
            }
        }
    }

    pub(super) fn stop_phone(&mut self) {
        self.phone.receiver = None;
        self.phone.audio = None;
        self.phone.late_audio = false;
        self.phone.shapes.clear();
        self.refresh_monitor();
    }

    /// Every frame: a Phone Mirroring layer whose phone turned turns with it, and one cutting
    /// black bars takes the shape of what is left once they are found.
    pub(super) fn phone_upkeep(&mut self) {
        let Some(frame) = self.phone.frame() else { return };
        let bars = self.phone.receiver.as_ref().and_then(PhoneMirrorReceiver::frame_and_bars).and_then(|(f, b)| b.filter(|_| (f.width, f.height) == (frame.width, frame.height)));
        let canvas = self.composition_canvas();
        for item in self.config.scenes.iter_mut().flat_map(|s| &mut s.items) {
            let LayerKind::PhoneMirror(p) = &item.kind else { continue };
            let size = match bars {
                Some(c) if p.auto_crop_black_bars => (c.width, c.height),
                _ => (frame.width, frame.height),
            };
            let Some(before) = self.phone.shapes.insert(item.id, size) else { continue };
            if before == size || !p.follow_rotation || item.locked {
                continue;
            }
            let turned = (before.1 >= before.0) != (size.1 >= size.0);
            let aspect = |s: (u32, u32)| s.0.max(1) as f32 / s.1.max(1) as f32;
            let reshaped = p.auto_crop_black_bars && (aspect(size) / aspect(before) - 1.0).abs() > 0.03;
            if turned || reshaped {
                item.transform = crate::scene::refit_for_picture(item.transform, canvas, size);
            }
        }
    }

    /// Black bars cut (or not) in every Phone Mirroring layer, and in those added next.
    fn set_auto_crop(&mut self, on: bool) {
        self.config.phone.auto_crop_black_bars = on;
        for item in self.config.scenes.iter_mut().flat_map(|s| &mut s.items) {
            if let LayerKind::PhoneMirror(p) = &mut item.kind {
                p.auto_crop_black_bars = on;
            }
        }
    }

    fn refresh_interfaces(&mut self) {
        self.phone.interfaces = phone::local_interfaces();
    }

    /// The address shown: the network picked, or the likeliest.
    fn phone_interface(&self) -> Option<&LocalInterface> {
        let list = &self.phone.interfaces;
        self.config.phone.interface.as_ref().and_then(|name| list.iter().find(|i| &i.name == name)).or(list.first())
    }

    pub(super) fn open_phone_window(&mut self) {
        if !self.phone.open {
            self.refresh_interfaces();
        }
        self.phone.open = true;
    }

    pub(super) fn phone_window(&mut self, ctx: &egui::Context) {
        if !self.phone.open {
            return;
        }
        let mut open = true;
        egui::Window::new(tr!("Duplicación del teléfono", "Phone Mirroring"))
            .id(egui::Id::unique("phone mirroring"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(560.0)
            .max_width(640.0)
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let tabs = [
                        (PhoneTab::Easy, tr!("Fácil (sin ADB · Android y iOS)", "Easy (No ADB · Android & iOS)")),
                        (PhoneTab::AndroidPro, "Android Pro (scrcpy · USB & Wi-Fi)"),
                        (PhoneTab::IosAirPlay, tr!("iOS (AirPlay y capturadora USB)", "iOS (AirPlay & USB Capture)")),
                    ];
                    for (tab, label) in tabs {
                        if ui.selectable_label(self.config.phone.tab == tab, label).clicked() {
                            self.config.phone.tab = tab;
                        }
                    }
                });
                ui.separator();
                egui::ScrollArea::vertical().max_height(ui.ctx().content_rect().height() * 0.8).auto_shrink([false, true]).show(ui, |ui| match self.config.phone.tab {
                    PhoneTab::Easy => self.easy_tab(ui),
                    PhoneTab::AndroidPro => self.android_tab(ui),
                    PhoneTab::IosAirPlay => self.ios_tab(ui),
                });
            });
        if !open {
            self.phone.open = false;
            self.phone.qr = None;
        }
    }

    fn easy_tab(&mut self, ui: &mut egui::Ui) {
        let running = self.phone.receiver.is_some();
        let state = self.phone.receiver.as_ref().map(PhoneMirrorReceiver::state);
        ui.horizontal(|ui| {
            if running {
                if toned_button(ui, Tone::Live, tr!("Detener receptor", "Stop Receiver"), vec2(140.0, 26.0)).clicked() {
                    self.stop_phone();
                }
            } else if toned_button(ui, Tone::Primary, tr!("Iniciar receptor", "Start Receiver"), vec2(140.0, 26.0)).clicked() {
                self.start_phone();
            }
            let (color, text) = match state.as_ref().map(|s| &s.mirroring) {
                None => (pal().text_faint, tr!("Detenido", "Stopped").to_owned()),
                Some(None) => (pal().amber, tr!("Esperando al teléfono…", "Waiting for phone…").to_owned()),
                Some(Some(m)) => match m.size {
                    Some((w, h)) if m.fps > 0.0 => (pal().green, tr!("Conectado · {}×{} · {} fps", "Connected · {}×{} · {} fps", w, h, m.fps.round())),
                    _ => (pal().green, tr!("Conectado · esperando la imagen…", "Connected · waiting for the picture…").to_owned()),
                },
            };
            ui.label(RichText::new(format!("•  {text}")).color(color));
        });
        if let Some(Some(m)) = state.as_ref().map(|s| &s.mirroring) {
            let from = match &m.encoder {
                Some(app) => format!("{}  ·  {app}", m.peer),
                None => m.peer.to_string(),
            };
            ui.label(RichText::new(from).small().color(pal().text_faint));
        }
        if let Some(e) = &self.phone.error {
            ui.add(egui::Label::new(RichText::new(e).color(pal().red)).wrap());
        }
        if let Some(notice) = state.as_ref().and_then(|s| s.notice.as_ref()) {
            let (text, error) = notice_text(notice);
            ui.add(egui::Label::new(RichText::new(text).color(if error { pal().red } else { pal().amber })).wrap());
        }
        if self.phone.late_audio && self.is_session_active() {
            ui.label(RichText::new(tr!("El audio del teléfono se unirá a la próxima grabación o transmisión.", "Phone Audio joins the next recording or stream.")).small().color(pal().text_secondary));
        }
        ui.add_space(6.0);

        let ip = self.phone_interface().map(|i| i.ip);
        // The port listened on while running (the one set may have changed since).
        let port = self.phone.receiver.as_ref().map_or(self.config.phone.port, |r| r.addr.port());
        let key = self.config.phone.stream_key.clone();
        let full = ip.map(|ip| phone::full_url(ip, port, &key));
        // The QR code of the full URL, made again when it changes.
        if self.phone.qr.as_ref().map(|q| &q.0) != full.as_ref() {
            self.phone.qr = full.as_ref().and_then(|text| {
                let code = QrCode::encode(text, Ecc::Medium)?;
                let n = code.size + 8;
                let image = qr_image(&code);
                Some((text.clone(), ui.ctx().load_texture("phone qr", image, TextureOptions::NEAREST), n))
            });
        }
        ui.horizontal_top(|ui| {
            // Whole device pixels per module, so every module is as sharp as the next.
            let ppp = ui.ctx().pixels_per_point();
            match &self.phone.qr {
                Some((_, texture, n)) => {
                    let per = ((190.0 * ppp) / *n as f32).floor().max(1.0);
                    let side = *n as f32 * per / ppp;
                    ui.add(egui::Image::new((texture.id(), vec2(side, side))));
                }
                None => {
                    ui.allocate_ui(vec2(190.0, 190.0), |ui| {
                        ui.add(egui::Label::new(RichText::new(tr!(
                            "No se encontró ninguna red. Conecta el ordenador a la Wi-Fi o activa el anclaje USB.",
                            "No network found. Connect the computer to Wi-Fi or turn on USB tethering."
                        ))
                        .color(pal().text_secondary))
                        .wrap());
                    });
                }
            }
            ui.vertical(|ui| {
                egui::Grid::new("phone fields").num_columns(2).spacing([8.0, 6.0]).show(ui, |ui| {
                    ui.label(tr!("Red", "Network"));
                    ui.horizontal(|ui| {
                        let shown = self.phone_interface().map(interface_text).unwrap_or_else(|| "-".to_owned());
                        let mut picked = None;
                        ComboBox::from_id_salt("phone network").width(220.0).selected_text(shown).show_ui(ui, |ui| {
                            for i in &self.phone.interfaces {
                                let selected = self.phone_interface().is_some_and(|s| s.name == i.name);
                                if ui.selectable_label(selected, interface_text(i)).clicked() {
                                    picked = Some(i.name.clone());
                                }
                            }
                        });
                        if let Some(name) = picked {
                            self.config.phone.interface = Some(name);
                        }
                        if ui.small_button(tr!("Actualizar", "Refresh")).clicked() {
                            self.refresh_interfaces();
                        }
                    });
                    ui.end_row();
                    match ip {
                        Some(ip) => copy_row(ui, tr!("URL del servidor", "Server URL"), &phone::server_url(ip, port)),
                        None => {
                            ui.label(tr!("URL del servidor", "Server URL"));
                            ui.label("-");
                            ui.end_row();
                        }
                    }
                    ui.label(tr!("Clave de transmisión", "Stream Key"));
                    ui.horizontal(|ui| {
                        let edit = ui.add_enabled(!running, egui::TextEdit::singleline(&mut self.config.phone.stream_key).font(egui::TextStyle::Monospace).desired_width(110.0).char_limit(64));
                        if edit.changed() {
                            self.config.phone.stream_key.retain(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
                        }
                        if ui.add_enabled(!running, Button::new(tr!("Aleatoria", "Random")).small()).on_hover_text(tr!("Una clave aleatoria de 6 caracteres", "A random 6-character key")).clicked() {
                            self.config.phone.stream_key = phone::random_key(6);
                        }
                        if ui.small_button(tr!("Copiar", "Copy")).clicked() {
                            ui.ctx().copy_text(key.clone());
                        }
                    });
                    ui.end_row();
                    if let Some(full) = &full {
                        copy_row(ui, tr!("URL completa", "Full URL"), full);
                    }
                    ui.label(tr!("Puerto", "Port"));
                    ui.add_enabled(!running, egui::DragValue::new(&mut self.config.phone.port).range(1024..=65535).speed(1.0));
                    ui.end_row();
                });
                ui.add_space(4.0);
                ui.checkbox(&mut self.config.phone.auto_add, tr!("Añadir a la escena activa automáticamente", "Add to active Scene automatically"));
                let mut crop = self.config.phone.auto_crop_black_bars;
                if ui.checkbox(&mut crop, tr!("Recortar las barras negras automáticamente", "Auto-crop black bars")).on_hover_text(bars_hint()).changed() {
                    self.set_auto_crop(crop);
                }
            });
        });
        ui.add_space(8.0);
        group_title(ui, tr!("Cómo conectar", "How to connect"));
        let guide = [
            tr!(
                "Android: instala Larix Broadcaster o PRISM Live Studio, añade una conexión RTMP con la URL completa (vídeo H.264, audio AAC) y empieza a transmitir la pantalla.",
                "Android: install Larix Broadcaster or PRISM Live Studio, add an RTMP connection with the Full URL (H.264 video, AAC audio) and start streaming the screen."
            ),
            tr!(
                "iPhone y iPad: instala Moblin o Larix Broadcaster, añade un servidor RTMP con la URL completa (o la URL del servidor y la clave) y empieza a transmitir.",
                "iPhone & iPad: install Moblin or Larix Broadcaster, add an RTMP server with the Full URL (or the Server URL and Stream Key) and start streaming."
            ),
            tr!(
                "El teléfono y el ordenador en la misma red. La primera vez, permite LiVox en el Firewall de Windows (redes privadas).",
                "The phone and the computer on the same network. The first time, allow LiVox in Windows Firewall (private networks)."
            ),
        ];
        for (n, line) in guide.iter().enumerate() {
            ui.add(egui::Label::new(RichText::new(format!("{}.  {line}", n + 1)).color(pal().text_secondary)).wrap());
        }
        ui.add_space(4.0);
        ui.add(
            egui::Label::new(
                RichText::new(tr!(
                    "Conecta el USB y activa el anclaje USB (Android) o el Punto de acceso personal por USB (iPhone) para una conexión por cable estable.",
                    "Plug in USB and turn on USB Tethering (Android) or Personal Hotspot over USB (iPhone) for a steady wired connection."
                ))
                .color(pal().accent_bright),
            )
            .wrap(),
        );
    }
}

/// What the black bars option does.
pub(super) fn bars_hint() -> &'static str {
    tr!(
        "Quita los bordes negros que la app del teléfono añade cuando su pantalla no es 16:9. Los recortes hechos a mano se mantienen.",
        "Removes the black borders the phone app adds when its screen is not 16:9. A crop set by hand is kept."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::test_app;

    #[test]
    fn the_qr_image_has_its_quiet_zone() {
        let code = QrCode::encode("rtmp://192.168.1.20:1935/live/mirror", Ecc::Medium).unwrap();
        let image = qr_image(&code);
        let n = code.size + 8;
        let pixels = image.pixels();
        assert_eq!(pixels.len(), n * n);
        for i in 0..n {
            for edge in [pixels[i], pixels[i * n], pixels[n * n - 1 - i], pixels[i * n + n - 1]] {
                assert_eq!(edge, Color32::WHITE);
            }
        }
        assert_eq!(pixels[4 * n + 4], Color32::BLACK, "the finder's corner");
    }

    #[test]
    fn a_phone_layer_starts_in_a_portrait_box() {
        let mut app = test_app();
        let id = app.add_phone_layer().unwrap();
        let before = app.config.scene().find(id).unwrap().transform;
        assert!(before.h > before.w, "a portrait box at first");
        assert!(app.scenes_have_phone());
        let r = before.rect(app.composition_canvas());
        assert!(((r.h / r.w) - 16.0 / 9.0).abs() < 0.01, "a 9:16 phone's shape");
        assert!(app.phone_input().is_none() && app.phone.frame().is_none(), "no receiver yet");
    }
}
