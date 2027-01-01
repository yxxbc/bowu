use std::path::{Path, PathBuf};
use std::time::SystemTime;
use std::{cmp::Ordering, fs, io};

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_link: bool,
    /// Reading it means a trip over the network, also where that's only what a link leads to.
    pub far: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub mode: u32,
    pub mime: &'static str,
}

/// A name as it can be shown on screen: UTF-8 as it is, but control characters and
/// bytes that aren't UTF-8 written out as `\xNN`.
pub fn shown(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    let mut rest = bytes;
    let push = |out: &mut String, s: &str| {
        for c in s.chars() {
            if c.is_control() { out.push_str(&format!("\\x{:02X}", c as u32)); } else { out.push(c); }
        }
    };
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(s) => { push(&mut out, s); break; }
            Err(e) => {
                let good = e.valid_up_to();
                if good > 0 { push(&mut out, std::str::from_utf8(&rest[..good]).unwrap()); }
                let bad = e.error_len().unwrap_or(rest.len() - good);
                for b in &rest[good..good + bad] { out.push_str(&format!("\\x{b:02X}")); }
                rest = &rest[good + bad..];
            }
        }
    }
    out
}

impl Entry {
    pub fn hidden(&self) -> bool { self.name.starts_with('.') || self.name.ends_with('~') }

    pub fn read(path: PathBuf) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        let own = fs::symlink_metadata(&path)?;
        let is_link = own.file_type().is_symlink();
        // A link to a folder opens as one; a broken link still shows up as a file.
        let (m, real) = if is_link { follow(&path).unwrap_or((own, None)) } else { (own, None) };
        use std::os::unix::ffi::OsStrExt;
        let raw = path.file_name().unwrap_or(path.as_os_str());
        let name = shown(raw.as_bytes());
        let mime = if m.is_dir() { "inode/directory" } else { crate::mime::of_file(&path, &raw.to_string_lossy(), real.as_deref(), &m) };
        Ok(Entry { is_dir: m.is_dir(), is_link, far: crate::remote::is_remote(real.as_deref().unwrap_or(&path)), size: m.len(), modified: m.modified().ok(), mode: m.permissions().mode(), mime, name, path })
    }
}

/// What a link leads to in the end, and where that is. The kernel goes there once and nothing gets opened, so it takes no longer than asking for the first alone.
pub(crate) fn follow(p: &Path) -> io::Result<(fs::Metadata, Option<PathBuf>)> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    let f = fs::File::options().read(true).custom_flags(rustix::fs::OFlags::PATH.bits() as i32).open(p)?;
    Ok((f.metadata()?, fs::read_link(format!("/proc/self/fd/{}", f.as_raw_fd())).ok()))
}

/// Every entry of `dir`, hidden ones too, unsorted.
pub fn list(dir: &Path) -> io::Result<Vec<Entry>> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir)? {
        // A file can vanish between being listed and being read.
        if let Ok(e) = Entry::read(e?.path()) { out.push(e); }
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortBy { Name, Size, Type, Modified }
impl SortBy {
    /// What files call it.
    pub fn key(self) -> &'static str { match self { SortBy::Name => "name", SortBy::Size => "size", SortBy::Type => "type", SortBy::Modified => "modified" } }
    pub fn of(key: &str) -> Option<Self> { [SortBy::Name, SortBy::Size, SortBy::Type, SortBy::Modified].into_iter().find(|b| b.key() == key) }
}

pub fn sort(v: &mut [Entry], by: SortBy, descending: bool) { v.sort_by(order(by, descending)); }
/// Which of two comes first.
pub fn order(by: SortBy, descending: bool) -> impl Fn(&Entry, &Entry) -> Ordering {
    move |a, b| {
        let o = match by {
            SortBy::Name => Ordering::Equal,
            SortBy::Size => a.size.cmp(&b.size),
            SortBy::Type => a.mime.cmp(b.mime),
            SortBy::Modified => a.modified.cmp(&b.modified),
        }.then_with(|| natural(&a.name, &b.name));
        b.is_dir.cmp(&a.is_dir).then(if descending { o.reverse() } else { o })
    }
}

/// Ignores case and compares runs of digits as numbers, so "2" comes before "10".
pub fn natural(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (a.chars().flat_map(char::to_lowercase).peekable(), b.chars().flat_map(char::to_lowercase).peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(p), Some(q)) if p.is_ascii_digit() && q.is_ascii_digit() => {
                fn number(i: &mut std::iter::Peekable<impl Iterator<Item = char>>) -> String {
                    let mut s = String::new();
                    while let Some(c) = i.next_if(char::is_ascii_digit) {
                        if !(s.is_empty() && c == '0') { s.push(c); }
                    }
                    s
                }
                let (m, n) = (number(&mut x), number(&mut y));
                let o = m.len().cmp(&n.len()).then_with(|| m.cmp(&n));
                if o.is_ne() { return o; }
            }
            (Some(p), Some(q)) if p != q => return p.cmp(&q),
            _ => { x.next(); y.next(); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_is_what_it_leads_to() {
        use crate::mime::{UNKNOWN, named, of_name};
        let t = tempfile::tempdir().unwrap();
        // Where that really is, as the kernel says it.
        let d = t.path().canonicalize().unwrap();
        let film = b"\0\0\0\x20ftypisom\0\0\x02\0";
        fs::create_dir(d.join("dir.mp4")).unwrap();
        fs::create_dir(d.join("away")).unwrap();
        for (n, b) in [("a.mp4", &b"no film"[..]), ("away/b.md", b"# x"), ("bare", film), ("odd.zzz", b"\0\x01"), ("empty.mp3", b""), ("nothing", b"")] { fs::write(d.join(n), b).unwrap(); }
        rustix::fs::mkfifoat(rustix::fs::CWD, d.join("pipe.mp4"), rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR).unwrap();
        let link = |to: &str, n: &str| std::os::unix::fs::symlink(to, d.join(n)).unwrap();
        for (to, n) in [("a.mp4", "one"), ("one", "two"), ("away/b.md", "three"), ("a.mp4", "own.txt"), ("own.txt", "past"), ("bare", "inside"), ("odd.zzz", "odd"), ("empty.mp3", "empty"), ("nothing", "none"), ("gone.mp4", "broken"), ("loop", "loop"), ("dir.mp4", "folder"), ("pipe.mp4", "pipe"), ("/dev/null", "device")] { link(to, n); }
        let of = |n: &str| Entry::read(d.join(n)).unwrap();
        for (n, like) in [("one", "a.mp4"), ("two", "a.mp4"), ("three", "a.md"), ("own.txt", "a.txt"), ("past", "a.mp4"), ("inside", "a.mp4"), ("bare", "a.mp4"), ("empty", "a.mp3")] { assert_eq!((n, of(n).mime), (n, of_name(like))); }
        for n in ["odd", "none", "broken", "loop", "pipe", "device"] { assert_eq!((n, of(n).mime), (n, UNKNOWN)); }
        assert!(of("folder").is_dir && of("folder").mime == "inode/directory" && of("one").is_link && !of("one").is_dir && of("broken").is_link);
        assert_eq!([of("one"), of("bare")].map(|e| (e.size, e.far)), [(7, false), (film.len() as u64, false)]);
        // Its own name is enough, or there is none to be had.
        assert_eq!(["two", "own.txt", "bare", "broken", "loop"].map(|n| named(&d.join(n))), ["a.mp4", "own.txt", "bare", "broken", "loop"].map(|n| d.join(n)));
        // It leads elsewhere from one moment to the next.
        fs::remove_file(d.join("one")).unwrap();
        link("away/b.md", "one");
        assert_eq!((of("two").mime, of("two").size), (of_name("a.md"), 3));
    }
    #[test]
    fn numbers_sort_as_numbers() {
        let mut v = vec!["b10", "B2", "a", "b02x", "b2"];
        v.sort_by(|a, b| natural(a, b));
        assert_eq!(v, ["a", "B2", "b2", "b02x", "b10"]);
    }
}
