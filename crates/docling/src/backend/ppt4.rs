//! PowerPoint 4 presentations (the `PP40` stream) — #1634.
//!
//! PowerPoint 4 wrote its presentation into one CFB stream, `PP40`, that
//! has nothing of the record tree PowerPoint 97 and later write. No public
//! description of it exists; what is read here was found by looking at real
//! files (Apache POI's `pp40only.ppt`) and checked against what LibreOffice
//! — docling's `.ppt` reader — shows of them, slide by slide. Python
//! docling converts these files through LibreOffice, so reading their text
//! is docling parity; the layout of the letters, the drawings and the
//! pictures are not understood and are not read.
//!
//! Numbers are little-endian. The stream opens with `ED DE AD 0B`; at 8 a
//! `u32` says where the object directory is, at 12 a `u16` how many
//! objects there are, at 22 a `u16` which one is the root. The directory
//! holds two `u32` per object, its length (the two high bits are flags)
//! and its place. An object names another one by its number:
//!
//! | object | read |
//! |---|---|
//! | root | at 34, `u32`: the slides |
//! | slides | at 6, `u32`: the slide list; at 12, `u16`: how many |
//! | slide list | 16 bytes of head, then 16 per slide, the slide last |
//! | slide | at 8, `u32`: its page (at 12 its notes page) |
//! | page | at 0, `u32`: its texts |
//!
//! The texts of a page open with 14 bytes: where the title is (`u32`, 0
//! for none), where the body is (the same), a `u16`, and where the other
//! texts end (`u32`); the other texts lie from 14 to there. A text is 54
//! bytes of ruler, place (at 8, four `i16`: left, top, right, bottom, in
//! master units around the slide's centre) and look; a `u32` length, then
//! the letters in windows-1252 (padded to an even length; `0D` ends a
//! paragraph, `0B` breaks a line); its character runs (a 12-byte head whose `u32` at 8 counts
//! them, 16 bytes each); its paragraph runs (the same head, 28 bytes each:
//! a `u32` count of letters, the bullet's on/off byte at 4, the indent
//! level at 16).
//!
//! The master is an object of its own that no slide leads to, so its
//! "Click to edit Master title style" is never read for a slide.

use super::ppt::Anchor;

/// What a text is on its page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pp4Role {
    Title,
    Body,
    Other,
}

/// One paragraph run of a text: the letters it covers (its `0D`
/// included), whether it is bulleted and its indent level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Pp4Para {
    pub count: usize,
    pub bullet: bool,
    pub level: u8,
}

/// One text of a slide.
#[derive(Debug, Clone)]
pub(super) struct Pp4Text {
    pub role: Pp4Role,
    pub anchor: Option<Anchor>,
    pub text: String,
    pub paras: Vec<Pp4Para>,
}

const MAGIC: [u8; 4] = [0xED, 0xDE, 0xAD, 0x0B];
/// The bytes of a text before its length: ruler, place and look.
const TEXT_HEAD: usize = 54;
/// A run list's head; the run count is its `u32` at 8.
const RUNS_HEAD: usize = 12;
const CHAR_RUN: usize = 16;
const PARA_RUN: usize = 28;
/// More slides than this is no presentation: a damaged count.
const MAX_SLIDES: usize = 100_000;
/// More texts on one page than this is a damaged page.
const MAX_TEXTS: usize = 10_000;

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        b.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        b.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn i16_at(b: &[u8], at: usize) -> Option<i32> {
    u16_at(b, at).map(|v| v as i16 as i32)
}

/// Whether a stream is a PowerPoint 4 presentation.
pub(super) fn is_pp40(stream: &[u8]) -> bool {
    stream.starts_with(&MAGIC)
}

/// The objects of a `PP40` stream, by number.
struct Objects<'a> {
    stream: &'a [u8],
    directory: usize,
    count: usize,
}

impl<'a> Objects<'a> {
    fn get(&self, number: u32) -> Option<&'a [u8]> {
        let number = number as usize;
        if number >= self.count {
            return None;
        }
        let entry = self.directory.checked_add(number.checked_mul(8)?)?;
        let len = (u32_at(self.stream, entry)? & 0x3FFF_FFFF) as usize;
        let at = u32_at(self.stream, entry + 4)? as usize;
        self.stream.get(at..at.checked_add(len)?)
    }
}

/// The slides of a `PP40` stream, each its texts in stored order; `None`
/// when the stream is not one this reader understands.
pub(super) fn read(stream: &[u8]) -> Option<Vec<Vec<Pp4Text>>> {
    if !is_pp40(stream) {
        return None;
    }
    let objects = Objects {
        stream,
        directory: u32_at(stream, 8)? as usize,
        count: u16_at(stream, 12)? as usize,
    };
    let root = objects.get(u16_at(stream, 22)? as u32)?;
    let slides = objects.get(u32_at(root, 34)?)?;
    let list = objects.get(u32_at(slides, 6)?)?;
    let count = (u16_at(slides, 12)? as usize).min(MAX_SLIDES);
    let mut out = Vec::new();
    for k in 0..count {
        let Some(slide) = u32_at(list, 16 + 16 * k + 12) else {
            break;
        };
        let texts = objects
            .get(slide)
            .and_then(|slide| u32_at(slide, 8))
            .and_then(|page| objects.get(page))
            .and_then(|page| u32_at(page, 0))
            .and_then(|texts| objects.get(texts))
            .map(page_texts)
            .unwrap_or_default();
        out.push(texts);
    }
    Some(out)
}

/// A page's texts: the others in stored order, then the title and the
/// body.
fn page_texts(page: &[u8]) -> Vec<Pp4Text> {
    let mut out = Vec::new();
    let (Some(title), Some(body), Some(end)) = (u32_at(page, 0), u32_at(page, 4), u32_at(page, 10))
    else {
        return out;
    };
    let end = (end as usize).min(page.len());
    let mut at = 14;
    while at < end && out.len() < MAX_TEXTS {
        let Some((text, next)) = read_text(page, at, Pp4Role::Other) else {
            break;
        };
        out.push(text);
        at = next;
    }
    for (offset, role) in [(title, Pp4Role::Title), (body, Pp4Role::Body)] {
        if offset != 0 {
            out.extend(read_text(page, offset as usize, role).map(|(text, _)| text));
        }
    }
    out
}

/// The text at `at` and where the next one starts.
fn read_text(page: &[u8], at: usize, role: Pp4Role) -> Option<(Pp4Text, usize)> {
    let place = at + 8;
    let anchor = (|| {
        Some((
            i16_at(page, place)?,
            i16_at(page, place + 2)?,
            i16_at(page, place + 4)?,
            i16_at(page, place + 6)?,
        ))
    })();
    let len = u32_at(page, at + TEXT_HEAD)? as usize;
    let letters_at = at + TEXT_HEAD + 4;
    let letters = page.get(letters_at..letters_at.checked_add(len)?)?;
    // `0B` breaks a line inside the paragraph, as `<a:br/>` does in the
    // PPTX LibreOffice writes of it.
    let text: String = (letters.iter())
        .map(|&b| match b {
            0x0B => '\n',
            b => super::doc::cp1252(b),
        })
        .collect();
    let mut q = letters_at + len + (len & 1);
    let char_runs = u32_at(page, q + 8)? as usize;
    q = q
        .checked_add(RUNS_HEAD)?
        .checked_add(char_runs.checked_mul(CHAR_RUN)?)?;
    let para_runs = u32_at(page, q + 8)? as usize;
    let first = q + RUNS_HEAD;
    let next = first.checked_add(para_runs.checked_mul(PARA_RUN)?)?;
    if next > page.len() {
        return None;
    }
    let paras = (0..para_runs)
        .filter_map(|k| {
            let run = page.get(first + k * PARA_RUN..first + (k + 1) * PARA_RUN)?;
            Some(Pp4Para {
                count: u32_at(run, 0)? as usize,
                bullet: run[4] != 0,
                level: run[16],
            })
        })
        .collect();
    Some((
        Pp4Text {
            role,
            anchor,
            text,
            paras,
        },
        next,
    ))
}
