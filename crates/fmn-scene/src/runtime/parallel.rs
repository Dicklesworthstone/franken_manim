//! Pure-program sink handoff; the ordinary capture error policy is unchanged.
use super::{CaptureReason, IntegrationError, SceneSink};
use fmn_anim::pure_frame::{PlayCapture, PureSegment};
use fmn_anim::{FrameMetadata, FramePacket};

pub(super) struct NativeSegmentCapture<'a> {
    sink: &'a mut dyn SceneSink,
    error: &'a mut Option<IntegrationError>,
}

impl<'a> NativeSegmentCapture<'a> {
    pub(super) fn new(
        sink: &'a mut dyn SceneSink,
        error: &'a mut Option<IntegrationError>,
    ) -> Self {
        Self { sink, error }
    }
}

impl PlayCapture for NativeSegmentCapture<'_> {
    fn capture_state_required(&self) -> bool {
        self.error.is_none() && self.sink.capture_state_required()
    }

    fn capture_final_state_required(&self) -> bool {
        self.error.is_none() && self.sink.capture_final_state_required()
    }

    fn capture_metadata(&mut self, metadata: FrameMetadata) {
        if self.error.is_none()
            && let Err(error) = self.sink.capture_metadata(CaptureReason::Segment, metadata)
        {
            *self.error = Some(error);
        }
    }

    fn capture(&mut self, packet: FramePacket) {
        if self.error.is_none()
            && let Err(error) = self.sink.capture(CaptureReason::Segment, packet)
        {
            *self.error = Some(error);
        }
    }

    fn capture_stage(&mut self, stage: &fmn_mobject::Stage, metadata: FrameMetadata) {
        if self.error.is_none()
            && let Err(error) = self
                .sink
                .capture_stage(CaptureReason::Segment, stage, metadata)
        {
            *self.error = Some(error);
        }
    }

    fn accepts_pure_segments(&self) -> bool {
        self.error.is_none() && self.sink.accepts_pure_segments()
    }

    fn capture_pure_segment(&mut self, segment: &PureSegment) -> bool {
        if let Err(error) = self.sink.capture_pure_segment(segment) {
            *self.error = Some(error);
        }
        // Even on a partial sink failure, do not replay or publish the segment
        // twice. Choreo completes the original owner's epilogue, and Scene
        // surfaces this same latched error at its ordinary segment boundary.
        true
    }
}

impl super::Scene {
    /// Whether Scene's current event and presentation state permits a native
    /// pure-segment handoff without losing an owner-thread boundary observer.
    ///
    /// Host-language front doors can use this before choosing their stepped
    /// callback protocol. This is only the Scene-side proof: animation purity,
    /// live views, host callbacks and sink capabilities still require their
    /// separate checks, and Scene rechecks its proof at actual dispatch.
    #[must_use]
    pub fn allows_pure_segments(&self) -> bool {
        self.allows_pure_dispatch()
    }

    // An empty inbox may still have an external producer. Share this proof
    // between plays and waits rather than giving quiet segments weaker rules.
    pub(super) fn allows_pure_dispatch(&self) -> bool {
        !self.skipping && self.allows_temporary_families()
    }

    // Skipped native plays still allocate interpolation inputs and run their
    // full lifecycle. Reclamation needs the same exclusion of external
    // observers, but does not require publishing any frames.
    pub(super) fn allows_temporary_families(&self) -> bool {
        !self.config.windowed
            && !self.config.presenter_mode
            && self.event_dispatcher.listener_count() == 0
            && self.event_inbox.is_exclusive_empty()
            && self.queued_events.is_empty()
            && self.event_error.is_none()
    }

    // Unlike a generic pure sink, an explicit owner seek has no per-frame
    // capture callback. With an exclusively owned empty inbox and no queued
    // events, even registered editor listeners have nothing to observe and no
    // producer can appear during this mutable Scene borrow. Do not relax the
    // separate generic sink proof above: it owns different observer contracts.
    pub(super) fn allows_unobserved_advance(&self) -> bool {
        !self.skipping
            && !self.config.windowed
            && !self.config.presenter_mode
            && self.event_inbox.is_exclusive_empty()
            && self.queued_events.is_empty()
            && self.event_error.is_none()
    }
}
