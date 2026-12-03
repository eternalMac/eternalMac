---
title: Sessions
description: List, create, pin, and unpin named tmux sessions.
---

List sessions on the Mac mini:

```bash
eternalMac session list
```

Create a session without attaching:

```bash
eternalMac session new build-watch
```

Pin and unpin sessions:

```bash
eternalMac session pin build-watch
eternalMac session unpin build-watch
```

The daemon recreates missing pinned sessions: locally on a server, or on the paired server when pinned from a client. Pinning preserves the session name across restarts; it does not restart the commands that previously ran inside it. Unpinning stops recreation without closing an existing session. The server's default session is always maintained.

Use descriptive names for long-running work: `agent-night-shift`, `api-refactor`, `release-build`, or `openclaw-watch`.

Session names cannot contain dots, colons, control characters, or leading/trailing whitespace. Attach uses the exact name, so `build` will not select `build-watch`.

