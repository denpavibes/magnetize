# .clinerules

## Scope & Workflow
- Implement ONLY the currently assigned phase from `docs/PLAN.md`. Do not scaffold or modify future phases.
- Run `just check` before committing or reporting a phase complete. Do not weaken clippy lints, lower the 85% coverage gate, or add `#[allow(...)]` without a brief inline justification.
- Keep modules focused: `clippy.toml` gates production `src/` functions at cognitive complexity 15 and 80 lines, enforced by `just check` (never silence a gate with `#[allow(...)]`); treat ~350–400 production LOC per file as a soft modularity guideline. Program against the traits in `src/traits.rs` so business logic is testable without live network access.

## Rust & Dependency Constraints
- Pure Rust only for HTTP downloads (`reqwest` 0.12 with `rustls-tls`), `.torrent` v1 creation, and Transmission JSON-RPC. Never shell out to `wget`, `transmission-create`, or `transmission-remote`.
- Zero OpenSSL C bindings (`cargo tree` must not contain `openssl-sys` or `native-tls`; `openssl-probe` is a pure-Rust certificate path locator and is expected).
- Do not remove pre-pinned dependencies from `Cargo.toml` even if Cargo emits `cargo::unused_dependencies` warnings; they are reserved for upcoming phases.
- No `.unwrap()` or `.expect()` in non-test production code; propagate typed errors via `crate::error::MagnetizeError`.
- Never log secrets (`bot_token`, Transmission `password`); redact sensitive fields in custom `Debug` implementations.
- Use `wiremock` for HTTP and Transmission RPC tests, and `tempfile` for all filesystem tests. Never read or write `/etc/magnetize` or `/var/magnetize` in tests.
- All persistent file writes (`state.json`, `.torrent` files) must be atomic (write `.tmp` sibling, flush/sync, then rename).

## Git Commits
- Commit all changes at the end of each completed phase after `just check` passes.
- Subject line: at most 50 characters, imperative mood, ending with a period, no `[ai]` prefix.
- Extended body between the subject and trailers is encouraged to summarize key decisions and test coverage.
- Final paragraph separated by a blank line must contain Git trailers:
  - `AI-Model: <model-id>`
  - `Co-Authored-By: <agent> <email>` (e.g., `Co-Authored-By: Cline <cline@denpa.pro>` or `Co-Authored-By: Antigravity <antigravity@denpa.pro>`)
- Commit signing may be safely skipped: the global `~/.gitconfig` references a Windows SSH signing key (`C:/Users/denpa/.ssh/id_ed25519.pub`) that is absent in the DevContainer. Use `git commit --no-gpg-sign` (or a repo-local `commit.gpgsign=false` override); do not edit the global config or sign manually.

Example commit message:
```text
Implement TOML config and atomic state store.

Add magnetize.toml parsing with validation for Telegram whitelist,
paths, and Transmission RPC settings. Persist job state via atomic
write-and-rename with corrupt-file recovery.

AI-Model: Qwen4-35B-A3B
Co-Authored-By: Cline <cline@denpa.pro>
```

## Execution Style
- Work incrementally: design and write ONE file or submodule per turn, then run `cargo check` before moving to the next.
- Keep reasoning concise. Never draft full function bodies or complete test suites inside your thoughts before calling `write_to_file`.
- Rely on compiler and `nextest` feedback rather than trying to mentally simulate the entire phase upfront.
