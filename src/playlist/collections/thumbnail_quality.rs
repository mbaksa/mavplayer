//! Collection thumbnail preferences are independent of membership transactions.
use super::{CollectionId, CollectionPaths, storage::write_atomic};
use crate::engine::thumbnails::{ThumbnailFrequency, ThumbnailPolicy, ThumbnailResolution};
use serde::{Deserialize, Serialize};
use std::{fs, io, path::PathBuf};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ThumbnailOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frequency: Option<ThumbnailFrequency>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<ThumbnailResolution>,
}

impl ThumbnailOverrides {
    pub fn is_inherited(&self) -> bool {
        self.frequency.is_none() && self.resolution.is_none()
    }

    #[allow(dead_code)] // Used by the collection and playlist policy integration.
    pub fn resolve(self, parent: ThumbnailPolicy) -> ThumbnailPolicy {
        ThumbnailPolicy {
            frequency: self.frequency.unwrap_or(parent.frequency),
            resolution: self.resolution.unwrap_or(parent.resolution),
            ..parent
        }
    }
}

fn path(paths: &CollectionPaths, collection: CollectionId) -> PathBuf {
    paths.collection_dir(collection).join("thumbnail-quality.json")
}

pub(crate) fn load(paths: &CollectionPaths, collection: CollectionId) -> io::Result<ThumbnailOverrides> {
    match fs::read(path(paths, collection)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(ThumbnailOverrides::default()),
        Err(err) => Err(err),
    }
}

pub(crate) fn save(paths: &CollectionPaths, collection: CollectionId, overrides: ThumbnailOverrides) -> io::Result<()> {
    write_atomic(&path(paths, collection), &serde_json::to_vec_pretty(&overrides)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collection_thumbnail_quality_inherits_each_axis() {
        let global = ThumbnailPolicy {
            frequency: ThumbnailFrequency::High,
            resolution: ThumbnailResolution::Low,
            ..ThumbnailPolicy::default()
        };
        let collection = ThumbnailOverrides { frequency: Some(ThumbnailFrequency::Ultra), resolution: None };
        let playlist = ThumbnailOverrides { frequency: None, resolution: Some(ThumbnailResolution::VeryHigh) };
        let effective = playlist.resolve(collection.resolve(global));
        assert_eq!(effective.frequency, ThumbnailFrequency::Ultra);
        assert_eq!(effective.resolution, ThumbnailResolution::VeryHigh);
        assert_eq!(ThumbnailOverrides::default().resolve(global), global);
        assert_eq!(collection.resolve(global).resolution, global.resolution);
        assert_eq!(serde_json::from_str::<ThumbnailOverrides>("{}").unwrap(), ThumbnailOverrides::default());
        assert_eq!(
            serde_json::from_str::<ThumbnailOverrides>(&serde_json::to_string(&collection).unwrap()).unwrap(),
            collection
        );
    }
}
