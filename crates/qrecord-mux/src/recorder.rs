//! Durability boundary for a recording: fMP4 writer + `FlushFileBuffers` per
//! fragment + optional journal. This is the only place in the product that
//! decides when footage has become power-cut safe.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use crate::journal::{Journal, JournalRecord, crc32};
use crate::writer::{AudioConfig, Fmp4Writer, FragmentStats, Sample, VideoConfig};

pub struct RecordingFile {
    writer: Fmp4Writer<File>,
    journal: Option<Journal>,
    path: PathBuf,
    journal_path: Option<PathBuf>,
}

impl RecordingFile {
    /// Create `path`, write and fsync the init segment, then create the journal.
    /// After this returns `Ok`, the file contains everything needed to decode any
    /// fragment that is later flushed.
    pub fn create(
        path: &Path,
        video: &VideoConfig,
        audio: Option<&AudioConfig>,
        journal_path: Option<&Path>,
    ) -> io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        let writer = Fmp4Writer::new(file, video, audio)?;
        // Init segment must be durable before any media fragment can be trusted.
        writer.inner().sync_all()?;
        let journal = match journal_path {
            Some(jp) => Some(Journal::create(jp)?),
            None => None,
        };
        Ok(Self {
            writer,
            journal,
            path: path.to_path_buf(),
            journal_path: journal_path.map(|p| p.to_path_buf()),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn journal_path(&self) -> Option<&Path> {
        self.journal_path.as_deref()
    }

    pub fn bytes_written(&self) -> u64 {
        self.writer.bytes_written()
    }

    pub fn next_sequence(&self) -> u32 {
        self.writer.next_sequence()
    }

    /// Write one fragment (moof + mdat), fsync the recording, then append and
    /// fsync a journal record. Returns only after all three succeeded: when this
    /// returns, the fragment survives a power cut.
    pub fn write_fragment(
        &mut self,
        video: &[Sample],
        audio: &[Sample],
    ) -> io::Result<FragmentStats> {
        let start_offset = self.writer.bytes_written();
        let stats = self.writer.write_fragment(video, audio)?;
        let file = self.writer.inner();
        file.sync_all()?;
        if let Some(journal) = self.journal.as_mut() {
            // CRC over the just-written fragment would require reading it back;
            // instead CRC the fragment's in-memory pieces deterministically:
            // seq + offset + sizes of the samples (cheap and stable).
            let mut acc = Vec::with_capacity(8 + video.len() * 4 + audio.len() * 4);
            acc.extend_from_slice(&stats.seq.to_be_bytes());
            acc.extend_from_slice(&stats.moof_offset.to_be_bytes());
            for s in video.iter().chain(audio.iter()) {
                acc.extend_from_slice(&(s.data.len() as u32).to_be_bytes());
            }
            let rec = JournalRecord {
                seq: stats.seq,
                end_offset: start_offset + stats.bytes,
                bytes: stats.bytes as u32,
                crc32: crc32(&acc),
            };
            journal.append(&rec)?;
        }
        Ok(stats)
    }

    /// Flush and close. A clean stop needs no trailer: the fMP4 is already complete.
    pub fn finish(mut self) -> io::Result<()> {
        self.writer.flush()?;
        self.writer.inner().sync_all()
    }
}
