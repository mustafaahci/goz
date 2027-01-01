//! The order of a sort by type or kind.
//!
//! A file's type ("JPG File") is what the client's Windows calls its
//! extension, in the user's language and with the programs they installed,
//! which the daemon, running as another user, cannot ask. So the client
//! gives a label for each extension ([`Labels`]) and the matches are ordered
//! by it: folders first, then by label, then by name, labels compared folded
//! as names are. A descending sort is the exact reverse.

use core::cmp::Ordering;

use rustc_hash::FxHashMap;

use super::engine::sort_extension;
use crate::fold::fold;
use crate::proto::Labels;

/// [`Labels`] ready to order entries by.
#[derive(Debug, Default)]
pub struct LabelOrder {
    known: FxHashMap<Vec<u8>, Vec<u8>>,
    other: Option<(Vec<u8>, Vec<u8>)>,
    plain: Vec<u8>,
}

impl LabelOrder {
    pub fn new(labels: &Labels) -> LabelOrder {
        let folded = |s: &str| fold(s.as_bytes());
        LabelOrder {
            known: labels
                .by_extension
                .iter()
                .map(|(ext, label)| (folded(ext), folded(label)))
                .collect(),
            other: labels
                .other
                .as_ref()
                .map(|(before, after)| (folded(before), folded(after))),
            plain: folded(&labels.plain),
        }
    }

    /// The label of extension `ext`, in the parts it is made of.
    pub(super) fn label<'a>(&'a self, ext: &'a [u8]) -> [&'a [u8]; 3] {
        if let Some(label) = self.known.get(ext) {
            return [label, &[], &[]];
        }
        match &self.other {
            Some((before, after)) if !ext.is_empty() && !ext.contains(&b' ') => {
                [before, ext, after]
            }
            _ => [&self.plain, &[], &[]],
        }
    }

    /// Orders two extensions, `None` a folder's, by label alone.
    pub(super) fn cmp_extensions(&self, a: Option<&[u8]>, b: Option<&[u8]>) -> Ordering {
        match (a, b) {
            _ if a == b => Ordering::Equal,
            (Some(a), Some(b)) => {
                let bytes = |ext| self.label(ext).into_iter().flatten();
                bytes(a).cmp(bytes(b))
            }
            _ => a.is_some().cmp(&b.is_some()),
        }
    }

    /// What an entry sorts by, its label but for folders first: those of
    /// two entries compare as [`LabelOrder::cmp`] does.
    pub fn key(&self, folded_name: &[u8], is_dir: bool) -> Option<Vec<u8>> {
        extension(folded_name, is_dir).map(|ext| self.label(ext).concat())
    }

    /// Orders two entries, each its folded name and whether it is a folder,
    /// by label; those that tie go by name next. The daemon's merge of
    /// several volumes orders by this one function too.
    pub fn cmp(&self, a: (&[u8], bool), b: (&[u8], bool)) -> Ordering {
        self.cmp_extensions(extension(a.0, a.1), extension(b.0, b.1))
    }
}

/// The extension an entry's label goes by; `None` for a folder.
pub(super) fn extension(folded_name: &[u8], is_dir: bool) -> Option<&[u8]> {
    (!is_dir).then(|| sort_extension(folded_name, false))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Labels as Windows gives them: some of their own, the rest "XYZ File".
    pub(crate) fn types() -> Labels {
        Labels {
            by_extension: [
                ("txt", "Text Document"),
                ("docx", "Microsoft Word Document"),
                ("exe", "Application"),
                ("log", "Text Document"),
            ]
            .map(|(e, l)| (e.to_owned(), l.to_owned()))
            .to_vec(),
            other: Some((String::new(), " File".to_owned())),
            plain: "File".to_owned(),
        }
    }

    #[test]
    fn labels_order_folders_first_then_by_label() {
        let order = LabelOrder::new(&types());
        let names = [
            ("b.txt", false),
            ("folder.exe", true),
            ("x.zzz", false),
            ("a.b c", false),
            ("setup.exe", false),
            ("a.docx", false),
            ("readme", false),
            ("a.jpg", false),
            ("a.log", false),
        ];
        let mut sorted = names;
        sorted.sort_by(|a, b| {
            order
                .cmp((a.0.as_bytes(), a.1), (b.0.as_bytes(), b.1))
                .then_with(|| a.0.cmp(b.0))
        });
        for a in names {
            for b in names {
                let key = |n: (&str, bool)| order.key(n.0.as_bytes(), n.1);
                let entry = |n: (&'static str, bool)| (n.0.as_bytes(), n.1);
                assert_eq!(key(a).cmp(&key(b)), order.cmp(entry(a), entry(b)));
            }
        }
        // Application, File (no extension, or one Windows takes for none),
        // JPG File, Microsoft Word Document, Text Document, ZZZ File.
        assert_eq!(
            sorted.map(|(n, _)| n),
            [
                "folder.exe",
                "setup.exe",
                "a.b c",
                "readme",
                "a.jpg",
                "a.docx",
                "a.log",
                "b.txt",
                "x.zzz",
            ]
        );
    }

    #[test]
    fn without_labels_only_folders_are_told_apart() {
        let order = LabelOrder::default();
        assert_eq!(
            order.cmp((b"a.txt", false), (b"b.exe", false)),
            Ordering::Equal
        );
        assert_eq!(order.cmp((b"z", true), (b"b.exe", false)), Ordering::Less);
    }

    #[test]
    fn a_label_is_compared_whole_whatever_its_parts() {
        let labels = Labels {
            by_extension: vec![("b".into(), "Ab File".into())],
            other: Some(("A".into(), " File".into())),
            plain: String::new(),
        };
        let order = LabelOrder::new(&labels);
        // "Ab File" given whole against "A" + "c" + " File", and equal
        // against itself made of parts.
        assert_eq!(order.cmp((b"x.b", false), (b"x.c", false)), Ordering::Less);
        assert_eq!(order.cmp((b"x.a", false), (b"x.b", false)), Ordering::Less);
        assert_eq!(order.label(b"c").concat(), b"ac file");
    }
}
