// SPDX-License-Identifier: GPL-3.0-or-later
//! What Messages does with an attachment's file. Anyone who knows the
//! phone's number can send one, so neither its name nor its type is taken
//! at its word:
//!
//! - **Showing.** Only JPEG, PNG, GIF and WebP are decoded, told by the
//!   file's first bytes, and only up to [`MAX_PIXELS`], read from the
//!   header before anything is decoded ([`probe`]). [`decode`] is for a
//!   worker thread.
//! - **Opening.** [`opening`] says whether a file goes straight to another
//!   app, only after a question, or can just be saved.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use gtk::gdk;
use gtk4 as gtk;

/// The largest picture that is decoded: 25 megapixels take 100 MB.
pub const MAX_PIXELS: u64 = 25_000_000;

/// How much of a file is looked at for a JPEG's size: it comes after the
/// metadata.
const MAX_HEADER: u64 = 1 << 20;

/// The largest compressed color profile in a PNG that is decoded. It is
/// inflated whole, up to a thousand times its size, whatever the picture's.
const MAX_PROFILE: u32 = 1 << 16;

/// The width and height of a picture Messages shows, or `None` for one it
/// doesn't: another type, damaged, or too large.
pub fn probe(path: &Path) -> Option<(u32, u32)> {
    let mut f = std::io::BufReader::new(std::fs::File::open(path).ok()?);
    let (w, h) = dimensions(&mut f)?;
    let pixels = w as u64 * h as u64;
    (1..=MAX_PIXELS).contains(&pixels).then_some((w, h))
}

fn dimensions<F: Read + Seek>(f: &mut F) -> Option<(u32, u32)> {
    let mut head = Vec::new();
    f.by_ref().take(30).read_to_end(&mut head).ok()?;
    let be = |at: usize| Some(u32::from_be_bytes(head.get(at..at + 4)?.try_into().ok()?));
    let le16 = |at: usize| {
        let v = head.get(at..at + 2)?;
        Some(u16::from_le_bytes([v[0], v[1]]) as u32)
    };
    let le24 = |at: usize| {
        let v = head.get(at..at + 3)?;
        Some(u32::from_le_bytes([v[0], v[1], v[2], 0]))
    };
    if head.starts_with(b"\x89PNG\r\n\x1a\n") && head.get(12..16) == Some(b"IHDR") {
        return png_profile_fits(f).then_some((be(16)?, be(20)?));
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return Some((le16(6)?, le16(8)?));
    }
    if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        return match head.get(12..16)? {
            b"VP8X" => Some((le24(24)? + 1, le24(27)? + 1)),
            b"VP8L" if head.get(20) == Some(&0x2f) => {
                let v = u32::from_le_bytes(head.get(21..25)?.try_into().ok()?);
                Some(((v & 0x3fff) + 1, ((v >> 14) & 0x3fff) + 1))
            }
            b"VP8 " if head.get(23..26) == Some(b"\x9d\x01\x2a") => {
                Some((le16(26)? & 0x3fff, le16(28)? & 0x3fff))
            }
            _ => None,
        };
    }
    if head.starts_with(&[0xff, 0xd8, 0xff]) {
        return jpeg_dimensions(f);
    }
    None
}

/// No color profile over [`MAX_PROFILE`] before the picture data; one
/// after it is ignored by the decoder.
fn png_profile_fits<F: Read + Seek>(f: &mut F) -> bool {
    let mut at = 33; // past the signature and IHDR
    for _ in 0..1000 {
        let mut b = [0; 8];
        if f.seek(SeekFrom::Start(at)).is_err() || f.read_exact(&mut b).is_err() {
            return true;
        }
        let len = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        match &b[4..] {
            b"IDAT" | b"IEND" => return true,
            b"iCCP" if len > MAX_PROFILE => return false,
            _ => at += len as u64 + 12,
        }
    }
    false
}

/// From the frame header, past the segments before it.
fn jpeg_dimensions<F: Read + Seek>(f: &mut F) -> Option<(u32, u32)> {
    let mut at = f.seek(SeekFrom::Start(2)).ok()?;
    while at < MAX_HEADER {
        let mut b = [0; 2];
        f.read_exact(&mut b).ok()?;
        if b[0] != 0xff {
            return None;
        }
        // Any number of 0xff may come before a marker.
        while b[1] == 0xff {
            f.read_exact(&mut b[1..]).ok()?;
        }
        let mut len = [0; 2];
        f.read_exact(&mut len).ok()?;
        let len = u16::from_be_bytes(len);
        match b[1] {
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => {
                let mut s = [0; 5];
                f.read_exact(&mut s).ok()?;
                return Some((
                    u16::from_be_bytes([s[3], s[4]]) as u32,
                    u16::from_be_bytes([s[1], s[2]]) as u32,
                ));
            }
            // The picture data, its end, or a marker with no length.
            0x00 | 0x01 | 0xd0..=0xda => return None,
            _ => {}
        }
        at = f.seek(SeekFrom::Current(len.checked_sub(2)? as i64)).ok()?;
    }
    None
}

/// The picture, at most `side` pixels on a side and turned the way it was
/// taken. It is checked again here: the file may not be the one that was
/// looked at first.
pub fn decode(path: &Path, side: i32) -> Option<gdk::Texture> {
    probe(path)?;
    let pixbuf = gtk::gdk_pixbuf::Pixbuf::from_file_at_scale(path, side, side, true).ok()?;
    let pixbuf = pixbuf.apply_embedded_orientation().unwrap_or(pixbuf);
    Some(gdk::Texture::for_pixbuf(&pixbuf))
}

/// What a tap on an attachment may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opening {
    /// A picture, a video or a sound: opened in the app for it.
    Direct,
    /// Opened only after a question: an app takes something in from it.
    Ask,
    /// Saved, never opened from here.
    SaveOnly,
}

/// How a file may be opened: by its type as the message gives it, its
/// name, and the type the desktop goes by (`seen`), which picks the app.
/// All three have to agree; a picture named "photo.html" is a web page to
/// the desktop.
pub fn opening(mime: &str, name: &str, seen: &str) -> Opening {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    let known: &[&str] = match mime {
        "image/jpeg" | "image/jpg" => &["jpg", "jpeg"],
        "image/png" => &["png"],
        "image/gif" => &["gif"],
        "image/webp" => &["webp"],
        "image/bmp" => &["bmp"],
        "image/heic" | "image/heif" => &["heic", "heif"],
        "video/mp4" => &["mp4", "m4v"],
        "video/3gpp" => &["3gp", "3gpp"],
        "video/3gpp2" => &["3g2"],
        "video/quicktime" => &["mov"],
        "video/webm" => &["webm"],
        "audio/amr" => &["amr"],
        "audio/3gpp" => &["3ga", "3gp", "3gpp"],
        "audio/aac" => &["aac"],
        "audio/mpeg" | "audio/mp3" => &["mp3"],
        "audio/mp4" | "audio/x-m4a" => &["m4a", "mp4"],
        "audio/ogg" => &["ogg", "oga", "opus"],
        "audio/wav" | "audio/x-wav" => &["wav"],
        "text/vcard" | "text/x-vcard" => &["vcf"],
        "text/calendar" | "text/x-vcalendar" => &["ics", "vcs"],
        "application/pdf" => &["pdf"],
        _ => &[],
    };
    if !known.contains(&ext.as_str()) {
        return Opening::SaveOnly;
    }
    let class = |m: &str| m.split('/').next().unwrap_or("").to_string();
    let plays = |m: &str| matches!(class(m).as_str(), "audio" | "video");
    match mime {
        "text/vcard" | "text/x-vcard" => ask(matches!(seen, "text/vcard" | "text/x-vcard")),
        "text/calendar" | "text/x-vcalendar" => {
            ask(matches!(seen, "text/calendar" | "text/x-vcalendar"))
        }
        "application/pdf" => ask(seen == "application/pdf"),
        // An audio recording is often in a video's container.
        _ if plays(mime) && plays(seen) => Opening::Direct,
        _ if class(mime) == "image" && class(seen) == "image" && !seen.contains("svg") => {
            Opening::Direct
        }
        _ => Opening::SaveOnly,
    }
}

fn ask(agrees: bool) -> Opening {
    if agrees {
        Opening::Ask
    } else {
        Opening::SaveOnly
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(b: &[u8]) -> Option<(u32, u32)> {
        dimensions(&mut std::io::Cursor::new(b))
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        b.extend_from_slice(&w.to_be_bytes());
        b.extend_from_slice(&h.to_be_bytes());
        b.extend_from_slice(&[8, 2, 0, 0, 0]);
        b
    }

    #[test]
    fn a_png_with_a_huge_color_profile_is_not_decoded() {
        let with = |len: u32| {
            let mut b = png(10, 10);
            b.extend_from_slice(&[0; 4]);
            b.extend_from_slice(&len.to_be_bytes());
            b.extend_from_slice(b"iCCP");
            b
        };
        assert_eq!(size(&with(3000)), Some((10, 10)));
        assert_eq!(size(&with(400_000)), None);
    }

    fn jpeg(w: u16, h: u16, before: usize) -> Vec<u8> {
        let mut b = vec![0xff, 0xd8];
        for _ in 0..before {
            b.extend_from_slice(&[0xff, 0xe1, 0xff, 0xff]);
            b.extend_from_slice(&vec![0xff; 0xfffd]);
        }
        // Fill bytes before the marker are allowed.
        b.extend_from_slice(&[0xff, 0xff, 0xc2, 0, 17, 8]);
        b.extend_from_slice(&h.to_be_bytes());
        b.extend_from_slice(&w.to_be_bytes());
        b.extend_from_slice(&[3; 10]);
        b
    }

    fn webp(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut b = b"RIFF\x40\0\0\0WEBP".to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(&[10, 0, 0, 0]);
        b.extend_from_slice(data);
        b
    }

    #[test]
    fn sizes_from_the_header() {
        assert_eq!(size(&png(12_000, 9_000)), Some((12_000, 9_000)));
        assert_eq!(size(&jpeg(4_000, 3_000, 0)), Some((4_000, 3_000)));
        assert_eq!(size(&jpeg(4_000, 3_000, 2)), Some((4_000, 3_000)));
        assert_eq!(size(b"GIF89a\x40\x01\xf0\0\0\0\0"), Some((320, 240)));
        let lossy = webp(b"VP8 ", b"\0\0\0\x9d\x01\x2a\x40\x01\xf0\0");
        assert_eq!(size(&lossy), Some((320, 240)));
        let v = (320u32 - 1) | ((240 - 1) << 14);
        let lossless = webp(b"VP8L", &[&[0x2f][..], &v.to_le_bytes(), &[0; 5]].concat());
        assert_eq!(size(&lossless), Some((320, 240)));
        let extended = webp(b"VP8X", &[0, 0, 0, 0, 0x3f, 1, 0, 0xef, 0, 0]);
        assert_eq!(size(&extended), Some((320, 240)));
    }

    #[test]
    fn other_or_damaged_files_have_no_size() {
        for b in [
            &b""[..],
            b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"9\" height=\"9\"/>",
            b"II*\0\x08\0\0\0",
            b"BM\0\0\0\0",
            b"\0\0\0\x18ftypheic",
            b"\xff\xd8\xff\xd9",
            b"\xff\xd8\xff\xe1\0\0",
            b"\xff\xd8\xffnonsense",
            b"RIFF\0\0\0\0WEBPJUNK",
        ] {
            assert_eq!(size(b), None, "{b:?}");
        }
        // A size that only comes after a megabyte of metadata isn't found.
        assert_eq!(size(&jpeg(10, 10, 20)), None);
        for whole in [png(9, 9), jpeg(9, 9, 1), webp(b"VP8X", &[0; 10])] {
            for i in 0..whole.len().min(64) {
                let _ = size(&whole[..i]);
            }
        }
    }

    #[test]
    fn too_large_a_picture_is_refused_by_its_header() {
        let path = std::env::temp_dir().join(format!("omamessages-probe-{}", std::process::id()));
        let probed = |b: &[u8]| {
            std::fs::write(&path, b).unwrap();
            probe(&path)
        };
        assert_eq!(probed(&png(5_000, 5_000)), Some((5_000, 5_000)));
        assert_eq!(probed(&png(5_001, 5_000)), None);
        assert_eq!(probed(&png(12_000, 12_000)), None);
        assert_eq!(probed(&png(u32::MAX, u32::MAX)), None);
        assert_eq!(probed(&png(0, 10)), None);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(probe(&path), None);
    }

    #[test]
    fn a_file_opens_only_when_its_name_fits_its_type() {
        use Opening::*;
        for (mime, name, seen, want) in [
            ("image/jpeg", "photo.jpg", "image/jpeg", Direct),
            ("image/jpeg", "PHOTO.JPEG", "image/jpeg", Direct),
            ("video/mp4", "clip.mp4", "video/mp4", Direct),
            ("audio/amr", "note.amr", "audio/AMR", Direct),
            ("audio/3gpp", "note.3ga", "video/3gpp", Direct),
            // The two of the review: a page and an app launcher.
            ("image/jpeg", "photo.html", "text/html", SaveOnly),
            ("image/png", "x.desktop", "application/x-desktop", SaveOnly),
            // The name fits, but the desktop would open something else.
            ("image/png", "x.png", "text/html", SaveOnly),
            ("image/png", "x.png", "image/svg+xml", SaveOnly),
            ("image/svg+xml", "x.svg", "image/svg+xml", SaveOnly),
            ("image/jpeg", "photo", "image/jpeg", SaveOnly),
            ("text/x-vcard", "alex.vcf", "text/vcard", Ask),
            ("text/calendar", "party.ics", "text/calendar", Ask),
            ("application/pdf", "bill.pdf", "application/pdf", Ask),
            ("application/pdf", "bill.pdf", "text/html", SaveOnly),
            ("application/pdf", "bill.html", "text/html", SaveOnly),
            ("text/plain", "a.txt", "text/plain", SaveOnly),
            ("application/zip", "a.zip", "application/zip", SaveOnly),
            ("application/octet-stream", "x.bin", "x/y", SaveOnly),
        ] {
            assert_eq!(opening(mime, name, seen), want, "{mime} {name} {seen}");
        }
    }
}
