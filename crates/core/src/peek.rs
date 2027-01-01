//! A first look at a file or a folder: only as much as fits beside the files, and never anything that could hang.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use crate::list::{self, Entry, SortBy};

/// As many bytes of a text as are read.
pub const TEXT: usize = 64 << 10;

/// The start of a text, ready to draw: lines end in "\n", tabs are spaces and nothing in it is invisible.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Text { pub text: String, /** The file goes on. */ pub more: bool, /** Which of it are headings. */ pub heads: Vec<(u32, u32)>, /** Its lines are cut where there's no more room. */ pub flat: bool }

/// Opens a regular file. A pipe would wait for someone to write to it, and opening a device can set something off.
pub fn open(p: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let regular = |m: fs::Metadata| if m.is_file() { Ok(()) } else { Err(io::Error::from(io::ErrorKind::InvalidInput)) };
    regular(fs::metadata(p)?)?;
    let f = File::options().read(true).custom_flags((rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::NOCTTY).bits() as i32).open(p)?;
    // It may have become something else in between.
    regular(f.metadata()?)?;
    Ok(f)
}

/// None if it isn't text. `sure` when its type says it is, which forgives a few odd bytes.
pub fn text(f: File, sure: bool) -> io::Result<Option<Text>> {
    let mut b = Vec::new();
    f.take(TEXT as u64 + 1).read_to_end(&mut b)?;
    let more = b.len() > TEXT;
    b.truncate(TEXT);
    Ok(decode(&b, more, sure).map(|s| Text { text: tidy(&s), more, ..Text::default() }))
}

fn decode(b: &[u8], more: bool, sure: bool) -> Option<String> {
    let wide = |b: &[u8], one: fn([u8; 2]) -> u16| String::from_utf16_lossy(&b.chunks_exact(2).map(|c| one([c[0], c[1]])).collect::<Vec<_>>());
    match b { [0xff, 0xfe, b @ ..] => return Some(wide(b, u16::from_le_bytes)), [0xfe, 0xff, b @ ..] => return Some(wide(b, u16::from_be_bytes)), _ => {} }
    if b.contains(&0) { return None; }
    // The cut may have gone through the last character.
    let b = match std::str::from_utf8(b) { Err(e) if more && e.error_len().is_none() => &b[..e.valid_up_to()], _ => b };
    if sure && std::str::from_utf8(b).is_err() && let Some(s) = chinese(b, more) { return Some(s); }
    let s = String::from_utf8_lossy(b);
    let (all, odd) = s.chars().fold((0, 0), |(n, odd), c| (n + 1, odd + (c == '\u{fffd}' || c.is_control() && !"\n\r\t\u{c}\u{1b}".contains(c)) as usize));
    (odd == 0 || sure && odd * 10 < all).then(|| s.into_owned())
}

/// Text in the encoding Chinese files had before UTF-8. Nearly any bytes are some characters in it, so most of them
/// have to be common ones: the punctuation and the 3755 characters that GB2312 lists first. Accents in a European text,
/// or UTF-8 with a broken byte, hardly ever come out as those.
fn chinese(b: &[u8], cut: bool) -> Option<String> {
    let s = crate::convert(b, c"GB18030", cut)?;
    if s.chars().any(|c| c.is_control() && !"\n\r\t\u{c}\u{1b}".contains(c)) { return None; }
    let (mut i, mut all, mut common) = (0, 0, 0);
    while i < b.len() {
        if b[i] < 0x81 { i += 1; continue; }
        let four = b.get(i + 1).is_some_and(|c| c.is_ascii_digit());
        all += 1;
        common += (matches!(b[i], 0xa1 | 0xa3 | 0xb0..=0xd7) && b.get(i + 1).is_some_and(|c| *c >= 0xa1)) as usize;
        i += if four { 4 } else { 2 };
    }
    (common * 10 >= all * 7).then_some(s)
}

/// How many columns of a fixed-width font a character takes.
pub fn columns(c: char) -> usize {
    match c {
        '\0'..='\u{2ff}' => 1,
        '\u{300}'..='\u{36f}' | '\u{200b}'..='\u{200f}' | '\u{fe00}'..='\u{fe0f}' => 0,
        '\u{1100}'..='\u{115f}' | '\u{2e80}'..='\u{a4cf}' | '\u{ac00}'..='\u{d7a3}' | '\u{f900}'..='\u{faff}' | '\u{fe30}'..='\u{fe6f}' | '\u{ff00}'..='\u{ff60}' | '\u{ffe0}'..='\u{ffe6}' | '\u{1f300}'..='\u{1faff}' | '\u{20000}'..='\u{3fffd}' => 2,
        _ => 1,
    }
}

pub(crate) fn tidy(s: &str) -> String {
    let (mut out, mut at) = (String::with_capacity(s.len()), 0);
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' if chars.peek() == Some(&'\n') => {}
            '\n' | '\r' => { out.push('\n'); at = 0; }
            '\t' => { let n = 4 - at % 4; out.extend(std::iter::repeat_n(' ', n)); at += n; }
            // Marks for the order of bytes or of reading would only confuse.
            '\u{feff}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {}
            c if c.is_control() => {}
            c => { out.push(c); at += columns(c); }
        }
    }
    // The end of the last line isn't another line.
    if out.ends_with('\n') { out.pop(); }
    out
}

/// A folder's first entries, sorted, and how many come after them.
#[derive(Clone, Debug, Default)]
pub struct Folder { pub entries: Vec<Entry>, pub more: usize, /** It's what's in an archive. */ pub pack: Option<Pack> }
/// Whether there's more in an archive than was read, how many files that was, and how large they are unpacked, if that's known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pack { pub cut: bool, pub files: u64, pub size: Option<u64> }

/// Lists `dir`, but stops at `most` entries. None when `stop` was set meanwhile.
///
/// Names alone are quick to get. Everything else takes a look at each file, so only those that are kept get one,
/// unless the order depends on it. In a huge or far folder it's by name even then.
pub fn folder(dir: &Path, by: SortBy, descending: bool, hidden: bool, most: usize, stop: &AtomicBool) -> io::Result<Option<Folder>> {
    let mut v = vec![];
    for e in fs::read_dir(dir)? {
        if stop.load(Relaxed) { return Ok(None); }
        let Ok(e) = e else { continue };
        let (path, kind) = (e.path(), e.file_type());
        let is_link = kind.as_ref().is_ok_and(|k| k.is_symlink());
        let is_dir = kind.is_ok_and(|k| k.is_dir()) || is_link && path.is_dir();
        let name = { use std::os::unix::ffi::OsStrExt; list::shown(e.file_name().as_bytes()) };
        let e = Entry { name, path, is_dir, is_link, far: false, size: 0, modified: None, mode: 0, mime: "" };
        if hidden || !e.hidden() { v.push(e); }
    }
    let quick = by == SortBy::Name || v.len() > if crate::remote::is_remote(dir) { 500 } else { 20_000 };
    let full = |v: Vec<Entry>| { let mut out = Vec::with_capacity(v.len()); for e in v { if stop.load(Relaxed) { return None; } out.extend(Entry::read(e.path)); } Some(out) };
    if !quick { let Some(f) = full(v) else { return Ok(None) }; v = f; }
    list::sort(&mut v, if quick { SortBy::Name } else { by }, descending && (!quick || by == SortBy::Name));
    let more = v.len().saturating_sub(most);
    v.truncate(most);
    if quick { let Some(f) = full(v) else { return Ok(None) }; v = f; }
    v.shrink_to_fit();
    Ok(Some(Folder { entries: v, more, pack: None }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_made_fit_to_draw() {
        assert_eq!(tidy("a\tb\r\n\tc\rd\u{1b}[1m\u{202e}\u{feff}e\n"), "a   b\n    c\nd[1me");
        assert_eq!(tidy("中\tx\n\n"), "中  x\n");
        assert_eq!(tidy(""), "");
    }

    #[test]
    fn only_text_passes_for_text() {
        let d = |b: &[u8], sure| decode(b, false, sure);
        assert_eq!(d(b"", false).as_deref(), Some(""));
        assert_eq!((d(b"PK\0\x03", true), d(b"\x01\x02\x03\x04ab", true)), (None, None));
        // One stray byte among many.
        assert!(d(b"caf\xe9 au lait, s'il vous plait", true).unwrap().starts_with("caf\u{fffd} au"));
        assert_eq!(d(b"caf\xe9 au lait, s'il vous plait", false), None);
        assert_eq!(d(b"\xff\xfeh\0i\0", false).as_deref(), Some("hi"));
        assert_eq!(d(b"\xfe\xff\0h\0i", false).as_deref(), Some("hi"));
        // Cut in the middle of a character, which only counts when there was a cut.
        assert_eq!(decode("ab中".as_bytes().split_last().unwrap().1, true, false).as_deref(), Some("ab"));
        assert_eq!(d("ab中".as_bytes().split_last().unwrap().1, false), None);
    }

    #[test]
    fn chinese_text_from_before_utf8_is_read() {
        let gb = |s: &str| {
            let mut c = std::process::Command::new("iconv").args(["-f", "UTF-8", "-t", "GB18030"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
            std::io::Write::write_all(&mut c.stdin.take().unwrap(), s.as_bytes()).unwrap();
            c.wait_with_output().unwrap().stdout
        };
        for s in ["你好", "第一章　开始\r\n他说：“今天天气不错。”\nabc 123\n", "姓名,电话\n张三,123\n龑,456\n饕餮盛宴，非常好吃的一顿饭"] {
            assert_eq!(decode(&gb(s), false, true).as_deref(), Some(s));
            // Only where the type says it's text.
            assert_eq!(decode(&gb(s), false, false), None);
        }
        // Cut in the middle of a character, which only counts when there was a cut.
        let mut b = gb("一二三四五");
        b.pop();
        assert_eq!(decode(&b, true, true).as_deref(), Some("一二三四"));
        assert_ne!(decode(&b, false, true).as_deref(), Some("一二三四"));
        // Four bytes for one character, all but the first gone.
        let mut b = gb("一二三四五六七八九\u{20000}");
        b.truncate(b.len() - 1);
        assert_eq!(decode(&b, true, true).as_deref(), Some("一二三四五六七八九"));
    }
    #[test]
    fn other_text_isnt_taken_for_chinese() {
        let latin = |s: &str| s.chars().map(|c| c as u8).collect::<Vec<_>>();
        for s in ["café au lait", "Größe über", "déjà vu, naïve façade", "El niño está aquí", "«Où êtes-vous ?» dit-elle", "é", "Ærø smørrebrød", "Año, señor"] {
            assert!(chinese(&latin(s), false).is_none() && chinese(&latin(s), true).is_none(), "{s}");
        }
        // UTF-8 with one bad byte stays what it is, whatever that makes of the rest.
        let mut b = "这是一段中文，里面有一个坏掉的字节。继续写下去，看看结果如何。".repeat(4).into_bytes();
        b[40] = 0xff;
        assert!(decode(&b, false, true).unwrap().contains("继续写下去"));
        b.remove(40);
        assert!(decode(&b, false, true).unwrap().contains("继续写下去"));
    }

    #[test]
    fn long_files_are_read_in_part_and_pipes_never() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a");
        std::fs::write(&p, "中".repeat(TEXT)).unwrap();
        let t = text(open(&p).unwrap(), false).unwrap().unwrap();
        assert!(t.more && t.text.len() <= TEXT && t.text.chars().all(|c| c == '中'));
        std::fs::write(&p, vec![b'x'; TEXT]).unwrap();
        assert!(!text(open(&p).unwrap(), true).unwrap().unwrap().more);
        assert!(open(d.path()).is_err() && open(&d.path().join("none")).is_err());
        let pipe = d.path().join("pipe");
        rustix::fs::mknodat(rustix::fs::CWD, &pipe, rustix::fs::FileType::Fifo, rustix::fs::Mode::RUSR, 0).unwrap();
        assert_eq!(open(&pipe).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn folders_are_cut_after_sorting() {
        let d = tempfile::tempdir().unwrap();
        for (n, size) in [("b10", 1), ("b2", 3), (".h", 9), ("a", 2)] { std::fs::write(d.path().join(n), vec![0; size]).unwrap(); }
        std::fs::create_dir(d.path().join("z")).unwrap();
        let go = AtomicBool::new(false);
        let f = |by, down, hidden, most| { let f = folder(d.path(), by, down, hidden, most, &go).unwrap().unwrap(); (f.entries.iter().map(|e| e.name.clone()).collect::<Vec<_>>().join(" "), f.more) };
        assert_eq!(f(SortBy::Name, false, false, 3), ("z a b2".into(), 1));
        assert_eq!(f(SortBy::Name, true, true, 9), ("z b10 b2 a .h".into(), 0));
        assert_eq!(f(SortBy::Size, true, false, 2), ("z b2".into(), 2));
        assert!(folder(d.path(), SortBy::Name, false, false, 9, &AtomicBool::new(true)).unwrap().is_none());
        assert!(folder(&d.path().join("none"), SortBy::Name, false, false, 9, &go).is_err());
    }
}
