//! Picking a folder's view from what it holds, like File Explorer's folder types.
//!
//! File Explorer gives every folder a type (General items, Documents, Pictures, Music, Videos)
//! and shows Pictures and Videos folders as large icons. The type comes from, in order:
//!
//! 1. "Optimize this folder for" on the folder's Customize tab, saved in its `desktop.ini` as
//!    `[ViewState] FolderType=` ([`from_desktop_ini`]);
//! 2. the Pictures and Videos known folders;
//! 3. otherwise the files in it ([`from_entries`]): mostly pictures or videos makes it a Pictures
//!    or Videos folder.
//!
//! Only folders with no view remembered for them get this (a view the user picked always wins),
//! and Arke only switches to Icons for pictures and videos; every other type keeps the default
//! view from Settings.

use arke_core::filetype::{FileKind, kind_for_extension};
use arke_core::{Entry, EntryKind};

/// A File Explorer folder type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FolderType {
    Generic,
    Documents,
    Pictures,
    Music,
    Videos,
}

impl FolderType {
    /// Whether File Explorer shows this type as large icons (thumbnails).
    pub(crate) const fn wants_icons(self) -> bool {
        matches!(self, Self::Pictures | Self::Videos)
    }

    /// A `FolderType=` value: a name (`Pictures`, also the older `Photos`, `MusicIcons`, …) or
    /// the folder type's GUID.
    fn parse(value: &str) -> Option<Self> {
        let v = value
            .trim()
            .trim_matches(|c| c == '{' || c == '}')
            .to_ascii_lowercase();
        Some(match v.as_str() {
            "b3690e58-e961-423b-b687-386ebfd83239" => Self::Pictures,
            "5fa96407-7e77-483c-ac93-691d05850de8" => Self::Videos,
            "94d6ddcc-4a68-4175-a374-bd584a510b78" => Self::Music,
            "7d49d726-3c21-4f05-99aa-fdc2c9474656" => Self::Documents,
            "5c4f28b5-f869-4e84-8e60-f11db97c5cc7" => Self::Generic,
            _ if v.contains("pic") || v.contains("photo") => Self::Pictures,
            _ if v.contains("video") => Self::Videos,
            _ if v.contains("music") => Self::Music,
            _ if v.contains("doc") => Self::Documents,
            "generic" => Self::Generic,
            _ => return None,
        })
    }
}

/// The folder type a `desktop.ini` sets (`[ViewState] FolderType=`), if any. Reads UTF-16 (what
/// Explorer writes) and UTF-8/ANSI.
pub(crate) fn from_desktop_ini(bytes: &[u8]) -> Option<FolderType> {
    let text = decode(bytes);
    let mut in_view_state = false;
    for line in text.lines() {
        let line = line.trim();
        if let Some(section) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            in_view_state = section.trim().eq_ignore_ascii_case("ViewState");
            continue;
        }
        if !in_view_state {
            continue;
        }
        if let Some((key, value)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("FolderType")
        {
            return FolderType::parse(value);
        }
    }
    None
}

fn decode(bytes: &[u8]) -> String {
    let utf16 = |rest: &[u8], le: bool| {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                if le {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, true),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, false),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// The type File Explorer would detect from a folder's contents. `has_thumbnail` says whether a
/// file of another type has a picture of its own (a program's registered thumbnail handler:
/// PureRef boards, Clip Studio canvases), which counts as a picture.
pub(crate) fn from_entries(
    entries: &[Entry],
    mut has_thumbnail: impl FnMut(&Entry) -> bool,
) -> FolderType {
    let (mut files, mut pictures, mut videos, mut music, mut documents) = (0, 0, 0, 0, 0);
    for entry in entries {
        if entry.kind != EntryKind::File || is_folder_metadata(&entry.name) {
            continue;
        }
        files += 1;
        match kind_for_extension(entry.extension()) {
            FileKind::Image => pictures += 1,
            FileKind::Video => videos += 1,
            FileKind::Audio => music += 1,
            FileKind::Pdf
            | FileKind::Document
            | FileKind::Spreadsheet
            | FileKind::Presentation
            | FileKind::Text => documents += 1,
            _ if has_thumbnail(entry) => pictures += 1,
            _ => {}
        }
    }
    // More than half of the files: a few stray text files don't turn a photo folder into a list.
    let most = |n: usize| n > 0 && n * 2 > files;
    if most(pictures + videos) {
        if videos > pictures {
            FolderType::Videos
        } else {
            FolderType::Pictures
        }
    } else if most(music) {
        FolderType::Music
    } else if most(documents) {
        FolderType::Documents
    } else {
        FolderType::Generic
    }
}

/// Files Windows keeps in folders for itself, which say nothing about what the folder holds.
fn is_folder_metadata(name: &str) -> bool {
    [
        "desktop.ini",
        "thumbs.db",
        "ehthumbs.db",
        ".ds_store",
        "folder.jpg",
    ]
    .iter()
    .any(|m| name.eq_ignore_ascii_case(m))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str) -> Entry {
        Entry::new(name, EntryKind::File, 10, None, 0)
    }

    fn dir(name: &str) -> Entry {
        Entry::new(name, EntryKind::Dir, 0, None, 0)
    }

    fn utf16le(text: &str) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        bytes
    }

    #[test]
    fn desktop_ini_folder_type() {
        let ini = "[.ShellClassInfo]\r\nIconResource=x.dll,3\r\n[ViewState]\r\nMode=\r\nVid=\r\nFolderType=Pictures\r\n";
        assert_eq!(from_desktop_ini(ini.as_bytes()), Some(FolderType::Pictures));
        assert_eq!(from_desktop_ini(&utf16le(ini)), Some(FolderType::Pictures));
        assert_eq!(
            from_desktop_ini(b"[ViewState]\nFolderType={5fa96407-7e77-483c-ac93-691d05850de8}"),
            Some(FolderType::Videos)
        );
        assert_eq!(
            from_desktop_ini(b"[ViewState]\nFolderType=Generic"),
            Some(FolderType::Generic)
        );
        assert_eq!(
            from_desktop_ini(b"[viewstate]\nfoldertype=Photos"),
            Some(FolderType::Pictures)
        );
        assert_eq!(
            from_desktop_ini(b"[ViewState]\nFolderType=MusicIcons"),
            Some(FolderType::Music)
        );
        // FolderType outside [ViewState] isn't the folder type.
        assert_eq!(from_desktop_ini(b"[Other]\nFolderType=Pictures"), None);
        assert_eq!(from_desktop_ini(b"[.ShellClassInfo]\nIconResource=a"), None);
        assert_eq!(from_desktop_ini(b""), None);
    }

    #[test]
    fn mostly_pictures_is_a_pictures_folder() {
        let none = |_: &Entry| false;
        let entries = [file("a.jpg"), file("b.png"), file("notes.txt"), dir("raw")];
        assert_eq!(from_entries(&entries, none), FolderType::Pictures);
        // Half isn't most.
        let entries = [file("a.jpg"), file("notes.txt")];
        assert_eq!(from_entries(&entries, none), FolderType::Generic);
        let entries = [file("a.mp4"), file("b.mkv"), file("c.jpg")];
        assert_eq!(from_entries(&entries, none), FolderType::Videos);
        let entries = [file("a.mp3"), file("b.flac"), file("cover.png")];
        assert_eq!(from_entries(&entries, none), FolderType::Music);
        let entries = [file("a.docx"), file("b.pdf"), file("c.zip")];
        assert_eq!(from_entries(&entries, none), FolderType::Documents);
        // Only folders, or empty.
        assert_eq!(
            from_entries(&[dir("a"), dir("b")], none),
            FolderType::Generic
        );
        assert_eq!(from_entries(&[], none), FolderType::Generic);
    }

    #[test]
    fn windows_metadata_files_dont_count() {
        let entries = [file("a.jpg"), file("desktop.ini"), file("Thumbs.db")];
        assert_eq!(from_entries(&entries, |_| false), FolderType::Pictures);
    }

    /// Files with a program's own thumbnails (PureRef, Clip Studio) count as pictures.
    #[test]
    fn files_with_registered_thumbnails_count_as_pictures() {
        let entries = [
            file("ref.pur"),
            file("page1.clip"),
            file("page2.clip"),
            file("x.zip"),
        ];
        assert_eq!(from_entries(&entries, |_| false), FolderType::Generic);
        let thumbs = |e: &Entry| matches!(e.extension(), "pur" | "clip");
        assert_eq!(from_entries(&entries, thumbs), FolderType::Pictures);
        assert!(FolderType::Pictures.wants_icons());
        assert!(FolderType::Videos.wants_icons());
        assert!(!FolderType::Documents.wants_icons());
    }
}
