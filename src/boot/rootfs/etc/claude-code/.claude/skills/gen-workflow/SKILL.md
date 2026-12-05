---
name: gen-workflow
description: How to change Asta itself (programs, services, settings in /system.spec) so the change is built, checked and can roll back. Use for any change to the system, not to files in a home folder.
---

# Changing Asta: build, switch, probation, confirm

Never edit the running system (`/current`, `/store`, `/asta`). Change the source and the spec, then let `gen` make a new generation.

1. **Edit** `/src/...` (one folder per component; a Rust workspace) or `/system.spec`.
2. **Build:** `gen build -m "the request, in the person's words"`. It commits `/src` to git, rebuilds only the components whose source (or path dependencies) changed, and stores them by content hash. A failed build changes nothing.
3. **Switch:** `gen switch`. It prints what the generation wants (new programs, services), points `/current` at it and restarts what changed. The generation is now **on probation**.
4. **Probation:** a watcher runs `gen check` (services running and healthy, network up, every `check` line in the spec). Then a headless Claude Code run is asked to test the change. Test it, then run `gen confirm` if it works or `gen reject N "why"` if it doesn't. Silence or a failed check rolls back automatically.
5. **Add a check for your change.** If you made a program, add `check /current/bin/<it> --self-test` (or similar) to `/system.spec`, so a later change that breaks it is caught.

Useful: `gen log` (history; `*` current, `r` last release), `gen status`, `gen rollback N` (everything back to release N, as a new generation), `gen rollback N --only COMPONENT`, `gen gc`.

A rolled-back attempt is kept on git branch `failed/gen-N`: read it with `git -C /src diff gen-<release> failed/gen-N` and try again.

Rules: never hand-write cryptography; outside Rust crates must have minimal dependencies and be approved by the person (the workspace builds `--offline`); reuse what exists before writing new code.
