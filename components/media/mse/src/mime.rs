/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! MIME type handling for `MediaSource.isTypeSupported()`, `addSourceBuffer()`
//! and `changeType()`.

use crate::{ByteStreamFormat, Codec, TrackKind};

/// A parsed MSE type string such as `video/mp4; codecs="avc1.4d401e"`.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedType {
    pub format: ByteStreamFormat,
    /// `audio/...` or `video/...`.
    pub top_level: TrackKind,
    /// Codecs listed in the `codecs` parameter, in order. Empty if the
    /// parameter is missing.
    pub codecs: Vec<Codec>,
}

/// Maps one entry of a `codecs` parameter to a [`Codec`].
pub fn codec_from_string(codec: &str) -> Option<Codec> {
    let codec = codec.trim().trim_matches('"');
    let lower = codec.to_ascii_lowercase();
    let base = lower.split('.').next().unwrap_or("");
    Some(match base {
        "avc1" | "avc3" => Codec::H264,
        "hvc1" | "hev1" => Codec::H265,
        "vp8" => Codec::Vp8,
        "vp9" | "vp09" => Codec::Vp9,
        "av01" => Codec::Av1,
        "mp4a" => match lower.as_str() {
            // mp4a.40.x: MPEG-4 audio (AAC family); mp4a.67/66/68: MPEG-2 AAC.
            l if l.starts_with("mp4a.40") || l == "mp4a.67" || l == "mp4a.66" || l == "mp4a.68" => {
                Codec::Aac
            },
            "mp4a.69" | "mp4a.6b" | "mp4a.40.34" => Codec::Mp3,
            _ => return None,
        },
        "opus" => Codec::Opus,
        "vorbis" => Codec::Vorbis,
        "flac" => Codec::Flac,
        "mp3" => Codec::Mp3,
        _ => return None,
    })
}

/// Whether `codec` may appear in a byte stream of `format`.
///
/// AV1 is parsed but not offered yet: its playback path (caps, parser,
/// software decoder speed) is untested, and players such as YouTube prefer
/// AV1 whenever `isTypeSupported` accepts it, so they fall back to VP9/H.264.
pub fn codec_allowed_in(format: ByteStreamFormat, codec: Codec) -> bool {
    if codec == Codec::Av1 {
        return false;
    }
    match format {
        ByteStreamFormat::WebM => matches!(
            codec,
            Codec::Vp8 | Codec::Vp9 | Codec::Av1 | Codec::Opus | Codec::Vorbis
        ),
        ByteStreamFormat::Mp4 => matches!(
            codec,
            Codec::H264
                | Codec::H265
                | Codec::Vp9
                | Codec::Av1
                | Codec::Aac
                | Codec::Opus
                | Codec::Flac
                | Codec::Mp3
        ),
    }
}

/// Parses an MSE type string. Returns `None` if it is not a valid MIME type,
/// names a container this crate cannot demux, or lists a codec that is
/// unknown or not allowed in that container. An `audio/` type listing a
/// video codec is rejected too.
pub fn parse_type(type_: &str) -> Option<ParsedType> {
    let mut parts = split_params(type_);
    let essence = parts.next()?.trim().to_ascii_lowercase();
    let (top, sub) = essence.split_once('/')?;
    let top_level = match top {
        "audio" => TrackKind::Audio,
        "video" => TrackKind::Video,
        _ => return None,
    };
    let format = match sub {
        "mp4" => ByteStreamFormat::Mp4,
        "webm" => ByteStreamFormat::WebM,
        _ => return None,
    };

    let mut codecs = Vec::new();
    for param in parts {
        let Some((name, value)) = param.split_once('=') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("codecs") {
            continue;
        }
        let value = value.trim().trim_matches('"');
        for entry in value.split(',') {
            if entry.trim().is_empty() {
                continue;
            }
            let codec = codec_from_string(entry)?;
            if !codec_allowed_in(format, codec) {
                return None;
            }
            if top_level == TrackKind::Audio && codec.kind() == TrackKind::Video {
                return None;
            }
            codecs.push(codec);
        }
    }

    Some(ParsedType {
        format,
        top_level,
        codecs,
    })
}

/// Splits `essence; a=b; c="d;e"` on semicolons outside quotes.
fn split_params(s: &str) -> impl Iterator<Item = &str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    for (i, c) in s.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ';' if !quoted => {
                out.push(&s[start..i]);
                start = i + 1;
            },
            _ => {},
        }
    }
    out.push(&s[start..]);
    out.into_iter()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn youtube_probes_parse() {
        let t = parse_type(r#"video/webm; codecs="vp9""#).unwrap();
        assert_eq!(t.format, ByteStreamFormat::WebM);
        assert_eq!(t.codecs, vec![Codec::Vp9]);

        let t = parse_type(r#"video/mp4; codecs="avc1.4d401e""#).unwrap();
        assert_eq!(t.codecs, vec![Codec::H264]);

        let t = parse_type(r#"audio/mp4; codecs="mp4a.40.2""#).unwrap();
        assert_eq!(t.codecs, vec![Codec::Aac]);

        let t = parse_type(r#"audio/webm; codecs="opus""#).unwrap();
        assert_eq!(t.codecs, vec![Codec::Opus]);

        let t = parse_type(
            r#"video/webm; codecs="vp09.00.51.08.01.01.01.01.00"; width=3840; height=2160; framerate=60"#,
        )
        .unwrap();
        assert_eq!(t.codecs, vec![Codec::Vp9]);
    }

    #[test]
    fn rejects_unknown_and_mismatched() {
        assert!(parse_type("video/ogg").is_none());
        assert!(parse_type(r#"video/webm; codecs="avc1.4d401e""#).is_none());
        assert!(parse_type(r#"audio/mp4; codecs="avc1.4d401e""#).is_none());
        assert!(parse_type(r#"video/mp4; codecs="bogus""#).is_none());
        assert!(parse_type("text/plain").is_none());
        assert!(parse_type(r#"video/mp4; codecs="av01.0.05M.08""#).is_none());
    }

    #[test]
    fn no_codecs_is_allowed() {
        let t = parse_type("video/mp4").unwrap();
        assert!(t.codecs.is_empty());
    }
}
