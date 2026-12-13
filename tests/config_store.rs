use eternalmac::app::paths::Paths;
use eternalmac::config::store::Store;
use eternalmac::model::config::{
    ClientConfig, Config, Role, ServerConfig, SessionConfig, SyncPairConfig,
};
use eternalmac::model::state::State;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[test]
fn config_round_trip_preserves_server_dns_and_client_sync_pairs() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());

    let config = Config {
        role: Role::Server,
        server: Some(ServerConfig {
            host_label: "mac-mini".into(),
            default_session: "default".into(),
            boot_sessions: vec!["default".into()],
            tailscale_dns: Some("eternalmac.local".into()),
        }),
        client: Some(ClientConfig {
            cached_roots: vec![],
            paired_server: "server-1".into(),
            server_ssh_user: Some("devuser".into()),
            server_etterminal_path: Some("/opt/homebrew/bin/etterminal".into()),
            pinned: vec!["workspace".into()],
            sync_pairs: vec![SyncPairConfig {
                name: "docs".into(),
                local: "/Users/me/Documents".into(),
                remote: "/Volumes/docs".into(),
                mode: "mirror".into(),
                ignore_paths: vec![],
                kind: None,
                label: None,
            }],
        }),
        session: SessionConfig { auto_attach: true },
    };

    store.save_config(&config).unwrap();
    let loaded = store.load_config().unwrap();

    assert!(matches!(loaded.role, Role::Server));
    assert_eq!(loaded.server.as_ref().unwrap().default_session, "default");
    assert_eq!(
        loaded
            .server
            .as_ref()
            .and_then(|server| server.tailscale_dns.clone()),
        Some("eternalmac.local".into())
    );
    assert_eq!(loaded.client.as_ref().unwrap().sync_pairs.len(), 1);
    assert_eq!(
        loaded.client.as_ref().unwrap().server_ssh_user.as_deref(),
        Some("devuser")
    );
    assert_eq!(
        loaded
            .client
            .as_ref()
            .unwrap()
            .server_etterminal_path
            .as_deref(),
        Some("/opt/homebrew/bin/etterminal")
    );
    assert_eq!(loaded.client.as_ref().unwrap().sync_pairs[0].name, "docs");
    assert_eq!(
        paths.config_file,
        tempdir.path().join(".config/eternalmac/config.toml")
    );
    assert_eq!(
        paths.launch_agents_dir,
        tempdir.path().join("Library/LaunchAgents")
    );
    assert_eq!(
        paths.server_plist,
        tempdir
            .path()
            .join("Library/LaunchAgents/com.eternalmac.server.plist")
    );
    assert_eq!(
        paths.client_plist,
        tempdir
            .path()
            .join("Library/LaunchAgents/com.eternalmac.client.plist")
    );
    assert_eq!(
        paths.state_file,
        tempdir
            .path()
            .join("Library/Application Support/eternalmac/state.json")
    );
    assert!(paths.config_file.exists());
    assert!(!paths.state_file.exists());
}

#[test]
fn save_state_writes_state_file_to_state_location() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());

    let state = State {
        role: Role::Client,
        tailscale_ok: true,
        server_reachable: true,
        healthy: true,
        summary: "ok".into(),
        tailscale_dns: Some("eternalmac.local".into()),
        daemon_healthy: true,
        daemon_heartbeat_unix: 1_714_000_000,
        default_session_present: true,
        known_sessions: vec!["default".into(), "sync".into()],
        syncs: vec![eternalmac::model::state::SyncPairState {
            name: "docs".into(),
            local: "/Users/me/Documents".into(),
            remote: "/Volumes/docs".into(),
            mode: "mirror".into(),
            ignore_paths: vec![],
            kind: None,
            label: None,
            status: "synced".into(),
        }],
    };

    store.save_state(&state).unwrap();
    let loaded = store.load_state().unwrap();

    assert!(paths.state_file.exists());
    assert!(!paths.config_file.exists());
    assert_eq!(loaded.daemon_heartbeat_unix, 1_714_000_000);
    assert_eq!(loaded.known_sessions, vec!["default", "sync"]);
    assert_eq!(loaded.syncs[0].status, "synced");
}

#[cfg(unix)]
#[test]
fn save_config_forces_owner_only_file_and_directory_permissions() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());

    store
        .save_config(&Config {
            role: Role::Server,
            server: Some(ServerConfig {
                host_label: "mac-mini".into(),
                default_session: "default".into(),
                boot_sessions: vec!["default".into()],
                tailscale_dns: Some("eternalmac.local".into()),
            }),
            client: None,
            session: SessionConfig { auto_attach: true },
        })
        .unwrap();

    let file_mode = paths.config_file.metadata().unwrap().permissions().mode() & 0o777;
    let dir_mode = paths.config_dir.metadata().unwrap().permissions().mode() & 0o777;

    assert_eq!(file_mode, 0o600);
    assert_eq!(dir_mode & 0o077, 0);
}

#[cfg(unix)]
#[test]
fn save_state_forces_owner_only_file_and_directory_permissions() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());

    store
        .save_state(&State {
            role: Role::Client,
            tailscale_ok: true,
            server_reachable: true,
            healthy: true,
            summary: "ok".into(),
            tailscale_dns: Some("eternalmac.local".into()),
            daemon_healthy: true,
            daemon_heartbeat_unix: 1_714_000_000,
            default_session_present: false,
            known_sessions: vec![],
            syncs: vec![],
        })
        .unwrap();

    let file_mode = paths.state_file.metadata().unwrap().permissions().mode() & 0o777;
    let dir_mode = paths.state_dir.metadata().unwrap().permissions().mode() & 0o777;

    assert_eq!(file_mode, 0o600);
    assert_eq!(dir_mode & 0o077, 0);
}
#[test]
fn config_lock_serializes_writers_and_releases_on_drop() {
    use std::sync::mpsc;
    use std::time::Duration;
    let temporary = tempfile::tempdir().unwrap();
    let store = Store::new(Paths::new(temporary.path().to_path_buf()));
    let first = store.lock_config().unwrap();
    let (sender, receiver) = mpsc::channel();
    let other = store.clone();
    let writer = std::thread::spawn(move || {
        let _guard = other.lock_config().unwrap();
        sender.send(()).unwrap();
    });
    assert!(receiver.recv_timeout(Duration::from_millis(100)).is_err());
    drop(first);
    receiver.recv_timeout(Duration::from_secs(3)).unwrap();
    writer.join().unwrap();
}

#[test]
fn cached_roots_are_optional_and_keep_policy_separate_from_mutagen() {
    let mut client: ClientConfig = toml::from_str("paired_server = 'mini'\npinned = []").unwrap();
    assert!(client.cached_roots.is_empty());
    assert!(!toml::to_string(&client).unwrap().contains("cached_roots"));
    client
        .cached_roots
        .push(eternalmac::sync::cached::CachedRoot {
            name: "src".into(),
            local: "/Users/me/src".into(),
            remote: "me@mini:~/src".into(),
            enabled: true,
            policy: Default::default(),
        });
    let roundtrip: ClientConfig = toml::from_str(&toml::to_string(&client).unwrap()).unwrap();
    assert_eq!(roundtrip.cached_roots, client.cached_roots);
    assert!(roundtrip.sync_pairs.is_empty());
}
