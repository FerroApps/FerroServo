/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! <https://w3c.github.io/media-source/#sourcebuffer>
//!
//! The backend parses appended bytes synchronously (`Player::mse_append` runs coded frame
//! eviction, the segment parser loop and coded frame processing in one call). `appendBuffer()`
//! therefore calls it before returning, which lets it throw `QuotaExceededError` synchronously
//! as the prepare append algorithm requires, while the observable parts of the buffer append
//! algorithm (initialization segment received, duration changes, `update`/`updateend` or the
//! append error algorithm) still run in a queued task, after `updatestart`.

use std::cell::Cell;
use std::sync::{Arc, Mutex};

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::buffer_source::get_buffer_source_copy;
use script_bindings::reflector::reflect_dom_object;
use servo_media::player::{MseAppendResult, MseError, MseInitSegment, MseSourceBufferId, Player};

use crate::dom::bindings::codegen::Bindings::MediaSourceBinding::{EndOfStreamError, ReadyState};
use crate::dom::bindings::codegen::Bindings::SourceBufferBinding::{
    AppendMode, SourceBufferMethods,
};
use crate::dom::bindings::codegen::UnionTypes::ArrayBufferViewOrArrayBuffer;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::eventtarget::EventTarget;
use crate::dom::mediasource::{MediaSource, is_type_supported, queue_media_source_event};
use crate::dom::timeranges::{TimeRanges, TimeRangesContainer};
use crate::dom::window::Window;

/// <https://w3c.github.io/media-source/#sourcebuffer>
#[dom_struct]
pub(crate) struct SourceBuffer {
    eventtarget: EventTarget,
    /// The parent media source, or `None` once this object has been removed from the
    /// `sourceBuffers` attribute of the parent media source.
    media_source: MutNullableDom<MediaSource>,
    /// The backend's identifier for this source buffer.
    id: MseSourceBufferId,
    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-mode>
    mode: Cell<AppendMode>,
    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-updating>
    updating: Cell<bool>,
    /// Whether the pending operation is the range removal algorithm (as opposed to the
    /// buffer append algorithm).
    range_removal_running: Cell<bool>,
    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-timestampoffset>
    timestamp_offset: Cell<f64>,
    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowstart>
    append_window_start: Cell<f64>,
    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowend>
    append_window_end: Cell<f64>,
    /// <https://w3c.github.io/media-source/#dfn-first-initialization-segment-received-flag>
    first_init_segment_received: Cell<bool>,
    /// Highest presentation end time of the coded frames in this source buffer (NaN if none),
    /// as reported by the backend.
    highest_end_time: Cell<f64>,
    /// Incremented whenever the pending operation is aborted, so that its queued completion
    /// task does nothing.
    operation_generation: Cell<u32>,
}

impl SourceBuffer {
    fn new_inherited(media_source: &MediaSource, id: MseSourceBufferId) -> SourceBuffer {
        SourceBuffer {
            eventtarget: EventTarget::new_inherited(),
            media_source: MutNullableDom::new(Some(media_source)),
            id,
            mode: Cell::new(AppendMode::Segments),
            updating: Cell::new(false),
            range_removal_running: Cell::new(false),
            timestamp_offset: Cell::new(0.),
            append_window_start: Cell::new(0.),
            append_window_end: Cell::new(f64::INFINITY),
            first_init_segment_received: Cell::new(false),
            highest_end_time: Cell::new(f64::NAN),
            operation_generation: Cell::new(0),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        media_source: &MediaSource,
        id: MseSourceBufferId,
    ) -> DomRoot<SourceBuffer> {
        reflect_dom_object(
            cx,
            Box::new(SourceBuffer::new_inherited(media_source, id)),
            window,
        )
    }

    pub(crate) fn id(&self) -> MseSourceBufferId {
        self.id
    }

    pub(crate) fn updating(&self) -> bool {
        self.updating.get()
    }

    pub(crate) fn highest_end_time(&self) -> Option<f64> {
        let end = self.highest_end_time.get();
        (!end.is_nan()).then_some(end)
    }

    /// Marks this object as removed from the `sourceBuffers` of its parent media source.
    pub(crate) fn set_removed(&self) {
        self.media_source.set(None);
    }

    /// Aborts the buffer append or range removal algorithm, if running. With `fire_events`,
    /// sets updating to false and queues `abort` and `updateend`, as `removeSourceBuffer()`
    /// and `abort()` do.
    pub(crate) fn abort_pending_operation(&self, fire_events: bool) {
        if !self.updating.get() {
            return;
        }
        self.operation_generation
            .set(self.operation_generation.get().wrapping_add(1));
        self.updating.set(false);
        self.range_removal_running.set(false);
        if fire_events {
            queue_media_source_event(self.upcast(), "abort");
            queue_media_source_event(self.upcast(), "updateend");
        }
    }

    /// The parent media source and its player, or an `InvalidStateError` if this object has
    /// been removed from the `sourceBuffers` attribute of the parent media source.
    fn parent(&self) -> Fallible<(DomRoot<MediaSource>, Arc<Mutex<dyn Player>>)> {
        let media_source = self.media_source.get().ok_or(Error::InvalidState(None))?;
        let player = media_source.player().ok_or(Error::InvalidState(None))?;
        Ok((media_source, player))
    }

    /// Runs the common first steps of the attribute setters: removed or updating objects
    /// throw an `InvalidStateError`.
    fn check_not_removed_or_updating(
        &self,
    ) -> Fallible<(DomRoot<MediaSource>, Arc<Mutex<dyn Player>>)> {
        let parent = self.parent()?;
        if self.updating.get() {
            return Err(Error::InvalidState(None));
        }
        Ok(parent)
    }

    fn sync_append_window(&self, player: &Arc<Mutex<dyn Player>>) {
        if let Err(error) = player.lock().unwrap().mse_set_append_window(
            self.id,
            self.append_window_start.get(),
            self.append_window_end.get(),
        ) {
            warn!("Could not set the append window: {error:?}");
        }
    }

    /// <https://w3c.github.io/media-source/#sourcebuffer-prepare-append>
    fn prepare_append(&self) -> Fallible<(DomRoot<MediaSource>, Arc<Mutex<dyn Player>>)> {
        // Step 1. If the SourceBuffer has been removed from the sourceBuffers attribute of the
        // parent media source then throw an InvalidStateError exception and abort these steps.
        // Step 2. If the updating attribute equals true, then throw an InvalidStateError
        // exception and abort these steps.
        let (media_source, player) = self.check_not_removed_or_updating()?;

        // Step 3. Let recent element error be determined as follows: if the MediaSource was
        // constructed in a Window, let it be true if the HTMLMediaElement's error attribute is
        // not null.
        // Step 4. If recent element error is true, then throw an InvalidStateError exception
        // and abort these steps.
        if media_source
            .media_element()
            .is_some_and(|element| element.in_error_state())
        {
            return Err(Error::InvalidState(None));
        }

        // Step 5. If the readyState attribute of the parent media source is in the "ended"
        // state then set it to "open" and queue a task to fire sourceopen.
        media_source.open_if_ended();

        // Step 6. Run the coded frame eviction algorithm.
        // Step 7. If the [[buffer full flag]] equals true, then throw a QuotaExceededError
        // exception and abort these steps.
        // Note: both are done by the backend in `mse_append`, see `AppendBuffer`.
        Ok((media_source, player))
    }

    /// <https://w3c.github.io/media-source/#sourcebuffer-buffer-append>
    fn buffer_append(
        &self,
        cx: &mut JSContext,
        generation: u32,
        result: Result<MseAppendResult, MseError>,
    ) {
        if generation != self.operation_generation.get() {
            return;
        }
        let Some(media_source) = self.media_source.get() else {
            return;
        };

        // Step 1. Run the segment parser loop algorithm.
        // Step 2. If the segment parser loop algorithm in the previous step was aborted, then
        // abort this algorithm.
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                warn!("Could not append to a source buffer: {error:?}");
                self.append_error(cx, &media_source);
                return;
            },
        };

        // https://w3c.github.io/media-source/#sourcebuffer-init-segment-received
        for init_segment in &result.init_segments {
            self.init_segment_received(&media_source, init_segment);
        }

        // The backend keeps timestampOffset up to date while processing coded frames
        // (e.g. in "sequence" mode).
        self.timestamp_offset.set(result.timestamp_offset);

        // https://w3c.github.io/media-source/#sourcebuffer-coded-frame-processing
        // Step 5. If the media segment contains data beyond the current duration, then run the
        // duration change algorithm with new duration set to the maximum of the current
        // duration and the [[group end timestamp]].
        if let Some(end) = result.highest_end_time {
            let highest = self.highest_end_time.get();
            if highest.is_nan() || end > highest {
                self.highest_end_time.set(end);
            }
            if end > media_source.duration() {
                media_source.duration_change(end);
            }
        }

        // Step 3. Set the updating attribute to false.
        self.updating.set(false);

        // Step 4. Queue a task to fire an event named update at this SourceBuffer object.
        queue_media_source_event(self.upcast(), "update");

        // Step 5. Queue a task to fire an event named updateend at this SourceBuffer object.
        queue_media_source_event(self.upcast(), "updateend");
    }

    /// <https://w3c.github.io/media-source/#sourcebuffer-init-segment-received>
    fn init_segment_received(&self, media_source: &MediaSource, init_segment: &MseInitSegment) {
        // Step 1. Update the duration attribute if it currently equals NaN: if the
        // initialization segment contains a duration, run the duration change algorithm with
        // new duration set to the duration in the initialization segment. Otherwise, run the
        // duration change algorithm with new duration set to positive Infinity.
        // Note: fragmented MP4 files usually announce a zero duration, which means unknown.
        if media_source.duration().is_nan() {
            let duration = init_segment
                .duration
                .filter(|duration| duration.is_finite() && *duration > 0.)
                .unwrap_or(f64::INFINITY);
            media_source.duration_change(duration);
        }

        // Steps 2-4. Track count, codec and track ID checks are done by the backend, which
        // reports a parse error (and so the append error algorithm) on mismatch.

        // Step 5. If the [[first initialization segment received flag]] is false, then:
        if !self.first_init_segment_received.get() {
            // Audio and video tracks are not exposed, but every track of the first
            // initialization segment is enabled or selected; such a source buffer is active.
            // > If the active track flag equals true, then add this SourceBuffer to
            // > activeSourceBuffers and queue a task to fire an event named addsourcebuffer at
            // > activeSourceBuffers.
            let active_source_buffers = media_source.active_source_buffers();
            if !init_segment.tracks.is_empty() && !active_source_buffers.contains(self) {
                active_source_buffers.add(self);
            }

            // Set [[first initialization segment received flag]] to true.
            self.first_init_segment_received.set(true);
        }

        // Steps 6-7. The media element's readyState follows the player, which reports
        // metadata once it has seen the initialization segments.
    }

    /// <https://w3c.github.io/media-source/#sourcebuffer-append-error>
    fn append_error(&self, cx: &mut JSContext, media_source: &MediaSource) {
        // Step 1. Run the reset parser state algorithm.
        if let Some(player) = media_source.player() &&
            let Err(error) = player.lock().unwrap().mse_abort(self.id)
        {
            warn!("Could not reset the parser state: {error:?}");
        }

        // Step 2. Set the updating attribute to false.
        self.updating.set(false);

        // Step 3. Queue a task to fire an event named error at this SourceBuffer object.
        queue_media_source_event(self.upcast(), "error");

        // Step 4. Queue a task to fire an event named updateend at this SourceBuffer object.
        queue_media_source_event(self.upcast(), "updateend");

        // Step 5. Run the end of stream algorithm with the error parameter set to "decode".
        media_source.end_of_stream_algorithm(cx, Some(EndOfStreamError::Decode));
    }

    /// <https://w3c.github.io/media-source/#sourcebuffer-range-removal>, steps 4.1 onwards.
    fn range_removal_done(&self, generation: u32, buffered: Option<Vec<std::ops::Range<f64>>>) {
        if generation != self.operation_generation.get() {
            return;
        }

        // Keep the highest end time in step with the removal of the end of the buffer.
        if let Some(buffered) = buffered {
            let end = buffered.iter().map(|range| range.end).reduce(f64::max);
            let highest = self.highest_end_time.get();
            match end {
                Some(end) if highest.is_nan() || end < highest => self.highest_end_time.set(end),
                None => self.highest_end_time.set(f64::NAN),
                _ => {},
            }
        }

        // Step 4.2. Set the updating attribute to false.
        self.updating.set(false);
        self.range_removal_running.set(false);

        // Step 4.3. Queue a task to fire an event named update at this SourceBuffer object.
        queue_media_source_event(self.upcast(), "update");

        // Step 4.4. Queue a task to fire an event named updateend at this SourceBuffer object.
        queue_media_source_event(self.upcast(), "updateend");
    }
}

impl SourceBufferMethods<crate::DomTypeHolder> for SourceBuffer {
    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-mode>
    fn Mode(&self) -> AppendMode {
        self.mode.get()
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-mode>
    fn SetMode(&self, value: AppendMode) -> ErrorResult {
        // Step 1. If this object has been removed from the sourceBuffers attribute of the
        // parent media source, then throw an InvalidStateError exception and abort these steps.
        // Step 2. If the updating attribute equals true, then throw an InvalidStateError
        // exception and abort these steps.
        let (media_source, player) = self.check_not_removed_or_updating()?;

        // Step 3. If this's [[generate timestamps flag]] equals true and new mode equals
        // "segments", then throw a TypeError exception and abort these steps.
        // Note: the flag is false for every supported byte stream format.

        // Step 4. If the readyState attribute of the parent media source is in the "ended"
        // state then set it to "open" and queue a task to fire sourceopen.
        media_source.open_if_ended();

        // Step 5. If the [[append state]] equals PARSING_MEDIA_SEGMENT, then throw an
        // InvalidStateError and abort these steps.
        // Note: the backend parses whole appends synchronously.

        // Step 6. If the new mode equals "sequence", then set the [[group start timestamp]] to
        // the [[group end timestamp]].
        // Note: done by the backend.
        if let Err(error) = player
            .lock()
            .unwrap()
            .mse_set_sequence_mode(self.id, value == AppendMode::Sequence)
        {
            warn!("Could not set the append mode: {error:?}");
        }

        // Step 7. Update the attribute to new mode.
        self.mode.set(value);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-updating>
    fn Updating(&self) -> bool {
        self.updating.get()
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-buffered>
    fn GetBuffered(&self, cx: &mut JSContext) -> Fallible<DomRoot<TimeRanges>> {
        // Step 1. If this object has been removed from the sourceBuffers attribute of the
        // parent media source then throw an InvalidStateError exception and abort these steps.
        let (_, player) = self.parent()?;

        // Steps 2-6. The intersection of the track buffer ranges, computed by the backend.
        let mut buffered = TimeRangesContainer::default();
        match player.lock().unwrap().mse_buffered(self.id) {
            Ok(ranges) => {
                for range in ranges {
                    let _ = buffered.add(range.start, range.end);
                }
            },
            Err(error) => warn!("Could not get the buffered ranges: {error:?}"),
        }
        Ok(TimeRanges::new(cx, self.global().as_window(), buffered))
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-timestampoffset>
    fn TimestampOffset(&self) -> Finite<f64> {
        Finite::wrap(self.timestamp_offset.get())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-timestampoffset>
    fn SetTimestampOffset(&self, value: Finite<f64>) -> ErrorResult {
        // Step 1. Let new timestamp offset equal the new value being assigned to this attribute.
        // Step 2. If this object has been removed from the sourceBuffers attribute of the parent
        // media source, then throw an InvalidStateError exception and abort these steps.
        // Step 3. If the updating attribute equals true, then throw an InvalidStateError
        // exception and abort these steps.
        let (media_source, player) = self.check_not_removed_or_updating()?;

        // Step 4. If the readyState attribute of the parent media source is in the "ended"
        // state then set it to "open" and queue a task to fire sourceopen.
        media_source.open_if_ended();

        // Step 5. If the [[append state]] equals PARSING_MEDIA_SEGMENT, then throw an
        // InvalidStateError and abort these steps.
        // Note: the backend parses whole appends synchronously.

        // Step 6. If the mode attribute equals "sequence", then set the [[group start
        // timestamp]] to new timestamp offset.
        // Note: done by the backend.
        if let Err(error) = player
            .lock()
            .unwrap()
            .mse_set_timestamp_offset(self.id, *value)
        {
            warn!("Could not set the timestamp offset: {error:?}");
        }

        // Step 7. Update the attribute to new timestamp offset.
        self.timestamp_offset.set(*value);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowstart>
    fn AppendWindowStart(&self) -> Finite<f64> {
        Finite::wrap(self.append_window_start.get())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowstart>
    fn SetAppendWindowStart(&self, value: Finite<f64>) -> ErrorResult {
        // Step 1. If this object has been removed from the sourceBuffers attribute of the parent
        // media source, then throw an InvalidStateError exception and abort these steps.
        // Step 2. If the updating attribute equals true, then throw an InvalidStateError
        // exception and abort these steps.
        let (_, player) = self.check_not_removed_or_updating()?;

        // Step 3. If the new value is less than 0 or greater than or equal to appendWindowEnd
        // then throw a TypeError exception and abort these steps.
        if *value < 0. || *value >= self.append_window_end.get() {
            return Err(Error::Type(c"Invalid appendWindowStart".to_owned()));
        }

        // Step 4. Update the attribute to the new value.
        self.append_window_start.set(*value);
        self.sync_append_window(&player);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowend>
    fn AppendWindowEnd(&self) -> f64 {
        self.append_window_end.get()
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowend>
    fn SetAppendWindowEnd(&self, value: f64) -> ErrorResult {
        // Step 1. If this object has been removed from the sourceBuffers attribute of the parent
        // media source, then throw an InvalidStateError exception and abort these steps.
        // Step 2. If the updating attribute equals true, then throw an InvalidStateError
        // exception and abort these steps.
        let (_, player) = self.check_not_removed_or_updating()?;

        // Step 3. If the new value equals NaN, then throw a TypeError and abort these steps.
        // Step 4. If the new value is less than or equal to appendWindowStart then throw a
        // TypeError exception and abort these steps.
        if value.is_nan() || value <= self.append_window_start.get() {
            return Err(Error::Type(c"Invalid appendWindowEnd".to_owned()));
        }

        // Step 5. Update the attribute to the new value.
        self.append_window_end.set(value);
        self.sync_append_window(&player);
        Ok(())
    }

    // https://w3c.github.io/media-source/#dom-sourcebuffer-onupdatestart
    event_handler!(updatestart, GetOnupdatestart, SetOnupdatestart);

    // https://w3c.github.io/media-source/#dom-sourcebuffer-onupdate
    event_handler!(update, GetOnupdate, SetOnupdate);

    // https://w3c.github.io/media-source/#dom-sourcebuffer-onupdateend
    event_handler!(updateend, GetOnupdateend, SetOnupdateend);

    // https://w3c.github.io/media-source/#dom-sourcebuffer-onerror
    event_handler!(error, GetOnerror, SetOnerror);

    // https://w3c.github.io/media-source/#dom-sourcebuffer-onabort
    event_handler!(abort, GetOnabort, SetOnabort);

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendbuffer>
    fn AppendBuffer(&self, data: ArrayBufferViewOrArrayBuffer) -> ErrorResult {
        // Step 1. Run the prepare append algorithm.
        let (_, player) = self.prepare_append()?;

        // Step 2. Add data to the end of the [[input buffer]].
        let bytes = get_buffer_source_copy((&data).into());

        // The backend runs coded frame eviction (prepare append step 6), the segment parser
        // loop and coded frame processing synchronously; a full buffer is reported before any
        // state changes, so the QuotaExceededError of prepare append step 7 is thrown here.
        let result = player.lock().unwrap().mse_append(self.id, bytes);
        if result == Err(MseError::QuotaExceeded) {
            return Err(Error::QuotaExceeded {
                quota: None,
                requested: None,
            });
        }

        // Step 3. Set the updating attribute to true.
        self.updating.set(true);

        // Step 4. Queue a task to fire an event named updatestart at this SourceBuffer object.
        queue_media_source_event(self.upcast(), "updatestart");

        // Step 5. Asynchronously run the buffer append algorithm.
        let this = Trusted::new(self);
        let generation = self.operation_generation.get();
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(source_buffer_append: move |cx| {
                this.root().buffer_append(cx, generation, result);
            }));
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-abort>
    fn Abort(&self) -> ErrorResult {
        // Step 1. If this object has been removed from the sourceBuffers attribute of the
        // parent media source then throw an InvalidStateError exception and abort these steps.
        let (media_source, player) = self.parent()?;

        // Step 2. If the readyState attribute of the parent media source is not in the "open"
        // state then throw an InvalidStateError exception and abort these steps.
        if media_source.ready_state() != ReadyState::Open {
            return Err(Error::InvalidState(None));
        }

        // Step 3. If the range removal algorithm is running, then throw an InvalidStateError
        // exception and abort these steps.
        if self.range_removal_running.get() {
            return Err(Error::InvalidState(None));
        }

        // Step 4. If the updating attribute equals true, then abort the buffer append
        // algorithm if it is running, set the updating attribute to false, queue a task to fire
        // an event named abort at this SourceBuffer object and queue a task to fire an event
        // named updateend at this SourceBuffer object.
        self.abort_pending_operation(true);

        // Step 5. Run the reset parser state algorithm.
        if let Err(error) = player.lock().unwrap().mse_abort(self.id) {
            warn!("Could not reset the parser state: {error:?}");
        }

        // Step 6. Set appendWindowStart to the presentation start time.
        self.append_window_start.set(0.);

        // Step 7. Set appendWindowEnd to positive Infinity.
        self.append_window_end.set(f64::INFINITY);
        self.sync_append_window(&player);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-changetype>
    fn ChangeType(&self, type_: DOMString) -> ErrorResult {
        let type_ = type_.str().to_string();

        // Step 1. If type is an empty string then throw a TypeError exception and abort these
        // steps.
        if type_.is_empty() {
            return Err(Error::Type(c"The type must not be empty".to_owned()));
        }

        // Step 2. If this object has been removed from the sourceBuffers attribute of the
        // parent media source, then throw an InvalidStateError exception and abort these steps.
        // Step 3. If the updating attribute equals true, then throw an InvalidStateError
        // exception and abort these steps.
        let (media_source, player) = self.check_not_removed_or_updating()?;

        // Step 4. If type contains a MIME type that is not supported or contains a MIME type
        // that is not supported with the types specified (currently or previously) of
        // SourceBuffer objects in the sourceBuffers attribute of the parent media source, then
        // throw a NotSupportedError exception and abort these steps.
        if !is_type_supported(&type_) {
            return Err(Error::NotSupported(None));
        }

        // Step 5. If the readyState attribute of the parent media source is in the "ended"
        // state then set it to "open" and queue a task to fire sourceopen.
        media_source.open_if_ended();

        // Step 6. Run the reset parser state algorithm.
        // Step 7. Update the [[generate timestamps flag]] (false for every supported format).
        // Step 8. Set the mode (unchanged, as the flag is false).
        // Step 9. Set [[pending initialization segment for changeType flag]] to true.
        // Note: the backend resets its parser for the new byte stream format.
        match player.lock().unwrap().mse_change_type(self.id, &type_) {
            Ok(()) => Ok(()),
            Err(MseError::TypeNotSupported) => Err(Error::NotSupported(None)),
            Err(error) => {
                warn!("Could not change the source buffer type: {error:?}");
                Err(Error::NotSupported(None))
            },
        }
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-remove>
    fn Remove(&self, start: Finite<f64>, end: f64) -> ErrorResult {
        // Step 1. If this object has been removed from the sourceBuffers attribute of the
        // parent media source then throw an InvalidStateError exception and abort these steps.
        // Step 2. If the updating attribute equals true, then throw an InvalidStateError
        // exception and abort these steps.
        let (media_source, player) = self.check_not_removed_or_updating()?;

        // Step 3. If duration equals NaN, then throw a TypeError exception and abort these
        // steps.
        let duration = media_source.duration();
        if duration.is_nan() {
            return Err(Error::Type(c"The duration is not set".to_owned()));
        }

        // Step 4. If start is negative or greater than duration, then throw a TypeError
        // exception and abort these steps.
        if *start < 0. || *start > duration {
            return Err(Error::Type(c"Invalid start".to_owned()));
        }

        // Step 5. If end is less than or equal to start or end equals NaN, then throw a
        // TypeError exception and abort these steps.
        if end.is_nan() || end <= *start {
            return Err(Error::Type(c"Invalid end".to_owned()));
        }

        // Step 6. If the readyState attribute of the parent media source is in the "ended"
        // state then set it to "open" and queue a task to fire sourceopen.
        media_source.open_if_ended();

        // Step 7. Run the range removal algorithm with start and end as the start and end of
        // the removal range.
        // https://w3c.github.io/media-source/#sourcebuffer-range-removal
        // Step 1-2. Let start and end be the starting and end presentation timestamps for the
        // removal range.
        // Step 3. Set the updating attribute to true.
        self.updating.set(true);
        self.range_removal_running.set(true);

        // Step 4. Queue a task to fire an event named updatestart at this SourceBuffer object.
        queue_media_source_event(self.upcast(), "updatestart");

        // Step 5. Return control to the caller and run the rest of the steps asynchronously.
        // Step 5.1. Run the coded frame removal algorithm with start and end as the start and
        // end of the removal range.
        // Note: the backend removes the coded frames synchronously.
        let buffered = match player.lock().unwrap().mse_remove(self.id, *start, end) {
            Ok(buffered) => Some(buffered),
            Err(error) => {
                warn!("Could not remove coded frames: {error:?}");
                None
            },
        };
        let this = Trusted::new(self);
        let generation = self.operation_generation.get();
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(source_buffer_range_removal: move |_cx| {
                this.root().range_removal_done(generation, buffered);
            }));
        Ok(())
    }
}
