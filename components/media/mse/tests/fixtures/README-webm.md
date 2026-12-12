# WebM fixtures

Generated with GStreamer 1.x (our own synthetic test sources, no third-party media).

```
gst-launch-1.0 -q videotestsrc num-buffers=30 ! video/x-raw,width=64,height=48,framerate=15/1 ! vp9enc deadline=1 keyframe-max-dist=10 cpu-used=8 ! webmmux streamable=true ! filesink location=webm-vp9.webm
gst-launch-1.0 -q audiotestsrc num-buffers=50 samplesperbuffer=960 ! audio/x-raw,rate=48000,channels=2 ! opusenc ! webmmux streamable=true ! filesink location=webm-opus.webm
gst-launch-1.0 -q videotestsrc num-buffers=20 ! video/x-raw,width=64,height=48,framerate=10/1 ! vp8enc deadline=1 keyframe-max-dist=8 ! webmmux name=m ! filesink location=webm-vp8-vorbis.webm audiotestsrc num-buffers=20 samplesperbuffer=1024 ! audio/x-raw,rate=44100,channels=1 ! vorbisenc ! m.
```

- `webm-vp9.webm`: VP9 64x48, 30 frames at 15 fps, keyframe every 10.
- `webm-opus.webm`: Opus stereo 48 kHz, 50 frames of 20 ms.
- `webm-vp8-vorbis.webm`: VP8 64x48 (20 frames, 10 fps) + Vorbis mono 44.1 kHz (20 buffers), seekable (known sizes, Cues).
