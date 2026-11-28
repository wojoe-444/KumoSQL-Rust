//! Replace the `.twb` inside a packaged workbook (`.twbx`) and keep every other member byte for byte.
//!
//! A `.twbx` is a zip archive: the workbook XML plus extracts (`Data/...hyper`), images and other
//! files. A zip library writes a member by compressing it again, which changes the stored bytes of
//! every extract. This module instead copies each other member's local header, compressed data and
//! central directory record as they are, writes the new workbook as one deflated (or stored)
//! member, and fixes the offsets. [`replace_member`] checks the result by reading it back with the
//! independent `zip` reader; an archive it cannot rewrite exactly (zip64, encryption, split
//! archives) is refused with [`PackageError`], and nothing is written.

use std::io::{Cursor, Read, Write};

/// The packaged workbook cannot be read or rewritten safely; the message says why.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PackageError(pub String);

fn err<T>(message: impl Into<String>) -> Result<T, PackageError> {
    Err(PackageError(message.into()))
}

const EOCD: &[u8] = b"PK\x05\x06";
const ZIP64_LOCATOR: &[u8] = b"PK\x06\x07";
const CENTRAL: &[u8] = b"PK\x01\x02";
const LOCAL: &[u8] = b"PK\x03\x04";
const DESCRIPTOR: &[u8] = b"PK\x07\x08";
const STORED: u16 = 0;
const DEFLATED: u16 = 8;

fn u16_at(data: &[u8], at: usize) -> Result<u16, PackageError> {
    data.get(at..at + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .ok_or_else(|| PackageError("the archive is cut short".into()))
}

fn u32_at(data: &[u8], at: usize) -> Result<u32, PackageError> {
    data.get(at..at + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| PackageError("the archive is cut short".into()))
}

fn put_u16(data: &mut [u8], at: usize, value: u16) {
    data[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(data: &mut [u8], at: usize, value: u32) {
    data[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

/// One member as the central directory and its local header describe it.
#[derive(Debug, Clone)]
struct Record {
    central: Vec<u8>,
    flags: u16,
    method: u16,
    filename: String,
    local_at: usize,
    end: usize,
    local_header: Vec<u8>,
}

fn find_eocd(data: &[u8]) -> Result<usize, PackageError> {
    if data.len() < 22 {
        return err("no end-of-archive record: not a zip archive, or one with trailing data");
    }
    let start = data.len().saturating_sub(22 + 0xFFFF);
    let mut position = data.len() - 22;
    loop {
        if &data[position..position + 4] == EOCD {
            let comment = u16_at(data, position + 20)? as usize;
            if position + 22 + comment == data.len() {
                return Ok(position);
            }
        }
        if position == start {
            break;
        }
        position -= 1;
    }
    err("no end-of-archive record: not a zip archive, or one with trailing data")
}

fn cp437_or_utf8(name: &[u8], utf8: bool) -> String {
    if utf8 || name.is_ascii() {
        String::from_utf8_lossy(name).into_owned()
    } else {
        // names outside ASCII without the UTF-8 flag: shown as best we can, compared as written
        name.iter().map(|&b| b as char).collect()
    }
}

fn records(data: &[u8]) -> Result<(Vec<Record>, usize), PackageError> {
    let position = find_eocd(data)?;
    let disk = u16_at(data, position + 4)?;
    let cd_disk = u16_at(data, position + 6)?;
    let on_disk = u16_at(data, position + 8)?;
    let total = u16_at(data, position + 10)?;
    let cd_size = u32_at(data, position + 12)?;
    let cd_offset = u32_at(data, position + 16)?;
    if position >= 20 && &data[position - 20..position - 16] == ZIP64_LOCATOR {
        return err("the archive uses zip64 records, which this rewriter does not handle");
    }
    if disk != 0 || cd_disk != 0 || on_disk != total {
        return err("the archive is split across several files");
    }
    if on_disk == 0xFFFF || total == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
        return err("the archive needs zip64, which this rewriter does not handle");
    }
    let (cd_size, cd_offset) = (cd_size as usize, cd_offset as usize);
    if cd_offset + cd_size != position {
        return err("the central directory does not end where the end-of-archive record starts");
    }
    let mut out = Vec::new();
    let mut cursor = cd_offset;
    for _ in 0..total {
        if data.get(cursor..cursor + 4) != Some(CENTRAL) {
            return err("a central directory record is damaged");
        }
        let flags = u16_at(data, cursor + 8)?;
        let method = u16_at(data, cursor + 10)?;
        let csize = u32_at(data, cursor + 20)?;
        let usize_ = u32_at(data, cursor + 24)?;
        let name_len = u16_at(data, cursor + 28)? as usize;
        let extra_len = u16_at(data, cursor + 30)? as usize;
        let comment_len = u16_at(data, cursor + 32)? as usize;
        let offset = u32_at(data, cursor + 42)?;
        let size = 46 + name_len + extra_len + comment_len;
        let central = data
            .get(cursor..cursor + size)
            .ok_or_else(|| PackageError("a central directory record is damaged".into()))?
            .to_vec();
        let filename = cp437_or_utf8(&central[46..46 + name_len], flags & 0x800 != 0);
        if flags & 0x1 != 0 {
            return err(format!("member {filename} is encrypted"));
        }
        if csize == 0xFFFF_FFFF || usize_ == 0xFFFF_FFFF || offset == 0xFFFF_FFFF {
            return err("the archive needs zip64, which this rewriter does not handle");
        }
        let local_at = offset as usize;
        if data.get(local_at..local_at + 4) != Some(LOCAL) {
            return err(format!(
                "member {filename} has no local header where the directory says"
            ));
        }
        let local_name = u16_at(data, local_at + 26)? as usize;
        let local_extra = u16_at(data, local_at + 28)? as usize;
        let data_at = local_at + 30 + local_name + local_extra;
        let mut end = data_at + csize as usize;
        if flags & 0x8 != 0 {
            // a data descriptor follows the data
            end += if data.get(end..end + 4) == Some(DESCRIPTOR) {
                16
            } else {
                12
            };
        }
        if end > cd_offset {
            return err(format!("member {filename} runs into the central directory"));
        }
        out.push(Record {
            central,
            flags,
            method,
            filename,
            local_at,
            end,
            local_header: data[local_at..data_at].to_vec(),
        });
        cursor += size;
    }
    if cursor != position {
        return err("the central directory has bytes the records do not account for");
    }
    Ok((out, position))
}

/// The names of the archive's members, in central directory order, read with the `zip` reader.
pub fn member_names(archive: &[u8]) -> Result<Vec<String>, PackageError> {
    let zip = zip::ZipArchive::new(Cursor::new(archive))
        .map_err(|e| PackageError(format!("not a zip archive: {e}")))?;
    Ok(zip.file_names_in_order())
}

trait NamesInOrder {
    fn file_names_in_order(&self) -> Vec<String>;
}

impl<R: Read + std::io::Seek> NamesInOrder for zip::ZipArchive<R> {
    fn file_names_in_order(&self) -> Vec<String> {
        (0..self.len())
            .filter_map(|i| self.name_for_index(i).map(str::to_string))
            .collect()
    }
}

/// The bytes of member `name`, read (and checksummed) by the `zip` reader.
pub fn read_member(archive: &[u8], name: &str) -> Result<Vec<u8>, PackageError> {
    let mut zip = zip::ZipArchive::new(Cursor::new(archive))
        .map_err(|e| PackageError(format!("not a zip archive: {e}")))?;
    let mut file = zip
        .by_name(name)
        .map_err(|e| PackageError(format!("member {name} cannot be read: {e}")))?;
    let mut out = Vec::new();
    file.read_to_end(&mut out)
        .map_err(|e| PackageError(format!("member {name} cannot be read: {e}")))?;
    Ok(out)
}

fn deflate(content: &[u8]) -> Result<Vec<u8>, PackageError> {
    let mut encoder = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
    encoder
        .write_all(content)
        .and_then(|_| encoder.finish())
        .map_err(|e| PackageError(format!("the workbook could not be compressed: {e}")))
}

/// A copy of the zip `archive` in which member `member` holds `content`; every other member is
/// copied as stored.
pub fn replace_member(
    archive: &[u8],
    member: &str,
    content: &[u8],
) -> Result<Vec<u8>, PackageError> {
    let (records, eocd_at) = records(archive)?;
    let targets: Vec<usize> = records
        .iter()
        .enumerate()
        .filter(|(_, r)| r.filename == member)
        .map(|(i, _)| i)
        .collect();
    if targets.len() != 1 {
        return err(format!(
            "the archive has {} members named {member:?}",
            targets.len()
        ));
    }
    let target = targets[0];
    let method = records[target].method;
    let payload = match method {
        DEFLATED => deflate(content)?,
        STORED => content.to_vec(),
        other => {
            return err(format!(
                "the workbook member is compressed with method {other}, which this rewriter does not write"
            ))
        }
    };
    let crc = crc32fast::hash(content);
    if payload.len() > u32::MAX as usize || content.len() > u32::MAX as usize {
        return err("the rewritten archive would need zip64");
    }
    let mut order: Vec<usize> = (0..records.len()).collect();
    order.sort_by_key(|&i| records[i].local_at);
    let mut out: Vec<u8> = Vec::with_capacity(archive.len() + payload.len());
    let mut new_offsets = vec![0usize; records.len()];
    for &i in &order {
        new_offsets[i] = out.len();
        let record = &records[i];
        if i == target {
            let mut header = record.local_header.clone();
            let flags = u16_at(&header, 6)? & !0x8; // sizes are in this header, so no data descriptor
            put_u16(&mut header, 6, flags);
            put_u32(&mut header, 14, crc);
            put_u32(&mut header, 18, payload.len() as u32);
            put_u32(&mut header, 22, content.len() as u32);
            out.extend_from_slice(&header);
            out.extend_from_slice(&payload);
        } else {
            out.extend_from_slice(&archive[record.local_at..record.end]);
        }
    }
    let cd_offset = out.len();
    for (i, record) in records.iter().enumerate() {
        let mut central = record.central.clone();
        if new_offsets[i] > u32::MAX as usize {
            return err("the rewritten archive would need zip64");
        }
        put_u32(&mut central, 42, new_offsets[i] as u32);
        if i == target {
            put_u16(&mut central, 8, record.flags & !0x8);
            put_u32(&mut central, 16, crc);
            put_u32(&mut central, 20, payload.len() as u32);
            put_u32(&mut central, 24, content.len() as u32);
        }
        out.extend_from_slice(&central);
    }
    let cd_size = out.len() - cd_offset;
    if out.len() > u32::MAX as usize {
        return err("the rewritten archive would need zip64");
    }
    let mut tail = archive[eocd_at..].to_vec();
    put_u32(&mut tail, 12, cd_size as u32);
    put_u32(&mut tail, 16, cd_offset as u32);
    out.extend_from_slice(&tail);
    check(archive, &out, member, content)?;
    Ok(out)
}

/// Read the new archive back: same members in the same order, the new workbook, every other
/// member's bytes unchanged (as decompressed and as stored).
fn check(before: &[u8], after: &[u8], member: &str, content: &[u8]) -> Result<(), PackageError> {
    let open = |data: &[u8]| {
        zip::ZipArchive::new(Cursor::new(data.to_vec()))
            .map_err(|e| PackageError(format!("the rewritten archive does not open: {e}")))
    };
    let mut old = open(before)?;
    let mut new = open(after)?;
    if old.file_names_in_order() != new.file_names_in_order() {
        return err("the rewritten archive lists different members");
    }
    for i in 0..new.len() {
        let mut file = new.by_index(i).map_err(|e| {
            PackageError(format!(
                "the rewritten archive fails its own checksums: {e}"
            ))
        })?;
        let name = file.name().to_string();
        let mut got = Vec::new();
        file.read_to_end(&mut got).map_err(|e| {
            PackageError(format!(
                "the rewritten archive fails its own checksums: {e}"
            ))
        })?;
        drop(file);
        let expected = if name == member {
            content.to_vec()
        } else {
            let mut previous = old
                .by_name(&name)
                .map_err(|e| PackageError(format!("member {name} cannot be read: {e}")))?;
            let mut bytes = Vec::new();
            previous
                .read_to_end(&mut bytes)
                .map_err(|e| PackageError(format!("member {name} cannot be read: {e}")))?;
            bytes
        };
        if got != expected {
            return err(format!("member {name} reads back differently"));
        }
    }
    let (old_records, _) = records(before)?;
    let (new_records, _) = records(after)?;
    for (old, new) in old_records.iter().zip(&new_records) {
        if old.filename == member {
            continue;
        }
        if before[old.local_at..old.end] != after[new.local_at..new.end] {
            return err(format!(
                "member {} would not be copied byte for byte",
                old.filename
            ));
        }
    }
    Ok(())
}

/// Each member's local header and stored bytes, by name: what "byte for byte" is checked on.
pub fn raw_members(archive: &[u8]) -> Result<Vec<(String, Vec<u8>)>, PackageError> {
    let (records, _) = records(archive)?;
    Ok(records
        .into_iter()
        .map(|r| (r.filename, archive[r.local_at..r.end].to_vec()))
        .collect())
}
