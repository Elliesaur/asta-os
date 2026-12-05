---
name: new-cli-tool
description: Make a new command-line program for Asta as a component (static Rust binary built by gen). Use when asked for a new command or tool.
---

# A new command-line tool

1. `cargo new --vcs none /src/tools/<name>` (or `/src/<name>`), and add `"tools/<name>"` to `members` in `/src/Cargo.toml`.
2. In its `Cargo.toml`, add `[lints] workspace = true` so the safety lints apply (no unwrap, checked arithmetic, no lossy casts). See `/src/../docs` for the rules if present, or `/src/asta-cli` for the style.
3. Start `main.rs` with `#![forbid(unsafe_code)]`. System calls std lacks are in `asta-sys` (`asta-sys = { path = "../../asta-sys" }`): network interfaces, terminals, DRM, fd passing, poll, kill. Add a wrapper there rather than `unsafe` in the tool.
4. Parse arguments by hand (no clap: the workspace has no outside crates). Print usage on bad input; exit non-zero on errors.
5. Add to `/system.spec`: `component <name> <package> <binary>`, and a `check` line if the tool can test itself.
6. `gen build -m "..." && gen switch`. The tool is then at `/current/bin/<binary>` (on PATH).

Copy patterns from `/src/asta-cli` (a full IOS-style CLI) and `/src/probe` (the smallest component).
