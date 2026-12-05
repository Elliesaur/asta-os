---
name: new-service
description: Make a daemon (background service) for Asta, supervised by svc and declared in /system.spec. Use when asked for something that should keep running.
---

# A new service

1. Write the program as a component (see the new-cli-tool skill): it runs in the foreground, logs to stdout/stderr, and exits non-zero on fatal errors. Talk to other programs over Unix sockets in `/run/asta/`.
2. Declare it in `/system.spec`:

```
component myd myd myd
service myd exec /current/bin/myd --serve
service myd restart on-failure      # always | on-failure | never
service myd health /current/bin/myd --health
```

3. `gen build -m "..." && gen switch`. svc starts it; `gen check` requires it running and its health command passing, or the generation rolls back.
4. Operate it: `svc status`, `svc restart myd`, `svc log myd`. Logs are in `/persist/var/log/myd.log`.

Services currently run as root with no extra isolation; keep them small, and validate everything they read.
