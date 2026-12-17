//! Minimal ISO-BMFF box writing and reading helpers.
//!
//! Only what QRecord needs: literal u32/u64 sizes, `largesize` (size == 1) and
//! `size == 0` (to end of file / zero padding) on the read side.

pub const BOX_FTYP: [u8; 4] = *b"ftyp";
pub const BOX_MOOV: [u8; 4] = *b"moov";
pub const BOX_MOOF: [u8; 4] = *b"moof";
pub const BOX_MDAT: [u8; 4] = *b"mdat";
pub const BOX_MVHD: [u8; 4] = *b"mvhd";
pub const BOX_TRAK: [u8; 4] = *b"trak";
pub const BOX_TKHD: [u8; 4] = *b"tkhd";
pub const BOX_MDIA: [u8; 4] = *b"mdia";
pub const BOX_MDHD: [u8; 4] = *b"mdhd";
pub const BOX_HDLR: [u8; 4] = *b"hdlr";
pub const BOX_MINF: [u8; 4] = *b"minf";
pub const BOX_VMHD: [u8; 4] = *b"vmhd";
pub const BOX_SMHD: [u8; 4] = *b"smhd";
pub const BOX_DINF: [u8; 4] = *b"dinf";
pub const BOX_DREF: [u8; 4] = *b"dref";
pub const BOX_STBL: [u8; 4] = *b"stbl";
pub const BOX_STSD: [u8; 4] = *b"stsd";
pub const BOX_STTS: [u8; 4] = *b"stts";
pub const BOX_STSS: [u8; 4] = *b"stss";
pub const BOX_CTTS: [u8; 4] = *b"ctts";
pub const BOX_STSC: [u8; 4] = *b"stsc";
pub const BOX_STSZ: [u8; 4] = *b"stsz";
pub const BOX_STCO: [u8; 4] = *b"stco";
pub const BOX_CO64: [u8; 4] = *b"co64";
pub const BOX_MVEX: [u8; 4] = *b"mvex";
pub const BOX_TREX: [u8; 4] = *b"trex";
pub const BOX_MFHD: [u8; 4] = *b"mfhd";
pub const BOX_TRAF: [u8; 4] = *b"traf";
pub const BOX_TFHD: [u8; 4] = *b"tfhd";
pub const BOX_TFDT: [u8; 4] = *b"tfdt";
pub const BOX_TRUN: [u8; 4] = *b"trun";
pub const BOX_AVC1: [u8; 4] = *b"avc1";
pub const BOX_AVCC: [u8; 4] = *b"avcC";
pub const BOX_MP4A: [u8; 4] = *b"mp4a";
pub const BOX_ESDS: [u8; 4] = *b"esds";
pub const BOX_URL: [u8; 4] = *b"url ";

/// `tfhd` flag: base-data-offset is the first byte of the enclosing `moof`.
pub const TFHD_DEFAULT_BASE_IS_MOOF: u32 = 0x0002_0000;

/// `trun` flags
pub const TRUN_DATA_OFFSET: u32 = 0x0000_0001;
pub const TRUN_FIRST_SAMPLE_FLAGS: u32 = 0x0000_0004;
pub const TRUN_SAMPLE_DURATION: u32 = 0x0000_0100;
pub const TRUN_SAMPLE_SIZE: u32 = 0x0000_0200;
pub const TRUN_SAMPLE_FLAGS: u32 = 0x0000_0400;
pub const TRUN_SAMPLE_CTS_OFFSET: u32 = 0x0000_0800;

/// Sample flags for an IDR / sync sample (`sample_depends_on = 2`).
pub const SAMPLE_FLAGS_SYNC: u32 = 0x0200_0000;
/// Sample flags for a non-sync sample (`sample_depends_on = 1`, `non_sync = 1`).
pub const SAMPLE_FLAGS_NON_SYNC: u32 = 0x0101_0000;

/// Identity transformation matrix used by `mvhd` / `tkhd`.
pub const UNITY_MATRIX: [u8; 36] = [
    0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
    0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00,
];

/// Append a box with a 32-bit size. Panics if the payload does not fit; callers
/// that can exceed 4 GiB must use [`write_box_large`].
pub fn write_box(out: &mut Vec<u8>, typ: [u8; 4], payload: &[u8]) {
    let size = 8u64 + payload.len() as u64;
    assert!(
        size <= u32::MAX as u64,
        "box {:?} too large for 32-bit size",
        typ
    );
    out.extend_from_slice(&(size as u32).to_be_bytes());
    out.extend_from_slice(&typ);
    out.extend_from_slice(payload);
}

/// Append a box using `largesize` when the payload would not fit in 32 bits.
pub fn write_box_large(out: &mut Vec<u8>, typ: [u8; 4], payload: &[u8]) {
    let size = 8u64 + payload.len() as u64;
    if size <= u32::MAX as u64 {
        write_box(out, typ, payload);
    } else {
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(&typ);
        out.extend_from_slice(&(size + 8).to_be_bytes());
        out.extend_from_slice(payload);
    }
}

/// Append a FullBox (`version` + 24-bit `flags` + payload).
pub fn write_full_box(out: &mut Vec<u8>, typ: [u8; 4], version: u8, flags: u32, payload: &[u8]) {
    let size = 12u32 + payload.len() as u32;
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(&typ);
    out.push(version);
    out.extend_from_slice(&flags.to_be_bytes()[1..]);
    out.extend_from_slice(payload);
}

/// Append a FullBox header (without payload) to an existing buffer. The size is
/// patched later by the caller through the returned index.
pub fn begin_box(out: &mut Vec<u8>, typ: [u8; 4]) -> usize {
    let start = out.len();
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&typ);
    start
}

/// Patch the 32-bit size of a box whose payload begins at `start + 8`.
pub fn end_box(out: &mut [u8], start: usize) {
    let size = (out.len() - start) as u32;
    out[start..start + 4].copy_from_slice(&size.to_be_bytes());
}

/// Cursor over a byte slice with big-endian primitives and bounds checks.
#[derive(Clone)]
pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub fn position(&self) -> usize {
        self.pos
    }

    pub fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    pub fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    pub fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        if end > self.data.len() {
            return None;
        }
        let s = &self.data[self.pos..end];
        self.pos = end;
        Some(s)
    }

    pub fn skip(&mut self, n: usize) -> Option<()> {
        self.bytes(n).map(|_| ())
    }

    pub fn u8(&mut self) -> Option<u8> {
        self.bytes(1).map(|b| b[0])
    }

    pub fn fourcc(&mut self) -> Option<[u8; 4]> {
        let b = self.bytes(4)?;
        Some([b[0], b[1], b[2], b[3]])
    }

    pub fn u16(&mut self) -> Option<u16> {
        let b = self.bytes(2)?;
        Some(u16::from_be_bytes([b[0], b[1]]))
    }

    pub fn u32(&mut self) -> Option<u32> {
        let b = self.bytes(4)?;
        Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn i32(&mut self) -> Option<i32> {
        self.u32().map(|v| v as i32)
    }

    pub fn u64(&mut self) -> Option<u64> {
        let b = self.bytes(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Some(u64::from_be_bytes(a))
    }

    /// FullBox header: 1 byte version + 3 bytes flags (4 bytes total).
    pub fn full_box_header(&mut self) -> Option<(u8, u32)> {
        let v = self.u8()?;
        let f = self.bytes(3)?;
        let flags = ((f[0] as u32) << 16) | ((f[1] as u32) << 8) | f[2] as u32;
        Some((v, flags))
    }
}

/// A parsed box header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoxHeader {
    pub typ: [u8; 4],
    /// Offset of the first byte of the box in the stream.
    pub offset: u64,
    /// Offset of the payload (after the header).
    pub payload_offset: u64,
    /// Total size of the box including header.
    pub size: u64,
}

impl BoxHeader {
    pub fn end(&self) -> u64 {
        self.offset + self.size
    }

    pub fn payload_len(&self) -> u64 {
        self.size - (self.payload_offset - self.offset)
    }
}

/// Read a box header from a seeked reader. Returns `Ok(None)` on a clean EOF
/// (zero bytes left). Errors on a partial or impossible header.
pub fn read_box_header<R: std::io::Read + std::io::Seek>(
    r: &mut R,
    file_len: u64,
) -> std::io::Result<Option<BoxHeader>> {
    use std::io::{Error, ErrorKind};
    let offset = r.stream_position()?;
    if offset >= file_len {
        return Ok(None);
    }
    let mut hdr = [0u8; 8];
    let mut got = 0;
    while got < 8 {
        let n = r.read(&mut hdr[got..])?;
        if n == 0 {
            break;
        }
        got += n;
    }
    if got == 0 {
        return Ok(None);
    }
    if got < 8 {
        return Err(Error::new(ErrorKind::UnexpectedEof, "partial box header"));
    }
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
    let typ = [hdr[4], hdr[5], hdr[6], hdr[7]];
    let remaining = file_len - offset;
    let (size, header_len) = match size32 {
        0 => (remaining, 8u64), // box extends to end of file
        1 => {
            let mut ext = [0u8; 8];
            r.read_exact(&mut ext)?;
            let s = u64::from_be_bytes(ext);
            (s, 16u64)
        }
        n => (n, 8u64),
    };
    if size < header_len {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "box size smaller than header",
        ));
    }
    Ok(Some(BoxHeader {
        typ,
        offset,
        payload_offset: offset + header_len,
        size,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn box_roundtrip() {
        let mut v = Vec::new();
        write_box(&mut v, BOX_FTYP, b"isom0000");
        let mut r = std::io::Cursor::new(&v);
        let h = read_box_header(&mut r, v.len() as u64).unwrap().unwrap();
        assert_eq!(h.typ, *b"ftyp");
        assert_eq!(h.size, 16);
        assert_eq!(h.payload_offset, 8);
        assert_eq!(h.end(), 16);
    }

    #[test]
    fn large_box_uses_largesize() {
        let mut v = Vec::new();
        let payload = vec![0u8; 16];
        write_box_large(&mut v, BOX_MDAT, &payload);
        // small payloads stay compact
        assert_eq!(&v[4..8], b"mdat");
        assert_eq!(
            u32::from_be_bytes([v[0], v[1], v[2], v[3]]) as usize,
            v.len()
        );
    }

    #[test]
    fn header_rejects_partial() {
        let v = [0u8, 0, 0, 16, b'f', b't'];
        let mut r = std::io::Cursor::new(&v);
        assert!(read_box_header(&mut r, v.len() as u64).is_err());
    }
}
