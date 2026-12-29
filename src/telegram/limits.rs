//! Local-day estimates for billable submissions. Unknown provider outcomes retain their charge.
use crate::store;
use anyhow::{Context, Result, ensure};
use std::{collections::BTreeMap, path::Path, process::Command};

type Ledger = BTreeMap<String, BTreeMap<String, f64>>;

fn read(path: &Path) -> Result<Ledger> {
    if path.try_exists()? {
        store::read(path)
    } else {
        Ok(Ledger::new())
    }
}

pub(super) fn today() -> Result<String> {
    let result = store::checked(Command::new("/usr/bin/date").arg("+%F"))?;
    let day = String::from_utf8(result.stdout)?.trim().to_owned();
    ensure!(day.len() == 10, "invalid local date");
    Ok(day)
}

pub(super) fn estimate(seconds: f64, hourly: f64) -> Result<f64> {
    let value = seconds / 3600.0 * hourly;
    ensure!(
        seconds.is_finite() && seconds >= 0.0 && value.is_finite() && value >= 0.0,
        "invalid ASR cost estimate"
    );
    Ok(value)
}

pub(super) fn spent(path: &Path) -> Result<f64> {
    Ok(read(path)?
        .get(&today()?)
        .map_or(0.0, |parts| parts.values().sum()))
}

/// Only one bot submission can be between its budget write and the ASR request intent.
pub(super) fn reserve(
    path: &Path,
    episode: &str,
    revision: &str,
    part: usize,
    cost: f64,
) -> Result<()> {
    let number: u32 = revision
        .strip_prefix('r')
        .context("invalid ASR revision")?
        .parse()?;
    store::save(
        &path.with_file_name("reservation.json"),
        &(episode, number, part),
    )?;
    record(path, &format!("{episode}/{revision}/{part}"), cost)
}

pub(super) fn reconcile(path: &Path, root: &Path) -> Result<()> {
    let marker = path.with_file_name("reservation.json");
    if !marker.try_exists()? {
        return Ok(());
    }
    let (episode, number, part): (String, u32, usize) = store::read(&marker)?;
    let dir = crate::episode(root, &episode)?.join(format!("r{number}/part-{part:04}"));
    if !dir.join("request.json").try_exists()?
        && !dir.join("asr.raw.json").try_exists()?
        && !dir.join("blake3.json").try_exists()?
    {
        rejected(path, &format!("{episode}/r{number}/{part}"))?;
    }
    std::fs::remove_file(marker)?;
    Ok(())
}
fn record(path: &Path, key: &str, cost: f64) -> Result<()> {
    let mut ledger = read(path)?;
    if ledger.values().any(|parts| parts.contains_key(key)) {
        return Ok(());
    }
    ledger
        .entry(today()?)
        .or_default()
        .insert(key.to_owned(), cost);
    store::save(path, &ledger)
}

pub(super) fn rejected(path: &Path, key: &str) -> Result<()> {
    let mut ledger = read(path)?;
    for parts in ledger.values_mut() {
        parts.remove(key);
    }
    store::save(path, &ledger)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unfinished_reservation_needs_a_durable_request_to_count() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("episodes/saved/r1/part-0000");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(root.path().join("episodes/saved/metadata.json"), "{}")?;
        let path = root.path().join("ledger.json");
        reserve(&path, "saved", "r1", 0, 0.2)?;
        reconcile(&path, root.path())?;
        assert_eq!(spent(&path)?, 0.0);
        reserve(&path, "saved", "r1", 0, 0.2)?;
        std::fs::write(dir.join("request.json"), "{}")?;
        reconcile(&path, root.path())?;
        reconcile(&path, root.path())?;
        assert_eq!(spent(&path)?, 0.2);
        Ok(())
    }

    #[test]
    fn retry_across_midnight_does_not_charge_twice() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("ledger.json");
        let key = "episode/r1/2";
        store::save(
            &path,
            &Ledger::from([("2000-01-01".into(), BTreeMap::from([(key.to_owned(), 0.2)]))]),
        )?;
        record(&path, key, 0.2)?;
        assert_eq!(spent(&path)?, 0.0);
        record(&path, "episode/r1/3", 0.1)?;
        assert_eq!(spent(&path)?, 0.1);
        rejected(&path, "episode/r1/3")?;
        assert_eq!(spent(&path)?, 0.0);
        assert_eq!(read(&path)?["2000-01-01"][key], 0.2);
        Ok(())
    }
}
