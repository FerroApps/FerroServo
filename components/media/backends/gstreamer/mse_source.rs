/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! `servomsesrc`: the GStreamer source element of Media Source Extensions.
//!
//! The element is a bin handling the `servomse://` URI. The player hands it
//! the [`MseShared`] handle (the `MediaSourceEngine` behind a mutex plus a
//! condition variable) in playbin's `source-setup` callback. Once every
//! source buffer received its first initialization segment, the element
//! exposes one `video_%u` / `audio_%u` ghost pad per track, each backed by
//! an `appsrc` in time format, and emits `no-more-pads`.
//!
//! Threads and locks:
//! - A controller thread waits (on the engine condvar) for the
//!   initialization segments, then exposes the pads and starts the feeders.
//! - One feeder thread per track copies `Arc<CodedFrame>`s out of the track
//!   buffer while holding the engine mutex, releases it, then pushes them
//!   into its appsrc (zero copy). The engine mutex is never held while
//!   calling into GStreamer, so streaming threads never wait on it for
//!   long, and appsrc is non-blocking, so pushing never waits on the
//!   pipeline.
//! - appsrc's `seek-data` moves the track's cursor to
//!   `TrackBuffer::seek_index(t)` and bumps an epoch; batches collected for
//!   an older epoch are dropped, and feeding resumes only after the next
//!   `need-data` (emitted once appsrc flushed its queue), so no stale
//!   buffer survives a seek.
//! - Lock order: engine mutex -> track feed state; track push mutex ->
//!   track feed state. The feed state is always the innermost lock.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::JoinHandle;

use glib::subclass::prelude::*;
use gstreamer::prelude::*;
use gstreamer::subclass::prelude::*;
use servo_media_mse::{Codec, CodedFrame, MediaSourceEngine, Time, TrackInfo, TrackKind, TrackRef};
use url::Url;

static CAT: LazyLock<gstreamer::DebugCategory> = LazyLock::new(|| {
    gstreamer::DebugCategory::new(
        "servomsesrc",
        gstreamer::DebugColorFlags::empty(),
        Some("Servo Media Source Extensions source"),
    )
});

/// Bytes an appsrc queues before it reports `enough-data`.
const MAX_APPSRC_BYTES: u64 = 4 * 1024 * 1024;
/// Frames copied out of a track buffer per engine lock.
const BATCH_FRAMES: usize = 16;
/// A seek target counts as buffered when buffered data starts at most this
/// much after it (keyframe/rounding slack).
const SEEK_TOLERANCE: Time = 1_000_000_000;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The media source engine shared between the player (which appends) and
/// the `servomsesrc` element (which reads).
pub struct MseShared {
    engine: Mutex<MediaSourceEngine>,
    cond: Condvar,
}

impl Default for MseShared {
    fn default() -> Self {
        Self::new()
    }
}

impl MseShared {
    pub fn new() -> Self {
        MseShared {
            engine: Mutex::new(MediaSourceEngine::new()),
            cond: Condvar::new(),
        }
    }

    /// Locks the engine for reading. Mutations should go through
    /// [`MseShared::update`] so that readers are woken up.
    pub fn lock(&self) -> MutexGuard<'_, MediaSourceEngine> {
        lock(&self.engine)
    }

    /// Runs `f` on the engine and wakes every thread waiting for new data.
    pub fn update<R>(&self, f: impl FnOnce(&mut MediaSourceEngine) -> R) -> R {
        let mut engine = self.lock();
        let result = f(&mut engine);
        self.cond.notify_all();
        result
    }

    /// Wakes every waiting thread (after a change outside the engine).
    pub fn notify(&self) {
        let _engine = self.lock();
        self.cond.notify_all();
    }

    fn wait<'a>(
        &self,
        guard: MutexGuard<'a, MediaSourceEngine>,
    ) -> MutexGuard<'a, MediaSourceEngine> {
        self.cond
            .wait(guard)
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Zero-copy view of a coded frame's payload for `gstreamer::Buffer::from_slice`.
struct FrameData(Arc<CodedFrame>);

impl AsRef<[u8]> for FrameData {
    fn as_ref(&self) -> &[u8] {
        &self.0.data
    }
}

fn clock_time(time: Time) -> Option<gstreamer::ClockTime> {
    u64::try_from(time)
        .ok()
        .map(gstreamer::ClockTime::from_nseconds)
}

fn header_buffer(data: &[u8]) -> gstreamer::Buffer {
    let mut buffer = gstreamer::Buffer::from_slice(data.to_vec());
    if let Some(buffer) = buffer.get_mut() {
        buffer.set_flags(gstreamer::BufferFlags::HEADER);
    }
    buffer
}

fn stream_header(buffers: Vec<gstreamer::Buffer>) -> gstreamer::Array {
    gstreamer::Array::new(buffers)
}

/// Splits WebM Vorbis CodecPrivate (Xiph lacing) into its three headers.
fn xiph_headers(data: &[u8]) -> Option<Vec<&[u8]>> {
    let count = usize::from(*data.first()?) + 1;
    let mut pos = 1;
    let mut sizes = Vec::with_capacity(count);
    for _ in 0..count - 1 {
        let mut size = 0usize;
        loop {
            let byte = *data.get(pos)?;
            pos += 1;
            size += usize::from(byte);
            if byte != 255 {
                break;
            }
        }
        sizes.push(size);
    }
    let mut headers = Vec::with_capacity(count);
    for size in sizes {
        headers.push(data.get(pos..pos.checked_add(size)?)?);
        pos += size;
    }
    headers.push(data.get(pos..)?);
    Some(headers)
}

/// Splits FLAC codec configuration (`fLaC` + metadata blocks, or a `dfLa`
/// payload) into the `streamheader` buffers flacparse expects.
fn flac_headers(data: &[u8]) -> Option<Vec<gstreamer::Buffer>> {
    let blocks = if let Some(rest) = data.strip_prefix(b"fLaC") {
        rest
    } else {
        // dfLa: FullBox version + flags, then the metadata blocks.
        data.get(4..)?
    };
    let mut headers = vec![header_buffer(b"fLaC")];
    let mut pos = 0;
    while pos + 4 <= blocks.len() {
        let len = (usize::from(blocks[pos + 1]) << 16)
            | (usize::from(blocks[pos + 2]) << 8)
            | usize::from(blocks[pos + 3]);
        let end = (pos + 4 + len).min(blocks.len());
        headers.push(header_buffer(&blocks[pos..end]));
        let last = blocks[pos] & 0x80 != 0;
        pos = end;
        if last {
            break;
        }
    }
    Some(headers)
}

/// Opus caps from an `OpusHead` header (RFC 7845 §5.1), with the header and
/// a minimal `OpusTags` as `streamheader`, as demuxers produce them.
fn opus_caps(head: &[u8]) -> Option<gstreamer::Caps> {
    if head.len() < 19 || !head.starts_with(b"OpusHead") {
        return None;
    }
    let channels = i32::from(head[9]);
    let rate = u32::from_le_bytes([head[12], head[13], head[14], head[15]]);
    let family = i32::from(head[18]);

    let mut tags = b"OpusTags".to_vec();
    let vendor = b"servo";
    tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    tags.extend_from_slice(vendor);
    tags.extend_from_slice(&0u32.to_le_bytes());

    let mut builder = gstreamer::Caps::builder("audio/x-opus")
        .field("channel-mapping-family", family)
        .field("channels", channels)
        .field(
            "streamheader",
            stream_header(vec![header_buffer(head), header_buffer(&tags)]),
        );
    if rate > 0 {
        builder = builder.field("rate", rate as i32);
    }
    if family != 0 {
        let stream_count = i32::from(*head.get(19)?);
        let coupled_count = i32::from(*head.get(20)?);
        let mapping = head.get(21..21 + channels as usize)?;
        builder = builder
            .field("stream-count", stream_count)
            .field("coupled-count", coupled_count)
            .field(
                "channel-mapping",
                gstreamer::Array::new(mapping.iter().map(|&m| i32::from(m))),
            );
    }
    Some(builder.build())
}

/// GStreamer caps for a track (see the table in `components/media/mse/DESIGN.md`).
pub fn caps_for_track(info: &TrackInfo) -> Option<gstreamer::Caps> {
    let codec_data = || gstreamer::Buffer::from_slice(info.codec_private.clone());
    let has_private = !info.codec_private.is_empty();
    let builder = match info.codec {
        Codec::H264 => gstreamer::Caps::builder("video/x-h264")
            .field("stream-format", "avc")
            .field("alignment", "au")
            .field_if_some("codec_data", has_private.then(codec_data)),
        Codec::H265 => gstreamer::Caps::builder("video/x-h265")
            .field("stream-format", "hvc1")
            .field("alignment", "au")
            .field_if_some("codec_data", has_private.then(codec_data)),
        Codec::Vp8 => gstreamer::Caps::builder("video/x-vp8"),
        Codec::Vp9 => gstreamer::Caps::builder("video/x-vp9"),
        Codec::Av1 => gstreamer::Caps::builder("video/x-av1")
            .field("stream-format", "obu-stream")
            .field("alignment", "tu")
            .field_if_some("codec_data", has_private.then(codec_data)),
        Codec::Aac => gstreamer::Caps::builder("audio/mpeg")
            .field("mpegversion", 4i32)
            .field("stream-format", "raw")
            .field("framed", true)
            .field_if_some("codec_data", has_private.then(codec_data)),
        Codec::Opus => {
            if let Some(caps) = opus_caps(&info.codec_private) {
                return Some(caps);
            }
            gstreamer::Caps::builder("audio/x-opus").field("channel-mapping-family", 0i32)
        },
        Codec::Vorbis => {
            let headers = xiph_headers(&info.codec_private)?;
            gstreamer::Caps::builder("audio/x-vorbis").field(
                "streamheader",
                stream_header(headers.into_iter().map(header_buffer).collect()),
            )
        },
        Codec::Flac => gstreamer::Caps::builder("audio/x-flac")
            .field("framed", true)
            .field_if_some(
                "streamheader",
                flac_headers(&info.codec_private).map(stream_header),
            ),
        Codec::Mp3 => gstreamer::Caps::builder("audio/mpeg")
            .field("mpegversion", 1i32)
            .field("layer", 3i32),
    };
    let positive = |value: u32| i32::try_from(value).ok().filter(|v| *v > 0);
    let builder = match info.kind {
        TrackKind::Video => builder
            .field_if_some("width", positive(info.width))
            .field_if_some("height", positive(info.height)),
        TrackKind::Audio => builder
            .field_if_some("rate", positive(info.sample_rate))
            .field_if_some("channels", positive(info.channels)),
    };
    Some(builder.build())
}

/// Where a feeder continues.
#[derive(Clone, Copy, Debug)]
enum Cursor {
    /// Nothing pushed yet: start at the first keyframe.
    Start,
    /// After a seek: start at the keyframe before this time, once buffered.
    Seek(Time),
    /// Continue at `index`, valid while the engine generation is
    /// `generation`; otherwise after the frame with `last_dts`.
    Next {
        index: usize,
        generation: u64,
        last_dts: Time,
    },
}

#[derive(Debug)]
struct FeedState {
    cursor: Cursor,
    /// Bumped by every seek and restart; batches of an older epoch are dropped.
    epoch: u64,
    /// Cleared by `enough-data`, set by `need-data`.
    need_data: bool,
    /// Set by `seek-data` until the `need-data` that follows the flush.
    awaiting_restart: bool,
    eos_sent: bool,
}

impl FeedState {
    fn new() -> Self {
        FeedState {
            cursor: Cursor::Start,
            epoch: 0,
            need_data: true,
            awaiting_restart: false,
            eos_sent: false,
        }
    }

    fn restart(&mut self) {
        self.cursor = Cursor::Start;
        self.epoch += 1;
        self.need_data = true;
        self.awaiting_restart = false;
        self.eos_sent = false;
    }
}

/// One exposed track: its appsrc, ghost pad and feeding state.
struct Track {
    track: TrackRef,
    appsrc: gstreamer_app::AppSrc,
    feed: Mutex<FeedState>,
    /// Held while pushing; `seek-data` takes it so that no batch collected
    /// before the seek is pushed after it.
    push: Mutex<()>,
}

enum Work {
    Frames {
        epoch: u64,
        frames: Vec<Arc<CodedFrame>>,
    },
    Eos {
        epoch: u64,
    },
}

/// Decides what the feeder of `track` pushes next. Called with the engine
/// locked; `None` means "wait for a change".
fn next_work(engine: &MediaSourceEngine, track: &Track) -> Option<Work> {
    let mut feed = lock(&track.feed);
    if feed.awaiting_restart || !feed.need_data || feed.eos_sent {
        return None;
    }
    let ended = engine.ended();
    let epoch = feed.epoch;
    let eos = |feed: &mut FeedState| {
        if ended {
            feed.eos_sent = true;
            Some(Work::Eos { epoch })
        } else {
            None
        }
    };
    let Some(buffer) = engine.track_buffer(track.track) else {
        return eos(&mut feed);
    };
    let frames = buffer.frames();
    let generation = engine.generation();
    let start = match feed.cursor {
        Cursor::Start => match buffer.seek_index(Time::MIN) {
            Some(index) => index,
            None => return eos(&mut feed),
        },
        Cursor::Seek(time) => {
            let covered = ended
                || buffer.buffered().iter().any(|&(start, end)| {
                    start <= time.saturating_add(SEEK_TOLERANCE) && time < end
                });
            if !covered {
                return None;
            }
            match buffer.seek_index(time) {
                Some(index) => index,
                None => return eos(&mut feed),
            }
        },
        Cursor::Next {
            index,
            generation: seen,
            last_dts,
        } => {
            if seen == generation {
                index
            } else {
                buffer.index_after_dts(last_dts)
            }
        },
    };
    if start >= frames.len() {
        return eos(&mut feed);
    }
    let end = frames.len().min(start + BATCH_FRAMES);
    let batch = frames[start..end].to_vec();
    feed.cursor = Cursor::Next {
        index: end,
        generation,
        last_dts: batch.last().map_or(Time::MIN, |frame| frame.dts),
    };
    Some(Work::Frames {
        epoch,
        frames: batch,
    })
}

fn frame_buffer(frame: Arc<CodedFrame>) -> gstreamer::Buffer {
    let (pts, dts, duration, keyframe) = (frame.pts, frame.dts, frame.duration, frame.keyframe);
    let mut buffer = gstreamer::Buffer::from_slice(FrameData(frame));
    if let Some(buffer) = buffer.get_mut() {
        buffer.set_pts(clock_time(pts));
        buffer.set_dts(clock_time(dts));
        if duration > 0 {
            buffer.set_duration(clock_time(duration));
        }
        if !keyframe {
            buffer.set_flags(gstreamer::BufferFlags::DELTA_UNIT);
        }
    }
    buffer
}

fn run_feeder(shared: Arc<MseShared>, track: Arc<Track>, stop: Arc<AtomicBool>) {
    loop {
        let work = {
            let mut engine = shared.lock();
            loop {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                if let Some(work) = next_work(&engine, &track) {
                    break work;
                }
                engine = shared.wait(engine);
            }
        };

        let _push = lock(&track.push);
        match work {
            Work::Frames { epoch, frames } => {
                if lock(&track.feed).epoch != epoch {
                    continue;
                }
                for frame in frames {
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    match track.appsrc.push_buffer(frame_buffer(frame)) {
                        Ok(_) => {},
                        Err(gstreamer::FlowError::Flushing) | Err(gstreamer::FlowError::Eos) => {
                            // A seek or a state change will reset the cursor.
                            break;
                        },
                        Err(error) => {
                            gstreamer::warning!(
                                CAT,
                                obj = &track.appsrc,
                                "push_buffer failed: {error:?}"
                            );
                            break;
                        },
                    }
                }
            },
            Work::Eos { epoch } => {
                if lock(&track.feed).epoch != epoch {
                    continue;
                }
                gstreamer::debug!(CAT, obj = &track.appsrc, "end of stream");
                if track.appsrc.end_of_stream().is_err() {
                    let mut feed = lock(&track.feed);
                    if feed.epoch == epoch {
                        feed.eos_sent = false;
                    }
                }
            },
        }
    }
}

fn spawn_feeders(
    shared: &Arc<MseShared>,
    tracks: &[Arc<Track>],
    stop: &Arc<AtomicBool>,
) -> Vec<JoinHandle<()>> {
    tracks
        .iter()
        .filter_map(|track| {
            let (shared, track_, stop) = (shared.clone(), track.clone(), stop.clone());
            std::thread::Builder::new()
                .name("MseFeeder".to_owned())
                .spawn(move || run_feeder(shared, track_, stop))
                .map_err(|error| {
                    gstreamer::error!(CAT, obj = &track.appsrc, "can't spawn feeder: {error}")
                })
                .ok()
        })
        .collect()
}

fn install_callbacks(track: &Arc<Track>, shared: &Arc<MseShared>) {
    let (need_track, need_shared) = (Arc::downgrade(track), Arc::downgrade(shared));
    let (enough_track, seek_track, seek_shared) = (
        Arc::downgrade(track),
        Arc::downgrade(track),
        Arc::downgrade(shared),
    );
    track.appsrc.set_callbacks(
        gstreamer_app::AppSrcCallbacks::builder()
            .need_data(move |_, _| {
                let (Some(track), Some(shared)) = (need_track.upgrade(), need_shared.upgrade())
                else {
                    return;
                };
                {
                    let mut feed = lock(&track.feed);
                    feed.need_data = true;
                    feed.awaiting_restart = false;
                }
                shared.notify();
            })
            .enough_data(move |_| {
                if let Some(track) = enough_track.upgrade() {
                    lock(&track.feed).need_data = false;
                }
            })
            .seek_data(move |appsrc, offset| {
                let (Some(track), Some(shared)) = (seek_track.upgrade(), seek_shared.upgrade())
                else {
                    return false;
                };
                gstreamer::debug!(CAT, obj = appsrc, "seek-data to {offset} ns");
                {
                    let _push = lock(&track.push);
                    let mut feed = lock(&track.feed);
                    feed.epoch += 1;
                    feed.cursor = if offset == 0 && matches!(feed.cursor, Cursor::Start) {
                        Cursor::Start
                    } else {
                        Cursor::Seek(i64::try_from(offset).unwrap_or(Time::MAX))
                    };
                    feed.need_data = true;
                    feed.awaiting_restart = true;
                    feed.eos_sent = false;
                }
                shared.notify();
                true
            })
            .build(),
    );
}

fn duration_query(shared: &Weak<MseShared>, query: &mut gstreamer::QueryRef) -> Option<bool> {
    let gstreamer::QueryViewMut::Duration(query) = query.view_mut() else {
        return None;
    };
    if query.format() != gstreamer::Format::Time {
        return None;
    }
    let duration = shared.upgrade()?.lock().duration();
    let duration = duration
        .filter(|duration| *duration != Time::MAX)
        .and_then(clock_time)?;
    query.set(duration);
    Some(true)
}

mod imp {
    use super::*;

    #[derive(Default)]
    struct State {
        shared: Option<Arc<MseShared>>,
        /// The tracks, once exposed. They stay for the element's lifetime.
        tracks: Vec<Arc<Track>>,
        exposed: bool,
        /// Stop flag of the current run (PAUSED or PLAYING).
        run: Option<Arc<AtomicBool>>,
        feeders: Vec<JoinHandle<()>>,
        /// Seqnum of the last seek forwarded to every appsrc.
        last_seek: Option<gstreamer::Seqnum>,
    }

    pub struct ServoMseSrc {
        state: Mutex<State>,
        group_id: gstreamer::GroupId,
    }

    impl ServoMseSrc {
        pub fn set_shared(&self, shared: Arc<MseShared>) {
            lock(&self.state).shared = Some(shared);
            if self.obj().current_state() >= gstreamer::State::Paused {
                self.start_run();
            }
        }

        fn start_run(&self) {
            let mut state = lock(&self.state);
            if state.run.is_some() {
                return;
            }
            let Some(shared) = state.shared.clone() else {
                return;
            };
            let stop = Arc::new(AtomicBool::new(false));
            state.run = Some(stop.clone());
            if state.exposed {
                for track in &state.tracks {
                    lock(&track.feed).restart();
                }
                state.feeders = spawn_feeders(&shared, &state.tracks, &stop);
                return;
            }
            let weak = self.obj().downgrade();
            let spawned = std::thread::Builder::new()
                .name("MseSrcController".to_owned())
                .spawn(move || run_controller(weak, shared, stop));
            if let Err(error) = spawned {
                gstreamer::error!(CAT, imp = self, "can't spawn controller: {error}");
            }
        }

        /// Seeks every track, as a demuxer would: decodebin3 forwards a seek
        /// to one input only. Copies of the same seek arriving on other pads
        /// are dropped.
        fn seek_all(&self, event: gstreamer::Event) -> bool {
            let appsrcs: Vec<_> = {
                let mut state = lock(&self.state);
                if state.last_seek == Some(event.seqnum()) {
                    return true;
                }
                state.last_seek = Some(event.seqnum());
                state
                    .tracks
                    .iter()
                    .map(|track| track.appsrc.clone())
                    .collect()
            };
            gstreamer::debug!(
                CAT,
                imp = self,
                "seeking {} tracks: {event:?}",
                appsrcs.len()
            );
            let mut handled = false;
            for appsrc in appsrcs {
                handled |= appsrc.send_event(event.clone());
            }
            handled
        }

        fn stop_run(&self) {
            let (run, feeders, shared) = {
                let mut state = lock(&self.state);
                (
                    state.run.take(),
                    std::mem::take(&mut state.feeders),
                    state.shared.clone(),
                )
            };
            let Some(run) = run else {
                return;
            };
            run.store(true, Ordering::Release);
            if let Some(shared) = shared {
                shared.notify();
            }
            for feeder in feeders {
                let _ = feeder.join();
            }
        }

        /// Creates the appsrcs and ghost pads. Runs on the controller thread.
        fn expose(&self, tracks: Vec<(TrackRef, TrackInfo)>, shared: &Arc<MseShared>) {
            let obj = self.obj();
            let duration = shared
                .lock()
                .duration()
                .filter(|duration| *duration != Time::MAX)
                .and_then(|duration| u64::try_from(duration).ok());
            // Name, caps and GstStream of every track we can expose.
            let (mut videos, mut audios) = (0u32, 0u32);
            let tracks: Vec<_> = tracks
                .into_iter()
                .filter_map(|(track_ref, info)| {
                    let Some(caps) = caps_for_track(&info) else {
                        gstreamer::warning!(
                            CAT,
                            imp = self,
                            "no caps for {:?}, skipped",
                            info.codec
                        );
                        return None;
                    };
                    let (template, name, stream_type) = match info.kind {
                        TrackKind::Video => {
                            videos += 1;
                            (
                                "video_%u",
                                format!("video_{}", videos - 1),
                                gstreamer::StreamType::VIDEO,
                            )
                        },
                        TrackKind::Audio => {
                            audios += 1;
                            (
                                "audio_%u",
                                format!("audio_{}", audios - 1),
                                gstreamer::StreamType::AUDIO,
                            )
                        },
                    };
                    let stream_id = format!(
                        "servomse/{name}-{}-{}",
                        track_ref.source_buffer, track_ref.track_id
                    );
                    let stream = gstreamer::Stream::new(
                        Some(&stream_id),
                        Some(&caps),
                        stream_type,
                        gstreamer::StreamFlags::empty(),
                    );
                    Some((track_ref, caps, template, name, stream_id, stream))
                })
                .collect();
            let mut created = Vec::new();
            for (track_ref, caps, template, name, stream_id, stream) in tracks {
                let appsrc = gstreamer_app::AppSrc::builder()
                    .name(format!("mse_{name}"))
                    .caps(&caps)
                    .format(gstreamer::Format::Time)
                    .is_live(false)
                    .stream_type(gstreamer_app::AppStreamType::Seekable)
                    .max_bytes(MAX_APPSRC_BYTES)
                    .block(false)
                    .automatic_eos(false)
                    .build();
                if let Some(duration) = duration
                    && appsrc.find_property("duration").is_some()
                {
                    appsrc.set_property("duration", duration);
                }
                let track = Arc::new(Track {
                    track: track_ref,
                    appsrc: appsrc.clone(),
                    feed: Mutex::new(FeedState::new()),
                    push: Mutex::new(()),
                });
                install_callbacks(&track, shared);

                let Some(src_pad) = appsrc.static_pad("src") else {
                    continue;
                };
                let group_id = self.group_id;
                // decodebin3 links an already parsed input only once it knows
                // the input's stream collection, which parsebin would send.
                // Like parsebin, send one per input; decodebin3 merges them.
                let collection = gstreamer::StreamCollection::builder(Some(&stream_id))
                    .stream(stream.clone())
                    .build();
                src_pad.add_probe(
                    gstreamer::PadProbeType::EVENT_DOWNSTREAM,
                    move |pad, info| {
                        let Some(gstreamer::PadProbeData::Event(event)) = &info.data else {
                            return gstreamer::PadProbeReturn::Ok;
                        };
                        if let gstreamer::EventView::Caps(_) = event.view()
                            && pad
                                .sticky_event::<gstreamer::event::StreamCollection>(0)
                                .is_none()
                        {
                            // Sticky events go out in type order: the collection
                            // follows the segment, before the first buffer.
                            let _ = pad.store_sticky_event(
                                &gstreamer::event::StreamCollection::new(&collection),
                            );
                        }
                        if let gstreamer::EventView::StreamStart(start) = event.view() {
                            let event = gstreamer::event::StreamStart::builder(&stream_id)
                                .group_id(group_id)
                                .flags(start.stream_flags())
                                .stream(stream.clone())
                                .seqnum(event.seqnum())
                                .build();
                            info.data = Some(gstreamer::PadProbeData::Event(event));
                        }
                        gstreamer::PadProbeReturn::Ok
                    },
                );

                if let Err(error) = obj.add(&appsrc) {
                    gstreamer::warning!(CAT, imp = self, "can't add appsrc: {error}");
                    continue;
                }
                let Some(templ) = obj.pad_template(template) else {
                    continue;
                };
                let weak_shared = Arc::downgrade(shared);
                let ghost = gstreamer::GhostPad::builder_from_template(&templ)
                    .name(name.as_str())
                    .query_function(move |pad, parent, query| {
                        duration_query(&weak_shared, query)
                            .unwrap_or_else(|| gstreamer::Pad::query_default(pad, parent, query))
                    })
                    .event_function(|pad, parent, event| {
                        if let gstreamer::EventView::Seek(_) = event.view()
                            && let Some(element) = parent
                                .and_then(|parent| parent.downcast_ref::<super::ServoMseSrc>())
                        {
                            return element.imp().seek_all(event);
                        }
                        gstreamer::Pad::event_default(pad, parent, event)
                    })
                    .build();
                if let Err(error) = ghost.set_target(Some(&src_pad)) {
                    gstreamer::warning!(CAT, imp = self, "can't target ghost pad: {error}");
                    continue;
                }
                let _ = ghost.set_active(true);
                if let Err(error) = obj.add_pad(&ghost) {
                    gstreamer::warning!(CAT, imp = self, "can't add pad: {error}");
                    continue;
                }
                gstreamer::debug!(CAT, imp = self, "exposed {name} with {caps:?}");
                created.push(track);
            }
            obj.no_more_pads();
            // Start the appsrcs only once every pad is exposed: urisourcebin
            // links them after `no-more-pads`.
            for track in &created {
                if let Err(error) = track.appsrc.sync_state_with_parent() {
                    gstreamer::warning!(CAT, imp = self, "can't sync appsrc state: {error}");
                }
            }

            let mut state = lock(&self.state);
            state.tracks = created;
            state.exposed = true;
            if let Some(stop) = state.run.clone()
                && !stop.load(Ordering::Acquire)
            {
                state.feeders = spawn_feeders(shared, &state.tracks, &stop);
            }
        }
    }

    fn run_controller(
        element: glib::WeakRef<super::ServoMseSrc>,
        shared: Arc<MseShared>,
        stop: Arc<AtomicBool>,
    ) {
        let tracks = {
            let mut engine = shared.lock();
            loop {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                if engine.all_init_segments_received() {
                    let tracks = engine.tracks();
                    if !tracks.is_empty() {
                        break tracks;
                    }
                }
                engine = shared.wait(engine);
            }
        };
        if let Some(element) = element.upgrade() {
            element.imp().expose(tracks, &shared);
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ServoMseSrc {
        const NAME: &'static str = "ServoMseSrc";
        type Type = super::ServoMseSrc;
        type ParentType = gstreamer::Bin;
        type Interfaces = (gstreamer::URIHandler,);

        fn new() -> Self {
            ServoMseSrc {
                state: Mutex::new(State::default()),
                group_id: gstreamer::GroupId::next(),
            }
        }
    }

    impl ObjectImpl for ServoMseSrc {
        fn constructed(&self) {
            self.parent_constructed();
            self.obj()
                .set_element_flags(gstreamer::ElementFlags::SOURCE);
        }

        fn dispose(&self) {
            self.stop_run();
        }
    }

    impl GstObjectImpl for ServoMseSrc {}

    impl ElementImpl for ServoMseSrc {
        fn metadata() -> Option<&'static gstreamer::subclass::ElementMetadata> {
            static ELEMENT_METADATA: LazyLock<gstreamer::subclass::ElementMetadata> =
                LazyLock::new(|| {
                    gstreamer::subclass::ElementMetadata::new(
                        "Servo Media Source Extensions source",
                        "Source/Audio/Video",
                        "Feeds coded frames of a MediaSource to the player",
                        "Servo developers",
                    )
                });
            Some(&*ELEMENT_METADATA)
        }

        fn pad_templates() -> &'static [gstreamer::PadTemplate] {
            static PAD_TEMPLATES: LazyLock<Vec<gstreamer::PadTemplate>> = LazyLock::new(|| {
                let caps = gstreamer::Caps::new_any();
                ["video_%u", "audio_%u"]
                    .into_iter()
                    .filter_map(|name| {
                        gstreamer::PadTemplate::new(
                            name,
                            gstreamer::PadDirection::Src,
                            gstreamer::PadPresence::Sometimes,
                            &caps,
                        )
                        .ok()
                    })
                    .collect()
            });
            PAD_TEMPLATES.as_ref()
        }

        fn change_state(
            &self,
            transition: gstreamer::StateChange,
        ) -> Result<gstreamer::StateChangeSuccess, gstreamer::StateChangeError> {
            if transition == gstreamer::StateChange::PausedToReady {
                self.stop_run();
            }
            let result = self.parent_change_state(transition)?;
            if transition == gstreamer::StateChange::ReadyToPaused {
                self.start_run();
            }
            Ok(result)
        }
    }

    impl BinImpl for ServoMseSrc {}

    impl URIHandlerImpl for ServoMseSrc {
        const URI_TYPE: gstreamer::URIType = gstreamer::URIType::Src;

        fn protocols() -> &'static [&'static str] {
            &["servomse"]
        }

        fn uri(&self) -> Option<String> {
            Some("servomse://".to_owned())
        }

        fn set_uri(&self, uri: &str) -> Result<(), glib::Error> {
            if let Ok(parsed) = Url::parse(uri)
                && parsed.scheme() == "servomse"
            {
                return Ok(());
            }
            Err(glib::Error::new(
                gstreamer::URIError::BadUri,
                &format!("Invalid URI '{uri}'"),
            ))
        }
    }
}

glib::wrapper! {
    pub struct ServoMseSrc(ObjectSubclass<imp::ServoMseSrc>)
        @extends gstreamer::Bin, gstreamer::Element, gstreamer::Object,
        @implements gstreamer::URIHandler;
}

impl ServoMseSrc {
    /// Hands the element the engine it reads from. Called by the player in
    /// playbin's `source-setup`.
    pub fn set_shared(&self, shared: Arc<MseShared>) {
        self.imp().set_shared(shared);
    }
}

/// Registers `servomsesrc` (idempotent).
pub fn register_servo_mse_src() -> Result<(), glib::BoolError> {
    gstreamer::Element::register(
        None,
        "servomsesrc",
        gstreamer::Rank::NONE,
        ServoMseSrc::static_type(),
    )
}
