use std::path::Path;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use clap::Args;

use crate::app::context::AppContext;
use crate::model::config::{ClientConfig, Role};
use crate::process::runner::DeadlineRunner;
use crate::sync::cached::{self, CacheMode, CachePolicy, CachedRoot};
use crate::sync::rclone;
use crate::sync::service::normalize_local_path;
use crate::tooling::mutagen::parse_list_output;

#[derive(Debug, Default, PartialEq, Args)]
pub struct Options {
    /// Cache reads and writes (full) or buffer only modified files (writes)
    #[arg(long)]
    cache_mode: Option<CacheMode>,
    /// Evict after this many idle days (default 7)
    #[arg(long)]
    cache_days: Option<u32>,
    /// Per-folder size target in MiB (default 1024)
    #[arg(long)]
    cache_mib: Option<u32>,
    /// Free space target in MiB (default 2048)
    #[arg(long)]
    min_free_mib: Option<u32>,
    /// Retain this many recent files at clean unmount (0 disables)
    #[arg(long)]
    cache_files: Option<u32>,
    /// Refresh directory listings after this many seconds (default 30)
    #[arg(long)]
    refresh_seconds: Option<u32>,
    /// Hide target, node_modules, .build and log files
    #[arg(long, conflicts_with = "include_generated")]
    exclude_generated: bool,
    /// Restore visibility of generated files
    #[arg(long)]
    include_generated: bool,
}

impl Options {
    fn apply(self, p: &mut CachePolicy) -> Result<()> {
        if let Some(mode) = self.cache_mode {
            p.mode = mode;
        }
        if let Some(days) = self.cache_days {
            p.max_days = days;
        }
        if let Some(mib) = self.cache_mib {
            p.max_mib = mib;
        }
        if let Some(free) = self.min_free_mib {
            p.min_free_mib = free;
        }
        if let Some(count) = self.cache_files {
            p.max_files = (count != 0).then_some(count);
        }
        if let Some(interval) = self.refresh_seconds {
            p.refresh_seconds = interval;
        }
        if self.exclude_generated || self.include_generated {
            p.exclude_generated = self.exclude_generated;
        }
        p.validate()
    }
}

pub enum Change {
    Add {
        local: String,
        remote: String,
        options: Options,
        ignore: Vec<String>,
    },
    Configure {
        options: Options,
        ignore: Option<Vec<String>>,
    },
    Mount {
        restore: bool,
    },
    Unmount,
    Remove,
}

fn check_live(context: &AppContext, root: &CachedRoot) -> Result<()> {
    let runner = DeadlineRunner::new(&context.runner, Duration::from_secs(15));
    let listing = super::sync::status_with(&runner)?;
    for session in parse_list_output(&listing) {
        let a = session
            .alpha_url
            .context("cannot verify live Mutagen alpha endpoint")?;
        let b = session
            .beta_url
            .context("cannot verify live Mutagen beta endpoint")?;
        for (local, remote) in [(&a, &b), (&b, &a)] {
            if Path::new(local).is_absolute() || local.starts_with("~/") {
                cached::check_replica(
                    &context.paths.home_dir,
                    std::slice::from_ref(root),
                    &session.name,
                    local,
                    remote,
                )?;
            }
        }
    }
    Ok(())
}

fn find(client: &ClientConfig, name: &str) -> Result<usize> {
    let mut matches = client
        .cached_roots
        .iter()
        .enumerate()
        .filter(|(_, r)| r.name == name);
    let (index, _) = matches
        .next()
        .context("no such cached root (this command only manages cached folders)")?;
    ensure!(matches.next().is_none(), "ambiguous cached root name");
    Ok(index)
}

pub fn change(name: &str, change: Change) -> Result<()> {
    cached::validate_name(name)?;
    let context = AppContext::from_env()?;
    let store = &context.store;
    let _lock = store.lock_config()?;
    let mut config = store.load_config().context("run setup client first")?;
    ensure!(
        matches!(config.role, Role::Client),
        "cached sync requires client setup"
    );
    let client = config.client.as_mut().context("run setup client first")?;
    let paths = &context.paths;
    let mut previous = None;
    let index = match change {
        Change::Add {
            local,
            remote,
            options,
            ignore,
        } => {
            let normalized =
                normalize_local_path(&local, &paths.home_dir, &std::env::current_dir()?)?;
            let path = Path::new(&normalized);
            ensure!(!path.is_symlink(), "the mountpoint cannot be a symlink");
            let mut root = CachedRoot {
                name: name.to_owned(),
                local: cached::resolve(path)?
                    .to_str()
                    .context("mount path must be Unicode")?
                    .to_owned(),
                remote: cached::destination(client, &remote)?,
                policy: CachePolicy {
                    exclude: ignore,
                    ..Default::default()
                },
                enabled: true,
            };
            options.apply(&mut root.policy)?;
            if let Some(index) = client.cached_roots.iter().position(|r| r.name == name) {
                let existing = &mut client.cached_roots[index];
                existing.enabled = true;
                ensure!(
                    existing == &root,
                    "cached folder already configured with different endpoints or policy, use sync configure to change policy"
                );
                index
            } else {
                root.validate(client)?;
                cached::check_replica(
                    &paths.home_dir,
                    &client.cached_roots,
                    name,
                    &root.local,
                    &root.remote,
                )?;
                rclone::preflight(paths, &root)?;
                client.cached_roots.push(root);
                client.cached_roots.len() - 1
            }
        }
        change => {
            let index = find(client, name)?;
            client.cached_roots[index].validate(client)?;
            let root = &mut client.cached_roots[index];
            match change {
                Change::Mount { restore } => {
                    if restore && !root.enabled {
                        return Ok(());
                    }
                    root.enabled = true;
                }
                Change::Unmount | Change::Remove => {
                    rclone::stop(paths, root)?;
                    if matches!(change, Change::Remove) {
                        client.cached_roots.remove(index);
                    } else {
                        root.enabled = false;
                    }
                    return store.save_config(&config);
                }
                Change::Configure { options, ignore } => {
                    ensure!(
                        options != Options::default() || ignore.is_some(),
                        "specify a cache option to change"
                    );
                    previous = Some(root.clone());
                    if let Some(patterns) = ignore {
                        root.policy.exclude = patterns;
                    }
                    options.apply(&mut root.policy)?;
                }
                Change::Add { .. } => unreachable!(),
            }
            index
        }
    };
    cached::check_roots(&paths.home_dir, client)?;
    let root = client.cached_roots[index].clone();
    if root.enabled {
        check_live(&context, &root)?;
    }
    if let Some(old) = previous.filter(|old| old.policy != root.policy) {
        // Apply a lower file target at this clean shutdown too.
        rclone::stop(
            paths,
            &CachedRoot {
                policy: CachePolicy {
                    max_files: root.policy.max_files,
                    ..old.policy
                },
                ..old
            },
        )?;
    }
    store.save_config(&config)?;
    if root.enabled {
        rclone::start(paths, &root).with_context(|| {
            format!("cached intent saved, retry with eternalMac sync mount {name} or stop with eternalMac sync unmount {name}")
        })?;
        println!("Mounted {name} at {}", root.local);
    }
    Ok(())
}

pub fn describe(root: &CachedRoot) -> String {
    let p = &root.policy;
    let retention = p
        .max_files
        .map(|n| format!(", {n} files at unmount"))
        .unwrap_or_default();
    format!("{} {} {} [cached {}, {} MiB, {} days{}, {} MiB free, refresh {}s, generated {}, excludes {:?}, {}]",
        root.name,root.local,root.remote,p.mode.as_str(),p.max_mib,p.max_days,retention,p.min_free_mib,p.refresh_seconds,
        if p.exclude_generated {"hidden"} else {"visible"},p.exclude,
        if root.enabled {"enabled"} else {"stopped"})
}

pub fn status(context: &AppContext, client: &ClientConfig) -> Result<()> {
    let mut failed = false;
    for root in &client.cached_roots {
        let runner = DeadlineRunner::new(&context.runner, Duration::from_secs(10));
        let info = match root
            .validate(client)
            .and_then(|_| rclone::inspect(&context.paths, root, &runner))
        {
            Ok(None) if !root.enabled => "stopped".to_owned(),
            Ok(None) => {
                failed = true;
                "missing".into()
            }
            Ok(Some(stats)) => {
                let state = if stats.healthy() && root.enabled {
                    "active"
                } else {
                    failed = true;
                    "degraded"
                };
                let count = if root
                    .policy
                    .max_files
                    .is_some_and(|n| stats.files > u64::from(n))
                {
                    " (trims at unmount)"
                } else {
                    ""
                };
                format!("{state}, {} bytes in {} files{count}, {} queued, {} uploading, {} errors, out of space {}",
                    stats.bytes_used,stats.files,stats.uploads_queued,stats.uploads_in_progress,stats.errored_files,stats.out_of_space)
            }
            Err(e) => {
                failed = true;
                format!("degraded ({e:#})")
            }
        };
        println!("{} {info}", describe(root));
    }
    if failed {
        bail!("check cached folders with sync list and retry sync mount or sync unmount")
    }
    Ok(())
}
