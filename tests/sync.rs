use std::cell::RefCell;

use eternalmac::app::paths::Paths;
use eternalmac::commands::sync::{add_with, add_with_ignores, list_with, status_with};
use eternalmac::config::store::Store;
use eternalmac::model::config::{ClientConfig, Config, Role, SessionConfig, SyncPairConfig};
use eternalmac::process::runner::{Output, Runner};
use eternalmac::sync::service::build_pair;
use eternalmac::tooling::mutagen::{
    build_create_args, build_create_args_with_ignores, list_args, SYNC_MODE_TWO_WAY_RESOLVED,
};

struct FakeRunner {
    calls: RefCell<Vec<(String, Vec<String>)>>,
    output: Output,
    configuration_json: Option<String>,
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
            configuration_json: None,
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
            configuration_json: None,
        }
    }

    fn with_configuration(mut self, json: &str) -> Self {
        self.configuration_json = Some(json.into());
        self
    }
}

impl Runner for FakeRunner {
    fn run(&self, program: &str, args: &[String]) -> anyhow::Result<Output> {
        self.calls
            .borrow_mut()
            .push((program.to_string(), args.to_vec()));
        let mut output = self.output.clone();
        if args.iter().any(|arg| arg == "--template") {
            if let Some(json) = &self.configuration_json {
                output.stdout = json.clone();
            }
        }
        Ok(output)
    }
}

fn save_client_config(store: &Store, sync_pairs: Vec<SyncPairConfig>) {
    save_client_config_with_server_user(store, None, sync_pairs);
}

fn save_client_config_with_server_user(
    store: &Store,
    server_ssh_user: Option<&str>,
    sync_pairs: Vec<SyncPairConfig>,
) {
    store
        .save_config(&Config {
            role: Role::Client,
            server: None,
            client: Some(ClientConfig {
                cached_roots: vec![],
                paired_server: "mac-mini".into(),
                server_ssh_user: server_ssh_user.map(str::to_string),
                server_etterminal_path: None,
                pinned: vec![],
                sync_pairs,
            }),
            session: SessionConfig { auto_attach: true },
        })
        .unwrap();
}

#[test]
fn sync_pair_uses_default_mutagen_mode_when_unspecified() {
    let pair = build_pair("project", "/Users/me/src/project", "~/remote/project", None);
    assert_eq!(pair.name, "project");
    assert_eq!(pair.mode, SYNC_MODE_TWO_WAY_RESOLVED);
}

#[test]
fn sync_add_persists_an_absolute_local_path_and_keeps_remote_home_syntax() {
    let temporary = tempfile::tempdir().unwrap();
    let paths = Paths::new(temporary.path().to_path_buf());
    let store = Store::new(paths.clone());
    save_client_config(&store, vec![]);
    let runner = FakeRunner::success("");
    let pair = add_with(&store, &runner, "project", "~/src/../project", "~/project").unwrap();
    assert_eq!(pair.local, paths.home_dir.join("project").to_str().unwrap());
    assert_eq!(pair.remote, "mac-mini:~/project");
    assert_eq!(list_with(&store).unwrap()[0].local, pair.local);
}

#[test]
fn local_path_normalization_does_not_require_existing_directories() {
    use eternalmac::sync::service::normalize_local_path;
    use std::path::Path;
    for (input, expected) in [
        ("~/src/../project", "/Users/test/project"),
        ("~//", "/Users/test"),
        ("~///project", "/Users/test/project"),
        ("./src/../project", "/work/project"),
        ("../project", "/project"),
        ("/../../project", "/project"),
        ("~", "/Users/test"),
    ] {
        assert_eq!(
            normalize_local_path(input, Path::new("/Users/test"), Path::new("/work")).unwrap(),
            expected
        );
    }
    assert!(normalize_local_path("", Path::new("/Users/test"), Path::new("/work")).is_err());
}

#[test]
fn sync_pair_normalizes_mode_case_and_separator() {
    let pair = build_pair(
        "project",
        "/Users/me/src/project",
        "~/remote/project",
        Some(" TWO_WAY_RESOLVED "),
    );
    assert_eq!(pair.mode, SYNC_MODE_TWO_WAY_RESOLVED);
}

#[test]
fn sync_pair_falls_back_to_default_mode_for_unknown_mode() {
    let pair = build_pair(
        "project",
        "/Users/me/src/project",
        "~/remote/project",
        Some("one-way-safe"),
    );
    assert_eq!(pair.mode, SYNC_MODE_TWO_WAY_RESOLVED);
}

#[test]
fn mutagen_create_args_include_sync_mode_in_order() {
    let args = build_create_args("project", "/Users/me/src/project", "~/remote/project");
    assert_eq!(
        args,
        vec![
            "sync",
            "create",
            "--name",
            "project",
            "--sync-mode",
            "two-way-resolved",
            "/Users/me/src/project",
            "~/remote/project",
        ]
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>()
    );
}

#[test]
fn mutagen_create_args_with_ignores_insert_repeated_ignore_flags_before_endpoints() {
    let args = build_create_args_with_ignores(
        "dotsync-claude",
        "/Users/me/.claude",
        "devuser@mac-mini:~/.claude",
        &[".DS_Store".to_string(), ".claude.json".to_string()],
    );

    assert_eq!(
        args,
        vec![
            "sync",
            "create",
            "--name",
            "dotsync-claude",
            "--sync-mode",
            "two-way-resolved",
            "--ignore",
            ".DS_Store",
            "--ignore",
            ".claude.json",
            "/Users/me/.claude",
            "devuser@mac-mini:~/.claude",
        ]
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>()
    );
}

#[test]
fn mutagen_ignore_arguments_preserve_literal_commas_and_quotes() {
    let args = build_create_args_with_ignores(
        "project",
        "/local",
        "server:~/remote",
        &["secret,backup".into(), "dev\"key".into(), "ordinary".into()],
    );
    let values = args
        .windows(2)
        .filter(|pair| pair[0] == "--ignore")
        .map(|pair| pair[1].as_str())
        .collect::<Vec<_>>();
    assert_eq!(values, ["\"secret,backup\"", "\"dev\"\"key\"", "ordinary"]);
}

#[test]
fn sync_pair_uses_the_same_mode_as_mutagen_create_args() {
    let pair = build_pair("project", "/Users/me/src/project", "~/remote/project", None);
    let args = build_create_args("project", "/Users/me/src/project", "~/remote/project");

    assert_eq!(pair.mode, SYNC_MODE_TWO_WAY_RESOLVED);
    assert!(args.iter().any(|value| value == SYNC_MODE_TWO_WAY_RESOLVED));
}

#[test]
fn sync_add_runs_mutagen_create_and_persists_pair() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths);
    save_client_config(&store, vec![]);
    let runner = FakeRunner::success("");

    let sync_pair = add_with(
        &store,
        &runner,
        "project",
        "/Users/me/src/project",
        "~/remote/project",
    )
    .unwrap();

    assert_eq!(sync_pair.mode, SYNC_MODE_TWO_WAY_RESOLVED);
    let calls = runner.calls.borrow();
    assert_eq!(
        calls.as_slice(),
        &[
            ("mutagen".into(), list_args()),
            (
                "mutagen".into(),
                build_create_args(
                    "project",
                    "/Users/me/src/project",
                    "mac-mini:~/remote/project"
                )
            )
        ]
    );
    let config = store.load_config().unwrap();
    let saved_pairs = &config.client.unwrap().sync_pairs;
    assert_eq!(saved_pairs.len(), 1);
    let saved = &saved_pairs[0];
    assert_eq!(saved.name, sync_pair.name);
    assert_eq!(saved.local, sync_pair.local);
    assert_eq!(saved.remote, sync_pair.remote);
    assert_eq!(saved.mode, sync_pair.mode);
}

#[test]
fn sync_add_accepts_explicit_ignore_patterns_and_persists_them() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths);
    save_client_config_with_server_user(&store, Some("devuser"), vec![]);
    let runner = FakeRunner::success("");

    let sync_pair = add_with_ignores(
        &store,
        &runner,
        "project",
        "/Users/me/src/project",
        "~/remote/project",
        &[".env".to_string(), "secrets/".to_string()],
    )
    .unwrap();

    assert_eq!(sync_pair.ignore_paths, vec![".env", "secrets/"]);
    let calls = runner.calls.borrow();
    assert_eq!(
        calls.as_slice(),
        &[
            ("mutagen".into(), list_args()),
            (
                "mutagen".into(),
                build_create_args_with_ignores(
                    "project",
                    "/Users/me/src/project",
                    "devuser@mac-mini:~/remote/project",
                    &[".env".to_string(), "secrets/".to_string()]
                )
            )
        ]
    );
    let config = store.load_config().unwrap();
    let saved_pairs = config.client.unwrap().sync_pairs;
    assert_eq!(saved_pairs[0].ignore_paths, vec![".env", "secrets/"]);
}

#[test]
fn sync_add_resolves_bare_remote_path_against_paired_server() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths);
    save_client_config_with_server_user(&store, Some("devuser"), vec![]);
    let runner = FakeRunner::success("");

    let sync_pair = add_with(
        &store,
        &runner,
        "project",
        "/Users/me/src/project",
        "~/remote/project",
    )
    .unwrap();

    assert_eq!(sync_pair.remote, "devuser@mac-mini:~/remote/project");
    let calls = runner.calls.borrow();
    assert_eq!(
        calls.as_slice(),
        &[
            ("mutagen".into(), list_args()),
            (
                "mutagen".into(),
                build_create_args(
                    "project",
                    "/Users/me/src/project",
                    "devuser@mac-mini:~/remote/project"
                )
            )
        ]
    );
    let config = store.load_config().unwrap();
    let saved_pairs = config.client.unwrap().sync_pairs;
    assert_eq!(saved_pairs[0].remote, "devuser@mac-mini:~/remote/project");
}

#[test]
fn sync_add_preserves_full_remote_endpoint() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths);
    save_client_config_with_server_user(&store, Some("devuser"), vec![]);
    let runner = FakeRunner::success("");

    let sync_pair = add_with(
        &store,
        &runner,
        "project",
        "/Users/me/src/project",
        "other@devbox:~/remote/project",
    )
    .unwrap();

    assert_eq!(sync_pair.remote, "other@devbox:~/remote/project");
    let calls = runner.calls.borrow();
    assert_eq!(
        calls.as_slice(),
        &[
            ("mutagen".into(), list_args()),
            (
                "mutagen".into(),
                build_create_args(
                    "project",
                    "/Users/me/src/project",
                    "other@devbox:~/remote/project"
                )
            )
        ]
    );
}

#[test]
fn sync_add_returns_clear_error_on_non_zero_exit_without_persisting_pair() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths);
    save_client_config(&store, vec![]);
    let runner = FakeRunner::failure("daemon unavailable");

    let error = add_with(
        &store,
        &runner,
        "project",
        "/Users/me/src/project",
        "~/remote/project",
    )
    .unwrap_err();

    assert!(error.to_string().contains("command failed: mutagen"));
    assert!(error.to_string().contains("stderr: daemon unavailable"));
    let config = store.load_config().unwrap();
    let saved_pairs = config.client.unwrap().sync_pairs;
    assert!(saved_pairs.is_empty());
}

#[test]
fn sync_add_rejects_reusing_a_name_for_different_endpoints() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths);
    save_client_config(
        &store,
        vec![SyncPairConfig {
            name: "project".into(),
            local: "/Users/me/src/project".into(),
            remote: "~/remote/project".into(),
            mode: SYNC_MODE_TWO_WAY_RESOLVED.into(),
            ignore_paths: vec![],
            kind: None,
            label: None,
        }],
    );
    let runner = FakeRunner::success("");

    let error = add_with(
        &store,
        &runner,
        "project",
        "/Users/me/src/other-project",
        "~/remote/other-project",
    )
    .unwrap_err();

    assert!(error.to_string().contains("different endpoints"));
    let config = store.load_config().unwrap();
    let saved_pairs = config.client.unwrap().sync_pairs;
    assert_eq!(saved_pairs.len(), 1);
    assert_eq!(saved_pairs[0].local, "/Users/me/src/project");
    assert_eq!(saved_pairs[0].remote, "~/remote/project");

    let calls = runner.calls.borrow();
    assert!(calls.is_empty());
}

#[test]
fn sync_list_reads_persisted_sync_pairs_from_config() {
    let tempdir = tempfile::tempdir().unwrap();
    let paths = Paths::new(tempdir.path().to_path_buf());
    let store = Store::new(paths);
    save_client_config(
        &store,
        vec![SyncPairConfig {
            name: "project".into(),
            local: "/Users/me/src/project".into(),
            remote: "~/remote/project".into(),
            mode: SYNC_MODE_TWO_WAY_RESOLVED.into(),
            ignore_paths: vec![],
            kind: None,
            label: None,
        }],
    );

    let pairs = list_with(&store).unwrap();

    assert_eq!(pairs.len(), 1);
    assert_eq!(pairs[0].name, "project");
    assert_eq!(pairs[0].local, "/Users/me/src/project");
    assert_eq!(pairs[0].remote, "~/remote/project");
    assert_eq!(pairs[0].mode, SYNC_MODE_TWO_WAY_RESOLVED);
}

#[test]
fn sync_status_runs_mutagen_list_and_returns_output() {
    let runner = FakeRunner::success("Status: Watching for changes");

    let output = status_with(&runner).unwrap();

    assert_eq!(output, "Status: Watching for changes");
    let calls = runner.calls.borrow();
    assert_eq!(calls.as_slice(), &[("mutagen".into(), list_args())]);
}

fn existing_dotsync_pair() -> SyncPairConfig {
    SyncPairConfig {
        name: "dotsync-codex".into(),
        local: "/Users/me/.codex".into(),
        remote: "mac-mini:~/.codex".into(),
        mode: "two-way-resolved".into(),
        ignore_paths: vec!["auth.json".into()],
        kind: Some("dotsync".into()),
        label: Some("Codex".into()),
    }
}

const EXISTING_DOTSYNC: &str = "Name: dotsync-codex\nIdentifier: sync_one\nAlpha:\n URL: /Users/me/.codex\nBeta:\n URL: mac-mini:~/.codex\nStatus: Watching for changes\n";

#[test]
fn repeating_sync_add_reuses_live_session_and_retains_dotsync_metadata() {
    let tempdir = tempfile::tempdir().unwrap();
    let store = Store::new(Paths::new(tempdir.path().to_path_buf()));
    save_client_config(&store, vec![existing_dotsync_pair()]);
    let runner = FakeRunner::success(EXISTING_DOTSYNC).with_configuration(
        r#"[{"identifier":"sync_one","mode":"two-way-resolved","ignore":{"paths":["auth.json"]}}]"#,
    );
    let pair = add_with_ignores(
        &store,
        &runner,
        "dotsync-codex",
        "/Users/me/.codex",
        "~/.codex",
        &["auth.json".into()],
    )
    .unwrap();
    assert_eq!(pair.kind.as_deref(), Some("dotsync"));
    assert_eq!(pair.label.as_deref(), Some("Codex"));
    assert!(!runner
        .calls
        .borrow()
        .iter()
        .any(|(_, args)| args.get(1).map(String::as_str) == Some("create")));
    assert_eq!(list_with(&store).unwrap().len(), 1);
}

#[test]
fn sync_add_rejects_duplicates_untracked_sessions_and_changed_exclusions() {
    for (tracked, listing, ignores) in [
        (
            true,
            format!("{EXISTING_DOTSYNC}{EXISTING_DOTSYNC}"),
            vec!["auth.json".into()],
        ),
        (false, EXISTING_DOTSYNC.into(), vec!["auth.json".into()]),
        (true, EXISTING_DOTSYNC.into(), vec![]),
    ] {
        let tempdir = tempfile::tempdir().unwrap();
        let paths = Paths::new(tempdir.path().to_path_buf());
        let store = Store::new(paths.clone());
        save_client_config(
            &store,
            if tracked {
                vec![existing_dotsync_pair()]
            } else {
                vec![]
            },
        );
        let before = std::fs::read(&paths.config_file).unwrap();
        let runner = FakeRunner::success(&listing);
        assert!(add_with_ignores(
            &store,
            &runner,
            "dotsync-codex",
            "/Users/me/.codex",
            "~/.codex",
            &ignores
        )
        .is_err());
        assert!(runner
            .calls
            .borrow()
            .iter()
            .all(|(_, args)| args.get(1).map(String::as_str) != Some("create")));
        assert_eq!(std::fs::read(&paths.config_file).unwrap(), before);
    }
}

#[test]
fn sync_add_recreates_a_missing_tracked_session_without_losing_metadata() {
    let tempdir = tempfile::tempdir().unwrap();
    let store = Store::new(Paths::new(tempdir.path().to_path_buf()));
    save_client_config(&store, vec![existing_dotsync_pair()]);
    let runner = FakeRunner::success("");
    let pair = add_with_ignores(
        &store,
        &runner,
        "dotsync-codex",
        "/Users/me/.codex",
        "~/.codex",
        &["auth.json".into()],
    )
    .unwrap();
    assert_eq!(pair.kind.as_deref(), Some("dotsync"));
    assert_eq!(list_with(&store).unwrap().len(), 1);
    assert_eq!(
        runner
            .calls
            .borrow()
            .iter()
            .filter(|(_, args)| args.get(1).map(String::as_str) == Some("create"))
            .count(),
        1
    );
}

#[test]
fn failed_external_creation_leaves_a_retryable_saved_pair() {
    struct CreationFails;
    impl Runner for CreationFails {
        fn run(&self, _program: &str, args: &[String]) -> anyhow::Result<Output> {
            let success = args.get(1).map(String::as_str) != Some("create");
            Ok(Output {
                stdout: String::new(),
                stderr: "creation failed".into(),
                success,
                exit_code: Some(if success { 0 } else { 1 }),
            })
        }
    }
    let temporary = tempfile::tempdir().unwrap();
    let store = Store::new(Paths::new(temporary.path().to_path_buf()));
    save_client_config(&store, vec![]);
    assert!(add_with(
        &store,
        &CreationFails,
        "project",
        "/Users/me/project",
        "~/project"
    )
    .is_err());
    assert_eq!(list_with(&store).unwrap().len(), 1);
    let runner = FakeRunner::success("");
    add_with(&store, &runner, "project", "/Users/me/project", "~/project").unwrap();
    assert_eq!(list_with(&store).unwrap().len(), 1);
    assert!(runner
        .calls
        .borrow()
        .iter()
        .any(|(_, args)| args.get(1).map(String::as_str) == Some("create")));
}

#[test]
fn sync_add_rejects_the_same_endpoints_under_a_different_name() {
    for saved in [true, false] {
        let temporary = tempfile::tempdir().unwrap();
        let paths = Paths::new(temporary.path().to_path_buf());
        let store = Store::new(paths.clone());
        save_client_config(
            &store,
            if saved {
                vec![existing_dotsync_pair()]
            } else {
                vec![]
            },
        );
        let before = std::fs::read(&paths.config_file).unwrap();
        let runner = FakeRunner::success(EXISTING_DOTSYNC);
        let error = add_with(
            &store,
            &runner,
            "another-name",
            "/Users/me/.codex",
            "~/.codex",
        )
        .unwrap_err();
        assert!(error.to_string().contains("endpoints"));
        assert_eq!(std::fs::read(&paths.config_file).unwrap(), before);
        assert!(!runner
            .calls
            .borrow()
            .iter()
            .any(|(_, args)| args.get(1).map(String::as_str) == Some("create")));
    }
}

#[test]
fn mutagen_listing_retains_unnamed_sessions_for_endpoint_conflict_checks() {
    let listing = format!("{EXISTING_DOTSYNC}----------------\nIdentifier: sync_unnamed\nAlpha:\n URL: /other\nBeta:\n URL: mac-mini:~/other\nStatus: Watching for changes\n----------------\n");
    let sessions = eternalmac::tooling::mutagen::parse_list_output(&listing);
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[1].identifier.as_deref(), Some("sync_unnamed"));
    assert_eq!(sessions[1].alpha_url.as_deref(), Some("/other"));
}

#[test]
fn mutagen_listing_keeps_problem_diagnostics_with_the_correct_session() {
    for diagnostic in [
        "Scan problems: 1",
        "Transition problems: 2",
        "Conflicts: 1",
        "Last error: permission denied",
    ] {
        let listing = format!("Name: broken\nIdentifier: sync_broken\nAlpha:\n URL: /broken\n {diagnostic}\nStatus: Watching for changes\n----------------\nName: clean\nIdentifier: sync_clean\nStatus: Watching for changes\n");
        let sessions = eternalmac::tooling::mutagen::parse_list_output(&listing);
        assert_eq!(sessions.len(), 2);
        assert!(sessions[0].has_problems, "{diagnostic}");
        assert!(!sessions[1].has_problems, "{diagnostic}");
    }
}

#[test]
fn reuse_requires_live_mode_and_ordered_ignore_rules() {
    use eternalmac::tooling::mutagen::verify_live_configuration;
    for (mode, rules, accepted) in [
        ("two-way-resolved", vec!["global-cache", "auth.json"], true),
        ("two-way-resolved", vec![], false),
        ("two-way-resolved", vec!["auth.json", "!auth.json"], false),
        ("one-way-replica", vec!["auth.json"], false),
    ] {
        let fixture =
            serde_json::json!([{"identifier":"sync_one","mode":mode,"ignore":{"paths":rules}}])
                .to_string();
        let runner = FakeRunner::success(&fixture);
        let result = verify_live_configuration(
            &runner,
            "sync_one",
            "two-way-resolved",
            &["auth.json".into()],
        );
        assert_eq!(result.is_ok(), accepted, "{fixture}");
    }
}

#[test]
fn ordinary_add_cannot_replicate_cached_contents_or_their_storage() {
    let home = tempfile::tempdir().unwrap();
    let store = Store::new(Paths::new(home.path().to_owned()));
    save_client_config_with_server_user(&store, Some("dev"), vec![]);
    let mut config = store.load_config().unwrap();
    config
        .client
        .as_mut()
        .unwrap()
        .cached_roots
        .push(eternalmac::sync::cached::CachedRoot {
            name: "work".into(),
            local: home
                .path()
                .canonicalize()
                .unwrap()
                .join("work")
                .display()
                .to_string(),
            remote: "dev@mac-mini:~/work".into(),
            enabled: false,
            policy: Default::default(),
        });
    store.save_config(&config).unwrap();
    let runner = FakeRunner::success("");
    for (local, remote) in [
        ("~/work/sub", "~/other"),
        ("~/other", "~/work/sub"),
        ("~/Library", "~/other"),
    ] {
        assert!(add_with(&store, &runner, "second", local, remote)
            .unwrap_err()
            .to_string()
            .contains("conflicts"));
    }
    assert!(runner.calls.borrow().is_empty());
}
