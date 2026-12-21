# PLAN: folder-by-folder file list

Status: built and tested on branch `feat/folder-file-list`. Next: step 8 (try it by hand), then step 9 (local install). Last updated: 2026-12-21.

**Starting a new session?** Read "Progress" below first.

## Goal

Change how the file list (`mdd`, `mdd FOLDER`, Ctrl-p) shows files. Today it shows one flat list of every Markdown file under the folder. The new list shows **one folder at a time**, in the style of yazi: sub-folders first, then Markdown files, each with an icon. Enter on a folder opens that folder. Enter on a file opens the file.

Everything else in mddog stays as it is.

| Today | New |
|---|---|
| ![](../../../Desktop/mdd.png) one row per file: `path`, title, age | ![](../../../Desktop/yazi.png) one row per entry: icon + name |

## Decisions

| # | Topic | Decision |
|---|---|---|
| 1 | Keys | Up and Down move. Enter opens the selected folder or file. No yazi keys (`h`, `j`, `k`, `l` and so on). |
| 2 | Filter | Typing still filters, but only the entries in the current folder. |
| 3 | Going up | Only through a `..` row at the top of each sub-folder (Enter on it goes up one level), never above the root: the folder the list starts from (git repo root, current folder, or `mdd FOLDER`). The folder you came from is selected. No other upward navigation. |
| 4 | Ctrl-p start folder | The folder of the open file, with that file selected. |
| 5 | Files shown | Markdown only (`file_list.extensions`). |
| 6 | Empty folders | Show every sub-folder, even if it has no Markdown files. No deep scan. |
| 7 | Row contents | Icon + name only. No title, no age. |
| 8 | Order | Folders first, then files. Each group A–Z, case ignored. |
| 9 | Icons | Nerd Font icons. |
| 10 | Selection | A full-width bar in the theme's `selection-bg` colour. |
| 11 | Preview | Keep the file preview. For a selected folder, show a text list of what is in it. |
| 12 | Other list keys | Ctrl-t, Ctrl-g and Esc work as today. |
| 13 | Old flat list | Removed. No setting to bring it back. |
| 14 | Filter order | Matches keep the folders-first A–Z order, not best match first. `..` is never filtered out. |
| 15 | Other list keys | PageUp, PageDown, Home, End, Ctrl-n, Ctrl-p (in the list), the wheel and clicks work as today. A click on a folder or `..` does what Enter does. |

## How the file list works today

All of this is in `src/viewer/picker.rs` (`Picker`) and `src/viewer/view.rs` (`Viewer`):

- `Picker::new(root)` is made on the first `Action::Browse` (Ctrl-p) or at startup. `picker::scope()` finds the root: the git repo root, else the current folder.
- `Picker::list()` starts `walk()` on a thread. It walks the whole tree with `ignore::WalkBuilder`, reads the first 4 KB of each file for its title (`read_item`), and sends batches. `Event::Listed` wakes the viewer, and `Picker::receive()` takes each batch. Ctrl-g (`all`) adds a second pass that also lists hidden and ignored files, but skips the folders in `SKIPPED` and nested repos.
- `resort()` sorts newest first. `filter()` fuzzy-matches the query on `rel + title` with `nucleo_matcher`.
- `Picker::key()` maps keys to a `Pick`: `Open(path)`, `Close`, `Redraw` and so on. `Viewer` acts on it in `view.rs` (the `Event::Key(k) if self.listing` arm).
- `Picker::draw()` draws the header (folder, count), the filter row, a rule, the rows (`▌` marker, path, title, age) and the hint bar as terminal text.
- `Viewer::place_preview()` asks `Picker::around()` for the selected file and its neighbours. Then `preview::Preview` draws them as images, on its own thread with its own `Engine`. `draw_label()` writes the file name above the preview.

## Design

### 1. Data: entries, not files

Replace `Item { path, rel, title, mtime }` with:

```rust
pub enum Kind { Up, Dir, File }

pub struct Entry {
    pub path: PathBuf,
    /// The file or folder name, without control characters. ".." for `Kind::Up`.
    pub name: String,
    pub kind: Kind,
    pub mtime: SystemTime, // still needed: the preview key uses it
}
```

Add to `Picker`:

- `dir: PathBuf`: the folder shown. It is always `root` or a folder under `root`.
- `want: Option<PathBuf>`: the entry to select once the listing arrives. This is the open file after Ctrl-p, or the folder you came from after `..`.

`root` keeps its meaning: the top limit, the folder that the session-resume report (`resume::path(&p.root)`) names.

### 2. Listing one folder

Replace `walk()` with `list_dir(dir, all, …)`:

- It uses `ignore::WalkBuilder::new(&dir).max_depth(Some(1))`. `.require_git(false)` and the parent `.gitignore` files still apply, so the hidden and ignore rules stay as they are today.
- With Ctrl-g (`all`), it runs the same second pass as today (`standard_filters(false)`, `.ignore` kept), also at depth 1. It never shows `SKIPPED` folders or nested repos (a folder with its own `.git`) as sub-folders.
- It keeps folders and files where `listed(path)` is true. It ignores everything else.
- It doesn't read file contents, because there are no titles. This makes the list faster.
- It keeps the thread, the batch channel and `Event::Listed`, so `first_batch()`, `receive()` and the viewer code don't change. One folder is usually one batch. `CAP` (10,000) still applies, per folder.
- If `dir != root`, it puts a `Kind::Up` entry first.

Delete `read_item()`. Keep `title()` only if something else uses it (the tests in this file do). If not, delete it and its test.

### 3. Sort and filter

- `resort()`: `Up` first, then `Dir`, then `File`, each group sorted by `name.to_lowercase()` and then `name`.
- `filter()`: match the query on `name` only (no path, no title). Show only matches, in the sort order above (decision 14). `..` is never filtered out, so the way up stays visible.
- On folder change: clear the query, set `sel = 0` and `top = 0`, then select `want` when it arrives (as `resort()` does today with `keep`).

### 4. Keys (`Picker::key`)

| Key | Today | New |
|---|---|---|
| Enter, click on a row | `Pick::Open(file)` | File: `Pick::Open(file)`, as today. Folder: `self.enter(path)`, `Pick::Redraw`. `..`: `self.enter(parent)` with `want = dir`, `Pick::Redraw` |
| Up, Down (and PageUp, PageDown, Home, End, wheel, Ctrl-n, Ctrl-p) | move | unchanged |
| typing, Backspace, Ctrl-u, Ctrl-w | edit the filter | unchanged; the filter now covers the current folder only |
| Esc, Ctrl-c, Ctrl-z, Ctrl-t, Ctrl-g, preview keys | as today | unchanged. Ctrl-g relists the **current** folder |

Backspace on an empty filter does nothing, as today. It does **not** go up.

`enter(path)` sets `dir`, clears the query and calls `self.list(wake)`. `Picker` already keeps `wake` from the last `list()`.

### 5. Ctrl-p and startup (`view.rs`, `main.rs`)

- **Startup, `mdd`:** `root = dir = scope(cwd)`, as today.
- **Startup, `mdd FOLDER`:** `root = dir = FOLDER`, as today (`main.rs:121`).
- **Ctrl-p (`Action::Browse`):** keep `follow()` for the root: it changes only when the file is outside the current root. Then set `dir` to the open file's folder and `want` to the file. For piped input (`self.stdin`), `dir = root`.
- A Ctrl-p that reopens the list in the same `dir` keeps the last filter, as today. A different `dir` clears it.

### 6. Drawing (`Picker::draw`)

Header rows 1–3 keep their layout:

- Row 1: the shown folder, as `home_short(dir)` (today it is `root`). On the right: the count, now `"3 folders, 5 files"`, plus `with ignored`, `listing…`, or `x of y` while filtering, as today.
- Row 2: the filter prompt, unchanged.
- Row 3: the rule, unchanged.

Each list row:

```
<bar> <icon> <name><padding to the full list width>
```

- **Icons** (Nerd Font, private use area), as constants at the top of `picker.rs`:
  - Folder: U+F07B (`nf-fa-folder`)
  - Selected folder: U+F07C (`nf-fa-folder_open`), as in the yazi screenshot
  - Markdown file: U+F48A (`nf-oct-markdown`)
  - `..`: U+F07C or U+F0AA (`nf-fa-arrow_circle_up`), whichever looks best in a real terminal
  
  Each icon is followed by one space. Check the code points in a Nerd Font terminal before you commit them.
- **Colours:** folder names and icons in `pal.link` (blue in the GitHub themes, as in the yazi screenshot). File names in `pal.fg`. Matched filter letters in `bright`, as today (`styled()`).
- **Selection:** the whole row, from the list's first column to its last, gets `bg(pal.selection_bg)`. This replaces the `▌` marker. Optional, if it looks right: rounded ends with Nerd Font half-circles U+E0B6 and U+E0B4, drawn in `selection_bg` on the normal background.
- A long name is cut at the end with `…` (`styled()`). `styled_tail()` was there to keep the file name of a long path. If nothing else uses it, delete it.
- Empty states: `"No Markdown files or folders here"` (was `"No Markdown files here"`) and `"No entries match"`.
- Delete `age()` and its test (`ages_are_short`), since no row uses the age now.

**Icon width.** `term::width()` (unicode-width) counts private-use characters as 1 cell. Most Nerd Font "Mono" fonts draw them in 1 cell. Non-Mono Nerd Fonts can draw them wider, so the trailing space after the icon matters. yazi does the same. With no Nerd Font, the icons show as boxes. That is accepted (decision 9).

### 7. Preview

**A file is selected:** nothing changes. `around()` must return **files only**: the selected entry if it is a file, then the nearest file above and below. It must never return a folder or `..`, because `Preview` would try to draw a folder as Markdown.

**A folder or `..` is selected:**

- `Viewer::place_preview()` calls `pk.place(None, …)` so the last file preview goes away, the same as the `None` branch today.
- `Picker::draw()` draws a text listing of that folder in the preview `Area`: icon + name, folders first, the same filters (hidden, ignored, `listed`), cut to the area's rows. Add `… N more` on the last row when it doesn't fit.
- Read this listing on the main thread with `std::fs::read_dir`. For the ignore rules, use the same depth-1 `WalkBuilder`. Cache it in `Picker` by the folder's path, and clear the cache on `list()`. One folder is small, so no thread is needed. If a very large folder makes moving slow, move it to the list thread later.
- The label above the preview names the folder, for example ` dev-docs/ `. The preview keys (Ctrl-e and so on) do nothing on a folder.
- Ctrl-t still hides the whole preview area.

Built: `Viewer::preview_keys()` and `draw_label()` needed no change. `Picker::around()` returns no files while a folder is selected, and the existing code then removes the shown preview and its label. The preview code in `preview.rs` does not change.

### 8. What does not change

- The viewer, the `Engine`, rendering, themes and config keys.
- `picker::listed()`, `picker::readmes()`, "Did you mean", and link following.
- `Pick` and how `Viewer` handles `Open`, `Close`, `Quit` and `Suspend`. Backspace and Ctrl-o go back to the list as today (F5).
- The preview's threads, caching, scrolling and limits (F6, F9, F10).
- `--headless` and `--render`. They don't use the file list.

## Files to change

| File | Change |
|---|---|
| `src/viewer/picker.rs` | `Entry`/`Kind`, `dir`/`want`, `list_dir`, sort, filter, `enter`, keys, `draw`, folder preview listing, icons. Remove `read_item`, `age`, and `title`/`styled_tail` if they are unused |
| `src/viewer/view.rs` | `Action::Browse` calls `open_in` with the file's folder and the file. The two `draw()` calls lose the time argument, since no row shows an age |
| `src/main.rs` | Probably no change. Check line 121 (`mdd FOLDER` root) |
| `docs/behavior.md` | Rewrite rows F1, F2, F4 and F8. Update F6 for folders. Add a row (F11) for Enter on a folder and `..`, with its tests |
| `website/content/docs/file-list.mdx` | Describe the folder view. Remove "path, first heading, and age", "newest first" and "fuzzy match on the path and the heading" |
| `fork_mods/README.md` (new) | A one-line entry for this change, linking to this plan |

## Tests

Update (in `src/viewer/picker.rs` unless noted):

- `p01_newest_first_before_typing` → `p01_folders_first_then_files_a_to_z`
- `p02_typing_filters_by_path_and_title` → `p02_typing_filters_names_in_this_folder`
- `walk_skips_hidden_ignored_and_other_files`: at depth 1, folders included
- `ctrl_g_adds_ignored_and_hidden_files_but_not_dependencies`: at depth 1. `node_modules` and the others never show as folders
- `rows_fit_the_width_and_mark_matches`: icon + name, full-width bar
- `a_long_path_keeps_its_file_name` → `a_long_name_is_cut_at_the_end`
- `around_is_the_selection_then_its_neighbors`: files only
- `the_list_follows_the_file_to_another_repo`: also checks `dir`
- `f01_ctrl_p_lists_files` (`src/viewer/app.rs`): probably unchanged, since it tests the action
- `bare_mdd_lists_files_and_opens_one` (`tests/help.rs`): it waits for `"Beta title"` and types `bet` from the root. The new list has no titles, and `beta.md` is in `sub/`. Rewrite it: wait for `sub`, press Enter, wait for `beta.md`, press Enter, then check the page shows

Add:

- `enter_on_a_folder_lists_it_and_clears_the_filter`
- `dot_dot_goes_up_and_selects_the_folder_left`
- `dot_dot_never_shows_at_the_root`
- `ctrl_p_opens_in_the_file_s_folder_with_it_selected`
- `a_selected_folder_previews_its_entries_as_text`
- `around_skips_folders`
- `folders_show_even_without_markdown_inside`
- a pty test in `tests/help.rs`: open `mdd`, go into a folder, open a file, then Ctrl-p comes back to that folder with the file selected

Name each new test in the matching `docs/behavior.md` row. Then run:

```sh
./check.sh
python3 reference/keymap-check.py
```

## Steps

| # | Step | State |
|---|---|---|
| 1 | Make a branch: `git switch -c feat/folder-file-list` | Done |
| 2 | `picker.rs`: data model, listing one folder, sort and filter, with unit tests | Done (`1ae5e82`) |
| 3 | `picker.rs`: keys (`enter`, `..`), with unit tests | Done (`1ae5e82`) |
| 4 | `picker.rs`: drawing (icons, bar, header count, empty states, folder preview) | Done (`1ae5e82`) |
| 5 | `view.rs`: Ctrl-p opens in the file's folder with the file selected | Done (`5da33b9`) |
| 6 | Fix `tests/help.rs` and add the pty tests | Done (`1ae5e82`, `5da33b9`) |
| 7 | `docs/behavior.md`, website docs, `fork_mods/README.md` | Done (`fff0b56`) |
| 8 | Try it by hand in Ghostty or kitty with a Nerd Font: light and dark themes, preview right and bottom, an 80-column window. Check the icons look right (code points below) | **Next** |
| 9 | Replace the Homebrew `mdd` with a link to the local build. See "Local install" below | To do. Needs the user's OK: it changes the system `mdd` |

## Progress

Notes for whoever picks this up next.

### Where things are

- Repo: `/Users/wernerpyke/Github/mddog`, branch `feat/folder-file-list`, 4 commits on top of `main` (`959bd8e`):
  - `1ae5e82` feat(file-list): show one folder at a time, yazi style
  - `5da33b9` feat(file-list): open Ctrl-p in the shown file's folder
  - `bb50d96` docs(fork): add CLAUDE.md and the folder file list plan
  - `fff0b56` docs(file-list): describe the folder-by-folder list
- Nothing is pushed. Nothing is merged to `main`. Push or merge only when the user asks.
- `cargo test --locked` passes in full: 525 unit tests and 120 pty tests in `tests/help.rs`, among others. `python3 reference/keymap-check.py` passes (104 rows, 493 test names).

### What was built (differences from the design above)

- `picker.rs` holds almost all of the change. Rows are `Entry { path, name, kind: Kind::{Up, Dir, File}, mtime }`. `read_folder()` lists one folder (depth 1) for both the list thread and the folder preview. `Picker::open_in(folder, file)` sets the folder and the entry to select. `fresh` keeps the first entry after `..` selected until a key moves the selection.
- `view.rs` changed in only 2 places: `Action::Browse` calls `open_in` (4 lines), and the two `draw()` calls lost their time argument (rows no longer show an age). `preview_keys()` and `draw_label()` needed **no** change: `around()` returns no files while a folder is selected, and the existing code then removes the page preview and its label.
- `tests/help.rs`: `scratch()` now writes a `.gitignore` with `/mddog/` and `/cfg/`, so the tests' own config folders don't show in the list. Tests that waited for a file's heading now wait for its name, or for the `FILE_ICON` / `UP_ICON` constants.
- Icons used: folder U+F07B, selected folder U+F07C, Markdown file U+F48A, `..` U+F0AA. Not yet checked by eye in a Nerd Font terminal (step 8).
- Not done, optional: rounded ends on the selection bar (Nerd Font half-circles U+E0B6, U+E0B4).

### Known issues

- `./check.sh` fails on this Mac whatever the code: clippy from Rust 1.96 reports errors in code this change does not touch (`src/render/doc/dollars.rs:312`, `src/render/math.rs:774`, `src/viewer/view.rs:205`, `tests/watch.rs`). The original code gives the same errors. The project targets Rust 1.95. Treat only new clippy output in changed files as ours.
- The website's file list drawing (`FileListPreview` in `website/app/components/mddog-previews.tsx`) still shows the old look: paths, titles and ages. Left as is. The fork can't deploy the website anyway (no Cloudflare secrets).
- The website gate (`cd website && pnpm install && pnpm types:check && pnpm build`) was not run. Only `.mdx` text changed.

### To continue

1. `cd /Users/wernerpyke/Github/mddog && git switch feat/folder-file-list && git status` (expect a clean tree).
2. Step 8: `cargo build --release --locked`, then run `target/release/mdd` in a Nerd Font terminal from a folder with sub-folders and Markdown files. Fix what looks wrong, with a test for each fix.
3. Step 9: ask the user first, then follow "Local install" below.
4. Then ask the user whether to merge the branch into the fork's `main`, and whether to push to `origin`.

## Local install

Today `/opt/homebrew/bin/mdd` is Homebrew's link to `../Cellar/mddog/1.11.0/bin/mdd`. Replace it with a soft link to the fork's release build. Then `mdd` on the command line, and the mddog Claude Code plugin (which runs `mdd` from `PATH`), use the fork.

Do this once:

```sh
cd /Users/wernerpyke/Github/mddog
cargo build --release --locked                 # builds target/release/mdd
brew unlink mddog                              # removes Homebrew's /opt/homebrew/bin/mdd link, keeps the formula installed
brew pin mddog                                 # stops `brew upgrade` from upgrading and linking it again
ln -s /Users/wernerpyke/Github/mddog/target/release/mdd /opt/homebrew/bin/mdd
```

Check:

```sh
ls -l /opt/homebrew/bin/mdd   # -> /Users/wernerpyke/Github/mddog/target/release/mdd
which mdd                     # /opt/homebrew/bin/mdd
mdd --version                 # the fork's version (1.18.0 or later), not 1.11.0
```

After each code change, run `cargo build --release --locked` again. The link always points at the latest build.

Notes:

- `cargo clean` deletes `target/release/mdd`, so the link breaks until the next release build.
- `brew doctor` may warn about an unlinked keg or a link it doesn't own. That is expected.
- To go back to Homebrew's `mdd`:

  ```sh
  rm /opt/homebrew/bin/mdd
  brew unpin mddog
  brew link mddog
  ```

## Risks

- **Upstream merges.** `picker.rs` changes a lot. Future changes from `qu8n/mddog` to the file list will conflict. Keep the change inside `picker.rs` and the few `view.rs` functions above.
- **Icon width.** See the icon width note in Design §6. Test in your own terminal and font.
- **`behavior.md` drift.** `keymap-check.py` fails if a renamed test is still named there. Update both together.
