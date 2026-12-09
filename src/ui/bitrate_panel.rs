use super::{
    menu::MenuItem,
    player::PlayerView,
    widgets::{format_size, format_time},
};
use crate::commands::{CommandContext, ExportBitrate, ScanBitrate, ScanBitrateTotal, dispatch};
use crate::engine::{
    MediaSource, Status, TrackId, TrackKind,
    packet_analysis::{
        BitrateRange, BitrateStatistics, BitrateTimeline, DEFAULT_BIN_MS,
        charts::BitrateCharts,
        export::{BitrateExport, ExportFormat},
    },
};
use crate::icons::Icon;
use gpui::{
    AnyElement, Bounds, Context, DispatchPhase, MouseButton, MouseMoveEvent, MouseUpEvent, Pixels, Point, canvas, div,
    fill, point, prelude::*, px, size,
};
use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const COLUMNS: usize = 512;
const LOG_REFERENCE_BPS: f64 = 1000.0;
const ABSOLUTE_CEILINGS: &[u64] = &[
    64_000,
    128_000,
    256_000,
    512_000,
    1_000_000,
    2_000_000,
    5_000_000,
    10_000_000,
    25_000_000,
    50_000_000,
    100_000_000,
    200_000_000,
    500_000_000,
    1_000_000_000,
    2_000_000_000,
];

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

struct StreamChoice {
    index: usize,
    label: String,
    icon: Icon,
    included: bool,
}

struct PanelReport {
    timeline: BitrateTimeline,
    statistics: Option<BitrateStatistics>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChartView {
    Bitrate,
    Histogram,
    Cumulative,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RateScale {
    Absolute,
    Relative,
    Logarithmic,
}

impl RateScale {
    fn label(self) -> &'static str {
        match self {
            Self::Absolute => "Absolute",
            Self::Relative => "Relative",
            Self::Logarithmic => "Logarithmic",
        }
    }
}

#[derive(Clone, Copy)]
struct RateAxis {
    scale: RateScale,
    ceiling: f64,
}

impl RateAxis {
    fn new(scale: RateScale, fixed_ceiling: Option<u64>, peak: f64, p95: f64) -> Self {
        let ceiling = match scale {
            RateScale::Absolute => fixed_ceiling.map_or(peak, |rate| rate as f64),
            RateScale::Relative if p95 > 0.0 => p95,
            RateScale::Relative | RateScale::Logarithmic => peak,
        };
        Self { scale, ceiling }
    }

    fn height(self, rate: f64) -> f64 {
        if self.ceiling <= 0.0 {
            return 0.0;
        }
        let rate = rate.clamp(0.0, self.ceiling);
        match self.scale {
            RateScale::Logarithmic => (rate / LOG_REFERENCE_BPS).ln_1p() / self.log_ceiling(),
            RateScale::Absolute | RateScale::Relative => rate / self.ceiling,
        }
    }

    fn midpoint(self) -> f64 {
        match self.scale {
            RateScale::Logarithmic => (self.log_ceiling() * 0.5).exp_m1() * LOG_REFERENCE_BPS,
            RateScale::Absolute | RateScale::Relative => self.ceiling * 0.5,
        }
    }

    fn log_ceiling(self) -> f64 {
        (self.ceiling / LOG_REFERENCE_BPS).ln_1p()
    }

    fn legend(self, p95: f64, peak: f64) -> String {
        if self.ceiling == 0.0 {
            return "All intervals at 0 kb/s".into();
        }
        let ceiling = format_bitrate(Some(self.ceiling));
        let mut legend = if self.scale == RateScale::Relative {
            let reference = if p95 > 0.0 { "P95" } else { "peak" };
            format!("0% · 50% · 100% · 100% = {reference} ({ceiling})")
        } else {
            format!("0 · {} · {ceiling}", format_bitrate(Some(self.midpoint())))
        };
        if peak > self.ceiling {
            legend.push_str(" · Above ceiling marked");
        }
        legend
    }
}

struct GraphGesture {
    down: Point<Pixels>,
    bounds: Bounds<Pixels>,
    start: f64,
    span: f64,
    dragging: bool,
}

impl GraphGesture {
    fn time_at(&self, x: Pixels) -> f64 {
        let fraction = ((x - self.bounds.left()) / self.bounds.size.width).clamp(0.0, 1.0);
        self.start + f64::from(fraction) * self.span
    }

    fn drag_marks(&mut self, position: Point<Pixels>) -> Option<[Option<f64>; 2]> {
        let dx = f32::from(position.x - self.down.x).abs();
        let dy = f32::from(position.y - self.down.y).abs();
        self.dragging |= dx.max(dy) >= 3.0;
        self.dragging.then(|| [Some(self.time_at(self.down.x)), Some(self.time_at(position.x))])
    }
}

pub(super) struct BitratePanel {
    path: PathBuf,
    duration: f64,
    streams: Vec<StreamChoice>,
    selected: usize,
    combined: bool,
    cursor: f64,
    view_start: f64,
    view_span: f64,
    range_marks: [Option<f64>; 2],
    range: Option<BitrateRange>,
    graph_gesture: Option<GraphGesture>,
    report: Option<Arc<PanelReport>>,
    chart_view: ChartView,
    rate_scale: RateScale,
    absolute_ceiling: Option<u64>,
    charts: Option<Arc<BitrateCharts>>,
    overview: Arc<[f64]>,
    pending: Option<Arc<AtomicBool>>,
    deferred: bool,
    refresh_combined: bool,
    error: Option<String>,
}

impl Drop for BitratePanel {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl BitratePanel {
    fn included_streams(&self) -> impl Iterator<Item = usize> + '_ {
        self.streams.iter().filter(|stream| stream.included).map(|stream| stream.index)
    }

    fn has_exportable_range(&self) -> bool {
        self.range.is_some() || self.range_marks.iter().any(Option::is_none)
    }

    fn cancel(&mut self) {
        if let Some(stop) = self.pending.take() {
            stop.store(true, Ordering::Relaxed);
        }
    }

    fn rebuild_overview(&mut self) {
        let Some(report) = &self.report else { return };
        self.overview = match self.chart_view {
            ChartView::Bitrate => plot_columns(report.timeline.playback_bins(), self.view_start, self.view_span),
            ChartView::Cumulative => self.charts.as_ref().map_or_else(Arc::default, |charts| {
                (1..=COLUMNS)
                    .map(|column| {
                        let time = self.view_start + self.view_span * column as f64 / COLUMNS as f64;
                        charts.cumulative_at(time) as f64
                    })
                    .collect()
            }),
            ChartView::Histogram => Arc::default(),
        };
    }

    fn rebuild_range(&mut self) {
        self.range = match (&self.report, self.range_marks) {
            (Some(report), [Some(start), Some(end)]) => report.timeline.range(start, end),
            _ => None,
        };
        self.charts = self
            .report
            .as_ref()
            .filter(|_| self.chart_view != ChartView::Bitrate)
            .and_then(|report| report.timeline.charts(self.range.as_ref()))
            .map(Arc::new);
        self.rebuild_overview();
    }

    fn center_on_cursor(&mut self) {
        self.view_start = (self.cursor - self.view_span / 2.0).clamp(0.0, self.duration - self.view_span);
        self.rebuild_overview();
    }
}

fn range_time(seconds: f64) -> String {
    let ms = (seconds.abs() * 1000.0).round() as u64;
    let sign = if seconds < 0.0 && ms > 0 { "−" } else { "" };
    let time = format_time((ms / 1000) as f64);
    if ms.is_multiple_of(1000) { format!("{sign}{time}") } else { format!("{sign}{time}.{:03}", ms % 1000) }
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

    #[test]
    fn bitrate_graph_drag_keeps_in_at_the_press_and_tracks_out() {
        let mut gesture = GraphGesture {
            down: point(px(150.), px(40.)),
            bounds: Bounds::new(point(px(100.), px(0.)), size(px(100.), px(80.))),
            start: 20.0,
            span: 40.0,
            dragging: false,
        };
        assert_eq!(gesture.time_at(gesture.down.x), 40.0);
        assert_eq!(gesture.drag_marks(point(px(151.), px(40.))), None);
        assert_eq!(gesture.drag_marks(point(px(175.), px(40.))), Some([Some(40.0), Some(50.0)]));
        assert_eq!(gesture.drag_marks(point(px(125.), px(40.))), Some([Some(40.0), Some(30.0)]));
        assert_eq!(gesture.drag_marks(point(px(220.), px(100.))), Some([Some(40.0), Some(60.0)]));
        assert_eq!(gesture.drag_marks(point(px(90.), px(-20.))), Some([Some(40.0), Some(20.0)]));
        assert_eq!(gesture.drag_marks(gesture.down), Some([Some(40.0), Some(40.0)]));
    }

    #[test]
    fn bitrate_axis_handles_fixed_ceiling_relative_fallback_and_logarithmic_ticks() {
        let a = RateAxis::new(RateScale::Absolute, Some(10_000_000), 20_000_000.0, 5_000_000.0);
        let b = RateAxis::new(RateScale::Absolute, Some(10_000_000), 8_000_000.0, 3_000_000.0);
        assert_eq!(a.height(5_000_000.0), b.height(5_000_000.0));
        assert_eq!(a.height(a.midpoint()), 0.5);
        assert_eq!(a.height(20_000_000.0), 1.0);
        let relative = RateAxis::new(RateScale::Relative, Some(2000), 8000.0, 4000.0);
        assert_eq!(relative.height(2000.0), 0.5);
        let sparse = RateAxis::new(RateScale::Relative, None, 8000.0, 0.0);
        assert_eq!(sparse.ceiling, 8000.0);
        let log = RateAxis::new(RateScale::Logarithmic, None, 1_000_000.0, 500_000.0);
        assert_eq!(log.height(0.0), 0.0);
        assert!((log.height(log.midpoint()) - 0.5).abs() < 1e-12);
        assert_eq!(log.height(log.ceiling), 1.0);
        assert!(log.midpoint() < log.ceiling / 2.0);
        let zero = RateAxis::new(RateScale::Logarithmic, None, 0.0, 0.0);
        assert_eq!(zero.height(0.0), 0.0);
        assert_eq!(zero.midpoint(), 0.0);
    }
}

impl PlayerView {
    pub(super) fn open_bitrate_panel(&mut self, cx: &mut Context<Self>) {
        let (rate_scale, absolute_ceiling) = self
            .bitrate_panel
            .as_ref()
            .map_or((RateScale::Absolute, None), |panel| (panel.rate_scale, panel.absolute_ceiling));
        self.bitrate_panel = self.player.with_state(|state| {
            let (Some(MediaSource::File(path)), Some(info)) = (&state.source, &state.media) else { return None };
            if !info.seekable || info.is_live || !info.duration.is_finite() || info.duration <= 0.0 {
                return None;
            }
            let mut streams: Vec<_> = info
                .tracks
                .iter()
                .filter_map(|track| {
                    let TrackId::Stream(index) = track.id else { return None };
                    let (kind, icon) = match track.kind {
                        TrackKind::Video if !track.is_cover_art => ("Video", Icon::Video),
                        TrackKind::Audio => ("Audio", Icon::Audio),
                        _ => return None,
                    };
                    Some(StreamChoice {
                        index,
                        label: format!("{kind} #{index} · {}", track.label(index + 1)),
                        icon,
                        included: [state.selected.video, state.selected.audio].contains(&Some(track.id)),
                    })
                })
                .collect();
            if streams.is_empty() {
                return None;
            }
            let selected = match state.selected.video.or(state.selected.audio) {
                Some(TrackId::Stream(index)) => streams.iter().position(|stream| stream.index == index).unwrap_or(0),
                _ => 0,
            };
            if !streams.iter().any(|stream| stream.included) {
                streams[selected].included = true;
            }
            Some(BitratePanel {
                path: path.clone(),
                duration: info.duration,
                streams,
                selected,
                combined: false,
                cursor: 0.0,
                view_start: 0.0,
                view_span: info.duration,
                range_marks: [None, None],
                range: None,
                graph_gesture: None,
                report: None,
                chart_view: ChartView::Bitrate,
                rate_scale,
                absolute_ceiling,
                charts: None,
                overview: Arc::default(),
                pending: None,
                deferred: false,
                refresh_combined: false,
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
        panel.range = None;
        panel.charts = None;
        panel.graph_gesture = None;
        panel.error = None;
        if let Some(pending) = &panel.pending {
            // Wait for this read to return before launching the latest selection.
            pending.store(true, Ordering::Relaxed);
            cx.notify();
            return;
        }
        let path = panel.path.clone();
        let stream_index = panel.streams[panel.selected].index;
        let combined = panel.combined.then(|| panel.included_streams().collect::<Vec<_>>());
        panel.deferred = false;
        if combined.as_ref().is_some_and(Vec::is_empty) {
            cx.notify();
            return;
        }
        let cache_directory = self.settings.thumbnail_cache_dir();
        let single_stream = combined.is_none().then_some(stream_index);
        if single_stream.is_some() && self.bitrate_generation.is_running_for(&path, stream_index, &cache_directory) {
            panel.deferred = true;
            self.cancel_automatic_bitrate();
            cx.notify();
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        panel.pending = Some(stop.clone());
        let refresh_combined = std::mem::take(&mut panel.refresh_combined);
        let config = crate::settings::config_dir();
        let worker_stop = stop.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if let Err(error) = std::thread::Builder::new().name("bitrate-analysis".into()).spawn(move || {
            super::background_priority::lower();
            let context = CommandContext { config: &config };
            let checkpoint = || !worker_stop.load(Ordering::Relaxed);
            let result = if let Some(stream_indices) = combined {
                dispatch(
                    &context,
                    ScanBitrateTotal {
                        path: &path,
                        stream_indices: &stream_indices,
                        width_ms: DEFAULT_BIN_MS,
                        cache_directory: (!refresh_combined).then_some(cache_directory.as_path()),
                        checkpoint: &checkpoint,
                    },
                )
                .map(|report| {
                    let (timeline, statistics) = report.into_timeline();
                    PanelReport { timeline, statistics }
                })
            } else {
                dispatch(
                    &context,
                    ScanBitrate {
                        path: &path,
                        stream_index,
                        width_ms: DEFAULT_BIN_MS,
                        cache_directory: &cache_directory,
                        force: false,
                        checkpoint: &checkpoint,
                    },
                )
                .map(|report| PanelReport { timeline: report.report.into_timeline(), statistics: report.statistics })
            };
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
                let source_current = view.bitrate_source_current();
                let Some(panel) = &mut view.bitrate_panel else { return };
                if !panel.pending.as_ref().is_some_and(|pending| Arc::ptr_eq(pending, &stop)) {
                    return;
                }
                panel.pending = None;
                if !source_current {
                    return;
                }
                if stop.load(Ordering::Relaxed) {
                    view.scan_bitrate_panel(cx);
                    return;
                }
                match result {
                    Ok(report) => {
                        if let Some(stream_index) = single_stream {
                            view.thumbnails.bitrate.cache_updated(&panel.path, stream_index);
                            view.playlist_bitrate.cache_updated(&panel.path, stream_index);
                            view.thumbnails.refresh_cache_stats();
                        }
                        panel.report = Some(Arc::new(report));
                        panel.rebuild_range();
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
                    panel.streams[panel.selected].index,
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
            if panel.combined {
                cx.notify();
            } else {
                self.scan_bitrate_panel(cx);
            }
        }
    }

    fn bitrate_stream_menu(&self) -> Vec<MenuItem> {
        let Some(panel) = &self.bitrate_panel else { return Vec::new() };
        panel
            .streams
            .iter()
            .enumerate()
            .map(|(index, stream)| {
                let label = if panel.combined && stream.included {
                    format!("{} · Included", stream.label)
                } else {
                    stream.label.clone()
                };
                MenuItem::action(label, move |view, _, cx| view.bitrate_choose_stream(index, cx)).icon(stream.icon)
            })
            .collect()
    }

    fn bitrate_choose_stream(&mut self, index: usize, cx: &mut Context<Self>) {
        if !self.bitrate_source_current() {
            return;
        }
        let Some(panel) = &mut self.bitrate_panel else { return };
        let Some(stream) = panel.streams.get_mut(index) else { return };
        let changed = panel.selected != index;
        panel.selected = index;
        if panel.combined {
            stream.included = !stream.included;
        }
        if changed || panel.combined {
            self.scan_bitrate_panel(cx);
        }
    }

    fn set_bitrate_combined(&mut self, combined: bool, cx: &mut Context<Self>) {
        if self.bitrate_source_current()
            && let Some(panel) = &mut self.bitrate_panel
            && panel.streams.len() > 1
            && panel.combined != combined
        {
            panel.combined = combined;
            self.scan_bitrate_panel(cx);
        }
    }

    pub(super) fn bitrate_toggle_combined(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = &self.bitrate_panel {
            self.set_bitrate_combined(!panel.combined, cx);
        }
    }

    pub(super) fn bitrate_toggle_included(&mut self, cx: &mut Context<Self>) {
        if self.bitrate_source_current()
            && let Some(panel) = &mut self.bitrate_panel
            && panel.combined
        {
            let stream = &mut panel.streams[panel.selected];
            stream.included = !stream.included;
            self.scan_bitrate_panel(cx);
        }
    }

    pub(super) fn bitrate_refresh(&mut self, cx: &mut Context<Self>) {
        if self.bitrate_source_current() {
            if let Some(panel) = &mut self.bitrate_panel {
                panel.refresh_combined = panel.combined;
            }
            self.scan_bitrate_panel(cx);
        } else {
            self.open_bitrate_panel(cx);
        }
    }

    fn bitrate_set_chart(&mut self, chart_view: ChartView, cx: &mut Context<Self>) {
        if let Some(panel) = &mut self.bitrate_panel
            && panel.chart_view != chart_view
        {
            panel.chart_view = chart_view;
            panel.graph_gesture = None;
            panel.rebuild_range();
            cx.notify();
        }
    }

    pub(super) fn bitrate_cycle_chart(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = &self.bitrate_panel {
            let next = match panel.chart_view {
                ChartView::Bitrate => ChartView::Histogram,
                ChartView::Histogram => ChartView::Cumulative,
                ChartView::Cumulative => ChartView::Bitrate,
            };
            self.bitrate_set_chart(next, cx);
        }
    }

    fn bitrate_scale_menu(&self) -> Vec<MenuItem> {
        let Some(panel) = &self.bitrate_panel else { return Vec::new() };
        let mut items: Vec<_> = [RateScale::Absolute, RateScale::Relative, RateScale::Logarithmic]
            .into_iter()
            .map(|scale| {
                MenuItem::action(scale.label(), move |view, _, cx| {
                    if let Some(panel) = &mut view.bitrate_panel {
                        panel.rate_scale = scale;
                        cx.notify();
                    }
                })
                .selected(panel.rate_scale == scale)
            })
            .collect();
        let ceilings = std::iter::once(None)
            .chain(ABSOLUTE_CEILINGS.iter().copied().map(Some))
            .map(|ceiling| {
                let label =
                    ceiling.map_or_else(|| "Auto (source peak)".into(), |rate| format_bitrate(Some(rate as f64)));
                MenuItem::action(label, move |view, _, cx| {
                    if let Some(panel) = &mut view.bitrate_panel {
                        panel.rate_scale = RateScale::Absolute;
                        panel.absolute_ceiling = ceiling;
                        cx.notify();
                    }
                })
                .selected(panel.absolute_ceiling == ceiling)
            })
            .collect();
        items.push(MenuItem::submenu("Absolute ceiling", ceilings));
        items
    }

    pub(super) fn bitrate_cycle_scale(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = &mut self.bitrate_panel
            && panel.chart_view == ChartView::Bitrate
        {
            panel.rate_scale = match panel.rate_scale {
                RateScale::Absolute => RateScale::Relative,
                RateScale::Relative => RateScale::Logarithmic,
                RateScale::Logarithmic => RateScale::Absolute,
            };
            cx.notify();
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

    fn bitrate_drag_range(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.bitrate_panel else { return };
        let Some(gesture) = &mut panel.graph_gesture else { return };
        if !event.dragging() {
            panel.graph_gesture = None;
            panel.rebuild_range();
            cx.notify();
        } else if let Some(marks) = gesture.drag_marks(event.position) {
            panel.range_marks = marks;
            panel.range = None;
            cx.notify();
            cx.stop_propagation();
        }
    }

    fn bitrate_finish_graph_gesture(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.bitrate_panel else { return };
        let Some(mut gesture) = panel.graph_gesture.take() else { return };
        if let Some(marks) = gesture.drag_marks(event.position) {
            panel.range_marks = marks;
            panel.rebuild_range();
        } else {
            panel.cursor = gesture.time_at(gesture.down.x);
            self.bitrate_seek(cx);
        }
        cx.notify();
        cx.stop_propagation();
    }

    pub(super) fn bitrate_mark_range(&mut self, out: bool, cx: &mut Context<Self>) {
        if self.bitrate_source_current()
            && let Some(panel) = &mut self.bitrate_panel
        {
            panel.range_marks[usize::from(out)] = Some(panel.cursor);
            panel.rebuild_range();
            cx.notify();
        }
    }

    pub(super) fn bitrate_clear_range(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = &mut self.bitrate_panel {
            panel.range_marks = [None, None];
            panel.rebuild_range();
            cx.notify();
        }
    }

    pub(super) fn bitrate_export(&mut self, format: ExportFormat, cx: &mut Context<Self>) {
        if !self.bitrate_source_current() {
            return;
        }
        let Some(panel) = &self.bitrate_panel else { return };
        let Some(report) = panel.report.clone().filter(|report| report.statistics.is_some()) else { return };
        if !panel.has_exportable_range() {
            self.osd("Set a valid range or clear the markers before exporting", cx);
            return;
        }
        let source = panel.path.clone();
        let range = panel.range.clone();
        let combined = panel.combined;
        let stream_indices =
            if combined { panel.included_streams().collect() } else { vec![panel.streams[panel.selected].index] };
        let directory = self.settings.last_dir.clone().or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from("."));
        let filename = format!("bitrate.{}", format.extension());
        let picker = cx.prompt_for_new_path(&directory, Some(&filename));
        let config = crate::settings::config_dir();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let path = match picker.await {
                Ok(Ok(Some(path))) => path,
                Ok(Err(err)) => {
                    let _ = this.update(cx, |view, cx| view.osd(format!("Could not open save dialog · {err}"), cx));
                    return;
                }
                _ => return,
            };
            let destination = path.clone();
            let result = executor
                .spawn(async move {
                    let full_statistics = report.statistics.as_ref().expect("exportable bitrate statistics");
                    dispatch(
                        &CommandContext { config: &config },
                        ExportBitrate {
                            destination: &destination,
                            format,
                            report: BitrateExport {
                                source: &source,
                                stream_indices: &stream_indices,
                                combined,
                                timeline: &report.timeline,
                                full_statistics,
                                range: range.as_ref(),
                            },
                        },
                    )
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                let message = match result {
                    Ok(()) => format!("Bitrate exported · {}", path.display()),
                    Err(err) => format!("Could not export bitrate · {err:#}"),
                };
                view.osd(message, cx);
            });
        })
        .detach();
    }

    pub(super) fn bitrate_panel_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut body = div().p_4().flex().flex_col().gap_3();
        let Some(panel) = &self.bitrate_panel else {
            return body.child("Open a seekable local media file to analyze bitrate.").into_any_element();
        };
        if !self.bitrate_source_current() {
            return body.child("The playing source changed. Press R to analyze the current file.").into_any_element();
        }
        // Keep the range and stream controls in place when a scan clears the graph.
        body = body.min_h(px(if panel.streams.len() > 1 { 490. } else { 418. }));
        let mut controls = div().flex().flex_wrap().gap_2();
        if panel.streams.len() > 1 {
            controls = controls
                .child(self.text_button(
                    "bitrate-single",
                    "Single stream",
                    !panel.combined,
                    |view, _, _, cx| view.set_bitrate_combined(false, cx),
                    cx,
                ))
                .child(self.text_button(
                    "bitrate-combined",
                    "Combined",
                    panel.combined,
                    |view, _, _, cx| view.set_bitrate_combined(true, cx),
                    cx,
                ))
                .child(div().flex_1());
        }
        let [in_point, out_point] = panel.range_marks;
        controls = controls
            .child(self.text_button(
                "bitrate-range-in",
                in_point.map_or_else(|| "Set In".into(), |seconds| format!("In {}", range_time(seconds))),
                false,
                |view, _, _, cx| view.bitrate_mark_range(false, cx),
                cx,
            ))
            .child(self.text_button(
                "bitrate-range-out",
                out_point.map_or_else(|| "Set Out".into(), |seconds| format!("Out {}", range_time(seconds))),
                false,
                |view, _, _, cx| view.bitrate_mark_range(true, cx),
                cx,
            ));
        if in_point.is_some() || out_point.is_some() {
            controls = controls.child(self.text_button(
                "bitrate-range-clear",
                "Clear range",
                false,
                |view, _, _, cx| view.bitrate_clear_range(cx),
                cx,
            ));
        }
        body = body.child(controls);
        let stream = &panel.streams[panel.selected];
        body = body.child(self.menu_choice(
            "bitrate-stream",
            stream.label.clone(),
            Some(stream.icon),
            Self::bitrate_stream_menu,
            cx,
        ));
        if panel.streams.len() > 1 {
            body = body.child(if panel.combined {
                "T Switch view · ↑/↓ Browse streams · Space Add or remove stream"
            } else {
                "T Switch view · ↑/↓ Select stream"
            });
        }
        if panel.combined {
            let included: Vec<_> = panel.included_streams().map(|index| format!("#{index}")).collect();
            if included.is_empty() {
                return body
                    .child("Choose streams from the list to calculate the combined bitrate.")
                    .into_any_element();
            }
            body = body.child(format!("Streams in total · {}", included.join(", ")));
        }
        let Some(report) = &panel.report else {
            return body
                .child(panel.error.as_ref().map_or_else(
                    || {
                        if panel.deferred { "Waiting for background analysis…" } else { "Scanning media packets…" }
                            .into()
                    },
                    |error| format!("{error} · Press R to retry."),
                ))
                .into_any_element();
        };
        let Some(full_stats) = &report.statistics else {
            return body.child("The selection has no timestamped packets to plot.").into_any_element();
        };
        let stats = panel.range.as_ref().map_or(full_stats, |range| &range.statistics);
        let range_bounds = panel.range.as_ref().map(|range| (range.start, range.end));
        let preview = match (panel.graph_gesture.as_ref(), panel.range_marks) {
            (Some(gesture), [Some(a), Some(b)]) if gesture.dragging => Some((a.min(b), a.max(b))),
            _ => None,
        };
        let highlight = preview.or(range_bounds);
        let range_marks = panel.range_marks;
        let theme = self.theme;
        let geometry = Rc::new(Cell::new(Bounds::<Pixels>::default()));
        let measured = geometry.clone();
        let overview = panel.overview.clone();
        let start = panel.view_start;
        let span = panel.view_span;
        let cursor = (panel.cursor - start) / span;
        let playhead = (self.player.position() - start) / span;
        let timed = panel.chart_view != ChartView::Histogram;
        let histogram = panel.charts.clone().filter(|_| !timed);
        let rate_axis = (panel.chart_view == ChartView::Bitrate).then(|| {
            RateAxis::new(
                panel.rate_scale,
                panel.absolute_ceiling,
                full_stats.max_bits_per_second,
                full_stats.p95_bits_per_second,
            )
        });
        let payload_ceiling = panel.charts.as_ref().map_or(1.0, |charts| (charts.total_bytes as f64).max(1.0));
        let axis = if let Some(charts) = &histogram {
            let mut labels = div().flex().justify_between().child(format_bitrate(Some(0.0)));
            if charts.max_bits_per_second > 0.0 {
                labels = labels
                    .child(format_bitrate(Some(charts.max_bits_per_second / 2.0)))
                    .child(format_bitrate(Some(charts.max_bits_per_second)));
            }
            labels
        } else {
            div()
                .flex()
                .justify_between()
                .child(format_time(start))
                .child(format!(
                    "Cursor {} · Playhead {}",
                    format_time(panel.cursor),
                    format_time(self.player.position())
                ))
                .child(format_time(start + span))
        };
        let chart_scale = panel.charts.as_ref().map(|charts| {
            if timed {
                format!("Timed payload · {}", format_size(charts.total_bytes))
            } else {
                let count = charts.histogram().iter().copied().max().unwrap_or(0);
                format!("Time per bitrate band · tallest bar {}", range_time(count as f64 * charts.interval_seconds))
            }
        });
        let (divisor, unit, decimals) =
            if stats.max_bits_per_second < 1_000_000.0 { (1e3, "kb/s", 1) } else { (1e6, "Mb/s", 2) };
        let drag_range = cx.listener(|view, event: &MouseMoveEvent, _, cx| view.bitrate_drag_range(event, cx));
        let finish_gesture =
            cx.listener(|view, event: &MouseUpEvent, _, cx| view.bitrate_finish_graph_gesture(event, cx));
        let graph = div()
            .id("bitrate-graph")
            .h(px(174.))
            .bg(theme.track)
            .child(
                canvas(
                    move |bounds, _, _| measured.set(bounds),
                    move |bounds, _, window, _| {
                        if timed {
                            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                                if phase == DispatchPhase::Capture {
                                    drag_range(event, window, cx);
                                }
                            });
                            window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                                if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                                    finish_gesture(event, window, cx);
                                }
                            });
                        }
                        let width = f32::from(bounds.size.width);
                        let height = f32::from(bounds.size.height);
                        let mut rect = |x: f32, y: f32, w: f32, h: f32, color| {
                            window.paint_quad(fill(
                                Bounds::new(point(bounds.left() + px(x), bounds.top() + px(y)), size(px(w), px(h))),
                                color,
                            ));
                        };
                        if !timed {
                            if let Some(charts) = &histogram {
                                let bands = charts.histogram();
                                let peak_count = bands.iter().copied().max().unwrap_or(0).max(1) as f32;
                                let band_width = width / bands.len() as f32;
                                for (i, &count) in bands.iter().enumerate().filter(|(_, count)| **count != 0) {
                                    let bar_height = count as f32 / peak_count * height;
                                    let gap = (band_width * 0.15).min(2.0);
                                    rect(
                                        i as f32 * band_width + gap,
                                        height - bar_height,
                                        band_width - 2.0 * gap,
                                        bar_height,
                                        theme.accent_end,
                                    );
                                }
                            }
                            return;
                        }
                        let column_width = width / COLUMNS as f32;
                        for (i, &rate) in overview.iter().enumerate().filter(|(_, rate)| **rate > 0.0) {
                            let fraction = rate_axis
                                .map_or_else(|| (rate / payload_ceiling).clamp(0.0, 1.0), |axis| axis.height(rate));
                            let h = fraction as f32 * height;
                            let x = i as f32 * column_width;
                            rect(x, height - h, column_width, h, theme.accent_end);
                            if rate_axis.is_some_and(|axis| rate > axis.ceiling) {
                                rect(x, 0.0, column_width, 3.0, theme.accent);
                            }
                        }
                        if rate_axis.is_some() {
                            rect(0.0, height * 0.5, width, 1.0, theme.text_dim.opacity(0.4));
                        }
                        if let Some((first, last)) = highlight {
                            let left = ((first - start) / span).clamp(0.0, 1.0) as f32 * width;
                            let right = ((last - start) / span).clamp(0.0, 1.0) as f32 * width;
                            if right > left {
                                rect(left, 0.0, right - left, height, theme.accent.opacity(0.20));
                            }
                        }
                        for mark in range_marks.into_iter().flatten() {
                            let position = (mark - start) / span;
                            if (0.0..=1.0).contains(&position) {
                                rect(
                                    (position as f32 * width).min((width - 1.0).max(0.0)),
                                    0.0,
                                    1.0,
                                    height,
                                    theme.accent_end,
                                );
                            }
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
            .when(timed, |d| {
                d.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |view, event: &gpui::MouseDownEvent, _, cx| {
                        let bounds = geometry.get();
                        if bounds.size.width > px(0.)
                            && view.bitrate_source_current()
                            && let Some(panel) = &mut view.bitrate_panel
                        {
                            panel.graph_gesture =
                                Some(GraphGesture { down: event.position, bounds, start, span, dragging: false });
                        }
                        cx.stop_propagation();
                    }),
                )
            });
        let intervals = format!("{} × 1 s intervals · {} empty", stats.interval_count, stats.empty_interval_count);
        let summary = if let Some((start, end)) = range_bounds {
            format!(
                "Range {}–{} · {intervals} · Est. stream-copy payload {}",
                range_time(start),
                range_time(end),
                format_size(stats.total_encoded_bytes)
            )
        } else if let Some((start, end)) = preview {
            format!("Range {}–{}", range_time(start), range_time(end))
        } else if let (Some(a), Some(b)) = (in_point, out_point) {
            if a == b {
                "Set In and Out at different positions.".into()
            } else {
                "Range exceeds the supported span.".into()
            }
        } else {
            intervals
        };
        let mut chart_controls = div().flex().flex_wrap().gap_2();
        for (id, label, chart) in [
            ("bitrate-chart-rate", "Bitrate", ChartView::Bitrate),
            ("bitrate-chart-histogram", "Histogram", ChartView::Histogram),
            ("bitrate-chart-cumulative", "Cumulative", ChartView::Cumulative),
        ] {
            chart_controls = chart_controls.child(self.text_button(
                id,
                label,
                panel.chart_view == chart,
                move |view, _, _, cx| view.bitrate_set_chart(chart, cx),
                cx,
            ));
        }
        body.child(summary)
            .child(format!(
                "Min {:.*} · Median {:.*} · Mean {:.*} · P95 {:.*} · Peak {:.*} {unit}",
                decimals,
                stats.min_bits_per_second / divisor,
                decimals,
                stats.median_bits_per_second / divisor,
                decimals,
                stats.mean_bits_per_second / divisor,
                decimals,
                stats.p95_bits_per_second / divisor,
                decimals,
                stats.max_bits_per_second / divisor
            ))
            .child(chart_controls.when(panel.has_exportable_range(), |controls| {
                controls
                    .child(div().flex_1())
                    .child(self.text_button(
                        "bitrate-export-csv",
                        "Export CSV",
                        false,
                        |view, _, _, cx| view.bitrate_export(ExportFormat::Csv, cx),
                        cx,
                    ))
                    .child(self.text_button(
                        "bitrate-export-json",
                        "Export JSON",
                        false,
                        |view, _, _, cx| view.bitrate_export(ExportFormat::Json, cx),
                        cx,
                    ))
            }))
            .when_some(rate_axis, |d, axis| {
                let mode = match (panel.rate_scale, panel.absolute_ceiling) {
                    (RateScale::Absolute, None) => "Absolute (auto)",
                    (RateScale::Absolute, Some(_)) => "Absolute (fixed)",
                    (scale, _) => scale.label(),
                };
                d.child(div().flex().flex_wrap().items_center().gap_2()
                    .child(self.menu_choice("bitrate-scale", format!("Scale · {mode}"), None, Self::bitrate_scale_menu, cx))
                    .child(axis.legend(full_stats.p95_bits_per_second, full_stats.max_bits_per_second)))
            })
            .when_some(chart_scale, |d, label| d.child(label))
            .child(graph)
            .child(axis)
            .child(if rate_axis.is_some() {
                "G Chart · S Scale · ←/→ Cursor · Enter Seek · +/− Zoom · I / O Set In/Out · Backspace Clear · R Refresh"
            } else if timed {
                "G Chart · ←/→ Cursor · Enter Seek · +/− Zoom · I / O Set In/Out · Backspace Clear · R Refresh"
            } else {
                "G Chart · Backspace Clear range · R Refresh"
            })
            .into_any_element()
    }
}
