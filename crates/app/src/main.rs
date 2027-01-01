#[macro_use]
extern crate qingqi;

mod choose;
mod cli;
mod columns;
mod cover;
mod input;
mod inside;
mod keys;
mod kept;
mod live;
mod menu;
mod office;
mod pictures;
mod portal;
mod player;
mod prefs;
mod preview;
mod quick;
mod request;
mod state;
mod update;
mod view;

use qingqi::fade;

qingqi::tests_in_chinese!();

fn main() {
    qingqi::set_name("bowu");
    let mut request = None;
    match std::env::args_os().nth(1).as_deref().and_then(|a| a.to_str()) {
        Some("--pictures") => return pictures::serve(),
        Some("--list") => return inside::serve(),
        Some("--read") => return office::serve(),
        Some("--show") => return player::serve(),
        Some("--portal") => return portal::serve(),
        // What to choose comes in on stdin and the answer goes out on stdout.
        Some("--choose") => request = Some(request::Request::read(&std::io::read_to_string(std::io::stdin()).unwrap_or_default())),
        _ => {}
    }
    // Pictures get pages of their own, which go back to the system with them. Left to itself malloc soon puts them on the
    // heaps of the threads that read them, and there up to twice the largest one stays behind.
    // SAFETY: only sets numbers, before there are other threads.
    unsafe { libc::mallopt(libc::M_MMAP_THRESHOLD, 1 << 20); libc::mallopt(libc::M_TRIM_THRESHOLD, 2 << 20); }
    let places = if request.is_some() { vec![] } else { match cli::run() { Ok(v) => v, Err(code) => std::process::exit(code) } };
    let theme = qingqi::theme::load();
    qingqi::design::set_motion(qingqi::theme::motion());
    let family = theme.font.clone();
    let choose = request.map(choose::Choose::new);
    // X11 windows can't be told apart from here.
    let parent = choose.as_ref().and_then(|c| c.request.parent.strip_prefix("wayland:")).filter(|p| !p.is_empty()).map(str::to_owned);
    let (id, title, size) = match &choose { Some(c) => ("bowu-chooser", c.title(), (980, 680)), None => ("bowu", "bowu".into(), (1000, 740)) };
    let r = qingqi::window::run(id, &title, parent.as_deref(), size, (480, 320), &family, |w| { cli::listen(w.waker(), choose.is_some()); let s = state::App::new(theme, w.waker(), choose, places); if let Some(t) = s.title() { w.set_title(&t); } s });
    // The window may have gone without asking.
    state::end_jobs();
    bowu_core::drives::finish();
    if let Err(e) = r { eprintln!("bowu: {e}"); std::process::exit(1); }
}

#[cfg(test)]
mod tests {
    use qingqi::design::{Design, KEYS, read};
    #[test]
    fn the_example_says_the_defaults() {
        let s = include_str!("../../../data/design.conf");
        let on: Vec<_> = s.lines().filter_map(|l| l.strip_prefix('#')).filter(|l| !l.starts_with(' ')).collect();
        assert_eq!(on.iter().map(|l| l.split(" = ").next().unwrap()).collect::<Vec<_>>(), KEYS.map(|k| k.0));
        for s in [s, &on.join("\n")] { let mut d = Design::default(); assert_eq!((read(s, &mut d), d), (vec![], Design::default())); }
    }
}
