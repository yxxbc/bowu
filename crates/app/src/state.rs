use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering::{Relaxed, SeqCst}};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use qingqi::lang::{Tr, about, tr};
use qingqi::apps::{self, App as Program, Busy, Focus, Started};
use bowu_core::list::{self, Entry, SortBy};
use bowu_core::orders::{Order, Orders};
use bowu_core::ops::{self, Conflict, Kind, Progress, Report, TrashItem};
use bowu_core::places::{self, Place, Target};
use qingqi::theme::{self, Theme};
use bowu_core::remote::{self, Failed, Opened};
use bowu_core::actions::{self, Tool};
use bowu_core::mime::of_name;
use bowu_core::opening::{self, ToOpen};
use bowu_core::{archive, custom, drives};
use crate::cover;
use qingqi::watch;
use qingqi::{edit::TextEdit, keys::{Key, Mods}, paint::Pixels, window::{Landing, Take, Waker, Window as Tx}};

use crate::pictures::{self, fit, Got, Pictures, Want};

use crate::choose::Choose;
use crate::columns::{self, Above, Counts, Visual};
use crate::input::Act;
use crate::menu::Menu;
use crate::live;
use crate::preview::{Loaded, Preview, Spot};
use crate::quick::Quick;
use crate::prefs::{Prefs, View, ZOOM};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Loc { Dir(PathBuf), Trash, Recent, /** A place only gvfs can list: a server's shares, or the network. */ Net(String) }

impl Loc {
    pub fn title(&self) -> String {
        match self {
            Loc::Trash => tr("Trash", "回收站").into(),
            Loc::Recent => tr("Recent", "最近访问").into(),
            Loc::Net(u) if u.starts_with("computer:") => tr("Computer", "计算机").into(),
            Loc::Net(u) if u.starts_with("network:") => tr("Network", "网络").into(),
            Loc::Net(u) => u.split("://").nth(1).unwrap_or(u).trim_end_matches('/').into(),
            // gvfs names its folders like "smb-share:server=host,share=g".
            Loc::Dir(p) if remote::is_remote(p) && p.parent().is_some_and(|d| d.ends_with("gvfs")) => {
                let n = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
                let get = |k: &str| n.split([':', ',']).find_map(|x| x.strip_prefix(k)).map(str::to_owned);
                get("share=").or_else(|| get("host=")).unwrap_or(n)
            }
            Loc::Dir(p) => p.file_name().map_or_else(|| tr("File system", "文件系统").into(), |n| n.to_string_lossy().into_owned()),
        }
    }
    pub fn text(&self) -> String { match self { Loc::Net(u) => u.clone(), Loc::Trash => "trash:///".into(), Loc::Recent => "recent:///".into(), Loc::Dir(p) => p.display().to_string() } }
    /// Whether its files are real ones, to copy and change.
    pub fn real(&self) -> bool { matches!(self, Loc::Dir(_) | Loc::Recent) }
}

pub struct Tab {
    pub id: u64,
    pub loc: Loc,
    pub back: Vec<Loc>,
    pub forward: Vec<Loc>,
    /// Everything in the folder, or what a search found.
    pub entries: Vec<Entry>,
    pub shown: Vec<usize>,
    pub selected: HashSet<PathBuf>,
    /// Where Shift extends the selection from, and where the arrow keys are.
    pub anchor: Option<PathBuf>,
    pub cursor: Option<PathBuf>,
    pub loading: bool,
    pub error: Option<String>,
    pub search: Option<TextEdit>,
    trash: Vec<TrashItem>,
    /// Newest request; older answers are dropped.
    serial: u64,
    stop: Arc<AtomicBool>,
    watch: Option<i32>,
    /// When the folder may be read again after a change, and whether one is waiting.
    rest: Option<Instant>,
    stale: bool,
    asked: Option<Instant>,
    /// To select once it's listed. In columns only if `App::stepped` is still this by then.
    reveal: Vec<PathBuf>, since: u64,
    // The rest is for columns.
    /// Marked in other folders. Only `elsewhere` and `chosen` are to be asked about these.
    pub away: Vec<Entry>,
    /// The cursor's row when it was last looked up, and whether the user put it there.
    pub row: usize, pub aimed: bool,
    pub visual: Option<Visual>,
    /// What a plain click chose last.
    pub clicked: Option<PathBuf>,
    /// Set while the cursor is to go to the end once the whole folder is known. Holds where it was.
    pub end: Option<Option<PathBuf>>,
    /// The field to find something with, where the cursor was before, and what was found last.
    pub find: Option<TextEdit>, pub origin: Option<PathBuf>, pub pattern: String,
    /// What's listed is only what was known before reading the folder.
    pub partial: bool,
    /// Where the cursor was in each place.
    pub memory: HashMap<Loc, (PathBuf, usize)>,
}

impl Tab {
    /// Whether it shows what a search found instead of a folder.
    pub fn searching(&self) -> bool { matches!(self.loc, Loc::Dir(_)) && self.search.as_ref().is_some_and(|q| !q.text.trim().is_empty()) }
    pub fn new(id: u64, loc: Loc) -> Tab {
        Tab {
            id, loc, back: vec![], forward: vec![], entries: vec![], shown: vec![], selected: HashSet::new(), anchor: None, cursor: None,
            loading: false, error: None, search: None, trash: vec![], serial: 0, stop: Arc::default(), watch: None, rest: None, stale: false, asked: None, reveal: vec![], since: 0,
            away: vec![], row: 0, aimed: false, visual: None, clicked: None, end: None, find: None, origin: None, pattern: String::new(), partial: false, memory: HashMap::new(),
        }
    }
}

/// The list of jobs: not there yet, opened by itself, opened by hand, or closed by hand until all of them are done.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Listed { #[default] Not, Own, Open, Shut }
/// Those that are done sooner never show it.
const LISTED: Duration = Duration::from_millis(500);

pub struct Job { began: Instant, pub id: u64, pub label: &'static str, /** The file it's about, or how many. */ pub what: String, pub progress: Arc<Progress>, /** What `App::stepped` was when it began. */ since: u64, /** Where its files are and go. */ on: Vec<PathBuf>, /** It can be stopped, though there's no telling how far it is. */ pub stops: bool, /** For those that count bytes. */ pub pace: Option<Pace>, /** What's told once all of it is done, and how many files that is. */ land: Option<(Landing, usize)> }

/// How fast a job is and how long it still takes, calm enough to read.
pub struct Pace { began: Instant, seen: VecDeque<(Instant, u64)>, /** Bytes a second, and when that was last said anew. */ pub speed: Option<(u64, Instant)>, /** Seconds left. */ pub left: Option<u64>, /** What it would be now, and since when. */ want: (u64, Instant) }
impl Pace {
    fn new(now: Instant) -> Self { Pace { began: now, seen: VecDeque::new(), speed: None, left: None, want: (0, now) } }
    /// In steps that are easy to say: ten seconds, minutes, and five minutes from an hour on.
    fn round(s: f64) -> u64 { let step = if s <= 60.0 { 10 } else if s <= 3600.0 { 60 } else { 300 }; (s as u64).div_ceil(step).max(1) * step }
    fn see(&mut self, now: Instant, done: u64, total: u64) {
        if self.seen.back().is_some_and(|b| now - b.0 < Duration::from_millis(200)) { return; }
        self.seen.push_back((now, done));
        while self.seen.get(1).is_some_and(|b| now - b.0 >= Duration::from_secs(5)) { self.seen.pop_front(); }
        let (a, n) = (self.seen[0], self.seen.len());
        if n < 2 || now - self.began < Duration::from_secs(3) { return; }
        let speed = done.saturating_sub(a.1) as f64 / (now - a.0).as_secs_f64();
        let rest = total.saturating_sub(done) as f64 / speed.max(1.0);
        // Those that are nearly through don't start with it.
        if self.speed.is_none() && (speed < 1.0 || rest < 5.0) { return; }
        if self.speed.is_none_or(|s| now - s.1 >= Duration::from_secs(1)) { self.speed = Some((speed as u64, now)); }
        if speed < 1.0 { self.left = None; return; }
        let want = Self::round(rest);
        if want != self.want.0 { self.want = (want, now); }
        // Less is taken soon, more only once it stays so.
        let calm = Duration::from_millis(if self.left.is_none_or(|l| want < l) { 800 } else { 4000 });
        if self.left.is_none() || now - self.want.1 >= calm { self.left = Some(want); }
    }
}

pub enum Undo { Move(Vec<(PathBuf, PathBuf)>), Made(Vec<PathBuf>), Trash(Vec<ops::TrashItem>), /** Steps that belong together, in the order they were done. */ All(Vec<Undo>) }
/// Those that are told apart by what they're called.
const COPYING: Tr = Tr("Copying", "复制");
const MOVING: Tr = Tr("Moving", "移动");
const CONNECTING: Tr = Tr("Connecting", "正在连接");
impl Job {
    /// Whether its progress is in bytes.
    pub fn bytes(&self) -> bool { [COPYING, MOVING, Tr("Extracting", "正在解压"), Tr("Compressing", "正在压缩"), Tr("Undoing", "正在撤销"), Tr("Redoing", "正在重做"), Tr("Canceling", "正在取消")].iter().any(|l| l.get() == self.label) }
}

impl Undo {
    fn is_empty(&self) -> bool { match self { Undo::Move(v) => v.is_empty(), Undo::Made(v) => v.is_empty(), Undo::Trash(v) => v.is_empty(), Undo::All(v) => v.iter().all(Undo::is_empty) } }
    /// Where the things of this step are now.
    fn places(&self) -> Vec<PathBuf> { match self { Undo::Move(v) => v.iter().map(|m| m.1.clone()).collect(), Undo::Made(v) => v.clone(), Undo::Trash(_) => vec![], Undo::All(v) => v.iter().flat_map(Undo::places).collect() } }
    /// Every place this step is about, before and after.
    fn touched(&self) -> Vec<PathBuf> { match self { Undo::Move(v) => v.iter().flat_map(|m| [m.0.clone(), m.1.clone()]).collect(), Undo::Trash(v) => v.iter().map(|i| i.original_path()).collect(), Undo::All(v) => v.iter().flat_map(Undo::touched).collect(), Undo::Made(v) => v.clone() } }
    fn moves(&self) -> Vec<(PathBuf, PathBuf)> { match self { Undo::Move(v) => v.clone(), Undo::All(v) => v.iter().flat_map(Undo::moves).collect(), _ => vec![] } }

    /// Takes it back. Each step's opposite is a step too.
    fn back(self, p: &Progress, errors: &mut Vec<String>) -> Undo {
        match self {
            Undo::Move(v) => {
                let mut done = vec![];
                let there = |p: &Path| p.symlink_metadata().is_ok();
                let name = |p: &Path| p.file_name().and_then(|n| n.to_str()).map(str::to_owned);
                let (near, mut far): (Vec<_>, Vec<_>) = v.into_iter().rev().partition(|m| m.0.parent() == m.1.parent());
                for (from, to) in near {
                    let Some(name) = name(&from) else { continue };
                    if there(&from) { errors.push(trf!("{} already exists, not moved back", "{} 已存在，未移回", from.display())); continue; }
                    errors.extend(ops::rename(&to, &name).err().map(|e| e.to_string()));
                    if there(&from) { done.push((to, from)); }
                }
                // Those that go to the same folder go together.
                while let Some(dir) = far.first().and_then(|m| m.0.parent()).map(Path::to_owned) {
                    let some: Vec<_>;
                    (some, far) = far.into_iter().partition(|m| m.0.parent() == Some(&dir));
                    let (taken, some): (Vec<_>, Vec<_>) = some.into_iter().partition(|m| there(&m.0));
                    errors.extend(taken.iter().map(|m| trf!("{} already exists, not moved back", "{} 已存在，未移回", m.0.display())));
                    if some.is_empty() { continue; }
                    let r = ops::transfer(Kind::Move, &some.iter().map(|m| m.1.clone()).collect::<Vec<_>>(), &dir, Conflict::KeepBoth, p);
                    errors.extend(r.errors);
                    let old: HashMap<PathBuf, PathBuf> = some.iter().map(|(from, to)| (to.clone(), from.clone())).collect();
                    let mut wrong: Vec<(PathBuf, String)> = r.made.into_iter().filter_map(|(to, now)| { let f = old.get(&to).filter(|f| **f != now)?; Some((now, name(f)?)) }).collect();
                    // One may still have the name of another.
                    while !wrong.is_empty() {
                        let (n, mut failed) = (wrong.len(), vec![]);
                        wrong.retain(|(now, name)| ops::rename(now, name).inspect_err(|e| failed.push(e.to_string())).is_err());
                        if wrong.len() == n { errors.extend(failed); break; }
                    }
                    done.extend(some.into_iter().filter(|m| there(&m.0)).map(|(from, to)| (to, from)));
                }
                Undo::Move(done)
            }
            Undo::Made(v) => { let (gone, e) = ops::to_trash(&v, p); errors.extend(e); Undo::Trash(gone) }
            Undo::Trash(v) => {
                errors.extend(ops::restore(v.clone(), p));
                Undo::Made(v.iter().map(|i| i.original_path()).filter(|p| p.symlink_metadata().is_ok()).collect())
            }
            Undo::All(v) => Undo::All(v.into_iter().rev().map(|u| u.back(p, errors)).collect()),
        }
    }
}

pub enum Dialog {
    Message(String, String),
    Rename(PathBuf, TextEdit),
    Batch { paths: Vec<PathBuf>, find: TextEdit, with: TextEdit },
    NewDir(TextEdit),
    NewFile(TextEdit, Option<PathBuf>),
    Conflict { kind: Kind, sources: Vec<PathBuf>, dir: PathBuf, names: Vec<String>, /** Where they were dragged from, if they were. */ land: Option<Landing> },
    Delete(Vec<PathBuf>),
    /// Asks before these go to the trash.
    Trash(Vec<PathBuf>),
    /// Asks before the window goes while there are jobs.
    Quit,
    /// The program asking for a name would write over this.
    Overwrite(PathBuf),
    Archive { paths: Vec<PathBuf>, name: TextEdit, format: usize, password: TextEdit },
    Unlock { paths: Vec<PathBuf>, here: bool, password: TextEdit, wrong: bool },
    Info(String, Vec<(&'static str, String)>),
    Select(TextEdit),
    NameBookmark(String, TextEdit),
    /// The list of the user's own menu entries.
    Actions,
    /// Name, command, patterns, range, submenu.
    EditAction { at: Option<usize>, action: custom::Action, fields: [TextEdit; 5], error: &'static str },
    EmptyTrash,
    Login { uri: String, user: TextEdit, password: TextEdit, wrong: bool, to: Goes },
    OpenWith { paths: Vec<PathBuf>, mime: &'static str, filter: TextEdit, default: bool },
    /// `free` is about the disk a single folder is on: empty until that's known, or None if it isn't shown.
    Properties { entries: Vec<Entry>, size: Option<(u64, u64)>, free: Option<Option<(u64, Option<u64>)>>, /** Whose it is, and where the link leads. */ of: (String, String), /** It's about something in the trash. */ trash: bool, stop: Arc<AtomicBool> },
    Shortcuts,
    About,
}

pub enum Msg {
    /// More is known of files that are held over the window.
    Known,
    /// Files from another window were let go, and it's known what to do with them. `all` is how many there were, if they were nothing but files.
    Landed { id: u64, plan: Option<(Kind, Vec<PathBuf>, Vec<String>)>, dir: PathBuf, land: Landing, all: Option<usize> },
    /// A folder other than the one on screen is watched now.
    Watched { path: PathBuf, wd: Option<i32>, by: Watcher },
    /// The last part says how the files marked elsewhere are now, if they still are.
    List(u64, u64, Result<(Vec<Entry>, Vec<TrashItem>), String>, HashMap<PathBuf, Option<Entry>>),
    /// The folder above.
    Above(u64, Vec<Entry>),
    Counts(Vec<(PathBuf, Option<std::time::SystemTime>, Option<(usize, usize)>)>),
    Changed(i32),
    Interface,
    Devices(Vec<Place>),
    Mounts(Vec<Place>, Vec<Place>),
    Undone(u64, Vec<String>, Undo, bool),
    Unpacked { id: u64, made: Vec<PathBuf>, errors: Vec<String>, locked: Vec<PathBuf>, here: bool, wrong: bool },
    Packed(u64, Result<Option<PathBuf>, String>),
    Info(PathBuf, Vec<(&'static str, String)>),
    /// 检查更新的结果，或失败的原因。
    Updated(Result<String, String>),
    Sum((u64, u64), Arc<AtomicBool>),
    Plugged,
    Opened(u64, String, Result<Loc, Failed>, Goes),
    Apps(Vec<Program>),
    Mounted(PathBuf, Goes),
    /// A place was unmounted, or its drive can be pulled out, and what to say then.
    Left { id: u64, device: String, fail: &'static str, r: Result<bool, String>, say: Option<&'static str> },
    Properties(Entry),
    Error(String, String),
    /// Files of a type no program but bowu opens.
    Choose(&'static str, Vec<PathBuf>),
    Done(u64, Kind, Report),
    Trashed(u64, Vec<ops::TrashItem>, Vec<String>),
    Refresh(u64, Vec<String>),
    Size((u64, u64), Arc<AtomicBool>),
    Of((String, String), Arc<AtomicBool>),
    Free(Option<(u64, Option<u64>)>, Arc<AtomicBool>),
    Thumb(PathBuf, Option<std::time::SystemTime>, Option<PathBuf>),
    Pixels(Got),
    /// What the preview shows of a file, for its newest question.
    Preview(Spot, u64, Entry, Loaded, Option<crate::kept::Stamp>, crate::kept::For),
    /// From what shows the file in the large preview.
    Live(u64, live::Said),
}
/// Who watches it: the folder above, the preview beside the files, or the large one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Watcher { Above, Side, Over }

/// What the clipboard is being read for.
pub enum Read { Files(PathBuf), Link(PathBuf), Image(PathBuf, &'static str), /** Into the text field being edited. */ Text }

#[derive(Default)]
struct Sum { paths: HashSet<PathBuf>, /** When the folders last changed, and how often a new count was asked for. */ of: (Vec<Option<std::time::SystemTime>>, u64), size: Option<(u64, u64)>, stop: Arc<AtomicBool> }

pub struct App {
    pub tabs: Vec<Tab>,
    pub cur: usize,
    pub path: TextEdit,
    pub path_focus: bool,
    pub theme: Theme,
    /// The next frame waits for its icons, so none is drawn without them.
    pub new_icons: bool,
    pub prefs: Prefs,
    pub special: Vec<(PathBuf, &'static str, &'static str)>,
    pub places: Vec<Place>,
    pub devices: Vec<Place>,
    pub phones: Vec<Place>,
    /// Devices being unmounted or taken out, and where they're mounted.
    leaving: Vec<(String, Vec<PathBuf>)>,
    /// Connected network places.
    pub shares: Vec<Place>,
    pub custom: Vec<custom::Action>,
    pub shift: bool,
    said: Option<(&'static str, Instant)>,
    sum: RefCell<Sum>,
    pub apps: Arc<Vec<Program>>,
    pub menu: Option<Menu>,
    /// Set when the window is there to choose files for another program.
    pub choose: Option<Choose>,
    pub dialog: Option<Dialog>,
    /// The button that was moved to with the keys, and in which kind of dialog.
    picked: Option<(std::mem::Discriminant<Dialog>, usize)>,
    pub jobs: Vec<Job>,
    /// The window goes as soon as this is handled.
    pub gone: bool,
    /// Whether the list of running jobs is open.
    pub listed: Listed,
    pub cut: HashSet<PathBuf>,
    pub undo: Vec<Undo>,
    pub redo: Vec<Undo>,
    pub drop_on: Option<PathBuf>,
    /// Rubber band in content points: x0, y0, x1, y1.
    pub band: Option<[f32; 4]>,
    pub band_base: HashSet<PathBuf>,
    pub cols: Cell<usize>,
    pub scale: Cell<f32>,
    /// Counts new arrangements, so what's worked out from one can be kept.
    pub arranged: u64,
    /// A row to bring into view.
    pub want_row: Option<usize>,
    pub above: Above,
    /// Listings of folders just left.
    pub kept: Vec<(PathBuf, Vec<Entry>)>,
    pub counts: Counts,
    /// When the first "g" of "gg" was pressed.
    pub chord: Option<Instant>,
    /// What a menu is about, while one of its commands runs. Empty when that's the open folder.
    pub aim: Option<Vec<Entry>>,
    /// Whether that's something in a column beside the files, which has a folder of its own.
    pub beside: bool,
    /// Counts the user's own moves: of the cursor, and to other folders.
    pub stepped: u64,
    /// The folder the open dialog makes something in.
    place: Option<PathBuf>,
    /// Answers about places that wait for the open dialog to close.
    unsaid: std::collections::VecDeque<Msg>,
    /// For what the last press or key starts.
    pub focus: Focus,
    pub ui: crate::input::Ui,
    pub reads: Vec<(u64, Read)>,
    icons: qingqi::icons::Icons,
    /// Icons, previews and those beside the files are decoded apart, so a big photo holds up neither icons nor the folder on screen.
    decoders: [Pictures; 3],
    pics: RefCell<HashMap<(PathBuf, u32, bool), Rc<Pic>>>,
    asked: RefCell<HashMap<u32, (PathBuf, u32, bool)>>,
    /// The largest decoded preview of each file, and ones made from it while the right size is on its way.
    best: RefCell<HashMap<PathBuf, std::rc::Weak<Pic>>>,
    rough: RefCell<HashMap<(PathBuf, u32, bool), (Rc<Pixels>, u64)>>,
    /// Those to replace a rough one with. They go after pictures that have nothing in their place yet.
    finer: RefCell<Vec<(PathBuf, u32, bool)>>,
    pub bare: RefCell<HashSet<u32>>,
    /// When the size of the files last changed, and whether that was soon after the time before.
    sized: Cell<Option<(Instant, bool)>>,
    /// They come in another size with the next frame.
    pub turned: bool,
    pub frame: u64,
    thumbs: RefCell<HashMap<PathBuf, (Option<std::time::SystemTime>, Thumb)>>,
    thumb_queue: Arc<ThumbQueue>,
    /// What this frame could use beside the files: previews to make, and ones to decode.
    wishes: RefCell<(Vec<ThumbJob>, Vec<(PathBuf, u32)>)>,
    /// Those of the last frame that aren't being decoded yet.
    later: RefCell<Vec<(PathBuf, u32)>>,
    /// When to look again at files on screen that were still being written.
    pub settle: Cell<Option<Instant>>,
    /// A key is held down, and what waits for its release.
    pub held: bool, pub put_off: Cell<bool>,
    /// Whether a folder's files come over the network.
    far: RefCell<HashMap<PathBuf, bool>>,
    /// Icons by file type, whether it's a program, and size. Saves most lookups while scrolling.
    quick: RefCell<HashMap<(&'static str, bool, u32), Rc<Pic>>>,
    pub preview: Preview,
    /// The large preview over the window, while it's open, and what it shows.
    pub large: Option<Box<Quick>>, pub over: Preview,
    previewed: RefCell<HashMap<&'static str, bool>>,
    recount: u64,
    /// Someone is about to look at the desktop's settings.
    checking: Arc<AtomicBool>,
    typed: (String, Option<Instant>),
    next: u64,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    waker: Waker,
    pub watcher: watch::Watcher,
    theme_watch: [Option<i32>; 2],
    /// Folders with an order of their own.
    pub orders: Orders,
    /// Our own settings, where another window may put the places in another order, or files.
    own_watch: Option<i32>,
    /// Previews made before.
    pub previews: crate::kept::Kept,
}

type ThumbJob = (PathBuf, Option<std::time::SystemTime>, &'static str);
/// Previews still to make, and how many threads are making them. What's `beside` the files has a thread of its own, which
/// helps with the folder on screen first. `doing` is what that one has taken, until the answer is here.
#[derive(Default)]
struct Thumbs { here: Vec<ThumbJob>, busy: usize, beside: Vec<ThumbJob>, helper: bool, doing: HashSet<PathBuf> }
type ThumbQueue = std::sync::Mutex<Thumbs>;

/// Whether a preview may be asked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Turn { Now, /** After those of the folder on screen, and once the cursor rests. */ Later, /** Only what's there already. */ Never }

impl Thumbs {
    fn next(&mut self, helper: bool) -> Option<ThumbJob> {
        self.here.pop().or_else(|| { let j = (helper && !self.beside.is_empty()).then(|| self.beside.remove(0))?; self.doing.insert(j.0.clone()); Some(j) })
    }
}

enum Thumb { Wait, None, File(PathBuf) }

/// A decoded picture, and the last frame it was in. None while it's on its way or can't be had.
struct Pic { pixels: RefCell<Option<Rc<Pixels>>>, used: Cell<u64>, icon: bool, /** The size of what's in the file, where that's known. */ full: Cell<(u32, u32)> }

/// A picture in another size, with the edges it would have if it had been decoded for `px`. Only for a moment, so it's quick rather than fine.
fn resized(p: &Pixels, id: u32, full: (u32, u32), px: u32) -> Option<Pixels> {
    if p.mask || p.apart.is_some() || p.w == 0 || p.h == 0 { return None; }
    let (w, h) = fit(if full.0 > 0 && full.1 > 0 { full } else { (p.w * 99, p.h * 99) }, px, px);
    // Where each of its rows or columns comes from: two neighbours when it grows, and everything it covers when it shrinks.
    let from = |new: u32, old: u32| -> Vec<(usize, usize, u32)> { (0..new).map(|i| {
        let (a, step) = (i as f32 * old as f32 / new as f32, old as f32 / new as f32);
        if step > 1.0 { let n = (a + step).min(old as f32) as usize; return (a as usize, n.max(a as usize + 1) - 1, 256); }
        let c = (a + step / 2.0 - 0.5).clamp(0.0, old as f32 - 1.0);
        (c as usize, (c as usize + 1).min(old as usize - 1), (c.fract() * 256.0) as u32)
    }).collect() };
    let (xs, ys) = (from(w, p.w), from(h, p.h));
    // Two bytes of a pixel at once, with room above each.
    const TWO: u32 = 0xff00ff;
    let at = |row: &[u8], x: usize| row.get(x * 4..x * 4 + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()));
    let mix = |a: u32, b: u32, f: u32| {
        let part = |a: u32, b: u32| (a & TWO) * (256 - f) + (b & TWO) * f >> 8 & TWO;
        part(a, b) | part(a >> 8, b >> 8) << 8
    };
    let shrinks = w < p.w || h < p.h;
    let mut out = Vec::with_capacity(w as usize * h as usize * 4);
    for &(y0, y1, fy) in &ys {
        // A few of them are enough where there are many.
        let rows: Vec<&[u8]> = if shrinks { (y0..=y1).step_by((y1 - y0) / 4 + 1).map(|y| p.row(y)).collect() } else { vec![p.row(y0), p.row(y1)] };
        for &(x0, x1, fx) in &xs {
            let v = if shrinks {
                let (mut a, mut b, mut n) = (0, 0, 0);
                for r in &rows { for x in (x0..=x1).step_by((x1 - x0) / 4 + 1) { let v = at(r, x); a += v & TWO; b += v >> 8 & TWO; n += 1; } }
                (a & 0xffff) / n | (a >> 16) / n << 16 | (b & 0xffff) / n << 8 | (b >> 16) / n << 24
            } else { mix(mix(at(rows[0], x0), at(rows[0], x1), fx), mix(at(rows[1], x0), at(rows[1], x1), fx), fy) };
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    Some(Pixels { id, w, h, mask: false, data: out.into(), apart: None })
}

/// Where something from the command line leads.
#[derive(Debug, PartialEq)]
enum Given { /** A file opens its folder with the file selected. */ Place(Loc, Vec<PathBuf>), /** One for gvfs, which may take a while. */ Address(String) }
fn place(a: &std::ffi::OsStr) -> Given {
    let known = |s: &str, k: &str| s.get(..k.len()).is_some_and(|p| p.eq_ignore_ascii_case(k));
    // Names may have a colon in them. Two slashes after it make an address in any case.
    let there = || Path::new(a).symlink_metadata().is_ok();
    let mut dir = PathBuf::from(a);
    if let Some(s) = a.to_str() && let Some((scheme, rest)) = s.split_once(':') && scheme.starts_with(|c: char| c.is_ascii_alphabetic()) && scheme.bytes().all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b)) && (rest.starts_with("//") || !there()) {
        if known(s, "trash:") {
            // What's in a folder there can't be shown, but the folder can.
            let first = qingqi::from_uri(&format!("file:///{}", rest.trim_start_matches('/'))).and_then(|p| p.components().nth(1).filter(|c| matches!(c, std::path::Component::Normal(_))).map(|c| qingqi::data_dir().join("Trash/files").join(c)));
            return Given::Place(Loc::Trash, first.filter(|p| p.symlink_metadata().is_ok()).into_iter().collect());
        }
        if known(s, "recent:") { return Given::Place(Loc::Recent, vec![]); }
        if let Some(p) = qingqi::from_uri(s) { dir = p; }
        else if rest.starts_with("//") || known(s, "network:") || known(s, "computer:") { return Given::Address(remote::lower(s)); }
    }
    // Without the slashes at the end.
    let d: PathBuf = std::path::absolute(&dir).unwrap_or(dir).components().collect();
    match d.parent() { Some(p) if d.is_file() => Given::Place(Loc::Dir(p.into()), vec![d.clone()]), _ => Given::Place(Loc::Dir(d), vec![]) }
}

/// Where a place goes once it's connected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Goes { Here, /** A tab of its own. */ Tab, /** One at the end, while the one in front stays. */ Behind, Window, /** It's only mounted. */ Stay }

impl App {
    pub fn new(theme: Theme, waker: Waker, choose: Option<Choose>, places: Vec<std::ffi::OsString>) -> Self {
        let (tx, rx) = channel();
        let (w, t) = (waker.clone(), tx.clone());
        let watcher = watch::Watcher::new(move |wd| { t.send(Msg::Changed(wd)).ok(); w.wake(); });
        let config = qingqi::config_dir();
        std::fs::create_dir_all(config.join("bowu")).ok();
        let own_watch = watcher.add(&config.join("bowu"));
        let theme_watch = [watcher.add(&config.join("gtk-3.0")), watcher.add(&config.join("dconf"))];
        let decoders = [(); 3].map(|()| { let (t, w) = (tx.clone(), waker.clone()); pictures::new(move |g| { t.send(Msg::Pixels(g)).ok(); w.wake(); }) });
        decoders[0].prepare();
        let (special, prefs) = (places::special_dirs(), if choose.is_some() { Prefs::load_chooser() } else { Prefs::load() });
        let mut s = App {
            tabs: vec![], cur: 0, path: TextEdit::new(""), path_focus: false, icons: qingqi::icons::Icons::new(&theme.icon_theme), theme, new_icons: true, 
            best: RefCell::default(), rough: RefCell::default(), finer: RefCell::default(), bare: RefCell::default(), sized: Cell::new(None), turned: false, gone: false, places: places::places(&special, &prefs.places), special, prefs, devices: vec![], phones: vec![], leaving: vec![], shares: vec![], custom: custom::load(), shift: false, said: None, sum: RefCell::default(), apps: Arc::default(), menu: None, choose, dialog: None, picked: None, jobs: vec![], listed: Listed::Not,
            cut: HashSet::new(), undo: vec![], redo: vec![], drop_on: None, band: None, band_base: HashSet::new(),
            cols: Cell::new(1), scale: Cell::new(1.0), arranged: 0, want_row: None, above: Above::default(), kept: vec![], counts: Counts::default(), chord: None, aim: None, beside: false, stepped: 0, place: None, focus: Focus::default(), unsaid: Default::default(), ui: Default::default(), reads: vec![], decoders, pics: RefCell::default(), asked: RefCell::default(), frame: 0, thumbs: RefCell::default(),
            orders: Orders::load(), thumb_queue: Arc::default(), wishes: RefCell::default(), later: RefCell::default(), settle: Cell::default(), held: false, put_off: Cell::default(), far: RefCell::default(), quick: RefCell::default(), preview: Preview::default(), large: None, over: Preview::default(), previewed: RefCell::default(), recount: 0, checking: Arc::default(), typed: (String::new(), None), next: 0, tx, rx, waker, watcher, theme_watch, own_watch, previews: Default::default(),
        };
        if let Some(c) = &s.choose {
            let dir = c.request.folder.clone().into_iter().chain(qingqi::from_uri(&s.prefs.folder)).find(|d| d.is_dir()).unwrap_or_else(qingqi::home);
            s.open_tab(Loc::Dir(dir));
            return s;
        }
        if places.is_empty() && s.restore_tabs() { return s; }
        let mut v: Vec<Given> = places.iter().map(|a| place(a)).collect();
        // Until an address answers there's something else to look at: the other places, or home.
        let front = matches!(v.first(), Some(Given::Address(_)));
        let first = v.iter().position(|g| matches!(g, Given::Place(..))).map(|i| v.remove(i));
        let alone = first.is_none();
        let (loc, reveal) = match first { Some(Given::Place(l, r)) => (l, r), _ => (Loc::Dir(qingqi::home()), vec![]) };
        s.open_tab(loc);
        // A small folder has been read by now.
        s.reveal_now(reveal);
        // Only the front one is read now.
        for (i, g) in v.into_iter().enumerate() {
            match g {
                Given::Place(loc, reveal) => { let t = Tab { reveal, ..s.new_tab(loc) }; s.tabs.push(t); }
                Given::Address(u) => s.connect(u, None, if i > 0 || !front { Goes::Behind } else if alone { Goes::Here } else { Goes::Tab }),
            }
        }
        s
    }

    /// Opens last time's tabs. Only the front one is read now.
    fn restore_tabs(&mut self) -> bool {
        let Ok(text) = std::fs::read_to_string(tabs_file()) else { return false };
        let mut front = 0;
        // An earlier version kept passwords in there.
        let mut told = false;
        for l in text.lines() {
            let (on, u) = l.strip_prefix('*').map_or((false, l), |u| (true, u));
            let a = remote::address(u);
            told |= a.password.is_some();
            let loc = if u == "trash:///" { Loc::Trash } else if u == "recent:///" { Loc::Recent } else { match qingqi::from_uri(u) { Some(p) if remote::is_remote(&p) || p.is_dir() => Loc::Dir(p), None if u.contains("://") && a.sound => Loc::Net(a.uri), _ => continue } };
            if on { front = self.tabs.len(); }
            let t = self.new_tab(loc);
            self.tabs.push(t);
        }
        if self.tabs.is_empty() { if told { self.save_tabs(); } return false; }
        self.switch(front);
        if told { self.save_tabs(); }
        true
    }

    pub fn save_tabs(&self) {
        if self.choose.is_some() { return; }
        let s: String = self.tabs.iter().enumerate().map(|(i, t)| format!("{}{}\n", if i == self.cur { "*" } else { "" }, match &t.loc { Loc::Dir(p) => qingqi::to_uri(p), l => l.text() })).collect();
        use std::{io::Write, os::unix::fs::{OpenOptionsExt, PermissionsExt}};
        // Where someone has been is nobody else's business.
        let private = || { let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(tabs_file())?; f.set_permissions(std::fs::Permissions::from_mode(0o600))?; f.write_all(s.as_bytes()) };
        std::fs::create_dir_all(tabs_file().parent().unwrap()).and_then(|()| private()).ok();
    }

    pub fn setup(&mut self) {
        self.refresh_devices();
        let (tx, w) = (self.tx.clone(), self.waker.clone());
        places::watch_devices(move || { tx.send(Msg::Plugged).ok(); w.wake(); });
        if self.choose.is_none() { self.spawn(|| Some(Msg::Apps(apps::installed()))); }
        self.spawn(|| theme::refresh_interface().then_some(Msg::Interface));
    }

    pub fn spawn(&self, f: impl FnOnce() -> Option<Msg> + Send + 'static) {
        let (tx, w) = (self.tx.clone(), self.waker.clone());
        std::thread::spawn(move || if let Some(m) = f() { tx.send(m).ok(); w.wake(); });
    }

    /// Sends from another thread, more than once.
    pub fn sender(&self) -> impl Fn(Msg) + Send + 'static { let (tx, w) = (self.tx.clone(), self.waker.clone()); move |m| { tx.send(m).ok(); w.wake(); } }

    pub fn refresh_devices(&self) {
        self.far.borrow_mut().clear();
        self.spawn(|| Some(Msg::Devices(places::devices())));
        self.spawn(|| { let (p, s) = remote::mounts(); Some(Msg::Mounts(p, s)) });
    }

    pub fn tab(&self) -> &Tab { &self.tabs[self.cur] }
    pub fn tab_mut(&mut self) -> &mut Tab { &mut self.tabs[self.cur] }
    /// The folder on screen, unless it's the trash.
    pub fn dir(&self) -> Option<PathBuf> { match &self.tab().loc { Loc::Dir(p) => Some(p.clone()), _ => None } }

    // Navigation

    fn new_tab(&mut self, loc: Loc) -> Tab {
        let id = self.new_serial();
        Tab::new(id, loc)
    }
    pub fn new_serial(&mut self) -> u64 { self.next += 1; self.next }

    pub fn open_tab(&mut self, loc: Loc) {
        if self.choose.is_some() && !self.tabs.is_empty() { return self.go(loc); }
        let at = (self.cur + 1).min(self.tabs.len());
        let t = self.new_tab(loc);
        self.tabs.insert(at, t);
        self.cur = at;
        self.load(true);
    }

    pub fn jobs_open(&self) -> bool { matches!(self.listed, Listed::Own | Listed::Open) && !self.jobs.is_empty() }
    pub fn flip_jobs(&mut self) { self.listed = if self.jobs_open() { Listed::Shut } else { Listed::Open }; }
    /// Opens the list once something takes its time, and forgets about it when all is done. Says when to look again.
    fn list_jobs(&mut self, now: Instant) -> Option<Duration> {
        let first = self.at_work().map(|j| j.began).min();
        let over = if self.listed == Listed::Open { self.jobs.is_empty() } else { first.is_none() };
        if over { self.listed = Listed::Not; }
        if self.listed != Listed::Not { return None; }
        let left = LISTED.saturating_sub(now - first?);
        if left.is_zero() { self.listed = Listed::Own; return None; }
        Some(left)
    }
    /// The jobs worth waiting for. Reaching a server isn't: it may never answer, and nothing is lost.
    pub fn at_work(&self) -> impl Iterator<Item = &Job> { self.jobs.iter().filter(|j| j.label != CONNECTING.get()) }
    /// Closes the window, but asks first if something is still going on.
    pub fn ask_to_close(&mut self, tx: &mut Tx) {
        if self.at_work().next().is_none() { self.save_tabs(); return tx.close(); }
        // Asking again is no answer.
        if matches!(self.dialog, Some(Dialog::Quit)) { return; }
        while self.dialog.is_some() { self.cancel(); }
        self.menu = None;
        self.dialog = Some(Dialog::Quit);
    }

    pub fn close_tab(&mut self, i: usize, tx: &mut Tx) {
        if self.choose.is_some() { return self.leave(); }
        if self.tabs.len() == 1 { return self.ask_to_close(tx); }
        let t = self.tabs.remove(i);
        t.stop.store(true, Relaxed);
        self.unwatch(t.watch);
        if self.cur > i || self.cur == self.tabs.len() { self.cur -= 1; }
        let c = self.cur;
        self.switch(c);
    }

    pub fn switch(&mut self, i: usize) {
        self.cur = i.min(self.tabs.len() - 1);
        self.stepped += 1;
        self.ui.bar.turn();
        // A restored tab that hasn't been read yet.
        if self.tab().serial == 0 { let v = std::mem::take(&mut self.tab_mut().reveal); self.load(true); self.reveal_now(v); } else { self.show_path(); if self.columns() { self.look_above(); self.await_lists(); self.want_row = self.tab().cursor_row(); } }
        self.waker.wake();
    }

    fn show_path(&mut self) {
        self.path = TextEdit::new(&self.tab().loc.text());
        self.path_focus = false;
        self.band = None;
        self.menu = None;
    }

    /// Two tabs on the same folder share one watch, and so may the preview.
    pub fn unwatch(&self, wd: Option<i32>) {
        if let Some(wd) = wd && !self.tabs.iter().any(|t| t.watch == Some(wd)) && !self.theme_watch.contains(&Some(wd)) && self.own_watch != Some(wd) && self.preview.watch != Some(wd) && self.over.watch != Some(wd) && self.above.watch != Some(wd) { self.watcher.remove(wd); }
    }

    pub fn go(&mut self, loc: Loc) {
        self.keep_place();
        let t = self.tab_mut();
        if t.loc != loc { let old = std::mem::replace(&mut t.loc, loc); t.back.push(old); t.forward.clear(); }
        self.load(true);
    }
    pub fn back(&mut self) {
        if self.tab().back.is_empty() { return; }
        self.keep_place();
        let t = self.tab_mut();
        if let Some(l) = t.back.pop() { let old = std::mem::replace(&mut t.loc, l); t.forward.push(old); self.load(true); }
    }
    pub fn forward(&mut self) {
        if self.tab().forward.is_empty() { return; }
        self.keep_place();
        let t = self.tab_mut();
        if let Some(l) = t.forward.pop() { let old = std::mem::replace(&mut t.loc, l); t.back.push(old); self.load(true); }
    }
    pub fn up(&mut self) {
        if self.columns() { return self.climb(); }
        if let Some(d) = self.dir() && let Some(p) = d.parent() {
            self.go(Loc::Dir(p.into()));
            self.reveal_now(vec![d]);
        }
    }

    /// Lists the tab's folder off the UI thread. `fresh` clears what's on screen first.
    pub fn load(&mut self, fresh: bool) {
        self.next += 1;
        let serial = self.next;
        self.tab_mut().stale = false;
        if fresh {
            self.large = None;
            self.stepped += 1;
            // Previews known from folders long left.
            if self.thumbs.borrow().len() > 5000 { self.thumbs.borrow_mut().clear(); }
            let old = self.tab_mut().watch.take();
            self.unwatch(old);
            let wd = match &self.tab().loc { Loc::Dir(p) if !remote::is_remote(p) => self.watcher.add(p), Loc::Dir(_) | Loc::Net(_) | Loc::Recent => None, Loc::Trash => self.watcher.add(&qingqi::data_dir().join("Trash/files")) };
            let t = self.tab_mut();
            t.watch = wd;
            (t.entries, t.shown, t.search, t.error) = (vec![], vec![], None, None);
            t.selected.clear();
            (t.anchor, t.cursor) = (None, None);
            t.reveal.clear();
            if self.prefs.view == View::Columns {
                let t = self.tab_mut();
                (t.visual, t.clicked, t.find, t.origin, t.aimed, t.partial) = (None, None, None, None, false, false);
                t.pattern.clear();
                t.end = None;
                (t.cursor, t.row) = t.memory.get(&t.loc).map_or((None, 0), |(p, r)| (Some(p.clone()), *r));
            }
            self.ui.scroll = 0.0;
            self.ui.bar.turn();
            self.ui.stop();
            self.show_path();
            if let Some(d) = self.dir() { kept(self.orders.used(&d)); }
        }
        let t = self.tab_mut();
        t.stop.store(true, Relaxed);
        t.stop = Arc::default();
        (t.serial, t.loading) = (serial, true);
        t.asked = Some(Instant::now());
        let (id, loc) = (t.id, t.loc.clone());
        let away: Vec<PathBuf> = t.away.iter().map(|e| e.path.clone()).filter(|p| !remote::is_remote(p)).collect();
        if fresh { self.drop_thumb_queue(); }
        self.spawn(move || {
            let r = match loc {
                Loc::Net(u) => remote::list(&u).map(|v| (v, vec![])),
                Loc::Dir(p) => list::list(&p).map(|v| (v, vec![])).map_err(|e| e.to_string()),
                Loc::Recent => Ok((places::recent(), vec![])),
                Loc::Trash => ops::trash_list().map(|items| items.into_iter().filter_map(|i| {
                    let mut e = Entry::read(ops::trash_file(&i)?).ok()?;
                    e.name = i.name.to_string_lossy().into_owned();
                    Some((e, i))
                }).unzip()),
            };
            let away = away.into_iter().map(|p| (p.clone(), Entry::read(p).ok())).collect();
            Some(Msg::List(id, serial, r, away))
        });
        // Most folders are read in a few milliseconds: waiting that long saves an empty frame.
        if fresh {
            self.look_above();
            self.await_lists();
            if self.tab().loading { self.seed(); }
        }
    }
    fn await_lists(&mut self) {
        let until = Instant::now() + Duration::from_millis(40);
        while (self.tab().loading || self.above.loading) && let Ok(m) = self.rx.recv_timeout(until.saturating_duration_since(Instant::now())) { self.handle(m); }
    }

    /// Previews of a folder that was left aren't worth making. They're asked for again on return.
    fn drop_thumb_queue(&self) {
        let old = std::mem::take(&mut self.thumb_queue.lock().unwrap().here);
        for (p, ..) in old { self.thumbs.borrow_mut().remove(&p); }
    }

    pub fn search(&mut self) {
        if self.columns() && self.choose.is_none() { self.tab_mut().stow(); }
        let Loc::Dir(dir) = self.tab().loc.clone() else { self.arrange(self.cur); return };
        let q = self.tab().search.as_ref().map(|e| e.text.trim().to_lowercase()).unwrap_or_default();
        if q.is_empty() { self.load(false); return; }
        self.next += 1;
        let (serial, hidden) = (self.next, self.prefs.hidden);
        let t = self.tab_mut();
        t.stop.store(true, Relaxed);
        t.stop = Arc::default();
        (t.serial, t.loading) = (serial, true);
        t.selected.clear();
        let (id, stop) = (t.id, t.stop.clone());
        self.spawn(move || {
            // Lets a fast typist finish.
            std::thread::sleep(Duration::from_millis(120));
            let (mut queue, mut found) = (std::collections::VecDeque::from([dir]), vec![]);
            while let Some(d) = queue.pop_front() {
                for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
                    if stop.load(Relaxed) { return None; }
                    let name = e.file_name().to_string_lossy().to_lowercase();
                    if !hidden && name.starts_with('.') { continue; }
                    if e.file_type().is_ok_and(|t| t.is_dir()) { queue.push_back(e.path()); }
                    if name.contains(&q) && let Ok(e) = Entry::read(e.path()) { found.push(e); }
                }
                if found.len() >= 5000 { break; }
            }
            Some(Msg::List(id, serial, Ok((found, vec![])), HashMap::new()))
        });
    }

    /// Sorts and filters a tab's entries again.
    pub fn arrange(&mut self, i: usize) { let old = if self.columns() { self.tabs[i].order() } else { vec![] }; self.arrange_from(i, old); }
    /// `old` is the order the files were in, for the cursor to find its place again.
    fn arrange_from(&mut self, i: usize, old: Vec<PathBuf>) {
        let (p, (by, down)) = (self.prefs.clone(), self.order_of(&self.tabs[i]));
        self.arranged += 1;
        let t = &mut self.tabs[i];
        // These keep their order, newest first.
        if !matches!(t.loc, Loc::Trash | Loc::Recent) { list::sort(&mut t.entries, by, down); }
        let q = if !matches!(t.loc, Loc::Dir(_)) { t.search.as_ref().map(|e| e.text.to_lowercase()) } else { None };
        t.shown = (0..t.entries.len()).filter(|&i| {
            let e = &t.entries[i];
            self.choose.as_ref().is_none_or(|c| c.shows(e) && (c.usable(e) || t.search.is_none())) && (p.hidden || matches!(t.loc, Loc::Trash | Loc::Recent) || !e.hidden()) && q.as_ref().is_none_or(|q| e.name.to_lowercase().contains(q.as_str()))
        }).collect();
        let there: HashSet<&PathBuf> = t.shown.iter().map(|&i| &t.entries[i].path).collect();
        t.selected.retain(|p| there.contains(p));
        if p.view != View::Columns { return; }
        if !p.hidden { t.away.retain(|e| !e.hidden()); }
        t.take_back();
        let (at, was) = (t.row, t.cursor.clone());
        // It was somewhere else than in what was listed before.
        let new = !old.is_empty() && was.as_ref().is_some_and(|c| !old.contains(c));
        t.settle_cursor(&old);
        if i != self.cur { return; }
        // A cursor that was in sight stays there, and so does one that had to move.
        let y = at as f32 * columns::ROW - self.ui.scroll;
        if new || t.cursor != was || t.row != at && y > -columns::ROW && y < self.ui.area[3] || old.is_empty() { self.want_row = t.cursor_row(); }
    }

    fn arrange_all(&mut self) { for i in 0..self.tabs.len() { self.arrange(i); } crate::menu::tick_order(self); }

    /// Has new files selected once they're listed. In columns that moves the cursor, so it's left alone if the user has
    /// moved it `since`: the next key is meant for what they put it on.
    fn reveal(&mut self, v: Vec<PathBuf>, since: u64) { let t = self.tab_mut(); (t.reveal, t.since) = (v, since); }
    /// The same for what the user has just named, which is a move of theirs: a job from before leaves the cursor there.
    fn reveal_own(&mut self, v: Vec<PathBuf>) { self.stepped += 1; self.reveal(v, self.stepped); }
    fn reveal_now(&mut self, v: Vec<PathBuf>) { self.reveal_own(v); self.apply_reveal(self.cur); }
    fn since(&self, job: u64) -> u64 { self.jobs.iter().find(|j| j.id == job).map_or(u64::MAX, |j| j.since) }

    fn apply_reveal(&mut self, i: usize) {
        let t = &mut self.tabs[i];
        if self.prefs.view == View::Columns && t.since != self.stepped { t.reveal.clear(); }
        let hit: Vec<PathBuf> = t.shown.iter().map(|&i| &t.entries[i].path).filter(|p| t.reveal.contains(p)).cloned().collect();
        if hit.is_empty() { return; }
        t.reveal.clear();
        if self.prefs.view == View::Columns {
            // New files aren't marked. Moving the cursor would mark some while a range is.
            if t.visual.is_some() { return; }
            (t.cursor, t.aimed) = (hit.into_iter().next(), true);
            t.anchor = t.cursor.clone();
            if let Some(r) = t.cursor_row() { t.row = r; if i == self.cur { self.want_row = Some(r); } }
            return;
        }
        t.cursor = hit.first().cloned();
        t.anchor = t.cursor.clone();
        t.selected = hit.into_iter().collect();
    }

    // Selection

    pub fn shown(&self) -> impl Iterator<Item = &Entry> { let t = self.tab(); t.shown.iter().map(|&i| &t.entries[i]) }
    /// What operations act on. In columns that includes files marked in other folders, or it's what's under the cursor.
    pub fn chosen(&self) -> Vec<Entry> {
        let t = self.tab();
        if let Some(v) = &self.aim { return v.clone(); }
        if self.columns() { let mut v = t.targets(self.choose.is_none() || t.aimed); v.retain(|e| self.usable(e)); return v; }
        self.shown().filter(|e| t.selected.contains(&e.path)).cloned().collect()
    }
    /// The same, without what's inside a marked folder: it goes where that goes.
    pub fn chosen_paths(&self) -> Vec<PathBuf> { let v = self.chosen(); if self.columns() { columns::tops(v) } else { v }.into_iter().map(|e| e.path).collect() }

    /// Has what follows act on what the open menu was opened for, however the files have changed since. False if that's all gone.
    pub fn take_aim(&mut self) -> bool {
        let Some(mut v) = self.menu.as_ref().and_then(|m| m.on.clone()) else { return true };
        let (ground, listed) = (v.is_empty(), matches!(self.tab().loc, Loc::Net(_)));
        v.retain(|e| listed || remote::is_remote(&e.path) || e.path.symlink_metadata().is_ok());
        if v.is_empty() && !ground { self.menu = None; self.note(tr("File not found", "文件不存在")); return false; }
        (self.aim, self.beside) = (Some(v), self.menu.as_ref().is_some_and(|m| m.beside));
        true
    }

    /// Where something made from the chosen files goes: this folder, or theirs if they're in a column beside it.
    pub fn place_for(&self) -> Option<PathBuf> { self.aim.as_ref().filter(|_| self.beside).and_then(|v| v.first()?.path.parent().map(PathBuf::from)).or_else(|| self.dir()) }

    pub fn click(&mut self, p: &Path, ctrl: bool, shift: bool) {
        let (mut ctrl, mut shift) = (ctrl, shift);
        if let Some(c) = &self.choose {
            if !c.multiple() { (ctrl, shift) = (false, false); }
            let Some(e) = self.shown().find(|e| e.path == p) else { return };
            // The arrow keys still get past it.
            if !c.usable(e) { let columns = self.columns(); self.tab_mut().stay(); self.stepped += 1; let t = self.tab_mut(); t.selected.clear(); (t.cursor, t.anchor) = (Some(p.into()), None); t.aimed = columns; return; }
            // Saving over a file takes its name.
            if c.saves() && !e.is_dir { let n = e.name.clone(); self.choose.as_mut().unwrap().name = TextEdit::new(&n); }
        }
        if self.columns() { return self.click_column(p, ctrl, shift); }
        let order: Vec<PathBuf> = if shift { self.shown().map(|e| e.path.clone()).collect() } else { vec![] };
        let t = self.tab_mut();
        if shift && let Some(a) = &t.anchor && let (Some(a), Some(b)) = (order.iter().position(|x| x == a), order.iter().position(|x| x == p)) {
            if !ctrl { t.selected.clear(); }
            t.selected.extend(order[a.min(b)..=a.max(b)].iter().cloned());
            self.keep_usable();
            self.tab_mut().cursor = Some(p.into());
            return;
        } else if ctrl {
            if !t.selected.remove(p) { t.selected.insert(p.into()); }
            (t.anchor, t.cursor) = (Some(p.into()), Some(p.into()));
            return self.keep_usable();
        } else {
            t.selected = HashSet::from([p.to_owned()]);
            t.anchor = Some(p.into());
        }
        t.cursor = Some(p.into());
    }

    pub fn move_cursor(&mut self, by: isize, shift: bool, tx: &mut Tx) {
        let n = self.tab().shown.len();
        if n == 0 { return; }
        let at = self.tab().cursor.as_ref().and_then(|c| self.shown().position(|e| e.path == *c));
        let to = at.map_or(if by == isize::MAX / 2 || (by < 0 && by != isize::MIN / 2) { n - 1 } else { 0 }, |a| a.saturating_add_signed(by).min(n - 1));
        let p = self.shown().nth(to).unwrap().path.clone();
        self.click(&p, false, shift);
        self.want_row = Some(to);
        tx.redraw();
    }

    /// Whether only a part of the folder is there yet, so "all" would mean something else.
    fn unread(&mut self) -> bool { let r = self.tab().partial; if r { self.note(tr("Loading…", "正在读取…")); } else { self.tab_mut().visual = None; } r }
    pub fn select_all(&mut self) { if self.unread() { return; } if self.choose.as_ref().is_some_and(|c| !c.multiple()) { return; } let all = self.shown().map(|e| e.path.clone()).collect(); self.tab_mut().selected = all; self.keep_usable(); }
    /// Drops what the program asking can't have.
    pub fn keep_usable(&mut self) {
        let Some(c) = &self.choose else { return };
        let t = self.tab();
        // Folders beside files wouldn't be handed over, so they don't look as if they were.
        let files = !c.folders() && self.shown().any(|e| !e.is_dir && t.selected.contains(&e.path));
        let not: Vec<PathBuf> = self.shown().filter(|e| !c.usable(e) || files && e.is_dir).map(|e| e.path.clone()).collect();
        for p in not { self.tab_mut().selected.remove(&p); }
    }
    pub fn invert(&mut self) { if self.unread() { return; } let v = self.shown().filter(|e| !self.tab().selected.contains(&e.path)).map(|e| e.path.clone()).collect(); self.tab_mut().selected = v; self.keep_usable(); }

    pub fn type_ahead(&mut self, s: &str) {
        if self.typed.1.is_none_or(|t| t.elapsed() > Duration::from_millis(900)) { self.typed.0.clear(); }
        self.typed.0.push_str(&s.to_lowercase());
        self.typed.1 = Some(Instant::now());
        let hit = self.shown().enumerate().find(|(_, e)| e.name.to_lowercase().starts_with(&self.typed.0)).map(|(i, e)| (i, e.path.clone()));
        if let Some((i, p)) = hit { self.click(&p, false, false); self.want_row = Some(i); }
    }

    // Files

    fn fail(&mut self, title: &str, body: impl Into<String>) { self.dialog = Some(Dialog::Message(title.into(), body.into())); }
    pub fn check(&mut self, title: &str, r: Result<(), String>) { if let Err(e) = r { self.fail(title, e); } }

    /// What a double click does. `launch` always hands files to their program, even archives.
    pub fn open(&mut self, e: &Entry, launch: bool) {
        if let Loc::Net(_) = self.tab().loc { self.open_place(&Target::Remote(e.path.to_string_lossy().into_owned()), Goes::Here); }
        else if self.tab().loc == Loc::Trash { self.properties(vec![e.clone()]); }
        else if e.is_dir { self.go(Loc::Dir(e.path.clone())); }
        else if self.choose.is_some() { if self.usable(e) { self.click(&e.path, false, false); self.accept(); } }
        else if !launch && archive::is_archive(e.mime) { self.extract(vec![e.path.clone()], false, None); }
        else if self.runs(e) { let p = e.path.clone(); self.launch(move |f| actions::start(&p, f)); }
        else { self.hand_over(vec![ToOpen { path: e.path.clone(), link: e.is_link, mime: e.mime }]); }
    }
    /// Has the default program for its type open each file.
    fn hand_over(&mut self, files: Vec<ToOpen>) {
        if files.is_empty() { return; }
        let (apps, focus, send, busy) = (self.apps.clone(), self.focus.clone(), self.sender(), Busy::new());
        std::thread::spawn(move || opening::open(files, &apps, &focus, busy, |r| send(match r { Ok((p, mime)) => Msg::Choose(mime, vec![p]), Err(e) => Msg::Error(tr("Couldn't open file", "打不开文件").into(), e) })));
    }
    /// Starts something, whose window may come to the front as `Focus` allows. Asking for that takes a moment.
    pub fn launch(&self, f: impl FnOnce(&Focus) -> Result<Started, String> + Send + 'static) {
        let (focus, busy) = (self.focus.clone(), Busy::new());
        self.spawn(move || { let r = f(&focus); drop(busy); r.and_then(Started::outcome) }.err().map(|e| Msg::Error(tr("Couldn't start", "启动失败").into(), e)));
    }
    /// Asks which program opens files of a type. Several of a kind are asked about once, and other kinds after that.
    fn choose_app(&mut self, mime: &'static str, files: Vec<PathBuf>) {
        if let Some(Dialog::OpenWith { mime: m, paths, .. }) = &mut self.dialog && *m == mime { return paths.extend(files); }
        if self.dialog.is_some() {
            let waits = self.unsaid.iter_mut().find_map(|u| match u { Msg::Choose(m, v) if *m == mime => Some(v), _ => None });
            match waits { Some(v) => v.extend(files), None => self.unsaid.push_back(Msg::Choose(mime, files)) }
            return;
        }
        let mut filter = TextEdit::new("");
        filter.focused = true;
        self.dialog = Some(Dialog::OpenWith { mime, paths: files, filter, default: false });
    }

    /// Whether a double click runs it. What opens AppImages, such as an installer, comes first. The menu still runs one.
    fn runs(&self, e: &Entry) -> bool { actions::program(e) && (e.mime != "application/vnd.appimage" || apps::for_mime(&self.apps, e.mime).is_empty()) }

    pub fn open_chosen(&mut self, launch: bool) {
        let v = self.chosen();
        if let [one] = &v[..] { self.open(one, launch); return; }
        if self.choose.is_some() { return self.accept(); }
        if self.tab().loc == Loc::Trash { return; }
        let (dirs, files): (Vec<_>, Vec<_>) = v.into_iter().partition(|e| e.is_dir);
        for d in dirs { self.open_tab(Loc::Dir(d.path)); }
        // Each opens in the default app for its own type.
        let (packed, files): (Vec<_>, Vec<_>) = files.into_iter().partition(|f| !launch && archive::is_archive(f.mime));
        self.extract(packed.into_iter().map(|f| f.path).collect(), false, None);
        self.hand_over(files.into_iter().map(|f| ToOpen { path: f.path, link: f.is_link, mime: f.mime }).collect());
    }

    pub fn open_place(&mut self, t: &Target, to: Goes) {
        let loc = match t.clone() {
            Target::Dir(p) => Loc::Dir(p),
            Target::Trash => Loc::Trash,
            Target::Recent => Loc::Recent,
            // Another window connects by itself. What a window is started with can be seen by everyone, so not the password.
            Target::Remote(u) if to == Goes::Window => Loc::Net(remote::address(&u).uri),
            Target::Remote(u) => return self.connect(u, None, to),
            Target::Device(d) => {
                if self.devices.iter().any(|p| p.target == *t && p.drive.as_ref().is_some_and(|d| self.leaving.iter().any(|l| l.0 == d.device))) { return; }
                return self.spawn(move || Some(drives::mount(&d).map_or_else(|e| Msg::Error(tr("Couldn't mount", "挂载失败").into(), e), |p| Msg::Mounted(p, to))));
            }
        };
        self.open_at(loc, to);
    }
    fn open_at(&mut self, l: Loc, to: Goes) {
        match to { Goes::Here => self.go(l), Goes::Tab => self.open_tab(l), Goes::Behind => { let t = self.new_tab(l); self.tabs.push(t); } Goes::Window => self.open_window(l), Goes::Stay => {} }
    }
    pub fn open_window(&mut self, l: Loc) {
        // After an update the file this runs from is gone, and the installed one is newer.
        let exe = std::env::current_exe().ok().filter(|p| p.exists()).unwrap_or_else(|| "bowu".into());
        let at = match l { Loc::Dir(p) => p.into_os_string(), l => l.text().into() };
        self.launch(move |f| f.spawn(std::process::Command::new(exe).arg(at), "bowu"));
    }

    /// A password in the address only goes to where gio asks for it.
    fn connect(&mut self, uri: String, login: Option<(String, String)>, to: Goes) {
        let (id, _) = self.job(CONNECTING.get());
        let remote::Address { uri, user, password, sound } = remote::address(&uri);
        let login = login.or_else(|| Some((user.unwrap_or_default(), password?)));
        self.spawn(move || {
            let r = if sound { remote::open(&uri, login.as_ref().map(|(u, p)| (u.as_str(), p.as_str()))) } else { Err(Failed::Other(tr("The address contains control characters", "地址包含控制字符").into())) };
            Some(Msg::Opened(id, uri, r.map(|o| match o { Opened::Dir(p) => Loc::Dir(p), Opened::Listing(u) => Loc::Net(u) }), to))
        });
    }

    /// Unmounts a place, or with `out` has its whole drive ready to be pulled out.
    pub fn eject(&mut self, p: &Place, out: bool) {
        let drive = p.drive.clone();
        let (device, mounts) = match (drive.clone().filter(|_| out), &p.eject, &p.target) { (Some(d), ..) => (d.device, d.mounts), (None, Some(d), Target::Dir(m)) if !out => (d.clone(), vec![m.clone()]), _ => return };
        // Pressed twice, or it's a part of what's going already.
        if self.leaving.iter().any(|l| l.0 == device || l.1.iter().any(|m| mounts.contains(m))) { return; }
        let fail = if out { tr("Couldn't eject", "移除失败") } else { tr("Couldn't unmount", "卸载失败") };
        if self.jobs.iter().flat_map(|j| &j.on).any(|p| mounts.iter().any(|m| p.starts_with(m) || m.starts_with(p))) { return self.fail(fail, trf!("“{}” is in use", "“{}”正在使用", p.label)); }
        self.leave_drive(&mounts);
        self.leaving.push((device.clone(), mounts));
        let (id, progress) = self.job(if out { tr("Ejecting", "正在移除") } else { tr("Unmounting", "正在卸载") });
        let job = self.jobs.last_mut().unwrap();
        (job.what, job.stops) = (p.label.clone(), !device.contains("://"));
        let (label, going) = (p.label.clone(), drives::Going::new());
        let say = out.then_some(if device.starts_with("/dev/sr") { tr("Ejected", "已弹出") } else { tr("Safe to unplug", "可以拔出") });
        self.spawn(move || {
            let r = match &drive { Some(d) if out => drives::take_out(d, &label, &progress), d => drives::unmount(&device, &label, d.as_ref(), &progress) };
            drop(going);
            Some(Msg::Left { id, device, fail, r, say })
        });
    }
    pub fn cancel_job(&mut self, id: u64) {
        let Some(j) = self.jobs.iter_mut().find(|j| j.id == id && !j.progress.settled.load(SeqCst)) else { return };
        j.progress.cancel.store(true, SeqCst);
        // What was unmounted by then is mounted again first.
        if j.stops { (j.label, j.stops) = (tr("Canceling", "正在取消"), false); }
    }
    /// Whether it's on a drive that's being unmounted, so that nothing begins to read it.
    pub fn is_leaving(&self, p: &Path) -> bool { self.leaving.iter().any(|l| l.1.iter().any(|m| p.starts_with(m))) }
    /// Gets everything of ours out of there: tabs, previews and what makes them.
    fn leave_drive(&mut self, mounts: &[PathBuf]) {
        let on = |p: &Path| mounts.iter().any(|m| p.starts_with(m));
        for i in 0..self.tabs.len() {
            if matches!(&self.tabs[i].loc, Loc::Dir(p) if on(p)) { let cur = self.cur; self.cur = i; self.go(Loc::Dir(qingqi::home())); self.switch(cur); }
            let t = &mut self.tabs[i];
            t.selected.retain(|p| !on(p));
            t.away.retain(|e| !on(&e.path));
        }
        if self.large.as_ref().is_some_and(|q| on(&q.entry.path)) { self.large = None; }
        for at in [Spot::Side, Spot::Over] { if self.spot(at).wanted().is_some_and(|e| on(&e.path)) { self.look_away(at); } }
        // Counting what's in a folder keeps it open.
        { let mut s = self.sum.borrow_mut(); if s.paths.iter().any(|p| on(p)) { s.stop.store(true, Relaxed); *s = Sum::default(); } }
        { let mut w = self.thumb_queue.lock().unwrap(); w.here.retain(|j| !on(&j.0)); w.beside.retain(|j| !on(&j.0)); }
        self.thumbs.borrow_mut().retain(|p, _| !on(p));
        if std::env::current_dir().is_ok_and(|d| on(&d)) { std::env::set_current_dir("/").ok(); }
    }

    /// From the path bar: a folder, a file, or an address.
    pub fn go_text(&mut self) {
        let s = remote::lower(self.path.text.trim());
        if s.starts_with("trash:") && self.choose.is_none() { self.go(Loc::Trash); return; }
        if s.starts_with("recent:") { self.go(Loc::Recent); return; }
        let p = qingqi::from_uri(&s).unwrap_or_else(|| match s.strip_prefix('~') {
            Some(r) if r.is_empty() || r.starts_with('/') => qingqi::home().join(r.trim_start_matches('/')),
            _ => PathBuf::from(&s),
        });
        if s.contains("://") && !s.starts_with("file:") { self.path = TextEdit::new(&remote::address(&s).uri); self.open_place(&Target::Remote(s), Goes::Here); }
        else if p.is_dir() {
            let p = if p.is_absolute() { p } else { self.dir().unwrap_or_default().join(p) };
            self.go(Loc::Dir(p));
        } else if p.is_file() && self.choose.is_some() { self.point_at(&[p]); }
        else if p.is_file() { let mime = of_name(&p.file_name().unwrap_or_default().to_string_lossy()); let link = p.is_symlink(); self.hand_over(vec![ToOpen { path: p, link, mime }]); self.show_path(); }
        else { self.fail(tr("Location not found", "位置不存在"), s); }
    }

    pub fn copy(&mut self, cut: bool, tx: &mut Tx) {
        let v = self.chosen_paths();
        if v.is_empty() || !self.tab().loc.real() { return; }
        let uris: Vec<String> = v.iter().map(|p| qingqi::to_uri(p)).collect();
        let text: Vec<String> = v.iter().map(|p| p.display().to_string()).collect();
        let mut f = vec![("x-special/gnome-copied-files".to_owned(), format!("{}\n{}", if cut { "cut" } else { "copy" }, uris.join("\n")).into_bytes()), ("text/uri-list".to_owned(), format!("{}\r\n", uris.join("\r\n")).into_bytes())];
        f.extend(["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"].map(|m| (m.to_owned(), text.join("\n").into_bytes())));
        tx.copy(f);
        self.spent(&v);
        self.cut = if cut { v.into_iter().collect() } else { HashSet::new() };
        if self.columns() { self.note(if cut { tr("Cut to clipboard", "已剪切") } else { tr("Copied", "已复制") }); }
    }

    /// Reads the first of these the clipboard has.
    fn read(&mut self, kinds: &[&str], what: Read, tx: &mut Tx) -> bool {
        let all = tx.formats();
        let Some(m) = kinds.iter().find(|k| all.iter().any(|a| a == *k)) else { return false };
        let id = tx.read(m);
        self.reads.push((id, what));
        true
    }
    pub fn paste(&mut self, dir: PathBuf, tx: &mut Tx) { if !self.read(&["x-special/gnome-copied-files", "text/uri-list"], Read::Files(dir.clone()), tx) { self.paste_image(dir, tx); } }
    pub fn paste_link(&mut self, dir: PathBuf, tx: &mut Tx) { self.read(&["text/uri-list", "x-special/gnome-copied-files"], Read::Link(dir), tx); }
    pub fn paste_text(&mut self, tx: &mut Tx) { self.read(&["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"], Read::Text, tx); }

    /// The clipboard's answer. Returns text meant for a text field.
    pub fn pasted(&mut self, id: u64, data: Option<Vec<u8>>) -> Option<String> {
        let what = self.reads.swap_remove(self.reads.iter().position(|r| r.0 == id)?).1;
        let text = |d: Option<Vec<u8>>| String::from_utf8_lossy(&d.unwrap_or_default()).into_owned();
        match what {
            // A part of a list isn't one: after a cut the rest would be lost, or the end of a name.
            Read::Files(_) | Read::Link(_) if data.is_none() => self.fail(tr("Couldn't paste", "粘贴失败"), tr("Couldn't read the files on the clipboard", "无法读取剪贴板里的文件")),
            Read::Files(dir) => self.paste_uris(&text(data), dir),
            Read::Link(dir) => self.link_uris(&text(data), dir),
            Read::Text => return Some(text(data)),
            Read::Image(dir, ending) => {
                let Some(d) = data.filter(|d| !d.is_empty()) else { self.fail(tr("Couldn't paste", "粘贴失败"), tr("Couldn't read the image on the clipboard", "无法读取剪贴板里的图片")); return None };
                let name = trf!("Image_{}.{ending}", "图片_{}.{ending}", qingqi::local(std::time::SystemTime::now(), "_", true).replace(':', "-"));
                let (id, p) = self.job_for(tr("Pasting", "正在粘贴"), &[dir.join(&name)]);
                self.jobs.last_mut().unwrap().on.push(dir.clone());
                self.spawn(move || {
                    let r = ops::save_new(&dir, &name, &d);
                    // Until here the end of the program waits for it.
                    drop(p);
                    Some(Msg::Done(id, Kind::Copy, match r { Ok(p) => Report { made: vec![(p.clone(), p)], ..Report::default() }, Err(e) => Report { errors: vec![e.to_string()], ..Report::default() } }))
                });
            }
        }
        None
    }
    fn link_uris(&mut self, s: &str, dir: PathBuf) { self.transfer(Kind::Link, s.lines().filter_map(|l| qingqi::from_uri(l.trim())).collect(), dir); }

    /// Saves a copied picture as a file.
    pub fn paste_image(&mut self, dir: PathBuf, tx: &mut Tx) {
        const KINDS: [(&str, &str); 8] = [("image/png", "png"), ("image/jpeg", "jpg"), ("image/webp", "webp"), ("image/gif", "gif"), ("image/svg+xml", "svg"), ("image/avif", "avif"), ("image/tiff", "tif"), ("image/bmp", "bmp")];
        let all = tx.formats();
        if let Some((mime, ending)) = KINDS.into_iter().find(|k| all.iter().any(|a| a == k.0)) { self.read(&[mime], Read::Image(dir, ending), tx); }
    }

    /// Opens the folder menu once it's known what can be pasted, so it never changes on screen.
    pub fn background_menu(&mut self, x: f32, y: f32, tx: &mut Tx) {
        // Marks in columns are too much work to lose this way. The menu is about the folder all the same.
        if !self.columns() { self.tab_mut().selected.clear(); }
        let v = crate::menu::background(self, &tx.formats());
        self.open_menu(x, y, v);
        if let Some(m) = &mut self.menu { m.on = Some(vec![]); }
    }

    /// For something in a column beside the files. It's about that alone, unless it's marked: then it's about all marks, as in the middle.
    pub fn menu_beside(&mut self, x: f32, y: f32, e: Entry) {
        let marked = self.marked(&e.path);
        if !marked { (self.aim, self.beside) = (Some(vec![e]), true); }
        let (v, on) = (crate::menu::files(self), self.chosen());
        let beside = self.beside;
        (self.aim, self.beside) = (None, false);
        self.open_menu(x, y, v);
        if let Some(m) = &mut self.menu { (m.on, m.beside) = (Some(on), beside); }
    }

    fn paste_uris(&mut self, s: &str, dir: PathBuf) {
        let kind = if s.lines().next() == Some("cut") { Kind::Move } else { Kind::Copy };
        let v: Vec<PathBuf> = s.lines().filter_map(|l| qingqi::from_uri(l.trim())).collect();
        if kind == Kind::Move { self.cut.clear(); }
        self.transfer(kind, v, dir);
    }

    /// `whole`: these are all there were, and not only those that are files.
    pub fn dropped(&mut self, files: Vec<PathBuf>, whole: bool, dir: PathBuf, land: Landing, tx: &mut Tx) {
        if self.choose.is_some() { land.done(Take::Copy); return self.point_at(&files); }
        let (own, m) = (std::mem::take(&mut self.ui.over_own), tx.mods());
        if own {
            // It's this window that waits.
            let moves = land.moves();
            land.done(if moves { Take::Move } else { Take::Copy });
            // Let go where the drag began.
            if !m.ctrl && files.iter().all(|f| f.parent() == Some(&dir) || *f == dir) { return; }
            let kind = if m.alt { Kind::Link } else if !m.ctrl && same_disk(&files, &dir) { Kind::Move } else { Kind::Copy };
            return self.transfer(kind, files, dir);
        }
        // What was found out while they were held needn't be looked at again.
        let (guests, spots) = self.ui.guests_go();
        let g = guests.filter(|g| g.whole == whole && g.files == files).unwrap_or_else(|| Arc::new(Guests::new(files, whole)));
        let spot = spots.get(&dir).cloned().unwrap_or_default();
        let moves = land.moves();
        // A drive can take its time, or never answer.
        let id = self.job_for(if moves { MOVING.get() } else { COPYING.get() }, &g.files).0;
        self.spawn(move || {
            let here = *spot.get_or_init(|| ops::identity(&dir));
            let plan = g.land(&dir, here, moves, m).map(|(kind, files)| { let names = if kind == Kind::Link { vec![] } else { ops::conflicts(&files, &dir) }; (kind, files, names) });
            Some(Msg::Landed { id, plan, dir, land, all: whole.then_some(g.files.len()) })
        });
    }

    /// Asks first when names are taken.
    pub fn transfer(&mut self, kind: Kind, sources: Vec<PathBuf>, dir: PathBuf) {
        let names = if kind == Kind::Link { vec![] } else { ops::conflicts(&sources, &dir) };
        self.transfer_for(kind, sources, dir, names, None);
    }
    fn transfer_for(&mut self, kind: Kind, sources: Vec<PathBuf>, dir: PathBuf, names: Vec<String>, land: Option<Landing>) {
        if sources.is_empty() { return; }
        if names.is_empty() { self.start_for(kind, sources, dir, Conflict::KeepBoth, land); } else { self.dialog = Some(Dialog::Conflict { kind, sources, dir, names, land }); }
    }

    fn job_for(&mut self, label: &'static str, v: &[PathBuf]) -> (u64, Arc<Progress>) {
        let r = self.job(label);
        self.jobs.last_mut().unwrap().what = if let [p] = v { p.file_name().unwrap_or_default().to_string_lossy().into_owned() } else { count!(v.len(), "{} item", "{} items", "{} 项", v.len()) };
        self.jobs.last_mut().unwrap().on = v.to_vec();
        r
    }

    #[cfg(test)]
    pub fn start_for_test(&mut self, v: &[(&'static str, u64, u64)]) { for (l, done, total) in v { let p = self.job(l).1; p.done.store(*done, Relaxed); p.total.store(*total, Relaxed); } }
    fn job(&mut self, label: &'static str) -> (u64, Arc<Progress>) {
        self.next += 1;
        let progress = Arc::<Progress>::default();
        let mut left = LEFT.lock().unwrap();
        left.retain(|p| p.strong_count() > 0);
        left.push(Arc::downgrade(&progress));
        self.jobs.push(Job { began: Instant::now(), id: self.next, label, what: String::new(), progress: progress.clone(), since: self.stepped, on: vec![], stops: false, pace: (label == COPYING.get() || label == MOVING.get()).then(|| Pace::new(Instant::now())), land: None });
        (self.next, progress)
    }

    #[cfg(test)]
    pub fn start(&mut self, kind: Kind, sources: Vec<PathBuf>, dir: PathBuf, how: Conflict) { self.start_for(kind, sources, dir, how, None); }
    fn start_for(&mut self, kind: Kind, sources: Vec<PathBuf>, dir: PathBuf, how: Conflict, land: Option<Landing>) {
        let (id, p) = self.job_for(match kind { Kind::Copy => COPYING.get(), Kind::Move => MOVING.get(), Kind::Link => tr("Creating links", "正在创建链接") }, &sources);
        self.jobs.last_mut().unwrap().on.extend(sources.iter().filter_map(|p| p.file_name()).map(|n| dir.join(n)));
        self.jobs.last_mut().unwrap().land = land.map(|l| (l, sources.len()));
        self.spawn(move || Some(Msg::Done(id, kind, ops::transfer(kind, &sources, &dir, how, &p))));
    }

    /// Copies files beside themselves. All of it is one step to undo.
    pub fn duplicate(&mut self, mut v: Vec<PathBuf>) {
        if v.is_empty() { return; }
        let (id, p) = self.job_for(COPYING.get(), &v);
        self.spawn(move || {
            let mut all = Report::default();
            ops::plan(&v, &p);
            while let Some(d) = v.first().and_then(|p| p.parent()).map(PathBuf::from) {
                let one: Vec<PathBuf>;
                (one, v) = v.into_iter().partition(|p| p.parent() == Some(&d));
                let r = ops::transfer(Kind::Copy, &one, &d, Conflict::KeepBoth, &p);
                all.made.extend(r.made);
                all.errors.extend(r.errors);
                all.cancelled |= r.cancelled;
                if all.cancelled { break; }
            }
            Some(Msg::Done(id, Kind::Copy, all))
        });
    }

    /// What there is to put in the trash. What's in there already is asked about, since it would be gone.
    fn to_trash(&mut self) -> Option<Vec<PathBuf>> {
        if self.choose.is_some() || matches!(self.tab().loc, Loc::Net(_)) { return None; }
        let v = self.chosen_paths();
        if self.tab().loc == Loc::Trash && !v.is_empty() { self.dialog = Some(Dialog::Delete(v)); return None; }
        Some(v).filter(|v| !v.is_empty())
    }
    pub fn trash(&mut self) { if let Some(v) = self.to_trash() { self.trash_these(v); } }
    pub fn ask_trash(&mut self) { if let Some(v) = self.to_trash() { self.dialog = Some(Dialog::Trash(v)); } }
    fn trash_these(&mut self, v: Vec<PathBuf>) {
        let (id, p) = self.job_for(tr("Moving to Trash", "正在移到回收站"), &v);
        self.step_off(&v);
        self.spent(&v);
        self.forget(v.clone());
        self.spawn(move || { let (v, e) = ops::to_trash(&v, &p); Some(Msg::Trashed(id, v, e)) });
    }

    pub fn delete(&mut self, v: Vec<PathBuf>) {
        self.step_off(&v);
        self.spent(&v);
        self.forget(v.clone());
        let items = self.trash_items(&v);
        let in_trash = self.tab().loc == Loc::Trash;
        let (id, p) = self.job_for(tr("Deleting", "正在删除"), &v);
        self.spawn(move || Some(Msg::Refresh(id, if in_trash { ops::purge(items, &p) } else { ops::delete(&v, &p) })));
    }

    fn trash_items(&self, v: &[PathBuf]) -> Vec<TrashItem> { self.tab().trash.iter().filter(|i| ops::trash_file(i).is_some_and(|p| v.contains(&p))).cloned().collect() }

    pub fn trash_count(&self) -> usize { self.tab().trash.len() }

    pub fn restore(&mut self) {
        let items = self.trash_items(&self.chosen_paths());
        let (id, p) = self.job(tr("Restoring", "正在还原"));
        self.jobs.last_mut().unwrap().on = vec!["/".into()];
        self.spawn(move || Some(Msg::Refresh(id, ops::restore(items, &p))));
    }

    pub fn empty_trash(&mut self) {
        let (id, p) = self.job(tr("Emptying Trash", "正在清空回收站"));
        self.jobs.last_mut().unwrap().on = vec!["/".into()];
        self.spawn(move || Some(Msg::Refresh(id, ops::trash_list().map_or_else(|e| vec![e], |v| ops::purge(v, &p)))));
    }

    /// Remembers something to undo. What was undone before can't be redone after it.
    fn did(&mut self, u: Undo) { if self.undo.len() >= 100 { self.undo.remove(0); } self.undo.push(u); self.redo.clear(); }

    /// Drops marks on files that are getting other names or places, in every tab.
    fn forget(&mut self, v: Vec<PathBuf>) {
        let (v, columns) = (v.into_iter().collect::<HashSet<_>>(), self.columns());
        if v.is_empty() { return; }
        for (i, t) in self.tabs.iter_mut().enumerate() { if columns || i != self.cur { t.forget(&v); } }
    }
    /// Search results aren't read again, so they follow what was renamed or moved. In the order it was done.
    fn follow(&mut self, moves: &[(PathBuf, PathBuf)]) {
        let to = |p: &Path| moves.iter().fold(p.to_owned(), |p, (a, b)| match p.strip_prefix(a) { Ok(r) if r.as_os_str().is_empty() => b.clone(), Ok(r) => b.join(r), Err(_) => p });
        self.move_along(moves);
        for i in 0..self.tabs.len() {
            let t = &mut self.tabs[i];
            if moves.is_empty() || !t.searching() { continue; }
            for e in &mut t.entries { let p = to(&e.path); if p != e.path { e.name = p.file_name().unwrap_or_default().to_string_lossy().into_owned(); e.path = p; } }
            for p in [&mut t.cursor, &mut t.anchor].into_iter().flatten() { *p = to(p); }
            self.arrange(i);
        }
    }
    /// Tabs in a folder that has another name or place now go there too, and so does its order.
    fn move_along(&mut self, moves: &[(PathBuf, PathBuf)]) {
        let r = self.orders.follow(moves);
        kept(r);
        let to = |p: &Path| moves.iter().fold(p.to_owned(), |p, (a, b)| match p.strip_prefix(a) { Ok(r) if r.as_os_str().is_empty() => b.clone(), Ok(r) => b.join(r), Err(_) => p });
        for i in 0..self.tabs.len() {
            let t = &mut self.tabs[i];
            let Loc::Dir(d) = &t.loc else { continue };
            let new = to(d);
            if new == *d { continue; }
            t.loc = Loc::Dir(new);
            for l in t.back.iter_mut().chain(&mut t.forward) { if let Loc::Dir(d) = l { *d = to(d); } }
            for e in &mut t.entries { e.path = to(&e.path); }
            for p in [&mut t.cursor, &mut t.anchor].into_iter().flatten() { *p = to(p); }
            t.memory = std::mem::take(&mut t.memory).into_iter().map(|(l, (p, r))| (if let Loc::Dir(d) = l { Loc::Dir(to(&d)) } else { l }, (to(&p), r))).collect();
            self.arrange(i);
            if i == self.cur { self.show_path(); }
        }
    }
    /// Shows what files were just renamed to.
    fn renamed(&mut self, done: Vec<(PathBuf, PathBuf)>) {
        if done.is_empty() { return self.again(); }
        self.spent(&done.iter().map(|m| m.0.clone()).collect::<Vec<_>>());
        self.forget(done.iter().flat_map(|m| [m.0.clone(), m.1.clone()]).collect());
        self.follow(&done);
        let to = done.iter().map(|d| d.1.clone()).collect();
        self.did(Undo::Move(done));
        if self.tab().searching() { self.reveal_now(to); } else { self.reveal_own(to); self.load(false); }
    }
    /// Reads what's on screen again, be it a folder or what a search finds.
    fn again(&mut self) { if self.tab().searching() { self.search(); } else { self.load(false); } }

    /// Undoes the last thing, or with `back` false redoes what was undone.
    pub fn undo(&mut self, back: bool) {
        let Some(u) = (if back { &mut self.undo } else { &mut self.redo }).pop() else { return };
        self.forget(u.touched());
        let (id, p) = self.job(if back { tr("Undoing", "正在撤销") } else { tr("Redoing", "正在重做") });
        self.jobs.last_mut().unwrap().on = u.touched();
        self.spawn(move || {
            let mut errors = vec![];
            ops::plan(&u.moves().into_iter().filter(|(from, to)| from.parent() != to.parent()).map(|m| m.1).collect::<Vec<_>>(), &p);
            let other = u.back(&p, &mut errors);
            Some(Msg::Undone(id, errors, other, back))
        });
    }

    // Archives and tools

    /// Several with the same password are asked for once.
    pub fn extract(&mut self, v: Vec<PathBuf>, here: bool, password: Option<String>) {
        if v.is_empty() { return; }
        let (id, p) = self.job_for(tr("Extracting", "正在解压"), &v);
        p.total.store(v.iter().filter_map(|f| f.metadata().ok()).map(|m| m.len()).sum::<u64>().max(1), Relaxed);
        self.spawn(move || {
            let (mut made, mut errors, mut locked, mut wrong) = (vec![], vec![], vec![], false);
            for a in v {
                if p.cancel.load(Relaxed) { break; }
                let (m, e) = archive::extract(&a, here, password.as_deref(), &p);
                made.extend(m);
                match e {
                    Some(archive::Failed::Password(w)) => { wrong |= w; locked.push(a); }
                    Some(archive::Failed::Other(e)) => errors.push(about(a.file_name().unwrap_or_default().to_string_lossy(), e)),
                    None => {}
                }
            }
            Some(Msg::Unpacked { id, made, errors, locked, here, wrong })
        });
    }

    pub fn archive_dialog(&mut self) {
        let v = if self.columns() { columns::tops(self.chosen()) } else { self.chosen() };
        // They'd get the same place in the archive, and one would be lost.
        let mut names = HashSet::new();
        if let Some(e) = v.iter().find(|e| !names.insert(e.path.file_name())) { let n = e.name.clone(); return self.fail(tr("Couldn't compress", "无法压缩"), trf!("“{n}” is in more than one of the folders", "不同文件夹里有同名的“{n}”")); }
        let (Some(first), Some(dir)) = (v.first(), self.place_for()) else { return };
        self.place = Some(dir.clone());
        let name = if v.len() > 1 { Loc::Dir(dir).title() } else if first.is_dir { first.name.clone() } else { first.path.file_stem().unwrap_or_default().to_string_lossy().into_owned() };
        let mut e = TextEdit::new(&name);
        e.focused = true;
        e.set_selection(0, name.len());
        let can = archive::formats();
        let format = if can.contains(&self.prefs.format) { self.prefs.format } else { can.first().copied().unwrap_or(0) };
        self.dialog = Some(Dialog::Archive { paths: v.into_iter().map(|e| e.path).collect(), name: e, format, password: TextEdit::new("").secure() });
    }

    /// Runs something that makes a new file from each selected one.
    pub fn convert(&mut self, label: &'static str, f: impl FnOnce(&[PathBuf], &Progress) -> Report + Send + 'static) {
        let v = self.chosen_paths();
        if v.is_empty() { return; }
        let (id, p) = self.job_for(label, &v);
        self.spawn(move || Some(Msg::Done(id, Kind::Copy, f(&v, &p))));
    }

    pub fn tool(&mut self, t: Tool) {
        let v = self.chosen_paths();
        match t {
            Tool::Terminal => if let Some(d) = v.first().cloned().or_else(|| self.dir()) { self.launch(move |f| actions::open_terminal(&d, f)); },
            Tool::Code | Tool::Winc => {
                let v = if v.is_empty() { self.dir().into_iter().collect() } else { v };
                self.launch(move |f| f.spawn(if t == Tool::Code { let mut c = std::process::Command::new("code"); c.arg("--"); c } else { std::process::Command::new("winc") }.args(v), ""));
            }
            Tool::Png => self.convert(tr("Converting images", "正在转换图片"), actions::to_png),
            Tool::Info => if let Some(p) = v.into_iter().next() { self.spawn(move || Some(match actions::probe(&p) { Ok(i) => Msg::Info(p, i.lines), Err(e) => Msg::Error(tr("Couldn't read media information", "读取多媒体信息失败").into(), e) })); },
            Tool::Own => { let (id, _) = self.job_for(tr("Changing owner", "正在更改所有者"), &v); self.spawn(move || Some(Msg::Refresh(id, actions::take_ownership(&v)))); }
            Tool::CopyPath | Tool::Compress | Tool::Gif | Tool::Upscale => {}
        }
    }

    // Sidebar

    /// Every section with all it could show.
    pub fn sections(&self) -> [(&'static str, &'static str, Vec<Place>); 3] {
        let one = |label: &str, icon, target| Place { label: label.into(), icon, target, eject: None, drive: None };
        let mut devices = vec![one(tr("File system", "文件系统"), "drive-harddisk-system-symbolic", Target::Dir("/".into()))];
        let places = self.places.iter().filter(|p| self.choose.is_none() || p.target != Target::Trash).cloned().collect();
        devices.extend(self.devices.iter().chain(&self.phones).cloned());
        let mut net = vec![one(tr("Browse network", "浏览网络"), "network-workgroup-symbolic", Target::Remote("network:///".into()))];
        net.extend(self.shares.iter().cloned());
        [(tr("Places", "位置"), "folder-symbolic", places), (tr("Devices", "设备"), "drive-harddisk-symbolic", devices), (tr("Network", "网络"), "network-workgroup-symbolic", net)]
    }

    /// Those of the first section that aren't hidden.
    pub fn shown_places(&self) -> Vec<Place> { let [(_, _, v), ..] = self.sections(); v.into_iter().filter(|p| !self.prefs.hide.contains(&p.key())).collect() }
    /// Puts one of them before the one that's at `to` now, or at the end.
    pub fn move_place(&mut self, what: &places::Id, to: usize) {
        let ids = places::ids(&self.shown_places());
        let Some(from) = ids.iter().position(|i| i == what) else { return };
        if to == from || to == from + 1 { return; }
        // The hidden ones count too, so by number they'd be others.
        let all = places::ids(&self.places);
        let id = |i: usize| { let (k, n) = ids.get(i)?; all.iter().filter(|a| a.0 == *k).nth(*n) };
        let r = places::move_place(&self.special, &self.prefs.places, what, to.checked_sub(1).and_then(id), id(to));
        self.places = places::places(&self.special, &self.prefs.places);
        if let Err(e) = r { self.fail(tr("Couldn't move", "移动失败"), e.to_string()); }
    }

    pub fn show_place(&mut self, key: &str) {
        let hidden = self.prefs.hide.iter().any(|k| k == key);
        self.prefs.hide_place(key, !hidden);
    }

    /// Adds a folder to the sidebar. One that's only hidden there needs no bookmark.
    pub fn bookmark(&mut self, p: &Path) {
        let uri = places::uri(p);
        if self.prefs.hide.contains(&uri) {
            self.show_place(&uri);
            if self.places.iter().any(|p| p.key() == uri) { return; }
        }
        let r = places::add_bookmark(p).map_err(|e| e.to_string());
        // Its folder may be a new one, that nobody watches yet.
        self.places = places::places(&self.special, &self.prefs.places);
        self.check(tr("Couldn't save bookmarks", "书签保存失败"), r);
    }
    /// Takes a bookmark out of it. One of the user's folders would still be there without one, so it's hidden then.
    pub fn unbookmark(&mut self, uri: &str) {
        // First, or other windows would show it for a moment.
        let hides = !self.prefs.hide.iter().any(|k| k == uri) && places::has_folder(&self.special, &self.prefs.places, uri);
        if hides { self.prefs.hide_place(uri, true); }
        let r = places::remove_bookmark(uri).map_err(|e| e.to_string());
        if hides && r.is_err() { self.prefs.hide_place(uri, false); }
        self.places = places::places(&self.special, &self.prefs.places);
        self.check(tr("Couldn't save bookmarks", "书签保存失败"), r);
    }

    /// Reads everything again: the folder, previews that failed, drives and the user's actions.
    pub fn refresh(&mut self) {
        self.recount += 1;
        self.thumbs.borrow_mut().retain(|_, t| !matches!(t.1, Thumb::None));
        self.places = places::places(&self.special, &self.prefs.places);
        self.custom = custom::load();
        if self.tab().search.as_ref().is_some_and(|q| !q.text.trim().is_empty()) { self.search(); } else { self.load(false); }
        self.refresh_devices();
        self.note(tr("Refreshed", "已刷新"));
    }

    /// Says something in the status bar for a moment.
    pub fn note(&mut self, s: &'static str) { self.said = Some((s, Instant::now() + Duration::from_millis(1500))); }

    pub fn show_in_folder(&mut self, p: PathBuf) {
        let Some(d) = p.parent() else { return };
        self.go(Loc::Dir(d.into()));
        self.reveal_now(vec![p]);
    }

    pub fn select_dialog(&mut self) {
        if !self.allows(&crate::menu::Cmd::SelectBy) { return; }
        let mut e = TextEdit::new("*");
        e.focused = true;
        e.set_selection(0, 1);
        self.dialog = Some(Dialog::Select(e));
    }

    /// Bytes and items in the selected folders, once known. Asking starts counting.
    pub fn folder_size(&self) -> Option<(u64, u64)> {
        let (t, mut sum) = (self.tab(), self.sum.borrow_mut());
        // A busy folder is read again and again, which says nothing about the ones inside.
        let of = (self.shown().filter(|e| e.is_dir && t.selected.contains(&e.path)).map(|e| e.modified).collect(), self.recount);
        if sum.paths == t.selected && (sum.of == of || sum.size.is_none()) { return sum.size; }
        let old = if sum.paths == t.selected { sum.size } else { None };
        sum.stop.store(true, Relaxed);
        *sum = Sum { paths: t.selected.clone(), of, size: old, stop: Arc::default() };
        let (dirs, stop) = (self.shown().filter(|e| e.is_dir && t.selected.contains(&e.path)).map(|e| e.path.clone()).collect::<Vec<_>>(), sum.stop.clone());
        self.spawn(move || {
            // Someone moving through folders with the arrow keys doesn't stop at each.
            std::thread::sleep(Duration::from_millis(120));
            let s = dirs.iter().map(|p| ops::total_size(p, &stop)).fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1.saturating_sub(1)));
            (!stop.load(Relaxed)).then_some(Msg::Sum(s, stop))
        });
        old
    }

    pub fn rename_dialog(&mut self) {
        let v = self.chosen();
        if !self.tab().loc.real() { return; }
        let [e] = &v[..] else {
            if v.is_empty() { return; }
            let mut find = TextEdit::new("");
            find.focused = true;
            self.dialog = Some(Dialog::Batch { paths: v.into_iter().map(|e| e.path).collect(), find, with: TextEdit::new("") });
            return;
        };
        let mut edit = TextEdit::new(e.name.as_str());
        edit.focused = true;
        // The ending stays unselected, so typing keeps it.
        let end = if e.is_dir { e.name.len() } else { e.name.rfind('.').filter(|&i| i > 0).unwrap_or(e.name.len()) };
        edit.set_selection(0, end);
        self.dialog = Some(Dialog::Rename(e.path.clone(), edit));
    }

    fn batch(&mut self, paths: Vec<PathBuf>, new: Vec<String>) {
        let (mut done, mut errors) = (vec![], vec![]);
        // What's in a folder goes first, before that has another name too.
        let mut todo: Vec<(PathBuf, String)> = paths.into_iter().zip(new).filter(|(p, n)| p.file_name().is_none_or(|o| o.to_string_lossy() != *n)).collect();
        todo.sort_by_key(|(p, _)| std::cmp::Reverse(p.components().count()));
        // A name another file is about to give up works on a later pass.
        loop {
            let before = todo.len();
            errors.clear();
            todo.retain(|(p, n)| match ops::rename(p, n) { Ok(to) => { done.push((p.clone(), to)); false } Err(e) => { errors.push(about(p.file_name().unwrap_or_default().to_string_lossy(), e)); true } });
            if todo.is_empty() || todo.len() == before { break; }
        }
        self.end_job(0, errors);
        self.renamed(done);
    }

    pub fn new_dialog(&mut self, template: Option<PathBuf>, dir: bool) {
        self.place = self.dir();
        if self.place.is_none() { return; }
        let name = template.as_ref().and_then(|t| t.file_name()).map_or_else(|| if dir { tr("New folder", "新建文件夹") } else { tr("New file", "新文件") }.to_owned(), |n| n.to_string_lossy().into_owned());
        let mut e = TextEdit::new(&name);
        e.focused = true;
        e.set_selection(0, if dir { name.len() } else { name.rfind('.').filter(|&i| i > 0).unwrap_or(name.len()) });
        self.dialog = Some(if dir { Dialog::NewDir(e) } else { Dialog::NewFile(e, template) });
    }

    /// The dialog's main button.
    pub fn confirm(&mut self) {
        self.picked = None;
        let Some(d) = self.dialog.take() else { return };
        let made = match d {
            Dialog::Rename(p, e) => match ops::rename(&p, e.text.trim()) {
                Ok(to) => return self.renamed(if to == p { vec![] } else { vec![(p, to)] }),
                Err(x) => { self.fail(tr("Couldn't rename", "重命名失败"), x.to_string()); return; }
            },
            Dialog::NewFile(e, None) if self.columns() && e.text.trim().ends_with('/') => self.place.take().map(|d| ops::new_dir(&d, e.text.trim().trim_end_matches('/'))).unwrap_or_else(|| Err(std::io::ErrorKind::NotFound.into())).inspect(|p| self.did(Undo::Made(vec![p.clone()]))),
            Dialog::NewDir(e) => self.place.take().map(|d| ops::new_dir(&d, e.text.trim())).unwrap_or_else(|| Err(std::io::ErrorKind::NotFound.into())).inspect(|p| self.did(Undo::Made(vec![p.clone()]))),
            Dialog::NewFile(e, t) => self.place.take().map(|d| ops::new_file(&d, e.text.trim(), t.as_deref())).unwrap_or_else(|| Err(std::io::ErrorKind::NotFound.into())).inspect(|p| self.did(Undo::Made(vec![p.clone()]))),
            Dialog::Batch { paths, find, with } => { let new = batch_names(&paths, &find.text, &with.text); self.batch(paths, new); return; }
            Dialog::Quit => {
                for j in self.jobs.drain(..) { j.progress.cancel.store(true, SeqCst); }
                self.gone = true;
                return;
            }
            Dialog::Delete(v) => { self.delete(v); return; }
            Dialog::Trash(v) => { self.trash_these(v); return; }
            Dialog::Overwrite(p) => { if let Some(d) = p.parent().map(Path::to_owned) { self.settle(vec![p], &d); } return; }
            Dialog::Archive { paths, name, format, password } => {
                let Some(dir) = self.place.take() else { return };
                let n = name.text.trim().to_owned();
                if let Err(e) = ops::valid_name(&n) { self.fail(tr("Couldn't compress", "压缩失败"), e.to_string()); return; }
                if self.prefs.format != format { self.prefs.format = format; self.prefs.save(); }
                let (id, p) = self.job_for(tr("Compressing", "正在压缩"), &paths);
                self.spawn(move || Some(Msg::Packed(id, archive::create(&paths, &dir, &n, format, if archive::FORMATS[format].2 { &password.text } else { "" }, &p))));
                return;
            }
            Dialog::Unlock { paths, here, password, .. } => { self.extract(paths, here, Some(password.text.clone())); return; }
            Dialog::Select(e) => { if self.unread() { return; } let v = self.shown().filter(|f| custom::matches(&e.text, &f.name)).map(|f| f.path.clone()).collect(); self.tab_mut().selected = v; return; }
            Dialog::NameBookmark(u, e) => { let r = places::rename_bookmark(&u, &e.text).map_err(|e| e.to_string()); self.check(tr("Couldn't save bookmarks", "书签保存失败"), r); return; }
            Dialog::EditAction { at, mut action, fields, .. } => {
                let [name, command, patterns, range, submenu] = std::array::from_fn(|i| fields[i].text.trim().to_owned());
                if name.is_empty() || command.is_empty() { self.dialog = Some(Dialog::EditAction { at, action, fields, error: tr("Name and command can't be empty", "名称和命令不能为空") }); return; }
                (action.name, action.command, action.patterns, action.range, action.submenu) = (name, command, patterns, range, submenu);
                match at.and_then(|i| self.custom.get_mut(i)) { Some(a) => *a = action, None => self.custom.push(action) }
                self.dialog = Some(Dialog::Actions);
                self.save_actions();
                return;
            }
            Dialog::Login { uri, user, password, to, .. } => { self.connect(uri, Some((user.text.trim().to_owned(), password.text.clone())), to); return; }
            Dialog::EmptyTrash => { self.empty_trash(); return; }
            Dialog::Conflict { kind, sources, dir, land, .. } => { self.start_for(kind, sources, dir, Conflict::KeepBoth, land); return; }
            Dialog::Properties { stop, .. } => { stop.store(true, Relaxed); return; }
            _ => return,
        };
        match made {
            Ok(p) => { self.reveal_own(vec![p]); self.again(); }
            Err(e) => self.fail(tr("Couldn't create", "创建失败"), e.to_string()),
        }
    }

    pub fn cancel(&mut self) {
        self.picked = None;
        match self.dialog.take() { Some(Dialog::Properties { stop, .. }) => stop.store(true, Relaxed), Some(Dialog::EditAction { .. }) => self.dialog = Some(Dialog::Actions), _ => {} }
    }

    /// The button the keys are on, among those `answers` gives.
    pub fn picked(&self) -> Option<usize> {
        let d = self.dialog.as_ref()?;
        let v = answers(d);
        // Where Enter shouldn't choose for the user, it starts on the way out.
        let first = || v.iter().position(|a| matches!(a, Act::Ok)).filter(|_| !matches!(d, Dialog::Overwrite(_) | Dialog::Quit)).or_else(|| v.iter().position(|a| matches!(a, Act::Cancel)));
        self.picked.filter(|p| p.0 == std::mem::discriminant(d) && p.1 < v.len()).map(|p| p.1).or_else(first)
    }
    /// A key in a dialog that no field takes. One that's `held` down moves on, but presses nothing.
    pub fn dialog_key(&mut self, key: &Key, m: Mods, held: bool) -> bool {
        let Some(d) = &self.dialog else { return false };
        let (v, kind, plain) = (answers(d), std::mem::discriminant(d), matches!(d, Dialog::Delete(_) | Dialog::Trash(_) | Dialog::EmptyTrash | Dialog::Overwrite(_) | Dialog::Quit));
        let (Some(at), n) = (self.picked(), v.len()) else {
            match key { Key::Escape => self.cancel(), Key::Enter if !held && !matches!(d, Dialog::OpenWith { .. }) => self.confirm(), _ => return false }
            return true;
        };
        let letter = match key { Key::Text(t) if !m.alt && !m.logo => t.as_str(), _ => "" };
        let to = match key {
            Key::Tab => (at + if m.shift { n - 1 } else { 1 }) % n,
            Key::Left => at.saturating_sub(1),
            Key::Right => (at + 1).min(n - 1),
            _ if letter == "h" => at.saturating_sub(1),
            _ if letter == "l" => (at + 1).min(n - 1),
            Key::Escape => { self.cancel(); return true; }
            Key::Enter if !held => { self.answer(v[at].clone()); return true; }
            _ if letter == "y" && plain && !held => { self.confirm(); return true; }
            _ if letter == "n" && plain && !held => { self.cancel(); return true; }
            _ => return false,
        };
        self.picked = Some((kind, to));
        true
    }
    /// Presses one of a dialog's buttons.
    pub fn answer(&mut self, a: Act) {
        match a {
            Act::Ok => self.confirm(), Act::Cancel => self.cancel(),
            Act::Pick(how) => { self.picked = None; if let Some(Dialog::Conflict { kind, sources, dir, land, .. }) = self.dialog.take() { self.start_for(kind, sources, dir, how, land); } }
            Act::Action(i) => self.edit_action(i),
            Act::OpenUrl(url) => self.launch(move |f| f.spawn(std::process::Command::new("xdg-open").arg(url), "")),
            _ => {}
        }
    }

    pub fn properties(&mut self, entries: Vec<Entry>) { let trash = self.tab().loc == Loc::Trash; self.show_properties(entries, trash); }
    /// Of a place in the sidebar, whatever is on screen.
    pub fn check_update(&mut self) { self.spawn(|| Some(Msg::Updated(crate::update::apply()))); }

    pub fn place_properties(&mut self, p: PathBuf) { self.spawn(move || Some(Entry::read(p).map_or_else(|e| Msg::Error(tr("Couldn't read properties", "读取属性失败").into(), e.to_string()), Msg::Properties))); }
    fn show_properties(&mut self, entries: Vec<Entry>, trash: bool) {
        let stop = Arc::<AtomicBool>::default();
        let (paths, st): (Vec<PathBuf>, _) = (entries.iter().map(|e| e.path.clone()).collect(), stop.clone());
        self.spawn(move || {
            let sum = paths.iter().map(|p| ops::total_size(p, &st)).fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
            Some(Msg::Size(sum, st))
        });
        // A drive that's gone answers late or never, so nothing here is asked for while drawing.
        if let [e] = &entries[..] {
            let (p, link, st) = (e.path.clone(), e.is_link, stop.clone());
            self.spawn(move || Some(Msg::Of((actions::owner(&p), if link { std::fs::read_link(&p).map_or(String::new(), |t| t.display().to_string()) } else { String::new() }), st)));
        }
        let folder = match &entries[..] { [e] if e.is_dir && !trash => Some(e.path.clone()), _ => None };
        let free = folder.is_some().then_some(None);
        if let Some(p) = folder { let st = stop.clone(); self.spawn(move || Some(Msg::Free(qingqi::free_space(&p), st))); }
        self.dialog = Some(Dialog::Properties { entries, size: None, free, of: Default::default(), trash, stop });
    }

    pub fn set_mode(&mut self, change: impl FnOnce(u32) -> u32) {
        let Some(Dialog::Properties { entries, .. }) = &mut self.dialog else { return };
        let [e] = &mut entries[..] else { return };
        let mode = change(e.mode);
        match actions::set_mode(&e.path, mode) { Ok(()) => e.mode = mode, Err(x) => self.fail(tr("Couldn't change permissions", "更改权限失败"), x.to_string()) }
    }

    pub fn save_actions(&mut self) { if let Err(e) = custom::save(&self.custom) { self.fail(tr("Couldn't save custom actions", "自定义动作保存失败"), e.to_string()); } }
    pub fn edit_action(&mut self, at: Option<usize>) {
        let a = at.and_then(|i| self.custom.get(i).cloned()).unwrap_or_else(|| custom::Action { patterns: "*".into(), types: [true; 6], ..Default::default() });
        let mut fields = [&a.name, &a.command, &a.patterns, &a.range, &a.submenu].map(|s| TextEdit::new(&s));
        fields[0].focused = true;
        self.dialog = Some(Dialog::EditAction { at, action: a, fields, error: "" });
    }

    // View settings

    pub fn zoom(&mut self, by: isize) { self.prefs.zoom = self.prefs.zoom.saturating_add_signed(by).min(ZOOM.len() - 1); self.prefs.save(); self.turn(); }
    pub fn set_prefs(&mut self, f: impl FnOnce(&mut Prefs)) { f(&mut self.prefs); self.prefs.save(); self.arrange_all(); }
    /// The files are about to be shown in another size.
    pub fn turn(&mut self) {
        let now = Instant::now();
        self.sized.set(Some((now, self.sized.get().is_some_and(|s| now - s.0 < Duration::from_millis(250)))));
        self.turned = true;
    }
    /// When the size may be asked for, if one follows another right now and only the last will be needed.
    pub fn turning(&self) -> Option<Instant> { self.sized.get().filter(|s| s.1).map(|s| s.0 + Duration::from_millis(120)).filter(|t| *t > Instant::now()) }
    /// Shows or hides the preview beside the files, where there can be one.
    pub fn toggle_preview(&mut self) {
        if self.prefs.view == View::Columns { return; }
        if !self.ui.roomy { return self.note(tr("The window is too narrow", "窗口太窄")); }
        self.prefs.preview = !self.prefs.preview;
        self.prefs.save();
        // The files move over, and the one being looked at should stay in sight.
        let t = self.tab();
        self.want_row = t.cursor.as_ref().filter(|c| t.selected.contains(*c)).and_then(|c| self.shown().position(|e| e.path == *c));
    }
    pub fn sort_by(&mut self, by: SortBy) { let (now, down) = self.order(); self.set_order((by, now == by && !down)); }
    /// The folder on screen, if it's one that can have an order of its own. What a search finds is from many.
    pub fn ordered_dir(&self) -> Option<PathBuf> { self.dir().filter(|_| !self.tab().searching()) }
    /// The order of what's in a folder: its own, or else the general one.
    pub fn order_in(&self, d: &Path) -> Order { self.orders.of(d).unwrap_or((self.prefs.sort, self.prefs.desc)) }
    fn order_of(&self, t: &Tab) -> Order { match &t.loc { Loc::Dir(d) if !t.searching() => self.order_in(d), _ => (self.prefs.sort, self.prefs.desc) } }
    /// That of what's on screen.
    pub fn order(&self) -> Order { self.order_of(self.tab()) }
    /// For this folder alone if it has one, and else for all that don't.
    pub fn set_order(&mut self, o: Order) {
        match self.ordered_dir().filter(|d| self.orders.of(d).is_some()) { Some(d) => self.keep_order(&d, Some(o)), None => self.set_prefs(|p| (p.sort, p.desc) = o) }
    }
    pub fn keep_order(&mut self, d: &Path, o: Option<Order>) {
        let r = self.orders.set(d, o);
        kept(r);
        self.arrange_all();
    }

    // Pictures

    /// A picture once it's decoded. Asking starts that.
    fn pic(&self, file: PathBuf, px: u32, mask: bool, icon: bool) -> Option<Rc<Pixels>> {
        let key = (file, px, mask);
        if let Some(p) = self.pics.borrow().get(&key) { p.used.set(self.frame); return p.pixels.borrow().clone(); }
        self.ask_pic(key, !icon as usize);
        None
    }
    fn ask_pic(&self, key: (PathBuf, u32, bool), who: usize) -> u32 {
        let id = self.ui.next_id();
        self.decoders[who].ask(Want { id, file: key.0.clone(), px: key.1, high: key.1, mask: key.2, stop: None });
        self.asked.borrow_mut().insert(id, key.clone());
        self.pics.borrow_mut().insert(key, Rc::new(Pic { pixels: RefCell::default(), used: Cell::new(self.frame), icon: who == 0, full: Cell::default() }));
        id
    }
    /// Forgets pictures that aren't on screen, once they take this much.
    pub fn trim_pictures(&self, most: usize) {
        self.rough.borrow_mut().retain(|_, p| p.1 == self.frame);
        let mut v = self.pics.borrow_mut();
        if v.values().filter_map(|p| p.pixels.borrow().as_ref().map(|p| p.data.len())).sum::<usize>() > most {
            v.retain(|_, p| p.used.get() == self.frame || p.pixels.borrow().is_none());
            v.shrink_to_fit();
            self.quick.borrow_mut().clear();
            // Where the largest is gone, a smaller one may still be there.
            let mut best = HashMap::new();
            for (k, p) in v.iter().filter(|(_, p)| !p.icon && p.pixels.borrow().is_some()) { let b = best.entry(&k.0).or_insert((k.1, p)); if b.0 < k.1 { *b = (k.1, p); } }
            *self.best.borrow_mut() = best.into_iter().map(|(f, b)| (f.clone(), Rc::downgrade(b.1))).collect();
        }
    }
    /// Waits a moment for icons on their way. True if anything came, which may be something else.
    pub fn await_icons(&mut self, most: Duration) -> bool {
        let (until, mut came) = (Instant::now() + most, false);
        while self.asked.borrow().values().any(|k| self.pics.borrow().get(k).is_some_and(|p| p.icon)) && let Ok(m) = self.rx.recv_timeout(until.saturating_duration_since(Instant::now())) { self.handle(m); came = true; }
        came
    }

    /// A themed icon; the first name that exists wins. Symbolic ones come as a shape to colour.
    pub fn icon(&self, names: &[&str], size: f32) -> Option<Rc<Pixels>> {
        let px = (size * self.scale.get()).round() as u32;
        // Drawn here, since themes don't have them.
        if ["format-text-code-symbolic", "winc-symbolic", "copy-path-symbolic", "github-symbolic", "columns-symbolic"].contains(&names[0]) { return self.pic(format!("own:{}", names[0]).into(), px, true, true); }
        let f = self.icons.find(names, size, px)?;
        let mask = f.file_stem().is_some_and(|n| n.to_string_lossy().ends_with("-symbolic"));
        self.pic(f, px, mask, true)
    }

    pub fn file_icon(&self, e: &Entry, size: f32) -> Option<Rc<Pixels>> {
        if e.is_dir {
            let own = self.special.iter().find(|d| d.0 == e.path).map(|d| d.1);
            return self.icon(&own.into_iter().chain(["folder", "inode-directory"]).collect::<Vec<_>>(), size);
        }
        let key = (e.mime, e.mode & 0o111 != 0, (size * self.scale.get()).round() as u32);
        if let Some(p) = self.quick.borrow().get(&key) { p.used.set(self.frame); return p.pixels.borrow().clone(); }
        let names = bowu_core::mime::icons(key.0, key.1);
        let f = names.iter().find_map(|n| self.icons.find(&[n], size, key.2))?;
        let p = self.pic(f.clone(), key.2, false, true);
        if p.is_some() && let Some(q) = self.pics.borrow().get(&(f, key.2, false)) { self.quick.borrow_mut().insert(key, q.clone()); }
        p
    }

    /// The largest picture there is of a file so far. Something larger than what's in the folder is made once nothing else is.
    pub fn best_thumb(&self, e: &Entry) -> Option<Rc<Pixels>> {
        const LARGE: f32 = 256.0;
        if let Some(p) = self.thumb_now(e, LARGE / self.scale.get(), Turn::Later, false) { return Some(p); }
        let known = self.thumbs.borrow();
        let Some((_, Thumb::File(f))) = known.get(&e.path) else { return None };
        self.pics.borrow().iter().filter(|(k, _)| k.0 == *f).filter_map(|(_, p)| { let q = p.pixels.borrow().clone()?; p.used.set(self.frame); Some(q) }).max_by_key(|p| p.w.max(p.h))
    }
    /// Waits a moment for what's just been asked for.
    pub fn await_over(&mut self, most: Duration, done: impl Fn(&App) -> bool) {
        let until = Instant::now() + most;
        while !done(self) && let Ok(m) = self.rx.recv_timeout(until.saturating_duration_since(Instant::now())) { self.handle(m); }
    }

    /// Whether a file was written just now. A new preview for each write of a long download would keep
    /// the machine busy, so the old one stays until it's been left alone for a moment.
    pub fn busy(&self, e: &Entry) -> bool {
        const QUIET: Duration = Duration::from_secs(2);
        let Some(left) = e.modified.and_then(|m| m.elapsed().ok()).and_then(|t| QUIET.checked_sub(t)) else { return false };
        let at = Instant::now() + left;
        self.settle.set(Some(self.settle.get().map_or(at, |o| o.min(at))));
        true
    }

    /// A preview once there is one. Asking starts making it.
    pub fn thumb(&self, e: &Entry, size: f32, ask: Turn) -> Option<Rc<Pixels>> { self.thumb_now(e, size, ask, true) }
    /// `rough` is whether one of another size does until the right one is there.
    fn thumb_now(&self, e: &Entry, size: f32, ask: Turn, rough: bool) -> Option<Rc<Pixels>> {
        // Every byte of a remote file comes over the wire.
        let limit = if !e.far { 4 << 30 } else if e.mime.starts_with("image/") { 20 << 20 } else { 0 };
        if e.is_dir || e.size == 0 || e.size > limit || matches!(self.tab().loc, Loc::Net(_)) { return None; }
        if !e.mime.starts_with("image/") && !*self.previewed.borrow_mut().entry(e.mime).or_insert_with(|| cover::supported(e.mime)) { return None; }
        match self.thumbs.borrow().get(&e.path) {
            Some((m, t)) if *m == e.modified || self.busy(e) => {
                let (Thumb::File(f), px) = (t, (size * self.scale.get()).round() as u32) else { return None };
                let key = (f.clone(), px, false);
                let there = self.pics.borrow().get(&key).map(|p| { p.used.set(self.frame); p.pixels.borrow().clone() });
                if let Some(p) = there { return p.or_else(|| rough.then(|| self.roughly(&key)).flatten()); }
                let rough = rough.then(|| self.roughly(&key)).flatten();
                if rough.is_some() && let Some(t) = self.turning() { self.settle.set(Some(self.settle.get().map_or(t, |o| o.min(t)))); return rough; }
                if ask == Turn::Now {
                    if rough.is_some() { self.finer.borrow_mut().push(key); } else { let id = self.ask_pic(key, 1); self.bare.borrow_mut().insert(id); }
                    return rough;
                }
                if ask == Turn::Later && self.rests() && (key.0 != e.path && !e.is_link || !e.far && !self.far(&e.path)) { self.wishes.borrow_mut().1.push((key.0, px)); }
                return rough;
            }
            _ => {}
        }
        let job = (e.path.clone(), e.modified, e.mime);
        if ask != Turn::Now { if ask == Turn::Later && self.rests() && !e.far && !self.far(&e.path) { self.wishes.borrow_mut().0.push(job); } return None; }
        let mut work = self.thumb_queue.lock().unwrap();
        if work.doing.contains(&e.path) { return None; }
        self.thumbs.borrow_mut().insert(e.path.clone(), (e.modified, Thumb::Wait));
        work.here.push(job);
        // Two at a time leave the rest of the machine alone.
        if work.busy < 2 { work.busy += 1; self.make_thumbs(false); }
        None
    }

    /// A preview made from one of another size.
    fn roughly(&self, key: &(PathBuf, u32, bool)) -> Option<Rc<Pixels>> {
        let best = self.best.borrow();
        let from = best.get(&key.0)?.upgrade()?;
        from.used.set(self.frame);
        if let Some((p, used)) = self.rough.borrow_mut().get_mut(key) { *used = self.frame; return Some(p.clone()); }
        let p = Rc::new(resized(from.pixels.borrow().as_ref()?, self.ui.next_id(), from.full.get(), key.1)?);
        self.rough.borrow_mut().insert(key.clone(), (p.clone(), self.frame));
        Some(p)
    }
    /// Asks for what's to replace the rough ones, once the frame has asked for everything else.
    pub fn ask_finer(&self) {
        for k in self.finer.take() { if !self.pics.borrow().contains_key(&k) { self.ask_pic(k, 1); } }
    }
    /// Waits a moment for previews on their way, and longer for those that would show as an icon although they've been made.
    pub fn await_thumbs(&mut self) {
        let start = Instant::now();
        let bare = self.bare.take();
        self.ask_finer();
        loop {
            let (all, some) = { let (asked, pics) = (self.asked.borrow(), self.pics.borrow()); (asked.values().any(|k| pics.get(k).is_some_and(|p| !p.icon)), asked.keys().any(|k| bare.contains(k))) };
            if !all { return; }
            let end = start + Duration::from_millis(if some { 250 } else { 40 });
            let Ok(m) = self.rx.recv_timeout(end.saturating_duration_since(Instant::now())) else { return };
            self.handle(m);
        }
    }

    /// A thread that makes previews until there's nothing left to do.
    fn make_thumbs(&self, helper: bool) {
        let (q, send) = (self.thumb_queue.clone(), self.sender());
        std::thread::spawn(move || loop {
            // The newest request is what's on screen now.
            let next = { let mut w = q.lock().unwrap(); let n = w.next(helper); if n.is_none() { if helper { w.helper = false; } else { w.busy -= 1; } } n };
            let Some((path, modified, mime)) = next else { return };
            let t = make_thumb(&path, modified, mime);
            send(Msg::Thumb(path, modified, t));
        });
    }

    /// Whether the cursor has been where it is for a moment. If not, there's another look once it has.
    fn rests(&self) -> bool {
        // A held key takes longer to repeat than the cursor takes to rest.
        if self.held { self.put_off.set(true); return false; }
        let Some(at) = self.preview.rests_at().filter(|t| *t > Instant::now()) else { return true };
        self.settle.set(Some(self.settle.get().map_or(at, |o| o.min(at))));
        false
    }
    /// Whether reading this file is slow and costs others something. That's too much for a folder only passed by.
    fn far(&self, p: &Path) -> bool {
        let Some(d) = p.parent() else { return false };
        if let Some(&f) = self.far.borrow().get(d) { return f; }
        let (f, mut m) = (remote::is_far(d), self.far.borrow_mut());
        if m.len() > 99 { m.clear(); }
        m.insert(d.into(), f);
        f
    }
    /// Before a frame is made.
    pub fn no_wishes(&mut self) { *self.wishes.get_mut() = Default::default(); }
    /// Has what this frame could use beside the files made. That takes the place of what an earlier one wanted.
    pub fn grant_wishes(&mut self) {
        let (mut jobs, pics) = std::mem::take(self.wishes.get_mut());
        *self.later.get_mut() = pics;
        self.decode_later();
        let mut w = self.thumb_queue.lock().unwrap();
        jobs.retain(|j| !w.doing.contains(&j.0));
        w.beside = jobs;
        if !w.beside.is_empty() && !std::mem::replace(&mut w.helper, true) { self.make_thumbs(true); }
    }
    /// Decodes the next one, if the folder on screen has all of its own. One at a time, so the rest can still be dropped.
    fn decode_later(&self) {
        let mut later = self.later.borrow_mut();
        if later.is_empty() || self.asked.borrow().values().any(|k| self.pics.borrow().get(k).is_some_and(|p| !p.icon)) { return; }
        while !later.is_empty() {
            let (f, px) = later.remove(0);
            if self.pics.borrow().contains_key(&(f.clone(), px, false)) { continue; }
            self.ask_pic((f, px, false), 2);
            return;
        }
    }

    // Messages

    /// What the window is called: the place its tab shows. One to choose in has what the program asking calls it.
    pub fn title(&self) -> Option<String> { self.choose.is_none().then(|| self.tab().loc.title()) }

    pub fn poll(&mut self, tx: &mut Tx) -> bool {
        let (mut any, listed) = (!self.jobs.is_empty(), self.listed);
        while let Ok(m) = self.rx.try_recv() { self.handle(m); any = true; }
        if self.dialog.is_none() && let Some(m) = self.unsaid.pop_front() { self.handle(m); any = true; }
        if let Some(t) = self.title() { tx.set_title(&t); }
        // What was in the way of closing is done.
        if self.gone || matches!(self.dialog, Some(Dialog::Quit)) && self.at_work().next().is_none() { self.save_tabs(); tx.close(); return false; }
        let (cur, now) = (self.cur, Instant::now());
        if let Some(t) = self.list_jobs(now) { tx.wake_after(t); }
        any |= self.listed != listed;
        for j in &mut self.jobs { if let Some(p) = &mut j.pace { p.see(now, j.progress.done.load(Relaxed), j.progress.total.load(Relaxed)); } }
        if let Some(t) = self.settle.get() { if t > now { tx.wake_after(t - now); } else { self.settle.set(None); any = true; } }
        for t in [self.preview.next(), self.over.next(), self.above.next()].into_iter().flatten() { if t > now { tx.wake_after(t - now); } else { any = true; } }
        self.hide_quick(tx.is_hidden());
        match self.previews.until() {
            Some(t) if t > now => tx.wake_after(t - now),
            Some(_) => {
                self.previews.rest(self.large.is_some());
                qingqi::memory::release();
                // SAFETY: only returns unused memory.
                unsafe { libc::malloc_trim(0); }
            }
            None => {}
        }
        let [a, b, c] = &mut self.ui.side;
        for b in [&mut self.ui.bar, a, b, c] { if b.due(now) { any = true; } else if let Some(t) = b.next() { tx.wake_after(t - now); } }
        if let Some((_, until)) = self.said { if until > now { tx.wake_after(until - now); } else { self.said = None; any = true; } }
        for i in 0..self.tabs.len() {
            // Others are read when they're shown.
            if i != cur || tx.is_hidden() || !self.tabs[i].stale || self.tabs[i].loading { continue; }
            if let Some(wait) = self.tabs[i].rest.and_then(|r| r.checked_duration_since(now)).filter(|w| !w.is_zero()) { tx.wake_after(wait); continue; }
            self.tabs[i].stale = false;
            if self.tabs[i].search.is_none() { self.cur = i; self.load(false); any = true; }
        }
        self.cur = cur;
        if !self.jobs.is_empty() { tx.wake_after(Duration::from_millis(250)); }
        any
    }

    pub fn reload_all(&mut self) {
        self.recount += 1;
        for t in &mut self.tabs { if t.search.is_none() && t.serial != 0 { t.stale = true; } }
        if self.tab().stale { self.load(false); }
        // Nothing tells of changes far away.
        self.above.stale |= self.above.dir().is_some_and(remote::is_remote);
        self.preview.stale |= self.preview.wanted().is_some_and(|e| e.is_dir && e.far);
    }

    fn end_job(&mut self, id: u64, errors: Vec<String>) {
        self.jobs.retain(|j| j.id != id);
        if !errors.is_empty() {
            self.fail(tr("Some files failed", "部分文件处理失败"), brief(errors));
        }
    }

    fn handle(&mut self, m: Msg) {
        match m {
            Msg::List(id, serial, r, away) => {
                let Some(i) = self.tabs.iter().position(|t| t.id == id && t.serial == serial) else { return };
                let columns = self.columns();
                let t = &mut self.tabs[i];
                let old = if columns { t.order() } else { vec![] };
                (t.loading, t.partial) = (false, false);
                t.away.retain_mut(|e| match away.get(&e.path) { Some(None) => false, Some(Some(n)) => { *e = n.clone(); true } None => true });
                let links: HashMap<PathBuf, (Option<std::time::SystemTime>, u64)> = t.entries.iter().filter(|e| e.is_link).map(|e| (e.path.clone(), (e.modified, e.size))).collect();
                match r { Ok((e, items)) => (t.entries, t.trash, t.error) = (e, items, None), Err(e) => (t.entries, t.trash, t.error) = (vec![], vec![], Some(e)) }
                // One that leads to another file as old as the last, like those from one package.
                for e in t.entries.iter().filter(|e| links.get(&e.path).is_some_and(|l| l.0 == e.modified && l.1 != e.size)) { self.thumbs.borrow_mut().remove(&e.path); }
                self.arrange_from(i, old);
                self.apply_reveal(i);
                // A folder that keeps changing gets read a tenth of the time at most.
                let t = &mut self.tabs[i];
                t.rest = t.asked.map(|a| Instant::now() + a.elapsed() * 9);
            }
            Msg::Changed(wd) => {
                if self.own_watch == Some(wd) {
                    self.places = places::places(&self.special, &self.prefs.places);
                    // Another window may have changed them.
                    self.prefs.reload_hide();
                    if self.orders.reload() { self.arrange_all(); }
                }
                if self.theme_watch.contains(&Some(wd)) {
                    self.special = places::special_dirs();
                    self.places = places::places(&self.special, &self.prefs.places);
                    self.reload_theme();
                    // Every program's settings are in there, and asking for ours takes a process.
                    let c = self.checking.clone();
                    if !c.swap(true, Relaxed) { self.spawn(move || { std::thread::sleep(Duration::from_millis(250)); c.store(false, Relaxed); theme::refresh_interface().then_some(Msg::Interface) }); }
                }
                for v in [&mut self.preview, &mut self.over] { v.stale |= v.watch == Some(wd); }
                if self.above.watch == Some(wd) { self.above.stale = true; }
                // `poll` reads it, now or once that makes sense.
                for i in 0..self.tabs.len() {
                    if self.tabs[i].watch != Some(wd) || self.tabs[i].search.is_some() { continue; }
                    self.tabs[i].stale = true;
                }
            }
            Msg::Watched { path, wd, by } => {
                let wants = |v: &Preview| v.wanted().is_some_and(|e| e.path == path);
                let (here, slot) = match by { Watcher::Above => (self.above.dir() == Some(&path), &mut self.above.watch), Watcher::Side => (wants(&self.preview), &mut self.preview.watch), Watcher::Over => (wants(&self.over), &mut self.over.watch) };
                // Nobody looks at it any more, or it takes the place of the last one.
                let old = if here { std::mem::replace(slot, wd) } else { wd };
                self.unwatch(old);
            }
            Msg::Above(serial, v) => self.above_read(serial, v),
            Msg::Counts(v) => self.counted(v),
            Msg::Interface => self.reload_theme(),
            Msg::Devices(d) => self.devices = d,
            Msg::Mounts(p, s) => (self.phones, self.shares) = (p, s),
            Msg::Undone(id, errors, other, back) => {
                self.forget(other.touched());
                self.follow(&other.moves());
                self.reveal(other.places(), self.since(id));
                if !other.is_empty() { (if back { &mut self.redo } else { &mut self.undo }).push(other); }
                self.end_job(id, errors);
                self.reload_all();
            }
            Msg::Unpacked { id, made, errors, locked, here, wrong } => {
                let since = self.since(id);
                self.end_job(id, errors);
                if !locked.is_empty() && self.dialog.is_none() {
                    let mut password = TextEdit::new("").secure();
                    password.focused = true;
                    self.dialog = Some(Dialog::Unlock { paths: locked, here, password, wrong });
                }
                self.made(made, since);
            }
            Msg::Packed(id, r) => match r {
                Ok(p) => { let since = self.since(id); self.end_job(id, vec![]); self.made(p.into_iter().collect(), since); }
                Err(e) => { self.end_job(id, vec![]); self.fail(tr("Couldn't compress", "压缩失败"), e); }
            },
            Msg::Info(p, v) => self.dialog = Some(Dialog::Info(p.file_name().unwrap_or_default().to_string_lossy().into_owned(), v)),
            Msg::Sum(v, st) => { let mut s = self.sum.borrow_mut(); if Arc::ptr_eq(&s.stop, &st) { s.size = Some(v); } }
            Msg::Plugged => self.refresh_devices(),
            Msg::Opened(id, uri, r, to) => {
                self.jobs.retain(|j| j.id != id);
                // Several may have failed or want a password, and each gets its say.
                if r.is_err() && self.dialog.is_some() { self.unsaid.push_back(Msg::Opened(id, uri, r, to)); return; }
                match r {
                    Ok(l) => { self.open_at(l, to); self.refresh_devices(); }
                    Err(Failed::Other(e)) => self.fail(tr("Couldn't connect", "连接失败"), format!("{uri}\n{e}")),
                    Err(Failed::Password(wrong)) => {
                        let mut user = TextEdit::new(&remote::address(&uri).user.unwrap_or_else(|| std::env::var("USER").unwrap_or_default()));
                        let n = user.text.len();
                        user.set_selection(0, n);
                        user.focused = true;
                        self.dialog = Some(Dialog::Login { uri, user, password: TextEdit::new("").secure(), wrong, to });
                    }
                }
            }
            Msg::Apps(a) => self.apps = Arc::new(a),
            Msg::Mounted(p, to) => { self.open_at(Loc::Dir(p), to); self.refresh_devices(); }
            Msg::Left { id, device, fail, r, say } => {
                self.end_job(id, vec![]);
                self.leaving.retain(|l| l.0 != device);
                self.refresh_devices();
                match r {
                    // It may have taken minutes, and whoever waited looks away.
                    Ok(true) => if let Some(s) = say { self.said = Some((s, Instant::now() + Duration::from_secs(6))); },
                    Ok(false) => {}
                    Err(e) if self.dialog.is_some() => self.unsaid.push_back(Msg::Error(fail.into(), e)),
                    Err(e) => self.fail(fail, e),
                }
            }
            Msg::Properties(e) => if self.dialog.is_none() { self.show_properties(vec![e], false); },
            // Files waiting for a program stay.
            m @ Msg::Error(..) if matches!(self.dialog, Some(Dialog::OpenWith { .. })) => self.unsaid.push_back(m),
            Msg::Error(t, b) => self.fail(&t, b),
            Msg::Updated(Ok(m)) => self.fail(tr("Updates", "检查更新"), m),
            Msg::Updated(Err(e)) => self.fail(tr("Couldn't update", "检查更新失败"), e),
            Msg::Choose(mime, v) => self.choose_app(mime, v),
            Msg::Known => self.ui.over_anew(),
            m @ Msg::Landed { .. } if self.dialog.is_some() => self.unsaid.push_back(m),
            Msg::Landed { id, plan, dir, land, all } => {
                let stopped = self.jobs.iter().find(|j| j.id == id).is_none_or(|j| j.progress.cancel.load(Relaxed));
                self.end_job(id, vec![]);
                // Without `land` the source hears that nothing came of it. A link needs its original more than ever.
                if let Some((kind, files, names)) = plan.filter(|_| !stopped) { let land = Some(land).filter(|_| kind != Kind::Link && all == Some(files.len())); self.transfer_for(kind, files, dir, names, land); }
            }
            Msg::Done(id, kind, r) => {
                // A part isn't enough: after a move the source may remove all of them.
                if let Some((l, n)) = self.jobs.iter_mut().find(|j| j.id == id).and_then(|j| j.land.take()) && is_whole(&r, n) { l.done(if kind == Kind::Move { Take::Move } else { Take::Copy }); }
                let to: Vec<PathBuf> = r.made.iter().map(|m| m.1.clone()).collect();
                if kind == Kind::Move { self.move_along(&r.made); }
                let new = if kind == Kind::Move { Undo::Move(r.made) } else { Undo::Made(to.clone()) };
                let step = if r.replaced.is_empty() { new } else { Undo::All(vec![Undo::Trash(r.replaced), new]) };
                // Where one was replaced, a mark would be on the new one.
                if let Undo::All(v) = &step { self.forget(v[0].touched()); }
                if !step.is_empty() { self.did(step); }
                let (since, dir) = (self.since(id), self.dir());
                self.end_job(id, r.errors);
                let to: Vec<PathBuf> = to.into_iter().filter(|p| p.parent() == dir.as_deref()).collect();
                if !to.is_empty() { self.reveal(to, since); }
                self.reload_all();
            }
            Msg::Trashed(id, v, errors) => {
                if !v.is_empty() { self.did(Undo::Trash(v)); }
                self.end_job(id, errors);
                self.reload_all();
            }
            Msg::Refresh(id, errors) => { self.end_job(id, errors); self.reload_all(); }
            Msg::Size(s, st) => if let Some(Dialog::Properties { size, stop, .. }) = &mut self.dialog && Arc::ptr_eq(stop, &st) { *size = Some(s); },
            Msg::Of(v, st) => if let Some(Dialog::Properties { of, stop, .. }) = &mut self.dialog && Arc::ptr_eq(stop, &st) { *of = v; },
            Msg::Free(n, st) => if let Some(Dialog::Properties { free, stop, .. }) = &mut self.dialog && Arc::ptr_eq(stop, &st) { *free = n.map(Some); },
            Msg::Thumb(p, m, t) => {
                self.thumb_queue.lock().unwrap().doing.remove(&p);
                if let Some(f) = &t { self.pics.borrow_mut().retain(|k, _| k.0 != *f); self.rough.borrow_mut().retain(|k, _| k.0 != *f); self.best.borrow_mut().remove(f); }
                self.thumbs.borrow_mut().insert(p, (m, t.map_or(Thumb::None, Thumb::File)));
            }
            Msg::Preview(at, serial, e, l, was, made_for) => self.looked(at, serial, e, l, was, made_for),
            Msg::Live(serial, m) => self.heard(serial, m),
            Msg::Pixels(g) => {
                let Some(k) = self.asked.borrow_mut().remove(&g.id) else { return };
                if let Some(p) = self.pics.borrow().get(&k) && !g.data.is_empty() {
                    p.full.set(g.full);
                    *p.pixels.borrow_mut() = Some(Rc::new(Pixels { id: g.id, w: g.w, h: g.h, mask: g.mask, data: g.data.into(), apart: None }));
                    self.rough.borrow_mut().remove(&k);
                    if !p.icon {
                        let mut best = self.best.borrow_mut();
                        let more = best.get(&k.0).and_then(|b| b.upgrade()).is_none_or(|b| b.pixels.borrow().as_ref().is_none_or(|b| b.w <= g.w));
                        if more { best.insert(k.0.clone(), Rc::downgrade(p)); }
                    }
                }
                self.decode_later();
            }
        }
    }

    /// Selects new files, when they're in the folder on screen.
    fn made(&mut self, v: Vec<PathBuf>, since: u64) {
        if v.is_empty() { return; }
        if v[0].parent() == self.dir().as_deref() { self.reveal(v.clone(), since); }
        self.did(Undo::Made(v));
        self.reload_all();
    }

    pub fn said(&self) -> Option<&'static str> { self.said.map(|s| s.0) }

    fn reload_theme(&mut self) {
        let t = theme::load();
        // Symbolic icons are coloured as they're drawn, so new colours alone need no new pictures.
        if t.icon_theme != self.theme.icon_theme {
            self.icons = qingqi::icons::Icons::new(&t.icon_theme);
            self.pics.borrow_mut().retain(|_, p| !p.icon);
            self.quick.borrow_mut().clear();
            self.new_icons = true;
        }
        self.theme = t;
        qingqi::design::set_motion(theme::motion());
    }
}

/// Every job there still is, for the end of the program.
static LEFT: Mutex<Vec<std::sync::Weak<Progress>>> = Mutex::new(vec![]);
/// Cancels them, however the window went, and waits while each cleans up after itself. Not forever: a share that's gone may never answer.
pub fn end_jobs() {
    let until = Instant::now() + Duration::from_secs(60);
    for p in LEFT.lock().unwrap().iter().filter_map(|p| p.upgrade()) { p.cancel.store(true, SeqCst); }
    while LEFT.lock().unwrap().iter().any(|p| p.strong_count() > 0) && Instant::now() < until { std::thread::sleep(Duration::from_millis(20)); }
}

/// The buttons of a dialog that only asks something, in their order. None where there's one button, or a field to type in.
pub fn answers(d: &Dialog) -> Vec<Act> {
    match d {
        Dialog::Delete(_) | Dialog::Trash(_) | Dialog::EmptyTrash | Dialog::Overwrite(_) | Dialog::Quit => vec![Act::Cancel, Act::Ok],
        // With a single file, skipping is the same as cancelling.
        Dialog::Conflict { sources, .. } => [Act::Cancel].into_iter().chain((sources.len() > 1).then_some(Act::Pick(Conflict::Skip))).chain([Act::Pick(Conflict::KeepBoth), Act::Pick(Conflict::Replace)]).collect(),
        Dialog::Actions => vec![Act::Action(None), Act::Cancel],
        Dialog::About => vec![Act::OpenUrl(REPO), Act::Cancel],
        _ => vec![],
    }
}
/// Errors in a few lines. Those that say the same of many files become one.
pub(crate) fn brief(errors: Vec<String>) -> String {
    let mut v: Vec<(String, String, usize)> = vec![];
    let split = |e: &str| e.rsplit_once(tr(": ", "：")).map_or((String::new(), e.to_owned()), |(a, b)| (a.to_owned(), b.to_owned()));
    let mut many: HashMap<String, usize> = HashMap::new();
    for e in &errors { *many.entry(split(e).1).or_default() += 1; }
    // A few are named one by one.
    let most = if errors.len() > 8 { 1 } else { 3 };
    for (of, what) in errors.iter().map(|e| split(e)) {
        match v.iter_mut().find(|x| x.1 == what && many[&what] > most) { Some(x) => x.2 += 1, None => v.push((of, what, 1)) }
    }
    let more: usize = v.iter().skip(8).map(|x| x.2).sum();
    let mut s: Vec<String> = v.into_iter().take(8).map(|(of, what, n)| match (&of[..], n) { ("", _) => what, (_, 1) => about(of, what), _ => { let more = n - 1; trf!("{of} and {more} more: {what}", "{of} 等 {n} 项：{what}") } }).collect();
    if more > 0 { s.push(count!(more, "{more} more error", "{more} more errors", "还有 {more} 个错误")); }
    s.join("\n")
}

pub const REPO: &str = "https://github.com/yxxbc/bowu";

pub fn same_disk(files: &[PathBuf], dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let dev = |p: &Path| p.symlink_metadata().ok().map(|m| m.dev());
    dev(dir).is_some() && files.iter().all(|f| dev(f) == dev(dir))
}

/// Whether each of `n` files is where it should be.
fn is_whole(r: &Report, n: usize) -> bool { r.errors.is_empty() && !r.cancelled && r.made.len() == n }

/// Files other programs lend to one that's shut in. What they are for the rest isn't known there.
fn is_lent(p: &Path) -> bool { p.strip_prefix("/run/user").is_ok_and(|p| p.components().nth(1).is_some_and(|c| c.as_os_str() == "doc")) }

/// Files dragged here from another window. What else has to be known of them is looked up once and beside the window: their drive may be slow, or not answer.
pub struct Guests { pub files: Vec<PathBuf>, whole: bool, facts: OnceLock<Facts> }
/// `loose`: they could be taken away from where they are. `disk`: the one they're all on. `homes`: the folder of each.
struct Facts { loose: bool, disk: Option<u64>, homes: Vec<Option<(u64, u64)>> }
impl Facts {
    fn new(files: &[PathBuf], whole: bool) -> Self {
        use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
        let writes = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).is_ok_and(|p| unsafe { libc::faccessat(libc::AT_FDCWD, p.as_ptr(), libc::W_OK | libc::X_OK, libc::AT_EACCESS) } == 0);
        let me = unsafe { libc::geteuid() };
        // Most of them share a folder.
        let mut dirs: HashMap<&Path, (Option<(u64, u64)>, bool, Option<u32>)> = HashMap::new();
        let (mut loose, mut disks, mut homes) = (whole && !files.is_empty(), HashSet::new(), vec![]);
        for f in files {
            let (Some(d), Ok(m)) = (f.parent(), f.symlink_metadata()) else { loose = false; homes.push(None); continue };
            let (at, open, owner) = *dirs.entry(d).or_insert_with(|| (ops::identity(d), writes(d), d.metadata().ok().filter(|m| m.mode() & libc::S_ISVTX != 0).map(|m| m.uid())));
            // In a folder like /tmp only one's own files can go. And a folder that goes elsewhere is itself written to.
            loose &= open && !is_lent(f) && (me == 0 || owner.is_none_or(|o| o == me || m.uid() == me)) && (!m.is_dir() || writes(f));
            disks.insert(m.dev());
            homes.push(at);
        }
        Facts { loose, disk: disks.iter().next().copied().filter(|_| loose && disks.len() == 1), homes }
    }
    /// All of them are in this folder already.
    fn at_home(&self, here: Option<(u64, u64)>) -> bool { here.is_some() && !self.homes.is_empty() && self.homes.iter().all(|h| *h == here) }
}
impl Guests {
    pub fn new(files: Vec<PathBuf>, whole: bool) -> Self { Guests { files, whole, facts: OnceLock::new() } }
    /// Waits for the drive.
    fn facts(&self) -> &Facts { self.facts.get_or_init(|| Facts::new(&self.files, self.whole)) }
    /// What becomes of them in this folder, as far as is known by now, and whether the other way would do as well. `here` is what `ops::identity` says of it.
    fn take(&self, dir: &Path, here: Option<(u64, u64)>, ctrl: bool) -> Option<(Take, bool)> {
        let copy = Some((Take::Copy, false));
        if ctrl { return copy; }
        if self.files.iter().any(|f| dir.starts_with(f)) { return None; }
        let (Some(f), Some(at)) = (self.facts.get(), here) else { return copy };
        if f.at_home(here) { return None; }
        if !f.loose || is_lent(dir) { return copy; }
        Some((if f.disk == Some(at.0) { Take::Move } else { Take::Copy }, true))
    }
    /// What to do with which of them, now that they were let go. `moves`: that was agreed on. Waits for the drive.
    fn land(&self, dir: &Path, here: Option<(u64, u64)>, moves: bool, m: Mods) -> Option<(Kind, Vec<PathBuf>)> {
        let f = self.facts();
        if !m.ctrl && f.at_home(here) { return None; }
        if m.alt { return Some((Kind::Link, self.files.clone())); }
        if !m.ctrl && moves && f.loose && !is_lent(dir) { return Some((Kind::Move, self.files.clone())); }
        // Those that are here already need no copy beside them.
        Some((Kind::Copy, self.files.iter().zip(&f.homes).filter(|(_, h)| m.ctrl || h.is_none() || **h != here).map(|(p, _)| p.clone()).collect()))
    }
}

/// What's known of the folders that files from elsewhere were held over.
pub type Spots = HashMap<PathBuf, Arc<OnceLock<Option<(u64, u64)>>>>;
impl App {
    /// The files are named. The rest is looked up.
    pub fn guests_come(&mut self, files: Vec<PathBuf>, whole: bool) {
        let g = Arc::new(Guests::new(files, whole));
        self.ui.guests_are(g.clone());
        self.spawn(move || { g.facts(); Some(Msg::Known) });
    }
    /// What becomes of them in this folder. A copy until enough is known.
    pub fn take(&mut self, g: &Guests, dir: &Path, ctrl: bool) -> Option<(Take, bool)> {
        let here = match self.ui.spots().get(dir) {
            Some(s) => s.get().copied().flatten(),
            None => {
                let (s, d) = (Arc::<OnceLock<_>>::default(), dir.to_owned());
                self.ui.spots().insert(d.clone(), s.clone());
                self.spawn(move || { s.get_or_init(|| ops::identity(&d)); Some(Msg::Known) });
                None
            }
        };
        g.take(dir, here, ctrl)
    }
}

/// New names for a batch rename. `{n}` counts, padded so the names sort.
pub fn batch_names(paths: &[PathBuf], find: &str, with: &str) -> Vec<String> {
    let digits = paths.len().to_string().len();
    paths.iter().enumerate().map(|(i, p)| {
        let old = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let with = with.replace("{n}", &format!("{:0digits$}", i + 1));
        if !find.is_empty() { return old.replace(find, &with); }
        if with.is_empty() { return old; }
        let cut = if p.is_dir() { old.len() } else { old.rfind('.').filter(|&i| i > 0).unwrap_or(old.len()) };
        format!("{}{}", with.replace("{name}", &old[..cut]), &old[cut..])
    }).collect()
}

/// If it can't be written down, it's still in force for now.
fn kept(r: std::io::Result<()>) { if let Err(e) = r { eprintln!("bowu: orders: {e}"); } }

fn tabs_file() -> PathBuf { qingqi::config_dir().join("bowu/tabs") }

/// What a file's preview is called, by the thumbnail standard.
pub fn thumb_name(p: &Path) -> String { bowu_core::thumbs::name(p) }

/// The file itself, where a link leads to one. A preview is of that: it stays right when the link goes on to another.
pub fn itself(p: &Path) -> PathBuf { if p.is_symlink() { p.canonicalize().unwrap_or_else(|_| p.to_owned()) } else { p.to_owned() } }

/// A preview file, or the picture itself when it's small or nothing can make one.
fn make_thumb(p: &Path, modified: Option<std::time::SystemTime>, mime: &str) -> Option<PathBuf> {
    let p = &itself(p);
    let image = mime.starts_with("image/");
    if image && p.metadata().is_ok_and(|m| m.len() < 200 << 10) { return Some(p.to_owned()); }
    let name = thumb_name(p);
    cover::get(p, mime, modified, &name, false, &Arc::default()).or_else(|| image.then(|| p.to_owned()))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A window's state without the window, in columns, on a new folder with these files. Settings and trash are the test's own.
    /// The files with the settings are the same for all tests. One that says what's in them runs once more by itself, with files of its own: true in there.
    pub fn alone(test: &str) -> bool {
        if std::env::var_os("BOWU_TEST_ALONE").is_some() { return true; }
        let o = std::process::Command::new(std::env::current_exe().unwrap()).args([test, "--exact"]).env("BOWU_TEST_ALONE", test.replace("::", "-")).output().unwrap();
        let said = String::from_utf8_lossy(&o.stdout);
        assert!(o.status.success() && said.contains("1 passed"), "{said}{}", String::from_utf8_lossy(&o.stderr));
        false
    }
    pub fn app(name: &str, files: &str) -> (App, PathBuf) {
        static OWN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        let own = OWN.get_or_init(|| {
            // Beside the test program. What the last run left goes first. Those in English run at the same time, as a program of their own.
            let alone = std::env::var("BOWU_TEST_ALONE").map(|t| format!("-{t}")).unwrap_or_default();
            let d = std::env::current_exe().unwrap().with_file_name(format!("bowu-app-tests{}{alone}", if qingqi::lang::zh() { "" } else { "-english" }));
            std::fs::remove_dir_all(&d).ok();
            std::fs::create_dir_all(d.join("share")).unwrap();
            // All of the system but its programs, so that no test starts one.
            for e in std::fs::read_dir("/usr/share").unwrap().flatten().filter(|e| e.file_name() != "applications") { std::os::unix::fs::symlink(e.path(), d.join("share").join(e.file_name())).unwrap(); }
            // SAFETY: only tests, and nothing keeps what it got from the environment.
            unsafe { for (k, n) in [("XDG_DATA_DIRS", "share"), ("HOME", ""), ("XDG_CONFIG_HOME", "config"), ("XDG_DATA_HOME", "data"), ("XDG_CACHE_HOME", "cache"), ("XDG_CONFIG_DIRS", "system")] { std::env::set_var(k, d.join(n)); } }
            d
        });
        let d = own.join(name);
        for f in files.split_whitespace() { put(&d.join(f)); }
        let mut s = App::new(theme::load(), Waker::idle(), None, vec![d.clone().into()]);
        (s.prefs.view, s.prefs.sort, s.prefs.desc) = (View::Columns, SortBy::Name, false);
        s.load(true);
        wait(&mut s);
        (s, d)
    }
    /// A file with its own path in it.
    fn put(p: &Path) { std::fs::create_dir_all(p.parent().unwrap()).unwrap(); std::fs::write(p, p.to_str().unwrap()).unwrap(); }
    /// Until everything asked for is done.
    pub fn wait(s: &mut App) {
        let end = Instant::now() + Duration::from_secs(10);
        while !s.jobs.is_empty() || s.tab().loading || s.above.loading { let m = s.rx.recv_timeout(end.saturating_duration_since(Instant::now())).expect("it takes too long"); s.handle(m); }
    }
    fn reload(s: &mut App) { s.load(false); wait(s); }
    fn on(s: &mut App, p: PathBuf) { s.click(&p, false, false); }
    fn under(s: &App) -> String { s.tab().under_cursor().map(|e| e.name.clone()).unwrap_or_default() }
    fn marks(s: &App) -> Vec<String> { let mut v: Vec<String> = s.tab().selected.iter().chain(s.tab().away.iter().map(|e| &e.path)).map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect(); v.sort(); v }
    fn names(d: &Path) -> Vec<String> { let mut v: Vec<String> = std::fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect(); v.sort(); v }
    fn menu(s: &mut App) { let on = s.chosen(); s.open_menu(0.0, 0.0, crate::menu::files(s)); s.menu.as_mut().unwrap().on = Some(on); }

    /// A key in the dialog, and whether it only comes from being held.
    fn key(s: &mut App, k: Key, held: bool) { s.dialog_key(&k, Mods::default(), held); }
    fn say(s: &mut App, t: &str) { key(s, Key::Text(t.into()), false); }

    #[test]
    fn a_job_says_calmly_how_long() {
        let t = Instant::now();
        let run = |rate: fn(u64) -> u64, total: u64, secs: u64| {
            let (mut p, mut done, mut v) = (Pace::new(t), 0, vec![]);
            for i in 0..secs * 4 { done = (done + rate(i) / 4).min(total); p.see(t + Duration::from_millis(i * 250), done, total); v.push((p.speed.map(|s| s.0), p.left)); }
            v
        };
        const MB: u64 = 1 << 20;
        // Only the percentage for what's done in a few seconds.
        assert!(run(|_| 100 * MB, 500 * MB, 5).iter().all(|v| *v == (None, None)));
        // Pieces come unevenly, yet the time only goes down, in even steps.
        let v = run(|i| if i % 4 == 0 { 96 * MB } else { 0 }, 2400 * MB, 98);
        let left: Vec<u64> = v.iter().filter_map(|v| v.1).collect();
        assert!(v[..12].iter().all(|v| v.1.is_none()) && left.len() > 300, "{}", left.len());
        assert!(left.windows(2).all(|w| w[1] <= w[0]) && left.iter().all(|s| s % 10 == 0), "{left:?}");
        assert!(v.iter().filter_map(|v| v.0).all(|s| (18 * MB..32 * MB).contains(&s)));
        // Nothing about the time when nothing moves.
        let v = run(|i| if i < 40 { 20 * MB } else { 0 }, 2400 * MB, 30);
        assert_eq!(v.last().unwrap(), &(Some(0), None));
        assert_eq!([59.0, 61.0, 3500.0, 3900.0].map(Pace::round), [60, 120, 3540, 3900]);
    }

    #[test]
    fn the_list_of_jobs_comes_and_goes() {
        let (mut s, _) = app("listed", "a");
        let t = Instant::now();
        let at = |s: &mut App, ms: u64| { let w = s.list_jobs(t + Duration::from_millis(ms)); (s.jobs_open(), w.is_some()) };
        let job = |s: &mut App, label, ms: u64| { let id = s.job(label).0; s.jobs.last_mut().unwrap().began = t + Duration::from_millis(ms); id };
        assert_eq!(at(&mut s, 0), (false, false));
        // A quick one never shows it, and waiting for others doesn't either.
        let a = job(&mut s, "复制", 0);
        assert_eq!(at(&mut s, 499), (false, true));
        s.end_job(a, vec![]);
        let c = job(&mut s, "正在连接", 0);
        assert_eq!(at(&mut s, 5000), (false, false));
        let a = job(&mut s, "复制", 5000);
        assert_eq!((at(&mut s, 5499), at(&mut s, 5500)), ((false, true), (true, false)));
        // Closed by hand it stays so, whatever comes, until all of them are done.
        s.flip_jobs();
        let b = job(&mut s, "移动", 6000);
        s.end_job(a, vec![]);
        assert_eq!(at(&mut s, 9000), (false, false));
        s.end_job(b, vec![]);
        at(&mut s, 9000);
        let a = job(&mut s, "移动", 9000);
        assert_eq!((at(&mut s, 9100), at(&mut s, 9600)), ((false, true), (true, false)));
        s.end_job(a, vec![]);
        assert_eq!(at(&mut s, 9700), (false, false));
        // By hand it opens at once, for anything.
        s.flip_jobs();
        assert_eq!(at(&mut s, 9800), (true, false));
        s.end_job(c, vec![]);
        assert_eq!((at(&mut s, 9900), s.listed), ((false, false), Listed::Not));
    }

    #[test]
    fn many_errors_are_told_in_a_few_lines() {
        let all = |v: Vec<String>| brief(v);
        let same: Vec<String> = ["写入失败：坏了".into(), "已移动 1 项，99 项未移动".into()].into_iter().chain((0..99).map(|i| format!("/a/{i}：权限不足"))).chain(["/b：别的".into()]).collect();
        assert_eq!(all(same), "写入失败：坏了\n已移动 1 项，99 项未移动\n/a/0 等 99 项：权限不足\n/b：别的");
        assert_eq!(all((0..3).map(|i| format!("/a/{i}：权限不足")).collect()), "/a/0：权限不足\n/a/1：权限不足\n/a/2：权限不足");
        assert_eq!(all((0..12).map(|i| format!("/a：{i}")).collect()).lines().last(), Some("还有 4 个错误"));
        // With many of them two of a kind are enough.
        assert_eq!(all((0..12).map(|i| format!("/a/{i}：{}", i / 2)).collect()).lines().count(), 6);
    }

    #[test]
    fn closing_asks_while_there_are_jobs() {
        let (mut s, d) = app("quit", "a b");
        let (_, p) = s.job_for("复制", &[d.join("a")]);
        s.dialog = Some(Dialog::Quit);
        let other = Arc::downgrade(&p);
        s.confirm();
        assert!(p.cancel.load(Relaxed) && s.jobs.is_empty() && s.gone);
        drop(p);
        assert_eq!(other.strong_count(), 0);
        // One that failed is told of instead.
        let (id, _) = s.job_for("复制", &[d.join("a")]);
        s.dialog = Some(Dialog::Quit);
        s.end_job(id, vec!["x".into()]);
        assert!(matches!(s.dialog, Some(Dialog::Message(..))));
        // Nobody waits for a server.
        s.dialog = None;
        s.job("正在连接");
        assert_eq!(s.at_work().count(), 0);
        s.job("正在移除");
        assert_eq!(s.at_work().count(), 1);
    }

    #[test]
    fn the_trash_gets_what_it_asked_about() {
        let (mut s, d) = app("ask", "a b c sub/x sub/y");
        on(&mut s, d.join("b"));
        s.ask_trash();
        assert!(matches!(&s.dialog, Some(Dialog::Trash(v)) if *v == [d.join("b")]));
        key(&mut s, Key::Escape, false);
        assert!(s.dialog.is_none() && s.jobs.is_empty() && d.join("b").exists());
        // Marks from two folders, asked about in one of them.
        s.tab_mut().selected.insert(d.join("a"));
        s.go(Loc::Dir(d.join("sub")));
        wait(&mut s);
        s.tab_mut().selected.insert(d.join("sub/x"));
        s.ask_trash();
        assert_eq!(s.away_among(&[d.join("a"), d.join("sub/x")]), [d.join("a")]);
        // Whatever is marked or under the cursor by the time of the answer.
        s.tab_mut().clear_marks();
        on(&mut s, d.join("sub/y"));
        // The key that opened it may still be held.
        for k in [Key::Text("d".into()), Key::Enter, Key::Text("y".into())] { key(&mut s, k, true); }
        assert!(s.dialog.is_some() && s.jobs.is_empty());
        key(&mut s, Key::Enter, false);
        wait(&mut s);
        assert_eq!((names(&d), names(&d.join("sub"))), (vec!["b".into(), "c".into(), "sub".into()], vec!["y".to_owned()]));
        s.undo(true);
        wait(&mut s);
        assert_eq!((names(&d).len(), names(&d.join("sub"))), (4, vec!["x".into(), "y".into()]));
        // The key for it that doesn't ask still doesn't.
        on(&mut s, d.join("sub/y"));
        s.trash();
        assert!(s.dialog.is_none());
        wait(&mut s);
        assert_eq!(names(&d.join("sub")), ["x"]);
        // In the trash it would be gone for good.
        s.go(Loc::Trash);
        wait(&mut s);
        s.ask_trash();
        assert!(matches!(&s.dialog, Some(Dialog::Delete(v)) if v.len() == 1));
    }

    #[test]
    fn enter_presses_the_button_the_keys_are_on() {
        let (mut s, d) = app("buttons", "a to/a");
        let far = d.join("to");
        let conflict = |n: usize| Dialog::Conflict { kind: Kind::Copy, sources: vec![d.join("a"); n], dir: far.clone(), names: vec!["a".into()], land: None };
        let show = |a: &Act| match a { Act::Ok => "ok", Act::Cancel => "cancel", Act::Pick(Conflict::Skip) => "skip", Act::Pick(Conflict::KeepBoth) => "both", Act::Pick(Conflict::Replace) => "replace", Act::Action(None) => "add", Act::OpenUrl(_) => "url", _ => "?" };
        let all: [(Dialog, &str, &str); 9] = [
            (Dialog::Delete(vec![]), "cancel ok", "ok"), (Dialog::Trash(vec![]), "cancel ok", "ok"), (Dialog::EmptyTrash, "cancel ok", "ok"), (Dialog::Overwrite(d.join("a")), "cancel ok", "cancel"), (Dialog::Quit, "cancel ok", "cancel"),
            (conflict(1), "cancel both replace", "cancel"), (conflict(2), "cancel skip both replace", "cancel"), (Dialog::Actions, "add cancel", "cancel"), (Dialog::About, "url cancel", "cancel"),
        ];
        for (q, order, first) in all {
            let v = answers(&q);
            assert_eq!(v.iter().map(show).collect::<Vec<_>>().join(" "), order);
            s.dialog = Some(q);
            let now = |s: &App| show(&v[s.picked().unwrap()]);
            assert_eq!(now(&s), first);
            // The arrows stop at the ends, and Tab goes round.
            for _ in 0..5 { key(&mut s, Key::Left, false); }
            assert_eq!(s.picked(), Some(0));
            for i in 1..v.len() { if i % 2 == 0 { say(&mut s, "l"); } else { key(&mut s, Key::Right, true); } assert_eq!(s.picked(), Some(i)); }
            say(&mut s, "l");
            assert_eq!(s.picked(), Some(v.len() - 1));
            key(&mut s, Key::Tab, false);
            assert_eq!(s.picked(), Some(0));
            s.dialog_key(&Key::Tab, Mods { shift: true, ..Mods::default() }, false);
            say(&mut s, "h");
            assert_eq!(s.picked(), Some(v.len() - 2));
            key(&mut s, Key::Enter, true);
            assert!(s.dialog.is_some());
            key(&mut s, Key::Escape, false);
            assert!(s.dialog.is_none() && s.picked.is_none());
        }
        // The next one starts afresh, and only plain questions know yes and no.
        s.dialog = Some(conflict(1));
        for t in ["y", "n"] { say(&mut s, t); }
        assert_eq!((s.dialog.is_some(), s.picked()), (true, Some(0)));
        key(&mut s, Key::Enter, false);
        assert!(s.dialog.is_none() && s.jobs.is_empty());
        s.dialog = Some(conflict(1));
        key(&mut s, Key::Right, false);
        key(&mut s, Key::Enter, false);
        wait(&mut s);
        assert_eq!(names(&far).len(), 2);
        s.dialog = Some(Dialog::Trash(vec![d.join("a")]));
        say(&mut s, "n");
        assert!(s.dialog.is_none() && d.join("a").exists());
        s.dialog = Some(Dialog::Trash(vec![d.join("a")]));
        key(&mut s, Key::Left, false);
        key(&mut s, Key::Enter, false);
        assert!(s.dialog.is_none() && s.jobs.is_empty() && d.join("a").exists());
        s.dialog = Some(Dialog::Trash(vec![d.join("a")]));
        say(&mut s, "y");
        wait(&mut s);
        assert_eq!(names(&d), ["to"]);
        // With one button, or a field, there's nothing to move between.
        s.dialog = Some(Dialog::Message(String::new(), String::new()));
        key(&mut s, Key::Enter, true);
        assert!(s.dialog.is_some() && s.picked().is_none());
        key(&mut s, Key::Enter, false);
        assert!(s.dialog.is_none());
    }

    #[test]
    fn previews_beside_the_files_wait_their_turn() {
        let job = |n: &str| (PathBuf::from(n), None, "image/png");
        let mut q = Thumbs { here: vec![job("1"), job("2")], beside: vec![job("a"), job("b")], ..Thumbs::default() };
        let mut take = |helper| q.next(helper).map(|j| j.0.display().to_string());
        // Those of the folder itself go first, whoever makes them, and its own threads don't make others.
        assert_eq!([true, false, false, true, true, true].map(&mut take), [Some("2"), Some("1"), None, Some("a"), Some("b"), None].map(|n| n.map(String::from)));
        assert_eq!(q.doing.len(), 2);

        let (mut s, d) = app("aside", "one.png two.png three.png");
        let v: Vec<Entry> = s.tab().entries.clone();
        // Nobody else takes from the queue.
        s.thumb_queue.lock().unwrap().helper = true;
        let asked = |s: &App| s.thumb_queue.lock().unwrap().beside.len();
        for e in &v { assert!(s.thumb(e, 20.0, Turn::Never).is_none() && s.thumb(e, 20.0, Turn::Later).is_none()); }
        s.grant_wishes();
        assert_eq!((asked(&s), s.thumbs.borrow().len()), (3, 0));
        // The next frame shows less of them, and one is being made already.
        s.thumb_queue.lock().unwrap().doing.insert(d.join("one.png"));
        for e in v.iter().filter(|e| e.name != "two.png") { s.thumb(e, 20.0, Turn::Later); }
        s.grant_wishes();
        assert_eq!(asked(&s), 1);
        // Another folder is there now.
        s.grant_wishes();
        assert_eq!(asked(&s), 0);
        // Known ones are decoded one at a time, after those of the folder.
        for e in &v { s.thumbs.borrow_mut().insert(e.path.clone(), (e.modified, Thumb::File(e.path.clone()))); }
        let going = |s: &App| s.pics.borrow().values().filter(|p| !p.icon).count();
        s.thumb(&v[0], 20.0, Turn::Now);
        for e in &v { s.thumb(e, 20.0, Turn::Later); }
        s.grant_wishes();
        assert_eq!((going(&s), s.later.borrow().len()), (1, 2));
        let end = Instant::now() + Duration::from_secs(10);
        while going(&s) < 3 { let m = s.rx.recv_timeout(end.saturating_duration_since(Instant::now())).expect("it takes too long"); s.handle(m); }
        assert!(s.later.borrow().is_empty());
        // Another size isn't there, and nothing asks for it while the cursor moves.
        s.preview.moved();
        s.thumb(&v[0], 40.0, Turn::Later);
        assert!(s.wishes.borrow().1.is_empty() && s.settle.get().is_some());
        std::thread::sleep(Duration::from_millis(150));
        s.thumb(&v[0], 40.0, Turn::Later);
        assert_eq!(s.wishes.borrow().1.len(), 1);
        // However long the key stays down, it waits. Once it's up there's another look.
        s.no_wishes();
        s.held = true;
        s.thumb(&v[0], 40.0, Turn::Later);
        s.pics.borrow_mut().clear();
        s.thumbs.borrow_mut().clear();
        s.thumb(&v[1], 40.0, Turn::Later);
        assert!(s.wishes.borrow().0.is_empty() && s.wishes.borrow().1.is_empty() && s.put_off.take());
        s.held = false;
        s.thumb(&v[1], 40.0, Turn::Later);
        assert!(s.wishes.borrow().0.len() == 1 && !s.put_off.get());
        // Nothing is fetched from elsewhere, but what's been made of it shows.
        s.no_wishes();
        s.far.borrow_mut().insert(d.clone(), true);
        s.thumb(&v[1], 40.0, Turn::Later);
        for (e, f) in [(&v[0], d.join("made.png")), (&v[2], v[2].path.clone())] { s.thumbs.borrow_mut().insert(e.path.clone(), (e.modified, Thumb::File(f))); s.thumb(e, 40.0, Turn::Later); }
        assert_eq!(*s.wishes.borrow(), (vec![], vec![(d.join("made.png"), 40)]));
    }

    #[test]
    fn a_preview_stays_in_every_size() {
        let of = |w: u32, h: u32, f: &dyn Fn(u32, u32) -> [u8; 4]| Pixels { id: 1, w, h, mask: false, data: (0..h).flat_map(|y| (0..w).map(move |x| (x, y))).flat_map(|(x, y)| f(x, y)).collect::<Vec<u8>>().into(), apart: None };
        let halves = of(20, 15, &|x, _| if x < 10 { [200, 0, 0, 200] } else { [0, 100, 0, 255] });
        for (full, px, size) in [((1600, 1200), 64, (64, 48)), ((1600, 1200), 7, (7, 5)), ((40, 30), 64, (40, 30)), ((0, 0), 64, (64, 48))] {
            let p = resized(&halves, 2, full, px).unwrap();
            assert_eq!(((p.w, p.h), p.data.len() as u32), (size, size.0 * size.1 * 4));
            assert_eq!((&p.data[..4], &p.data[p.data.len() - 4..]), (&[200, 0, 0, 200][..], &[0, 100, 0, 255][..]));
        }
        assert!(resized(&of(3, 2, &|_, _| [9; 4]), 2, (3000, 1), 64).is_some_and(|p| (p.w, p.h) == (64, 1)));

        let (mut s, d) = app("sizes", "one.png two.png");
        let v: Vec<Entry> = s.tab().entries.clone();
        for e in &v { s.thumbs.borrow_mut().insert(e.path.clone(), (e.modified, Thumb::File(e.path.clone()))); }
        let come = |s: &mut App, e: &Entry, w: u32| {
            let k = (e.path.clone(), w, false);
            let id = s.asked.borrow().iter().find(|a| *a.1 == k).map(|a| *a.0).unwrap();
            s.handle(Msg::Pixels(Got { id, w, h: w / 2, mask: false, full: (800, 400), data: vec![255; (w * w / 2 * 4) as usize] }));
        };
        let size = |s: &App, w: f32| s.thumb(&v[0], w, Turn::Now).map(|p| (p.w, p.h));
        assert!(size(&s, 20.0).is_none() && s.bare.borrow().len() == 1);
        come(&mut s, &v[0], 20);
        // Another size is made from it, and the right one takes its place.
        assert_eq!(size(&s, 64.0), Some((64, 32)));
        s.ask_finer();
        let rough = s.thumb(&v[0], 64.0, Turn::Now).unwrap().id;
        come(&mut s, &v[0], 64);
        assert!(s.thumb(&v[0], 64.0, Turn::Now).is_some_and(|p| p.id != rough) && s.rough.borrow().is_empty() && s.bare.borrow().len() == 1);
        // The largest is dropped, but there's a smaller one.
        s.frame += 1;
        size(&s, 20.0);
        s.trim_pictures(0);
        assert_eq!((s.pics.borrow().len(), size(&s, 48.0)), (1, Some((48, 24))));
        // Several steps in a row ask for the last one only.
        (s.turn(), s.turn());
        assert_eq!(size(&s, 96.0), Some((96, 48)));
        assert!(!s.finer.borrow().iter().any(|k| k.1 == 96) && s.settle.get().is_some());
        // One that's written anew has nothing to do with the old one.
        s.handle(Msg::Thumb(v[0].path.clone(), v[0].modified, Some(d.join("one.png"))));
        assert!(s.best.borrow().is_empty() && s.rough.borrow().is_empty());
    }

    #[test]
    fn passwords_and_line_breaks_stay_out_of_the_tabs() {
        use std::os::unix::fs::PermissionsExt;
        let (mut s, d) = app("told", "x");
        let odd = d.join("a\n*trash:");
        std::fs::create_dir(&odd).unwrap();
        s.open_tab(Loc::Dir(odd.clone()));
        std::fs::create_dir_all(tabs_file().parent().unwrap()).unwrap();
        let old = format!("{}\n*SMB://bob:s3cret@h/\nsmb://h/\u{1}\n", qingqi::to_uri(&d));
        std::fs::write(tabs_file(), old).unwrap();
        std::fs::set_permissions(tabs_file(), std::fs::Permissions::from_mode(0o644)).unwrap();
        let kept = || (std::fs::read_to_string(tabs_file()).unwrap(), tabs_file().metadata().unwrap().permissions().mode() & 0o777);
        s.tabs.clear();
        assert!(s.restore_tabs());
        assert_eq!(s.tabs.iter().map(|t| t.loc.clone()).collect::<Vec<_>>(), [Loc::Dir(d.clone()), Loc::Net("smb://bob@h/".into())]);
        // The old file loses it at once.
        assert_eq!(kept(), (format!("{}\n*smb://bob@h/\n", qingqi::to_uri(&d)), 0o600));
        s.tabs.truncate(1);
        s.cur = 0;
        s.open_tab(Loc::Dir(odd.clone()));
        s.save_tabs();
        assert_eq!(kept().0.lines().count(), 2);
        s.tabs.clear();
        assert!(s.restore_tabs() && s.tab().loc == Loc::Dir(odd));
        std::fs::remove_file(tabs_file()).unwrap();
    }

    #[test]
    fn typed_addresses_show_no_password() {
        let (mut s, d) = app("typed", "x");
        for t in ["No-Such-Scheme://bob:s3cret@h/", "smb://bob:s3cret@h/\n*trash:///"] {
            s.dialog = None;
            s.path = TextEdit::new(t);
            s.go_text();
            assert!(!s.path.text.contains("s3cret") && s.path.text.contains("://bob@h/"));
            wait(&mut s);
            let Some(Dialog::Message(_, m)) = &s.dialog else { panic!() };
            assert!(m.contains("://bob@h/") && !m.contains("s3cret") && !m.contains("No-Such-Scheme"));
            assert_eq!((s.tabs.len(), s.dir()), (1, Some(d.clone())));
        }
        // The name is known when it asks again.
        s.dialog = None;
        s.handle(Msg::Opened(0, "smb://bob@h/".into(), Err(Failed::Password(true)), Goes::Here));
        assert!(matches!(&s.dialog, Some(Dialog::Login { user, .. }) if user.text == "bob"));
        s.dialog = None;
        s.path = TextEdit::new("RECENT:///");
        s.go_text();
        assert_eq!(s.tab().loc, Loc::Recent);
    }

    #[test]
    fn arguments_are_paths_or_addresses() {
        use std::os::unix::ffi::OsStringExt;
        let (_, d) = app("given", "一.txt a%20b x:y smb: sub/in");
        let odd = d.join(std::ffi::OsString::from_vec(b"\xd6\xd0".to_vec()));
        std::fs::create_dir(&odd).unwrap();
        let place = |a: &str| place(a.as_ref());
        let dir = |p: &Path| Given::Place(Loc::Dir(p.into()), vec![]);
        let file = |p: PathBuf| Given::Place(Loc::Dir(p.parent().unwrap().into()), vec![p]);
        let (at, uri) = (|n: &str| format!("{}/{n}", d.display()), |n: &str| format!("{}/{n}", qingqi::to_uri(&d)));
        assert_eq!([place(&at("sub")), place(&at("sub//")), place(&uri("sub/")), place(&uri("sub").replace("file://", "file://localhost")), place(&uri("sub").replace("file://", "file:"))], [(); 5].map(|()| dir(&d.join("sub"))));
        assert_eq!([place(&at("一.txt")), place(&uri("%E4%B8%80.txt")), place(&uri("一.txt"))], [(); 3].map(|()| file(d.join("一.txt"))));
        assert_eq!(place(&qingqi::to_uri(&odd)), dir(&odd));
        // Only addresses have escapes, and a broken one stays as it is.
        assert_eq!((place(&at("a%20b")), place(&uri("a%2520b"))), (file(d.join("a%20b")), file(d.join("a%20b"))));
        assert_eq!((place(&uri("a%20b")), place(&uri("%zz%4"))), (dir(&d.join("a b")), dir(&d.join("%zz%4"))));
        assert_eq!((place(&at("x:y")), place(&at("gone"))), (file(d.join("x:y")), dir(&d.join("gone"))));
        for a in ["smb://h/g/", "sftp://me@h:22/a%20b", "mtp://HONOR_1/", "network:///", "computer:", "file://elsewhere/x"] { assert_eq!(place(a), Given::Address(a.into())); }
        assert_eq!((place("SMB://H/"), place("Computer:")), (Given::Address("smb://H/".into()), Given::Address("computer:".into())));
        // One that's there in the working folder. Nobody can make one with "//" in it.
        let here = std::env::current_dir().unwrap();
        assert_eq!((place("network:x/y:z"), place("src/a:b")), (Given::Address("network:x/y:z".into()), dir(&here.join("src/a:b"))));
        assert_eq!((place("trash:///"), place("trash:"), place("trash:///gone/x"), place("recent:///")), (Given::Place(Loc::Trash, vec![]), Given::Place(Loc::Trash, vec![]), Given::Place(Loc::Trash, vec![]), Given::Place(Loc::Recent, vec![])));
        let old = qingqi::data_dir().join("Trash/files/an old");
        put(&old.join("x"));
        assert_eq!(place("trash:///an%20old/x"), Given::Place(Loc::Trash, vec![old.clone()]));
        assert_eq!(place("trash:///../../x"), Given::Place(Loc::Trash, vec![]));
        std::fs::remove_dir_all(old).unwrap();
    }

    #[test]
    fn addresses_open_beside_the_other_places() {
        let (one, d) = app("address", "a/x b/x");
        drop(one);
        // Nothing answers to these.
        let (u, v) = ("no-such-scheme://a/", "no-such-scheme://b/");
        let open = |v: Vec<std::ffi::OsString>| App::new(theme::load(), Waker::idle(), None, v);
        let locs = |s: &App| s.tabs.iter().map(|t| t.loc.clone()).collect::<Vec<_>>();
        let (a, b) = (Loc::Dir(d.join("a")), Loc::Dir(d.join("b")));
        let mut s = open(vec![u.into(), d.join("a").into(), v.into(), d.join("b").into()]);
        assert_eq!((locs(&s), s.cur, s.jobs.len()), (vec![a.clone(), b.clone()], 0, 2));
        wait(&mut s);
        // Both failed, and neither hides the other.
        assert!(matches!(s.dialog, Some(Dialog::Message(..))) && s.unsaid.len() == 1);
        assert_eq!(locs(&s), [a.clone(), b.clone()]);
        // They might as well have worked.
        let net = |n: &str| Loc::Net(format!("smb://{n}"));
        for (n, to) in [("1", Goes::Behind), ("2", Goes::Tab)] { s.handle(Msg::Opened(0, String::new(), Ok(net(n)), to)); }
        assert_eq!((locs(&s), s.cur), (vec![a, net("2"), b, net("1")], 1));
        let mut s = open(vec![u.into()]);
        assert_eq!(locs(&s), [Loc::Dir(qingqi::home())]);
        s.handle(Msg::Opened(0, String::new(), Ok(net("1")), Goes::Here));
        assert_eq!(locs(&s), [net("1")]);
    }

    /// A place on a stick with two partitions, there or not.
    fn stick(d: &Path, mounted: bool) -> Place {
        let m = d.join("stick");
        Place { label: "stick".into(), icon: "", target: if mounted { Target::Dir(m.clone()) } else { Target::Device("/dev/no-such1".into()) }, eject: mounted.then(|| "/dev/no-such1".into()), drive: Some(drives::Drive { device: "/dev/no-such".into(), id: "1".into(), mounts: if mounted { vec![m, d.join("other")] } else { vec![] } }) }
    }
    #[test]
    fn places_move_past_hidden_ones() {
        if !alone("state::tests::places_move_past_hidden_ones") { return; }
        let (mut s, _) = app("sorting", "a");
        let f = places::bookmarks_file();
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, "file:///m1\nfile:///m2\nfile:///m3\n").unwrap();
        s.places = places::places(&s.special, &s.prefs.places);
        s.prefs.hide = vec!["computer:///".into(), "recent:///".into(), "file:///m2".into()];
        let says = |v: Vec<Place>| v.iter().map(|p| p.label.clone()).skip_while(|l| l != "计算机").filter(|l| !l.starts_with("bowu")).collect::<Vec<_>>().join(" ");
        assert_eq!(says(s.places.clone()), "计算机 最近访问 回收站 m1 m2 m3");
        let id = |s: &App, l: &str| { let v = s.shown_places(); let i = v.iter().position(|p| p.label == l).unwrap(); (places::ids(&v)[i].clone(), i) };
        // Where it is, on either side, nothing is written.
        let (trash, at) = id(&s, "回收站");
        for to in [at, at + 1] { s.move_place(&trash, to); }
        assert!(!qingqi::config_dir().join("bowu/places").exists());
        // To the end: home, trash, m1 and m3 are to be seen.
        s.move_place(&trash, at + 3);
        assert_eq!(says(s.places.clone()), "计算机 最近访问 m1 m2 m3 回收站");
        let (m3, i) = id(&s, "m3");
        s.move_place(&m3, i - 1);
        assert_eq!((says(s.places.clone()), std::fs::read_to_string(&f).unwrap().as_str()), ("计算机 m3 最近访问 m1 m2 回收站".into(), "file:///m3\nfile:///m1\nfile:///m2\n"));
        // It can't be written: a word about it, and all as it was.
        std::fs::set_permissions(&f, std::os::unix::fs::PermissionsExt::from_mode(0o400)).unwrap();
        s.move_place(&m3, i + 1);
        assert!(matches!(s.dialog, Some(Dialog::Message(..))) && says(s.places.clone()) == "计算机 m3 最近访问 m1 m2 回收站");
        std::fs::remove_file(&f).unwrap();
        std::fs::remove_file(qingqi::config_dir().join("bowu/places")).unwrap();
    }
    /// Out with the bookmark means out of the sidebar, and back in means back.
    #[test]
    fn a_folder_that_was_a_bookmark_goes_with_it() {
        if !alone("state::tests::a_folder_that_was_a_bookmark_goes_with_it") { return; }
        let (mut s, d) = app("folders", "docs/x other/y");
        let f = places::bookmarks_file();
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        let (docs, other) = (d.join("docs"), d.join("other"));
        s.special = vec![(docs.clone(), "folder-documents", "folder-documents-symbolic")];
        let seen = |s: &mut App| { s.places = places::places(&s.special, &s.prefs.places); s.shown_places().iter().filter(|p| matches!(&p.target, Target::Dir(p) if p.starts_with(&d))).map(|p| p.label.clone()).collect::<Vec<_>>().join(" ") };
        std::fs::write(&f, "").unwrap();
        assert_eq!(seen(&mut s), "docs");
        s.bookmark(&other);
        s.bookmark(&docs);
        assert_eq!(seen(&mut s), "other docs");
        for p in [&docs, &other] { s.unbookmark(&qingqi::to_uri(p)); }
        assert_eq!(seen(&mut s), "");
        // Only what would be there anyway is hidden.
        assert!(s.prefs.hide.contains(&qingqi::to_uri(&docs)) && !s.prefs.hide.contains(&qingqi::to_uri(&other)));
        s.bookmark(&docs);
        assert_eq!((seen(&mut s).as_str(), std::fs::read_to_string(&f).unwrap().as_str()), ("docs", ""));
        std::fs::remove_file(&f).unwrap();
        assert_eq!(seen(&mut s), "docs");
        // A slash at the end makes no other folder of it, wherever it is.
        s.special = vec![(d.join("docs/"), "folder-documents", "folder-documents-symbolic")];
        for l in ["", "/", "/"] {
            std::fs::write(&f, format!("{}{l} mine\n", qingqi::to_uri(&docs))).unwrap();
            assert_eq!(seen(&mut s), "mine");
            let key = s.shown_places().iter().find(|p| p.label == "mine").unwrap().key();
            assert!(places::is_bookmark(&key));
            s.unbookmark(&key);
            assert_eq!((seen(&mut s), std::fs::read_to_string(&f).unwrap()), (String::new(), String::new()));
            s.bookmark(&docs);
            assert_eq!(seen(&mut s), "docs");
        }
        // The chooser has another window hear of it.
        let mut w = App::new(s.theme.clone(), s.waker.clone(), None, vec![]);
        w.special = s.special.clone();
        s.choose = Some(Choose::new(crate::request::Request::default()));
        s.prefs = Prefs::load_chooser();
        std::fs::write(&f, format!("{}\n", qingqi::to_uri(&docs))).unwrap();
        s.unbookmark(&qingqi::to_uri(&docs));
        w.handle(Msg::Changed(w.own_watch.unwrap()));
        assert_eq!((seen(&mut s), seen(&mut w)), (String::new(), String::new()));
        assert!(Prefs::load().hide.contains(&qingqi::to_uri(&docs)));
        w.bookmark(&docs);
        s.handle(Msg::Changed(s.own_watch.unwrap()));
        assert_eq!((seen(&mut s), seen(&mut w)), ("docs".into(), "docs".into()));
        std::fs::remove_file(&f).unwrap();
    }
    #[test]
    fn menus_of_places() {
        let says = |p: &Place| crate::menu::place(p).iter().map(|i| match i { crate::menu::Item::Do { label, .. } => label.as_str(), _ => "|" }.to_owned()).collect::<Vec<_>>().join(" ").replace("打开 在新标签页中打开 在新窗口中打开 | ", "");
        let d = Path::new("/run/media/me");
        assert_eq!(says(&stick(d, true)), "卸载 安全移除 | 在侧栏隐藏 | 属性…");
        assert_eq!(says(&stick(d, false)), "挂载 安全移除 | 在侧栏隐藏");
        assert_eq!(says(&Place { drive: None, ..stick(d, true) }), "卸载 | 在侧栏隐藏 | 属性…");
        let plain = |target| Place { label: "x".into(), icon: "", target, eject: None, drive: None };
        assert_eq!(says(&plain(Target::Dir("/none".into()))), "在侧栏隐藏 | 属性…");
        assert_eq!(says(&plain(Target::Trash)), "清空回收站… | 在侧栏隐藏");
        assert_eq!(says(&plain(Target::Remote("network:///".into()))), "在侧栏隐藏");
        // A chooser opens no windows and unmounts nothing.
        let (mut s, _) = app("place-chooser", "a");
        s.choose = Some(Choose::new(crate::request::Request::read("open\n")));
        s.open_menu(0.0, 0.0, crate::menu::place(&stick(d, true)));
        assert_eq!(s.menu.as_ref().unwrap().items.iter().filter_map(|i| match i { crate::menu::Item::Do { label, .. } => Some(label.as_str()), _ => None }).collect::<Vec<_>>(), ["打开", "属性…"]);
    }
    #[test]
    fn a_drive_is_left_before_it_goes() {
        let (mut s, d) = app("leave", "stick/in/x other/y home/z");
        let p = stick(&d, true);
        // Not while something is copied there.
        let (id, _) = s.job_for("正在复制", &[d.join("home/z")]);
        s.jobs.last_mut().unwrap().on.push(d.join("other/z"));
        s.eject(&p, true);
        assert!(matches!(&s.dialog, Some(Dialog::Message(t, b)) if t == "移除失败" && b == "“stick”正在使用") && s.leaving.is_empty());
        (s.dialog, s.jobs) = (None, vec![]);
        s.end_job(id, vec![]);
        s.go(Loc::Dir(d.join("stick/in")));
        s.open_tab(Loc::Dir(d.join("home")));
        s.open_tab(Loc::Dir(d.join("other")));
        // Pressed twice, and one part of it as well.
        for out in [true, true, false] { s.eject(&p, out); }
        assert_eq!((s.jobs.len(), s.leaving.len()), (1, 1));
        assert_eq!(s.tabs.iter().map(|t| t.loc.clone()).collect::<Vec<_>>(), [Loc::Dir(qingqi::home()), Loc::Dir(d.join("home")), Loc::Dir(qingqi::home())]);
        assert!(s.is_leaving(&d.join("stick/in/x")) && !s.is_leaving(&d.join("home")));
        // There's no such drive. What's typed in meanwhile stays.
        s.dialog = Some(Dialog::NewDir(TextEdit::new("x")));
        wait(&mut s);
        assert!(s.leaving.is_empty() && matches!(s.dialog, Some(Dialog::NewDir(_))) && matches!(s.unsaid.pop_front(), Some(Msg::Error(t, b)) if t == "移除失败" && !b.is_empty()));
    }

    #[test]
    fn a_drive_is_cancelled_only_in_time() {
        let (mut s, d) = app("cancel", "stick/x");
        s.eject(&stick(&d, true), true);
        let (id, p) = (s.jobs[0].id, s.jobs[0].progress.clone());
        // It's being turned off.
        p.settled.store(true, SeqCst);
        s.cancel_job(id);
        assert!(!p.cancel.load(SeqCst) && s.jobs[0].label == "正在移除" && s.jobs[0].stops);
        p.settled.store(false, SeqCst);
        s.cancel_job(id);
        assert!(p.cancel.load(SeqCst) && s.jobs[0].label == "正在取消" && !s.jobs[0].stops);
        wait(&mut s);
        assert!(s.jobs.is_empty());
    }

    #[test]
    fn free_space_is_told_of_a_single_folder() {
        let (mut s, d) = app("room", "in/x y");
        let of = |s: &mut App, v: &[&str]| { s.properties(v.iter().map(|n| Entry::read(d.join(n)).unwrap()).collect()); match &s.dialog { Some(Dialog::Properties { free, stop, .. }) => (*free, stop.clone()), _ => panic!() } };
        assert_eq!((of(&mut s, &["y"]).0, of(&mut s, &["in", "y"]).0), (None, None));
        let (free, stop) = of(&mut s, &["in"]);
        assert_eq!(free, Some(None));
        let free = |s: &App| match &s.dialog { Some(Dialog::Properties { free, .. }) => *free, _ => panic!() };
        // Another dialog's answer isn't for this one.
        s.handle(Msg::Free(Some((7, None)), Arc::default()));
        assert_eq!(free(&s), Some(None));
        s.handle(Msg::Free(Some((7, None)), stop.clone()));
        assert_eq!(free(&s), Some(Some((7, None))));
        s.handle(Msg::Free(None, stop));
        assert_eq!(free(&s), None);
        s.go(Loc::Trash);
        assert_eq!(of(&mut s, &["in"]).0, None);
    }

    #[test]
    fn a_menu_beside_the_files_is_about_one_thing() {
        let (mut s, d) = app("beside", "up/a up/b up/here/x up/here/y up/here/in/z");
        let (up, here) = (d.join("up"), d.join("up/here"));
        s.ui.left = Some([0.0, 0.0, 200.0, 400.0]);
        s.go(Loc::Dir(here.clone()));
        wait(&mut s);
        let row = |s: &App, n: &str| (0..9).filter_map(|i| s.row_beside(&Act::Above(i))).find(|e| e.name == n).unwrap();
        // As `menu::run` does it.
        let with = |s: &mut App, n: &str, f: &dyn Fn(&mut App)| { let e = row(s, n); s.menu_beside(0.0, 0.0, e); assert!(s.take_aim()); f(s); (s.aim, s.beside, s.menu) = (None, false, None); wait(s); };
        s.tab_mut().selected.insert(here.join("x"));
        on_only(&mut s, &here.join("y"));
        // Opening it moves nothing, and lights that row.
        let e = row(&s, "a");
        s.menu_beside(0.0, 0.0, e);
        assert_eq!((under(&s), marks(&s), s.dir().unwrap()), ("y".into(), vec!["x".into()], here.clone()));
        assert!(s.lit_beside(&up.join("a")).drop && !s.lit_beside(&up.join("b")).drop && !s.beside);
        assert_eq!(s.chosen_paths(), [here.join("x")]);
        s.menu = None;
        with(&mut s, "a", &|s| { assert_eq!((s.chosen_paths(), s.place_for()), (vec![up.join("a")], Some(up.clone()))); s.rename_dialog(); });
        assert!(matches!(&s.dialog, Some(Dialog::Rename(p, _)) if *p == up.join("a")));
        s.cancel();
        with(&mut s, "a", &|s| s.archive_dialog());
        assert!(matches!(&s.dialog, Some(Dialog::Archive { paths, .. }) if *paths == [up.join("a")]) && s.place.as_ref() == Some(&up));
        s.cancel();
        with(&mut s, "a", &|s| { let v = s.chosen_paths(); s.duplicate(v); });
        assert_eq!((names(&up).len(), names(&here).len()), (4, 3));
        with(&mut s, "b", &|s| s.trash());
        assert!(!up.join("b").exists());
        assert_eq!((names(&here), marks(&s), under(&s)), (vec!["in".into(), "x".into(), "y".into()], vec!["x".to_owned()], "y".into()));
        s.undo(true);
        wait(&mut s);
        assert!(up.join("b").exists());
        // A marked one is about all marks, as in the middle.
        s.tab_mut().away.push(Entry::read(up.join("b")).unwrap());
        s.menu_beside(0.0, 0.0, Entry::read(up.join("b")).unwrap());
        assert_eq!(s.menu.as_ref().unwrap().on.as_ref().map(Vec::len), Some(2));
        s.menu = None;
        s.tab_mut().clear_marks();
        // The open folder itself, with another name: everything goes on in there.
        s.dialog = Some(Dialog::Rename(here.clone(), TextEdit::new("there")));
        s.confirm();
        wait(&mut s);
        let there = up.join("there");
        assert_eq!((s.dir().unwrap(), under(&s), s.tab().entries.len()), (there.clone(), "y".into(), 3));
        s.undo(true);
        wait(&mut s);
        assert_eq!((s.dir().unwrap(), under(&s)), (here.clone(), "y".into()));
        // And in the trash: one can't stay in there.
        s.look_above();
        wait(&mut s);
        with(&mut s, "here", &|s| s.trash());
        assert_eq!((s.dir().unwrap(), here.exists()), (up, false));
        // What's inside something in the trash can't be restored or deleted alone.
        s.go(Loc::Trash);
        wait(&mut s);
        let e = Entry::read(d.clone()).unwrap();
        s.menu_beside(0.0, 0.0, e);
        assert_eq!(s.menu.as_ref().unwrap().items.len(), 1);
    }
    /// The cursor alone, with the marks as they are.
    fn on_only(s: &mut App, p: &Path) { s.tab_mut().cursor = Some(p.into()); s.want_row = None; }

    #[test]
    fn the_folder_on_screen_may_vanish() {
        let (mut s, d) = app("vanish", "only/new/x");
        let (only, new) = (d.join("only"), d.join("only/new"));
        s.go(Loc::Dir(new.clone()));
        wait(&mut s);
        std::fs::remove_dir_all(&new).unwrap();
        s.above.stale = true;
        reload(&mut s);
        while s.above.stale { std::thread::sleep(Duration::from_millis(5)); s.look_above(); }
        wait(&mut s);
        // Nothing is left in the one above, and none of its rows either.
        assert_eq!(s.above.total(), 12.0);
        s.press_above(0);
        s.climb();
        wait(&mut s);
        assert_eq!((s.dir().unwrap(), under(&s)), (only, "".into()));
    }

    #[test]
    fn a_link_shows_what_it_leads_to_by_now() {
        let (mut s, d) = app("latest", "a.png b.png");
        let d = d.canonicalize().unwrap();
        // Both from the same moment, as from one package.
        let when = std::time::SystemTime::now() - Duration::from_secs(3600);
        std::fs::write(d.join("b.png"), "longer than the other one, whatever that says of itself, as it has only its own path in it").unwrap();
        for f in ["a.png", "b.png"] { std::fs::File::open(d.join(f)).unwrap().set_modified(when).unwrap(); }
        let turn = |s: &mut App, to: &str| { std::fs::remove_file(d.join("latest")).ok(); std::os::unix::fs::symlink(to, d.join("latest")).unwrap(); reload(s); };
        let made = |s: &mut App| {
            let e = s.shown().find(|e| e.name == "latest").unwrap().clone();
            assert_eq!(e.mime, "image/png");
            let end = Instant::now() + Duration::from_secs(5);
            loop {
                s.thumb(&e, 40.0, Turn::Now);
                if let Some((_, Thumb::File(f))) = s.thumbs.borrow().get(&e.path) { return f.clone(); }
                let m = s.rx.recv_timeout(end.saturating_duration_since(Instant::now())).expect("it takes too long");
                s.handle(m);
            }
        };
        turn(&mut s, "a.png");
        assert_eq!(made(&mut s), d.join("a.png"));
        turn(&mut s, "b.png");
        assert_eq!(made(&mut s), d.join("b.png"));
        assert_eq!((itself(&d.join("latest")), itself(&d.join("gone"))), (d.join("b.png"), d.join("gone")));
    }

    #[test]
    fn an_appimage_opens_with_its_program() {
        use std::os::unix::fs::PermissionsExt;
        let (mut s, d) = app("appimage", "a.AppImage b.AppImage tool");
        std::fs::write(d.join("tool"), b"\x7fELF\0").unwrap();
        for (n, x) in [("a.AppImage", 0o755), ("b.AppImage", 0o644), ("tool", 0o755)] {
            std::fs::set_permissions(d.join(n), std::fs::Permissions::from_mode(x)).unwrap();
        }
        s.load(true);
        wait(&mut s);
        let e = |s: &App, n: &str| s.shown().find(|e| e.name == n).unwrap().clone();
        s.apps = Arc::default();
        assert_eq!(e(&s, "a.AppImage").mime, "application/vnd.appimage");
        assert_eq!(["a.AppImage", "b.AppImage", "tool"].map(|n| s.runs(&e(&s, n))), [true, false, true]);
        let one = |m: &str| Program { id: "x.desktop".into(), name: "x".into(), icon: String::new(), file: PathBuf::new(), mimes: vec![m.into()] };
        s.apps = Arc::new(vec![one("application/vnd.appimage"), one("application/x-executable")]);
        assert_eq!(["a.AppImage", "b.AppImage", "tool"].map(|n| s.runs(&e(&s, n))), [false, false, true]);
    }
    #[test]
    fn a_menu_opens_with_nothing_lit() {
        let (mut s, d) = app("unlit", "a c");
        on(&mut s, d.join("a"));
        menu(&mut s);
        // The keys were on an entry when it was closed.
        s.ui.hot = "item-true-5".into();
        s.menu = None;
        on(&mut s, d.join("c"));
        menu(&mut s);
        assert!(s.menu.is_some() && s.ui.hot.is_empty());
    }

    #[test]
    fn a_menu_stays_with_its_files() {
        let (mut s, d) = app("menu", "a b c");
        on(&mut s, d.join("b"));
        menu(&mut s);
        std::fs::rename(d.join("b"), d.join("done")).unwrap();
        reload(&mut s);
        // The cursor went to a neighbour, which the menu isn't about.
        assert_eq!(under(&s), "c");
        assert!(!s.take_aim() && s.menu.is_none() && s.aim.is_none());
        // Of several, those that are left count, whatever is under the cursor by then.
        for f in ["a", "c"] { s.tab_mut().selected.insert(d.join(f)); }
        menu(&mut s);
        std::fs::remove_file(d.join("a")).unwrap();
        s.tab_mut().clear_marks();
        reload(&mut s);
        on(&mut s, d.join("done"));
        assert!(s.take_aim());
        s.trash();
        s.aim = None;
        wait(&mut s);
        assert_eq!(names(&d), ["done"]);
    }

    #[test]
    fn replacing_spares_what_the_same_transfer_brings() {
        for (kind, folders) in [(Kind::Copy, false), (Kind::Move, false), (Kind::Copy, true), (Kind::Move, true)] {
            let f = if folders { "x/f" } else { "x" };
            let (mut s, d) = app(&format!("replace-{kind:?}-{folders}"), &format!("a/{f} b/{f} c/{f}"));
            let old = |p: &str| std::fs::read_to_string(d.join(p)).ok().map(|t| t.strip_prefix(d.to_str().unwrap()).unwrap()[1..2].to_owned());
            let new = if folders { "c/x (1)/f" } else { "c/x (1)" };
            s.start(kind, vec![d.join("a/x"), d.join("b/x")], d.join("c"), Conflict::Replace);
            wait(&mut s);
            assert!(s.dialog.is_none());
            assert_eq!((old(&format!("c/{f}")).unwrap(), old(new).unwrap()), ("a".into(), "b".into()));
            assert_eq!(names(&d.join("a")).len(), (kind == Kind::Copy) as usize);
            s.undo(true);
            wait(&mut s);
            assert!(s.dialog.is_none());
            for n in ["a", "b", "c"] { assert_eq!((old(&format!("{n}/{f}")).unwrap(), names(&d.join(n)).len()), (n.into(), 1)); }
            s.undo(false);
            wait(&mut s);
            assert!(s.dialog.is_none());
            assert_eq!((old(&format!("c/{f}")).unwrap(), old(new).unwrap()), ("a".into(), "b".into()));
        }
        // One that's to be handled itself isn't thrown away for another.
        let (_, d) = app("replace-own", "a/x c/x");
        let r = ops::transfer(Kind::Move, &[d.join("a/x"), d.join("c/x")], &d.join("c"), Conflict::Replace, &Progress::default());
        assert!(r.replaced.is_empty() && r.errors.is_empty(), "{:?}", r.errors);
        assert_eq!(std::fs::read_to_string(d.join("c/x")).unwrap(), d.join("c/x").to_str().unwrap());
    }

    #[test]
    fn moves_are_taken_back_together() {
        let (_, d) = app("back", "a/1 b/1 to/1");
        let at = |n: &str| d.join(n);
        for (f, s) in [("a/x", "1"), ("a/x (1)", "2"), ("b/x", "3")] { std::fs::write(at(f), s).unwrap(); }
        let all = ["a/x", "a/x (1)", "b/x"].map(at);
        let r = ops::transfer(Kind::Move, &all, &at("to"), Conflict::KeepBoth, &Progress::default());
        assert!(r.errors.is_empty() && !at("a/x").exists());
        let p = Progress::default();
        let u = Undo::Move(r.made);
        let Undo::Move(again) = u.back(&p, &mut vec![]) else { panic!() };
        assert_eq!((again.len(), names(&at("to")).len()), (3, 1));
        assert_eq!(all.map(|f| std::fs::read_to_string(f).unwrap()), ["1", "2", "3"]);
        // All of it is counted from the start.
        let p = Progress::default();
        ops::plan(&[at("a"), at("b")], &p);
        let all = p.total.load(Relaxed);
        for f in ["a/x", "b/x"] { ops::transfer(Kind::Copy, &[at(f)], &at("to"), Conflict::KeepBoth, &p); assert_eq!(p.total.load(Relaxed), all); }
        assert_eq!(p.done.load(Relaxed), 2);
    }

    #[test]
    fn marks_never_move_to_other_files() {
        let (mut s, d) = app("batch", "in/2.jpg in/3.jpg z");
        s.go(Loc::Dir(d.join("in")));
        wait(&mut s);
        s.select_all();
        s.go(Loc::Dir(d.clone()));
        wait(&mut s);
        assert_eq!(marks(&s), ["2.jpg", "3.jpg"]);
        // Another tab has its own mark on a name that's about to change hands.
        s.open_tab(Loc::Dir(d.join("in")));
        wait(&mut s);
        s.tab_mut().selected.insert(d.join("in/2.jpg"));
        s.switch(0);
        s.batch([2, 3].map(|n| d.join(format!("in/{n}.jpg"))).into(), vec!["1.jpg".into(), "2.jpg".into()]);
        wait(&mut s);
        assert_eq!((names(&d.join("in")), marks(&s)), (vec!["1.jpg".into(), "2.jpg".into()], vec![]));
        assert!(s.tabs[1].selected.is_empty());
        // Back and forth the names change hands again.
        for back in [true, false] {
            s.tab_mut().clear_marks();
            s.tab_mut().away = [d.join("in/2.jpg"), d.join("z")].map(|p| Entry::read(p).unwrap()).into();
            s.undo(back);
            assert_eq!(marks(&s), ["z"]);
            wait(&mut s);
            assert_eq!(marks(&s), ["z"]);
        }
        // One alone.
        s.dialog = Some(Dialog::Rename(d.join("z"), TextEdit::new("y")));
        s.confirm();
        wait(&mut s);
        put(&d.join("z"));
        reload(&mut s);
        assert_eq!((marks(&s), under(&s)), (vec![], "y".to_owned()));
    }

    #[test]
    fn a_finished_job_leaves_a_moved_cursor_alone() {
        let (mut s, d) = app("jobs", "a b c from/new from/other");
        on(&mut s, d.join("a"));
        s.start(Kind::Copy, vec![d.join("from/new")], d.clone(), Conflict::KeepBoth);
        wait(&mut s);
        assert_eq!(under(&s), "new");
        s.start(Kind::Copy, vec![d.join("from/other")], d.clone(), Conflict::KeepBoth);
        s.step(-1, false);
        assert_eq!(under(&s), "c");
        wait(&mut s);
        assert!(d.join("other").exists());
        assert_eq!(under(&s), "c");
        // Trashing moves it on as well, and the next "d" is for what it's on then.
        std::fs::remove_file(d.join("other")).unwrap();
        reload(&mut s);
        s.start(Kind::Copy, vec![d.join("from/other")], d.clone(), Conflict::KeepBoth);
        s.step(-1, false);
        s.step(1, false);
        s.jobs[0].since = s.stepped;
        s.trash();
        assert_eq!(under(&s), "new");
        wait(&mut s);
        assert_eq!((under(&s), d.join("c").exists(), d.join("other").exists()), ("new".into(), false, true));
        s.undo(true);
        wait(&mut s);
        on(&mut s, d.join("c"));
        // Nor when it moves between the end of the job and the new list.
        s.reveal(vec![d.join("a")], s.stepped);
        s.step(-1, false);
        reload(&mut s);
        assert_eq!(under(&s), "b");
    }

    #[test]
    fn a_plain_click_counts_for_the_next_with_ctrl() {
        let (mut s, d) = app("click", "a b c");
        on(&mut s, d.join("a"));
        assert!(marks(&s).is_empty());
        s.click(&d.join("b"), true, false);
        assert_eq!(marks(&s), ["a", "b"]);
        s.click(&d.join("a"), true, false);
        assert_eq!(marks(&s), ["b"]);
        // The same one again is just marked.
        on(&mut s, d.join("a"));
        s.click(&d.join("a"), true, false);
        assert_eq!(marks(&s), ["a"]);
        s.click(&d.join("a"), true, false);
        assert!(marks(&s).is_empty());
        // Where the keys put the cursor doesn't count.
        on(&mut s, d.join("a"));
        s.step(1, false);
        s.click(&d.join("c"), true, false);
        assert_eq!(marks(&s), ["c"]);
    }

    #[test]
    fn a_big_folder_gets_its_cursor_back() {
        let (mut s, d) = app("big", "big/f0");
        for i in 0..700 { std::fs::write(d.join(format!("big/f{i}")), "").unwrap(); }
        s.go(Loc::Dir(d.join("big")));
        wait(&mut s);
        on(&mut s, d.join("big/f690"));
        s.climb();
        wait(&mut s);
        // What the preview has of it doesn't reach that far.
        s.kept.clear();
        let e = s.tab().under_cursor().unwrap().clone();
        let part = bowu_core::peek::folder(&d.join("big"), SortBy::Name, false, false, crate::preview::MOST, &AtomicBool::new(false)).unwrap().unwrap();
        s.preview.seed(e, part);
        let (p, r) = s.tab().memory[&Loc::Dir(d.join("big"))].clone();
        let t = s.tab_mut();
        (t.loc, t.cursor, t.row, t.loading, t.serial) = (Loc::Dir(d.join("big")), Some(p), r, true, u64::MAX);
        t.entries.clear(); t.shown.clear();
        s.seed();
        assert_eq!((s.tab().shown.len(), s.chosen().len()), (crate::preview::MOST, 0));
        s.step(1, false);
        reload(&mut s);
        assert_eq!((under(&s), s.tab().cursor_row() == s.want_row), ("f690".into(), true));
    }

    #[test]
    fn the_end_is_that_of_the_whole_folder() {
        let (mut s, d) = app("end", "f1 f2 f3 f4 f5");
        let part = |s: &mut App| { s.load(false); let t = s.tab_mut(); t.partial = true; t.entries.truncate(3); t.shown.truncate(3); s.arrange(0); };
        on(&mut s, d.join("f1"));
        part(&mut s);
        s.step(isize::MAX, false);
        assert_eq!(under(&s), "f3");
        on(&mut s, d.join("f1"));
        s.to_end(false);
        // Not the last of those known so far.
        assert!(s.chosen().is_empty() && under(&s).is_empty());
        s.trash();
        s.arrange(0);
        assert!(s.jobs.is_empty() && under(&s).is_empty());
        wait(&mut s);
        assert_eq!((under(&s), s.want_row), ("f5".into(), Some(4)));
        // Any other move is from where it was, and the end is forgotten.
        on(&mut s, d.join("f1"));
        part(&mut s);
        s.to_end(false);
        s.step(1, false);
        assert_eq!(under(&s), "f2");
        wait(&mut s);
        assert_eq!(under(&s), "f2");
    }

    #[test]
    fn a_cursor_in_sight_stays_there() {
        let (mut s, d) = app("height", "a b c d e f g h");
        on(&mut s, d.join("g"));
        let mut after = |scroll: f32, old: f32| { (s.ui.scroll, s.want_row) = (scroll, None); s.resized(old); s.want_row };
        // Its row is from 186 to 216.
        assert_eq!([after(0.0, 300.0), after(0.0, 180.0), after(200.0, 60.0), after(230.0, 60.0)], [Some(6), None, Some(6), None]);
    }

    #[test]
    fn replacing_knows_files_behind_links() {
        for (kind, folders, turned) in [Kind::Copy, Kind::Move].into_iter().flat_map(|k| [(k, false, false), (k, false, true), (k, true, false), (k, true, true)]) {
            // Either the very file in the way comes through the link, or one inside the folder in the way.
            let f = if folders { "x/y" } else { "x" };
            let (mut s, d) = app(&format!("linked-{kind:?}-{folders}-{turned}"), &format!("a/{f} c/{f}"));
            std::os::unix::fs::symlink("c", d.join("link")).unwrap();
            let read = |p: &str| std::fs::read_to_string(d.join(p)).ok().map(|t| t.strip_prefix(d.to_str().unwrap()).unwrap().to_owned());
            let mut v = vec![d.join("a/x"), d.join("link").join(f)];
            if turned { v.reverse(); }
            s.start(kind, v, d.join("c"), Conflict::Replace);
            wait(&mut s);
            assert!(s.dialog.is_none());
            // Nothing went to the trash, and both are there.
            let own = if !folders { "c/x" } else if kind == Kind::Copy { "c/x/y" } else { "c/y" };
            assert_eq!(read(own).unwrap(), format!("/c/{f}"));
            assert_eq!(read(if folders { "c/x (1)/y" } else { "c/x (1)" }).unwrap(), format!("/a/{f}"));
            s.undo(true);
            wait(&mut s);
            assert!(s.dialog.is_none());
            assert_eq!((read(&format!("a/{f}")).unwrap(), read(&format!("c/{f}")).unwrap()), (format!("/a/{f}"), format!("/c/{f}")));
            assert_eq!(names(&d.join("c")), ["x"]);
        }
    }

    #[test]
    fn duplicates_are_one_step() {
        let (mut s, d) = app("twice", "a/x b/y");
        s.duplicate(vec![d.join("a/x"), d.join("b/y")]);
        wait(&mut s);
        assert_eq!((names(&d.join("a")).len(), names(&d.join("b")).len(), s.undo.len()), (2, 2, 1));
        s.undo(true);
        wait(&mut s);
        assert_eq!((names(&d.join("a")), names(&d.join("b"))), (vec!["x".to_owned()], vec!["y".to_owned()]));
    }

    #[test]
    fn search_results_follow_a_rename() {
        let (mut s, d) = app("search", "a-hit in/hit other");
        s.tab_mut().search = Some(TextEdit::new("hit"));
        s.search();
        wait(&mut s);
        on(&mut s, d.join("in/hit"));
        s.dialog = Some(Dialog::Rename(d.join("in/hit"), TextEdit::new("gone")));
        s.confirm();
        wait(&mut s);
        assert_eq!((under(&s), s.tab().shown.len()), ("gone".into(), 2));
        s.undo(true);
        wait(&mut s);
        assert_eq!((under(&s), s.tab().shown.len(), d.join("in/hit").exists()), ("hit".into(), 2, true));
    }

    #[test]
    fn old_listings_are_bounded() {
        let (mut s, d) = app("kept", "x");
        let e = Entry::read(d.join("x")).unwrap();
        for i in 0..4 { s.go(Loc::Dir(d.join(i.to_string()))); wait(&mut s); s.tab_mut().error = None; s.tab_mut().entries = vec![e.clone(); 25_000]; }
        s.go(Loc::Dir(d));
        assert!(!s.kept.is_empty() && s.kept.iter().map(|k| k.1.len()).sum::<usize>() <= 60_000);
        s.set_view(View::List);
        s.look_above();
        assert!(s.kept.is_empty());
    }

    #[test]
    fn a_folder_keeps_an_order_of_its_own() {
        let (mut s, d) = app("own-order", "up/one/a up/one/bb up/one/in/a up/one/in/bb up/two/a up/two/bb");
        let (up, one, two) = (d.join("up"), d.join("up/one"), d.join("up/two"));
        for f in [&one, &one.join("in"), &two] { std::fs::write(f.join("bb"), [0; 5000]).unwrap(); }
        let there = |s: &App| s.tab().shown.iter().map(|&i| s.tab().entries[i].name.clone()).filter(|n| n != "in").collect::<String>();
        let at = |s: &mut App, p: &Path| { s.go(Loc::Dir(p.into())); wait(s); there(s) };
        assert_eq!(at(&mut s, &one), "abb");
        let o = s.order();
        s.keep_order(&one, Some(o));
        s.set_order((SortBy::Size, true));
        assert_eq!((there(&s), s.order(), s.prefs.sort, s.prefs.desc), ("bba".into(), (SortBy::Size, true), SortBy::Name, false));
        // Neither the one in it nor the one beside it.
        for p in [&one.join("in"), &two] { assert_eq!(at(&mut s, p), "abb"); }
        // The general one doesn't touch it, and columns each have theirs.
        s.set_order((SortBy::Name, true));
        assert_eq!((there(&s), at(&mut s, &one)), ("bba".into(), "bba".into()));
        s.set_order((SortBy::Size, false));
        assert_eq!((there(&s), (0..).map_while(|i| s.row_beside(&Act::Above(i))).map(|e| e.name).collect::<String>()), ("abb".into(), "twoone".into()));
        assert_eq!(at(&mut s, &two), "bba");
        s.look_above();
        // What a search finds is from many folders.
        at(&mut s, &one);
        crate::keys::start_search(&mut s);
        assert_eq!(s.ordered_dir(), Some(one.clone()));
        s.tab_mut().search = Some(TextEdit::new("b"));
        assert_eq!((s.ordered_dir(), s.order()), (None, (SortBy::Name, true)));
        s.tab_mut().search = None;
        // Its name changes, that of the one above, and all of it back.
        s.tab_mut().selected.clear();
        std::fs::rename(&one, up.join("three")).unwrap();
        s.renamed(vec![(one.clone(), up.join("three"))]);
        wait(&mut s);
        assert_eq!((s.dir(), s.orders.of(&up.join("three")), s.orders.of(&one)), (Some(up.join("three")), Some((SortBy::Size, false)), None));
        s.undo(true);
        wait(&mut s);
        assert_eq!((s.dir(), s.orders.of(&one)), (Some(one.clone()), Some((SortBy::Size, false))));
        std::fs::create_dir(d.join("to")).unwrap();
        s.transfer(Kind::Move, vec![up.clone()], d.join("to"));
        wait(&mut s);
        let new = d.join("to/up/one");
        assert_eq!((s.dir(), s.orders.of(&new)), (Some(new.clone()), Some((SortBy::Size, false))));
        // Another window has had it follow the general one again.
        Orders::default().set(&new, None).unwrap();
        s.handle(Msg::Changed(s.own_watch.unwrap()));
        assert_eq!((there(&s), s.order()), ("bba".into(), (SortBy::Name, true)));
        for l in [Loc::Trash, Loc::Recent] { s.go(l); wait(&mut s); assert!(s.ordered_dir().is_none()); }
        s.choose = Some(Choose::new(crate::request::Request::default()));
        assert!(s.allows(&crate::menu::Cmd::OwnOrder(new)));
        // The search takes the keyboard from the name, and gives it back.
        s.choose = Some(Choose::new(crate::request::Request { kind: crate::request::Kind::Save, name: "a.txt".into(), ..Default::default() }));
        let typed = |s: &App| s.choose.as_ref().unwrap().name.focused;
        for on in [true, false] {
            s.choose.as_mut().unwrap().name.focused = on;
            crate::keys::start_search(&mut s);
            crate::keys::start_search(&mut s);
            assert!(!typed(&s));
            crate::keys::stop_search(&mut s);
            assert_eq!(typed(&s), on);
        }
    }
    #[test]
    fn the_order_is_ticked_in_the_open_menu() {
        use crate::menu::{Cmd, Item, main, stays};
        let (mut s, d) = app("ticks", "a b");
        fn ticked(s: &App) -> String {
            let m = s.menu.as_ref().unwrap();
            m.list(false).iter().filter_map(|i| match i { Item::Do { label, icon, .. } if !icon.is_empty() => Some(label.as_str()), _ => None }).collect::<Vec<_>>().join(" ")
        }
        for chooses in [false, true] {
            if chooses { s.choose = Some(Choose::new(crate::request::Request::default())); }
            let v = main(&s);
            s.open_menu(0.0, 0.0, v);
            let m = s.menu.as_mut().unwrap();
            m.sub = m.items.iter().position(|i| matches!(i, Item::Sub { label, .. } if label == "排列"));
            let was = (m.id, m.at, m.sub, m.items.len(), m.list(false).len());
            assert!(m.list(false).iter().all(|i| match i { Item::Do { cmd, .. } => stays(cmd) == !matches!(cmd, Cmd::Sort(_)), _ => true }));
            assert_eq!(ticked(&s), "名称");
            s.keep_order(&d, Some((SortBy::Name, false)));
            assert_eq!(ticked(&s), "名称 仅应用于此文件夹");
            s.set_order((SortBy::Name, true));
            assert_eq!(ticked(&s), "名称 倒序 仅应用于此文件夹");
            // Another window says otherwise, and then that it follows the general one.
            for (o, now) in [(Some((SortBy::Size, false)), "大小 仅应用于此文件夹"), (None, "名称")] {
                Orders::default().set(&d, o).unwrap();
                s.handle(Msg::Changed(s.own_watch.unwrap()));
                assert_eq!(ticked(&s), now);
            }
            let m = s.menu.as_ref().unwrap();
            assert_eq!((m.id, m.at, m.sub, m.items.len(), m.list(false).len()), was);
            s.menu = None;
        }
    }
    #[test]
    fn batch_rename_keeps_endings_and_counts() {
        let v: Vec<PathBuf> = ["/x/one.jpg", "/x/two.jpg", "/x/.rc"].map(PathBuf::from).into();
        assert_eq!(batch_names(&v, "", ""), ["one.jpg", "two.jpg", ".rc"]);
        assert_eq!(batch_names(&v, "", "照片 {n}-{name}"), ["照片 1-one.jpg", "照片 2-two.jpg", "照片 3-.rc"]);
        assert_eq!(batch_names(&v, "o", "0"), ["0ne.jpg", "tw0.jpg", ".rc"]);
    }

    #[test]
    fn presses_dont_go_through() {
        let (mut s, _) = app("through", "a");
        s.tab_mut().shown.clear();
        s.band = Some([0.0; 4]);
        s.drop_on = Some("x".into());
        assert!(!s.open_quick() && s.band.is_some());
        s.load(true);
        wait(&mut s);
        (s.band, s.drop_on) = (Some([0.0; 4]), Some("x".into()));
        assert!(s.open_quick() && s.band.is_none() && s.drop_on.is_none());
    }

    #[test]
    fn the_window_is_called_like_its_tab() {
        let (mut s, d) = app("called", "a");
        std::fs::create_dir_all(d.join("下载")).unwrap();
        s.go(Loc::Dir(d.join("下载")));
        assert_eq!(s.title().as_deref(), Some("下载"));
        s.open_tab(Loc::Trash);
        s.switch(0);
        s.switch(1);
        assert_eq!(s.title().as_deref(), Some(tr("Trash", "回收站")));
        s.switch(0);
        std::fs::rename(d.join("下载"), d.join("new")).unwrap();
        s.renamed(vec![(d.join("下载"), d.join("new"))]);
        assert_eq!((s.title().as_deref(), s.tabs[0].loc.title()), (Some("new"), "new".into()));
        s.go(Loc::Dir("/".into()));
        assert_eq!(s.title().as_deref(), Some(tr("File system", "文件系统")));
        // The program asking says what this one is called.
        s.choose = Some(Choose::new(Default::default()));
        assert_eq!(s.title(), None);
        std::fs::remove_dir_all(&d).ok();
    }

    /// Files without a program are asked about one kind after the other, whether the user chooses or not.
    #[test]
    fn each_kind_is_asked_about() {
        let (mut s, d) = app("kinds", "a.zip");
        let (zip, docx, odt) = (of_name("a.zip"), of_name("a.docx"), of_name("a.odt"));
        s.handle(Msg::Choose(docx, vec!["a.docx".into()]));
        s.handle(Msg::Choose(odt, vec!["a.odt".into()]));
        s.handle(Msg::Error("title".into(), "body".into()));
        s.handle(Msg::Choose(docx, vec!["b.docx".into()]));
        s.handle(Msg::Choose(zip, vec!["a.zip".into()]));
        s.handle(Msg::Choose(odt, vec!["b.odt".into()]));
        let asks = |s: &App, m: &str, v: &[&str]| matches!(&s.dialog, Some(Dialog::OpenWith { mime, paths, filter, .. }) if *mime == m && filter.focused && *paths == v.iter().map(PathBuf::from).collect::<Vec<_>>());
        // As `poll` does.
        let next = |s: &mut App| if s.dialog.is_none() && let Some(m) = s.unsaid.pop_front() { s.handle(m); };
        next(&mut s);
        assert!(asks(&s, docx, &["a.docx", "b.docx"]));
        // One was chosen, which takes the dialog.
        s.dialog = None;
        next(&mut s);
        assert!(asks(&s, odt, &["a.odt", "b.odt"]));
        // Another folder changes nothing about it.
        s.go(Loc::Dir(d.parent().unwrap().into()));
        s.cancel();
        next(&mut s);
        assert!(matches!(&s.dialog, Some(Dialog::Message(t, _)) if t == "title"));
        s.cancel();
        next(&mut s);
        assert!(asks(&s, zip, &["a.zip"]));
        s.dialog_key(&Key::Escape, Default::default(), false);
        next(&mut s);
        assert!(s.dialog.is_none() && s.unsaid.is_empty());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn moving_right_opens_no_file() {
        let (mut s, d) = app("into", "a.zip");
        // Without a program for it, opening asks for one.
        s.apps = vec![Program { id: "x.desktop".into(), name: "x".into(), icon: String::new(), file: PathBuf::new(), mimes: vec!["text/plain".into()] }].into();
        s.go_in();
        assert!(s.dialog.is_none());
        s.open_quick();
        s.quick_key(&Key::Text("l".into()), Default::default(), false);
        assert!(s.dialog.is_none() && s.large.is_some());
        s.quick_key(&Key::Text("o".into()), Default::default(), false);
        while s.dialog.is_none() { let m = s.rx.recv_timeout(Duration::from_secs(30)).expect("it takes too long"); s.handle(m); }
        assert!(matches!(s.dialog, Some(Dialog::OpenWith { .. })) && s.large.is_none());
        s.dialog = None;
        std::fs::remove_file(d.join("a.zip")).unwrap();
        std::fs::create_dir(d.join("b")).unwrap();
        s.load(true);
        wait(&mut s);
        s.go_in();
        assert_eq!(s.dir(), Some(d.join("b")));
    }

    #[test]
    fn large_preview() {
        use qingqi::keys::Mods;
        let (mut s, d) = app("large", "a b c d");
        let name = |s: &App| s.large.as_ref().map(|q| q.entry.name.clone());
        let key = |s: &mut App, k: Key| s.quick_key(&k, Mods::default(), false);
        let t = |k: &str| Key::Text(k.into());
        // In columns it's about the cursor. Marks stay, and letters that do something to files don't.
        s.tab_mut().selected.insert(d.join("c"));
        assert!(s.open_quick() && !s.open_quick());
        assert_eq!(name(&s).unwrap(), "a");
        key(&mut s, t("j"));
        key(&mut s, Key::Down);
        key(&mut s, t("k"));
        assert_eq!((name(&s).unwrap(), s.tab().under_cursor().unwrap().name.clone(), s.tab().selected.len()), ("b".into(), "b".into(), 1));
        for k in [t("d"), t("D"), t("x"), t("r"), t("h"), t("a"), t("v"), Key::Delete, Key::Backspace, Key::Command('x')] { key(&mut s, k); }
        assert!(name(&s).unwrap() == "b" && s.dialog.is_none() && s.tab().visual.is_none() && s.dir() == Some(d.clone()));
        key(&mut s, Key::Tab);
        assert!(s.large.is_none());
        // The range follows.
        s.tab_mut().selected.clear();
        s.tab_mut().start_visual();
        s.open_quick();
        key(&mut s, t("j"));
        key(&mut s, t(" "));
        assert!(s.large.is_none() && s.tab().visual.is_some() && s.tab().selected.len() == 2);

        // With icons it's about what's selected.
        s.prefs.view = View::List;
        s.tab_mut().visual = None;
        s.tab_mut().selected.clear();
        assert!(!s.open_quick());
        s.click(&d.join("b"), false, false);
        s.open_quick();
        key(&mut s, t("j"));
        key(&mut s, Key::Tab);
        key(&mut s, Key::Right);
        assert_eq!((name(&s).unwrap(), s.tab().selected.contains(&d.join("c"))), ("c".into(), true));
        // The next one takes the place of one that's gone.
        std::fs::remove_file(d.join("c")).unwrap();
        s.load(false);
        wait(&mut s);
        key(&mut s, Key::Right);
        assert_eq!(name(&s).unwrap(), "d");
        key(&mut s, Key::Right);
        assert_eq!(name(&s).unwrap(), "d");
        // It was held down since it opened this.
        s.quick_key(&t(" "), Mods::default(), true);
        assert!(s.large.is_some());
        key(&mut s, Key::Escape);
        // Of several, only those, and they stay selected.
        s.click(&d.join("a"), false, false);
        s.click(&d.join("d"), true, false);
        s.open_quick();
        assert_eq!(name(&s).unwrap(), "d");
        key(&mut s, Key::Up);
        assert_eq!((name(&s).unwrap(), s.tab().selected.len()), ("a".into(), 2));
        // Another folder is no place for it.
        s.load(true);
        assert!(s.large.is_none());
    }

    impl Guests { fn at(&self, d: &Path, ctrl: bool) -> Option<(Take, bool)> { self.take(d, ops::identity(d), ctrl) } }
    #[test]
    fn files_from_elsewhere() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let (_s, d) = app("guests", "from/a from/b from/dir/in other/c to/x");
        let (from, to) = (d.join("from"), d.join("to"));
        let known = |v: Vec<PathBuf>, whole| { let g = Guests::new(v, whole); g.facts(); g };
        let of = |v: &[&str]| known(v.iter().map(|f| d.join(f)).collect(), true);
        let (mv, cp, only) = (Some((Take::Move, true)), Some((Take::Copy, true)), Some((Take::Copy, false)));
        let v = of(&["from/a", "from/dir"]);
        assert_eq!((v.at(&to, false), v.at(&to, true)), (mv, only));
        // Where they are already there's nothing to do, also by another way there, and a folder doesn't go into itself.
        symlink(&from, d.join("link")).unwrap();
        assert_eq!((v.at(&from, false), v.at(&d.join("link"), false), v.at(&from, true), v.at(&from.join("dir"), false)), (None, None, only, None));
        assert_eq!(of(&["from/a", "other/c"]).at(&from, false), mv);
        // Another disk, and files of two.
        if let Ok(m) = Path::new("/proc/self").metadata() && !same_disk(&[from.clone()], Path::new("/proc")) { assert!(m.is_dir()); assert_eq!(v.at(Path::new("/proc"), false), cp); }
        // Nothing is known yet, of them or of the folder: no move.
        assert_eq!((Guests::new(vec![d.join("from/a")], true).at(&to, false), v.take(&to, None, false)), (only, only));
        // Let go: a move only if it was agreed on, whatever is known.
        let go = |v: &[&str], dir: &Path, moves, ctrl, alt| Guests::new(v.iter().map(|f| d.join(f)).collect(), true).land(dir, ops::identity(dir), moves, Mods { ctrl, alt, ..Mods::default() }).map(|(k, v)| (k, v.len()));
        assert_eq!((go(&["from/a", "from/b"], &to, true, false, false), go(&["from/a", "from/b"], &to, false, false, false), go(&["from/a"], &to, true, true, false), go(&["from/a"], &to, true, false, true)), (Some((Kind::Move, 2)), Some((Kind::Copy, 2)), Some((Kind::Copy, 1)), Some((Kind::Link, 1))));
        assert_eq!((go(&["from/a"], &d.join("link"), true, false, false), go(&["from/a", "other/c"], &d.join("link"), false, false, false), go(&["from/a"], &from, false, true, false)), (None, Some((Kind::Copy, 1)), Some((Kind::Copy, 1))));
        // Not all of them are files, one isn't there, or it's lent.
        assert_eq!(known(vec![d.join("from/a")], false).at(&to, false), only);
        assert_eq!((of(&["from/a", "from/none"]).at(&to, false), known(vec![], true).at(&to, false)), (only, only));
        assert!(is_lent(Path::new("/run/user/1000/doc/ab/f")) && !is_lent(Path::new("/run/user/1000/gvfs/doc/f")) && !is_lent(&from));
        // What can't be taken away is copied.
        if unsafe { libc::geteuid() } != 0 {
            let mode = |p: &Path, m| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
            mode(&from.join("dir"), 0o555);
            assert_eq!((of(&["from/dir"]).at(&to, false), of(&["from/a"]).at(&to, false)), (only, mv));
            mode(&from.join("dir"), 0o755);
            mode(&from, 0o555);
            assert_eq!(of(&["from/a"]).at(&to, false), only);
            mode(&from, 0o755);
        }
    }
    #[test]
    fn a_clipboard_that_stops_moves_nothing() {
        let (mut s, d) = app("paste-part", "from/a to/x");
        let to = d.join("to");
        s.reads.push((1, Read::Files(to.clone())));
        s.cut.insert(d.join("from/a"));
        assert!(s.pasted(1, None).is_none() && s.jobs.is_empty() && !s.cut.is_empty() && matches!(s.dialog.take(), Some(Dialog::Message(..))));
        s.reads.push((2, Read::Files(to.clone())));
        s.pasted(2, Some(format!("cut\n{}", qingqi::to_uri(&d.join("from/a"))).into_bytes()));
        wait(&mut s);
        assert!(to.join("a").exists() && !d.join("from/a").exists() && s.cut.is_empty());
    }
    #[test]
    fn a_part_is_not_done() {
        let p = |n: usize| Report { made: vec![("a".into(), "b".into()); n], ..Report::default() };
        assert!(is_whole(&p(2), 2) && !is_whole(&p(1), 2));
        assert!(!is_whole(&Report { errors: vec!["x".into()], ..p(2) }, 2) && !is_whole(&Report { cancelled: true, ..p(2) }, 2));
    }
}
