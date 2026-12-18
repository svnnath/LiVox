//! The Profile menu (next to File and View) and its dialogs: switch, new, duplicate, rename,
//! delete, import and export (`crate::profiles`).

use super::*;
use crate::profiles::{Profiles, Template, default_name};

/// What a profile dialog does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    New,
    Duplicate,
    Rename,
    Delete,
}

struct ProfileDialog {
    kind: Kind,
    /// The profile it is about (the active one for Duplicate, Rename and Delete).
    target: String,
    name: String,
    template: Template,
    error: Option<String>,
}

#[derive(Default)]
pub(super) struct ProfileUi {
    dialog: Option<ProfileDialog>,
}

impl App {
    /// The profile in use, as named in settings.json (`Default` before profiles were used).
    fn active_profile(&self) -> String {
        self.config.profile.clone().unwrap_or_else(|| default_name().to_owned())
    }

    /// The profiles, the one in use among them: made from the settings in use the first time.
    fn profile_list(&mut self, store: &Profiles) -> Vec<String> {
        let active = self.active_profile();
        if !store.exists(&active) {
            if let Err(e) = store.save(&active, &self.config) {
                self.set_status(tr!("No se pudo guardar el perfil: {}", "Could not save the profile: {}", e), None, true);
            }
            self.config.profile = Some(active);
        }
        store.list()
    }

    /// Why profiles cannot be switched now, if they cannot.
    fn profile_lock(&self) -> Option<&'static str> {
        self.is_session_active().then(|| {
            tr!(
                "Detén la grabación, la transmisión y el búfer de repetición para cambiar de perfil.",
                "Stop recording, streaming and the replay buffer to switch profiles."
            )
        })
    }

    /// The Profile menu.
    pub(super) fn profile_menu(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        ui.menu_button(tr!("Perfil", "Profile"), |ui| {
            let Some(store) = Profiles::open() else {
                ui.label(tr!("Sin carpeta de ajustes", "No settings folder"));
                return;
            };
            let active = self.active_profile();
            let lock = self.profile_lock();
            for name in self.profile_list(&store) {
                let current = name.eq_ignore_ascii_case(&active);
                let response = ui.add_enabled(lock.is_none() || current, Button::selectable(current, name.as_str()));
                let response = if let Some(lock) = lock { response.on_disabled_hover_text(lock) } else { response };
                if response.clicked() {
                    ui.close();
                    if !current {
                        self.switch_profile(&store, &name);
                    }
                }
            }
            ui.separator();
            let open = |this: &mut Self, kind: Kind| {
                let name = match kind {
                    Kind::New => String::new(),
                    Kind::Duplicate => format!("{active} 2"),
                    Kind::Rename | Kind::Delete => active.clone(),
                };
                this.profile_ui.dialog = Some(ProfileDialog { kind, target: active.clone(), name, template: Template::CopyCurrent, error: None });
            };
            if ui.add_enabled(lock.is_none(), Button::new(tr!("Nuevo perfil…", "New Profile…"))).clicked() {
                ui.close();
                open(self, Kind::New);
            }
            if ui.button(tr!("Duplicar…", "Duplicate…")).clicked() {
                ui.close();
                open(self, Kind::Duplicate);
            }
            if ui.add_enabled(lock.is_none(), Button::new(tr!("Cambiar nombre…", "Rename…"))).clicked() {
                ui.close();
                open(self, Kind::Rename);
            }
            let only = store.list().len() <= 1;
            let delete = ui.add_enabled(lock.is_none() && !only, Button::new(tr!("Eliminar", "Delete")));
            if only {
                delete.on_disabled_hover_text(tr!("Queda un solo perfil: no se puede eliminar.", "Only one profile is left: it cannot be deleted."));
            } else if delete.clicked() {
                ui.close();
                open(self, Kind::Delete);
            }
            ui.separator();
            if ui.button(tr!("Importar perfil…", "Import Profile…")).clicked() {
                ui.close();
                self.import_profile(&store, frame);
            }
            if ui.button(tr!("Exportar perfil…", "Export Profile…")).clicked() {
                ui.close();
                self.export_profile(frame);
            }
        });
    }

    /// Saves the settings in use as their profile, then puts `name`'s in their place: sources,
    /// scenes, audio, camera, preview and hotkeys start again with them.
    pub(super) fn switch_profile(&mut self, store: &Profiles, name: &str) {
        if let Some(lock) = self.profile_lock() {
            return self.set_status(lock, None, true);
        }
        let old = self.active_profile();
        if let Err(e) = store.save(&old, &self.config) {
            return self.set_status(tr!("No se pudo guardar el perfil: {}", "Could not save the profile: {}", e), None, true);
        }
        let mut new = match store.load(name, &self.config) {
            Ok(config) => config,
            Err(e) => return self.set_status(tr!("No se pudo abrir el perfil «{}»: {}", "Could not open the profile '{}': {}", name, e), None, true),
        };
        new.profile = Some(name.to_owned());
        self.apply_profile(new);
        self.set_status(tr!("Perfil «{}» activo.", "Profile '{}' is active.", name), None, false);
    }

    /// Puts `config` in use as a whole, as at start-up.
    fn apply_profile(&mut self, config: Config) {
        let ctx = self.ctx.clone();
        self.unbind_hotkeys();
        self.preview = None;
        self.scene_ui = SceneUi::default();
        self.audio_filters = None;
        self.config = config;
        crate::scene::localize_default_names(&mut self.config.scenes);
        self.apply_capture_visibility();
        self.restart_app_audios();
        self.restart_input(InputKind::System);
        self.restart_input(InputKind::Microphone);
        self.load_scene_into_legacy();
        self.pick_saved_source();
        self.restart_preview(&ctx);
        self.restart_camera(&ctx);
        self.sync_hotkeys();
        if let Err(e) = self.config.save() {
            self.set_status(tr!("No se pudieron guardar los ajustes: {}", "Could not save the settings: {}", e), None, true);
        }
    }

    fn import_profile(&mut self, store: &Profiles, frame: &eframe::Frame) {
        let Some(source) = file_dialog(frame).add_filter("JSON", &["json"]).pick_file() else { return };
        match store.import(&source, &self.config) {
            Ok(name) => self.set_status(tr!("Perfil «{}» importado.", "Profile '{}' imported.", name), None, false),
            Err(e) => self.set_status(tr!("No se pudo importar el perfil: {}", "Could not import the profile: {}", e), None, true),
        }
    }

    /// The profile in use, for another computer: without its stream keys.
    fn export_profile(&mut self, frame: &eframe::Frame) {
        let file = format!("{}.json", self.active_profile());
        let mut dialog = file_dialog(frame).set_file_name(file).add_filter("JSON", &["json"]);
        if let Some(folder) = crate::config::export_folder() {
            dialog = dialog.set_directory(folder);
        }
        let Some(target) = dialog.save_file() else { return };
        match Profiles::export(&self.config, &target) {
            Ok(()) => {
                let shown = crate::platform::sys::display_path(&target);
                self.set_status(tr!("Perfil exportado sin claves de transmisión a '{}'", "Profile exported without stream keys to '{}'", shown.display()), Some(target), false);
            }
            Err(e) => self.set_status(tr!("No se pudo exportar el perfil: {}", "Could not export the profile: {}", e), None, true),
        }
    }

    /// New, Duplicate, Rename and Delete, while one is open.
    pub(super) fn profile_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &mut self.profile_ui.dialog else { return };
        let title = match dialog.kind {
            Kind::New => tr!("Nuevo perfil", "New Profile"),
            Kind::Duplicate => tr!("Duplicar perfil", "Duplicate Profile"),
            Kind::Rename => tr!("Cambiar nombre del perfil", "Rename Profile"),
            Kind::Delete => tr!("Eliminar perfil", "Delete Profile"),
        };
        let mut decision = None;
        let response = egui::Modal::new(egui::Id::unique("profile dialog"))
            .frame(dialog_frame(12))
            .show(ctx, |ui| {
                ui.set_width(MAX_DIALOG_WIDTH);
                ui.heading(title);
                ui.add_space(8.0);
                if dialog.kind == Kind::Delete {
                    ui.add(egui::Label::new(tr!("¿Eliminar el perfil «{}»? Se activará otro perfil.", "Delete the profile '{}'? Another profile becomes active.", dialog.target)).wrap());
                } else {
                    egui::Grid::new("profile grid").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                        ui.label(tr!("Nombre", "Name"));
                        let field = ui.add(egui::TextEdit::singleline(&mut dialog.name).char_limit(crate::profiles::MAX_NAME).desired_width(260.0));
                        if field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            decision = Some(true);
                        }
                        ui.end_row();
                        if dialog.kind == Kind::New {
                            ui.label(tr!("Plantilla", "Template"));
                            combo(ui, "profile template", &mut dialog.template, &Template::ALL, |t| t.label().into(), 260.0);
                            ui.end_row();
                        }
                    });
                }
                if let Some(error) = &dialog.error {
                    ui.add_space(4.0);
                    ui.add(egui::Label::new(RichText::new(error).color(pal().red)).wrap());
                }
                ui.add_space(10.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(Button::new(tr!("Cancelar", "Cancel")).min_size(vec2(90.0, 26.0))).clicked() {
                        decision = Some(false);
                    }
                    if toned_button(ui, Tone::Primary, tr!("Aceptar", "OK"), vec2(90.0, 26.0)).clicked() {
                        decision = Some(true);
                    }
                });
            });
        if response.should_close() && decision.is_none() {
            decision = Some(false);
        }
        match decision {
            Some(false) => self.profile_ui.dialog = None,
            Some(true) => self.profile_dialog_ok(),
            None => {}
        }
    }

    fn profile_dialog_ok(&mut self) {
        let Some(dialog) = self.profile_ui.dialog.take() else { return };
        let Some(store) = Profiles::open() else { return };
        let fail = |this: &mut Self, mut dialog: ProfileDialog, error: String| {
            dialog.error = Some(error);
            this.profile_ui.dialog = Some(dialog);
        };
        match dialog.kind {
            Kind::New => {
                // The settings in use are kept in their profile first; the new one becomes active.
                if let Some(lock) = self.profile_lock() {
                    return fail(self, dialog, lock.to_owned());
                }
                let config = dialog.template.apply(&self.config);
                match store.create(&dialog.name, &config) {
                    Ok(name) => self.switch_profile(&store, &name),
                    Err(e) => fail(self, dialog, e),
                }
            }
            Kind::Duplicate => {
                // The settings in use, as they are now.
                match store.create(&dialog.name, &self.config) {
                    Ok(name) => self.set_status(tr!("Perfil «{}» creado.", "Profile '{}' created.", name), None, false),
                    Err(e) => fail(self, dialog, e),
                }
            }
            Kind::Rename => match store.rename(&dialog.target, &dialog.name) {
                Ok(name) => {
                    self.config.profile = Some(name.clone());
                    let _ = self.config.save();
                    self.set_status(tr!("Perfil «{}» activo.", "Profile '{}' is active.", name), None, false);
                }
                Err(e) => fail(self, dialog, e),
            },
            Kind::Delete => {
                if let Some(lock) = self.profile_lock() {
                    return fail(self, dialog, lock.to_owned());
                }
                match store.delete(&dialog.target) {
                    Ok(()) => {
                        // The settings in use belonged to it: the first one left takes over,
                        // without saving the deleted one again.
                        let next = store.list().into_iter().next().expect("one profile is left");
                        match store.load(&next, &self.config) {
                            Ok(mut config) => {
                                config.profile = Some(next.clone());
                                self.apply_profile(config);
                                self.set_status(tr!("Perfil «{}» activo.", "Profile '{}' is active.", next), None, false);
                            }
                            Err(e) => self.set_status(tr!("No se pudo abrir el perfil «{}»: {}", "Could not open the profile '{}': {}", next, e), None, true),
                        }
                    }
                    Err(e) => fail(self, dialog, e),
                }
            }
        }
    }
}
