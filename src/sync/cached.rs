//! Cached project mounts are never Mutagen endpoints. Eviction must stay local.
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};

use crate::app::paths::Paths;
use crate::model::config::ClientConfig;
use crate::sync::service::normalize_local_path;
use crate::tooling::ssh::{validate_ssh_host, validate_ssh_user};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum CacheMode {
    Full,
    Writes,
}

impl CacheMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Writes => "writes",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CachePolicy {
    pub mode: CacheMode,
    pub max_days: u32,
    pub max_mib: u32,
    pub min_free_mib: u32,
    pub max_files: Option<u32>,
    pub refresh_seconds: u32,
    pub exclude_generated: bool,
    pub exclude: Vec<String>,
}

impl Default for CachePolicy {
    fn default() -> Self {
        Self {
            mode: CacheMode::Full,
            max_days: 7,
            max_mib: 1024,
            min_free_mib: 2048,
            max_files: None,
            refresh_seconds: 30,
            exclude_generated: false,
            exclude: vec![],
        }
    }
}

impl CachePolicy {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=36500).contains(&self.max_days),
            "cache days must be 1..36500"
        );
        ensure!(self.max_mib > 0, "cache size must be at least 1 MiB");
        ensure!(
            self.max_files != Some(0),
            "cache file count must be positive"
        );
        ensure!(
            (1..=86400).contains(&self.refresh_seconds),
            "refresh interval must be 1..86400 seconds"
        );
        for pattern in &self.exclude {
            ensure!(
                !pattern.trim().is_empty() && !pattern.contains(char::is_control),
                "invalid cache exclusion"
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedRoot {
    pub name: String,
    pub local: String,
    pub remote: String,
    pub enabled: bool,
    #[serde(default)]
    pub policy: CachePolicy,
}

pub fn validate_name(name: &str) -> Result<()> {
    ensure!(
        (1..=32).contains(&name.len())
            && name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c)),
        "use 1-32 letters, digits, '-' or '_' for cached names, starting with a letter or digit"
    );
    Ok(())
}

pub fn destination(client: &ClientConfig, remote: &str) -> Result<String> {
    let host = &client.paired_server;
    let user = client
        .server_ssh_user
        .as_deref()
        .context("run setup client to pair an SSH user")?;
    validate_ssh_host(host).map_err(|e| anyhow!(e))?;
    validate_ssh_user(user).map_err(|e| anyhow!(e))?;
    ensure!(
        user.trim() == user && host.trim() == host,
        "invalid SSH pairing"
    );
    let prefix = format!("{user}@{host}:");
    let path = remote
        .strip_prefix(&prefix)
        .or_else(|| remote.strip_prefix(&format!("{host}:")))
        .unwrap_or(remote);
    let rest = path
        .strip_prefix("~/")
        .or_else(|| path.strip_prefix('/'))
        .context("cached sync needs a ~/folder or absolute directory on the paired server")?;
    ensure!(
        !path.contains(char::is_control)
            && path == path.trim()
            && rest.split('/').all(|p| !matches!(p, "" | "." | "..")),
        "use a specific remote folder without repeated separators, trailing slash, . or .."
    );
    Ok(format!("{prefix}{path}"))
}

impl CachedRoot {
    pub fn validate(&self, client: &ClientConfig) -> Result<()> {
        validate_name(&self.name)?;
        self.policy.validate()?;
        ensure!(
            self.remote == destination(client, &self.remote)?,
            "cached root pairing mismatch"
        );
        ensure!(
            Path::new(&self.local).is_absolute()
                && !self.local.contains(char::is_control)
                && !self.local.split('/').any(|part| matches!(part, "." | "..")),
            "invalid cached mount path"
        );
        Ok(())
    }
}

// Resolve aliases even when the requested leaf has yet to be created.
pub fn resolve(path: &Path) -> Result<PathBuf> {
    let mut ancestor = path;
    loop {
        match ancestor.canonicalize() {
            Ok(base) if path == ancestor => return Ok(base),
            Ok(base) => return Ok(base.join(path.strip_prefix(ancestor)?)),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                ensure!(
                    !ancestor.is_symlink(),
                    "broken symlink in {}",
                    path.display()
                );
                ancestor = ancestor.parent().context("missing path root")?;
            }
            Err(e) => return Err(e).with_context(|| format!("resolving {}", path.display())),
        }
    }
}

fn overlaps(left: &Path, right: &Path) -> bool {
    let a = PathBuf::from(left.to_string_lossy().to_lowercase());
    let b = PathBuf::from(right.to_string_lossy().to_lowercase());
    a.starts_with(&b) || b.starts_with(&a)
}

pub(crate) fn remote_overlap(remote: &str, other: &str) -> bool {
    let Some((login, path)) = remote.split_once(':') else {
        return true;
    };
    let Some((user, host)) = login.split_once('@') else {
        return true;
    };
    let (peer, other_path) = if other.starts_with('/') || other.starts_with("~/") {
        (host, other)
    } else {
        other.split_once(':').unwrap_or((host, other))
    };
    if !peer
        .rsplit('@')
        .next()
        .unwrap_or_default()
        .eq_ignore_ascii_case(host)
    {
        return false;
    }
    let home = PathBuf::from("/Users").join(user);
    let normalize = |value: &str| normalize_local_path(value, &home, &home).map(PathBuf::from);
    match (normalize(path), normalize(other_path)) {
        (Ok(a), Ok(b)) => overlaps(&a, &b),
        _ => true,
    }
}

pub fn check_replica(
    home: &Path,
    roots: &[CachedRoot],
    name: &str,
    local: &str,
    remote: &str,
) -> Result<()> {
    if roots
        .iter()
        .any(|root| remote_overlap(&root.remote, remote))
    {
        bail!("sync '{name}' conflicts with a cached remote endpoint");
    }
    check_local(home, roots, name, local)
}

pub(crate) fn check_local(
    home: &Path,
    roots: &[CachedRoot],
    name: &str,
    local: &str,
) -> Result<()> {
    let paths = Paths::new(home.to_path_buf());
    // Removing the last mount can leave a warm cache behind.
    if roots.is_empty() && !paths.state_dir.join("mounts").is_dir() {
        return Ok(());
    }
    ensure!(
        Path::new(local).is_absolute() || local == "~" || local.starts_with("~/"),
        "resolve the legacy relative local sync path before using cached sync"
    );
    let path = PathBuf::from(normalize_local_path(local, home, home)?);
    let resolved = resolve(&path)?;
    let state = resolve(&paths.state_dir)?;
    let config = resolve(&paths.config_dir)?;
    ensure!(
        !overlaps(&resolved, &state) && !overlaps(&resolved, &config),
        "sync '{name}' conflicts with private storage"
    );
    for root in roots {
        if name.eq_ignore_ascii_case(&root.name)
            || overlaps(&path, Path::new(&root.local))
            || overlaps(&resolved, Path::new(&root.local))
            || overlaps(&resolved, &resolve(Path::new(&root.local))?)
        {
            bail!(
                "sync '{name}' conflicts with cached root '{}' or its private storage",
                root.name
            );
        }
    }
    Ok(())
}

pub fn check_roots(home: &Path, client: &ClientConfig) -> Result<()> {
    for (i, root) in client.cached_roots.iter().enumerate() {
        root.validate(client)?;
        let other = &client.cached_roots[..i];
        check_replica(home, other, &root.name, &root.local, &root.remote)?;
        let paths = Paths::new(home.to_path_buf());
        for private in [paths.config_dir, paths.state_dir, paths.ssh_dir] {
            ensure!(
                !overlaps(Path::new(&root.local), &resolve(&private)?),
                "mount overlaps private storage"
            );
        }
    }
    for replica in &client.sync_pairs {
        check_replica(
            home,
            &client.cached_roots,
            &replica.name,
            &replica.local,
            &replica.remote,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn client() -> ClientConfig {
        toml::from_str("paired_server='mini'\nserver_ssh_user='me'\npinned=[]").unwrap()
    }

    #[test]
    fn cached_destinations_are_bound_to_pairing() {
        for path in ["~/repo", "mini:~/repo", "me@mini:~/repo"] {
            assert_eq!(destination(&client(), path).unwrap(), "me@mini:~/repo");
        }
        assert_eq!(
            destination(&client(), "/Volumes/My Repo").unwrap(),
            "me@mini:/Volumes/My Repo"
        );
        for bad in [
            "~/",
            "/",
            "~//etc",
            "~/a/../b",
            "other:~/src",
            "root@mini:~/src",
            "repo",
            "/a\nb",
        ] {
            assert!(destination(&client(), bad).is_err(), "{bad}");
        }
        for bad in ["", "a/b", "..", "-h", "a b"] {
            assert!(validate_name(bad).is_err());
        }
    }

    #[test]
    fn cached_overlap_includes_nested_roots_private_paths_and_aliases() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(home.join("work")).unwrap();
        std::os::unix::fs::symlink(home.join("work"), home.join("alias")).unwrap();
        let root = CachedRoot {
            name: "project".into(),
            local: home.join("work/project").display().to_string(),
            remote: "me@mini:~/repo".into(),
            enabled: true,
            policy: Default::default(),
        };
        let check =
            |local, remote| check_replica(&home, std::slice::from_ref(&root), "x", local, remote);
        for bad in [
            "~/work",
            "~/alias/project/files",
            "~/Work/PROJECT",
            "~/.config/eternalmac",
            "~/Library",
        ] {
            assert!(check(bad, "mini:~/x").is_err(), "{bad}");
        }
        assert!(check("~/work/project2", "mini:~/repo2").is_ok());
        assert!(check("~/elsewhere", "mini:/Users/me/repo/src").is_err());
    }

    #[test]
    fn cached_limits_validate_before_use() {
        for p in [
            CachePolicy {
                max_mib: 0,
                ..Default::default()
            },
            CachePolicy {
                max_days: u32::MAX,
                ..Default::default()
            },
            CachePolicy {
                max_files: Some(0),
                ..Default::default()
            },
            CachePolicy {
                refresh_seconds: 0,
                ..Default::default()
            },
        ] {
            assert!(p.validate().is_err());
        }
    }
}
