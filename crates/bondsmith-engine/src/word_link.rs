//! Exchange of spectrum pictures with the BondSmith tab in Word.
//!
//! The tab writes the picture that was double-clicked to `<id>.bsword` (base64 of the PNG) in a
//! folder both programs can read. The new picture goes back as `<id>.png` next to it, with a
//! `<id>.tag` that says what to do; the tag comes last, so the tab never sees half a picture.

use std::io::{Cursor, Read as _};
use std::path::{Path, PathBuf};

use crate::v05_dto::decode_base64;

pub const LINK_EXTENSION: &str = "bsword";

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const MAX_DOCX_PART_BYTES: u64 = 256 * 1024 * 1024;

/// What the tab does with a picture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PictureUse {
    /// Takes the place of the picture with the same id; the height changes by this ratio and the
    /// width stays.
    Replace { height_ratio: f64 },
    /// Goes in at the cursor.
    Insert,
}

/// A picture as the tab wrote it (base64), or a plain PNG.
pub fn picture_bytes(raw: Vec<u8>) -> Result<Vec<u8>, String> {
    if raw.starts_with(PNG_SIGNATURE) {
        return Ok(raw);
    }
    let text = String::from_utf8(raw).map_err(|_| "this file holds no picture".to_owned())?;
    let png = decode_base64(&text)?;
    if png.starts_with(PNG_SIGNATURE) { Ok(png) } else { Err("this file holds no PNG picture".to_owned()) }
}

/// Height divided by width.
fn aspect(png: &[u8]) -> Option<f64> {
    let side = |at: usize| {
        let b: [u8; 4] = png.get(at..at + 4)?.try_into().ok()?;
        Some(f64::from(u32::from_be_bytes(b)))
    };
    let (w, h) = (side(16)?, side(20)?);
    (w > 0.0 && h > 0.0).then_some(h / w)
}

/// The id in the name of a link file. It names files, so only plain names pass.
fn link_id(link: &Path) -> Result<&str, String> {
    let id = link.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
    let plain = (1..=64).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    let ours = link.extension().is_some_and(|e| e == LINK_EXTENSION);
    if plain && ours { Ok(id) } else { Err("this is not a picture from Word".to_owned()) }
}

fn put(dir: &Path, id: &str, png: &[u8], how: PictureUse) -> Result<(), String> {
    let write = |path: PathBuf, bytes: &[u8]| {
        std::fs::write(&path, bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))
    };
    let tag = match how {
        PictureUse::Replace { height_ratio } => format!("BSPEC1 SIZE {height_ratio:.5}"),
        PictureUse::Insert => "BSPEC1 NEW".to_owned(),
    };
    write(dir.join(format!("{id}.png")), png)?;
    let part = dir.join(format!("{id}.part"));
    write(part.clone(), tag.as_bytes())?;
    std::fs::rename(&part, dir.join(format!("{id}.tag")))
        .map_err(|e| format!("cannot hand the picture to Word: {e}"))
}

/// Hands the new picture back in place of the one that came in `link`.
pub fn send_back(link: &Path, png: &[u8]) -> Result<(), String> {
    let id = link_id(link)?;
    let dir = link.parent().ok_or("this is not a picture from Word")?;
    let old = std::fs::read(link).ok().and_then(|raw| picture_bytes(raw).ok());
    let height_ratio = match (old.as_deref().and_then(aspect), aspect(png)) {
        (Some(before), Some(now)) => now / before,
        _ => 1.0,
    };
    put(dir, id, png, PictureUse::Replace { height_ratio })?;
    // The next change starts from this picture.
    std::fs::write(link, png).map_err(|e| format!("cannot write {}: {e}", link.display()))
}

/// Hands over a new picture, for the place where the cursor is. Returns its link file.
pub fn send_new(dir: &Path, png: &[u8]) -> Result<PathBuf, String> {
    let id = uuid::Uuid::now_v7().simple().to_string();
    let link = dir.join(format!("{id}.{LINK_EXTENSION}"));
    std::fs::write(&link, png).map_err(|e| format!("cannot write {}: {e}", link.display()))?;
    put(dir, &id, png, PictureUse::Insert)?;
    Ok(link)
}

/// The picture with `key` in its alt text, taken from a saved Word document. Used when Word does
/// not give the picture itself.
pub fn picture_from_docx(docx: &[u8], key: &str) -> Result<Option<Vec<u8>>, String> {
    let mut zip = zip::ZipArchive::new(Cursor::new(docx)).map_err(|e| format!("not a Word document: {e}"))?;
    let mut part = |name: &str| -> Result<Vec<u8>, String> {
        let file = zip.by_name(name).map_err(|e| format!("{name}: {e}"))?;
        let mut out = Vec::new();
        file.take(MAX_DOCX_PART_BYTES).read_to_end(&mut out).map_err(|e| format!("{name}: {e}"))?;
        Ok(out)
    };
    let text = |bytes: Vec<u8>| String::from_utf8(bytes).map_err(|e| e.to_string());
    let after = |s: &str, from: &str| {
        s.split_once(from).and_then(|(_, rest)| rest.split_once('"')).map(|(value, _)| value.to_owned())
    };

    let document = text(part("word/document.xml")?)?;
    let Some((_, rest)) = document.split_once(key) else { return Ok(None) };
    // Not further than this picture: the next one may belong to another drawing.
    let drawing = rest.split("</w:drawing>").next().unwrap_or(rest);
    let Some(id) = after(drawing, "r:embed=\"") else { return Ok(None) };
    let rels = text(part("word/_rels/document.xml.rels")?)?;
    let target = rels
        .split("<Relationship ")
        .find(|r| r.contains(&format!("Id=\"{id}\"")))
        .and_then(|r| after(r, "Target=\""));
    match target {
        Some(t) => part(&format!("word/{t}")).map(Some),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut out = PNG_SIGNATURE.to_vec();
        out.extend([0, 0, 0, 13]);
        out.extend(b"IHDR");
        out.extend(width.to_be_bytes());
        out.extend(height.to_be_bytes());
        out
    }

    #[test]
    fn a_picture_goes_to_word_and_back() {
        let dir = std::env::temp_dir().join(format!("bondsmith-word-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let link = dir.join("a-1.bsword");
        std::fs::write(&link, crate::v05_dto::encode_base64(&png(1000, 500))).unwrap();

        send_back(&link, &png(800, 600)).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a-1.tag")).unwrap(), "BSPEC1 SIZE 1.50000");
        assert_eq!(std::fs::read(dir.join("a-1.png")).unwrap(), png(800, 600));
        // A second change counts from the first one.
        send_back(&link, &png(800, 600)).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a-1.tag")).unwrap(), "BSPEC1 SIZE 1.00000");

        let new = send_new(&dir, &png(10, 10)).unwrap();
        assert_eq!(std::fs::read_to_string(new.with_extension("tag")).unwrap(), "BSPEC1 NEW");
        assert!(send_back(&dir.join("a b.bsword"), &png(1, 1)).is_err());
        assert!(send_back(&dir.join("a.png"), &png(1, 1)).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_right_picture_is_taken_from_a_document() {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let plain = zip::write::SimpleFileOptions::default();
        let pic = |key: &str, rel: &str| {
            format!("<w:drawing><wp:docPr descr=\"{key}\"/><a:blip r:embed=\"{rel}\"/></w:drawing>")
        };
        for (name, body) in [
            ("word/document.xml", [pic("one [BS:1]", "rId7"), pic("[BS:2]", "rId8"), "<w:drawing><wp:docPr descr=\"[BS:3]\"/></w:drawing>".into(), pic("", "rId7")].concat()),
            ("word/_rels/document.xml.rels", "<Relationship Id=\"rId8\" Target=\"media/b.png\"/><Relationship Target=\"media/a.png\" Id=\"rId7\"/>".into()),
            ("word/media/a.png", "A".into()),
            ("word/media/b.png", "B".into()),
        ] {
            zip.start_file(name, plain).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        let docx = zip.finish().unwrap().into_inner();
        assert_eq!(picture_from_docx(&docx, "[BS:1]").unwrap().unwrap(), b"A");
        assert_eq!(picture_from_docx(&docx, "[BS:2]").unwrap().unwrap(), b"B");
        assert_eq!(picture_from_docx(&docx, "[BS:3]").unwrap(), None);
        assert_eq!(picture_from_docx(&docx, "[BS:4]").unwrap(), None);
    }
}
