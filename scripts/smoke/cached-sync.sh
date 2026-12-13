#!/usr/bin/env bash
# Opt-in macOS test. Build with cargo build, then put rclone 1.76.1 on PATH
# or set RCLONE to its absolute path. This creates a real loopback NFS mount.
set -euo pipefail
umask 077

fail() {
  echo "cached sync smoke test: $*" >&2
  exit 1
}

repo="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd -P)"
cli="$repo/target/debug/eternalMac"
[[ -x "$cli" ]] || fail "run cargo build first"
[[ "$(uname -s)" == Darwin && -x /usr/libexec/sftp-server ]] || fail "requires macOS"
rclone="${RCLONE:-$(command -v rclone || true)}"
[[ "$rclone" == /* && -x "$rclone" ]] || fail "set RCLONE to the absolute path of rclone 1.76.1"

temp_root="$(cd /tmp && pwd -P)"
work="$(mktemp -d "$temp_root/em.XXXXXXXX")"
home="$work/home"
remote="$work/remote/Repo X"
# Keep the mount outside the tree that cleanup will recursively remove.
point="$(mktemp -d "$temp_root/em-view.XXXXXXXX")"
data="$home/Library/Application Support/eternalmac/mounts/project/cache/vfs"
needs_stop=0

# Start with an empty environment to keep the user's rclone options, config,
# SSH agent and real Mutagen sessions out of this test.
isolated() {
  /usr/bin/env -i HOME="$home" PATH="$work/bin:/usr/bin:/bin:/usr/sbin:/sbin" \
    TMPDIR="$work/tmp" "$@"
}

sync_cmd() {
  isolated "$cli" sync "$@"
}

cleanup() {
  if [[ -d "$remote" ]]; then chmod 700 "$remote"; fi
  if (( needs_stop )) && ! sync_cmd unmount project; then
    echo "Unmount of $point failed. Preserving test files at $work" >&2
    return 1
  fi
  # rmdir cannot remove a live mount or a non-empty directory. Never recurse
  # over this path, even if the CLI incorrectly reported a successful stop.
  if [[ -e "$point" ]] && ! rmdir "$point"; then
    echo "$point is still in use. Preserving test files at $work" >&2
    return 1
  fi
  rm -rf -- "$work"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

mkdir -p "$home/.config/eternalmac" "$work/bin" "$work/tmp" "$remote/target"
ln -s "$rclone" "$work/bin/rclone"
isolated rclone version | grep -Fx 'rclone v1.76.1' || fail "requires rclone 1.76.1"

cat > "$work/bin/ssh" <<'SH'
#!/bin/sh
case "$*" in
  *"tester@mini.invalid -s sftp") exec /usr/libexec/sftp-server -d "$HOME/../remote" ;;
  *) echo "unexpected SSH arguments: $*" >&2; exit 1 ;;
esac
SH
cat > "$work/bin/mutagen" <<'SH'
#!/bin/sh
[ "$*" = "sync list --template {{ json . }}" ] || { echo "unexpected Mutagen arguments: $*" >&2; exit 1; }
echo '[]'
SH
chmod 700 "$work/bin/ssh" "$work/bin/mutagen"
cat > "$home/.config/eternalmac/config.toml" <<'TOML'
role = "Client"
[client]
paired_server = "mini.invalid"
server_ssh_user = "tester"
pinned = []
[session]
auto_attach = true
TOML

dd if=/dev/zero of="$remote/large" bs=1048576 count=10 2>/dev/null
for name in a b c cold target/binary debug.log; do
  printf 'original %s\n' "$name" > "$remote/$name"
done

wait_for() {
  local deadline=$((SECONDS + 30))
  until "$@"; do
    (( SECONDS < deadline )) || fail "timed out waiting for $*"
    sleep 1
  done
}

has_new_entry() {
  ls -1 "$point" | grep -Fx new >/dev/null
}

cached_count() {
  find "$data" -type f | wc -l
}

add=(add project --cached --local "$point" --remote '~/Repo X'
     --cache-mode full --cache-days 1 --cache-mib 8 --cache-files 2
     --refresh-seconds 2 --exclude-generated)
needs_stop=1
sync_cmd "${add[@]}"
sync_cmd "${add[@]}"
listing="$(sync_cmd list)"
[[ "$(grep -c project <<< "$listing")" -eq 1 ]] || fail "expected one configured project"
sync_cmd status | grep -F project

echo "Checking metadata, filters and lazy reads"
ls -1A "$point" > "$work/list"
find "$point" -name cold | grep -F "$point/cold" >/dev/null || fail "filename search failed"
grep -Fx a "$work/list" >/dev/null || fail "missing remote file"
if grep -Ex 'target|debug\.log' "$work/list"; then
  fail "generated files visible"
fi
[[ ! -f "$point/target/binary" && ! -f "$point/debug.log" ]] || fail "direct lookup bypassed filters"
[[ "$(stat -f '%z %m' "$point/a")" == "$(stat -f '%z %m' "$remote/a")" ]] || fail "metadata mismatch"
[[ ! -d "$data" || "$(cached_count)" -eq 0 ]] || fail "listing downloaded contents"
cmp "$point/a" "$remote/a"
[[ -n "$(find "$data" -type f -name a)" ]] || fail "full mode did not cache the read"
[[ -z "$(find "$data" -type f -name cold)" ]] || fail "untouched file was hydrated"
printf 'remote addition\n' > "$remote/new"
wait_for has_new_entry

echo "Checking live eviction and busy mount protection"
cmp "$point/large" "$remote/large"
large_evicted() {
  [[ -z "$(find "$data" -name large -type f)" ]]
}
wait_for large_evicted
[[ "$(stat -f %z "$remote/large")" -eq 10485760 ]] || fail "eviction affected server file"
(
  cd "$point"
  if sync_cmd unmount project > "$work/busy" 2>&1; then fail "unmounted a busy project"; fi
)
sync_cmd status | grep -F active

echo "Checking recovery after a rejected upload"
chmod 500 "$remote"
printf 'pending edit\n' > "$point/draft"
sleep 4
[[ ! -f "$remote/draft" ]] || fail "test requires an unprivileged user"
if sync_cmd unmount project > "$work/pending" 2>&1; then fail "unmounted with an unsent edit"; fi
# Model a service restart after the kernel has detached this fixture. The
# pending file must survive without the previous process or a usable server.
/sbin/umount "$point"
isolated rclone rc --unix-socket "$home/.config/eternalmac/project.sock" core/quit >/dev/null
socket_gone() { [[ ! -S "$home/.config/eternalmac/project.sock" ]]; }
wait_for socket_gone
chmod 700 "$remote"
sync_cmd mount project --restore
has_draft() {
  [[ -f "$remote/draft" ]] && grep -Fx 'pending edit' "$remote/draft"
}
wait_for has_draft
echo "Checking write-back and retention"
printf 'local edit\n' > "$point/a"
wait_for grep -Fx 'local edit' "$remote/a"
cmp "$point/b" "$remote/b"
cmp "$point/c" "$remote/c"
[[ "$(cached_count)" -gt 2 ]] || fail "expected enough files to exercise eviction"
sync_cmd unmount project
needs_stop=0
sync_cmd status | grep -i stopped
[[ "$(cached_count)" -eq 2 ]] || fail "expected two cached files after clean unmount"
[[ ! -d "$point" || -z "$(ls -A "$point")" ]] || fail "mountpoint still populated"
grep -Fx 'local edit' "$remote/a" >/dev/null || fail "eviction changed remote content"

echo "Checking remount and active reconfiguration"
needs_stop=1
sync_cmd mount project
cmp "$point/a" "$remote/a"
sync_cmd configure project --cache-mode writes
sync_cmd list | grep -i writes
cmp "$point/cold" "$remote/cold"
[[ -z "$(find "$data" -type f -name cold)" ]] || fail "writes mode cached a read"
printf 'writes mode edit\n' > "$point/c"
wait_for grep -Fx 'writes mode edit' "$remote/c"
sync_cmd unmount project
needs_stop=0
sync_cmd remove project --clear-cache
[[ "$(cached_count)" -eq 0 ]] || fail "explicit cache cleanup left files"
listing="$(sync_cmd list)"
[[ "$listing" != *project* ]] || fail "removed project still listed"
grep -Fx 'writes mode edit' "$remote/c" >/dev/null || fail "removal changed remote content"
echo "Cached sync smoke test passed"
