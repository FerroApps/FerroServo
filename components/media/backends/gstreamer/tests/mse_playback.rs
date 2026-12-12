/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Drives `servomsesrc` through playbin3 without the DOM: fragmented MP4 and
//! WebM fixtures are appended to a `MediaSourceEngine`, decoded by real
//! decoders into fakesinks, played to EOS and seeked.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gstreamer::prelude::*;
use servo_media_gstreamer::mse_source::{MseShared, ServoMseSrc, register_servo_mse_src};

const TIMEOUT: Duration = Duration::from_secs(30);

fn fixture(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../mse/tests/fixtures")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn have_elements(names: &[&str]) -> bool {
    let _ = gstreamer::init();
    let missing: Vec<_> = names
        .iter()
        .filter(|name| gstreamer::ElementFactory::find(name).is_none())
        .collect();
    if !missing.is_empty() {
        eprintln!("skipping: missing GStreamer elements {missing:?}");
    }
    missing.is_empty()
}

/// Buffer timestamps (ns) that reached a sink.
type Seen = Arc<Mutex<Vec<u64>>>;

fn counting_sink(seen: &Seen, sync: bool) -> gstreamer::Element {
    let sink = gstreamer::ElementFactory::make("fakesink")
        .property("sync", sync)
        .property("signal-handoffs", true)
        .build()
        .expect("fakesink");
    let seen = seen.clone();
    sink.connect("handoff", false, move |args| {
        if let Ok(buffer) = args[1].get::<gstreamer::Buffer>()
            && let Some(pts) = buffer.pts()
        {
            seen.lock().unwrap().push(pts.nseconds());
        }
        None
    });
    sink
}

struct Harness {
    shared: Arc<MseShared>,
    playbin: gstreamer::Element,
    video: Seen,
    audio: Seen,
}

impl Harness {
    fn new() -> Self {
        Self::with_sync(false)
    }

    /// `sync`: sinks follow the pipeline clock, as in real playback.
    fn with_sync(sync: bool) -> Self {
        gstreamer::init().expect("gstreamer init");
        register_servo_mse_src().expect("register servomsesrc");
        let shared = Arc::new(MseShared::new());
        let (video, audio) = (Seen::default(), Seen::default());
        let playbin = gstreamer::ElementFactory::make("playbin3")
            .property("uri", "servomse://")
            .property("video-sink", counting_sink(&video, sync))
            .property("audio-sink", counting_sink(&audio, sync))
            .build()
            .expect("playbin3");
        let shared_ = shared.clone();
        playbin.connect("source-setup", false, move |args| {
            let source = args[1].get::<gstreamer::Element>().expect("source");
            source
                .downcast::<ServoMseSrc>()
                .expect("servomsesrc")
                .set_shared(shared_.clone());
            None
        });
        Harness {
            shared,
            playbin,
            video,
            audio,
        }
    }

    fn add(&self, type_: &str) -> u32 {
        self.shared
            .update(|engine| engine.add_source_buffer(type_))
            .expect("add_source_buffer")
    }

    fn append(&self, id: u32, data: &[u8]) {
        self.shared
            .update(|engine| engine.append(id, data))
            .expect("append");
    }

    fn set_ended(&self) {
        self.shared.update(|engine| engine.set_ended(true));
    }

    /// Waits for `wanted` (or fails on error / timeout).
    fn wait_for(&self, wanted: gstreamer::MessageType) {
        let bus = self.playbin.bus().expect("bus");
        loop {
            let Some(message) = bus.timed_pop_filtered(
                gstreamer::ClockTime::from_seconds(TIMEOUT.as_secs()),
                &[wanted, gstreamer::MessageType::Error],
            ) else {
                panic!("timed out waiting for {wanted:?}");
            };
            match message.view() {
                gstreamer::MessageView::Error(error) => {
                    panic!("pipeline error: {} ({:?})", error.error(), error.debug())
                },
                _ if message.type_() == wanted => return,
                _ => {},
            }
        }
    }

    fn set_state(&self, state: gstreamer::State) {
        self.playbin.set_state(state).expect("set_state");
    }

    fn take(&self) -> (Vec<u64>, Vec<u64>) {
        (
            std::mem::take(&mut *self.video.lock().unwrap()),
            std::mem::take(&mut *self.audio.lock().unwrap()),
        )
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.playbin.set_state(gstreamer::State::Null);
    }
}

const SECOND: u64 = 1_000_000_000;

/// Plays to EOS, then seeks to `seek_to` and plays to EOS again.
fn play_and_seek(
    harness: &Harness,
    expect_video: bool,
    expect_audio: bool,
    end: u64,
    seek_to: u64,
) {
    harness.set_state(gstreamer::State::Playing);
    harness.wait_for(gstreamer::MessageType::Eos);
    let (video, audio) = harness.take();
    for (expected, seen, what) in [
        (expect_video, &video, "video"),
        (expect_audio, &audio, "audio"),
    ] {
        if !expected {
            continue;
        }
        assert!(!seen.is_empty(), "no {what} decoded");
        let first = seen.iter().copied().min().unwrap_or(u64::MAX);
        let last = seen.iter().copied().max().unwrap_or(0);
        assert!(first < SECOND / 5, "{what} starts late: {first}");
        assert!(
            last + SECOND / 5 >= end,
            "{what} stopped early: {last} < {end}"
        );
    }

    // Sinks that reached EOS pause without prerolling (no async-done).
    harness.set_state(gstreamer::State::Paused);
    let _ = harness
        .playbin
        .state(gstreamer::ClockTime::from_seconds(TIMEOUT.as_secs()));
    let _ = harness.take();
    harness
        .playbin
        .seek_simple(
            gstreamer::SeekFlags::FLUSH | gstreamer::SeekFlags::ACCURATE,
            gstreamer::ClockTime::from_nseconds(seek_to),
        )
        .expect("seek");
    harness.wait_for(gstreamer::MessageType::AsyncDone);
    harness.set_state(gstreamer::State::Playing);
    harness.wait_for(gstreamer::MessageType::Eos);
    let (video, audio) = harness.take();
    for (expected, seen, what) in [
        (expect_video, &video, "video"),
        (expect_audio, &audio, "audio"),
    ] {
        if !expected {
            continue;
        }
        assert!(!seen.is_empty(), "no {what} after seek");
        let first = seen.iter().copied().min().unwrap_or(0);
        let last = seen.iter().copied().max().unwrap_or(0);
        assert!(
            first + SECOND / 10 >= seek_to,
            "{what} after seek starts at {first}, before {seek_to}"
        );
        assert!(last + SECOND / 5 >= end, "{what} stopped early after seek");
    }
}

#[test]
fn mp4_h264_aac_incremental_appends_play_and_seek() {
    if !have_elements(&["playbin3", "avdec_h264", "avdec_aac", "h264parse"]) {
        return;
    }
    let harness = Harness::new();
    let video_id = harness.add(r#"video/mp4; codecs="avc1.42E01E""#);
    let audio_id = harness.add(r#"audio/mp4; codecs="mp4a.40.2""#);
    let video = fixture("h264.mp4");
    let audio = fixture("aac.mp4");

    // Start the pipeline before any data: pads must appear once both init
    // segments arrived, frames must flow as they are appended.
    harness.set_state(gstreamer::State::Paused);
    let (video_chunks, audio_chunks) = (video.chunks(997), audio.chunks(997));
    for chunk in video_chunks {
        harness.append(video_id, chunk);
    }
    for chunk in audio_chunks {
        std::thread::sleep(Duration::from_millis(2));
        harness.append(audio_id, chunk);
    }
    harness.set_ended();
    // 2 s of video, 100 * 1024 / 44100 = 2.32 s of audio.
    play_and_seek(&harness, true, true, 19 * SECOND / 10, SECOND);
}

#[test]
fn webm_vp9_opus_play_and_seek() {
    if !have_elements(&["playbin3", "vp9dec", "opusdec"]) {
        return;
    }
    let harness = Harness::new();
    let video_id = harness.add(r#"video/webm; codecs="vp9""#);
    let audio_id = harness.add(r#"audio/webm; codecs="opus""#);
    harness.append(video_id, &fixture("webm-vp9.webm"));
    harness.append(audio_id, &fixture("webm-opus.webm"));
    harness.set_ended();
    // 30 frames at 15 fps = 2 s of video, 50 * 20 ms = 1 s of audio.
    play_and_seek(&harness, true, false, 19 * SECOND / 10, SECOND);
}

#[test]
fn mp4_opus_plays_to_end() {
    if !have_elements(&["playbin3", "opusdec"]) {
        return;
    }
    let harness = Harness::new();
    let id = harness.add(r#"audio/mp4; codecs="opus""#);
    harness.append(id, &fixture("opus.mp4"));
    harness.set_ended();
    harness.set_state(gstreamer::State::Playing);
    harness.wait_for(gstreamer::MessageType::Eos);
    let (_, audio) = harness.take();
    assert!(!audio.is_empty(), "no opus decoded");
    // 100 frames of 20 ms.
    assert!(audio.iter().copied().max().unwrap_or(0) + SECOND / 5 >= 2 * SECOND);
}

/// Plays while data still arrives, as pages do: only the first chunk of
/// each source buffer is there when playback starts, the rest follows in
/// chunks while the clock runs. Sinks are clock-synced.
fn progressive(video_type: &str, video: &[u8], audio_type: &str, audio: &[u8], chunk: usize) {
    let harness = Harness::with_sync(true);
    let video_id = harness.add(video_type);
    let audio_id = harness.add(audio_type);
    harness.append(video_id, &video[..chunk.min(video.len())]);
    harness.append(audio_id, &audio[..chunk.min(audio.len())]);
    harness.set_state(gstreamer::State::Playing);

    let shared = harness.shared.clone();
    let (video, audio) = (video.to_vec(), audio.to_vec());
    let feeder = std::thread::spawn(move || {
        let (mut v, mut a) = (chunk, chunk);
        while v < video.len() || a < audio.len() {
            std::thread::sleep(Duration::from_millis(100));
            for (id, data, off) in [(video_id, &video, &mut v), (audio_id, &audio, &mut a)] {
                if *off < data.len() {
                    let end = (*off + chunk).min(data.len());
                    shared
                        .update(|engine| engine.append(id, &data[*off..end]))
                        .expect("append");
                    *off = end;
                }
            }
        }
        shared.update(|engine| engine.set_ended(true));
    });
    harness.wait_for(gstreamer::MessageType::Eos);
    let _ = feeder.join();
    let (video, audio) = harness.take();
    let last = |seen: &[u64]| seen.iter().copied().max().unwrap_or(0);
    assert!(last(&video) + SECOND / 5 >= 19 * SECOND / 10, "video stalled at {}", last(&video));
    assert!(last(&audio) + SECOND / 5 >= 9 * SECOND / 10, "audio stalled at {}", last(&audio));
}

#[test]
fn progressive_mp4_plays_while_appending() {
    if !have_elements(&["playbin3", "avdec_h264", "avdec_aac", "h264parse"]) {
        return;
    }
    progressive(
        r#"video/mp4; codecs="avc1.42E01E""#,
        &fixture("h264.mp4"),
        r#"audio/mp4; codecs="mp4a.40.2""#,
        &fixture("aac.mp4"),
        2048,
    );
}

#[test]
fn progressive_webm_plays_while_appending() {
    if !have_elements(&["playbin3", "vp9dec", "opusdec"]) {
        return;
    }
    progressive(
        r#"video/webm; codecs="vp9""#,
        &fixture("webm-vp9.webm"),
        r#"audio/webm; codecs="opus""#,
        &fixture("webm-opus.webm"),
        1024,
    );
}
