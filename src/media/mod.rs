//! Images: validation and metadata stripping ([`image`]) and the rules for
//! sending them to a model ([`vision`]).

pub mod audio;
pub(crate) mod audio_devices;
pub mod image;
pub mod live_vision;
pub mod realtime_files;
pub mod vision;

pub use image::Format;
pub use vision::{Route, VisionSettings};
