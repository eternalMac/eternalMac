use std::time::{Duration, Instant};

use eternalmac::process::runner::{Runner, SystemRunner};

#[test]
fn et_invocations_use_separate_log_directories_and_clean_them_up() {
    use std::os::unix::fs::PermissionsExt;
    let temporary = tempfile::tempdir().unwrap();
    let executable = temporary.path().join("et");
    let receipt = temporary.path().join("receipt");
    std::fs::write(&executable, "#!/bin/sh\n[ \"$1\" = --logdir ] || exit 77\nlog_dir=$2\nshift 2\nprintf '%s' \"$log_dir\" > \"$1\"\nprintf log > \"$log_dir/client.log\"\ncase \"$2\" in fail) exit 7;; wait) sleep 30;; esac\n").unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let program = executable.to_str().unwrap();
    let mut directories = Vec::new();
    for mode in ["captured", "bounded", "interactive", "fail", "wait"] {
        let args = vec![receipt.display().to_string(), mode.into()];
        let result = match mode {
            "captured" | "fail" => SystemRunner.run(program, &args),
            "interactive" => SystemRunner.run_interactive(program, &args),
            "wait" => SystemRunner.run_with_timeout(program, &args, Duration::from_millis(200)),
            _ => SystemRunner.run_with_timeout(program, &args, Duration::from_secs(2)),
        };
        if mode == "wait" {
            assert!(format!("{:#}", result.unwrap_err()).contains("timed out"));
        } else {
            assert_eq!(
                result.unwrap().exit_code,
                Some(if mode == "fail" { 7 } else { 0 }),
                "{mode}"
            );
        }
        let directory = std::fs::read_to_string(&receipt).unwrap();
        assert!(
            !std::path::Path::new(&directory).exists(),
            "ET logs leaked after {mode}"
        );
        assert!(
            !directories.contains(&directory),
            "ET invocations shared a directory"
        );
        directories.push(directory);
    }
}

#[test]
fn explicit_et_log_directories_remain_available_after_execution() {
    use std::os::unix::fs::PermissionsExt;
    let temporary = tempfile::tempdir().unwrap();
    let executable = temporary.path().join("et");
    let logs = temporary.path().join("user-logs");
    std::fs::create_dir(&logs).unwrap();
    std::fs::write(&executable, "#!/bin/sh\ncase \"$1\" in --logdir) log_dir=$2;; --logdir=*) log_dir=${1#--logdir=};; *) exit 77;; esac\nprintf diagnostic > \"$log_dir/client.log\"\n").unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    for args in [
        vec!["--logdir".into(), logs.display().to_string()],
        vec![format!("--logdir={}", logs.display())],
    ] {
        let output = SystemRunner
            .run(executable.to_str().unwrap(), &args)
            .unwrap();
        assert!(output.success);
        assert_eq!(
            std::fs::read_to_string(logs.join("client.log")).unwrap(),
            "diagnostic"
        );
    }
}

#[test]
fn bounded_commands_capture_both_streams_and_exit_status() {
    let output = SystemRunner
        .run_with_timeout(
            "/bin/sh",
            &[
                "-c".into(),
                "printf result; printf diagnostic >&2; exit 7".into(),
            ],
            Duration::from_secs(2),
        )
        .unwrap();
    assert_eq!(output.stdout, "result");
    assert_eq!(output.stderr, "diagnostic");
    assert_eq!(output.exit_code, Some(7));
    assert!(!output.success);
}

#[test]
fn bounded_commands_drain_output_larger_than_pipe_capacity() {
    let output = SystemRunner.run_with_timeout(
        "/bin/sh", &["-c".into(), "i=0; while [ $i -lt 10000 ]; do printf 'stdout line\n'; printf 'stderr line\n' >&2; i=$((i + 1)); done".into()],
        Duration::from_secs(5),
    ).unwrap();
    assert!(output.success);
    assert_eq!(output.stdout.lines().count(), 10000);
    assert_eq!(output.stderr.lines().count(), 10000);
}

#[test]
fn timeout_terminates_descendants_even_if_the_parent_exits_first() {
    let temporary = tempfile::tempdir().unwrap();
    let marker = temporary.path().join("descendant-survived");
    let start = Instant::now();
    let result = SystemRunner.run_with_timeout(
        "/bin/sh",
        &[
            "-c".into(),
            "(sleep 1; printf survived > \"$1\") & exit 0".into(),
            "timeout-test".into(),
            marker.display().to_string(),
        ],
        Duration::from_millis(100),
    );
    assert!(format!("{:#}", result.unwrap_err()).contains("timed out"));
    assert!(start.elapsed() < Duration::from_secs(3));
    std::thread::sleep(Duration::from_millis(1100));
    assert!(!marker.exists());
}

#[test]
fn a_timed_out_command_does_not_prevent_the_next_command() {
    assert!(SystemRunner
        .run_with_timeout(
            "/bin/sh",
            &["-c".into(), "sleep 30".into()],
            Duration::from_millis(100),
        )
        .is_err());
    let output = SystemRunner
        .run_with_timeout("/usr/bin/true", &[], Duration::from_secs(2))
        .unwrap();
    assert!(output.success);
}
