# Contributing to Omnix

Thank you for helping. This file says how to build the project, which checks a change must pass, and how to shape a commit and a pull request.

## Build and run

You need a Rust toolchain at the version in `rust-toolchain.toml`. On Linux the default `mic` feature needs the ALSA headers: `sudo apt-get install libasound2-dev pkg-config`.

```
cargo build -p omnix-app
cargo run -p omnix-app -- doctor
```

`omnix doctor` says what is missing on your machine. It sends each API provider that has a key a one token completion, which that provider bills. `docs/omnix-cli.md` documents every command.

## The checks

CI (`.github/workflows/ci.yml`) runs the commands below; run them before you open a pull request. First the workspace:

```
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

Then the plugin host's tests, built with the example plugin the product leaves out:

```
cargo clippy -p omnix-app --all-targets --features hello --locked -- -D warnings
cargo test -p omnix-app --features hello --locked --test plugins
cargo test -p omnix-app --features hello --locked --test mods
```

On any machine with Docker (Linux, macOS, or Windows from Git Bash), `scripts/gates-linux.sh` runs the workspace and plugin checks and the desktop app's `cargo fmt` check in a Linux container built from `scripts/gates.Dockerfile` (its header says how). It is also the way to run them on Windows when local policy blocks freshly built executables. Set `GATES_NAME` to give a second checkout its own build cache.

The desktop app in `apps/omnix-desktop` is its own workspace, because it needs a system webview to build. It has its own checks. Build the `omnix` binary first and copy it where the Tauri build expects its sidecar, as `docs/omnix-desktop.md` describes (`apps/omnix-desktop/binaries/omnix-<target triple>`). Then run:

```
cargo fmt --manifest-path apps/omnix-desktop/Cargo.toml --check
cargo clippy --manifest-path apps/omnix-desktop/Cargo.toml --all-targets --locked -- -D warnings
cargo test --manifest-path apps/omnix-desktop/Cargo.toml --locked
```

The desktop page tests run on plain Node with no dependencies, from `apps/omnix-desktop`:

```
node dev/plugins_test.mjs
node dev/plugin_slots_test.mjs
node dev/diff_test.mjs
```

CI also audits both lockfiles, the workspace's and the desktop app's:

```
cargo audit
cargo audit --file apps/omnix-desktop/Cargo.lock
```

Not run by CI: the desktop page's browser tests under `apps/omnix-desktop/dev` need Python with `pytest` and `playwright` (then `playwright install chromium`). Run them from `apps/omnix-desktop` with `python -m pytest dev -q` when you change the desktop page.

## Commit messages

Write each commit message in one shape: `type(scope): subject`. The type is one of `feat`, `fix`, `docs`, `test`, `refactor`, `perf`, `style`, `chore` or `ci`. The scope names the part of the project the change touches, for example `serve`, `compact`, `tui`, `desktop` or `hooks`. The subject is lower case, in the imperative, has no trailing period, and says what the change does.

```
fix(compact): never send a compaction request that ends on a reply
feat(serve): ten prompt slots behind GET /slots, PUT and DELETE /slots/{n}
```

## Pull requests

- One concern per pull request. A fix and an unrelated cleanup are two pull requests.
- A change in behaviour comes with a test that fails without it.
- Say in the description what changed and how you tested it. The pull request template has a checklist of the checks above.
- Keep generated files, build output and secrets out of the diff. The declarations a mod load writes under `mods/*/.claude-plugin/types/` are ignored by git; a mod's own `types/index.d.ts` is source its hooks import, and is committed.

## Reporting problems

Use the issue templates for bugs and feature requests. Report a security problem privately, as `SECURITY.md` describes. By taking part you agree to the `CODE_OF_CONDUCT.md`.

## License

Contributions are licensed under the MIT license of the repository.
