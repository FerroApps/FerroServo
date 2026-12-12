/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! ISO BMFF (fragmented MP4) byte stream parser.
//!
//! Implements the segment parser loop of the MSE ISO BMFF byte stream format
//! (<https://w3c.github.io/mse-byte-stream-format-isobmff/>) on top of the box
//! structure of ISO/IEC 14496-12. Top-level boxes are buffered until complete:
//!
//! - `moov` is an initialization segment ([`ParseEvent::InitSegment`]);
//! - `moof` + the following `mdat` is a media segment ([`ParseEvent::Frames`]);
//! - everything else (`ftyp`, `styp`, `sidx`, `emsg`, `free`, `skip`, `mfra`,
//!   stray `mdat`, ...) is ignored. Ignored boxes are discarded as they
//!   stream in, so they never need to be fully buffered.
//!
//! Hostile input only produces [`ParseError`]s: every size and offset taken
//! from the stream is range-checked.

use std::sync::Arc;

use crate::{
    ByteStreamParser, Codec, CodedFrame, InitSegment, ParseError, ParseEvent, Time, TrackInfo,
    TrackKind,
};

/// Largest `moof`/`moov`/`mdat` we are willing to buffer.
const MAX_BUFFERED_BOX: u64 = 256 * 1024 * 1024;
/// Upper bound for the sample count of one `trun`.
const MAX_SAMPLES_PER_TRUN: u32 = 1 << 20;

type Fourcc = [u8; 4];

fn err<T>(msg: impl Into<String>) -> Result<T, ParseError> {
    Err(ParseError(msg.into()))
}

// ---------------------------------------------------------------------------
// Byte reading helpers (all bounds-checked).
// ---------------------------------------------------------------------------

fn slice(data: &[u8], off: usize, len: usize) -> Result<&[u8], ParseError> {
    off.checked_add(len)
        .and_then(|end| data.get(off..end))
        .ok_or_else(|| ParseError("mp4: truncated box".into()))
}

fn u8_at(data: &[u8], off: usize) -> Result<u8, ParseError> {
    data.get(off)
        .copied()
        .ok_or_else(|| ParseError("mp4: truncated box".into()))
}

fn u16_at(data: &[u8], off: usize) -> Result<u16, ParseError> {
    let b = slice(data, off, 2)?;
    Ok(u16::from_be_bytes([b[0], b[1]]))
}

fn u32_at(data: &[u8], off: usize) -> Result<u32, ParseError> {
    let b = slice(data, off, 4)?;
    Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn u64_at(data: &[u8], off: usize) -> Result<u64, ParseError> {
    let b = slice(data, off, 8)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(b);
    Ok(u64::from_be_bytes(a))
}

/// Header of a box found in `data`: `(type, header_len, total_size)`.
/// `Ok(None)` if the header itself is incomplete. `total_size == 0` in the
/// result means "extends to the end" (size field 0).
fn box_header(data: &[u8]) -> Result<Option<(Fourcc, usize, u64)>, ParseError> {
    if data.len() < 8 {
        return Ok(None);
    }
    let size32 = u32_at(data, 0)?;
    let typ = [data[4], data[5], data[6], data[7]];
    match size32 {
        0 => Ok(Some((typ, 8, 0))),
        1 => {
            if data.len() < 16 {
                return Ok(None);
            }
            let large = u64_at(data, 8)?;
            if large < 16 {
                return err("mp4: invalid 64-bit box size");
            }
            Ok(Some((typ, 16, large)))
        },
        2..=7 => err("mp4: invalid box size"),
        n => Ok(Some((typ, 8, n as u64))),
    }
}

/// Splits the payload of a container box into its children.
/// A child with size 0 extends to the end of the container.
fn children(data: &[u8]) -> Result<Vec<(Fourcc, &[u8])>, ParseError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let rest = &data[pos..];
        let Some((typ, hdr, size)) = box_header(rest)? else {
            return err("mp4: truncated child box header");
        };
        let total = if size == 0 {
            rest.len()
        } else {
            usize::try_from(size).map_err(|_| ParseError("mp4: box too large".into()))?
        };
        if total < hdr || total > rest.len() {
            return err("mp4: child box exceeds its container");
        }
        out.push((typ, &rest[hdr..total]));
        pos += total;
    }
    Ok(out)
}

fn find<'a>(kids: &[(Fourcc, &'a [u8])], typ: &[u8; 4]) -> Option<&'a [u8]> {
    kids.iter().find(|(t, _)| t == typ).map(|(_, p)| *p)
}

/// Converts `ticks` at `timescale` Hz to nanoseconds, rounding to nearest.
fn ticks_to_ns(ticks: i128, timescale: u32) -> Result<Time, ParseError> {
    if timescale == 0 {
        return err("mp4: zero timescale");
    }
    let ts = timescale as i128;
    let num = ticks
        .checked_mul(1_000_000_000)
        .ok_or_else(|| ParseError("mp4: timestamp overflow".into()))?;
    // Round half away from zero.
    let half = ts / 2;
    let rounded = if num >= 0 {
        (num + half) / ts
    } else {
        (num - half) / ts
    };
    Time::try_from(rounded).map_err(|_| ParseError("mp4: timestamp overflow".into()))
}

// ---------------------------------------------------------------------------
// Parser state.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct TrexDefaults {
    duration: u32,
    size: u32,
    flags: u32,
}

#[derive(Clone, Debug)]
struct TrackState {
    id: u32,
    kind: TrackKind,
    timescale: u32,
    trex: TrexDefaults,
    /// End decode time (track timescale) of the last parsed fragment.
    next_dts: Option<i128>,
}

/// Incremental fragmented MP4 parser.
pub struct Mp4Parser {
    buf: Vec<u8>,
    /// Bytes of an ignored box still to be discarded as they arrive.
    skip: u64,
    have_init: bool,
    tracks: Vec<TrackState>,
    /// Track IDs of tracks we do not demux (neither video nor audio).
    ignored: Vec<u32>,
}

impl Default for Mp4Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Mp4Parser {
    pub fn new() -> Self {
        Mp4Parser {
            buf: Vec::new(),
            skip: 0,
            have_init: false,
            tracks: Vec::new(),
            ignored: Vec::new(),
        }
    }

    // -- initialization segment ---------------------------------------------

    fn parse_moov(&mut self, payload: &[u8]) -> Result<InitSegment, ParseError> {
        let kids = children(payload)?;
        let mvhd = find(&kids, b"mvhd");
        let mut movie_timescale = 0u32;
        let mut movie_duration: Option<u64> = None;
        if let Some(m) = mvhd {
            let v = u8_at(m, 0)?;
            if v == 1 {
                movie_timescale = u32_at(m, 20)?;
                let d = u64_at(m, 24)?;
                movie_duration = (d != u64::MAX).then_some(d);
            } else {
                movie_timescale = u32_at(m, 12)?;
                let d = u32_at(m, 16)?;
                movie_duration = (d != u32::MAX).then_some(d as u64);
            }
        }

        let mut fragment_duration: Option<u64> = None;
        let mut trex: Vec<(u32, TrexDefaults)> = Vec::new();
        if let Some(mvex) = find(&kids, b"mvex") {
            for (t, p) in children(mvex)? {
                if &t == b"mehd" {
                    fragment_duration = Some(if u8_at(p, 0)? == 1 {
                        u64_at(p, 4)?
                    } else {
                        u32_at(p, 4)? as u64
                    });
                } else if &t == b"trex" {
                    trex.push((
                        u32_at(p, 4)?,
                        TrexDefaults {
                            duration: u32_at(p, 12)?,
                            size: u32_at(p, 16)?,
                            flags: u32_at(p, 20)?,
                        },
                    ));
                }
            }
        }

        let mut infos = Vec::new();
        let mut states = Vec::new();
        let mut ignored = Vec::new();
        for (t, p) in &kids {
            if t != b"trak" {
                continue;
            }
            match parse_trak(p)? {
                ParsedTrak::Ignored(id) => ignored.push(id),
                ParsedTrak::Track(info, timescale) => {
                    let defaults = trex
                        .iter()
                        .find(|(id, _)| *id == info.id)
                        .map(|(_, d)| d.clone())
                        .unwrap_or(TrexDefaults {
                            duration: 0,
                            size: 0,
                            flags: 0,
                        });
                    if states.iter().any(|s: &TrackState| s.id == info.id) {
                        return err("mp4: duplicate track ID");
                    }
                    states.push(TrackState {
                        id: info.id,
                        kind: info.codec.kind(),
                        timescale,
                        trex: defaults,
                        next_dts: None,
                    });
                    infos.push(info);
                },
            }
        }
        if infos.is_empty() {
            return err("mp4: initialization segment has no audio or video track");
        }

        let duration = {
            let raw = fragment_duration.filter(|d| *d != 0).or(movie_duration);
            match raw {
                Some(d) if d != 0 && movie_timescale != 0 => {
                    ticks_to_ns(d as i128, movie_timescale).ok()
                },
                _ => None,
            }
        };

        self.tracks = states;
        self.ignored = ignored;
        self.have_init = true;
        Ok(InitSegment {
            tracks: infos,
            duration,
        })
    }

    // -- media segment --------------------------------------------------------

    /// `window` starts at the `moof` box and ends at the end of the `mdat`
    /// that follows it; `moof_len` is the size of the `moof` box.
    fn parse_moof(
        &mut self,
        window: &[u8],
        moof_len: usize,
    ) -> Result<Vec<CodedFrame>, ParseError> {
        if !self.have_init {
            return err("mp4: media segment before initialization segment");
        }
        let (_, hdr, _) = box_header(window)?.ok_or_else(|| ParseError("mp4: bad moof".into()))?;
        let payload = slice(window, hdr, moof_len.saturating_sub(hdr))?;
        let mut frames = Vec::new();
        // End of the data of the previous traf (legacy addressing).
        let mut prev_end: usize = 0;
        for (t, p) in children(payload)? {
            if &t != b"traf" {
                continue;
            }
            prev_end = self.parse_traf(p, window, prev_end, &mut frames)?;
        }
        Ok(frames)
    }

    fn parse_traf(
        &mut self,
        traf: &[u8],
        window: &[u8],
        prev_end: usize,
        out: &mut Vec<CodedFrame>,
    ) -> Result<usize, ParseError> {
        let kids = children(traf)?;
        let tfhd =
            find(&kids, b"tfhd").ok_or_else(|| ParseError("mp4: traf without tfhd".into()))?;
        let flags = u32_at(tfhd, 0)? & 0x00ff_ffff;
        let track_id = u32_at(tfhd, 4)?;
        let mut off = 8usize;
        let take32 = |present: bool, off: &mut usize| -> Result<Option<u32>, ParseError> {
            if present {
                let v = u32_at(tfhd, *off)?;
                *off += 4;
                Ok(Some(v))
            } else {
                Ok(None)
            }
        };
        if flags & 0x1 != 0 {
            // base-data-offset: absolute file offset, meaningless in a
            // byte stream whose origin we do not know.
            return err("mp4: tfhd base-data-offset is not supported");
        }
        let _sdi = take32(flags & 0x2 != 0, &mut off)?;
        let def_duration = take32(flags & 0x8 != 0, &mut off)?;
        let def_size = take32(flags & 0x10 != 0, &mut off)?;
        let def_flags = take32(flags & 0x20 != 0, &mut off)?;
        let default_base_is_moof = flags & 0x2_0000 != 0;

        if self.ignored.contains(&track_id) {
            return Ok(prev_end);
        }
        let Some(idx) = self.tracks.iter().position(|t| t.id == track_id) else {
            return err(format!("mp4: traf for unknown track {track_id}"));
        };

        let base_dts: Option<i128> = match find(&kids, b"tfdt") {
            Some(p) => Some(if u8_at(p, 0)? == 1 {
                u64_at(p, 4)? as i128
            } else {
                u32_at(p, 4)? as i128
            }),
            None => None,
        };

        let (kind, timescale, trex, next_dts) = {
            let t = &self.tracks[idx];
            (t.kind, t.timescale, t.trex.clone(), t.next_dts)
        };
        let mut dts: i128 = base_dts.or(next_dts).unwrap_or(0);

        let base: usize = if default_base_is_moof { 0 } else { prev_end };
        // Without an explicit data_offset a trun continues after the previous one.
        let mut cursor: Option<usize> = None;
        let mut traf_end = prev_end;

        for (t, p) in &kids {
            if t != b"trun" {
                continue;
            }
            let version = u8_at(p, 0)?;
            let tflags = u32_at(p, 0)? & 0x00ff_ffff;
            let count = u32_at(p, 4)?;
            if count > MAX_SAMPLES_PER_TRUN {
                return err("mp4: too many samples in trun");
            }
            let mut o = 8usize;
            let mut data_offset: Option<i32> = None;
            if tflags & 0x1 != 0 {
                data_offset = Some(u32_at(p, o)? as i32);
                o += 4;
            }
            let mut first_flags: Option<u32> = None;
            if tflags & 0x4 != 0 {
                first_flags = Some(u32_at(p, o)?);
                o += 4;
            }
            let per_sample = [0x100u32, 0x200, 0x400, 0x800]
                .iter()
                .filter(|f| tflags & **f != 0)
                .count()
                * 4;
            let table_len = per_sample
                .checked_mul(count as usize)
                .ok_or_else(|| ParseError("mp4: trun overflow".into()))?;
            let table = slice(p, o, table_len)?;

            let mut pos: usize = match data_offset {
                Some(d) => {
                    let start = base as i64 + d as i64;
                    usize::try_from(start)
                        .map_err(|_| ParseError("mp4: negative trun data offset".into()))?
                },
                None => cursor.unwrap_or(base),
            };

            let mut to = 0usize;
            for i in 0..count {
                let mut duration = def_duration.unwrap_or(trex.duration);
                let mut size = def_size.unwrap_or(trex.size);
                let mut sflags = def_flags.unwrap_or(trex.flags);
                let mut cts: i128 = 0;
                if tflags & 0x100 != 0 {
                    duration = u32_at(table, to)?;
                    to += 4;
                }
                if tflags & 0x200 != 0 {
                    size = u32_at(table, to)?;
                    to += 4;
                }
                if tflags & 0x400 != 0 {
                    sflags = u32_at(table, to)?;
                    to += 4;
                } else if let (0, Some(f)) = (i, first_flags) {
                    sflags = f;
                }
                if tflags & 0x800 != 0 {
                    let raw = u32_at(table, to)?;
                    to += 4;
                    cts = if version == 0 {
                        raw as i128
                    } else {
                        (raw as i32) as i128
                    };
                }
                // first_sample_flags overrides only when per-sample flags are absent.
                if size == 0 {
                    return err("mp4: zero-sized sample");
                }
                let end = pos
                    .checked_add(size as usize)
                    .ok_or_else(|| ParseError("mp4: sample offset overflow".into()))?;
                let bytes = window
                    .get(pos..end)
                    .ok_or_else(|| ParseError("mp4: sample outside of mdat".into()))?;

                let dts_ns = ticks_to_ns(dts, timescale)?;
                let pts_ns = ticks_to_ns(dts + cts, timescale)?;
                let end_ns = ticks_to_ns(dts + duration as i128, timescale)?;
                out.push(CodedFrame {
                    track_id,
                    pts: pts_ns,
                    dts: dts_ns,
                    duration: end_ns.saturating_sub(dts_ns).max(0),
                    keyframe: kind == TrackKind::Audio || sflags & 0x1_0000 == 0,
                    data: Arc::from(bytes),
                });
                dts += duration as i128;
                pos = end;
            }
            cursor = Some(pos);
            traf_end = traf_end.max(pos);
        }

        self.tracks[idx].next_dts = Some(dts);
        Ok(traf_end)
    }

    /// Runs the segment parser loop over `self.buf`; returns the number of
    /// bytes consumed.
    fn run(&mut self, buf: &[u8], events: &mut Vec<ParseEvent>) -> Result<usize, ParseError> {
        let mut pos = 0usize;
        loop {
            // Discard the remainder of an ignored box.
            if self.skip > 0 {
                let avail = (buf.len() - pos) as u64;
                let n = avail.min(self.skip);
                self.skip -= n;
                pos += n as usize;
                if self.skip > 0 {
                    return Ok(pos);
                }
            }
            let rest = &buf[pos..];
            let Some((typ, hdr, size)) = box_header(rest)? else {
                return Ok(pos);
            };
            if size == 0 {
                return err("mp4: box with size 0 (to end of file) is not supported");
            }
            let wanted = matches!(&typ, b"moov" | b"moof");
            if !wanted {
                // Ignored box: drop it as it arrives.
                self.skip = size;
                continue;
            }
            if size > MAX_BUFFERED_BOX {
                return err("mp4: box too large");
            }
            let size = size as usize;
            if rest.len() < size {
                return Ok(pos);
            }
            if &typ == b"moov" {
                let init = self.parse_moov(&rest[hdr..size])?;
                events.push(ParseEvent::InitSegment(init));
                pos += size;
                continue;
            }
            // moof: find the mdat that follows (skipping other boxes).
            let mut q = size;
            let mdat_end = loop {
                let Some((t2, _, s2)) = box_header(&rest[q.min(rest.len())..])? else {
                    return Ok(pos);
                };
                if s2 == 0 {
                    return err("mp4: box with size 0 after moof");
                }
                if s2 > MAX_BUFFERED_BOX || (q as u64).saturating_add(s2) > MAX_BUFFERED_BOX {
                    return err("mp4: media segment too large");
                }
                let end = q + s2 as usize;
                if &t2 == b"mdat" {
                    if rest.len() < end {
                        return Ok(pos);
                    }
                    break end;
                }
                if matches!(&t2, b"moof" | b"moov") {
                    return err("mp4: moof without mdat");
                }
                if rest.len() < end {
                    return Ok(pos);
                }
                q = end;
            };
            let frames = self.parse_moof(&rest[..mdat_end], size)?;
            if !frames.is_empty() {
                events.push(ParseEvent::Frames(frames));
            }
            pos += mdat_end;
        }
    }
}

// ---------------------------------------------------------------------------
// trak / sample entries.
// ---------------------------------------------------------------------------

enum ParsedTrak {
    Ignored(u32),
    /// Track info and the media timescale.
    Track(TrackInfo, u32),
}

fn parse_trak(trak: &[u8]) -> Result<ParsedTrak, ParseError> {
    let kids = children(trak)?;
    let tkhd = find(&kids, b"tkhd").ok_or_else(|| ParseError("mp4: trak without tkhd".into()))?;
    let id = if u8_at(tkhd, 0)? == 1 {
        u32_at(tkhd, 20)?
    } else {
        u32_at(tkhd, 12)?
    };
    let mdia = find(&kids, b"mdia").ok_or_else(|| ParseError("mp4: trak without mdia".into()))?;
    let mkids = children(mdia)?;
    let hdlr = find(&mkids, b"hdlr").ok_or_else(|| ParseError("mp4: mdia without hdlr".into()))?;
    let handler = slice(hdlr, 8, 4)?;
    let kind = match handler {
        b"vide" => TrackKind::Video,
        b"soun" => TrackKind::Audio,
        _ => return Ok(ParsedTrak::Ignored(id)),
    };
    let mdhd = find(&mkids, b"mdhd").ok_or_else(|| ParseError("mp4: mdia without mdhd".into()))?;
    let (timescale, lang) = if u8_at(mdhd, 0)? == 1 {
        (u32_at(mdhd, 20)?, u16_at(mdhd, 32)?)
    } else {
        (u32_at(mdhd, 12)?, u16_at(mdhd, 20)?)
    };
    if timescale == 0 {
        return err("mp4: track with zero timescale");
    }
    let language = decode_language(lang);

    let minf = find(&mkids, b"minf").ok_or_else(|| ParseError("mp4: mdia without minf".into()))?;
    let stbl = find(&children(minf)?, b"stbl")
        .ok_or_else(|| ParseError("mp4: minf without stbl".into()))?;
    let stsd = find(&children(stbl)?, b"stsd")
        .ok_or_else(|| ParseError("mp4: stbl without stsd".into()))?;
    let entry_count = u32_at(stsd, 4)?;
    if entry_count == 0 {
        return err("mp4: empty stsd");
    }
    let entries = children(slice(stsd, 8, stsd.len().saturating_sub(8))?)?;
    let (fourcc, entry) = entries
        .first()
        .ok_or_else(|| ParseError("mp4: empty stsd".into()))?;
    let mut info = parse_sample_entry(id, kind, fourcc, entry)?;
    info.language = language;
    Ok(ParsedTrak::Track(info, timescale))
}

fn decode_language(packed: u16) -> String {
    let mut s = String::new();
    for shift in [10u16, 5, 0] {
        let c = (packed >> shift) & 0x1f;
        if !(1..=26).contains(&c) {
            return String::new();
        }
        s.push((c as u8 + 0x60) as char);
    }
    s
}

fn parse_sample_entry(
    id: u32,
    kind: TrackKind,
    fourcc: &Fourcc,
    entry: &[u8],
) -> Result<TrackInfo, ParseError> {
    let mut info = TrackInfo {
        id,
        kind,
        codec: Codec::H264,
        codec_private: Vec::new(),
        width: 0,
        height: 0,
        channels: 0,
        sample_rate: 0,
        language: String::new(),
    };
    if matches!(fourcc, b"encv" | b"enca") {
        return err("mp4: encrypted tracks are not supported");
    }
    match kind {
        TrackKind::Video => {
            info.width = u16_at(entry, 24)? as u32;
            info.height = u16_at(entry, 26)? as u32;
            let kids = children(slice(entry, 78, entry.len().saturating_sub(78))?)?;
            let (codec, cfg): (Codec, &[u8; 4]) = match fourcc {
                b"avc1" | b"avc3" => (Codec::H264, b"avcC"),
                b"hvc1" | b"hev1" => (Codec::H265, b"hvcC"),
                b"vp09" => (Codec::Vp9, b"vpcC"),
                b"av01" => (Codec::Av1, b"av1C"),
                _ => return err(format!("mp4: unsupported video sample entry {fourcc:?}")),
            };
            info.codec = codec;
            info.codec_private = find(&kids, cfg)
                .ok_or_else(|| ParseError("mp4: missing codec configuration box".into()))?
                .to_vec();
        },
        TrackKind::Audio => {
            let version = u16_at(entry, 8)?;
            info.channels = u16_at(entry, 16)? as u32;
            info.sample_rate = u32_at(entry, 24)? >> 16;
            let header = match version {
                0 => 28,
                1 => 28 + 16,
                _ => return err("mp4: unsupported audio sample entry version"),
            };
            let kids = children(slice(entry, header, entry.len().saturating_sub(header))?)?;
            match fourcc {
                b"mp4a" => {
                    let esds = find(&kids, b"esds")
                        .ok_or_else(|| ParseError("mp4: mp4a without esds".into()))?;
                    let (oti, asc) = parse_esds(esds)?;
                    match oti {
                        0x40 | 0x66 | 0x67 | 0x68 => {
                            info.codec = Codec::Aac;
                            if asc.is_empty() {
                                return err("mp4: AAC without AudioSpecificConfig");
                            }
                            info.codec_private = asc;
                        },
                        0x69 | 0x6b => info.codec = Codec::Mp3,
                        _ => {
                            return err(format!("mp4: unsupported audio object type {oti:#x}"));
                        },
                    }
                },
                b"Opus" => {
                    let dops = find(&kids, b"dOps")
                        .ok_or_else(|| ParseError("mp4: Opus without dOps".into()))?;
                    info.codec = Codec::Opus;
                    info.codec_private = opus_head_from_dops(dops)?;
                },
                b"fLaC" => {
                    let dfla = find(&kids, b"dfLa")
                        .ok_or_else(|| ParseError("mp4: fLaC without dfLa".into()))?;
                    info.codec = Codec::Flac;
                    info.codec_private = dfla.to_vec();
                },
                _ => return err(format!("mp4: unsupported audio sample entry {fourcc:?}")),
            }
        },
    }
    Ok(info)
}

/// Reads an MPEG-4 descriptor header: `(tag, payload_start, payload_len)`.
fn descriptor(data: &[u8], pos: usize) -> Result<(u8, usize, usize), ParseError> {
    let tag = u8_at(data, pos)?;
    let mut len = 0usize;
    let mut p = pos + 1;
    for _ in 0..4 {
        let b = u8_at(data, p)?;
        p += 1;
        len = (len << 7) | (b & 0x7f) as usize;
        if b & 0x80 == 0 {
            break;
        }
    }
    let end = p
        .checked_add(len)
        .filter(|e| *e <= data.len())
        .ok_or_else(|| ParseError("mp4: descriptor exceeds its box".into()))?;
    Ok((tag, p, end - p))
}

/// Returns `(objectTypeIndication, DecoderSpecificInfo bytes)` from an `esds` payload.
fn parse_esds(esds: &[u8]) -> Result<(u8, Vec<u8>), ParseError> {
    let data = slice(esds, 4, esds.len().saturating_sub(4))?; // skip version/flags
    let (tag, start, len) = descriptor(data, 0)?;
    if tag != 0x03 {
        return err("mp4: esds without ES_Descriptor");
    }
    let es = slice(data, start, len)?;
    let flags = u8_at(es, 2)?;
    let mut p = 3usize;
    if flags & 0x80 != 0 {
        p += 2;
    }
    if flags & 0x40 != 0 {
        p += 1 + u8_at(es, p)? as usize;
    }
    if flags & 0x20 != 0 {
        p += 2;
    }
    let (tag, dstart, dlen) = descriptor(es, p)?;
    if tag != 0x04 {
        return err("mp4: ES_Descriptor without DecoderConfigDescriptor");
    }
    let dcd = slice(es, dstart, dlen)?;
    let oti = u8_at(dcd, 0)?;
    let mut asc = Vec::new();
    if dcd.len() > 13 {
        let (tag, s, l) = descriptor(dcd, 13)?;
        if tag == 0x05 {
            asc = slice(dcd, s, l)?.to_vec();
        }
    }
    Ok((oti, asc))
}

/// Rebuilds an `OpusHead` identification header from a `dOps` payload
/// (big-endian fields) as stored in WebM/Ogg (little-endian).
fn opus_head_from_dops(dops: &[u8]) -> Result<Vec<u8>, ParseError> {
    let channels = u8_at(dops, 1)?;
    let pre_skip = u16_at(dops, 2)?;
    let rate = u32_at(dops, 4)?;
    let gain = u16_at(dops, 8)?;
    let family = u8_at(dops, 10)?;
    let mut out = Vec::with_capacity(19 + 2 + channels as usize);
    out.extend_from_slice(b"OpusHead");
    out.push(1);
    out.push(channels);
    out.extend_from_slice(&pre_skip.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&gain.to_le_bytes());
    out.push(family);
    if family != 0 {
        out.extend_from_slice(slice(dops, 11, 2 + channels as usize)?);
    }
    Ok(out)
}

impl ByteStreamParser for Mp4Parser {
    fn append(&mut self, data: &[u8]) -> Result<Vec<ParseEvent>, ParseError> {
        let mut buf = std::mem::take(&mut self.buf);
        buf.extend_from_slice(data);
        let mut events = Vec::new();
        match self.run(&buf, &mut events) {
            Ok(consumed) => {
                buf.drain(..consumed);
                self.buf = buf;
                Ok(events)
            },
            Err(e) => {
                self.skip = 0;
                Err(e)
            },
        }
    }

    fn reset(&mut self) {
        self.buf.clear();
        self.skip = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H264: &[u8] = include_bytes!("../tests/fixtures/h264.mp4");
    const AAC: &[u8] = include_bytes!("../tests/fixtures/aac.mp4");
    const OPUS: &[u8] = include_bytes!("../tests/fixtures/opus.mp4");

    /// Feeds `chunks` and returns the init segments and all frames.
    fn run(chunks: &[&[u8]]) -> Result<(Vec<InitSegment>, Vec<CodedFrame>), ParseError> {
        let mut p = Mp4Parser::new();
        let mut inits = Vec::new();
        let mut frames = Vec::new();
        for c in chunks {
            for ev in p.append(c)? {
                match ev {
                    ParseEvent::InitSegment(i) => inits.push(i),
                    ParseEvent::Frames(f) => frames.extend(f),
                }
            }
        }
        Ok((inits, frames))
    }

    fn whole(data: &[u8]) -> (InitSegment, Vec<CodedFrame>) {
        let (mut inits, frames) = run(&[data]).expect("parse");
        assert_eq!(inits.len(), 1);
        (inits.remove(0), frames)
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    fn check_timeline(frames: &[CodedFrame], expected_len_ns: i64) {
        assert!(!frames.is_empty());
        for w in frames.windows(2) {
            assert!(w[1].dts > w[0].dts, "dts must increase");
            // Contiguous within rounding.
            assert!((w[0].dts + w[0].duration - w[1].dts).abs() <= 1);
        }
        let total: i64 = frames.iter().map(|f| f.duration).sum();
        assert!(
            (total - expected_len_ns).abs() < 100_000_000,
            "total {total} vs {expected_len_ns}"
        );
    }

    #[test]
    fn h264_init_and_frames() {
        let (init, frames) = whole(H264);
        assert_eq!(init.tracks.len(), 1);
        let t = &init.tracks[0];
        assert_eq!(t.codec, Codec::H264);
        assert_eq!(t.kind, TrackKind::Video);
        assert_eq!((t.width, t.height), (64, 48));
        assert_eq!(t.codec_private[0], 1);
        assert_eq!(frames.len(), 50);
        assert!(frames[0].keyframe);
        let keys = frames.iter().filter(|f| f.keyframe).count();
        assert!((2..=4).contains(&keys), "keyframes: {keys}");
        assert!(
            frames
                .iter()
                .all(|f| f.track_id == t.id && !f.data.is_empty())
        );
        check_timeline(&frames, 2_000_000_000);
        // B-frames: some pts differ from dts, and pts is never before the first dts.
        assert!(frames.iter().any(|f| f.pts != f.dts));
        assert!(frames.iter().all(|f| f.pts >= frames[0].dts));
        // Length-prefixed NAL units: first 4 bytes give a length inside the sample.
        let d = &frames[0].data;
        let n = u32::from_be_bytes([d[0], d[1], d[2], d[3]]) as usize;
        assert!(n + 4 <= d.len());
    }

    #[test]
    fn aac_init_and_frames() {
        let (init, frames) = whole(AAC);
        let t = &init.tracks[0];
        assert_eq!(t.codec, Codec::Aac);
        assert_eq!(t.channels, 2);
        assert_eq!(t.sample_rate, 44100);
        // AudioSpecificConfig: object type 2 (AAC-LC) in the top 5 bits.
        assert!(t.codec_private.len() >= 2);
        assert_eq!(t.codec_private[0] >> 3, 2);
        assert!(
            frames.len() >= 98 && frames.len() <= 101,
            "{}",
            frames.len()
        );
        assert!(frames.iter().all(|f| f.keyframe && f.pts == f.dts));
        check_timeline(&frames, 2_321_000_000);
    }

    #[test]
    fn opus_init_and_frames() {
        let (init, frames) = whole(OPUS);
        let t = &init.tracks[0];
        assert_eq!(t.codec, Codec::Opus);
        assert_eq!(&t.codec_private[..8], b"OpusHead");
        assert_eq!(t.codec_private[8], 1);
        assert_eq!(t.codec_private[9] as u32, t.channels);
        assert_eq!(t.channels, 2);
        let rate = u32::from_le_bytes([
            t.codec_private[12],
            t.codec_private[13],
            t.codec_private[14],
            t.codec_private[15],
        ]);
        assert_eq!(rate, 48000);
        assert!(
            frames.len() >= 98 && frames.len() <= 101,
            "{}",
            frames.len()
        );
        assert!(frames.iter().all(|f| f.keyframe));
        check_timeline(&frames, 2_000_000_000);
    }

    #[test]
    fn byte_by_byte_and_random_chunks_match_whole() {
        for data in [H264, AAC, OPUS] {
            let (init, frames) = whole(data);
            let single: Vec<&[u8]> = data.chunks(1).collect();
            let (i1, f1) = run(&single).expect("byte by byte");
            assert_eq!(i1, vec![init.clone()]);
            assert_eq!(f1, frames);

            let mut rng = Rng(0x9e3779b97f4a7c15);
            for _ in 0..8 {
                let mut chunks: Vec<&[u8]> = Vec::new();
                let mut pos = 0;
                while pos < data.len() {
                    let n = 1 + (rng.next() % 3000) as usize;
                    let end = (pos + n).min(data.len());
                    chunks.push(&data[pos..end]);
                    pos = end;
                }
                let (i2, f2) = run(&chunks).expect("random chunks");
                assert_eq!(i2, vec![init.clone()]);
                assert_eq!(f2, frames);
            }
        }
    }

    #[test]
    fn media_before_init_is_an_error() {
        // Skip ftyp + moov: start at the first moof.
        let pos = H264.windows(4).position(|w| w == b"moof").expect("moof") - 4;
        let mut p = Mp4Parser::new();
        assert!(p.append(&H264[pos..]).is_err());
    }

    #[test]
    fn reset_keeps_tracks_and_drops_partial_data() {
        let moov_end = {
            let ftyp = u32::from_be_bytes([H264[0], H264[1], H264[2], H264[3]]) as usize;
            ftyp + u32::from_be_bytes([H264[ftyp], H264[ftyp + 1], H264[ftyp + 2], H264[ftyp + 3]])
                as usize
        };
        let mut p = Mp4Parser::new();
        let ev = p.append(&H264[..moov_end + 100]).expect("init + partial");
        assert_eq!(ev.len(), 1);
        p.reset();
        // Continue with whole media segments (start of the second moof).
        let first_moof = moov_end;
        let size = u32::from_be_bytes([
            H264[first_moof],
            H264[first_moof + 1],
            H264[first_moof + 2],
            H264[first_moof + 3],
        ]) as usize;
        let mdat = u32::from_be_bytes([
            H264[first_moof + size],
            H264[first_moof + size + 1],
            H264[first_moof + size + 2],
            H264[first_moof + size + 3],
        ]) as usize;
        let second = first_moof + size + mdat;
        let ev = p.append(&H264[second..]).expect("media after reset");
        assert!(matches!(ev.first(), Some(ParseEvent::Frames(f)) if !f.is_empty()));
    }

    #[test]
    fn second_moov_reinitializes() {
        let mut data = H264.to_vec();
        data.extend_from_slice(AAC);
        let (inits, frames) = run(&[&data]).expect("parse");
        assert_eq!(inits.len(), 2);
        assert_eq!(inits[0].tracks[0].codec, Codec::H264);
        assert_eq!(inits[1].tracks[0].codec, Codec::Aac);
        assert!(frames.len() > 140);
    }

    #[test]
    fn truncated_input_waits_and_garbage_never_panics() {
        for data in [H264, AAC, OPUS] {
            let mut cut = 0;
            while cut < data.len() {
                let mut p = Mp4Parser::new();
                let _ = p.append(&data[..cut]);
                cut += 13;
            }
        }
        let mut rng = Rng(0x1234_5678_9abc_def1);
        for round in 0..300 {
            let src = [H264, AAC, OPUS][round % 3];
            let mut d = src.to_vec();
            let flips = 1 + rng.next() % 8;
            for _ in 0..flips {
                // Concentrate on the header-heavy first part half of the time.
                let limit = if rng.next().is_multiple_of(2) {
                    1200.min(d.len())
                } else {
                    d.len()
                };
                let i = (rng.next() as usize) % limit;
                d[i] = rng.next() as u8;
            }
            let mut p = Mp4Parser::new();
            let mut pos = 0;
            while pos < d.len() {
                let n = 1 + (rng.next() % 2000) as usize;
                let end = (pos + n).min(d.len());
                if p.append(&d[pos..end]).is_err() {
                    break;
                }
                pos = end;
            }
        }
        // Pure garbage.
        for _ in 0..200 {
            let len = (rng.next() % 200) as usize;
            let d: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
            let mut p = Mp4Parser::new();
            let _ = p.append(&d);
        }
    }

    // -- hand-built streams ---------------------------------------------------

    fn bx(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut v = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(typ);
        v.extend_from_slice(payload);
        v
    }

    fn full(typ: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![version];
        p.extend_from_slice(&flags.to_be_bytes()[1..]);
        p.extend_from_slice(payload);
        bx(typ, &p)
    }

    fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
        parts.concat()
    }

    fn sample_entry(fourcc: &[u8; 4]) -> Vec<u8> {
        let mut p = vec![0u8; 24];
        p[6] = 0;
        p[7] = 1;
        p.extend_from_slice(&16u16.to_be_bytes());
        p.extend_from_slice(&16u16.to_be_bytes());
        p.resize(78, 0);
        p.extend_from_slice(&bx(b"avcC", &[1, 0x42, 0, 0x1e]));
        bx(fourcc, &p)
    }

    fn minimal_moov(entry: Vec<u8>, with_trex: bool) -> Vec<u8> {
        let mut mvhd = vec![0u8; 96];
        mvhd[8..12].copy_from_slice(&1000u32.to_be_bytes()); // timescale
        mvhd[12..16].copy_from_slice(&5000u32.to_be_bytes()); // duration
        let mut tkhd = vec![0u8; 80];
        tkhd[8..12].copy_from_slice(&7u32.to_be_bytes());
        let mut mdhd = vec![0u8; 20];
        mdhd[8..12].copy_from_slice(&1000u32.to_be_bytes());
        mdhd[16..18].copy_from_slice(&0x55c4u16.to_be_bytes()); // "und"
        let mut hdlr = vec![0u8; 20];
        hdlr[4..8].copy_from_slice(b"vide");
        let mut stsd_p = 1u32.to_be_bytes().to_vec();
        stsd_p.extend_from_slice(&entry);
        let stbl = bx(b"stbl", &full(b"stsd", 0, 0, &stsd_p));
        let trak = bx(
            b"trak",
            &cat(&[
                full(b"tkhd", 0, 3, &tkhd),
                bx(
                    b"mdia",
                    &cat(&[
                        full(b"mdhd", 0, 0, &mdhd),
                        full(b"hdlr", 0, 0, &hdlr),
                        bx(b"minf", &stbl),
                    ]),
                ),
            ]),
        );
        let mut parts = vec![full(b"mvhd", 0, 0, &mvhd), trak];
        if with_trex {
            let mut trex = Vec::new();
            for v in [7u32, 1, 40, 4, 0x0001_0000] {
                trex.extend_from_slice(&v.to_be_bytes());
            }
            parts.push(bx(b"mvex", &full(b"trex", 0, 0, &trex)));
        }
        bx(b"moov", &cat(&parts))
    }

    /// moof (one traf, one trun) + mdat. `data_offset_fix` receives the moof size.
    fn fragment(
        tfhd: Vec<u8>,
        tfdt: Option<Vec<u8>>,
        trun: impl Fn(i32) -> Vec<u8>,
        mdat: &[u8],
    ) -> Vec<u8> {
        let build = |off: i32| {
            let mut traf = vec![tfhd.clone()];
            traf.extend(tfdt.clone());
            traf.push(trun(off));
            bx(
                b"moof",
                &cat(&[
                    full(b"mfhd", 0, 0, &1u32.to_be_bytes()),
                    bx(b"traf", &cat(&traf)),
                ]),
            )
        };
        let size = build(0).len();
        let mut out = build(size as i32 + 8);
        out.extend_from_slice(&bx(b"mdat", mdat));
        out
    }

    #[test]
    fn hand_built_v1_trun_signed_cts_and_tfhd_defaults() {
        // tfhd: default-base-is-moof | default duration | default size | default flags
        let mut t = 7u32.to_be_bytes().to_vec();
        t.extend_from_slice(&40u32.to_be_bytes());
        t.extend_from_slice(&2u32.to_be_bytes());
        t.extend_from_slice(&0x0101_0000u32.to_be_bytes()); // non-sync
        let tfhd = full(b"tfhd", 0, 0x2_0000 | 0x8 | 0x10 | 0x20, &t);
        let tfdt = full(b"tfdt", 1, 0, &1000u64.to_be_bytes());
        // trun v1: data_offset, first_sample_flags, per-sample cts only.
        let trun = |off: i32| {
            let mut p = 3u32.to_be_bytes().to_vec();
            p.extend_from_slice(&off.to_be_bytes());
            p.extend_from_slice(&0u32.to_be_bytes()); // first sample is sync
            for c in [80i32, -40, 0] {
                p.extend_from_slice(&c.to_be_bytes());
            }
            full(b"trun", 1, 0x1 | 0x4 | 0x800, &p)
        };
        let stream = cat(&[
            bx(b"ftyp", b"isom\0\0\0\0isom"),
            minimal_moov(sample_entry(b"avc1"), false),
            fragment(tfhd, Some(tfdt), trun, &[1, 2, 3, 4, 5, 6]),
        ]);
        let (inits, frames) = run(&[&stream]).expect("parse");
        let t = &inits[0].tracks[0];
        assert_eq!((t.id, t.width, t.height), (7, 16, 16));
        assert_eq!(t.language, "und");
        assert_eq!(inits[0].duration, Some(5_000_000_000));
        assert_eq!(frames.len(), 3);
        assert_eq!(&*frames[0].data, &[1, 2]);
        assert_eq!(&*frames[2].data, &[5, 6]);
        assert_eq!(frames[0].dts, 1_000_000_000);
        assert_eq!(frames[1].dts, 1_040_000_000);
        assert_eq!(frames[0].pts, 1_080_000_000);
        assert_eq!(frames[1].pts, 1_000_000_000); // negative offset
        assert_eq!(frames[0].duration, 40_000_000);
        assert!(frames[0].keyframe && !frames[1].keyframe && !frames[2].keyframe);
    }

    #[test]
    fn hand_built_trex_defaults_and_dts_continuation() {
        // No defaults in tfhd, no tfdt: trex supplies duration 40, size 4, flags non-sync.
        let tfhd = full(b"tfhd", 0, 0x2_0000, &7u32.to_be_bytes());
        let trun = |off: i32| {
            let mut p = 2u32.to_be_bytes().to_vec();
            p.extend_from_slice(&off.to_be_bytes());
            full(b"trun", 0, 0x1, &p)
        };
        let frag = fragment(tfhd, None, trun, &[0; 8]);
        let mut stream = minimal_moov(sample_entry(b"avc1"), true);
        stream.extend_from_slice(&frag);
        stream.extend_from_slice(&bx(b"free", &[0; 5]));
        stream.extend_from_slice(&frag);
        let (_, frames) = run(&[&stream]).expect("parse");
        assert_eq!(frames.len(), 4);
        let dts: Vec<i64> = frames.iter().map(|f| f.dts).collect();
        assert_eq!(dts, vec![0, 40_000_000, 80_000_000, 120_000_000]);
        assert!(frames.iter().all(|f| !f.keyframe && f.data.len() == 4));
    }

    #[test]
    fn largesize_header_and_size_zero() {
        // A 64-bit-size `free` box before the moov is skipped.
        let mut stream = Vec::new();
        stream.extend_from_slice(&1u32.to_be_bytes());
        stream.extend_from_slice(b"free");
        stream.extend_from_slice(&(16u64 + 3).to_be_bytes());
        stream.extend_from_slice(&[9, 9, 9]);
        stream.extend_from_slice(&minimal_moov(sample_entry(b"avc1"), false));
        let (inits, _) = run(&[&stream]).expect("parse");
        assert_eq!(inits.len(), 1);

        let mut zero = minimal_moov(sample_entry(b"avc1"), false);
        zero.extend_from_slice(&0u32.to_be_bytes());
        zero.extend_from_slice(b"mdat");
        assert!(run(&[&zero]).is_err());
    }

    #[test]
    fn encrypted_entry_is_an_error() {
        let stream = minimal_moov(sample_entry(b"encv"), false);
        assert!(run(&[&stream]).is_err());
    }

    #[test]
    fn sample_outside_mdat_is_an_error() {
        let tfhd = full(b"tfhd", 0, 0x2_0000, &7u32.to_be_bytes());
        let trun = |off: i32| {
            let mut p = 1u32.to_be_bytes().to_vec();
            p.extend_from_slice(&off.to_be_bytes());
            p.extend_from_slice(&1000u32.to_be_bytes());
            full(b"trun", 0, 0x1 | 0x200, &p)
        };
        let mut stream = minimal_moov(sample_entry(b"avc1"), true);
        stream.extend_from_slice(&fragment(tfhd, None, trun, &[0; 8]));
        assert!(run(&[&stream]).is_err());
    }
}
