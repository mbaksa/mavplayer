//! Import-only preferences, independent of playback and thumbnail quality.
use super::{CollectionId, CollectionPaths, storage::write_atomic};
use crate::settings::{BarcodeImportRules, ImportRules};
use serde::{Deserialize, Serialize};
use std::{fs, io};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ImportOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub representative_thumbnail: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filmstrip: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waveform_audio: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waveform_video: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate_video: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate_audio: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub average_color: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compressed_frames: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dominant_colors: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub average_brightness: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brightness_range: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saturation: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visual_complexity: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_difference: Option<bool>,
}

impl ImportOverrides {
    pub fn is_inherited(&self) -> bool {
        *self == Self::default()
    }

    pub fn resolve(self, parent: ImportRules) -> ImportRules {
        ImportRules {
            representative_thumbnail: self.representative_thumbnail.unwrap_or(parent.representative_thumbnail),
            filmstrip: self.filmstrip.unwrap_or(parent.filmstrip),
            waveform_audio: self.waveform_audio.unwrap_or(parent.waveform_audio),
            waveform_video: self.waveform_video.unwrap_or(parent.waveform_video),
            bitrate_video: self.bitrate_video.unwrap_or(parent.bitrate_video),
            bitrate_audio: self.bitrate_audio.unwrap_or(parent.bitrate_audio),
            barcodes: BarcodeImportRules {
                average_color: self.average_color.unwrap_or(parent.barcodes.average_color),
                compressed_frames: self.compressed_frames.unwrap_or(parent.barcodes.compressed_frames),
                dominant_colors: self.dominant_colors.unwrap_or(parent.barcodes.dominant_colors),
                average_brightness: self.average_brightness.unwrap_or(parent.barcodes.average_brightness),
                brightness_range: self.brightness_range.unwrap_or(parent.barcodes.brightness_range),
                saturation: self.saturation.unwrap_or(parent.barcodes.saturation),
                visual_complexity: self.visual_complexity.unwrap_or(parent.barcodes.visual_complexity),
                frame_difference: self.frame_difference.unwrap_or(parent.barcodes.frame_difference),
            },
        }
    }
}

pub(crate) fn load(paths: &CollectionPaths, collection: CollectionId) -> io::Result<ImportOverrides> {
    match fs::read(paths.collection_dir(collection).join("import-rules.json")) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(ImportOverrides::default()),
        Err(err) => Err(err),
    }
}

pub(crate) fn save(paths: &CollectionPaths, collection: CollectionId, overrides: ImportOverrides) -> io::Result<()> {
    write_atomic(&paths.collection_dir(collection).join("import-rules.json"), &serde_json::to_vec_pretty(&overrides)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_rules_overrides_inherit_independently() {
        let global = ImportRules {
            representative_thumbnail: true,
            filmstrip: false,
            waveform_audio: true,
            waveform_video: false,
            bitrate_video: false,
            bitrate_audio: false,
            barcodes: BarcodeImportRules::default(),
        };
        let collection = ImportOverrides {
            filmstrip: Some(true),
            average_color: Some(true),
            bitrate_video: Some(true),
            bitrate_audio: Some(true),
            ..Default::default()
        };
        let playlist = ImportOverrides {
            filmstrip: Some(false),
            frame_difference: Some(true),
            bitrate_audio: Some(false),
            ..Default::default()
        };
        let effective = playlist.resolve(collection.resolve(global));
        assert!(!effective.filmstrip);
        assert!(effective.representative_thumbnail);
        assert!(effective.bitrate_video);
        assert!(!effective.bitrate_audio);
        assert_eq!(effective.bitrate_streams(Some(0), Some(1)).collect::<Vec<_>>(), vec![0]);
        let audio_and_waveform = collection.resolve(global);
        assert_eq!(audio_and_waveform.bitrate_streams(Some(0), Some(1)).collect::<Vec<_>>(), vec![0, 1]);
        assert_eq!(audio_and_waveform.bitrate_streams(None, Some(0)).count(), 0);
        assert!(effective.barcodes.average_color);
        assert!(effective.barcodes.frame_difference);
        assert!(!effective.barcodes.saturation);
        assert_eq!(serde_json::from_str::<ImportOverrides>("{}").unwrap().resolve(global), global);
        assert_eq!(
            serde_json::from_str::<ImportOverrides>(&serde_json::to_string(&playlist).unwrap()).unwrap(),
            playlist
        );
    }
}
