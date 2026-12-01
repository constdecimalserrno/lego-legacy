//! The pressing's own archive.
//!
//! An InstallShield cabinet: a header file naming what is inside, and one or
//! more data files holding it. A title's data lives in here rather than loose
//! on the disc, so the declared install tree reads it from here.
//!
//! Two versions are on the roster. Rock Raiders ships version 5, whose header
//! ends in a table of per-file offsets. Alpha Team ships version 6, whose file
//! descriptors are a flat array and whose data is split across two volumes
//! (#52). They share the common header, the cabinet descriptor and the way the
//! bytes are compressed; everything between differs.
//!
//! Everything below was measured against the pressings themselves, because the
//! format has no specification anyone published.

use crate::inflate::inflate;
use crate::pe::{u16_at, u32_at};
use std::fmt;

/// What the header turned out not to be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CabinetError {
    NotACabinet,
    /// A cabinet of a version this reader has not been taught.
    UnknownVersion(u32),
    Truncated(&'static str),
    /// A size or an offset past four gigabytes, which nothing on this roster
    /// has and this reader would silently truncate.
    TooBig,
    /// An entry compressed a way this reader does not know.
    UnknownCompression {
        name: String,
        flags: u16,
    },
    /// The entry's own data would not decompress, or not to the size its
    /// header gives.
    Corrupt {
        name: String,
        why: String,
    },
    /// The entry is not in the cabinet at all.
    NotInCabinet {
        name: String,
    },
}

impl fmt::Display for CabinetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotACabinet => write!(f, "not an InstallShield cabinet"),
            Self::UnknownVersion(major) => write!(
                f,
                "an InstallShield {major} cabinet, and this reader has been taught 5 and 6; \
                 reading it as a version it is not would hand back wrong bytes"
            ),
            Self::Truncated(what) => write!(f, "the cabinet header ends inside its {what}"),
            Self::TooBig => write!(
                f,
                "the header carries a size or an offset past four gigabytes, which this reader \
                 would have to truncate"
            ),
            Self::UnknownCompression { name, flags } => write!(
                f,
                "{name} is stored with flags {flags:#06x}, which this reader has not been \
                 taught; handing back wrong bytes would be worse than stopping"
            ),
            Self::Corrupt { name, why } => write!(f, "{name} would not decompress: {why}"),
            Self::NotInCabinet { name } => {
                write!(f, "{name} is named by the header but is not in the cabinet")
            }
        }
    }
}

impl std::error::Error for CabinetError {}

/// One file the cabinet's header names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    /// The directory the installer would have put it in, as the header spells
    /// it.
    pub directory: String,
    /// How big it is once unpacked.
    pub expanded: u32,
    /// How much room it takes in the cabinet.
    pub compressed: u32,
    /// Where its data starts in the cabinet.
    pub offset: u32,
    /// Bit two says it is compressed; an entry with none of these set is not
    /// in the cabinet and sits loose on the disc instead.
    pub flags: u16,
    /// Which of the cabinet's data files holds it, counting from one. A
    /// version 5 cabinet on this roster has one; Alpha Team's has two.
    pub volume: u16,
}

impl Entry {
    /// Whether this entry's bytes are in the cabinet at all.
    #[must_use]
    pub fn in_cabinet(&self) -> bool {
        self.flags & 4 != 0 && self.offset != 0
    }

    /// The path the installer would have written it to, under a root.
    #[must_use]
    pub fn guest_path(&self, root: &str) -> String {
        if self.directory.is_empty() {
            format!("{root}\\{}", self.name)
        } else {
            format!(
                "{root}\\{}\\{}",
                self.directory.replace('/', "\\"),
                self.name
            )
        }
    }
}

/// A cabinet's header, read.
pub struct Cabinet {
    entries: Vec<Entry>,
}

/// A version 6 size or offset, which the header writes as sixty-four bits.
///
/// Nothing on this roster needs the top half — the largest entry anywhere is
/// Alpha Team's 126 MB `Ambient.pac` — but a cabinet that did would be read
/// wrong rather than refused, so the top half is checked rather than dropped.
fn u64_at(b: &[u8], at: usize) -> Option<u32> {
    let low = u32_at(b, at)?;
    if u32_at(b, at + 4)? == 0 {
        Some(low)
    } else {
        None
    }
}

/// How far apart two version 6 file descriptors are, which is how that version
/// finds them at all: they are an array rather than a table of offsets.
const DESCRIPTOR6: usize = 0x57;

/// InstallShield 5.0's common-header version word: zero in the major nibble
/// (`bits 12..16`), while its descriptor table, file descriptors, and chunked
/// DEFLATE layout match InstallShield 5.5 (`0x0100_5201`) (#446).
const VERSION_IS50: u32 = 0x0100_0004;

/// Map the InstallShield common-header version word to its major format.
const fn major_version(version: u32) -> u32 {
    if version == VERSION_IS50 {
        5
    } else {
        (version >> 12) & 0xf
    }
}

impl Cabinet {
    /// Read the embedded header prefix out of a single-file InstallShield
    /// cabinet on `iso` without loading the whole archive into memory (#446).
    ///
    /// # Errors
    /// When the file cannot be read from `iso`, is not an InstallShield 5 or 6
    /// cabinet, or its common header, cabinet descriptor, or file table is
    /// truncated or overflows four gigabytes.
    pub fn read_embedded_header(
        iso: &mut crate::disc::Iso,
        path: &str,
    ) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let (_, file_len) = iso.lies(path)?;
        let common = iso.read_range(path, 0, 0x18)?;
        if common.get(..4) != Some(b"ISc(") {
            return Err(CabinetError::NotACabinet.into());
        }
        let version = u32_at(&common, 0x04).ok_or(CabinetError::Truncated("common header"))?;
        let major = major_version(version);
        if major != 5 && major != 6 {
            return Err(CabinetError::UnknownVersion(major).into());
        }
        let desc_off = u32_at(&common, 0x0c).ok_or(CabinetError::Truncated("common header"))?;
        let desc_size = u32_at(&common, 0x10).ok_or(CabinetError::Truncated("common header"))?;
        let min_desc: u32 = if major == 6 { 0x30 } else { 0x2c };
        let desc_min_end = desc_off.checked_add(min_desc).ok_or(CabinetError::TooBig)?;
        if desc_min_end > file_len {
            return Err(CabinetError::Truncated("descriptor").into());
        }

        let desc = iso.read_range(path, desc_off, min_desc as usize)?;
        if desc.len() < min_desc as usize {
            return Err(CabinetError::Truncated("descriptor").into());
        }
        let ft_off_rel = u32_at(&desc, 0x0c).ok_or(CabinetError::Truncated("descriptor"))?;
        let ft_size = u32_at(&desc, 0x14).ok_or(CabinetError::Truncated("descriptor"))?;
        let desc_end = desc_off
            .checked_add(desc_size)
            .ok_or(CabinetError::TooBig)?;
        let ft_end = desc_off
            .checked_add(ft_off_rel)
            .and_then(|table| table.checked_add(ft_size))
            .ok_or(CabinetError::TooBig)?;
        let header_len = desc_end.max(ft_end).max(desc_min_end);
        if header_len > file_len {
            return Err(CabinetError::Truncated("embedded header").into());
        }

        let header = iso.read_range(path, 0, header_len as usize)?;
        if header.len() < header_len as usize {
            return Err(CabinetError::Truncated("embedded header").into());
        }
        Ok(header)
    }

    /// Read a cabinet's header.
    ///
    /// # Errors
    /// When the bytes are not an InstallShield 5 or 6 header.
    pub fn open(header: &[u8]) -> Result<Self, CabinetError> {
        if header.get(..4) != Some(b"ISc(") {
            return Err(CabinetError::NotACabinet);
        }
        // The version word's shape: IS 5.5 (`0x01005201`) and IS 6.x
        // (`0x0100600c`) carry the major digit in bits 12..16; IS 5.0
        // (`0x01000004`) uses the same version 5 layout with zero there (#446).
        let version = u32_at(header, 0x04).ok_or(CabinetError::Truncated("common header"))?;
        let major = major_version(version);
        if major != 5 && major != 6 {
            return Err(CabinetError::UnknownVersion(major));
        }
        let descriptor =
            u32_at(header, 0x0c).ok_or(CabinetError::Truncated("common header"))? as usize;
        let ft_off_at = descriptor
            .checked_add(0x0c)
            .ok_or(CabinetError::Truncated("descriptor"))?;
        let table = descriptor
            .checked_add(
                u32_at(header, ft_off_at).ok_or(CabinetError::Truncated("descriptor"))? as usize,
            )
            .ok_or(CabinetError::Truncated("descriptor"))?;
        let dirs_at = descriptor
            .checked_add(0x1c)
            .ok_or(CabinetError::Truncated("descriptor"))?;
        let directories =
            u32_at(header, dirs_at).ok_or(CabinetError::Truncated("descriptor"))? as usize;
        let files_at = descriptor
            .checked_add(0x28)
            .ok_or(CabinetError::Truncated("descriptor"))?;
        let files = u32_at(header, files_at).ok_or(CabinetError::Truncated("descriptor"))? as usize;

        // A NUL-terminated name, at an offset measured from the table.
        let name_at = |offset: usize| -> String {
            let start = table.saturating_add(offset);
            let end = header[start.min(header.len())..]
                .iter()
                .position(|b| *b == 0)
                .map_or(header.len(), |n| start + n);
            String::from_utf8_lossy(header.get(start..end).unwrap_or(&[])).into_owned()
        };

        // The table is one offset per directory, then — in version 5 — one per
        // file.
        let offset_of = |index: usize| -> Option<usize> {
            let at = index.checked_mul(4).and_then(|o| table.checked_add(o))?;
            u32_at(header, at).map(|o| o as usize)
        };

        let min_stride = if major == 6 { DESCRIPTOR6 } else { 4 };
        let mut entries = Vec::with_capacity(files.min(header.len() / min_stride));
        match major {
            5 => {
                for i in 0..files {
                    let Some(at) = directories
                        .checked_add(i)
                        .and_then(offset_of)
                        .and_then(|o| table.checked_add(o))
                    else {
                        break;
                    };
                    let Some(name_offset) = u32_at(header, at) else {
                        break;
                    };
                    let flags = u16_at(header, at + 8).unwrap_or(0);
                    let name = name_at(name_offset as usize);
                    // InstallShield 5.0 writes `FILE_INVALID` (`0x0008`) empty-name
                    // directory placeholders; skip them so phantom directory keys
                    // never enter `Cabinet::entries()` or the install tree (#446).
                    if flags == 0x0008 && name.is_empty() {
                        continue;
                    }
                    let directory_index = u32_at(header, at + 4).unwrap_or(0) as usize;
                    let directory = offset_of(directory_index).map_or_else(String::new, name_at);
                    entries.push(Entry {
                        name,
                        directory,
                        flags,
                        expanded: u32_at(header, at + 0x0a).unwrap_or(0),
                        compressed: u32_at(header, at + 0x0e).unwrap_or(0),
                        offset: u32_at(header, at + 0x26).unwrap_or(0),
                        // Every version 5 cabinet on this roster is single-volume
                        // (`DATA1.CAB`), and nothing here reads a volume it was not
                        // told about.
                        volume: 1,
                    });
                }
            }
            // Version 6 drops the per-file offsets and lays the descriptors out
            // as a flat array of their own, at a second offset the cabinet
            // descriptor carries.
            6 => {
                let second_at = descriptor
                    .checked_add(0x2c)
                    .ok_or(CabinetError::Truncated("descriptor"))?;
                let second = u32_at(header, second_at)
                    .ok_or(CabinetError::Truncated("descriptor"))?
                    as usize;
                for i in 0..files {
                    let Some(at) = i
                        .checked_mul(DESCRIPTOR6)
                        .and_then(|o| table.checked_add(second)?.checked_add(o))
                    else {
                        break;
                    };
                    let Some(name_offset) = at.checked_add(0x3a).and_then(|o| u32_at(header, o))
                    else {
                        break;
                    };
                    let directory_index = u16_at(header, at + 0x3e).unwrap_or(0) as usize;
                    let directory = offset_of(directory_index).map_or_else(String::new, name_at);
                    entries.push(Entry {
                        name: name_at(name_offset as usize),
                        directory,
                        flags: u16_at(header, at).unwrap_or(0),
                        expanded: u64_at(header, at + 0x02).ok_or(CabinetError::TooBig)?,
                        compressed: u64_at(header, at + 0x0a).ok_or(CabinetError::TooBig)?,
                        offset: u64_at(header, at + 0x12).ok_or(CabinetError::TooBig)?,
                        volume: u16_at(header, at + 0x55).unwrap_or(1),
                    });
                }
            }
            _ => return Err(CabinetError::UnknownVersion(major)),
        }
        Ok(Self { entries })
    }

    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Find an entry by the name the header gives it.
    #[must_use]
    pub fn find(&self, name: &str) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|e| e.name.eq_ignore_ascii_case(name))
    }

    /// Unpack one entry from the cabinet's data.
    ///
    /// The data is a run of chunks, each a two-byte length and then that many
    /// bytes of a complete DEFLATE stream. Measured, not documented: treating
    /// the whole run as one stream fails after the first chunk.
    ///
    /// `data` is the entry's own span out of the cabinet, so a run reads the
    /// bytes it needs rather than the whole archive.
    ///
    /// # Errors
    /// When the entry is not in the cabinet, is stored a way this reader does
    /// not know, or will not decompress to the size its header gives.
    pub fn unpack(&self, entry: &Entry, data: &[u8]) -> Result<Vec<u8>, CabinetError> {
        if !entry.in_cabinet() {
            return Err(CabinetError::NotInCabinet {
                name: entry.name.clone(),
            });
        }
        // A header may name a file it holds no bytes for: version 6 cabinets
        // carry placeholders the installer would have filled in, and Alpha
        // Team's has seven of them. An empty file is what they are, and that
        // is not a compression scheme to guess at. One whose header gives it
        // bytes it does not hold comes to the wrong size below (#169).
        if entry.compressed == 0 && entry.expanded == 0 {
            return Ok(Vec::new());
        }
        if entry.flags & !0x0004 != 0 {
            return Err(CabinetError::UnknownCompression {
                name: entry.name.clone(),
                flags: entry.flags,
            });
        }

        let mut out = Vec::with_capacity(entry.expanded as usize);
        let mut at = 0;
        let end = (entry.compressed as usize).min(data.len());
        while at < end {
            let len = u16_at(data, at).ok_or_else(|| CabinetError::Corrupt {
                name: entry.name.clone(),
                why: "the cabinet ends inside a chunk's length".to_owned(),
            })? as usize;
            at += 2;
            let chunk = data
                .get(at..at + len)
                .ok_or_else(|| CabinetError::Corrupt {
                    name: entry.name.clone(),
                    why: "the cabinet ends inside a chunk".to_owned(),
                })?;
            let bytes = inflate(chunk).map_err(|e| CabinetError::Corrupt {
                name: entry.name.clone(),
                why: e.to_string(),
            })?;
            out.extend_from_slice(&bytes);
            at += len;
        }
        // Chunks that each inflate are still damage when together they come
        // to another size than the header's (#169).
        if out.len() != entry.expanded as usize {
            return Err(CabinetError::Corrupt {
                name: entry.name.clone(),
                why: format!(
                    "it unpacks to {} bytes, and the header says {}",
                    out.len(),
                    entry.expanded
                ),
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a synthetic single-file IS5 cabinet (`header` + compressed payload)
    /// with the given version word and file entries `(name, dir_idx, flags, payload)`.
    fn build_is5_single_cabinet(
        version: u32,
        dirs: &[&str],
        files: &[(&str, u32, u16, Option<&[u8]>)],
    ) -> Vec<u8> {
        let desc_off: usize = 0x200;
        let ft_off_rel: usize = 0x40;
        let table = desc_off + ft_off_rel;
        let offsets_len = (dirs.len() + files.len()) * 4;
        let descs_rel = offsets_len;
        let strings_rel = descs_rel + files.len() * 0x30;

        // Lay out NUL-terminated directory and file names in the string pool.
        let mut strings = Vec::new();
        let mut dir_name_offs = Vec::with_capacity(dirs.len());
        for d in dirs {
            dir_name_offs.push(strings_rel + strings.len());
            strings.extend_from_slice(d.as_bytes());
            strings.push(0);
        }
        let mut file_name_offs = Vec::with_capacity(files.len());
        for (name, _, _, _) in files {
            file_name_offs.push(strings_rel + strings.len());
            strings.extend_from_slice(name.as_bytes());
            strings.push(0);
        }

        let ft_size = strings_rel + strings.len();
        let header_end = table + ft_size;
        let data_start = header_end + 16;

        let mut cab = vec![0u8; data_start];
        let put_u32 = |buf: &mut [u8], at: usize, v: u32| {
            buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
        };
        let put_u16 = |buf: &mut [u8], at: usize, v: u16| {
            buf[at..at + 2].copy_from_slice(&v.to_le_bytes());
        };

        cab[..4].copy_from_slice(b"ISc(");
        put_u32(&mut cab, 0x04, version);
        put_u32(&mut cab, 0x0c, desc_off as u32);
        put_u32(&mut cab, 0x10, (ft_off_rel + 0x10) as u32);
        put_u32(&mut cab, 0x14, data_start as u32);

        put_u32(&mut cab, desc_off + 0x0c, ft_off_rel as u32);
        put_u32(&mut cab, desc_off + 0x14, ft_size as u32);
        put_u32(&mut cab, desc_off + 0x1c, dirs.len() as u32);
        put_u32(&mut cab, desc_off + 0x28, files.len() as u32);

        for (i, &name_off) in dir_name_offs.iter().enumerate() {
            put_u32(&mut cab, table + i * 4, name_off as u32);
        }
        cab[table + strings_rel..table + strings_rel + strings.len()].copy_from_slice(&strings);

        for (i, &(_, dir_idx, flags, payload)) in files.iter().enumerate() {
            let entry_rel = descs_rel + i * 0x30;
            put_u32(&mut cab, table + (dirs.len() + i) * 4, entry_rel as u32);
            let at = table + entry_rel;
            put_u32(&mut cab, at, file_name_offs[i] as u32);
            put_u32(&mut cab, at + 4, dir_idx);
            put_u16(&mut cab, at + 8, flags);
            if let Some(raw) = payload {
                let offset = cab.len() as u32;
                // Stored RFC 1951 deflate block wrapped in IS5 u16 chunk length.
                let len = raw.len() as u16;
                let nlen = !len;
                let mut block = Vec::with_capacity(5 + raw.len());
                block.push(1);
                block.extend_from_slice(&len.to_le_bytes());
                block.extend_from_slice(&nlen.to_le_bytes());
                block.extend_from_slice(raw);
                cab.extend_from_slice(&(block.len() as u16).to_le_bytes());
                cab.extend_from_slice(&block);
                let compressed = (cab.len() as u32) - offset;
                put_u32(&mut cab, at + 0x0a, raw.len() as u32);
                put_u32(&mut cab, at + 0x0e, compressed);
                put_u32(&mut cab, at + 0x26, offset);
            }
        }
        cab
    }

    #[test]
    fn is50_version_0x01000004_parses_and_skips_empty_file_invalid_placeholders() {
        let cab_bytes = build_is5_single_cabinet(
            0x0100_0004,
            &["", "res", "empty_dir"],
            &[
                ("_msr.exe", 0, 0x0004, Some(b"MZhello")),
                ("", 0, 0x0008, None),
                ("", 2, 0x0008, None),
                ("ART0001.RFD", 1, 0x0004, Some(b"RFD!")),
                // A non-empty name with flags 0x0008 is NOT silently dropped.
                ("named_invalid.dat", 0, 0x0008, None),
            ],
        );
        let cab = Cabinet::open(&cab_bytes).expect("IS5.0 0x0100_0004 header opens");
        assert_eq!(
            cab.entries().len(),
            3,
            "only the 2 empty 0x0008 slots are skipped"
        );
        assert!(
            cab.entries().iter().all(|e| !e.name.is_empty()),
            "no empty-name placeholders remain"
        );

        let exe = cab.find("_msr.exe").expect("exe entry present");
        assert!(exe.in_cabinet());
        assert_eq!(exe.guest_path("C:\\GAME"), "C:\\GAME\\_msr.exe");
        let unpacked = cab
            .unpack(
                exe,
                &cab_bytes[exe.offset as usize..][..exe.compressed as usize],
            )
            .expect("exe unpacks");
        assert_eq!(unpacked, b"MZhello");

        let rfd = cab.find("ART0001.RFD").expect("res entry present");
        assert_eq!(rfd.guest_path("C:\\GAME"), "C:\\GAME\\res\\ART0001.RFD");

        let named_invalid = cab
            .find("named_invalid.dat")
            .expect("named 0x0008 entry is preserved");
        assert!(!named_invalid.in_cabinet());
    }

    #[test]
    fn unknown_zero_nibble_version_other_than_is50_is_still_refused() {
        let cab_bytes = build_is5_single_cabinet(0x0100_0000, &[""], &[]);
        assert_eq!(
            Cabinet::open(&cab_bytes).err(),
            Some(CabinetError::UnknownVersion(0))
        );
    }

    #[test]
    fn open_handles_u32_max_file_count_on_small_is50_header_without_panicking() {
        let mut cab_bytes =
            build_is5_single_cabinet(0x0100_0004, &[""], &[("ok.bin", 0, 0x0004, Some(b"ok"))]);
        cab_bytes[0x200 + 0x28..0x200 + 0x2c].copy_from_slice(&u32::MAX.to_le_bytes());

        let cab = Cabinet::open(&cab_bytes)
            .expect("malformed u32::MAX file count returns cleanly without OOM or panic");
        assert!(
            cab.entries().len() <= cab_bytes.len() / 4,
            "entries stay bounded by the header size"
        );
    }
}
