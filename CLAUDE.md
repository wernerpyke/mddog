# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## This is a fork

- `origin` is `wernerpyke/mddog` (the fork). `upstream` is `qu8n/mddog` (the original).
- Work directly on `main`. Do not create branches for changes. Do not push to `origin` unless asked. Never push or open a pull request to `upstream` unless asked.
- After each push to `main`, always run `cargo clean --profile dev` to free disk space. Do not run a plain `cargo clean`: it also deletes `target/release/mdd`, which the installed `mdd` links to.
- To sync: `git fetch upstream`, then merge `upstream/main` into `main`. Do not rebase `main`.
- `~/.local/bin/mdd` is a soft link to `target/release/mdd`. Homebrew's `mddog` is uninstalled (see "Local install" in `fork-mods/README.md`). Rebuild with `cargo build --release --locked` to update it.
- `fork-mods/` tracks this fork's changes. `README.md` lists them, with design choices, upstream merge notes and known issues. Read it before you change code. Write a `PLAN-<topic>.md` before the code of a new change, and keep it up to date when decisions change. When the change is done, move the lasting notes into `README.md` and delete the plan.

## Read first

- `ARCHITECTURE.md`: the code map, the rules between modules ("Architecture invariant"), threads, coordinates, security. Read it before you change code.
- `CONTRIBUTING.md`: checks, tests, debug environment variables, release steps.
- `docs/behavior.md`: the contract for keys and events. Each row names the test that covers it.

## Commands

mddog is one Rust binary, `mdd` (Rust 1.95, edition 2024), for macOS and Linux.

```sh
./check.sh                                  # the full gate: fmt, clippy, tests, plugin checks
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked                         # all tests
cargo test --test search                    # one integration test file (tests/search.rs)
cargo test --test search some_test_name     # one test
cargo test --lib viewer::app                # unit tests in one module
cargo run -- fixtures/gfm.md                # run the viewer (needs a Kitty-graphics terminal)
python3 reference/keymap-check.py           # every test named in docs/behavior.md ran and passed
```

- Golden files: `UPDATE_GOLDEN=1 cargo test --test math` rewrites `tests/math.golden`. `UPDATE_GOLDEN=1 cargo test` also rewrites `tests/textmate.golden`.
- Plugin fixture: `MDDOG_BLESS=1 cargo test --test headless` rewrites `plugins/claude-code/tests/headless.fixture.ts`.
- `plugins/claude-code/check.sh` needs `claude` and `npx`. To skip it, run the three cargo steps by hand.
- Git hooks (pre-push runs `./check.sh`, commit-msg checks the subject): `git config core.hooksPath .githooks`.
- Docs site: `cd website && pnpm install && pnpm types:check && pnpm build`.
- Linux tests from a Mac: see the `docker run` command in `CONTRIBUTING.md` (needs `--shm-size` and font packages).

### `check.sh`

`./check.sh` is the quality gate. It runs `cargo fmt --check`, Clippy, `cargo test --locked`, then `plugins/claude-code/check.sh` (type check, validation and tests of the plugin). It stops at the first failure.

- The pre-push hook runs it only if the Git hooks are turned on (see above). They are off by default in a clone, so do not assume that a push was checked.
- `.github/workflows/check.yml` runs it on pull requests and on pushes that change more than `website/`. `release.yml` runs it before a release.
- With Rust 1.96, it stops at known Clippy errors in code that this fork did not change (see `fork-mods/README.md`), so the tests and plugin checks never run. In that case, run `cargo test --locked` and `plugins/claude-code/check.sh` separately, and look only at new Clippy errors in the files you changed.
- Before a commit that changes code, run at least `cargo fmt --check` and `cargo test --locked`. Say which checks you did not run.

## Architecture in brief

Pipeline: Markdown text → `render::doc::parse` → `Doc` (block tree) → `render::layout` → `Page` (display list in device pixels) → `Engine::snapshot` → RGBA tiles → the viewer sends them as Kitty images, or headless mode writes PNG/WebP files.

Modes (`src/main.rs`): viewer (`mdd FILE`), file list (`mdd` or `mdd FOLDER`), `--headless` (for the Claude Code plugin), `--render` (one PNG for a file manager preview). `--headless` and `--render` are left out of `--help` on purpose.

Key boundaries. Do not break them:

- `src/render/` knows nothing about terminals. It does not use `viewer`, `term`, `headless`, or `config`. `Engine` (`render/engine.rs`) is its one API.
- `Engine` is not `Send`/`Sync`. Only the thread that created it calls it.
- The engine keeps no whole-page bitmap. It draws each tile from the display list on request. Overlays (search, selection, hover) never need a new layout.
- `render::remote` is the only code that uses the network.
- `src/viewer/app.rs` (`App`) is a pure state machine with no terminal or engine state, so it is tested against `docs/behavior.md` without a terminal. `Viewer` (`view.rs`) carries out the `Action`s that `App` returns. Only `App` changes `App`'s fields.
- `theme.rs` holds the only SGR color formatters. Cell-drawn UI gets colors through `Palette`.
- Platform seams use `cfg`: CoreText and CoreGraphics on macOS, cosmic-text and tiny-skia on Linux. Rendering differs per platform, and CI runs on macOS, Linux x86_64 and Linux arm64.
- Markdown files are untrusted. Local images and links stay inside one root folder. The viewer never passes a local path to the system `open` command. See "Security" in `ARCHITECTURE.md`.
- The headless JSON output is an API used by `plugins/claude-code/` (TypeScript). Any change to it or to the `--headless` options needs a `PROTOCOL` bump in both `src/headless.rs` and `plugins/claude-code/hooks/headless.ts`.

## Code rules

- `rustfmt.toml`: `max_width = 200`.
- Clippy denies warnings, and `unwrap_used` is on. Outside tests, use `expect` with a message that names the invariant.
- Each `unsafe` block needs a `// SAFETY:` comment on the line above. Each `unsafe fn` needs a `# Safety` doc section.
- A new or changed key needs a row in `docs/behavior.md` with a named test, and an entry in `src/viewer/keys.rs` (a test fails if a listed key does nothing).
- A new config key goes in `config.example.toml`.
- Commit subjects and PR titles use Conventional Commits: `type(scope)!: summary`, 72 characters at most. Types: `feat`, `fix`, `refactor`, `perf`, `docs`, `test`, `build`, `ci`, `chore`, `style`.
- Tests that launch `mdd` set `MDDOG_CACHE_DIR` so they do not touch the real cache. Keep that in new tests.
