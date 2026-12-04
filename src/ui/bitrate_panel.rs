use super::{actions, player::PlayerView, widgets::format_time};
use crate::commands::{CommandContext, ScanBitrate, dispatch};
use crate::engine::{MediaSource, Status, TrackId, TrackKind, packet_analysis::cache::CachedReport};
use gpui::{AnyElement, Bounds, Context, MouseButton, Pixels, canvas, div, fill, point, prelude::*, px, size};
use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const COLUMNS: usize = 512;

pub(super) type PlaybackBin = (f64, f64, f64);

pub(super) fn rate_at(bins: &[PlaybackBin], time: f64) -> Option<f64> {
    let &(first, _, _) = bins.first()?;
    if !time.is_finite() || time < first {
        return None;
    }
    let &(start, _, rate) = bins.get(bins.partition_point(|&(_, end, _)| end <= time))?;
    Some(if start <= time { rate } else { 0.0 })
}

pub(super) fn format_bitrate(rate: Option<f64>) -> String {
    match rate {
        Some(rate) if rate < 1_000_000.0 => format!("{:.1} kb/s", rate / 1_000.0),
        Some(rate) => format!("{:.2} Mb/s", rate / 1_000_000.0),
        None => "—".into(),
    }
}

pub(super) fn plot_columns(bins: impl Iterator<Item = PlaybackBin>, start: f64, span: f64) -> Arc<[f64]> {
    let end = start + span;
    let mut columns = vec![0.0_f64; COLUMNS];
    let fraction = |time: f64| ((time - start) / span).clamp(0.0, 1.0) * COLUMNS as f64;
    for (bin_start, bin_end, rate) in bins {
        if bin_end <= start || bin_start >= end {
            continue;
        }
        let first = fraction(bin_start).floor() as usize;
        let last = (fraction(bin_end).ceil() as usize).min(COLUMNS);
        for value in &mut columns[first..last] {
            *value = value.max(rate);
        }
    }
    columns.into()
}

pub(super) struct BitratePanel {
    path: PathBuf,
    duration: f64,
    streams: Vec<(usize, String)>,
    selected: usize,
    cursor: f64,
    view_start: f64,
    view_span: f64,
    report: Option<CachedReport>,
    overview: Arc<[f64]>,
    pending: Option<Arc<AtomicBool>>,
    deferred: bool,
    error: Option<String>,
}

impl Drop for BitratePanel {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl BitratePanel {
    fn cancel(&mut self) {
        if let Some(stop) = self.pending.take() {
            stop.store(true, Ordering::Relaxed);
        }
    }

    fn rebuild_overview(&mut self) {
        let Some(report) = &self.report else { return };
        self.overview = plot_columns(report.report.playback_bins(), self.view_start, self.view_span);
    }

    fn center_on_cursor(&mut self) {
        self.view_start = (self.cursor - self.view_span / 2.0).clamp(0.0, self.duration - self.view_span);
        self.rebuild_overview();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitrate_plot_preserves_peaks_without_bridging_empty_columns() {
        let bins = [(9.0, 10.5, 20.0), (10.5, 11.0, 50.0), (14.0, 15.0, 30.0), (522.0, 523.0, 100.0)];
        let columns = plot_columns(bins.into_iter(), 10.0, 512.0);
        assert_eq!(&columns[..6], &[50.0, 0.0, 0.0, 0.0, 30.0, 0.0]);
        assert_eq!(columns.last(), Some(&0.0));
    }
}

impl PlayerView {
    pub(super) fn open_bitrate_panel(&mut self, cx: &mut Context<Self>) {
        self.bitrate_panel = self.player.with_state(|state| {
            let (Some(MediaSource::File(path)), Some(info)) = (&state.source, &state.media) else { return None };
            if !info.seekable || info.is_live || !info.duration.is_finite() || info.duration <= 0.0 {
                return None;
            }
            let streams: Vec<_> = info
                .tracks
                .iter()
                .filter_map(|track| {
                    let TrackId::Stream(index) = track.id else { return None };
                    let kind = match track.kind {
                        TrackKind::Video if !track.is_cover_art => "Video",
                        TrackKind::Audio => "Audio",
                        _ => return None,
                    };
                    Some((index, format!("{kind} #{index} · {}", track.label(index + 1))))
                })
                .collect();
            if streams.is_empty() {
                return None;
            }
            let selected = match state.selected.video.or(state.selected.audio) {
                Some(TrackId::Stream(index)) => streams.iter().position(|(id, _)| *id == index).unwrap_or(0),
                _ => 0,
            };
            Some(BitratePanel {
                path: path.clone(),
                duration: info.duration,
                streams,
                selected,
                cursor: 0.0,
                view_start: 0.0,
                view_span: info.duration,
                report: None,
                overview: Arc::default(),
                pending: None,
                deferred: false,
                error: None,
            })
        });
        if let Some(panel) = &mut self.bitrate_panel {
            let position = self.player.position();
            if position.is_finite() {
                panel.cursor = position.clamp(0.0, panel.duration);
            }
        }
        self.scan_bitrate_panel(cx);
        cx.notify();
    }

    fn bitrate_source_current(&self) -> bool {
        self.bitrate_panel.as_ref().is_some_and(|panel| {
            self.player.with_state(|state| {
                matches!(&state.source, Some(MediaSource::File(path)) if path == &panel.path)
                    && state.status != Status::Loading
                    && state.media.as_ref().is_some_and(|info| info.seekable && !info.is_live)
            })
        })
    }

    fn scan_bitrate_panel(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.bitrate_panel else { return };
        panel.report = None;
        panel.error = None;
        if let Some(pending) = &panel.pending {
            // Wait for this read to return before launching the latest selection.
            pending.store(true, Ordering::Relaxed);
            cx.notify();
            return;
        }
        let path = panel.path.clone();
        let stream_index = panel.streams[panel.selected].0;
        let cache_directory = self.settings.thumbnail_cache_dir();
        if self.bitrate_generation.is_running_for(&path, stream_index, &cache_directory) {
            panel.deferred = true;
            self.cancel_automatic_bitrate();
            cx.notify();
            return;
        }
        panel.deferred = false;
        let stop = Arc::new(AtomicBool::new(false));
        panel.pending = Some(stop.clone());
        let config = crate::settings::config_dir();
        let worker_stop = stop.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if let Err(error) = std::thread::Builder::new().name("bitrate-analysis".into()).spawn(move || {
            super::background_priority::lower();
            let result = dispatch(
                &CommandContext { config: &config },
                ScanBitrate {
                    path: &path,
                    stream_index,
                    width_ms: crate::engine::packet_analysis::DEFAULT_BIN_MS,
                    cache_directory: &cache_directory,
                    force: false,
                    checkpoint: &|| !worker_stop.load(Ordering::Relaxed),
                },
            );
            let _ = tx.send(result);
        }) {
            panel.pending = None;
            panel.error = Some(error.to_string());
            cx.notify();
            return;
        }
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err(anyhow::anyhow!("Bitrate worker disconnected")));
            let _ = this.update(cx, |view, cx| {
                let Some(panel) = &mut view.bitrate_panel else { return };
                if !panel.pending.as_ref().is_some_and(|pending| Arc::ptr_eq(pending, &stop)) {
                    return;
                }
                panel.pending = None;
                if stop.load(Ordering::Relaxed) {
                    if view.bitrate_source_current() {
                        view.scan_bitrate_panel(cx);
                    }
                    return;
                }
                match result {
                    Ok(report) => {
                        view.thumbnails.bitrate.cache_updated(&panel.path, panel.streams[panel.selected].0);
                        view.playlist_bitrate.cache_updated(&panel.path, panel.streams[panel.selected].0);
                        view.thumbnails.refresh_cache_stats();
                        panel.report = Some(report);
                        panel.rebuild_overview();
                    }
                    Err(error) => panel.error = Some(format!("{error:#}")),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn resume_deferred_bitrate_panel(&mut self, cx: &mut Context<Self>) {
        if self.bitrate_panel.as_ref().is_some_and(|panel| {
            panel.deferred
                && !self.bitrate_generation.is_running_for(
                    &panel.path,
                    panel.streams[panel.selected].0,
                    &self.settings.thumbnail_cache_dir(),
                )
        }) && self.bitrate_source_current()
        {
            self.scan_bitrate_panel(cx);
        }
    }

    pub(super) fn bitrate_change_stream(&mut self, delta: isize, cx: &mut Context<Self>) {
        if !self.bitrate_source_current() {
            return;
        }
        let Some(panel) = &mut self.bitrate_panel else { return };
        let selected = (panel.selected as isize + delta).rem_euclid(panel.streams.len() as isize) as usize;
        if panel.selected != selected {
            panel.selected = selected;
            self.scan_bitrate_panel(cx);
        }
    }

    pub(super) fn bitrate_refresh(&mut self, cx: &mut Context<Self>) {
        if self.bitrate_source_current() {
            self.scan_bitrate_panel(cx);
        } else {
            self.open_bitrate_panel(cx);
        }
    }

    pub(super) fn bitrate_move_cursor(&mut self, seconds: f64, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.bitrate_panel else { return };
        panel.cursor = (panel.cursor + seconds).clamp(0.0, panel.duration);
        if panel.cursor < panel.view_start || panel.cursor > panel.view_start + panel.view_span {
            panel.center_on_cursor();
        }
        cx.notify();
    }

    pub(super) fn bitrate_zoom(&mut self, factor: f64, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.bitrate_panel else { return };
        panel.view_span = (panel.view_span * factor).clamp(panel.duration.min(4.0), panel.duration);
        panel.center_on_cursor();
        cx.notify();
    }

    pub(super) fn bitrate_seek(&mut self, cx: &mut Context<Self>) {
        if !self.bitrate_source_current() {
            return;
        }
        if let Some(panel) = &self.bitrate_panel {
            self.seek_fraction(panel.cursor / panel.duration, cx);
        }
    }

    pub(super) fn bitrate_panel_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut body = div().p_4().flex().flex_col().gap_3();
        let Some(panel) = &self.bitrate_panel else {
            return body.child("Open a seekable local media file to analyze bitrate.").into_any_element();
        };
        if !self.bitrate_source_current() {
            return body.child("The playing source changed. Press R to analyze the current file.").into_any_element();
        }
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(self.text_button(
                    "bitrate-prev-stream",
                    "Previous stream",
                    false,
                    |_, _, w, cx| w.dispatch_action(Box::new(actions::BitratePreviousStream), cx),
                    cx,
                ))
                .child(panel.streams[panel.selected].1.clone())
                .child(self.text_button(
                    "bitrate-next-stream",
                    "Next stream",
                    false,
                    |_, _, w, cx| w.dispatch_action(Box::new(actions::BitrateNextStream), cx),
                    cx,
                )),
        );
        let Some(report) = &panel.report else {
            return body
                .child(
                    panel.error.as_ref().map_or_else(
                        || "Scanning media packets…".into(),
                        |error| format!("{error} · Press R to retry."),
                    ),
                )
                .into_any_element();
        };
        let Some(stats) = &report.statistics else {
            return body.child("This stream has no timestamped packets to plot.").into_any_element();
        };
        let theme = self.theme;
        let geometry = Rc::new(Cell::new(Bounds::<Pixels>::default()));
        let measured = geometry.clone();
        let overview = panel.overview.clone();
        let start = panel.view_start;
        let span = panel.view_span;
        let cursor = (panel.cursor - start) / span;
        let playhead = (self.player.position() - start) / span;
        let peak = stats.max_bits_per_second.max(1.0);
        let graph = div()
            .id("bitrate-graph")
            .h(px(174.))
            .bg(theme.track)
            .child(
                canvas(
                    move |bounds, _, _| measured.set(bounds),
                    move |bounds, _, window, _| {
                        let width = f32::from(bounds.size.width);
                        let height = f32::from(bounds.size.height);
                        let mut rect = |x: f32, y: f32, w: f32, h: f32, color| {
                            window.paint_quad(fill(
                                Bounds::new(point(bounds.left() + px(x), bounds.top() + px(y)), size(px(w), px(h))),
                                color,
                            ));
                        };
                        let column_width = width / COLUMNS as f32;
                        for (i, &rate) in overview.iter().enumerate().filter(|(_, rate)| **rate > 0.0) {
                            let h = (rate / peak).clamp(0.0, 1.0) as f32 * height;
                            rect(i as f32 * column_width, height - h, column_width, h, theme.accent_end);
                        }
                        for (position, color) in [(playhead, theme.accent), (cursor, theme.text)] {
                            if (0.0..=1.0).contains(&position) {
                                rect((position as f32 * width).min((width - 1.0).max(0.0)), 0.0, 1.0, height, color);
                            }
                        }
                    },
                )
                .size_full(),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |view, event: &gpui::MouseDownEvent, _, cx| {
                    let bounds = geometry.get();
                    let width = f32::from(bounds.size.width);
                    if width > 0.0
                        && let Some(panel) = &mut view.bitrate_panel
                    {
                        let fraction = (f32::from(event.position.x - bounds.left()) / width).clamp(0.0, 1.0);
                        panel.cursor = start + f64::from(fraction) * span;
                        view.bitrate_seek(cx);
                    }
                    cx.stop_propagation();
                }),
            );
        body.child(format!("{} × 1 s intervals · {} empty", stats.interval_count, stats.empty_interval_count))
            .child(format!(
                "Min {:.2} · Median {:.2} · Mean {:.2} · P95 {:.2} · Peak {:.2} Mb/s",
                stats.min_bits_per_second / 1e6,
                stats.median_bits_per_second / 1e6,
                stats.mean_bits_per_second / 1e6,
                stats.p95_bits_per_second / 1e6,
                stats.max_bits_per_second / 1e6
            ))
            .child(graph)
            .child(
                div()
                    .flex()
                    .justify_between()
                    .child(format_time(start))
                    .child(format!(
                        "Cursor {} · Playhead {}",
                        format_time(panel.cursor),
                        format_time(self.player.position())
                    ))
                    .child(format_time(start + span)),
            )
            .child("↑/↓ Stream · ←/→ Cursor · Enter Seek · +/− Zoom · R Refresh")
            .into_any_element()
    }
}
