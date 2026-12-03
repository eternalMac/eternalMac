use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::process::runner::{command_failed, Runner};

pub const SYNC_MODE_TWO_WAY_RESOLVED: &str = "two-way-resolved";

pub fn configuration_args(identifier: &str) -> Vec<String> {
    vec![
        "sync".into(),
        "list".into(),
        "--template".into(),
        "{{ json . }}".into(),
        identifier.into(),
    ]
}

pub fn verify_live_configuration<R: Runner>(
    runner: &R,
    identifier: &str,
    mode: &str,
    ignore_paths: &[String],
) -> Result<()> {
    #[derive(Deserialize)]
    struct Ignore {
        #[serde(default)]
        paths: Vec<String>,
    }
    #[derive(Deserialize)]
    struct Configuration {
        identifier: String,
        mode: String,
        ignore: Ignore,
    }
    let args = configuration_args(identifier);
    let output = runner.run("mutagen", &args)?;
    if !output.success {
        return Err(command_failed("mutagen", &args, &output));
    }
    let sessions: Vec<Configuration> =
        serde_json::from_str(&output.stdout).context("reading live Mutagen configuration")?;
    let [session] = sessions.as_slice() else {
        bail!("Mutagen session `{identifier}` could not be uniquely verified");
    };
    // Mutagen prepends global defaults before the CLI's ordered ignore rules.
    // A later negation must not silently undo the requested exclusions.
    if session.identifier != identifier
        || session.mode != mode
        || !session.ignore.paths.ends_with(ignore_paths)
    {
        bail!("Mutagen session `{identifier}` has different live mode or exclusions; resolve the mismatch before reusing it");
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedSession {
    pub name: String,
    pub identifier: Option<String>,
    pub alpha_url: Option<String>,
    pub beta_url: Option<String>,
    pub status: Option<String>,
    pub has_problems: bool,
}

pub fn build_create_args(name: &str, local: &str, remote: &str) -> Vec<String> {
    build_create_args_with_ignores(name, local, remote, &[])
}

pub fn build_create_args_with_ignores(
    name: &str,
    local: &str,
    remote: &str,
    ignore_paths: &[String],
) -> Vec<String> {
    let mut args = vec![
        "sync".into(),
        "create".into(),
        "--name".into(),
        name.into(),
        "--sync-mode".into(),
        SYNC_MODE_TWO_WAY_RESOLVED.into(),
    ];
    for ignore_path in ignore_paths {
        args.push("--ignore".into());
        // Mutagen's StringSlice flag parses each argument as CSV, even when
        // passed directly without a shell. Keep a pattern as a single field.
        args.push(if ignore_path.contains([',', '"', '\n', '\r']) {
            format!("\"{}\"", ignore_path.replace('"', "\"\""))
        } else {
            ignore_path.clone()
        });
    }
    args.push(local.into());
    args.push(remote.into());
    args
}

pub fn list_args() -> Vec<String> {
    vec!["sync".into(), "list".into()]
}

pub fn parse_list_output(output: &str) -> Vec<ListedSession> {
    #[derive(Clone, Copy)]
    enum Section {
        Alpha,
        Beta,
    }

    fn push_if_complete(sessions: &mut Vec<ListedSession>, current: &mut Option<ListedSession>) {
        if let Some(session) = current.take() {
            sessions.push(session);
        }
    }

    let mut sessions = Vec::new();
    let mut current: Option<ListedSession> = None;
    let mut section: Option<Section> = None;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            section = None;
            continue;
        }
        if line.len() >= 3 && line.chars().all(|character| character == '-') {
            push_if_complete(&mut sessions, &mut current);
            section = None;
            continue;
        }

        if let Some(name) = line.strip_prefix("Name:") {
            push_if_complete(&mut sessions, &mut current);
            current = Some(ListedSession {
                name: name.trim().to_string(),
                identifier: None,
                alpha_url: None,
                beta_url: None,
                status: None,
                has_problems: false,
            });
            section = None;
            continue;
        }

        if current.is_none() && line.starts_with("Identifier:") {
            current = Some(ListedSession {
                name: String::new(),
                identifier: None,
                alpha_url: None,
                beta_url: None,
                status: None,
                has_problems: false,
            });
        }
        let Some(session) = current.as_mut() else {
            continue;
        };

        // These diagnostics are independent of Status: a session may be
        // watching for changes while some of its files cannot synchronize.
        if ["Scan problems:", "Transition problems:", "Conflicts:"]
            .iter()
            .any(|prefix| {
                line.strip_prefix(prefix)
                    .is_some_and(|value| value.trim() != "0")
            })
            || line
                .strip_prefix("Last error:")
                .is_some_and(|value| !value.trim().is_empty())
        {
            session.has_problems = true;
            continue;
        }

        if let Some(identifier) = line.strip_prefix("Identifier:") {
            session.identifier = Some(identifier.trim().to_string());
            continue;
        }

        if let Some(status) = line.strip_prefix("Status:") {
            session.status = Some(status.trim().to_string());
            continue;
        }

        match line {
            "Alpha:" => {
                section = Some(Section::Alpha);
                continue;
            }
            "Beta:" => {
                section = Some(Section::Beta);
                continue;
            }
            _ => {}
        }

        if let Some(url) = line.strip_prefix("URL:") {
            match section {
                Some(Section::Alpha) => session.alpha_url = Some(url.trim().to_string()),
                Some(Section::Beta) => session.beta_url = Some(url.trim().to_string()),
                None => {}
            }
        }
    }

    push_if_complete(&mut sessions, &mut current);
    sessions
}
