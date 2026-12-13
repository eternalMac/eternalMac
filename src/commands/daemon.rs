use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::Result;

use crate::app::context::AppContext;

const DAEMON_INTERVAL: Duration = Duration::from_secs(30);

fn run_server_iteration(context: &AppContext) {
    if let Err(error) =
        crate::daemon::server::run_once(&context.paths, &context.store, &context.runner)
    {
        eprintln!("server daemon iteration failed: {error:#}");
        if let Err(save_error) = crate::daemon::server::save_failure_state(&context.store, &error) {
            eprintln!("server daemon state snapshot failed: {save_error:#}");
        }
    }
}

#[derive(Default)]
struct RestoreWorker(Option<JoinHandle<()>>);

impl RestoreWorker {
    fn schedule(&mut self, roots: Vec<String>, executable: PathBuf) -> Result<()> {
        // One worker serializes startup attempts. Each child takes the config
        // lock and rechecks that the root still exists and is enabled.
        if self.0.as_ref().is_some_and(|job| !job.is_finished()) {
            return Ok(());
        }
        if let Some(job) = self.0.take() {
            if job.join().is_err() {
                eprintln!("cached restore worker exited unexpectedly");
            }
        }
        if roots.is_empty() {
            return Ok(());
        }
        self.0 = Some(thread::Builder::new().spawn(move || {
            for name in roots {
                let child = Command::new(&executable)
                    .args(["sync", "mount", &name, "--restore"])
                    .stdin(Stdio::null())
                    .status();
                match child {
                    Ok(status) if status.success() => {}
                    Ok(status) => eprintln!("cached restore {name} exited with {status}"),
                    Err(error) => eprintln!("could not restore cached root {name}: {error}"),
                }
            }
        })?);
        Ok(())
    }
}

pub fn run_server() -> Result<()> {
    let context = AppContext::from_env()?;
    loop {
        run_server_iteration(&context);
        thread::sleep(DAEMON_INTERVAL);
    }
}

pub fn run_client() -> Result<()> {
    let context = AppContext::from_env()?;
    let executable = std::env::current_exe()?;
    let mut worker = RestoreWorker::default();
    loop {
        match crate::daemon::client::refresh(&context.paths, &context.store, &context.runner) {
            Ok(roots) => {
                if let Err(error) = worker.schedule(roots, executable.clone()) {
                    eprintln!("could not start cached restore worker: {error:#}");
                }
            }
            Err(error) => {
                eprintln!("client daemon iteration failed: {error:#}");
                if let Err(save_error) =
                    crate::daemon::client::save_failure_state(&context.store, &error)
                {
                    eprintln!("client daemon state snapshot failed: {save_error:#}");
                }
            }
        }
        thread::sleep(DAEMON_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn restores_are_serialized_and_dont_overlap_across_refreshes() {
        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("fake client");
        fs::write(&executable, "#!/bin/sh\necho \"$@\" >> \"$0.log\"\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let (release, ready) = std::sync::mpsc::channel();
        let mut worker = RestoreWorker(Some(thread::spawn(move || ready.recv().unwrap())));
        worker
            .schedule(vec!["overlap".into()], executable.clone())
            .unwrap();
        release.send(()).unwrap();
        worker.0.take().unwrap().join().unwrap();
        worker
            .schedule(vec!["one".into(), "two".into()], executable.clone())
            .unwrap();
        worker.0.take().unwrap().join().unwrap();
        assert_eq!(
            fs::read_to_string(executable.with_extension("log")).unwrap(),
            "sync mount one --restore\nsync mount two --restore\n"
        );
    }
}
