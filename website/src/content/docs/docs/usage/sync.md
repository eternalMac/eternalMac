---
title: Sync
description: Add and inspect project folder sync pairs.
---

Add a sync pair:

```bash
eternalMac sync add project \
  --local ~/project \
  --remote '~/project'
```

Bare remote paths are resolved against the paired Mac mini recorded during client setup. You can still pass a full Mutagen endpoint, such as `devuser@mac-mini.example.ts.net:~/project`, when you need to override the paired server.

Quote a remote path beginning with `~` so it refers to the server's home directory. Without quotes, your laptop's shell expands `~` to the laptop's home before the command runs, which may differ from the server's home.

Project sync copies the selected tree as requested. If a specific project needs exclusions, pass one or more Mutagen ignore patterns:

```bash
eternalMac sync add project \
  --local ~/project \
  --remote '~/project' \
  --ignore .env \
  --ignore "secrets/"
```

Repeating `sync add` with the same name, endpoints, and exclusions reuses its existing session. If creation fails after the pair is saved, correct the reported problem and repeat the same command to finish it. Conflicting names or changed settings are rejected before another session is created.

List configured sync pairs:

```bash
eternalMac sync list
```

Inspect Mutagen sync state:

```bash
eternalMac sync status
```

The MVP uses Mutagen two-way resolved sync. Conflict handling is intentionally simple for the first release.
