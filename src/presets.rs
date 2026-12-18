//! Quality presets (Settings › Output): Low, Medium, High and Ultra set the resolution, frame rate,
//! stream bitrate and recording quality together. A preset is not stored: `matching` recognizes
//! one from the settings, and anything else is shown as Custom.

use crate::config::{Config, Quality, Resolution};
use crate::i18n::tr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QualityPreset {
    Low,
    Medium,
    High,
    Ultra,
}

impl QualityPreset {
    pub const ALL: [Self; 4] = [Self::Low, Self::Medium, Self::High, Self::Ultra];

    pub fn label(self) -> &'static str {
        match self {
            Self::Low => tr!("Baja", "Low"),
            Self::Medium => tr!("Media", "Medium"),
            Self::High => tr!("Alta", "High"),
            Self::Ultra => tr!("Ultra", "Ultra"),
        }
    }

    /// (resolution, fps, stream bitrate in kbit/s, recording quality).
    fn values(self) -> (Resolution, u32, u32, Quality) {
        match self {
            Self::Low => (Resolution::P720, 30, 2500, Quality::Low),
            Self::Medium => (Resolution::P720, 60, 4500, Quality::Medium),
            Self::High => (Resolution::P1080, 60, 6000, Quality::Medium),
            Self::Ultra => (Resolution::P1080, 60, 9000, Quality::High),
        }
    }

    /// Sets `c` to the preset. A vertical canvas has its own size, so `resolution` is left alone.
    /// The recording bitrate goes back to automatic.
    pub fn apply(self, c: &mut Config) {
        let (resolution, fps, bitrate, quality) = self.values();
        if !c.canvas.is_vertical() {
            c.resolution = resolution;
        }
        c.fps = fps;
        c.stream.video_bitrate_kbps = bitrate;
        c.quality = quality;
        c.recording_bitrate_kbps = None;
    }

    /// The preset whose values `c` has, or `None` (Custom).
    pub fn matching(c: &Config) -> Option<Self> {
        Self::ALL.into_iter().find(|p| {
            let (resolution, fps, bitrate, quality) = p.values();
            (c.canvas.is_vertical() || c.resolution == resolution)
                && c.fps == fps
                && c.stream.video_bitrate_kbps == bitrate
                && c.quality == quality
                && c.recording_bitrate_kbps.is_none()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::CanvasMode;

    #[test]
    fn each_preset_is_recognized_after_it_is_applied() {
        for p in QualityPreset::ALL {
            let mut c = Config::default();
            p.apply(&mut c);
            assert_eq!(QualityPreset::matching(&c), Some(p));
            assert!(!p.label().is_empty());
        }
    }

    #[test]
    fn ultra_sets_the_table_values() {
        let mut c = Config::default();
        c.recording_bitrate_kbps = Some(12_345);
        QualityPreset::Ultra.apply(&mut c);
        assert_eq!(
            (c.resolution, c.fps, c.stream.video_bitrate_kbps, c.quality, c.recording_bitrate_kbps),
            (Resolution::P1080, 60, 9000, Quality::High, None)
        );
    }

    #[test]
    fn the_table_is_pinned_for_every_preset() {
        let rows = [
            (QualityPreset::Low, Resolution::P720, 30, 2500, Quality::Low),
            (QualityPreset::Medium, Resolution::P720, 60, 4500, Quality::Medium),
            (QualityPreset::High, Resolution::P1080, 60, 6000, Quality::Medium),
            (QualityPreset::Ultra, Resolution::P1080, 60, 9000, Quality::High),
        ];
        for (p, resolution, fps, bitrate, quality) in rows {
            let mut c = Config::default();
            p.apply(&mut c);
            assert_eq!(
                (c.resolution, c.fps, c.stream.video_bitrate_kbps, c.quality, c.recording_bitrate_kbps),
                (resolution, fps, bitrate, quality, None),
                "{p:?}"
            );
        }
    }

    #[test]
    fn changing_the_resolution_after_a_preset_is_custom() {
        let mut c = Config::default();
        QualityPreset::High.apply(&mut c);
        c.resolution = Resolution::P720;
        assert_eq!(QualityPreset::matching(&c), None);
    }

    #[test]
    fn a_set_recording_bitrate_is_custom() {
        let mut c = Config::default();
        QualityPreset::Medium.apply(&mut c);
        c.recording_bitrate_kbps = Some(20_000);
        assert_eq!(QualityPreset::matching(&c), None);
    }

    #[test]
    fn hand_set_values_are_custom() {
        let mut c = Config::default();
        QualityPreset::High.apply(&mut c);
        c.stream.video_bitrate_kbps = 6100;
        assert_eq!(QualityPreset::matching(&c), None);
        assert_eq!(QualityPreset::matching(&Config::default()), None);
    }

    #[test]
    fn a_vertical_canvas_keeps_its_size() {
        let mut c = Config::default();
        c.canvas = CanvasMode::Vertical1080;
        c.resolution = Resolution::P480;
        QualityPreset::Low.apply(&mut c);
        assert_eq!(c.resolution, Resolution::P480);
        assert_eq!(c.fps, 30);
        assert_eq!(QualityPreset::matching(&c), Some(QualityPreset::Low));
    }
}
