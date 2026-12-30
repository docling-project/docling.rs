//! Outlook `.msg` → RFC 822 projection (#251, docling#3873).
//!
//! A `.msg` is a CFB (OLE2) container of MAPI property streams. Instead of
//! emitting document nodes directly, the message is projected onto RFC 822
//! bytes and fed through the same mail-parser path as `.eml` input — exactly
//! docling's approach (python-oxmsg → `EmailMessage` → mailparser), which
//! makes `.msg` and `.eml` output identical by construction.
//!
//! Property streams are named `__substg1.0_TTTTYYYY` (TTTT = MAPI property
//! id, YYYY = type: `001F` UTF-16LE, `001E` 8-bit, `0102` binary); fixed-size
//! properties (dates, longs) live in `__properties_version1.0`. Recipients
//! and attachments are `__recip_version1.0_#N` / `__attach_version1.0_#N`
//! sub-storages repeating the same stream names, which is why the CFB walk
//! is storage-aware. Layouts per [MS-OXMSG].

use crate::backend::cfb::CompoundFile;

/// The parsed projection: RFC 822 bytes for the shared mail-parser path plus
/// the attachment display labels (`name (mime/type)`) for `list_attachments`
/// — surfaced from MAPI directly, so no MIME multipart needs synthesizing.
pub(crate) struct ProjectedMsg {
    pub(crate) rfc822: Vec<u8>,
    pub(crate) attachment_labels: Vec<String>,
    /// PR_HTML (1013) — the HTML body, decoded ([`decode_html`]); `None`
    /// when blank. The projection carries it only for a message without a
    /// plain body (#1507); this is for the image-bearing body path (#646).
    pub(crate) html_body: Option<String>,
    /// The sender as shown when the projected `From` header carries a
    /// display name alone (docling#5420): an Exchange-internal sender with
    /// no SMTP address, or a sender with no address at all. A bare name is
    /// no mailbox, so the shared parse yields no sender for it; docling
    /// shows this fallback instead (`_msg_sender_header`).
    pub(crate) sender_fallback: Option<String>,
}

/// Project `.msg` bytes onto RFC 822. `None` when the container doesn't
/// parse as CFB at all; a parse with missing properties degrades to absent
/// headers rather than failing (a bare subject-less note still converts).
pub(crate) fn project(data: &[u8]) -> Option<ProjectedMsg> {
    let cfb = CompoundFile::open(data)?;
    Some(project_entries(&cfb, &cfb.children_of(None), ROOT_HEADER))
}

/// The `__properties_version1.0` header sizes ([MS-OXMSG] 2.4.1): the
/// root storage's, an embedded message's, a recipient's / attachment's.
const ROOT_HEADER: usize = 32;
const EMBEDDED_HEADER: usize = 24;
const SUB_HEADER: usize = 8;

/// Project the message whose property streams are `root` — the file's root
/// storage, or an embedded message's `__substg1.0_3701000D` storage (#561:
/// a forwarded `.msg` inside a `.msg`, whose RFC 822 projection is then its
/// attachment payload).
/// `header` is the storage's fixed-property header size (`ROOT_HEADER` /
/// `EMBEDDED_HEADER`).
pub(crate) fn project_entries(cfb: &CompoundFile, root: &[usize], header: usize) -> ProjectedMsg {
    let enc = string8_encoding(cfb, root, header);
    let prop = |id: &str| -> Option<String> { read_string(cfb, root, id, enc) };

    let subject = prop("0037");
    // Sender: PR_SENDER_* first, PR_SENT_REPRESENTING_* as the fallback
    // (python-oxmsg's Message.sender resolution), then docling#5420's
    // Exchange-sender handling ([`sender_header`]).
    let sender_name = prop("0C1A");
    let (from, sender_fallback) = sender_header(
        sender_name.clone().or_else(|| prop("0042")),
        prop("0C1F").or_else(|| prop("0065")),
        sender_name,
        prop("5D01"),
    );

    // Recipients: each `__recip_version1.0_#N` storage carries a display name
    // (3001), an SMTP address (39FE, falling back to the address-type 3003),
    // and PR_RECIPIENT_TYPE (0C15: 1 = To, 2 = Cc) in its fixed properties.
    let mut to: Vec<String> = Vec::new();
    let mut cc: Vec<String> = Vec::new();
    for idx in root.iter().copied() {
        if !cfb.is_storage(idx)
            || crate::backend::cfb::strip_name_prefix(cfb.entry_name(idx), "__recip_version1.0_#")
                .is_none()
        {
            continue;
        }
        let kids = cfb.children_of(Some(idx));
        let addr = address(
            read_string(cfb, &kids, "3001", enc),
            read_string(cfb, &kids, "39FE", enc).or_else(|| read_string(cfb, &kids, "3003", enc)),
        );
        let Some(addr) = addr else { continue };
        match fixed_u32(cfb, &kids, SUB_HEADER, 0x0C15).unwrap_or(1) {
            2 => cc.push(addr),
            3 => {} // Bcc is not a header docling surfaces
            _ => to.push(addr),
        }
    }

    // PR_CLIENT_SUBMIT_TIME (0039), falling back to the delivery time (0E06):
    // a FILETIME in the root fixed-property stream.
    let date = fixed_filetime(cfb, root, header, 0x0039)
        .or_else(|| fixed_filetime(cfb, root, header, 0x0E06))
        .map(rfc2822_utc);

    // Plain-text body (1000). An RTF-only message (compressed 10090102, no
    // plain body) degrades to an empty body rather than failing — the
    // headers still convert. (LZFu decompression can come on demand.)
    // An 8-bit body is in the internet code page (PR_INTERNET_CPID, 3FDE)
    // when the writer recorded one, else the message's (docling#5439).
    // Bytes that are not text in that page (a body announced as UTF-8 and
    // written in cp1252, #1633) are read in the message's page instead,
    // when they are text there.
    let internet_enc = fixed_u32(cfb, root, header, 0x3FDE).and_then(code_page_encoding);
    let body_enc = internet_enc.unwrap_or(enc);
    let body = read_string_in(cfb, root, "1000", &[body_enc, enc]).unwrap_or_default();
    // PidTagHtml is binary (10130102); a string-typed spelling (1013001F /
    // 1013001E) is what a few writers produce.
    // Such a string is text already: the charset its `<meta>` names is the
    // file's it was made from.
    let html_body = read_binary(cfb, root, "10130102")
        .map(|b| decode_html(&b, internet_enc))
        .or_else(|| read_string(cfb, root, "1013", body_enc))
        .map(|h| h.trim_matches(['\0', '\u{feff}']).to_string())
        .filter(|h| !h.trim().is_empty());

    let mut labels: Vec<String> = Vec::new();
    for idx in attachment_storages(cfb, root) {
        let kids = cfb.children_of(Some(idx));
        // Long filename (3707) over the 8.3 one (3704); the MIME tag (370E)
        // parenthesizes when present — docling's attachment label format.
        let name = attachment_name(cfb, &kids, enc)
            .unwrap_or_else(|| format!("attachment-{}", labels.len() + 1));
        let label = match attachment_mime(cfb, &kids, enc) {
            Some(mime) => format!("{name} ({mime})"),
            None => name,
        };
        labels.push(label);
    }

    let mut out = String::new();
    if let Some(f) = from {
        out.push_str(&format!("From: {f}\r\n"));
    }
    if !to.is_empty() {
        out.push_str(&format!("To: {}\r\n", to.join(", ")));
    }
    if !cc.is_empty() {
        out.push_str(&format!("Cc: {}\r\n", cc.join(", ")));
    }
    if let Some(s) = subject {
        out.push_str(&format!("Subject: {s}\r\n"));
    }
    if let Some(d) = date {
        out.push_str(&format!("Date: {d}\r\n"));
    }
    // An HTML-only message (#1507) is an `.eml` with a single `text/html`
    // part; beside a plain body the HTML is its alternative, which the
    // shared parse would not read.
    let (subtype, text) = match &html_body {
        Some(html) if body.trim().is_empty() => ("html", html),
        _ => ("plain", &body),
    };
    out.push_str(&format!(
        "MIME-Version: 1.0\r\nContent-Type: text/{subtype}; charset=\"utf-8\"\r\n\r\n"
    ));
    out.push_str(text);

    ProjectedMsg {
        rfc822: out.into_bytes(),
        attachment_labels: labels,
        html_body,
        sender_fallback,
    }
}

/// PidTagHtml's bytes as text: by the byte-order mark or charset the page
/// itself states, else in `enc`, the code page the message gives
/// the property (PR_INTERNET_CPID) — unless the bytes are UTF-8 beyond
/// ASCII, which no text in another code page is by chance.
fn decode_html(bytes: &[u8], enc: Option<Enc>) -> String {
    let utf8 = !bytes.is_ascii() && std::str::from_utf8(bytes).is_ok();
    match enc {
        Some(enc) if !utf8 && !super::html::states_encoding(bytes) => {
            enc.decode_without_bom_handling(bytes).0.into_owned()
        }
        _ => super::html::decode_html_bytes(bytes).into_owned(),
    }
}

/// The `__attach_version1.0_#N` storages under `root`, in directory order.
fn attachment_storages(cfb: &CompoundFile, root: &[usize]) -> Vec<usize> {
    root.iter()
        .copied()
        .filter(|&idx| {
            cfb.is_storage(idx)
                && crate::backend::cfb::strip_name_prefix(
                    cfb.entry_name(idx),
                    "__attach_version1.0_#",
                )
                .is_some()
        })
        .collect()
}

/// An attachment's file name: the long name (3707) over the 8.3 one (3704),
/// then the display name (3001) an embedded message carries instead.
fn attachment_name(cfb: &CompoundFile, kids: &[usize], enc: Enc) -> Option<String> {
    ["3707", "3704", "3001"]
        .iter()
        .find_map(|id| read_string(cfb, kids, id, enc))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// PR_ATTACH_MIME_TAG (370E), trimmed; `None` when absent or blank.
fn attachment_mime(cfb: &CompoundFile, kids: &[usize], enc: Enc) -> Option<String> {
    read_string(cfb, kids, "370E", enc)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// One `.msg` attachment with its payload (#561), as MAPI stores it.
pub(crate) struct MsgAttachment {
    pub(crate) name: Option<String>,
    pub(crate) mime: Option<String>,
    /// PR_ATTACH_METHOD (3705): 1 by value, 2–4 and 7 by reference, 5 an
    /// embedded message, 6 an OLE object. Missing reads as by value, which
    /// is what writers that omit it mean.
    pub(crate) method: u32,
    /// The bytes: PR_ATTACH_DATA_BIN (37010102) for a by-value attachment,
    /// the RFC 822 projection of the `__substg1.0_3701000D` storage for an
    /// embedded message; `None` for a reference, an OLE object or a
    /// by-value attachment whose data stream is missing.
    pub(crate) payload: Option<Vec<u8>>,
    /// PR_ATTACHMENT_HIDDEN (7FFE) — an inline image of the HTML body — or
    /// `ATT_MHTML_REF` in PR_ATTACH_FLAGS (3714), or a content id (3712).
    pub(crate) inline: bool,
    /// PR_ATTACH_CONTENT_ID (3712): what the HTML body's `<img src="cid:…">`
    /// names (#646), as stored (brackets, case).
    pub(crate) content_id: Option<String>,
}

/// The attachments of `.msg` bytes with their payloads. `None` when the
/// container doesn't parse as CFB.
pub(crate) fn attachments(data: &[u8]) -> Option<Vec<MsgAttachment>> {
    let cfb = CompoundFile::open(data)?;
    let root = cfb.children_of(None);
    let enc = string8_encoding(&cfb, &root, ROOT_HEADER);
    let mut out = Vec::new();
    for idx in attachment_storages(&cfb, &root) {
        let kids = cfb.children_of(Some(idx));
        let method = fixed_u32(&cfb, &kids, SUB_HEADER, 0x3705).unwrap_or(1);
        let (payload, mime, name) = match method {
            // An embedded message is a storage of property streams, not a
            // byte string: project it like the outer message, one level —
            // its own attachments stay inside its RFC 822 as labels only.
            5 => {
                let storage = kids.iter().copied().find(|&k| {
                    cfb.is_storage(k)
                        && crate::backend::cfb::same_name(cfb.entry_name(k), "__substg1.0_3701000D")
                });
                let projected = storage
                    .map(|s| project_entries(&cfb, &cfb.children_of(Some(s)), EMBEDDED_HEADER));
                (
                    projected.map(|p| p.rfc822),
                    Some("message/rfc822".to_string()),
                    // A display name is a subject, not a path (#564).
                    attachment_name(&cfb, &kids, enc)
                        .map(|n| format!("{}.eml", n.replace(['/', '\\'], "-"))),
                )
            }
            1 => {
                let data = kids
                    .iter()
                    .find(|&&k| {
                        crate::backend::cfb::same_name(cfb.entry_name(k), "__substg1.0_37010102")
                    })
                    .and_then(|&k| cfb.stream_by_index(k));
                (
                    data,
                    attachment_mime(&cfb, &kids, enc),
                    attachment_name(&cfb, &kids, enc),
                )
            }
            _ => (
                None,
                attachment_mime(&cfb, &kids, enc),
                attachment_name(&cfb, &kids, enc),
            ),
        };
        let hidden = fixed_u32(&cfb, &kids, SUB_HEADER, 0x7FFE).is_some_and(|v| v & 0xFF != 0);
        let mhtml_ref = fixed_u32(&cfb, &kids, SUB_HEADER, 0x3714).is_some_and(|f| f & 4 != 0);
        let content_id = read_string(&cfb, &kids, "3712", enc)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        out.push(MsgAttachment {
            name,
            mime,
            method,
            payload,
            inline: hidden || mhtml_ref || content_id.is_some(),
            content_id,
        });
    }
    Some(out)
}

/// `"Name <email>"`, bare email, or bare name — whatever the properties give.
fn address(name: Option<String>, email: Option<String>) -> Option<String> {
    let name = name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let email = email
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    match (name, email) {
        (Some(n), Some(e)) => Some(format!("{n} <{e}>")),
        (None, Some(e)) => Some(e),
        (Some(n), None) => Some(n),
        (None, None) => None,
    }
}

/// docling#5420's `_msg_sender_header` over the sender's display name and
/// address: the `From` header value to project and the fallback shown when
/// that header holds no mailbox. A sender inside an Exchange organisation
/// has a legacy DN (`/O=ORG/OU=…/CN=…`) where the address goes — no
/// addr-spec, so `Name </O=…>` lost the whole `From:` line (or leaked the
/// DN). Such a sender takes its SMTP address from PR_SENDER_SMTP_ADDRESS
/// (5D01) when one is recorded, else is the display name alone — the
/// PR_SENDER_NAME property, so `Doe, Jonathan` stays one quoted name and a
/// DN's `(FYDIBOHF23SPDLT)` group never reads as part of it.
fn sender_header(
    name: Option<String>,
    email: Option<String>,
    sender_name: Option<String>,
    smtp: Option<String>,
) -> (Option<String>, Option<String>) {
    let clean = |s: Option<String>| {
        s.map(|s| super::email::header_safe(&s))
            .filter(|s| !s.is_empty())
    };
    let (name, email, sender_name) = (clean(name), clean(email), clean(sender_name));
    if email.as_deref().is_some_and(|e| e.contains('@')) {
        // A real SMTP address: the sender as before.
        return (address(name, email), None);
    }
    let name = match email {
        // A DN: the sender name property over the name beside it.
        Some(_) => sender_name.or(name),
        None => name,
    };
    if let Some(smtp) = clean(smtp).filter(|s| s.contains('@')) {
        let from = match name {
            Some(n) => format!("{} <{smtp}>", super::email::quote_display_name(&n)),
            None => smtp,
        };
        return (Some(from), None);
    }
    let quoted = name.map(|n| super::email::quote_display_name(&n));
    (quoted.clone(), quoted)
}

/// The encoding of the storage's 8-bit (`001E`) string properties:
/// PR_MESSAGE_CODEPAGE (3FFD) when it names one we know (docling#5439);
/// without it the ANSI code page of the message locale (PR_MESSAGE_LOCALE_ID,
/// 3FF1), then the internet code page (PR_INTERNET_CPID, 3FDE), then
/// Windows-1252 (#1633). Most writers that omit 3FFD still record the
/// locale: a Russian Outlook's subject is cp1251, a Taiwanese one's Big5,
/// and read as cp1252 they were unreadable. The locale goes before the
/// internet code page, which names the body's charset and can differ from
/// the strings' (a German message with a Cyrillic body). Docling
/// (python-oxmsg) reads such strings as cp1252 — a documented divergence.
fn string8_encoding(cfb: &CompoundFile, root: &[usize], header: usize) -> Enc {
    let page = |id| fixed_u32(cfb, root, header, id).and_then(code_page_encoding);
    page(0x3FFD)
        .or_else(|| {
            fixed_u32(cfb, root, header, 0x3FF1)
                .and_then(lcid_code_page)
                .and_then(code_page_encoding)
        })
        .or_else(|| page(0x3FDE))
        .unwrap_or(encoding_rs::WINDOWS_1252)
}

/// The Windows ANSI code page of a locale id (LCID), from its primary
/// language — and its sublanguage where the script differs (Serbian, Bosnian,
/// Azeri and Uzbek in Cyrillic, Chinese in Taiwan / Hong Kong / Macao).
/// `None` for a locale without an ANSI page (Hindi, Armenian, …) or one
/// not listed, which then leaves the choice to the next property.
fn lcid_code_page(lcid: u32) -> Option<u32> {
    let lang = lcid & 0x3FF;
    let sub = (lcid >> 10) & 0x3F;
    Some(match lang {
        // Chinese: Traditional in Taiwan (1), Hong Kong (3), Macao (5).
        0x04 => match sub {
            1 | 3 | 5 => 950,
            _ => 936,
        },
        0x11 => 932,
        0x12 => 949,
        0x1E => 874,
        0x2A => 1258,
        0x08 => 1253,
        0x0D => 1255,
        0x01 | 0x20 | 0x29 | 0x8C => 1256,
        0x25..=0x27 => 1257,
        0x1F => 1254,
        // Azeri, Uzbek: Latin (1) is Turkish-page, Cyrillic (2) is 1251.
        0x2C | 0x43 => match sub {
            2 => 1251,
            _ => 1254,
        },
        // Croatian / Serbian / Bosnian share 0x1A: the Cyrillic sublanguages
        // (Serbian 3, 7, 10, 12; Bosnian 8) are 1251, the Latin ones 1250.
        0x1A => match sub {
            3 | 7 | 8 | 10 | 12 => 1251,
            _ => 1250,
        },
        0x05 | 0x0E | 0x15 | 0x18 | 0x1B | 0x1C | 0x24 => 1250,
        0x02 | 0x19 | 0x22 | 0x23 | 0x28 | 0x2F | 0x3F | 0x40 | 0x44 | 0x50 | 0x6D | 0x85 => 1251,
        // Western European and the other Latin-script languages Windows
        // gives cp1252.
        0x03 | 0x06 | 0x07 | 0x09 | 0x0A | 0x0B | 0x0C | 0x0F | 0x10 | 0x13 | 0x14 | 0x16
        | 0x17 | 0x1D | 0x21 | 0x2D | 0x36 | 0x38 | 0x3E | 0x41 | 0x56 | 0x62 | 0x6E => 1252,
        _ => return None,
    })
}

/// A Windows code page id → its encoding (python-oxmsg's
/// `encoding_from_codepage` over the pages encoding_rs knows). `None` for
/// an unknown page, which then reads as the default.
pub(super) fn code_page_encoding(cp: u32) -> Option<Enc> {
    use encoding_rs::*;
    Some(match cp {
        65001 => UTF_8,
        932 => SHIFT_JIS,
        936 => GBK,
        54936 => GB18030,
        949 => EUC_KR,
        950 => BIG5,
        51932 | 20932 => EUC_JP,
        50220..=50222 => ISO_2022_JP,
        866 => IBM866,
        874 => WINDOWS_874,
        1250 => WINDOWS_1250,
        1251 => WINDOWS_1251,
        1252 | 20127 | 28591 => WINDOWS_1252,
        1253 => WINDOWS_1253,
        1254 => WINDOWS_1254,
        1255 => WINDOWS_1255,
        1256 => WINDOWS_1256,
        1257 => WINDOWS_1257,
        1258 => WINDOWS_1258,
        10000 => MACINTOSH,
        20866 => KOI8_R,
        21866 => KOI8_U,
        28592 => ISO_8859_2,
        28593 => ISO_8859_3,
        28594 => ISO_8859_4,
        28595 => ISO_8859_5,
        28596 => ISO_8859_6,
        28597 => ISO_8859_7,
        28598 | 38598 => ISO_8859_8,
        28603 => ISO_8859_13,
        28605 => ISO_8859_15,
        _ => return None,
    })
}

type Enc = &'static encoding_rs::Encoding;

/// A string property from `entries` (a storage's children): the UTF-16LE
/// variant (`001F`) first, then the 8-bit one (`001E`) in `enc` — the
/// message's code page ([`string8_encoding`]), a Shift-JIS / GB2312 / Big5
/// subject or body no longer mojibake (docling#5439).
fn read_string(cfb: &CompoundFile, entries: &[usize], id: &str, enc: Enc) -> Option<String> {
    read_string_in(cfb, entries, id, &[enc])
}

/// [`read_string`] with candidate encodings for the 8-bit variant: the
/// first that decodes the bytes without error, else the first, lossily.
fn read_string_in(cfb: &CompoundFile, entries: &[usize], id: &str, encs: &[Enc]) -> Option<String> {
    let enc = encs[0];
    let find = |suffix: &str| -> Option<Vec<u8>> {
        let want = format!("__substg1.0_{id}{suffix}");
        entries
            .iter()
            .find(|&&i| crate::backend::cfb::same_name(cfb.entry_name(i), &want))
            .and_then(|&i| cfb.stream_by_index(i))
    };
    if let Some(b) = find("001F") {
        // Surrogate pairs included: an emoji is two units (#1507).
        let units = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]]));
        let s: String = char::decode_utf16(units)
            .map(|c| c.unwrap_or('\u{FFFD}'))
            .collect();
        return Some(s.trim_end_matches('\0').to_string());
    }
    if let Some(b) = find("001E") {
        // Trailing NULs off: writers pad 8-bit strings with them
        // (docling#5552's `msg_8bit_nul_terminated.msg`).
        let end = b.iter().rposition(|&x| x != 0).map_or(0, |p| p + 1);
        let bytes = b.get(..end).unwrap_or_default();
        let clean = encs.iter().find_map(|e| {
            let (s, had_errors) = e.decode_without_bom_handling(bytes);
            (!had_errors).then_some(s)
        });
        let s = clean.unwrap_or_else(|| enc.decode_without_bom_handling(bytes).0);
        return Some(s.into_owned());
    }
    None
}

/// A binary property stream (`__substg1.0_<id>`, `id` with its `0102`
/// type suffix) among `entries`, as stored.
fn read_binary(cfb: &CompoundFile, entries: &[usize], id: &str) -> Option<Vec<u8>> {
    let want = format!("__substg1.0_{id}");
    entries
        .iter()
        .find(|&&i| crate::backend::cfb::same_name(cfb.entry_name(i), &want))
        .and_then(|&i| cfb.stream_by_index(i))
}

/// A fixed-size property's raw 8-byte value from `__properties_version1.0`:
/// a `header` of 32 bytes at the root storage, 24 in an embedded message's,
/// 8 in recipient / attachment storages, then 16-byte records — u16 type,
/// u16 id, u32 flags, 8-byte value.
fn fixed_raw(cfb: &CompoundFile, entries: &[usize], header: usize, id: u16) -> Option<[u8; 8]> {
    let stream = entries
        .iter()
        .find(|&&i| crate::backend::cfb::same_name(cfb.entry_name(i), "__properties_version1.0"))
        .and_then(|&i| cfb.stream_by_index(i))?;
    find_fixed(&stream, header, id)
}

/// The record `id` in a fixed-property `stream` read from its `header`.
/// Only the storage's own alignment is scanned, and a record counts only
/// when its type is a fixed-size one: a scan from the wrong offset reads
/// bytes 2–3 of a *value* as the id, and a FILETIME's middle bytes cycle
/// through every id every few minutes — `0x3705` (attach method) among
/// them, which made one attachment in ~11 000 read as "method 0x37050003",
/// no payload (#564).
fn find_fixed(stream: &[u8], header: usize, id: u16) -> Option<[u8; 8]> {
    let body = stream.get(header..)?;
    body.chunks_exact(16)
        .find(|rec| {
            let ptype = u16::from_le_bytes([rec[0], rec[1]]);
            let rid = u16::from_le_bytes([rec[2], rec[3]]);
            rid == id && is_fixed_type(ptype)
        })
        .and_then(|rec| rec[8..16].try_into().ok())
}

/// The MAPI property types a 16-byte record holds in place ([MS-OXCDATA]
/// 2.11.1): integers, floats, booleans, currency, times, error codes.
fn is_fixed_type(ptype: u16) -> bool {
    matches!(
        ptype,
        0x0002 | 0x0003 | 0x0004 | 0x0005 | 0x0006 | 0x0007 | 0x000A | 0x000B | 0x0014 | 0x0040
    )
}

fn fixed_u32(cfb: &CompoundFile, entries: &[usize], header: usize, id: u16) -> Option<u32> {
    fixed_raw(cfb, entries, header, id).map(|v| u32::from_le_bytes([v[0], v[1], v[2], v[3]]))
}

/// A FILETIME property (100 ns ticks since 1601-01-01 UTC) as Unix seconds.
fn fixed_filetime(cfb: &CompoundFile, entries: &[usize], header: usize, id: u16) -> Option<i64> {
    let ticks = fixed_raw(cfb, entries, header, id).map(u64::from_le_bytes)?;
    if ticks == 0 {
        return None;
    }
    Some((ticks / 10_000_000) as i64 - 11_644_473_600)
}

/// Unix seconds → an RFC 2822 date header (`Tue, 20 May 2026 10:30:00 +0000`).
/// Hand-rolled civil-from-days (Howard Hinnant's algorithm) — the converter
/// carries no date-time dependency.
fn rfc2822_utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (h, m, s) = (tod / 3600, (tod / 60) % 60, tod % 60);
    // 1970-01-01 was a Thursday.
    let weekday = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][days.rem_euclid(7) as usize];
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    let month_name = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][(month - 1) as usize];
    format!("{weekday}, {day} {month_name} {year} {h:02}:{m:02}:{s:02} +0000")
}

#[cfg(test)]
mod tests {
    /// #564: an attachment storage (8-byte header) whose first record is a
    /// FILETIME with `0x3705` in its value's bytes 2–3. A scan from the root
    /// offset (32) lands on that value and reads it as the attach-method
    /// record; the storage's own alignment finds the real method (1).
    #[test]
    fn fixed_property_scan_keeps_its_alignment() {
        let mut stream = vec![0u8; 8];
        let rec = |ptype: u16, id: u16, value: [u8; 8]| {
            let mut r = Vec::new();
            r.extend_from_slice(&ptype.to_le_bytes());
            r.extend_from_slice(&id.to_le_bytes());
            r.extend_from_slice(&6u32.to_le_bytes());
            r.extend_from_slice(&value);
            r
        };
        // PR_CREATION_TIME: ticks 0x01DC3A2B37051240 — bytes 2–3 = 0x3705.
        stream.extend(rec(0x0040, 0x3007, 0x01DC_3A2B_3705_1240u64.to_le_bytes()));
        stream.extend(rec(
            0x0003,
            0x3705,
            1u32.to_le_bytes()
                .into_iter()
                .chain([0; 4])
                .collect::<Vec<_>>()
                .try_into()
                .unwrap(),
        ));
        stream.extend(rec(0x000B, 0x7FFE, [0; 8]));
        // The storage's alignment: method 1.
        let method = super::find_fixed(&stream, 8, 0x3705).unwrap();
        assert_eq!(u32::from_le_bytes(method[..4].try_into().unwrap()), 1);
        // The root alignment would have read the FILETIME's value as a
        // record (type 0x3A2B, id 0x3705) — rejected by the type check.
        assert_eq!(super::find_fixed(&stream, 32, 0x3705), None);
        assert_eq!(super::find_fixed(&stream, 8, 0x7FFE), Some([0; 8]));
        assert_eq!(super::find_fixed(&stream, 8, 0x0039), None);
    }

    /// A `.msg` of `streams` (`(name, bytes)` at the root) with the root
    /// fixed properties `fixed` (`(type, id, u32 value)`).
    fn build_msg(streams: &[(&str, Vec<u8>)], fixed: &[(u16, u16, u32)]) -> Vec<u8> {
        use std::io::Write;
        let mut props = vec![0u8; 32];
        for &(ptype, id, v) in fixed {
            props.extend_from_slice(&ptype.to_le_bytes());
            props.extend_from_slice(&id.to_le_bytes());
            props.extend_from_slice(&6u32.to_le_bytes());
            props.extend_from_slice(&v.to_le_bytes());
            props.extend_from_slice(&[0; 4]);
        }
        let mut file = cfb::CompoundFile::create(std::io::Cursor::new(Vec::new())).unwrap();
        let mut put = |name: &str, bytes: &[u8]| {
            file.create_stream(format!("/{name}"))
                .unwrap()
                .write_all(bytes)
                .unwrap();
        };
        put("__properties_version1.0", &props);
        for (name, bytes) in streams {
            put(name, bytes);
        }
        file.flush().unwrap();
        file.into_inner().into_inner()
    }

    fn utf16(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    fn rfc822(msg: &[u8]) -> String {
        String::from_utf8(super::project(msg).unwrap().rfc822).unwrap()
    }

    /// docling#5439: 8-bit (`001E`) strings are read in PR_MESSAGE_CODEPAGE
    /// (3FFD), the body in PR_INTERNET_CPID (3FDE) when set — a Shift-JIS
    /// subject and a GBK body are no longer cp1252 mojibake. Without a code
    /// page the old cp1252 reading stands, trailing NUL padding dropped.
    #[test]
    fn eight_bit_strings_follow_the_message_code_page() {
        let (subject, _, _) = encoding_rs::SHIFT_JIS.encode("会議の議事録");
        let (body, _, _) = encoding_rs::GBK.encode("你好，世界。");
        let msg = build_msg(
            &[
                ("__substg1.0_0037001E", subject.to_vec()),
                ("__substg1.0_1000001E", body.to_vec()),
            ],
            &[(0x0003, 0x3FFD, 932), (0x0003, 0x3FDE, 936)],
        );
        let out = rfc822(&msg);
        assert!(out.contains("Subject: 会議の議事録\r\n"), "{out}");
        assert!(out.ends_with("\r\n\r\n你好，世界。"), "{out}");

        let msg = build_msg(
            &[("__substg1.0_0037001E", b"Caf\xe9 \x80\0\0\0".to_vec())],
            &[],
        );
        assert!(rfc822(&msg).contains("Subject: Café €\r\n"));
        // An unknown code page reads as the default.
        assert!(super::code_page_encoding(12345).is_none());
    }

    /// #1633: without PR_MESSAGE_CODEPAGE the strings follow the locale
    /// (3FF1) — ahead of the internet code page, which names the body's —
    /// then the internet code page; a body that is not text in its
    /// announced page is read in the message's.
    #[test]
    fn eight_bit_strings_without_a_code_page_follow_the_locale() {
        let cp1251 = |s: &str| encoding_rs::WINDOWS_1251.encode(s).0.into_owned();
        let latin1 = |s: &str| encoding_rs::WINDOWS_1252.encode(s).0.into_owned();
        // POI's ASCII_CP1251_LCID1049.msg: Russian locale, no 3FFD.
        let msg = build_msg(
            &[
                (
                    "__substg1.0_0037001E",
                    cp1251("Subject автоматически Subject"),
                ),
                ("__substg1.0_1000001E", cp1251("Body автоматически Body")),
            ],
            &[(0x0003, 0x3FF1, 1049), (0x0003, 0x3FDE, 1251)],
        );
        let out = rfc822(&msg);
        assert!(
            out.contains("Subject: Subject автоматически Subject\r\n"),
            "{out}"
        );
        assert!(out.ends_with("Body автоматически Body"), "{out}");
        // Taiwan: Big5.
        let (big5, ..) = encoding_rs::BIG5.encode("MSG 格式測試");
        let msg = build_msg(
            &[("__substg1.0_0037001E", big5.into_owned())],
            &[(0x0003, 0x3FF1, 1028)],
        );
        assert!(rfc822(&msg).contains("Subject: MSG 格式測試\r\n"));
        // German locale, Cyrillic internet code page: the subject is German.
        let msg = build_msg(
            &[("__substg1.0_0037001E", latin1("Subject öäü Subject"))],
            &[(0x0003, 0x3FF1, 1031), (0x0003, 0x3FDE, 1251)],
        );
        assert!(rfc822(&msg).contains("Subject: Subject öäü Subject\r\n"));
        // No locale: the internet code page.
        let msg = build_msg(
            &[("__substg1.0_0037001E", cp1251("Тема"))],
            &[(0x0003, 0x3FDE, 1251)],
        );
        assert!(rfc822(&msg).contains("Subject: Тема\r\n"));
        // 3FFD still wins over the locale.
        let msg = build_msg(
            &[("__substg1.0_0037001E", latin1("Café"))],
            &[(0x0003, 0x3FFD, 1252), (0x0003, 0x3FF1, 1049)],
        );
        assert!(rfc822(&msg).contains("Subject: Café\r\n"));
        // POI's ASCII_UTF-8_CP1252_LCID1031.msg: UTF-8 announced, cp1252 written.
        let msg = build_msg(
            &[("__substg1.0_1000001E", latin1("Body öäü Body"))],
            &[(0x0003, 0x3FF1, 1031), (0x0003, 0x3FDE, 65001)],
        );
        assert!(rfc822(&msg).ends_with("Body öäü Body"));
        // Valid UTF-8 stays UTF-8.
        let msg = build_msg(
            &[("__substg1.0_1000001E", "Body öäü Body".as_bytes().to_vec())],
            &[(0x0003, 0x3FF1, 1031), (0x0003, 0x3FDE, 65001)],
        );
        assert!(rfc822(&msg).ends_with("Body öäü Body"));
        assert_eq!(super::lcid_code_page(0x0C04), Some(950));
        assert_eq!(super::lcid_code_page(0x0804), Some(936));
        assert_eq!(super::lcid_code_page(0x0C1A), Some(1251));
        assert_eq!(super::lcid_code_page(0x041A), Some(1250));
        assert_eq!(super::lcid_code_page(0x0439), None);
    }

    /// #1507: a character outside the BMP is a surrogate pair, one character;
    /// half of one is still one U+FFFD.
    #[test]
    fn a_surrogate_pair_is_one_character() {
        let mut body = utf16("Sign 𠮷 end ");
        body.extend(0xD83Du16.to_le_bytes());
        let msg = build_msg(
            &[
                ("__substg1.0_0037001F", utf16("Launch 🚀")),
                ("__substg1.0_1000001F", body),
            ],
            &[],
        );
        let out = rfc822(&msg);
        assert!(out.contains("Subject: Launch 🚀\r\n"), "{out}");
        assert!(out.ends_with("\r\n\r\nSign 𠮷 end \u{FFFD}"), "{out}");
    }

    /// #1507: a message with an HTML body alone keeps its text — in the code
    /// page the page states, else the message's — and a plain body still
    /// comes first.
    #[test]
    fn an_html_only_message_keeps_its_body() {
        const BINARY: &str = "__substg1.0_10130102";
        let text = |streams: &[(&str, Vec<u8>)], cpid: Option<u32>| {
            use crate::backend::DeclarativeBackend;
            let fixed: Vec<_> = cpid.iter().map(|&cp| (0x0003, 0x3FDE, cp)).collect();
            let source = crate::source::SourceDocument::from_bytes(
                "t.msg",
                crate::format::InputFormat::Email,
                build_msg(streams, &fixed),
            );
            let doc = crate::backend::email::EmailBackend::default().convert(&source);
            doc.unwrap().export_to_markdown().trim().to_string()
        };
        let html = "<html><body><h1>Plan</h1><p>Café <b>now</b></p></body></html>";
        let expected = "# Plan\n\nCafé **now**";
        let meta = html.replace("<html>", "<html><meta charset=\"windows-1252\">");
        let latin1 = |s: &str| encoding_rs::WINDOWS_1252.encode(s).0.into_owned();

        for (streams, cpid) in [
            (vec![(BINARY, html.as_bytes().to_vec())], None),
            // UTF-8 whatever the message says, and the page's own charset.
            (vec![(BINARY, html.as_bytes().to_vec())], Some(1252)),
            (vec![(BINARY, latin1(&meta))], Some(932)),
            // Decoded already: the charset in it is not this string's.
            (vec![("__substg1.0_1013001F", utf16(&meta))], None),
            // A blank plain body is no body.
            (
                vec![
                    (BINARY, html.as_bytes().to_vec()),
                    ("__substg1.0_1000001F", utf16(" \r\n\0")),
                ],
                None,
            ),
        ] {
            assert_eq!(text(&streams, cpid), expected, "{streams:?} {cpid:?}");
        }

        let (jis, ..) = encoding_rs::SHIFT_JIS.encode("<p>会議の議事録</p>");
        assert_eq!(text(&[(BINARY, jis.to_vec())], Some(932)), "会議の議事録");
        // ISO-2022-JP is all ASCII bytes.
        let (jp, ..) = encoding_rs::ISO_2022_JP.encode("<p>会議</p>");
        assert_eq!(text(&[(BINARY, jp.to_vec())], Some(50220)), "会議");

        let both = [
            (BINARY, html.as_bytes().to_vec()),
            ("__substg1.0_1000001F", utf16("Plain words")),
        ];
        assert_eq!(text(&both, None), "Plain words");
    }

    /// docling#5420: an Exchange sender (a legacy DN where the address
    /// goes) is its PR_SENDER_SMTP_ADDRESS when one is recorded, else its
    /// display name alone — quoted, one name, shown through the fallback.
    #[test]
    fn exchange_senders_lose_their_legacy_dn() {
        let dn =
            "/O=EXAMPLE/OU=EXCHANGE ADMINISTRATIVE GROUP (FYDIBOHF23SPDLT)/CN=RECIPIENTS/CN=JDOE";
        let streams = |smtp: Option<&str>| {
            let mut s = vec![
                ("__substg1.0_0C1A001F", utf16("Doe, Jonathan")),
                ("__substg1.0_0C1F001F", utf16(dn)),
                ("__substg1.0_1000001F", utf16("Hi.")),
            ];
            if let Some(smtp) = smtp {
                s.push(("__substg1.0_5D01001F", utf16(smtp)));
            }
            s
        };
        let p = super::project(&build_msg(&streams(None), &[])).unwrap();
        let out = String::from_utf8(p.rfc822).unwrap();
        assert!(out.starts_with("From: \"Doe, Jonathan\"\r\n"), "{out}");
        assert!(!out.contains("FYDIBOHF23SPDLT"), "{out}");
        assert_eq!(p.sender_fallback.as_deref(), Some("\"Doe, Jonathan\""));

        let p = super::project(&build_msg(&streams(Some("jdoe@example.com")), &[])).unwrap();
        let out = String::from_utf8(p.rfc822).unwrap();
        assert!(
            out.starts_with("From: \"Doe, Jonathan\" <jdoe@example.com>\r\n"),
            "{out}"
        );
        assert_eq!(p.sender_fallback, None);

        // A real SMTP sender is untouched.
        assert_eq!(
            super::sender_header(
                Some("Alice".into()),
                Some("alice@example.com".into()),
                None,
                None
            ),
            (Some("Alice <alice@example.com>".into()), None)
        );
    }

    #[test]
    fn civil_conversion_matches_known_dates() {
        // 2026-05-20 10:30:00 UTC (the .msg fixtures' PR_CLIENT_SUBMIT_TIME)
        // and the epoch edge.
        assert_eq!(
            super::rfc2822_utc(1_779_273_000),
            "Wed, 20 May 2026 10:30:00 +0000"
        );
        assert_eq!(super::rfc2822_utc(0), "Thu, 1 Jan 1970 00:00:00 +0000");
    }

    #[test]
    fn message_stream_names_are_case_insensitive() {
        let mut msg = build_msg(
            &[
                ("__substg1.0_0037001F", utf16("Subject text")),
                ("__substg1.0_1000001F", utf16("Message body")),
            ],
            &[],
        );
        let expected = rfc822(&msg);
        for name in [
            "__properties_version1.0",
            "__substg1.0_0037001F",
            "__substg1.0_1000001F",
        ] {
            let from: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let changed = if name.contains("0037") {
                name.to_ascii_lowercase()
            } else {
                name.to_ascii_uppercase()
            };
            let to: Vec<u8> = changed.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let off = msg
                .windows(from.len())
                .position(|w| w == from.as_slice())
                .expect("stream name");
            msg[off..off + to.len()].copy_from_slice(&to);
        }
        assert_eq!(
            crate::sniff::detect(&msg),
            Some(crate::format::InputFormat::Email)
        );
        assert_eq!(rfc822(&msg), expected);
    }
}
