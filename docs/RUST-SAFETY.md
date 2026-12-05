# Rust safety rules for Asta

Asta's Rust code parses untrusted input (model replies, HTTP, JSON), writes
files because of it, and runs as PID 1, where a panic is a kernel panic. These
rules come from ANSSI's [Secure Rust Guidelines](https://anssi-fr.github.io/rust-guide/)
and OWASP's [Error Handling](https://cheatsheetseries.owasp.org/cheatsheets/Error_Handling_Cheat_Sheet.html)
and [Denial of Service](https://cheatsheetseries.owasp.org/cheatsheets/Denial_of_Service_Cheat_Sheet.html)
cheat sheets. OWASP has no Rust-specific guide. Most rules are enforced by the
lints in `src/Cargo.toml`, so `cargo clippy --all-targets` must stay clean.

## Errors

- **Handle every `Result`; never ignore one.** (ANSSI, errors)
- **No `unwrap`, `expect` or `panic!` outside tests.** Lints: `unwrap_used`,
  `expect_used`, `panic`, `unwrap_in_result` (deny).
- **Never default on failure where the default means something.** `unwrap_or("")`,
  `unwrap_or(0)` and `unwrap_or_default()` turn "it failed" into a plausible value.
  Clippy can't catch these, so review for them. Examples we fixed:
  - `write_file` with missing `content` wrote an empty file. Now it's an error.
  - A failed directory listing counted as 0 entries, so a reply of "0" passed the
    test. Now the failure is reported.
  - A missing secret or run code became "". Now the program stops with a clear message.
  - A stream event without an index went to block 0. Now it's rejected.

  A default is fine only when it is genuinely the right value (absent streamed text
  is empty) or fails closed (an unknown verdict is "fail").
- **Keep the original error.** No `map_err(|_| ...)`. Lint: `map_err_ignore` (deny).

## Panics from indexing and arithmetic

- **Index with `get()`, not `[]`.** Lint: `indexing_slicing` (deny).
- **No unchecked arithmetic where overflow is possible.** Use `checked_*`,
  `saturating_*` or `wrapping_*`. Lint: `arithmetic_side_effects` (deny). (ANSSI, integers)
- **Release builds keep overflow checks:** `overflow-checks = true`, so a missed
  case fails fast instead of wrapping silently.
- **No lossy `as` casts.** Validate first, then cast with an `allow(..., reason = ...)`
  that says why it's exact. Lints: `cast_possible_truncation`, `cast_sign_loss`,
  `cast_possible_wrap` (deny).

## unsafe

- `#![forbid(unsafe_code)]` everywhere except `asta-sys`, which holds every raw
  system call as a small checked wrapper (mount, setsid, terminal ioctls,
  privilege drop, ...). Nothing else may use `unsafe`.
- **Dropping privileges fails closed:** `setgroups`, `setresgid`, `setresuid`,
  each checked, then read back. If any step fails, the program stops; it never
  goes on as root.
- **Every `unsafe` block has a `// SAFETY:` comment**, and every `unsafe fn` a
  `# Safety` section. Lints: `undocumented_unsafe_blocks`, `missing_safety_doc`,
  `unsafe_op_in_unsafe_fn` (deny).
- **No `mem::forget`.** Lint: `mem_forget` (deny). (ANSSI, memory)

## Untrusted input (OWASP denial of service)

- **Bound every input:** line lengths, header counts, chunk sizes, body and reply sizes,
  JSON nesting depth, and file reads (`read_file` stops at 64 KB, so `/dev/zero` is harmless).
- **Time out every read** (the agent's HTTP client, and keyproxy: 30 s for the request,
  15 min for the whole exchange).
- **Reject malformed protocol data** rather than guess: a bad `Content-Length`,
  both `Content-Length` and chunked encoding, a chunk not followed by CRLF,
  non-finite numbers.

## Dependencies

- No outside crates. `Cargo.lock` is committed. (ANSSI, dev environment)
- Anything added later must have minimal dependencies of its own, be approved
  by the owner, and pass `cargo audit` (RustSec).
