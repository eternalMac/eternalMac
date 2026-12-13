use std::cell::RefCell;
use std::collections::BTreeMap;

use anyhow::{anyhow, Result};
use eternalmac::app::paths::Paths;
use eternalmac::config::store::Store;
use eternalmac::model::config::{
    ClientConfig, Config, Role, ServerConfig, SessionConfig, SyncPairConfig,
};
use eternalmac::model::state::{State, SyncPairState};
use eternalmac::process::runner::{Output, Runner};
use eternalmac::sync::cached::CachedRoot;
use eternalmac::tooling::et::build_remote_command_args_with_options;
use eternalmac::tooling::mutagen::list_args;
use eternalmac::tooling::tailscale::status_args;
use eternalmac::tooling::tmux::{list_sessions_args, new_session_args};

#[derive(Debug, Default)]
struct FakeRunner {
    responses: BTreeMap<(String, Vec<String>), Output>,
    calls: RefCell<Vec<(String, Vec<String>)>>,
    timeouts: RefCell<Vec<std::time::Duration>>,
}

impl FakeRunner {
    fn with_response(mut self, program: &str, args: Vec<String>, output: Output) -> Self {
        self.responses.insert((program.to_string(), args), output);
        self
    }
}

impl Runner for FakeRunner {
    fn run_with_timeout(
        &self,
        program: &str,
        args: &[String],
        timeout: std::time::Duration,
    ) -> Result<Output> {
        self.timeouts.borrow_mut().push(timeout);
        self.run(program, args)
    }

    fn run(&self, program: &str, args: &[String]) -> Result<Output> {
        self.calls
            .borrow_mut()
            .push((program.to_string(), args.to_vec()));

        if let Some(output) = self
            .responses
            .get(&(program.to_string(), args.to_vec()))
            .cloned()
        {
            return Ok(output);
        }

        Ok(Output {
            stdout: if program == "et"
                && args
                    .iter()
                    .any(|arg| arg == eternalmac::tooling::et::REACHABILITY_PROBE_COMMAND)
            {
                "__ETERNALMAC_PROBE_STATUS__:0\n".into()
            } else {
                String::new()
            },
            stderr: String::new(),
            success: true,
            exit_code: Some(0),
        })
    }
}

fn save_cached_config(paths: &Paths, store: &Store, enabled: bool) {
    store
        .save_config(&Config {
            role: Role::Client,
            server: None,
            client: Some(ClientConfig {
                cached_roots: vec![CachedRoot {
                    name: "data".into(),
                    local: paths.home_dir.join("mount").display().to_string(),
                    remote: "me@mini:~/data".into(),
                    policy: Default::default(),
                    enabled,
                }],
                paired_server: "mini".into(),
                server_ssh_user: Some("me".into()),
                server_etterminal_path: None,
                pinned: vec![],
                sync_pairs: vec![],
            }),
            session: SessionConfig { auto_attach: true },
        })
        .unwrap();
}

#[test]
fn cached_health_requires_the_managed_mount_and_a_healthy_disk_cache() {
    use serde_json::json;
    use std::fs;

    let temp = tempfile::tempdir().unwrap();
    let paths = Paths::new(temp.path().to_owned());
    let store = Store::new(paths.clone());
    let local = paths.home_dir.join("mount").display().to_string();
    let runtime = paths.state_dir.join("mounts/data");
    fs::create_dir_all(&runtime).unwrap();
    fs::write(runtime.join("remote"), "me@mini:~/data").unwrap();
    let lease = fs::File::create(runtime.join("lease")).unwrap();
    lease.try_lock().unwrap();

    let rc = |method: &str| {
        vec![
            "rc".into(),
            "--config=/dev/null".into(),
            "--unix-socket".into(),
            paths.config_dir.join("data.sock").display().to_string(),
            method.into(),
            "--json".into(),
            "{}".into(),
        ]
    };
    let success = |stdout| Output {
        stdout,
        stderr: String::new(),
        success: true,
        exit_code: Some(0),
    };
    for (enabled, port, full, errors, expected) in [
        (true, 1234, false, 0, "active"),
        (true, 1234, true, 0, "degraded"),
        (true, 1234, false, 1, "degraded"),
        (true, 1235, false, 0, "degraded"),
        (false, 1234, false, 0, "degraded"),
    ] {
        save_cached_config(&paths, &store, enabled);
        let service = json!({"list": [
            {"addr": "127.0.0.1:1234", "params": {"type": "nfs", "fs": ":sftp:data"}}
        ]});
        let stats = json!({"diskCache": {
            "files": 1, "bytesUsed": 1024, "uploadsQueued": 1, "uploadsInProgress": 0,
            "erroredFiles": errors, "outOfSpace": full, "path": runtime.join("cache/vfs/data"),
        }});
        let runner = FakeRunner::default()
            .with_response(
                "tailscale",
                status_args(),
                success(r#"{"BackendState":"Running"}"#.into()),
            )
            .with_response(
                "/sbin/mount",
                vec![],
                success(format!("127.0.0.1:/ on {local} (nfs, nodev)")),
            )
            .with_response(
                "/usr/bin/nfsstat",
                vec!["-m".into()],
                success(format!(
                    "{local} from 127.0.0.1:/\n  NFS parameters: vers=3,port={port},tcp"
                )),
            )
            .with_response("rclone", rc("serve/list"), success(service.to_string()))
            .with_response("rclone", rc("vfs/stats"), success(stats.to_string()));
        let restores = eternalmac::daemon::client::refresh(&paths, &store, &runner).unwrap();
        assert!(restores.is_empty());
        let state = store.load_state().unwrap();
        assert_eq!(state.syncs[0].status, expected);
        assert_eq!(state.healthy, expected == "active");
        assert_eq!(runner.calls.borrow().len(), runner.timeouts.borrow().len());
    }
}

#[test]
fn cached_only_client_restores_only_confirmed_missing_enabled_mounts() {
    for (enabled, online, probe_ok, expected, restore) in [
        (true, true, true, "missing", true),
        (true, false, true, "missing", false),
        (false, true, true, "stopped", false),
        (true, true, false, "degraded", false),
        (false, true, false, "degraded", false),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let paths = Paths::new(temp.path().to_owned());
        let store = Store::new(paths.clone());
        save_cached_config(&paths, &store, enabled);
        let backend = if online { "Running" } else { "Stopped" };
        let runner = FakeRunner::default()
            .with_response(
                "tailscale",
                status_args(),
                Output {
                    stdout: format!(r#"{{"BackendState":"{backend}"}}"#),
                    stderr: String::new(),
                    success: true,
                    exit_code: Some(0),
                },
            )
            .with_response(
                "/sbin/mount",
                vec![],
                Output {
                    stdout: String::new(),
                    stderr: String::new(),
                    success: probe_ok,
                    exit_code: Some(i32::from(!probe_ok)),
                },
            );
        let requests = eternalmac::daemon::client::refresh(&paths, &store, &runner).unwrap();
        assert_eq!(requests, if restore { vec!["data"] } else { vec![] });
        let state = store.load_state().unwrap();
        assert!(state.daemon_healthy);
        assert_eq!(state.healthy, expected == "stopped");
        assert_eq!(state.syncs[0].kind.as_deref(), Some("cached"));
        assert_eq!(state.syncs[0].status, expected);
        let calls = runner.calls.borrow();
        assert!(calls.iter().any(|(program, _)| program == "/sbin/mount"));
        assert!(calls
            .iter()
            .all(|(program, _)| matches!(program.as_str(), "tailscale" | "et" | "/sbin/mount")));
        assert_eq!(calls.len(), runner.timeouts.borrow().len());
    }
}

#[test]
fn client_health_matches_legacy_home_paths_to_absolute_mutagen_endpoints() {
    let temporary = tempfile::tempdir().unwrap();
    let paths = Paths::new(temporary.path().to_path_buf());
    let store = Store::new(paths.clone());
    store
        .save_config(&Config {
            role: Role::Client,
            server: None,
            client: Some(ClientConfig {
                cached_roots: vec![],
                paired_server: "mac-mini".into(),
                server_ssh_user: None,
                server_etterminal_path: None,
                pinned: vec![],
                sync_pairs: vec![SyncPairConfig {
                    name: "project".into(),
                    local: "~/project".into(),
                    remote: "mac-mini:~/project".into(),
                    mode: "two-way-resolved".into(),
                    ignore_paths: vec![],
                    kind: None,
                    label: None,
                }],
            }),
            session: SessionConfig { auto_attach: true },
        })
        .unwrap();
    let runner = FakeRunner::default()
        .with_response("tailscale", status_args(), Output {
            stdout: r#"{"BackendState":"Running"}"#.into(), stderr: String::new(), success: true, exit_code: Some(0),
        })
        .with_response("mutagen", list_args(), Output {
            stdout: format!("Name: project\nAlpha:\n URL: {}\nBeta:\n URL: mac-mini:~/project\nStatus: Watching for changes\n", paths.home_dir.join("project").display()),
            stderr: String::new(), success: true, exit_code: Some(0),
        });
    eternalmac::daemon::client::run_once(&paths, &store, &runner).unwrap();
    assert_eq!(store.load_state().unwrap().syncs[0].status, "active");
}

#[test]
fn server_daemon_restores_pinned_sessions_once_and_reports_failures() {
    for create_succeeds in [true, false] {
        let temporary = tempfile::tempdir().unwrap();
        let paths = Paths::new(temporary.path().to_path_buf());
        let store = Store::new(paths.clone());
        store
            .save_config(&Config {
                role: Role::Server,
                client: None,
                server: Some(ServerConfig {
                    host_label: "server".into(),
                    default_session: "default".into(),
                    boot_sessions: vec!["default".into(), "nightly".into(), "nightly".into()],
                    tailscale_dns: None,
                }),
                session: SessionConfig { auto_attach: true },
            })
            .unwrap();
        let runner = FakeRunner::default()
            .with_response(
                "tailscale",
                status_args(),
                Output {
                    stdout: r#"{"BackendState":"Running"}"#.into(),
                    stderr: String::new(),
                    success: true,
                    exit_code: Some(0),
                },
            )
            .with_response(
                "tmux",
                list_sessions_args(),
                Output {
                    stdout: "default\n".into(),
                    stderr: String::new(),
                    success: true,
                    exit_code: Some(0),
                },
            )
            .with_response(
                "tmux",
                new_session_args("nightly"),
                Output {
                    stdout: String::new(),
                    stderr: "cannot create".into(),
                    success: create_succeeds,
                    exit_code: Some(if create_succeeds { 0 } else { 1 }),
                },
            );
        eternalmac::daemon::server::run_once(&paths, &store, &runner).unwrap();
        let state = store.load_state().unwrap();
        assert_eq!(state.healthy, create_succeeds);
        assert_eq!(
            state.known_sessions.contains(&"nightly".to_string()),
            create_succeeds
        );
        assert_eq!(
            runner
                .calls
                .borrow()
                .iter()
                .filter(|(program, args)| program == "tmux"
                    && args == &vec!["new-session", "-d", "-s", "nightly"])
                .count(),
            1
        );
    }
}

#[test]
fn client_daemon_restores_remote_pins_and_reports_remote_failures() {
    use eternalmac::tooling::et::build_ensure_sessions_args_with_options;
    for remote_status in [0, 1] {
        let temporary = tempfile::tempdir().unwrap();
        let paths = Paths::new(temporary.path().to_path_buf());
        let store = Store::new(paths.clone());
        store
            .save_config(&Config {
                role: Role::Client,
                server: None,
                client: Some(ClientConfig {
                    cached_roots: vec![],
                    paired_server: "mac-mini".into(),
                    server_ssh_user: None,
                    server_etterminal_path: None,
                    pinned: vec!["nightly".into()],
                    sync_pairs: vec![],
                }),
                session: SessionConfig { auto_attach: true },
            })
            .unwrap();
        let runner = FakeRunner::default()
            .with_response(
                "tailscale",
                status_args(),
                Output {
                    stdout: r#"{"BackendState":"Running"}"#.into(),
                    stderr: String::new(),
                    success: true,
                    exit_code: Some(0),
                },
            )
            .with_response(
                "et",
                build_ensure_sessions_args_with_options(
                    "mac-mini",
                    None,
                    None,
                    &["nightly".into()],
                ),
                Output {
                    stdout: format!("__ETERNALMAC_RECONCILE_STATUS__:{remote_status}\n"),
                    stderr: String::new(),
                    success: true,
                    exit_code: Some(0),
                },
            );
        eternalmac::daemon::client::run_once(&paths, &store, &runner).unwrap();
        let state = store.load_state().unwrap();
        assert_eq!(state.healthy, remote_status == 0);
        assert!(state.server_reachable);
        assert_eq!(
            state.known_sessions,
            if remote_status == 0 {
                vec!["nightly"]
            } else {
                vec![]
            }
        );
    }
}

#[test]
fn invalid_legacy_pins_do_not_prevent_valid_sessions_or_connectivity_checks() {
    use eternalmac::tooling::et::build_ensure_sessions_args_with_options;
    for server_role in [true, false] {
        let temporary = tempfile::tempdir().unwrap();
        let paths = Paths::new(temporary.path().to_path_buf());
        let store = Store::new(paths.clone());
        let pins = vec!["valid".into(), "release.1".into()];
        store
            .save_config(&Config {
                role: if server_role {
                    Role::Server
                } else {
                    Role::Client
                },
                server: server_role.then(|| ServerConfig {
                    host_label: "server".into(),
                    default_session: "default".into(),
                    boot_sessions: pins.clone(),
                    tailscale_dns: None,
                }),
                client: (!server_role).then(|| ClientConfig {
                    cached_roots: vec![],
                    paired_server: "mac-mini".into(),
                    server_ssh_user: None,
                    server_etterminal_path: None,
                    pinned: pins,
                    sync_pairs: vec![],
                }),
                session: SessionConfig { auto_attach: true },
            })
            .unwrap();
        let runner = FakeRunner::default()
            .with_response(
                "tailscale",
                status_args(),
                Output {
                    stdout: r#"{"BackendState":"Running"}"#.into(),
                    stderr: String::new(),
                    success: true,
                    exit_code: Some(0),
                },
            )
            .with_response(
                "et",
                build_ensure_sessions_args_with_options("mac-mini", None, None, &["valid".into()]),
                Output {
                    stdout: "__ETERNALMAC_RECONCILE_STATUS__:0\n".into(),
                    stderr: String::new(),
                    success: true,
                    exit_code: Some(0),
                },
            );
        if server_role {
            eternalmac::daemon::server::run_once(&paths, &store, &runner).unwrap();
        } else {
            eternalmac::daemon::client::run_once(&paths, &store, &runner).unwrap();
        }
        let state = store.load_state().unwrap();
        assert!(state.tailscale_ok);
        assert!(state.server_reachable);
        assert!(!state.healthy);
        assert!(state.known_sessions.contains(&"valid".into()));
        assert!(state.summary.contains("release.1"));
        assert!(!runner
            .calls
            .borrow()
            .iter()
            .any(|(_, args)| args.iter().any(|arg| arg.contains("release.1"))));
    }
}

#[test]
fn et_zero_exit_without_acknowledgement_is_not_a_reachable_server() {
    let temporary = tempfile::tempdir().unwrap();
    let paths = Paths::new(temporary.path().to_path_buf());
    let store = Store::new(paths.clone());
    store
        .save_config(&Config {
            role: Role::Client,
            server: None,
            client: Some(ClientConfig {
                cached_roots: vec![],
                paired_server: "mac-mini".into(),
                server_ssh_user: None,
                server_etterminal_path: None,
                pinned: vec![],
                sync_pairs: vec![],
            }),
            session: SessionConfig { auto_attach: true },
        })
        .unwrap();
    let runner = FakeRunner::default()
        .with_response(
            "tailscale",
            status_args(),
            Output {
                stdout: r#"{"BackendState":"Running"}"#.into(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        )
        .with_response(
            "et",
            build_remote_command_args_with_options(
                "mac-mini",
                None,
                None,
                eternalmac::tooling::et::REACHABILITY_PROBE_COMMAND,
            ),
            Output {
                stdout: String::new(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        );
    eternalmac::daemon::client::run_once(&paths, &store, &runner).unwrap();
    let state = store.load_state().unwrap();
    assert!(!state.server_reachable);
    assert!(!state.healthy);
    assert!(state.tailscale_ok);
}

#[test]
fn server_run_once_refreshes_state_and_marks_daemon_healthy() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::default()
        .with_response(
            "tailscale",
            status_args(),
            Output {
                stdout:
                    r#"{"BackendState":"Running","Self":{"DNSName":"mac-mini.example.ts.net"}}"#
                        .into(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        )
        .with_response(
            "tmux",
            list_sessions_args(),
            Output {
                stdout: "default\npairing\n".into(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        );

    store
        .save_config(&Config {
            role: Role::Server,
            server: Some(ServerConfig {
                host_label: "mac-mini".into(),
                default_session: "default".into(),
                boot_sessions: vec!["default".into()],
                tailscale_dns: Some("mac-mini.example.ts.net".into()),
            }),
            client: None,
            session: SessionConfig { auto_attach: true },
        })
        .unwrap();

    eternalmac::daemon::server::run_once(&paths, &store, &runner).unwrap();

    let state = store.load_state().unwrap();
    assert!(matches!(state.role, Role::Server));
    assert!(state.daemon_healthy);
    assert!(state.daemon_heartbeat_unix > 0);
    assert!(state.default_session_present);
    assert_eq!(state.known_sessions, vec!["default", "pairing"]);
    assert!(state.syncs.is_empty());

    let calls = runner.calls.borrow();
    assert_eq!(runner.timeouts.borrow().len(), calls.len());
    assert!(runner
        .timeouts
        .borrow()
        .iter()
        .all(|timeout| !timeout.is_zero() && *timeout <= std::time::Duration::from_secs(15)));
    assert!(calls
        .iter()
        .any(|(program, args)| program == "tailscale" && args == &status_args()));
    assert!(calls
        .iter()
        .any(|(program, args)| program == "tmux" && args == &list_sessions_args()));
}

#[test]
fn client_run_once_refreshes_sync_state_from_config_and_mutagen_listing() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::default()
        .with_response(
            "tailscale",
            status_args(),
            Output {
                stdout:
                    r#"{"BackendState":"Running","Self":{"DNSName":"mac-mini.example.ts.net"}}"#
                        .into(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        )
        .with_response(
            "mutagen",
            list_args(),
            Output {
                stdout: "Name: project\nIdentifier: sync_project\nLabels: None\nAlpha:\n    URL: /Users/me/project\n    Connection state: Connected\nBeta:\n    URL: mac-mini.example.ts.net:~/project\n    Connection state: Connected\nStatus: Watching for changes\n".into(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        );

    store
        .save_config(&Config {
            role: Role::Client,
            server: None,
            client: Some(ClientConfig {
                cached_roots: vec![],
                paired_server: "mac-mini.example.ts.net".into(),
                server_ssh_user: None,
                server_etterminal_path: None,
                pinned: vec![],
                sync_pairs: vec![
                    SyncPairConfig {
                        name: "project".into(),
                        local: "/Users/me/project".into(),
                        remote: "mac-mini.example.ts.net:~/project".into(),
                        mode: "two-way-resolved".into(),
                        ignore_paths: vec![],
                        kind: None,
                        label: None,
                    },
                    SyncPairConfig {
                        name: "docs".into(),
                        local: "/Users/me/docs".into(),
                        remote: "mac-mini.example.ts.net:~/docs".into(),
                        mode: "two-way-resolved".into(),
                        ignore_paths: vec![],
                        kind: None,
                        label: None,
                    },
                ],
            }),
            session: SessionConfig { auto_attach: true },
        })
        .unwrap();

    eternalmac::daemon::client::run_once(&paths, &store, &runner).unwrap();

    let state = store.load_state().unwrap();
    assert!(matches!(state.role, Role::Client));
    assert!(state.daemon_healthy);
    assert!(state.daemon_heartbeat_unix > 0);
    assert_eq!(state.syncs.len(), 2);
    assert_eq!(state.syncs[0].name, "project");
    assert_eq!(state.syncs[0].local, "/Users/me/project");
    assert_eq!(state.syncs[0].remote, "mac-mini.example.ts.net:~/project");
    assert_eq!(state.syncs[0].mode, "two-way-resolved");
    assert_eq!(state.syncs[0].status, "active");
    assert_eq!(state.syncs[1].name, "docs");
    assert_eq!(state.syncs[1].status, "missing");

    let calls = runner.calls.borrow();
    assert!(calls
        .iter()
        .any(|(program, args)| program == "tailscale" && args == &status_args()));
    assert!(calls
        .iter()
        .any(|(program, args)| program == "mutagen" && args == &list_args()));
}

#[test]
fn client_run_once_marks_server_unreachable_when_et_probe_fails() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let et_probe_args = build_remote_command_args_with_options(
        "mac-mini.example.ts.net",
        Some("devuser"),
        Some("/opt/homebrew/bin/etterminal"),
        eternalmac::tooling::et::REACHABILITY_PROBE_COMMAND,
    );
    let runner = FakeRunner::default()
        .with_response(
            "tailscale",
            status_args(),
            Output {
                stdout:
                    r#"{"BackendState":"Running","Self":{"DNSName":"mac-mini.example.ts.net"}}"#
                        .into(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        )
        .with_response(
            "mutagen",
            list_args(),
            Output {
                stdout: String::new(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        )
        .with_response(
            "et",
            et_probe_args.clone(),
            Output {
                stdout: "unable to connect".into(),
                stderr: String::new(),
                success: false,
                exit_code: Some(1),
            },
        );

    store
        .save_config(&Config {
            role: Role::Client,
            server: None,
            client: Some(ClientConfig {
                cached_roots: vec![],
                paired_server: "mac-mini.example.ts.net".into(),
                server_ssh_user: Some("devuser".into()),
                server_etterminal_path: Some("/opt/homebrew/bin/etterminal".into()),
                pinned: vec![],
                sync_pairs: vec![],
            }),
            session: SessionConfig { auto_attach: true },
        })
        .unwrap();

    eternalmac::daemon::client::run_once(&paths, &store, &runner).unwrap();

    let state = store.load_state().unwrap();
    assert!(state.tailscale_ok);
    assert!(!state.server_reachable);
    assert!(!state.healthy);
    assert!(state.summary.contains("Eternal Terminal"));

    let calls = runner.calls.borrow();
    assert!(calls
        .iter()
        .any(|(program, args)| program == "et" && args == &et_probe_args));
}

#[test]
fn client_run_once_matches_sync_names_exactly() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::default()
        .with_response(
            "tailscale",
            status_args(),
            Output {
                stdout:
                    r#"{"BackendState":"Running","Self":{"DNSName":"mac-mini.example.ts.net"}}"#
                        .into(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        )
        .with_response(
            "mutagen",
            list_args(),
            Output {
                stdout: "Name: project\nIdentifier: sync_project\nLabels: None\nAlpha:\n    URL: /Users/me/project\n    Connection state: Connected\nBeta:\n    URL: mac-mini.example.ts.net:~/project\n    Connection state: Connected\nStatus: Watching for changes\n".into(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        );

    store
        .save_config(&Config {
            role: Role::Client,
            server: None,
            client: Some(ClientConfig {
                cached_roots: vec![],
                paired_server: "mac-mini.example.ts.net".into(),
                server_ssh_user: None,
                server_etterminal_path: None,
                pinned: vec![],
                sync_pairs: vec![
                    SyncPairConfig {
                        name: "proj".into(),
                        local: "/Users/me/proj".into(),
                        remote: "mac-mini.example.ts.net:~/proj".into(),
                        mode: "two-way-resolved".into(),
                        ignore_paths: vec![],
                        kind: None,
                        label: None,
                    },
                    SyncPairConfig {
                        name: "project".into(),
                        local: "/Users/me/project".into(),
                        remote: "mac-mini.example.ts.net:~/project".into(),
                        mode: "two-way-resolved".into(),
                        ignore_paths: vec![],
                        kind: None,
                        label: None,
                    },
                ],
            }),
            session: SessionConfig { auto_attach: true },
        })
        .unwrap();

    eternalmac::daemon::client::run_once(&paths, &store, &runner).unwrap();

    let state = store.load_state().unwrap();
    assert_eq!(state.syncs[0].name, "proj");
    assert_eq!(state.syncs[0].status, "missing");
    assert_eq!(state.syncs[1].name, "project");
    assert_eq!(state.syncs[1].status, "active");
}

#[test]
fn client_run_once_rejects_ambiguous_names_even_when_one_endpoint_pair_is_healthy() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::default()
        .with_response(
            "tailscale",
            status_args(),
            Output {
                stdout:
                    r#"{"BackendState":"Running","Self":{"DNSName":"mac-mini.example.ts.net"}}"#
                        .into(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        )
        .with_response(
            "mutagen",
            list_args(),
            Output {
                stdout: "Name: project\nIdentifier: sync_wrong\nLabels: None\nAlpha:\n    URL: /Users/me/other-project\n    Connection state: Connected\nBeta:\n    URL: mac-mini.example.ts.net:~/other-project\n    Connection state: Connected\nStatus: Watching for changes\n\nName: project\nIdentifier: sync_right\nLabels: None\nAlpha:\n    URL: /Users/me/project\n    Connection state: Connected\nBeta:\n    URL: mac-mini.example.ts.net:~/project\n    Connection state: Connected\nStatus: Watching for changes\n".into(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        );

    store
        .save_config(&Config {
            role: Role::Client,
            server: None,
            client: Some(ClientConfig {
                cached_roots: vec![],
                paired_server: "mac-mini.example.ts.net".into(),
                server_ssh_user: None,
                server_etterminal_path: None,
                pinned: vec![],
                sync_pairs: vec![SyncPairConfig {
                    name: "project".into(),
                    local: "/Users/me/project".into(),
                    remote: "mac-mini.example.ts.net:~/project".into(),
                    mode: "two-way-resolved".into(),
                    ignore_paths: vec![],
                    kind: None,
                    label: None,
                }],
            }),
            session: SessionConfig { auto_attach: true },
        })
        .unwrap();

    eternalmac::daemon::client::run_once(&paths, &store, &runner).unwrap();

    let state = store.load_state().unwrap();
    assert_eq!(state.syncs.len(), 1);
    assert_eq!(state.syncs[0].name, "project");
    assert_eq!(state.syncs[0].status, "degraded");
    assert!(!state.healthy);
}

#[test]
fn client_failure_state_snapshot_marks_daemon_unhealthy() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    store
        .save_config(&Config {
            role: Role::Client,
            server: None,
            client: Some(ClientConfig {
                cached_roots: vec![],
                paired_server: "mac-mini.example.ts.net".into(),
                server_ssh_user: None,
                server_etterminal_path: None,
                pinned: vec![],
                sync_pairs: vec![SyncPairConfig {
                    name: "project".into(),
                    local: "/Users/me/project".into(),
                    remote: "mac-mini.example.ts.net:~/project".into(),
                    mode: "two-way-resolved".into(),
                    ignore_paths: vec![],
                    kind: None,
                    label: None,
                }],
            }),
            session: SessionConfig { auto_attach: true },
        })
        .unwrap();
    store
        .save_state(&State {
            role: Role::Client,
            tailscale_ok: true,
            server_reachable: true,
            healthy: true,
            summary: "client daemon healthy".into(),
            tailscale_dns: Some("mac-mini.example.ts.net".into()),
            daemon_healthy: true,
            daemon_heartbeat_unix: 0,
            default_session_present: false,
            known_sessions: vec![],
            syncs: vec![SyncPairState {
                name: "project".into(),
                local: "/Users/me/project".into(),
                remote: "mac-mini.example.ts.net:~/project".into(),
                mode: "two-way-resolved".into(),
                ignore_paths: vec![],
                kind: None,
                label: None,
                status: "active".into(),
            }],
        })
        .unwrap();

    eternalmac::daemon::client::save_failure_state(&store, &anyhow!("tailscale timed out"))
        .unwrap();

    let state = store.load_state().unwrap();
    assert!(!state.daemon_healthy);
    assert!(!state.healthy);
    assert!(state.daemon_heartbeat_unix > 0);
    assert!(state.summary.contains("tailscale timed out"));
    assert_eq!(state.syncs.len(), 1);
}

#[test]
fn server_failure_state_does_not_overwrite_client_role_state() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    store
        .save_config(&Config {
            role: Role::Client,
            server: None,
            client: Some(ClientConfig {
                cached_roots: vec![],
                paired_server: "mac-mini.example.ts.net".into(),
                server_ssh_user: None,
                server_etterminal_path: None,
                pinned: vec![],
                sync_pairs: vec![SyncPairConfig {
                    name: "project".into(),
                    local: "/Users/me/project".into(),
                    remote: "mac-mini.example.ts.net:~/project".into(),
                    mode: "two-way-resolved".into(),
                    ignore_paths: vec![],
                    kind: None,
                    label: None,
                }],
            }),
            session: SessionConfig { auto_attach: true },
        })
        .unwrap();
    store
        .save_state(&State {
            role: Role::Client,
            tailscale_ok: true,
            server_reachable: true,
            healthy: true,
            summary: "client daemon healthy".into(),
            tailscale_dns: Some("mac-mini.example.ts.net".into()),
            daemon_healthy: true,
            daemon_heartbeat_unix: 42,
            default_session_present: false,
            known_sessions: vec![],
            syncs: vec![SyncPairState {
                name: "project".into(),
                local: "/Users/me/project".into(),
                remote: "mac-mini.example.ts.net:~/project".into(),
                mode: "two-way-resolved".into(),
                ignore_paths: vec![],
                kind: None,
                label: None,
                status: "active".into(),
            }],
        })
        .unwrap();

    let error = eternalmac::daemon::server::save_failure_state(&store, &anyhow!("wrong daemon"))
        .unwrap_err();
    assert!(error.to_string().contains("config role"));

    let state = store.load_state().unwrap();
    assert!(matches!(state.role, Role::Client));
    assert_eq!(state.summary, "client daemon healthy");
    assert!(state.daemon_healthy);
}

#[test]
fn client_failure_state_does_not_overwrite_server_role_state() {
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
                tailscale_dns: Some("mac-mini.example.ts.net".into()),
            }),
            client: None,
            session: SessionConfig { auto_attach: true },
        })
        .unwrap();
    store
        .save_state(&State {
            role: Role::Server,
            tailscale_ok: true,
            server_reachable: true,
            healthy: true,
            summary: "server daemon healthy".into(),
            tailscale_dns: Some("mac-mini.example.ts.net".into()),
            daemon_healthy: true,
            daemon_heartbeat_unix: 42,
            default_session_present: true,
            known_sessions: vec!["default".into()],
            syncs: vec![],
        })
        .unwrap();

    let error = eternalmac::daemon::client::save_failure_state(&store, &anyhow!("wrong daemon"))
        .unwrap_err();
    assert!(error.to_string().contains("config role"));

    let state = store.load_state().unwrap();
    assert!(matches!(state.role, Role::Server));
    assert_eq!(state.summary, "server daemon healthy");
    assert!(state.daemon_healthy);
}

#[test]
fn server_run_once_reconciles_missing_default_session() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::default()
        .with_response(
            "tailscale",
            status_args(),
            Output {
                stdout:
                    r#"{"BackendState":"Running","Self":{"DNSName":"mac-mini.example.ts.net"}}"#
                        .into(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        )
        .with_response(
            "tmux",
            list_sessions_args(),
            Output {
                stdout: "pairing\n".into(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        )
        .with_response(
            "tmux",
            new_session_args("default"),
            Output {
                stdout: String::new(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        );

    store
        .save_config(&Config {
            role: Role::Server,
            server: Some(ServerConfig {
                host_label: "mac-mini".into(),
                default_session: "default".into(),
                boot_sessions: vec!["default".into()],
                tailscale_dns: Some("mac-mini.example.ts.net".into()),
            }),
            client: None,
            session: SessionConfig { auto_attach: true },
        })
        .unwrap();

    eternalmac::daemon::server::run_once(&paths, &store, &runner).unwrap();

    let state = store.load_state().unwrap();
    assert!(state.default_session_present);
    assert!(state.known_sessions.iter().any(|name| name == "default"));

    let calls = runner.calls.borrow();
    assert!(calls
        .iter()
        .any(|(program, args)| { program == "tmux" && args == &new_session_args("default") }));
}

#[test]
fn server_run_once_treats_tmux_no_server_as_empty_and_reconciles() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::default()
        .with_response(
            "tailscale",
            status_args(),
            Output {
                stdout:
                    r#"{"BackendState":"Running","Self":{"DNSName":"mac-mini.example.ts.net"}}"#
                        .into(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        )
        .with_response(
            "tmux",
            list_sessions_args(),
            Output {
                stdout: String::new(),
                stderr: "no server running on /tmp/tmux-501/default".into(),
                success: false,
                exit_code: Some(1),
            },
        )
        .with_response(
            "tmux",
            new_session_args("default"),
            Output {
                stdout: String::new(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        );

    store
        .save_config(&Config {
            role: Role::Server,
            server: Some(ServerConfig {
                host_label: "mac-mini".into(),
                default_session: "default".into(),
                boot_sessions: vec!["default".into()],
                tailscale_dns: Some("mac-mini.example.ts.net".into()),
            }),
            client: None,
            session: SessionConfig { auto_attach: true },
        })
        .unwrap();

    eternalmac::daemon::server::run_once(&paths, &store, &runner).unwrap();

    let state = store.load_state().unwrap();
    assert!(state.healthy);
    assert!(state.default_session_present);
    assert_eq!(state.known_sessions, vec!["default"]);
    assert!(state
        .summary
        .contains("reconciled missing default session 'default'"));

    let calls = runner.calls.borrow();
    assert!(calls
        .iter()
        .any(|(program, args)| { program == "tmux" && args == &new_session_args("default") }));
}

#[test]
fn client_run_once_marks_transient_or_failed_sync_as_degraded() {
    for diagnostic in [
        "Status: reconnecting",
        "Scan problems: 1\nStatus: Watching for changes",
        "Transition problems: 2\nStatus: Watching for changes",
        "Conflicts: 1\nStatus: Watching for changes",
        "Last error: permission denied\nStatus: Watching for changes",
    ] {
        let tempdir = tempfile::tempdir().unwrap();
        let paths = Paths::new(tempdir.path().to_path_buf());
        let store = Store::new(paths.clone());
        let runner = FakeRunner::default()
        .with_response(
            "tailscale",
            status_args(),
            Output {
                stdout:
                    r#"{"BackendState":"Running","Self":{"DNSName":"mac-mini.example.ts.net"}}"#
                        .into(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        )
        .with_response(
            "mutagen",
            list_args(),
            Output {
                stdout: format!("Name: project\nIdentifier: sync_project\nLabels: None\nAlpha:\n    URL: /Users/me/project\n    Connection state: Connected\nBeta:\n    URL: mac-mini.example.ts.net:~/project\n    Connection state: Connected\n{diagnostic}\n"),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        );

        store
            .save_config(&Config {
                role: Role::Client,
                server: None,
                client: Some(ClientConfig {
                    cached_roots: vec![],
                    paired_server: "mac-mini.example.ts.net".into(),
                    server_ssh_user: None,
                    server_etterminal_path: None,
                    pinned: vec![],
                    sync_pairs: vec![SyncPairConfig {
                        name: "project".into(),
                        local: "/Users/me/project".into(),
                        remote: "mac-mini.example.ts.net:~/project".into(),
                        mode: "two-way-resolved".into(),
                        ignore_paths: vec![],
                        kind: None,
                        label: None,
                    }],
                }),
                session: SessionConfig { auto_attach: true },
            })
            .unwrap();

        eternalmac::daemon::client::run_once(&paths, &store, &runner).unwrap();

        let state = store.load_state().unwrap();
        assert!(!state.healthy);
        assert_eq!(state.syncs.len(), 1);
        assert_eq!(state.syncs[0].name, "project");
        assert_eq!(state.syncs[0].status, "degraded");
        assert_eq!(state.summary, "client daemon degraded");
    }
}
