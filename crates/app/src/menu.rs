//! The context menu: what it offers and what each item does.

use std::path::PathBuf;

use qingqi::lang::tr;
use bowu_core::actions::{self, Tool};
use qingqi::apps::{self, App as Program};
use bowu_core::list::{Entry, SortBy};
use bowu_core::ops::Kind;
use bowu_core::places::{self, Place, Target};
use bowu_core::{archive, custom};
use qingqi::{edit::TextEdit, window::{Side, Window as Tx}};

use crate::columns;
use crate::prefs::View;
use crate::state::{App, Dialog, Goes, Loc};

#[derive(Clone, Debug)]
pub enum Cmd {
    Open, OpenTabs, OpenWindow, OpenWith(Program), OtherApp, Cut, Copy, Paste(PathBuf), PasteLink(PathBuf), PasteImage(PathBuf), Link, Duplicate, Launch, ShowIn, Rename, Trash, Delete, Restore, EmptyTrash,
    NewDir, NewFile(Option<PathBuf>), Properties, DirProperties, SelectAll, Invert, SelectBy, Undo, Redo, Reload, Hidden, View(View), Shortcuts, About, CheckUpdate, Sort(SortBy), Reverse, /** Whether this folder has an order of its own. */ OwnOrder(PathBuf), Zoom(isize),
    Extract(bool), Archive, Bookmark(PathBuf), Unbookmark(String), NameBookmark(String, String), Show(String), Tool(Tool), Compress(u8), Gif(usize), Upscale(usize), Custom(custom::Action), Actions, Place(Target, Goes), /** The whole drive if the last one is set. */ Eject(Place, bool), PlaceProperties(PathBuf), NewTab, NewWindow, /** Which files a chooser shows. */ Filter(usize), /** An answer to one of its questions. */ Option(usize, usize),
}

#[derive(Clone, Debug)]
pub enum Item { Do { label: String, icon: String, hint: &'static str, cmd: Cmd, on: bool }, Sub { label: String, icon: String, items: Vec<Item> }, Line }

pub struct Menu { /** Tells one opening from the next. */ pub id: u64, /** What it belongs to: a button, or the place that was pressed. */ pub at: [f32; 4], pub side: Side, pub items: Vec<Item>, pub sub: Option<usize>, /** The files it's about. None if it isn't about files, empty for the open folder, whatever is under the cursor. */ pub on: Option<Vec<Entry>>, /** That's one in a column beside the files. */ pub beside: bool }

fn item(label: &str, icon: &str, hint: &'static str, cmd: Cmd) -> Item { Item::Do { label: label.into(), icon: icon.into(), hint, cmd, on: true } }
fn off(i: Item, on: bool) -> Item { match i { Item::Do { label, icon, hint, cmd, .. } => Item::Do { label, icon, hint, cmd, on }, i => i } }
pub fn tick(label: &str, on: bool, cmd: Cmd) -> Item { item(label, if on { "object-select-symbolic" } else { "" }, "", cmd) }

/// The built-in tools, then the user's own actions.
fn tools(s: &App, files: &[Entry], m: &mut Vec<Item>) {
    for (t, label, icon) in actions::offers(files) {
        // With files selected it's beside "复制".
        if t == Tool::CopyPath && !files.is_empty() { continue; }
        let sub = |items| Item::Sub { label: label.into(), icon: icon.into(), items };
        m.push(match t {
            Tool::Gif => sub(actions::GIFS.iter().enumerate().map(|(i, g)| item(&trf!("{} ({} px wide, {} fps)", "{}（{} 宽，{} 帧）", g.0, g.1, g.2), "", "", Cmd::Gif(i))).collect()),
            Tool::Compress => sub(actions::LEVELS.iter().map(|(l, q)| item(l.get(), "", "", Cmd::Compress(*q))).collect()),
            Tool::Upscale => sub(actions::SCALES.iter().enumerate().map(|(i, x)| item(x.0.get(), "", "", Cmd::Upscale(i))).collect()),
            _ => item(label, icon, "", Cmd::Tool(t)),
        });
    }
    let folder: Vec<Entry> = if files.is_empty() { s.dir().and_then(|d| Entry::read(d).ok()).into_iter().collect() } else { vec![] };
    let files = if files.is_empty() { &folder } else { files };
    let from = m.len();
    for a in s.custom.iter().filter(|a| a.fits(files)) {
        let i = item(&a.name, if a.icon.is_empty() { "system-run-symbolic" } else { &a.icon }, "", Cmd::Custom(a.clone()));
        // Thunar nests with "/", which one level is enough for.
        let sub = a.submenu.trim_matches('/');
        if sub.is_empty() { m.push(i); }
        else if let Some(Item::Sub { items, .. }) = m[from..].iter_mut().find(|x| matches!(x, Item::Sub { label, .. } if label == sub)) { items.push(i); }
        else { m.push(Item::Sub { label: sub.into(), icon: "system-run-symbolic".into(), items: vec![i] }); }
    }
    if m.len() > from { m.insert(from, Item::Line); }
}

impl Menu {
    pub fn new(at: [f32; 4], side: Side, items: Vec<Item>) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Menu { id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed), at, side, items, sub: None, on: None, beside: false }
    }
    /// The items of the menu itself, or of the one that's open beside it.
    pub fn list(&self, top: bool) -> &[Item] { if top { &self.items } else if let Some(Item::Sub { items, .. }) = self.sub.and_then(|s| self.items.get(s)) { items } else { &[] } }
    /// What one of them does. Nothing if it's greyed out.
    pub fn choice(&self, top: bool, i: usize) -> Option<Cmd> { match self.list(top).get(i) { Some(Item::Do { cmd, on: true, .. }) => Some(cmd.clone()), _ => None } }
    /// The next one that can be chosen from there on, round the end. `by` is 1 or -1.
    pub fn next(&self, top: bool, from: Option<usize>, by: isize) -> Option<usize> {
        let v = self.list(top);
        let n = v.len() as isize;
        let from = from.map_or(if by > 0 { -1 } else { n }, |i| i as isize);
        (1..=n).map(|d| (from + by * d).rem_euclid(n) as usize).find(|i| matches!(v[*i], Item::Do { on: true, .. } | Item::Sub { .. }))
    }
}

fn view_items(s: &App) -> Item {
    let now = s.order();
    let mut v: Vec<Item> = [(tr("Name", "名称"), SortBy::Name), (tr("Size", "大小"), SortBy::Size), (tr("Type", "类型"), SortBy::Type), (tr("Modified", "修改时间"), SortBy::Modified)].into_iter().map(|(l, b)| tick(l, now.0 == b, Cmd::Sort(b))).collect();
    v.extend([Item::Line, tick(tr("Reverse order", "倒序"), now.1, Cmd::Reverse)]);
    if let Some(d) = s.ordered_dir() { v.push(tick(tr("This folder only", "仅应用于此文件夹"), s.orders.of(&d).is_some(), Cmd::OwnOrder(d))); }
    Item::Sub { label: tr("Sort by", "排列").into(), icon: "view-sort-ascending-symbolic".into(), items: v }
}

/// Whether the menu stays open, since by what to sort may follow.
pub fn stays(c: &Cmd) -> bool { matches!(c, Cmd::Reverse | Cmd::OwnOrder(_)) }
/// What the open menu says about the order, after that changed. Nothing in it moves.
pub fn tick_order(s: &mut App) {
    if s.menu.is_none() { return; }
    let new = match view_items(s) { Item::Sub { items, .. } => if s.choose.is_some() { s.trimmed(items) } else { items }, _ => return };
    for i in s.menu.iter_mut().flat_map(|m| &mut m.items) {
        if let Item::Sub { items, .. } = i && items.len() == new.len() && items.iter().any(|i| matches!(i, Item::Do { cmd: Cmd::Reverse, .. })) { *items = new; return; }
    }
}

pub fn view_icon(v: View) -> &'static str { match v { View::Icons => "view-grid-symbolic", View::List => "view-list-symbolic", View::Columns => "columns-symbolic" } }
/// The ways to show the files.
pub fn views(s: &App) -> Vec<Item> {
    [(tr("Icon view", "图标视图"), "Ctrl+1", View::Icons), (tr("List view", "列表视图"), "Ctrl+2", View::List), (tr("Column view", "分栏视图"), "Ctrl+3", View::Columns)].into_iter().map(|(l, hint, v)| item(l, if s.prefs.view == v { "object-select-symbolic" } else { "" }, hint, Cmd::View(v))).collect()
}
fn view_sub(s: &App) -> Item { Item::Sub { label: tr("View", "视图").into(), icon: view_icon(s.prefs.view).into(), items: views(s) } }

/// For the empty space of a folder, knowing what the clipboard holds.
pub fn background(s: &App, clip: &[String]) -> Vec<Item> {
    let refresh = item(tr("Refresh", "刷新"), "view-refresh-symbolic", "F5", Cmd::Reload);
    match s.tab().loc { Loc::Net(_) => return vec![refresh], Loc::Recent => return vec![refresh, item(tr("Select all", "全选"), "edit-select-all-symbolic", "Ctrl+A", Cmd::SelectAll)], _ => {} }
    let Some(dir) = s.dir() else {
        return vec![off(item(tr("Empty Trash", "清空回收站"), "user-trash-symbolic", "", Cmd::EmptyTrash), !s.tab().entries.is_empty()), Item::Line, item(tr("Select all", "全选"), "edit-select-all-symbolic", "Ctrl+A", Cmd::SelectAll)];
    };
    let mut templates = vec![item(tr("Empty file", "空文件"), "text-x-generic-symbolic", "", Cmd::NewFile(None))];
    if let Some((t, ..)) = s.special.iter().find(|d| d.1 == "folder-templates") {
        let mut v = bowu_core::list::list(t).unwrap_or_default();
        bowu_core::list::sort(&mut v, SortBy::Name, false);
        templates.extend(v.into_iter().filter(|e| !e.is_dir && !e.hidden()).map(|e| item(&e.name, "text-x-generic-symbolic", "", Cmd::NewFile(Some(e.path)))));
    }
    let mut v = vec![
        item(tr("New folder…", "新建文件夹…"), "folder-new-symbolic", "Ctrl+Shift+N", Cmd::NewDir),
        Item::Sub { label: tr("New file", "新建文件").into(), icon: "document-new-symbolic".into(), items: templates },
        Item::Line,
    ];
    let (files, image) = (has_files(clip), clip.iter().any(|t| t.starts_with("image/")));
    v.push(off(item(tr("Paste", "粘贴"), "edit-paste-symbolic", "Ctrl+V", Cmd::Paste(dir.clone())), files || image));
    if files { v.push(item(tr("Paste as link", "粘贴为链接"), "insert-link-symbolic", "Ctrl+Shift+V", Cmd::PasteLink(dir.clone()))); }
    if files && image { v.push(item(tr("Paste as image", "粘贴为图片"), "insert-image-symbolic", "Ctrl+Alt+V", Cmd::PasteImage(dir))); }
    v.push(Item::Line);
    tools(s, &[], &mut v);
    v.extend([
        Item::Line, view_items(s), view_sub(s),
        item(if s.prefs.hidden { tr("Hide hidden files", "不显示隐藏文件") } else { tr("Show hidden files", "显示隐藏文件") }, "view-reveal-symbolic", "Ctrl+H", Cmd::Hidden),
        off(item(tr("Undo", "撤销"), "edit-undo-symbolic", "Ctrl+Z", Cmd::Undo), !s.undo.is_empty()),
        refresh, Item::Line, item(tr("Properties…", "属性…"), "document-properties-symbolic", "Alt+Enter", Cmd::DirProperties),
    ]);
    v
}

pub fn has_files(clip: &[String]) -> bool { clip.iter().any(|t| t == "text/uri-list" || t == "x-special/gnome-copied-files") }

/// For the selected files, or for one beside them.
pub fn files(s: &App) -> Vec<Item> {
    // The keys are for what's under the cursor.
    fn plain(v: &mut [Item]) { for i in v { match i { Item::Do { hint, .. } => *hint = "", Item::Sub { items, .. } => plain(items), Item::Line => {} } } }
    let mut v = about(s);
    if s.beside { plain(&mut v); }
    v
}
fn about(s: &App) -> Vec<Item> {
    let v = s.chosen();
    if let Loc::Net(_) = s.tab().loc { return vec![item(tr("Open", "打开"), "folder-open-symbolic", "Enter", Cmd::Open)]; }
    // Only what was put there can be taken out again, not a part of it.
    if s.tab().loc == Loc::Trash && s.beside { return vec![item(tr("Properties…", "属性…"), "document-properties-symbolic", "", Cmd::Properties)]; }
    if s.tab().loc == Loc::Trash {
        return vec![item(tr("Restore", "还原"), "edit-undo-symbolic", "", Cmd::Restore), item(tr("Delete permanently…", "永久删除…"), "edit-delete-symbolic", "Delete", Cmd::Delete), Item::Line, item(tr("Properties…", "属性…"), "document-properties-symbolic", "Alt+Enter", Cmd::Properties)];
    }
    let Some(first) = v.first() else { return vec![] };
    let (dirs, one) = (v.iter().all(|e| e.is_dir), v.len() == 1);
    let packed = v.iter().all(|e| archive::can_extract(e.mime));
    // Enter unpacks an archive, so only this opens it.
    let mut m = vec![item(tr("Open", "打开"), "folder-open-symbolic", if v.iter().any(|e| archive::is_archive(e.mime)) { "" } else { "Enter" }, Cmd::Open)];
    // A chooser's answer is what's picked in the middle.
    if s.beside && s.choose.is_some() && !first.is_dir { m.clear(); }
    if one && actions::runnable(first) { m.push(item(tr("Run", "运行"), "system-run-symbolic", "", Cmd::Launch)); }
    if one && (s.tab().loc == Loc::Recent || s.tab().search.as_ref().is_some_and(|q| !q.text.is_empty())) { m.push(item(tr("Open containing folder", "打开所在位置"), "folder-symbolic", "", Cmd::ShowIn)); }
    if dirs { m.extend([item(tr("Open in new tab", "在新标签页中打开"), "tab-new-symbolic", "", Cmd::OpenTabs), item(tr("Open in new window", "在新窗口中打开"), "window-new-symbolic", "", Cmd::OpenWindow)]); }
    if v.iter().all(|e| e.mime == first.mime) {
        let mut w: Vec<Item> = apps::for_mime(&s.apps, first.mime).into_iter().filter(|a| first.is_dir || a.id != bowu_core::opening::OWN).take(12).map(|a| Item::Do { label: a.name.clone(), icon: a.icon.clone(), hint: "", cmd: Cmd::OpenWith(a.clone()), on: true }).collect();
        if !w.is_empty() { w.push(Item::Line); }
        w.push(item(tr("Other application…", "其他选项…"), "application-x-executable-symbolic", "", Cmd::OtherApp));
        m.push(Item::Sub { label: tr("Open with", "打开方式").into(), icon: "view-app-grid-symbolic".into(), items: w });
    }
    m.extend([Item::Line, item(tr("Cut", "剪切"), "edit-cut-symbolic", "Ctrl+X", Cmd::Cut), item(tr("Copy", "复制"), "edit-copy-symbolic", "Ctrl+C", Cmd::Copy), item(tr("Copy path", "复制路径"), "copy-path-symbolic", "", Cmd::Tool(Tool::CopyPath))]);
    if one && dirs { m.push(item(tr("Paste into folder", "粘贴到文件夹"), "edit-paste-symbolic", "", Cmd::Paste(first.path.clone()))); }
    m.extend([Item::Line, item(tr("Move to Trash", "移到回收站"), "user-trash-symbolic", "Delete", Cmd::Trash)]);
    m.push(item(if one { tr("Rename…", "重命名…") } else { tr("Rename all…", "批量重命名…") }, "document-edit-symbolic", "F2", Cmd::Rename));
    if s.dir().is_some() { m.extend([item(tr("Duplicate", "创建副本"), "edit-copy-symbolic", "", Cmd::Duplicate), item(tr("Create link", "创建链接"), "insert-link-symbolic", "", Cmd::Link)]); }
    if one && dirs { m.push(item(tr("Add to sidebar", "添加到侧栏"), "bookmark-new-symbolic", "Ctrl+D", Cmd::Bookmark(first.path.clone()))); }
    m.push(Item::Line);
    if packed {
        m.push(item(&if one { trf!("Extract to “{}”", "解压到“{}”", archive::stem(&first.name)) } else { tr("Extract each to its own folder", "各自解压到文件夹").into() }, "folder-new-symbolic", if archive::is_archive(first.mime) { "Enter" } else { "" }, Cmd::Extract(false)));
        m.push(item(tr("Extract here", "解压到此处"), "package-x-generic-symbolic", "", Cmd::Extract(true)));
    }
    if s.dir().is_some() && !archive::formats().is_empty() { m.push(item(tr("Compress…", "打成压缩包…"), "package-x-generic-symbolic", "", Cmd::Archive)); }
    tools(s, &v, &mut m);
    m.extend([Item::Line, item(tr("Properties…", "属性…"), "document-properties-symbolic", "Alt+Enter", Cmd::Properties)]);
    m
}

pub fn place(p: &Place) -> Vec<Item> {
    let open = |label, icon, to| item(label, icon, "", Cmd::Place(p.target.clone(), to));
    let mut v = vec![open(tr("Open", "打开"), "folder-open-symbolic", Goes::Here), open(tr("Open in new tab", "在新标签页中打开"), "tab-new-symbolic", Goes::Tab), open(tr("Open in new window", "在新窗口中打开"), "window-new-symbolic", Goes::Window), Item::Line];
    match &p.target {
        Target::Device(_) => v.push(open(tr("Mount", "挂载"), "drive-harddisk-symbolic", Goes::Stay)),
        Target::Dir(_) if p.eject.is_some() => v.push(item(tr("Unmount", "卸载"), "media-eject-symbolic", "", Cmd::Eject(p.clone(), false))),
        Target::Trash => v.push(item(tr("Empty Trash…", "清空回收站…"), "user-trash-symbolic", "", Cmd::EmptyTrash)),
        _ => {}
    }
    if p.drive.is_some() { v.push(item(tr("Safely remove", "安全移除"), "media-removable-symbolic", "", Cmd::Eject(p.clone(), true))); }
    if !matches!(v.last(), Some(Item::Line)) { v.push(Item::Line); }
    if places::is_bookmark(&p.key()) {
        let k = p.key();
        v.extend([item(tr("Change display name…", "更改显示名称…"), "document-edit-symbolic", "", Cmd::NameBookmark(k.clone(), p.label.clone())), item(tr("Remove from sidebar", "从侧栏移除"), "list-remove-symbolic", "", Cmd::Unbookmark(k))]);
    }
    v.push(item(tr("Hide from sidebar", "在侧栏隐藏"), "view-conceal-symbolic", "", Cmd::Show(p.key())));
    if let Target::Dir(d) = &p.target { v.extend([Item::Line, item(tr("Properties…", "属性…"), "document-properties-symbolic", "", Cmd::PlaceProperties(d.clone()))]); }
    v
}

/// For the sidebar's empty space: what it shows.
pub fn sidebar(s: &App) -> Vec<Item> {
    let list = |v: Vec<Place>| v.iter().map(|p| tick(&p.label, !s.prefs.hide.contains(&p.key()), Cmd::Show(p.key()))).collect();
    s.sections().into_iter().map(|(label, icon, v)| Item::Sub { label: label.into(), icon: icon.into(), items: list(v) }).collect()
}

/// The button left of the arrows.
pub fn main(s: &App) -> Vec<Item> {
    vec![
        item(tr("New tab", "新标签页"), "tab-new-symbolic", "Ctrl+T", Cmd::NewTab), item(tr("New window", "新窗口"), "window-new-symbolic", "Ctrl+N", Cmd::NewWindow), Item::Line,
        view_items(s), view_sub(s),
        item(if s.prefs.hidden { tr("Hide hidden files", "不显示隐藏文件") } else { tr("Show hidden files", "显示隐藏文件") }, "view-reveal-symbolic", "Ctrl+H", Cmd::Hidden),
        item(tr("Zoom in", "放大"), "zoom-in-symbolic", "Ctrl++", Cmd::Zoom(1)), item(tr("Zoom out", "缩小"), "zoom-out-symbolic", "Ctrl+-", Cmd::Zoom(-1)), Item::Line,
        item(tr("Select all", "全选"), "edit-select-all-symbolic", "Ctrl+A", Cmd::SelectAll), item(tr("Invert selection", "反选"), "edit-select-symbolic", "Ctrl+Shift+I", Cmd::Invert), item(tr("Select by name…", "按名称选择…"), "edit-find-symbolic", "Ctrl+S", Cmd::SelectBy), Item::Line,
        off(item(tr("Undo", "撤销"), "edit-undo-symbolic", "Ctrl+Z", Cmd::Undo), !s.undo.is_empty()), off(item(tr("Redo", "重做"), "edit-redo-symbolic", "Ctrl+Shift+Z", Cmd::Redo), !s.redo.is_empty()), item(tr("Refresh", "刷新"), "view-refresh-symbolic", "F5", Cmd::Reload), Item::Line,
        item(tr("Custom actions…", "自定义动作…"), "system-run-symbolic", "", Cmd::Actions),
        Item::Line,
        item(tr("Keyboard shortcuts", "快捷键"), "input-keyboard-symbolic", "F1", Cmd::Shortcuts),
        item(tr("Check for updates…", "检查更新…"), "software-update-available-symbolic", "", Cmd::CheckUpdate),
        item(tr("About bowu", "关于博物"), "help-about-symbolic", "", Cmd::About),
    ]
}

pub fn run(s: &mut App, c: Cmd, tx: &mut Tx) {
    if s.take_aim() { act(s, c, tx); }
    (s.aim, s.beside) = (None, false);
}

fn act(s: &mut App, c: Cmd, tx: &mut Tx) {
    if !s.allows(&c) { return; }
    if let Cmd::Show(k) = c {
        s.show_place(&k);
        // Stays open, to tick several.
        let v = sidebar(s);
        s.menu = s.menu.take().filter(|m| m.sub.is_some()).map(|m| Menu { items: v, ..m });
        return;
    }
    if !stays(&c) { s.menu = None; }
    match c {
        Cmd::Show(_) => {}
        Cmd::Delete | Cmd::Properties | Cmd::OpenTabs if matches!(s.tab().loc, Loc::Net(_)) => {}
        Cmd::Open => s.open_chosen(true),
        Cmd::OpenTabs => for e in s.chosen() { if e.is_dir { s.open_tab(Loc::Dir(e.path)); } },
        Cmd::OpenWindow => for e in s.chosen() { s.open_window(Loc::Dir(e.path)); },
        Cmd::OpenWith(a) => { let v = s.chosen_paths(); s.launch(move |f| f.open_with(&a, &v)); }
        Cmd::OtherApp => {
            let v = s.chosen();
            let Some(e) = v.first() else { return };
            let mut filter = TextEdit::new("");
            filter.focused = true;
            s.dialog = Some(Dialog::OpenWith { mime: e.mime, paths: v.iter().map(|e| e.path.clone()).collect(), filter, default: false });
        }
        Cmd::Cut => s.copy(true, tx),
        Cmd::Copy => s.copy(false, tx),
        Cmd::Paste(d) => s.paste(d, tx),
        Cmd::PasteLink(d) => s.paste_link(d, tx),
        Cmd::PasteImage(d) => s.paste_image(d, tx),
        Cmd::Duplicate => if let Some(d) = s.dir() {
            let v = s.chosen_paths();
            if s.columns() { s.duplicate(v); } else { s.transfer(Kind::Copy, v, d); }
        },
        Cmd::Launch => for p in s.chosen_paths() { s.launch(move |f| actions::start(&p, f)); },
        Cmd::ShowIn => if let Some(p) = s.chosen_paths().pop() { s.show_in_folder(p); },
        Cmd::Link => if let Some(d) = s.place_for() { let v = s.chosen_paths(); s.transfer(Kind::Link, v, d); },
        Cmd::Rename => s.rename_dialog(),
        // Shift turns the item into the other one.
        Cmd::Trash if s.shift => act(s, Cmd::Delete, tx),
        Cmd::Trash => s.trash(),
        Cmd::Delete => { let v = s.chosen_paths(); if !v.is_empty() { s.dialog = Some(Dialog::Delete(v)); } }
        Cmd::Restore => s.restore(),
        Cmd::EmptyTrash => s.dialog = Some(Dialog::EmptyTrash),
        Cmd::NewDir => s.new_dialog(None, true),
        Cmd::NewFile(t) => s.new_dialog(t, false),
        Cmd::Properties => { let v = s.chosen(); if v.is_empty() { act(s, Cmd::DirProperties, tx) } else { s.properties(if s.columns() { columns::tops(v) } else { v }) } }
        Cmd::DirProperties => if let Some(d) = s.dir() { s.place_properties(d); },
        Cmd::SelectAll => s.select_all(),
        Cmd::Invert => s.invert(),
        Cmd::SelectBy => s.select_dialog(),
        Cmd::Undo => s.undo(true),
        Cmd::Redo => s.undo(false),
        Cmd::Reload => s.refresh(),
        Cmd::Hidden => s.set_prefs(|p| p.hidden = !p.hidden),
        Cmd::View(v) => s.set_view(v),
        Cmd::Shortcuts => s.dialog = Some(Dialog::Shortcuts),
        Cmd::About => s.dialog = Some(Dialog::About),
        Cmd::CheckUpdate => s.check_update(),
        Cmd::Sort(b) => { let o = s.order(); s.set_order((b, o.1)); }
        Cmd::Reverse => { let o = s.order(); s.set_order((o.0, !o.1)); }
        Cmd::OwnOrder(d) => { let o = s.orders.of(&d).is_none().then(|| s.order_in(&d)); s.keep_order(&d, o); }
        Cmd::Zoom(z) => s.zoom(z),
        Cmd::Extract(here) => { let v = s.chosen_paths(); s.extract(v, here, None); }
        Cmd::Archive => s.archive_dialog(),
        Cmd::Tool(Tool::CopyPath) => {
            let v: Vec<PathBuf> = s.chosen().into_iter().map(|e| e.path).collect();
            let v = if v.is_empty() { s.dir().into_iter().collect() } else { v };
            tx.copy_text(&v.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n"));
            s.note(tr("Path copied", "已复制路径"));
        }
        Cmd::Tool(t) => s.tool(t),
        Cmd::Gif(i) => s.convert(tr("Converting to GIF", "正在转换 GIF"), move |v, p| actions::to_gif(v, actions::GIFS[i], p)),
        Cmd::Compress(q) => s.convert(tr("Compressing video", "正在压缩视频"), move |v, p| actions::compress(v, q, p)),
        Cmd::Upscale(i) => s.convert(tr("Upscaling", "正在提高分辨率"), move |v, p| actions::upscale(v, actions::SCALES[i], p)),
        Cmd::Custom(a) => {
            let v: Vec<PathBuf> = s.chosen().into_iter().map(|e| e.path).collect();
            let v = if v.is_empty() { s.dir().into_iter().collect() } else { v };
            let dir = s.place_for().or_else(|| v.first()?.parent().map(Into::into)).unwrap_or_else(qingqi::home);
            s.launch(move |f| a.run(&v, &dir, f));
        }
        Cmd::Actions => s.dialog = Some(Dialog::Actions),
        Cmd::NameBookmark(u, label) => { let mut e = TextEdit::new(&label); e.focused = true; e.set_selection(0, label.len()); s.dialog = Some(Dialog::NameBookmark(u, e)); }
        Cmd::Bookmark(p) => s.bookmark(&p),
        Cmd::Unbookmark(p) => s.unbookmark(&p),
        Cmd::Place(t, to) => s.open_place(&t, to),
        Cmd::Eject(p, out) => s.eject(&p, out),
        Cmd::PlaceProperties(p) => s.place_properties(p),
        Cmd::Filter(i) => { if let Some(k) = &mut s.choose { k.request.filter = i; } let c = s.cur; s.arrange(c); s.ui.scroll = 0.0; }
        Cmd::Option(i, n) => if let Some(q) = s.choose.as_mut().and_then(|k| k.request.choices.get_mut(i)) && let Some(o) = q.options.get(n) { q.value = o.0.clone(); },
        Cmd::NewTab => { let l = s.tab().loc.clone(); s.open_tab(l); }
        Cmd::NewWindow => { let l = s.dir().map_or(Loc::Trash, Loc::Dir); s.open_window(l); }
    }
}
