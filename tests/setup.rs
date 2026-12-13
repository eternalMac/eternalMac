use std::cell::RefCell;
use std::fs;

use anyhow::Result;
use eternalmac::app::paths::Paths;
use eternalmac::config::store::Store;
use eternalmac::process::runner::{Output, Runner};
use eternalmac::setup::client::{apply_client_setup, ClientSetupInput, SyncRootInput};
use eternalmac::setup::server::apply_server_setup;
use eternalmac::sync::cached::CachedRoot;
use eternalmac::tooling::ssh::et_server_probe_args;

#[derive(Debug, Clone)]
struct Stub {
    program: String,
    args: Vec<String>,
    output: Output,
}

#[derive(Default)]
struct FakeRunner {
    calls: RefCell<Vec<(String, Vec<String>)>>,
    stubs: Vec<Stub>,
}

impl FakeRunner {
    fn with_stubs(stubs: Vec<Stub>) -> Self {
        Self {
            calls: RefCell::new(vec![]),
            stubs,
        }
    }

    fn with_failure(program: &str, args: Vec<String>, stderr: &str) -> Self {
        Self::with_stubs(vec![Stub {
            program: program.to_string(),
            args,
            output: Output {
                stdout: String::new(),
                stderr: stderr.to_string(),
                success: false,
                exit_code: Some(1),
            },
        }])
    }
}

fn call_index(calls: &[(String, Vec<String>)], program: &str, args: &[String]) -> Option<usize> {
    calls.iter().position(|(called_program, called_args)| {
        called_program == program && called_args.as_slice() == args
    })
}

fn is_dependency_probe(program: &str, args: &[String]) -> bool {
    if program == "brew"
        && args.first().map(String::as_str) == Some("list")
        && args.get(1).map(String::as_str) == Some("--formula")
    {
        return true;
    }

    program == "sh"
        && args.first().map(String::as_str) == Some("-c")
        && args.get(1).is_some_and(|script| {
            script.starts_with("command -v ")
                || script == "test -x /Applications/Tailscale.app/Contents/MacOS/Tailscale"
        })
}

impl Runner for FakeRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<Output> {
        self.calls
            .borrow_mut()
            .push((program.to_string(), args.to_vec()));

        if let Some(stub) = self
            .stubs
            .iter()
            .find(|stub| stub.program == program && stub.args == args)
        {
            return Ok(stub.output.clone());
        }

        if is_dependency_probe(program, args) {
            return Ok(Output {
                stdout: String::new(),
                stderr: String::new(),
                success: false,
                exit_code: Some(1),
            });
        }

        let stdout = match (program, args.first().map(String::as_str)) {
            ("tailscale", Some("status")) => {
                r#"{"BackendState":"Running","Self":{"DNSName":"mac-mini.example.ts.net"}}"#
                    .to_string()
            }
            ("ssh", _) if args.last().is_some_and(|arg| arg.contains("etterminal")) => {
                "__ETERNALMAC_ETTERMINAL__:/opt/homebrew/bin/etterminal\n".to_string()
            }
            _ => String::new(),
        };

        Ok(Output {
            stdout,
            stderr: String::new(),
            success: true,
            exit_code: Some(0),
        })
    }
}

#[test]
fn server_setup_writes_config_state_launch_agent_and_bootstrap_session() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::default();

    let summary = apply_server_setup(&paths, &store, &runner, "mac-mini".into()).unwrap();

    let config = store.load_config().unwrap();
    assert!(matches!(
        config.role,
        eternalmac::model::config::Role::Server
    ));
    assert_eq!(config.server.as_ref().unwrap().host_label, "mac-mini");
    assert_eq!(
        config.server.as_ref().unwrap().tailscale_dns.as_deref(),
        Some("mac-mini.example.ts.net")
    );

    let state = store.load_state().unwrap();
    assert_eq!(
        state.tailscale_dns.as_deref(),
        Some("mac-mini.example.ts.net")
    );
    assert!(state.tailscale_ok);
    assert!(state.server_reachable);
    assert!(!state.healthy);
    assert_eq!(
        state.summary,
        "server setup complete; runtime health pending"
    );
    assert!(!state.daemon_healthy);
    assert_eq!(state.known_sessions, vec!["default"]);
    assert!(state.default_session_present);

    assert!(paths.server_plist.exists());
    let server_plist = fs::read_to_string(&paths.server_plist).unwrap();
    assert!(server_plist.contains(
        std::env::current_exe()
            .unwrap()
            .display()
            .to_string()
            .as_str()
    ));
    assert!(server_plist.contains("<key>EnvironmentVariables</key>"));
    assert!(server_plist.contains("<key>PATH</key>"));
    assert!(server_plist.contains(
        "<string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>"
    ));
    assert_eq!(summary.dns_name, "mac-mini.example.ts.net");
    assert_eq!(summary.default_session, "default");

    let calls = runner.calls.borrow();
    assert!(calls.iter().any(|(program, args)| {
        program == "brew" && args == &vec!["tap".to_string(), "mutagen-io/mutagen".to_string()]
    }));
    assert!(calls.iter().any(|(program, args)| {
        program == "brew"
            && args
                == &vec![
                    "install".to_string(),
                    "et".to_string(),
                    "tmux".to_string(),
                    "mutagen-io/mutagen/mutagen".to_string(),
                ]
    }));
    assert!(calls.iter().any(|(program, args)| {
        program == "brew"
            && args
                == &vec![
                    "install".to_string(),
                    "--cask".to_string(),
                    "tailscale-app".to_string(),
                ]
    }));
    assert!(calls.iter().any(|(program, args)| {
        program == "tailscale" && args == &vec!["status".to_string(), "--json".to_string()]
    }));
    assert!(calls.iter().any(|(program, args)| {
        program == "sudo"
            && args
                == &vec![
                    "brew".to_string(),
                    "services".to_string(),
                    "start".to_string(),
                    "et".to_string(),
                ]
    }));
    assert!(calls.iter().any(|(program, args)| {
        program == "sh"
            && args == &et_server_probe_args()
            && args.join(" ").contains("localhost 2022")
    }));
    assert!(calls.iter().any(|(program, args)| {
        program == "tmux"
            && args
                == &vec![
                    "new-session".to_string(),
                    "-d".to_string(),
                    "-s".to_string(),
                    "default".to_string(),
                ]
    }));
    assert!(calls.iter().any(|(program, args)| {
        program == "launchctl"
            && args
                == &vec![
                    "unload".to_string(),
                    "-w".to_string(),
                    paths.client_plist.display().to_string(),
                ]
    }));
    assert!(calls.iter().any(|(program, args)| {
        program == "launchctl"
            && args
                == &vec![
                    "load".to_string(),
                    "-w".to_string(),
                    paths.server_plist.display().to_string(),
                ]
    }));

    let tmux_args = vec![
        "new-session".to_string(),
        "-d".to_string(),
        "-s".to_string(),
        "default".to_string(),
    ];
    let brew_tap_args = vec!["tap".to_string(), "mutagen-io/mutagen".to_string()];
    let brew_install_args = vec![
        "install".to_string(),
        "et".to_string(),
        "tmux".to_string(),
        "mutagen-io/mutagen/mutagen".to_string(),
    ];
    let unload_client_args = vec![
        "unload".to_string(),
        "-w".to_string(),
        paths.client_plist.display().to_string(),
    ];
    let launchctl_args = vec![
        "load".to_string(),
        "-w".to_string(),
        paths.server_plist.display().to_string(),
    ];
    let brew_tap_index = call_index(&calls, "brew", &brew_tap_args).unwrap();
    let brew_install_index = call_index(&calls, "brew", &brew_install_args).unwrap();
    let brew_services_args = vec![
        "brew".to_string(),
        "services".to_string(),
        "start".to_string(),
        "et".to_string(),
    ];
    let et_port_args = et_server_probe_args();
    let tmux_index = call_index(&calls, "tmux", &tmux_args).unwrap();
    let unload_index = call_index(&calls, "launchctl", &unload_client_args).unwrap();
    let launchctl_index = call_index(&calls, "launchctl", &launchctl_args).unwrap();
    let brew_services_index = call_index(&calls, "sudo", &brew_services_args).unwrap();
    let et_port_index = call_index(&calls, "sh", &et_port_args).unwrap();
    assert!(brew_tap_index < brew_install_index);
    assert!(brew_install_index < brew_services_index);
    assert!(brew_services_index < et_port_index);
    assert!(et_port_index < tmux_index);
    assert!(unload_index < launchctl_index);
    assert!(tmux_index < launchctl_index);
}

#[test]
fn client_setup_rejects_duplicate_or_blank_roots_before_ssh_and_persistence() {
    for invalid_name in ["project", "", "   "] {
        let temporary = tempfile::tempdir().unwrap();
        let paths = Paths::new(temporary.path().to_path_buf());
        let store = Store::new(paths.clone());
        let runner = FakeRunner::default();
        let root = SyncRootInput {
            name: "project".into(),
            local: "/Users/me/project".into(),
            remote: "devuser@mac-mini:~/project".into(),
            ignore_paths: vec![],
            kind: None,
            label: None,
        };
        let mut other = root.clone();
        other.name = invalid_name.into();
        assert!(apply_client_setup(
            &paths,
            &store,
            &runner,
            ClientSetupInput {
                paired_server: "mac-mini".into(),
                server_ssh_user: "devuser".into(),
                sync_roots: vec![root, other],
            }
        )
        .is_err());
        assert!(!paths.config_file.exists());
        assert!(!paths.state_file.exists());
        assert!(!paths.ssh_config_file.exists());
        assert!(!runner
            .calls
            .borrow()
            .iter()
            .any(|(program, _)| matches!(program.as_str(), "ssh" | "nc" | "mutagen")));
    }
}

#[test]
fn client_setup_rejects_two_names_for_the_same_endpoint_pair() {
    let temporary = tempfile::tempdir().unwrap();
    let paths = Paths::new(temporary.path().to_path_buf());
    let store = Store::new(paths.clone());
    let roots = ["one", "two"]
        .into_iter()
        .map(|name| SyncRootInput {
            name: name.into(),
            local: "/Users/me/project".into(),
            remote: "mac-mini:~/project".into(),
            ignore_paths: vec![],
            kind: None,
            label: None,
        })
        .collect();
    let runner = FakeRunner::default();
    let error = apply_client_setup(
        &paths,
        &store,
        &runner,
        ClientSetupInput {
            paired_server: "mac-mini".into(),
            server_ssh_user: "devuser".into(),
            sync_roots: roots,
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("endpoints"));
    assert!(!paths.config_file.exists());
    assert!(!paths.ssh_dir.exists());
}

#[test]
fn client_setup_stops_at_preflight_when_tailscale_is_not_running() {
    for backend in ["NeedsLogin", "Stopped", "Starting"] {
        let temporary = tempfile::tempdir().unwrap();
        let paths = Paths::new(temporary.path().to_path_buf());
        let store = Store::new(paths.clone());
        let runner = FakeRunner::with_stubs(vec![Stub {
            program: "tailscale".into(),
            args: vec!["status".into(), "--json".into()],
            output: Output {
                stdout: format!(r#"{{"BackendState":"{backend}"}}"#),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        }]);
        let error = apply_client_setup(
            &paths,
            &store,
            &runner,
            ClientSetupInput {
                paired_server: "mac-mini".into(),
                server_ssh_user: "devuser".into(),
                sync_roots: vec![],
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains(backend));
        assert!(error.to_string().contains("Tailscale"));
        assert!(!paths.ssh_dir.exists());
        assert!(!paths.config_file.exists());
        assert!(!runner
            .calls
            .borrow()
            .iter()
            .any(|(program, _)| matches!(program.as_str(), "nc" | "ssh" | "launchctl")));
    }
}

#[test]
fn client_setup_ignores_banners_when_discovering_the_remote_terminal() {
    for (stdout, accepted) in [
        ("Welcome to the server\n__ETERNALMAC_ETTERMINAL__:/opt/homebrew/bin/etterminal\nGoodbye\n", true),
        ("Welcome to the server\n", false),
        ("__ETERNALMAC_ETTERMINAL__:relative/path\n", false),
        ("__ETERNALMAC_ETTERMINAL__:/first\n__ETERNALMAC_ETTERMINAL__:/second\n", false),
    ] {
        let temporary = tempfile::tempdir().unwrap();
        let paths = Paths::new(temporary.path().to_path_buf());
        let store = Store::new(paths.clone());
        let runner = FakeRunner::with_stubs(vec![Stub {
            program: "ssh".into(),
            args: eternalmac::tooling::ssh::etterminal_path_probe_args("mac-mini"),
            output: Output { stdout: stdout.into(), stderr: String::new(), success: true, exit_code: Some(0) },
        }]);
        let result = apply_client_setup(&paths, &store, &runner, ClientSetupInput {
            paired_server: "mac-mini".into(), server_ssh_user: "devuser".into(), sync_roots: vec![],
        });
        assert_eq!(result.is_ok(), accepted, "{stdout:?}");
        if accepted {
            assert_eq!(store.load_config().unwrap().client.unwrap().server_etterminal_path.as_deref(), Some("/opt/homebrew/bin/etterminal"));
        } else {
            assert!(!paths.config_file.exists());
        }
    }
}

#[test]
fn managed_ssh_configuration_does_not_embed_special_home_directory_characters() {
    let temporary = tempfile::tempdir().unwrap();
    let paths = Paths::new(temporary.path().join("home${UNSET}\nwith spaces"));
    let store = Store::new(paths.clone());
    apply_client_setup(
        &paths,
        &store,
        &FakeRunner::default(),
        ClientSetupInput {
            paired_server: "mac-mini".into(),
            server_ssh_user: "devuser".into(),
            sync_roots: vec![],
        },
    )
    .unwrap();
    let ssh = fs::read_to_string(&paths.ssh_config_file).unwrap();
    assert!(ssh.contains("IdentityFile \"~/.ssh/eternalmac_devuser_mac_mini_ed25519\""));
    assert!(!ssh.contains("UNSET"));
    assert!(paths
        .ssh_dir
        .join("eternalmac_devuser_mac_mini_ed25519")
        .exists());
}

#[test]
fn setup_reloads_an_existing_agent_for_each_role() {
    for server in [true, false] {
        let temporary = tempfile::tempdir().unwrap();
        let paths = Paths::new(temporary.path().to_path_buf());
        let store = Store::new(paths.clone());
        let runner = FakeRunner::default();
        for _ in 0..2 {
            if server {
                apply_server_setup(&paths, &store, &runner, "mac-mini".into()).unwrap();
            } else {
                apply_client_setup(
                    &paths,
                    &store,
                    &runner,
                    ClientSetupInput {
                        paired_server: "mac-mini".into(),
                        server_ssh_user: "devuser".into(),
                        sync_roots: vec![],
                    },
                )
                .unwrap();
            }
        }
        let plist = if server {
            &paths.server_plist
        } else {
            &paths.client_plist
        };
        let calls = runner.calls.borrow();
        let actions: Vec<_> = calls
            .iter()
            .filter(|(program, args)| {
                program == "launchctl" && args.last() == Some(&plist.display().to_string())
            })
            .map(|(_, args)| args[0].as_str())
            .collect();
        assert_eq!(actions, vec!["load", "unload", "load"]);
    }
}

#[test]
fn server_setup_retry_preserves_default_pins_and_preferences() {
    let temporary = tempfile::tempdir().unwrap();
    let paths = Paths::new(temporary.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::default();
    apply_server_setup(&paths, &store, &runner, "my-server".into()).unwrap();
    let mut config = store.load_config().unwrap();
    let server = config.server.as_mut().unwrap();
    server.default_session = "workspace".into();
    server.boot_sessions = vec!["workspace".into(), "nightly".into()];
    config.session.auto_attach = false;
    store.save_config(&config).unwrap();

    let summary = apply_server_setup(&paths, &store, &runner, "mac-mini".into()).unwrap();
    let saved = store.load_config().unwrap();
    assert_eq!(summary.default_session, "workspace");
    assert!(!saved.session.auto_attach);
    let server = saved.server.unwrap();
    assert_eq!(server.host_label, "my-server");
    assert_eq!(server.boot_sessions, vec!["workspace", "nightly"]);
}

#[test]
fn client_setup_retry_preserves_omitted_syncs_and_rejects_changed_configuration() {
    let temporary = tempfile::tempdir().unwrap();
    let paths = Paths::new(temporary.path().to_path_buf());
    let store = Store::new(paths.clone());
    let root = SyncRootInput {
        name: "project".into(),
        local: "/Users/me/project".into(),
        remote: "devuser@mac-mini:~/project".into(),
        ignore_paths: vec![".env".into()],
        kind: None,
        label: None,
    };
    let runner = FakeRunner::default();
    let input = ClientSetupInput {
        paired_server: "mac-mini".into(),
        server_ssh_user: "devuser".into(),
        sync_roots: vec![root.clone()],
    };
    apply_client_setup(&paths, &store, &runner, input.clone()).unwrap();
    let mut config = store.load_config().unwrap();
    config.client.as_mut().unwrap().pinned = vec!["nightly".into()];
    config.session.auto_attach = false;
    store.save_config(&config).unwrap();
    let mut retry = input.clone();
    retry.sync_roots.clear();
    apply_client_setup(&paths, &store, &runner, retry).unwrap();
    let saved = store.load_config().unwrap();
    assert!(!saved.session.auto_attach);
    assert_eq!(saved.client.as_ref().unwrap().pinned, vec!["nightly"]);
    assert_eq!(saved.client.as_ref().unwrap().sync_pairs.len(), 1);
    assert_eq!(
        saved.client.as_ref().unwrap().sync_pairs[0].ignore_paths,
        vec![".env"]
    );
    let before = fs::read(&paths.config_file).unwrap();
    let state_before = fs::read(&paths.state_file).unwrap();
    let mut conflict = input;
    conflict.sync_roots[0].ignore_paths.clear();
    assert!(apply_client_setup(&paths, &store, &runner, conflict).is_err());
    assert_eq!(fs::read(&paths.config_file).unwrap(), before);
    assert_eq!(fs::read(&paths.state_file).unwrap(), state_before);
}

#[test]
fn setup_preserves_unreadable_configuration_instead_of_resetting_it() {
    for server in [true, false] {
        let temporary = tempfile::tempdir().unwrap();
        let paths = Paths::new(temporary.path().to_path_buf());
        let store = Store::new(paths.clone());
        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::write(&paths.config_file, "invalid TOML [").unwrap();
        let runner = FakeRunner::default();
        let failed = if server {
            apply_server_setup(&paths, &store, &runner, "mac-mini".into()).is_err()
        } else {
            apply_client_setup(
                &paths,
                &store,
                &runner,
                ClientSetupInput {
                    paired_server: "mac-mini".into(),
                    server_ssh_user: "devuser".into(),
                    sync_roots: vec![],
                },
            )
            .is_err()
        };
        assert!(failed);
        assert_eq!(
            fs::read_to_string(&paths.config_file).unwrap(),
            "invalid TOML ["
        );
        assert!(!paths.ssh_dir.exists());
        assert!(!paths.state_file.exists());
    }
}

fn cached_client(paths: &Paths, store: &Store) -> ClientSetupInput {
    let input = ClientSetupInput {
        paired_server: "mac-mini".into(),
        server_ssh_user: "devuser".into(),
        sync_roots: vec![],
    };
    apply_client_setup(paths, store, &FakeRunner::default(), input.clone()).unwrap();
    let mut config = store.load_config().unwrap();
    config
        .client
        .as_mut()
        .unwrap()
        .cached_roots
        .push(CachedRoot {
            name: "repo".into(),
            local: paths.home_dir.join("mount").display().to_string(),
            remote: "devuser@mac-mini:~/repo".into(),
            policy: Default::default(),
            enabled: false,
        });
    store.save_config(&config).unwrap();
    input
}

#[test]
fn setup_preserves_stopped_cached_roots_without_creating_replicas() {
    let temp = tempfile::tempdir().unwrap();
    let paths = Paths::new(temp.path().to_owned());
    let store = Store::new(paths.clone());
    let input = cached_client(&paths, &store);
    let before = fs::read(&paths.config_file).unwrap();
    let runner = FakeRunner::default();
    let summary = apply_client_setup(&paths, &store, &runner, input).unwrap();
    assert_eq!(summary.sync_names, ["repo"]);
    assert_eq!(fs::read(&paths.config_file).unwrap(), before);
    let state = store.load_state().unwrap();
    assert_eq!(state.syncs.len(), 1);
    assert_eq!(state.syncs[0].mode, "cached");
    assert_eq!(state.syncs[0].status, "stopped");
    assert!(!runner
        .calls
        .borrow()
        .iter()
        .any(|(program, _)| { matches!(program.as_str(), "rclone" | "mutagen") }));
}

#[test]
fn setup_keeps_cached_roots_out_of_replica_reconciliation() {
    let temp = tempfile::tempdir().unwrap();
    let paths = Paths::new(temp.path().to_owned());
    let store = Store::new(paths.clone());
    let mut input = cached_client(&paths, &store);
    let mut config = store.load_config().unwrap();
    config.client.as_mut().unwrap().cached_roots[0].enabled = true;
    store.save_config(&config).unwrap();
    input.sync_roots.push(SyncRootInput {
        name: "docs".into(),
        local: "~/docs".into(),
        remote: "devuser@mac-mini:~/docs".into(),
        ignore_paths: vec![],
        kind: None,
        label: None,
    });
    let runner = FakeRunner::default();
    let summary = apply_client_setup(&paths, &store, &runner, input.clone()).unwrap();
    assert_eq!(summary.sync_names, ["docs", "repo"]);
    let state = store.load_state().unwrap();
    assert_eq!(state.syncs[0].status, "created");
    assert_eq!(state.syncs[1].status, "pending");
    let calls = runner.calls.borrow();
    let creates = calls
        .iter()
        .filter(|(program, args)| {
            program == "mutagen" && args.get(1).is_some_and(|arg| arg == "create")
        })
        .collect::<Vec<_>>();
    assert_eq!(creates.len(), 1);
    assert!(creates[0].1.contains(&"docs".into()));
    // A saved replica can come into conflict between setup runs.
    let mut config = store.load_config().unwrap();
    let client = config.client.as_mut().unwrap();
    assert!(client.cached_roots[0].enabled);
    client.sync_pairs[0].local = "~/mount/nested".into();
    store.save_config(&config).unwrap();
    input.sync_roots.clear();
    let runner = FakeRunner::default();
    assert!(apply_client_setup(&paths, &store, &runner, input).is_err());
    assert!(!runner
        .calls
        .borrow()
        .iter()
        .any(|(program, _)| program == "mutagen"));
}

#[test]
fn setup_cannot_drop_or_retarget_cached_roots() {
    let temp = tempfile::tempdir().unwrap();
    let paths = Paths::new(temp.path().to_owned());
    let store = Store::new(paths.clone());
    let input = cached_client(&paths, &store);
    let before = fs::read(&paths.config_file).unwrap();
    let runner = FakeRunner::default();
    for (host, user) in [("other", "devuser"), ("mac-mini", "other")] {
        let error = apply_client_setup(
            &paths,
            &store,
            &runner,
            ClientSetupInput {
                paired_server: host.into(),
                server_ssh_user: user.into(),
                ..input.clone()
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("cached"));
    }
    let error = apply_server_setup(&paths, &store, &runner, "mac-mini".into()).unwrap_err();
    assert!(error.to_string().contains("cached"));
    assert_eq!(fs::read(&paths.config_file).unwrap(), before);

    // Reject a cached endpoint that no longer agrees with the saved pairing.
    let mut config = store.load_config().unwrap();
    config.client.as_mut().unwrap().cached_roots[0].remote = "devuser@other:~/repo".into();
    store.save_config(&config).unwrap();
    let before = fs::read(&paths.config_file).unwrap();
    assert!(apply_client_setup(&paths, &store, &runner, input).is_err());
    assert_eq!(fs::read(&paths.config_file).unwrap(), before);
    assert!(!runner.calls.borrow().iter().any(|(program, _)| {
        matches!(
            program.as_str(),
            "ssh" | "nc" | "mutagen" | "sudo" | "launchctl"
        )
    }));
}

#[test]
fn setup_rejects_cached_conflicts_including_dotsync_before_changing_ssh_or_config() {
    let temp = tempfile::tempdir().unwrap();
    let paths = Paths::new(temp.path().to_owned());
    let store = Store::new(paths.clone());
    let input = cached_client(&paths, &store);
    let before = fs::read(&paths.config_file).unwrap();
    let runner = FakeRunner::default();
    for (name, local, remote, kind) in [
        ("repo", "~/other", "~/other", None),
        ("dot", "~/mount/.claude", "~/.claude", Some("dotsync")),
        ("sub", "~/other", "~/repo/subtree", None),
    ] {
        let mut request = input.clone();
        request.sync_roots.push(SyncRootInput {
            name: name.into(),
            local: local.into(),
            remote: format!("devuser@mac-mini:{remote}"),
            ignore_paths: vec![],
            kind: kind.map(String::from),
            label: None,
        });
        assert!(
            apply_client_setup(&paths, &store, &runner, request).is_err(),
            "{name}"
        );
    }
    assert_eq!(fs::read(&paths.config_file).unwrap(), before);
    assert!(!runner.calls.borrow().iter().any(|(program, _)| {
        matches!(program.as_str(), "ssh" | "nc" | "mutagen" | "launchctl")
    }));
}

#[test]
fn setup_does_not_relocate_omitted_legacy_relative_sync_roots() {
    let temporary = tempfile::tempdir().unwrap();
    let paths = Paths::new(temporary.path().to_path_buf());
    let store = Store::new(paths.clone());
    let input = ClientSetupInput {
        paired_server: "mac-mini".into(),
        server_ssh_user: "devuser".into(),
        sync_roots: vec![],
    };
    apply_client_setup(&paths, &store, &FakeRunner::default(), input.clone()).unwrap();
    let mut config = store.load_config().unwrap();
    config
        .client
        .as_mut()
        .unwrap()
        .sync_pairs
        .push(eternalmac::model::config::SyncPairConfig {
            name: "legacy".into(),
            local: "project".into(),
            remote: "mac-mini:~/project".into(),
            mode: "two-way-resolved".into(),
            ignore_paths: vec![],
            kind: None,
            label: None,
        });
    store.save_config(&config).unwrap();
    let before = fs::read(&paths.config_file).unwrap();
    let runner = FakeRunner::default();
    let error = apply_client_setup(&paths, &store, &runner, input).unwrap_err();
    assert!(error.to_string().contains("legacy"));
    assert!(error.to_string().contains("absolute"));
    assert_eq!(fs::read(&paths.config_file).unwrap(), before);
    assert!(!runner
        .calls
        .borrow()
        .iter()
        .any(|(program, _)| program == "mutagen"));
}

#[test]
fn client_setup_live_conflict_preserves_config_and_does_not_create_earlier_roots() {
    let temporary = tempfile::tempdir().unwrap();
    let paths = Paths::new(temporary.path().to_path_buf());
    let store = Store::new(paths.clone());
    let mut input = ClientSetupInput {
        paired_server: "mac-mini".into(),
        server_ssh_user: "devuser".into(),
        sync_roots: vec![],
    };
    apply_client_setup(&paths, &store, &FakeRunner::default(), input.clone()).unwrap();
    let before = fs::read(&paths.config_file).unwrap();
    let state_before = fs::read(&paths.state_file).unwrap();
    for name in ["first", "conflict"] {
        input.sync_roots.push(SyncRootInput {
            name: name.into(),
            local: format!("/Users/me/{name}"),
            remote: format!("mac-mini:~/{name}"),
            ignore_paths: vec![],
            kind: None,
            label: None,
        });
    }
    let runner = FakeRunner::with_stubs(vec![Stub {
        program: "mutagen".into(),
        args: vec!["sync".into(), "list".into()],
        output: Output {
            stdout: "Name: conflict\nAlpha:\n URL: /different\nBeta:\n URL: mac-mini:~/different\n"
                .into(),
            stderr: String::new(),
            success: true,
            exit_code: Some(0),
        },
    }]);
    assert!(apply_client_setup(&paths, &store, &runner, input).is_err());
    assert_eq!(fs::read(&paths.config_file).unwrap(), before);
    assert_eq!(fs::read(&paths.state_file).unwrap(), state_before);
    assert!(!runner
        .calls
        .borrow()
        .iter()
        .any(|(program, args)| program == "mutagen"
            && args.get(1).map(String::as_str) == Some("create")));
}

#[test]
fn setup_does_not_load_a_new_agent_when_unloading_the_existing_one_fails() {
    let temporary = tempfile::tempdir().unwrap();
    let paths = Paths::new(temporary.path().to_path_buf());
    let store = Store::new(paths.clone());
    fs::create_dir_all(&paths.launch_agents_dir).unwrap();
    fs::write(&paths.server_plist, "previous definition").unwrap();
    let runner = FakeRunner::with_failure(
        "launchctl",
        vec![
            "unload".into(),
            "-w".into(),
            paths.server_plist.display().to_string(),
        ],
        "permission denied",
    );
    assert!(apply_server_setup(&paths, &store, &runner, "mac-mini".into()).is_err());
    assert!(!runner
        .calls
        .borrow()
        .iter()
        .any(|(program, args)| program == "launchctl" && args[0] == "load"));
    assert_eq!(
        fs::read_to_string(&paths.server_plist).unwrap(),
        "previous definition"
    );
}

#[test]
fn server_setup_installs_only_missing_dependencies() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::with_stubs(vec![
        Stub {
            program: "brew".to_string(),
            args: vec![
                "list".to_string(),
                "--formula".to_string(),
                "et".to_string(),
            ],
            output: Output {
                stdout: String::new(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        },
        Stub {
            program: "sh".to_string(),
            args: vec![
                "-c".to_string(),
                "command -v mutagen >/dev/null 2>&1".to_string(),
            ],
            output: Output {
                stdout: String::new(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        },
        Stub {
            program: "sh".to_string(),
            args: vec![
                "-c".to_string(),
                "test -x /Applications/Tailscale.app/Contents/MacOS/Tailscale".to_string(),
            ],
            output: Output {
                stdout: String::new(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        },
    ]);

    apply_server_setup(&paths, &store, &runner, "mac-mini".into()).unwrap();

    let calls = runner.calls.borrow();
    assert!(!calls.iter().any(|(program, args)| {
        program == "brew"
            && args.first().map(String::as_str) == Some("install")
            && args.iter().any(|arg| arg == "mutagen-io/mutagen/mutagen")
    }));
    assert!(!calls.iter().any(|(program, args)| {
        program == "brew"
            && args
                == &vec![
                    "install".to_string(),
                    "--cask".to_string(),
                    "tailscale-app".to_string(),
                ]
    }));
    assert!(calls.iter().any(|(program, args)| {
        program == "brew" && args == &vec!["install".to_string(), "tmux".to_string()]
    }));
}

#[test]
fn server_setup_errors_when_tailscale_dns_is_unavailable() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::with_stubs(vec![Stub {
        program: "tailscale".to_string(),
        args: vec!["status".to_string(), "--json".to_string()],
        output: Output {
            stdout: r#"{"BackendState":"Running","Self":{}}"#.to_string(),
            stderr: String::new(),
            success: true,
            exit_code: Some(0),
        },
    }]);

    let err = apply_server_setup(&paths, &store, &runner, "mac-mini".into()).unwrap_err();
    let err_text = err.to_string();
    assert!(err_text.contains("tailscale"));
    assert!(err_text.contains("dns"));

    assert!(!paths.config_file.exists());
    assert!(!paths.state_file.exists());

    let calls = runner.calls.borrow();
    assert!(!calls.iter().any(|(program, _)| program == "tmux"));
    assert!(!calls.iter().any(|(program, _)| program == "launchctl"));
}

#[test]
fn server_setup_errors_when_remote_login_is_unavailable() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::with_failure(
        "nc",
        vec![
            "-G".to_string(),
            "5".to_string(),
            "-z".to_string(),
            "localhost".to_string(),
            "22".to_string(),
        ],
        "connection refused",
    );

    let err = apply_server_setup(&paths, &store, &runner, "mac-mini".into()).unwrap_err();
    let err_text = err.to_string();
    assert!(err_text.contains("Remote Login"));
    assert!(err_text.contains("connection refused"));

    assert!(!paths.config_file.exists());
    assert!(!paths.state_file.exists());

    let calls = runner.calls.borrow();
    assert!(!calls.iter().any(|(program, _)| program == "tmux"));
    assert!(!calls.iter().any(|(program, _)| program == "launchctl"));
}

#[test]
fn server_setup_errors_when_et_service_start_fails() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::with_failure(
        "sudo",
        vec![
            "brew".to_string(),
            "services".to_string(),
            "start".to_string(),
            "et".to_string(),
        ],
        "service failed",
    );

    let err = apply_server_setup(&paths, &store, &runner, "mac-mini".into()).unwrap_err();
    let err_text = err.to_string();
    assert!(err_text.contains("sudo"));
    assert!(err_text.contains("brew"));
    assert!(err_text.contains("services"));
    assert!(err_text.contains("service failed"));

    assert!(!paths.config_file.exists());
    assert!(!paths.state_file.exists());

    let calls = runner.calls.borrow();
    assert!(!calls.iter().any(|(program, _)| program == "tmux"));
    assert!(!calls.iter().any(|(program, _)| program == "launchctl"));
}

#[test]
fn server_setup_errors_when_et_server_port_is_unavailable_after_service_start() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::with_failure("sh", et_server_probe_args(), "connection refused");

    let err = apply_server_setup(&paths, &store, &runner, "mac-mini".into()).unwrap_err();
    let err_text = err.to_string();
    assert!(err_text.contains("Eternal Terminal"));
    assert!(err_text.contains("port 2022"));
    assert!(err_text.contains("connection refused"));

    assert!(!paths.config_file.exists());
    assert!(!paths.state_file.exists());

    let calls = runner.calls.borrow();
    assert!(!calls.iter().any(|(program, _)| program == "tmux"));
    assert!(!calls.iter().any(|(program, _)| program == "launchctl"));
}

#[test]
fn server_setup_skips_bootstrap_when_default_session_already_exists() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::with_stubs(vec![Stub {
        program: "tmux".to_string(),
        args: vec![
            "list-sessions".to_string(),
            "-F".to_string(),
            "#S".to_string(),
        ],
        output: Output {
            stdout: "default\npairing\n".to_string(),
            stderr: String::new(),
            success: true,
            exit_code: Some(0),
        },
    }]);

    apply_server_setup(&paths, &store, &runner, "mac-mini".into()).unwrap();

    let calls = runner.calls.borrow();
    assert!(calls.iter().any(|(program, args)| {
        program == "tmux"
            && args
                == &vec![
                    "list-sessions".to_string(),
                    "-F".to_string(),
                    "#S".to_string(),
                ]
    }));
    assert!(!calls.iter().any(|(program, args)| {
        program == "tmux"
            && args
                == &vec![
                    "new-session".to_string(),
                    "-d".to_string(),
                    "-s".to_string(),
                    "default".to_string(),
                ]
    }));
}

#[test]
fn client_setup_persists_sync_pairs_and_creates_mutagen_sessions() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::default();

    let summary = apply_client_setup(
        &paths,
        &store,
        &runner,
        ClientSetupInput {
            paired_server: "mac-mini.example.ts.net".into(),
            server_ssh_user: "devuser".into(),
            sync_roots: vec![SyncRootInput {
                name: "project".into(),
                local: "/Users/me/project".into(),
                remote: "mac-mini.example.ts.net:~/project".into(),
                ignore_paths: vec![],
                kind: None,
                label: None,
            }],
        },
    )
    .unwrap();

    let config = store.load_config().unwrap();
    assert!(matches!(
        config.role,
        eternalmac::model::config::Role::Client
    ));
    assert_eq!(
        config.client.as_ref().unwrap().paired_server,
        "mac-mini.example.ts.net"
    );
    assert_eq!(
        config.client.as_ref().unwrap().server_ssh_user.as_deref(),
        Some("devuser")
    );
    assert_eq!(
        config
            .client
            .as_ref()
            .unwrap()
            .server_etterminal_path
            .as_deref(),
        Some("/opt/homebrew/bin/etterminal")
    );
    assert_eq!(config.client.as_ref().unwrap().sync_pairs.len(), 1);
    assert_eq!(
        config.client.as_ref().unwrap().sync_pairs[0].mode,
        "two-way-resolved"
    );

    let state = store.load_state().unwrap();
    assert!(state.tailscale_ok);
    assert!(!state.server_reachable);
    assert!(!state.healthy);
    assert_eq!(
        state.summary,
        "client setup complete; runtime health pending"
    );
    assert!(!state.daemon_healthy);
    assert_eq!(state.syncs.len(), 1);
    assert_eq!(state.syncs[0].name, "project");
    assert_eq!(state.syncs[0].local, "/Users/me/project");
    assert_eq!(state.syncs[0].remote, "mac-mini.example.ts.net:~/project");
    assert_eq!(state.syncs[0].mode, "two-way-resolved");
    assert_eq!(state.syncs[0].status, "created");

    assert!(paths.client_plist.exists());
    assert!(paths.ssh_config_file.exists());
    assert!(paths
        .ssh_dir
        .join("eternalmac_devuser_mac_mini_example_ts_net_ed25519")
        .exists());
    let ssh_config = fs::read_to_string(&paths.ssh_config_file).unwrap();
    assert!(ssh_config.contains("Host mac-mini.example.ts.net"));
    assert!(ssh_config.contains("User devuser"));
    let client_plist = fs::read_to_string(&paths.client_plist).unwrap();
    assert!(client_plist.contains(
        std::env::current_exe()
            .unwrap()
            .display()
            .to_string()
            .as_str()
    ));
    assert!(client_plist.contains("<key>EnvironmentVariables</key>"));
    assert!(client_plist.contains("<key>PATH</key>"));
    assert!(client_plist.contains(
        "<string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>"
    ));
    assert_eq!(summary.paired_server, "mac-mini.example.ts.net");
    assert_eq!(summary.sync_names, vec!["project"]);

    let calls = runner.calls.borrow();
    assert!(calls.iter().any(|(program, args)| {
        program == "brew" && args == &vec!["tap".to_string(), "mutagen-io/mutagen".to_string()]
    }));
    assert!(calls.iter().any(|(program, args)| {
        program == "brew"
            && args
                == &vec![
                    "install".to_string(),
                    "et".to_string(),
                    "tmux".to_string(),
                    "mutagen-io/mutagen/mutagen".to_string(),
                ]
    }));
    assert!(calls.iter().any(|(program, args)| {
        program == "brew"
            && args
                == &vec![
                    "install".to_string(),
                    "--cask".to_string(),
                    "tailscale-app".to_string(),
                ]
    }));
    assert!(calls.iter().any(|(program, args)| {
        program == "tailscale" && args == &vec!["status".to_string(), "--json".to_string()]
    }));
    assert!(calls.iter().any(|(program, args)| {
        program == "ssh"
            && args
                .last()
                .is_some_and(|arg| arg.contains("command -v etterminal"))
    }));
    assert!(calls.iter().any(|(program, args)| {
        program == "mutagen"
            && args
                == &vec![
                    "sync".to_string(),
                    "create".to_string(),
                    "--name".to_string(),
                    "project".to_string(),
                    "--sync-mode".to_string(),
                    "two-way-resolved".to_string(),
                    "/Users/me/project".to_string(),
                    "mac-mini.example.ts.net:~/project".to_string(),
                ]
    }));
    assert!(calls.iter().any(|(program, args)| {
        program == "launchctl"
            && args
                == &vec![
                    "unload".to_string(),
                    "-w".to_string(),
                    paths.server_plist.display().to_string(),
                ]
    }));
    assert!(calls.iter().any(|(program, args)| {
        program == "launchctl"
            && args
                == &vec![
                    "load".to_string(),
                    "-w".to_string(),
                    paths.client_plist.display().to_string(),
                ]
    }));

    let mutagen_args = vec![
        "sync".to_string(),
        "create".to_string(),
        "--name".to_string(),
        "project".to_string(),
        "--sync-mode".to_string(),
        "two-way-resolved".to_string(),
        "/Users/me/project".to_string(),
        "mac-mini.example.ts.net:~/project".to_string(),
    ];
    let brew_tap_args = vec!["tap".to_string(), "mutagen-io/mutagen".to_string()];
    let brew_install_args = vec![
        "install".to_string(),
        "et".to_string(),
        "tmux".to_string(),
        "mutagen-io/mutagen/mutagen".to_string(),
    ];
    let unload_server_args = vec![
        "unload".to_string(),
        "-w".to_string(),
        paths.server_plist.display().to_string(),
    ];
    let launchctl_args = vec![
        "load".to_string(),
        "-w".to_string(),
        paths.client_plist.display().to_string(),
    ];
    let brew_tap_index = call_index(&calls, "brew", &brew_tap_args).unwrap();
    let brew_install_index = call_index(&calls, "brew", &brew_install_args).unwrap();
    let mutagen_index = call_index(&calls, "mutagen", &mutagen_args).unwrap();
    let unload_index = call_index(&calls, "launchctl", &unload_server_args).unwrap();
    let launchctl_index = call_index(&calls, "launchctl", &launchctl_args).unwrap();
    assert!(brew_tap_index < brew_install_index);
    assert!(unload_index < launchctl_index);
    assert!(mutagen_index < launchctl_index);
}

#[test]
fn client_setup_preserves_dotsync_metadata_and_passes_mutagen_ignores() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::default();

    apply_client_setup(
        &paths,
        &store,
        &runner,
        ClientSetupInput {
            paired_server: "mac-mini.example.ts.net".into(),
            server_ssh_user: "devuser".into(),
            sync_roots: vec![SyncRootInput {
                name: "dotsync-claude".into(),
                local: "/Users/me/.claude".into(),
                remote: "devuser@mac-mini.example.ts.net:~/.claude".into(),
                ignore_paths: vec!["auth.json".into(), ".DS_Store".into()],
                kind: Some("dotsync".into()),
                label: Some("Claude Code".into()),
            }],
        },
    )
    .unwrap();

    let config = store.load_config().unwrap();
    let sync_pair = &config.client.as_ref().unwrap().sync_pairs[0];
    assert_eq!(sync_pair.name, "dotsync-claude");
    assert_eq!(sync_pair.ignore_paths, vec!["auth.json", ".DS_Store"]);
    assert_eq!(sync_pair.kind.as_deref(), Some("dotsync"));
    assert_eq!(sync_pair.label.as_deref(), Some("Claude Code"));

    let state = store.load_state().unwrap();
    let sync_state = &state.syncs[0];
    assert_eq!(sync_state.name, "dotsync-claude");
    assert_eq!(sync_state.ignore_paths, vec!["auth.json", ".DS_Store"]);
    assert_eq!(sync_state.kind.as_deref(), Some("dotsync"));
    assert_eq!(sync_state.label.as_deref(), Some("Claude Code"));

    let calls = runner.calls.borrow();
    assert!(calls.iter().any(|(program, args)| {
        program == "mutagen"
            && args
                == &vec![
                    "sync".to_string(),
                    "create".to_string(),
                    "--name".to_string(),
                    "dotsync-claude".to_string(),
                    "--sync-mode".to_string(),
                    "two-way-resolved".to_string(),
                    "--ignore".to_string(),
                    "auth.json".to_string(),
                    "--ignore".to_string(),
                    ".DS_Store".to_string(),
                    "/Users/me/.claude".to_string(),
                    "devuser@mac-mini.example.ts.net:~/.claude".to_string(),
                ]
    }));
}

#[test]
fn client_setup_errors_when_server_ssh_port_is_unreachable() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::with_failure(
        "nc",
        vec![
            "-G".to_string(),
            "5".to_string(),
            "-z".to_string(),
            "mac-mini.example.ts.net".to_string(),
            "22".to_string(),
        ],
        "connection refused",
    );

    let err = apply_client_setup(
        &paths,
        &store,
        &runner,
        ClientSetupInput {
            paired_server: "mac-mini.example.ts.net".into(),
            server_ssh_user: "devuser".into(),
            sync_roots: vec![SyncRootInput {
                name: "project".into(),
                local: "/Users/me/project".into(),
                remote: "devuser@mac-mini.example.ts.net:~/project".into(),
                ignore_paths: vec![],
                kind: None,
                label: None,
            }],
        },
    )
    .unwrap_err();

    let err_text = err.to_string();
    assert!(err_text.contains("port 22"));
    assert!(err_text.contains("connection refused"));

    assert!(!paths.config_file.exists());
    assert!(!paths.state_file.exists());

    let calls = runner.calls.borrow();
    assert!(!calls.iter().any(|(program, _)| program == "mutagen"));
    assert!(!calls.iter().any(|(program, _)| program == "launchctl"));
}

#[test]
fn client_setup_skips_mutagen_create_when_matching_sync_already_exists() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::with_stubs(vec![Stub {
        program: "mutagen".to_string(),
        args: vec!["sync".to_string(), "list".to_string()],
        output: Output {
            stdout: "Name: project\nIdentifier: sync_123\nLabels: None\nAlpha:\n    URL: /Users/me/project\n    Connection state: Connected\nBeta:\n    URL: mac-mini.example.ts.net:~/project\n    Connection state: Connected\nStatus: Watching for changes\n".to_string(),
            stderr: String::new(),
            success: true,
            exit_code: Some(0),
        },
    }, Stub {
        program: "mutagen".into(),
        args: eternalmac::tooling::mutagen::configuration_args("sync_123"),
        output: Output {
            stdout: r#"[{"identifier":"sync_123","mode":"two-way-resolved","ignore":{}}]"#.into(),
            stderr: String::new(), success: true, exit_code: Some(0),
        },
    }]);

    let summary = apply_client_setup(
        &paths,
        &store,
        &runner,
        ClientSetupInput {
            paired_server: "mac-mini.example.ts.net".into(),
            server_ssh_user: "devuser".into(),
            sync_roots: vec![SyncRootInput {
                name: "project".into(),
                local: "/Users/me/project".into(),
                remote: "mac-mini.example.ts.net:~/project".into(),
                ignore_paths: vec![],
                kind: None,
                label: None,
            }],
        },
    )
    .unwrap();

    assert_eq!(summary.sync_names, vec!["project"]);

    let calls = runner.calls.borrow();
    assert!(calls.iter().any(|(program, args)| {
        program == "mutagen" && args == &vec!["sync".to_string(), "list".to_string()]
    }));
    assert!(!calls.iter().any(|(program, args)| {
        program == "mutagen"
            && args
                == &vec![
                    "sync".to_string(),
                    "create".to_string(),
                    "--name".to_string(),
                    "project".to_string(),
                    "--sync-mode".to_string(),
                    "two-way-resolved".to_string(),
                    "/Users/me/project".to_string(),
                    "mac-mini.example.ts.net:~/project".to_string(),
                ]
    }));

    let state = store.load_state().unwrap();
    assert_eq!(state.syncs.len(), 1);
    assert_eq!(state.syncs[0].status, "created");
}

#[test]
fn server_setup_fails_when_client_unload_returns_unexpected_error() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::with_failure(
        "launchctl",
        vec![
            "unload".to_string(),
            "-w".to_string(),
            paths.client_plist.display().to_string(),
        ],
        "permission denied",
    );

    let err = apply_server_setup(&paths, &store, &runner, "mac-mini".into()).unwrap_err();
    let err_text = err.to_string();
    assert!(err_text.contains("launchctl"));
    assert!(err_text.contains("unload"));
    assert!(err_text.contains("permission denied"));

    let calls = runner.calls.borrow();
    assert!(!calls.iter().any(|(program, args)| {
        program == "launchctl"
            && args
                == &vec![
                    "load".to_string(),
                    "-w".to_string(),
                    paths.server_plist.display().to_string(),
                ]
    }));
}

#[test]
fn server_setup_ignores_client_unload_not_loaded_error() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::with_stubs(vec![Stub {
        program: "launchctl".to_string(),
        args: vec![
            "unload".to_string(),
            "-w".to_string(),
            paths.client_plist.display().to_string(),
        ],
        output: Output {
            stdout: String::new(),
            stderr: "Could not find specified service".to_string(),
            success: false,
            exit_code: Some(1),
        },
    }]);

    let summary = apply_server_setup(&paths, &store, &runner, "mac-mini".into()).unwrap();
    assert_eq!(summary.dns_name, "mac-mini.example.ts.net");

    let calls = runner.calls.borrow();
    assert!(calls.iter().any(|(program, args)| {
        program == "launchctl"
            && args
                == &vec![
                    "load".to_string(),
                    "-w".to_string(),
                    paths.server_plist.display().to_string(),
                ]
    }));
}

#[test]
fn client_setup_fails_when_server_unload_returns_unexpected_error() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::with_failure(
        "launchctl",
        vec![
            "unload".to_string(),
            "-w".to_string(),
            paths.server_plist.display().to_string(),
        ],
        "permission denied",
    );

    let err = apply_client_setup(
        &paths,
        &store,
        &runner,
        ClientSetupInput {
            paired_server: "mac-mini.example.ts.net".into(),
            server_ssh_user: "devuser".into(),
            sync_roots: vec![SyncRootInput {
                name: "project".into(),
                local: "/Users/me/project".into(),
                remote: "mac-mini.example.ts.net:~/project".into(),
                ignore_paths: vec![],
                kind: None,
                label: None,
            }],
        },
    )
    .unwrap_err();
    let err_text = err.to_string();
    assert!(err_text.contains("launchctl"));
    assert!(err_text.contains("unload"));
    assert!(err_text.contains("permission denied"));

    let calls = runner.calls.borrow();
    assert!(!calls.iter().any(|(program, args)| {
        program == "launchctl"
            && args
                == &vec![
                    "load".to_string(),
                    "-w".to_string(),
                    paths.client_plist.display().to_string(),
                ]
    }));
}

#[test]
fn client_setup_ignores_server_unload_not_loaded_error() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::with_stubs(vec![Stub {
        program: "launchctl".to_string(),
        args: vec![
            "unload".to_string(),
            "-w".to_string(),
            paths.server_plist.display().to_string(),
        ],
        output: Output {
            stdout: String::new(),
            stderr: "Could not find specified service".to_string(),
            success: false,
            exit_code: Some(1),
        },
    }]);

    let summary = apply_client_setup(
        &paths,
        &store,
        &runner,
        ClientSetupInput {
            paired_server: "mac-mini.example.ts.net".into(),
            server_ssh_user: "devuser".into(),
            sync_roots: vec![SyncRootInput {
                name: "project".into(),
                local: "/Users/me/project".into(),
                remote: "mac-mini.example.ts.net:~/project".into(),
                ignore_paths: vec![],
                kind: None,
                label: None,
            }],
        },
    )
    .unwrap();
    assert_eq!(summary.sync_names, vec!["project"]);

    let calls = runner.calls.borrow();
    assert!(calls.iter().any(|(program, args)| {
        program == "launchctl"
            && args
                == &vec![
                    "load".to_string(),
                    "-w".to_string(),
                    paths.client_plist.display().to_string(),
                ]
    }));
}

#[test]
fn server_setup_returns_error_before_launchctl_when_tmux_reports_failure() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::with_failure(
        "tmux",
        vec![
            "new-session".to_string(),
            "-d".to_string(),
            "-s".to_string(),
            "default".to_string(),
        ],
        "tmux failed",
    );

    let err = apply_server_setup(&paths, &store, &runner, "mac-mini".into()).unwrap_err();
    let err_text = err.to_string();
    assert!(err_text.contains("tmux"));
    assert!(err_text.contains("new-session"));
    assert!(err_text.contains("tmux failed"));

    let config = store.load_config().unwrap();
    assert!(matches!(
        config.role,
        eternalmac::model::config::Role::Server
    ));
    let state = store.load_state().unwrap();
    assert!(matches!(
        state.role,
        eternalmac::model::config::Role::Server
    ));

    let calls = runner.calls.borrow();
    assert!(!calls.iter().any(|(program, _)| program == "launchctl"));
}

#[test]
fn server_setup_launchctl_failure_does_not_persist_completed_healthy_state() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::with_failure(
        "launchctl",
        vec![
            "load".to_string(),
            "-w".to_string(),
            paths.server_plist.display().to_string(),
        ],
        "launch failed",
    );

    let err = apply_server_setup(&paths, &store, &runner, "mac-mini".into()).unwrap_err();
    let err_text = err.to_string();
    assert!(err_text.contains("launchctl"));
    assert!(err_text.contains("load"));
    assert!(err_text.contains("launch failed"));

    let state = store.load_state().unwrap();
    assert!(!state.healthy);
    assert_ne!(
        state.summary,
        "server setup complete; runtime health pending"
    );
}

#[test]
fn server_setup_errors_when_config_snapshot_read_fails_with_non_not_found() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    fs::create_dir_all(paths.config_file.parent().unwrap()).unwrap();
    fs::create_dir_all(&paths.config_file).unwrap();
    let store = Store::new(paths.clone());
    let runner = FakeRunner::default();

    let err = apply_server_setup(&paths, &store, &runner, "mac-mini".into()).unwrap_err();
    let err_text = err.to_string();
    assert!(err_text.contains("snapshot"));
    assert!(err_text.contains("config"));

    assert!(paths.config_file.is_dir());
    assert!(!paths.state_file.exists());

    let calls = runner.calls.borrow();
    assert!(!calls.iter().any(|(program, _)| program == "tmux"));
    assert!(!calls.iter().any(|(program, _)| program == "launchctl"));
}

#[test]
fn server_setup_rolls_back_config_when_state_write_fails() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    fs::create_dir_all(paths.state_dir.parent().unwrap()).unwrap();
    fs::write(&paths.state_dir, "not-a-directory").unwrap();
    let store = Store::new(paths.clone());
    let runner = FakeRunner::default();

    let err = apply_server_setup(&paths, &store, &runner, "mac-mini".into()).unwrap_err();
    let err_text = err.to_string();
    assert!(err_text.contains("state"));

    assert!(!paths.config_file.exists());
    assert!(!paths.state_file.exists());

    let calls = runner.calls.borrow();
    assert!(!calls.iter().any(|(program, _)| program == "tmux"));
    assert!(!calls.iter().any(|(program, _)| program == "launchctl"));
}

#[test]
fn client_setup_returns_error_and_keeps_persisted_state_when_launchctl_reports_failure() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::with_failure(
        "launchctl",
        vec![
            "load".to_string(),
            "-w".to_string(),
            paths.client_plist.display().to_string(),
        ],
        "launch failed",
    );

    let err = apply_client_setup(
        &paths,
        &store,
        &runner,
        ClientSetupInput {
            paired_server: "mac-mini.example.ts.net".into(),
            server_ssh_user: "devuser".into(),
            sync_roots: vec![SyncRootInput {
                name: "project".into(),
                local: "/Users/me/project".into(),
                remote: "mac-mini.example.ts.net:~/project".into(),
                ignore_paths: vec![],
                kind: None,
                label: None,
            }],
        },
    )
    .unwrap_err();

    let err_text = err.to_string();
    assert!(err_text.contains("launchctl"));
    assert!(err_text.contains("load"));
    assert!(err_text.contains("launch failed"));

    let config = store.load_config().unwrap();
    assert!(matches!(
        config.role,
        eternalmac::model::config::Role::Client
    ));
    let state = store.load_state().unwrap();
    assert!(state.tailscale_ok);
    assert!(!state.healthy);
    assert_ne!(
        state.summary,
        "client setup complete; runtime health pending"
    );
}

#[test]
fn client_setup_mutagen_failure_after_partial_creation_persists_progress() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    let runner = FakeRunner::with_stubs(vec![Stub {
        program: "mutagen".into(),
        args: vec![
            "sync".to_string(),
            "create".to_string(),
            "--name".to_string(),
            "documents".to_string(),
            "--sync-mode".to_string(),
            "two-way-resolved".to_string(),
            "/Users/me/documents".to_string(),
            "mac-mini.example.ts.net:~/documents".to_string(),
        ],
        output: Output {
            stdout: String::new(),
            stderr: "mutagen failed".to_string(),
            success: false,
            exit_code: Some(1),
        },
    }]);

    let err = apply_client_setup(
        &paths,
        &store,
        &runner,
        ClientSetupInput {
            paired_server: "mac-mini.example.ts.net".into(),
            server_ssh_user: "devuser".into(),
            sync_roots: vec![
                SyncRootInput {
                    name: "project".into(),
                    local: "/Users/me/project".into(),
                    remote: "mac-mini.example.ts.net:~/project".into(),
                    ignore_paths: vec![],
                    kind: None,
                    label: None,
                },
                SyncRootInput {
                    name: "documents".into(),
                    local: "/Users/me/documents".into(),
                    remote: "mac-mini.example.ts.net:~/documents".into(),
                    ignore_paths: vec![],
                    kind: None,
                    label: None,
                },
            ],
        },
    )
    .unwrap_err();

    let err_text = err.to_string();
    assert!(err_text.contains("mutagen"));
    assert!(err_text.contains("sync"));
    assert!(err_text.contains("mutagen failed"));

    let state = store.load_state().unwrap();
    assert_eq!(state.syncs.len(), 2);
    assert_eq!(state.syncs[0].name, "project");
    assert_eq!(state.syncs[0].status, "created");
    assert_eq!(state.syncs[1].name, "documents");
    assert_eq!(state.syncs[1].status, "pending");
    assert!(!state.healthy);

    let calls = runner.calls.borrow();
    assert!(!calls.iter().any(|(program, _)| program == "launchctl"));
}

#[test]
fn client_setup_errors_when_config_snapshot_read_fails_with_non_not_found() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    fs::create_dir_all(paths.config_file.parent().unwrap()).unwrap();
    fs::create_dir_all(&paths.config_file).unwrap();
    let store = Store::new(paths.clone());
    let runner = FakeRunner::default();

    let err = apply_client_setup(
        &paths,
        &store,
        &runner,
        ClientSetupInput {
            paired_server: "mac-mini.example.ts.net".into(),
            server_ssh_user: "devuser".into(),
            sync_roots: vec![SyncRootInput {
                name: "project".into(),
                local: "/Users/me/project".into(),
                remote: "mac-mini.example.ts.net:~/project".into(),
                ignore_paths: vec![],
                kind: None,
                label: None,
            }],
        },
    )
    .unwrap_err();

    let err_text = err.to_string();
    assert!(err_text.contains("snapshot"));
    assert!(err_text.contains("config"));

    assert!(paths.config_file.is_dir());
    assert!(!paths.state_file.exists());

    let calls = runner.calls.borrow();
    assert!(!calls.iter().any(|(program, _)| program == "mutagen"));
    assert!(!calls.iter().any(|(program, _)| program == "launchctl"));
}

#[test]
fn client_setup_rolls_back_config_when_state_write_fails() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    fs::create_dir_all(paths.state_dir.parent().unwrap()).unwrap();
    fs::write(&paths.state_dir, "not-a-directory").unwrap();
    let store = Store::new(paths.clone());
    let runner = FakeRunner::default();

    let err = apply_client_setup(
        &paths,
        &store,
        &runner,
        ClientSetupInput {
            paired_server: "mac-mini.example.ts.net".into(),
            server_ssh_user: "devuser".into(),
            sync_roots: vec![SyncRootInput {
                name: "project".into(),
                local: "/Users/me/project".into(),
                remote: "mac-mini.example.ts.net:~/project".into(),
                ignore_paths: vec![],
                kind: None,
                label: None,
            }],
        },
    )
    .unwrap_err();

    let err_text = err.to_string();
    assert!(err_text.contains("state"));

    assert!(!paths.config_file.exists());
    assert!(!paths.state_file.exists());

    let calls = runner.calls.borrow();
    assert!(!calls
        .iter()
        .any(|(program, args)| program == "mutagen"
            && args.get(1).map(String::as_str) == Some("create")));
    assert!(!calls.iter().any(|(program, _)| program == "launchctl"));
}
