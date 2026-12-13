use assert_cmd::Command;
use predicates::str::contains;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn cli(home: &Path) -> Command {
    let mut cmd = Command::cargo_bin("eternalMac").unwrap();
    cmd.env("HOME", home).env("PATH", home).arg("sync");
    cmd
}

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    fs::create_dir_all(home.join(".config/eternalmac")).unwrap();
    fs::write(home.join(".config/eternalmac/config.toml"),"role='Client'\n[client]\npaired_server='mini'\nserver_ssh_user='dev'\npinned=[]\n[session]\nauto_attach=true\n").unwrap();
    let mutagen = r#"
case "$*" in
    "sync list") /bin/cat "$HOME/live" ;;
    "sync list --template {{ json . }}")
        if [ -f "$HOME/live" ]; then /bin/cat "$HOME/live"; else echo '[]'; fi ;;
    *) exit 1 ;;
esac"#;
    for (program, script) in [
        ("mutagen", mutagen),
        ("rclone", "echo 'offline test' >&2; exit 1"),
    ] {
        let path = home.join(program);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    dir
}

const ADD: [&str; 7] = [
    "add", "repo", "--cached", "--local", "~/view", "--remote", "~/Repo X",
];

#[test]
fn cached_intent_is_retryable_editable_and_respects_manual_stop() {
    let dir = fixture();
    let home = dir.path();
    for _ in 0..2 {
        cli(home)
            .args(ADD)
            .assert()
            .failure()
            .stderr(contains("offline test"));
    }
    let output = cli(home).arg("list").output().unwrap();
    let listing = String::from_utf8(output.stdout).unwrap();
    assert_eq!(listing.lines().count(), 1);
    assert!(listing.contains("dev@mini:~/Repo X"));
    cli(home).args(["unmount", "repo"]).assert().success();
    cli(home)
        .args([
            "configure",
            "repo",
            "--cache-mode",
            "writes",
            "--cache-mib",
            "40",
            "--cache-files",
            "7",
            "--cache-days",
            "2",
            "--refresh-seconds",
            "8",
            "--exclude-generated",
        ])
        .assert()
        .success();
    cli(home)
        .arg("list")
        .assert()
        .success()
        .stdout(contains("writes"))
        .stdout(contains("40 MiB"))
        .stdout(contains("7 files"));
    cli(home)
        .args(["mount", "repo", "--restore"])
        .assert()
        .success();
    cli(home)
        .arg("status")
        .assert()
        .success()
        .stdout(contains("stopped"));
    cli(home).args(["remove", "repo"]).assert().success();
    cli(home).arg("list").assert().success().stdout("");
}

#[test]
fn invalid_or_unsafe_requests_never_save_mount_intent() {
    let dir = fixture();
    let home = dir.path();
    for args in [
        ["--cache-mib", "0"],
        ["--cache-days", "0"],
        ["--refresh-seconds", "0"],
    ] {
        cli(home).args(ADD).args(args).assert().failure();
    }
    cli(home)
        .args([
            "add",
            "repo",
            "--local",
            "~/view",
            "--remote",
            "~/Repo X",
            "--cache-days",
            "2",
        ])
        .assert()
        .failure();
    fs::create_dir(home.join("view")).unwrap();
    fs::write(home.join("view/notes"), b"unsent").unwrap();
    cli(home)
        .args(ADD)
        .assert()
        .failure()
        .stderr(contains("empty directory"));
    assert_eq!(fs::read(home.join("view/notes")).unwrap(), b"unsent");
    cli(home).arg("list").assert().success().stdout("");
}

#[test]
fn live_unmanaged_mutagen_replica_blocks_nested_mount() {
    let dir = fixture();
    let home = dir.path();
    fs::write(
        home.join("live"),
        serde_json::json!([{
            "identifier":"unmanaged",
            "alpha":{"protocol":"local","path":home.join("view/sub")},
            "beta":{"protocol":"ssh","host":"mini","path":"~/else"}
        }])
        .to_string(),
    )
    .unwrap();
    cli(home)
        .args(ADD)
        .assert()
        .failure()
        .stderr(contains("conflicts"));
    cli(home).arg("list").assert().success().stdout("");
}

#[test]
fn a_retained_cache_cannot_trap_a_new_configuration() {
    let dir = fixture();
    let home = dir.path();
    let runtime = home.join("Library/Application Support/eternalmac/mounts/repo");
    fs::create_dir_all(&runtime).unwrap();
    fs::write(runtime.join("remote"), "old@mini:~/other").unwrap();
    cli(home)
        .args(ADD)
        .assert()
        .failure()
        .stderr(contains("different endpoint"));
    cli(home).arg("list").assert().success().stdout("");
    cli(home)
        .args([
            "add",
            "ordinary",
            "--local",
            "~/Library",
            "--remote",
            "~/docs",
        ])
        .assert()
        .failure()
        .stderr(contains("private storage"));
}

#[test]
fn mixed_status_still_prints_mutagen_when_a_mount_is_missing() {
    let dir = fixture();
    let home = dir.path();
    cli(home).args(ADD).assert().failure();
    let path = home.join(".config/eternalmac/config.toml");
    let mut config: eternalmac::model::config::Config =
        toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    config.client.as_mut().unwrap().sync_pairs.push(
        toml::from_str("name='regular'\nlocal='/tmp/regular'\nremote='dev@mini:~/regular'\nmode='two-way-resolved'").unwrap()
    );
    fs::write(path, toml::to_string(&config).unwrap()).unwrap();
    fs::write(home.join("live"), "Name: regular\n").unwrap();
    cli(home)
        .arg("status")
        .assert()
        .failure()
        .stdout(contains("missing"))
        .stdout(contains("Name: regular"));
}
