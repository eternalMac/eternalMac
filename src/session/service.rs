use anyhow::{bail, Result};

pub fn validate_name(name: &str) -> Result<()> {
    if name.is_empty() || name.trim() != name {
        bail!("session name cannot be blank or have leading/trailing whitespace");
    }
    if name
        .chars()
        .any(|ch| ch.is_control() || ch == '.' || ch == ':')
    {
        bail!("session name cannot contain dots, colons, or control characters");
    }
    Ok(())
}

pub fn pin(mut existing: Vec<String>, name: &str) -> Vec<String> {
    if existing.iter().any(|candidate| candidate == name) {
        return existing;
    }
    existing.push(name.to_string());
    existing
}

pub fn unpin(existing: Vec<String>, name: &str) -> Vec<String> {
    existing
        .into_iter()
        .filter(|candidate| candidate != name)
        .collect()
}
