use crate::{
    media::{self, Audio, Part},
    render::Response,
    store::*,
};
use anyhow::{Context, Result, bail, ensure};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
enum Numbers {
    Digits,
    Words,
}

#[derive(Debug, Default, Clone, PartialEq, Args, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Native {
    /// Maximum number of anonymous speakers, from 1 to 32
    #[arg(long)]
    #[serde(skip_serializing_if = "Option::is_none")]
    num_speakers: Option<u8>,
    /// Scribe speaker grouping threshold, from 0.1 to 0.4
    #[arg(long, conflicts_with = "num_speakers")]
    #[serde(skip_serializing_if = "Option::is_none")]
    diarization_threshold: Option<f64>,
    /// Also expect this language alongside --language (Scribe v3, repeatable)
    #[arg(long = "secondary-language-code", alias = "secondary-language-codes")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    secondary_language_codes: Vec<String>,
    /// Render spoken numbers as digits or words (Scribe v3)
    #[arg(long, value_enum)]
    #[serde(skip_serializing_if = "Option::is_none")]
    numbers_format: Option<Numbers>,
    /// Request best-effort reproducible sampling with this seed
    #[arg(long)]
    #[serde(skip_serializing_if = "Option::is_none")]
    seed: Option<u32>,
    /// Sampling temperature, from 0 to 2
    #[arg(long)]
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    /// Transcribe 2 to 5 isolated channels independently and bill each channel
    #[arg(long, conflicts_with_all = ["num_speakers", "diarization_threshold"])]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multi_channel: Option<u8>,
}

fn language_family(code: &str) -> Option<&'static str> {
    include_str!("scribe-languages.txt")
        .lines()
        .find(|row| row.split_whitespace().any(|k| k == code))
}

impl Native {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn or(&self, defaults: &Self) -> Self {
        Self {
            num_speakers: self.num_speakers.or(defaults.num_speakers),
            diarization_threshold: self
                .diarization_threshold
                .or(defaults.diarization_threshold),
            secondary_language_codes: if self.secondary_language_codes.is_empty() {
                defaults.secondary_language_codes.clone()
            } else {
                self.secondary_language_codes.clone()
            },
            numbers_format: self.numbers_format.or(defaults.numbers_format),
            seed: self.seed.or(defaults.seed),
            temperature: self.temperature.or(defaults.temperature),
            multi_channel: self.multi_channel.or(defaults.multi_channel),
        }
    }

    pub fn validate(&self, model: &str, language: Option<&str>) -> Result<()> {
        if self.is_empty() {
            return Ok(());
        }
        ensure!(
            matches!(model, "scribe_v3" | "scribe_v2" | "scribe_v2_medical"),
            "native options require a supported Scribe batch model"
        );
        ensure!(
            self.num_speakers.is_none_or(|n| (1..=32).contains(&n)),
            "num_speakers must be 1 to 32"
        );
        ensure!(
            self.diarization_threshold
                .is_none_or(|n| (0.1..=0.4).contains(&n)),
            "diarization_threshold must be 0.1 to 0.4"
        );
        ensure!(
            self.num_speakers.is_none() || self.diarization_threshold.is_none(),
            "num_speakers and diarization_threshold are mutually exclusive"
        );
        ensure!(
            self.temperature.is_none_or(|n| (0.0..=2.0).contains(&n)),
            "temperature must be 0 to 2"
        );
        ensure!(
            self.seed.is_none_or(|n| n <= 2_147_483_647),
            "seed exceeds 2147483647"
        );
        ensure!(
            self.multi_channel.is_none_or(|n| (2..=5).contains(&n)
                && self.num_speakers.is_none()
                && self.diarization_threshold.is_none()),
            "multi_channel requires 2 to 5 isolated channels and excludes speaker grouping hints"
        );
        ensure!(
            model == "scribe_v3"
                || self.secondary_language_codes.is_empty() && self.numbers_format.is_none(),
            "secondary languages and number formatting require Scribe v3"
        );
        if !self.secondary_language_codes.is_empty() {
            let main = language
                .and_then(language_family)
                .context("secondary languages require a supported primary --language code")?;
            let mut unique = std::collections::BTreeSet::from([main]);
            for code in &self.secondary_language_codes {
                let family = language_family(code)
                    .with_context(|| format!("unsupported Scribe language {code}"))?;
                ensure!(
                    unique.insert(family),
                    "duplicate primary or secondary Scribe language {code}"
                );
            }
        }
        Ok(())
    }

    fn args(&self, cmd: &mut Command) {
        for (flag, value) in [
            ("--num-speakers", self.num_speakers.map(|n| n.to_string())),
            (
                "--diarization-threshold",
                self.diarization_threshold.map(|n| n.to_string()),
            ),
            ("--seed", self.seed.map(|n| n.to_string())),
            ("--temperature", self.temperature.map(|n| n.to_string())),
        ] {
            if let Some(value) = value {
                cmd.arg(flag).arg(value);
            }
        }
        if let Some(format) = self.numbers_format {
            cmd.args([
                "--numbers-format",
                match format {
                    Numbers::Digits => "digits",
                    Numbers::Words => "words",
                },
            ]);
        }
        for code in &self.secondary_language_codes {
            cmd.args(["--secondary-language-codes", code]);
        }
        if self.multi_channel.is_some() {
            cmd.args([
                "--use-multi-channel",
                "true",
                "--multichannel-output-style",
                "combined",
            ]);
        }
    }
}

#[derive(Debug, Default, Deserialize, Serialize, PartialEq, Clone)]
pub struct Settings {
    pub model: String,
    pub language: Option<String>,
    pub keyterms: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keyterm_origins: Vec<crate::keyterms::Origin>,
    #[serde(default)]
    pub vad: bool,
    #[serde(default, skip_serializing_if = "Native::is_empty")]
    pub native: Native,
}

impl Settings {
    pub fn billable_seconds(&self, seconds: f64) -> f64 {
        let base = if self.keyterms.len() > 100 {
            seconds.max(20.)
        } else {
            seconds
        };
        let fee = if self.keyterms.is_empty() { 1. } else { 1.2 };
        base * f64::from(self.native.multi_channel.unwrap_or(1)) * fee
    }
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
        if settings.native.multi_channel.is_some() {
            "false"
        } else {
            "true"
        },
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
    settings.native.args(&mut cmd);
    cmd
}
fn parse_response(bytes: &[u8], channels: Option<u8>) -> Result<Response> {
    serde_json::from_slice::<Response>(bytes)?.with_channels(channels)
}

fn validate_response(bytes: &[u8], part: &Part, channels: Option<u8>) -> Result<()> {
    let response = parse_response(bytes, channels)?;
    crate::render::segments(vec![(response, part.clone())])?;
    Ok(())
}

fn saved_part(dir: &Path, part: &Part, channels: Option<u8>) -> Result<bool> {
    let raw = dir.join("asr.raw.json");
    if !raw.try_exists()? {
        return Ok(false);
    }
    if dir.join("blake3.json").try_exists()? {
        return Ok(true);
    }
    // Older versions could publish an invalid raw response before committing its checksum.
    let check = validate_response(&fs::read(raw)?, part, channels);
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
        if saved_part(&path, part, plan.settings.native.multi_channel)? {
            saved += 1;
        } else if path.join("request.json").try_exists()? {
            pending.push(i);
        }
    }
    Ok((saved, pending))
}

fn load_part(dir: &Path, part: &Part, channels: Option<u8>) -> Result<Response> {
    let raw = dir.join("asr.raw.json");
    let sum = dir.join("blake3.json");
    if sum.try_exists()? {
        ensure!(
            digest(&raw)? == read::<String>(&sum)?,
            "raw transcript checksum mismatch in {}",
            dir.display()
        );
        return parse_response(&fs::read(raw)?, channels);
    }
    let bytes = fs::read(raw)?;
    validate_response(&bytes, part, channels)?;
    save(&sum, &hash(&bytes))?;
    parse_response(&bytes, channels)
}
pub fn replay(dir: &Path, plan: &Plan) -> Result<Vec<(Response, Part)>> {
    plan.parts
        .iter()
        .enumerate()
        .map(|(i, p)| {
            Ok((
                load_part(
                    &dir.join(format!("part-{i:04}")),
                    p,
                    plan.settings.native.multi_channel,
                )?,
                p.clone(),
            ))
        })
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
            load_part(&part_dir, part, plan.settings.native.multi_channel)?;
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
    pub audio_seconds: f64,
    end: usize,
}

/// Only count submissions reachable before an unresolved request stops this run.
pub(crate) fn submissions(dir: &Path, plan: &Plan, run: &crate::Run) -> Result<Submissions> {
    let mut recover = run.recover_id.is_some();
    let mut estimate = Submissions::default();
    for (i, p) in plan.parts.iter().enumerate() {
        let part = dir.join(format!("part-{i:04}"));
        if saved_part(&part, p, plan.settings.native.multi_channel)? {
            continue;
        }
        if part.join("blake3.json").try_exists()? {
            break;
        }
        if part.join("request.json").try_exists()? {
            if valid_partial(&part, p, plan.settings.native.multi_channel)?.is_some() {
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
        let seconds = submission_secs(p)?;
        estimate.audio_seconds += seconds;
        estimate.seconds += plan.settings.billable_seconds(seconds);
        estimate.end = i + 1;
    }
    ensure!(
        estimate.seconds.is_finite(),
        "invalid remaining ASR duration"
    );
    Ok(estimate)
}

fn valid_partial(dir: &Path, part: &Part, channels: Option<u8>) -> Result<Option<Vec<u8>>> {
    let path = dir.join("response.partial");
    if !path.try_exists()? {
        return Ok(None);
    }
    let bytes = fs::read(path)?;
    Ok(validate_response(&bytes, part, channels)
        .is_ok()
        .then_some(bytes))
}

fn archive_response(dir: &Path, name: &str) -> Result<()> {
    let archive = tempfile::Builder::new()
        .prefix("previous-response-")
        .tempdir_in(dir)?
        .keep();
    fs::rename(dir.join(name), archive.join(name))?;
    Ok(())
}

fn promote_response(dir: &Path, part: &Part, channels: Option<u8>) -> Result<bool> {
    let Some(bytes) = valid_partial(dir, part, channels)? else {
        return Ok(false);
    };
    ensure!(
        !dir.join("blake3.json").try_exists()? && !saved_part(dir, part, channels)?,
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

fn retrieve(dir: &Path, part: &Part, id: &str, channels: Option<u8>) -> Result<()> {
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
        promote_response(dir, part, channels)?,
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
            || saved_part(&part, p, plan.settings.native.multi_channel)?
        {
            continue;
        }
        if !promote_response(&part, p, plan.settings.native.multi_channel)? {
            retrieve(&part, p, id, plan.settings.native.multi_channel)?;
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
        if part.join("blake3.json").try_exists()?
            || saved_part(&part, p, plan.settings.native.multi_channel)?
        {
            load_part(&part, p, plan.settings.native.multi_channel)?;
            continue;
        }
        let pending = part.join("request.json");
        let response = part.join("response.partial");
        // A terminated parent may leave a complete CLI response before the rename.
        if pending.exists() && promote_response(&part, p, plan.settings.native.multi_channel)? {
            continue;
        }
        let temp = part.join("upload.flac");
        if let Some(id) = recover.take() {
            ensure!(
                pending.exists(),
                "--recover-id requires an outstanding request for part {i}"
            );
            retrieve(&part, p, id, plan.settings.native.multi_channel)?;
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
        media::verify_channels(input, plan.settings.native.multi_channel)?;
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
            "diarize":plan.settings.native.multi_channel.is_none(),"timestamps_granularity":"word","tag_audio_events":true,"no_verbatim":false});
        let writer = writer(&part)?;
        if let Some(events) = &mut stages.0 {
            events.progress("Transcribing audio", i + 1, plan.parts.len());
            events.bill(
                id,
                revision,
                i,
                plan.settings.billable_seconds(submission_secs(p)?),
            )?;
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
            promote_response(&part, p, plan.settings.native.multi_channel)?,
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
                keyterm_origins: vec![],
                vad: false,
                native: Native::default(),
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
    fn rate_includes_the_keyterm_surcharge_and_request_minimum() {
        let mut settings = sample_plan(vec!["term"; 100]).settings;
        assert_eq!(settings.billable_seconds(5.), 6.);
        settings.keyterms.push("term101".into());
        assert_eq!(settings.billable_seconds(5.), 24.);
        settings.native.multi_channel = Some(2);
        assert_eq!(settings.billable_seconds(5.), 48.);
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
