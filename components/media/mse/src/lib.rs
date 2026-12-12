/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Backend-agnostic Media Source Extensions core.
//!
//! This crate turns the bytes a page hands to `SourceBuffer.appendBuffer()`
//! into coded frames and keeps them in per-track buffers, following the
//! "coded frame processing" algorithm of the MSE spec
//! (<https://w3c.github.io/media-source/>). It knows nothing about the DOM
//! or about GStreamer: the DOM calls a player, the player owns a
//! [`MediaSourceEngine`], and a media backend reads coded frames back out of
//! the track buffers to decode them.
//!
//! Times inside this crate are integer nanoseconds ([`Time`]); the DOM side
//! converts from and to `f64` seconds at its boundary.
//!
//! Layout:
//! - [`mime`]: parsing `type` strings and deciding which byte stream formats
//!   and codecs this crate can demux.
//! - [`mp4`]: ISO BMFF (fragmented MP4) byte stream parser.
//! - [`webm`]: WebM byte stream parser.
//! - [`engine`]: source buffers, coded frame processing, track buffers,
//!   buffered ranges, removal and eviction.

pub mod engine;
pub mod mime;
pub mod mp4;
pub mod webm;

use std::fmt;
use std::sync::Arc;

pub use engine::{
    AppendMode, AppendOutcome, MediaSourceEngine, SourceBufferId, TrackBuffer, TrackRef,
};

/// A point in time or a duration, in nanoseconds.
pub type Time = i64;

/// Nanoseconds per second.
pub const NANOS_PER_SECOND: i64 = 1_000_000_000;

/// Converts seconds to [`Time`], rounding to the nearest nanosecond.
/// Infinite or NaN input saturates (`+inf` -> `i64::MAX`, `-inf`/NaN -> `i64::MIN`).
pub fn seconds_to_time(seconds: f64) -> Time {
    if seconds.is_nan() {
        return i64::MIN;
    }
    let ns = (seconds * NANOS_PER_SECOND as f64).round();
    if ns >= i64::MAX as f64 {
        i64::MAX
    } else if ns <= i64::MIN as f64 {
        i64::MIN
    } else {
        ns as i64
    }
}

/// Converts [`Time`] to seconds. `i64::MAX` becomes `+inf`.
pub fn time_to_seconds(time: Time) -> f64 {
    if time == i64::MAX {
        f64::INFINITY
    } else {
        time as f64 / NANOS_PER_SECOND as f64
    }
}

/// Container format of a byte stream (MSE byte stream format registry).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ByteStreamFormat {
    /// ISO BMFF: `video/mp4`, `audio/mp4` (fragmented MP4).
    Mp4,
    /// WebM: `video/webm`, `audio/webm`.
    WebM,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TrackKind {
    Audio,
    Video,
}

/// Codecs the byte stream parsers recognise.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    /// H.264 / AVC. `codec_private` is the `avcC` box payload
    /// (AVCDecoderConfigurationRecord); samples are length-prefixed NAL units.
    H264,
    /// H.265 / HEVC. `codec_private` is the `hvcC` payload.
    H265,
    /// VP8. `codec_private` is empty.
    Vp8,
    /// VP9. `codec_private` is the `vpcC` payload (MP4) or empty (WebM).
    Vp9,
    /// AV1. `codec_private` is the `av1C` payload.
    Av1,
    /// AAC. `codec_private` is the AudioSpecificConfig (from `esds` or WebM CodecPrivate).
    Aac,
    /// Opus. `codec_private` is an `OpusHead` header (WebM CodecPrivate as is;
    /// for MP4 it is rebuilt from `dOps`).
    Opus,
    /// Vorbis. `codec_private` is the WebM CodecPrivate (Xiph-laced headers).
    Vorbis,
    /// FLAC. `codec_private` is the `dfLa` payload or WebM CodecPrivate.
    Flac,
    /// MPEG-1/2 audio layer 3.
    Mp3,
}

impl Codec {
    pub fn kind(self) -> TrackKind {
        match self {
            Codec::H264 | Codec::H265 | Codec::Vp8 | Codec::Vp9 | Codec::Av1 => TrackKind::Video,
            Codec::Aac | Codec::Opus | Codec::Vorbis | Codec::Flac | Codec::Mp3 => {
                TrackKind::Audio
            },
        }
    }
}

/// One track described by an initialization segment.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackInfo {
    /// Track ID inside the byte stream (MP4 `track_ID`, WebM `TrackNumber`).
    pub id: u32,
    pub kind: TrackKind,
    pub codec: Codec,
    /// Codec configuration, see [`Codec`] for the layout per codec.
    pub codec_private: Vec<u8>,
    /// Video only.
    pub width: u32,
    /// Video only.
    pub height: u32,
    /// Audio only.
    pub channels: u32,
    /// Audio only.
    pub sample_rate: u32,
    /// ISO 639-2 language or empty.
    pub language: String,
}

/// A parsed initialization segment.
#[derive(Clone, Debug, PartialEq)]
pub struct InitSegment {
    pub tracks: Vec<TrackInfo>,
    /// Duration announced by the container, if any (`mvhd`/`mehd`, WebM `Duration`).
    pub duration: Option<Time>,
}

/// One coded frame (an access unit) as the container stored it, before the
/// engine applies `timestampOffset`.
#[derive(Clone, PartialEq)]
pub struct CodedFrame {
    /// [`TrackInfo::id`] of the track it belongs to.
    pub track_id: u32,
    /// Presentation timestamp.
    pub pts: Time,
    /// Decode timestamp. Equal to `pts` for formats without reordering (WebM).
    pub dts: Time,
    /// Frame duration. Never negative; 0 if unknown (the engine then derives one).
    pub duration: Time,
    /// Random access point (sync sample / keyframe).
    pub keyframe: bool,
    /// The frame payload, in the format the codec's `codec_private` implies.
    pub data: Arc<[u8]>,
}

impl fmt::Debug for CodedFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodedFrame")
            .field("track_id", &self.track_id)
            .field("pts", &self.pts)
            .field("dts", &self.dts)
            .field("duration", &self.duration)
            .field("keyframe", &self.keyframe)
            .field("len", &self.data.len())
            .finish()
    }
}

/// Output of a byte stream parser, in stream order.
#[derive(Clone, Debug, PartialEq)]
pub enum ParseEvent {
    InitSegment(InitSegment),
    /// Coded frames of one media segment (or part of one).
    Frames(Vec<CodedFrame>),
}

/// A byte stream did not follow its format (MSE "append error").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError(pub String);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ParseError {}

/// Incremental byte stream parser (the MSE "segment parser loop").
///
/// `append` may be called with any split of the stream: incomplete
/// boxes/elements are kept until more data arrives. It returns everything
/// that became complete, in stream order.
pub trait ByteStreamParser: Send {
    fn append(&mut self, data: &[u8]) -> Result<Vec<ParseEvent>, ParseError>;

    /// Drops any partially parsed data ("reset parser state"). Initialization
    /// data already seen (track table, timescales) is kept, so media segments
    /// can follow without a new init segment.
    fn reset(&mut self);
}

/// Creates the parser for a byte stream format.
pub fn new_parser(format: ByteStreamFormat) -> Box<dyn ByteStreamParser> {
    match format {
        ByteStreamFormat::Mp4 => Box::new(mp4::Mp4Parser::new()),
        ByteStreamFormat::WebM => Box::new(webm::WebMParser::new()),
    }
}
