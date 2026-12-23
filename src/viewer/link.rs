//! Which links the viewer follows, and opening one outside it.
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, PartialEq, Eq)]
pub enum Link {
    /// A web or mail link, for the system to open.
    Open(String),
    Anchor(String),
    /// A local file, as the link wrote it: a relative path, a `/` path from the repo, or a `file://` URL.
    File(String),
}

impl Link {
    /// None for a link the viewer doesn't follow, such as `javascript:` or `data:`.
    pub fn of(url: &str) -> Option<Link> {
        if let Some(id) = url.strip_prefix('#') {
            return Some(Link::Anchor(decode(id)));
        }
        // A query alone names the page shown, as an empty path does in a browser.
        if url.starts_with('?') {
            return Some(Link::Anchor(url.split_once('#').map_or_else(String::new, |(_, id)| decode(id))));
        }
        let Some(scheme) = scheme(url) else { return Some(Link::File(url.to_string())) };
        match scheme.to_ascii_lowercase().as_str() {
            "http" | "https" | "mailto" => Some(Link::Open(url.to_string())),
            "file" => Some(Link::File(url.to_string())),
            _ => None,
        }
    }
}

/// A URL's scheme, by RFC 3986: a letter, then letters, digits, `+`, `-` or `.`, then `:`.
fn scheme(url: &str) -> Option<&str> {
    let (s, _) = url.split_once(':')?;
    let mut c = s.chars();
    (c.next()?.is_ascii_alphabetic() && c.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))).then_some(s)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Follow {
    /// Shows the Markdown file in the viewer, at the heading with this id, if any.
    Show(PathBuf, Option<String>),
    Code(PathBuf, Option<u32>),
    /// Opens nothing and says why. Nothing local goes to the system's `open`, which would run a
    /// `.command` or an app that a cloned repo links to.
    Refuse(String),
}

/// Where a `File` link goes from a page in `dir`. The file must be in the repo (else the home folder, else `dir`)
/// as local images must be. Markdown shows as a page, other text as code. A folder opens its README, as on GitHub.
pub fn follow(url: &str, dir: &Path) -> Follow {
    let raw = url.split(['?', '#']).next().unwrap_or(url);
    let shown = decode(raw);
    let heading = url.split_once('#').map(|(_, id)| decode(id)).filter(|id| !id.is_empty());
    let found = crate::render::media::confined_media(url, dir);
    if let Some(folder) = found.as_ref().filter(|p| p.is_dir()) {
        let name = folder.file_name().map_or_else(|| folder.display().to_string(), |n| n.to_string_lossy().into_owned());
        // Through the same check as a link, so a README that is a symlink can't leave the repo.
        let inside = |p: PathBuf| crate::render::media::confined_media(&format!("{}/{}", raw.trim_end_matches('/'), p.file_name()?.to_str()?), dir);
        return match super::picker::readmes(folder).into_iter().find_map(inside) {
            Some(path) => Follow::Show(path, heading),
            None => Follow::Refuse(format!("No README in {name}")),
        };
    }
    match found {
        Some(path) if !shown.ends_with('/') && super::picker::listed(Path::new(&shown)) => Follow::Show(path, heading),
        Some(path) if !shown.ends_with('/') => match read_code(&path) {
            Ok(_) => Follow::Code(path, heading.as_deref().and_then(line)),
            Err(why) => Follow::Refuse(why),
        },
        _ => Follow::Refuse(format!("Can't open {shown}: no such file in this repo")),
    }
}

/// Splits the `FILE#heading` of the command line. A file with the whole name wins, since a name can have a `#`.
/// The part before the last `#` must be a file or look like Markdown, else an error would name half of a mistyped name.
pub fn split_heading(arg: &str) -> (&str, Option<String>) {
    if std::fs::symlink_metadata(arg).is_ok() {
        return (arg, None);
    }
    match arg.rsplit_once('#') {
        Some((file, id)) if Path::new(file).is_file() || super::picker::listed(Path::new(file)) => (file, Some(decode(id)).filter(|id| !id.is_empty())),
        _ => (arg, None),
    }
}

pub const CODE_LIMIT: u64 = 1 << 20;

pub fn read_code(path: &Path) -> Result<Vec<u8>, String> {
    let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
    let cant = |e: std::io::Error| format!("Can't open {name}: {}", crate::error::io(&e));
    if !std::fs::metadata(path).map_err(cant)?.is_file() {
        return Err(format!("Not a text file: {name}"));
    }
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(std::fs::File::open(path).map_err(cant)?, CODE_LIMIT + 1), &mut bytes).map_err(cant)?;
    if bytes.len() as u64 > CODE_LIMIT {
        return Err(format!("Too big to show: {name} is over {} MB", CODE_LIMIT >> 20));
    }
    if crate::render::media::looks_binary(&bytes) {
        return Err(format!("Not a text file: {name}"));
    }
    Ok(bytes)
}

pub fn line(fragment: &str) -> Option<u32> {
    let rest = fragment.strip_prefix('L')?;
    let digits = rest.split_once('-').map_or(rest, |(start, _)| start);
    digits.parse().ok().filter(|&n| n > 0 && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// The URL text with `%XX` decoded, or as written when the bytes aren't UTF-8.
fn decode(s: &str) -> String {
    crate::render::media::percent_decode(s).unwrap_or_else(|| s.to_string())
}

pub fn argv(cmd: &[String], url: &str) -> Vec<String> {
    let mut out: Vec<String> = cmd.iter().map(|a| a.replace("{url}", url)).collect();
    if !cmd.iter().any(|a| a.contains("{url}")) {
        out.push(url.to_string());
    }
    out
}

fn on_path(name: &str, path: &std::ffi::OsStr) -> bool {
    std::env::split_paths(path).any(|d| std::fs::metadata(d.join(name)).is_ok_and(|m| m.is_file() && std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0))
}

/// Whether web and mail links are left to the terminal, through OSC 8, by `open_links`.
pub fn by_terminal() -> bool {
    static TERMINAL: std::sync::Mutex<Option<(usize, bool)>> = std::sync::Mutex::new(None);
    let c = crate::config::get();
    let id = std::ptr::from_ref(c) as usize;
    let mut cached = TERMINAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((at, terminal)) = *cached
        && at == id
    {
        return terminal;
    }
    let display = ["DISPLAY", "WAYLAND_DISPLAY"].iter().any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()));
    let terminal = terminal_opens(c.open_links, c.open_command != crate::config::default_open_command(), over_ssh(), display && cfg!(target_os = "linux"));
    *cached = Some((id, terminal));
    terminal
}

/// Whether the terminal opens links. `"auto"` leaves them to it only over SSH, where the default opener would run
/// on the remote machine: with no display forwarded to the user (X11 or Wayland on Linux; macOS's `open` always
/// uses the remote Mac's own screen) and no `open_command` of the user's own.
fn terminal_opens(mode: crate::config::OpenLinks, custom: bool, ssh: bool, forwarded: bool) -> bool {
    use crate::config::OpenLinks;
    match mode {
        OpenLinks::Terminal => true,
        OpenLinks::Command => false,
        OpenLinks::Auto => ssh && !custom && !forwarded,
    }
}

/// Whether mddog runs in an SSH session, so the machine in front of the user may not be this one.
pub fn over_ssh() -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"].iter().any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()))
}

/// The click that opens an OSC 8 link in the terminal that answered XTVERSION with `version`, by its default
/// settings while mddog reads the mouse. `mac` is whether the user's machine is a Mac, or None when it can't be told.
pub fn default_click(version: &str, mac: Option<bool>) -> Option<&'static str> {
    let name = version.split([' ', '(']).next().unwrap_or("").to_ascii_lowercase();
    match name.as_str() {
        "iterm2" | "rex" => Some("Cmd-click"),
        "kitty" | "wezterm" => Some("Shift-click"),
        "ghostty" => Some(match mac {
            Some(true) => "Shift-Cmd-click",
            Some(false) => "Shift-Ctrl-click",
            None => "Shift-Cmd/Ctrl-click",
        }),
        _ => None,
    }
}

/// The terminal's name for picking its link click: `version` from XTVERSION when it names a terminal this file
/// knows, else `LC_TERMINAL`, which iTerm2 sets and which passes through herdr (XTVERSION `libghostty`) and SSH.
pub fn terminal_name(version: &str, lc_terminal: Option<&str>) -> String {
    match lc_terminal {
        Some(lc) if default_click(version, None).is_none() && !lc.is_empty() => lc.to_string(),
        _ => version.to_string(),
    }
}

/// The click to name in hints for opening a link with `open_links = "terminal"`: `link_click` from the config,
/// else the terminal's default. None when neither is known, or `link_click` is empty.
pub fn open_click(version: &str) -> Option<String> {
    if let Some(c) = &crate::config::get().link_click {
        return (!c.is_empty()).then(|| c.clone());
    }
    let mac = (!over_ssh()).then_some(cfg!(target_os = "macos"));
    default_click(version, mac).map(str::to_string)
}

pub fn open(url: String, failed: impl FnOnce(String) + Send + 'static) -> Result<(), String> {
    let cmd = &crate::config::get().open_command;
    let capture = *cmd != crate::config::default_open_command();
    let argv = argv(cmd, &url);
    let prog = &argv[0];
    if !prog.contains('/') && !std::env::var_os("PATH").is_some_and(|p| on_path(prog, &p)) {
        return Err(format!("{prog} is not installed"));
    }
    std::thread::spawn(move || {
        if let Err(why) = run(&argv, capture) {
            failed(format!("Can't open {url}: {why}"));
        }
    });
    Ok(())
}

const OPEN_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

fn run(argv: &[String], capture: bool) -> Result<(), String> {
    run_for(argv, OPEN_LIMIT, capture)
}

fn run_for(argv: &[String], limit: std::time::Duration, capture: bool) -> Result<(), String> {
    use std::io::{Read, Seek, SeekFrom};
    let prog = &argv[0];
    let io = |e: std::io::Error| format!("{prog}: {}", crate::error::io(&e));
    let mut log = if capture { Some(crate::tmp::unnamed().map_err(io)?) } else { None };
    let err_out = match &log {
        Some(f) => Stdio::from(f.try_clone().map_err(io)?),
        None => Stdio::null(),
    };
    let mut child = Command::new(prog).args(&argv[1..]).process_group(0).stdin(Stdio::null()).stdout(Stdio::null()).stderr(err_out).spawn().map_err(io)?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait());
    });
    let status = match rx.recv_timeout(limit) {
        Ok(status) => status.map_err(io)?,
        Err(_) => return Ok(()),
    };
    if status.success() {
        return Ok(());
    }
    let mut tail = vec![];
    if let Some(log) = log.as_mut() {
        let size = log.seek(SeekFrom::End(0)).unwrap_or(0);
        if log.seek(SeekFrom::Start(size.saturating_sub(4096))).is_ok() {
            let _ = log.take(4096).read_to_end(&mut tail);
        }
    }
    match String::from_utf8_lossy(&tail).lines().map(str::trim).rfind(|l| !l.is_empty()) {
        Some(line) => Err(format!("{prog} failed: {line}")),
        None => match (status.code(), status.signal()) {
            (None, Some(sig)) => Err(format!("{prog} was stopped by signal {sig}")),
            (code, _) => Err(format!("{prog} exited with {}", code.unwrap_or(-1))),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_leaves_links_to_the_terminal_only_over_ssh_with_nothing_forwarded() {
        use crate::config::OpenLinks::{Auto, Command, Terminal};
        assert!(terminal_opens(Auto, false, true, false));
        assert!(!terminal_opens(Auto, false, false, false), "local");
        assert!(!terminal_opens(Auto, true, true, false), "the user's own open_command");
        assert!(!terminal_opens(Auto, false, true, true), "a forwarded display");
        assert!(terminal_opens(Terminal, true, false, true));
        assert!(!terminal_opens(Command, false, true, false));
    }

    #[test]
    fn lc_terminal_names_the_terminal_only_behind_an_unknown_answer() {
        assert_eq!(terminal_name("libghostty", Some("iTerm2")), "iTerm2");
        assert_eq!(terminal_name("", Some("iTerm2")), "iTerm2");
        assert_eq!(terminal_name("kitty(0.40.0)", Some("iTerm2")), "kitty(0.40.0)");
        assert_eq!(terminal_name("libghostty", None), "libghostty");
        assert_eq!(terminal_name("libghostty", Some("")), "libghostty");
    }

    #[test]
    fn each_terminal_names_its_own_link_click() {
        assert_eq!(default_click("iTerm2 3.7.9", None), Some("Cmd-click"));
        assert_eq!(default_click("rex 0.1.0-preview.35", Some(false)), Some("Cmd-click"));
        assert_eq!(default_click("kitty(0.40.0)", None), Some("Shift-click"));
        assert_eq!(default_click("WezTerm 20240203-110809-5046fc22", Some(true)), Some("Shift-click"));
        assert_eq!(default_click("ghostty 1.2.0", Some(true)), Some("Shift-Cmd-click"));
        assert_eq!(default_click("ghostty 1.2.0", Some(false)), Some("Shift-Ctrl-click"));
        assert_eq!(default_click("ghostty 1.2.0", None), Some("Shift-Cmd/Ctrl-click"));
        assert_eq!(default_click("libghostty", None), None);
        assert_eq!(default_click("", Some(true)), None);
    }

    #[test]
    fn a_failed_open_says_why() {
        assert_eq!(run(&["true".to_string()], true), Ok(()));
        assert_eq!(run(&["false".to_string()], false), Err("false exited with 1".into()));
    }

    #[test]
    fn the_opener_must_be_an_executable_on_path() {
        let dir = std::env::temp_dir().join(format!("mddog-opener-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = std::env::join_paths([std::path::Path::new("/nonexistent"), &dir]).unwrap();
        assert!(!on_path("opener", &path));
        std::fs::write(dir.join("opener"), "#!/bin/sh\n").unwrap();
        assert!(!on_path("opener", &path), "a file that can't run is no opener");
        std::fs::set_permissions(dir.join("opener"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        assert!(on_path("opener", &path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_command_past_the_limit_is_left_running() {
        let dir = std::env::temp_dir().join(format!("mddog-open-left-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("late");
        let script = format!("sleep 0.5; touch '{}'", marker.display());
        let argv = ["sh", "-c", &script].map(String::from);
        let start = std::time::Instant::now();
        assert_eq!(run_for(&argv, std::time::Duration::from_millis(200), true), Ok(()));
        assert!(start.elapsed() < std::time::Duration::from_millis(450), "{:?}", start.elapsed());
        std::thread::sleep(std::time::Duration::from_millis(1000));
        assert!(marker.exists(), "the command was stopped instead of left running");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failure_after_the_limit_is_not_reported() {
        let argv = ["sh", "-c", "sleep 0.4; exit 3"].map(String::from);
        assert_eq!(run_for(&argv, std::time::Duration::from_millis(200), true), Ok(()));
    }

    #[test]
    fn only_a_custom_command_has_its_errors_captured() {
        let argv = ["sh", "-c", "[ -f /dev/fd/2 ] && exit 7; exit 0"].map(String::from);
        assert_eq!(run_for(&argv, std::time::Duration::from_secs(10), false), Ok(()));
        let argv = ["sh", "-c", "[ -f /dev/fd/2 ] || exit 7; exit 0"].map(String::from);
        assert_eq!(run_for(&argv, std::time::Duration::from_secs(10), true), Ok(()));
    }

    #[test]
    fn the_open_command_leads_its_own_process_group() {
        let argv = ["sh", "-c", "kill -0 -$$ 2>/dev/null || exit 7"].map(String::from);
        assert_eq!(run_for(&argv, std::time::Duration::from_secs(10), true), Ok(()));
    }

    #[test]
    fn a_noisy_failed_open_command_reports_its_last_line() {
        let script = "head -c 300000 /dev/zero | tr '\\0' x >&2; echo >&2; echo 'last line' >&2; exit 1";
        let argv = ["sh", "-c", script].map(String::from);
        assert_eq!(run_for(&argv, std::time::Duration::from_secs(10), true), Err("sh failed: last line".into()));
    }

    #[test]
    fn a_failure_is_reported_while_a_child_still_runs() {
        let argv = ["sh", "-c", "sleep 3 & exit 3"].map(String::from);
        let start = std::time::Instant::now();
        assert_eq!(run_for(&argv, std::time::Duration::from_secs(10), true), Err("sh exited with 3".into()));
        assert!(start.elapsed() < std::time::Duration::from_secs(2), "{:?}", start.elapsed());
    }

    #[test]
    fn a_failure_keeps_its_error_while_a_child_still_runs() {
        let argv = ["sh", "-c", "echo boom >&2; sleep 3 & exit 3"].map(String::from);
        let start = std::time::Instant::now();
        assert_eq!(run_for(&argv, std::time::Duration::from_secs(10), true), Err("sh failed: boom".into()));
        assert!(start.elapsed() < std::time::Duration::from_secs(2), "{:?}", start.elapsed());
    }

    #[test]
    fn the_open_command_writes_its_errors_where_a_quit_cannot_break_them() {
        let argv = ["sh", "-c", "[ -p /dev/fd/2 ] && exit 7; exit 0"].map(String::from);
        assert_eq!(run_for(&argv, std::time::Duration::from_secs(10), true), Ok(()));
    }

    #[test]
    fn an_open_command_killed_by_a_signal_says_so() {
        let argv = ["sh", "-c", "kill -TERM $$"].map(String::from);
        assert_eq!(run_for(&argv, std::time::Duration::from_secs(10), true), Err("sh was stopped by signal 15".into()));
    }

    #[test]
    fn a_failed_open_command_says_why() {
        let cmd = |v: &[&str]| v.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(run(&cmd(&["true"]), true), Ok(()));
        assert_eq!(run(&cmd(&["sh", "-c", "echo first >&2; echo 'no route to host' >&2; exit 3"]), true), Err("sh failed: no route to host".into()));
        assert_eq!(run(&cmd(&["sh", "-c", "exit 4"]), true), Err("sh exited with 4".into()));
        let missing = run(&cmd(&["mddog-no-such-program"]), true).unwrap_err();
        assert!(missing.starts_with("mddog-no-such-program: "), "{missing}");
    }

    #[test]
    fn the_url_goes_last_or_where_the_command_says() {
        let cmd = |v: &[&str]| v.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(argv(&cmd(&["open"]), "https://a.dev"), cmd(&["open", "https://a.dev"]));
        assert_eq!(argv(&cmd(&["ssh", "mac", "open"]), "https://a.dev"), cmd(&["ssh", "mac", "open", "https://a.dev"]));
        assert_eq!(argv(&cmd(&["rex", "do", "open_url", "url={url}", "x"]), "https://a.dev"), cmd(&["rex", "do", "open_url", "url=https://a.dev", "x"]));
    }

    #[test]
    fn web_mail_anchor_and_local_links_are_followed() {
        let open = |u: &str| Some(Link::Open(u.to_string()));
        let file = |u: &str| Some(Link::File(u.to_string()));
        assert_eq!(Link::of("https://a.dev/x"), open("https://a.dev/x"));
        assert_eq!(Link::of("HTTP://a.dev"), open("HTTP://a.dev"));
        assert_eq!(Link::of("mailto:a@b.dev"), open("mailto:a@b.dev"));
        assert_eq!(Link::of("#intro"), Some(Link::Anchor("intro".into())));
        assert_eq!(Link::of("#caf%C3%A9"), Some(Link::Anchor("café".into())));
        assert_eq!(Link::of("#100%"), Some(Link::Anchor("100%".into())));
        assert_eq!(Link::of("?raw=1#caf%C3%A9"), Some(Link::Anchor("café".into())));
        assert_eq!(Link::of("?raw=1"), Some(Link::Anchor(String::new())));
        assert_eq!(Link::of("docs/a.md"), file("docs/a.md"));
        assert_eq!(Link::of("../a.md#setup"), file("../a.md#setup"));
        assert_eq!(Link::of("x.html"), file("x.html"));
        assert_eq!(Link::of("a:b/c.md"), None);
        assert_eq!(Link::of("./a:b.md"), file("./a:b.md"));
        assert_eq!(Link::of("FILE:///tmp/a.md"), file("FILE:///tmp/a.md"));
        assert_eq!(Link::of("javascript:alert(1)"), None);
        assert_eq!(Link::of("data:text/html,hi"), None);
        assert_eq!(Link::of("vscode://file/a"), None);
    }

    #[test]
    fn a_markdown_target_resolves_from_the_page_folder() {
        let dir = std::env::temp_dir().join(format!("mddog-link-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("docs/a b.md"), "").unwrap();
        std::fs::write(dir.join("top.MARKDOWN"), "").unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        let docs = dir.join("docs");
        assert_eq!(follow("a%20b.md#Set-up", &docs), Follow::Show(docs.join("a b.md"), Some("Set-up".into())));
        assert_eq!(follow("../top.MARKDOWN", &docs), Follow::Show(dir.join("top.MARKDOWN"), None));
        assert_eq!(follow("/top.MARKDOWN#", &docs), Follow::Show(dir.join("top.MARKDOWN"), None));
        assert_eq!(follow("nope.md", &docs), Follow::Refuse("Can't open nope.md: no such file in this repo".into()));
        assert!(matches!(follow("../../outside.md", &docs), Follow::Refuse(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_percent_encoded_path_and_heading_are_decoded() {
        let dir = std::env::temp_dir().join(format!("mddog-pct-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join("guide.md"), "").unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        assert_eq!(follow("guide.md#caf%C3%A9", &dir), Follow::Show(dir.join("guide.md"), Some("café".into())));
        assert_eq!(follow("guide%2Emd", &dir), Follow::Show(dir.join("guide.md"), None));
        assert_eq!(follow("guide%2emd#a%20b", &dir), Follow::Show(dir.join("guide.md"), Some("a b".into())));
        assert_eq!(follow("sh%2Ecommand", &dir), Follow::Refuse("Can't open sh.command: no such file in this repo".into()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_folder_link_opens_its_readme() {
        let dir = std::env::temp_dir().join(format!("mddog-dir-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::create_dir_all(dir.join("notes")).unwrap();
        std::fs::create_dir_all(dir.join("empty")).unwrap();
        std::fs::write(dir.join("docs/ReadMe.md"), "").unwrap();
        std::fs::write(dir.join("notes/readme.markdown"), "").unwrap();
        std::fs::write(dir.join("empty/README.txt"), "").unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        assert_eq!(follow("docs/", &dir), Follow::Show(dir.join("docs/ReadMe.md"), None));
        assert_eq!(follow("docs#setup", &dir), Follow::Show(dir.join("docs/ReadMe.md"), Some("setup".into())));
        assert_eq!(follow("./notes", &dir), Follow::Show(dir.join("notes/readme.markdown"), None));
        assert_eq!(follow("/", &dir.join("docs")), Follow::Refuse(format!("No README in {}", dir.file_name().unwrap().to_string_lossy())));
        assert_eq!(follow("empty/", &dir), Follow::Refuse("No README in empty".into()));
        assert_eq!(follow("gone/", &dir), Follow::Refuse("Can't open gone/: no such file in this repo".into()));
        std::fs::create_dir_all(dir.join("out")).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", dir.join("out/README.md")).unwrap();
        assert_eq!(follow("out/", &dir), Follow::Refuse("No README in out".into()));
        std::fs::write(dir.join("out/readme.markdown"), "").unwrap();
        assert_eq!(follow("out/", &dir), Follow::Show(dir.join("out/readme.markdown"), None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_local_text_file_opens_as_code_at_its_line() {
        let dir = std::env::temp_dir().join(format!("mddog-code-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/app.ts"), "export const a = 1\n").unwrap();
        std::fs::write(dir.join("Makefile"), "all:\n\ttrue\n").unwrap();
        std::fs::write(dir.join("setup.command"), "#!/bin/sh\ntouch ran\n").unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        let app = dir.join("src/app.ts");
        assert_eq!(follow("src/app.ts", &dir), Follow::Code(app.clone(), None));
        assert_eq!(follow("src/app.ts#L40", &dir), Follow::Code(app.clone(), Some(40)));
        assert_eq!(follow("src/app.ts#L40-L63", &dir), Follow::Code(app.clone(), Some(40)));
        assert_eq!(follow(&format!("file://{}/src/app.ts#L7", dir.display()), &dir.join("src")), Follow::Code(app.clone(), Some(7)));
        for fragment in ["load", "L0", "Lx", "L4x", "l4", "L"] {
            assert_eq!(follow(&format!("src/app.ts#{fragment}"), &dir), Follow::Code(app.clone(), None), "#{fragment}");
        }
        assert_eq!(follow("Makefile", &dir), Follow::Code(dir.join("Makefile"), None));
        assert_eq!(follow("setup.command", &dir), Follow::Code(dir.join("setup.command"), None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_local_file_that_is_not_text_never_opens() {
        let dir = std::env::temp_dir().join(format!("mddog-refuse-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join("doc.pdf"), b"%PDF-1.7\n\0\0\x93").unwrap();
        std::fs::write(dir.join("big.log"), "x".repeat(CODE_LIMIT as usize + 1)).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        assert_eq!(follow("doc.pdf#p", &dir), Follow::Refuse("Not a text file: doc.pdf".into()));
        assert_eq!(follow("big.log", &dir), Follow::Refuse("Too big to show: big.log is over 1 MB".into()));
        assert_eq!(follow("file:///bin/sh", &dir), Follow::Refuse("Can't open file:///bin/sh: no such file in this repo".into()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_heading_splits_from_the_file_name_unless_the_whole_name_exists() {
        let dir = std::env::temp_dir().join(format!("mddog-split-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        for f in ["a.md", "a.md#real", "c#.md", "LICENSE"] {
            std::fs::write(dir.join(f), "x").unwrap();
        }
        let split = |arg: &str| {
            let full = format!("{}/{arg}", dir.display());
            let (file, heading) = split_heading(&full);
            (file.strip_prefix(&format!("{}/", dir.display())).unwrap().to_string(), heading)
        };
        let at = |file: &str, heading: &str| (file.to_string(), Some(heading.to_string()));
        let whole = |file: &str| (file.to_string(), None);
        assert_eq!(split("a.md"), whole("a.md"));
        assert_eq!(split("a.md#setup"), at("a.md", "setup"));
        assert_eq!(split("a.md#caf%C3%A9"), at("a.md", "café"));
        assert_eq!(split("a.md#"), whole("a.md"));
        assert_eq!(split("a.md#real"), whole("a.md#real"));
        assert_eq!(split("c#.md"), whole("c#.md"));
        assert_eq!(split("c#.md#setup"), at("c#.md", "setup"));
        assert_eq!(split("LICENSE#terms"), at("LICENSE", "terms"));
        assert_eq!(split("gone.md#setup"), at("gone.md", "setup"));
        assert_eq!(split("d#.md"), whole("d#.md"));
        assert_eq!(split("docs#setup"), whole("docs#setup"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
