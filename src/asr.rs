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
fn load_part(dir: &Path) -> Result<Response> {
    let raw = dir.join("asr.raw.json");
    let sum = dir.join("blake3.json");
    if sum.exists() {
        ensure!(
            digest(&raw)? == read::<String>(&sum)?,
            "raw transcript checksum mismatch in {}",
            dir.display()
        );
    }
    let response: Response = read(&raw)?;
    if !sum.exists() {
        save(&sum, &digest(&raw)?)?;
    }
    Ok(response)
}
pub fn replay(dir: &Path, plan: &Plan) -> Result<Vec<(Response, Part)>> {
    plan.parts
        .iter()
        .enumerate()
        .map(|(i, p)| Ok((load_part(&dir.join(format!("part-{i:04}")))?, p.clone())))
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
    for i in 0..plan.parts.len() {
        let part_dir = dir.join(format!("part-{i:04}"));
        let sum = part_dir.join("blake3.json");
        if !sum.exists() {
            load_part(&part_dir)?;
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
pub fn transcribe(
    dir: &Path,
    episode: &Path,
    audio: &Audio,
    plan: &Plan,
    retry: bool,
    recover: Option<&str>,
) -> Result<()> {
    let mut recover = recover;
    for (i, p) in plan.parts.iter().enumerate() {
        let part = dir.join(format!("part-{i:04}"));
        fs::create_dir_all(&part)?;
        if part.join("asr.raw.json").exists() || part.join("blake3.json").exists() {
            load_part(&part)?;
            continue;
        }
        let pending = part.join("request.json");
        let response = part.join("response.partial");
        // A terminated parent may leave a complete CLI response before the rename.
        if pending.exists() && read::<Response>(&response).is_ok() {
            fs::rename(&response, part.join("asr.raw.json"))?;
            load_part(&part)?;
            continue;
        }
        ensure!(
            recover.is_none() || pending.exists(),
            "--recover-id requires an outstanding request for part {i}"
        );
        let source = episode.join(&audio.file);
        let temp = part.join("upload.flac");
        let mut cli;
        let recovering = pending.exists() && recover.is_some();
        if recovering {
            cli = Command::new("elevenlabs");
            cli.args([
                "speech-to-text",
                "transcripts",
                "get",
                "--format",
                "raw",
                "--transcription-id",
                recover.take().unwrap(),
            ]);
        } else {
            ensure!(
                !pending.exists() || retry,
                "part {i} has an unknown ASR outcome; use --recover-id ID or --retry-unknown (may bill again)"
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
            cli = convert(&plan.settings, input);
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
            save(
                &pending,
                &serde_json::json!({"part":i,"start":p.start,"end":p.end,"input_hash":digest(input)?,"settings":plan.settings,
                "diarize":true,"timestamps_granularity":"word","tag_audio_events":true,"no_verbatim":false}),
            )?;
            eprintln!(
                "Submitting part {}/{} to ElevenLabs (billable)",
                i + 1,
                plan.parts.len()
            );
        }
        // An orphaned child writes to its own inode, never to a retried attempt.
        let output = tempfile::NamedTempFile::new_in(&part)?;
        let writer = output.as_file().try_clone()?;
        output.persist(&response)?;
        let status = cli
            .env_remove("POD2NOTION_TELEGRAM_TOKEN")
            .env("ELEVENLABS_RETRIES", "0")
            .env("ELEVENLABS_TELEMETRY", "off")
            .env(
                "ELEVENLABS_TIMEOUT_SECS",
                std::env::var("ELEVENLABS_TIMEOUT_SECS").unwrap_or_else(|_| "3600".into()),
            )
            .stdin(Stdio::null())
            .stdout(writer)
            .stderr(Stdio::piped())
            .output()?;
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
            if matches!(status_code, Some(400 | 401 | 403 | 413 | 422 | 429))
                && recover.is_none()
                && !recovering
            {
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
        std::fs::File::open(&response)?.sync_all()?;
        fs::rename(&response, part.join("asr.raw.json"))?;
        load_part(&part).context("stored provider response is not a completed batch transcript")?;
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
