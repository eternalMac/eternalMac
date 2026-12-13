use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use assert_cmd::Command;
use eternalmac::model::config::Config;
use predicates::str::contains;
use serde_json::json;

const CONFIG: &str = ".config/eternalmac/config.toml";
const ORIGINAL: &str = r#"
role = 'Client'
[session]
auto_attach = false
[client]
paired_server = 'mini'
server_ssh_user = 'dev'
pinned = ['nightly']
[[client.sync_pairs]]
name = 'project'
local = '~/Original Copy'
remote = 'dev@mini:~/project'
mode = 'two-way-resolved'
ignore_paths = ['.env']
[[client.sync_pairs]]
name = 'claude'
kind = 'dotsync'
label = 'Claude'
local = '~/.claude'
remote = 'dev@mini:~/.claude'
mode = 'two-way-resolved'
ignore_paths = ['auth.json']
[[client.cached_roots]]
name = 'archive'
local = '/Users/me/archive'
remote = 'dev@mini:~/archive'
enabled = false
"#;

fn fixture() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    fs::create_dir_all(home.join(".config/eternalmac")).unwrap();
    fs::write(home.join(CONFIG), ORIGINAL).unwrap();
    fs::create_dir(home.join("Original Copy")).unwrap();
    fs::write(home.join("Original Copy/.env"), "local only").unwrap();
    fs::write(home.join("live"), "[]").unwrap();
    let stub = home.join("mutagen");
    fs::write(
        &stub,
        r#"#!/bin/sh
echo "$*" >> "$HOME/calls"
[ "$#" -eq 4 ] && [ "$1 $2 $3" = 'sync list --template' ] && [ "$4" = '{{ json . }}' ] || exit 1
/bin/cat "$HOME/live"
"#,
    )
    .unwrap();
    fs::set_permissions(stub, fs::Permissions::from_mode(0o700)).unwrap();
    temp
}

fn forget(home: &Path, name: &str) -> Command {
    let mut cli = Command::cargo_bin("eternalMac").unwrap();
    cli.env("HOME", home)
        .env("PATH", home)
        .args(["sync", "forget", name]);
    cli
}

#[test]
fn forget_drops_only_saved_replica_intent_and_preserves_local_files() {
    let temp = fixture();
    let home = temp.path();
    forget(home, "project")
        .assert()
        .success()
        .stdout(contains("project"));
    let mut expected: Config = toml::from_str(ORIGINAL).unwrap();
    expected.client.as_mut().unwrap().sync_pairs.remove(0);
    let actual: Config = toml::from_str(&fs::read_to_string(home.join(CONFIG)).unwrap()).unwrap();
    assert_eq!(
        toml::to_string(&actual).unwrap(),
        toml::to_string(&expected).unwrap()
    );
    assert_eq!(
        fs::read_to_string(home.join("Original Copy/.env")).unwrap(),
        "local only"
    );
    assert_eq!(
        fs::read_to_string(home.join("calls")).unwrap(),
        "sync list --template {{ json . }}\n"
    );
    forget(home, "project").assert().failure();
}

#[test]
fn forget_refuses_unverified_or_ambiguous_saved_pairs_before_querying_mutagen() {
    let temp = fixture();
    let home = temp.path();
    for name in ["claude", "archive", "unknown"] {
        forget(home, name).assert().failure();
        assert_eq!(fs::read_to_string(home.join(CONFIG)).unwrap(), ORIGINAL);
    }
    for changed in [
        ORIGINAL.replace("role = 'Client'", "role = 'Server'"),
        ORIGINAL.replace("'archive'", "'project'"),
        ORIGINAL.replace("'claude'", "'project'"),
        ORIGINAL.replace("'~/Original Copy'", "'relative'"),
        ORIGINAL.replace("'~/Original Copy'", "'~/alias/../other'"),
        ORIGINAL.replace("'dev@mini:~/project'", "'dev@other:~/project'"),
        ORIGINAL.replace("'dev@mini:~/project'", "'alice@mini:~/project'"),
        ORIGINAL.replace("'dev@mini:~/project'", "'~/project'"),
        ORIGINAL.replace("'two-way-resolved'", "'unknown'"),
    ] {
        fs::write(home.join(CONFIG), &changed).unwrap();
        forget(home, "project").assert().failure();
        assert_eq!(fs::read_to_string(home.join(CONFIG)).unwrap(), changed);
    }
    assert!(!home.join("calls").exists());
}

#[test]
fn forget_requires_a_verified_absence_even_for_paused_or_renamed_sessions() {
    let temp = fixture();
    let home = temp.path();
    let mut session = json!({
        "name": "project", "identifier": "sync_1", "paused": true,
        "alpha": {"protocol": "local", "path": home.join("elsewhere")},
        "beta": {"protocol": "ssh", "host": "mini", "user": "dev", "path": "~/other"}
    });
    for response in ["", "unexpected output", "{}", "[{}]"] {
        fs::write(home.join("live"), response).unwrap();
        forget(home, "project")
            .assert()
            .failure()
            .stderr(contains("cannot verify live Mutagen sessions"));
    }
    for (name, local, remote) in [
        ("project", "elsewhere", "~/other"),
        ("renamed", "Original Copy/nested", "~/other"),
        ("renamed", "elsewhere", "/Users/dev/project"),
    ] {
        session["name"] = json!(name);
        session["alpha"]["path"] = json!(home.join(local));
        session["beta"]["path"] = json!(remote);
        fs::write(home.join("live"), json!([session]).to_string()).unwrap();
        forget(home, "project")
            .assert()
            .failure()
            .stderr(contains("conflicts"));
    }
    let reversed = json!([{
        "identifier": "sync_2",
        "alpha": session["beta"], "beta": session["alpha"]
    }]);
    fs::write(home.join("live"), reversed.to_string()).unwrap();
    forget(home, "project")
        .assert()
        .failure()
        .stderr(contains("conflicts"));
    fs::remove_file(home.join("live")).unwrap();
    forget(home, "project").assert().failure();
    assert_eq!(fs::read_to_string(home.join(CONFIG)).unwrap(), ORIGINAL);
    session["beta"]["path"] = json!("~/other");
    fs::write(home.join("live"), json!([session]).to_string()).unwrap();
    forget(home, "project").assert().success();
}
