//! Platform-neutral capture pipeline and the traits a backend implements.
//!
//! # Purpose
//!
//! Turn triggers into scrubbed, encrypted frames. Stages are tasks connected by
//! bounded queues: trigger, gate, grab, diff, text, scrub, encode, and persist.
//! OCR runs on a pool of two threads. Platform calls stay out of this crate.
//!
//! # Invariants
//!
//! - [`Pipeline::push`] never waits on OCR, the database, disk, or the network.
//! - A full queue drops the oldest pending item and counts the drop.
//! - Every stage call has its own deadline. A miss drops that frame and leaves
//!   the previous stage free to continue.
//! - Grab and diff reuse pooled RGBA buffers. After the first frame of a size,
//!   the compare loop does not allocate.
//! - A locked, paused, sleeping, excluded, private, or secure window is skipped
//!   before pixels are read.
//! - A pixel hash does not skip a frame by itself. The text stage skips only
//!   when the picture is close and the accessibility text hash is unchanged.
//!
//! # Must never
//!
//! - Call `ScreenCaptureKit`, the accessibility API, or Vision from this crate.
//! - Resume capture silently after a permission, disk, key, or database failure.
//! - Persist a frame whose text contains a private-key block.
//! - Log window titles, URLs, or captured text.

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]
#![allow(clippy::missing_errors_doc, clippy::missing_panics_doc)]

mod diff;
mod encode;
mod error;
mod event;
mod gate;
mod mock;
mod model;
mod ocr_pool;
mod permission;
mod pipeline;
mod pool;
mod queue;
mod sink;
mod source;
mod state;

pub use diff::{
    grab_and_diff, hamming, hash_into, mean_abs_diff, perceptual_hash, same_picture, PixelDigest,
    DIFF_HEIGHT, DIFF_WIDTH, GRAY_LEN, SAME_DISTANCE,
};
pub use error::CaptureError;
pub use event::{
    DropReason, FaultReason, PipelineEvent, PipelineStats, SkipReason, StageId, DROP_COUNT,
    SKIP_COUNT,
};
pub use mock::{MockOcr, MockScreen, MockSealer, MockSink, MockSystem, MockText, MockTriggers};
pub use model::{
    hash_text, join_text, sort_reading_order, AxSnapshot, Image, Monitor, PipelineConfig,
    TextBlock, Trigger, TriggerKind, COALESCE_WINDOW,
};
pub use permission::{permission_effect, PermissionEffect};
pub use pipeline::{drive_triggers, Pipeline, PipelineParts};
pub use pool::{BufferPool, PooledBuffer, RgbaBuffer};
pub use sink::{stored_text_source, DbWriterSink, FrameSink, PersistFrame, SinkError, TextOrigin};
pub use source::{
    MediaSealer, OcrEngine, OcrLevel, ScreenSource, SealedMedia, SystemState, TextSource,
    TriggerSource,
};
pub use state::{CaptureState, DegradeReason, StopReason, Transition};

#[cfg(test)]
mod pipeline_tests;
