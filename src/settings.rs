//! User settings and small bits of persistent state (recent files, resume
//! positions), stored as JSON in the platform config directory.

use crate::engine::thumbnails::FrameSampling;
use crate::engine::thumbnails::{ThumbnailFrequency, ThumbnailPolicy, ThumbnailResolution};
use crate::engine::{
    Anime4KMode, Anime4KQuality, AudioFx, ChannelMode, Deinterlace, EngineConfig, HwDecode, MediaSource, ScaleQuality,
    Upscaler,
};
use serde::{Deserialize, Serialize};

/// Platform-specific first choice for subtitles (not bundled).
#[cfg(target_os = "windows")]
pub const DEFAULT_SUB_FONT_FAMILY: &str = "Calibri";
#[cfg(target_os = "macos")]
pub const DEFAULT_SUB_FONT_FAMILY: &str = "Helvetica Neue";
#[cfg(target_os = "linux")]
pub const DEFAULT_SUB_FONT_FAMILY: &str = "Noto Sans";
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
pub const DEFAULT_SUB_FONT_FAMILY: &str = "Open Sans";
pub const BUNDLED_SUB_FONT_FAMILY: &str = "Open Sans";
pub const DEFAULT_SUB_FONT_WEIGHT: u16 = 400;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemeMode {
    System,
    Dark,
    Light,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IconTheme {
    /// Use the desktop's icon theme where available (Linux), Papirus otherwise.
    System,
    Papirus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScrollAction {
    Volume,
    Seek,
    Nothing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RepeatMode {
    Off,
    All,
    One,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubStyle {
    Outline,
    Box,
}

/// Reference edge for positioning text subtitles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubPosition {
    /// Prefer the lower letterbox bar, but respect the player area's bottom margin.
    #[default]
    Automatic,
    /// Keep the subtitle block above the bottom edge of the video picture.
    VideoPicture,
    /// Keep the subtitle block above the bottom edge of the player area.
    PlayerWindow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpenMode {
    /// Opening files replaces the playlist.
    Replace,
    /// Opening files appends to the playlist and plays the first one.
    Append,
}

/// Whether to open the saved item when entering a playlist.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlaylistEntryPlayback {
    None,
    #[default]
    Paused,
    Playing,
}

impl PlaylistEntryPlayback {
    pub fn paused(self) -> Option<bool> {
        match self {
            Self::None => None,
            Self::Paused => Some(true),
            Self::Playing => Some(false),
        }
    }

    pub fn choices() -> Vec<(String, Self)> {
        vec![
            ("Do not open any media".into(), Self::None),
            ("Open last played item (paused)".into(), Self::Paused),
            ("Resume playback of last played item".into(), Self::Playing),
        ]
    }
}

/// What playback does while the progress bar is held down.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SeekDragMode {
    /// Keep playing; the picture follows the bar as it is dragged.
    KeepPlaying,
    /// Pause while the bar is held and resume when it is released.
    Pause,
}

/// What opening media does while a MavPlayer window is already open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunningMode {
    /// Start another, independent window.
    NewWindow,
    /// Add to the open window's playlist and play it.
    PlayNow,
    /// Add to the open window's playlist without interrupting playback.
    Enqueue,
    /// Clear the open window's playlist and play it.
    Replace,
}

/// Visual representations of the cached video samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimelineVisualization {
    None,
    Filmstrip,
    BarcodeAverage,
    BarcodeCompressed,
    Luma,
    LumaRange,
    Saturation,
    DominantColors,
    VisualComplexity,
    FrameDifference,
    Waveform,
    FilmstripWaveform,
    Bitrate,
}

impl TimelineVisualization {
    pub fn uses_video(self) -> bool {
        !matches!(self, Self::None | Self::Waveform | Self::Bitrate)
    }

    pub fn uses_audio(self) -> bool {
        matches!(self, Self::Waveform | Self::FilmstripWaveform)
    }

    pub fn is_single_row_barcode(self) -> bool {
        matches!(
            self,
            Self::BarcodeAverage | Self::Luma | Self::Saturation | Self::VisualComplexity | Self::FrameDifference
        )
    }

    pub fn available(self, video: bool, audio: bool) -> Self {
        match self {
            Self::FilmstripWaveform => match (video, audio) {
                (true, true) => self,
                (true, false) => Self::Filmstrip,
                (false, true) => Self::Waveform,
                _ => Self::None,
            },
            _ if self.uses_video() && !video || self.uses_audio() && !audio => Self::None,
            _ => self,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "None (classic seekbar)",
            Self::Filmstrip => "Filmstrip",
            Self::BarcodeAverage => "Barcode – average color",
            Self::BarcodeCompressed => "Barcode – compressed frames",
            Self::Luma => "Average brightness",
            Self::LumaRange => "Brightness range",
            Self::Saturation => "Color saturation",
            Self::DominantColors => "Barcode – dominant colors",
            Self::VisualComplexity => "Visual complexity",
            Self::FrameDifference => "Frame difference",
            Self::Waveform => "Audio waveform",
            Self::FilmstripWaveform => "Filmstrip + waveform",
            Self::Bitrate => "Bitrate",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimelineBitrateStyle {
    #[default]
    Barcode,
    Bars,
}

/// Independent automatic generation options for persistent source-frame barcodes.
/// Missing fields in older or partial settings remain disabled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BarcodeImportRules {
    pub average_color: bool,
    pub compressed_frames: bool,
    pub dominant_colors: bool,
    pub average_brightness: bool,
    pub brightness_range: bool,
    pub saturation: bool,
    pub visual_complexity: bool,
    pub frame_difference: bool,
}

impl BarcodeImportRules {
    pub const MODES: [TimelineVisualization; 8] = [
        TimelineVisualization::BarcodeAverage,
        TimelineVisualization::BarcodeCompressed,
        TimelineVisualization::DominantColors,
        TimelineVisualization::Luma,
        TimelineVisualization::LumaRange,
        TimelineVisualization::Saturation,
        TimelineVisualization::VisualComplexity,
        TimelineVisualization::FrameDifference,
    ];

    pub fn enabled(self, mode: TimelineVisualization) -> bool {
        use TimelineVisualization as V;
        match mode {
            V::BarcodeAverage => self.average_color,
            V::BarcodeCompressed => self.compressed_frames,
            V::DominantColors => self.dominant_colors,
            V::Luma => self.average_brightness,
            V::LumaRange => self.brightness_range,
            V::Saturation => self.saturation,
            V::VisualComplexity => self.visual_complexity,
            V::FrameDifference => self.frame_difference,
            V::None | V::Filmstrip | V::Waveform | V::FilmstripWaveform | V::Bitrate => false,
        }
    }

    pub fn set_enabled(&mut self, mode: TimelineVisualization, enabled: bool) {
        use TimelineVisualization as V;
        match mode {
            V::BarcodeAverage => self.average_color = enabled,
            V::BarcodeCompressed => self.compressed_frames = enabled,
            V::DominantColors => self.dominant_colors = enabled,
            V::Luma => self.average_brightness = enabled,
            V::LumaRange => self.brightness_range = enabled,
            V::Saturation => self.saturation = enabled,
            V::VisualComplexity => self.visual_complexity = enabled,
            V::FrameDifference => self.frame_difference = enabled,
            V::None | V::Filmstrip | V::Waveform | V::FilmstripWaveform | V::Bitrate => {}
        }
    }

    pub fn enabled_modes(self) -> impl Iterator<Item = TimelineVisualization> {
        Self::MODES.into_iter().filter(move |&mode| self.enabled(mode))
    }
}

/// Number of requested source frames per video, independent of the filmstrip.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceBarcodeSampling {
    Low,
    #[default]
    Standard,
    High,
    Ultra,
}

impl SourceBarcodeSampling {
    pub const ALL: [Self; 4] = [Self::Low, Self::Standard, Self::High, Self::Ultra];

    pub fn count(self) -> u32 {
        match self {
            Self::Low => 120,
            Self::Standard => 240,
            Self::High => 480,
            Self::Ultra => 960,
        }
    }
}

/// Output dimensions are independent of the number of decoded source frames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceBarcodeWidth {
    Compact,
    #[default]
    Standard,
    Wide,
    Ultra,
}

impl SourceBarcodeWidth {
    pub const ALL: [Self; 4] = [Self::Compact, Self::Standard, Self::Wide, Self::Ultra];

    pub fn pixels(self) -> u32 {
        match self {
            Self::Compact => 960,
            Self::Standard => 1920,
            Self::Wide => 3840,
            Self::Ultra => 7680,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceBarcodeHeight {
    #[default]
    Standard,
    High,
    Ultra,
}

impl SourceBarcodeHeight {
    pub const ALL: [Self; 3] = [Self::Standard, Self::High, Self::Ultra];

    pub fn pixels(self) -> u32 {
        match self {
            Self::Standard => 32,
            Self::High => 64,
            Self::Ultra => 128,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceBarcodeRecipe {
    pub sampling: SourceBarcodeSampling,
    pub width: SourceBarcodeWidth,
    pub height: SourceBarcodeHeight,
}

impl SourceBarcodeRecipe {
    /// Scalar algorithms need only a single row; increasing the configured
    /// height must not invalidate their cache or create redundant pixels.
    pub fn dimensions(self, mode: TimelineVisualization) -> Option<(u32, u32)> {
        use TimelineVisualization as V;
        let height = match mode {
            V::BarcodeCompressed | V::DominantColors | V::LumaRange => self.height.pixels(),
            mode if mode.is_single_row_barcode() => 1,
            _ => return None,
        };
        Some((self.width.pixels(), height))
    }
}

/// Optional independent recipes per algorithm; absent recipes use the common
/// defaults. These preferences do not enable automatic generation on their own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceBarcodeProfiles {
    pub default: SourceBarcodeRecipe,
    pub average_color: Option<SourceBarcodeRecipe>,
    pub compressed_frames: Option<SourceBarcodeRecipe>,
    pub dominant_colors: Option<SourceBarcodeRecipe>,
    pub average_brightness: Option<SourceBarcodeRecipe>,
    pub brightness_range: Option<SourceBarcodeRecipe>,
    pub saturation: Option<SourceBarcodeRecipe>,
    pub visual_complexity: Option<SourceBarcodeRecipe>,
    pub frame_difference: Option<SourceBarcodeRecipe>,
    /// Shared frame-selection preference for filmstrips and source analysis.
    #[serde(rename = "include_non_keyframes", skip_serializing_if = "FrameSampling::is_fast")]
    pub frame_sampling: FrameSampling,
}

impl SourceBarcodeProfiles {
    pub fn override_for(self, mode: TimelineVisualization) -> Option<Option<SourceBarcodeRecipe>> {
        use TimelineVisualization as V;
        let recipe = match mode {
            V::BarcodeAverage => self.average_color,
            V::BarcodeCompressed => self.compressed_frames,
            V::DominantColors => self.dominant_colors,
            V::Luma => self.average_brightness,
            V::LumaRange => self.brightness_range,
            V::Saturation => self.saturation,
            V::VisualComplexity => self.visual_complexity,
            V::FrameDifference => self.frame_difference,
            _ => return None,
        };
        Some(recipe)
    }

    pub fn recipe_for(self, mode: TimelineVisualization) -> Option<SourceBarcodeRecipe> {
        Some(self.override_for(mode)?.unwrap_or(self.default))
    }

    pub fn set_override(&mut self, mode: TimelineVisualization, recipe: Option<SourceBarcodeRecipe>) {
        use TimelineVisualization as V;
        let slot = match mode {
            V::BarcodeAverage => &mut self.average_color,
            V::BarcodeCompressed => &mut self.compressed_frames,
            V::DominantColors => &mut self.dominant_colors,
            V::Luma => &mut self.average_brightness,
            V::LumaRange => &mut self.brightness_range,
            V::Saturation => &mut self.saturation,
            V::VisualComplexity => &mut self.visual_complexity,
            V::FrameDifference => &mut self.frame_difference,
            _ => return,
        };
        *slot = recipe;
    }

    pub fn edit_recipe(&mut self, mode: Option<TimelineVisualization>, edit: impl FnOnce(&mut SourceBarcodeRecipe)) {
        if let Some(mode) = mode {
            if let Some(mut recipe) = self.recipe_for(mode) {
                edit(&mut recipe);
                self.set_override(mode, Some(recipe));
            }
        } else {
            edit(&mut self.default);
        }
    }
}

/// Snapshot of import preferences. Existing automatic generation flags remain
/// the source of truth until the import pipeline is migrated to this model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImportRules {
    pub representative_thumbnail: bool,
    pub filmstrip: bool,
    pub waveform_audio: bool,
    pub waveform_video: bool,
    pub bitrate_video: bool,
    pub bitrate_audio: bool,
    pub barcodes: BarcodeImportRules,
}

impl ImportRules {
    pub fn waveform_for(self, has_video: bool) -> bool {
        if has_video { self.waveform_video } else { self.waveform_audio }
    }

    pub fn bitrate_streams(self, video: Option<usize>, audio: Option<usize>) -> impl Iterator<Item = usize> {
        [
            video.filter(|_| self.bitrate_video),
            audio.filter(|_| self.bitrate_audio && !self.waveform_for(video.is_some())),
        ]
        .into_iter()
        .flatten()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlaylistLabels {
    Title,
    FileName,
    Both,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CollectionPlaylistSort {
    #[default]
    Manual,
    Name,
    ItemCount,
    Duration,
}

impl CollectionPlaylistSort {
    pub const ALL: [Self; 4] = [Self::Manual, Self::Name, Self::ItemCount, Self::Duration];

    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => "Manual order",
            Self::Name => "Name",
            Self::ItemCount => "Item count",
            Self::Duration => "Total duration",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlaylistItemSort {
    #[default]
    Manual,
    Title,
    FileName,
    Duration,
}

impl PlaylistItemSort {
    pub const ALL: [Self; 4] = [Self::Manual, Self::Title, Self::FileName, Self::Duration];

    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => "Manual order",
            Self::Title => "Title",
            Self::FileName => "File name",
            Self::Duration => "Duration",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlaylistThumbnails {
    None,
    Hover,
    Inline,
    InlineSide,
    StaticInline,
}

impl PlaylistThumbnails {
    pub const ALL: [Self; 5] = [Self::None, Self::StaticInline, Self::Inline, Self::InlineSide, Self::Hover];
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::StaticInline => "Static",
            Self::Inline => "Inline preview",
            Self::InlineSide => "Static + side preview",
            Self::Hover => "Side preview on hover",
        }
    }
    pub fn inline(self) -> bool {
        matches!(self, Self::Inline | Self::InlineSide | Self::StaticInline)
    }
    pub fn scrubbing(self) -> bool {
        matches!(self, Self::Hover | Self::Inline | Self::InlineSide)
    }
    pub fn side(self) -> bool {
        matches!(self, Self::Hover | Self::InlineSide)
    }
}

/// A control the bottom bar can show. Play/Pause is always there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BarControl {
    Stop,
    Previous,
    Next,
    Subtitles,
    AudioTrack,
    Speed,
    Repeat,
    Shuffle,
    Playlist,
    Settings,
    Fullscreen,
    Volume,
}

impl BarControl {
    /// Every control, in the bar's default order.
    pub const ALL: [BarControl; 12] = [
        Self::Stop,
        Self::Previous,
        Self::Next,
        Self::Subtitles,
        Self::AudioTrack,
        Self::Speed,
        Self::Repeat,
        Self::Shuffle,
        Self::Playlist,
        Self::Settings,
        Self::Fullscreen,
        Self::Volume,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Stop => "Stop",
            Self::Previous => "Previous",
            Self::Next => "Next",
            Self::Subtitles => "Subtitle track",
            Self::AudioTrack => "Audio track",
            Self::Speed => "Playback speed",
            Self::Repeat => "Repeat",
            Self::Shuffle => "Shuffle",
            Self::Playlist => "Playlist",
            Self::Settings => "Preferences",
            Self::Fullscreen => "Fullscreen",
            Self::Volume => "Volume",
        }
    }

    /// Shown next to Play/Pause, left of the title (the rest go right of it).
    pub fn on_left(self) -> bool {
        matches!(self, Self::Stop | Self::Previous | Self::Next)
    }
}

/// Reads the bar's control list, skipping entries this version doesn't know
/// (so a settings file from a newer version doesn't reset every setting).
fn de_bar_controls<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<BarControl>, D::Error> {
    let raw = Vec::<serde_json::Value>::deserialize(d)?;
    let mut out: Vec<BarControl> = Vec::new();
    for c in raw.into_iter().filter_map(|v| serde_json::from_value(v).ok()) {
        if !out.contains(&c) {
            out.push(c);
        }
    }
    Ok(out)
}

/// Display sizing is independent of the thumbnail generation/cache policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThumbnailDisplayMode {
    #[default]
    Fixed,
    Native,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThumbnailDisplaySize {
    Small,
    #[default]
    Medium,
    Large,
    ExtraLarge,
}

impl ThumbnailDisplaySize {
    pub fn dimensions(self) -> (f32, f32) {
        match self {
            Self::Small => (160.0, 90.0),
            Self::Medium => (240.0, 135.0),
            Self::Large => (320.0, 180.0),
            Self::ExtraLarge => (480.0, 270.0),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThumbnailDisplaySettings {
    pub mode: ThumbnailDisplayMode,
    pub size: ThumbnailDisplaySize,
    pub scale_percent: u32,
}

impl Default for ThumbnailDisplaySettings {
    fn default() -> Self {
        Self { mode: ThumbnailDisplayMode::Fixed, size: ThumbnailDisplaySize::Medium, scale_percent: 100 }
    }
}

impl ThumbnailDisplaySettings {
    pub fn scale_percent(self) -> u32 {
        self.scale_percent.clamp(50, 200)
    }

    /// Logical UI pixels, preserving the image aspect ratio. Fixed presets are
    /// bounding boxes; Native uses the actual cached image dimensions.
    /// Available space excludes any surrounding padding and labels.
    pub fn fitted_dimensions(self, image: (u32, u32), available: (f32, f32)) -> Option<(f32, f32)> {
        let (w, h) = (image.0 as f32, image.1 as f32);
        let (aw, ah) = available;
        if w == 0.0 || h == 0.0 || !aw.is_finite() || !ah.is_finite() || aw <= 0.0 || ah <= 0.0 {
            return None;
        }
        let base = match self.mode {
            ThumbnailDisplayMode::Fixed => {
                let (bw, bh) = self.size.dimensions();
                (bw / w).min(bh / h)
            }
            ThumbnailDisplayMode::Native => 1.0,
        };
        let factor = (base * self.scale_percent() as f32 / 100.0).min(aw / w).min(ah / h);
        Some((w * factor, h * factor))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    // Interface
    pub theme: ThemeMode,
    pub icon_theme: IconTheme,
    pub show_menubar: bool,
    pub osd_messages: bool,
    pub controls_autohide_secs: f64,
    pub show_remaining_time: bool,
    pub fit_window_to_video: bool,
    pub single_click_pause: bool,
    pub drag_video_to_move_window: bool,
    pub double_click_fullscreen: bool,
    pub scroll_action: ScrollAction,
    pub show_playlist: bool,
    pub playlist_width: f32,
    pub collection_panel_width: f32,
    pub collection_panel_replace: bool,
    pub collection_close_on_activate: bool,
    pub collection_activate_on_single_click: bool,
    pub trash_retention_days: u32,
    pub collection_panel_thumbnails: PlaylistThumbnails,
    pub collection_order_locked: bool,
    pub collection_playlist_sort: CollectionPlaylistSort,
    pub collection_sort_descending: bool,
    pub playlist_autohide: bool,
    /// Independent fullscreen preferences; None preserves legacy settings.
    pub playlist_fullscreen_autohide: Option<bool>,
    pub show_playlist_fullscreen: Option<bool>,
    /// Legacy fullscreen visibility preference, used when no explicit value exists.
    pub hide_playlist_in_fullscreen: bool,
    /// Keyboard shortcuts changed from the defaults: command id (see
    /// `ui::keymap::COMMANDS`) to its keystrokes. An empty list unbinds it.
    pub key_bindings: BTreeMap<String, Vec<String>>,
    /// Controls shown in the bottom bar, in order.
    #[serde(deserialize_with = "de_bar_controls")]
    pub bar_controls: Vec<BarControl>,
    // Playback
    pub resume_playback: bool,
    pub auto_play_next: bool,
    /// Files you open start paused (moving on to the next item never does).
    pub start_paused: bool,
    pub playlist_entry_playback: PlaylistEntryPlayback,
    pub startup_playlist_playback: PlaylistEntryPlayback,
    pub open_mode: OpenMode,
    pub when_running: RunningMode,
    /// Closing the window leaves MavPlayer running with a system tray icon,
    /// so media opened later plays without a cold start.
    pub keep_in_tray: bool,
    /// "Play in the background": closing the window while a file is open
    /// hides it to the tray and playback goes on; the tray icon's menu has
    /// playback controls.
    pub tray_playback: bool,
    pub start_fullscreen: bool,
    pub seek_step: f64,
    pub seek_step_large: f64,
    pub volume_step: f64,
    pub max_volume: u32,
    pub exact_seeks: bool,
    pub seek_drag: SeekDragMode,
    pub screenshot_dir: Option<PathBuf>,
    pub timeline_thumbnails: bool,
    pub timeline_waveform: bool,
    pub waveform_auto_audio: bool,
    pub waveform_auto_video: bool,
    pub bitrate_import_video: bool,
    pub bitrate_import_audio: bool,
    pub waveform_playback_audio: Option<bool>,
    pub waveform_playback_video: Option<bool>,
    pub filmstrip_auto_video: bool,
    pub filmstrip_auto_playback: bool,
    pub playlist_thumbnail_auto_video: bool,
    pub barcode_import_rules: BarcodeImportRules,
    pub source_barcode_profiles: SourceBarcodeProfiles,
    pub timeline_hover_playhead: bool,
    pub timeline_filmstrip: bool, // legacy setting, used when the new modes are unset
    pub timeline_windowed_visualization: Option<TimelineVisualization>,
    pub timeline_fullscreen_visualization: Option<TimelineVisualization>,
    pub timeline_barcode_bars: bool,
    pub timeline_bitrate_style: TimelineBitrateStyle,
    pub timeline_bitrate_audio_overlay: bool,
    pub bitrate_auto_playback: bool,
    pub timeline_fullscreen_hover: Option<bool>,
    pub timeline_opacity: u32,
    pub timeline_fullscreen_opacity: Option<u32>,
    pub timeline_fullscreen_height: Option<u32>,
    pub playlist_order_locked: bool,
    pub playlist_item_sort: PlaylistItemSort,
    pub playlist_sort_descending: bool,
    pub playlist_thumbnails: PlaylistThumbnails,
    pub playlist_scrub_bitrate: bool,
    pub playlist_compact_prefer_title: bool,
    pub playlist_inline_labels: PlaylistLabels,
    pub playlist_thumbnail_times: HashMap<String, f64>,
    pub chapter_thumbnails: bool,
    pub timeline_adaptive: bool,
    pub timeline_filmstrip_height: u32,
    pub timeline_filmstrip_min_height: u32,
    pub timeline_hover: bool,
    pub thumbnail_cache_dir: Option<PathBuf>,
    pub thumbnail_cache_days: u32,
    pub thumbnail_cache_mb: u32,
    pub thumbnail_decoded_ram_mb: u32,
    pub thumbnail_frequency: ThumbnailFrequency,
    pub thumbnail_resolution: ThumbnailResolution,
    pub timeline_hover_display: ThumbnailDisplaySettings,
    pub timeline_fullscreen_hover_display: Option<ThumbnailDisplaySettings>,
    pub playlist_side_display: ThumbnailDisplaySettings,
    #[serde(skip)]
    pub(crate) collection_thumbnail_overrides: crate::playlist::collections::thumbnail_quality::ThumbnailOverrides,
    #[serde(skip)]
    pub(crate) playlist_thumbnail_overrides: crate::playlist::collections::thumbnail_quality::ThumbnailOverrides,
    // Video
    pub hwdec: HwDecode,
    pub deinterlace: Deinterlace,
    pub scale_quality: ScaleQuality,
    pub upscaler: Upscaler,
    pub anime4k_mode: Anime4KMode,
    pub anime4k_quality: Anime4KQuality,
    pub custom_shader: Option<PathBuf>,
    pub shader_chroma: bool,
    pub shader_sharpen: bool,
    pub tone_map_hdr: bool,
    // Audio
    pub audio_device: Option<String>,
    pub channels: ChannelMode,
    pub audio_langs: String,
    pub audio_fx: AudioFx,
    // Subtitles
    pub sub_langs: String,
    /// Subtitles are on. Only the user changes it (the subtitle button, V,
    /// the track menus, Preferences), and it carries over to later files and launches.
    #[serde(alias = "subs_enabled_by_default")]
    pub show_subtitles: bool,
    pub auto_load_subs: bool,
    pub sub_scale: f32,
    pub sub_margin: f32,
    pub sub_position: SubPosition,
    pub sub_style: SubStyle,
    /// Font family used by text subtitles.
    pub sub_font_family: String,
    /// Font weight (100..=900, 400 = Regular).
    pub sub_font_weight: u16,
    pub sub_charset: String,
    // Network & discs
    pub network_cache_secs: f64,
    pub web_remote_port: u16,
    pub web_remote_url: String,
    pub web_remote_autostart: bool,
    pub web_remote_key: String,
    pub dvd_region: u32,
    pub dvd_device: Option<String>,
    // Advanced
    pub decoder_threads: u32,
    // Remembered state
    pub volume: f64,
    pub muted: bool,
    pub repeat: RepeatMode,
    pub shuffle: bool,
    pub window_size: Option<(f32, f32)>,
    pub recent: Vec<MediaSource>,
    pub last_dir: Option<PathBuf>,
    /// Which defaults this file was written with (see `Settings::from_value`).
    pub config_version: u32,
}

/// Bumped when a changed default should also reach settings files that
/// still hold the old default (see `Settings::from_value`).
const CONFIG_VERSION: u32 = 1;
const DEFAULT_WEB_REMOTE_PORT: u16 = 8765;

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: ThemeMode::System,
            icon_theme: IconTheme::System,
            show_menubar: true,
            osd_messages: true,
            controls_autohide_secs: 2.0,
            show_remaining_time: false,
            fit_window_to_video: true,
            single_click_pause: false,
            drag_video_to_move_window: false,
            double_click_fullscreen: true,
            scroll_action: ScrollAction::Volume,
            show_playlist: false,
            playlist_width: 320.,
            collection_panel_width: 280.,
            collection_panel_replace: false,
            collection_close_on_activate: false,
            collection_activate_on_single_click: false,
            trash_retention_days: 0,
            collection_panel_thumbnails: PlaylistThumbnails::StaticInline,
            collection_order_locked: false,
            collection_playlist_sort: CollectionPlaylistSort::Manual,
            collection_sort_descending: false,
            playlist_autohide: false,
            playlist_fullscreen_autohide: None,
            show_playlist_fullscreen: None,
            hide_playlist_in_fullscreen: true,
            key_bindings: BTreeMap::new(),
            bar_controls: BarControl::ALL.to_vec(),
            resume_playback: true,
            auto_play_next: true,
            start_paused: false,
            playlist_entry_playback: PlaylistEntryPlayback::Paused,
            startup_playlist_playback: PlaylistEntryPlayback::Paused,
            open_mode: OpenMode::Replace,
            when_running: RunningMode::NewWindow,
            keep_in_tray: false,
            tray_playback: false,
            start_fullscreen: false,
            seek_step: 5.0,
            seek_step_large: 60.0,
            volume_step: 5.0,
            max_volume: 130,
            exact_seeks: true,
            seek_drag: SeekDragMode::KeepPlaying,
            screenshot_dir: None,
            timeline_thumbnails: true,
            timeline_waveform: true,
            waveform_auto_audio: true,
            waveform_auto_video: false,
            waveform_playback_audio: None,
            waveform_playback_video: None,
            filmstrip_auto_video: false,
            filmstrip_auto_playback: false,
            playlist_thumbnail_auto_video: true,
            bitrate_import_video: false,
            bitrate_import_audio: false,
            barcode_import_rules: BarcodeImportRules::default(),
            source_barcode_profiles: SourceBarcodeProfiles::default(),
            timeline_hover_playhead: true,
            timeline_filmstrip: true,
            timeline_windowed_visualization: None,
            timeline_fullscreen_visualization: None,
            timeline_barcode_bars: false,
            timeline_bitrate_style: TimelineBitrateStyle::default(),
            timeline_bitrate_audio_overlay: false,
            bitrate_auto_playback: false,
            timeline_fullscreen_hover: None,
            timeline_opacity: 100,
            timeline_fullscreen_opacity: None,
            timeline_fullscreen_height: None,
            playlist_order_locked: false,
            playlist_item_sort: PlaylistItemSort::Manual,
            playlist_sort_descending: false,
            playlist_thumbnails: PlaylistThumbnails::InlineSide,
            playlist_scrub_bitrate: false,
            playlist_compact_prefer_title: true,
            playlist_inline_labels: PlaylistLabels::Both,
            playlist_thumbnail_times: HashMap::new(),
            chapter_thumbnails: true,
            timeline_adaptive: true,
            timeline_filmstrip_height: 32,
            timeline_filmstrip_min_height: 16,
            timeline_hover: true,
            thumbnail_cache_dir: None,
            thumbnail_cache_days: 90,
            thumbnail_cache_mb: 1024,
            thumbnail_decoded_ram_mb: 256,
            thumbnail_frequency: ThumbnailFrequency::default(),
            thumbnail_resolution: ThumbnailResolution::default(),
            timeline_hover_display: Default::default(),
            timeline_fullscreen_hover_display: None,
            playlist_side_display: Default::default(),
            collection_thumbnail_overrides: Default::default(),
            playlist_thumbnail_overrides: Default::default(),
            hwdec: HwDecode::Always,
            deinterlace: Deinterlace::Auto,
            scale_quality: ScaleQuality::Good,
            upscaler: Upscaler::Bilinear,
            anime4k_mode: Anime4KMode::A,
            anime4k_quality: Anime4KQuality::High,
            custom_shader: None,
            shader_chroma: false,
            shader_sharpen: false,
            tone_map_hdr: true,
            audio_device: None,
            channels: ChannelMode::Auto,
            audio_langs: String::new(),
            audio_fx: AudioFx::default(),
            sub_langs: String::new(),
            show_subtitles: false,
            auto_load_subs: true,
            sub_scale: 1.0,
            sub_margin: 0.05,
            sub_position: SubPosition::Automatic,
            sub_style: SubStyle::Outline,
            sub_font_family: String::new(),
            sub_font_weight: DEFAULT_SUB_FONT_WEIGHT,
            sub_charset: String::new(),
            network_cache_secs: 10.0,
            web_remote_port: DEFAULT_WEB_REMOTE_PORT,
            web_remote_url: String::new(),
            web_remote_autostart: false,
            web_remote_key: String::new(),
            dvd_region: 0,
            dvd_device: None,
            decoder_threads: 0,
            volume: 1.0,
            muted: false,
            repeat: RepeatMode::Off,
            shuffle: false,
            window_size: None,
            recent: Vec::new(),
            last_dir: None,
            config_version: CONFIG_VERSION,
        }
    }
}

fn split_langs(s: &str) -> Vec<String> {
    s.split([',', ' ', ';']).map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()
}

/// The user's own subtitle languages, then the system's (so "auto" means
/// the desktop language, and a list that matches nothing still falls back
/// to it).
fn sub_lang_prefs(own: &str) -> Vec<String> {
    let mut v = split_langs(own);
    for l in crate::engine::system_languages() {
        if !v.iter().any(|x| crate::engine::language_matches(x, &l)) {
            v.push(l);
        }
    }
    v
}

impl Settings {
    pub fn import_rules(&self) -> ImportRules {
        ImportRules {
            representative_thumbnail: self.playlist_thumbnail_auto_video,
            filmstrip: self.filmstrip_auto_video,
            waveform_audio: self.waveform_auto_audio,
            waveform_video: self.waveform_auto_video,
            bitrate_video: self.bitrate_import_video,
            bitrate_audio: self.bitrate_import_audio,
            barcodes: self.barcode_import_rules,
        }
    }

    pub fn waveform_on_playback(&self, video: bool) -> bool {
        if video {
            self.waveform_playback_video.unwrap_or(self.waveform_auto_video)
        } else {
            self.waveform_playback_audio.unwrap_or(self.waveform_auto_audio)
        }
    }

    pub fn set_waveform_on_import(&mut self, video: bool, enabled: bool) {
        let previous = self.waveform_on_playback(video);
        if video {
            self.waveform_playback_video = Some(previous);
            self.waveform_auto_video = enabled;
        } else {
            self.waveform_playback_audio = Some(previous);
            self.waveform_auto_audio = enabled;
        }
    }

    pub fn set_waveform_on_playback(&mut self, video: bool, enabled: bool) {
        if video {
            self.waveform_playback_video = Some(enabled);
        } else {
            self.waveform_playback_audio = Some(enabled);
        }
    }

    pub fn playlist_autohide_for(&self, fullscreen: bool) -> bool {
        if fullscreen {
            self.playlist_fullscreen_autohide.unwrap_or(self.playlist_autohide)
        } else {
            self.playlist_autohide
        }
    }

    pub fn fullscreen_playlist_initially_visible(&self) -> bool {
        self.show_playlist_fullscreen.unwrap_or(!self.hide_playlist_in_fullscreen && self.show_playlist)
    }

    pub fn set_playlist_visibility(&mut self, fullscreen: bool, visible: bool) {
        if fullscreen {
            self.show_playlist_fullscreen = Some(visible);
        } else {
            let fullscreen_visible = self.fullscreen_playlist_initially_visible();
            self.show_playlist_fullscreen.get_or_insert(fullscreen_visible);
            self.show_playlist = visible;
        }
    }

    pub fn set_playlist_autohide_for(&mut self, fullscreen: bool, enabled: bool) {
        if fullscreen {
            self.playlist_fullscreen_autohide = Some(enabled);
        } else {
            self.playlist_fullscreen_autohide.get_or_insert(self.playlist_autohide);
            self.playlist_autohide = enabled;
        }
    }

    /// Either setting that needs a tray icon is on.
    pub fn wants_tray(&self) -> bool {
        self.keep_in_tray || self.tray_playback
    }

    pub fn engine_config(&self) -> EngineConfig {
        EngineConfig {
            hwdec: self.hwdec,
            deinterlace: self.deinterlace,
            channels: self.channels,
            audio_device: self.audio_device.clone(),
            scale_quality: self.scale_quality,
            upscaler: self.upscaler,
            anime4k_mode: self.anime4k_mode,
            anime4k_quality: self.anime4k_quality,
            custom_shader: self.custom_shader.clone(),
            shader_chroma: self.shader_chroma,
            shader_sharpen: self.shader_sharpen,
            tone_map_hdr: self.tone_map_hdr,
            audio_langs: split_langs(&self.audio_langs),
            sub_langs: sub_lang_prefs(&self.sub_langs),
            show_subs: self.show_subtitles,
            auto_load_subs: self.auto_load_subs,
            sub_charset: Some(self.sub_charset.trim().to_string()).filter(|s| !s.is_empty()),
            network_cache_secs: self.network_cache_secs,
            decoder_threads: self.decoder_threads,
            dvd_region: self.dvd_region,
            keyframe_cache_dir: Some(self.thumbnail_cache_dir()),
            ..EngineConfig::default()
        }
    }

    pub fn add_recent(&mut self, src: &MediaSource) {
        self.recent.retain(|r| r != src);
        self.recent.insert(0, src.clone());
        self.recent.truncate(15);
    }

    pub fn timeline_visualization(&self, fullscreen: bool) -> TimelineVisualization {
        let mode = if fullscreen {
            self.timeline_fullscreen_visualization.or(self.timeline_windowed_visualization)
        } else {
            self.timeline_windowed_visualization
        };
        mode.unwrap_or(if self.timeline_filmstrip {
            TimelineVisualization::Filmstrip
        } else {
            TimelineVisualization::None
        })
    }

    pub fn visualization_enabled(&self, fullscreen: bool) -> bool {
        let mode = self.timeline_visualization(fullscreen);
        mode.available(self.timeline_thumbnails, self.timeline_waveform) != TimelineVisualization::None
            || (mode.uses_video() && self.timeline_waveform && self.waveform_on_playback(false))
    }

    pub fn set_timeline_visualization(&mut self, fullscreen: bool, mode: TimelineVisualization) {
        if fullscreen {
            self.timeline_fullscreen_visualization = Some(mode);
        } else {
            self.timeline_windowed_visualization = Some(mode);
        }
    }

    pub fn timeline_hover_enabled(&self, fullscreen: bool) -> bool {
        if fullscreen { self.timeline_fullscreen_hover.unwrap_or(self.timeline_hover) } else { self.timeline_hover }
    }

    pub fn set_timeline_hover(&mut self, fullscreen: bool, enabled: bool) {
        if fullscreen {
            self.timeline_fullscreen_hover = Some(enabled);
        } else {
            self.timeline_hover = enabled;
        }
    }

    /// Fullscreen inherits the windowed preview sizing until explicitly overridden.
    pub fn timeline_hover_display_settings(&self, fullscreen: bool) -> ThumbnailDisplaySettings {
        if fullscreen {
            self.timeline_fullscreen_hover_display.unwrap_or(self.timeline_hover_display)
        } else {
            self.timeline_hover_display
        }
    }

    pub fn timeline_hover_display_mut(&mut self, fullscreen: bool) -> &mut ThumbnailDisplaySettings {
        if fullscreen {
            self.timeline_fullscreen_hover_display.get_or_insert(self.timeline_hover_display)
        } else {
            &mut self.timeline_hover_display
        }
    }

    pub fn set_timeline_hover_display_inherit(&mut self, inherit: bool) {
        if inherit {
            self.timeline_fullscreen_hover_display = None;
        } else {
            self.timeline_hover_display_mut(true);
        }
    }

    pub fn visualization_height(&self, fullscreen: bool) -> u32 {
        (if fullscreen {
            self.timeline_fullscreen_height.unwrap_or(self.timeline_filmstrip_height)
        } else {
            self.timeline_filmstrip_height
        })
        .clamp(12, 96)
    }

    pub fn visualization_opacity(&self, fullscreen: bool) -> u32 {
        (if fullscreen {
            self.timeline_fullscreen_opacity.unwrap_or(self.timeline_opacity)
        } else {
            self.timeline_opacity
        })
        .clamp(50, 100)
    }

    /// Common policy entry point for timeline, generation and browsing.
    pub fn thumbnail_policy(&self) -> ThumbnailPolicy {
        self.playlist_thumbnail_overrides.resolve(self.collection_thumbnail_policy())
    }

    /// Both scopes matter: an explicit active playlist can mask a change
    /// affecting all other playlists that inherit the collection policy.
    pub(crate) fn thumbnail_policy_context(&self) -> (ThumbnailPolicy, ThumbnailPolicy) {
        (self.collection_thumbnail_policy(), self.thumbnail_policy())
    }

    pub(crate) fn with_thumbnail_policy(&self, policy: ThumbnailPolicy) -> Self {
        let mut settings = self.clone();
        settings.playlist_thumbnail_overrides.frequency = Some(policy.frequency);
        settings.playlist_thumbnail_overrides.resolution = Some(policy.resolution);
        settings.source_barcode_profiles.frame_sampling = policy.frame_sampling;
        settings
    }

    pub fn collection_thumbnail_policy(&self) -> ThumbnailPolicy {
        self.collection_thumbnail_overrides.resolve(self.global_thumbnail_policy())
    }

    pub fn global_thumbnail_policy(&self) -> ThumbnailPolicy {
        ThumbnailPolicy {
            frequency: self.thumbnail_frequency,
            resolution: self.thumbnail_resolution,
            frame_sampling: self.source_barcode_profiles.frame_sampling,
        }
    }

    /// Shared target for retained decoded thumbnail sets; not a hard process-wide memory limit.
    pub fn thumbnail_decoded_ram_bytes(&self) -> u64 {
        u64::from(self.thumbnail_decoded_ram_mb.clamp(64, 8192)) * 1024 * 1024
    }

    pub fn thumbnail_cache_dir(&self) -> PathBuf {
        self.thumbnail_cache_dir.clone().unwrap_or_else(|| {
            dirs::cache_dir().map(|p| p.join("mavplayer")).unwrap_or_else(config_dir).join("thumbnails")
        })
    }

    pub fn screenshot_dir(&self) -> PathBuf {
        self.screenshot_dir
            .clone()
            .or_else(|| dirs::picture_dir().map(|p| p.join("MavPlayer")))
            .or_else(|| dirs::home_dir().map(|p| p.join("MavPlayer Screenshots")))
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

pub fn config_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("MAVPLAYER_CONFIG_DIR") {
        return PathBuf::from(d);
    }
    dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("mavplayer")
}

pub(crate) fn read_json<T: for<'de> Deserialize<'de>>(p: &Path) -> Option<T> {
    let data = std::fs::read(p).ok()?;
    match serde_json::from_slice(&data) {
        Ok(v) => Some(v),
        Err(e) => {
            log::warn!("ignoring unreadable {}: {e}", p.display());
            None
        }
    }
}

/// Writes atomically so a crash never leaves a half-written file. The
/// temporary file is per process, so two windows saving at once can't mix
/// their writes, and (on Unix) readable only by the user: these files hold
/// what was watched, and stream URLs can carry credentials.
pub(crate) fn write_json<T: Serialize>(p: &Path, v: &T) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = p.with_extension(format!("json.{}.tmp", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let written = opts.open(&tmp).and_then(|mut f| f.write_all(&serde_json::to_vec_pretty(v)?));
    if let Err(e) = written.and_then(|_| std::fs::rename(&tmp, p)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

// Secondary windows may modify their in-memory settings, but must never
// replace the primary's newer settings or global resume store on disk.
static GLOBAL_WRITES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn global_write_lock(config: &Path) -> std::io::Result<std::fs::File> {
    std::fs::create_dir_all(config)?;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(config.join("global-state.lock"))?;
    lock.try_lock().map_err(|err| std::io::Error::other(format!("Global state lock unavailable: {err}")))?;
    Ok(lock)
}

pub(crate) fn claim_global_writes() -> Option<std::fs::File> {
    match global_write_lock(&config_dir()) {
        Ok(lock) => {
            GLOBAL_WRITES.store(true, std::sync::atomic::Ordering::Release);
            Some(lock)
        }
        Err(err) => {
            eprintln!("Global settings and resume positions are read-only: {err}");
            None
        }
    }
}

pub(crate) fn release_global_writes(lock: Option<std::fs::File>) {
    GLOBAL_WRITES.store(false, std::sync::atomic::Ordering::Release);
    drop(lock);
}

impl Settings {
    pub fn load() -> Self {
        let raw: Option<serde_json::Value> = read_json(&config_dir().join("settings.json"));
        raw.and_then(|v| Self::from_value(v).ok()).unwrap_or_default()
    }

    fn from_value(v: serde_json::Value) -> serde_json::Result<Self> {
        // Before upscaling had its own setting, choosing nearest-neighbour
        // scaling also enlarged with it: keep that for old settings files.
        let had_upscaler = v.get("upscaler").is_some();
        let version = v.get("config_version").and_then(|x| x.as_u64()).unwrap_or(0);
        let mut s: Settings = serde_json::from_value(v)?;
        if s.web_remote_port == 0 {
            s.web_remote_port = DEFAULT_WEB_REMOTE_PORT;
        }
        if !had_upscaler && s.scale_quality == ScaleQuality::Nearest {
            s.upscaler = Upscaler::Nearest;
        }
        // Version 1: hardware decoding defaults to Always. Older files saved
        // the old default (Automatic) whether or not anyone chose it.
        if version < 1 && s.hwdec == HwDecode::Auto {
            s.hwdec = HwDecode::Always;
        }
        s.config_version = CONFIG_VERSION;
        Ok(s)
    }
    pub fn save(&self) {
        if !GLOBAL_WRITES.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        if let Err(e) = write_json(&config_dir().join("settings.json"), self) {
            log::warn!("could not save settings: {e}");
        }
    }
}

/// Remembered playback positions, keyed by `MediaSource::key()`.
#[derive(Default, Serialize, Deserialize)]
pub struct ResumeStore {
    positions: HashMap<String, f64>,
    /// Keys from least to most recently stored, so the oldest go first when
    /// the store is full. (Missing from files written before it existed.)
    #[serde(default)]
    order: Vec<String>,
}

const MAX_RESUME: usize = 500;

impl ResumeStore {
    pub fn load() -> Self {
        read_json(&config_dir().join("resume.json")).unwrap_or_default()
    }
    pub fn save(&self) {
        if !GLOBAL_WRITES.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        if let Err(e) = write_json(&config_dir().join("resume.json"), self) {
            log::warn!("could not save resume positions: {e}");
        }
    }
    pub fn get(&self, key: &str) -> Option<f64> {
        self.positions.get(key).copied()
    }
    /// Stores a position unless it's at the very start or end.
    pub fn remember(&mut self, key: String, pos: f64, duration: f64) {
        if !(duration > 60.0 && pos > 10.0 && pos < duration - 20.0) {
            self.forget(&key);
            return;
        }
        self.order.retain(|k| *k != key);
        self.order.push(key.clone());
        self.positions.insert(key, pos);
        if self.positions.len() > MAX_RESUME {
            // Entries saved before `order` existed count as the oldest.
            let ordered: std::collections::HashSet<&String> = self.order.iter().collect();
            let mut victims: Vec<String> = self.positions.keys().filter(|k| !ordered.contains(k)).cloned().collect();
            victims.extend(self.order.iter().cloned());
            victims.truncate(self.positions.len() - MAX_RESUME + 100);
            for k in victims {
                self.forget(&k);
            }
        }
    }

    pub fn forget(&mut self, key: &str) {
        self.positions.remove(key);
        self.order.retain(|k| k != key);
    }

    pub fn clear(&mut self) {
        self.positions.clear();
        self.order.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_barcode_profiles_dimensions_and_sampling() {
        use TimelineVisualization as V;
        for sampling in SourceBarcodeSampling::ALL {
            assert!((2..=crate::engine::thumbnails::MAX_THUMBNAILS).contains(&sampling.count()));
            for width in SourceBarcodeWidth::ALL {
                for height in SourceBarcodeHeight::ALL {
                    let recipe = SourceBarcodeRecipe { sampling, width, height };
                    for mode in BarcodeImportRules::MODES {
                        let (w, h) = recipe.dimensions(mode).unwrap();
                        assert!((1..=8192).contains(&w));
                        assert!((1..=256).contains(&h));
                        assert_eq!(w, width.pixels());
                        assert_eq!(
                            h,
                            if matches!(mode, V::BarcodeCompressed | V::DominantColors | V::LumaRange) {
                                height.pixels()
                            } else {
                                1
                            }
                        );
                    }
                    assert_eq!(recipe.dimensions(V::Filmstrip), None);
                }
            }
        }
    }

    #[test]
    fn source_barcode_profiles_edit_and_reset_override() {
        use TimelineVisualization as V;
        let mut profiles = SourceBarcodeProfiles::default();
        for mode in BarcodeImportRules::MODES {
            assert_eq!(profiles.override_for(mode), Some(None));
            profiles.edit_recipe(Some(mode), |r| r.sampling = SourceBarcodeSampling::Ultra);
            assert_eq!(profiles.recipe_for(mode).unwrap().sampling, SourceBarcodeSampling::Ultra);
            assert_eq!(profiles.recipe_for(mode).unwrap().width, profiles.default.width);
        }
        profiles.edit_recipe(None, |r| r.width = SourceBarcodeWidth::Wide);
        for mode in BarcodeImportRules::MODES {
            assert_eq!(profiles.recipe_for(mode).unwrap().width, SourceBarcodeWidth::Standard);
            profiles.set_override(mode, None);
            assert_eq!(profiles.recipe_for(mode), Some(profiles.default));
        }
        let before = profiles;
        profiles.edit_recipe(Some(V::Waveform), |r| r.width = SourceBarcodeWidth::Ultra);
        assert_eq!(profiles, before);
        assert_eq!(profiles.override_for(V::Waveform), None);
    }

    #[test]
    fn source_barcode_profiles_settings_roundtrip() {
        use TimelineVisualization as V;
        let mut settings: Settings = serde_json::from_str("{}").unwrap();
        let defaults = SourceBarcodeRecipe::default();
        assert_eq!(settings.thumbnail_policy().frame_sampling, FrameSampling::Fast);
        assert_eq!(settings.source_barcode_profiles.recipe_for(V::BarcodeAverage), Some(defaults));
        assert_eq!(defaults.sampling.count(), 240);
        assert_eq!(defaults.dimensions(V::BarcodeAverage), Some((1920, 1)));
        let custom = SourceBarcodeRecipe {
            sampling: SourceBarcodeSampling::Ultra,
            width: SourceBarcodeWidth::Wide,
            height: SourceBarcodeHeight::High,
        };
        settings.source_barcode_profiles.compressed_frames = Some(custom);
        settings.source_barcode_profiles.frame_sampling = FrameSampling::BetweenKeyframes;
        let restored: Settings = serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(restored.thumbnail_policy().spec(0, 90.0).unwrap().frame_sampling, FrameSampling::BetweenKeyframes);
        assert_eq!(restored.source_barcode_profiles.recipe_for(V::BarcodeCompressed), Some(custom));
        assert_eq!(restored.source_barcode_profiles.recipe_for(V::BarcodeAverage), Some(defaults));
        assert_eq!(restored.source_barcode_profiles.recipe_for(V::Waveform), None);
        assert_eq!(restored.import_rules().barcodes.enabled_modes().count(), 0);
        assert_eq!(serde_json::to_value(restored.source_barcode_profiles).unwrap()["include_non_keyframes"], true);
        settings.source_barcode_profiles.frame_sampling = FrameSampling::Auto;
        let restored: Settings = serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(restored.thumbnail_policy().frame_sampling, FrameSampling::Auto);
    }

    #[test]
    fn import_rules_preserve_legacy_preferences() {
        let settings: Settings = serde_json::from_str(
            r#"{"playlist_thumbnail_auto_video":false,"filmstrip_auto_video":true,"waveform_auto_audio":false,"waveform_auto_video":true}"#,
        )
        .unwrap();
        let rules = settings.import_rules();
        assert!(!rules.representative_thumbnail);
        assert!(rules.filmstrip);
        assert!(!rules.waveform_audio);
        assert!(rules.waveform_video);
        assert_eq!(rules.barcodes.enabled_modes().count(), 0);
        assert_eq!(Settings::default().import_rules().barcodes.enabled_modes().count(), 0);
    }

    #[test]
    fn import_rules_waveform_playback_is_independent() {
        let mut settings: Settings =
            serde_json::from_str(r#"{"waveform_auto_audio":false,"waveform_auto_video":true}"#).unwrap();
        assert!(!settings.waveform_on_playback(false));
        assert!(settings.waveform_on_playback(true));
        settings.set_waveform_on_import(false, true);
        settings.set_waveform_on_import(true, false);
        assert!(!settings.waveform_on_playback(false));
        assert!(settings.waveform_on_playback(true));
        settings.set_waveform_on_playback(false, true);
        settings.set_waveform_on_playback(true, false);
        let restored: Settings = serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert!(restored.import_rules().waveform_audio);
        assert!(!restored.import_rules().waveform_video);
        assert!(restored.waveform_on_playback(false));
        assert!(!restored.waveform_on_playback(true));
    }

    #[test]
    fn import_rules_barcode_modes_are_independent() {
        for mode in BarcodeImportRules::MODES {
            let mut rules = BarcodeImportRules::default();
            rules.set_enabled(mode, true);
            assert_eq!(rules.enabled_modes().collect::<Vec<_>>(), vec![mode]);
            rules.set_enabled(TimelineVisualization::Filmstrip, true);
            assert_eq!(rules.enabled_modes().collect::<Vec<_>>(), vec![mode]);
            rules.set_enabled(mode, false);
            assert_eq!(rules.enabled_modes().count(), 0);
        }
    }

    #[test]
    fn import_rules_partial_settings_and_roundtrip() {
        let settings: Settings =
            serde_json::from_str(r#"{"barcode_import_rules":{"average_color":true,"frame_difference":true}}"#).unwrap();
        let rules = settings.import_rules();
        assert_eq!(
            rules.barcodes.enabled_modes().collect::<Vec<_>>(),
            vec![TimelineVisualization::BarcodeAverage, TimelineVisualization::FrameDifference],
        );
        let restored: Settings = serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(rules, restored.import_rules());
    }

    #[test]
    fn thumbnail_policy_preserves_standard_specs() {
        let settings: Settings = serde_json::from_str("{}").unwrap();
        for (duration, count) in [(60.0, 20), (600.0, 60), (3600.0, 120), (3601.0, 240)] {
            assert_eq!(
                settings.thumbnail_policy().spec(2, duration).unwrap(),
                crate::engine::thumbnails::ThumbnailSpec::standard(2, count),
            );
        }
    }

    #[test]
    fn thumbnail_policy_global_preferences_roundtrip() {
        let mut settings: Settings = serde_json::from_str("{}").unwrap();
        settings.thumbnail_frequency = ThumbnailFrequency::Ultra;
        let spec = settings.thumbnail_policy().spec(0, 3601.0).unwrap();
        assert_eq!((spec.count, spec.width, spec.height), (960, 240, 135));
        settings.thumbnail_resolution = ThumbnailResolution::Low;
        let restored: Settings = serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        let spec = restored.thumbnail_policy().spec(0, 3601.0).unwrap();
        assert_eq!((spec.count, spec.width, spec.height), (960, 160, 90));
    }

    #[test]
    fn playlist_preview_policy_isolated_from_active_settings() {
        let mut settings = Settings::default();
        settings.collection_thumbnail_overrides.frequency = Some(ThumbnailFrequency::High);
        settings.playlist_thumbnail_overrides.resolution = Some(ThumbnailResolution::Ultra);
        let other = settings.collection_thumbnail_policy();
        let preview = settings.with_thumbnail_policy(other);
        assert_eq!(preview.thumbnail_policy(), other);
        assert_eq!(settings.thumbnail_policy().resolution, ThumbnailResolution::Ultra);
        assert_eq!(settings.global_thumbnail_policy(), preview.global_thumbnail_policy());
    }

    #[test]
    fn thumbnail_policy_context_detects_masked_parent_changes() {
        let mut settings = Settings::default();
        settings.playlist_thumbnail_overrides.frequency = Some(ThumbnailFrequency::Ultra);
        settings.playlist_thumbnail_overrides.resolution = Some(ThumbnailResolution::Ultra);
        let before = settings.thumbnail_policy_context();
        settings.collection_thumbnail_overrides.frequency = Some(ThumbnailFrequency::High);
        let after = settings.thumbnail_policy_context();
        assert_eq!(before.1, after.1);
        assert_ne!(before, after);
        settings.thumbnail_resolution = ThumbnailResolution::High;
        let after_global = settings.thumbnail_policy_context();
        assert_eq!(after.1, after_global.1);
        assert_ne!(after, after_global);
        let restored: Settings = serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(restored.thumbnail_policy(), restored.global_thumbnail_policy());
        settings.thumbnail_frequency = ThumbnailFrequency::Low;
        assert_eq!(settings.thumbnail_policy_context(), after_global);
    }

    #[test]
    fn collection_thumbnail_quality_does_not_leak_into_global_preferences() {
        let mut settings = Settings::default();
        settings.thumbnail_resolution = ThumbnailResolution::High;
        settings.collection_thumbnail_overrides.frequency = Some(ThumbnailFrequency::Ultra);
        assert_eq!(settings.thumbnail_policy().frequency, ThumbnailFrequency::Ultra);
        assert_eq!(settings.thumbnail_policy().resolution, ThumbnailResolution::High);
        settings.thumbnail_resolution = ThumbnailResolution::Low;
        assert_eq!(settings.thumbnail_policy().resolution, ThumbnailResolution::Low);
        let restored: Settings = serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(restored.thumbnail_policy().frequency, ThumbnailFrequency::Standard);
        assert_eq!(restored.thumbnail_policy().resolution, ThumbnailResolution::Low);
    }

    #[test]
    fn thumbnail_display_preferences_roundtrip() {
        let mut settings: Settings = serde_json::from_str("{}").unwrap();
        let defaults = ThumbnailDisplaySettings::default();
        assert_eq!(settings.timeline_hover_display, defaults);
        assert_eq!(settings.playlist_side_display, defaults);
        let policy = settings.thumbnail_policy_context();
        settings.timeline_hover_display.mode = ThumbnailDisplayMode::Native;
        settings.timeline_hover_display.scale_percent = 150;
        settings.playlist_side_display.size = ThumbnailDisplaySize::Large;
        settings.playlist_side_display.scale_percent = 75;
        let restored: Settings = serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(restored.timeline_hover_display, settings.timeline_hover_display);
        assert_eq!(restored.playlist_side_display, settings.playlist_side_display);
        assert_eq!(restored.thumbnail_policy_context(), policy);
    }

    #[test]
    fn thumbnail_display_fullscreen_inheritance_roundtrip() {
        let mut settings: Settings =
            serde_json::from_str(r#"{"timeline_hover_display":{"scale_percent":150}}"#).unwrap();
        assert_eq!(settings.timeline_fullscreen_hover_display, None);
        assert_eq!(settings.timeline_hover_display_settings(true).scale_percent(), 150);
        settings.set_timeline_hover_display_inherit(false);
        assert_eq!(settings.timeline_hover_display_settings(true), settings.timeline_hover_display);
        settings.timeline_hover_display_mut(true).mode = ThumbnailDisplayMode::Native;
        settings.timeline_hover_display_mut(false).scale_percent = 75;
        assert_eq!(settings.timeline_hover_display_settings(true).scale_percent(), 150);
        assert_eq!(settings.timeline_hover_display_settings(false).mode, ThumbnailDisplayMode::Fixed);
        let mut restored: Settings = serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(restored.timeline_fullscreen_hover_display, settings.timeline_fullscreen_hover_display);
        restored.set_timeline_hover_display_inherit(true);
        assert_eq!(restored.timeline_hover_display_settings(true), restored.timeline_hover_display);
        assert_eq!(restored.timeline_hover_display_settings(true).scale_percent(), 75);
        assert_eq!(restored.playlist_side_display, ThumbnailDisplaySettings::default());
    }

    #[test]
    fn thumbnail_display_partial_settings_default() {
        let settings: Settings = serde_json::from_str(r#"{"timeline_hover_display":{"scale_percent":150}}"#).unwrap();
        assert_eq!(settings.timeline_hover_display.scale_percent(), 150);
        assert_eq!(settings.timeline_hover_display.mode, ThumbnailDisplayMode::Fixed);
        assert_eq!(settings.timeline_hover_display.size, ThumbnailDisplaySize::Medium);
        assert_eq!(settings.playlist_side_display, ThumbnailDisplaySettings::default());
    }

    #[test]
    fn thumbnail_display_fixed_is_independent_of_resolution() {
        let settings = ThumbnailDisplaySettings::default();
        for image in [(160, 90), (240, 135), (320, 180), (480, 270), (640, 360)] {
            let (w, h) = settings.fitted_dimensions(image, (1000.0, 1000.0)).unwrap();
            assert!((w - 240.0).abs() < 0.001);
            assert!((h - 135.0).abs() < 0.001);
        }
        for (size, expected) in [
            (ThumbnailDisplaySize::Small, (160.0, 90.0)),
            (ThumbnailDisplaySize::Medium, (240.0, 135.0)),
            (ThumbnailDisplaySize::Large, (320.0, 180.0)),
            (ThumbnailDisplaySize::ExtraLarge, (480.0, 270.0)),
        ] {
            assert_eq!(size.dimensions(), expected);
        }
        let portrait = settings.fitted_dimensions((90, 160), (1000.0, 1000.0)).unwrap();
        assert!((portrait.0 - 75.9375).abs() < 0.001);
        assert!((portrait.1 - 135.0).abs() < 0.001);
    }

    #[test]
    fn thumbnail_display_native_scale_and_space_limits() {
        let mut settings =
            ThumbnailDisplaySettings { mode: ThumbnailDisplayMode::Native, scale_percent: 150, ..Default::default() };
        assert_eq!(settings.fitted_dimensions((320, 180), (1000.0, 1000.0)), Some((480.0, 270.0)));
        assert_eq!(settings.fitted_dimensions((320, 180), (160.0, 100.0)), Some((160.0, 90.0)));
        assert_eq!(settings.fitted_dimensions((320, 180), (500.0, 45.0)), Some((80.0, 45.0)));
        settings.scale_percent = 0;
        assert_eq!(settings.scale_percent(), 50);
        settings.scale_percent = u32::MAX;
        assert_eq!(settings.scale_percent(), 200);
        assert_eq!(settings.fitted_dimensions((0, 180), (1000.0, 1000.0)), None);
        assert_eq!(settings.fitted_dimensions((320, 180), (0.0, 100.0)), None);
        assert_eq!(settings.fitted_dimensions((320, 180), (100.0, f32::NAN)), None);
        settings.mode = ThumbnailDisplayMode::Fixed;
        assert_eq!(settings.fitted_dimensions((240, 135), (1000.0, 1000.0)), Some((480.0, 270.0)));
    }

    #[test]
    fn thumbnail_decoded_ram_preferences_roundtrip() {
        let mut settings: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings.thumbnail_decoded_ram_bytes(), 256 * 1024 * 1024);
        settings.thumbnail_decoded_ram_mb = 2048;
        let restored: Settings = serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(restored.thumbnail_decoded_ram_bytes(), 2 * 1024 * 1024 * 1024);
        settings.thumbnail_decoded_ram_mb = 0;
        assert_eq!(settings.thumbnail_decoded_ram_bytes(), 64 * 1024 * 1024);
        settings.thumbnail_decoded_ram_mb = u32::MAX;
        assert_eq!(settings.thumbnail_decoded_ram_bytes(), 8 * 1024 * 1024 * 1024);
    }

    #[test]
    fn playlist_entry_playback_preferences_roundtrip() {
        let mut settings: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings.playlist_entry_playback, PlaylistEntryPlayback::Paused);
        assert_eq!(settings.startup_playlist_playback, PlaylistEntryPlayback::Paused);
        assert_eq!(PlaylistEntryPlayback::None.paused(), None);
        assert_eq!(PlaylistEntryPlayback::Paused.paused(), Some(true));
        assert_eq!(PlaylistEntryPlayback::Playing.paused(), Some(false));
        settings.playlist_entry_playback = PlaylistEntryPlayback::None;
        settings.startup_playlist_playback = PlaylistEntryPlayback::Playing;
        let restored: Settings = serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(restored.playlist_entry_playback, PlaylistEntryPlayback::None);
        assert_eq!(restored.startup_playlist_playback, PlaylistEntryPlayback::Playing);
    }

    #[test]
    fn collection_panel_preferences_roundtrip() {
        let mut settings: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings.collection_panel_width, 280.);
        assert!(!settings.collection_panel_replace);
        assert!(!settings.collection_close_on_activate);
        assert!(!settings.collection_activate_on_single_click);
        assert_eq!(settings.collection_panel_thumbnails, PlaylistThumbnails::StaticInline);
        settings.collection_panel_thumbnails = PlaylistThumbnails::None;
        assert!(!settings.collection_order_locked);
        assert_eq!(settings.collection_playlist_sort, CollectionPlaylistSort::Manual);
        settings.collection_order_locked = true;
        settings.collection_playlist_sort = CollectionPlaylistSort::Duration;
        settings.collection_sort_descending = true;
        settings.collection_panel_width = 350.;
        settings.collection_panel_replace = true;
        settings.collection_close_on_activate = true;
        settings.collection_activate_on_single_click = true;
        let restored: Settings = serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(restored.collection_panel_width, 350.);
        assert!(restored.collection_panel_replace);
        assert!(restored.collection_close_on_activate);
        assert!(restored.collection_activate_on_single_click);
        assert_eq!(restored.collection_panel_thumbnails, PlaylistThumbnails::None);
        assert!(restored.collection_order_locked);
        assert_eq!(restored.collection_playlist_sort, CollectionPlaylistSort::Duration);
        assert!(restored.collection_sort_descending);
    }

    #[test]
    fn playlist_preview_preferences_roundtrip() {
        let mut settings = Settings::default();
        assert_eq!(settings.playlist_thumbnails, PlaylistThumbnails::InlineSide);
        assert!(!settings.playlist_order_locked);
        assert!(settings.playlist_compact_prefer_title);
        assert_eq!(settings.playlist_inline_labels, PlaylistLabels::Both);
        assert!(PlaylistThumbnails::InlineSide.inline() && PlaylistThumbnails::InlineSide.side());
        assert!(PlaylistThumbnails::Inline.inline() && !PlaylistThumbnails::Inline.side());
        assert!(PlaylistThumbnails::StaticInline.inline() && !PlaylistThumbnails::StaticInline.scrubbing());
        assert!(PlaylistThumbnails::Hover.side() && !PlaylistThumbnails::Hover.inline());
        settings.playlist_width = 425.;
        assert_eq!(settings.playlist_item_sort, PlaylistItemSort::Manual);
        assert!(!settings.playlist_sort_descending);
        settings.playlist_order_locked = true;
        settings.playlist_item_sort = PlaylistItemSort::Duration;
        settings.playlist_sort_descending = true;
        settings.playlist_compact_prefer_title = false;
        settings.playlist_inline_labels = PlaylistLabels::FileName;
        settings.playlist_thumbnail_times.insert("0:example.mp4".into(), 25.);
        let restored: Settings = serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(restored.playlist_width, 425.);
        assert!(restored.playlist_order_locked);
        assert_eq!(restored.playlist_item_sort, PlaylistItemSort::Duration);
        assert!(restored.playlist_sort_descending);
        assert!(!restored.playlist_compact_prefer_title);
        assert_eq!(restored.playlist_inline_labels, PlaylistLabels::FileName);
        assert_eq!(restored.playlist_thumbnail_times.get("0:example.mp4"), Some(&25.));
        assert_eq!(restored.playlist_thumbnails, PlaylistThumbnails::InlineSide);
    }

    #[test]
    fn playlist_visibility_modes_preserve_legacy_preferences_and_are_independent() {
        let mut s: Settings = serde_json::from_str(
            r#"{"show_playlist":true,"hide_playlist_in_fullscreen":true,"playlist_autohide":false}"#,
        )
        .unwrap();
        assert!(s.show_playlist);
        assert!(!s.fullscreen_playlist_initially_visible());
        s.set_playlist_visibility(true, true);
        s.set_playlist_autohide_for(true, true);
        assert!(!s.playlist_autohide_for(false));
        assert!(s.playlist_autohide_for(true));
        s.set_playlist_visibility(false, false);
        assert!(s.fullscreen_playlist_initially_visible());
        let restored: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert!(!restored.show_playlist);
        assert!(restored.fullscreen_playlist_initially_visible());
        assert!(restored.playlist_autohide_for(true));

        let mut legacy: Settings = serde_json::from_str(
            r#"{"show_playlist":true,"hide_playlist_in_fullscreen":false,"playlist_autohide":true}"#,
        )
        .unwrap();
        legacy.set_playlist_visibility(false, false);
        legacy.set_playlist_autohide_for(false, false);
        assert!(legacy.fullscreen_playlist_initially_visible());
        assert!(legacy.playlist_autohide_for(true));
    }

    #[test]
    fn timeline_modes_preserve_legacy_settings_and_are_independent() {
        let mut s: Settings = serde_json::from_str(r#"{"timeline_filmstrip":false,"timeline_hover":true}"#).unwrap();
        assert_eq!(s.timeline_visualization(false), TimelineVisualization::None);
        assert_eq!(s.timeline_visualization(true), TimelineVisualization::None);
        s.set_timeline_visualization(false, TimelineVisualization::BarcodeAverage);
        s.set_timeline_hover(false, false);
        assert_eq!(s.timeline_visualization(true), TimelineVisualization::BarcodeAverage);
        assert!(!s.timeline_hover_enabled(true));
        s.set_timeline_visualization(true, TimelineVisualization::Filmstrip);
        s.set_timeline_hover(true, false);
        let s: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(s.timeline_visualization(false), TimelineVisualization::BarcodeAverage);
        assert_eq!(s.timeline_visualization(true), TimelineVisualization::Filmstrip);
        assert!(!s.timeline_hover_enabled(false));
        assert!(!s.timeline_hover_enabled(true));
    }

    #[test]
    fn fullscreen_visualization_inherits_each_windowed_setting() {
        let mut s = Settings::default();
        s.timeline_opacity = 70;
        s.timeline_filmstrip_height = 40;
        s.set_timeline_hover(false, false);
        s.set_timeline_visualization(false, TimelineVisualization::BarcodeAverage);
        assert_eq!(s.visualization_height(true), 40);
        assert_eq!(s.visualization_opacity(true), 70);
        assert!(!s.timeline_hover_enabled(true));
        assert_eq!(s.timeline_visualization(true), TimelineVisualization::BarcodeAverage);
        s.timeline_fullscreen_height = Some(56);
        s.timeline_fullscreen_opacity = Some(90);
        s.timeline_fullscreen_hover = Some(true);
        s.timeline_fullscreen_visualization = Some(TimelineVisualization::None);
        let mut s: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(s.visualization_height(true), 56);
        assert_eq!(s.visualization_opacity(true), 90);
        assert!(s.timeline_hover_enabled(true));
        assert_eq!(s.timeline_visualization(true), TimelineVisualization::None);
        s.timeline_fullscreen_height = None;
        s.timeline_fullscreen_opacity = None;
        s.timeline_fullscreen_hover = None;
        s.timeline_fullscreen_visualization = None;
        assert_eq!(s.visualization_height(true), 40);
        assert_eq!(s.visualization_opacity(true), 70);
        assert!(!s.timeline_hover_enabled(true));
        assert_eq!(s.timeline_visualization(true), TimelineVisualization::BarcodeAverage);
    }

    #[test]
    fn resume_store_evicts_the_oldest() {
        let mut r = ResumeStore::default();
        for i in 0..=MAX_RESUME {
            r.remember(format!("f{i}"), 100.0, 1000.0);
        }
        // Touch the first one again: it is now the newest.
        r.remember("f0".into(), 200.0, 1000.0);
        r.remember("new".into(), 100.0, 1000.0);
        assert!(r.positions.len() <= MAX_RESUME);
        assert_eq!(r.get("f0"), Some(200.0));
        assert_eq!(r.get("new"), Some(100.0));
        assert_eq!(r.get("f1"), None);
        assert_eq!(r.positions.len(), r.order.len());
    }

    #[test]
    fn bar_controls_load_leniently() {
        // Older files have no list: today's full bar.
        let s: Settings = serde_json::from_str("{\"muted\":true}").unwrap();
        assert_eq!(s.bar_controls, BarControl::ALL.to_vec());
        assert!(s.muted);
        // Unknown entries (from a newer version) and repeats are skipped
        // rather than resetting every setting.
        let s: Settings =
            serde_json::from_str(r#"{"bar_controls":["Volume","Teleport","Stop","Volume"],"muted":true}"#).unwrap();
        assert_eq!(s.bar_controls, vec![BarControl::Volume, BarControl::Stop]);
        assert!(s.muted);
        let round: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(round.bar_controls, s.bar_controls);
    }

    #[test]
    fn old_nearest_scaling_also_upscales() {
        let load = |j: &str| Settings::from_value(serde_json::from_str(j).unwrap()).unwrap();
        assert_eq!(load(r#"{"scale_quality":"Nearest"}"#).upscaler, Upscaler::Nearest);
        assert_eq!(load(r#"{"scale_quality":"Good"}"#).upscaler, Upscaler::Bilinear);
        assert_eq!(load(r#"{"scale_quality":"Nearest","upscaler":"Bilinear"}"#).upscaler, Upscaler::Bilinear);
        assert_eq!(load(r#"{"upscaler":"Anime4K"}"#).upscaler, Upscaler::Anime4K);
    }

    #[test]
    fn old_automatic_hwdec_becomes_always() {
        let load = |j: &str| Settings::from_value(serde_json::from_str(j).unwrap()).unwrap();
        assert_eq!(Settings::default().hwdec, HwDecode::Always);
        assert_eq!(load(r#"{"hwdec":"Auto"}"#).hwdec, HwDecode::Always);
        assert_eq!(load(r#"{"hwdec":"Off"}"#).hwdec, HwDecode::Off);
        // Chosen after the change: kept.
        assert_eq!(load(r#"{"hwdec":"Auto","config_version":1}"#).hwdec, HwDecode::Auto);
    }
}

#[cfg(test)]
#[test]
fn timeline_visualization_generators_are_independent() {
    use TimelineVisualization::*;
    assert_eq!(FilmstripWaveform.available(false, true), Waveform);
    assert_eq!(FilmstripWaveform.available(true, false), Filmstrip);
    assert_eq!(FilmstripWaveform.available(false, false), None);
    assert_eq!(Luma.available(false, true), None);
    assert_eq!(Waveform.available(false, true), Waveform);
}

#[cfg(test)]
#[test]
fn global_state_lock_is_exclusive_and_released_on_drop() {
    let root = std::env::temp_dir().join(format!("mavplayer-global-state-{}", uuid::Uuid::new_v4()));
    let lock = global_write_lock(&root).unwrap();
    assert!(global_write_lock(&root).is_err());
    drop(lock);
    let lock = global_write_lock(&root).unwrap();
    drop(lock);
    std::fs::remove_dir_all(root).unwrap();
}
