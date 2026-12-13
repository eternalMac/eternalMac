use std::path::Path;

use anyhow::{anyhow, ensure, Context, Result};

use crate::app::context::AppContext;
use crate::config::store::Store;
use crate::model::config::{ClientConfig, Role, SyncPairConfig};
use crate::process::runner::{command_failed, Output, Runner};
use crate::sync::cached::{destination, CachedRoot};
use crate::sync::service::{build_pair, normalize_local_path};
use crate::tooling::mutagen::{
    build_create_args_with_ignores, list_args, parse_list_output, verify_live_configuration,
    SYNC_MODE_TWO_WAY_RESOLVED,
};
use crate::tooling::ssh::build_sync_destination;

fn run_checked<R: Runner>(runner: &R, program: &str, args: &[String]) -> Result<Output> {
    let output = runner.run(program, args)?;
    if output.success {
        return Ok(output);
    }

    Err(command_failed(program, args, &output))
}

fn has_remote_host(endpoint: &str) -> bool {
    if endpoint.contains("://") {
        return true;
    }

    if endpoint.starts_with('/') || endpoint.starts_with("~/") || endpoint.starts_with("./") {
        return false;
    }

    let Some(colon_index) = endpoint.find(':') else {
        return false;
    };

    endpoint
        .find('/')
        .is_none_or(|slash_index| colon_index < slash_index)
}

fn resolve_remote_endpoint(client: &ClientConfig, remote: &str) -> String {
    if has_remote_host(remote) {
        return remote.into();
    }

    if let Some(server_ssh_user) = client
        .server_ssh_user
        .as_deref()
        .filter(|server_ssh_user| !server_ssh_user.trim().is_empty())
    {
        return build_sync_destination(server_ssh_user, &client.paired_server, remote);
    }

    format!("{}:{remote}", client.paired_server)
}

pub fn add_with<R: Runner>(
    store: &Store,
    runner: &R,
    name: &str,
    local: &str,
    remote: &str,
) -> Result<SyncPairConfig> {
    add_with_ignores(store, runner, name, local, remote, &[])
}

pub fn add_with_ignores<R: Runner>(
    store: &Store,
    runner: &R,
    name: &str,
    local: &str,
    remote: &str,
    ignore_paths: &[String],
) -> Result<SyncPairConfig> {
    let _config_lock = store.lock_config().context("locking config for sync add")?;
    let mut config = store
        .load_config()
        .context("loading client config for sync add")?;
    let client = config.client.as_mut().context(
        "sync add requires client config; run `eternalMac setup client` on this machine first",
    )?;
    let cwd = std::env::current_dir().context("resolving local sync directory")?;
    let local = normalize_local_path(local, store.home_dir(), &cwd)?;
    let remote = resolve_remote_endpoint(client, remote);
    crate::sync::cached::check_replica(
        store.home_dir(),
        &client.cached_roots,
        name,
        &local,
        &remote,
    )?;
    let pair = build_pair(name, &local, &remote, None);

    let mut sync_pair = SyncPairConfig {
        name: pair.name,
        local: pair.local,
        remote: pair.remote,
        mode: pair.mode,
        ignore_paths: ignore_paths.to_vec(),
        kind: None,
        label: None,
    };
    let existing_index = client
        .sync_pairs
        .iter()
        .position(|existing| existing.name == sync_pair.name);
    for existing in &client.sync_pairs {
        if existing.name != name
            && normalize_local_path(&existing.local, store.home_dir(), &cwd)? == sync_pair.local
            && existing.remote == sync_pair.remote
        {
            return Err(anyhow!(
                "sync `{}` already uses these endpoints; reuse that name instead",
                existing.name
            ));
        }
    }
    if client
        .sync_pairs
        .iter()
        .filter(|pair| pair.name == name)
        .count()
        > 1
    {
        return Err(anyhow!(
            "multiple configured sync pairs use the name `{name}`; resolve the duplicates first"
        ));
    }
    if let Some(existing) = existing_index.and_then(|index| client.sync_pairs.get(index)) {
        if normalize_local_path(&existing.local, store.home_dir(), &cwd)? != sync_pair.local
            || existing.remote != sync_pair.remote
        {
            return Err(anyhow!(
                "sync add found existing pair `{}` with different endpoints; use a different name or remove the existing pair first",
                sync_pair.name
            ));
        }
        if existing.ignore_paths != sync_pair.ignore_paths || existing.mode != sync_pair.mode {
            return Err(anyhow!("sync `{name}` already has different exclusions or mode; sync add cannot change a running session's configuration"));
        }
        sync_pair = existing.clone();
        sync_pair.local = local;
    }

    let listing = run_checked(runner, "mutagen", &list_args())?;
    let live = parse_list_output(&listing.stdout);
    if let Some(existing) = live.iter().find(|session| {
        session.name != name
            && session.alpha_url.as_deref() == Some(sync_pair.local.as_str())
            && session.beta_url.as_deref() == Some(sync_pair.remote.as_str())
    }) {
        return Err(anyhow!(
            "another Mutagen session ({}) already uses these endpoints",
            existing.identifier.as_deref().unwrap_or(&existing.name)
        ));
    }
    let mut matching = live.iter().filter(|session| session.name == name);
    if let Some(existing) = matching.next() {
        if matching.next().is_some() {
            return Err(anyhow!("multiple Mutagen sessions use the name `{name}`; remove the duplicates before adding this sync"));
        }
        if existing.alpha_url.as_deref() != Some(sync_pair.local.as_str())
            || existing.beta_url.as_deref() != Some(sync_pair.remote.as_str())
        {
            return Err(anyhow!("Mutagen session `{name}` already uses different endpoints; choose a different name"));
        }
        if existing_index.is_none() {
            return Err(anyhow!("Mutagen session `{name}` already exists outside this configuration; choose a different name to avoid changing an unmanaged sync"));
        }
        verify_live_configuration(
            runner,
            existing
                .identifier
                .as_deref()
                .context("existing Mutagen session has no identifier")?,
            &sync_pair.mode,
            &sync_pair.ignore_paths,
        )?;
        if let Some(index) = existing_index {
            client.sync_pairs[index] = sync_pair.clone();
            store
                .save_config(&config)
                .context("saving normalized sync path")?;
        }
        return Ok(sync_pair);
    }

    if let Some(index) = existing_index {
        client.sync_pairs[index] = sync_pair.clone();
    } else {
        client.sync_pairs.push(sync_pair.clone());
    }

    store
        .save_config(&config)
        .context("saving client config after sync add")?;

    // Save intent first so an interrupted or failed creation can be retried.
    run_checked(
        runner,
        "mutagen",
        &build_create_args_with_ignores(
            &sync_pair.name,
            &sync_pair.local,
            &sync_pair.remote,
            &sync_pair.ignore_paths,
        ),
    )?;

    Ok(sync_pair)
}

pub fn list_with(store: &Store) -> Result<Vec<SyncPairConfig>> {
    let config = store
        .load_config()
        .context("loading client config for sync list")?;
    let client = config.client.as_ref().context(
        "sync list requires client config; run `eternalMac setup client` on this machine first",
    )?;
    Ok(client.sync_pairs.clone())
}

pub fn status_with<R: Runner>(runner: &R) -> Result<String> {
    let output = run_checked(runner, "mutagen", &list_args())?;
    Ok(output.stdout)
}

pub fn add(name: &str, local: &str, remote: &str, ignore_paths: &[String]) -> Result<()> {
    let context = AppContext::from_env()?;
    add_with_ignores(
        &context.store,
        &context.runner,
        name,
        local,
        remote,
        ignore_paths,
    )?;
    Ok(())
}

/// Drop the intent that would otherwise recreate a retired replica on setup.
/// The saved pair has no immutable Mutagen ID, so never terminate a session.
pub fn forget(name: &str) -> Result<()> {
    let context = AppContext::from_env()?;
    let store = &context.store;
    let _lock = store.lock_config()?;
    let mut config = store
        .load_config()
        .context("loading config for sync forget")?;
    ensure!(
        matches!(config.role, Role::Client),
        "sync forget requires client setup"
    );
    let client = config
        .client
        .as_mut()
        .context("sync forget requires client setup")?;
    let mut matches = client
        .sync_pairs
        .iter()
        .enumerate()
        .filter(|(_, pair)| pair.name.eq_ignore_ascii_case(name));
    let (index, pair) = matches
        .next()
        .context("no ordinary replica with that name")?;
    ensure!(
        matches.next().is_none()
            && !client
                .cached_roots
                .iter()
                .any(|r| r.name.eq_ignore_ascii_case(name)),
        "ambiguous replica name"
    );
    ensure!(
        pair.name == name
            && !name.trim().is_empty()
            && !name.contains(char::is_control)
            && pair.kind.is_none()
            && pair.mode == SYNC_MODE_TWO_WAY_RESOLVED,
        "use the exact name of an ordinary Mutagen replica"
    );
    ensure!(
        (Path::new(&pair.local).is_absolute() || pair.local.starts_with("~/"))
            && !pair.local.contains(char::is_control)
            && !pair.local.split('/').any(|part| part == ".."),
        "cannot verify the saved local replica path"
    );
    let remote = destination(client, &pair.remote)?;
    ensure!(
        pair.remote == remote
            || pair
                .remote
                .starts_with(&format!("{}:", client.paired_server)),
        "cannot verify the saved replica host"
    );

    // Use the same overlap rules as cached add, including unnamed and paused
    // sessions. Never infer the original working directory from this command.
    let home = store.home_dir();
    let candidate = CachedRoot {
        name: pair.name.clone(),
        local: normalize_local_path(&pair.local, home, home)?,
        remote,
        enabled: false,
        policy: Default::default(),
    };
    super::cached::check_live(&context, &candidate)
        .context("cannot forget the replica until its Mutagen session is confirmed absent")?;
    client.sync_pairs.remove(index);
    store.save_config(&config)?;
    println!("Forgot replica {name}. Both folders are unchanged.");
    Ok(())
}

pub fn list() -> Result<()> {
    let context = AppContext::from_env()?;
    let config = context.store.load_config()?;
    let client = config.client.context("sync list requires client setup")?;
    for pair in client.sync_pairs {
        println!("{} {} {}", pair.name, pair.local, pair.remote);
    }
    for root in client.cached_roots {
        println!("{}", super::cached::describe(&root));
    }
    Ok(())
}

pub fn status() -> Result<()> {
    let context = AppContext::from_env()?;
    let client = context.store.load_optional_config()?.and_then(|c| c.client);
    let cached = client
        .as_ref()
        .filter(|client| !client.cached_roots.is_empty());
    let result = cached.map_or(Ok(()), |client| super::cached::status(&context, client));
    if cached.is_none_or(|client| !client.sync_pairs.is_empty()) {
        print!("{}", status_with(&context.runner)?);
    }
    result
}
