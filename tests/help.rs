#![allow(clippy::unwrap_used, reason = "a failed step should fail the test")]

use std::io::{Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// The terminal's answer to the viewer's probe, for a cell `(width, height)` device pixels big. It answers all three
/// graphics queries: with one missing, the probe waits out its grace for it, and a resize sent in that wait comes
/// before the viewer reads its first size.
fn probe_reply(cell: (u16, u16)) -> Vec<u8> {
    [b"\x1b]11;rgb:0a0a/0a0a/0f0f\x1b\\".as_slice(), &silent_probe_reply(cell)].concat()
}

fn silent_probe_reply((w, h): (u16, u16)) -> Vec<u8> {
    format!("\x1b[6;{h};{w}t\x1bP>|libghostty\x1b\\\x1b[?2026;2$y\x1b_Gi=4001;OK\x1b\\\x1b_Gi=4002;EINVAL\x1b\\\x1b_Gi=4003;EINVAL\x1b\\\x1b[?62;22c").into_bytes()
}

/// A new Rex pane's answer: a dark scheme report and no background.
fn rex_probe_reply(cell: (u16, u16)) -> Vec<u8> {
    [b"\x1b[?997;1n".as_slice(), &silent_probe_reply(cell)].concat()
}

/// How long a test waits on the viewer before it fails. Waits end as soon as their condition holds, so a passing run
/// never waits this long. It is long because a loaded machine (a parallel build, other test binaries) can make a step
/// that takes 50 ms take seconds.
const LIMIT: Duration = Duration::from_secs(30);

/// How many viewers run at once, out of `(running, wake)`. Each renders on several threads, so all of them at once
/// on a loaded machine starve each other and the waits above run out.
static SLOTS: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

/// A place among the viewers that may run at once, held until the viewer's terminal closes.
struct Slot;

impl Slot {
    fn take() -> Slot {
        let max = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).max(2));
        let (count, wake) = &SLOTS;
        // A viewer that a failed test left running never gives its place back, so a wait this long goes ahead anyway.
        let (mut n, _) = wake.wait_timeout_while(count.lock().unwrap_or_else(std::sync::PoisonError::into_inner), LIMIT, |n| *n >= max).unwrap_or_else(std::sync::PoisonError::into_inner);
        *n += 1;
        Slot
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let (count, wake) = &SLOTS;
        let mut n = count.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *n = n.saturating_sub(1);
        wake.notify_one();
    }
}

/// The Nerd Font icons that only the file list draws: a Markdown file, and `..`.
const FILE_ICON: &[u8] = "\u{f48a}".as_bytes();
const UP_ICON: &[u8] = "\u{f0aa}".as_bytes();

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn wait_for(out: &Mutex<Vec<u8>>, from: usize, needle: &[u8]) -> usize {
    let end = Instant::now() + LIMIT;
    loop {
        if let Some(i) = find(&out.lock().unwrap()[from..], needle) {
            return from + i;
        }
        assert!(Instant::now() < end, "no {:?} in the output", String::from_utf8_lossy(needle));
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct Viewer {
    child: std::process::Child,
    tty: std::fs::File,
    out: Arc<Mutex<Vec<u8>>>,
}

const GFM: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/gfm.md");

/// A cache root for the app under test, so tests never write to the real one.
fn test_cache() -> std::path::PathBuf {
    std::env::temp_dir().join("mddog-test-cache")
}

fn open(file: &str, cols: u16, env: &[(&str, &str)]) -> Viewer {
    launch(file, cols, env, false)
}

fn launch(file: &str, cols: u16, env: &[(&str, &str)], job: bool) -> Viewer {
    start(&[file], None, cols, env, job)
}

fn start(args: &[&str], dir: Option<&std::path::Path>, cols: u16, env: &[(&str, &str)], job: bool) -> Viewer {
    start_exe(env!("CARGO_BIN_EXE_mdd").as_ref(), args, dir, cols, (18, 38), env, job)
}

fn start_exe(exe: &std::path::Path, args: &[&str], dir: Option<&std::path::Path>, cols: u16, cell: (u16, u16), env: &[(&str, &str)], job: bool) -> Viewer {
    start_replying(exe, args, dir, cols, cell, probe_reply(cell), env, job)
}

#[expect(clippy::too_many_arguments, reason = "a test helper; each caller sets a different mix")]
fn start_replying(exe: &std::path::Path, args: &[&str], dir: Option<&std::path::Path>, cols: u16, cell: (u16, u16), reply: Vec<u8>, env: &[(&str, &str)], job: bool) -> Viewer {
    let size = libc::winsize { ws_row: 40, ws_col: cols, ws_xpixel: cols * cell.0, ws_ypixel: 40 * cell.1 };
    start_sized(exe, args, dir, size, reply, env, job)
}

/// Serializes `openpty` calls: macOS `openpty` uses `ptsname`'s process-global static buffer and is not thread-safe.
static OPENPTY: Mutex<()> = Mutex::new(());

fn start_sized(exe: &std::path::Path, args: &[&str], dir: Option<&std::path::Path>, mut size: libc::winsize, reply: Vec<u8>, env: &[(&str, &str)], job: bool) -> Viewer {
    let slot = Slot::take();
    let (mut master, mut slave) = (0, 0);
    {
        let _guard = OPENPTY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: each pointer is a valid out-pointer or null, which openpty allows for the name and termios.
        assert_eq!(unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), &raw mut size) }, 0);
    }
    // SAFETY: openpty returned a new fd that nothing else owns.
    let slave = unsafe { OwnedFd::from_raw_fd(slave) };
    let mut cmd = Command::new(exe);
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    cmd.args(args)
        .env("TERM_PROGRAM", "herdr")
        // The terminal running the tests may be one the viewer refuses.
        .env_remove("TMUX")
        .env_remove("ZELLIJ")
        .env("MDDOG_CACHE_DIR", test_cache())
        .env_remove("OSC7577_TOKEN")
        // Over SSH, `open_links = "auto"` leaves links to the terminal, so a test run over SSH sees what a local one does.
        .env_remove("SSH_CONNECTION")
        .env_remove("SSH_CLIENT")
        .env_remove("SSH_TTY")
        .env_remove("HC_TERMINAL_ID")
        // iTerm2 sets it, and behind an unknown XTVERSION answer it names the terminal that opens links.
        .env_remove("LC_TERMINAL")
        .env_remove("MDDOG_SCALE")
        .env_remove("MDDOG_DISPLAY_SCALE")
        .envs(env.iter().copied())
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave));
    // SAFETY: the hook makes only async-signal-safe calls, and run_as_job runs in the forked child as it requires.
    unsafe {
        cmd.pre_exec(move || {
            libc::setsid();
            libc::ioctl(0, libc::TIOCSCTTY as _, 0);
            if job {
                run_as_job();
            }
            Ok(())
        });
    }
    let child = cmd.spawn().unwrap();
    // SAFETY: openpty returned a new fd that nothing else owns.
    let tty = unsafe { std::fs::File::from_raw_fd(master) };
    let out = Arc::new(Mutex::new(Vec::new()));
    let (reader, mut writer, seen) = (tty.try_clone().unwrap(), tty.try_clone().unwrap(), out.clone());
    std::thread::spawn(move || {
        // The read fails once the viewer and everything it started have closed the terminal.
        let _slot = slot;
        let mut reader = reader;
        let mut buf = vec![0; 1 << 16];
        let mut answered = false;
        while let Ok(n @ 1..) = reader.read(&mut buf) {
            let mut all = seen.lock().unwrap();
            all.extend_from_slice(&buf[..n]);
            if !answered && find(&all, b"\x1b[c").is_some() {
                answered = true;
                writer.write_all(&reply).unwrap();
            }
        }
    });

    Viewer { child, tty, out }
}

fn resize(tty: &std::fs::File, size: libc::winsize) {
    use std::os::fd::AsRawFd;
    // SAFETY: TIOCSWINSZ reads one winsize through the pointer, and tty is open.
    assert_eq!(unsafe { libc::ioctl(tty.as_raw_fd(), libc::TIOCSWINSZ, &size) }, 0);
}

fn signal(pid: i32, sig: i32) {
    // SAFETY: kill takes plain integers and touches no memory.
    unsafe { libc::kill(pid, sig) };
}

/// Acts as a small job-control shell. The kernel drops SIGTSTP for an orphaned
/// process group, and a session leader's group is one, so the viewer runs in
/// its own foreground group under this process, as it does under a real shell.
/// This process copies the viewer's stops and exit status, so the test can
/// `waitpid` it as if it were the viewer.
///
/// # Safety
///
/// Call only from a `pre_exec` hook, in the forked child before exec. It forks again and
/// never returns in the parent.
unsafe fn run_as_job() {
    // SAFETY: only async-signal-safe libc calls on plain integers and local out-pointers; the caller is a forked child.
    unsafe {
        let pid = libc::fork();
        if pid == 0 {
            libc::setpgid(0, 0);
            let mut ttou: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut ttou);
            libc::sigaddset(&mut ttou, libc::SIGTTOU);
            libc::sigprocmask(libc::SIG_BLOCK, &ttou, std::ptr::null_mut());
            libc::tcsetpgrp(0, libc::getpid());
            libc::sigprocmask(libc::SIG_UNBLOCK, &ttou, std::ptr::null_mut());
            return;
        }
        // Closes spawn's exec-error pipe, or spawn waits for this process to exit.
        for fd in 3..1024 {
            libc::close(fd);
        }
        let mut st = 0;
        loop {
            if libc::waitpid(pid, &mut st, libc::WUNTRACED) < 0 {
                continue;
            }
            if libc::WIFSTOPPED(st) {
                libc::kill(libc::getpid(), libc::SIGSTOP);
                libc::kill(pid, libc::SIGCONT);
            } else if libc::WIFEXITED(st) {
                libc::_exit(libc::WEXITSTATUS(st));
            } else {
                libc::_exit(128 + libc::WTERMSIG(st));
            }
        }
    }
}

fn exits_within(child: &mut std::process::Child, limit: Duration) -> Option<bool> {
    let end = Instant::now() + limit;
    loop {
        if let Some(s) = child.try_wait().unwrap() {
            return Some(s.success());
        }
        if Instant::now() > end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn tmux_zellij_warp_and_otty_are_refused_before_any_escape() {
    for (env, why) in [(("TMUX", "/tmp/tmux-1/default,1,0"), "tmux"), (("ZELLIJ", "0"), "zellij"), (("TERM_PROGRAM", "WarpTerminal"), "Warp"), (("TERM_PROGRAM", "otty"), "Otty")] {
        let Viewer { mut child, out, .. } = open(GFM, 80, &[env]);
        wait_for(&out, 0, why.as_bytes());
        let exit = exits_within(&mut child, LIMIT);
        let _ = child.kill();
        assert_eq!(exit, Some(false), "{why} wasn't refused");
        // tmux takes the probe's graphics query as the pane title, so nothing may go out before the refusal.
        assert!(find(&out.lock().unwrap(), b"\x1b").is_none(), "{why} got an escape sequence");
    }
}

#[test]
fn otty_found_by_its_version_is_refused() {
    let reply = b"\x1b[6;38;18t\x1bP>|otty(1.6.5)\x1b\\\x1b_Gi=4001;OK\x1b\\\x1b_Gi=4002;OK\x1b\\\x1b_Gi=4003;OK\x1b\\\x1b[?62;4;22c".to_vec();
    let Viewer { mut child, out, .. } = start_replying(env!("CARGO_BIN_EXE_mdd").as_ref(), &[GFM], None, 80, (18, 38), reply, &[], false);
    wait_for(&out, 0, b"Otty doesn't support image cropping");
    let exit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    assert_eq!(exit, Some(false), "Otty wasn't refused");
}

/// A `PATH` that finds a fake `tmux` running `script` first.
fn fake_tmux(name: &str, script: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch(name);
    let tmux = dir.join("tmux");
    std::fs::write(&tmux, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
    format!("{}:{}", dir.display(), std::env::var("PATH").unwrap_or_default())
}

#[test]
fn tmux_that_never_answers_is_refused() {
    let path = fake_tmux("tmux-stuck", "exec sleep 30");
    let Viewer { mut child, out, .. } = open(GFM, 80, &[("TMUX", "/tmp/tmux-1/default,1,0"), ("PATH", &path)]);
    wait_for(&out, 0, b"tmux");
    let exit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    assert_eq!(exit, Some(false), "a stuck tmux wasn't refused");
    assert!(find(&out.lock().unwrap(), b"\x1b").is_none(), "a stuck tmux got an escape sequence");
}

#[test]
fn tmux_without_images_says_how_to_get_one_with_images() {
    let path = fake_tmux("tmux-3.8", "echo \" $(date +%s) 256,clipboard,kittygraphics,sync\"");
    let Viewer { mut child, out, .. } = open(GFM, 80, &[("TMUX", "/tmp/tmux-1/default,1,0"), ("PATH", &path)]);
    let exit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    assert_eq!(exit, Some(false), "a tmux without images wasn't refused");
    let text = String::from_utf8_lossy(&out.lock().unwrap()).replace(['\r', '\n'], "");
    assert!(text.contains("brew install --HEAD tmux"), "the refusal doesn't say how to get a tmux with images: {text}");
    assert!(text.contains("--enable-images"), "the refusal doesn't say how to build a tmux with images: {text}");
}

#[test]
fn tmux_that_learns_the_terminal_late_runs() {
    let script = "dir=$(dirname \"$0\")\nif [ -e \"$dir/asked\" ]; then echo \"1 $(date +%s) 256,kittygraphics\"; else touch \"$dir/asked\"; echo \"1 $(date +%s) 256\"; fi";
    let path = fake_tmux("tmux-late", script);
    let Viewer { mut child, mut tty, out } = open(GFM, 80, &[("TMUX", "/tmp/tmux-1/default,1,0"), ("PATH", &path)]);
    wait_for(&out, 0, b"a=p,");
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    assert_eq!(quit, Some(true));
}

#[test]
fn tmux_that_fails_once_while_learning_runs() {
    let script = "dir=$(dirname \"$0\")\nn=$(cat \"$dir/n\" 2>/dev/null || echo 0)\necho $((n + 1)) > \"$dir/n\"\ncase $n in 0) echo \"1 $(date +%s) 256\" ;; 1) exit 1 ;; *) echo \"1 $(date +%s) 256,kittygraphics\" ;; esac";
    let path = fake_tmux("tmux-flaky", script);
    let Viewer { mut child, mut tty, out } = open(GFM, 80, &[("TMUX", "/tmp/tmux-1/default,1,0"), ("PATH", &path)]);
    wait_for(&out, 0, b"a=p,");
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    assert_eq!(quit, Some(true));
}

#[test]
fn tmux_that_passes_images_runs() {
    let path = fake_tmux("tmux", "echo \"1 $(date +%s) 256,clipboard,kittygraphics,sync\"");
    let Viewer { mut child, mut tty, out } = open(GFM, 80, &[("TMUX", "/tmp/tmux-1/default,1,0"), ("PATH", &path)]);
    wait_for(&out, 0, b"a=p,");
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    assert_eq!(quit, Some(true));
}

#[test]
fn piped_markdown_opens() {
    let shell = "printf '# Piped\\n' | \"$MDD\" -";
    let Viewer { mut child, mut tty, out } = start_exe("/bin/sh".as_ref(), &["-c", shell], None, 80, (18, 38), &[("MDD", env!("CARGO_BIN_EXE_mdd"))], false);
    wait_for(&out, 0, b"a=p,");
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    assert_eq!(quit, Some(true));
}

#[test]
fn typed_markdown_opens_after_ctrl_d() {
    let Viewer { mut child, mut tty, out } = open("-", 80, &[]);
    wait_for(&out, 0, b"Ctrl-D");
    tty.write_all(b"# Typed\n\x04").unwrap();
    wait_for(&out, 0, b"a=p,");
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    assert_eq!(quit, Some(true));
}

#[test]
fn ctrl_c_in_the_editor_keeps_the_viewer() {
    let Viewer { mut child, mut tty, out } = open(GFM, 80, &[("EDITOR", "sleep 2;:")]);
    wait_for(&out, 0, b"a=p,");
    tty.write_all(b"e").unwrap();
    let left = wait_for(&out, 0, b"\x1b[?1049l");
    std::thread::sleep(Duration::from_millis(300));
    tty.write_all(b"\x03").unwrap();
    let back = wait_for(&out, left, b"\x1b[?1049h");
    wait_for(&out, back, b"Editor");
    // Checked before writing again: a viewer that quit has closed the pty, so the write would fail
    // with EIO and hide why.
    assert!(exits_within(&mut child, Duration::from_millis(1500)).is_none(), "Ctrl-C in the editor quit the viewer");
    wait_for(&out, back, b"a=p,");
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    assert_eq!(quit, Some(true));
}

#[test]
fn the_background_is_filled_after_the_editor() {
    let dir = scratch("edit-bg");
    std::fs::write(dir.join("mddog/config.toml"), "theme = \"obsidian-dark\"\n").unwrap();
    let file = dir.join("a.md");
    std::fs::write(&file, "# One\n").unwrap();
    let env = [("XDG_CONFIG_HOME", dir.to_str().unwrap()), ("EDITOR", "sh -c 'echo edited >> \"$0\"'")];
    let Viewer { mut child, mut tty, out } = open(file.to_str().unwrap(), 80, &env);
    wait_for(&out, 0, b"a=p,");
    tty.write_all(b"e").unwrap();
    let left = wait_for(&out, 0, b"\x1b[?1049l");
    let back = wait_for(&out, left, b"\x1b[?1049h");
    let shown = wait_for(&out, back, b"Reloaded");
    let clear = format!("{}\x1b[H\x1b[J", mddog::theme::builtin("obsidian-dark").unwrap().palette.reset());
    let filled = find(&out.lock().unwrap()[back..shown], clear.as_bytes()).is_some();
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(filled, "the screen kept the terminal's background after the editor");
}

#[test]
fn the_config_moves_keys_and_help_shows_them() {
    let dir = scratch("keys");
    std::fs::write(dir.join("mddog/config.toml"), "[keys]\nscreen_up = [\"PgUp\", \"b\"]\nquit = [\"x\"]\n").unwrap();
    let file = dir.join("a.md");
    std::fs::write(&file, "# One\n").unwrap();
    let env = [("XDG_CONFIG_HOME", dir.to_str().unwrap())];
    let Viewer { mut child, mut tty, out } = open(file.to_str().unwrap(), 80, &env);
    wait_for(&out, 0, b"a=p,");
    tty.write_all(b"q").unwrap();
    let kept = exits_within(&mut child, Duration::from_millis(500)).is_none();
    let from = out.lock().unwrap().len();
    tty.write_all(b"?").unwrap();
    let row = wait_for(&out, from, b"Up a screen");
    let shown = out.lock().unwrap()[from..row].rsplitn(2, |&c| c == b'\n').next().map(<[u8]>::to_vec).unwrap_or_default();
    let named = find(&shown, b"PgUp").is_some_and(|at| shown[at..].contains(&b'b')) && find(&shown, b"Ctrl-b").is_none();
    tty.write_all(b"x").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(kept, "q quit after the config moved quit to x");
    assert!(named, "help didn't name b for Up a screen: {}", String::from_utf8_lossy(&shown));
    assert_eq!(quit, Some(true), "x didn't quit");
}

#[test]
fn sigint_outside_the_editor_quits() {
    let Viewer { mut child, out, .. } = open(GFM, 80, &[]);
    wait_for(&out, 0, b"a=p,");
    signal(child.id().cast_signed(), libc::SIGINT);
    let exit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    assert!(exit.is_some(), "SIGINT didn't quit the viewer");
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("mddog-help-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("mddog")).unwrap();
    // The file list shows folders, and the config folders are not what a test lists.
    // An .ignore file, since the list shows gitignored folders.
    std::fs::write(dir.join(".ignore"), "/mddog/\n/cfg/\n").unwrap();
    dir
}

#[test]
fn a_save_during_startup_is_shown() {
    let dir = scratch("startup");
    let file = dir.join("a.md");
    std::fs::write(&file, "# One\n").unwrap();
    let Viewer { mut child, mut tty, out } = open(file.to_str().unwrap(), 80, &[]);
    wait_for(&out, 0, b"\x1b[c");
    std::fs::write(&file, "# Two\n").unwrap();
    wait_for(&out, 0, b"a=p,");
    let end = Instant::now() + LIMIT;
    while find(&out.lock().unwrap(), b"Reloaded").is_none() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    let reloaded = find(&out.lock().unwrap(), b"Reloaded").is_some();
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(reloaded, "the save made before the watcher started was never shown");
}

#[test]
fn an_image_that_never_loads_does_not_stall_the_page() {
    let dir = scratch("noload");
    // A FIFO with no writer never finishes a read, so an image read that waits on it would hang the page.
    let fifo = std::ffi::CString::new(dir.join("stall.png").to_str().unwrap()).unwrap();
    // SAFETY: fifo is a NUL-terminated path that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let file = dir.join("a.md");
    std::fs::write(&file, "# Alpha\n\n![](stall.png)\n\n## Alpha two\n").unwrap();
    let Viewer { mut child, mut tty, out } = open(file.to_str().unwrap(), 100, &[("XDG_CONFIG_HOME", dir.to_str().unwrap())]);
    wait_for(&out, 0, b"a=p,");
    let before = out.lock().unwrap().len();
    tty.write_all(b"t").unwrap();
    let end = Instant::now() + LIMIT;
    while find(&out.lock().unwrap()[before..], b"Alpha two").is_none() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    let kept = find(&out.lock().unwrap()[before..], b"Alpha two").is_some();
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(kept, "the table of contents lost the headings after the image");
}

/// The last `top=` the viewer traced after the line that contains `after`, once one is there and no glide is under way.
fn top_after(trace: &std::path::Path, after: &str) -> String {
    view_top_after(trace, after).split('@').next().unwrap_or_default().to_string()
}

fn offset_after(trace: &std::path::Path, after: &str) -> f64 {
    view_top_after(trace, after).rsplit_once('@').and_then(|(_, o)| o.parse().ok()).unwrap()
}

fn view_top_after(trace: &std::path::Path, after: &str) -> String {
    let end = Instant::now() + LIMIT;
    // A view line is still gliding while the drawn `px` differs from where `scroll` and `phase` put the view.
    let field = |l: &str, k: &str| -> Option<String> { Some(l.split_once(&format!(" {k}="))?.1.split(' ').next()?.to_string()) };
    let num = |l: &str, k: &str| field(l, k)?.parse::<u32>().ok();
    let settled = |l: &str| Some(num(l, "px")? == num(l, "scroll")? * field(l, "cell")?.split_once('x')?.1.parse::<u32>().ok()? + num(l, "phase")?);
    loop {
        let log = std::fs::read_to_string(trace).unwrap_or_default();
        if let Some(i) = log.rfind(after)
            && let Some(last) = log[i..].lines().rev().find(|l| l.contains(" top="))
            && settled(last) == Some(true)
            && let Some(top) = last.split_once(" top=").map(|t| t.1)
        {
            return top.to_string();
        }
        assert!(Instant::now() < end, "no view after {after:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn backspace_after_a_resize_returns_to_the_same_text() {
    let dir = scratch("backwrap");
    let trace = dir.join("trace.log");
    let Viewer { mut child, mut tty, out } = open(GFM, 100, &[("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", dir.to_str().unwrap())]);
    wait_for(&out, 0, b"a=p,");
    tty.write_all(&b"j".repeat(60)).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let before = top_after(&trace, "key Char('j')");
    tty.write_all(b"5").unwrap();
    top_after(&trace, "key Char('5')");
    // A narrower terminal wraps the text onto more rows.
    let size = libc::winsize { ws_row: 40, ws_col: 60, ws_xpixel: 60 * 18, ws_ypixel: 40 * 38 };
    resize(&tty, size);
    top_after(&trace, "mark resize");
    std::thread::sleep(Duration::from_millis(500));
    tty.write_all(b"\x7f").unwrap();
    let back = top_after(&trace, "key Backspace");
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!before.is_empty());
    assert_eq!(back, before, "Backspace went to another place after a resize re-wrapped the page");
}

/// The last page size in the trace, as (scale, CSS width), after the `after` mark.
fn page_after(trace: &std::path::Path, after: &str) -> (f64, f64) {
    let end = Instant::now() + LIMIT;
    loop {
        let log = std::fs::read_to_string(trace).unwrap_or_default();
        if let Some(i) = log.rfind(after) {
            let scale = log[i..].lines().rev().find_map(|l| l.rsplit_once(", scale ").map(|s| s.1.trim().to_string()));
            let width = log[i..].lines().rev().find_map(|l| l.rsplit_once(" px, width ").and_then(|w| w.1.strip_suffix(" px")).map(str::to_string));
            if let (Some(s), Some(w)) = (scale, width) {
                return (s.parse().unwrap(), w.parse().unwrap());
            }
        }
        assert!(Instant::now() < end, "no page size after {after:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_page_zooms_with_the_terminal_font() {
    let dir = scratch("zoom");
    let trace = dir.join("trace.log");
    let tiles = dir.join("tiles");
    std::fs::create_dir_all(&tiles).unwrap();
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("MDDOG_DISPLAY_SCALE", "2"), ("MDDOG_DUMP_TILES", tiles.to_str().unwrap()), ("XDG_CONFIG_HOME", dir.to_str().unwrap())];
    let Viewer { mut child, mut tty, out } = open(GFM, 100, &env);
    wait_for(&out, 0, b"a=p,");
    let start = page_after(&trace, "terminal probed");
    tty.write_all(b"]]]]]]").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let top = top_after(&trace, "key Char(']')");
    // A font twice as big in the same window: half the cells, each twice as big.
    let sent = out.lock().unwrap().len();
    resize(&tty, libc::winsize { ws_row: 20, ws_col: 50, ws_xpixel: 100 * 18, ws_ypixel: 40 * 38 });
    wait_trace(&trace, "mark resize");
    let zoomed = page_after(&trace, "mark resize");
    let zoomed_top = top_after(&trace, "mark resize");
    wait_for(&out, sent, b"a=p,");
    resize(&tty, libc::winsize { ws_row: 40, ws_col: 100, ws_xpixel: 100 * 18, ws_ypixel: 40 * 38 });
    let end = Instant::now() + LIMIT;
    let back = loop {
        let back = page_after(&trace, "mark resize");
        if back == start || Instant::now() > end {
            break back;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    // Tiles span the pane's pixels and no more at any zoom, so the image quota holds. The width sits at bytes 16..20 of a PNG.
    let widths: Vec<u32> = std::fs::read_dir(&tiles).unwrap().filter_map(|e| std::fs::read(e.ok()?.path()).ok()?.get(16..20).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))).collect();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(start, (2.0, 900.0), "the page at startup is not at the display's scale");
    assert_eq!(zoomed, (4.0, 450.0), "the page did not zoom with the font");
    assert!(!top.is_empty());
    assert_eq!(zoomed_top, top, "the zoom moved the view to other content");
    assert_eq!(back, start, "the page did not come back to its startup size");
    assert!(!widths.is_empty() && widths.iter().all(|&w| w == 100 * 18), "tiles are not the pane's width: {widths:?}");
}

#[test]
fn mddog_scale_zooms_the_page_on_top_of_the_display_s_scale() {
    let dir = scratch("user-zoom");
    let trace = dir.join("trace.log");
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("MDDOG_DISPLAY_SCALE", "2"), ("MDDOG_SCALE", "1.5"), ("XDG_CONFIG_HOME", dir.to_str().unwrap())];
    let Viewer { mut child, mut tty, out } = open(GFM, 100, &env);
    wait_for(&out, 0, b"a=p,");
    let start = page_after(&trace, "terminal probed");
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(start, (3.0, 600.0), "the page is not 1.5 times the display's scale");
}

#[test]
fn a_resize_clears_without_erase_display_2() {
    // Rex frees every stored image on `CSI 2 J`, so the tiles a shorter pane keeps would all go again.
    let dir = scratch("clear");
    let trace = dir.join("trace.log");
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", dir.to_str().unwrap())];
    let Viewer { mut child, tty, out } = open(GFM, 100, &env);
    wait_for(&out, 0, b"a=p,");
    let sent = out.lock().unwrap().len();
    resize(&tty, libc::winsize { ws_row: 30, ws_col: 100, ws_xpixel: 100 * 18, ws_ypixel: 30 * 38 });
    wait_trace(&trace, "mark resize");
    let cleared = cleared_then_placed(&out, sent);
    let o = out.lock().unwrap()[sent..].to_vec();
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(cleared, "the resize didn't clear the screen");
    assert!(find(&o, b"\x1b[2J").is_none(), "the resize cleared with CSI 2 J");
}

#[test]
fn the_title_names_the_file_and_comes_back_on_quit() {
    // Rex and other terminals name the tab after the title, which else says only `mdd`.
    let Viewer { mut child, mut tty, out } = open(GFM, 100, &[]);
    wait_for(&out, 0, b"a=p,");
    let titled = wait_for(&out, 0, b"\x1b]2;gfm.md\x1b\\");
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let o = out.lock().unwrap().clone();
    let saved = find(&o, b"\x1b[22;0t").unwrap();
    assert!(saved < titled, "the title was set before the old one was saved");
    assert!(find(&o[titled..], b"\x1b]2;\x1b\\\x1b[23;0t").is_some(), "quitting didn't bring the old title back");
}

#[test]
fn window_title_fills_in_the_file() {
    let dir = scratch("title-template");
    std::fs::write(dir.join("mddog/config.toml"), "window_title = \"{file} - mdd\"\n").unwrap();
    let Viewer { mut child, out, .. } = open(GFM, 100, &[("XDG_CONFIG_HOME", dir.to_str().unwrap())]);
    wait_for(&out, 0, b"\x1b]2;gfm.md - mdd\x1b\\");
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_empty_window_title_leaves_the_title_alone() {
    let dir = scratch("title-off");
    std::fs::write(dir.join("mddog/config.toml"), "window_title = \"\"\n").unwrap();
    let Viewer { mut child, mut tty, out } = open(GFM, 100, &[("XDG_CONFIG_HOME", dir.to_str().unwrap())]);
    wait_for(&out, 0, b"a=p,");
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let o = out.lock().unwrap().clone();
    let _ = std::fs::remove_dir_all(&dir);
    for seq in [&b"\x1b]2;"[..], b"\x1b[22;0t", b"\x1b[23;0t"] {
        assert!(find(&o, seq).is_none(), "sent {:?} with the title off", String::from_utf8_lossy(seq));
    }
}

#[test]
fn no_tiles_go_to_a_rex_pane_before_it_has_a_real_size() {
    // Rex stretches placed images over the same cells when the real cells come, so a page drawn at the stand-in
    // size flashes too big before it is drawn again.
    let dir = scratch("rex-unsized");
    let trace = dir.join("trace.log");
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("MDDOG_DISPLAY_SCALE", "2"), ("XDG_CONFIG_HOME", dir.to_str().unwrap()), ("TERM_PROGRAM", "rex")];
    let size = libc::winsize { ws_row: 24, ws_col: 80, ws_xpixel: 640, ws_ypixel: 384 };
    let Viewer { mut child, tty, out } = start_sized(env!("CARGO_BIN_EXE_mdd").as_ref(), &[GFM], None, size, probe_reply((8, 16)), &env, false);
    wait_trace(&trace, "terminal probed");
    std::thread::sleep(Duration::from_millis(1000));
    let early = find(&out.lock().unwrap(), b"a=p,").is_some();
    resize(&tty, libc::winsize { ws_row: 40, ws_col: 100, ws_xpixel: 100 * 18, ws_ypixel: 40 * 38 });
    wait_for(&out, 0, b"a=p,");
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!early, "tiles went to the pane at Rex's stand-in size");
}

#[test]
fn a_rex_placeholder_size_at_launch_is_no_font_zoom() {
    // Rex starts a block it opens from the CLI at 80x24 and 640x384 px, an 8x16 cell, until a window shows it.
    // The real cells that come then are the pane's size, not a font zoom.
    let dir = scratch("rex-placeholder");
    let trace = dir.join("trace.log");
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("MDDOG_DISPLAY_SCALE", "2"), ("XDG_CONFIG_HOME", dir.to_str().unwrap()), ("TERM_PROGRAM", "rex")];
    let size = libc::winsize { ws_row: 24, ws_col: 80, ws_xpixel: 640, ws_ypixel: 384 };
    let Viewer { mut child, tty, out } = start_sized(env!("CARGO_BIN_EXE_mdd").as_ref(), &[GFM], None, size, probe_reply((8, 16)), &env, false);
    wait_trace(&trace, "size read");
    resize(&tty, libc::winsize { ws_row: 40, ws_col: 100, ws_xpixel: 100 * 18, ws_ypixel: 40 * 38 });
    // may land in the first paint
    wait_trace(&trace, "mark size 100x40 cells");
    wait_for(&out, 0, b"a=p,");
    let shown = page_after(&trace, "mark size 100x40 cells");
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(shown, (2.0, 900.0), "the first real size was taken as a font zoom");
}

#[test]
fn a_rex_size_forced_before_launch_is_no_font_zoom() {
    let dir = scratch("rex-forced");
    let trace = dir.join("trace.log");
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("MDDOG_DISPLAY_SCALE", "2"), ("XDG_CONFIG_HOME", dir.to_str().unwrap()), ("TERM_PROGRAM", "rex")];
    let size = libc::winsize { ws_row: 40, ws_col: 140, ws_xpixel: 140 * 8, ws_ypixel: 40 * 16 };
    let Viewer { mut child, tty, out } = start_sized(env!("CARGO_BIN_EXE_mdd").as_ref(), &[GFM], None, size, probe_reply((8, 16)), &env, false);
    let drawn = wait_for(&out, 0, b"a=p,");
    resize(&tty, libc::winsize { ws_row: 40, ws_col: 100, ws_xpixel: 100 * 18, ws_ypixel: 40 * 38 });
    wait_trace(&trace, "mark resize");
    wait_for(&out, drawn, b"a=p,");
    let shown = page_after(&trace, "mark resize");
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(shown, (2.0, 900.0), "the first real size was taken as a font zoom");
}

#[test]
fn a_pane_without_pixels_at_launch_is_no_font_zoom() {
    // Rex starts a block it opens from the CLI at 80x24, with no pixel size and an 8x16 cell, until a window
    // shows it. The real cells that come then are the pane's size, not a font zoom.
    let dir = scratch("unsized");
    let trace = dir.join("trace.log");
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("MDDOG_DISPLAY_SCALE", "2"), ("XDG_CONFIG_HOME", dir.to_str().unwrap())];
    let Viewer { mut child, tty, out } = start_replying(env!("CARGO_BIN_EXE_mdd").as_ref(), &[GFM], None, 80, (0, 0), probe_reply((8, 16)), &env, false);
    wait_for(&out, 0, b"a=p,");
    let sent = out.lock().unwrap().len();
    resize(&tty, libc::winsize { ws_row: 40, ws_col: 100, ws_xpixel: 100 * 18, ws_ypixel: 40 * 38 });
    wait_trace(&trace, "mark resize");
    wait_for(&out, sent, b"a=p,");
    let shown = page_after(&trace, "mark resize");
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(shown, (2.0, 900.0), "the first real size was taken as a font zoom");
}

#[test]
fn the_file_list_from_the_theme_list_gives_the_page_back_its_width() {
    let dir = scratch("theme-list-file-list");
    let trace = dir.join("trace.log");
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("MDDOG_DISPLAY_SCALE", "2"), ("XDG_CONFIG_HOME", dir.to_str().unwrap())];
    let Viewer { mut child, mut tty, out } = open(GFM, 100, &env);
    wait_for(&out, 0, b"a=p,");
    let full = page_after(&trace, "terminal probed");
    tty.write_all(b"T").unwrap();
    wait_trace(&trace, "key Char('T')");
    let beside = page_after(&trace, "key Char('T')");
    tty.write_all(b"\x10").unwrap();
    wait_trace(&trace, "list drawn");
    tty.write_all(b"\x1b").unwrap();
    wait_trace(&trace, "key Esc");
    let back = page_after(&trace, "key Esc");
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(beside.1 < full.1, "the theme list didn't take its column: {beside:?} vs {full:?}");
    assert_eq!(back, full, "the page kept the theme list's column after the file list closed");
}

#[test]
fn a_theme_preview_paints_the_cells_in_the_new_background() {
    let dir = scratch("theme-preview-clear");
    std::fs::write(dir.join("mddog/config.toml"), "theme = \"github-light\"\n").unwrap();
    let trace = dir.join("trace.log");
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("MDDOG_DISPLAY_SCALE", "2"), ("XDG_CONFIG_HOME", dir.to_str().unwrap())];
    let Viewer { mut child, mut tty, out } = open(GFM, 100, &env);
    wait_for(&out, 0, b"a=p,");
    tty.write_all(b"T").unwrap();
    wait_trace(&trace, "key Char('T')");
    let before = quiet(&out);
    tty.write_all(b"j ").unwrap();
    wait_for(&out, before, b"a=p,");
    let after = quiet(&out);
    let sent = out.lock().unwrap()[before..after].to_vec();
    tty.write_all(b"\x1bq").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    let clear = format!("{}\x1b[H\x1b[J", mddog::theme::builtin("github-dark").unwrap().palette.reset());
    assert!(find(&sent, clear.as_bytes()).is_some(), "the cells kept the old theme's background");
}

fn reload_with(name: &str, reload: impl FnOnce(&Viewer), new_css: &str) -> (Vec<u8>, String) {
    let dir = scratch(name);
    std::fs::write(dir.join("mddog/config.toml"), "theme = \"mine.css\"\n").unwrap();
    let css = dir.join("mddog/mine.css");
    std::fs::write(&css, ":root{color-scheme:dark;--mddog-bg:#101010}").unwrap();
    let env = [("MDDOG_DISPLAY_SCALE", "2"), ("XDG_CONFIG_HOME", dir.to_str().unwrap())];
    let v = open(GFM, 100, &env);
    wait_for(&v.out, 0, b"a=p,");
    let before = quiet(&v.out);
    let tmp = dir.join("mddog/mine.css.tmp");
    std::fs::write(&tmp, new_css).unwrap();
    std::fs::rename(&tmp, &css).unwrap();
    let new = mddog::theme::file(&css).map(|t| format!("{}\x1b[H\x1b[J", t.palette.reset())).unwrap_or_default();
    reload(&v);
    let after = quiet(&v.out);
    let sent = v.out.lock().unwrap()[before..after].to_vec();
    let Viewer { mut child, mut tty, .. } = v;
    let _ = tty.write_all(b"q");
    let _ = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    (sent, new)
}

#[test]
fn r_reloads_a_changed_theme_file() {
    let (sent, new) = reload_with("reload-key", |v| (&v.tty).write_all(b"r").unwrap(), ":root{color-scheme:dark;--mddog-bg:#202a44}");
    assert!(find(&sent, new.as_bytes()).is_some(), "r kept the old theme");
    assert!(find(&sent, b"Reloaded the config").is_some(), "r said nothing");
}

#[test]
fn sigusr1_reloads_a_changed_theme_file() {
    let (sent, new) = reload_with("reload-signal", |v| signal(v.child.id() as i32, libc::SIGUSR1), ":root{color-scheme:dark;--mddog-bg:#202a44}");
    assert!(find(&sent, new.as_bytes()).is_some(), "SIGUSR1 kept the old theme");
}

#[test]
fn a_bad_theme_file_keeps_the_old_theme_and_says_why() {
    let (sent, _) = reload_with("reload-bad", |v| (&v.tty).write_all(b"r").unwrap(), ":root{color-scheme:dark;--mddog-bg:blue}");
    assert!(find(&sent, b"Kept the old config").is_some(), "a bad theme file said nothing");
    assert!(find(&sent, b"\x1b[H\x1b[J").is_none(), "a bad theme file redrew the page");
}

#[test]
fn a_reload_lists_the_files_the_new_extensions_name() {
    let dir = scratch("reload-list");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join("alpha.md"), "# Alpha title\n").unwrap();
    std::fs::write(dir.join("beta.txt"), "# Beta title\n").unwrap();
    let cfg = no_preview(&dir);
    let Viewer { mut child, mut tty, out } = start(&[], Some(&dir), 80, &[("XDG_CONFIG_HOME", cfg.to_str().unwrap())], false);
    let listed = wait_for(&out, 0, b"alpha.md");
    std::thread::sleep(Duration::from_millis(500));
    let before = !String::from_utf8_lossy(&out.lock().unwrap()).contains("beta.txt");
    std::fs::write(cfg.join("mddog/config.toml"), "[file_list]\nextensions = [\"md\", \"txt\"]\n[file_list.preview]\nshow_by_default = false\n").unwrap();
    signal(child.id() as i32, libc::SIGUSR1);
    wait_for(&out, listed, b"beta.txt");
    let _ = tty.write_all(b"\x03");
    let _ = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(before, "beta.txt was listed before the reload");
}

#[test]
fn a_reload_under_the_file_list_lays_the_page_out_again_when_the_list_closes() {
    let dir = scratch("reload-under-list");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join("a.md"), "# Alpha title\n\ntext\n").unwrap();
    let cfg = no_preview(&dir);
    let trace = dir.join("trace.log");
    let env = [("XDG_CONFIG_HOME", cfg.to_str().unwrap()), ("MDDOG_TRACE", trace.to_str().unwrap())];
    let Viewer { mut child, mut tty, out } = start(&["a.md"], Some(&dir), 80, &env, false);
    wait_for(&out, 0, b"a=p,");
    tty.write_all(b"\x10").unwrap();
    wait_trace(&trace, "key Ctrl('p')");
    std::fs::write(cfg.join("mddog/config.toml"), "max_width = 40\n[file_list.preview]\nshow_by_default = false\n").unwrap();
    signal(child.id() as i32, libc::SIGUSR1);
    quiet(&out);
    let seen = std::fs::read_to_string(&trace).unwrap_or_default().len();
    tty.write_all(b"\x1b").unwrap();
    let end = Instant::now() + LIMIT;
    let laid_out = loop {
        let log = std::fs::read_to_string(&trace).unwrap_or_default();
        if log[seen..].contains("laid out") {
            break true;
        }
        if Instant::now() > end {
            break false;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let _ = tty.write_all(b"q");
    let _ = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(laid_out, "the page kept its old layout after the list closed");
}

#[test]
fn a_reload_takes_new_keys() {
    let dir = scratch("reload-keys");
    std::fs::write(dir.join("mddog/config.toml"), "").unwrap();
    let Viewer { mut child, mut tty, out } = open(GFM, 80, &[("XDG_CONFIG_HOME", dir.to_str().unwrap())]);
    wait_for(&out, 0, b"a=p,");
    std::fs::write(dir.join("mddog/config.toml"), "[keys]\nquit = [\"x\"]\n").unwrap();
    tty.write_all(b"r").unwrap();
    wait_for(&out, 0, b"Reloaded the config");
    tty.write_all(b"x").unwrap();
    let quit = exits_within(&mut child, Duration::from_secs(5));
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(quit, Some(true), "x did not quit after the reload mapped it");
}

#[test]
fn a_reload_hands_web_links_to_the_terminal_when_open_links_changes() {
    let dir = scratch("reload-links");
    std::fs::write(dir.join("mddog/config.toml"), "open_links = \"command\"\n").unwrap();
    std::fs::write(dir.join("a.md"), "[web](https://example.com)\n").unwrap();
    let a = dir.join("a.md");
    let Viewer { mut child, mut tty, out } = open(a.to_str().unwrap(), 80, &[("XDG_CONFIG_HOME", dir.to_str().unwrap())]);
    wait_for(&out, 0, b"a=p,");
    let before = quiet(&out);
    let early = find(&out.lock().unwrap(), b";https://example.com\x1b\\").is_none();
    std::fs::write(dir.join("mddog/config.toml"), "open_links = \"terminal\"\n").unwrap();
    tty.write_all(b"r").unwrap();
    wait_for(&out, before, b";https://example.com\x1b\\");
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(early, "the link went to the terminal before the reload");
}

#[test]
fn hints_work_while_help_shows() {
    let Viewer { mut child, mut tty, out } = open(GFM, 100, &[]);
    wait_for(&out, 0, b"a=p,");
    let click = |tty: &mut std::fs::File, col: u16| tty.write_all(format!("\x1b[<0;{col};40M\x1b[<0;{col};40m").as_bytes()).unwrap();
    click(&mut tty, 64);
    wait_for(&out, 0, b"Press ? or Esc");
    std::thread::sleep(Duration::from_millis(300));
    let before = out.lock().unwrap().len();
    tty.write_all(b"j").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let placed = find(&out.lock().unwrap()[before..], b"a=p,").is_some();
    click(&mut tty, 55);
    std::thread::sleep(Duration::from_millis(400));
    click(&mut tty, 55);
    let quit = exits_within(&mut child, LIMIT) == Some(true);
    let _ = child.kill();
    assert!(!placed, "j scrolled the page under the help screen");
    assert!(quit, "two clicks on the q hint did not quit");
}

#[test]
fn closing_help_sends_the_page_again() {
    let Viewer { mut child, mut tty, out } = open(GFM, 70, &[]);
    wait_for(&out, 0, b"a=p,");
    tty.write_all(b"?").unwrap();
    wait_for(&out, 0, b"Press ? or Esc");
    let closed = quiet(&out);
    tty.write_all(b"?").unwrap();
    let place = wait_for(&out, closed, b"a=p,i=");
    let all = out.lock().unwrap().clone();
    let id: String = all[place + 6..].iter().take_while(|b| b.is_ascii_digit()).map(|&b| b as char).collect();
    let sent = find(&all[closed..], format!("t=d,i={id},q=2").as_bytes()).map(|i| closed + i);
    tty.write_all(b"q").unwrap();
    let _ = child.wait();
    assert!(sent.is_some_and(|s| s < place), "image {id} was placed after help closed but not sent again");
}

/// A terminal past its image quota deletes images without telling the viewer. The viewer learns of it when a placement
/// fails, and must then send the tile again.
#[test]
fn a_tile_the_terminal_dropped_is_sent_again() {
    let Viewer { mut child, mut tty, out } = open(GFM, 70, &[]);
    wait_for(&out, 0, b"a=p,i=");
    let before = quiet(&out);
    // The last placement: a late relayout sends the first tiles again under new ids.
    let id: String = {
        let all = out.lock().unwrap();
        let place = all.windows(6).rposition(|w| w == b"a=p,i=").unwrap();
        all[place + 6..].iter().take_while(|b| b.is_ascii_digit()).map(|&b| b as char).collect()
    };
    tty.write_all(format!("\x1b_Gi={id},p=1;ENOENT: image not found\x1b\\").as_bytes()).unwrap();
    let end = Instant::now() + LIMIT;
    let sent = loop {
        if let Some(i) = find(&out.lock().unwrap()[before..], b"a=t,") {
            break Some(i);
        }
        if Instant::now() > end {
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let checked = find(&out.lock().unwrap()[before..], format!("i={},p=2,", u32::MAX).as_bytes()).is_some();
    tty.write_all(b"q").unwrap();
    let _ = child.wait();
    assert!(sent.is_some(), "image {id} was reported gone but no tile went again");
    assert!(checked, "a loss did not check the other tiles");
}

/// Waits for the terminal output to stop growing, and returns its length. The quiet spell outlasts the viewer's
/// one-second idle fold, which redraws the page after the last key.
fn quiet(out: &Mutex<Vec<u8>>) -> usize {
    let end = Instant::now() + LIMIT;
    let mut len = out.lock().unwrap().len();
    loop {
        std::thread::sleep(Duration::from_millis(1500));
        let now = out.lock().unwrap().len();
        if now == len {
            return len;
        }
        assert!(Instant::now() < end, "the terminal output never stopped growing");
        len = now;
    }
}

/// Waits until `trace` holds `mark`, so a test acts on what the viewer has done rather than on a guess of how long it takes.
fn wait_trace(trace: &std::path::Path, mark: &str) {
    let end = Instant::now() + LIMIT;
    while !std::fs::read_to_string(trace).unwrap_or_default().contains(mark) {
        assert!(Instant::now() < end, "no {mark:?} in the trace");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Waits for a frame that clears the screen and then places the page, after `before`. The tiles the viewer prefetches
/// while idle can be placed before the frame, so the first placement doesn't tell.
fn cleared_then_placed(out: &Mutex<Vec<u8>>, before: usize) -> bool {
    let end = Instant::now() + LIMIT;
    loop {
        let o = out.lock().unwrap();
        if let Some(c) = find(&o[before..], b"\x1b[H\x1b[J")
            && find(&o[before + c..], b"a=p,").is_some()
        {
            return true;
        }
        if Instant::now() > end {
            return false;
        }
        drop(o);
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn closing_the_contents_clears_its_text() {
    let Viewer { mut child, mut tty, out } = open(GFM, 100, &[]);
    wait_for(&out, 0, b"a=p,");
    tty.write_all(b"t").unwrap();
    wait_for(&out, 0, b"CONTENTS");
    let closed = quiet(&out);
    tty.write_all(b"t").unwrap();
    let cleared = cleared_then_placed(&out, closed);
    tty.write_all(b"q").unwrap();
    let _ = child.wait();
    assert!(cleared, "the sidebar's text stayed on screen under the wider page");
}

#[test]
fn a_resize_clears_the_old_status_row() {
    let dir = scratch("resize");
    let trace = dir.join("trace.log");
    let Viewer { mut child, tty, out } = open(GFM, 100, &[("MDDOG_TRACE", trace.to_str().unwrap())]);
    wait_trace(&trace, "mark first paint sent");
    let before = out.lock().unwrap().len();
    let size = libc::winsize { ws_row: 30, ws_col: 90, ws_xpixel: 90 * 18, ws_ypixel: 30 * 38 };
    resize(&tty, size);
    wait_trace(&trace, "mark resize");
    let cleared = cleared_then_placed(&out, before);
    let mut tty = tty;
    tty.write_all(b"q").unwrap();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(cleared, "the status row stayed at its old row after a resize");
}

#[cfg(target_os = "macos")]
/// A copy of the binary with its own defaults domain, named after it, so a test can set the macOS
/// appearance that copy sees without changing the system's.
struct Appearance(std::path::PathBuf);

#[cfg(target_os = "macos")]
impl Appearance {
    fn new(dir: &std::path::Path) -> Self {
        let exe = dir.join(format!("mddog-appearance-{}", std::process::id()));
        if std::fs::hard_link(env!("CARGO_BIN_EXE_mdd"), &exe).is_err() {
            std::fs::copy(env!("CARGO_BIN_EXE_mdd"), &exe).unwrap();
        }
        Appearance(exe)
    }

    fn domain(&self) -> &str {
        self.0.file_name().unwrap().to_str().unwrap()
    }

    fn set(&self, style: &str) {
        let ok = Command::new("defaults").args(["write", self.domain(), "AppleInterfaceStyle", style]).status().unwrap().success();
        assert!(ok, "defaults write failed");
    }
}

#[cfg(target_os = "macos")]
impl Drop for Appearance {
    fn drop(&mut self) {
        let _ = Command::new("defaults").args(["delete", self.domain()]).status();
        let _ = std::fs::remove_file(std::path::Path::new(&std::env::var("HOME").unwrap()).join(format!("Library/Preferences/{}.plist", self.domain())));
    }
}

#[test]
fn help_follows_the_terminal_scheme() {
    let dir = scratch("scheme");
    std::fs::write(dir.join("mddog/config.toml"), "theme = \"light:github-light,dark:obsidian-dark\"\n").unwrap();
    let Viewer { mut child, mut tty, out } = open(GFM, 100, &[("XDG_CONFIG_HOME", dir.to_str().unwrap())]);
    let shown = wait_for(&out, 0, b"a=p,");
    let on = find(&out.lock().unwrap()[..shown], b"\x1b[?2031h").is_some();
    let asked = out.lock().unwrap().len();
    tty.write_all(b"\x1b[?997;2n").unwrap();
    wait_for(&out, asked, b"\x1b]11;?");
    tty.write_all(b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let before = out.lock().unwrap().len();
    tty.write_all(b"?").unwrap();
    let keys = wait_for(&out, before, b"Press ? or Esc");
    let clear = format!("{}\x1b[H\x1b[J", mddog::theme::builtin("github-light").unwrap().palette.reset());
    let light = find(&out.lock().unwrap()[before..keys], clear.as_bytes()).is_some();
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(on, "the viewer did not ask for scheme reports");
    assert!(light, "help kept the dark theme after the terminal turned light");
}

#[test]
fn a_scheme_change_under_the_file_list_waits_for_a_page() {
    let dir = scratch("scheme-list");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join("a.md"), "# A title\n").unwrap();
    std::fs::write(dir.join("mddog/config.toml"), "theme = \"light:github-light,dark:obsidian-dark\"\n").unwrap();
    let trace = dir.join("trace.log");
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", dir.to_str().unwrap())];
    let Viewer { mut child, mut tty, out } = start(&[], Some(&dir), 80, &env, false);
    wait_for(&out, 0, b"a.md");
    let loads = || std::fs::read_to_string(&trace).unwrap_or_default().matches("mark page loaded").count();
    tty.write_all(b"\x1b[?997;2n\x1b]11;rgb:ffff/ffff/ffff\x1b\\").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let before_open = loads();
    tty.write_all(b"\r").unwrap();
    wait_trace(&trace, "file opened");
    let opened = loads();
    tty.write_all(b"\x10").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    tty.write_all(b"\x1b[?997;1n\x1b]11;rgb:0d0d/1111/1717\x1b\\").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let listed = loads();
    tty.write_all(b"\x1b").unwrap();
    let end = Instant::now() + LIMIT;
    while loads() == listed && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    let closed = loads();
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(before_open, 0, "a scheme change laid out a page before any file was open");
    assert_eq!(listed, opened, "a scheme change laid out the hidden page while the list was up");
    assert_eq!(closed, listed + 1, "closing the list kept the page in the old theme");
}

#[test]
#[cfg(target_os = "macos")]
fn help_follows_an_appearance_change() {
    let dir = scratch("appearance");
    std::fs::write(dir.join("mddog/config.toml"), "theme = \"light:github-light,dark:obsidian-dark\"\n").unwrap();
    let mac = Appearance::new(&dir);
    mac.set("Light");
    let Viewer { mut child, mut tty, out } = start_replying(&mac.0, &[GFM], None, 100, (18, 38), silent_probe_reply((18, 38)), &[("XDG_CONFIG_HOME", dir.to_str().unwrap())], false);
    wait_for(&out, 0, b"a=p,");
    mac.set("Dark");
    std::thread::sleep(Duration::from_millis(500));
    let before = out.lock().unwrap().len();
    tty.write_all(b"?").unwrap();
    let keys = wait_for(&out, before, b"Press ? or Esc");
    let clear = format!("{}\x1b[H\x1b[J", mddog::theme::builtin("obsidian-dark").unwrap().palette.reset());
    let dark = find(&out.lock().unwrap()[before..keys], clear.as_bytes()).is_some();
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    drop(mac);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(dark, "help kept the light theme after the appearance turned dark");
}

fn help_draws_in(name: &str, theme: &str, exe: &std::path::Path, reply: Vec<u8>, env: &[(&str, &str)], step: impl FnOnce(&mut std::fs::File, &Mutex<Vec<u8>>)) -> bool {
    let dir = scratch(name);
    std::fs::write(dir.join("mddog/config.toml"), "theme = \"light:github-light,dark:obsidian-dark\"\n").unwrap();
    let env: Vec<(&str, &str)> = [("XDG_CONFIG_HOME", dir.to_str().unwrap())].into_iter().chain(env.iter().copied()).collect();
    let Viewer { mut child, mut tty, out } = start_replying(exe, &[GFM], None, 100, (18, 38), reply, &env, false);
    wait_for(&out, 0, b"a=p,");
    step(&mut tty, &out);
    let before = out.lock().unwrap().len();
    tty.write_all(b"?").unwrap();
    let keys = wait_for(&out, before, b"Press ? or Esc");
    let clear = format!("{}\x1b[H\x1b[J", mddog::theme::builtin(theme).unwrap().palette.reset());
    let drawn = find(&out.lock().unwrap()[before..keys], clear.as_bytes()).is_some();
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    drawn
}

#[test]
#[cfg(target_os = "macos")]
fn the_terminal_answer_beats_the_macos_setting() {
    let dir = scratch("beats-macos");
    let mac = Appearance::new(&dir);
    mac.set("Dark");
    let reply = [b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\".as_slice(), &silent_probe_reply((18, 38))].concat();
    let light = help_draws_in("beats-macos-run", "github-light", &mac.0, reply, &[], |_, _| {});
    drop(mac);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(light, "a light terminal showed the dark theme under a dark macOS");
}

#[test]
#[cfg(not(target_os = "macos"))]
fn the_desktop_setting_decides_when_the_terminal_is_silent() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("portal");
    let gdbus = dir.join("gdbus");
    std::fs::write(&gdbus, "#!/bin/sh\ncase \"$*\" in\n*NameHasOwner*) echo '(true,)' ;;\n*Settings.Read*) echo '(<<uint32 1>>,)' ;;\nesac\n").unwrap();
    std::fs::set_permissions(&gdbus, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap_or_default());
    let dark = help_draws_in("portal-run", "obsidian-dark", env!("CARGO_BIN_EXE_mdd").as_ref(), silent_probe_reply((18, 38)), &[("PATH", &path)], |_, _| {});
    let _ = std::fs::remove_dir_all(&dir);
    assert!(dark, "a silent terminal did not take the desktop's dark setting");
}

#[test]
fn a_late_scheme_report_corrects_a_stale_answer() {
    let light = help_draws_in("late-report", "github-light", env!("CARGO_BIN_EXE_mdd").as_ref(), rex_probe_reply((18, 38)), &[], |tty, _| {
        tty.write_all(b"\x1b[?997;2n").unwrap();
        std::thread::sleep(Duration::from_millis(500));
    });
    assert!(light, "a later light report kept the stale dark theme");
}

#[test]
fn a_terminal_with_no_background_answer_is_asked_again() {
    let light = help_draws_in("asked-again", "github-light", env!("CARGO_BIN_EXE_mdd").as_ref(), rex_probe_reply((18, 38)), &[], |tty, out| {
        let probed = wait_for(out, 0, b"\x1b[c");
        wait_for(out, probed, b"\x1b]11;?");
        tty.write_all(b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\").unwrap();
        std::thread::sleep(Duration::from_millis(500));
    });
    assert!(light, "the viewer did not ask for the background again, or kept the stale dark theme");
}

#[test]
fn a_resize_asks_the_scheme_again() {
    let dir = scratch("resize-scheme");
    let trace = dir.join("trace.log");
    let Viewer { mut child, tty, out } = open(GFM, 100, &[("MDDOG_TRACE", trace.to_str().unwrap())]);
    wait_trace(&trace, "mark first paint sent");
    let before = out.lock().unwrap().len();
    resize(&tty, libc::winsize { ws_row: 30, ws_col: 90, ws_xpixel: 90 * 18, ws_ypixel: 30 * 38 });
    wait_trace(&trace, "mark resize");
    let asked = wait_for(&out, before, b"\x1b]11;?");
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(asked > before);
}

#[test]
fn a_return_from_the_editor_asks_the_background_again() {
    let dir = scratch("edit-scheme");
    let file = dir.join("a.md");
    std::fs::write(&file, "# One\n").unwrap();
    let env = [("XDG_CONFIG_HOME", dir.to_str().unwrap()), ("EDITOR", "true")];
    let Viewer { mut child, mut tty, out } = open(file.to_str().unwrap(), 80, &env);
    wait_for(&out, 0, b"a=p,");
    tty.write_all(b"e").unwrap();
    let left = wait_for(&out, 0, b"\x1b[?1049l");
    let back = wait_for(&out, left, b"\x1b[?1049h");
    let asked = wait_for(&out, back, b"\x1b]11;?");
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(asked > back);
}

#[test]
fn help_flag_points_to_the_key_screen() {
    let out = Command::new(env!("CARGO_BIN_EXE_mdd")).arg("--help").env("MDDOG_CACHE_DIR", test_cache()).output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(out.status.success());
    assert!(text.contains("press ? to list the keys"), "{text}");
    assert!(!text.contains(mddog::viewer::keys::SECTIONS[0].rows[0].what), "{text}");
}

#[test]
fn ctrl_z_suspends_and_resumes() {
    suspends_and_resumes(b"\x1a", &[]);
}

#[test]
fn kitty_ctrl_z_suspends_and_resumes() {
    suspends_and_resumes(b"\x1b[122;5u", &[]);
}

/// Ctrl-Z sent as `key`. The viewer pops its kitty keyboard flags before it
/// leaves, so the shell gets legacy keys, and pushes them again on return.
/// Returns the output and where the viewer left the screen.
fn suspends_and_resumes(key: &[u8], env: &[(&str, &str)]) -> (Vec<u8>, usize) {
    let Viewer { mut child, mut tty, out } = launch(GFM, 80, env, true);
    let pid = child.id() as libc::pid_t;
    wait_for(&out, 0, b"a=p,");
    let start = out.lock().unwrap().len();
    tty.write_all(key).unwrap();
    let left = wait_for(&out, 0, b"\x1b[?1049l");
    assert!(find(&out.lock().unwrap()[start..left], b"\x1b[<1u").is_some(), "the keyboard flags stayed pushed in the shell");
    let end = Instant::now() + LIMIT;
    let mut st = 0;
    // SAFETY: st is a valid out-pointer for the status.
    while unsafe { libc::waitpid(pid, &mut st, libc::WUNTRACED | libc::WNOHANG) } == 0 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    let stopped = libc::WIFSTOPPED(st);
    let early = find(&out.lock().unwrap()[left..], b"\x1b[?1049h").is_some();
    signal(pid, libc::SIGCONT);
    let back = wait_for(&out, left, b"\x1b[?1049h");
    wait_for(&out, back, b"\x1b[>1u");
    wait_for(&out, back, b"a=p,");
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    assert!(stopped, "Ctrl-Z did not stop the viewer");
    assert!(!early, "the viewer came back before SIGCONT");
    assert_eq!(quit, Some(true));
    let o = out.lock().unwrap().clone();
    (o, left)
}

const TOKEN: &str = "dummy-token-replace-me";

/// One OSC 7577 report: its keys in order, and the body the mac covers.
struct Report {
    keys: Vec<(String, String)>,
    body: String,
}

impl Report {
    fn get(&self, key: &str) -> Option<&str> {
        self.keys.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    fn argv(&self) -> Vec<String> {
        self.get("argv").unwrap().split(',').map(|a| String::from_utf8(unbase64(a)).unwrap()).collect()
    }

    fn mac_ok(&self) -> bool {
        use sha2::Digest;
        let want: String = sha2::Sha256::digest(format!("{}:{TOKEN}", self.body)).iter().map(|b| format!("{b:02x}")).collect();
        self.keys.last().is_some_and(|(k, v)| k == "mac" && *v == want)
    }
}

fn unbase64(s: &str) -> Vec<u8> {
    let abc = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bits: Vec<u32> = s.trim_end_matches('=').bytes().map(|c| abc.iter().position(|&a| a == c).unwrap() as u32).collect();
    let mut out = Vec::new();
    for q in bits.chunks(4) {
        let n = q.iter().enumerate().fold(0u32, |n, (i, &b)| n | (b << (18 - 6 * i)));
        out.extend_from_slice(&n.to_be_bytes()[1..q.len()]);
    }
    out
}

fn reports(out: &[u8]) -> Vec<Report> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(i) = find(&out[at..], b"\x1b]7577;") {
        let start = at + i + 7;
        let Some(len) = find(&out[start..], b"\x1b\\") else { break };
        let seq = std::str::from_utf8(&out[start..start + len]).unwrap();
        let (body, _) = seq.rsplit_once(":mac=").unwrap();
        let keys = seq.split(':').map(|kv| kv.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())).unwrap()).collect();
        found.push(Report { keys, body: body.to_string() });
        at = start + len;
    }
    found
}

/// Waits for report number `n`, counting from 1.
fn wait_report(out: &Mutex<Vec<u8>>, n: usize) -> Report {
    let end = Instant::now() + LIMIT;
    loop {
        if let Some(r) = reports(&out.lock().unwrap()).into_iter().nth(n - 1) {
            return r;
        }
        assert!(Instant::now() < end, "no resume report {n}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn same_file(a: &str, b: &std::path::Path) -> bool {
    std::path::Path::new(a).is_absolute() && std::fs::canonicalize(a).unwrap() == std::fs::canonicalize(b).unwrap()
}

#[test]
fn the_resume_report_names_the_file_and_follows_a_switch() {
    let dir = scratch("resume");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join("alpha.md"), "# Alpha title\n").unwrap();
    std::fs::write(dir.join("beta.md"), "# Beta title\n").unwrap();
    let cfg = no_preview(&dir);
    let env = [("XDG_CONFIG_HOME", cfg.to_str().unwrap()), ("OSC7577_TOKEN", TOKEN)];
    let Viewer { mut child, mut tty, out } = start(&["alpha.md"], Some(&dir), 80, &env, false);
    let first = wait_report(&out, 1);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let shown = wait_for(&out, 0, b"a=p,");
    tty.write_all(b"\x10").unwrap();
    wait_for(&out, shown, FILE_ICON);
    let listed = wait_report(&out, 2);
    tty.write_all(b"bet\r").unwrap();
    let second = wait_report(&out, 3);
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let o = out.lock().unwrap().clone();
    let all = reports(&o);
    assert_eq!(quit, Some(true));
    assert_eq!(first.keys.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["pid", "time", "argv", "mac"]);
    assert_eq!(first.get("pid"), Some(child.id().to_string().as_str()));
    assert!(first.get("time").unwrap().parse::<u64>().unwrap().abs_diff(now) <= 60);
    let argv = first.argv();
    assert_eq!(argv.len(), 2, "{argv:?}");
    assert_eq!(argv[0], env!("CARGO_BIN_EXE_mdd"));
    assert!(same_file(&argv[1], &dir.join("alpha.md")), "{argv:?}");
    assert!(first.mac_ok());
    assert!(same_file(&listed.argv()[1], &dir), "{:?}", listed.argv());
    let argv = second.argv();
    assert!(same_file(&argv[1], &dir.join("beta.md")), "{argv:?}");
    assert!(second.mac_ok());
    let last = all.last().unwrap();
    assert_eq!(all.len(), 4);
    assert_eq!(last.get("clear"), Some("1"));
    assert_eq!(last.get("pid"), Some(child.id().to_string().as_str()));
    assert!(last.mac_ok());
    assert!(find(&o, TOKEN.as_bytes()).is_none(), "the token went to the terminal");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_code_page_keeps_the_resume_report_of_the_page_before() {
    let dir = scratch("resume-code");
    let trace = dir.join("trace.log");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join("a.md"), format!("[{}](app.ts)\n", "link text ".repeat(30))).unwrap();
    std::fs::write(dir.join("app.ts"), "export const a = 1\n").unwrap();
    let cfg = no_preview(&dir);
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", cfg.to_str().unwrap()), ("OSC7577_TOKEN", TOKEN), RETINA];
    let Viewer { mut child, mut tty, out } = start(&["a.md"], Some(&dir), 80, &env, false);
    wait_report(&out, 1);
    let shown = wait_for(&out, 0, b"a=p,");
    tty.write_all(b"\x1b[<0;20;3M\x1b[<0;20;3m").unwrap();
    wait_for(&out, shown, b" app.ts ");
    wait_count(&trace, "page loaded", 2);
    std::thread::sleep(Duration::from_millis(300));
    let before = reports(&out.lock().unwrap()).len();
    tty.write_all(b"\x10").unwrap();
    let listed = wait_report(&out, before + 1);
    tty.write_all(b"\x1b").unwrap();
    let back = wait_report(&out, before + 2);
    std::thread::sleep(Duration::from_millis(300));
    signal(child.id().cast_signed(), libc::SIGTERM);
    let _ = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let all = reports(&out.lock().unwrap());
    let names_a = |r: &Report| r.get("clear").is_none() && same_file(&r.argv()[1], &dir.join("a.md"));
    let listed_dir = same_file(&listed.argv()[1], &dir);
    let ok = (all.iter().all(|r| r.get("clear").is_none()), names_a(&back), all.last().is_some_and(names_a));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(listed_dir, "Ctrl-p didn't report the folder");
    assert_eq!(ok, (true, true, true), "a code page cleared the report, or Esc and the end didn't name a.md");
}

#[test]
fn the_editor_gets_no_resume_token() {
    let dir = scratch("resume-editor");
    let file = dir.join("a.md");
    std::fs::write(&file, "# One\n").unwrap();
    let env = [("OSC7577_TOKEN", TOKEN), ("EDITOR", "sh -c 'printf %s \"${OSC7577_TOKEN-unset}\" > \"$0.env\"'")];
    let Viewer { mut child, mut tty, out } = open(file.to_str().unwrap(), 80, &env);
    wait_report(&out, 1);
    wait_for(&out, 0, b"a=p,");
    tty.write_all(b"e").unwrap();
    let left = wait_for(&out, 0, b"\x1b[?1049l");
    wait_for(&out, left, b"\x1b[?1049h");
    let seen = std::fs::read_to_string(dir.join("a.md.env"));
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(seen.unwrap(), "unset");
}

#[test]
fn piped_input_sends_no_resume_report() {
    let shell = "printf '# Piped\\n' | \"$MDD\" -";
    let env = [("MDD", env!("CARGO_BIN_EXE_mdd")), ("OSC7577_TOKEN", TOKEN)];
    let Viewer { mut child, mut tty, out } = start_exe("/bin/sh".as_ref(), &["-c", shell], None, 80, (18, 38), &env, false);
    wait_for(&out, 0, b"a=p,");
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    quiet(&out);
    let all = reports(&out.lock().unwrap());
    assert_eq!(quit, Some(true));
    assert_eq!(all.len(), 1, "piped input sent a resume report");
    assert_eq!(all[0].get("clear"), Some("1"));
}

#[test]
fn help_version_and_headless_send_no_resume_report() {
    let env = [("OSC7577_TOKEN", TOKEN)];
    for arg in ["--help", "--version"] {
        let Viewer { mut child, out, .. } = start(&[arg], None, 80, &env, false);
        let quit = exits_within(&mut child, LIMIT);
        let _ = child.kill();
        quiet(&out);
        let o = out.lock().unwrap();
        assert_eq!(quit, Some(true), "{arg}");
        assert!(find(&o, b"mdd").is_some(), "{arg}");
        assert!(find(&o, b"\x1b]7577;").is_none(), "{arg}");
    }
    let Viewer { mut child, out, .. } = start(&["--headless", "40", GFM], None, 80, &env, false);
    wait_for(&out, 0, b"tiles");
    signal(child.id().cast_signed(), libc::SIGTERM);
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    quiet(&out);
    assert!(quit.is_some());
    assert!(find(&out.lock().unwrap(), b"\x1b]7577;").is_none());
}

#[test]
fn signals_send_no_resume_clear() {
    for sig in [libc::SIGTERM, libc::SIGHUP] {
        let Viewer { mut child, out, .. } = open(GFM, 80, &[("OSC7577_TOKEN", TOKEN)]);
        wait_report(&out, 1);
        wait_for(&out, 0, b"a=p,");
        signal(child.id().cast_signed(), sig);
        let quit = exits_within(&mut child, LIMIT);
        let _ = child.kill();
        quiet(&out);
        let all = reports(&out.lock().unwrap());
        assert!(quit.is_some(), "signal {sig}");
        assert_eq!(all.len(), 1, "signal {sig}");
        assert_eq!(all[0].get("clear"), None, "signal {sig}");
    }
}

#[test]
fn going_back_to_piped_input_sends_clear() {
    let dir = scratch("resume-piped-back");
    let trace = dir.join("trace.log");
    std::fs::write(dir.join("beta.md"), "# Beta title\n").unwrap();
    let shell = "printf '[beta](beta.md)\\n' | \"$MDD\" -";
    let env = [("MDD", env!("CARGO_BIN_EXE_mdd")), ("OSC7577_TOKEN", TOKEN), ("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", dir.to_str().unwrap())];
    let Viewer { mut child, mut tty, out } = start_exe("/bin/sh".as_ref(), &["-c", shell], Some(&dir), 80, (18, 38), &env, false);
    wait_for(&out, 0, b"a=p,");
    wait_count(&trace, "page loaded", 1);
    tty.write_all(b"fs").unwrap();
    let opened = wait_report(&out, 1);
    tty.write_all(b"\x7f").unwrap();
    let back = wait_report(&out, 2);
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    quiet(&out);
    let all = reports(&out.lock().unwrap());
    assert_eq!(quit, Some(true));
    assert!(same_file(&opened.argv()[1], &dir.join("beta.md")), "{:?}", opened.argv());
    assert!(opened.mac_ok());
    assert_eq!(back.get("clear"), Some("1"));
    assert!(back.mac_ok());
    assert_eq!(all.len(), 2, "a second clear at quit");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_quit_before_any_report_sends_clear() {
    let dir = scratch("resume-early-quit");
    let fifo = dir.join("slow.md");
    assert!(Command::new("mkfifo").arg(&fifo).status().unwrap().success());
    let Viewer { mut child, mut tty, out } = open(fifo.to_str().unwrap(), 80, &[("OSC7577_TOKEN", TOKEN)]);
    wait_for(&out, 0, b"\x1b[c");
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    quiet(&out);
    let first = reports(&out.lock().unwrap());
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join("alpha.md"), "# Alpha title\n").unwrap();
    std::fs::remove_file(&fifo).unwrap();
    let cfg = no_preview(&dir);
    let env = [("XDG_CONFIG_HOME", cfg.to_str().unwrap()), ("OSC7577_TOKEN", TOKEN)];
    let Viewer { mut child, mut tty, out } = start(&[], Some(&dir), 80, &env, false);
    wait_for(&out, 0, b"alpha.md");
    wait_for(&out, 0, b"\x1b[c");
    std::thread::sleep(Duration::from_millis(300));
    tty.write_all(b"\x1b").unwrap();
    let listed = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    quiet(&out);
    let list = reports(&out.lock().unwrap());
    assert_eq!(quit, Some(true));
    assert_eq!(first.len(), 1, "first render");
    assert_eq!(first[0].get("clear"), Some("1"));
    assert!(first[0].mac_ok());
    assert_eq!(listed, Some(true));
    assert_eq!(list.len(), 2, "file list");
    assert!(same_file(&list[0].argv()[1], &dir), "{:?}", list[0].argv());
    assert_eq!(list[1].get("clear"), Some("1"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_resume_report_keeps_a_symlink_path() {
    let dir = scratch("resume-link");
    std::fs::write(dir.join("target.md"), "# Target\n").unwrap();
    let link = dir.join("link.md");
    std::os::unix::fs::symlink("target.md", &link).unwrap();
    let Viewer { mut child, mut tty, out } = open(link.to_str().unwrap(), 80, &[("OSC7577_TOKEN", TOKEN)]);
    let first = wait_report(&out, 1);
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(quit, Some(true));
    assert_eq!(first.argv(), [env!("CARGO_BIN_EXE_mdd"), link.to_str().unwrap()]);
}

#[test]
fn the_resume_report_resolves_dot_dot_after_a_symlink() {
    let dir = scratch("resume-link-dots");
    std::fs::create_dir_all(dir.join("docs")).unwrap();
    std::fs::create_dir_all(dir.join("deep/inner")).unwrap();
    std::fs::write(dir.join("docs/a.md"), "# Docs\n").unwrap();
    std::fs::write(dir.join("deep/a.md"), "# Deep\n").unwrap();
    std::os::unix::fs::symlink("../deep/inner", dir.join("docs/link")).unwrap();
    let Viewer { mut child, mut tty, out } = open(dir.join("docs/link/../a.md").to_str().unwrap(), 80, &[("OSC7577_TOKEN", TOKEN)]);
    let first = wait_report(&out, 1);
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let real = std::fs::canonicalize(dir.join("deep/a.md")).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(quit, Some(true));
    assert_eq!(first.argv(), [env!("CARGO_BIN_EXE_mdd"), real.to_str().unwrap()]);
}

#[test]
fn a_pipe_path_sends_no_resume_report() {
    let shell = "\"$MDD\" <(printf '# Pipe title\\n')";
    let env = [("MDD", env!("CARGO_BIN_EXE_mdd")), ("OSC7577_TOKEN", TOKEN)];
    let Viewer { mut child, mut tty, out } = start_exe("/bin/bash".as_ref(), &["-c", shell], None, 80, (18, 38), &env, false);
    wait_for(&out, 0, b"a=p,");
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    quiet(&out);
    let all = reports(&out.lock().unwrap());
    assert_eq!(quit, Some(true));
    assert_eq!(all.len(), 1, "a pipe sent a resume report");
    assert_eq!(all[0].get("clear"), Some("1"));
}

#[test]
fn the_file_list_reports_its_folder() {
    let dir = scratch("resume-list");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join("alpha.md"), "# Alpha title\n").unwrap();
    let cfg = no_preview(&dir);
    let env = [("XDG_CONFIG_HOME", cfg.to_str().unwrap()), ("OSC7577_TOKEN", TOKEN)];
    let Viewer { mut child, mut tty, out } = start(&[], Some(&dir), 80, &env, false);
    let listed = wait_report(&out, 1);
    wait_for(&out, 0, b"alpha.md");
    tty.write_all(b"alpha\r").unwrap();
    let opened = wait_report(&out, 2);
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    assert_eq!(quit, Some(true));
    assert_eq!(listed.argv().len(), 2, "{:?}", listed.argv());
    assert_eq!(listed.argv()[0], env!("CARGO_BIN_EXE_mdd"));
    assert!(same_file(&listed.argv()[1], &dir), "{:?}", listed.argv());
    assert!(listed.mac_ok());
    assert!(same_file(&opened.argv()[1], &dir.join("alpha.md")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ctrl_p_reports_the_folder_and_esc_the_file_again() {
    let dir = scratch("resume-list-esc");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join("alpha.md"), "# Alpha title\n").unwrap();
    let cfg = no_preview(&dir);
    let env = [("XDG_CONFIG_HOME", cfg.to_str().unwrap()), ("OSC7577_TOKEN", TOKEN)];
    let Viewer { mut child, mut tty, out } = start(&["alpha.md"], Some(&dir), 80, &env, false);
    let first = wait_report(&out, 1);
    wait_for(&out, 0, b"a=p,");
    tty.write_all(b"\x10").unwrap();
    let listed = wait_report(&out, 2);
    tty.write_all(b"\x1b").unwrap();
    let back = wait_report(&out, 3);
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    assert_eq!(quit, Some(true));
    assert!(same_file(&listed.argv()[1], &dir), "{:?}", listed.argv());
    assert_eq!(back.argv(), first.argv());
    assert!(back.mac_ok());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ctrl_z_reports_again_after_resume() {
    let (o, left) = suspends_and_resumes(b"\x1a", &[("OSC7577_TOKEN", TOKEN)]);
    let before = reports(&o[..left]);
    let after = reports(&o[left..]);
    assert_eq!(before.len(), 1);
    assert!(after.len() >= 2, "no report after SIGCONT");
    assert!(after[0].argv() == before[0].argv() && after[0].mac_ok());
    assert_eq!(after.last().unwrap().get("clear"), Some("1"));
}

/// A config with the preview off, for tests that take the next image or file name on screen as the file that opened.
fn no_preview(dir: &std::path::Path) -> std::path::PathBuf {
    let cfg = dir.join("cfg");
    std::fs::create_dir_all(cfg.join("mddog")).unwrap();
    std::fs::write(cfg.join("mddog/config.toml"), "[file_list.preview]\nshow_by_default = false\n").unwrap();
    cfg
}

#[test]
fn saving_the_selected_file_redraws_its_preview_without_a_key() {
    let dir = scratch("listsave");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    let file = dir.join("a.md");
    std::fs::write(&file, "# A title\n").unwrap();
    let trace = dir.join("trace.log");
    let env = [("MDDOG_TRACE", trace.to_str().unwrap())];
    let Viewer { mut child, mut tty, out } = start(&[], Some(&dir), 80, &env, false);
    wait_for(&out, 0, b"a.md");
    wait_count(&trace, "preview sent", 1);
    let sent = std::fs::read_to_string(&trace).unwrap_or_default().matches("preview sent").count();
    std::thread::sleep(Duration::from_millis(1100));
    std::fs::write(&file, "# A title\n\nsaved\n").unwrap();
    wait_count(&trace, "preview sent", sent + 1);
    tty.write_all(b"\x03").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn deleting_the_selected_file_takes_its_preview_down() {
    let dir = scratch("listdelete");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    let file = dir.join("a.md");
    std::fs::write(&file, "# A title\n").unwrap();
    let trace = dir.join("trace.log");
    let env = [("MDDOG_TRACE", trace.to_str().unwrap())];
    let Viewer { mut child, mut tty, out } = start(&[], Some(&dir), 80, &env, false);
    wait_for(&out, 0, b"a.md");
    wait_count(&trace, "preview sent", 1);
    let before = out.lock().unwrap().len();
    std::fs::remove_file(&file).unwrap();
    wait_for(&out, before, b"can't show");
    tty.write_all(b"\x03").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[cfg(target_os = "macos")]
fn a_list_at_startup_takes_the_real_display_scale() {
    let dir = scratch("listscale");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join("a.md"), "# A title\n").unwrap();
    let trace = dir.join("trace.log");
    // A 1x display: the engine starts from a 2x guess, which the list must replace before it draws a preview.
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("MDDOG_DISPLAY_SCALE", "1")];
    let Viewer { mut child, mut tty, out } = start(&[], Some(&dir), 80, &env, false);
    wait_for(&out, 0, b"a.md");
    wait_trace(&trace, "scale guess was wrong");
    tty.write_all(b"\x03").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "macos")]
fn first_scale(dir: &std::path::Path, name: &str, cell: (u16, u16), remote: Option<(&str, &str)>) -> String {
    let trace = dir.join(format!("{name}-{}-{}.log", cell.1, remote.map_or("local", |r| r.0)));
    let env: Vec<_> = [("MDDOG_TRACE", trace.to_str().unwrap()), ("TERM_PROGRAM", name)].into_iter().chain(remote).collect();
    let reply = String::from_utf8(probe_reply(cell)).unwrap().replace("libghostty", &format!("{name} 1.0"));
    let Viewer { mut child, mut tty, .. } = start_replying(env!("CARGO_BIN_EXE_mdd").as_ref(), &[GFM], None, 80, cell, reply.into_bytes(), &env, false);
    wait_trace(&trace, "view px=");
    tty.write_all(b"\x03").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let log = std::fs::read_to_string(&trace).unwrap();
    let view = log.lines().find(|l| l.contains("view px=")).unwrap();
    view.split(" scale=").nth(1).unwrap().split(' ').next().unwrap().to_string()
}

#[test]
#[cfg(target_os = "macos")]
fn a_page_follows_the_scale_of_a_remote_screen() {
    let dir = scratch("remotescale");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, remote) in [("rex", None), ("kitty", Some(("SSH_CONNECTION", "192.0.2.1 50000 192.0.2.2 22"))), ("ghostty", Some(("HC_TERMINAL_ID", "1")))] {
        assert_eq!(first_scale(&dir, name, (8, 16), remote), "1", "{name}");
        assert_eq!(first_scale(&dir, name, (8, 17), remote), "1", "{name}");
        assert_eq!(first_scale(&dir, name, (16, 34), remote), "2", "{name}");
    }
    assert_eq!(first_scale(&dir, "kitty", (8, 17), None), first_scale(&dir, "kitty", (16, 34), None), "a local font's size doesn't tell the screen's scale");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[cfg(target_os = "macos")]
fn a_herdr_pane_shown_with_the_stand_in_s_cell_follows_the_remote_screen() {
    let dir = scratch("herdrstandin");
    std::fs::create_dir_all(&dir).unwrap();
    for (cell, scale) in [((9, 18), 1), ((17, 34), 2)] {
        let trace = dir.join(format!("{}.log", cell.1));
        let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("TERM_PROGRAM", "ghostty"), ("HC_TERMINAL_ID", "1")];
        let reply = String::from_utf8(probe_reply((9, 18))).unwrap().replace("libghostty", "ghostty 1.3.2-dev");
        let size = libc::winsize { ws_row: 40, ws_col: 120, ws_xpixel: 0, ws_ypixel: 0 };
        let Viewer { mut child, mut tty, out } = start_sized(env!("CARGO_BIN_EXE_mdd").as_ref(), &[GFM], None, size, reply.into_bytes(), &env, false);
        wait_trace(&trace, "view px=");
        let before = out.lock().unwrap().len();
        resize(&tty, libc::winsize { ws_row: 45, ws_col: 100, ..size });
        wait_for(&out, before, b"\x1b[16t");
        tty.write_all(format!("\x1b[6;{};{}t", cell.1, cell.0).as_bytes()).unwrap();
        wait_trace(&trace, &format!(" scale={scale} cell={}x{} rows=44 ", cell.0, cell.1));
        tty.write_all(b"\x03").unwrap();
        let _ = exits_within(&mut child, LIMIT);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[cfg(target_os = "macos")]
fn a_late_cell_answer_over_a_slow_link_sets_the_remote_scale() {
    let dir = scratch("latecell");
    std::fs::create_dir_all(&dir).unwrap();
    for (cell, scale) in [((8, 17), 1), ((16, 34), 2)] {
        let trace = dir.join(format!("{scale}.log"));
        let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("TERM_PROGRAM", "kitty"), ("SSH_CONNECTION", "192.0.2.1 50000 192.0.2.2 22")];
        let answer = format!("\x1b[6;{};{}t", cell.1, cell.0);
        let reply = String::from_utf8(probe_reply(cell)).unwrap().replace("libghostty", "kitty 1.0").replace(&answer, "");
        let Viewer { mut child, mut tty, .. } = start_replying(env!("CARGO_BIN_EXE_mdd").as_ref(), &[GFM], None, 80, cell, reply.into_bytes(), &env, false);
        wait_trace(&trace, "view px=");
        tty.write_all(answer.as_bytes()).unwrap();
        wait_trace(&trace, &format!("probe cell Some({cell:?}), scale {scale}"));
        tty.write_all(b"\x03").unwrap();
        let _ = exits_within(&mut child, LIMIT);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_pinned_scale_keeps_no_zoom_from_a_forced_rex_size() {
    let dir = scratch("rex-forced-pin");
    let trace = dir.join("trace.log");
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("MDDOG_DISPLAY_SCALE", "2"), ("XDG_CONFIG_HOME", dir.to_str().unwrap()), ("TERM_PROGRAM", "rex")];
    let size = libc::winsize { ws_row: 40, ws_col: 140, ws_xpixel: 140 * 8, ws_ypixel: 40 * 16 };
    let Viewer { mut child, tty, out } = start_sized(env!("CARGO_BIN_EXE_mdd").as_ref(), &[GFM], None, size, probe_reply((8, 16)), &env, false);
    wait_for(&out, 0, b"a=p,");
    std::thread::sleep(Duration::from_millis(700));
    resize(&tty, libc::winsize { ws_row: 40, ws_col: 100, ws_xpixel: 100 * 12, ws_ypixel: 40 * 24 });
    wait_trace(&trace, "mark size 100x40 cells");
    let shown = page_after(&trace, "mark size 100x40 cells");
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(shown.0, 2.0, "the first real size was taken as a font zoom");
}

#[test]
fn bare_mdd_lists_files_and_opens_one() {
    let dir = scratch("list");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("alpha.md"), "# Alpha title\n\ntext\n").unwrap();
    std::fs::write(dir.join("sub/beta.md"), "# Beta title\n\ntext\n").unwrap();
    let cfg = no_preview(&dir);
    let Viewer { mut child, mut tty, out } = start(&[], Some(&dir.join("sub")), 80, &[("XDG_CONFIG_HOME", cfg.to_str().unwrap())], false);
    let list = wait_for(&out, 0, b"alpha.md");
    let probe = wait_for(&out, 0, b"\x1b[c");
    // The list starts at the repo root. Enter on a folder lists it, with `..` first.
    tty.write_all(b"sub\r").unwrap();
    wait_for(&out, list, b"beta.md");
    wait_for(&out, list, UP_ICON);
    tty.write_all(b"\r").unwrap();
    let shown = wait_for(&out, probe, b"a=p,");
    wait_for(&out, shown, b"beta.md");
    // Ctrl-p comes back to the file's folder, and `..` goes up to the root.
    tty.write_all(b"\x10").unwrap();
    let again = wait_for(&out, shown, UP_ICON);
    tty.write_all(b"\x1b[A\r").unwrap();
    wait_for(&out, again, b"alpha.md");
    tty.write_all(b"alpha\r").unwrap();
    let alpha = wait_for(&out, again, b" alpha.md ");
    tty.write_all(b"\x7f").unwrap();
    wait_for(&out, alpha, b" beta.md ");
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(list < probe, "the list waited for the terminal probe");
    assert_eq!(quit, Some(true));
}

#[test]
fn ctrl_p_opens_in_the_file_s_folder_with_it_selected() {
    let dir = scratch("listfolder");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    for f in ["top.md", "sub/a.md", "sub/b.md", "sub/c.md"] {
        std::fs::create_dir_all(dir.join(f).parent().unwrap()).unwrap();
        std::fs::write(dir.join(f), "# T\n").unwrap();
    }
    let cfg = no_preview(&dir);
    let Viewer { mut child, mut tty, out } = start(&["sub/c.md"], Some(&dir), 80, &[("XDG_CONFIG_HOME", cfg.to_str().unwrap())], false);
    let shown = wait_for(&out, 0, b"a=p,");
    tty.write_all(b"\x10").unwrap();
    let list = wait_for(&out, shown, UP_ICON);
    let header = find(&out.lock().unwrap()[shown..], b"/sub").is_some();
    // Enter opens the selected file: the one that was shown, not the folder's first.
    tty.write_all(b"\r").unwrap();
    let again = wait_for(&out, list, b"a=p,");
    wait_for(&out, again, b" c.md ");
    let first = find(&out.lock().unwrap()[list..], b" a.md ").is_some();
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(header, "the header names the file's folder");
    assert!(!first, "the folder's first file opened");
    assert_eq!(quit, Some(true));
}

#[test]
fn a_selected_folder_shows_no_page_preview() {
    let dir = scratch("listpeek");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::create_dir_all(dir.join("d")).unwrap();
    std::fs::write(dir.join("d/inner.md"), "# Inner\n").unwrap();
    std::fs::write(dir.join("a.md"), "# A\n").unwrap();
    let trace = dir.join("trace.log");
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", dir.to_str().unwrap())];
    let Viewer { mut child, mut tty, out } = start_replying(env!("CARGO_BIN_EXE_mdd").as_ref(), &[dir.to_str().unwrap()], None, 80, (18, 38), probe_reply((18, 38)), &env, false);
    // The folder comes first, so it is selected, and what it holds shows as text.
    wait_for(&out, 0, b"inner.md");
    std::thread::sleep(Duration::from_millis(500));
    let sent = std::fs::read_to_string(&trace).unwrap_or_default().contains("preview sent");
    tty.write_all(b"\x1b[B").unwrap();
    wait_count(&trace, "preview sent", 1);
    // Back on the folder, the label names it, not the file shown before.
    let before = out.lock().unwrap().len();
    tty.write_all(b"\x1b[A").unwrap();
    let back = wait_for(&out, before, b" d/ ");
    std::thread::sleep(Duration::from_millis(300));
    let stale = find(&out.lock().unwrap()[back..], b" a.md").is_some();
    tty.write_all(b"\x03").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!sent, "a folder sent a page preview");
    assert!(!stale, "the label named the file shown before");
}

#[test]
fn a_pixel_click_in_the_list_follows_a_font_size_change() {
    let dir = scratch("listfont");
    let now = std::time::SystemTime::now();
    for i in 0..6u64 {
        let f = dir.join(format!("f{i}.md"));
        std::fs::write(&f, format!("# Title {i}\n")).unwrap();
        std::fs::File::options().write(true).open(&f).unwrap().set_modified(now - Duration::from_secs(60 * i)).unwrap();
    }
    let mut reply = probe_reply((18, 38));
    reply.splice(0..0, *b"\x1b[?1016;2$y");
    let trace = dir.join("trace.log");
    let cfg = no_preview(&dir);
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", cfg.to_str().unwrap())];
    let Viewer { mut child, tty, out } = start_replying(env!("CARGO_BIN_EXE_mdd").as_ref(), &[dir.to_str().unwrap()], None, 80, (18, 38), reply, &env, false);
    wait_for(&out, 0, b"\x1b[c");
    wait_for(&out, 0, b"f5.md");
    wait_trace(&trace, "size read");
    // A bigger font: the same 80 by 40 cells, 50 pixels tall.
    let before = out.lock().unwrap().len();
    let size = libc::winsize { ws_row: 40, ws_col: 80, ws_xpixel: 80 * 24, ws_ypixel: 40 * 50 };
    resize(&tty, size);
    // The list can redraw before the debounced resize is taken, and a click then uses the old cell height.
    // Only the trace tells the resize was taken.
    wait_trace(&trace, "mark resize");
    wait_for(&out, before, b"f5.md");
    // Row 6 holds the third file, f2.md.
    let (x, y) = (10 * 24 + 12, 5 * 50 + 25);
    let mut tty = tty;
    tty.write_all(format!("\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m").as_bytes()).unwrap();
    let opened = wait_for(&out, before, b"a=p,");
    // The status row names the file that opened.
    let end = Instant::now() + LIMIT;
    let named = loop {
        let o = out.lock().unwrap();
        if let Some(i) = (0..6).find(|i| find(&o[opened..], format!(" f{i}.md ").as_bytes()).is_some()) {
            break Some(i);
        }
        if Instant::now() > end {
            break None;
        }
        drop(o);
        std::thread::sleep(Duration::from_millis(20));
    };
    let f2 = named == Some(2);
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(f2, "the click opened another file: {:?}", String::from_utf8_lossy(&out.lock().unwrap()[opened..]).chars().filter(|c| c.is_ascii_graphic() || *c == ' ').collect::<String>().get(..400));
}

#[test]
fn the_wheel_scrolls_the_list_preview_under_the_pointer() {
    let dir = scratch("listwheel");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    let now = std::time::SystemTime::now();
    let long: String = (0..300).map(|i| format!("line {i}\n\n")).collect();
    std::fs::write(dir.join("a.md"), format!("# A title\n\n{long}")).unwrap();
    let b = dir.join("b.md");
    std::fs::write(&b, "# B title\n").unwrap();
    std::fs::File::options().write(true).open(&b).unwrap().set_modified(now - Duration::from_secs(600)).unwrap();
    let mut reply = probe_reply((18, 38));
    reply.splice(0..0, *b"\x1b[?1016;2$y");
    let trace = dir.join("trace.log");
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", dir.to_str().unwrap())];
    let Viewer { mut child, tty, out } = start_replying(env!("CARGO_BIN_EXE_mdd").as_ref(), &[dir.to_str().unwrap()], None, 80, (18, 38), reply, &env, false);
    wait_for(&out, 0, b"a.md");
    wait_count(&trace, "preview sent", 1);
    // 80 by 40 cells: the list takes rows 4 to 20 and the preview rows 22 to 39. Cell (10, 30) is in the preview.
    let mut tty = tty;
    tty.write_all(b"\x1b[<65;171;1121M").unwrap();
    wait_trace(&trace, "a.md top=114 ");
    // Cell (10, 5) is in the list: the selection moves, and the next file starts at its top.
    tty.write_all(b"\x1b[<65;171;171M").unwrap();
    wait_trace(&trace, "b.md top=0 ");
    tty.write_all(b"\x03").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A list over `a.md`, newest, and an older `b.md`, in 80 by 40 cells of 18 by 38 px: the list takes rows 4 to 20
/// and the preview rows 22 to 39.
fn preview_list(name: &str, a: &str) -> (std::path::PathBuf, std::path::PathBuf, Viewer) {
    let dir = scratch(name);
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join("a.md"), a).unwrap();
    let b = dir.join("b.md");
    std::fs::write(&b, "# B title\n").unwrap();
    std::fs::File::options().write(true).open(&b).unwrap().set_modified(std::time::SystemTime::now() - Duration::from_secs(600)).unwrap();
    let trace = dir.join("trace.log");
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", dir.to_str().unwrap())];
    let v = start_replying(env!("CARGO_BIN_EXE_mdd").as_ref(), &[dir.to_str().unwrap()], None, 80, (18, 38), probe_reply((18, 38)), &env, false);
    wait_for(&v.out, 0, b"a.md");
    wait_count(&trace, "preview sent", 1);
    (dir, trace, v)
}

/// The number after `key=` in `line`.
fn field(line: &str, key: &str) -> u32 {
    line.split(' ').find_map(|w| w.strip_prefix(key)).and_then(|v| v.parse().ok()).unwrap_or_else(|| panic!("no {key} in {line}"))
}

#[test]
fn the_preview_keys_scroll_the_list_preview_and_keep_the_selection() {
    let long: String = (0..300).map(|i| format!("line {i}\n\n")).collect();
    let (dir, trace, Viewer { mut child, mut tty, .. }) = preview_list("listkeys", &format!("# A title\n\n{long}"));
    // Ctrl-e three times: three rows of 38 px. Ctrl-f a screen, the preview's 18 rows less 2.
    tty.write_all(b"\x05\x05\x05").unwrap();
    wait_trace(&trace, "a.md top=114 ");
    tty.write_all(b"\x06").unwrap();
    wait_trace(&trace, &format!("a.md top={} ", 114 + 16 * 38));
    let tops = std::fs::read_to_string(&trace).unwrap().matches("a.md top=0 ").count();
    tty.write_all(b"\x02\x19\x19\x19").unwrap();
    wait_count(&trace, "a.md top=0 ", tops + 1);
    tty.write_all(b"\x03").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let log = std::fs::read_to_string(&trace).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!log.contains("b.md top="), "the selection moved");
}

#[test]
fn a_font_size_change_keeps_the_preview_on_the_same_text() {
    let words = "word ".repeat(40);
    let paras: String = (0..120).map(|i| format!("para {i} {words}\n\n")).collect();
    let (dir, trace, Viewer { mut child, tty, .. }) = preview_list("listfontanchor", &format!("# A title\n\n{paras}"));
    let mut tty = tty;
    tty.write_all(b"\x06\x06").unwrap();
    wait_trace(&trace, &format!("a.md top={} ", 2 * 16 * 38));
    // A bigger font in the same window, 60 by 30 cells of 24 by 50 px, so the text wraps again.
    resize(&tty, libc::winsize { ws_row: 30, ws_col: 60, ws_xpixel: 1440, ws_ypixel: 1520 });
    wait_trace(&trace, "mark resize");
    wait_trace(&trace, "preview settled");
    let log = std::fs::read_to_string(&trace).unwrap();
    let line = |mark: &str| log.lines().find(|l| l.contains(mark)).unwrap().to_string();
    let (anchor, settled) = (line("preview anchor"), line("preview settled"));
    let top = field(&settled, "top=");
    wait_trace(&trace, &format!("a.md top={top} "));
    let log = std::fs::read_to_string(&trace).unwrap();
    let after = &log[log.find("preview settled").unwrap()..];
    let placed = after.lines().find(|l| l.contains("preview placed") && l.contains(&format!("a.md top={top} "))).unwrap().to_string();
    tty.write_all(b"\x03").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = std::fs::remove_dir_all(&dir);
    assert_ne!(field(&anchor, "line="), 0);
    assert_eq!(field(&anchor, "line="), field(&placed, "line="), "{placed}");
}

#[test]
fn a_held_screen_key_shows_each_part_as_it_is_drawn() {
    let long: String = (0..300).map(|i| format!("line {i}\n\n")).collect();
    let (dir, trace, Viewer { mut child, mut tty, .. }) = preview_list("listheld", &format!("# A title\n\n{long}"));
    wait_trace(&trace, "a.md top=0 ");
    std::thread::sleep(Duration::from_millis(300));
    let start = std::fs::read_to_string(&trace).unwrap().len();
    for _ in 0..30 {
        tty.write_all(b"\x06").unwrap();
        std::thread::sleep(Duration::from_millis(15));
    }
    std::thread::sleep(Duration::from_millis(1500));
    let log = std::fs::read_to_string(&trace).unwrap()[start..].to_string();
    tty.write_all(b"\x03").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = std::fs::remove_dir_all(&dir);
    let drawn = log.matches("mark preview drawn").count();
    let mut parts: Vec<u32> = log.lines().filter(|l| l.contains("preview placed")).map(|l| field(l, "from=")).collect();
    parts.dedup();
    // A busy machine can draw two parts between places.
    assert!(drawn >= 3 && parts.len() * 2 > drawn, "{drawn} drawn, placed from {parts:?}");
}

#[test]
fn esc_in_the_startup_list_quits_and_in_a_file_goes_back() {
    let dir = scratch("listesc");
    std::fs::write(dir.join("a.md"), "# A title\n").unwrap();
    let cfg = no_preview(&dir);
    let env = [("XDG_CONFIG_HOME", cfg.to_str().unwrap())];
    let Viewer { mut child, mut tty, out } = start(&[dir.to_str().unwrap()], None, 80, &env, false);
    wait_for(&out, 0, FILE_ICON);
    wait_for(&out, 0, b"\x1b[c");
    std::thread::sleep(Duration::from_millis(300));
    tty.write_all(b"\r").unwrap();
    let shown = wait_for(&out, 0, b"a=p,");
    tty.write_all(b"\x10").unwrap();
    let list = wait_for(&out, shown, FILE_ICON);
    tty.write_all(b"\x1b").unwrap();
    wait_for(&out, list, b"a=p,");
    let alive = exits_within(&mut child, Duration::from_millis(500)).is_none();
    tty.write_all(b"q").unwrap();
    let first = exits_within(&mut child, LIMIT);
    let Viewer { mut child, mut tty, out } = start(&[dir.to_str().unwrap()], None, 80, &env, false);
    wait_for(&out, 0, FILE_ICON);
    wait_for(&out, 0, b"\x1b[c");
    std::thread::sleep(Duration::from_millis(300));
    tty.write_all(b"\x1b").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(alive, "Esc in a list opened from a file quit");
    assert_eq!(first, Some(true));
    assert_eq!(quit, Some(true), "Esc in the startup list did not quit");
}

/// The page pixels the viewer sent, stitched from its tile dumps, one row per `Vec`.
fn stitched(dir: &std::path::Path) -> Vec<Vec<u8>> {
    let mut tiles: Vec<(u32, u32, std::path::PathBuf)> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| {
            let p = e.unwrap().path();
            let name = p.file_stem()?.to_str()?.to_string();
            // `{id}-{top}`. Bands and the like carry a tag in front of the id.
            let (id, top) = name.split_once('-')?;
            Some((top.parse().ok()?, id.parse().ok()?, p))
        })
        .collect();
    tiles.sort();
    let mut rows: Vec<Vec<u8>> = Vec::new();
    for (top, _, path) in tiles {
        // A tile still being written doesn't decode yet, so the page stops before it.
        let Ok(mut r) = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(path).unwrap())).read_info() else { break };
        let mut buf = vec![0; r.output_buffer_size().unwrap()];
        let Ok(info) = r.next_frame(&mut buf) else { break };
        let line = info.line_size;
        let top = top as usize;
        // A tile is sent with the next tile's first cell row below it, which a view between cells draws. It must
        // be the same pixels the next tile starts with.
        for (y, row) in rows.iter().enumerate().skip(top) {
            assert_eq!(*row, buf[(y - top) * line..(y - top + 1) * line], "the row sent below a tile differs from the next tile at page row {y}");
        }
        rows.truncate(top);
        if rows.len() < top {
            break;
        }
        rows.extend(buf[..info.height as usize * line].chunks(line).map(<[u8]>::to_vec));
    }
    rows
}

#[test]
fn tiles_line_up_at_an_odd_cell_height() {
    // At an odd cell height and scale 2, every other tile starts on a half CSS pixel. A tile drawn from a snapped
    // rect comes out a device pixel off, and a heading in one looks cut at the top. The page the tiles make must be
    // the same pixels as at an even cell height.
    let dir = scratch("tiles");
    let md = dir.join("doc.md");
    let body: String = (1..=40).map(|i| format!("## Heading {i}\n\nA paragraph of text under heading {i}, long enough to wrap once.\n\n")).collect();
    std::fs::write(&md, body).unwrap();
    let cfg = dir.to_str().unwrap().to_string();
    let mut pages = Vec::new();
    for h in [43, 42] {
        let dump = dir.join(format!("tiles-{h}"));
        std::fs::create_dir_all(&dump).unwrap();
        let mut v = start_exe(env!("CARGO_BIN_EXE_mdd").as_ref(), &[md.to_str().unwrap()], None, 108, (22, h), &[("XDG_CONFIG_HOME", &cfg), ("MDDOG_DUMP_TILES", dump.to_str().unwrap())], false);
        let end = Instant::now() + LIMIT;
        while stitched(&dump).len() < 3000 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
        }
        v.tty.write_all(b"q").unwrap();
        let _ = exits_within(&mut v.child, LIMIT);
        let _ = v.child.kill();
        // 108 columns of 22 px make 19-row tiles, so at 43 px every other tile starts on an odd device pixel.
        let odd = std::fs::read_dir(&dump).unwrap().any(|e| e.unwrap().path().file_stem().and_then(|s| s.to_str()?.rsplit_once('-')?.1.parse::<u32>().ok()).is_some_and(|top| top % 2 == 1));
        assert!(odd || h % 2 == 0, "no tile started on an odd pixel, so the test doesn't cover the case");
        pages.push(stitched(&dump));
    }
    let _ = std::fs::remove_dir_all(&dir);
    let n = pages[0].len().min(pages[1].len());
    assert!(n >= 3000, "only {n} rows of tiles were sent");
    let first = (0..n).find(|&y| pages[0][y] != pages[1][y]);
    assert_eq!(first, None, "the tiles differ from page row {first:?} on");
}

/// A click names a terminal cell, which lands on a Retina page point only at scale 2; a CI runner's screen is 1x.
const RETINA: (&str, &str) = ("MDDOG_DISPLAY_SCALE", "2");

/// Sends `mouse` with `copy_on_select` set to `on`, and waits for a copy when `copies` says one should come. Returns
/// the text of each OSC 52 copy the viewer wrote, and what it sent to a stand-in copy command.
fn mouse_copies(on: bool, mouse: &[u8], copies: bool) -> (Vec<String>, String) {
    let dir = scratch(&format!("select-{on}-{}", mouse.len()));
    std::fs::write(dir.join("mddog/config.toml"), format!("copy_on_select = {on}\n")).unwrap();
    let bin = dir.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let helper = bin.join(COPY_COMMAND);
    std::fs::write(&helper, format!("#!/bin/sh\ncat >> '{}'\n", dir.join("clip").display())).unwrap();
    std::fs::set_permissions(&helper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let file = dir.join("a.md");
    std::fs::write(&file, "alpha beta gamma\n\ndelta epsilon zeta\n").unwrap();
    let env = [("XDG_CONFIG_HOME", dir.to_str().unwrap()), ("PATH", &path), ("DISPLAY", ":0"), ("WAYLAND_DISPLAY", ""), RETINA];
    let Viewer { mut child, mut tty, out } = open(file.to_str().unwrap(), 80, &env);
    wait_for(&out, 0, b"a=p,");
    let before = out.lock().unwrap().len();
    tty.write_all(mouse).unwrap();
    let clip = dir.join("clip");
    // A copy writes OSC 52 and starts the copy command on a thread, and a quit can come before it has run, so this waits
    // on both. With no copy coming, the wait is a fixed window for a wrong one to show up in.
    let end = Instant::now() + if copies { LIMIT } else { Duration::from_millis(800) };
    let pasted = || std::fs::metadata(&clip).is_ok_and(|m| m.len() > 0);
    while !(find(&out.lock().unwrap()[before..], b"\x1b]52;c;").is_some() && pasted()) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let clip = std::fs::read_to_string(clip).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);
    let all = out.lock().unwrap()[before..].to_vec();
    let copies = String::from_utf8_lossy(&all)
        .split("\x1b]52;c;")
        .skip(1)
        .map(|s| {
            let b64 = s.split('\x1b').next().unwrap();
            let mut dec = Command::new("base64").arg("-d").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
            dec.stdin.take().unwrap().write_all(b64.as_bytes()).unwrap();
            String::from_utf8(dec.wait_with_output().unwrap().stdout).unwrap()
        })
        .collect();
    (copies, clip)
}

const COPY_COMMAND: &str = if cfg!(target_os = "macos") { "pbcopy" } else { "xclip" };

const DRAG: &[u8] = b"\x1b[<0;2;1M\x1b[<32;40;3M\x1b[<32;79;6M\x1b[<0;79;6m";

#[test]
fn copy_on_select_copies_a_drag() {
    let (copies, clip) = mouse_copies(true, DRAG, true);
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert!(copies[0].contains("alpha beta gamma") && copies[0].contains("delta epsilon zeta"), "{copies:?}");
    assert_eq!(clip, copies[0], "the copy command and OSC 52 got different text");
    assert_eq!(mouse_copies(false, DRAG, false), (vec![], String::new()), "a drag copied with copy_on_select off");
}

#[test]
fn copy_on_select_copies_a_double_clicked_word() {
    let (copies, clip) = mouse_copies(true, b"\x1b[<0;10;2M\x1b[<0;10;2m\x1b[<0;10;2M\x1b[<0;10;2m", true);
    assert_eq!(copies, ["beta"], "{copies:?}");
    assert_eq!(clip, "beta");
}

const CMD_C: &[u8] = b"\x1b[99;9u";

#[test]
fn cmd_c_copies_the_selection() {
    let (copies, clip) = mouse_copies(false, &[DRAG, CMD_C].concat(), true);
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert!(copies[0].contains("alpha beta gamma") && copies[0].contains("delta epsilon zeta"), "{copies:?}");
    assert_eq!(clip, copies[0], "the copy command and OSC 52 got different text");
    assert_eq!(mouse_copies(false, CMD_C, false), (vec![], String::new()), "Cmd-C copied with nothing selected");
}

#[test]
fn kitty_ctrl_c_quits_and_pops_the_keyboard_flags() {
    let Viewer { mut child, mut tty, out } = open(GFM, 80, &[]);
    let pushed = wait_for(&out, 0, b"\x1b[>1u");
    assert!(pushed > wait_for(&out, 0, b"\x1b[?1049h"), "the flags were pushed on the main screen");
    wait_for(&out, 0, b"a=p,");
    let start = out.lock().unwrap().len();
    tty.write_all(b"\x1b[99;5u").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    assert_eq!(quit, Some(true), "Ctrl-C as CSI 99;5u did not quit");
    let tail = out.lock().unwrap()[start..].to_vec();
    let popped = find(&tail, b"\x1b[<1u").expect("the keyboard flags were not popped");
    assert!(popped < find(&tail, b"\x1b[?1049l").unwrap(), "the flags were popped after leaving the alternate screen");
}

#[test]
fn the_pointer_shape_follows_the_mouse() {
    let dir = scratch("pointer");
    let file = dir.join("a.md");
    let words = "loremipsumdolorsitamet consecteturadipiscingelit ".repeat(200);
    std::fs::write(&file, format!("{words}\n\n[{words}](https://example.com)\n")).unwrap();
    let Viewer { mut child, mut tty, out } = open(file.to_str().unwrap(), 80, &[]);
    let drawn = wait_for(&out, 0, b"a=p,");
    tty.write_all(b"\x1b[<35;40;4M\x1b[<35;40;4M\x1b[<35;41;4M").unwrap();
    let text = wait_for(&out, drawn, b"\x1b]22;xterm\x1b\\");
    tty.write_all(b"?").unwrap();
    let help = wait_for(&out, text, b"\x1b]22;left_ptr\x1b\\");
    tty.write_all(b"?").unwrap();
    let text = wait_for(&out, help, b"\x1b]22;xterm\x1b\\");
    tty.write_all(b"G").unwrap();
    let link = wait_for(&out, text, b"\x1b]22;pointer\x1b\\");
    tty.write_all(b"gg\x1b[<35;40;40M").unwrap();
    let status = wait_for(&out, link, b"\x1b]22;left_ptr\x1b\\");
    tty.write_all(b"\x1b[<35;40;4M").unwrap();
    let back = wait_for(&out, status, b"\x1b]22;xterm\x1b\\");
    tty.write_all(b"\x10").unwrap();
    let list = wait_for(&out, back, b"\x1b]22;left_ptr\x1b\\");
    tty.write_all(b"\x1b[<35;40;4M\x1bq").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    let first = out.lock().unwrap()[drawn..help].to_vec();
    assert_eq!(first.windows(9).filter(|w| *w == b"\x1b]22;xter").count(), 1, "a move within the same spot or target sent the shape again");
    assert!(find(&out.lock().unwrap()[list..], b"\x1b]22;\x1b\\").is_some(), "quitting did not reset the pointer");
    assert_eq!(quit, Some(true));
}

#[test]
fn the_status_row_shows_the_hovered_link_url() {
    let dir = scratch("link-url");
    let file = dir.join("a.md");
    let words = "loremipsumdolorsitamet consecteturadipiscingelit ".repeat(200);
    std::fs::write(&file, format!("[{words}](https://example.com/hovered)\n")).unwrap();
    let Viewer { mut child, mut tty, out } = open(file.to_str().unwrap(), 80, &[("MDDOG_DISPLAY_SCALE", "2")]);
    let drawn = wait_for(&out, 0, b"a=p,");
    tty.write_all(b"\x1b[<35;40;4M").unwrap();
    let hand = wait_for(&out, drawn, b"\x1b]22;pointer\x1b\\");
    tty.write_all(b"\x1b[<35;40;40M").unwrap();
    let off = wait_for(&out, hand, b"\x1b]22;left_ptr\x1b\\");
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(find(&out.lock().unwrap()[drawn..hand], b" https://example.com/hovered ").is_some(), "hovering the link did not show its URL");
    assert!(out.lock().unwrap()[hand..off].windows(6).any(|w| w == b" a.md "), "moving off the link did not put the status row back");
    assert_eq!(quit, Some(true));
}

#[test]
fn a_wheel_before_any_move_sets_the_pointer_shape() {
    let dir = scratch("wheel-pointer");
    let file = dir.join("a.md");
    std::fs::write(&file, "lorem ipsum dolor sit amet ".repeat(400)).unwrap();
    let Viewer { mut child, mut tty, out } = open(file.to_str().unwrap(), 80, &[]);
    let drawn = wait_for(&out, 0, b"a=p,");
    tty.write_all(b"\x1b[<65;40;4M").unwrap();
    wait_for(&out, drawn, b"\x1b]22;xterm\x1b\\");
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(quit, Some(true));
}

#[test]
fn a_file_opened_by_a_click_hit_tests_the_still_pointer() {
    let dir = scratch("click-open");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join("a.md"), "lorem ipsum dolor sit amet ".repeat(400)).unwrap();
    let Viewer { mut child, mut tty, out } = start(&[], Some(&dir), 80, &[], false);
    let probe = wait_for(&out, 0, b"\x1b[c");
    let list = wait_for(&out, probe, b"a.md");
    tty.write_all(b"\x1b[<0;40;4M\x1b[<0;40;4m").unwrap();
    let shown = wait_for(&out, list, b"a=p,");
    wait_for(&out, shown, b"\x1b]22;xterm\x1b\\");
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(quit, Some(true));
}

#[test]
fn buttons_show_the_hand() {
    let dir = scratch("buttons");
    let file = dir.join("a.md");
    std::fs::write(&file, "```rust\nfn main() {}\n```\n\n```mermaid\ngraph LR\n  A --> B\n```\n").unwrap();
    std::fs::create_dir_all(dir.join("mddog")).unwrap();
    std::fs::write(dir.join("mddog/config.toml"), "theme = \"github-dark\"\n").unwrap();
    // The cells below are where the buttons sit at 80 columns.
    let Viewer { mut child, mut tty, out } = open(file.to_str().unwrap(), 80, &[("XDG_CONFIG_HOME", dir.to_str().unwrap()), RETINA]);
    let drawn = wait_for(&out, 0, b"a=p,");
    // Text, then the code copy, Mermaid copy and Mermaid expand buttons, with text between.
    let mut at = drawn;
    for button in [&b"\x1b[<35;74;3M"[..], b"\x1b[<35;75;6M", b"\x1b[<35;70;6M"] {
        tty.write_all(b"\x1b[<35;5;3M").unwrap();
        at = wait_for(&out, at, b"\x1b]22;xterm\x1b\\");
        tty.write_all(button).unwrap();
        at = wait_for(&out, at, b"\x1b]22;pointer\x1b\\");
    }
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(quit, Some(true));
}

#[test]
fn back_to_a_file_does_not_bring_back_its_old_notice() {
    let dir = scratch("back-notice");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join("a.md"), "first\n").unwrap();
    std::fs::write(dir.join("b.md"), "second\n").unwrap();
    let Viewer { mut child, mut tty, out } = start(&[], Some(&dir), 80, &[], false);
    let probe = wait_for(&out, 0, b"\x1b[c");
    wait_for(&out, probe, b"b.md");
    std::thread::sleep(Duration::from_millis(300));
    tty.write_all(b"a\r").unwrap();
    let a = wait_for(&out, probe, b" a.md ");
    tty.write_all(b"t").unwrap();
    wait_for(&out, a, b"This file has no headings");
    // Ctrl-p keeps the last filter, and Ctrl-u clears it.
    tty.write_all(b"\x10\x15").unwrap();
    let list = wait_for(&out, a, b"b.md");
    std::thread::sleep(Duration::from_millis(300));
    tty.write_all(b"b\r").unwrap();
    wait_for(&out, list, b" b.md ");
    // The notice's timer runs out while b.md shows.
    std::thread::sleep(Duration::from_millis(3500));
    let before = out.lock().unwrap().len();
    tty.write_all(b"\x7f").unwrap();
    // With the notice, the status row shows it in place of the file name.
    wait_for(&out, before, b"a=p,");
    std::thread::sleep(Duration::from_millis(500));
    let came_back = find(&out.lock().unwrap()[before..], b"no headings").is_some();
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!came_back, "the old notice came back with a.md");
    assert_eq!(quit, Some(true));
}

fn wait_count(trace: &std::path::Path, mark: &str, n: usize) {
    let end = Instant::now() + LIMIT;
    while std::fs::read_to_string(trace).unwrap_or_default().matches(mark).count() < n {
        assert!(Instant::now() < end, "fewer than {n} {mark:?} in the trace");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn backspace_after_a_file_switch_and_resize_returns_to_the_same_text() {
    let dir = scratch("backswitch");
    let trace = dir.join("trace.log");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::copy(GFM, dir.join("gfm.md")).unwrap();
    std::fs::write(dir.join("zulu.md"), "second\n").unwrap();
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", dir.to_str().unwrap())];
    let Viewer { mut child, mut tty, out } = start(&[], Some(&dir), 100, &env, false);
    let probe = wait_for(&out, 0, b"\x1b[c");
    wait_for(&out, probe, b"zulu.md");
    std::thread::sleep(Duration::from_millis(300));
    tty.write_all(b"gfm\r").unwrap();
    // Not an image or a name on screen, which the preview shows too.
    wait_count(&trace, "file opened", 1);
    tty.write_all(&b"j".repeat(60)).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let before = top_after(&trace, "key Char('j')");
    tty.write_all(b"5").unwrap();
    top_after(&trace, "key Char('5')");
    tty.write_all(b"\x10\x15").unwrap();
    wait_for(&out, probe, b"zulu.md");
    std::thread::sleep(Duration::from_millis(300));
    tty.write_all(b"zulu\r").unwrap();
    wait_count(&trace, "file opened", 2);
    // A narrower terminal wraps gfm.md onto more rows when it comes back.
    let size = libc::winsize { ws_row: 40, ws_col: 60, ws_xpixel: 60 * 18, ws_ypixel: 40 * 38 };
    resize(&tty, size);
    top_after(&trace, "mark resize");
    std::thread::sleep(Duration::from_millis(500));
    // The first Backspace goes back to gfm.md, the second undoes the jump made there.
    tty.write_all(b"\x7f").unwrap();
    wait_count(&trace, "file opened", 3);
    std::thread::sleep(Duration::from_millis(500));
    tty.write_all(b"\x7f").unwrap();
    wait_count(&trace, "key Backspace", 2);
    std::thread::sleep(Duration::from_millis(300));
    let back = top_after(&trace, "key Backspace");
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!before.is_empty());
    assert_eq!(back, before, "Backspace went to another place after a file switch and a resize");
}

#[test]
fn forward_reopens_the_file_back_left_at_the_same_text() {
    let dir = scratch("forwardswitch");
    let trace = dir.join("trace.log");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::copy(GFM, dir.join("gfm.md")).unwrap();
    std::fs::write(dir.join("zulu.md"), "# One\n\nsecond\n").unwrap();
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", dir.to_str().unwrap())];
    let Viewer { mut child, mut tty, out } = start(&[], Some(&dir), 100, &env, false);
    let probe = wait_for(&out, 0, b"\x1b[c");
    wait_for(&out, probe, b"zulu.md");
    std::thread::sleep(Duration::from_millis(300));
    tty.write_all(b"zulu\r").unwrap();
    wait_count(&trace, "file opened", 1);
    tty.write_all(b"\x10\x15").unwrap();
    wait_for(&out, probe, b"gfm.md");
    std::thread::sleep(Duration::from_millis(300));
    tty.write_all(b"gfm\r").unwrap();
    wait_count(&trace, "file opened", 2);
    tty.write_all(&b"j".repeat(60)).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let before = top_after(&trace, "key Char('j')");
    tty.write_all(b"5").unwrap();
    top_after(&trace, "key Char('5')");
    std::thread::sleep(Duration::from_millis(300));
    let jumped = top_after(&trace, "key Char('5')");
    tty.write_all(b"\x7f\x7f").unwrap();
    wait_count(&trace, "file opened", 3);
    let size = libc::winsize { ws_row: 40, ws_col: 60, ws_xpixel: 60 * 18, ws_ypixel: 40 * 38 };
    resize(&tty, size);
    top_after(&trace, "mark resize");
    std::thread::sleep(Duration::from_millis(500));
    tty.write_all(b"\t").unwrap();
    wait_count(&trace, "file opened", 4);
    std::thread::sleep(Duration::from_millis(500));
    let reopened = top_after(&trace, "mark file opened");
    tty.write_all(b"\t").unwrap();
    wait_count(&trace, "key Ctrl('i')", 2);
    std::thread::sleep(Duration::from_millis(500));
    let forward = top_after(&trace, "key Ctrl('i')");
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!before.is_empty() && before != jumped);
    assert_eq!(reopened, before, "forward reopened the file at another place");
    assert_eq!(forward, jumped, "forward went to another place after a file switch and a resize");
}

#[test]
fn a_link_to_the_page_itself_jumps_without_reloading() {
    let dir = scratch("selflink");
    let trace = dir.join("trace.log");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    let words = "link text ".repeat(30);
    std::fs::write(dir.join("a.md"), format!("[{words}](./a.md#caf%C3%A9)\n\n{f}## Café\n\n[{words}](?raw=1)\n\n{f}", f = "filler\n\n".repeat(200))).unwrap();
    let a = dir.join("a.md");
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", dir.to_str().unwrap()), RETINA];
    let Viewer { mut child, mut tty, out } = open(a.to_str().unwrap(), 80, &env);
    let shown = wait_for(&out, 0, b"a=p,");
    wait_count(&trace, "page loaded", 1);
    tty.write_all(b"\x1b[<0;20;3M\x1b[<0;20;3m").unwrap();
    wait_for(&out, shown, b"Backspace or a click here goes back");
    // The last view line that starts with `top`, once there is one after `from` bytes of the trace.
    let view_at = |from: usize, top: &str| {
        let end = Instant::now() + LIMIT;
        loop {
            let log = std::fs::read_to_string(&trace).unwrap_or_default();
            if log[from..].lines().any(|l| l.contains(&format!(" top=\"{top}"))) {
                return log.len();
            }
            assert!(Instant::now() < end, "the view never showed {top:?} at the top");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let landed = view_at(0, "Café");
    // Below the heading, a query alone names this page too, and goes to its top.
    tty.write_all(b"\x1b[<0;20;5M\x1b[<0;20;5m").unwrap();
    view_at(landed, "link text");
    let loads = std::fs::read_to_string(&trace).unwrap().matches("page loaded").count();
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(loads, 1, "the link reloaded its own page");
    assert_eq!(quit, Some(true));
}

#[test]
fn a_relative_link_opens_the_file_at_its_heading_and_backspace_returns() {
    let dir = scratch("locallink");
    let trace = dir.join("trace.log");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::create_dir_all(dir.join("docs")).unwrap();
    let words = "link text ".repeat(30);
    std::fs::write(dir.join("a.md"), format!("[{words}](docs/b.md#deep)\n\n[{words}](nope.md)\n\n[{words}](setup.command)\n\n[{words}](docs/)\n")).unwrap();
    std::fs::write(dir.join("docs/ReadMe.md"), "# Docs home\n").unwrap();
    std::fs::write(dir.join("setup.command"), "#!/bin/sh\ntouch ran\n").unwrap();
    std::fs::write(dir.join("docs/b.md"), format!("# Top\n\n{f}## Deep\n\n{f}", f = "filler\n\n".repeat(200))).unwrap();
    let a = dir.join("a.md");
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", dir.to_str().unwrap()), RETINA];
    let Viewer { mut child, mut tty, out } = open(a.to_str().unwrap(), 80, &env);
    let shown = wait_for(&out, 0, b"a=p,");
    tty.write_all(b"\x1b[<0;20;3M\x1b[<0;20;3m").unwrap();
    let opened = wait_for(&out, shown, b" b.md ");
    wait_count(&trace, "page loaded", 2);
    let landed = top_after(&trace, "page loaded");
    std::thread::sleep(Duration::from_millis(500));
    tty.write_all(b"\x7f").unwrap();
    let back = wait_for(&out, opened, b" a.md ");
    std::thread::sleep(Duration::from_millis(500));
    // The second link, below the first, names no file.
    tty.write_all(b"\x1b[<0;20;8M\x1b[<0;20;8m").unwrap();
    let missing = wait_for(&out, back, b"Can't open nope.md: no such file");
    std::thread::sleep(Duration::from_millis(500));
    // The third link names a script, which shows as code and must not run.
    tty.write_all(b"\x1b[<0;20;13M\x1b[<0;20;13m").unwrap();
    let script = wait_for(&out, missing, b" setup.command ");
    std::thread::sleep(Duration::from_millis(500));
    tty.write_all(b"\x7f").unwrap();
    wait_count(&trace, "page loaded", 5);
    let back = out.lock().unwrap().len().max(script);
    std::thread::sleep(Duration::from_millis(500));
    // The fourth link names a folder, which opens its README.
    tty.write_all(b"\x1b[<0;20;18M\x1b[<0;20;18m").unwrap();
    wait_for(&out, back, b" ReadMe.md ");
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let ran = dir.join("ran").exists();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(landed.starts_with("\"Deep"), "b.md opened at {landed}, not at its heading");
    assert!(!ran, "a link to a script ran it");
    assert_eq!(quit, Some(true));
}

#[test]
fn a_file_opens_at_the_heading_its_argument_names() {
    let dir = scratch("openat");
    let trace = dir.join("trace.log");
    std::fs::write(dir.join("a.md"), format!("# Top\n\n{f}## Deep Part\n\n{f}", f = "filler\n\n".repeat(200))).unwrap();
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", dir.to_str().unwrap()), RETINA];
    let Viewer { mut child, mut tty, out } = open(&format!("{}#deep-part", dir.join("a.md").display()), 80, &env);
    wait_for(&out, 0, b" a.md ");
    wait_count(&trace, "page loaded", 1);
    let landed = top_after(&trace, "page loaded");
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(landed.starts_with("\"Deep"), "a.md opened at {landed}, not at its heading");
    assert_eq!(quit, Some(true));
}

#[test]
fn a_heading_the_file_lacks_opens_the_top_with_a_notice() {
    let dir = scratch("openatnone");
    let trace = dir.join("trace.log");
    std::fs::write(dir.join("a.md"), format!("# Top\n\n{}", "filler\n\n".repeat(200))).unwrap();
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", dir.to_str().unwrap()), RETINA];
    let Viewer { mut child, mut tty, out } = open(&format!("{}#nope", dir.join("a.md").display()), 100, &env);
    wait_for(&out, 0, b"No heading #nope in this file");
    let landed = top_after(&trace, "page loaded");
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(landed.starts_with("\"Top"), "a.md opened at {landed}, not at the top");
    assert_eq!(quit, Some(true));
}

#[test]
fn a_link_to_a_code_file_shows_it_at_its_line_and_e_edits_the_real_file() {
    let dir = scratch("codelink");
    let trace = dir.join("trace.log");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let words = "link text ".repeat(30);
    std::fs::write(dir.join("a.md"), format!("[{words}](src/app.ts#L150)\n\n[{words}](src/app.ts#L250-L260)\n")).unwrap();
    let code: String = std::iter::once("# not a heading\n".to_string()).chain((2..=300).map(|n| format!("const line{n} = {n}\n"))).collect();
    let app = dir.join("src/app.ts");
    std::fs::write(&app, &code).unwrap();
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", dir.to_str().unwrap()), ("EDITOR", "sh -c 'echo edited >> \"$0\"'"), RETINA];
    let Viewer { mut child, mut tty, out } = open(dir.join("a.md").to_str().unwrap(), 80, &env);
    let shown = wait_for(&out, 0, b"a=p,");
    tty.write_all(b"\x1b[<0;20;3M\x1b[<0;20;3m").unwrap();
    let first = wait_for(&out, shown, b" app.ts ");
    wait_count(&trace, "page loaded", 2);
    let at150 = offset_after(&trace, "page loaded");
    let as_code = top_after(&trace, "page loaded");
    std::thread::sleep(Duration::from_millis(500));
    tty.write_all(b"\x7f").unwrap();
    wait_count(&trace, "page loaded", 3);
    let back = out.lock().unwrap().len().max(first);
    std::thread::sleep(Duration::from_millis(500));
    tty.write_all(b"\x1b[<0;20;8M\x1b[<0;20;8m").unwrap();
    let second = wait_for(&out, back, b" app.ts ");
    wait_count(&trace, "page loaded", 4);
    let at250 = offset_after(&trace, "page loaded");
    std::thread::sleep(Duration::from_millis(500));
    tty.write_all(b"e").unwrap();
    wait_for(&out, second, b"Reloaded");
    let edited = top_after(&trace, "editor exit");
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let saved = std::fs::read_to_string(&app).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(as_code.starts_with("\"# not a heading"), "app.ts showed as {as_code}, not as code");
    assert!(at150 > 0.0 && (1.55..1.8).contains(&(at250 / at150)), "#L150 landed {at150} px into the code, #L250 {at250}");
    assert_eq!(saved, format!("{code}edited\n"), "e didn't edit the real file");
    assert!(edited.starts_with("\"# not a heading"), "after the editor the page showed as {edited}");
    assert_eq!(quit, Some(true));
}

#[test]
fn a_code_page_that_grows_past_the_limit_or_turns_binary_is_not_reloaded() {
    let dir = scratch("codegrow");
    let trace = dir.join("trace.log");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join("a.md"), format!("[{}](app.log)\n", "link text ".repeat(30))).unwrap();
    let log = dir.join("app.log");
    std::fs::write(&log, "first line\n").unwrap();
    let grow = format!("head -c {} /dev/zero | tr '\\0' x > \"$0\"", (1 << 20) + 1);
    let editor = format!("sh -c '{grow}'");
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", dir.to_str().unwrap()), ("EDITOR", editor.as_str()), RETINA];
    let Viewer { mut child, mut tty, out } = open(dir.join("a.md").to_str().unwrap(), 80, &env);
    let shown = wait_for(&out, 0, b"a=p,");
    tty.write_all(b"\x1b[<0;20;3M\x1b[<0;20;3m").unwrap();
    let opened = wait_for(&out, shown, b" app.log ");
    wait_count(&trace, "page loaded", 2);
    std::thread::sleep(Duration::from_millis(500));
    let swap = |bytes: &[u8]| {
        std::fs::write(dir.join("app.log.new"), bytes).unwrap();
        std::fs::rename(dir.join("app.log.new"), &log).unwrap();
    };
    swap("x".repeat((1 << 20) + 1).as_bytes());
    let big = wait_for(&out, opened, b"Too big to show: app.log is over 1 MB");
    swap(b"text\0\0binary");
    let binary = wait_for(&out, big, b"Not a text file: app.log");
    let loads = std::fs::read_to_string(&trace).unwrap().matches("page loaded").count();
    std::thread::sleep(Duration::from_millis(300));
    tty.write_all(b"c").unwrap();
    std::thread::sleep(Duration::from_millis(800));
    let copy = out.lock().unwrap().len();
    let copied = find(&out.lock().unwrap()[binary..], b"Copied the file").is_some();
    swap(b"small again\n");
    let small = wait_for(&out, copy, b"Reloaded");
    std::thread::sleep(Duration::from_millis(300));
    tty.write_all(b"e").unwrap();
    wait_for(&out, small, b"Too big to show: app.log is over 1 MB");
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(loads, 2, "a file past the limit was laid out again");
    assert!(!copied, "c copied a binary file");
    assert_eq!(quit, Some(true));
}

fn extensions_config(dir: &std::path::Path) -> std::path::PathBuf {
    let cfg = dir.join("cfg");
    std::fs::create_dir_all(cfg.join("mddog")).unwrap();
    std::fs::write(cfg.join("mddog/config.toml"), "[file_list]\nextensions = [\"md\", \"qmd\"]\n\n[file_list.preview]\nshow_by_default = false\n").unwrap();
    cfg
}

#[test]
fn configured_extensions_set_did_you_mean_and_the_folder_hint() {
    let dir = scratch("extcli");
    std::fs::create_dir_all(dir.join("empty")).unwrap();
    std::fs::write(dir.join("notes.qmd"), "# Notes\n").unwrap();
    let cfg = extensions_config(&dir);
    let run = |arg: &str, cfg: Option<&std::path::Path>| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mdd"));
        c.args(["--headless", "40"]).arg(dir.join(arg)).env("MDDOG_CACHE_DIR", test_cache()).env("XDG_CONFIG_HOME", cfg.unwrap_or(&dir.join("none")));
        String::from_utf8(c.output().unwrap().stderr).unwrap()
    };
    assert!(run("notes.qm", Some(&cfg)).contains(&format!("Did you mean {}?", dir.join("notes.qmd").display())), "{}", run("notes.qm", Some(&cfg)));
    assert!(!run("notes.qm", None).contains("Did you mean"), "{}", run("notes.qm", None));
    assert!(run("empty", Some(&cfg)).contains("is a directory, not a file. Give a .md or .qmd file"), "{}", run("empty", Some(&cfg)));
    assert!(run("empty", None).contains("Give a .md or .markdown file"), "{}", run("empty", None));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn configured_extensions_fill_the_file_list() {
    let dir = scratch("extlist");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join("report.qmd"), "# Quarto title\n").unwrap();
    std::fs::write(dir.join("other.rmd"), "# R title\n").unwrap();
    std::fs::write(dir.join("zeta.md"), "# Zeta title\n").unwrap();
    let cfg = extensions_config(&dir);
    let Viewer { mut child, mut tty, out } = start(&[], Some(&dir), 80, &[("XDG_CONFIG_HOME", cfg.to_str().unwrap())], false);
    wait_for(&out, 0, b"report.qmd");
    wait_for(&out, 0, b"zeta.md");
    assert!(find(&out.lock().unwrap(), b"other.rmd").is_none(), "the list showed a .rmd file");
    tty.write_all(b"\x03").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = std::fs::remove_dir_all(&dir);
}

fn qmd_only_config(dir: &std::path::Path) -> std::path::PathBuf {
    let cfg = dir.join("qcfg");
    std::fs::create_dir_all(cfg.join("mddog")).unwrap();
    std::fs::write(cfg.join("mddog/config.toml"), "[file_list]\nextensions = [\"qmd\"]\n").unwrap();
    cfg
}

#[test]
fn the_folder_hint_follows_configured_extensions() {
    let dir = scratch("extreadme");
    std::fs::create_dir_all(dir.join("docs")).unwrap();
    std::fs::write(dir.join("docs/README.md"), "# Md\n").unwrap();
    std::fs::write(dir.join("docs/README.qmd"), "# Qmd\n").unwrap();
    let hint = |cfg: &std::path::Path| {
        let out = Command::new(env!("CARGO_BIN_EXE_mdd")).args(["--headless", "40"]).arg(dir.join("docs")).env("MDDOG_CACHE_DIR", test_cache()).env("XDG_CONFIG_HOME", cfg).output().unwrap();
        String::from_utf8(out.stderr).unwrap()
    };
    let qmd = hint(&qmd_only_config(&dir));
    assert!(qmd.contains(&format!("Did you mean {}?", dir.join("docs/README.qmd").display())), "{qmd}");
    let default = hint(&dir.join("none"));
    assert!(default.contains(&format!("Did you mean {}?", dir.join("docs/README.md").display())), "{default}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_not_listed_notice_names_the_configured_extensions() {
    let dir = scratch("extnotice");
    let file = dir.join("notes.md");
    std::fs::write(&file, "# Notes\n").unwrap();
    let cfg = qmd_only_config(&dir);
    let Viewer { mut child, mut tty, out } = open(file.to_str().unwrap(), 100, &[("XDG_CONFIG_HOME", cfg.to_str().unwrap())]);
    wait_for(&out, 0, b"Not a .qmd file, shown as Markdown");
    tty.write_all(b"q").unwrap();
    let _ = exits_within(&mut child, LIMIT);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn f_then_a_label_follows_that_link() {
    let dir = scratch("labels");
    let trace = dir.join("trace.log");
    let f = "filler\n\n".repeat(200);
    std::fs::write(dir.join("a.md"), format!("[first](#end) and [second](#middle)\n\n{f}## Middle\n\n{f}## End\n\n{f}")).unwrap();
    let a = dir.join("a.md");
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", dir.to_str().unwrap()), RETINA];
    let Viewer { mut child, mut tty, out } = open(a.to_str().unwrap(), 80, &env);
    let shown = wait_for(&out, 0, b"a=p,");
    wait_count(&trace, "page loaded", 1);
    tty.write_all(b"f").unwrap();
    let labeled = wait_for(&out, shown, b"a=p,");
    tty.write_all(b"a").unwrap();
    wait_for(&out, labeled, b"Backspace or a click here goes back");
    let end = Instant::now() + LIMIT;
    while !std::fs::read_to_string(&trace).unwrap_or_default().lines().any(|l| l.contains(" top=\"Middle")) {
        assert!(Instant::now() < end, "the view never showed Middle at the top");
        std::thread::sleep(Duration::from_millis(20));
    }
    tty.write_all(b"q").unwrap();
    assert_eq!(exits_within(&mut child, LIMIT), Some(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn f_with_nothing_to_click_says_so() {
    let dir = scratch("nolabels");
    std::fs::write(dir.join("a.md"), "just text\n").unwrap();
    let a = dir.join("a.md");
    let Viewer { mut child, mut tty, out } = open(a.to_str().unwrap(), 80, &[]);
    let shown = wait_for(&out, 0, b"a=p,");
    tty.write_all(b"f").unwrap();
    wait_for(&out, shown, b"No links or buttons on screen");
    tty.write_all(b"q").unwrap();
    assert_eq!(exits_within(&mut child, LIMIT), Some(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_open_command_shows_its_error() {
    let dir = scratch("openfail");
    std::fs::write(dir.join("mddog/config.toml"), "open_command = [\"sh\", \"-c\", \"echo no route to host >&2; exit 3\"]\n").unwrap();
    std::fs::write(dir.join("a.md"), "[web](https://example.com)\n").unwrap();
    let a = dir.join("a.md");
    let Viewer { mut child, mut tty, out } = open(a.to_str().unwrap(), 80, &[("XDG_CONFIG_HOME", dir.to_str().unwrap())]);
    let shown = wait_for(&out, 0, b"a=p,");
    tty.write_all(b"fs").unwrap();
    wait_for(&out, shown, b"no route to host");
    tty.write_all(b"q").unwrap();
    assert_eq!(exits_within(&mut child, LIMIT), Some(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_click_on_nothing_takes_the_labels_off_the_screen() {
    let dir = scratch("labelclick");
    std::fs::write(dir.join("a.md"), format!("[web](https://example.com)\n\n{}", "plain text\n\n".repeat(40))).unwrap();
    let a = dir.join("a.md");
    let Viewer { mut child, mut tty, out } = open(a.to_str().unwrap(), 80, &[]);
    let shown = wait_for(&out, 0, b"a=p,");
    tty.write_all(b"f").unwrap();
    wait_for(&out, shown, b"a=p,");
    std::thread::sleep(Duration::from_millis(500));
    let labeled = out.lock().unwrap().len();
    tty.write_all(b"\x1b[<0;78;40M\x1b[<0;78;40m").unwrap();
    wait_for(&out, labeled, b"a=p,");
    tty.write_all(b"q").unwrap();
    assert_eq!(exits_within(&mut child, LIMIT), Some(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn f_right_after_a_jump_labels_where_the_jump_lands() {
    let dir = scratch("labelglide");
    std::fs::write(dir.join("a.md"), format!("# Start\n\n{}[back up](#start)\n", "plain text\n\n".repeat(300))).unwrap();
    let a = dir.join("a.md");
    let Viewer { mut child, mut tty, out } = open(a.to_str().unwrap(), 80, &[]);
    let shown = wait_for(&out, 0, b"a=p,");
    tty.write_all(b"Gf").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    tty.write_all(b"s").unwrap();
    wait_for(&out, shown, b"Backspace or a click here goes back");
    tty.write_all(b"q").unwrap();
    assert_eq!(exits_within(&mut child, LIMIT), Some(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_reload_while_labels_show_does_not_turn_the_next_key_into_a_command() {
    let dir = scratch("labelreload");
    let trace = dir.join("trace.log");
    let marker = dir.join("edited");
    let a = dir.join("a.md");
    std::fs::write(&a, "[web](https://example.com)\n").unwrap();
    let editor = format!("sh -c 'touch {}'", marker.display());
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", dir.to_str().unwrap()), ("EDITOR", editor.as_str())];
    let Viewer { mut child, mut tty, out } = open(a.to_str().unwrap(), 80, &env);
    wait_for(&out, 0, b"a=p,");
    wait_count(&trace, "page loaded", 1);
    tty.write_all(b"f").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(&a, "[web](https://example.com)\n\nmore\n").unwrap();
    wait_count(&trace, "reloaded", 1);
    std::thread::sleep(Duration::from_millis(300));
    tty.write_all(b"e").unwrap();
    std::thread::sleep(Duration::from_millis(1000));
    assert!(!marker.exists(), "the key after a reload opened the editor");
    tty.write_all(b"q").unwrap();
    assert_eq!(exits_within(&mut child, LIMIT), Some(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unknown_config_key_is_ignored_with_a_notice() {
    let dir = scratch("unknownkey");
    std::fs::write(dir.join("mddog/config.toml"), "future_key = 1\ncopy_on_select = true\n").unwrap();
    std::fs::write(dir.join("a.md"), "# Hello\n").unwrap();
    let a = dir.join("a.md");
    let Viewer { mut child, mut tty, out } = open(a.to_str().unwrap(), 80, &[("XDG_CONFIG_HOME", dir.to_str().unwrap())]);
    let shown = wait_for(&out, 0, b"a=p,");
    wait_for(&out, shown, b"Unknown config key future_key, ignored");
    tty.write_all(b"q").unwrap();
    assert_eq!(exits_within(&mut child, LIMIT), Some(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unknown_theme_token_is_ignored_with_a_notice() {
    let dir = scratch("unknowntoken");
    std::fs::write(dir.join("mddog/config.toml"), "theme = \"mine.css\"\n").unwrap();
    std::fs::write(dir.join("mddog/mine.css"), ":root{color-scheme:dark;--mddog-tint:#fff}").unwrap();
    std::fs::write(dir.join("a.md"), "# Hello\n").unwrap();
    let a = dir.join("a.md");
    let Viewer { mut child, mut tty, out } = open(a.to_str().unwrap(), 80, &[("XDG_CONFIG_HOME", dir.to_str().unwrap())]);
    let shown = wait_for(&out, 0, b"a=p,");
    wait_for(&out, shown, b"Unknown theme token --mddog-tint, ignored");
    tty.write_all(b"q").unwrap();
    assert_eq!(exits_within(&mut child, LIMIT), Some(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_unknown_key_notice_waits_for_the_first_file_from_the_list() {
    let dir = scratch("unknownlist");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join("alpha.md"), "# Alpha title\n").unwrap();
    std::fs::write(dir.join("mddog/config.toml"), "future_key = 1\n[file_list.preview]\nshow_by_default = false\n").unwrap();
    let Viewer { mut child, mut tty, out } = start(&[], Some(&dir), 80, &[("XDG_CONFIG_HOME", dir.to_str().unwrap())], false);
    let list = wait_for(&out, 0, b"alpha.md");
    assert!(!String::from_utf8_lossy(&out.lock().unwrap()).contains("Unknown config key"));
    tty.write_all(b"alpha\r").unwrap();
    let shown = wait_for(&out, list, b"a=p,");
    wait_for(&out, shown, b"Unknown config key future_key, ignored");
    tty.write_all(b"q").unwrap();
    assert_eq!(exits_within(&mut child, LIMIT), Some(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_unknown_key_notice_shows_once_another_startup_notice_clears() {
    let dir = scratch("unknownafter");
    std::fs::write(dir.join("mddog/config.toml"), "future_key = 1\n").unwrap();
    std::fs::write(dir.join("a.txt"), "# Hello\n").unwrap();
    let a = dir.join("a.txt");
    let Viewer { mut child, mut tty, out } = open(a.to_str().unwrap(), 80, &[("XDG_CONFIG_HOME", dir.to_str().unwrap())]);
    let shown = wait_for(&out, 0, b"a=p,");
    let first = wait_for(&out, shown, b"shown as Markdown");
    assert!(!String::from_utf8_lossy(&out.lock().unwrap()).contains("Unknown config key"));
    wait_for(&out, first, b"Unknown config key future_key, ignored");
    tty.write_all(b"q").unwrap();
    assert_eq!(exits_within(&mut child, LIMIT), Some(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn open_links_terminal_leaves_web_links_to_the_terminal() {
    let dir = scratch("osc8");
    std::fs::write(dir.join("mddog/config.toml"), "open_links = \"terminal\"\n").unwrap();
    std::fs::write(dir.join("a.md"), "[web](https://example.com) and [here](#top)\n").unwrap();
    let a = dir.join("a.md");
    let Viewer { mut child, mut tty, out } = open(a.to_str().unwrap(), 80, &[("XDG_CONFIG_HOME", dir.to_str().unwrap())]);
    let shown = wait_for(&out, 0, b"a=p,");
    let linked = wait_for(&out, shown, b";https://example.com\x1b\\ ");
    assert!(!String::from_utf8_lossy(&out.lock().unwrap()).contains(";#top\x1b\\"));
    tty.write_all(b"fs").unwrap();
    let copied = wait_for(&out, linked, b"\x1b]52;c;aHR0cHM6Ly9leGFtcGxlLmNvbQ==");
    wait_for(&out, copied, b"Copied https://example.com");
    tty.write_all(b"q").unwrap();
    assert_eq!(exits_within(&mut child, LIMIT), Some(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_link_with_no_opener_installed_is_copied_instead() {
    let dir = scratch("noopener");
    std::fs::write(dir.join("mddog/config.toml"), "open_command = [\"mddog-no-such-opener\"]\n").unwrap();
    std::fs::write(dir.join("a.md"), "[web](https://example.com)\n").unwrap();
    let a = dir.join("a.md");
    let Viewer { mut child, mut tty, out } = open(a.to_str().unwrap(), 80, &[("XDG_CONFIG_HOME", dir.to_str().unwrap())]);
    let shown = wait_for(&out, 0, b"a=p,");
    tty.write_all(b"fs").unwrap();
    let copied = wait_for(&out, shown, b"\x1b]52;c;aHR0cHM6Ly9leGFtcGxlLmNvbQ==");
    wait_for(&out, copied, b"Copied https://example.com: mddog-no-such-opener is not installed");
    tty.write_all(b"q").unwrap();
    assert_eq!(exits_within(&mut child, LIMIT), Some(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_frame_that_moves_the_page_writes_no_links_until_it_rests() {
    let dir = scratch("osc8rest");
    std::fs::write(dir.join("mddog/config.toml"), "open_links = \"terminal\"\n").unwrap();
    let page = (1..80).fold(String::new(), |s, i| s + &format!("Line {i} [link {i}](https://rest.example/{i})\n\n"));
    let a = dir.join("a.md");
    std::fs::write(&a, page).unwrap();
    let Viewer { mut child, mut tty, out } = open(a.to_str().unwrap(), 80, &[("XDG_CONFIG_HOME", dir.to_str().unwrap())]);
    wait_for(&out, 0, b";https://rest.example/1\x1b\\");
    let from = quiet(&out);
    tty.write_all(b"jjjjjjjj").unwrap();
    let end = quiet(&out);
    tty.write_all(b"q").unwrap();
    assert_eq!(exits_within(&mut child, LIMIT), Some(true));
    let _ = std::fs::remove_dir_all(&dir);
    let all = out.lock().unwrap()[from..end].to_vec();
    let text = String::from_utf8_lossy(&all);
    let frames: Vec<&str> = text.split("\x1b[?2026h").filter(|f| !f.is_empty()).collect();
    let moved: Vec<&str> = frames.iter().copied().filter(|f| f.contains("a=p,")).collect();
    assert!(!moved.is_empty(), "no frame placed the moved tiles");
    assert!(moved.iter().all(|f| !f.contains("\x1b]8;id=")), "a frame that moved the page wrote links");
    let last = frames.last().unwrap();
    assert!(last.contains("\x1b]8;id=") && !last.contains("a=p,"), "the links didn't come back on their own once the page rested: {last:?}");
    assert!(last.starts_with("\x1b7") && last.ends_with("\x1b8\x1b[?2026l"), "the links moved the cursor, which a search prompt shows: {last:?}");
}

#[test]
fn a_wide_table_scrolled_sideways_writes_no_links_until_it_rests() {
    let dir = scratch("osc8wide");
    std::fs::write(dir.join("mddog/config.toml"), "open_links = \"terminal\"\n").unwrap();
    let cols = 16;
    let row = |f: &dyn Fn(usize) -> String| format!("|{}|\n", (0..cols).map(f).collect::<Vec<_>>().join("|"));
    let table = row(&|i| format!(" a heading wide enough to scroll {i} ")) + &row(&|_| " --- ".into()) + &row(&|i| format!(" [link {i}](https://wide.example/{i}) "));
    let a = dir.join("a.md");
    std::fs::write(&a, table).unwrap();
    let Viewer { mut child, mut tty, out } = open(a.to_str().unwrap(), 80, &[("XDG_CONFIG_HOME", dir.to_str().unwrap()), ("MDDOG_DISPLAY_SCALE", "1")]);
    wait_for(&out, 0, b";https://wide.example/0\x1b\\");
    let from = quiet(&out);
    tty.write_all(b"llll").unwrap();
    let end = quiet(&out);
    tty.write_all(b"q").unwrap();
    assert_eq!(exits_within(&mut child, LIMIT), Some(true));
    let _ = std::fs::remove_dir_all(&dir);
    let text = String::from_utf8_lossy(&out.lock().unwrap()[from..end]).into_owned();
    let frames: Vec<&str> = text.split("\x1b[?2026h").filter(|f| !f.is_empty()).collect();
    let (last, moved) = frames.split_last().unwrap();
    assert!(!moved.is_empty(), "no frame slid the table");
    assert!(moved.iter().all(|f| !f.contains("\x1b]8;id=")), "a frame that slid the table wrote links");
    assert!(last.contains("\x1b]8;id="), "the links didn't come back once the table rested: {last:?}");
}

#[test]
fn iterm2_gets_only_the_link_under_the_pointer() {
    only_the_hovered_link("osc8iterm2", "iTerm2 3.7.9", &[("TERM_PROGRAM", "iTerm.app")]);
    only_the_hovered_link("osc8herdriterm2", "libghostty", &[("LC_TERMINAL", "iTerm2")]);
}

fn only_the_hovered_link(name: &str, version: &str, extra: &[(&str, &str)]) {
    let dir = scratch(name);
    std::fs::write(dir.join("mddog/config.toml"), "open_links = \"terminal\"\n").unwrap();
    let long = ["word"; 400].join(" ");
    let a = dir.join("a.md");
    std::fs::write(&a, format!("[{long}](https://one.example)\n\n[second](https://two.example)\n")).unwrap();
    let reply = String::from_utf8(probe_reply((18, 38))).unwrap().replace("libghostty", version).into_bytes();
    let mut env = vec![("XDG_CONFIG_HOME", dir.to_str().unwrap())];
    env.extend_from_slice(extra);
    let Viewer { mut child, mut tty, out } = start_replying(env!("CARGO_BIN_EXE_mdd").as_ref(), &[a.to_str().unwrap()], None, 80, (18, 38), reply, &env, false);
    wait_for(&out, 0, b"a=p,");
    let shown = quiet(&out);
    tty.write_all(b"\x1b[<35;40;8M").unwrap();
    let linked = wait_for(&out, shown, b";https://one.example\x1b\\ ");
    tty.write_all(b"\x1b[<35;40;40M").unwrap();
    let end = quiet(&out);
    tty.write_all(b"q").unwrap();
    assert_eq!(exits_within(&mut child, LIMIT), Some(true));
    let _ = std::fs::remove_dir_all(&dir);
    let all = out.lock().unwrap()[..end].to_vec();
    let mut screen = LinkScreen::default();
    screen.feed(&all[..shown]);
    assert!(screen.urls().is_empty(), "links before the pointer came: {:?}", screen.urls());
    assert!(String::from_utf8_lossy(&all[shown..linked]).contains("\x1b[58:2::"), "iTerm2's link dashes aren't in the page's color");
    screen.feed(&all[shown..linked + 1]);
    assert!(!String::from_utf8_lossy(&all).contains("two.example"), "a link away from the pointer was written");
    screen.feed(&all[linked + 1..]);
    assert!(screen.urls().is_empty(), "the link stayed after the pointer left it: {:?}", screen.urls());
}

#[test]
fn the_status_row_names_the_terminal_click_that_opens_a_link() {
    let dir = scratch("osc8click");
    std::fs::write(dir.join("mddog/config.toml"), "open_links = \"terminal\"\n").unwrap();
    let long = ["word"; 400].join(" ");
    let a = dir.join("a.md");
    std::fs::write(&a, format!("[{long}](https://example.com)\n")).unwrap();
    let reply = String::from_utf8(probe_reply((18, 38))).unwrap().replace("libghostty", "kitty(0.40.0)").into_bytes();
    let env = [("XDG_CONFIG_HOME", dir.to_str().unwrap()), ("TERM_PROGRAM", "")];
    let Viewer { mut child, mut tty, out } = start_replying(env!("CARGO_BIN_EXE_mdd").as_ref(), &[a.to_str().unwrap()], None, 80, (18, 38), reply, &env, false);
    let shown = wait_for(&out, 0, b"a=p,");
    tty.write_all(b"\x1b[<35;40;8M").unwrap();
    let hovered = wait_for(&out, shown, b" Shift-click opens https://example.com ");
    tty.write_all(b"\x1b[<0;40;8M\x1b[<0;40;8m").unwrap();
    wait_for(&out, hovered, b" Copied https://example.com. Shift-click opens it ");
    tty.write_all(b"q").unwrap();
    assert_eq!(exits_within(&mut child, LIMIT), Some(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn links_go_to_the_terminal_by_default_only_over_ssh() {
    let run = |name: &str, env: &[(&str, &str)]| {
        let dir = scratch(name);
        std::fs::write(dir.join("a.md"), "[web](https://example.com)\n").unwrap();
        let a = dir.join("a.md");
        let mut env = env.to_vec();
        env.push(("XDG_CONFIG_HOME", dir.to_str().unwrap()));
        let Viewer { mut child, mut tty, out } = open(a.to_str().unwrap(), 80, &env);
        wait_for(&out, 0, b"a=p,");
        let end = quiet(&out);
        tty.write_all(b"q").unwrap();
        assert_eq!(exits_within(&mut child, LIMIT), Some(true));
        let _ = std::fs::remove_dir_all(&dir);
        find(&out.lock().unwrap()[..end], b";https://example.com\x1b\\").is_some()
    };
    let ssh = ("SSH_CONNECTION", "192.0.2.1 50000 192.0.2.2 22");
    assert!(run("autossh", &[ssh, ("DISPLAY", ""), ("WAYLAND_DISPLAY", "")]), "no OSC 8 links over SSH");
    assert!(!run("autolocal", &[]), "OSC 8 links outside SSH");
    if cfg!(target_os = "linux") {
        assert!(!run("autox11", &[ssh, ("DISPLAY", "localhost:10.0")]), "OSC 8 links with X forwarding");
    }
}

/// OSC 8 link cells as a terminal keeps them.
#[derive(Default)]
struct LinkScreen {
    links: std::collections::HashMap<(u32, u32), String>,
    batch: std::collections::HashSet<(u32, u32)>,
    framed: bool,
    at: (u32, u32),
    link: Option<String>,
}

impl LinkScreen {
    /// Returns linked cells a frame ended with but didn't link.
    fn feed(&mut self, b: &[u8]) -> Vec<String> {
        let mut stale = Vec::new();
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                0x1b if b.get(i + 1) == Some(&b'[') => {
                    let Some(f) = (i + 2..b.len()).find(|&j| (0x40..=0x7e).contains(&b[j])) else { break };
                    self.csi(std::str::from_utf8(&b[i + 2..f]).unwrap_or(""), b[f], &mut stale);
                    i = f + 1;
                }
                0x1b if matches!(b.get(i + 1), Some(b']' | b'_' | b'P')) => {
                    let Some(e) = (i + 2..b.len()).find(|&j| b[j] == 0x07 || (b[j] == 0x1b && b.get(j + 1) == Some(&b'\\'))) else { break };
                    if b[i + 1] == b']' {
                        self.osc(&b[i + 2..e]);
                    }
                    i = e + if b[e] == 0x07 { 1 } else { 2 };
                }
                0x1b => i += 2,
                b'\r' => {
                    self.at.1 = 1;
                    i += 1;
                }
                b'\n' => {
                    self.at.0 += 1;
                    i += 1;
                }
                c => {
                    if c >= 0x20 && c != 0x7f && c & 0xc0 != 0x80 {
                        self.put();
                    }
                    i += 1;
                }
            }
        }
        stale
    }

    fn put(&mut self) {
        match &self.link {
            Some(u) => {
                self.links.insert(self.at, u.clone());
                self.batch.insert(self.at);
            }
            None => {
                self.links.remove(&self.at);
            }
        }
        self.at.1 += 1;
    }

    fn osc(&mut self, body: &[u8]) {
        let Some(rest) = body.strip_prefix(b"8;") else { return };
        let uri = rest.iter().position(|&c| c == b';').map_or(&b""[..], |p| &rest[p + 1..]);
        self.link = (!uri.is_empty()).then(|| String::from_utf8_lossy(uri).into_owned());
        if self.link.is_some() && !self.framed {
            self.batch.clear();
            self.framed = true;
        }
    }

    fn csi(&mut self, p: &str, f: u8, stale: &mut Vec<String>) {
        match (p, f) {
            ("?2026", b'h') => self.framed = false,
            ("?2026", b'l') => {
                let mut left: Vec<_> = self.links.iter().filter(|(c, _)| !self.batch.contains(c)).map(|(c, u)| format!("{c:?} {u}")).collect();
                left.sort();
                stale.extend(left);
            }
            ("?1049", _) => self.wipe(),
            _ if p.starts_with('?') => {}
            _ => {
                let n: Vec<u32> = p.split(';').map(|s| s.parse().unwrap_or(0)).collect();
                let arg = |i: usize| n.get(i).copied().filter(|&v| v > 0).unwrap_or(1);
                let (r, c) = self.at;
                match f {
                    b'H' | b'f' => self.at = (arg(0), arg(1)),
                    b'J' if n[0] >= 2 || (n[0] == 0 && self.at == (1, 1)) => self.wipe(),
                    b'J' => self.links.retain(|&(lr, lc), _| if n[0] == 1 { lr > r || (lr == r && lc > c) } else { lr < r || (lr == r && lc < c) }),
                    b'K' => self.links.retain(|&(lr, lc), _| lr != r || (n[0] == 0 && lc < c) || (n[0] == 1 && lc > c)),
                    b'X' => self.links.retain(|&(lr, lc), _| lr != r || lc < c || lc >= c + arg(0)),
                    b'G' => self.at.1 = arg(0),
                    b'd' => self.at.0 = arg(0),
                    b'A' | b'F' => self.at.0 = r.saturating_sub(arg(0)).max(1),
                    b'B' | b'E' => self.at.0 = r + arg(0),
                    b'C' => self.at.1 = c + arg(0),
                    b'D' => self.at.1 = c.saturating_sub(arg(0)).max(1),
                    _ => {}
                }
            }
        }
    }

    fn wipe(&mut self) {
        self.links.clear();
        self.batch.clear();
        self.framed = false;
    }

    fn urls(&self) -> std::collections::BTreeSet<&str> {
        self.links.values().map(String::as_str).collect()
    }
}

#[test]
fn link_cells_match_the_links_in_view_after_each_frame() {
    let dir = scratch("osc8frames");
    let trace = dir.join("trace.log");
    std::fs::write(dir.join("mddog/config.toml"), "open_links = \"terminal\"\n").unwrap();
    let page = |first: &str| (1..40).fold(format!("{first} and [keep](https://keep.example/0)\n\n"), |s, i| s + &format!("Line {i} [keep {i}](https://keep.example/{i})\n\n"));
    let a = dir.join("a.md");
    std::fs::write(&a, page("[gone](https://gone.example/)")).unwrap();
    let env = [("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", dir.to_str().unwrap())];
    let Viewer { mut child, mut tty, out } = open(a.to_str().unwrap(), 80, &env);
    wait_for(&out, 0, b";https://gone.example/\x1b\\");
    let mut steps = vec![("open", quiet(&out))];
    std::fs::write(&a, page("gone")).unwrap();
    wait_trace(&trace, "mark reloaded");
    steps.push(("reload", quiet(&out)));
    resize(&tty, libc::winsize { ws_row: 36, ws_col: 70, ws_xpixel: 70 * 18, ws_ypixel: 36 * 38 });
    wait_trace(&trace, "mark resize");
    steps.push(("resize", quiet(&out)));
    tty.write_all(b"?").unwrap();
    wait_for(&out, 0, b"Press ? or Esc");
    steps.push(("help", quiet(&out)));
    tty.write_all(b"?").unwrap();
    steps.push(("help closed", quiet(&out)));
    tty.write_all(b"jjjjj").unwrap();
    steps.push(("scroll", quiet(&out)));
    tty.write_all(b"q").unwrap();
    let quit = exits_within(&mut child, LIMIT);
    let _ = std::fs::remove_dir_all(&dir);
    let all = out.lock().unwrap().clone();
    let mut screen = LinkScreen::default();
    let mut from = 0;
    for (step, end) in steps {
        let stale = screen.feed(&all[from..end]);
        from = end;
        assert!(stale.is_empty(), "after {step}, cells the last frame didn't link still carry links: {stale:?}");
        let urls = screen.urls();
        assert!(!urls.contains("https://gone.example/") || step == "open", "after {step}, a cell still opens the removed link");
        if step == "help" {
            assert!(urls.is_empty(), "links stay under help: {urls:?}");
        } else {
            assert!(urls.iter().any(|u| u.starts_with("https://keep.example/")), "after {step}, no link cells: {urls:?}");
        }
    }
    assert_eq!(quit, Some(true));
}
