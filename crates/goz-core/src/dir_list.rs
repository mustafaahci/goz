//! Folder listing output-buffer parsing (pure bytes).
//!
//! [`parse`] turns one buffer of `FILE_DIRECTORY_INFORMATION` records into
//! [`ListedEntry`]s: what `FindNextFileW` says of the same files.
//!
//! See [`FILE_DIRECTORY_INFORMATION`](https://learn.microsoft.com/windows-hardware/drivers/ddi/ntifs/ns-ntifs-_file_directory_information).

use crate::index::{ListedEntry, StatInfo};
use crate::wtf8;

/// Everything up to the name.
const HEADER_BYTES: usize = 64;

/// Why a buffer does not parse. The folder counts as not read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DirListError {
    #[error("folder record at {0} runs past the buffer")]
    Truncated(usize),
    #[error("folder record at {0} has a misplaced successor")]
    BadOffset(usize),
    #[error("folder record at {0} has an invalid name")]
    BadName(usize),
}

/// Adds every record of `buf` to `out`, but for the folder itself and the one
/// above it.
pub fn parse(buf: &[u8], out: &mut Vec<ListedEntry>) -> Result<(), DirListError> {
    let mut at = 0;
    let mut units = Vec::new();
    loop {
        let rest = buf.get(at..).ok_or(DirListError::Truncated(at))?;
        let (header, tail) = rest
            .split_first_chunk::<HEADER_BYTES>()
            .ok_or(DirListError::Truncated(at))?;
        let int = |i: usize| i64::from_le_bytes(core::array::from_fn(|b| header[i + b]));
        let dword = |i: usize| u32::from_le_bytes(core::array::from_fn(|b| header[i + b]));
        let (next, name_bytes) = (dword(0) as usize, dword(60) as usize);
        let name = tail.get(..name_bytes).ok_or(DirListError::Truncated(at))?;
        if name.is_empty() || !name_bytes.is_multiple_of(2) {
            return Err(DirListError::BadName(at));
        }
        if name != b".\0" && name != b".\0.\0" {
            units.clear();
            units.extend(name.as_chunks().0.iter().map(|&u| u16::from_le_bytes(u)));
            let mut name = Vec::with_capacity(units.len());
            wtf8::from_utf16(&units, &mut name);
            out.push(ListedEntry {
                name_lossy: std::str::from_utf8(&name).is_err(),
                name,
                stat: StatInfo {
                    ctime: int(8),
                    atime: int(16),
                    mtime: int(24),
                    size: int(40) as u64,
                    attributes: dword(56),
                },
            });
        }
        if next == 0 {
            return Ok(());
        }
        // Records are aligned to 8 bytes and never overlap, so each step
        // moves on.
        if !next.is_multiple_of(8) || next < HEADER_BYTES + name_bytes {
            return Err(DirListError::BadOffset(at));
        }
        at += next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn encode(names: &[Vec<u16>]) -> Vec<u8> {
        let mut buf = Vec::new();
        for (i, name) in names.iter().enumerate() {
            let len = HEADER_BYTES + name.len() * 2;
            let next = if i + 1 == names.len() {
                0
            } else {
                len.next_multiple_of(8)
            };
            let start = buf.len();
            buf.extend((next as u32).to_le_bytes());
            buf.extend(7u32.to_le_bytes()); // FileIndex
            for n in 1..=6 {
                buf.extend((n * 100 + i as i64).to_le_bytes());
            }
            buf.extend(0x20u32.to_le_bytes());
            buf.extend((name.len() as u32 * 2).to_le_bytes());
            buf.extend(name.iter().flat_map(|u| u.to_le_bytes()));
            buf.resize(start + next.max(len), 0);
        }
        buf
    }

    fn names(names: &[&str]) -> Vec<Vec<u16>> {
        names.iter().map(|n| n.encode_utf16().collect()).collect()
    }

    fn read(buf: &[u8]) -> Result<Vec<ListedEntry>, DirListError> {
        let mut out = Vec::new();
        parse(buf, &mut out).map(|()| out)
    }

    #[test]
    fn every_field_is_read_and_the_dots_are_not() {
        let mut all = names(&[".", "..", "çalışma.txt", "...", ".a"]);
        all.push(vec![0x61, 0xD800]);
        let got = read(&encode(&all)).unwrap();
        let text: Vec<_> = got
            .iter()
            .map(|e| String::from_utf8_lossy(&e.name).into_owned())
            .collect();
        assert_eq!(text[..3], ["çalışma.txt", "...", ".a"]);
        assert!(got[3].name_lossy && !got[0].name_lossy);
        assert_eq!(wtf8::to_utf16(&got[3].name), all[5]);
        let stat = got[0].stat;
        assert_eq!((stat.ctime, stat.atime, stat.mtime), (102, 202, 302));
        assert_eq!((stat.size, stat.attributes), (502, 0x20));
    }

    #[test]
    fn what_does_not_fit_is_an_error() {
        let good = encode(&names(&["abc", "d"]));
        assert_eq!(read(&good).unwrap().len(), 2);
        assert_eq!(read(&[]).unwrap_err(), DirListError::Truncated(0));
        let last = good.len() - 1;
        assert_eq!(
            read(&good[..last]).unwrap_err(),
            DirListError::Truncated(72)
        );
        for (at, value, error) in [
            (0, 60, DirListError::BadOffset(0)),
            (0, 76, DirListError::BadOffset(0)),
            (0, 800, DirListError::Truncated(800)),
            (60, 0, DirListError::BadName(0)),
            (60, 5, DirListError::BadName(0)),
            (60, 900, DirListError::Truncated(0)),
        ] {
            let mut bad = good.clone();
            bad[at..at + 4].copy_from_slice(&u32::to_le_bytes(value));
            assert_eq!(read(&bad).unwrap_err(), error, "{at} {value}");
        }
    }

    proptest! {
        #[test]
        fn any_bytes_end(buf in proptest::collection::vec(any::<u8>(), 0..400)) {
            let _ = read(&buf);
        }
    }
}
