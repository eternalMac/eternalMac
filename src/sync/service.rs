use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::tooling::mutagen::SYNC_MODE_TWO_WAY_RESOLVED;

pub fn normalize_local_path(value: &str, home: &Path, cwd: &Path) -> Result<String> {
    if value.trim().is_empty() {
        bail!("local sync path cannot be empty");
    }
    let expanded = if value == "~" {
        home.to_path_buf()
    } else if let Some(relative) = value.strip_prefix("~/") {
        home.join(relative.trim_start_matches('/'))
    } else if value.starts_with('~') {
        bail!("use an absolute local path instead of a named-user home shortcut");
    } else {
        PathBuf::from(value)
    };
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized
        .to_str()
        .context("local sync path is not valid Unicode")?
        .to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pair {
    pub name: String,
    pub local: String,
    pub remote: String,
    pub mode: String,
}

pub fn normalize_mode(mode: Option<&str>) -> String {
    let Some(raw_mode) = mode else {
        return SYNC_MODE_TWO_WAY_RESOLVED.into();
    };

    let normalized = raw_mode.trim().to_ascii_lowercase().replace('_', "-");
    if normalized == SYNC_MODE_TWO_WAY_RESOLVED {
        return normalized;
    }

    SYNC_MODE_TWO_WAY_RESOLVED.into()
}

pub fn build_pair(name: &str, local: &str, remote: &str, mode: Option<&str>) -> Pair {
    Pair {
        name: name.into(),
        local: local.into(),
        remote: remote.into(),
        mode: normalize_mode(mode),
    }
}
