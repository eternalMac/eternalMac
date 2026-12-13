use std::cell::RefCell;

use eternalmac::app::paths::Paths;
use eternalmac::commands::session::{create_with, list_with, pin_session_with, unpin_session_with};
use eternalmac::config::store::Store;
use eternalmac::model::config::{ClientConfig, Config, Role, ServerConfig, SessionConfig};
use eternalmac::process::runner::{Output, Runner};
use eternalmac::session::service::{pin, unpin};
use eternalmac::tooling::et::{build_remote_command_args, build_remote_command_args_with_options};
use eternalmac::tooling::tmux::{list_sessions_args, new_session_args};

struct FakeRunner {
    calls: RefCell<Vec<(String, Vec<String>)>>,
    output: Output,
}

impl FakeRunner {
    fn success(stdout: &str) -> Self {
        Self {
            calls: RefCell::new(vec![]),
            output: Output {
                stdout: stdout.into(),
                stderr: String::new(),
                success: true,
                exit_code: Some(0),
            },
        }
    }

    fn failure(stderr: &str) -> Self {
        Self {
            calls: RefCell::new(vec![]),
            output: Output {
                stdout: String::new(),
                stderr: stderr.into(),
                success: false,
                exit_code: Some(1),
            },
        }
    }

    fn failure_with_streams(stdout: &str, stderr: &str) -> Self {
        Self {
            calls: RefCell::new(vec![]),
            output: Output {
                stdout: stdout.into(),
                stderr: stderr.into(),
                success: false,
                exit_code: Some(1),
            },
        }
    }
}

impl Runner for FakeRunner {
    fn run(&self, program: &str, args: &[String]) -> anyhow::Result<Output> {
        self.calls
            .borrow_mut()
            .push((program.to_string(), args.to_vec()));
        Ok(self.output.clone())
    }
}

fn save_config(store: &Store, boot_sessions: Option<Vec<String>>, pinned: Option<Vec<String>>) {
    let role = if boot_sessions.is_some() && pinned.is_none() {
        Role::Server
    } else {
        Role::Client
    };
    store
        .save_config(&Config {
            role,
            server: boot_sessions.map(|boot_sessions| ServerConfig {
                host_label: "mac-mini".into(),
                default_session: "default".into(),
                boot_sessions,
                tailscale_dns: None,
            }),
            client: pinned.map(|pinned| ClientConfig {
                cached_roots: vec![],
                paired_server: "mac-mini".into(),
                server_ssh_user: None,
                server_etterminal_path: None,
                pinned,
                sync_pairs: vec![],
            }),
            session: SessionConfig { auto_attach: true },
        })
        .unwrap();
}

fn save_client_config_with_connection(
    store: &Store,
    paired_server: &str,
    server_ssh_user: &str,
    server_etterminal_path: &str,
) {
    store
        .save_config(&Config {
            role: Role::Client,
            server: None,
            client: Some(ClientConfig {
                cached_roots: vec![],
                paired_server: paired_server.into(),
                server_ssh_user: Some(server_ssh_user.into()),
                server_etterminal_path: Some(server_etterminal_path.into()),
                pinned: vec![],
                sync_pairs: vec![],
            }),
            session: SessionConfig { auto_attach: true },
        })
        .unwrap();
}

#[test]
fn pin_adds_missing_session() {
    let pinned = pin(vec!["default".into()], "pairing");
    assert_eq!(pinned, vec!["default", "pairing"]);
}

#[test]
fn concurrent_pins_preserve_all_configuration_updates() {
    let temporary = tempfile::tempdir().unwrap();
    let store = Store::new(Paths::new(temporary.path().to_path_buf()));
    save_config(&store, Some(vec!["default".into()]), None);
    let writers: Vec<_> = (0..8)
        .map(|index| {
            let store = store.clone();
            std::thread::spawn(move || {
                pin_session_with(&store, &format!("session-{index}")).unwrap()
            })
        })
        .collect();
    for writer in writers {
        writer.join().unwrap();
    }
    let pins = store.load_config().unwrap().server.unwrap().boot_sessions;
    assert_eq!(pins.len(), 9);
    for index in 0..8 {
        assert!(pins.contains(&format!("session-{index}")));
    }
}

#[test]
fn invalid_session_names_are_rejected_before_commands_or_config_changes() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths.clone());
    save_config(&store, Some(vec!["default".into()]), None);
    let before = std::fs::read(&paths.config_file).unwrap();
    let runner = FakeRunner::success("");

    for name in [
        "",
        " ",
        " leading",
        "trailing ",
        "a.b",
        "a:b",
        "a\nb",
        "a\0b",
    ] {
        assert!(create_with(&store, &runner, name).is_err(), "{name:?}");
        assert!(pin_session_with(&store, name).is_err(), "{name:?}");
    }
    assert!(runner.calls.borrow().is_empty());
    assert_eq!(std::fs::read(&paths.config_file).unwrap(), before);
}

#[test]
fn pin_deduplicates_existing_session() {
    let pinned = pin(vec!["default".into()], "default");
    assert_eq!(pinned, vec!["default"]);
}

#[test]
fn unpin_removes_all_matching_sessions() {
    let pinned = unpin(
        vec!["default".into(), "pairing".into(), "default".into()],
        "default",
    );
    assert_eq!(pinned, vec!["pairing"]);
}

#[test]
fn unpin_is_noop_when_session_not_present() {
    let pinned = unpin(vec!["default".into()], "pairing");
    assert_eq!(pinned, vec!["default"]);
}

#[test]
fn session_list_runs_tmux_list_and_parses_output() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths);
    save_config(&store, Some(vec!["default".into()]), None);
    let runner = FakeRunner::success("default\npairing\n");

    let sessions = list_with(&store, &runner).unwrap();

    assert_eq!(sessions, vec!["default", "pairing"]);
    let calls = runner.calls.borrow();
    assert_eq!(calls.as_slice(), &[("tmux".into(), list_sessions_args())]);
}

#[test]
fn remote_session_list_rejects_truncated_ambiguous_or_failed_frames() {
    let tempdir = tempfile::tempdir().unwrap();
    let store = Store::new(Paths::new(tempdir.path().to_path_buf()));
    save_config(&store, None, Some(vec![]));
    let begin = "__ETERNALMAC_SESSIONS_BEGIN__";
    let end = "__ETERNALMAC_SESSIONS_END__";
    for stdout in [
        String::new(),
        format!("{begin}\ndefault\n"),
        format!("{end}\n"),
        format!("{begin}\n{end}\n"),
        format!("{begin}\n__ETERNALMAC_SESSIONS_STATUS__:1\n{end}\n"),
        format!("{begin}\n__ETERNALMAC_SESSIONS_STATUS__:invalid\n{end}\n"),
        format!("{begin}\n{begin}\n__ETERNALMAC_SESSIONS_STATUS__:0\n{end}\n"),
    ] {
        assert!(
            list_with(&store, &FakeRunner::success(&stdout)).is_err(),
            "{stdout:?}"
        );
    }
}

#[test]
fn remote_session_names_can_equal_frame_markers() {
    let temporary = tempfile::tempdir().unwrap();
    let store = Store::new(Paths::new(temporary.path().to_path_buf()));
    save_config(&store, None, Some(vec![]));
    let runner = FakeRunner::success("__ETERNALMAC_SESSIONS_BEGIN__\nsession:__ETERNALMAC_SESSIONS_BEGIN__\nsession:__ETERNALMAC_SESSIONS_END__\n__ETERNALMAC_SESSIONS_STATUS__:0\n__ETERNALMAC_SESSIONS_END__\n");
    assert_eq!(
        list_with(&store, &runner).unwrap(),
        vec![
            "__ETERNALMAC_SESSIONS_BEGIN__",
            "__ETERNALMAC_SESSIONS_END__"
        ]
    );
    let malformed = FakeRunner::success("__ETERNALMAC_SESSIONS_BEGIN__\nunexpected diagnostic\n__ETERNALMAC_SESSIONS_STATUS__:0\n__ETERNALMAC_SESSIONS_END__\n");
    assert!(list_with(&store, &malformed).is_err());
}

#[test]
fn remote_session_creation_requires_an_explicit_success_acknowledgement() {
    let temporary = tempfile::tempdir().unwrap();
    let store = Store::new(Paths::new(temporary.path().to_path_buf()));
    save_config(&store, None, Some(vec![]));
    for stdout in [
        "",
        "connection failed",
        "__ETERNALMAC_CREATE_STATUS__:1\n",
        "__ETERNALMAC_CREATE_STATUS__:0\n__ETERNALMAC_CREATE_STATUS__:0\n",
    ] {
        assert!(
            create_with(&store, &FakeRunner::success(stdout), "new").is_err(),
            "{stdout:?}"
        );
    }
}

#[test]
fn remote_session_list_command_preserves_tmux_failure_status() {
    let args = eternalmac::tooling::et::build_list_sessions_args("unused");
    let script = format!("tmux() {{ return 23; }}; {}", args[1]);
    let output = std::process::Command::new("/bin/sh")
        .args(["-c", &script])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(23));
    assert!(String::from_utf8_lossy(&output.stdout).contains("__ETERNALMAC_SESSIONS_STATUS__:23"));
}

#[test]
fn session_list_uses_et_against_paired_server_when_client_config_exists() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths);
    save_config(&store, None, Some(vec![]));
    let runner = FakeRunner::success(
        "prompt echo\n__ETERNALMAC_SESSIONS_BEGIN__\nsession:default\nsession:pairing\n__ETERNALMAC_SESSIONS_STATUS__:0\n__ETERNALMAC_SESSIONS_END__\nSession terminated\n",
    );

    let sessions = list_with(&store, &runner).unwrap();

    assert_eq!(sessions, vec!["default", "pairing"]);
    let calls = runner.calls.borrow();
    assert_eq!(
        calls.as_slice(),
        &[(
            "et".into(),
            build_remote_command_args(
                "mac-mini",
                "printf '__ETERNALMAC_SESSIONS_BEGIN__\\n'; tmux list-sessions -F 'session:#S'; result=$?; printf '__ETERNALMAC_SESSIONS_STATUS__:%s\\n' \"$result\"; printf '__ETERNALMAC_SESSIONS_END__\\n'; exit \"$result\""
            )
        )]
    );
}

#[test]
fn session_list_uses_persisted_terminal_path() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths);
    save_client_config_with_connection(
        &store,
        "mac-mini",
        "devuser",
        "/opt/homebrew/bin/etterminal",
    );
    let runner = FakeRunner::success(
        "prompt echo\n__ETERNALMAC_SESSIONS_BEGIN__\nsession:default\nsession:pairing\n__ETERNALMAC_SESSIONS_STATUS__:0\n__ETERNALMAC_SESSIONS_END__\nSession terminated\n",
    );

    let sessions = list_with(&store, &runner).unwrap();

    assert_eq!(sessions, vec!["default", "pairing"]);
    let calls = runner.calls.borrow();
    assert_eq!(
        calls.as_slice(),
        &[(
            "et".into(),
            build_remote_command_args_with_options(
                "mac-mini",
                Some("devuser"),
                Some("/opt/homebrew/bin/etterminal"),
                "printf '__ETERNALMAC_SESSIONS_BEGIN__\\n'; tmux list-sessions -F 'session:#S'; result=$?; printf '__ETERNALMAC_SESSIONS_STATUS__:%s\\n' \"$result\"; printf '__ETERNALMAC_SESSIONS_END__\\n'; exit \"$result\""
            )
        )]
    );
}

#[test]
fn session_create_runs_tmux_new_session_locally_on_server() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths);
    save_config(&store, Some(vec!["default".into()]), None);
    let runner = FakeRunner::success("");

    create_with(&store, &runner, "demo").unwrap();

    let calls = runner.calls.borrow();
    assert_eq!(
        calls.as_slice(),
        &[("tmux".into(), new_session_args("demo"))]
    );
}

#[test]
fn session_create_uses_et_against_paired_server_when_client_config_exists() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths);
    save_config(&store, None, Some(vec![]));
    let runner = FakeRunner::success("__ETERNALMAC_CREATE_STATUS__:0\n");

    create_with(&store, &runner, "demo").unwrap();

    let calls = runner.calls.borrow();
    assert_eq!(
        calls.as_slice(),
        &[(
            "et".into(),
            build_remote_command_args("mac-mini", "tmux new-session -d -s 'demo'; result=$?; printf '__ETERNALMAC_CREATE_STATUS__:%s\\n' \"$result\"; exit \"$result\"")
        )]
    );
}

#[test]
fn session_create_uses_persisted_terminal_path() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths);
    save_client_config_with_connection(
        &store,
        "mac-mini",
        "devuser",
        "/opt/homebrew/bin/etterminal",
    );
    let runner = FakeRunner::success("__ETERNALMAC_CREATE_STATUS__:0\n");

    create_with(&store, &runner, "demo").unwrap();

    let calls = runner.calls.borrow();
    assert_eq!(
        calls.as_slice(),
        &[(
            "et".into(),
            build_remote_command_args_with_options(
                "mac-mini",
                Some("devuser"),
                Some("/opt/homebrew/bin/etterminal"),
                "tmux new-session -d -s 'demo'; result=$?; printf '__ETERNALMAC_CREATE_STATUS__:%s\\n' \"$result\"; exit \"$result\""
            )
        )]
    );
}

#[test]
fn session_create_returns_clear_error_on_non_zero_exit() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths);
    save_config(&store, Some(vec!["default".into()]), None);
    let runner = FakeRunner::failure("session exists");

    let error = create_with(&store, &runner, "demo").unwrap_err();
    assert!(error.to_string().contains("command failed: tmux"));
    assert!(error.to_string().contains("stderr: session exists"));
}

#[test]
fn remote_session_list_error_includes_stdout_when_stderr_is_empty() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths);
    save_config(&store, None, Some(vec![]));
    let runner = FakeRunner::failure_with_streams("unable to connect to paired server", "");

    let error = list_with(&store, &runner).unwrap_err();
    let message = error.to_string();

    assert!(message.contains("command failed: et"));
    assert!(message.contains("stdout: unable to connect to paired server"));
}

#[test]
fn session_pin_persists_deduplicated_state() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths);
    save_config(
        &store,
        Some(vec!["default".into()]),
        Some(vec!["default".into()]),
    );

    let pinned = pin_session_with(&store, "default").unwrap();
    assert_eq!(pinned, vec!["default"]);

    let pinned = pin_session_with(&store, "pairing").unwrap();
    assert_eq!(pinned, vec!["default", "pairing"]);

    let loaded = store.load_config().unwrap();
    assert_eq!(
        loaded.server.unwrap().boot_sessions,
        vec!["default", "pairing"]
    );
    assert_eq!(loaded.client.unwrap().pinned, vec!["default", "pairing"]);
}

#[test]
fn session_unpin_persists_updated_state() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths);
    save_config(
        &store,
        Some(vec!["default".into(), "pairing".into()]),
        Some(vec!["default".into(), "pairing".into()]),
    );

    let pinned = unpin_session_with(&store, "default").unwrap();
    assert_eq!(pinned, vec!["pairing"]);

    let loaded = store.load_config().unwrap();
    assert_eq!(loaded.server.unwrap().boot_sessions, vec!["pairing"]);
    assert_eq!(loaded.client.unwrap().pinned, vec!["pairing"]);
}

#[test]
fn session_pin_updates_server_when_client_config_missing() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths);
    save_config(&store, Some(vec!["default".into()]), None);

    pin_session_with(&store, "pairing").unwrap();

    let loaded = store.load_config().unwrap();
    assert_eq!(
        loaded.server.unwrap().boot_sessions,
        vec!["default", "pairing"]
    );
    assert!(loaded.client.is_none());
}
