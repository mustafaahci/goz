//! `ReadDirectoryChangesW` output-buffer parsing (pure bytes).
//!
//! A volume without a USN journal is followed through folder change
//! notifications. [`parse`] turns one buffer of `FILE_NOTIFY_INFORMATION`
//! records into [`Change`]s, paths relative to the watched folder. A record
//! says which name changed and how, and carries no file id, size or date:
//! `ReadDirectoryChangesExW`, which would, is refused on FAT and exFAT.
//!
//! See [`FILE_NOTIFY_INFORMATION`](https://learn.microsoft.com/windows/win32/api/winnt/ns-winnt-file_notify_information).

use crate::types::MAX_NAME_UTF16_BYTES;
use crate::wtf8;

/// `NextEntryOffset`, `Action` and `FileNameLength`; the name follows.
const HEADER_BYTES: usize = 12;

/// What happened to a name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Added,
    Removed,
    Modified,
    /// The old name of a rename; the new one is the next record.
    RenamedOld,
    RenamedNew,
}

/// One changed name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub action: Action,
    /// Path from the watched folder, WTF-8, `\` between components, none of
    /// them empty.
    pub path: Vec<u8>,
}

/// Why a buffer does not parse. What it held is lost, so the caller treats it
/// as an overflow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NotifyError {
    #[error("change record at {0} runs past the buffer")]
    Truncated(usize),
    #[error("change record at {0} has a misplaced successor")]
    BadOffset(usize),
    #[error("change record at {0} has an invalid path")]
    BadPath(usize),
}

/// Reads every record of `buf`, in order.
pub fn parse(buf: &[u8]) -> Result<Vec<Change>, NotifyError> {
    let mut out = Vec::new();
    let mut at = 0;
    let mut units = Vec::new();
    loop {
        let rest = buf.get(at..).ok_or(NotifyError::Truncated(at))?;
        let (header, tail) = rest
            .split_at_checked(HEADER_BYTES)
            .ok_or(NotifyError::Truncated(at))?;
        let field = |i: usize| {
            u32::from_le_bytes([header[i], header[i + 1], header[i + 2], header[i + 3]]) as usize
        };
        let (next, action, name_bytes) = (field(0), field(4), field(8));
        let name = tail.get(..name_bytes).ok_or(NotifyError::Truncated(at))?;
        units.clear();
        units.extend(
            name.as_chunks::<2>()
                .0
                .iter()
                .map(|&pair| u16::from_le_bytes(pair)),
        );
        if !name_bytes.is_multiple_of(2) || !valid_path(&units) {
            return Err(NotifyError::BadPath(at));
        }
        let mut path = Vec::with_capacity(units.len());
        wtf8::from_utf16(&units, &mut path);
        out.push(Change {
            action: match action {
                1 => Action::Added,
                2 => Action::Removed,
                4 => Action::RenamedOld,
                5 => Action::RenamedNew,
                // An action this list does not know still names a folder to
                // look at again.
                _ => Action::Modified,
            },
            path,
        });
        if next == 0 {
            return Ok(out);
        }
        // Records are DWORD aligned and never overlap, so each step moves on.
        if !next.is_multiple_of(4) || next < HEADER_BYTES + name_bytes {
            return Err(NotifyError::BadOffset(at));
        }
        at += next;
    }
}

/// Whether every component is one a name in the index can equal: not empty,
/// no NUL (which separates names in the arena), no longer than a name gets.
fn valid_path(units: &[u16]) -> bool {
    units.split(|&u| u == u16::from(b'\\')).all(|part| {
        !part.is_empty() && !part.contains(&0) && part.len() * 2 <= MAX_NAME_UTF16_BYTES
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn encode(records: &[(u32, Vec<u16>)]) -> Vec<u8> {
        let mut buf = Vec::new();
        for (i, (action, name)) in records.iter().enumerate() {
            let len = HEADER_BYTES + name.len() * 2;
            let next = if i + 1 == records.len() {
                0
            } else {
                len.next_multiple_of(4)
            };
            buf.extend((next as u32).to_le_bytes());
            buf.extend(action.to_le_bytes());
            buf.extend((name.len() as u32 * 2).to_le_bytes());
            buf.extend(name.iter().flat_map(|u| u.to_le_bytes()));
            buf.resize(buf.len().next_multiple_of(4), 0);
        }
        buf
    }

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn reads_every_action_in_order() {
        let names = ["a", "dir\\b.txt", "çalışma\\ß", "old", "new", "later"];
        let records: Vec<_> = (1..).zip(names).map(|(a, n)| (a, utf16(n))).collect();
        let got = parse(&encode(&records)).unwrap();
        let actions: Vec<_> = got.iter().map(|c| c.action).collect();
        use Action::*;
        assert_eq!(
            actions,
            [Added, Removed, Modified, RenamedOld, RenamedNew, Modified]
        );
        let paths: Vec<_> = got.iter().map(|c| c.path.as_slice()).collect();
        assert_eq!(paths, names.map(str::as_bytes));
    }

    #[test]
    fn an_unpaired_surrogate_survives() {
        let name = vec![u16::from(b'x'), 0xD800];
        let got = parse(&encode(&[(1, name.clone())])).unwrap();
        assert_eq!(wtf8::to_utf16(&got[0].path), name);
    }

    #[test]
    fn a_broken_buffer_is_an_error() {
        let good = encode(&[(1, utf16("one")), (2, utf16("two"))]);
        assert_eq!(parse(&[]), Err(NotifyError::Truncated(0)));
        assert_eq!(
            parse(&good[..good.len() - 4]),
            Err(NotifyError::Truncated(20))
        );
        for (next, want) in [
            (4u32, NotifyError::BadOffset(0)),
            (21, NotifyError::BadOffset(0)),
            (4000, NotifyError::Truncated(4000)),
        ] {
            let mut bad = good.clone();
            bad[..4].copy_from_slice(&next.to_le_bytes());
            assert_eq!(parse(&bad), Err(want));
        }
        for name in ["", "\\a", "a\\\\b", "a\\", "a\0b", &"x".repeat(256)] {
            let got = parse(&encode(&[(1, utf16(name))]));
            assert_eq!(got, Err(NotifyError::BadPath(0)), "{name:?}");
        }
    }

    proptest! {
        #[test]
        fn any_bytes_end(buf in prop::collection::vec(any::<u8>(), 0..400)) {
            let _ = parse(&buf);
        }
    }
}
