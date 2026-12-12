/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Source buffers and track buffers: the MSE "coded frame processing",
//! "coded frame removal" and "coded frame eviction" algorithms.
//!
//! API CONTRACT (shared with the GStreamer backend and the player): the
//! signatures in this file are fixed; bodies may change.
//!
//! Implementation notes:
//! - Frames with a duration of 0 (WebM blocks may not carry one) get the
//!   distance to the next frame of the same track in the same parser batch
//!   (decode timestamp difference, else presentation timestamp difference);
//!   failing that, the last known frame duration of the track; failing that,
//!   1/30 s for video and 20 ms for audio.
//! - Buffered ranges join gaps smaller than twice the duration of the frames
//!   on either side of the gap (at least 1 ms), so rounding in container
//!   timestamps does not show up as holes.
//! - Eviction keeps a byte budget per source buffer: 150 MiB if it has a
//!   video track (or has no track yet), 12 MiB for audio-only ones. It first
//!   drops whole GOPs from the start up to 30 s before the current time,
//!   then whole GOPs from the end that start at least 10 s after the current
//!   time; the GOP containing the current time is never removed.
//! - When a removal or eviction drops the frame that the next append would
//!   continue from, the track's "need random access point" flag is set so
//!   that frames depending on the removed ones are not buffered.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use log::warn;

use crate::mime::{self, ParsedType};
use crate::{
    ByteStreamParser, CodedFrame, InitSegment, NANOS_PER_SECOND, ParseError, ParseEvent, Time,
    TrackInfo, TrackKind,
};

/// Identifies a source buffer inside one [`MediaSourceEngine`].
pub type SourceBufferId = u32;

/// `SourceBuffer.mode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AppendMode {
    #[default]
    Segments,
    Sequence,
}

/// Identifies a track across all source buffers of an engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TrackRef {
    pub source_buffer: SourceBufferId,
    /// [`TrackInfo::id`].
    pub track_id: u32,
}

/// Result of one successful `append`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AppendOutcome {
    /// Set when this append completed an initialization segment (the first
    /// one, or a later one). The DOM runs the "initialization segment
    /// received" algorithm with it.
    pub init_segments: Vec<InitSegment>,
    /// `SourceBuffer.buffered` after the append.
    pub buffered: Vec<(Time, Time)>,
    /// `SourceBuffer.timestampOffset` after the append (it changes in
    /// `sequence` mode and with WebM/MP4 timestamp handling).
    pub timestamp_offset: Time,
    /// Highest presentation end time over all track buffers of this source
    /// buffer, if any frame is buffered. The DOM uses it to grow
    /// `MediaSource.duration` (MSE "coded frame processing" step 5).
    pub highest_end_time: Option<Time>,
    /// Whether any coded frame was added.
    pub added_frames: bool,
}

/// Errors of engine operations other than parsing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineError {
    /// Type not supported (`NotSupportedError`).
    NotSupported,
    /// Unknown source buffer id.
    UnknownSourceBuffer,
    /// The bytes are not a valid stream (`append error`).
    Parse(ParseError),
    /// The buffer is full even after eviction (`QuotaExceededError`).
    QuotaExceeded,
}

const MICROSECOND: Time = 1_000;
const MILLISECOND: Time = 1_000_000;
const DEFAULT_VIDEO_FRAME_DURATION: Time = NANOS_PER_SECOND / 30;
const DEFAULT_AUDIO_FRAME_DURATION: Time = 20 * MILLISECOND;
/// Byte budget of a source buffer with a video track (or no track yet).
const VIDEO_BUDGET: usize = 150 * 1024 * 1024;
/// Byte budget of an audio-only source buffer.
const AUDIO_BUDGET: usize = 12 * 1024 * 1024;
/// Eviction keeps at least this much data before the current time.
const BACK_BUFFER_KEEP: Time = 30 * NANOS_PER_SECOND;
/// Eviction keeps at least this much data after the current time.
const FORWARD_MARGIN: Time = 10 * NANOS_PER_SECOND;

/// The coded frames of one track, in decode order.
///
/// Frames already have `timestampOffset` applied: `pts`/`dts` are
/// presentation-timeline values.
#[derive(Clone, Debug)]
pub struct TrackBuffer {
    pub info: TrackInfo,
    frames: Vec<Arc<CodedFrame>>,
}

impl TrackBuffer {
    pub fn new(info: TrackInfo) -> Self {
        TrackBuffer {
            info,
            frames: Vec::new(),
        }
    }

    /// All buffered frames, in decode order (non-decreasing `dts`).
    pub fn frames(&self) -> &[Arc<CodedFrame>] {
        &self.frames
    }

    /// Buffered presentation ranges `[start, end)` of this track, merged
    /// (gaps smaller than a frame are not holes), sorted.
    ///
    /// A gap is joined when it is shorter than twice the longer of the two
    /// frame durations around it (at least 1 ms).
    pub fn buffered(&self) -> Vec<(Time, Time)> {
        let mut intervals: Vec<(Time, Time)> = self
            .frames
            .iter()
            .map(|f| (f.pts, f.pts.saturating_add(f.duration.max(0))))
            .collect();
        intervals.sort_unstable();
        let mut out = Vec::new();
        // (start, end, duration of the frame that set `end`)
        let mut current: Option<(Time, Time, Time)> = None;
        for (start, end) in intervals {
            let duration = end.saturating_sub(start);
            match current.as_mut() {
                Some((cur_start, cur_end, cur_duration)) => {
                    let tolerance = (*cur_duration)
                        .max(duration)
                        .max(MILLISECOND)
                        .saturating_mul(2);
                    if start.saturating_sub(*cur_end) < tolerance {
                        if end > *cur_end {
                            *cur_end = end;
                            *cur_duration = duration;
                        }
                    } else {
                        out.push((*cur_start, *cur_end));
                        current = Some((start, end, duration));
                    }
                },
                None => current = Some((start, end, duration)),
            }
        }
        if let Some((start, end, _)) = current {
            out.push((start, end));
        }
        out
    }

    /// Index (decode order) of the frame a decoder must start from to
    /// present `time`: the last keyframe whose `pts <= time`. If `time` is
    /// before every keyframe, the first keyframe. `None` if the track holds
    /// no keyframe.
    pub fn seek_index(&self, time: Time) -> Option<usize> {
        // Presentation order of keyframes may differ from decode order with
        // unusual streams, so scan rather than binary search on `pts`.
        let mut first_keyframe = None;
        for (i, frame) in self.frames.iter().enumerate().rev() {
            if frame.keyframe {
                if frame.pts <= time {
                    return Some(i);
                }
                first_keyframe = Some(i);
            }
        }
        first_keyframe
    }

    /// Index of the first frame whose `dts` is greater than `dts`, i.e. where
    /// a feeder that last pushed a frame with that `dts` continues. Equal to
    /// `frames().len()` if there is none yet.
    pub fn index_after_dts(&self, dts: Time) -> usize {
        self.frames.partition_point(|f| f.dts <= dts)
    }

    /// Index of the last keyframe in decode order whose `pts <= time`.
    fn last_keyframe_at_or_before(&self, time: Time) -> Option<usize> {
        self.frames
            .iter()
            .rposition(|f| f.keyframe && f.pts <= time)
    }

    fn byte_size(&self) -> usize {
        bytes_of(&self.frames)
    }

    fn highest_end(&self) -> Option<Time> {
        self.frames
            .iter()
            .map(|f| f.pts.saturating_add(f.duration))
            .max()
    }
}

fn bytes_of(frames: &[Arc<CodedFrame>]) -> usize {
    frames
        .iter()
        .fold(0usize, |acc, f| acc.saturating_add(f.data.len()))
}

/// A track buffer plus the coded frame processing state the spec keeps per
/// track.
struct TrackState {
    buffer: TrackBuffer,
    last_decode_timestamp: Option<Time>,
    last_frame_duration: Option<Time>,
    highest_end_timestamp: Option<Time>,
    need_random_access_point: bool,
    /// Last non-zero frame duration seen, kept across coded frame groups;
    /// used to derive durations of frames that come without one.
    typical_duration: Option<Time>,
}

impl TrackState {
    fn new(info: TrackInfo) -> Self {
        TrackState {
            buffer: TrackBuffer::new(info),
            last_decode_timestamp: None,
            last_frame_duration: None,
            highest_end_timestamp: None,
            need_random_access_point: true,
            typical_duration: None,
        }
    }

    fn reset_group(&mut self) {
        self.last_decode_timestamp = None;
        self.last_frame_duration = None;
        self.highest_end_timestamp = None;
        self.need_random_access_point = true;
    }

    /// Removes the `marked` frames and every frame after them in decode
    /// order up to the next keyframe ("remove all possible decoding
    /// dependencies"). With `guard_next_append`, a removal that reaches the
    /// frame the next append continues from sets the need random access
    /// point flag. Returns whether anything was removed.
    fn remove_with_dependencies(&mut self, mut marked: Vec<bool>, guard_next_append: bool) -> bool {
        let mut in_dependency = false;
        let mut any = false;
        for (i, frame) in self.buffer.frames.iter().enumerate() {
            let is_marked = marked.get(i).copied().unwrap_or(false);
            if is_marked {
                in_dependency = true;
                any = true;
            } else if frame.keyframe {
                in_dependency = false;
            } else if in_dependency && let Some(m) = marked.get_mut(i) {
                *m = true;
            }
        }
        if !any {
            return false;
        }
        self.apply_removal(&marked, guard_next_append);
        true
    }

    fn apply_removal(&mut self, marked: &[bool], guard_next_append: bool) {
        if guard_next_append && let Some(last) = self.last_decode_timestamp {
            let hits_last = self
                .buffer
                .frames
                .iter()
                .zip(marked)
                .any(|(f, m)| *m && f.dts >= last);
            if hits_last {
                self.need_random_access_point = true;
            }
        }
        let frames = std::mem::take(&mut self.buffer.frames);
        self.buffer.frames = frames
            .into_iter()
            .enumerate()
            .filter(|(i, _)| !marked.get(*i).copied().unwrap_or(false))
            .map(|(_, f)| f)
            .collect();
    }

    fn default_duration(&self) -> Time {
        match self.buffer.info.kind {
            TrackKind::Video => DEFAULT_VIDEO_FRAME_DURATION,
            TrackKind::Audio => DEFAULT_AUDIO_FRAME_DURATION,
        }
    }
}

/// One `SourceBuffer`.
struct SourceBuffer {
    parsed: ParsedType,
    parser: Box<dyn ByteStreamParser>,
    mode: AppendMode,
    timestamp_offset: Time,
    append_window_start: Time,
    append_window_end: Time,
    group_start_timestamp: Option<Time>,
    group_end_timestamp: Time,
    first_init_segment_received: bool,
    /// Sorted by track id.
    tracks: Vec<TrackState>,
}

impl SourceBuffer {
    fn new(parsed: ParsedType, parser: Box<dyn ByteStreamParser>) -> Self {
        SourceBuffer {
            parsed,
            parser,
            mode: AppendMode::Segments,
            timestamp_offset: 0,
            append_window_start: 0,
            append_window_end: i64::MAX,
            group_start_timestamp: None,
            group_end_timestamp: 0,
            first_init_segment_received: false,
            tracks: Vec::new(),
        }
    }

    /// "Reset parser state".
    fn reset_parser_state(&mut self) {
        for track in &mut self.tracks {
            track.reset_group();
        }
        if self.mode == AppendMode::Sequence {
            self.group_start_timestamp = Some(self.group_end_timestamp);
        }
        self.parser.reset();
    }

    /// The engine part of "initialization segment received".
    fn init_segment_received(&mut self, init: &InitSegment) -> Result<(), ParseError> {
        if init.tracks.is_empty() {
            return Err(ParseError(
                "initialization segment without tracks".to_owned(),
            ));
        }
        for (i, track) in init.tracks.iter().enumerate() {
            if track.codec.kind() != track.kind {
                return Err(ParseError(format!(
                    "track {} kind does not match its codec",
                    track.id
                )));
            }
            if !mime::codec_allowed_in(self.parsed.format, track.codec) {
                return Err(ParseError(format!(
                    "codec {:?} not allowed in this byte stream format",
                    track.codec
                )));
            }
            if self.parsed.top_level == TrackKind::Audio && track.kind == TrackKind::Video {
                return Err(ParseError("video track in an audio type".to_owned()));
            }
            if !self.parsed.codecs.is_empty() && !self.parsed.codecs.contains(&track.codec) {
                return Err(ParseError(format!(
                    "codec {:?} not listed in the source buffer type",
                    track.codec
                )));
            }
            if init.tracks[..i].iter().any(|t| t.id == track.id) {
                return Err(ParseError(format!("duplicate track id {}", track.id)));
            }
        }

        if self.first_init_segment_received {
            if init.tracks.len() != self.tracks.len() {
                return Err(ParseError(
                    "initialization segment changes the number of tracks".to_owned(),
                ));
            }
            for track in &init.tracks {
                let matches = self
                    .tracks
                    .iter()
                    .any(|t| t.buffer.info.id == track.id && t.buffer.info.kind == track.kind);
                if !matches {
                    return Err(ParseError(format!(
                        "initialization segment track {} does not match the first one",
                        track.id
                    )));
                }
            }
            for track in &init.tracks {
                if let Some(state) = self
                    .tracks
                    .iter_mut()
                    .find(|t| t.buffer.info.id == track.id)
                {
                    state.buffer.info = track.clone();
                    state.need_random_access_point = true;
                }
            }
        } else {
            let mut tracks: Vec<TrackState> =
                init.tracks.iter().cloned().map(TrackState::new).collect();
            tracks.sort_by_key(|t| t.buffer.info.id);
            self.tracks = tracks;
            self.first_init_segment_received = true;
        }
        Ok(())
    }

    /// Coded frame processing for one parser batch. Returns whether any
    /// frame was added.
    fn process_frames(&mut self, frames: Vec<CodedFrame>) -> bool {
        // Derive missing durations from the next frame of the same track.
        let mut durations = vec![0; frames.len()];
        let mut next: HashMap<u32, (Time, Time)> = HashMap::new();
        for (i, frame) in frames.iter().enumerate().rev() {
            let mut duration = frame.duration.max(0);
            if duration == 0
                && let Some(&(next_pts, next_dts)) = next.get(&frame.track_id)
            {
                let by_dts = next_dts.saturating_sub(frame.dts);
                let by_pts = next_pts.saturating_sub(frame.pts);
                duration = if by_dts > 0 { by_dts } else { by_pts.max(0) };
            }
            if let Some(d) = durations.get_mut(i) {
                *d = duration;
            }
            next.insert(frame.track_id, (frame.pts, frame.dts));
        }

        let mut added = false;
        for (frame, duration) in frames.into_iter().zip(durations) {
            added |= self.process_frame(frame, duration);
        }
        added
    }

    /// Coded frame processing steps for one frame.
    fn process_frame(&mut self, frame: CodedFrame, duration: Time) -> bool {
        let Some(ti) = self
            .tracks
            .iter()
            .position(|t| t.buffer.info.id == frame.track_id)
        else {
            warn!("MSE: dropping a frame for unknown track {}", frame.track_id);
            return false;
        };
        let duration = if duration > 0 {
            duration
        } else {
            let track = &self.tracks[ti];
            track
                .typical_duration
                .unwrap_or_else(|| track.default_duration())
        };

        // Loop top.
        let (pts, dts) = loop {
            // The "generate timestamps flag" is always false: MP4 and WebM
            // carry their own timestamps.
            let mut pts = frame.pts;
            let mut dts = frame.dts;

            if self.mode == AppendMode::Sequence
                && let Some(group_start) = self.group_start_timestamp.take()
            {
                self.timestamp_offset = group_start.saturating_sub(pts);
                self.group_end_timestamp = group_start;
                for track in &mut self.tracks {
                    track.need_random_access_point = true;
                }
            }

            if self.timestamp_offset != 0 {
                pts = pts.saturating_add(self.timestamp_offset);
                dts = dts.saturating_add(self.timestamp_offset);
            }

            let track = &self.tracks[ti];
            if let (Some(last_dts), Some(last_duration)) =
                (track.last_decode_timestamp, track.last_frame_duration)
                && (dts < last_dts
                    || dts.saturating_sub(last_dts) > last_duration.saturating_mul(2))
            {
                match self.mode {
                    AppendMode::Segments => self.group_end_timestamp = pts,
                    AppendMode::Sequence => {
                        self.group_start_timestamp = Some(self.group_end_timestamp)
                    },
                }
                for track in &mut self.tracks {
                    track.reset_group();
                }
                continue;
            }
            break (pts, dts);
        };

        let frame_end = pts.saturating_add(duration);

        // Append window.
        if pts < self.append_window_start || frame_end > self.append_window_end {
            self.tracks[ti].need_random_access_point = true;
            return false;
        }

        let track = &mut self.tracks[ti];
        if track.need_random_access_point {
            if !frame.keyframe {
                return false;
            }
            track.need_random_access_point = false;
        }

        let frame_count = track.buffer.frames.len();
        let mut marked = vec![false; frame_count];

        // Overlap with the frame the new one starts inside of (video only).
        if track.last_decode_timestamp.is_none() && track.buffer.info.kind == TrackKind::Video {
            let overlapped = track
                .buffer
                .frames
                .iter()
                .position(|f| f.pts <= pts && pts < f.pts.saturating_add(f.duration));
            if let Some(i) = overlapped {
                let remove_window = track.buffer.frames[i].pts.saturating_add(MICROSECOND);
                if pts < remove_window {
                    marked[i] = true;
                }
            }
        }

        // Remove existing frames the new one replaces.
        let remove_from = match track.highest_end_timestamp {
            None => Some(pts),
            Some(highest_end) if highest_end <= pts => Some(highest_end),
            Some(_) => None,
        };
        if let Some(from) = remove_from {
            for (m, f) in marked.iter_mut().zip(&track.buffer.frames) {
                if f.pts >= from && f.pts < frame_end {
                    *m = true;
                }
            }
        }
        track.remove_with_dependencies(marked, false);

        // Insert keeping decode order.
        let index = track.buffer.frames.partition_point(|f| f.dts <= dts);
        track.buffer.frames.insert(
            index,
            Arc::new(CodedFrame {
                pts,
                dts,
                duration,
                ..frame
            }),
        );

        track.last_decode_timestamp = Some(dts);
        track.last_frame_duration = Some(duration);
        track.typical_duration = Some(duration);
        track.highest_end_timestamp = Some(
            track
                .highest_end_timestamp
                .map_or(frame_end, |h| h.max(frame_end)),
        );
        if frame_end > self.group_end_timestamp {
            self.group_end_timestamp = frame_end;
        }
        true
    }

    /// `SourceBuffer.buffered`.
    fn buffered(&self, ended: bool) -> Vec<(Time, Time)> {
        intersect_all(
            self.tracks.iter().map(|t| t.buffer.buffered()).collect(),
            ended,
        )
    }

    fn byte_size(&self) -> usize {
        self.tracks
            .iter()
            .fold(0usize, |acc, t| acc.saturating_add(t.buffer.byte_size()))
    }

    fn highest_end(&self) -> Option<Time> {
        self.tracks
            .iter()
            .filter_map(|t| t.buffer.highest_end())
            .max()
    }

    fn budget(&self, video_budget: usize, audio_budget: usize) -> usize {
        if self.tracks.is_empty()
            || self
                .tracks
                .iter()
                .any(|t| t.buffer.info.kind == TrackKind::Video)
        {
            video_budget
        } else {
            audio_budget
        }
    }

    /// Frames each track would lose if eviction removed everything before
    /// the last keyframe at or before `boundary`.
    fn front_cut(&self, boundary: Time) -> Vec<usize> {
        self.tracks
            .iter()
            .map(|t| t.buffer.last_keyframe_at_or_before(boundary).unwrap_or(0))
            .collect()
    }

    /// For each track, the index from which eviction would truncate if it
    /// removed every GOP starting at or after `boundary` that follows the
    /// GOP containing `current_time`.
    fn back_cut(&self, current_time: Time, boundary: Time) -> Vec<usize> {
        self.tracks
            .iter()
            .map(|t| {
                let frames = &t.buffer.frames;
                let Some(current) = t.buffer.seek_index(current_time) else {
                    return frames.len();
                };
                frames
                    .iter()
                    .enumerate()
                    .skip(current.saturating_add(1))
                    .find(|(_, f)| f.keyframe && f.pts >= boundary)
                    .map_or(frames.len(), |(i, _)| i)
            })
            .collect()
    }

    /// Drops whole GOPs from the start (keyframes at or before `cut`) until
    /// `needed` bytes are freed or nothing more may go. Returns the bytes
    /// freed.
    fn evict_front(&mut self, cut: Time, needed: usize) -> usize {
        let mut bounds: Vec<Time> = self
            .tracks
            .iter()
            .flat_map(|t| t.buffer.frames.iter())
            .filter(|f| f.keyframe && f.pts <= cut)
            .map(|f| f.pts)
            .collect();
        bounds.sort_unstable();
        bounds.dedup();
        let freed_at = |b: Time| -> usize {
            self.front_cut(b)
                .iter()
                .zip(&self.tracks)
                .fold(0usize, |acc, (&n, t)| {
                    acc.saturating_add(bytes_of(&t.buffer.frames[..n]))
                })
        };
        let pick = bounds.partition_point(|&b| freed_at(b) < needed);
        let Some(&boundary) = bounds.get(pick).or(bounds.last()) else {
            return 0;
        };
        let cuts = self.front_cut(boundary);
        let mut freed = 0usize;
        for (track, n) in self.tracks.iter_mut().zip(cuts) {
            if n == 0 {
                continue;
            }
            let mut marked = vec![false; track.buffer.frames.len()];
            for m in marked.iter_mut().take(n) {
                *m = true;
            }
            freed = freed.saturating_add(bytes_of(&track.buffer.frames[..n]));
            track.apply_removal(&marked, true);
        }
        freed
    }

    /// Drops whole GOPs from the end (keyframes at or after `limit`, never
    /// the GOP containing `current_time`) until `needed` bytes are freed or
    /// nothing more may go. Returns the bytes freed.
    fn evict_back(&mut self, current_time: Time, limit: Time, needed: usize) -> usize {
        let mut bounds: Vec<Time> = self
            .tracks
            .iter()
            .flat_map(|t| t.buffer.frames.iter())
            .filter(|f| f.keyframe && f.pts >= limit)
            .map(|f| f.pts)
            .collect();
        bounds.sort_unstable();
        bounds.dedup();
        let freed_at = |b: Time| -> usize {
            self.back_cut(current_time, b)
                .iter()
                .zip(&self.tracks)
                .fold(0usize, |acc, (&n, t)| {
                    acc.saturating_add(bytes_of(&t.buffer.frames[n..]))
                })
        };
        // Freed bytes shrink as the boundary grows: take the latest boundary
        // that frees enough, else the earliest one.
        let pick = bounds.partition_point(|&b| freed_at(b) >= needed);
        let boundary = match pick.checked_sub(1) {
            Some(i) => bounds.get(i),
            None => bounds.first(),
        };
        let Some(&boundary) = boundary else {
            return 0;
        };
        let cuts = self.back_cut(current_time, boundary);
        let mut freed = 0usize;
        for (track, n) in self.tracks.iter_mut().zip(cuts) {
            let len = track.buffer.frames.len();
            if n >= len {
                continue;
            }
            let mut marked = vec![false; len];
            for m in marked.iter_mut().skip(n) {
                *m = true;
            }
            freed = freed.saturating_add(bytes_of(&track.buffer.frames[n..]));
            track.apply_removal(&marked, true);
        }
        freed
    }
}

/// Intersection of two sorted lists of disjoint ranges.
fn intersect(a: &[(Time, Time)], b: &[(Time, Time)]) -> Vec<(Time, Time)> {
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let start = a[i].0.max(b[j].0);
        let end = a[i].1.min(b[j].1);
        if start < end {
            out.push((start, end));
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

/// The MSE buffered computation: start from `[0, highest end time]`, and
/// intersect it with each list of ranges; when `ended`, the last range of
/// each list is first extended to the highest end time.
fn intersect_all(lists: Vec<Vec<(Time, Time)>>, ended: bool) -> Vec<(Time, Time)> {
    let Some(highest_end) = lists.iter().filter_map(|r| r.last().map(|l| l.1)).max() else {
        return Vec::new();
    };
    let mut result = vec![(0, highest_end)];
    for mut ranges in lists {
        if ended && let Some(last) = ranges.last_mut() {
            last.1 = highest_end;
        }
        result = intersect(&result, &ranges);
    }
    result
}

/// All source buffers of one `MediaSource`.
///
/// Thread-safety is the owner's business (the player keeps it in a
/// `Mutex`). [`MediaSourceEngine::generation`] changes whenever track
/// buffers change, so readers on other threads can notice new data.
pub struct MediaSourceEngine {
    source_buffers: BTreeMap<SourceBufferId, SourceBuffer>,
    next_id: SourceBufferId,
    duration: Option<Time>,
    ended: bool,
    generation: u64,
    video_budget: usize,
    audio_budget: usize,
}

impl Default for MediaSourceEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaSourceEngine {
    pub fn new() -> Self {
        MediaSourceEngine {
            source_buffers: BTreeMap::new(),
            next_id: 0,
            duration: None,
            ended: false,
            generation: 0,
            video_budget: VIDEO_BUDGET,
            audio_budget: AUDIO_BUDGET,
        }
    }

    fn bump(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    /// `addSourceBuffer(type)`. `type_` is checked with [`crate::mime::parse_type`].
    pub fn add_source_buffer(&mut self, type_: &str) -> Result<SourceBufferId, EngineError> {
        let parsed = mime::parse_type(type_).ok_or(EngineError::NotSupported)?;
        let parser = crate::new_parser(parsed.format);
        Ok(self.insert_source_buffer(parsed, parser))
    }

    fn insert_source_buffer(
        &mut self,
        parsed: ParsedType,
        parser: Box<dyn ByteStreamParser>,
    ) -> SourceBufferId {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.source_buffers
            .insert(id, SourceBuffer::new(parsed, parser));
        self.bump();
        id
    }

    /// `removeSourceBuffer()`: drops the source buffer and its track buffers.
    pub fn remove_source_buffer(&mut self, id: SourceBufferId) {
        if self.source_buffers.remove(&id).is_some() {
            self.bump();
        }
    }

    /// `changeType(type)`: switches the byte stream parser for later appends.
    pub fn change_type(&mut self, id: SourceBufferId, type_: &str) -> Result<(), EngineError> {
        let parsed = mime::parse_type(type_).ok_or(EngineError::NotSupported)?;
        let sb = self
            .source_buffers
            .get_mut(&id)
            .ok_or(EngineError::UnknownSourceBuffer)?;
        sb.reset_parser_state();
        sb.parser = crate::new_parser(parsed.format);
        sb.parsed = parsed;
        self.bump();
        Ok(())
    }

    /// Runs the segment parser loop and coded frame processing on `data`.
    /// On `Err(EngineError::Parse)` the DOM runs the append error algorithm
    /// (the parser state is reset here).
    pub fn append(
        &mut self,
        id: SourceBufferId,
        data: &[u8],
    ) -> Result<AppendOutcome, EngineError> {
        let sb = self
            .source_buffers
            .get_mut(&id)
            .ok_or(EngineError::UnknownSourceBuffer)?;
        self.ended = false;
        self.generation = self.generation.wrapping_add(1);

        let events = match sb.parser.append(data) {
            Ok(events) => events,
            Err(error) => {
                sb.reset_parser_state();
                return Err(EngineError::Parse(error));
            },
        };

        let mut outcome = AppendOutcome::default();
        let mut failure = None;
        for event in events {
            match event {
                ParseEvent::InitSegment(init) => {
                    if let Err(error) = sb.init_segment_received(&init) {
                        failure = Some(error);
                        break;
                    }
                    outcome.init_segments.push(init);
                },
                ParseEvent::Frames(frames) => {
                    if !sb.first_init_segment_received {
                        failure = Some(ParseError(
                            "media segment before the first initialization segment".to_owned(),
                        ));
                        break;
                    }
                    outcome.added_frames |= sb.process_frames(frames);
                },
            }
        }
        if let Some(error) = failure {
            sb.reset_parser_state();
            return Err(EngineError::Parse(error));
        }

        outcome.buffered = sb.buffered(false);
        outcome.timestamp_offset = sb.timestamp_offset;
        outcome.highest_end_time = sb.highest_end();
        Ok(outcome)
    }

    /// "Coded frame eviction" before appending `incoming` bytes while the
    /// media element is at `current_time`. Returns `QuotaExceeded` if the
    /// buffer stays full.
    pub fn evict(
        &mut self,
        id: SourceBufferId,
        current_time: Time,
        incoming: usize,
    ) -> Result<(), EngineError> {
        let (video_budget, audio_budget) = (self.video_budget, self.audio_budget);
        let sb = self
            .source_buffers
            .get_mut(&id)
            .ok_or(EngineError::UnknownSourceBuffer)?;
        let budget = sb.budget(video_budget, audio_budget);
        let mut excess = sb
            .byte_size()
            .saturating_add(incoming)
            .saturating_sub(budget);
        if excess == 0 {
            return Ok(());
        }

        let mut freed = sb.evict_front(current_time.saturating_sub(BACK_BUFFER_KEEP), excess);
        excess = excess.saturating_sub(freed);
        if excess > 0 {
            let back = sb.evict_back(
                current_time,
                current_time.saturating_add(FORWARD_MARGIN),
                excess,
            );
            excess = excess.saturating_sub(back);
            freed = freed.saturating_add(back);
        }
        if freed > 0 {
            self.bump();
        }
        if excess > 0 {
            Err(EngineError::QuotaExceeded)
        } else {
            Ok(())
        }
    }

    /// `abort()` / "reset parser state".
    ///
    /// Only the parser state is reset: the DOM resets `appendWindowStart`
    /// and `appendWindowEnd` through [`Self::set_append_window`].
    pub fn abort(&mut self, id: SourceBufferId) {
        if let Some(sb) = self.source_buffers.get_mut(&id) {
            sb.reset_parser_state();
            self.bump();
        }
    }

    /// "Coded frame removal" of `[start, end)`. Returns the new `buffered`.
    pub fn remove(
        &mut self,
        id: SourceBufferId,
        start: Time,
        end: Time,
    ) -> Result<Vec<(Time, Time)>, EngineError> {
        let duration = self.duration.unwrap_or(i64::MAX);
        let sb = self
            .source_buffers
            .get_mut(&id)
            .ok_or(EngineError::UnknownSourceBuffer)?;
        for track in &mut sb.tracks {
            // Extend the removal to the next random access point at or after
            // `end`, or to the duration if there is none.
            let remove_end = track
                .buffer
                .frames
                .iter()
                .filter(|f| f.keyframe && f.pts >= end)
                .map(|f| f.pts)
                .min()
                .unwrap_or(duration.max(end));
            let marked = track
                .buffer
                .frames
                .iter()
                .map(|f| f.pts >= start && f.pts < remove_end)
                .collect();
            track.remove_with_dependencies(marked, true);
        }
        let buffered = sb.buffered(self.ended);
        self.bump();
        Ok(buffered)
    }

    pub fn set_mode(&mut self, id: SourceBufferId, mode: AppendMode) -> Result<(), EngineError> {
        let sb = self
            .source_buffers
            .get_mut(&id)
            .ok_or(EngineError::UnknownSourceBuffer)?;
        if mode == AppendMode::Sequence {
            sb.group_start_timestamp = Some(sb.group_end_timestamp);
        }
        sb.mode = mode;
        Ok(())
    }

    pub fn set_timestamp_offset(
        &mut self,
        id: SourceBufferId,
        offset: Time,
    ) -> Result<(), EngineError> {
        let sb = self
            .source_buffers
            .get_mut(&id)
            .ok_or(EngineError::UnknownSourceBuffer)?;
        sb.timestamp_offset = offset;
        if sb.mode == AppendMode::Sequence {
            sb.group_start_timestamp = Some(offset);
        }
        Ok(())
    }

    /// `appendWindowStart` / `appendWindowEnd` (`end` may be `i64::MAX` for +inf).
    pub fn set_append_window(
        &mut self,
        id: SourceBufferId,
        start: Time,
        end: Time,
    ) -> Result<(), EngineError> {
        let sb = self
            .source_buffers
            .get_mut(&id)
            .ok_or(EngineError::UnknownSourceBuffer)?;
        sb.append_window_start = start;
        sb.append_window_end = end;
        Ok(())
    }

    /// `SourceBuffer.buffered`: intersection of its track buffers' ranges.
    pub fn buffered(&self, id: SourceBufferId) -> Vec<(Time, Time)> {
        self.source_buffers
            .get(&id)
            .map(|sb| sb.buffered(self.ended))
            .unwrap_or_default()
    }

    /// `HTMLMediaElement.buffered` for this media source: intersection of all
    /// source buffers' ranges; once ended, the last range of each source
    /// buffer is extended to the highest end time (MSE `buffered` attribute
    /// of `MediaSource`/HTMLMediaElement extensions).
    pub fn media_buffered(&self) -> Vec<(Time, Time)> {
        let lists: Vec<_> = self
            .source_buffers
            .values()
            .map(|sb| sb.buffered(self.ended))
            .collect();
        if lists.iter().any(|l| l.is_empty()) {
            return Vec::new();
        }
        intersect_all(lists, self.ended)
    }

    /// `MediaSource.duration` as the media timeline knows it (`None` = NaN).
    pub fn set_duration(&mut self, duration: Option<Time>) {
        self.duration = duration;
    }

    pub fn duration(&self) -> Option<Time> {
        self.duration
    }

    /// `endOfStream()` sets it; a later append clears it.
    pub fn set_ended(&mut self, ended: bool) {
        self.ended = ended;
        self.bump();
    }

    pub fn ended(&self) -> bool {
        self.ended
    }

    /// Whether every source buffer received its first initialization segment.
    /// False when there is no source buffer.
    pub fn all_init_segments_received(&self) -> bool {
        !self.source_buffers.is_empty()
            && self
                .source_buffers
                .values()
                .all(|sb| sb.first_init_segment_received)
    }

    /// Every track of every source buffer that received an init segment,
    /// sorted by [`TrackRef`].
    pub fn tracks(&self) -> Vec<(TrackRef, TrackInfo)> {
        self.source_buffers
            .iter()
            .filter(|(_, sb)| sb.first_init_segment_received)
            .flat_map(|(&id, sb)| {
                sb.tracks.iter().map(move |t| {
                    (
                        TrackRef {
                            source_buffer: id,
                            track_id: t.buffer.info.id,
                        },
                        t.buffer.info.clone(),
                    )
                })
            })
            .collect()
    }

    pub fn track_buffer(&self, track: TrackRef) -> Option<&TrackBuffer> {
        self.source_buffers
            .get(&track.source_buffer)?
            .tracks
            .iter()
            .find(|t| t.buffer.info.id == track.track_id)
            .map(|t| &t.buffer)
    }

    /// Changes after every append, removal, eviction, `set_ended` or source
    /// buffer change.
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::*;
    use crate::Codec;

    type Queue = Arc<Mutex<VecDeque<Result<Vec<ParseEvent>, ParseError>>>>;

    /// Returns one queued batch of events per `append`.
    struct FakeParser {
        queue: Queue,
    }

    impl ByteStreamParser for FakeParser {
        fn append(&mut self, _data: &[u8]) -> Result<Vec<ParseEvent>, ParseError> {
            self.queue
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(Vec::new()))
        }

        fn reset(&mut self) {}
    }

    struct Sb {
        id: SourceBufferId,
        queue: Queue,
    }

    impl Sb {
        fn new(engine: &mut MediaSourceEngine, type_: &str) -> Sb {
            let queue = Queue::default();
            let parsed = mime::parse_type(type_).unwrap();
            let id = engine.insert_source_buffer(
                parsed,
                Box::new(FakeParser {
                    queue: queue.clone(),
                }),
            );
            Sb { id, queue }
        }

        fn append(
            &self,
            engine: &mut MediaSourceEngine,
            events: Vec<ParseEvent>,
        ) -> Result<AppendOutcome, EngineError> {
            self.queue.lock().unwrap().push_back(Ok(events));
            engine.append(self.id, b"x")
        }

        fn init(&self, engine: &mut MediaSourceEngine, tracks: Vec<TrackInfo>) {
            self.append(
                engine,
                vec![ParseEvent::InitSegment(InitSegment {
                    tracks,
                    duration: None,
                })],
            )
            .unwrap();
        }

        fn frames(&self, engine: &mut MediaSourceEngine, frames: Vec<CodedFrame>) -> AppendOutcome {
            self.append(engine, vec![ParseEvent::Frames(frames)])
                .unwrap()
        }

        fn track<'a>(&self, engine: &'a MediaSourceEngine, track_id: u32) -> &'a TrackBuffer {
            engine
                .track_buffer(TrackRef {
                    source_buffer: self.id,
                    track_id,
                })
                .unwrap()
        }
    }

    fn ms(v: i64) -> Time {
        v * MILLISECOND
    }

    fn info(id: u32, codec: Codec) -> TrackInfo {
        TrackInfo {
            id,
            kind: codec.kind(),
            codec,
            codec_private: Vec::new(),
            width: 0,
            height: 0,
            channels: 0,
            sample_rate: 0,
            language: String::new(),
        }
    }

    fn frame(track_id: u32, pts: Time, dts: Time, duration: Time, keyframe: bool) -> CodedFrame {
        sized_frame(track_id, pts, dts, duration, keyframe, 10)
    }

    fn sized_frame(
        track_id: u32,
        pts: Time,
        dts: Time,
        duration: Time,
        keyframe: bool,
        len: usize,
    ) -> CodedFrame {
        CodedFrame {
            track_id,
            pts,
            dts,
            duration,
            keyframe,
            data: vec![0u8; len].into(),
        }
    }

    /// `count` frames of `step` ms from `start` ms, keyframe every `gop` frames.
    fn run(track_id: u32, start: i64, count: i64, step: i64, gop: i64) -> Vec<CodedFrame> {
        (0..count)
            .map(|i| {
                let t = ms(start + i * step);
                frame(track_id, t, t, ms(step), i % gop == 0)
            })
            .collect()
    }

    fn video_sb(engine: &mut MediaSourceEngine) -> Sb {
        let sb = Sb::new(engine, "video/mp4; codecs=\"avc1.4d401e\"");
        sb.init(engine, vec![info(1, Codec::H264)]);
        sb
    }

    fn assert_decode_order(track: &TrackBuffer) {
        assert!(track.frames().windows(2).all(|w| w[0].dts <= w[1].dts));
    }

    #[test]
    fn engine_unsupported_type() {
        let mut engine = MediaSourceEngine::new();
        assert_eq!(
            engine.add_source_buffer("video/x-matroska"),
            Err(EngineError::NotSupported)
        );
    }

    #[test]
    fn engine_basic_append_and_buffered() {
        let mut engine = MediaSourceEngine::new();
        let sb = video_sb(&mut engine);
        assert!(engine.all_init_segments_received());
        let generation = engine.generation();
        let outcome = sb.frames(&mut engine, run(1, 0, 10, 100, 5));
        assert!(outcome.added_frames);
        assert_eq!(outcome.buffered, vec![(0, ms(1000))]);
        assert_eq!(outcome.highest_end_time, Some(ms(1000)));
        assert_ne!(engine.generation(), generation);
        assert_eq!(engine.tracks().len(), 1);
        assert_eq!(sb.track(&engine, 1).frames().len(), 10);
    }

    #[test]
    fn engine_frames_before_init_are_an_error() {
        let mut engine = MediaSourceEngine::new();
        let sb = Sb::new(&mut engine, "video/mp4");
        let result = sb.append(&mut engine, vec![ParseEvent::Frames(run(1, 0, 2, 100, 1))]);
        assert!(matches!(result, Err(EngineError::Parse(_))));
        assert!(engine.tracks().is_empty());
    }

    #[test]
    fn engine_timestamp_offset() {
        let mut engine = MediaSourceEngine::new();
        let sb = video_sb(&mut engine);
        engine.set_timestamp_offset(sb.id, ms(10_000)).unwrap();
        let outcome = sb.frames(&mut engine, run(1, 0, 10, 100, 5));
        assert_eq!(outcome.buffered, vec![(ms(10_000), ms(11_000))]);
        assert_eq!(outcome.timestamp_offset, ms(10_000));
    }

    #[test]
    fn engine_sequence_mode() {
        let mut engine = MediaSourceEngine::new();
        let sb = video_sb(&mut engine);
        engine.set_mode(sb.id, AppendMode::Sequence).unwrap();
        sb.frames(&mut engine, run(1, 5_000, 10, 100, 5));
        assert_eq!(engine.buffered(sb.id), vec![(0, ms(1000))]);
        let outcome = sb.frames(&mut engine, run(1, 100_000, 10, 100, 5));
        assert_eq!(outcome.buffered, vec![(0, ms(2000))]);
        assert_eq!(outcome.timestamp_offset, ms(1000) - ms(100_000));
    }

    #[test]
    fn engine_overlapping_append_replaces_and_drops_dependents() {
        let mut engine = MediaSourceEngine::new();
        let sb = video_sb(&mut engine);
        // 0..4 s, 100 ms frames, keyframes at 0 and 2 s.
        sb.frames(&mut engine, run(1, 0, 40, 100, 20));
        // A new GOP at 1 s (decode timestamp goes back: new coded frame group).
        let outcome = sb.frames(&mut engine, run(1, 1_000, 5, 100, 5));
        assert_eq!(outcome.buffered, vec![(0, ms(1500)), (ms(2000), ms(4000))]);
        let track = sb.track(&engine, 1);
        assert_eq!(track.frames().len(), 10 + 5 + 20);
        assert_decode_order(track);
        // The keyframe at 1 s is the new one.
        let at_one = track.frames().iter().find(|f| f.pts == ms(1000)).unwrap();
        assert!(at_one.keyframe);
    }

    #[test]
    fn engine_append_window() {
        let mut engine = MediaSourceEngine::new();
        let sb = video_sb(&mut engine);
        engine.set_append_window(sb.id, ms(250), ms(750)).unwrap();
        let outcome = sb.frames(&mut engine, run(1, 0, 10, 100, 3));
        assert_eq!(outcome.buffered, vec![(ms(300), ms(700))]);
    }

    #[test]
    fn engine_need_random_access_point() {
        let mut engine = MediaSourceEngine::new();
        let sb = video_sb(&mut engine);
        // Starts with two non-keyframes: they are dropped.
        let mut frames = run(1, 0, 10, 100, 5);
        frames.rotate_left(3);
        for (i, f) in frames.iter_mut().enumerate() {
            f.pts = ms(i as i64 * 100);
            f.dts = f.pts;
        }
        sb.frames(&mut engine, frames);
        assert_eq!(engine.buffered(sb.id), vec![(ms(200), ms(1000))]);
    }

    #[test]
    fn engine_gop_before_existing_keeps_decode_order() {
        let mut engine = MediaSourceEngine::new();
        let sb = video_sb(&mut engine);
        sb.frames(&mut engine, run(1, 2_000, 10, 100, 5));
        sb.frames(&mut engine, run(1, 0, 10, 100, 5));
        let track = sb.track(&engine, 1);
        assert_eq!(track.frames().len(), 20);
        assert_decode_order(track);
        assert_eq!(
            engine.buffered(sb.id),
            vec![(0, ms(1000)), (ms(2000), ms(3000))]
        );
    }

    #[test]
    fn engine_zero_durations_are_derived() {
        let mut engine = MediaSourceEngine::new();
        let sb = Sb::new(&mut engine, "audio/webm; codecs=opus");
        sb.init(&mut engine, vec![info(1, Codec::Opus)]);
        let frames = (0..3)
            .map(|i| frame(1, ms(20 * i), ms(20 * i), 0, true))
            .collect();
        let outcome = sb.frames(&mut engine, frames);
        assert_eq!(outcome.buffered, vec![(0, ms(60))]);
    }

    #[test]
    fn engine_remove_middle_range() {
        let mut engine = MediaSourceEngine::new();
        let sb = video_sb(&mut engine);
        sb.frames(&mut engine, run(1, 0, 40, 100, 10));
        let generation = engine.generation();
        let buffered = engine.remove(sb.id, ms(1500), ms(2500)).unwrap();
        // Extended to the keyframe at 3 s.
        assert_eq!(buffered, vec![(0, ms(1500)), (ms(3000), ms(4000))]);
        assert_ne!(engine.generation(), generation);
    }

    #[test]
    fn engine_remove_drops_dependents_until_next_keyframe() {
        let mut engine = MediaSourceEngine::new();
        let sb = video_sb(&mut engine);
        sb.frames(&mut engine, run(1, 0, 40, 100, 10));
        engine.set_duration(Some(ms(4000)));
        // Removing a keyframe takes the rest of its GOP.
        let buffered = engine.remove(sb.id, ms(1000), ms(1100)).unwrap();
        assert_eq!(buffered, vec![(0, ms(1000)), (ms(2000), ms(4000))]);
    }

    #[test]
    fn engine_second_init_segment() {
        let mut engine = MediaSourceEngine::new();
        let sb = video_sb(&mut engine);
        let mut next = info(1, Codec::H264);
        next.width = 1920;
        sb.init(&mut engine, vec![next]);
        assert_eq!(engine.tracks()[0].1.width, 1920);
        // Different track id.
        let result = sb.append(
            &mut engine,
            vec![ParseEvent::InitSegment(InitSegment {
                tracks: vec![info(2, Codec::H264)],
                duration: None,
            })],
        );
        assert!(matches!(result, Err(EngineError::Parse(_))));
        // Different track count.
        let result = sb.append(
            &mut engine,
            vec![ParseEvent::InitSegment(InitSegment {
                tracks: vec![info(1, Codec::H264), info(2, Codec::H264)],
                duration: None,
            })],
        );
        assert!(matches!(result, Err(EngineError::Parse(_))));
    }

    #[test]
    fn engine_codec_not_in_type_is_rejected() {
        let mut engine = MediaSourceEngine::new();
        let sb = Sb::new(&mut engine, "video/mp4; codecs=\"avc1.4d401e\"");
        let result = sb.append(
            &mut engine,
            vec![ParseEvent::InitSegment(InitSegment {
                tracks: vec![info(1, Codec::H265)],
                duration: None,
            })],
        );
        assert!(matches!(result, Err(EngineError::Parse(_))));
    }

    #[test]
    fn engine_eviction_front_and_back() {
        let mut engine = MediaSourceEngine::new();
        engine.video_budget = 100_000;
        let sb = video_sb(&mut engine);
        // 0..60 s, 500 ms frames of 1000 bytes, keyframe every 5 s.
        let frames = (0..120)
            .map(|i| {
                let t = ms(i * 500);
                sized_frame(1, t, t, ms(500), i % 10 == 0, 1000)
            })
            .collect();
        sb.frames(&mut engine, frames);
        engine.video_budget = 200_000;
        assert_eq!(engine.evict(sb.id, ms(50_000), 5_000), Ok(()));
        assert_eq!(engine.buffered(sb.id), vec![(0, ms(60_000))]);
        engine.video_budget = 100_000;

        // Needs 25 000 bytes: GOPs [0, 15 s) go.
        let generation = engine.generation();
        assert_eq!(engine.evict(sb.id, ms(50_000), 5_000), Ok(()));
        assert_eq!(engine.buffered(sb.id), vec![(ms(15_000), ms(60_000))]);
        assert_ne!(engine.generation(), generation);

        // Too much: nothing more may go before 20 s or after 60 s.
        assert_eq!(
            engine.evict(sb.id, ms(50_000), 200_000),
            Err(EngineError::QuotaExceeded)
        );
        assert_eq!(engine.buffered(sb.id), vec![(ms(20_000), ms(60_000))]);
    }

    #[test]
    fn engine_eviction_from_the_end() {
        let mut engine = MediaSourceEngine::new();
        engine.video_budget = 100_000;
        let sb = video_sb(&mut engine);
        let frames = (0..120)
            .map(|i| {
                let t = ms(i * 500);
                sized_frame(1, t, t, ms(500), i % 10 == 0, 1000)
            })
            .collect();
        sb.frames(&mut engine, frames);
        // Nothing is 30 s behind 10 s: GOPs from 45 s on go.
        assert_eq!(engine.evict(sb.id, ms(10_000), 5_000), Ok(()));
        assert_eq!(engine.buffered(sb.id), vec![(0, ms(45_000))]);
    }

    #[test]
    fn engine_eviction_keeps_current_gop() {
        let mut engine = MediaSourceEngine::new();
        engine.video_budget = 1_000;
        let sb = video_sb(&mut engine);
        // One GOP of 60 s.
        let frames = (0..120)
            .map(|i| {
                let t = ms(i * 500);
                sized_frame(1, t, t, ms(500), i == 0, 100)
            })
            .collect();
        sb.frames(&mut engine, frames);
        assert_eq!(
            engine.evict(sb.id, ms(45_000), 0),
            Err(EngineError::QuotaExceeded)
        );
        assert_eq!(sb.track(&engine, 1).frames().len(), 120);
    }

    #[test]
    fn engine_media_buffered_intersection_and_ended() {
        let mut engine = MediaSourceEngine::new();
        assert!(engine.media_buffered().is_empty());
        let video = video_sb(&mut engine);
        let audio = Sb::new(&mut engine, "audio/mp4; codecs=\"mp4a.40.2\"");
        audio.init(&mut engine, vec![info(1, Codec::Aac)]);
        video.frames(&mut engine, run(1, 0, 40, 100, 10));
        audio.frames(&mut engine, run(1, 0, 150, 20, 1));
        assert_eq!(engine.media_buffered(), vec![(0, ms(3000))]);
        engine.set_ended(true);
        assert_eq!(engine.media_buffered(), vec![(0, ms(4000))]);
        // A later append clears `ended`.
        video.frames(&mut engine, Vec::new());
        assert!(!engine.ended());
    }

    #[test]
    fn engine_source_buffer_buffered_intersects_tracks() {
        let mut engine = MediaSourceEngine::new();
        let sb = Sb::new(&mut engine, "video/webm; codecs=\"vp9, opus\"");
        sb.init(&mut engine, vec![info(1, Codec::Vp9), info(2, Codec::Opus)]);
        let mut frames = run(1, 0, 20, 100, 10);
        frames.extend(run(2, 0, 50, 20, 1));
        sb.frames(&mut engine, frames);
        assert_eq!(engine.buffered(sb.id), vec![(0, ms(1000))]);
        engine.set_ended(true);
        assert_eq!(engine.buffered(sb.id), vec![(0, ms(2000))]);
    }

    /// I P B B, I P B B with presentation order I B B P.
    fn reordered() -> Vec<CodedFrame> {
        let layout = [
            (100, 0, true),
            (400, 100, false),
            (200, 200, false),
            (300, 300, false),
            (500, 400, true),
            (800, 500, false),
            (600, 600, false),
            (700, 700, false),
        ];
        layout
            .iter()
            .map(|&(pts, dts, key)| frame(1, ms(pts), ms(dts), ms(100), key))
            .collect()
    }

    #[test]
    fn engine_seek_index_with_reordering() {
        let mut engine = MediaSourceEngine::new();
        let sb = video_sb(&mut engine);
        sb.frames(&mut engine, reordered());
        let track = sb.track(&engine, 1);
        assert_eq!(track.frames().len(), 8);
        assert_eq!(track.buffered(), vec![(ms(100), ms(900))]);
        assert_eq!(track.seek_index(ms(550)), Some(4));
        assert_eq!(track.seek_index(ms(450)), Some(0));
        assert_eq!(track.seek_index(ms(50)), Some(0));
        assert_eq!(track.seek_index(ms(10_000)), Some(4));
        assert_eq!(TrackBuffer::new(info(1, Codec::H264)).seek_index(0), None);
    }

    #[test]
    fn engine_index_after_dts() {
        let mut engine = MediaSourceEngine::new();
        let sb = video_sb(&mut engine);
        sb.frames(&mut engine, reordered());
        let track = sb.track(&engine, 1);
        assert_eq!(track.index_after_dts(ms(100)), 2);
        assert_eq!(track.index_after_dts(ms(-1)), 0);
        assert_eq!(track.index_after_dts(ms(150)), 2);
        assert_eq!(track.index_after_dts(ms(10_000)), 8);
    }
}
