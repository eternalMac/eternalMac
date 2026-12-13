use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};

use crate::app::paths::Paths;
use crate::config::store::Store;
use crate::model::config::Role;
use crate::model::config::SyncPairConfig;
use crate::model::state::{State, SyncPairState};
use crate::process::runner::{command_failed, DeadlineRunner, Output, Runner};
use crate::sync::rclone;
use crate::sync::service::normalize_local_path;
use crate::tooling::et::{
    build_ensure_sessions_args_with_options, build_remote_command_args_with_options,
    require_remote_success, REACHABILITY_PROBE_COMMAND, REACHABILITY_STATUS_MARKER,
    SESSION_RECONCILE_STATUS_MARKER,
};
use crate::tooling::mutagen::{list_args, parse_list_output, ListedSession};
use crate::tooling::tailscale::{parse_status_json, status_args};

#[derive(Debug, Clone)]
pub struct ClientInput {
    pub pinned_sessions: Vec<String>,
    pub tailscale_ready: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientState {
    pub auto_attach: Vec<String>,
    pub healthy: bool,
}

pub fn reconcile_client(input: ClientInput) -> ClientState {
    if !input.tailscale_ready {
        return ClientState {
            auto_attach: vec![],
            healthy: false,
        };
    }
    ClientState {
        auto_attach: input.pinned_sessions,
        healthy: true,
    }
}

fn run_checked<R: Runner>(runner: &R, program: &str, args: &[String]) -> Result<Output> {
    let output = runner.run(program, args)?;
    if output.success {
        return Ok(output);
    }

    Err(command_failed(program, args, &output))
}

fn current_unix_seconds() -> Result<i64> {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    i64::try_from(seconds).context("unix timestamp overflow converting u64 to i64")
}

fn status_is_active(status: &str) -> bool {
    let normalized = status.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return false;
    }

    let has_explicit_healthy_marker = ["watching for changes", "idle", "synchronized"]
        .iter()
        .any(|marker| normalized.contains(marker));
    if !has_explicit_healthy_marker {
        return false;
    }

    ![
        "paused",
        "halted",
        "problem",
        "problems",
        "error",
        "stopped",
        "disconnected",
        "reconnect",
        "reconnecting",
        "scanning",
        "staging",
        "synchronizing",
        "applying",
        "waiting",
        "conflict",
    ]
    .iter()
    .any(|marker| normalized.contains(marker))
}

fn sync_status(
    parsed_syncs: &[ListedSession],
    sync_pair: &SyncPairConfig,
    paths: &Paths,
) -> String {
    // Older configs may contain a home shortcut. A relative path from an old
    // invocation has no recoverable working directory; never guess its location.
    if !std::path::Path::new(&sync_pair.local).is_absolute()
        && sync_pair.local != "~"
        && !sync_pair.local.starts_with("~/")
    {
        return "missing (rerun setup to resolve the local path)".into();
    }
    let local = normalize_local_path(&sync_pair.local, &paths.home_dir, &paths.home_dir).ok();
    let matching_syncs = parsed_syncs
        .iter()
        .filter(|sync| sync.name == sync_pair.name)
        .collect::<Vec<_>>();

    let Some(entry) = matching_syncs.first() else {
        return "missing".into();
    };
    if matching_syncs.len() > 1 {
        return "degraded".into();
    }
    if entry.alpha_url.as_deref() != local.as_deref()
        || entry.beta_url.as_deref() != Some(sync_pair.remote.as_str())
    {
        return "missing".into();
    }

    if !entry.has_problems && entry.status.as_deref().is_some_and(status_is_active) {
        return "active".into();
    }

    "degraded".into()
}

fn health_summary(tailscale_ok: bool, server_reachable: bool, healthy: bool) -> String {
    if healthy {
        return "client daemon healthy".into();
    }

    if !tailscale_ok {
        return "client daemon degraded: Tailscale is not running".into();
    }

    if !server_reachable {
        return "client daemon degraded: Eternal Terminal cannot reach paired server".into();
    }

    "client daemon degraded".into()
}

pub fn save_failure_state(store: &Store, error: &anyhow::Error) -> Result<()> {
    let config = store
        .load_config()
        .context("loading config for client failure state")?;
    if !matches!(config.role, Role::Client) {
        return Err(anyhow!(
            "refusing to write client failure state because config role is server"
        ));
    }

    let existing_state = store.load_state().ok();

    store.save_state(&State {
        role: Role::Client,
        tailscale_ok: false,
        server_reachable: false,
        healthy: false,
        summary: format!("client daemon degraded: {error:#}"),
        tailscale_dns: existing_state
            .as_ref()
            .and_then(|state| state.tailscale_dns.clone()),
        daemon_healthy: false,
        daemon_heartbeat_unix: current_unix_seconds()?,
        default_session_present: false,
        known_sessions: vec![],
        syncs: existing_state.map(|state| state.syncs).unwrap_or_default(),
    })?;

    Ok(())
}

pub fn run_once<R: Runner>(paths: &Paths, store: &Store, runner: &R) -> Result<()> {
    refresh(paths, store, runner).map(|_| ())
}

/// Refresh the health snapshot and return mounts eligible for a restore
/// attempt. Launching a mount can take longer than the heartbeat budget.
pub fn refresh<R: Runner>(paths: &Paths, store: &Store, runner: &R) -> Result<Vec<String>> {
    let runner = &DeadlineRunner::new(runner, Duration::from_secs(20));
    let config = store.load_config()?;
    if !matches!(config.role, Role::Client) {
        return Err(anyhow!("client daemon requires client role"));
    }
    let client = config
        .client
        .as_ref()
        .context("client daemon requires client config")?;
    let (mut pinned, invalid_names): (Vec<_>, Vec<_>) = client
        .pinned
        .iter()
        .cloned()
        .partition(|name| crate::session::service::validate_name(name).is_ok());

    let tailscale_output = run_checked(runner, "tailscale", &status_args())?;
    let tailscale_status = parse_status_json(&tailscale_output.stdout)?;
    let tailscale_ok = tailscale_status.backend_state == "Running";

    let parsed_syncs = if client.sync_pairs.is_empty() && !client.cached_roots.is_empty() {
        vec![]
    } else {
        let mutagen_output = run_checked(runner, "mutagen", &list_args())?;
        parse_list_output(&mutagen_output.stdout)
    };
    let mut syncs = client
        .sync_pairs
        .iter()
        .map(|sync_pair| SyncPairState {
            name: sync_pair.name.clone(),
            local: sync_pair.local.clone(),
            remote: sync_pair.remote.clone(),
            mode: sync_pair.mode.clone(),
            ignore_paths: sync_pair.ignore_paths.clone(),
            kind: sync_pair.kind.clone(),
            label: sync_pair.label.clone(),
            status: sync_status(&parsed_syncs, sync_pair, paths),
        })
        .collect::<Vec<_>>();
    let mut syncs_healthy = syncs.iter().all(|sync| sync.status == "active");
    let server_reachable = if tailscale_ok {
        let args = build_remote_command_args_with_options(
            &client.paired_server,
            client.server_ssh_user.as_deref(),
            client.server_etterminal_path.as_deref(),
            REACHABILITY_PROBE_COMMAND,
        );
        let output = runner.run("et", &args)?;
        output.success && require_remote_success(&output.stdout, REACHABILITY_STATUS_MARKER).is_ok()
    } else {
        false
    };
    pinned.sort();
    pinned.dedup();
    let pins_ok = if pinned.is_empty() {
        true
    } else if server_reachable {
        let output = runner.run(
            "et",
            &build_ensure_sessions_args_with_options(
                &client.paired_server,
                client.server_ssh_user.as_deref(),
                client.server_etterminal_path.as_deref(),
                &pinned,
            ),
        )?;
        let statuses = output
            .stdout
            .lines()
            .filter_map(|line| line.trim().strip_prefix(SESSION_RECONCILE_STATUS_MARKER))
            .collect::<Vec<_>>();
        output.success && statuses == ["0"]
    } else {
        false
    };
    // Check local mount identity after ET and pin reconciliation. A failed or
    // timed-out probe is never proof that the mount is missing.
    let mut restores = Vec::new();
    for root in &client.cached_roots {
        let probe = root
            .validate(client)
            .and_then(|_| rclone::inspect(paths, root, runner));
        let status = match probe {
            Ok(Some(stats)) if root.enabled && stats.healthy() => "active",
            Ok(None) if !root.enabled => "stopped",
            Ok(None) => {
                if tailscale_ok {
                    restores.push(root.name.clone());
                }
                "missing"
            }
            Ok(Some(_)) | Err(_) => "degraded",
        };
        syncs_healthy &= matches!(status, "active" | "stopped");
        syncs.push(SyncPairState {
            name: root.name.clone(),
            local: root.local.clone(),
            remote: root.remote.clone(),
            mode: "cached".into(),
            ignore_paths: root.policy.exclude.clone(),
            kind: Some("cached".into()),
            label: None,
            status: status.into(),
        });
    }
    let healthy =
        tailscale_ok && server_reachable && syncs_healthy && pins_ok && invalid_names.is_empty();
    let mut summary = health_summary(tailscale_ok, server_reachable, healthy);
    if server_reachable && !pins_ok {
        summary.push_str("; pinned sessions could not be restored");
    }
    if !invalid_names.is_empty() {
        summary.push_str(&format!(
            "; invalid saved session names (unpin or correct configuration): {}",
            invalid_names
                .iter()
                .map(|name| format!("{name:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    store.save_state(&State {
        role: config.role,
        tailscale_ok,
        server_reachable,
        healthy,
        summary,
        tailscale_dns: tailscale_status.dns_name,
        daemon_healthy: true,
        daemon_heartbeat_unix: current_unix_seconds()?,
        default_session_present: false,
        known_sessions: if pins_ok { pinned } else { vec![] },
        syncs,
    })?;

    Ok(restores)
}
