//! QRecord media pipeline: BGRA→NV12 conversion, H.264 encoder MFT and the
//! video recording session that feeds the crash-safe fMP4 muxer.

pub mod audio;
pub mod convert;
pub mod encoder;
pub mod recorder;

pub use audio::AudioRecorder;
pub use encoder::{EncodedPacket, H264Encoder, init_media};
pub use recorder::{RecordOptions, RecordSummary, VideoRecorder};
