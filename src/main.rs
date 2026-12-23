#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

use mddog::viewer::view;
use mddog::*;

use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: mdd [file.md|dir]
       command | mdd";

const HELP: &str = "View Markdown in your terminal the way a browser renders it.

Usage
  mdd                       list Markdown files from current repo or directory to view
  mdd file.md               view a Markdown file
  mdd file.md#heading       view a Markdown file from a heading
  mdd dir                   list Markdown files in a directory to view
  command | mdd             view the output of a command as Markdown

Options
  -h, --help                show this help
  -V, --version             show the version

In the viewer, press ? to list the keys.
";

fn main() {
    resume::take_token();
    resume::set_program(std::env::args_os().next().as_deref());
    trace::start();
    let _ = signal_hook::flag::register(libc::SIGUSR1, std::sync::Arc::default());
    let mut files: Vec<String> = Vec::new();
    let mut options = true;
    let mut headless: Option<u16> = None;
    let mut webp = false;
    let mut render: Option<PathBuf> = None;
    let (mut cols, mut rows, mut scroll, mut dark): (Option<u16>, Option<u16>, Option<u32>, Option<bool>) = (None, None, None, None);
    let cells = |name: &str, v: Option<String>| v.and_then(|n| n.parse().ok()).filter(|n: &u16| (1..=1000).contains(n)).unwrap_or_else(|| usage(&format!("{name} needs a number from 1 to 1000")));
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--webp" if options => webp = true,
            "--headless" if options => match args.next().and_then(|n| n.parse().ok()).filter(|&n: &u16| (1..=255).contains(&n)) {
                Some(n) => headless = Some(n),
                None => usage("--headless needs a column count from 1 to 255"),
            },
            "--render" if options => match args.next().filter(|p| !p.is_empty()) {
                Some(p) => render = Some(PathBuf::from(p)),
                None => usage("--render needs a file to write"),
            },
            "--cols" if options => cols = Some(cells("--cols", args.next())),
            "--rows" if options => rows = Some(cells("--rows", args.next())),
            "--scroll" if options => match args.next().and_then(|n| n.parse().ok()) {
                Some(n) => scroll = Some(n),
                None => usage("--scroll needs a row number, 0 or more"),
            },
            "--theme" if options => match args.next().as_deref() {
                Some("dark") => dark = Some(true),
                Some("light") => dark = Some(false),
                _ => usage("--theme needs dark or light"),
            },
            "-h" | "--help" if options => {
                print!("{HELP}");
                return;
            }
            "-V" | "--version" if options => {
                println!("mdd {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--" if options => options = false,
            "-" => files.push(arg),
            _ if options && arg.starts_with('-') => usage(&format!("unknown option {arg}. To open a file whose name starts with -, use ./{arg} or -- {arg}")),
            "" => usage("the file name is empty"),
            _ => files.push(arg),
        }
    }
    let joined = files.join(" ");
    let file = match &files[..] {
        [] if stdin_is_tty() => String::new(),
        [] => "-".to_string(),
        [f] => f.clone(),
        _ if files.len() > 1 && Path::new(&joined).exists() => fail(&format!("got {} files, but \"{joined}\" is one file. Put quotes around a name that has spaces", files.len())),
        _ => fail(&format!("can open only one file at a time, but got {}: {}", files.len(), files.join(", "))),
    };
    config::load().unwrap_or_else(|e| fail(&format!("config: {e}")));
    if webp && headless.is_none() {
        usage("--webp needs --headless");
    }
    if render.is_none() && (cols.is_some() || rows.is_some() || scroll.is_some() || dark.is_some()) {
        usage("--cols, --rows, --scroll and --theme need --render");
    }
    if let Some(out) = render {
        if headless.is_some() || webp {
            usage("--render can't go with --headless or --webp");
        }
        let (Some(cols), Some(rows)) = (cols, rows) else { usage("--render needs --cols and --rows") };
        if file.is_empty() || file == "-" {
            usage("--render needs a file, not standard input");
        }
        check_file(Path::new(&file)).unwrap_or_else(|e| fail(&e));
        std::process::exit(render_once::run(&render_once::Job { file: PathBuf::from(file), out, cols, rows, scroll: scroll.unwrap_or(0), dark }));
    }
    if let Some(cols) = headless {
        if file.is_empty() {
            usage("--headless needs a file");
        }
        if file == "-" {
            usage("--headless needs a file, not standard input");
        }
        check_file(Path::new(&file)).unwrap_or_else(|e| fail(&e));
        std::process::exit(headless::run(PathBuf::from(file), cols, webp));
    }
    if let Some(why) = view::refusal() {
        eprintln!("{}", fit(&why));
        std::process::exit(1);
    }
    if file.is_empty() || (file != "-" && Path::new(&file).is_dir()) {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let root = if file.is_empty() { viewer::picker::scope(&cwd, &cwd) } else { std::fs::canonicalize(&file).unwrap_or_else(|_| PathBuf::from(&file)) };
        std::process::exit(view::browse(root));
    }
    let code = if file == "-" {
        if stdin_is_tty() {
            eprintln!("{}", fit("mdd: reading Markdown from the keyboard. Type it, then press Ctrl-D to open it, or Ctrl-C to quit."));
        }
        let path = stdin_copy().unwrap_or_else(|e| fail(&e));
        let code = view::run(path.clone(), true, None);
        let _ = std::fs::remove_file(path);
        code
    } else {
        let (file, heading) = viewer::link::split_heading(&file);
        check_file(Path::new(file)).unwrap_or_else(|e| fail(&e));
        view::run(PathBuf::from(file), false, heading)
    };
    std::process::exit(code);
}

fn stdin_is_tty() -> bool {
    std::io::stdin().is_terminal()
}

fn stdin_copy() -> Result<PathBuf, String> {
    let mut bytes = Vec::new();
    std::io::stdin().read_to_end(&mut bytes).map_err(|e| format!("can't read standard input: {}", mddog::error::io(&e)))?;
    if bytes.is_empty() {
        usage("no file given, and standard input is empty");
    }
    if mddog::render::media::looks_binary(&bytes) {
        return Err("standard input looks like a binary file, not Markdown".into());
    }
    let path = tmp::stdin_copy();
    tmp::write_private(&path, &bytes).map_err(|e| format!("can't save standard input to a temp file: {}", mddog::error::io(&e)))?;
    Ok(path)
}

fn check_file(path: &Path) -> Result<(), String> {
    let shown = term::printable(&path.display().to_string());
    if let Some(url) = ["http://", "https://"].iter().find(|p| shown.starts_with(*p)).map(|_| &shown) {
        return Err(format!("can't open URLs, only local files. Download it first: curl -sL {url} | mdd"));
    }
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if std::fs::symlink_metadata(path).is_ok() {
                return Err(format!("{shown} is a link to a file that does not exist"));
            }
            return Err(match near_match(path) {
                Some(m) => format!("{shown}: no such file. Did you mean {}?", term::printable(&m.display().to_string())),
                None => format!("{shown}: no such file"),
            });
        }
        Err(e) => return Err(format!("{shown}: {}", mddog::error::io(&e))),
    };
    if meta.is_dir() {
        return Err(match viewer::picker::readmes(path).into_iter().next() {
            Some(r) => format!("{shown} is a directory. Did you mean {}?", term::printable(&r.display().to_string())),
            None => format!("{shown} is a directory, not a file. Give a {} file", config::get().file_list.names()),
        });
    }
    let mut head = Vec::new();
    if meta.is_file() {
        std::fs::File::open(path).and_then(|f| f.take(8000).read_to_end(&mut head)).map_err(|e| format!("{shown}: {}", mddog::error::io(&e)))?;
    }
    if mddog::render::media::looks_binary(&head) {
        return Err(format!("{shown} looks like a binary file, not Markdown"));
    }
    Ok(())
}

fn near_match(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_string_lossy().to_lowercase();
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let stem = |n: &str| n.rsplit_once('.').map_or(n.to_string(), |(s, _)| s.to_string());
    let mut best: Option<(usize, PathBuf)> = None;
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let cand = e.file_name().to_string_lossy().to_lowercase();
        if !viewer::picker::listed(Path::new(&cand)) {
            continue;
        }
        let d = if stem(&cand) == stem(&name) { 0 } else { distance(&cand, &name) };
        if d <= 1 && best.as_ref().is_none_or(|(b, _)| d < *b) {
            best = Some((d, path.with_file_name(e.file_name())));
        }
    }
    best.map(|(_, p)| p)
}

fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            d[i][j] = (d[i - 1][j] + 1).min(d[i][j - 1] + 1).min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d[i][j] = d[i][j].min(d[i - 2][j - 2] + 1);
            }
        }
    }
    d[a.len()][b.len()]
}

fn usage(msg: &str) -> ! {
    eprintln!("{}\n{USAGE}\nRun mdd --help for the options.", fit(&format!("mdd: {}", term::printable(msg))));
    std::process::exit(2);
}

fn fail(msg: &str) -> ! {
    eprintln!("{}", fit(&format!("mdd: {}", term::printable(msg))));
    std::process::exit(2);
}

fn fit(msg: &str) -> String {
    if std::io::stderr().is_terminal() {
        return term::wrap(msg, usize::from(term::size_of(2).cols));
    }
    msg.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_distance() {
        assert_eq!(distance("readme.md", "readme.dm"), 1);
        assert_eq!(distance("nope.md", "noperm.md"), 2);
        assert_eq!(distance("readme.md", "readme.md"), 0);
        assert_eq!(distance("readme.md", "redme.md"), 1);
    }

    #[test]
    fn near_match_accepts_one_edit_or_the_same_stem() {
        let dir = std::env::temp_dir().join(format!("mddog-near-{}-{:x}", std::process::id(), tmp::nonce()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["readme.md", "notes.mdx", "guide.markdown", "guid.md", "todo.txt", "plan.md"] {
            std::fs::write(dir.join(f), "x").unwrap();
        }
        let near = |n: &str| near_match(&dir.join(n)).map(|p| p.file_name().unwrap().to_string_lossy().into_owned());
        assert_eq!(near("raedme.md").as_deref(), Some("readme.md"));
        assert_eq!(near("README.MD").as_deref(), Some("readme.md"));
        assert_eq!(near("readme.markdown").as_deref(), Some("readme.md"));
        assert_eq!(near("note.mdx"), None);
        assert_eq!(near("guide.md").as_deref(), Some("guide.markdown"));
        assert_eq!(near("plans.md").as_deref(), Some("plan.md"));
        assert_eq!(near("rdme.md"), None);
        assert_eq!(near("todo.md"), None);
        assert_eq!(near("zzz.md"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
