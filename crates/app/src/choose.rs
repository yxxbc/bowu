//! Choosing files for another program: what may be picked, and when that's settled.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use qingqi::lang::tr;
use bowu_core::list::Entry;
use bowu_core::ops;
use qingqi::edit::TextEdit;
use qingqi::window::Side;

use crate::menu::{Cmd, Item, Menu};
use crate::request::{Answer, Kind, Request};
use crate::state::{App, Dialog, Goes, Loc};

pub struct Choose { pub request: Request, /** What a file is saved as. */ pub name: TextEdit, /** That was being typed when the search came. */ pub named: bool, /** Set once it's settled, and sent at the end of the event. */ pub answer: Option<Answer> }

impl Choose {
    pub fn new(request: Request) -> Self {
        let mut name = TextEdit::new(&request.name);
        if request.kind == Kind::Save {
            name.focused = true;
            // The ending stays unselected, so typing keeps it.
            name.set_selection(0, request.name.rfind('.').filter(|&i| i > 0).unwrap_or(request.name.len()));
        }
        Choose { request, name, named: false, answer: None }
    }
    /// Whether a folder is wanted, not files.
    pub fn folders(&self) -> bool { self.request.kind == Kind::SaveFiles || self.request.kind == Kind::Open && self.request.directory }
    pub fn saves(&self) -> bool { self.request.kind == Kind::Save }
    pub fn multiple(&self) -> bool { self.request.kind == Kind::Open && self.request.multiple }
    pub fn title(&self) -> String {
        let r = &self.request;
        if !r.title.is_empty() { return r.title.clone(); }
        match r.kind { Kind::Save => tr("Save file", "保存文件"), Kind::SaveFiles => tr("Choose where to save", "选择保存位置"), Kind::Open if r.directory => tr("Choose folder", "选择文件夹"), Kind::Open => tr("Open file", "打开文件") }.into()
    }
    pub fn accept(&self) -> String {
        let s = plain(&self.request.accept);
        if !s.is_empty() { return s; }
        if self.request.kind != Kind::Open { tr("Save", "保存") } else if self.folders() { tr("Select", "选择") } else { tr("Open", "打开") }.into()
    }
    /// Whether the filter lets it be seen.
    pub fn shows(&self, e: &Entry) -> bool { e.is_dir || self.folders() || self.request.filters.get(self.request.filter).is_none_or(|f| f.takes(e)) }
    /// Whether it can be picked or, being a folder, opened.
    pub fn usable(&self, e: &Entry) -> bool { e.is_dir || !self.folders() }
}

/// A button's text without the marks for its shortcut: "_Open", "打开(_O)".
fn plain(s: &str) -> String {
    let s = s.trim();
    let s = match s.rfind("(_") { Some(i) if s[i..].chars().count() == 4 && s.ends_with(')') => &s[..i], _ => s };
    s.replace("__", "\0").replace('_', "").replace('\0', "_").trim().into()
}

/// A place for each name in `dir` that nothing has yet, not even another of them.
fn free(dir: &Path, names: &[PathBuf]) -> Vec<PathBuf> {
    let mut taken = HashSet::new();
    names.iter().filter_map(|n| n.file_name()).map(|n| {
        let mut to = dir.join(n);
        let mut i = 0;
        while taken.contains(&to) || to.symlink_metadata().is_ok() { i += 1; to = dir.join(ops::numbered(&n.to_string_lossy(), i, false)); }
        taken.insert(to.clone());
        to
    }).collect()
}

impl App {
    pub fn usable(&self, e: &Entry) -> bool { self.choose.as_ref().is_none_or(|c| c.usable(e)) }

    /// What the window may do while it only chooses.
    pub fn allows(&self, c: &Cmd) -> bool {
        let Some(k) = &self.choose else { return true };
        match c {
            Cmd::Open | Cmd::ShowIn | Cmd::Rename | Cmd::NewDir | Cmd::Properties | Cmd::DirProperties | Cmd::Reload | Cmd::Hidden | Cmd::View(_) | Cmd::Shortcuts | Cmd::About | Cmd::CheckUpdate | Cmd::Sort(_) | Cmd::Reverse | Cmd::OwnOrder(_) | Cmd::Zoom(_)
                | Cmd::Bookmark(_) | Cmd::Unbookmark(_) | Cmd::NameBookmark(..) | Cmd::Place(_, Goes::Here | Goes::Stay) | Cmd::PlaceProperties(_) | Cmd::Tool(bowu_core::actions::Tool::CopyPath) | Cmd::Filter(_) | Cmd::Option(..) => true,
            Cmd::SelectAll | Cmd::Invert | Cmd::SelectBy => k.multiple(),
            _ => false,
        }
    }

    /// Opens a menu with those of the items that apply here.
    pub fn open_menu(&mut self, x: f32, y: f32, items: Vec<Item>) { self.open_menu_at([x, y, 1.0, 1.0], Side::Below, items); }
    pub fn open_menu_at(&mut self, at: [f32; 4], side: Side, items: Vec<Item>) {
        let items = if self.choose.is_some() { self.trimmed(items) } else { items };
        if !items.is_empty() { self.menu = Some(Menu::new(at, side, items)); self.ui.unlight(); }
    }
    pub fn trimmed(&self, v: Vec<Item>) -> Vec<Item> {
        let mut out: Vec<Item> = vec![];
        for i in v {
            match i {
                Item::Line => if !matches!(out.last(), None | Some(Item::Line)) { out.push(i); },
                Item::Do { ref cmd, .. } => if self.allows(cmd) { out.push(i); },
                Item::Sub { label, icon, items } => { let items = self.trimmed(items); if !items.is_empty() { out.push(Item::Sub { label, icon, items }); } }
            }
        }
        if let Some(Item::Line) = out.last() { out.pop(); }
        out
    }

    /// Whether something is picked, and not only the cursor on it.
    fn picks(&self) -> bool { let t = self.tab(); !t.selected.is_empty() || self.columns() && t.aimed && t.under_cursor().is_some_and(|e| self.usable(e)) }

    /// Whether the main button can do something.
    pub fn ready(&self) -> bool {
        let Some(c) = &self.choose else { return false };
        if c.saves() { self.dir().is_some() && !c.name.text.trim().is_empty() }
        else if c.folders() { self.dir().is_some() || self.picks() && self.tab().loc == Loc::Recent }
        else { self.picks() }
    }

    /// The main button.
    pub fn accept(&mut self) {
        if !self.ready() { return; }
        let (c, chosen) = (self.choose.as_ref().unwrap(), self.chosen());
        match c.request.kind {
            Kind::Save => { let n = c.name.text.trim().to_owned(); self.save_as(&n); }
            Kind::SaveFiles => {
                let files = c.request.files.clone();
                let Some(d) = chosen.into_iter().map(|e| e.path).next().or_else(|| self.dir()) else { return };
                if !self.can_write(&d) { return; }
                let v = free(&d, &files);
                self.settle(v, &d);
            }
            Kind::Open if c.request.directory => {
                let v: Vec<PathBuf> = chosen.into_iter().filter(|e| e.is_dir).map(|e| e.path).collect();
                let v = if v.is_empty() { self.dir().into_iter().collect() } else { v };
                // What it's in is where the next one likely is too.
                if let Some(at) = self.dir().or_else(|| v.first()?.parent().map(Into::into)) { self.settle(v, &at); }
            }
            Kind::Open => {
                if let ([e], true) = (&chosen[..], chosen.iter().all(|e| e.is_dir) || matches!(self.tab().loc, Loc::Net(_))) { let e = e.clone(); return self.open(&e, false); }
                if matches!(self.tab().loc, Loc::Net(_)) { return; }
                let v: Vec<PathBuf> = chosen.into_iter().filter(|e| !e.is_dir).map(|e| e.path).collect();
                if let Some(at) = self.dir().or_else(|| v.first()?.parent().map(Into::into)) { self.settle(v, &at); }
            }
        }
    }

    fn can_write(&mut self, d: &Path) -> bool {
        let ok = bowu_core::actions::writable(d);
        if !ok { self.dialog = Some(Dialog::Message(tr("Can't save here", "不能保存到这里").into(), trf!("No permission to write to “{}”", "没有权限写入“{}”", Loc::Dir(d.into()).title()))); }
        ok
    }

    fn save_as(&mut self, name: &str) {
        let Some(dir) = self.dir() else { return };
        let to = match name.strip_prefix('~') { Some(r) if r.is_empty() || r.starts_with('/') => qingqi::home().join(r.trim_start_matches('/')), _ => dir.join(name) };
        // A folder's name leads into it.
        if to.is_dir() { return self.go(Loc::Dir(to)); }
        let (Some(d), Some(_), false) = (to.parent().map(Path::to_owned), to.file_name(), name.ends_with('/')) else { return };
        if !d.is_dir() { self.dialog = Some(Dialog::Message(tr("Folder not found", "文件夹不存在").into(), d.display().to_string())); return; }
        if to.symlink_metadata().is_ok() { self.dialog = Some(Dialog::Overwrite(to)); return; }
        if self.can_write(&d) { self.settle(vec![to], &d); }
    }

    /// Hands the files over and remembers the folder for next time.
    pub fn settle(&mut self, files: Vec<PathBuf>, at: &Path) {
        if files.is_empty() { return; }
        let Some(c) = &mut self.choose else { return };
        c.answer = Some(Answer::Chosen { uris: files.iter().map(|p| qingqi::to_uri(p)).collect(), filter: c.request.filter, choices: c.request.choices.iter().map(|c| (c.id.clone(), c.value.clone())).collect() });
        let at = qingqi::to_uri(at);
        if self.prefs.folder != at { self.prefs.folder = at; self.prefs.save(); }
    }
    pub fn leave(&mut self) { if let Some(c) = &mut self.choose { c.answer = Some(Answer::Cancelled); } }

    /// Files someone pointed at from outside: goes there and picks them.
    pub fn point_at(&mut self, v: &[PathBuf]) {
        let Some(first) = v.first() else { return };
        if first.is_dir() { return self.go(Loc::Dir(first.clone())); }
        let Some(c) = &mut self.choose else { return };
        let (multiple, saves) = (c.multiple(), c.saves());
        if saves && let Some(n) = first.file_name() { let f = c.name.focused; c.name = TextEdit::new(&n.to_string_lossy()); c.name.focused = f; }
        self.show_in_folder(first.clone());
        if multiple { let v: HashSet<PathBuf> = self.shown().map(|e| e.path.clone()).filter(|p| v.contains(p)).collect(); self.tab_mut().selected = v; }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn labels_lose_their_marks() { assert_eq!(["_Open", "打开(_O)", "a__b", " 确定 ", "(_x"].map(plain), ["Open", "打开", "a_b", "确定", "(x"]); }

    #[test]
    fn several_files_never_share_a_name() {
        let d = std::env::temp_dir().join(format!("bowu-free-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a.txt"), "").unwrap();
        let v = free(&d, &["a.txt".into(), "a.txt".into(), "../b".into()]);
        std::fs::remove_dir_all(&d).unwrap();
        assert_eq!(v, ["a (1).txt", "a (2).txt", "b"].map(|n| d.join(n)));
    }
}
