# ADR 0030: Build toolchain, version identity, and CI gate

- Status: Accepted
- Date: 2026-12-30
- Scope: devenv toolchain, bundled skills, `--version`, CI checks

## Context

The crate was originally built with a hand-supplied rustc path. Build-time skill embedding and a visible build identity are needed for operators to know what daemon and clients are running. The repository also needed a reproducible CI check without requiring Claude or a logged-in model.

## Decision

- The build environment is `devenv`, pinned by `rust-toolchain.toml` to Rust 1.91.1 with rustfmt and clippy, with `devenv.lock` pinning Nix inputs and `devenv.nix` providing git, the linker, and esptool (ADR 0020). README documents `devenv shell -- cargo test` and `cargo install --path . --locked --root ~/.local`.
- `build.rs` embeds every `plugin/skills/<name>/SKILL.md` into `bundled_skills.rs` and stamps the 12-character `KEEL_GIT_SHA` from `git rev-parse HEAD` using worktree-safe git paths. Missing git metadata produces an empty SHA rather than failing the build.
- `keel --version`/`-V` is handled before loading user config or touching the daemon; it prints `keel <pkg-version> (<sha>) (wire vN, schema vM)` using compiled constants (`option_env!("KEEL_GIT_SHA")`, `keel_wire::VERSION`, `db::USER_VERSION`).
- CI runs `cargo test --workspace --locked -- --test-threads=1` on Rust 1.91.1. `cargo clippy --workspace --all-targets --locked` runs for visibility but is not a merge gate while pre-existing warnings remain. Formatting is not CI-gated.

## Consequences

- Builds from a checkout are reproducible through the pinned toolchain, and bundled skills cannot drift from `plugin/skills`.
- Any installed binary reports the exact wire/schema contract and Git revision without user config side effects.
- CI catches test regressions in a model-free environment; clippy warnings remain visible but do not block merges until cleaned up.
- The binary still embeds its skill fallbacks at compile time; config-directory skill files override them at runtime (ADR 0005).

## References

- Commits/PRs: `40bda84` (PR #3, devenv shell and pinned toolchain), `09cc035` (PR #59, CI workflow, version command, ADR sync), `2f31464` (PR #69, config-free `--version`, worktree-safe SHA and bundled skill generation).
- Code: `build.rs`, `src/cli.rs` (`print_version`, early `--version` dispatch), `.github/workflows/ci.yml`, `devenv.nix`, `rust-toolchain.toml`, `README.md`.
- Related: ADR 0020 (esptool in devenv), ADR 0019 (wire version reporting).
