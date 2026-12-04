use crate::{
    media::{self, Audio, Part},
    render::Response,
    store::*,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

#[derive(Debug, Deserialize, Serialize, PartialEq, Clone)]
pub struct Settings {
    pub model: String,
    pub language: Option<String>,
    pub keyterms: Vec<String>,
    #[serde(default)]
    pub vad: bool,
}
#[derive(Deserialize, Serialize)]
pub struct Plan {
    pub settings: Settings,
    pub audio_hash: String,
    pub duration: f64,
    pub parts: Vec<Part>,
}
fn convert(settings: &Settings, input: &Path) -> Command {
    let mut cmd = Command::new("elevenlabs");
    cmd.args([
        "speech-to-text",
        "convert",
        "--retries",
        "0",
        "--format",
        "raw",
        "--model-id",
        &settings.model,
        "--diarize",
        "true",
        "--tag-audio-events",
        "true",
        "--timestamps-granularity",
        "word",
        "--no-verbatim",
        "false",
        "--file",
    ])
    .arg(input);
    if let Some(lang) = &settings.language {
        cmd.args(["--language-code", lang]);
    }
    for term in &settings.keyterms {
        cmd.arg("--keyterms").arg(term);
    }
    cmd
}
fn validate_response(bytes: &[u8], part: &Part) -> Result<()> {
    let response = serde_json::from_slice(bytes)?;
    crate::render::segments(vec![(response, part.clone())])?;
    Ok(())
}

fn saved_part(dir: &Path, part: &Part) -> Result<bool> {
    let raw = dir.join("asr.raw.json");
    if !raw.try_exists()? {
        return Ok(false);
    }
    if dir.join("blake3.json").try_exists()? {
        return Ok(true);
    }
    // Older versions could publish an invalid raw response before committing its checksum.
    let check = validate_response(&fs::read(raw)?, part);
    if check.is_err() && dir.join("request.json").try_exists()? {
        return Ok(false);
    }
    check?;
    Ok(true)
}

pub(crate) fn checkpoints(dir: &Path, plan: &Plan) -> Result<(usize, Vec<usize>)> {
    let mut saved = 0;
    let mut pending = Vec::new();
    for (i, part) in plan.parts.iter().enumerate() {
        let path = dir.join(format!("part-{i:04}"));
        if saved_part(&path, part)? {
            saved += 1;
        } else if path.join("request.json").try_exists()? {
            pending.push(i);
        }
    }
    Ok((saved, pending))
}

fn load_part(dir: &Path, part: &Part) -> Result<Response> {
    let raw = dir.join("asr.raw.json");
    let sum = dir.join("blake3.json");
    if sum.try_exists()? {
        ensure!(
            digest(&raw)? == read::<String>(&sum)?,
            "raw transcript checksum mismatch in {}",
            dir.display()
        );
        return read(&raw);
    }
    let bytes = fs::read(raw)?;
    validate_response(&bytes, part)?;
    save(&sum, &hash(&bytes))?;
    Ok(serde_json::from_slice(&bytes)?)
}
pub fn replay(dir: &Path, plan: &Plan) -> Result<Vec<(Response, Part)>> {
    plan.parts
        .iter()
        .enumerate()
        .map(|(i, p)| Ok((load_part(&dir.join(format!("part-{i:04}")), p)?, p.clone())))
        .collect()
}
#[derive(Serialize)]
struct SourceIdentity<'a> {
    audio_hash: &'a str,
    duration: f64,
    settings: &'a Settings,
    parts: &'a [Part],
    part_hashes: &'a [String],
}
/// Computes an immutable BLAKE3 fingerprint over the ASR request plan and
/// ordered per-part raw response checksums, reusing `part-NNNN/blake3.json`.
pub fn source_fingerprint(dir: &Path, plan: &Plan) -> Result<String> {
    let mut part_hashes = Vec::with_capacity(plan.parts.len());
    for (i, part) in plan.parts.iter().enumerate() {
        let part_dir = dir.join(format!("part-{i:04}"));
        let sum = part_dir.join("blake3.json");
        if !sum.exists() {
            load_part(&part_dir, part)?;
        }
        let saved: String = read(&sum)?;
        ensure!(
            saved.len() == 64
                && saved
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "invalid raw transcript checksum in {}",
            part_dir.display()
        );
        ensure!(
            digest(&part_dir.join("asr.raw.json"))? == saved,
            "raw transcript checksum mismatch in {}",
            part_dir.display()
        );
        part_hashes.push(saved);
    }
    let identity = SourceIdentity {
        audio_hash: &plan.audio_hash,
        duration: plan.duration,
        settings: &plan.settings,
        parts: &plan.parts,
        part_hashes: &part_hashes,
    };
    Ok(format!("blake3:{}", hash(&serde_json::to_vec(&identity)?)))
}
fn submission_secs(part: &Part) -> Result<f64> {
    let seconds = if part.kept.is_empty() {
        part.end - part.start
    } else {
        part.kept.iter().map(|[a, b]| b - a).sum()
    };
    ensure!(
        seconds.is_finite() && seconds > 0.,
        "invalid ASR part duration"
    );
    Ok(seconds)
}

#[derive(Default)]
pub(crate) struct Submissions {
    pub seconds: f64,
    end: usize,
}

/// Only count submissions reachable before an unresolved request stops this run.
pub(crate) fn submissions(dir: &Path, plan: &Plan, run: &crate::Run) -> Result<Submissions> {
    let mut recover = run.recover_id.is_some();
    let mut estimate = Submissions::default();
    for (i, p) in plan.parts.iter().enumerate() {
        let part = dir.join(format!("part-{i:04}"));
        if saved_part(&part, p)? {
            continue;
        }
        if part.join("blake3.json").try_exists()? {
            break;
        }
        if part.join("request.json").try_exists()? {
            if valid_partial(&part, p)?.is_some() {
                continue;
            }
            if recover {
                recover = false;
                continue;
            }
            if !run.retry_unknown {
                break;
            }
        } else if recover {
            break;
        }
        estimate.seconds += submission_secs(p)?;
        estimate.end = i + 1;
    }
    ensure!(
        estimate.seconds.is_finite(),
        "invalid remaining ASR duration"
    );
    Ok(estimate)
}

fn valid_partial(dir: &Path, part: &Part) -> Result<Option<Vec<u8>>> {
    let path = dir.join("response.partial");
    if !path.try_exists()? {
        return Ok(None);
    }
    let bytes = fs::read(path)?;
    Ok(validate_response(&bytes, part).is_ok().then_some(bytes))
}

fn archive_response(dir: &Path, name: &str) -> Result<()> {
    let archive = tempfile::Builder::new()
        .prefix("previous-response-")
        .tempdir_in(dir)?
        .keep();
    fs::rename(dir.join(name), archive.join(name))?;
    Ok(())
}

fn promote_response(dir: &Path, part: &Part) -> Result<bool> {
    let Some(bytes) = valid_partial(dir, part)? else {
        return Ok(false);
    };
    ensure!(
        !dir.join("blake3.json").try_exists()? && !saved_part(dir, part)?,
        "part already has saved ASR evidence"
    );
    let raw = dir.join("asr.raw.json");
    if raw.try_exists()? {
        archive_response(dir, "asr.raw.json")?;
    }
    // Snapshot the validated bytes; an orphaned CLI may still hold the partial inode open.
    atomic(&raw, &bytes)?;
    save(&dir.join("blake3.json"), &hash(&bytes))?;
    fs::remove_file(dir.join("response.partial"))?;
    Ok(true)
}

fn writer(dir: &Path) -> Result<fs::File> {
    let output = tempfile::NamedTempFile::new_in(dir)?;
    Ok(output.persist(dir.join("response.partial"))?)
}

fn start_cli(cli: &mut Command, writer: fs::File) -> std::io::Result<std::process::Child> {
    cli.env_remove("POD2NOTION_TELEGRAM_TOKEN")
        .env("ELEVENLABS_RETRIES", "0")
        .env("ELEVENLABS_TELEMETRY", "off")
        .env(
            "ELEVENLABS_TIMEOUT_SECS",
            std::env::var("ELEVENLABS_TIMEOUT_SECS").unwrap_or_else(|_| "3600".into()),
        )
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped())
        .spawn()
}

fn retrieve(dir: &Path, part: &Part, id: &str) -> Result<()> {
    if dir.join("response.partial").try_exists()? {
        archive_response(dir, "response.partial")?;
    }
    let mut cli = Command::new("elevenlabs");
    cli.args([
        "speech-to-text",
        "transcripts",
        "get",
        "--format",
        "raw",
        "--transcription-id",
        id,
    ]);
    let status = start_cli(&mut cli, writer(dir)?)?.wait_with_output()?;
    ensure!(
        status.status.success(),
        "ElevenLabs retrieval failed ({}); request retained at {}",
        status.status,
        dir.display()
    );
    ensure!(
        promote_response(dir, part)?,
        "retrieved response is not a completed batch transcript; request and partial retained"
    );
    Ok(())
}

/// Complete only the first outstanding request, without source media or the conversion pipeline.
pub(crate) fn recover_only(dir: &Path, plan: &Plan, id: &str) -> Result<()> {
    for (i, p) in plan.parts.iter().enumerate() {
        let part = dir.join(format!("part-{i:04}"));
        if !part.join("request.json").try_exists()?
            || part.join("blake3.json").try_exists()?
            || saved_part(&part, p)?
        {
            continue;
        }
        if !promote_response(&part, p)? {
            retrieve(&part, p, id)?;
        }
        return Ok(());
    }
    bail!("no outstanding ASR request")
}

pub fn transcribe(
    dir: &Path,
    estimate: Submissions,
    audio: &Audio,
    plan: &Plan,
    (id, revision): (&str, &str),
    run: &crate::Run,
    stages: &mut crate::Stages<'_>,
) -> Result<()> {
    let episode = dir.parent().context("revision has no episode directory")?;
    let mut recover = run.recover_id.as_deref();
    for (i, p) in plan.parts.iter().enumerate() {
        let part = dir.join(format!("part-{i:04}"));
        fs::create_dir_all(&part)?;
        if part.join("blake3.json").try_exists()? || saved_part(&part, p)? {
            load_part(&part, p)?;
            continue;
        }
        let pending = part.join("request.json");
        let response = part.join("response.partial");
        // A terminated parent may leave a complete CLI response before the rename.
        if pending.exists() && promote_response(&part, p)? {
            continue;
        }
        let temp = part.join("upload.flac");
        if let Some(id) = recover.take() {
            ensure!(
                pending.exists(),
                "--recover-id requires an outstanding request for part {i}"
            );
            retrieve(&part, p, id)?;
            if temp.exists() {
                fs::remove_file(&temp)?;
            }
            continue;
        }
        let source = episode.join(&audio.file);
        ensure!(
            !pending.exists() || run.retry_unknown,
            "part {i} has an unknown ASR outcome; use --recover-id ID or --retry-unknown (may bill again)"
        );
        // An orphan can finish a pending response after preflight. Recheck cost on the next run.
        ensure!(
            i < estimate.end,
            "ASR checkpoints changed; resume to check remaining submissions"
        );
        let input = if media::provider_format(&source)
            && plan.parts.len() == 1
            && p.kept.is_empty()
            && p.start == 0.
            && p.end == audio.duration
        {
            &source
        } else {
            media::chunk(&source, &temp, p)?;
            &temp
        };
        let mut cli = convert(&plan.settings, input);
        let mut preflight = convert(&plan.settings, input);
        checked(preflight.arg("--dry-run"))
            .context("ElevenLabs CLI rejected request during preflight")?;
        if pending.exists() {
            let backup = tempfile::Builder::new()
                .prefix("previous-attempt-")
                .tempdir_in(&part)?
                .keep();
            fs::copy(&pending, backup.join("request.json"))?;
            if response.exists() {
                fs::rename(&response, backup.join("response.partial"))?;
            }
        }
        let request = serde_json::json!({"part":i,"start":p.start,"end":p.end,"input_hash":digest(input)?,"settings":plan.settings,
            "diarize":true,"timestamps_granularity":"word","tag_audio_events":true,"no_verbatim":false});
        let writer = writer(&part)?;
        if let Some(events) = &mut stages.0 {
            events.progress("Transcribing audio", i + 1, plan.parts.len());
            events.bill(id, revision, i, submission_secs(p)?)?;
        }
        if let Err(e) = save(&pending, &request) {
            if let Some(events) = &mut stages.0 {
                events.rejected(id, revision, i)?;
            }
            return Err(e);
        }
        eprintln!(
            "Submitting part {}/{} to ElevenLabs (billable)",
            i + 1,
            plan.parts.len()
        );
        let child = start_cli(&mut cli, writer);
        let child = match child {
            Ok(child) => child,
            Err(e) => {
                if let Some(events) = &mut stages.0 {
                    events.rejected(id, revision, i)?;
                    fs::remove_file(&pending)?;
                }
                return Err(e.into());
            }
        };
        let status = child.wait_with_output()?;
        if !status.status.success() {
            let diagnostic = String::from_utf8_lossy(&status.stderr);
            let status_code = diagnostic.lines().find_map(|line| {
                line.trim()
                    .strip_prefix("Error: HTTP ")?
                    .split_whitespace()
                    .next()?
                    .parse::<u16>()
                    .ok()
            });
            if matches!(status_code, Some(400 | 401 | 403 | 413 | 422 | 429)) {
                if let Some(events) = &mut stages.0 {
                    events.rejected(id, revision, i)?;
                }
                let backup = tempfile::Builder::new()
                    .prefix("rejected-")
                    .tempdir_in(&part)?
                    .keep();
                fs::rename(&pending, backup.join("request.json"))?;
                fs::rename(&response, backup.join("response.partial"))?;
                bail!(
                    "ElevenLabs rejected part {i} (HTTP {status_code:?}); resolve the rejection before resuming"
                );
            }
            let kind = status_code.map_or("unknown".to_owned(), |s| s.to_string());
            bail!(
                "ElevenLabs CLI failed ({}; class {kind}); request retained at {}",
                status.status,
                part.display()
            );
        }
        ensure!(
            promote_response(&part, p)?,
            "provider response is not a completed batch transcript; request and partial retained"
        );
        if temp.exists() {
            fs::remove_file(&temp)?;
        }
    }
    ensure!(
        recover.is_none(),
        "--recover-id needs an outstanding request"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_plan(keyterms: Vec<&str>) -> Plan {
        Plan {
            settings: Settings {
                model: "scribe_v3".into(),
                language: Some("en".into()),
                keyterms: keyterms.into_iter().map(String::from).collect(),
                vad: false,
            },
            audio_hash: "a".repeat(64),
            duration: 12.5,
            parts: vec![Part {
                start: 0.0,
                end: 12.5,
                kept: vec![],
            }],
        }
    }

    fn write_raw(part_dir: &Path, text: &str) -> Result<()> {
        fs::create_dir_all(part_dir)?;
        let raw = serde_json::json!({
            "text": text,
            "words": [
                {"text": text, "start": 0.0, "end": 1.0, "speaker_id": "speaker_0"}
            ]
        });
        fs::write(part_dir.join("asr.raw.json"), serde_json::to_vec(&raw)?)?;
        Ok(())
    }

    #[test]
    fn remaining_seconds_follow_checkpoints_and_trimmed_intervals() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let mut plan = sample_plan(vec![]);
        plan.parts[0].kept = vec![[1., 2.], [4., 7.]];
        plan.parts = vec![plan.parts[0].clone(); 4];
        let run = crate::Run::default();
        assert_eq!(submissions(dir, &plan, &run)?.seconds, 16.);
        write_raw(&dir.join("part-0000"), "first")?;
        let recovered = dir.join("part-0001");
        write_raw(&recovered, "second")?;
        fs::rename(
            recovered.join("asr.raw.json"),
            recovered.join("response.partial"),
        )?;
        save(&recovered.join("request.json"), &1)?;
        assert_eq!(submissions(dir, &plan, &run)?.seconds, 8.);
        save(&dir.join("part-0002/request.json"), &2)?;
        assert_eq!(submissions(dir, &plan, &run)?.seconds, 0.);
        let recover = crate::Run {
            recover_id: Some("known".into()),
            ..run
        };
        assert_eq!(submissions(dir, &plan, &recover)?.seconds, 4.);
        Ok(())
    }

    #[test]
    fn source_fingerprint_reuses_part_checksums_and_distinguishes_raw_or_plan_changes() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        let r1_a = root.path().join("dir_a/r1");
        let r1_b = root.path().join("dir_b/r1");
        let plan = sample_plan(vec![]);

        write_raw(&r1_a.join("part-0000"), "perfect it")?;
        write_raw(&r1_b.join("part-0000"), "detect it")?;

        let fp_a = source_fingerprint(&r1_a, &plan)?;
        assert!(fp_a.starts_with("blake3:"));
        assert_eq!(fp_a.len(), 7 + 64);

        // No extra storage files beyond existing part-0000/blake3.json.
        let mut entries: Vec<_> = fs::read_dir(r1_a.join("part-0000"))?
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(entries, vec!["asr.raw.json", "blake3.json"]);
        assert_eq!(
            fs::read_dir(&r1_a)?.count(),
            1,
            "source_fingerprint must not create new revision-level files"
        );

        // Deterministic across repeated calls.
        assert_eq!(source_fingerprint(&r1_a, &plan)?, fp_a);

        // Distinct raw ASR responses in independent r1 dirs produce distinct fingerprints.
        let fp_b = source_fingerprint(&r1_b, &plan)?;
        assert_ne!(fp_a, fp_b);

        // Plan changes (settings/audio_hash/parts) change the fingerprint.
        let plan_with_terms = sample_plan(vec!["Lisbon Treaty"]);
        assert_ne!(source_fingerprint(&r1_a, &plan_with_terms)?, fp_a);

        let mut plan_other_audio = sample_plan(vec![]);
        plan_other_audio.audio_hash = "b".repeat(64);
        assert_ne!(source_fingerprint(&r1_a, &plan_other_audio)?, fp_a);

        // Tampering with asr.raw.json after blake3.json exists fails closed.
        fs::write(
            r1_a.join("part-0000/asr.raw.json"),
            br#"{"text":"tampered","words":[{"text":"tampered","start":0.0,"end":1.0,"speaker_id":"speaker_0"}]}"#,
        )?;
        assert!(source_fingerprint(&r1_a, &plan).is_err());
        Ok(())
    }
}
