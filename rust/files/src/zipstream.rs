//! Streaming ZIP64 writer for folder downloads (FR-FILE-09).
//!
//! No temporary archive is staged on disk: entries are written directly to
//! the response stream with data descriptors, and the central directory plus
//! ZIP64 end records close the stream. Every file is opened with the same
//! `openat2` confinement mask as the rest of the broker.

use crate::path;
use std::io::{self, Write};
use std::os::fd::AsRawFd;

const LOCAL_SIG: u32 = 0x0403_4b50;
const CENTRAL_SIG: u32 = 0x0201_4b50;
const DESCRIPTOR_SIG: u32 = 0x0807_4b50;
const ZIP64_EOCD_SIG: u32 = 0x0606_4b50;
const ZIP64_LOCATOR_SIG: u32 = 0x0706_4b50;
const EOCD_SIG: u32 = 0x0605_4b50;
const ZIP64_LIMIT: u64 = 0xFFFF_FFFF;
const ZIP64_EXTRA_ID: u16 = 0x0001;
const FLAG_DATA_DESCRIPTOR: u16 = 0x0008;
const FLAG_UTF8: u16 = 0x0800;
const VERSION_ZIP64: u16 = 45;

#[derive(Debug, Clone)]
pub struct ZipEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime_secs: i64,
    /// Path relative to the dataset root; opened at stream time.
    pub source: Option<String>,
    /// In-memory content (the manifest).
    pub bytes: Option<Vec<u8>>,
    /// Device/inode captured when the archive was prepared; verified on the
    /// opened stream-time descriptor so a replaced file is never served.
    pub device: u64,
    pub inode: u64,
}

impl ZipEntry {
    pub fn file(
        name: String,
        source: Option<String>,
        size: u64,
        mtime_secs: i64,
        device: u64,
        inode: u64,
    ) -> Self {
        Self {
            name,
            is_dir: false,
            size,
            mtime_secs,
            source,
            bytes: None,
            device,
            inode,
        }
    }
    pub fn memory(name: String, bytes: Vec<u8>, mtime_secs: i64) -> Self {
        Self {
            name,
            is_dir: false,
            size: bytes.len() as u64,
            mtime_secs,
            source: None,
            bytes: Some(bytes),
            device: 0,
            inode: 0,
        }
    }
    pub fn dir(name: String, mtime_secs: i64) -> Self {
        let mut name = name;
        if !name.ends_with('/') {
            name.push('/');
        }
        Self {
            name,
            is_dir: true,
            size: 0,
            mtime_secs,
            source: None,
            bytes: None,
            device: 0,
            inode: 0,
        }
    }
}

struct CentralRecord {
    name: Vec<u8>,
    flags: u16,
    mtime_secs: i64,
    crc: u32,
    size: u64,
    offset: u64,
    is_dir: bool,
}

pub struct ZipStream;

impl ZipStream {
    pub fn new() -> Self {
        Self
    }

    pub fn write_entries(
        &mut self,
        entries: &[ZipEntry],
        root_fd: i32,
        out: &mut dyn Write,
    ) -> io::Result<()> {
        let mut offset: u64 = 0;
        let mut central: Vec<CentralRecord> = Vec::with_capacity(entries.len());
        for entry in entries {
            validate_entry_name(&entry.name)?;
        }
        for entry in entries {
            let name_bytes = entry.name.as_bytes().to_vec();
            let record = self.write_entry(entry, &name_bytes, root_fd, out, &mut offset)?;
            central.push(record);
        }
        let cd_offset = offset;
        for rec in &central {
            offset += write_central(rec, out)? as u64;
        }
        let cd_size = offset - cd_offset;
        let count = central.len() as u64;
        let zip64_eocd_offset = offset;
        write_zip64_eocd(count, cd_size, cd_offset, out)?;
        write_zip64_locator(zip64_eocd_offset, out)?;
        write_eocd(count, cd_size, cd_offset, out)?;
        Ok(())
    }

    fn write_entry(
        &self,
        entry: &ZipEntry,
        name: &[u8],
        root_fd: i32,
        out: &mut dyn Write,
        offset: &mut u64,
    ) -> io::Result<CentralRecord> {
        let local_offset = *offset;
        let flags = FLAG_DATA_DESCRIPTOR | FLAG_UTF8;
        let (dos_time, dos_date) = dos_datetime(entry.mtime_secs);
        let large = entry.size >= ZIP64_LIMIT;
        write_u32(out, LOCAL_SIG)?;
        write_u16(out, VERSION_ZIP64)?;
        write_u16(out, flags)?;
        write_u16(out, 0)?; // stored
        write_u16(out, dos_time)?;
        write_u16(out, dos_date)?;
        // APPNOTE 4.4.4: with bit 3 (data descriptor) set, CRC and both size
        // fields in the local header are zero; actual values follow the data.
        write_u32(out, 0)?;
        write_u32(out, 0)?;
        write_u32(out, 0)?;
        let name_len = u16::try_from(name.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "archive entry name too long")
        })?;
        write_u16(out, name_len)?;
        write_u16(out, 0)?; // no local extra; sizes come from the descriptor
        out.write_all(name)?;
        *offset += 30 + name.len() as u64;

        let mut crc = Crc32::new();
        let mut written: u64 = 0;
        if !entry.is_dir {
            if let Some(bytes) = &entry.bytes {
                crc.update(bytes);
                out.write_all(bytes)?;
                written = bytes.len() as u64;
            } else if let Some(source) = &entry.source {
                let fd = path::open_beneath(root_fd, source, libc::O_RDONLY | libc::O_NONBLOCK)
                    .map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied, e.to_string()))?;
                if entry.inode != 0 || entry.device != 0 {
                    let mut st: libc::stat = unsafe { std::mem::zeroed() };
                    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if st.st_ino != entry.inode || (entry.device != 0 && st.st_dev != entry.device)
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "file changed while creating the archive",
                        ));
                    }
                }
                let mut buf = vec![0u8; 64 * 1024];
                let mut remaining = entry.size;
                while remaining > 0 {
                    let want = remaining.min(buf.len() as u64) as usize;
                    let n = unsafe {
                        libc::read(fd.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, want)
                    };
                    if n < 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        return Err(err);
                    }
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "file shrank while creating the archive",
                        ));
                    }
                    let chunk = &buf[..n as usize];
                    crc.update(chunk);
                    out.write_all(chunk)?;
                    written += n as u64;
                    remaining -= n as u64;
                }
                // Reject a file that grew after the preflight size was read.
                let mut probe = [0u8; 1];
                loop {
                    let n = unsafe {
                        libc::read(fd.as_raw_fd(), probe.as_mut_ptr() as *mut libc::c_void, 1)
                    };
                    if n < 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        return Err(err);
                    }
                    if n > 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "file grew while creating the archive",
                        ));
                    }
                    break;
                }
            }
            if written != entry.size {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "file changed size while creating the archive",
                ));
            }
        }
        let crc_value = crc.finish();
        *offset += written;
        // Data descriptor.
        write_u32(out, DESCRIPTOR_SIG)?;
        write_u32(out, crc_value)?;
        if large {
            write_u64(out, written)?;
            write_u64(out, written)?;
            *offset += 4 + 4 + 8 + 8;
        } else {
            write_u32(out, written as u32)?;
            write_u32(out, written as u32)?;
            *offset += 4 + 4 + 4 + 4;
        }
        Ok(CentralRecord {
            name: name.to_vec(),
            flags,
            mtime_secs: entry.mtime_secs,
            crc: crc_value,
            size: written,
            offset: local_offset,
            is_dir: entry.is_dir,
        })
    }
}

impl Default for ZipStream {
    fn default() -> Self {
        Self::new()
    }
}

fn validate_entry_name(name: &str) -> io::Result<()> {
    let bytes = name.as_bytes();
    if bytes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty archive entry name",
        ));
    }
    if bytes.len() > u16::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "archive entry name too long",
        ));
    }
    if name.contains('\\') || name.chars().any(char::is_control) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "archive entry name contains an invalid character",
        ));
    }
    Ok(())
}

fn write_central(rec: &CentralRecord, out: &mut dyn Write) -> io::Result<usize> {
    let (dos_time, dos_date) = dos_datetime(rec.mtime_secs);
    let size_large = rec.size >= ZIP64_LIMIT;
    let offset_large = rec.offset >= ZIP64_LIMIT;
    let mut extra_fields = Vec::new();
    if size_large {
        extra_fields.extend_from_slice(&rec.size.to_le_bytes());
        extra_fields.extend_from_slice(&rec.size.to_le_bytes());
    }
    if offset_large {
        extra_fields.extend_from_slice(&rec.offset.to_le_bytes());
    }
    let mut extra = Vec::new();
    if !extra_fields.is_empty() {
        extra.extend_from_slice(&ZIP64_EXTRA_ID.to_le_bytes());
        extra.extend_from_slice(&(extra_fields.len() as u16).to_le_bytes());
        extra.extend_from_slice(&extra_fields);
    }
    write_u32(out, CENTRAL_SIG)?;
    write_u16(out, 0x032d)?; // made by Unix, version 45
    write_u16(out, VERSION_ZIP64)?;
    write_u16(out, rec.flags)?;
    write_u16(out, 0)?;
    write_u16(out, dos_time)?;
    write_u16(out, dos_date)?;
    write_u32(out, rec.crc)?;
    if size_large {
        write_u32(out, 0xFFFF_FFFF)?;
        write_u32(out, 0xFFFF_FFFF)?;
    } else {
        write_u32(out, rec.size as u32)?;
        write_u32(out, rec.size as u32)?;
    }
    let name_len = u16::try_from(rec.name.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "archive entry name too long"))?;
    write_u16(out, name_len)?;
    write_u16(out, extra.len() as u16)?;
    write_u16(out, 0)?;
    write_u16(out, 0)?;
    write_u16(out, 0)?;
    let mode: u32 = if rec.is_dir { 0o040770 } else { 0o100660 };
    write_u32(out, (mode << 16) | if rec.is_dir { 0x10 } else { 0 })?;
    if offset_large {
        write_u32(out, 0xFFFF_FFFF)?;
    } else {
        write_u32(out, rec.offset as u32)?;
    }
    out.write_all(&rec.name)?;
    out.write_all(&extra)?;
    Ok(46 + rec.name.len() + extra.len())
}

fn write_zip64_eocd(
    count: u64,
    cd_size: u64,
    cd_offset: u64,
    out: &mut dyn Write,
) -> io::Result<()> {
    write_u32(out, ZIP64_EOCD_SIG)?;
    write_u64(out, 44)?;
    write_u16(out, 0x032d)?;
    write_u16(out, VERSION_ZIP64)?;
    write_u32(out, 0)?;
    write_u32(out, 0)?;
    write_u64(out, count)?;
    write_u64(out, count)?;
    write_u64(out, cd_size)?;
    write_u64(out, cd_offset)?;
    Ok(())
}

fn write_zip64_locator(zip64_eocd_offset: u64, out: &mut dyn Write) -> io::Result<()> {
    write_u32(out, ZIP64_LOCATOR_SIG)?;
    write_u32(out, 0)?;
    write_u64(out, zip64_eocd_offset)?;
    write_u32(out, 1)?;
    Ok(())
}

fn write_eocd(count: u64, cd_size: u64, cd_offset: u64, out: &mut dyn Write) -> io::Result<()> {
    write_u32(out, EOCD_SIG)?;
    write_u16(out, 0)?;
    write_u16(out, 0)?;
    write_u16(out, count.min(0xFFFF) as u16)?;
    write_u16(out, count.min(0xFFFF) as u16)?;
    write_u32(out, cd_size.min(ZIP64_LIMIT) as u32)?;
    write_u32(out, cd_offset.min(ZIP64_LIMIT) as u32)?;
    write_u16(out, 0)?;
    Ok(())
}

fn write_u16(out: &mut dyn Write, v: u16) -> io::Result<()> {
    out.write_all(&v.to_le_bytes())
}
fn write_u32(out: &mut dyn Write, v: u32) -> io::Result<()> {
    out.write_all(&v.to_le_bytes())
}
fn write_u64(out: &mut dyn Write, v: u64) -> io::Result<()> {
    out.write_all(&v.to_le_bytes())
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Convert unix seconds to DOS time/date (UTC; ZIP fields are 2-second units).
/// Clamp the timestamp into the representable 1980-01-01..2107-12-31 range
/// before decomposing so month/day always stay valid.
fn dos_datetime(secs: i64) -> (u16, u16) {
    let min_secs = days_from_civil(1980, 1, 1) * 86_400;
    let max_secs = days_from_civil(2108, 1, 1) * 86_400 - 1;
    let secs = secs.clamp(min_secs, max_secs);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, m, s) = (
        (rem / 3600) as u16,
        ((rem % 3600) / 60) as u16,
        (rem % 60) as u16,
    );
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u16;
    let mon = if mp < 10 { mp + 3 } else { mp - 9 } as u16;
    let y = if mon <= 2 { y + 1 } else { y } as u16;
    let time = (h << 11) | (m << 5) | (s / 2);
    let date = ((y - 1980) << 9) | (mon << 5) | d;
    (time, date)
}

struct Crc32 {
    value: u32,
}

impl Crc32 {
    fn new() -> Self {
        Self { value: 0xFFFF_FFFF }
    }
    fn update(&mut self, data: &[u8]) {
        let mut crc = self.value;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        self.value = crc;
    }
    fn finish(self) -> u32 {
        self.value ^ 0xFFFF_FFFF
    }
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut c = Crc32::new();
    c.update(data);
    c.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_or_oversized_entry_names_without_writing() {
        for name in [
            "bad\\name.txt".to_string(),
            "bad\nname.txt".to_string(),
            "bad\u{7f}name.txt".to_string(),
            "a".repeat(u16::MAX as usize + 1),
        ] {
            let entries = vec![ZipEntry::memory(name, b"data".to_vec(), 0)];
            let mut out = Vec::new();
            let err = ZipStream::new()
                .write_entries(&entries, -1, &mut out)
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            assert!(
                out.is_empty(),
                "invalid name must be rejected before writing"
            );
        }
        let max = "a".repeat(u16::MAX as usize);
        let entries = vec![ZipEntry::memory(max, Vec::new(), 0)];
        let mut out = Vec::new();
        ZipStream::new()
            .write_entries(&entries, -1, &mut out)
            .unwrap();
        assert!(!out.is_empty());
    }

    #[test]
    fn dos_datetime_clamps_without_invalid_dates() {
        // 2108-02-29 would be invalid if only the year were clamped to 2107.
        let secs = (days_from_civil(2108, 2, 29)) * 86_400;
        let (_, date) = dos_datetime(secs);
        assert_eq!(date, ((2107 - 1980) << 9) | (12 << 5) | 31);
        let (_, before) = dos_datetime(i64::MIN);
        assert_eq!(before, (1 << 5) | 1);
        let (time, date) = dos_datetime(days_from_civil(2024, 2, 29) * 86_400);
        assert_eq!((time, date), (0, ((2024 - 1980) << 9) | (2 << 5) | 29));
    }
}
