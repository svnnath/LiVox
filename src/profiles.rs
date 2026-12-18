//! Configuration profiles: whole settings (sources, scenes, audio, stream, output, hotkeys) kept
//! as named files in `profiles/` next to settings.json (`%APPDATA%\livox\profiles\<name>.json`,
//! or next to a portable livox.exe), to switch between set-ups at once, as OBS does.
//!
//! settings.json stays the settings in use: switching saves them as the profile they came from,
//! then reads the other one in. What belongs to this copy of LiVox rather than to a profile
//! (the window, the recording to repair, the language, the version skipped) is kept across a
//! switch (`Config::from_profile_json`). Stream keys are encrypted in profile files as in
//! settings.json, and left out of an exported profile.

use std::fs;
use std::path::{Path, PathBuf};

use crate::config::{Config, RateControl, Resolution, StreamService, sanitize_file_name};
use crate::i18n::tr;
use crate::scene::CanvasMode;

/// The longest a profile name is, in characters.
pub const MAX_NAME: usize = 64;

/// The name of the profile made from the settings in use the first time profiles are used.
pub fn default_name() -> &'static str {
    tr!("Predeterminado", "Default")
}

/// `name` as a profile name: trimmed, safe as a Windows file name, at most `MAX_NAME` characters;
/// `None` if nothing is left.
pub fn clean_name(name: &str) -> Option<String> {
    let short: String = name.trim().chars().take(MAX_NAME).collect();
    Some(sanitize_file_name(&short)).filter(|n| !n.is_empty())
}

/// What a new profile starts from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Template {
    /// The settings in use, as they are.
    CopyCurrent,
    /// A 1080 × 1920 canvas at 30 fps, streamed to TikTok LIVE.
    TikTokVertical,
    /// 1080p at 60 fps, streamed to YouTube (RTMPS).
    YouTube1080p60,
    /// Recording at the highest quality, at the source's resolution, 60 fps.
    RecordOnlyHq,
}

impl Template {
    pub const ALL: [Self; 4] = [Self::CopyCurrent, Self::TikTokVertical, Self::YouTube1080p60, Self::RecordOnlyHq];

    pub fn label(self) -> &'static str {
        match self {
            Self::CopyCurrent => tr!("Copiar los ajustes actuales", "Copy current settings"),
            Self::TikTokVertical => tr!("TikTok vertical 9:16", "TikTok Vertical 9:16"),
            Self::YouTube1080p60 => "YouTube 1080p60",
            Self::RecordOnlyHq => tr!("Solo grabar, alta calidad", "Record Only High Quality"),
        }
    }

    /// The settings a new profile gets from `current`: its sources, scenes and audio, with the
    /// template's canvas, rates and stream service.
    pub fn apply(self, current: &Config) -> Config {
        let mut c = current.clone();
        let canvas = |c: &mut Config, mode: CanvasMode| {
            c.canvas = mode;
            for scene in &mut c.scenes {
                scene.apply_canvas(mode, c.vertical_layout);
            }
        };
        match self {
            Self::CopyCurrent => {}
            Self::TikTokVertical => {
                canvas(&mut c, CanvasMode::Vertical1080);
                c.fps = 30;
                c.stream.switch_service(StreamService::TikTokLive);
                (c.stream.video_bitrate_kbps, c.stream.rate_control, c.stream.keyframe_interval_secs) = (6000, RateControl::Cbr, 2);
            }
            Self::YouTube1080p60 => {
                canvas(&mut c, CanvasMode::Landscape);
                (c.resolution, c.fps) = (Resolution::P1080, 60);
                c.stream.switch_service(StreamService::YouTubeRtmps);
                (c.stream.video_bitrate_kbps, c.stream.rate_control, c.stream.keyframe_interval_secs) = (9000, RateControl::Cbr, 2);
            }
            Self::RecordOnlyHq => {
                canvas(&mut c, CanvasMode::Landscape);
                (c.resolution, c.fps, c.quality) = (Resolution::Native, 60, crate::config::Quality::High);
                (c.record_with_stream_settings, c.auto_record_when_streaming) = (false, false);
            }
        }
        c
    }
}

/// The profiles in one folder.
pub struct Profiles {
    dir: PathBuf,
}

impl Profiles {
    /// The profiles next to the settings in use.
    pub fn open() -> Option<Self> {
        Some(Self::new(crate::config::path()?.with_file_name("profiles")))
    }

    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.json"))
    }

    /// The profile names, in alphabetical order (case not minding).
    pub fn list(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("json")))
            .filter_map(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
            .collect();
        names.sort_by_key(|n| n.to_lowercase());
        names
    }

    /// Whether a profile has this name (Windows names do not mind case).
    pub fn exists(&self, name: &str) -> bool {
        self.list().iter().any(|n| n.eq_ignore_ascii_case(name))
    }

    /// Writes `config` as the profile `name` (made or replaced).
    pub fn save(&self, name: &str, config: &Config) -> Result<(), String> {
        let json = config.profile_json()?;
        fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let path = self.path(name);
        let new = path.with_extension("json.new");
        fs::write(&new, json).and_then(|()| fs::rename(&new, &path)).map_err(|e| {
            let _ = fs::remove_file(&new);
            e.to_string()
        })
    }

    /// Reads the profile `name` as the settings to switch to, keeping `keep`'s own (window,
    /// recording to repair, language, skipped version).
    pub fn load(&self, name: &str, keep: &Config) -> Result<Config, String> {
        let text = fs::read_to_string(self.path(name)).map_err(|e| e.to_string())?;
        Config::from_profile_json(&text, keep).ok_or_else(|| tr!("no es un archivo de ajustes de LiVox", "not a LiVox settings file").to_owned())
    }

    /// A new profile from `config`; its clean name, or why it could not be made.
    pub fn create(&self, name: &str, config: &Config) -> Result<String, String> {
        let name = self.free_name(name)?;
        self.save(&name, config)?;
        Ok(name)
    }

    /// A copy of the profile `from` named `to`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn duplicate(&self, from: &str, to: &str, keep: &Config) -> Result<String, String> {
        let config = self.load(from, keep)?;
        self.create(to, &config)
    }

    /// Renames the profile `from` to `to`; the new name.
    pub fn rename(&self, from: &str, to: &str) -> Result<String, String> {
        let clean = clean_name(to).ok_or_else(empty_name)?;
        // Only the case changes: the same file.
        if !clean.eq_ignore_ascii_case(from) && self.exists(&clean) {
            return Err(taken(&clean));
        }
        fs::rename(self.path(from), self.path(&clean)).map_err(|e| e.to_string())?;
        Ok(clean)
    }

    /// Deletes the profile `name`; the last one is kept.
    pub fn delete(&self, name: &str) -> Result<(), String> {
        if self.list().len() <= 1 {
            return Err(tr!("Queda un solo perfil: no se puede eliminar.", "Only one profile is left: it cannot be deleted.").to_owned());
        }
        fs::remove_file(self.path(name)).map_err(|e| e.to_string())
    }

    /// Writes `config` to `target` for another computer or person: without stream keys.
    pub fn export(config: &Config, target: &Path) -> Result<(), String> {
        let json = config.profile_export_json()?;
        fs::write(target, json).map_err(|e| e.to_string())
    }

    /// Adds the settings file `source` as a profile named after it (with a number when taken);
    /// the profile's name. Keys that cannot be read here (another computer's) are left empty.
    pub fn import(&self, source: &Path, keep: &Config) -> Result<String, String> {
        let text = fs::read_to_string(source).map_err(|e| e.to_string())?;
        let config = Config::from_profile_json(&text, keep).ok_or_else(|| tr!("no es un archivo de ajustes de LiVox", "not a LiVox settings file").to_owned())?;
        let stem = source.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let base = clean_name(&stem).unwrap_or_else(|| tr!("Importado", "Imported").to_owned());
        let name = (1..).map(|n| if n == 1 { base.clone() } else { format!("{base} ({n})") }).find(|n| !self.exists(n)).expect("a free name");
        self.create(&name, &config)
    }

    /// `name` cleaned, if no profile has it yet.
    fn free_name(&self, name: &str) -> Result<String, String> {
        let clean = clean_name(name).ok_or_else(empty_name)?;
        if self.exists(&clean) { Err(taken(&clean)) } else { Ok(clean) }
    }
}

fn empty_name() -> String {
    tr!("Escribe un nombre para el perfil.", "Enter a name for the profile.").to_owned()
}

fn taken(name: &str) -> String {
    tr!("Ya hay un perfil llamado «{}».", "There is already a profile named '{}'.", name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> Profiles {
        let dir = std::env::temp_dir().join(format!("livox-profiles-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        Profiles::new(dir)
    }

    #[test]
    fn profiles_are_made_switched_copied_renamed_and_deleted() {
        let profiles = folder("cycle");
        let mut gaming = Config::default();
        gaming.fps = 30;
        gaming.stream.server = "rtmp://example/live".into();
        let mut keep = Config::default();
        keep.window = Some(crate::config::WindowPlace { position: Some([1, 2]), size: [800.0, 600.0], maximized: false });
        keep.language = Some(crate::i18n::Language::English);
        assert_eq!(profiles.create("Gaming", &gaming).unwrap(), "Gaming");
        assert!(profiles.create("gaming", &gaming).is_err(), "names do not mind case");
        assert_eq!(profiles.create("Just Chatting", &Config::default()).unwrap(), "Just Chatting");
        assert_eq!(profiles.list(), ["Gaming", "Just Chatting"]);
        // Switching reads the profile, keeping this copy's window and language.
        let loaded = profiles.load("Gaming", &keep).unwrap();
        assert_eq!((loaded.fps, loaded.stream.server.as_str()), (30, "rtmp://example/live"));
        assert_eq!((loaded.window, loaded.language), (keep.window, keep.language));
        assert!(!loaded.scenes.is_empty(), "a profile always has a scene to show");
        assert_eq!(profiles.duplicate("Gaming", "Gaming 2", &keep).unwrap(), "Gaming 2");
        assert_eq!(profiles.load("Gaming 2", &keep).unwrap().fps, 30);
        assert_eq!(profiles.rename("Gaming 2", "Speedrun").unwrap(), "Speedrun");
        assert!(profiles.rename("Speedrun", "gaming").is_err(), "taken");
        assert_eq!(profiles.rename("Speedrun", "SPEEDRUN").unwrap(), "SPEEDRUN", "only the case changes");
        assert_eq!(profiles.list(), ["Gaming", "Just Chatting", "SPEEDRUN"]);
        profiles.delete("SPEEDRUN").unwrap();
        profiles.delete("Just Chatting").unwrap();
        assert!(profiles.delete("Gaming").is_err(), "the last profile stays");
        assert_eq!(profiles.list(), ["Gaming"]);
        let _ = fs::remove_dir_all(profiles.dir());
    }

    #[test]
    fn profile_names_are_safe_file_names() {
        assert_eq!(clean_name("  My: Stream?  ").as_deref(), Some("My_ Stream_"));
        assert_eq!(clean_name("CON").as_deref(), Some("_CON"));
        assert_eq!(clean_name("a/b\\c").as_deref(), Some("a_b_c"));
        assert_eq!(clean_name("   "), None);
        assert_eq!(clean_name("...").as_deref(), None);
        assert_eq!(clean_name(&"x".repeat(100)).map(|n| n.chars().count()), Some(MAX_NAME));
    }

    #[test]
    fn an_exported_profile_carries_no_stream_key_and_imports_as_a_new_profile() {
        let profiles = folder("export");
        let mut config = Config::default();
        config.stream.key = "live_secret_main".into();
        config.stream.add_extra_target();
        config.stream.extra_targets[0].key = "live_secret_extra".into();
        config.stream.profiles.insert("twitch".into(), crate::config::SavedStreamTarget { server: "rtmp://t".into(), key: "live_secret_saved".into() });
        let target = profiles.dir().with_extension("export.json");
        Profiles::export(&config, &target).unwrap();
        let text = fs::read_to_string(&target).unwrap();
        assert!(!text.contains("live_secret"), "{text}");
        // A saved profile keeps them, encrypted as in settings.json.
        profiles.save("Mine", &config).unwrap();
        let saved = fs::read_to_string(profiles.dir().join("Mine.json")).unwrap();
        assert!(!saved.contains("live_secret"), "keys are not in plain text: {saved}");
        assert_eq!(profiles.load("Mine", &Config::default()).unwrap().stream.key, "live_secret_main");
        // Imported, it is named after its file, numbered when taken.
        let first = profiles.import(&target, &Config::default()).unwrap();
        let second = profiles.import(&target, &Config::default()).unwrap();
        assert_eq!(second, format!("{first} (2)"));
        assert_eq!(profiles.load(&first, &Config::default()).unwrap().stream.key, "");
        assert!(profiles.import(Path::new("does-not-exist.json"), &Config::default()).is_err());
        let _ = fs::remove_file(&target);
        let _ = fs::remove_dir_all(profiles.dir());
    }

    #[test]
    fn templates_set_their_canvas_rates_and_service() {
        let current = Config::default();
        let tiktok = Template::TikTokVertical.apply(&current);
        assert_eq!((tiktok.canvas, tiktok.fps, tiktok.stream.service), (CanvasMode::Vertical1080, 30, StreamService::TikTokLive));
        let youtube = Template::YouTube1080p60.apply(&current);
        assert_eq!((youtube.resolution, youtube.fps, youtube.stream.service), (Resolution::P1080, 60, StreamService::YouTubeRtmps));
        let hq = Template::RecordOnlyHq.apply(&current);
        assert_eq!(hq.quality, crate::config::Quality::High);
        assert_eq!(Template::CopyCurrent.apply(&current).fps, current.fps);
    }
}
