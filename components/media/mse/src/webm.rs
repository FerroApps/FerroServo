/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Incremental WebM byte stream parser.
//!
//! Follows the MSE WebM byte stream format
//! (<https://w3c.github.io/mse-byte-stream-format-webm/>) on top of the
//! EBML / Matroska element layout.
//!
//! The parser is a small state machine over a pending byte buffer:
//! - `Segment` and `Cluster` are master elements that are *entered*, never
//!   buffered; their children are parsed one at a time.
//! - `EBML`, `Info`, `Tracks`, `SimpleBlock` and `BlockGroup` are buffered
//!   until complete (so memory is bounded by the largest of those), then
//!   parsed.
//! - Everything else (`SeekHead`, `Cues`, `Tags`, `Void`, ...) is skipped
//!   without buffering.
//!
//! Unknown-size clusters end at the next level-1 element ID. Frames of a
//! track without a known duration are held back until the next frame of the
//! track (or the end of the cluster) tells their duration.

use std::sync::Arc;

use crate::{
    ByteStreamParser, Codec, CodedFrame, InitSegment, ParseError, ParseEvent, Time, TrackInfo,
    TrackKind,
};

const ID_EBML: u32 = 0x1A45_DFA3;
const ID_DOCTYPE: u32 = 0x4282;
const ID_SEGMENT: u32 = 0x1853_8067;
const ID_SEEKHEAD: u32 = 0x114D_9B74;
const ID_INFO: u32 = 0x1549_A966;
const ID_TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const ID_DURATION: u32 = 0x4489;
const ID_TRACKS: u32 = 0x1654_AE6B;
const ID_TRACK_ENTRY: u32 = 0xAE;
const ID_TRACK_NUMBER: u32 = 0xD7;
const ID_TRACK_TYPE: u32 = 0x83;
const ID_CODEC_ID: u32 = 0x86;
const ID_CODEC_PRIVATE: u32 = 0x63A2;
const ID_LANGUAGE: u32 = 0x22_B59C;
const ID_DEFAULT_DURATION: u32 = 0x23_E383;
const ID_VIDEO: u32 = 0xE0;
const ID_PIXEL_WIDTH: u32 = 0xB0;
const ID_PIXEL_HEIGHT: u32 = 0xBA;
const ID_AUDIO: u32 = 0xE1;
const ID_CHANNELS: u32 = 0x9F;
const ID_SAMPLING_FREQUENCY: u32 = 0xB5;
const ID_CONTENT_ENCODINGS: u32 = 0x6D80;
const ID_CONTENT_ENCODING: u32 = 0x6240;
const ID_CONTENT_COMPRESSION: u32 = 0x5034;
const ID_CONTENT_ENCRYPTION: u32 = 0x5035;
const ID_CLUSTER: u32 = 0x1F43_B675;
const ID_CUES: u32 = 0x1C53_BB6B;
const ID_TAGS: u32 = 0x1254_C367;
const ID_CHAPTERS: u32 = 0x1043_A770;
const ID_ATTACHMENTS: u32 = 0x1941_A469;
const ID_CLUSTER_TIMESTAMP: u32 = 0xE7;
const ID_SIMPLE_BLOCK: u32 = 0xA3;
const ID_BLOCK_GROUP: u32 = 0xA0;
const ID_BLOCK: u32 = 0xA1;
const ID_BLOCK_DURATION: u32 = 0x9B;
const ID_REFERENCE_BLOCK: u32 = 0xFB;

const DEFAULT_TIMESTAMP_SCALE: i64 = 1_000_000;
/// Largest `EBML` header / `Info` / `Tracks` element we buffer.
const MAX_HEADER_ELEMENT: u64 = 16 * 1024 * 1024;
/// Largest `SimpleBlock` / `BlockGroup` we buffer.
const MAX_BLOCK_ELEMENT: u64 = 256 * 1024 * 1024;

fn err<T>(msg: &str) -> Result<T, ParseError> {
    Err(ParseError(format!("WebM: {msg}")))
}

/// Level-1 element IDs (and the ones above): they end an unknown-size cluster.
fn ends_cluster(id: u32) -> bool {
    matches!(
        id,
        ID_CLUSTER
            | ID_CUES
            | ID_TAGS
            | ID_SEEKHEAD
            | ID_INFO
            | ID_TRACKS
            | ID_CHAPTERS
            | ID_ATTACHMENTS
            | ID_SEGMENT
            | ID_EBML
    )
}

struct Vint {
    /// Value with the length marker removed.
    value: u64,
    len: usize,
    /// All value bits set (EBML "unknown size").
    unknown: bool,
}

/// Reads a variable-length integer with its marker stripped. `Ok(None)` if
/// `data` is too short.
fn read_vint(data: &[u8]) -> Result<Option<Vint>, ParseError> {
    let Some(&b0) = data.first() else {
        return Ok(None);
    };
    if b0 == 0 {
        return err("variable-length integer longer than 8 bytes");
    }
    let len = b0.leading_zeros() as usize + 1;
    let Some(bytes) = data.get(..len) else {
        return Ok(None);
    };
    let mut value = u64::from(b0) & (0xFFu64 >> len);
    for &b in bytes.iter().skip(1) {
        value = (value << 8) | u64::from(b);
    }
    let unknown = value == (1u64 << (7 * len)) - 1;
    Ok(Some(Vint {
        value,
        len,
        unknown,
    }))
}

struct Header {
    id: u32,
    /// `None` = unknown size.
    size: Option<u64>,
    /// Bytes taken by ID + size.
    len: usize,
}

fn parse_header(data: &[u8]) -> Result<Option<Header>, ParseError> {
    let Some(&b0) = data.first() else {
        return Ok(None);
    };
    if b0 == 0 {
        return err("invalid element ID");
    }
    let id_len = b0.leading_zeros() as usize + 1;
    if id_len > 4 {
        return err("element ID longer than 4 bytes");
    }
    let Some(id_bytes) = data.get(..id_len) else {
        return Ok(None);
    };
    let id = id_bytes
        .iter()
        .fold(0u32, |acc, &b| (acc << 8) | u32::from(b));
    let Some(rest) = data.get(id_len..) else {
        return Ok(None);
    };
    let Some(size) = read_vint(rest)? else {
        return Ok(None);
    };
    Ok(Some(Header {
        id,
        size: if size.unknown { None } else { Some(size.value) },
        len: id_len + size.len,
    }))
}

/// The complete element (header + payload) if buffered: returns the payload.
fn whole<'a>(data: &'a [u8], h: &Header, max: u64) -> Result<Option<&'a [u8]>, ParseError> {
    let Some(size) = h.size else {
        return err("unexpected unknown-size element");
    };
    if size > max {
        return err("element too large");
    }
    let Ok(size) = usize::try_from(size) else {
        return err("element too large");
    };
    let Some(total) = h.len.checked_add(size) else {
        return err("element too large");
    };
    Ok(data.get(h.len..total))
}

/// Splits the payload of a master element into `(id, payload)` children.
fn children(mut data: &[u8]) -> Result<Vec<(u32, &[u8])>, ParseError> {
    let mut out = Vec::new();
    while !data.is_empty() {
        let Some(h) = parse_header(data)? else {
            return err("truncated child element");
        };
        let Some(size) = h.size else {
            return err("unknown-size child element");
        };
        let Some(end) = usize::try_from(size)
            .ok()
            .and_then(|s| h.len.checked_add(s))
        else {
            return err("child element too large");
        };
        let Some(payload) = data.get(h.len..end) else {
            return err("child element overruns its parent");
        };
        out.push((h.id, payload));
        data = data.get(end..).unwrap_or(&[]);
    }
    Ok(out)
}

fn read_uint(data: &[u8]) -> Result<u64, ParseError> {
    if data.len() > 8 {
        return err("integer longer than 8 bytes");
    }
    Ok(data.iter().fold(0u64, |acc, &b| (acc << 8) | u64::from(b)))
}

fn read_float(data: &[u8]) -> Result<f64, ParseError> {
    match data.len() {
        0 => Ok(0.0),
        4 => {
            let mut b = [0u8; 4];
            b.copy_from_slice(data);
            Ok(f64::from(f32::from_be_bytes(b)))
        },
        8 => {
            let mut b = [0u8; 8];
            b.copy_from_slice(data);
            Ok(f64::from_be_bytes(b))
        },
        _ => err("float of unsupported length"),
    }
}

/// Seconds-like float to a non-negative `i64`, `None` if out of range.
fn float_to_i64(v: f64) -> Option<i64> {
    if v.is_finite() && (0.0..9.0e18).contains(&v) {
        Some(v as i64)
    } else {
        None
    }
}

struct TrackState {
    info: TrackInfo,
    /// `DefaultDuration`, ns.
    default_duration: Option<Time>,
    /// Last known frame duration, used when none can be derived.
    last_duration: Time,
    /// Frame waiting for its duration.
    held: Option<CodedFrame>,
}

struct ClusterState {
    timestamp: i64,
    /// Bytes of the cluster still to come (`None` = unknown size).
    left: Option<u64>,
}

#[derive(Default)]
struct Output {
    events: Vec<ParseEvent>,
    frames: Vec<CodedFrame>,
}

impl Output {
    fn flush_frames(&mut self) {
        if !self.frames.is_empty() {
            self.events
                .push(ParseEvent::Frames(std::mem::take(&mut self.frames)));
        }
    }
}

/// Incremental WebM parser. See the module documentation.
pub struct WebMParser {
    buf: Vec<u8>,
    /// Payload bytes of a skipped element still to be dropped.
    skip: u64,
    /// Nanoseconds per timestamp tick.
    scale: i64,
    duration: Option<Time>,
    tracks: Vec<TrackState>,
    /// An EBML header or an init segment has been seen.
    started: bool,
    cluster: Option<ClusterState>,
}

impl Default for WebMParser {
    fn default() -> Self {
        Self::new()
    }
}

impl WebMParser {
    pub fn new() -> Self {
        WebMParser {
            buf: Vec::new(),
            skip: 0,
            scale: DEFAULT_TIMESTAMP_SCALE,
            duration: None,
            tracks: Vec::new(),
            started: false,
            cluster: None,
        }
    }

    /// Parses as much of `buf` as is complete; returns the bytes consumed.
    fn process(&mut self, buf: &[u8], out: &mut Output) -> Result<usize, ParseError> {
        let mut pos = 0usize;
        loop {
            if self.skip > 0 {
                let avail = (buf.len() - pos) as u64;
                let n = self.skip.min(avail);
                pos += n as usize;
                self.skip -= n;
                self.account(n, out);
                if self.skip > 0 {
                    break;
                }
                continue;
            }
            let data = buf.get(pos..).unwrap_or(&[]);
            let Some(h) = parse_header(data)? else {
                break;
            };
            if !self.started && h.id != ID_EBML {
                return err("not a WebM byte stream (missing EBML header)");
            }
            if self.cluster.is_some() && ends_cluster(h.id) {
                self.end_cluster(out);
            }
            let in_cluster = self.cluster.is_some();
            if let (
                Some(ClusterState {
                    left: Some(left), ..
                }),
                Some(size),
            ) = (&self.cluster, h.size)
                && (h.len as u64).saturating_add(size) > *left
            {
                return err("element overruns its cluster");
            }
            match h.id {
                ID_EBML => {
                    let Some(payload) = whole(data, &h, MAX_HEADER_ELEMENT)? else {
                        break;
                    };
                    self.parse_ebml_header(payload)?;
                    pos += h.len + payload.len();
                },
                ID_SEGMENT => {
                    pos += h.len;
                },
                ID_INFO => {
                    let Some(payload) = whole(data, &h, MAX_HEADER_ELEMENT)? else {
                        break;
                    };
                    self.parse_info(payload)?;
                    pos += h.len + payload.len();
                },
                ID_TRACKS => {
                    let Some(payload) = whole(data, &h, MAX_HEADER_ELEMENT)? else {
                        break;
                    };
                    let init = self.parse_tracks(payload)?;
                    out.flush_frames();
                    out.events.push(ParseEvent::InitSegment(init));
                    pos += h.len + payload.len();
                },
                ID_CLUSTER => {
                    if self.tracks.is_empty() {
                        return err("media segment before initialization segment");
                    }
                    pos += h.len;
                    self.cluster = Some(ClusterState {
                        timestamp: 0,
                        left: h.size,
                    });
                    if h.size == Some(0) {
                        self.end_cluster(out);
                    }
                },
                ID_CLUSTER_TIMESTAMP | ID_SIMPLE_BLOCK | ID_BLOCK_GROUP => {
                    if !in_cluster {
                        return err("block data outside of a cluster");
                    }
                    let max = if h.id == ID_CLUSTER_TIMESTAMP {
                        8
                    } else {
                        MAX_BLOCK_ELEMENT
                    };
                    let Some(payload) = whole(data, &h, max)? else {
                        break;
                    };
                    match h.id {
                        ID_CLUSTER_TIMESTAMP => {
                            let ts = read_uint(payload)?;
                            let ts = i64::try_from(ts).or_else(|_| err("cluster timestamp"))?;
                            if let Some(c) = self.cluster.as_mut() {
                                c.timestamp = ts;
                            }
                        },
                        ID_SIMPLE_BLOCK => self.handle_block(payload, None, None, out)?,
                        _ => self.handle_block_group(payload, out)?,
                    }
                    let total = h.len + payload.len();
                    pos += total;
                    self.account(total as u64, out);
                },
                _ => {
                    // Skipped element (Void, CRC-32, Cues, Tags, SeekHead, ...).
                    let Some(size) = h.size else {
                        return err("unknown-size element that is not a segment or cluster");
                    };
                    pos += h.len;
                    self.skip = size;
                    self.account(h.len as u64, out);
                },
            }
        }
        Ok(pos)
    }

    /// Counts `n` consumed bytes against a known-size cluster.
    fn account(&mut self, n: u64, out: &mut Output) {
        let mut done = false;
        if let Some(ClusterState {
            left: Some(left), ..
        }) = self.cluster.as_mut()
        {
            *left = left.saturating_sub(n);
            done = *left == 0;
        }
        if done {
            self.end_cluster(out);
        }
    }

    /// Releases the frames waiting for a duration.
    fn end_cluster(&mut self, out: &mut Output) {
        self.cluster = None;
        for t in &mut self.tracks {
            if let Some(mut f) = t.held.take() {
                f.duration = t.last_duration;
                out.frames.push(f);
            }
        }
    }

    fn parse_ebml_header(&mut self, payload: &[u8]) -> Result<(), ParseError> {
        for (id, body) in children(payload)? {
            if id == ID_DOCTYPE {
                let doc = String::from_utf8_lossy(body);
                let doc = doc.trim_end_matches('\0');
                if doc != "webm" && doc != "matroska" {
                    return err("unsupported DocType");
                }
            }
        }
        // A new header starts a new stream: forget the previous init data.
        self.started = true;
        self.scale = DEFAULT_TIMESTAMP_SCALE;
        self.duration = None;
        self.tracks.clear();
        Ok(())
    }

    fn parse_info(&mut self, payload: &[u8]) -> Result<(), ParseError> {
        let mut scale = DEFAULT_TIMESTAMP_SCALE;
        let mut duration = None;
        for (id, body) in children(payload)? {
            match id {
                ID_TIMESTAMP_SCALE => {
                    scale = i64::try_from(read_uint(body)?).or_else(|_| err("timestamp scale"))?;
                    if scale == 0 {
                        return err("zero timestamp scale");
                    }
                },
                ID_DURATION => duration = Some(read_float(body)?),
                _ => {},
            }
        }
        self.scale = scale;
        self.duration = duration.map(|d| d * scale as f64).and_then(float_to_i64);
        Ok(())
    }

    fn parse_tracks(&mut self, payload: &[u8]) -> Result<InitSegment, ParseError> {
        let mut tracks: Vec<TrackState> = Vec::new();
        let mut unsupported = None;
        for (id, body) in children(payload)? {
            if id != ID_TRACK_ENTRY {
                continue;
            }
            match parse_track_entry(body)? {
                Ok(t) => {
                    if tracks.iter().any(|o| o.info.id == t.info.id) {
                        return err("duplicate track number");
                    }
                    tracks.push(t);
                },
                Err(Some(reason)) => unsupported = Some(reason),
                Err(None) => {},
            }
        }
        if tracks.is_empty() {
            return match unsupported {
                Some(reason) => err(&reason),
                None => err("no audio or video track"),
            };
        }
        let init = InitSegment {
            tracks: tracks.iter().map(|t| t.info.clone()).collect(),
            duration: self.duration,
        };
        self.tracks = tracks;
        Ok(init)
    }

    fn handle_block_group(&mut self, payload: &[u8], out: &mut Output) -> Result<(), ParseError> {
        let mut block = None;
        let mut duration = None;
        let mut has_reference = false;
        for (id, body) in children(payload)? {
            match id {
                ID_BLOCK => block = Some(body),
                ID_BLOCK_DURATION => duration = Some(read_uint(body)?),
                ID_REFERENCE_BLOCK => has_reference = true,
                _ => {},
            }
        }
        let Some(block) = block else {
            return err("BlockGroup without Block");
        };
        self.handle_block(block, duration, Some(!has_reference), out)
    }

    /// `duration` is `BlockDuration` in timestamp ticks; `group_keyframe` is
    /// the BlockGroup verdict (`None` for a SimpleBlock: it has its own flag).
    fn handle_block(
        &mut self,
        payload: &[u8],
        duration: Option<u64>,
        group_keyframe: Option<bool>,
        out: &mut Output,
    ) -> Result<(), ParseError> {
        let Some(track) = read_vint(payload)? else {
            return err("truncated block");
        };
        let Some(rest) = payload.get(track.len..) else {
            return err("truncated block");
        };
        let (Some(rel), Some(&flags), Some(body)) = (rest.get(..2), rest.get(2), rest.get(3..))
        else {
            return err("truncated block header");
        };
        let rel = i64::from(i16::from_be_bytes([rel[0], rel[1]]));
        let Some(idx) = self
            .tracks
            .iter()
            .position(|t| u64::from(t.info.id) == track.value)
        else {
            log::debug!("WebM: dropping block of unknown track {}", track.value);
            return Ok(());
        };

        let frames: Vec<&[u8]> = match (flags & 0x06) >> 1 {
            0 => vec![body],
            lacing => split_laced(lacing, body)?,
        };
        let n = frames.len() as i64;

        let Some(cluster) = &self.cluster else {
            return err("block outside of a cluster");
        };
        let Some(ticks) = cluster.timestamp.checked_add(rel) else {
            return err("timestamp overflow");
        };
        let Some(base) = ticks.checked_mul(self.scale) else {
            return err("timestamp overflow");
        };
        let block_duration = match duration {
            Some(d) => {
                let Some(d) = i64::try_from(d)
                    .ok()
                    .and_then(|d| d.checked_mul(self.scale))
                else {
                    return err("block duration overflow");
                };
                Some(d)
            },
            None => None,
        };

        let Some(t) = self.tracks.get(idx) else {
            return Ok(());
        };
        let audio = t.info.kind == TrackKind::Audio;
        let default_duration = t.default_duration;
        let track_id = t.info.id;
        let first_keyframe = if audio {
            true
        } else {
            group_keyframe.unwrap_or(flags & 0x80 != 0)
        };

        let per_frame = match (block_duration, default_duration) {
            (Some(d), _) => Some(d / n.max(1)),
            (None, Some(d)) => Some(d),
            (None, None) => None,
        };
        for (i, data) in frames.into_iter().enumerate() {
            let i = i as i64;
            let (pts, dur) = match per_frame {
                Some(d) => {
                    let Some(pts) = d.checked_mul(i).and_then(|o| base.checked_add(o)) else {
                        return err("timestamp overflow");
                    };
                    (pts, d)
                },
                None => (base, 0),
            };
            let frame = CodedFrame {
                track_id,
                pts,
                dts: pts,
                duration: dur,
                keyframe: if audio {
                    true
                } else {
                    i == 0 && first_keyframe
                },
                data: Arc::from(data),
            };
            self.push_frame(idx, frame, per_frame.is_some(), out);
        }
        Ok(())
    }

    fn push_frame(&mut self, idx: usize, frame: CodedFrame, known: bool, out: &mut Output) {
        let Some(t) = self.tracks.get_mut(idx) else {
            return;
        };
        if let Some(mut held) = t.held.take() {
            let diff = frame.pts.saturating_sub(held.pts);
            held.duration = if diff > 0 { diff } else { t.last_duration };
            if held.duration > 0 {
                t.last_duration = held.duration;
            }
            out.frames.push(held);
        }
        if known {
            if frame.duration > 0 {
                t.last_duration = frame.duration;
            }
            out.frames.push(frame);
        } else {
            t.held = Some(frame);
        }
    }
}

/// Splits laced block data (after the flags byte) into frames.
fn split_laced(lacing: u8, data: &[u8]) -> Result<Vec<&[u8]>, ParseError> {
    let Some((&count, rest)) = data.split_first() else {
        return err("truncated lacing header");
    };
    let n = usize::from(count) + 1;
    let mut sizes: Vec<usize> = Vec::with_capacity(n);
    let mut cur = rest;
    match lacing {
        // Xiph: each size is a run of 255s ended by a byte < 255.
        1 => {
            for _ in 0..n - 1 {
                let mut size = 0usize;
                loop {
                    let Some((&b, r)) = cur.split_first() else {
                        return err("truncated Xiph lacing");
                    };
                    cur = r;
                    size = size
                        .checked_add(usize::from(b))
                        .ok_or_else(|| ParseError("WebM: lace size overflow".into()))?;
                    if b != 255 {
                        break;
                    }
                }
                sizes.push(size);
            }
        },
        // Fixed-size: equal frames.
        2 => {
            if cur.len() % n != 0 {
                return err("fixed-size lacing does not divide the block");
            }
            let each = cur.len() / n;
            sizes.resize(n - 1, each);
        },
        // EBML: first size, then signed differences.
        _ => {
            if n >= 2 {
                let Some(first) = read_vint(cur)? else {
                    return err("truncated EBML lacing");
                };
                cur = cur.get(first.len..).unwrap_or(&[]);
                let mut prev =
                    i64::try_from(first.value).or_else(|_| err("EBML lace size overflow"))?;
                sizes.push(prev as usize);
                for _ in 1..n - 1 {
                    let Some(v) = read_vint(cur)? else {
                        return err("truncated EBML lacing");
                    };
                    cur = cur.get(v.len..).unwrap_or(&[]);
                    let bias = (1i64 << (7 * v.len - 1)) - 1;
                    let diff = (v.value as i64) - bias;
                    prev = match prev.checked_add(diff) {
                        Some(p) if p >= 0 => p,
                        _ => return err("invalid EBML lace size"),
                    };
                    sizes.push(prev as usize);
                }
            }
        },
    }
    let mut frames = Vec::with_capacity(n);
    for size in sizes {
        let (Some(f), Some(r)) = (cur.get(..size), cur.get(size..)) else {
            return err("lace sizes exceed the block");
        };
        frames.push(f);
        cur = r;
    }
    frames.push(cur);
    Ok(frames)
}

fn codec_from_id(id: &str) -> Option<Codec> {
    Some(match id {
        "V_VP8" => Codec::Vp8,
        "V_VP9" => Codec::Vp9,
        "V_AV1" => Codec::Av1,
        "V_MPEG4/ISO/AVC" => Codec::H264,
        "V_MPEGH/ISO/HEVC" => Codec::H265,
        "A_OPUS" => Codec::Opus,
        "A_VORBIS" => Codec::Vorbis,
        "A_AAC" => Codec::Aac,
        "A_FLAC" => Codec::Flac,
        "A_MPEG/L3" => Codec::Mp3,
        _ => return None,
    })
}

/// `Ok(Ok(track))`, `Ok(Err(None))` for a track to ignore silently,
/// `Ok(Err(Some(reason)))` for an unsupported audio/video track, `Err` for a
/// malformed or encrypted one.
fn parse_track_entry(payload: &[u8]) -> Result<Result<TrackState, Option<String>>, ParseError> {
    let mut number = 0u64;
    let mut track_type = 0u64;
    let mut codec_id = String::new();
    let mut codec_private = Vec::new();
    let mut language = String::from("eng");
    let mut default_duration = None;
    let mut width = 0u64;
    let mut height = 0u64;
    let mut channels = 1u64;
    let mut sample_rate = 8000.0f64;
    let mut compressed = false;
    for (id, body) in children(payload)? {
        match id {
            ID_TRACK_NUMBER => number = read_uint(body)?,
            ID_TRACK_TYPE => track_type = read_uint(body)?,
            ID_CODEC_ID => {
                codec_id = String::from_utf8_lossy(body)
                    .trim_end_matches('\0')
                    .to_string()
            },
            ID_CODEC_PRIVATE => codec_private = body.to_vec(),
            ID_LANGUAGE => {
                let l = String::from_utf8_lossy(body);
                let l = l.trim_end_matches('\0');
                if !l.is_empty() {
                    language = l.to_string();
                }
            },
            ID_DEFAULT_DURATION => {
                default_duration = i64::try_from(read_uint(body)?).ok().filter(|d| *d > 0)
            },
            ID_VIDEO => {
                for (id, body) in children(body)? {
                    match id {
                        ID_PIXEL_WIDTH => width = read_uint(body)?,
                        ID_PIXEL_HEIGHT => height = read_uint(body)?,
                        _ => {},
                    }
                }
            },
            ID_AUDIO => {
                for (id, body) in children(body)? {
                    match id {
                        ID_CHANNELS => channels = read_uint(body)?,
                        ID_SAMPLING_FREQUENCY => sample_rate = read_float(body)?,
                        _ => {},
                    }
                }
            },
            ID_CONTENT_ENCODINGS => {
                for (id, body) in children(body)? {
                    if id != ID_CONTENT_ENCODING {
                        continue;
                    }
                    for (id, _) in children(body)? {
                        match id {
                            ID_CONTENT_ENCRYPTION => {
                                return err("encrypted tracks are not supported");
                            },
                            ID_CONTENT_COMPRESSION => compressed = true,
                            _ => {},
                        }
                    }
                }
            },
            _ => {},
        }
    }
    let kind = match track_type {
        1 => TrackKind::Video,
        2 => TrackKind::Audio,
        _ => return Ok(Err(None)),
    };
    let Ok(id) = u32::try_from(number) else {
        return err("track number out of range");
    };
    if id == 0 {
        return err("track number 0");
    }
    let Some(codec) = codec_from_id(&codec_id).filter(|c| c.kind() == kind) else {
        return Ok(Err(Some(format!("unsupported codec {codec_id:?}"))));
    };
    if compressed {
        return Ok(Err(Some("content compression is not supported".into())));
    }
    let sample_rate = if sample_rate.is_finite() && (0.0..4.0e9).contains(&sample_rate) {
        sample_rate as u32
    } else {
        0
    };
    let clamp = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
    let (width, height, channels, sample_rate) = match kind {
        TrackKind::Video => (clamp(width), clamp(height), 0, 0),
        TrackKind::Audio => (0, 0, clamp(channels), sample_rate),
    };
    Ok(Ok(TrackState {
        info: TrackInfo {
            id,
            kind,
            codec,
            codec_private,
            width,
            height,
            channels,
            sample_rate,
            language,
        },
        default_duration,
        last_duration: default_duration.unwrap_or(0),
        held: None,
    }))
}

impl ByteStreamParser for WebMParser {
    fn append(&mut self, data: &[u8]) -> Result<Vec<ParseEvent>, ParseError> {
        let mut buf = std::mem::take(&mut self.buf);
        buf.extend_from_slice(data);
        let mut out = Output::default();
        match self.process(&buf, &mut out) {
            Ok(consumed) => {
                buf.drain(..consumed.min(buf.len()));
                self.buf = buf;
                out.flush_frames();
                Ok(out.events)
            },
            Err(e) => {
                // Drop the poisoned bytes and any partial cluster.
                self.skip = 0;
                self.cluster = None;
                for t in &mut self.tracks {
                    t.held = None;
                }
                Err(e)
            },
        }
    }

    fn reset(&mut self) {
        self.buf.clear();
        self.skip = 0;
        self.cluster = None;
        for t in &mut self.tracks {
            t.held = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VP9: &[u8] = include_bytes!("../tests/fixtures/webm-vp9.webm");
    const OPUS: &[u8] = include_bytes!("../tests/fixtures/webm-opus.webm");
    const VP8_VORBIS: &[u8] = include_bytes!("../tests/fixtures/webm-vp8-vorbis.webm");

    #[derive(Default)]
    struct Collected {
        inits: Vec<InitSegment>,
        frames: Vec<CodedFrame>,
    }

    fn collect(c: &mut Collected, events: Vec<ParseEvent>) {
        for e in events {
            match e {
                ParseEvent::InitSegment(i) => c.inits.push(i),
                ParseEvent::Frames(f) => c.frames.extend(f),
            }
        }
    }

    fn parse_chunks(data: &[u8], mut next: impl FnMut() -> usize) -> Collected {
        let mut p = WebMParser::new();
        let mut c = Collected::default();
        let mut rest = data;
        while !rest.is_empty() {
            let n = next().clamp(1, rest.len());
            let (head, tail) = rest.split_at(n);
            collect(&mut c, p.append(head).expect("append"));
            rest = tail;
        }
        c
    }

    fn parse_whole(data: &[u8]) -> Collected {
        parse_chunks(data, || usize::MAX)
    }

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }

    // --- tiny EBML writer -------------------------------------------------

    fn size(n: usize) -> Vec<u8> {
        if n < 127 {
            vec![0x80 | n as u8]
        } else {
            let v = 0x1000_0000u32 | n as u32;
            v.to_be_bytes().to_vec()
        }
    }

    fn el(id: u32, payload: &[u8]) -> Vec<u8> {
        let idb = id.to_be_bytes();
        let skip = idb.iter().take_while(|b| **b == 0).count();
        let mut v = idb[skip..].to_vec();
        v.extend(size(payload.len()));
        v.extend_from_slice(payload);
        v
    }

    fn uel(id: u32, v: u64) -> Vec<u8> {
        let b = v.to_be_bytes();
        let skip = b.iter().take_while(|b| **b == 0).count().min(7);
        el(id, &b[skip..])
    }

    fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
        parts.concat()
    }

    fn ebml_header() -> Vec<u8> {
        el(ID_EBML, &el(ID_DOCTYPE, b"webm"))
    }

    fn track_entry(num: u64, ty: u64, codec: &str, extra: Vec<u8>) -> Vec<u8> {
        el(
            ID_TRACK_ENTRY,
            &cat(&[
                uel(ID_TRACK_NUMBER, num),
                uel(ID_TRACK_TYPE, ty),
                el(ID_CODEC_ID, codec.as_bytes()),
                extra,
            ]),
        )
    }

    fn audio_track(num: u64, default_duration: Option<u64>) -> Vec<u8> {
        let mut extra = el(
            ID_AUDIO,
            &cat(&[
                uel(ID_CHANNELS, 2),
                el(ID_SAMPLING_FREQUENCY, &48000f64.to_be_bytes()),
            ]),
        );
        if let Some(d) = default_duration {
            extra.extend(uel(ID_DEFAULT_DURATION, d));
        }
        track_entry(num, 2, "A_OPUS", extra)
    }

    fn video_track(num: u64) -> Vec<u8> {
        track_entry(
            num,
            1,
            "V_VP8",
            el(
                ID_VIDEO,
                &cat(&[uel(ID_PIXEL_WIDTH, 320), uel(ID_PIXEL_HEIGHT, 240)]),
            ),
        )
    }

    fn init_bytes(tracks: &[Vec<u8>], unknown_segment: bool) -> Vec<u8> {
        let info = el(
            ID_INFO,
            &cat(&[
                uel(ID_TIMESTAMP_SCALE, 1_000_000),
                el(ID_DURATION, &1000f32.to_be_bytes()),
            ]),
        );
        let tracks = el(ID_TRACKS, &tracks.concat());
        let mut seg = if unknown_segment {
            let mut v = vec![0x18, 0x53, 0x80, 0x67, 0x01];
            v.extend([0xFF; 7]);
            v
        } else {
            Vec::new()
        };
        let body = cat(&[info, tracks]);
        if unknown_segment {
            seg.extend(body);
            cat(&[ebml_header(), seg])
        } else {
            cat(&[ebml_header(), el(ID_SEGMENT, &body)])
        }
    }

    fn simple_block(track: u8, rel: i16, flags: u8, payload: &[u8]) -> Vec<u8> {
        let mut b = vec![0x80 | track];
        b.extend(rel.to_be_bytes());
        b.push(flags);
        b.extend_from_slice(payload);
        el(ID_SIMPLE_BLOCK, &b)
    }

    // --- fixtures ---------------------------------------------------------

    #[test]
    fn webm_vp9_fixture() {
        let c = parse_whole(VP9);
        assert_eq!(c.inits.len(), 1);
        let t = &c.inits[0].tracks;
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].codec, Codec::Vp9);
        assert_eq!(t[0].kind, TrackKind::Video);
        assert_eq!((t[0].width, t[0].height), (64, 48));
        assert_eq!(c.frames.len(), 30);
        assert!(c.frames[0].keyframe);
        assert!(c.frames.iter().filter(|f| f.keyframe).count() >= 3);
        assert!(c.frames.windows(2).all(|w| w[0].pts < w[1].pts));
        assert!(c.frames.iter().all(|f| f.duration > 0 && f.pts == f.dts));
        // 15 fps
        let d = c.frames[5].pts - c.frames[4].pts;
        assert!((d - 66_666_667).abs() < 2_000_000, "{d}");
    }

    #[test]
    fn webm_opus_fixture() {
        let c = parse_whole(OPUS);
        let t = &c.inits[0].tracks;
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].codec, Codec::Opus);
        assert_eq!(t[0].kind, TrackKind::Audio);
        assert_eq!(t[0].channels, 2);
        assert_eq!(t[0].sample_rate, 48000);
        assert!(t[0].codec_private.starts_with(b"OpusHead"));
        assert!(c.frames.len() >= 49, "{}", c.frames.len());
        assert!(c.frames.iter().all(|f| f.keyframe && f.duration > 0));
        assert!(c.frames.windows(2).all(|w| w[0].pts <= w[1].pts));
    }

    #[test]
    fn webm_vp8_vorbis_fixture() {
        let c = parse_whole(VP8_VORBIS);
        let t = &c.inits[0].tracks;
        assert_eq!(t.len(), 2);
        let v = t.iter().find(|t| t.codec == Codec::Vp8).expect("vp8");
        let a = t.iter().find(|t| t.codec == Codec::Vorbis).expect("vorbis");
        assert_eq!((v.width, v.height), (64, 48));
        assert_eq!(a.sample_rate, 44100);
        assert_eq!(a.channels, 1);
        assert!(!a.codec_private.is_empty());
        let video: Vec<_> = c.frames.iter().filter(|f| f.track_id == v.id).collect();
        let audio: Vec<_> = c.frames.iter().filter(|f| f.track_id == a.id).collect();
        assert_eq!(video.len(), 20);
        assert!(!audio.is_empty());
        assert!(video[0].keyframe);
        assert!(video.windows(2).all(|w| w[0].pts < w[1].pts));
        assert!(audio.windows(2).all(|w| w[0].pts <= w[1].pts));
        assert!(c.inits[0].duration.is_some());
    }

    #[test]
    fn webm_chunking_gives_same_frames() {
        for data in [VP9, OPUS, VP8_VORBIS] {
            let whole = parse_whole(data);
            let bytes = parse_chunks(data, || 1);
            assert_eq!(whole.frames, bytes.frames);
            assert_eq!(whole.inits, bytes.inits);
            let mut rng = Lcg(7);
            let rand = parse_chunks(data, || (rng.next() % 700) as usize + 1);
            assert_eq!(whole.frames, rand.frames);
            assert_eq!(whole.inits, rand.inits);
        }
    }

    #[test]
    fn webm_garbage_never_panics() {
        let mut rng = Lcg(42);
        for src in [VP9, OPUS, VP8_VORBIS] {
            for _ in 0..150 {
                let mut data = src.to_vec();
                match rng.next() % 3 {
                    0 => data.truncate((rng.next() as usize) % data.len()),
                    1 => {
                        for _ in 0..(rng.next() % 8 + 1) {
                            let i = (rng.next() as usize) % data.len();
                            data[i] = rng.next() as u8;
                        }
                    },
                    _ => {
                        let i = (rng.next() as usize) % data.len();
                        data.drain(i..(i + 40).min(data.len()));
                    },
                }
                let mut p = WebMParser::new();
                for chunk in data.chunks(97) {
                    let _ = p.append(chunk);
                }
                p.reset();
                let _ = p.append(&data);
            }
        }
        for _ in 0..200 {
            let data: Vec<u8> = (0..300).map(|_| rng.next() as u8).collect();
            let mut p = WebMParser::new();
            let _ = p.append(&data);
        }
        // Hostile sizes and vints.
        let mut p = WebMParser::new();
        assert!(p.append(&[0x1A, 0x45, 0xDF, 0xA3, 0x00]).is_err());
        let mut p = WebMParser::new();
        assert!(p.append(&[0x00, 0x01]).is_err());
        let mut p = WebMParser::new();
        assert!(p.append(b"not a webm file at all").is_err());
    }

    // --- hand-built streams -------------------------------------------------

    #[test]
    fn webm_xiph_ebml_and_fixed_lacing() {
        let mut data = init_bytes(&[audio_track(1, Some(20_000_000))], false);
        let f = |n: usize, v: u8| vec![v; n];
        // Xiph: sizes 3, 300 (255 + 45), rest 2.
        let mut xiph = vec![2u8, 3, 255, 45];
        xiph.extend(f(3, 1));
        xiph.extend(f(300, 2));
        xiph.extend(f(2, 3));
        // EBML: first 4, diff +2 (-> 6, vint 1 byte: 63 + 2 = 65 -> 0xC1), rest 5.
        let mut ebml = vec![2u8, 0x84, 0xC1];
        ebml.extend(f(4, 4));
        ebml.extend(f(6, 5));
        ebml.extend(f(5, 6));
        // Fixed: 3 frames of 4 bytes.
        let mut fixed = vec![2u8];
        fixed.extend(f(12, 7));
        let cluster = el(
            ID_CLUSTER,
            &cat(&[
                uel(ID_CLUSTER_TIMESTAMP, 1000),
                simple_block(1, 0, 0x02, &xiph),
                simple_block(1, 100, 0x06, &ebml),
                simple_block(1, 200, 0x04, &fixed),
            ]),
        );
        data.extend(cluster);
        let c = parse_whole(&data);
        assert_eq!(c.frames.len(), 9);
        let lens: Vec<_> = c.frames.iter().map(|f| f.data.len()).collect();
        assert_eq!(lens, vec![3, 300, 2, 4, 6, 5, 4, 4, 4]);
        // Laced frames are spread by DefaultDuration (20 ms).
        assert_eq!(c.frames[0].pts, 1_000_000_000);
        assert_eq!(c.frames[1].pts, 1_020_000_000);
        assert_eq!(c.frames[2].pts, 1_040_000_000);
        assert_eq!(c.frames[3].pts, 1_100_000_000);
        assert_eq!(c.frames[6].pts, 1_200_000_000);
        assert!(
            c.frames
                .iter()
                .all(|f| f.keyframe && f.duration == 20_000_000)
        );
        // Bad lacing is an error, not a panic.
        let mut bad = init_bytes(&[audio_track(1, None)], false);
        bad.extend(el(
            ID_CLUSTER,
            &simple_block(1, 0, 0x02, &[1, 200, 1, 2, 3]),
        ));
        assert!(WebMParser::new().append(&bad).is_err());
    }

    #[test]
    fn webm_unknown_size_cluster_and_derived_durations() {
        let mut data = init_bytes(&[video_track(1), audio_track(2, None)], true);
        let unknown = |ts: u64, blocks: Vec<Vec<u8>>| {
            let mut v = vec![0x1F, 0x43, 0xB6, 0x75, 0xFF];
            v.extend(uel(ID_CLUSTER_TIMESTAMP, ts));
            for b in blocks {
                v.extend(b);
            }
            v
        };
        data.extend(unknown(
            0,
            vec![
                simple_block(1, 0, 0x80, b"k0"),
                simple_block(2, 0, 0x00, b"a0"),
                simple_block(1, 33, 0x00, b"p1"),
                simple_block(2, 20, 0x00, b"a1"),
            ],
        ));
        data.extend(unknown(
            1000,
            vec![
                simple_block(1, 0, 0x80, b"k2"),
                // BlockGroup with duration and a reference: not a keyframe.
                el(
                    ID_BLOCK_GROUP,
                    &cat(&[
                        el(ID_BLOCK, &[0x81, 0x00, 0x21, 0x00, b'p', b'3']),
                        uel(ID_BLOCK_DURATION, 33),
                        uel(ID_REFERENCE_BLOCK, 0),
                    ]),
                ),
            ],
        ));
        // Whole and split in the middle of everything.
        let whole = parse_whole(&data);
        let split = parse_chunks(&data, || 5);
        assert_eq!(whole.frames, split.frames);
        let v: Vec<_> = whole.frames.iter().filter(|f| f.track_id == 1).collect();
        let a: Vec<_> = whole.frames.iter().filter(|f| f.track_id == 2).collect();
        assert_eq!(v.len(), 4);
        assert_eq!(a.len(), 2);
        assert_eq!(v[0].duration, 33_000_000);
        assert!(v[0].keyframe && !v[1].keyframe && v[2].keyframe && !v[3].keyframe);
        // Last frame of the first cluster reuses the previous duration.
        assert_eq!(v[1].duration, 33_000_000);
        assert_eq!(v[2].pts, 1_000_000_000);
        assert_eq!(v[3].pts, 1_033_000_000);
        assert_eq!(v[3].duration, 33_000_000);
        assert_eq!(a[0].duration, 20_000_000);
        assert_eq!(a[1].duration, 20_000_000);
        assert_eq!(whole.inits[0].duration, Some(1_000_000_000));
        assert!(a.iter().all(|f| f.keyframe));
    }

    #[test]
    fn webm_known_size_cluster_flushes_at_its_end() {
        let mut data = init_bytes(&[video_track(1)], false);
        data.extend(el(
            ID_CLUSTER,
            &cat(&[
                uel(ID_CLUSTER_TIMESTAMP, 0),
                simple_block(1, 0, 0x80, b"a"),
                simple_block(1, 40, 0x00, b"b"),
            ]),
        ));
        let mut p = WebMParser::new();
        let mut c = Collected::default();
        collect(&mut c, p.append(&data).expect("append"));
        // Nothing is held back once the cluster is complete.
        assert_eq!(c.frames.len(), 2);
        assert_eq!(c.frames[0].duration, 40_000_000);
        assert_eq!(c.frames[1].duration, 40_000_000);
    }

    #[test]
    fn webm_init_rules_reset_and_reinit() {
        let cluster = el(
            ID_CLUSTER,
            &cat(&[uel(ID_CLUSTER_TIMESTAMP, 5), simple_block(1, 0, 0x80, b"x")]),
        );
        // Media before init.
        let mut p = WebMParser::new();
        assert!(p.append(&cluster).is_err());
        let mut p = WebMParser::new();
        let init = init_bytes(&[video_track(1)], false);
        assert!(p.append(&cluster).is_err());
        // Reset keeps the track table and drops partial data.
        let mut p = WebMParser::new();
        p.append(&init).expect("init");
        p.append(&cluster[..cluster.len() - 3]).expect("partial");
        p.reset();
        let events = p.append(&cluster).expect("media after reset");
        assert!(matches!(&events[..], [ParseEvent::Frames(f)] if f.len() == 1));
        // A second EBML header starts a new init segment.
        let init2 = init_bytes(&[video_track(1), audio_track(2, None)], false);
        let events = p.append(&init2).expect("reinit");
        assert!(matches!(&events[..], [ParseEvent::InitSegment(i)] if i.tracks.len() == 2));
        // Skipped elements (Void, Cues, Tags) around the data are fine.
        let mut p = WebMParser::new();
        let mut all = init.clone();
        all.extend(el(0xEC, &[0; 10]));
        all.extend(el(ID_CUES, &[0; 300]));
        all.extend(&cluster);
        all.extend(el(ID_TAGS, &[1, 2, 3]));
        let c = parse_chunks(&all, || 3);
        assert_eq!(c.frames.len(), 1);
        let _ = p.append(&all);
    }

    #[test]
    fn webm_track_errors_and_skips() {
        let enc = el(
            ID_CONTENT_ENCODINGS,
            &el(ID_CONTENT_ENCODING, &el(ID_CONTENT_ENCRYPTION, &[])),
        );
        let bad = init_bytes(&[track_entry(1, 1, "V_VP9", enc)], false);
        assert!(WebMParser::new().append(&bad).is_err());
        // Only track unsupported: error.
        let bad = init_bytes(&[track_entry(1, 1, "V_THEORA", Vec::new())], false);
        assert!(WebMParser::new().append(&bad).is_err());
        // Extra unsupported / subtitle tracks are skipped.
        let ok = init_bytes(
            &[
                video_track(1),
                track_entry(2, 1, "V_THEORA", Vec::new()),
                track_entry(3, 0x11, "S_TEXT/UTF8", Vec::new()),
            ],
            false,
        );
        let events = WebMParser::new().append(&ok).expect("init");
        assert!(matches!(&events[..], [ParseEvent::InitSegment(i)] if i.tracks.len() == 1));
    }
}
