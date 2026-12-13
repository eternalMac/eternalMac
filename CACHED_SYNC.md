# On-demand project folders

Use a cached folder when the Mini has room for a project and your laptop only needs part of it. The Mini holds the full tree. Finder, editors and terminal commands open files through an ordinary path on the laptop. Reads fetch content as needed. Saving, renaming or deleting a file in that path changes the server copy.

**Use this on a trusted, single-user Mac.** The mount uses [rclone's NFS server](https://rclone.org/commands/rclone_serve_nfs/) on a random loopback port. Other processes on the same Mac can access this unauthenticated export. The control socket is private. [SFTP through OpenSSH](https://rclone.org/sftp/) carries traffic to the paired Mini using your existing SSH configuration and host key checks.

## Start small

1. Install rclone on the laptop. The tested version is 1.76.1. Make the binary available on PATH and in `/opt/homebrew/bin` or `/usr/local/bin` for automatic restores. The built-in macOS NFS client handles mounting.
2. Pair the laptop with `eternalMac setup client` if needed. Decline the full local copy prompt for a cached-only setup. Existing replicas and DotSync remain independent.
3. Choose an existing remote folder and an empty or new local directory. Use a quoted tilde for the remote user's home, or specify an absolute path on the Mini.

```sh
eternalMac sync add project --cached \
  --local ~/OnDemand/project --remote '~/src/project' \
  --cache-mib 512 --cache-days 3 --exclude-generated
eternalMac sync status
ls -l ~/OnDemand/project
```

The first listing reads names, sizes and modification times. A file can show its full size before a single byte is cached. Use `eternalMac sync status` to check VFS usage and pending uploads. Sparse files, filesystem allocation and metadata can make Finder's size and physical space used differ.

## Choose a policy per folder

| Option | Default | Behavior |
| --- | --- | --- |
| `--cache-mode full` | full | Cache ranges read and buffer edits locally |
| `--cache-mode writes` | | Stream cold reads and buffer edits. Existing warm files can remain until eviction |
| `--cache-mib` | 1024 | Target size per folder in MiB |
| `--min-free-mib` | 2048 | Target free space on the cache volume in MiB |
| `--cache-days` | 7 | Idle days since last use |
| `--cache-files` | 0 | At clean unmount retain the N most recently accessed files. Zero disables the count limit |
| `--refresh-seconds` | 30 | Directory cache lifetime before the next lookup can see remote changes |
| `--exclude-generated` | off | Hide `target`, `.build`, `node_modules`, `*.log` and `*.log.*` |
| `--ignore` | none | Repeat for individual [rclone patterns](https://rclone.org/filtering/). Filters are a visibility preference, never an access boundary |

[Rclone VFS](https://rclone.org/commands/rclone_nfsmount/) checks age, size and free space every 15 seconds with this configuration. Open files, pending uploads and large transfers can exceed these targets. Leave headroom for the largest write. The file count is enforced **only after a clean shutdown of the mount**, including a policy remount. Rclone has no live per-file disk eviction API. The count includes macOS sidecar files. Use a size target for continuous space control.

Close editors and leave the mount directory before a policy change. The CLI drains writes and remounts active folders. Stopped folders stay stopped. Unspecified options stay unchanged. Supplying `--ignore` replaces the list. Use `--clear-ignores` or `--include-generated` to restore visibility.

```sh
eternalMac sync configure project --cache-mode writes --cache-files 200
eternalMac sync list
eternalMac sync unmount project
eternalMac sync mount project
```

## Work with code and search

Use `find ~/OnDemand/project -name '*.rs'` for a name search. It walks remote directory metadata. Opening a definition or resolving imports fetches whichever files the editor reads. Language servers, Spotlight, Quick Look and full-text search can read much of a tree. The mount uses `nobrowse`. Open the path directly in Finder with Go to Folder. There is no guaranteed Spotlight index or offline directory catalog.

Run builds, Git operations, broad searches and log analysis in `eternalMac attach` on the Mini. For example, run `cd ~/src/project && cargo test` there. Local commands still run locally and can fetch the tree or write generated output back. Excluding generated files does not redirect builds. Use short retention or writes mode for a separate log tree. Use ordinary Mutagen replication for offline work, symlink-dependent projects or tools that need native permissions, file events, or strict local filesystem semantics. This view skips SFTP symbolic links.

## Stop, recover or reclaim space

* Wait for uploads to finish before shutting down. Use one writer per file. SFTP timestamps have second precision and there is no two-way conflict resolver. Simultaneous edits or same-size rewrites within a second can be missed or overwritten.
* The client daemon retries missing enabled mounts while Tailscale is up. A manual unmount stays stopped. After network trouble, check `eternalMac sync status` and retry `eternalMac sync mount project` with the same pairing. Repeating the same add also retries. If a failed change saved a policy, `sync list` shows the intended settings.
* A busy mount or a pending write can block unmount. Close users of the folder, restore connectivity and retry. Keep the private data and log under `~/Library/Application Support/eternalmac/mounts/project/`. Never delete an active cache or reuse it for another server. Unknown cache formats and unverified uploads prevent cleanup.
* If rclone died while mounted, verify the exact local path in `mount` and `nfsstat -m`. Once you have confirmed the old process is gone and closed programs using that folder, detach that stale view with ordinary `umount`, then retry the same mount. EternalMac refuses to detach an unverified filesystem.
* `eternalMac sync unmount project --clear-cache` reclaims verified clean file contents and keeps the configuration. `eternalMac sync remove project --clear-cache` also forgets the cached folder. Without the flag, recent files remain available for a later mount. The cache name stays bound to the original endpoint. Choose a different name for a different remote.

## Move an existing replica

Do not mount over a Mutagen working copy or delete replicated files to free space. Those deletions can reach the Mini.

1. Close writers, back up local-only and ignored files, inspect `mutagen sync list` and confirm both paths and the session identifier. Flush that exact session with `mutagen sync flush <identifier>`. Check for conflicts and verify the Mini has every edit you need.
2. When ready to permanently retire that session, use `mutagen sync terminate <identifier>`. Then run `eternalMac sync forget project` before rerunning setup. This removes only the saved ordinary replica entry after checking live sessions. It leaves the old local directory in place.
3. Add the cached folder at a fresh empty path. Review exclusions against rclone's syntax. Verify the files you need through the new view and on the Mini before deciding what to do with your old copy. Switching modes does not free the space occupied by that copy.
