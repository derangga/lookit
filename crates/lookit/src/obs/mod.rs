//! The OBS connection: obs-websocket over its own task.

mod connection;
mod error;
mod types;

pub use connection::*;
pub use error::*;
pub use types::*;
