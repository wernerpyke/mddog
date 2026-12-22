# PLAN: show ignored folders and files dimmed

Status: in progress on branch `feat/show-ignored-dimmed`. Last updated: 2026-12-22.

## Problem

The file list skips everything that Git ignores. In a folder-by-folder list, a missing folder looks like a bug. Example: in `dnd_builder`, `.gitignore` lists `campaigns/`, so the folder with the user's Markdown files does not show.

## Decisions

| # | Topic | Decision |
|---|---|---|
| 1 | Ignored entries | Always shown: folders, and files with a listed extension |
| 2 | Look | Icon and name in the theme's `fg-muted` colour, also when selected. Matched filter letters stay bright |
| 3 | Order | Mixed with the other entries: folders first, then files, each A to Z |
| 4 | Always left out when ignored or hidden | `.git`, `node_modules`, `.venv`, `vendor`, `target`, and nested Git repos. Same as Ctrl-g today |
| 5 | `.ignore` files | Still hide entries completely. This is the way to hide a folder from the list |
| 6 | Ctrl-g | Adds only hidden entries (names that start with a dot). They are dimmed only if Git also ignores them |
| 7 | Text | The header says `with hidden` (was `with ignored`), and the hint row says `Ctrl-g hidden` (was `ignored`) |
| 8 | Inside an ignored folder | Its entries show in normal colours, unless a rule matches them directly. Otherwise the whole list would be dim |
| 9 | Folder preview | Same rules and same dimming as the list |
| 10 | Config | No new setting |

## Design

All code changes are in `src/viewer/picker.rs`.

- `Entry` gets `ignored: bool`.
- `read_folder()` runs up to three depth-1 passes. A path that an earlier pass gave is skipped, so the usual entries still fill the 10,000 cap first:
  1. The usual rules. Not dimmed.
  2. Only with Ctrl-g: the usual rules plus hidden entries, without the folders in decision 4. Not dimmed.
  3. No Git rules, `.ignore` kept, hidden entries only with Ctrl-g, without the folders in decision 4. Dimmed.
- One function gives an entry's colour, for the list and the folder preview.

## Tests

- `walk_skips_hidden_ignored_and_other_files` becomes `walk_skips_hidden_and_other_files_and_marks_ignored_ones`.
- `ctrl_g_adds_ignored_and_hidden_entries_but_not_dependencies` becomes `ctrl_g_adds_hidden_entries_but_not_dependencies`.
- New: `ignored_entries_are_dimmed_in_the_list_and_the_folder_preview`, `an_ignored_folder_opens_with_its_entries_in_normal_colors`, `a_dot_ignore_file_still_hides_entries`.
- `tests/help.rs`: `scratch()` writes `.ignore` instead of `.gitignore`, so the tests' own config folders stay out of the list.

## Docs

`docs/behavior.md` (F1, F6, F8), `website/content/docs/file-list.mdx`, `website/content/docs/keys.mdx`, `fork-mods/README.md`.

## Steps

| # | Step | State |
|---|---|---|
| 1 | Code and tests | Done |
| 2 | Docs | Done |
| 3 | Release build, then the user tries it in `dnd_builder` | **Next**: built, waiting for the user |
| 4 | Move lasting notes to `README.md`, delete this plan, merge | To do |
