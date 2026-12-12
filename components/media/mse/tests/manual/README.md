# Manual MSE pages

Pages that drive `MediaSource` the way streaming players (YouTube) do and print
`MSE ...` lines to the console. They need four media files next to them,
generated with GStreamer (our own test media):

```sh
gst-launch-1.0 -q videotestsrc num-buffers=300 pattern=ball ! video/x-raw,width=320,height=240,framerate=30/1 ! timeoverlay font-desc="Sans 24" ! x264enc key-int-max=30 bframes=2 ! h264parse ! mp4mux fragment-duration=1000 streamable=true ! filesink location=v.mp4
gst-launch-1.0 -q audiotestsrc num-buffers=470 wave=sine freq=440 ! audio/x-raw,rate=48000,channels=2 ! audioconvert ! avenc_aac ! aacparse ! mp4mux fragment-duration=1000 streamable=true ! filesink location=a.mp4
gst-launch-1.0 -q videotestsrc num-buffers=300 pattern=smpte ! video/x-raw,width=320,height=240,framerate=30/1 ! timeoverlay font-desc="Sans 24" ! vp9enc deadline=1 keyframe-max-dist=30 ! webmmux streamable=true ! filesink location=v.webm
gst-launch-1.0 -q audiotestsrc num-buffers=470 wave=sine freq=660 ! audio/x-raw,rate=48000,channels=2 ! audioconvert ! opusenc ! webmmux streamable=true ! filesink location=a.webm
```

Serve the folder (`python3 -m http.server 8765`) and run, for example:

```sh
xvfb-run -a ./target/debug/servoshell -z --pref dom_media_source_enabled=true \
  "http://localhost:8765/playback.html?fmt=webm&stream=1" 2>&1 | grep '^MSE'
xvfb-run -a ./target/debug/servoshell -z --pref dom_media_source_enabled=true \
  "http://localhost:8765/conformance.html?fmt=mp4" 2>&1 | grep -E '^MSE (FAIL|DONE)'
```

`playback.html` parameters: `fmt=mp4|webm`, `stream=1` (append in chunks while
playing, then `remove(0, 3)` and seek), `seek=<s>`, `norm=1`, `noseek=1`.
`conformance.html` parameters: `fmt=mp4|webm`, `only=<test,...>`.
