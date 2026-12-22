//! Stream_Manager: orchestration of the StreamTasks.

mod audio_decode;
pub mod input;
mod manager;
mod scale;
mod state;
#[cfg(test)]
pub mod test_device;

pub use manager::{PictureRequests, StreamChannels, StreamManagerHandle};
