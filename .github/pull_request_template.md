## What changed

<!-- One concern per pull request. Say what changed and why. -->

## How it was tested

<!-- The tests you added or ran. A behaviour change comes with a test. -->

## Checklist

The checks CI runs (`.github/workflows/ci.yml`); `CONTRIBUTING.md` says how to run each.

- [ ] `cargo fmt --all --check`
- [ ] `cargo clippy --workspace --all-targets --locked -- -D warnings`
- [ ] `cargo test --workspace --locked`
- [ ] `cargo clippy -p omnix-app --all-targets --features hello --locked -- -D warnings`
- [ ] `cargo test -p omnix-app --features hello --locked --test plugins`
- [ ] `cargo test -p omnix-app --features hello --locked --test mods`
- [ ] From `apps/omnix-desktop`: `node dev/plugins_test.mjs`, `node dev/plugin_slots_test.mjs` and `node dev/diff_test.mjs`
- [ ] `cargo fmt --manifest-path apps/omnix-desktop/Cargo.toml --check`
- [ ] `cargo clippy --manifest-path apps/omnix-desktop/Cargo.toml --all-targets --locked -- -D warnings`
- [ ] `cargo test --manifest-path apps/omnix-desktop/Cargo.toml --locked`
- [ ] `cargo audit` and `cargo audit --file apps/omnix-desktop/Cargo.lock`
