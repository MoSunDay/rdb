//! On-disk Append-Only Segment file header, chunk frame codec, and crash-recovery replay (`22-1`).
//!
//! Disk format (`ext_<extent_id:016x>.ext`):
//! - File header (32B @ offset 0):
//!   `magic[4]="REXT" | ver(1B)=1 | state(1B) | rsv(2B) | epoch(8B) | extent_id(8B) | crc(4B) | pad(4B)`
//! - Sequential chunk frames (starting @ offset 32):
//!   `fmagic[4]="XCHK" | flags(2B) | rsv(2B) | epoch(8B) | payload_len(4B) | payload_crc(4B)` (24B)
//!   `payload[payload_len]` (`data_offset = frame_off + 24`, direct lock-free `pread` offset)
//!   `hdr_crc(4B)` (CRC32C over the 24B frame header)

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use super::types::{
    extent_crc32c, ExtentError, ExtentId, ExtentResult, ExtentState, MAX_EXTENT_FRAME_BYTES,
};

pub(crate) const FILE_MAGIC: [u8; 4] = *b"REXT";
pub(crate) const FILE_VERSION: u8 = 1;
pub(crate) const FILE_HEADER_LEN: u64 = 32;
pub(crate) const CHUNK_MAGIC: [u8; 4] = *b"XCHK";
pub(crate) const CHUNK_HEADER_LEN: usize = 24;
pub(crate) const CHUNK_TRAILER_LEN: usize = 4;

pub(crate) struct ReplayedSegment {
    pub(crate) extent_id: ExtentId,
    pub(crate) file: File,
    pub(crate) state: ExtentState,
    pub(crate) epoch: u64,
    pub(crate) valid_len: u64,
    pub(crate) chunk_count: u64,
}

#[inline]
pub(crate) fn map_io(e: std::io::Error) -> ExtentError {
    ExtentError::Io(e.to_string())
}

pub(crate) fn extent_path(root: &Path, extent_id: ExtentId) -> PathBuf {
    root.join(format!("ext_{extent_id:016x}.ext"))
}

pub(crate) fn parse_extent_filename(name: &str) -> Option<ExtentId> {
    let hex_part = name.strip_prefix("ext_")?.strip_suffix(".ext")?;
    if hex_part.len() != 16 {
        return None;
    }
    u64::from_str_radix(hex_part, 16).ok()
}

pub(crate) fn encode_file_header(extent_id: ExtentId, epoch: u64, state: ExtentState) -> [u8; 32] {
    let mut hdr = [0u8; 32];
    hdr[0..4].copy_from_slice(&FILE_MAGIC);
    hdr[4] = FILE_VERSION;
    hdr[5] = state as u8;
    hdr[8..16].copy_from_slice(&epoch.to_le_bytes());
    hdr[16..24].copy_from_slice(&extent_id.to_le_bytes());
    let crc = extent_crc32c(&hdr[0..24]);
    hdr[24..28].copy_from_slice(&crc.to_le_bytes());
    hdr
}

pub(crate) fn decode_file_header(hdr: &[u8; 32]) -> Option<(ExtentId, u64, ExtentState)> {
    if hdr[0..4] != FILE_MAGIC || hdr[4] != FILE_VERSION {
        return None;
    }
    let state = ExtentState::from_u8(hdr[5])?;
    let want_crc = u32::from_le_bytes([hdr[24], hdr[25], hdr[26], hdr[27]]);
    if extent_crc32c(&hdr[0..24]) != want_crc {
        return None;
    }
    let epoch = u64::from_le_bytes(hdr[8..16].try_into().ok()?);
    let extent_id = u64::from_le_bytes(hdr[16..24].try_into().ok()?);
    Some((extent_id, epoch, state))
}

pub(crate) fn encode_chunk_header(epoch: u64, payload_len: u32, payload_crc: u32) -> [u8; CHUNK_HEADER_LEN] {
    let mut hdr = [0u8; CHUNK_HEADER_LEN];
    hdr[0..4].copy_from_slice(&CHUNK_MAGIC);
    hdr[8..16].copy_from_slice(&epoch.to_le_bytes());
    hdr[16..20].copy_from_slice(&payload_len.to_le_bytes());
    hdr[20..24].copy_from_slice(&payload_crc.to_le_bytes());
    hdr
}

pub(crate) fn write_chunk_frame(
    file: &File,
    frame_off: u64,
    epoch: u64,
    payload: &[u8],
    payload_crc: u32,
) -> ExtentResult<()> {
    let chdr = encode_chunk_header(epoch, payload.len() as u32, payload_crc);
    let hcrc = extent_crc32c(&chdr).to_le_bytes();
    let data_off = frame_off + CHUNK_HEADER_LEN as u64;
    let trl_off = data_off + payload.len() as u64;
    file.write_all_at(&chdr, frame_off).map_err(map_io)?;
    if !payload.is_empty() {
        file.write_all_at(payload, data_off).map_err(map_io)?;
    }
    file.write_all_at(&hcrc, trl_off).map_err(map_io)?;
    Ok(())
}

/// Replay one `.ext` file on cold open, verifying every chunk CRC32C and truncating any torn tail.
pub(crate) fn replay_segment(path: &Path) -> ExtentResult<Option<ReplayedSegment>> {
    let mut f = OpenOptions::new().read(true).write(true).open(path).map_err(map_io)?;
    let file_len = f.metadata().map_err(map_io)?.len();
    if file_len < FILE_HEADER_LEN {
        let _ = fs::remove_file(path);
        return Ok(None);
    }
    let mut fhdr = [0u8; 32];
    f.seek(SeekFrom::Start(0)).map_err(map_io)?;
    f.read_exact(&mut fhdr).map_err(map_io)?;
    let Some((extent_id, mut max_epoch, state)) = decode_file_header(&fhdr) else {
        let _ = fs::remove_file(path);
        return Ok(None);
    };

    let mut off = FILE_HEADER_LEN;
    let mut chunks = 0u64;
    let mut chdr = [0u8; CHUNK_HEADER_LEN];
    let mut trl = [0u8; CHUNK_TRAILER_LEN];
    let mut payload_buf = Vec::new();
    while off + (CHUNK_HEADER_LEN + CHUNK_TRAILER_LEN) as u64 <= file_len {
        f.seek(SeekFrom::Start(off)).map_err(map_io)?;
        if f.read_exact(&mut chdr).is_err() || chdr[0..4] != CHUNK_MAGIC {
            break;
        }
        let Ok(ep_b) = chdr[8..16].try_into() else { break; };
        let Ok(pl_b) = chdr[16..20].try_into() else { break; };
        let Ok(pc_b) = chdr[20..24].try_into() else { break; };
        let chunk_epoch = u64::from_le_bytes(ep_b);
        let plen = u32::from_le_bytes(pl_b) as usize;
        let want_pcrc = u32::from_le_bytes(pc_b);
        let frame_len = (CHUNK_HEADER_LEN + plen + CHUNK_TRAILER_LEN) as u64;
        if plen > MAX_EXTENT_FRAME_BYTES || off + frame_len > file_len {
            break;
        }
        payload_buf.resize(plen, 0);
        if f.read_exact(&mut payload_buf).is_err() || f.read_exact(&mut trl).is_err() {
            break;
        }
        let want_hcrc = u32::from_le_bytes(trl);
        if extent_crc32c(&chdr) != want_hcrc || extent_crc32c(&payload_buf) != want_pcrc {
            break;
        }
        if chunk_epoch > max_epoch {
            max_epoch = chunk_epoch;
        }
        off += frame_len;
        chunks += 1;
    }

    if off < file_len {
        f.set_len(off).map_err(map_io)?;
        f.sync_data().map_err(map_io)?;
    }

    Ok(Some(ReplayedSegment {
        extent_id,
        file: f,
        state,
        epoch: max_epoch,
        valid_len: off,
        chunk_count: chunks,
    }))
}
