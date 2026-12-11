//! The GPUI user interface.

use crate::app_name::APP_DISPLAY_NAME;
use std::fmt::Display;

pub mod actions;
mod activity;
mod background_priority;
mod background_tasks;
pub mod bar;
mod barcode;
mod bitrate_generation;
mod bitrate_panel;
mod bitrate_timeline;
mod cache_badges;
mod collection_browse;
mod collection_panel;
pub mod dialogs;
mod display_idle;
pub mod keymap;
pub mod media_keys;
pub mod menu;
pub mod menus;
pub mod picture;
pub mod player;
mod playlist_bitrate;
mod playlist_settings;
mod playlist_thumbnails;
pub mod render;
mod search_combo;
pub mod shell;
pub mod text_input;
pub mod theme;
mod thumbnails;
mod timeline_settings;
mod trash_previews;
pub mod tray;
mod waveform;
mod web_remote;
pub mod widgets;

fn about_title() -> String {
    format!("About {APP_DISPLAY_NAME}")
}

fn media_window_title(title: impl Display) -> String {
    format!("{title} - {APP_DISPLAY_NAME}")
}
