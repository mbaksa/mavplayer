//! Opt-in comparison of cold seeks and continuous software decoding.

use super::{KeyframeReport, KeyframeSeekHints, PacketSample, av, cache, demux, ff};
use crate::engine::{
    Deinterlace, EngineConfig, HwDecode, LoadOptions, MediaSource, Player, Status, TrackId, TrackKind,
    av::{Frame, Packet},
    decoder::open_codec,
    thumbnails::{FrameSampling, GenerationProgress, ThumbnailSpec, generate_source_targets, metrics},
};
use anyhow::Context;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const WINDOW_FRAMES: usize = 12;
const MAX_PACKETS: usize = 200_000;
const MAX_FRAME_BYTES: usize = 128 * 1024 * 1024;
const MAX_PROBES: usize = 12;

#[derive(Clone, Copy, Serialize)]
struct PacketPosition {
    pts_ticks: Option<i64>,
    dts_ticks: Option<i64>,
    key_flag: bool,
    byte_offset: Option<i64>,
}

impl PacketPosition {
    fn read(packet: &Packet) -> Self {
        let sample = PacketSample::from_packet(packet);
        let pos = unsafe { (*packet.0).pos };
        Self {
            pts_ticks: sample.pts,
            dts_ticks: sample.dts,
            key_flag: sample.flags & ff::AV_PKT_FLAG_KEY != 0,
            byte_offset: (pos >= 0).then_some(pos),
        }
    }

    fn same_packet(self, actual: Self) -> bool {
        self.key_flag == actual.key_flag
            && self.pts_ticks == actual.pts_ticks
            && match self.byte_offset.zip(actual.byte_offset) {
                Some((expected, found)) => expected == found,
                None => self.dts_ticks == actual.dts_ticks,
            }
    }
}

#[derive(Default)]
struct Decode {
    first_packet: Option<PacketPosition>,
    key_packets: Vec<PacketPosition>,
    frames: BTreeMap<i64, u64>,
    leading_packet_pts: BTreeSet<i64>,
}

fn fingerprint(frame: &Frame, buffer: &mut Vec<u8>) -> anyhow::Result<u64> {
    let raw = frame.raw();
    anyhow::ensure!(raw.format >= 0 && raw.hw_frames_ctx.is_null(), "expected a software video frame");
    // The pixel format of a frame returned by the software decoder is an AVPixelFormat.
    let format: ff::AVPixelFormat = unsafe { std::mem::transmute(raw.format) };
    let size =
        av::check(unsafe { ff::av_image_get_buffer_size(format, raw.width, raw.height, 1) }, "measure decoded frame")?;
    anyhow::ensure!((1..=MAX_FRAME_BYTES).contains(&(size as usize)), "decoded frame exceeds audit size limit");
    buffer.resize(size as usize, 0);
    let planes = raw.data.map(|plane| plane.cast_const());
    let copied = av::check(
        unsafe {
            ff::av_image_copy_to_buffer(
                buffer.as_mut_ptr(),
                size,
                planes.as_ptr(),
                raw.linesize.as_ptr(),
                format,
                raw.width,
                raw.height,
                1,
            )
        },
        "pack decoded frame",
    )?;
    anyhow::ensure!(copied == size, "incomplete decoded frame");
    let mut hash = DefaultHasher::new();
    (raw.format, raw.width, raw.height, buffer.as_slice()).hash(&mut hash);
    Ok(hash.finish())
}

fn decode(path: &Path, stream_index: usize, candidate: Option<PacketPosition>) -> anyhow::Result<Decode> {
    let input = demux::open_packet_input(path)?;
    anyhow::ensure!(stream_index < input.nb_streams(), "video stream index is out of range");
    let stream = input.stream(stream_index);
    unsafe {
        for i in 0..input.nb_streams() {
            if i != stream_index {
                (*input.stream(i)).discard = ff::AVDiscard::AVDISCARD_ALL;
            }
        }
    }
    let codec = open_codec(stream, 1, None, None)?;
    let boundary = candidate.and_then(|packet| packet.pts_ticks);
    if let Some(ticks) = boundary {
        av::check(
            unsafe { ff::av_seek_frame(input.0, stream_index as i32, ticks, ff::AVSEEK_FLAG_BACKWARD) },
            "seek to key packet PTS",
        )?;
        unsafe { ff::avcodec_flush_buffers(codec.ctx.0) };
    }
    let mut decoded = Decode::default();
    let mut frame = Frame::new();
    let mut packet = Packet::new();
    let mut pixels = Vec::new();
    let mut packet_count = 0;
    let mut after_boundary = 0;
    let mut draining = false;
    loop {
        let result = unsafe { ff::avcodec_receive_frame(codec.ctx.0, frame.0) };
        if result >= 0 {
            let time = frame.raw().best_effort_timestamp;
            anyhow::ensure!(time != av::NOPTS, "decoded frame has no timestamp");
            let content = fingerprint(&frame, &mut pixels)?;
            anyhow::ensure!(decoded.frames.insert(time, content).is_none(), "ambiguous decoded timestamp {time}");
            frame.unref();
            if boundary.is_some_and(|ticks| time >= ticks) {
                after_boundary += 1;
                if after_boundary == WINDOW_FRAMES {
                    break;
                }
            }
            continue;
        }
        if result == ff::AVERROR_EOF {
            break;
        }
        anyhow::ensure!(result == av::EAGAIN && !draining, "receive audit frame: {}", av::err_str(result));
        loop {
            packet.unref();
            let result = unsafe { ff::av_read_frame(input.0, packet.0) };
            if result == ff::AVERROR_EOF {
                av::check(unsafe { ff::avcodec_send_packet(codec.ctx.0, std::ptr::null()) }, "drain audit decoder")?;
                draining = true;
                break;
            }
            av::check(result, "read audit packet")?;
            packet_count += 1;
            anyhow::ensure!(packet_count <= MAX_PACKETS, "audit packet limit exceeded, choose a shorter source");
            if packet.stream_index() as usize != stream_index {
                continue;
            }
            let position = PacketPosition::read(&packet);
            if decoded.first_packet.is_none() {
                decoded.first_packet = Some(position);
                if candidate.is_some_and(|expected| !expected.same_packet(position)) {
                    return Ok(decoded);
                }
            }
            if candidate.is_none() && position.key_flag {
                decoded.key_packets.push(position);
            }
            if let Some(pts) = position.pts_ticks
                && boundary.is_some_and(|ticks| pts < ticks)
            {
                decoded.leading_packet_pts.insert(pts);
            }
            av::check(unsafe { ff::avcodec_send_packet(codec.ctx.0, packet.0) }, "send audit packet")?;
            break;
        }
    }
    Ok(decoded)
}

#[derive(Serialize)]
struct Comparison {
    expected_frames: usize,
    missing_ticks: Vec<i64>,
    changed_ticks: Vec<i64>,
}

fn compare(reference: impl Iterator<Item = (i64, u64)>, actual: &BTreeMap<i64, u64>) -> Comparison {
    let mut comparison = Comparison { expected_frames: 0, missing_ticks: Vec::new(), changed_ticks: Vec::new() };
    for (time, fingerprint) in reference {
        comparison.expected_frames += 1;
        match actual.get(&time) {
            None => comparison.missing_ticks.push(time),
            Some(&found) if found != fingerprint => comparison.changed_ticks.push(time),
            _ => {}
        }
    }
    comparison
}

#[derive(Serialize)]
struct Probe {
    candidate: PacketPosition,
    first_packet: Option<PacketPosition>,
    landed_on_candidate: bool,
    error: Option<String>,
    leading: Option<Comparison>,
    at_or_after: Option<Comparison>,
}

fn probe(path: &Path, stream: usize, candidate: PacketPosition, reference: &BTreeMap<i64, u64>) -> Probe {
    let mut probe = Probe {
        candidate,
        first_packet: None,
        landed_on_candidate: false,
        error: None,
        leading: None,
        at_or_after: None,
    };
    match decode(path, stream, Some(candidate)) {
        Err(err) => probe.error = Some(format!("{err:#}")),
        Ok(decoded) => {
            probe.first_packet = decoded.first_packet;
            probe.landed_on_candidate = decoded.first_packet.is_some_and(|packet| candidate.same_packet(packet));
            if probe.landed_on_candidate {
                let ticks = candidate.pts_ticks.expect("probes use a known PTS");
                probe.leading = Some(compare(
                    decoded.leading_packet_pts.iter().filter_map(|&t| Some((t, *reference.get(&t)?))),
                    &decoded.frames,
                ));
                probe.at_or_after = Some(compare(
                    reference.range(ticks..).take(WINDOW_FRAMES).map(|(&time, &hash)| (time, hash)),
                    &decoded.frames,
                ));
            }
        }
    }
    probe
}

#[derive(Serialize)]
struct Audit {
    schema_version: u32,
    libavformat_version: u32,
    libavcodec_version: u32,
    post_seek_window_frames: usize,
    index: KeyframeReport,
    reference_frames: usize,
    eligible_candidates: usize,
    probes: Vec<Probe>,
    thumbnail_checks: Vec<ThumbnailCheck>,
    playback_checks: Vec<PlaybackCheck>,
    frame_steps: Vec<FrameStepCheck>,
}

#[derive(Serialize)]
struct ThumbnailCheck {
    target_ticks: i64,
    ordinary_ticks: Option<i64>,
    indexed_ticks: Option<i64>,
    preroll_seeks: u64,
}

fn check_thumbnails(
    path: &Path,
    stream: usize,
    hints: &KeyframeSeekHints,
    time_base: [i32; 2],
    probes: &[Probe],
) -> anyhow::Result<Vec<ThumbnailCheck>> {
    let input = demux::open_packet_input(path)?;
    let info = demux::build_media_info(&input, &MediaSource::File(path.into()));
    let tick = f64::from(time_base[0]) / f64::from(time_base[1]);
    let cfg = EngineConfig::default();
    let spec = ThumbnailSpec { frame_sampling: FrameSampling::BetweenKeyframes, ..ThumbnailSpec::standard(stream, 2) };
    let stop = AtomicBool::new(false);
    let progress = GenerationProgress::new(1);
    let requested = probes
        .iter()
        .filter_map(|probe| probe.leading.as_ref())
        .flat_map(|leading| leading.missing_ticks.iter().copied().take(WINDOW_FRAMES));
    let mut checks = Vec::new();
    for target_ticks in requested {
        // Request just before the known frame time so float rounding cannot
        // move the target to the next presentation frame.
        let fraction = ((target_ticks as f64 - 0.125) * tick - info.start_time) / info.duration;
        if !(fraction > 0.0 && fraction < 1.0) {
            continue;
        }
        let sample = |hint| -> anyhow::Result<_> {
            let mut selected = None;
            metrics::begin();
            let scanned =
                generate_source_targets(path, &cfg, spec, &[fraction], hint, &stop, &progress, |_, sample| {
                    selected = Some(((sample.time + info.start_time) / tick).round() as i64);
                    Ok(())
                });
            let metrics = metrics::finish().expect("started extraction metrics");
            scanned?;
            Ok((selected, metrics.keyframe_preroll_seeks))
        };
        let (ordinary_ticks, _) = sample(None)?;
        let (indexed_ticks, preroll_seeks) = sample(Some(hints))?;
        checks.push(ThumbnailCheck { target_ticks, ordinary_ticks, indexed_ticks, preroll_seeks });
    }
    Ok(checks)
}

#[derive(Serialize)]
struct PlaybackFrame {
    pts_ticks: i64,
    matches_reference_pixels: bool,
}

#[derive(Serialize)]
struct PlaybackCheck {
    target_ticks: i64,
    ordinary: PlaybackFrame,
    indexed: PlaybackFrame,
}

fn wait_for(description: &str, mut ready: impl FnMut() -> bool) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        anyhow::ensure!(Instant::now() < deadline, "timed out waiting for {description}");
        std::thread::sleep(Duration::from_millis(2));
    }
    Ok(())
}

fn paused_player(
    path: &Path,
    stream: usize,
    directory: PathBuf,
) -> anyhow::Result<(Player, Arc<crate::engine::SessionCtx>)> {
    let config = EngineConfig {
        keyframe_cache_dir: Some(directory),
        hwdec: HwDecode::Off,
        deinterlace: Deinterlace::Off,
        decoder_threads: 1,
        auto_load_subs: false,
        ..Default::default()
    };
    let mut player = Player::new(config, || {});
    player.load(MediaSource::File(path.into()), LoadOptions { start_paused: true, ..Default::default() });
    wait_for("the first paused frame", || {
        player.has_frame() && player.with_state(|state| state.status == Status::Paused)
    })?;
    let ctx = player.session.as_ref().expect("loaded session").ctx.clone();
    let wanted = Some(TrackId::Stream(stream));
    if player.with_state(|state| state.selected.video) != wanted {
        let serial = ctx.vq.serial();
        let _ = player.take_frame();
        player.select_track(TrackKind::Video, wanted);
        wait_for("the selected video stream", || {
            // Track replacement flushes once and its resynchronization seek
            // flushes again. Wait until that seek has presented its frame.
            ctx.vq.serial().wrapping_sub(serial) >= 2
                && !ctx.seeking.load(Ordering::Acquire)
                && !ctx.show_one.load(Ordering::Acquire)
                && player.take_frame().is_some()
        })?;
    }
    Ok((player, ctx))
}

fn playback_frames(
    path: &Path,
    stream: usize,
    directory: PathBuf,
    time_base: [i32; 2],
    targets: &[ThumbnailCheck],
    reference: &BTreeMap<i64, u64>,
) -> anyhow::Result<Vec<PlaybackFrame>> {
    let (mut player, ctx) = paused_player(path, stream, directory)?;
    let tick = f64::from(time_base[0]) / f64::from(time_base[1]);
    let mut pixels = Vec::new();
    let mut frames = Vec::new();
    for (index, target) in targets.iter().enumerate() {
        let old_serial = ctx.vq.serial();
        let _ = player.take_frame();
        let seconds = (target.target_ticks as f64 - 0.125) * tick - ctx.start_time.get();
        // Cover both the absolute entry point and the relative seek path.
        let relative = index % 2 == 1;
        let requested = if relative { seconds - player.position() } else { seconds };
        player.seek(requested, relative, true);
        wait_for("a presented frame after the exact seek", || {
            ctx.vq.serial() != old_serial
                && !ctx.seeking.load(Ordering::Acquire)
                && !ctx.show_one.load(Ordering::Acquire)
                && player.take_frame().is_some()
        })
        .with_context(|| format!("seek to tick {}", target.target_ticks))?;
        let shown = ctx.last_frame.lock();
        let frame = &shown.as_ref().context("missing presented frame")?.frame;
        let pts_ticks = frame.raw().pts;
        let fingerprint = fingerprint(frame, &mut pixels)?;
        frames.push(PlaybackFrame {
            pts_ticks,
            matches_reference_pixels: reference.get(&pts_ticks) == Some(&fingerprint),
        });
    }
    Ok(frames)
}

#[derive(Serialize)]
struct FrameStepCheck {
    forward: bool,
    expected_ticks: i64,
    position_ticks: i64,
    shown: PlaybackFrame,
}

fn frame_steps(
    path: &Path,
    stream: usize,
    time_base: [i32; 2],
    directory: &Path,
    reference: &BTreeMap<i64, u64>,
) -> anyhow::Result<Vec<FrameStepCheck>> {
    let timestamps: Vec<_> = reference.keys().copied().collect();
    if timestamps.len() < 3 {
        return Ok(Vec::new());
    }
    let (mut player, ctx) = paused_player(path, stream, directory.to_path_buf())?;
    let tick = f64::from(time_base[0]) / f64::from(time_base[1]);
    let mut pixels = Vec::new();
    let mut checks = Vec::new();
    let current_ticks = || ctx.last_frame.lock().as_ref().map(|frame| frame.frame.raw().pts);
    let mut step = |player: &mut Player, forward, expected_ticks| -> anyhow::Result<()> {
        let before = current_ticks().context("missing initial frame for stepping")?;
        let serial = ctx.vq.serial();
        let _ = player.take_frame();
        player.frame_step(forward);
        wait_for("the completed frame step", || {
            !ctx.seeking.load(Ordering::Acquire)
                && !ctx.show_one.load(Ordering::Acquire)
                && !ctx.step.load(Ordering::Acquire)
                && (expected_ticks == before || (forward || ctx.vq.serial() != serial) && player.take_frame().is_some())
        })
        .with_context(|| format!("frame step from {before} to {expected_ticks}"))?;
        let shown = ctx.last_frame.lock();
        let frame = &shown.as_ref().context("no frame shown after stepping")?.frame;
        let pts_ticks = frame.raw().pts;
        let hash = fingerprint(frame, &mut pixels)?;
        checks.push(FrameStepCheck {
            forward,
            expected_ticks,
            position_ticks: ((player.position() + ctx.start_time.get()) / tick).round() as i64,
            shown: PlaybackFrame { pts_ticks, matches_reference_pixels: reference.get(&pts_ticks) == Some(&hash) },
        });
        Ok(())
    };
    step(&mut player, false, timestamps[0])?;
    step(&mut player, true, timestamps[1])?;
    step(&mut player, false, timestamps[0])?;
    step(&mut player, true, timestamps[1])?;

    let seek_near = |player: &mut Player, index: usize| -> anyhow::Result<usize> {
        let _ = player.take_frame();
        let serial = ctx.vq.serial();
        let seconds = (timestamps[index] as f64 - 0.125) * tick - ctx.start_time.get();
        player.seek(seconds, false, true);
        wait_for("a frame after seeking for a frame step", || {
            ctx.vq.serial() != serial
                && !ctx.seeking.load(Ordering::Acquire)
                && !ctx.show_one.load(Ordering::Acquire)
                && player.take_frame().is_some()
        })?;
        let selected = current_ticks().context("no frame shown after seeking")?;
        timestamps.binary_search(&selected).ok().context("seek presented an unknown timestamp")
    };
    let selected = seek_near(&mut player, timestamps.len() / 2)?;
    let start = selected.saturating_sub(18);
    for &expected in timestamps[start..selected].iter().rev() {
        step(&mut player, false, expected)?;
    }
    for &expected in &timestamps[start + 1..=selected] {
        step(&mut player, true, expected)?;
    }
    let end = timestamps.len() - 1;
    let selected = seek_near(&mut player, end - 1)?;
    if end - selected <= WINDOW_FRAMES {
        for &expected in &timestamps[selected + 1..=end] {
            step(&mut player, true, expected)?;
        }
        step(&mut player, true, timestamps[end])?;
        step(&mut player, false, timestamps[end - 1])?;
    }
    Ok(checks)
}

fn run(path: &Path, stream: usize, directory: &Path) -> anyhow::Result<Audit> {
    let stamp = || -> std::io::Result<_> {
        let metadata = std::fs::metadata(path)?;
        Ok((metadata.len(), metadata.modified()?))
    };
    let initial_stamp = stamp()?;
    let index = cache::load_or_scan_keyframes(path, stream, directory, || true)?.report;
    let reference = decode(path, stream, None)?;
    anyhow::ensure!(!reference.frames.is_empty(), "no reference frames decoded");
    let mut positions = HashMap::new();
    for packet in reference.key_packets {
        positions
            .entry((packet.pts_ticks, packet.dts_ticks))
            .and_modify(|position| *position = None)
            .or_insert(Some(packet));
    }
    let candidates: Vec<_> = index
        .keyframe_index
        .key_packets
        .iter()
        .filter(|packet| !packet.corrupt && packet.pts_ticks.is_some())
        .filter_map(|packet| positions.get(&(packet.pts_ticks, packet.dts_ticks)).copied().flatten())
        .collect();
    anyhow::ensure!(!candidates.is_empty(), "no unambiguous key packets with PTS to probe");
    let sample_count = candidates.len().min(MAX_PROBES);
    let probes: Vec<_> = (0..sample_count)
        .map(|i| {
            let index = i * (candidates.len() - 1) / (sample_count - 1).max(1);
            probe(path, stream, candidates[index], &reference.frames)
        })
        .collect();
    let thumbnail_checks = if let Some(hints) = cache::load_keyframe_seek_hints(path, stream, directory) {
        check_thumbnails(path, stream, &hints, index.packets.time_base, &probes)?
    } else {
        Vec::new()
    };
    let playback_checks = if thumbnail_checks.is_empty() {
        Vec::new()
    } else {
        let at = index.packets.time_base;
        let ordinary =
            playback_frames(path, stream, directory.join("empty"), at, &thumbnail_checks, &reference.frames)?;
        let indexed = playback_frames(path, stream, directory.to_path_buf(), at, &thumbnail_checks, &reference.frames)?;
        thumbnail_checks
            .iter()
            .zip(ordinary.into_iter().zip(indexed))
            .map(|(check, (ordinary, indexed))| PlaybackCheck { target_ticks: check.target_ticks, ordinary, indexed })
            .collect()
    };
    let frame_steps = frame_steps(path, stream, index.packets.time_base, &directory.join("empty"), &reference.frames)?;
    anyhow::ensure!(initial_stamp == stamp()?, "source changed during the random-access audit");
    Ok(Audit {
        schema_version: 4,
        libavformat_version: unsafe { ff::avformat_version() },
        libavcodec_version: unsafe { ff::avcodec_version() },
        post_seek_window_frames: WINDOW_FRAMES,
        index,
        reference_frames: reference.frames.len(),
        eligible_candidates: candidates.len(),
        probes,
        thumbnail_checks,
        playback_checks,
        frame_steps,
    })
}

#[test]
fn landing_uses_byte_offset_when_the_initial_dts_changes() {
    let packet = PacketPosition { pts_ticks: Some(1000), dts_ticks: Some(792), key_flag: true, byte_offset: Some(42) };
    assert!(packet.same_packet(PacketPosition { dts_ticks: None, ..packet }));
    assert!(!packet.same_packet(PacketPosition { byte_offset: Some(43), ..packet }));
    assert!(!packet.same_packet(PacketPosition { pts_ticks: Some(1001), ..packet }));
    assert!(packet.same_packet(PacketPosition { byte_offset: None, ..packet }));
    assert!(!packet.same_packet(PacketPosition { byte_offset: None, dts_ticks: None, ..packet }));
}

#[test]
#[ignore = "requires MAV_KEYFRAME_AUDIT_MEDIA and MAV_KEYFRAME_AUDIT_OUTPUT"]
fn audit_keyframe_random_access() -> anyhow::Result<()> {
    use std::{fs::OpenOptions, io::Write};
    let path = PathBuf::from(std::env::var_os("MAV_KEYFRAME_AUDIT_MEDIA").context("missing audit source")?);
    let output = PathBuf::from(std::env::var_os("MAV_KEYFRAME_AUDIT_OUTPUT").context("missing audit output")?);
    let stream = match std::env::var("MAV_KEYFRAME_AUDIT_STREAM") {
        Ok(value) => value.parse().context("invalid audit video stream index")?,
        Err(std::env::VarError::NotPresent) => 0,
        Err(err) => return Err(err.into()),
    };
    let cache_dir = std::env::temp_dir().join(format!("mavplayer-keyframe-audit-{}", uuid::Uuid::new_v4()));
    let report = run(&path, stream, &cache_dir);
    if cache_dir.exists() {
        std::fs::remove_dir_all(&cache_dir)?;
    }
    let report = report?;
    let json = serde_json::to_string_pretty(&report)?;
    let mut file = OpenOptions::new().write(true).create_new(true).open(output)?;
    writeln!(file, "{json}")?;
    Ok(())
}
