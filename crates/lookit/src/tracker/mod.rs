//! Where is the cursor inside this source? One implementation per platform.

use lookit_core::{InputName, Pointer, SourceSize};

use crate::capture::CaptureSource;

#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(windows)]
pub mod windows;

/// This platform's.
#[cfg(target_os = "macos")]
pub use macos::MacTracker as NativeTracker;
#[cfg(windows)]
pub use windows::WinTracker as NativeTracker;

/// The source vanished, or its id now belongs to another process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceGone;

/// Each is an escape: the app becomes Unresolved and says why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetError {
    NoCaptureInScene,
    /// The choice is the user's.
    Ambiguous(Vec<InputName>),
    SourceNotFound,
    UnsupportedCapture {
        kind: String,
        type_: Option<i64>,
    },
}

impl From<lookit_core::TargetError> for TargetError {
    fn from(error: lookit_core::TargetError) -> Self {
        match error {
            lookit_core::TargetError::NoCaptureInScene => Self::NoCaptureInScene,
            lookit_core::TargetError::Ambiguous(names) => Self::Ambiguous(names),
        }
    }
}

pub trait Tracker {
    type Bound;

    /// Find the source, and prove it is the size OBS reports.
    fn bind(&self, source: &CaptureSource, size: SourceSize) -> Result<Self::Bound, TargetError>;

    /// Called every tick, so it re-reads where the source is.
    fn sample(&self, bound: &Self::Bound) -> Result<Pointer, SourceGone>;
}
