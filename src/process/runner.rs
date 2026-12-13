use std::borrow::Cow;
use std::io::{ErrorKind, Read};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};

#[derive(Debug, Clone)]
pub struct Output {
    pub stdout: String,
    pub stderr: String,
    pub success: bool,
    pub exit_code: Option<i32>,
}

pub trait Runner {
    fn run(&self, program: &str, args: &[String]) -> Result<Output>;

    fn run_with_timeout(
        &self,
        program: &str,
        args: &[String],
        _timeout: Duration,
    ) -> Result<Output> {
        self.run(program, args)
    }

    fn run_interactive(&self, program: &str, args: &[String]) -> Result<Output> {
        self.run(program, args)
    }
}

/// Applies one budget to all subprocesses in a reconciliation iteration.
pub struct DeadlineRunner<'a, R> {
    runner: &'a R,
    deadline: Instant,
}

impl<'a, R: Runner> DeadlineRunner<'a, R> {
    pub fn new(runner: &'a R, budget: Duration) -> Self {
        Self {
            runner,
            deadline: Instant::now() + budget,
        }
    }
}

impl<R: Runner> Runner for DeadlineRunner<'_, R> {
    fn run(&self, program: &str, args: &[String]) -> Result<Output> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(anyhow!(
                "daemon iteration deadline exceeded before running {program}"
            ));
        }
        self.runner
            .run_with_timeout(program, args, remaining.min(Duration::from_secs(15)))
    }
}

pub fn command_failed(program: &str, args: &[String], output: &Output) -> anyhow::Error {
    let mut message = format!("command failed: {program} {}", args.join(" "));
    let stdout = output.stdout.trim();
    let stderr = output.stderr.trim();

    if !stdout.is_empty() {
        message.push_str(&format!("; stdout: {stdout}"));
    }
    if !stderr.is_empty() {
        message.push_str(&format!("; stderr: {stderr}"));
    }

    anyhow!(message)
}

#[derive(Debug, Default, Clone)]
pub struct SystemRunner;

fn prepare_command_args<'a>(
    program: &str,
    args: &'a [String],
) -> Result<(Cow<'a, [String]>, Option<tempfile::TempDir>)> {
    if Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        != Some("et")
        || args
            .iter()
            .any(|arg| arg == "--logdir" || arg.starts_with("--logdir="))
    {
        return Ok((Cow::Borrowed(args), None));
    }
    // ET exclusively creates second-resolution log filenames. Separate private
    // directories prevent rapid or concurrent clients from aborting on collision.
    // Keep the guard until the child (including an interactive session) finishes.
    let logs = tempfile::Builder::new()
        .prefix("eternalmac-et-")
        .tempdir()
        .context("creating temporary Eternal Terminal log directory")?;
    let mut prepared = vec![
        "--logdir".into(),
        logs.path().to_string_lossy().into_owned(),
    ];
    prepared.extend_from_slice(args);
    Ok((Cow::Owned(prepared), Some(logs)))
}

// Keep user-wide rclone remotes, filters and RC listeners out of managed mounts.
pub(crate) fn external_command(program: &str, candidate: &str) -> Command {
    let mut cmd = Command::new(candidate);
    if program == "rclone" {
        for (key, _) in std::env::vars_os() {
            if key.as_encoded_bytes().starts_with(b"RCLONE_") {
                cmd.env_remove(key);
            }
        }
    }
    cmd
}

impl Runner for SystemRunner {
    fn run_with_timeout(
        &self,
        program: &str,
        args: &[String],
        timeout: Duration,
    ) -> Result<Output> {
        if timeout.is_zero() {
            return Err(anyhow!("command timed out before starting: {program}"));
        }
        let (args, _logs) = prepare_command_args(program, args)?;
        let started = Instant::now();
        for candidate in candidate_program_paths(program) {
            let child = external_command(program, &candidate)
                .args(args.as_ref())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0)
                .spawn();
            match child {
                Ok(child) => {
                    return capture_with_timeout(child, started, timeout)
                        .with_context(|| format!("running {program} with a deadline"))
                }
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error).with_context(|| format!("running {program}")),
            }
        }
        Err(anyhow!("command not found: {program}"))
    }

    fn run(&self, program: &str, args: &[String]) -> Result<Output> {
        let (args, _logs) = prepare_command_args(program, args)?;
        let candidates = candidate_program_paths(program);
        let mut last_error = None;

        for candidate in &candidates {
            match external_command(program, candidate)
                .args(args.as_ref())
                .output()
            {
                Ok(output) => {
                    return Ok(Output {
                        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                        success: output.status.success(),
                        exit_code: output.status.code(),
                    });
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    last_error = Some(error);
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("running {program}"));
                }
            }
        }

        let searched = candidates.join(", ");
        Err(last_error
            .unwrap_or_else(|| std::io::Error::new(ErrorKind::NotFound, "command not found")))
        .with_context(|| format!("running {program}; searched {searched}"))
    }

    fn run_interactive(&self, program: &str, args: &[String]) -> Result<Output> {
        let (args, _logs) = prepare_command_args(program, args)?;
        let candidates = candidate_program_paths(program);
        let mut last_error = None;

        for candidate in &candidates {
            match external_command(program, candidate)
                .args(args.as_ref())
                .status()
            {
                Ok(status) => {
                    return Ok(Output {
                        stdout: String::new(),
                        stderr: String::new(),
                        success: status.success(),
                        exit_code: status.code(),
                    });
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    last_error = Some(error);
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("running {program}"));
                }
            }
        }

        let searched = candidates.join(", ");
        Err(last_error
            .unwrap_or_else(|| std::io::Error::new(ErrorKind::NotFound, "command not found")))
        .with_context(|| format!("running {program}; searched {searched}"))
    }
}

struct ChildGroup {
    child: Child,
    completed: bool,
}

impl Drop for ChildGroup {
    fn drop(&mut self) {
        if !self.completed {
            // The child was spawned in its own process group. Kill descendants
            // too: they can hold captured pipes open after the parent exits.
            unsafe {
                libc::kill(-(self.child.id() as i32), libc::SIGKILL);
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn set_nonblocking(pipe: &impl AsRawFd) -> std::io::Result<()> {
    let fd = pipe.as_raw_fd();
    // The borrowed pipe owns a valid descriptor for both fcntl calls.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn drain_available(pipe: &mut impl Read, captured: &mut Vec<u8>) -> std::io::Result<bool> {
    let mut buffer = [0; 16 * 1024];
    // Bound each drain so continuous output cannot starve deadline checks or
    // the other stream. Cap memory when a misbehaving probe floods its output.
    for _ in 0..16 {
        match pipe.read(&mut buffer) {
            Ok(0) => return Ok(true),
            Ok(count) => {
                if captured.len() + count > 8 * 1024 * 1024 {
                    return Err(std::io::Error::other("command output exceeded 8 MiB"));
                }
                captured.extend_from_slice(&buffer[..count]);
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(false),
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

fn capture_with_timeout(child: Child, started: Instant, timeout: Duration) -> Result<Output> {
    let mut group = ChildGroup {
        child,
        completed: false,
    };
    let mut stdout = group
        .child
        .stdout
        .take()
        .context("opening captured stdout")?;
    let mut stderr = group
        .child
        .stderr
        .take()
        .context("opening captured stderr")?;
    set_nonblocking(&stdout)?;
    set_nonblocking(&stderr)?;
    let (mut captured_stdout, mut captured_stderr) = (Vec::new(), Vec::new());
    let mut status = None;
    loop {
        if started.elapsed() >= timeout {
            return Err(anyhow!(
                "command timed out after {:.1} seconds",
                timeout.as_secs_f64()
            ));
        }
        let stdout_done = drain_available(&mut stdout, &mut captured_stdout)?;
        let stderr_done = drain_available(&mut stderr, &mut captured_stderr)?;
        // Keep the leader unreaped while descendants may still own a pipe.
        // Its PID must remain reserved until group cleanup is no longer needed.
        if status.is_none() && stdout_done && stderr_done {
            status = group.child.try_wait()?;
        }
        if let Some(status) = status.filter(|_| stdout_done && stderr_done) {
            group.completed = true;
            return Ok(Output {
                stdout: String::from_utf8_lossy(&captured_stdout).into_owned(),
                stderr: String::from_utf8_lossy(&captured_stderr).into_owned(),
                success: status.success(),
                exit_code: status.code(),
            });
        }
        std::thread::sleep(
            Duration::from_millis(10).min(timeout.saturating_sub(started.elapsed())),
        );
    }
}

pub(crate) fn candidate_program_paths(program: &str) -> Vec<String> {
    if Path::new(program).components().count() > 1 {
        return vec![program.to_string()];
    }

    let mut candidates = vec![
        program.to_string(),
        format!("/opt/homebrew/bin/{program}"),
        format!("/usr/local/bin/{program}"),
    ];

    if program == "tailscale" {
        candidates.push("/Applications/Tailscale.app/Contents/MacOS/Tailscale".to_string());
    }

    if program == "ping" {
        candidates.push("/sbin/ping".to_string());
    }

    dedupe(candidates)
}

fn dedupe(values: Vec<String>) -> Vec<String> {
    let mut unique = Vec::with_capacity(values.len());
    for value in values {
        if !unique.contains(&value) {
            unique.push(value);
        }
    }
    unique
}

#[cfg(test)]
mod tests {
    use super::candidate_program_paths;

    #[test]
    fn candidate_program_paths_cover_homebrew_locations_for_named_commands() {
        assert_eq!(
            candidate_program_paths("tmux"),
            vec![
                "tmux".to_string(),
                "/opt/homebrew/bin/tmux".to_string(),
                "/usr/local/bin/tmux".to_string(),
            ]
        );
    }

    #[test]
    fn candidate_program_paths_include_tailscale_app_binary() {
        assert_eq!(
            candidate_program_paths("tailscale"),
            vec![
                "tailscale".to_string(),
                "/opt/homebrew/bin/tailscale".to_string(),
                "/usr/local/bin/tailscale".to_string(),
                "/Applications/Tailscale.app/Contents/MacOS/Tailscale".to_string(),
            ]
        );
    }

    #[test]
    fn candidate_program_paths_include_sbin_ping() {
        assert_eq!(
            candidate_program_paths("ping"),
            vec![
                "ping".to_string(),
                "/opt/homebrew/bin/ping".to_string(),
                "/usr/local/bin/ping".to_string(),
                "/sbin/ping".to_string(),
            ]
        );
    }

    #[test]
    fn candidate_program_paths_do_not_expand_explicit_paths() {
        assert_eq!(
            candidate_program_paths("/Users/me/bin/custom"),
            vec!["/Users/me/bin/custom".to_string()]
        );
    }
}
