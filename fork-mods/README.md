# Fork modifications

This fork (`wernerpyke/mddog`) changes the original project (`qu8n/mddog`) as listed below.

Write a `PLAN-<topic>.md` in this folder before you start a change. When the change is done, move the notes worth keeping into this file and delete the plan.

| Change | Merged to `main` | Details |
|---|---|---|
| The file list shows one folder at a time, in the style of yazi | 2026-12-22 | [Folder-by-folder file list](#folder-by-folder-file-list) |
| The file list shows files and folders that Git ignores, dimmed | 2026-12-22 | [Ignored files and folders](#ignored-files-and-folders) |
| The help text for `r` says that it also reloads the page | 2026-12-22 | [Help text for `r`](#help-text-for-r) |
| `mdd file.md#heading` opens the file at a heading | 2026-12-23 | [Open at a heading](#open-at-a-heading) |

## Folder-by-folder file list

The original shows one flat list of every Markdown file under the folder, newest first, with each file's title and age. This fork shows one folder at a time: sub-folders first, then Markdown files, each with an icon and its name.

For the behaviour, see rows F1 to F11 in [`docs/behavior.md`](../docs/behavior.md) and the [file list page](../website/content/docs/file-list.mdx) of the website docs.

### Design choices

- The flat list is removed. There is no setting to bring it back.
- There are no yazi keys (`h`, `j`, `k`, `l`), because typing filters the list.
- The `..` row is the only way up. Backspace on an empty filter does nothing.
- Every sub-folder shows, even one with no Markdown files. To hide those, mddog would have to scan the whole tree.
- Rows have no title or age, so mddog does not read file contents to build the list.
- Filter matches keep the A to Z order. The best match does not move to the top.
- The icons need a Nerd Font. There is no fallback: without one, they show as boxes.

### Ignored files and folders

The original hides everything that Git ignores until you press Ctrl-g. In a folder-by-folder list, a missing folder looks like a bug, so this fork always shows ignored entries, dimmed.

- Ctrl-g adds only hidden entries (names that start with a dot).
- Ignored dependency folders (`node_modules`, `target` and similar) and ignored nested Git repos stay out of the list. To browse one, run `mdd FOLDER`.
- To hide a folder completely, name it in an `.ignore` file.
- Inside an ignored folder, entries have normal colours. Otherwise the whole list would be dim.
- There is no config setting for this.

### Merging from upstream

- Expect conflicts in `src/viewer/picker.rs` when the original project changes its file list. Almost all of this change is in that file. `src/viewer/view.rs` has only small changes: `Action::Browse` and the calls to `Picker::draw()`.
- `keymap-check.py` fails if `docs/behavior.md` names a test that no longer exists. Update both together.
- In `tests/help.rs`, `scratch()` writes an `.ignore` file, so that the tests' own config folders do not show in the list.

### Known issue

The website's drawing of the file list (`FileListPreview` in `website/app/components/mddog-previews.tsx`) still shows the old look. This fork does not deploy the website.

## Help text for `r`

The original help text for `r` is "Reload the config and theme files". But `r` also reads the Markdown file and its local images again, so this fork's text is "Reload the page, config and theme files". Only the text changed, in `src/viewer/keys.rs` and `website/content/docs/keys.mdx`.

This matters because mddog watches only the Markdown file. When a linked image changes, such as an SVG, the page does not reload by itself:

- **In the terminal viewer:** press `r`.
- **In the Claude Code pane:** run `pkill -USR1 -x mdd`. This reloads every running `mdd`.

## Open at a heading

The original treats `file.md#heading` on the command line as a file name, and fails. This fork opens the file and scrolls to the heading, with the same code that a followed link uses. See row 44a in [`docs/behavior.md`](../docs/behavior.md).

- A file whose full name exists wins, so a file named `a#b.md` still opens.
- `mdd` splits at the last `#`, and only if the part before it is a file or has a Markdown extension. Other names give the same error as before.
- If no heading matches, the file opens at the top with a notice.
- Only the viewer does this. `--headless` and `--render` still need a plain file name, so the plugin protocol did not change.

## Local install

`~/.local/bin/mdd` is a soft link to this repo's release build. `mdd` on the command line, and the mddog Claude Code plugin (which runs `mdd` from `PATH`), use it. The link is not in `/opt/homebrew/bin`, because Homebrew manages that folder.

To set it up, run this from the repo root:

```sh
cargo build --release --locked
brew uninstall mddog                           # only if Homebrew's copy is installed
ln -s "$PWD/target/release/mdd" ~/.local/bin/mdd
which -a mdd                                   # expect only ~/.local/bin/mdd
```

- **Update:** run `cargo build --release --locked` after each code change. The link always uses the latest build.
- **Free disk space:** use `cargo clean --profile dev`. A full `cargo clean` deletes the release build, and `mdd` stops working until you build again.
- **`PATH` order:** if `/opt/homebrew/bin` comes before `~/.local/bin` on your `PATH`, a Homebrew `mdd` runs first.
- **Go back to Homebrew's copy:** `rm ~/.local/bin/mdd && brew install qu8n/tap/mddog`

## `./check.sh` fails with Rust 1.96

The project targets Rust 1.95. Clippy from Rust 1.96 reports errors in code that this fork did not change: `src/render/doc/dollars.rs`, `src/render/math.rs`, `src/viewer/view.rs` and `tests/watch.rs`. The original code gives the same errors. Look only at new errors in the files you change.
