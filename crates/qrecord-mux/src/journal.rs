//! Append-only durability journal.
//!
//! The journal is a *hint*: the fragmented MP4 file is sufficient for recovery
//! on its own. The journal gives the UI a duration without scanning and lets
//! recovery cross-check where the writer believed each fragment ended, and it
//! carries a CRC32 of each fragment so a torn-but-present tail can be detected.
//!
//! Record layout (24 bytes, big-endian):
//!   `seq: u32 | end_offset: u64 | bytes: u32 | crc32: u32 | record_crc32: u32`
//! A torn final record (short read or bad record CRC) is ignored.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

pub const RECORD_LEN: usize = 24;
const MAGIC_HEADER: &[u8; 8] = b"QRJRNL01";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalRecord {
    pub seq: u32,
    /// Offset of the first byte after the fragment.
    pub end_offset: u64,
    /// Size of the fragment in bytes (moof + mdat).
    pub bytes: u32,
    /// CRC32 of the fragment bytes.
    pub crc32: u32,
}

const fn make_crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = make_crc_table();

/// Standard CRC-32 (IEEE 802.3, reflected, polynomial 0xEDB88320).
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c = CRC_TABLE[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

fn encode(rec: &JournalRecord) -> [u8; RECORD_LEN] {
    let mut b = [0u8; RECORD_LEN];
    b[0..4].copy_from_slice(&rec.seq.to_be_bytes());
    b[4..12].copy_from_slice(&rec.end_offset.to_be_bytes());
    b[12..16].copy_from_slice(&rec.bytes.to_be_bytes());
    b[16..20].copy_from_slice(&rec.crc32.to_be_bytes());
    let rc = crc32(&b[0..20]);
    b[20..24].copy_from_slice(&rc.to_be_bytes());
    b
}

fn decode(b: &[u8]) -> Option<JournalRecord> {
    if b.len() != RECORD_LEN {
        return None;
    }
    let rc = u32::from_be_bytes([b[20], b[21], b[22], b[23]]);
    if crc32(&b[0..20]) != rc {
        return None;
    }
    Some(JournalRecord {
        seq: u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
        end_offset: u64::from_be_bytes([b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11]]),
        bytes: u32::from_be_bytes([b[12], b[13], b[14], b[15]]),
        crc32: u32::from_be_bytes([b[16], b[17], b[18], b[19]]),
    })
}

/// Writer side. `create` truncates an existing journal and fsyncs the header.
pub struct Journal {
    file: File,
}

impl Journal {
    pub fn create(path: &Path) -> io::Result<Self> {
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        file.write_all(MAGIC_HEADER)?;
        file.sync_all()?;
        Ok(Self { file })
    }

    /// Append one record and fsync. Called right after the fragment was fsynced.
    pub fn append(&mut self, rec: &JournalRecord) -> io::Result<()> {
        self.file.write_all(&encode(rec))?;
        self.file.sync_all()
    }
}

/// Read every intact record; stops at the first partial or corrupt one.
pub fn read(path: &Path) -> io::Result<Vec<JournalRecord>> {
    let mut file = File::open(path)?;
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    if data.len() < MAGIC_HEADER.len() || &data[..MAGIC_HEADER.len()] != MAGIC_HEADER {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for chunk in data[MAGIC_HEADER.len()..].chunks_exact(RECORD_LEN) {
        match decode(chunk) {
            Some(r) => out.push(r),
            None => break,
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn append_read_roundtrip_and_torn_tail() {
        let dir = std::env::temp_dir().join(format!("qrecord-journal-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("j.bin");
        {
            let mut j = Journal::create(&p).unwrap();
            for i in 1..=3u32 {
                j.append(&JournalRecord {
                    seq: i,
                    end_offset: 1000 + i as u64 * 500,
                    bytes: 500,
                    crc32: crc32(&[i as u8; 8]),
                })
                .unwrap();
            }
        }
        let recs = read(&p).unwrap();
        assert_eq!(recs.len(), 3);
        assert_eq!(recs[2].seq, 3);
        assert_eq!(recs[2].end_offset, 2500);

        // Truncate mid-record: the torn record must be ignored, not fail.
        let bytes = std::fs::read(&p).unwrap();
        for cut in 0..=RECORD_LEN {
            std::fs::write(
                &p,
                &bytes[..bytes.len() - RECORD_LEN + (RECORD_LEN - cut) * (cut > 0) as usize],
            )
            .unwrap();
            let recs = read(&p).unwrap();
            assert!(
                recs.len() == 2 || recs.len() == 3,
                "cut={cut} got {}",
                recs.len()
            );
        }
        // Corrupt one byte in the last record's body: record is rejected.
        let mut bad = bytes.clone();
        let n = bad.len();
        bad[n - 10] ^= 0x40;
        std::fs::write(&p, &bad).unwrap();
        let recs = read(&p).unwrap();
        assert_eq!(recs.len(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }
}
