//! Offline maintenance of the private rclone 1.76 SFTP cache.
//! Unknown layouts fail closed. No entry here points into the mounted tree.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use toml::value::{Datetime, Offset};

type Timestamp = (i64, u32);

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "PascalCase")]
struct Record {
    mod_time: String,
    #[serde(rename = "ATime")]
    access_time: String,
    size: u64,
    // rclone emits null for an empty file. A missing field is a different schema.
    #[serde(rename = "Rs", deserialize_with = "Deserialize::deserialize")]
    ranges: Option<Vec<Range>>,
    fingerprint: String,
    dirty: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "PascalCase")]
struct Range {
    pos: u64,
    size: u64,
}

// Go records RFC 3339 with a local offset and variable subsecond precision.
// Reuse the TOML date parser and compare absolute seconds plus nanoseconds.
fn timestamp(raw: &str) -> Result<Timestamp> {
    let stamp: Datetime = raw.parse()?;
    let date = stamp.date.context("missing date")?;
    let time = stamp.time.context("missing time")?;
    let minutes = match stamp.offset.context("missing time zone")? {
        Offset::Z => 0,
        Offset::Custom { minutes } => i64::from(minutes),
    };
    // Count days from March 1 of year zero, placing leap days at year end.
    let year = i64::from(date.year) - i64::from(date.month <= 2);
    let month = (i64::from(date.month) + 9) % 12;
    let days = 365 * year + year / 4 - year / 100
        + year / 400
        + (153 * month + 2) / 5
        + i64::from(date.day)
        - 1;
    let seconds = days * 86400
        + i64::from(time.hour) * 3600
        + (i64::from(time.minute) - minutes) * 60
        + i64::from(time.second.context("missing seconds")?);
    Ok((seconds, time.nanosecond.unwrap_or(0)))
}

fn validate(path: &Path, len: u64) -> Result<Timestamp> {
    let input = std::io::BufReader::new(fs::File::open(path)?);
    let record: Record = serde_json::from_reader(input)?;
    ensure!(!record.dirty, "pending changes in rclone cache");
    ensure!(record.size == len, "cache file size mismatch");
    let remote_time = record
        .fingerprint
        .strip_prefix(&format!("{len},"))
        .and_then(|s| s.strip_suffix(" +0000 UTC"))
        .context("unknown SFTP fingerprint")?;
    timestamp(&format!("{remote_time}Z"))?;
    timestamp(&record.mod_time)?;
    let mut end = 0;
    for range in record.ranges.unwrap_or_default() {
        ensure!(range.pos >= end && range.size != 0, "invalid cache ranges");
        end = range
            .pos
            .checked_add(range.size)
            .context("cache range overflow")?;
        ensure!(end <= len, "cache range exceeds file size");
    }
    timestamp(&record.access_time)
}

fn inventory(root: &Path, device: u64) -> Result<BTreeMap<PathBuf, u64>> {
    let mut files = BTreeMap::new();
    let mut stack = vec![root.to_owned()];
    while let Some(path) = stack.pop() {
        let info = match path.symlink_metadata() {
            Err(e) if e.kind() == ErrorKind::NotFound && path == root => continue,
            result => result?,
        };
        ensure!(info.dev() == device, "unexpected mount in VFS cache");
        if info.is_dir() {
            for child in fs::read_dir(&path)? {
                stack.push(child?.path());
            }
        } else {
            ensure!(
                info.is_file() && info.nlink() == 1 && path != root,
                "unexpected cache entry {}",
                path.display()
            );
            files.insert(path.strip_prefix(root)?.to_owned(), info.len());
        }
    }
    Ok(files)
}

fn clean_entries(cache: &Path) -> Result<Vec<(Timestamp, PathBuf)>> {
    let info = match cache.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        result => result?,
    };
    ensure!(info.is_dir(), "invalid cache directory");
    let metadata = cache.join("vfsMeta");
    let data = inventory(&cache.join("vfs"), info.dev())?;
    let records = inventory(&metadata, info.dev())?;
    ensure!(
        data.keys().eq(records.keys()),
        "unpaired rclone cache files"
    );
    let mut entries = Vec::with_capacity(data.len());
    for (path, len) in data {
        let mut parts = path.iter();
        let backend = parts.next().and_then(|s| s.to_str()).unwrap_or_default();
        ensure!(
            backend.starts_with(":sftp{") && backend.ends_with('}') && parts.next().is_some(),
            "unexpected cache backend {backend}"
        );
        let access = validate(&metadata.join(&path), len)
            .with_context(|| format!("cannot verify cached file {}", path.display()))?;
        entries.push((access, path));
    }
    Ok(entries)
}

pub fn check_clean(cache: &Path) -> Result<()> {
    clean_entries(cache).map(|_| ())
}

/// Caller must hold the configuration lock and verify a clean unmount and
/// rclone process exit. Check the entire tree before removing either half.
pub fn trim(cache: &Path, max_files: u32) -> Result<usize> {
    ensure!(max_files > 0, "cache file limit must be positive");
    retain(cache, max_files as usize)
}

/// Explicit --clear-cache only. Keep unrelated files and the remote binding.
pub(super) fn purge(cache: &Path) -> Result<usize> {
    retain(cache, 0)
}

fn retain(cache: &Path, max_files: usize) -> Result<usize> {
    let mut entries = clean_entries(cache)?;
    let count = entries.len().saturating_sub(max_files);
    if count > 0 {
        entries.sort_unstable();
        for (_, path) in entries.into_iter().take(count) {
            fs::remove_file(cache.join("vfs").join(&path))?;
            fs::remove_file(cache.join("vfsMeta").join(path))?;
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use serde_json::{json, Value};
    use tempfile::tempdir;

    use super::*;

    const NOW: &str = "2026-12-13T11:42:58.819019-08:00";

    fn fixture(cache: &Path, name: &str, accessed: &str) -> (PathBuf, PathBuf) {
        let relative = Path::new(":sftp{lrIDq}/Repo X").join(name);
        let data = cache.join("vfs").join(&relative);
        let meta = cache.join("vfsMeta").join(&relative);
        fs::create_dir_all(data.parent().unwrap()).unwrap();
        fs::create_dir_all(meta.parent().unwrap()).unwrap();
        fs::write(&data, b"hello\n").unwrap();
        let metadata = json!({
            "ModTime": NOW, "ATime": accessed, "Size": 6,
            "Rs": [{"Pos": 0, "Size": 6}],
            "Fingerprint": "6,2026-12-13 19:41:05 +0000 UTC", "Dirty": false
        });
        fs::write(&meta, metadata.to_string()).unwrap();
        (data, meta)
    }

    #[test]
    fn keeps_newest_by_access_across_timezone_and_date_boundaries() {
        let home = tempdir().unwrap();
        let cache = home.path();
        assert_eq!(trim(cache, 2).unwrap(), 0);
        let (old, old_meta) = fixture(cache, "nested/old", "2027-01-01T00:00:00.9+01:00");
        let (newer, _) = fixture(cache, "newer", "2026-12-31T23:00:00.900000001Z");
        let (newest, _) = fixture(cache, "newest", "2026-12-31T15:00:01-08:00");
        assert_eq!(trim(cache, 2).unwrap(), 1);
        assert!(!old.exists() && !old_meta.exists());
        assert_eq!(trim(cache, 1).unwrap(), 1);
        assert!(!newer.exists());
        assert!(newest.exists());
        assert_eq!(trim(cache, 1).unwrap(), 0);
    }

    #[test]
    fn recognizes_sparse_reads_and_empty_files() {
        let home = tempdir().unwrap();
        let cache = home.path();
        let (_, sparse_meta) = fixture(cache, "sparse", NOW);
        let (empty, empty_meta) = fixture(cache, "empty", NOW);
        fs::write(empty, []).unwrap();
        let mut record: Value = serde_json::from_slice(&fs::read(&sparse_meta).unwrap()).unwrap();
        record["Rs"] = json!([{"Pos": 1, "Size": 2}, {"Pos": 5, "Size": 1}]);
        fs::write(sparse_meta, record.to_string()).unwrap();
        record["Size"] = json!(0);
        record["Rs"] = Value::Null;
        record["Fingerprint"] = json!("0,2026-12-13 19:41:05 +0000 UTC");
        fs::write(empty_meta, record.to_string()).unwrap();
        check_clean(cache).unwrap();
        assert_eq!(trim(cache, 1).unwrap(), 1);
    }

    #[test]
    fn uncertain_metadata_prevents_all_evictions() {
        let home = tempdir().unwrap();
        let cache = home.path();
        let (first, _) = fixture(cache, "first", NOW);
        let (second, _) = fixture(cache, "second", NOW);
        let (_, meta) = fixture(cache, "other", NOW);
        let original: Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
        for (key, value) in [
            ("Dirty", json!(true)),
            ("Fingerprint", json!("")),
            ("Fingerprint", json!("3,2026-12-13 19:41:05 +0000 UTC")),
            ("Size", json!(5)),
            ("ATime", json!("2026-12-13T11:42:58")),
            ("Rs", json!([{"Pos": 1, "Size": 6}])),
            ("Rs", json!([{"Pos": u64::MAX, "Size": 1}])),
            ("Rs", json!([{"Pos": 0, "Size": 3}, {"Pos": 2, "Size": 2}])),
            ("Unknown", json!(false)),
        ] {
            let mut record = original.clone();
            record[key] = value;
            fs::write(&meta, record.to_string()).unwrap();
            assert!(check_clean(cache).is_err(), "{record}");
            assert!(trim(cache, 1).is_err());
        }
        for key in ["Rs", "Dirty"] {
            let mut record = original.clone();
            record.as_object_mut().unwrap().remove(key);
            fs::write(&meta, record.to_string()).unwrap();
            assert!(trim(cache, 1).is_err());
        }
        fs::write(&meta, b"{").unwrap();
        assert!(trim(cache, 1).is_err());
        fs::remove_file(&meta).unwrap();
        assert!(trim(cache, 1).is_err());
        assert!(first.exists() && second.exists());
    }

    #[test]
    fn refuses_unknown_backends_and_zero_limit() {
        let home = tempdir().unwrap();
        let cache = home.path();
        fixture(cache, "file", NOW);
        assert!(trim(cache, 0).is_err());
        for directory in ["vfs", "vfsMeta"] {
            let directory = cache.join(directory);
            fs::rename(directory.join(":sftp{lrIDq}"), directory.join("other")).unwrap();
        }
        assert!(check_clean(cache).is_err());
        assert!(trim(cache, 1).is_err());
    }

    #[test]
    fn explicit_purge_only_reclaims_verified_clean_entries() {
        let home = tempdir().unwrap();
        let cache = home.path();
        let (data, meta) = fixture(cache, "clean", NOW);
        let marker = cache.join("unrelated");
        fs::write(&marker, "retain").unwrap();
        let original = fs::read(&meta).unwrap();
        fs::write(&meta, b"{}").unwrap();
        assert!(purge(cache).is_err());
        assert!(data.exists());
        fs::write(&meta, original).unwrap();
        assert_eq!(purge(cache).unwrap(), 1);
        assert!(!data.exists() && !meta.exists());
        assert!(marker.exists());
    }

    #[test]
    fn never_follows_links_or_removes_unpaired_records() {
        let home = tempdir().unwrap();
        let cache = home.path();
        let (data, meta) = fixture(cache, "file", NOW);
        let linked = cache.join("linked");
        fs::hard_link(&data, &linked).unwrap();
        assert!(check_clean(cache).is_err());
        fs::remove_file(&data).unwrap();
        assert!(check_clean(cache).is_err());
        symlink(&linked, &data).unwrap();
        assert!(trim(cache, 1).is_err());
        fs::remove_file(&data).unwrap();
        fs::rename(&linked, &data).unwrap();
        fs::rename(cache.join("vfsMeta"), &linked).unwrap();
        symlink(&linked, cache.join("vfsMeta")).unwrap();
        assert!(trim(cache, 1).is_err());
        assert!(data.exists() && meta.exists());
    }
}
