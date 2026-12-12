# Media Source Extensions in FerroServo

Goal: `MediaSource` / `SourceBuffer` good enough for YouTube (site and
embedded player) on the GStreamer backend, behind the pref
`dom_media_source_enabled` (off by default upstream-style; FerroSurf turns it on).

## Data flow

```
page JS ──appendBuffer(bytes)──► script: SourceBuffer (DOM)
                                   │ player.mse_append(id, bytes)   (sync, same process)
                                   ▼
             servo-media-gstreamer: GStreamerPlayer (StreamType::MediaSource)
                                   │ owns Arc<Mutex<MediaSourceEngine>>
                                   ▼
             servo-media-mse: MediaSourceEngine
                 parser (mp4.rs / webm.rs) → CodedFrame → coded frame processing
                 → TrackBuffer per track (decode order, timestampOffset applied)
                                   ▲ read by feeder threads
             servo-media-gstreamer: `servomsesrc` element (uri `servomse://`)
                 one appsrc per track (format=time, caps from codec_private),
                 exposed as ghost pads → playbin3 decodes and renders as usual.
                 Seek: appsrc seek-data(t) → feeder restarts at
                 TrackBuffer::seek_index(t). New data: feeders wait on a
                 Condvar notified after each append/remove/set_ended.
                 End of stream: engine.ended() and feeder reached the end →
                 appsrc.end_of_stream().
```

## Crates and ownership

- `components/media/mse` (`servo-media-mse`): pure Rust, no GStreamer, no
  DOM. `lib.rs` types, `mime.rs`, `mp4.rs` (fMP4 parser), `webm.rs` (WebM
  parser), `engine.rs` (MediaSourceEngine). The public signatures in `lib.rs`
  and `engine.rs` are a contract: do not change them without agreement.
- `components/media/player/lib.rs`: `StreamType::MediaSource`, `Mse*` types and
  `Player::mse_*` methods (default impls return `MseError::Unsupported`).
- `components/media/backends/gstreamer`: `mse_source.rs` (the element) and
  the `mse_*` impl in `player.rs`.
- `components/script`: `MediaSource`, `SourceBuffer`, `SourceBufferList`
  webidl + DOM, `URL.createObjectURL(MediaSource)`, HTMLMediaElement attach.

## Codec configuration → GStreamer caps

| Codec | caps |
|---|---|
| H264 | `video/x-h264, stream-format=avc, alignment=au, codec_data=<avcC>` |
| H265 | `video/x-h265, stream-format=hvc1, alignment=au, codec_data=<hvcC>` |
| VP8 | `video/x-vp8` |
| VP9 | `video/x-vp9` (+ width/height) |
| AV1 | `video/x-av1, stream-format=obu-stream, alignment=tu` (+ codec_data=av1C for MP4) |
| AAC | `audio/mpeg, mpegversion=4, stream-format=raw, codec_data=<ASC>` |
| Opus | `audio/x-opus, channel-mapping-family=…` built from OpusHead (gst_codec_utils_opus_create_caps_from_header) |
| Vorbis | `audio/x-vorbis, streamheader=<3 headers>` |
| FLAC/MP3 | `audio/x-flac` / `audio/mpeg, mpegversion=1, layer=3` |

Width/height/rate/channels go on the caps when known.

## Testing

- `cargo test -p servo-media-mse` (parsers + engine, fixtures in `tests/fixtures`).
- `cargo test -p servo-media-gstreamer --test mse_playback` (playbin3 end to end, incl. progressive appends and seeks).
- Manual pages in `tests/manual` for servoshell.
- AV1 is parsed but rejected by `mime::codec_allowed_in` until its playback path is tested.
