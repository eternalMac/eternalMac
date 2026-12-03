use std::time::{Duration, Instant};

use eternalmac::process::runner::{Runner, SystemRunner};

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
