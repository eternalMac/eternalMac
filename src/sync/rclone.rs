//! A separate rclone VFS for each mount. Control traffic stays on a private
//! Unix socket. Only the macOS NFS client uses the loopback listener.
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::app::paths::Paths;
use crate::process::runner::{command_failed, DeadlineRunner, Runner, SystemRunner};
use crate::sync::cached::{resolve, validate_name, CachedRoot};
use crate::sync::retention;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheStats {
    pub files: u64,
    pub bytes_used: u64,
    pub uploads_queued: u64,
    pub uploads_in_progress: u64,
    pub errored_files: u64,
    pub out_of_space: bool,
    path: PathBuf,
}

impl CacheStats {
    pub fn healthy(&self) -> bool {
        !self.out_of_space && self.errored_files == 0
    }

    fn idle(&self) -> bool {
        self.healthy() && self.uploads_in_progress == 0 && self.uploads_queued == 0
    }
}

struct Runtime {
    dir: PathBuf,
    cache: PathBuf,
    socket: PathBuf,
}

fn private_dir(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let meta = dir.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.permissions().mode() & 0o077 == 0,
        "expected a private directory at {}",
        dir.display()
    );
    Ok(())
}

impl Runtime {
    fn new(paths: &Paths, root: &CachedRoot) -> Result<Self> {
        validate_name(&root.name)?;
        let dir = paths.state_dir.join("mounts").join(&root.name);
        let socket = paths.config_dir.join(format!("{}.sock", root.name));
        ensure!(
            socket.as_os_str().len() < 104,
            "socket path too long, choose a shorter name"
        );
        Ok(Self {
            cache: dir.join("cache"),
            dir,
            socket,
        })
    }

    fn prepare(&self, paths: &Paths, root: &CachedRoot) -> Result<()> {
        for path in [
            &paths.config_dir,
            &paths.state_dir,
            &paths.state_dir.join("mounts"),
            &self.dir,
        ] {
            private_dir(path)?;
        }
        let binding = self.dir.join("remote");
        if !binding.try_exists()? {
            ensure!(!self.cache.try_exists()?, "cannot identify existing cache");
            let mut tmp = tempfile::NamedTempFile::new_in(&self.dir)?;
            std::io::Write::write_all(&mut tmp, root.remote.as_bytes())?;
            tmp.as_file().sync_all()?;
            tmp.persist_noclobber(&binding)?;
        }
        self.verify(root)?;
        private_dir(&self.cache)
    }

    fn verify(&self, root: &CachedRoot) -> Result<()> {
        for path in self.dir.ancestors().take(3) {
            ensure!(
                path.symlink_metadata()?.is_dir(),
                "invalid runtime directory {}",
                path.display()
            );
        }
        ensure!(
            self.dir.join("remote").symlink_metadata()?.is_file(),
            "invalid cache binding"
        );
        ensure!(
            fs::read_to_string(self.dir.join("remote"))? == root.remote,
            "cache belongs to a different endpoint, choose a new name"
        );
        Ok(())
    }

    // This lock is inherited by rclone. A missing socket or an interrupted
    // startup is never sufficient evidence that a cache is safe to reopen.
    fn lease(&self) -> Result<Option<File>> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.dir.join("lease"))?;
        // SAFETY: the open file owns this descriptor until the guard drops.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            Ok(Some(file))
        } else {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::WouldBlock {
                Ok(None)
            } else {
                Err(err.into())
            }
        }
    }

    fn rc(&self, runner: &impl Runner, method: &str, params: Value) -> Result<Value> {
        let args = vec![
            "rc".into(),
            "--config=/dev/null".into(),
            "--unix-socket".into(),
            self.socket.display().to_string(),
            method.into(),
            "--json".into(),
            params.to_string(),
        ];
        let raw = checked(runner, "rclone", &args)?;
        serde_json::from_str(&raw).context("invalid rclone response")
    }

    fn stats(&self, runner: &impl Runner) -> Result<CacheStats> {
        let mut response = self.rc(runner, "vfs/stats", json!({}))?;
        let stats: CacheStats = serde_json::from_value(response["diskCache"].take())?;
        ensure!(
            stats.path.starts_with(self.cache.join("vfs")),
            "rclone cache mismatch"
        );
        Ok(stats)
    }

    fn service(&self, runner: &impl Runner, root: &CachedRoot) -> Result<Option<u16>> {
        self.verify(root)?;
        let response = self.rc(runner, "serve/list", json!({}))?;
        let services = response["list"]
            .as_array()
            .context("invalid service list")?;
        if services.is_empty() {
            return Ok(None);
        }
        let [service] = services.as_slice() else {
            bail!("unexpected additional rclone service")
        };
        let params = &service["params"];
        ensure!(
            params["type"] == "nfs" && params["fs"] == backend(root)?,
            "rclone endpoint mismatch"
        );
        let address: std::net::SocketAddr = service["addr"]
            .as_str()
            .context("missing NFS address")?
            .parse()?;
        ensure!(
            address.ip() == std::net::Ipv4Addr::LOCALHOST && address.port() != 0,
            "expected local NFS service"
        );
        Ok(Some(address.port()))
    }
}

fn checked(runner: &impl Runner, program: &str, args: &[String]) -> Result<String> {
    let output = runner.run(program, args)?;
    if !output.success {
        return Err(command_failed(program, args, &output));
    }
    Ok(output.stdout)
}

fn backend(root: &CachedRoot) -> Result<String> {
    let (_, path) = root.remote.split_once(':').context("missing remote path")?;
    // Relative SFTP paths start in the paired user's home. Keep absolute
    // endpoints absolute and never interpolate paths into a shell command.
    Ok(format!(":sftp:{}", path.strip_prefix("~/").unwrap_or(path)))
}

fn mounted(runner: &impl Runner, path: &str) -> Result<bool> {
    let mounts = checked(runner, "/sbin/mount", &[])?;
    let suffix = format!(" on {path} (");
    for line in mounts.lines() {
        if let Some((source, opts)) = line.split_once(&suffix) {
            ensure!(
                source == "127.0.0.1:/" && opts.starts_with("nfs,"),
                "another filesystem is mounted at {path}"
            );
            return Ok(true);
        }
    }
    Ok(false)
}

// nfsstat's JSON object is keyed by server/export and loses duplicate
// 127.0.0.1:/ entries. Its text form preserves each mountpoint and port.
fn verify_mount(runner: &impl Runner, local: &str, port: u16) -> Result<()> {
    let listing = checked(runner, "/usr/bin/nfsstat", &["-m".into()])?;
    let header = format!("{local} from 127.0.0.1:/");
    let matches = listing
        .lines()
        .skip_while(|line| *line != header)
        .skip(1)
        .take_while(|line| line.starts_with(' '))
        .filter_map(|line| line.trim().strip_prefix("NFS parameters: "))
        .any(|options| {
            options
                .split(',')
                .any(|flag| flag == format!("port={port}"))
        });
    ensure!(
        matches,
        "NFS mount at {local} does not match the managed service"
    );
    Ok(())
}

pub fn inspect<R: Runner>(
    paths: &Paths,
    root: &CachedRoot,
    runner: &R,
) -> Result<Option<CacheStats>> {
    let rt = Runtime::new(paths, root)?;
    let active = mounted(runner, &root.local)?;
    if !rt.dir.try_exists()? || rt.lease()?.is_some() {
        ensure!(!active, "unmanaged or stale mount at {}", root.local);
        return Ok(None);
    }
    if !active {
        ensure!(
            root.enabled,
            "unmounted cache still running, retry sync unmount"
        );
        return Ok(None);
    }
    let port = rt.service(runner, root)?.context("missing NFS service")?;
    verify_mount(runner, &root.local, port)?;
    Ok(Some(rt.stats(runner)?))
}

fn sftp_args(root: &CachedRoot) -> Result<Vec<String>> {
    let (target, _) = root
        .remote
        .split_once(':')
        .context("invalid SFTP endpoint")?;
    Ok(vec![
        "--config=/dev/null".into(), "--sftp-shell-type=none".into(),
        "--sftp-disable-hashcheck".into(), "--sftp-skip-links".into(),
        "--sftp-ssh".into(),
        format!("ssh -oBatchMode=yes -oStrictHostKeyChecking=yes -oConnectTimeout=5 -oServerAliveInterval=15 -oServerAliveCountMax=2 {target}"),
    ])
}

fn serve_params(root: &CachedRoot) -> Result<Value> {
    let p = &root.policy;
    Ok(json!({
        "type":"nfs","addr":"127.0.0.1:0","fs":backend(root)?,
        "vfs_cache_mode":p.mode.as_str(),
        "vfs_cache_max_age":format!("{}d",p.max_days),
        "vfs_cache_max_size":format!("{}M",p.max_mib),
        "vfs_cache_min_free_space":format!("{}M",p.min_free_mib),
        "vfs_cache_poll_interval":"15s","vfs_write_back":"1s",
        "vfs_handle_caching":"1s","dir_cache_time":format!("{}s",p.refresh_seconds),
        "poll_interval":"0","umask":"077"
    }))
}

impl Runtime {
    fn spawn(&self, root: &CachedRoot, lease: File) -> Result<()> {
        use crate::process::runner::{candidate_program_paths, external_command};
        match self.socket.symlink_metadata() {
            Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&self.socket)?,
            Ok(_) => bail!("unexpected file at {}", self.socket.display()),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        let mut args = sftp_args(root)?;
        args.extend([
            "--rc-no-auth".into(),
            format!("--rc-addr=unix://{}", self.socket.display()),
            format!("--cache-dir={}", self.cache.display()),
            format!("--log-file={}", self.dir.join("rclone.log").display()),
            "--log-file-max-size=1M".into(),
            "--log-file-max-backups=1".into(),
        ]);
        if root.policy.exclude_generated {
            for pattern in [
                "target/**",
                "node_modules/**",
                ".build/**",
                "*.log",
                "*.log.*",
            ] {
                args.push(format!("--exclude={pattern}"));
            }
        }
        for pattern in &root.policy.exclude {
            args.push(format!("--exclude={pattern}"));
        }

        let fd = lease.as_raw_fd();
        for program in candidate_program_paths("rclone") {
            let mut command = external_command("rclone", &program);
            command
                .arg("rcd")
                .args(&args)
                .current_dir("/")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0);
            // SAFETY: fcntl and umask are async-signal-safe. Keep only the
            // private cache lease across exec. The config lock stays CLOEXEC.
            unsafe {
                command.pre_exec(move || {
                    libc::umask(0o077);
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            drop(lease);
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(status) = child.try_wait()? {
                    bail!(
                        "rclone exited ({status}), check {}/rclone.log",
                        self.dir.display()
                    );
                }
                if self.socket.try_exists()? {
                    ensure!(
                        self.lease()?.is_none(),
                        "rclone did not retain the cache lock"
                    );
                    return Ok(());
                }
                ensure!(
                    Instant::now() < deadline,
                    "rclone control socket did not appear"
                );
                sleep(Duration::from_millis(50));
            }
        }
        bail!("install rclone 1.76.1 on the client to use cached sync")
    }

    fn wait_idle(&self, runner: &impl Runner) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let stats = self.stats(runner)?;
            if stats.idle() && retention::check_clean(&self.cache).is_ok() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                retention::check_clean(&self.cache)?;
                bail!("cache busy or unhealthy ({stats:?}), retry after uploads finish")
            }
            sleep(Duration::from_millis(500));
        }
    }

    fn quit(&self, runner: &impl Runner) -> Result<File> {
        self.rc(runner, "core/quit", json!({}))?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(guard) = self.lease()? {
                return Ok(guard);
            }
            ensure!(
                Instant::now() < deadline,
                "rclone still stopping, retry shortly"
            );
            sleep(Duration::from_millis(100));
        }
    }
}

// Run before persisting new intent. An existing mount or an incompatible
// cache binding would otherwise block even the remove command.
pub fn preflight(paths: &Paths, root: &CachedRoot) -> Result<()> {
    let runner = DeadlineRunner::new(&SystemRunner, Duration::from_secs(5));
    let rt = Runtime::new(paths, root)?;
    ensure!(!mounted(&runner, &root.local)?, "mountpoint already in use");
    check_mountpoint(root)?;
    if rt.dir.try_exists()? {
        rt.verify(root)?;
        ensure!(rt.lease()?.is_some(), "cache already in use");
        retention::check_clean(&rt.cache)?;
    }
    Ok(())
}

fn check_mountpoint(root: &CachedRoot) -> Result<()> {
    let local = Path::new(&root.local);
    ensure!(
        resolve(local)? == local && !local.is_symlink(),
        "mountpoint changed or is a symlink"
    );
    if local.try_exists()? {
        ensure!(
            fs::read_dir(local)?.next().is_none(),
            "mountpoint must be an empty directory"
        );
    }
    Ok(())
}

/// Caller holds the config lock and has checked the root against saved and
/// live syncs. Reuse an interrupted startup without sharing its cache.
pub fn start(paths: &Paths, root: &CachedRoot) -> Result<()> {
    let runner = &DeadlineRunner::new(&SystemRunner, Duration::from_secs(45));
    if inspect(paths, root, runner)?.is_some() {
        return Ok(());
    }
    let rt = Runtime::new(paths, root)?;
    check_mountpoint(root)?;
    let mut stat = vec!["lsjson".into(), "--stat".into(), backend(root)?];
    stat.extend(sftp_args(root)?);
    let raw = checked(runner, "rclone", &stat)
        .context("checking remote folder with rclone (1.76.1 required)")?;
    ensure!(
        serde_json::from_str::<Value>(&raw)?["IsDir"] == true,
        "remote must be a directory"
    );
    rt.prepare(paths, root)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root.local)?;

    let port = if let Some(lease) = rt.lease()? {
        rt.spawn(root, lease)?;
        None
    } else {
        rt.service(runner, root)?
    };
    let port = match port {
        Some(port) => port,
        None => {
            if let Err(error) = rt.rc(runner, "serve/start", serve_params(root)?) {
                // A timed-out request can still succeed. Leave uncertain
                // processes locked for a later mount or unmount to reconcile.
                if matches!(rt.service(runner, root), Ok(None)) {
                    rt.quit(runner)?;
                }
                return Err(error);
            }
            rt.service(runner, root)?
                .context("missing rclone NFS service")?
        }
    };
    let _stats = rt.stats(runner)?;
    ensure!(!mounted(runner, &root.local)?, "mountpoint already in use");
    check_mountpoint(root)?;
    let args = vec!["-o".into(),
        format!("vers=3,port={port},mountport={port},tcp,locallocks,soft,noatime,nobrowse,actimeo=1,retrycnt=0"),
        "127.0.0.1:/".into(), root.local.clone()];
    checked(runner, "/sbin/mount_nfs", &args)?;
    verify_mount(runner, &root.local, port)
}

/// Stop accepting writes before the final drain. Never force a busy mount
/// or modify a cache until its owner has released the exclusive lease.
pub fn stop(paths: &Paths, root: &CachedRoot, clear_cache: bool) -> Result<()> {
    let runner = &DeadlineRunner::new(&SystemRunner, Duration::from_secs(50));
    let rt = Runtime::new(paths, root)?;
    let active = mounted(runner, &root.local)?;
    if !rt.dir.try_exists()? {
        ensure!(!active, "refusing to unmount unmanaged storage");
        return Ok(());
    }
    rt.verify(root)?;
    let _guard = if let Some(guard) = rt.lease()? {
        ensure!(!active, "stale or unmanaged mount, refusing to unmount");
        guard
    } else {
        if let Some(port) = rt.service(runner, root)? {
            if active {
                verify_mount(runner, &root.local, port)?;
                rt.wait_idle(runner)?;
                verify_mount(runner, &root.local, port)?;
                checked(runner, "/sbin/umount", std::slice::from_ref(&root.local))?;
                ensure!(!mounted(runner, &root.local)?, "mount is still busy");
            }
            rt.wait_idle(runner)?;
        } else {
            ensure!(!active, "refusing to unmount unrelated storage");
        }
        rt.quit(runner)?
    };
    if clear_cache {
        retention::purge(&rt.cache)?;
    } else if let Some(limit) = root.policy.max_files {
        retention::trim(&rt.cache, limit)?;
    } else {
        retention::check_clean(&rt.cache)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::cached::{CacheMode, CachePolicy};

    fn root() -> CachedRoot {
        CachedRoot {
            name: "src".into(),
            local: "/Volumes/Source X".into(),
            remote: "me@mini:~/Repo X".into(),
            enabled: true,
            policy: CachePolicy::default(),
        }
    }

    #[test]
    fn options_preserve_absolute_paths_and_map_cache_units() {
        let mut root = root();
        let params = serve_params(&root).unwrap();
        assert_eq!(params["fs"], ":sftp:Repo X");
        assert_eq!(params["addr"], "127.0.0.1:0");
        assert_eq!(params["vfs_cache_mode"], "full");
        assert_eq!(params["vfs_cache_max_size"], "1024M");
        assert_eq!(params["vfs_cache_max_age"], "7d");
        assert_eq!(params["vfs_cache_min_free_space"], "2048M");
        assert_eq!(params["dir_cache_time"], "30s");
        root.remote = "me@mini:/some dir/$(test)".into();
        root.policy.mode = CacheMode::Writes;
        let params = serve_params(&root).unwrap();
        assert_eq!(params["fs"], ":sftp:/some dir/$(test)");
        assert_eq!(params["vfs_cache_mode"], "writes");
        let args = sftp_args(&root).unwrap().join(" ");
        assert!(args.contains("StrictHostKeyChecking=yes"));
        assert!(args.contains("me@mini"));
        assert!(!args.contains("$(test)"));
    }

    #[test]
    fn lease_and_binding_prevent_reusing_another_endpoint() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::new(home.path().to_owned());
        let mut root = root();
        let runtime = Runtime::new(&paths, &root).unwrap();
        runtime.prepare(&paths, &root).unwrap();
        let guard = runtime.lease().unwrap().unwrap();
        assert!(runtime.lease().unwrap().is_none());
        drop(guard);
        assert!(runtime.lease().unwrap().is_some());
        root.remote = "me@other:~/repo".into();
        assert!(runtime.prepare(&paths, &root).is_err());
    }

    #[test]
    fn pending_uploads_and_cache_errors_block_shutdown() {
        let mut stats = CacheStats {
            files: 1,
            bytes_used: 50,
            uploads_queued: 1,
            uploads_in_progress: 0,
            errored_files: 0,
            out_of_space: false,
            path: PathBuf::new(),
        };
        assert!(stats.healthy());
        assert!(!stats.idle());
        stats.uploads_queued = 0;
        stats.uploads_in_progress = 1;
        assert!(!stats.idle());
        stats.uploads_in_progress = 0;
        stats.out_of_space = true;
        assert!(!stats.healthy());
        stats.out_of_space = false;
        stats.errored_files = 1;
        assert!(!stats.idle());
    }
}
