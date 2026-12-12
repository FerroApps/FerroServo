/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::sync::{Arc, Mutex};

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_dom_object_with_proto;
use servo_media::player::{MseError, Player};
use servo_media::{ServoMedia, SupportsMediaType};
use servo_media_mse::mime;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::MediaSourceBinding::{
    EndOfStreamError, MediaSourceMethods, ReadyState,
};
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::eventtarget::EventTarget;
use crate::dom::html::htmlmediaelement::HTMLMediaElement;
use crate::dom::sourcebuffer::SourceBuffer;
use crate::dom::sourcebufferlist::SourceBufferList;
use crate::dom::timeranges::TimeRangesContainer;
use crate::dom::window::Window;

/// Queues a task on the media element task source to fire a simple event named `name`
/// at `target`, as the Media Source Extensions algorithms do.
pub(crate) fn queue_media_source_event(target: &EventTarget, name: &'static str) {
    let trusted = Trusted::new(target);
    target
        .global()
        .task_manager()
        .media_element_task_source()
        .queue(task!(media_source_fire_event: move |cx| {
            trusted.root().fire_event(cx, Atom::from(name));
        }));
}

/// <https://w3c.github.io/media-source/#mediasource>
#[dom_struct]
pub(crate) struct MediaSource {
    eventtarget: EventTarget,
    /// <https://w3c.github.io/media-source/#dom-mediasource-sourcebuffers>
    source_buffers: Dom<SourceBufferList>,
    /// <https://w3c.github.io/media-source/#dom-mediasource-activesourcebuffers>
    active_source_buffers: Dom<SourceBufferList>,
    /// <https://w3c.github.io/media-source/#dom-mediasource-readystate>
    ready_state: Cell<ReadyState>,
    /// <https://w3c.github.io/media-source/#dom-mediasource-duration>
    duration: Cell<f64>,
    /// <https://w3c.github.io/media-source/#dfn-live-seekable-range>
    live_seekable_range: DomRefCell<TimeRangesContainer>,
    /// The media element this object is attached to, if any.
    media_element: MutNullableDom<HTMLMediaElement>,
    /// The media element's player while attached. It was created with
    /// `StreamType::MediaSource`, so the `mse_*` methods are available on it.
    #[ignore_malloc_size_of = "servo_media"]
    #[no_trace]
    player: DomRefCell<Option<Arc<Mutex<dyn Player>>>>,
}

impl MediaSource {
    fn new_inherited(
        source_buffers: &SourceBufferList,
        active_source_buffers: &SourceBufferList,
    ) -> MediaSource {
        MediaSource {
            eventtarget: EventTarget::new_inherited(),
            source_buffers: Dom::from_ref(source_buffers),
            active_source_buffers: Dom::from_ref(active_source_buffers),
            ready_state: Cell::new(ReadyState::Closed),
            duration: Cell::new(f64::NAN),
            live_seekable_range: Default::default(),
            media_element: Default::default(),
            player: Default::default(),
        }
    }

    fn new_with_proto(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> DomRoot<MediaSource> {
        let source_buffers = SourceBufferList::new(cx, window);
        let active_source_buffers = SourceBufferList::new(cx, window);
        reflect_dom_object_with_proto(
            cx,
            Box::new(MediaSource::new_inherited(
                &source_buffers,
                &active_source_buffers,
            )),
            window,
            proto,
        )
    }

    pub(crate) fn ready_state(&self) -> ReadyState {
        self.ready_state.get()
    }

    pub(crate) fn duration(&self) -> f64 {
        self.duration.get()
    }

    pub(crate) fn player(&self) -> Option<Arc<Mutex<dyn Player>>> {
        self.player.borrow().clone()
    }

    pub(crate) fn media_element(&self) -> Option<DomRoot<HTMLMediaElement>> {
        self.media_element.get()
    }

    pub(crate) fn source_buffers(&self) -> DomRoot<SourceBufferList> {
        self.source_buffers.as_rooted()
    }

    pub(crate) fn active_source_buffers(&self) -> DomRoot<SourceBufferList> {
        self.active_source_buffers.as_rooted()
    }

    pub(crate) fn live_seekable_range(&self) -> TimeRangesContainer {
        self.live_seekable_range.borrow().clone()
    }

    /// <https://w3c.github.io/media-source/#mediasource-attach>
    ///
    /// Called by the media element's resource fetch algorithm once it has checked that
    /// `readyState` is "closed" and created a player with `StreamType::MediaSource`.
    pub(crate) fn attach(
        &self,
        media_element: &HTMLMediaElement,
        player: Option<Arc<Mutex<dyn Player>>>,
    ) {
        self.media_element.set(Some(media_element));
        *self.player.borrow_mut() = player;

        // Step 2. Set the readyState attribute to "open".
        self.ready_state.set(ReadyState::Open);

        // Step 3. Queue a task to fire an event named sourceopen at the MediaSource.
        queue_media_source_event(self.upcast(), "sourceopen");
    }

    /// <https://w3c.github.io/media-source/#mediasource-detach>
    pub(crate) fn detach(&self) {
        // Step 1. Set the readyState attribute to "closed".
        self.ready_state.set(ReadyState::Closed);

        // Step 2. Update duration to NaN.
        self.duration.set(f64::NAN);

        // Step 3. Remove all the SourceBuffer objects from activeSourceBuffers.
        // Step 4. Queue a task to fire an event named removesourcebuffer at
        // activeSourceBuffers.
        for buffer in self.active_source_buffers.buffers() {
            self.active_source_buffers.remove(&buffer);
        }

        // Step 5. Remove all the SourceBuffer objects from sourceBuffers.
        // Step 6. Queue a task to fire an event named removesourcebuffer at sourceBuffers.
        for buffer in self.source_buffers.buffers() {
            buffer.abort_pending_operation(false);
            buffer.set_removed();
            self.source_buffers.remove(&buffer);
        }

        // Step 7. Queue a task to fire an event named sourceclose at the MediaSource.
        queue_media_source_event(self.upcast(), "sourceclose");

        // The player belongs to the media element, which destroys it.
        *self.player.borrow_mut() = None;
        self.media_element.set(None);
    }

    /// Runs the steps shared by the prepare append algorithm, `remove()`, `changeType()`
    /// and the `mode` / `timestampOffset` setters:
    /// > If the readyState attribute of the parent media source is in the "ended" state
    /// > then run the following steps:
    pub(crate) fn open_if_ended(&self) {
        if self.ready_state.get() != ReadyState::Ended {
            return;
        }

        // Step 1. Set the readyState attribute of the parent media source to "open"
        self.ready_state.set(ReadyState::Open);
        if let Some(player) = self.player() &&
            let Err(error) = player.lock().unwrap().mse_set_ended(false)
        {
            warn!("Could not reopen the media source: {error:?}");
        }

        // Step 2. Queue a task to fire an event named sourceopen at the parent media source.
        queue_media_source_event(self.upcast(), "sourceopen");
    }

    fn any_source_buffer_updating(&self) -> bool {
        self.source_buffers
            .buffers()
            .iter()
            .any(|buffer| buffer.updating())
    }

    /// The largest track buffer ranges end time across all the track buffers across all
    /// SourceBuffer objects in sourceBuffers, if any data is buffered.
    fn highest_end_time(&self) -> Option<f64> {
        self.source_buffers
            .buffers()
            .iter()
            .filter_map(|buffer| buffer.highest_end_time())
            .reduce(f64::max)
    }

    /// <https://w3c.github.io/media-source/#duration-change-algorithm>
    pub(crate) fn duration_change(&self, new_duration: f64) {
        // Step 1. If the current value of duration is equal to new duration, then return.
        let current = self.duration.get();
        if current == new_duration || (current.is_nan() && new_duration.is_nan()) {
            return;
        }

        // Step 2. If new duration is less than the highest presentation timestamp of any
        // buffered coded frames for all SourceBuffer objects in sourceBuffers, then throw an
        // InvalidStateError exception and abort these steps.
        // Note: the backend does not report the highest presentation timestamp, so this
        // check is not done; step 4 still keeps the duration past all buffered data.

        // Step 3. Let highest end time be the largest track buffer ranges end time across
        // all the track buffers across all SourceBuffer objects in sourceBuffers.
        // Step 4. If new duration is less than highest end time, then update new duration
        // to equal highest end time.
        let new_duration = match self.highest_end_time() {
            Some(highest_end_time) if new_duration < highest_end_time => highest_end_time,
            _ => new_duration,
        };

        // Step 5. Update duration to new duration.
        self.duration.set(new_duration);
        if let Some(player) = self.player() &&
            let Err(error) = player.lock().unwrap().mse_set_duration(new_duration)
        {
            warn!("Could not set the media source duration: {error:?}");
        }

        // Step 6. Update the media element's duration to new duration and run the
        // HTMLMediaElement duration change algorithm.
        if let Some(media_element) = self.media_element.get() {
            media_element.media_source_duration_changed(new_duration);
        }
    }

    /// <https://w3c.github.io/media-source/#end-of-stream-algorithm>
    pub(crate) fn end_of_stream_algorithm(
        &self,
        cx: &mut JSContext,
        error: Option<EndOfStreamError>,
    ) {
        // Step 1. Change the readyState attribute value to "ended".
        self.ready_state.set(ReadyState::Ended);

        // Step 2. Queue a task to fire an event named sourceended at the MediaSource.
        queue_media_source_event(self.upcast(), "sourceended");

        // Step 3.
        match error {
            // => If error is not set
            None => {
                // Step 3.1. Run the duration change algorithm with new duration set to the
                // largest track buffer ranges end time across all the track buffers in
                // sourceBuffers.
                if let Some(highest_end_time) = self.highest_end_time() {
                    self.duration_change(highest_end_time);
                }

                // Step 3.2. Notify the media element that it now has all of the media data.
                if let Some(player) = self.player() &&
                    let Err(error) = player.lock().unwrap().mse_set_ended(true)
                {
                    warn!("Could not end the media source: {error:?}");
                }
            },
            // => If error is set to "network"
            // => If error is set to "decode"
            Some(error) => {
                if let Some(media_element) = self.media_element.get() {
                    media_element
                        .media_source_end_of_stream_error(cx, error == EndOfStreamError::Decode);
                }
            },
        }
    }
}

impl MediaSourceMethods<crate::DomTypeHolder> for MediaSource {
    /// <https://w3c.github.io/media-source/#dom-mediasource-constructor>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> DomRoot<MediaSource> {
        // Step 1. Set the readyState attribute to "closed".
        // Step 2. Set the duration to NaN.
        // Step 3. Create sourceBuffers and activeSourceBuffers as empty SourceBufferLists.
        MediaSource::new_with_proto(cx, window, proto)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-sourcebuffers>
    fn SourceBuffers(&self) -> DomRoot<SourceBufferList> {
        self.source_buffers()
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-activesourcebuffers>
    fn ActiveSourceBuffers(&self) -> DomRoot<SourceBufferList> {
        self.active_source_buffers()
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-readystate>
    fn ReadyState(&self) -> ReadyState {
        self.ready_state.get()
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-duration>
    fn Duration(&self) -> f64 {
        // If the readyState attribute is "closed" then it MUST return NaN.
        if self.ready_state.get() == ReadyState::Closed {
            return f64::NAN;
        }
        self.duration.get()
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-duration>
    fn SetDuration(&self, value: f64) -> ErrorResult {
        // Step 1. If the value being set is negative or NaN then throw a TypeError exception
        // and abort these steps.
        if value < 0. || value.is_nan() {
            return Err(Error::Type(
                c"The duration must be a non-negative number".to_owned(),
            ));
        }

        // Step 2. If the readyState attribute is not "open" then throw an InvalidStateError
        // exception and abort these steps.
        if self.ready_state.get() != ReadyState::Open {
            return Err(Error::InvalidState(None));
        }

        // Step 3. If the updating attribute equals true on any SourceBuffer in sourceBuffers,
        // then throw an InvalidStateError exception and abort these steps.
        if self.any_source_buffer_updating() {
            return Err(Error::InvalidState(None));
        }

        // Step 4. Run the duration change algorithm with new duration set to the value being
        // assigned to this attribute.
        self.duration_change(value);
        Ok(())
    }

    // https://w3c.github.io/media-source/#dom-mediasource-onsourceopen
    event_handler!(sourceopen, GetOnsourceopen, SetOnsourceopen);

    // https://w3c.github.io/media-source/#dom-mediasource-onsourceended
    event_handler!(sourceended, GetOnsourceended, SetOnsourceended);

    // https://w3c.github.io/media-source/#dom-mediasource-onsourceclose
    event_handler!(sourceclose, GetOnsourceclose, SetOnsourceclose);

    /// <https://w3c.github.io/media-source/#dom-mediasource-canconstructindedicatedworker>
    fn CanConstructInDedicatedWorker(_window: &Window) -> bool {
        // MediaSource is only exposed to Window.
        false
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-addsourcebuffer>
    fn AddSourceBuffer(
        &self,
        cx: &mut JSContext,
        type_: DOMString,
    ) -> Fallible<DomRoot<SourceBuffer>> {
        let type_ = type_.str().to_string();

        // Step 1. If type is an empty string then throw a TypeError exception and abort these
        // steps.
        if type_.is_empty() {
            return Err(Error::Type(c"The type must not be empty".to_owned()));
        }

        // Step 2. If type contains a MIME type that is not supported or contains a MIME type
        // that is not supported with the types specified for the other SourceBuffer objects in
        // sourceBuffers, then throw a NotSupportedError exception and abort these steps.
        if !is_type_supported(&type_) {
            return Err(Error::NotSupported(None));
        }

        // Step 4. If the readyState attribute is not in the "open" state then throw an
        // InvalidStateError exception and abort these steps.
        if self.ready_state.get() != ReadyState::Open {
            return Err(Error::InvalidState(None));
        }
        let Some(player) = self.player() else {
            return Err(Error::InvalidState(None));
        };

        // Step 3. If the user agent can't handle any more SourceBuffer objects or if creating a
        // SourceBuffer based on type would result in an unsupported SourceBuffer configuration,
        // then throw a QuotaExceededError exception and abort these steps.
        // Note: the backend decides this when it creates the source buffer.
        let id = match player.lock().unwrap().mse_add_source_buffer(&type_) {
            Ok(id) => id,
            Err(MseError::QuotaExceeded) => {
                return Err(Error::QuotaExceeded {
                    quota: None,
                    requested: None,
                });
            },
            Err(error) => {
                warn!("Could not add a source buffer: {error:?}");
                return Err(Error::NotSupported(None));
            },
        };

        // Step 5. Let buffer be a new instance of a ManagedSourceBuffer if this is a
        // ManagedMediaSource, or a SourceBuffer otherwise, with their respective associated
        // resources.
        // Step 6. Set buffer's [[generate timestamps flag]] to the value in the "Generate
        // Timestamps Flag" column of the Media Source Extensions™ Byte Stream Format Registry
        // entry that is associated with type.
        // Step 7. If buffer's [[generate timestamps flag]] is true, set buffer's mode to
        // "sequence". Otherwise, set buffer's mode to "segments".
        // Note: only the ISO BMFF and WebM byte stream formats are supported, and both have a
        // false generate timestamps flag, so the mode is "segments".
        let buffer = SourceBuffer::new(cx, self.global().as_window(), self, id);

        // Step 8. Append buffer to this's sourceBuffers.
        // Step 9. Queue a task to fire an event named addsourcebuffer at this's sourceBuffers.
        self.source_buffers.add(&buffer);

        // Step 10. Return buffer.
        Ok(buffer)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-removesourcebuffer>
    fn RemoveSourceBuffer(&self, source_buffer: &SourceBuffer) -> ErrorResult {
        // Step 1. If sourceBuffer specifies an object that is not in sourceBuffers then throw a
        // NotFoundError exception and abort these steps.
        if !self.source_buffers.contains(source_buffer) {
            return Err(Error::NotFound(None));
        }

        // Step 2. If the sourceBuffer.updating attribute equals true, then run the following
        // steps: abort the buffer append algorithm if it is running, set updating to false,
        // queue a task to fire an event named abort at sourceBuffer, and queue a task to fire
        // an event named updateend at sourceBuffer.
        source_buffer.abort_pending_operation(true);

        // Steps 3-8. Audio, video and text tracks of sourceBuffer are not exposed.

        // Step 9. If sourceBuffer is in activeSourceBuffers, then remove sourceBuffer from
        // activeSourceBuffers and queue a task to fire an event named removesourcebuffer at
        // the SourceBufferList returned by activeSourceBuffers.
        self.active_source_buffers.remove(source_buffer);

        // Step 10. Remove sourceBuffer from sourceBuffers and queue a task to fire an event
        // named removesourcebuffer at the SourceBufferList returned by sourceBuffers.
        self.source_buffers.remove(source_buffer);
        source_buffer.set_removed();

        // Step 11. Destroy all resources for sourceBuffer.
        if let Some(player) = self.player() &&
            let Err(error) = player
                .lock()
                .unwrap()
                .mse_remove_source_buffer(source_buffer.id())
        {
            warn!("Could not remove a source buffer: {error:?}");
        }

        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-endofstream>
    fn EndOfStream(&self, cx: &mut JSContext, error: Option<EndOfStreamError>) -> ErrorResult {
        // Step 1. If the readyState attribute is not in the "open" state then throw an
        // InvalidStateError exception and abort these steps.
        if self.ready_state.get() != ReadyState::Open {
            return Err(Error::InvalidState(None));
        }

        // Step 2. If the updating attribute equals true on any SourceBuffer in sourceBuffers,
        // then throw an InvalidStateError exception and abort these steps.
        if self.any_source_buffer_updating() {
            return Err(Error::InvalidState(None));
        }

        // Step 3. Run the end of stream algorithm with the error parameter set to error.
        self.end_of_stream_algorithm(cx, error);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-setliveseekablerange>
    fn SetLiveSeekableRange(&self, start: Finite<f64>, end: Finite<f64>) -> ErrorResult {
        // Step 1. If the readyState attribute is not "open" then throw an InvalidStateError
        // exception and abort these steps.
        if self.ready_state.get() != ReadyState::Open {
            return Err(Error::InvalidState(None));
        }

        // Step 2. If start is negative or greater than end, then throw a TypeError exception
        // and abort these steps.
        if *start < 0. || *start > *end {
            return Err(Error::Type(c"Invalid live seekable range".to_owned()));
        }

        // Step 3. Set live seekable range to be a new normalized TimeRanges object containing a
        // single range whose start position is start and end position is end.
        let mut range = TimeRangesContainer::default();
        let _ = range.add(*start, *end);
        *self.live_seekable_range.borrow_mut() = range;
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-clearliveseekablerange>
    fn ClearLiveSeekableRange(&self) -> ErrorResult {
        // Step 1. If the readyState attribute is not "open" then throw an InvalidStateError
        // exception and abort these steps.
        if self.ready_state.get() != ReadyState::Open {
            return Err(Error::InvalidState(None));
        }

        // Step 2. If live seekable range contains a range, then set live seekable range to be
        // a new empty TimeRanges object.
        *self.live_seekable_range.borrow_mut() = TimeRangesContainer::default();
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-istypesupported>
    fn IsTypeSupported(_window: &Window, type_: DOMString) -> bool {
        is_type_supported(&type_.str())
    }
}

/// <https://w3c.github.io/media-source/#dom-mediasource-istypesupported>
pub(crate) fn is_type_supported(type_: &str) -> bool {
    // Step 1. If type is an empty string, then return false.
    // Step 2. If type does not contain a valid MIME type string, then return false.
    // Step 3. If type contains a media type or media subtype that the MediaSource does not
    // support, then return false.
    // Step 4. If type contains a codec that the MediaSource does not support, then return
    // false.
    // Step 5. If the MediaSource does not support the specified combination of media type,
    // media subtype, and codecs then return false.
    // Step 6. Return true.
    mime::parse_type(type_).is_some() &&
        ServoMedia::get().can_play_type(type_) != SupportsMediaType::No
}
