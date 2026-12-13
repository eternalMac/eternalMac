use std::io::ErrorKind;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

use crate::config::store::Store;
use crate::model::config::{Config, Role};
use crate::model::state::State;

#[derive(Debug, Clone)]
pub struct StatusSnapshot {
    pub config: Config,
    pub state: State,
}

#[derive(Debug, Clone)]
pub enum StatusLoad {
    Ready(StatusSnapshot),
    ConfigMissing,
    StateMissing { config: Config },
    RoleMismatch { config_role: Role, state_role: Role },
}

const DAEMON_HEARTBEAT_STALE_AFTER_SECONDS: i64 = 90;

pub fn load(store: &Store) -> Result<StatusLoad> {
    let config = match store.load_config() {
        Ok(config) => config,
        Err(error) if is_not_found(&error) => return Ok(StatusLoad::ConfigMissing),
        Err(error) => return Err(error),
    };

    let state = match store.load_state() {
        Ok(state) => state,
        Err(error) if is_not_found(&error) => return Ok(StatusLoad::StateMissing { config }),
        Err(error) => return Err(error),
    };

    if !roles_match(&config.role, &state.role) {
        return Ok(StatusLoad::RoleMismatch {
            config_role: config.role.clone(),
            state_role: state.role.clone(),
        });
    }

    Ok(StatusLoad::Ready(StatusSnapshot { config, state }))
}

/// A recent heartbeat can predate a mount, unmount or pairing change. Never
/// attribute an old endpoint's status to a newly configured root.
pub(crate) fn cached_status<'a>(config: &'a Config, state: &'a State) -> Vec<(&'a str, &'a str)> {
    let Some(client) = config
        .client
        .as_ref()
        .filter(|_| matches!(config.role, Role::Client))
    else {
        return vec![];
    };
    client
        .cached_roots
        .iter()
        .map(|root| {
            let observed = state.syncs.iter().find(|sync| {
                sync.kind.as_deref() == Some("cached")
                    && sync.name == root.name
                    && sync.local == root.local
                    && sync.remote == root.remote
            });
            let status = match observed.map(|sync| sync.status.as_str()) {
                Some("active") if !root.enabled => "pending",
                Some("stopped") if root.enabled => "pending",
                Some(status) => status,
                None => "pending",
            };
            (root.name.as_str(), status)
        })
        .collect()
}

pub fn render_summary(snapshot: &StatusSnapshot) -> String {
    let daemon_heartbeat_stale = daemon_heartbeat_stale(&snapshot.state).unwrap_or(true);
    let effective_daemon_healthy = snapshot.state.daemon_healthy && !daemon_heartbeat_stale;
    let cached = cached_status(&snapshot.config, &snapshot.state);
    let cached_healthy = cached
        .iter()
        .all(|(_, status)| matches!(*status, "active" | "stopped"));
    let effective_healthy = snapshot.state.healthy && effective_daemon_healthy && cached_healthy;
    let summary = if daemon_heartbeat_stale {
        format!("{}; daemon heartbeat stale", snapshot.state.summary)
    } else if snapshot.state.healthy && !cached_healthy {
        "checking cached sync health".into()
    } else {
        snapshot.state.summary.clone()
    };

    let mut lines = vec![
        format!("role: {}", role_name(&snapshot.config.role)),
        format!("healthy: {}", yes_no(effective_healthy)),
        format!("summary: {}", summary),
        format!("tailscale: {}", yes_no(snapshot.state.tailscale_ok)),
        format!("daemon healthy: {}", yes_no(effective_daemon_healthy)),
        format!("daemon heartbeat stale: {}", yes_no(daemon_heartbeat_stale)),
        format!(
            "server reachable: {}",
            yes_no(snapshot.state.server_reachable)
        ),
    ];

    if let Some(dns_name) = snapshot.state.tailscale_dns.as_deref() {
        lines.push(format!("tailscale dns: {dns_name}"));
    }

    match &snapshot.config.role {
        Role::Server => {
            lines.push(format!(
                "default session present: {}",
                yes_no(snapshot.state.default_session_present)
            ));
            lines.push(format!(
                "known sessions: {}",
                comma_or_none(&snapshot.state.known_sessions)
            ));
        }
        Role::Client => {
            if let Some(client_config) = snapshot.config.client.as_ref() {
                lines.push(format!("paired server: {}", client_config.paired_server));
                lines.push(format!(
                    "pinned sessions: {}",
                    comma_or_none(&client_config.pinned)
                ));
            }

            let ordinary_syncs = snapshot
                .state
                .syncs
                .iter()
                .filter(|sync| !matches!(sync.kind.as_deref(), Some("dotsync" | "cached")))
                .collect::<Vec<_>>();
            let dotsyncs = snapshot
                .state
                .syncs
                .iter()
                .filter(|sync| sync.kind.as_deref() == Some("dotsync"))
                .collect::<Vec<_>>();

            let sync_summary = if ordinary_syncs.is_empty() {
                "none".to_string()
            } else {
                ordinary_syncs
                    .iter()
                    .map(|sync| format!("{}:{}", sync.name, sync.status))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            lines.push(format!("syncs: {sync_summary}"));
            if !cached.is_empty() {
                let mounts = cached
                    .iter()
                    .map(|(name, status)| format!("{name}:{status}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                lines.push(format!("cached: {mounts}"));
            }

            let dotsync_summary = if dotsyncs.is_empty() {
                "none".to_string()
            } else {
                dotsyncs
                    .iter()
                    .map(|sync| {
                        let label = sync.label.as_deref().unwrap_or(sync.name.as_str());
                        format!("{label}:{}", sync.status)
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            lines.push(format!("dotsync: {dotsync_summary}"));
        }
    }

    lines.join("\n")
}

fn comma_or_none(values: &[String]) -> String {
    if values.is_empty() {
        return "none".to_string();
    }

    values.join(", ")
}

fn yes_no(flag: bool) -> &'static str {
    if flag {
        "yes"
    } else {
        "no"
    }
}

fn role_name(role: &Role) -> &'static str {
    match role {
        Role::Server => "server",
        Role::Client => "client",
    }
}

fn roles_match(config_role: &Role, state_role: &Role) -> bool {
    matches!(
        (config_role, state_role),
        (Role::Server, Role::Server) | (Role::Client, Role::Client)
    )
}

pub fn daemon_heartbeat_stale(state: &State) -> Result<bool> {
    if !state.daemon_healthy {
        return Ok(false);
    }
    if state.daemon_heartbeat_unix <= 0 {
        return Ok(true);
    }

    let now = current_unix_seconds()?;
    let age = now.checked_sub(state.daemon_heartbeat_unix);
    Ok(!age.is_some_and(|age| (0..=DAEMON_HEARTBEAT_STALE_AFTER_SECONDS).contains(&age)))
}

fn current_unix_seconds() -> Result<i64> {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    i64::try_from(seconds).context("unix timestamp overflow converting u64 to i64")
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        if let Some(io_error) = cause.downcast_ref::<std::io::Error>() {
            return io_error.kind() == ErrorKind::NotFound;
        }

        false
    })
}
