//! Crash-safe media container for QRecord.
//!
//! * [`writer`] — fragmented MP4 writer: `ftyp` + init `moov` + one
//!   `moof`/`mdat` per GOP, self-describing, no absolute offsets.
//! * [`scan`] — recovery scanner: validates every box against the file size,
//!   truncates a torn tail to the last provably complete fragment.
//! * [`remux`] — background remux from fMP4 to a conventional MP4 (`moov` with
//!   full sample tables before `mdat`), byte-for-byte copy of sample payloads.
//! * [`journal`] — append-only, CRC-protected durability journal (hint only).
//! * [`recorder`] — `RecordingFile`: writer + fsync + journal in one place.
//!
//! The contract is in `docs/06-crash-safe-recording.md`: a killed process or a
//! power cut loses at most the fragment in flight (one GOP, ≤ 1 s by default)
//! and never leaves an unplayable file.

pub mod boxes;
pub mod journal;
pub mod recorder;
pub mod remux;
pub mod scan;
pub mod writer;

pub use recorder::RecordingFile;
pub use remux::{RemuxResult, remux_to_mp4};
pub use scan::{
    FragmentInfo, Recovered, ScanReport, StopReason, TrackFragment, recover_in_place, scan,
    scan_file,
};
pub use writer::{
    AudioConfig, Fmp4Writer, FragmentStats, Sample, TRACK_AUDIO, TRACK_VIDEO, VideoConfig,
};
