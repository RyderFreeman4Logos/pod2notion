//! Own the episode input and artifact bindings. md2audio validates speech evidence.
use super::{AudioPlan, Edition, SourceProvenance, build_audio_plan};
use crate::{Stages, store::*};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

const MODE: &str = "edge-preset";
const POLICY: &str = "md2audio.lexical.edge.v1";
const SCHEMA: &str = "md2audio.verification-report.v1";
const VERIFIED: &str = "verified_asr_consistent";

#[derive(Serialize, Deserialize)]
struct Input {
    episode: String,
    revision: String,
    translation: String,
    filename: String,
    voice: Option<String>,
    input_sha256: String,
    speakers_sha256: Option<String>,
    config: PathBuf,
    config_sha256: String,
}

pub(crate) struct Request {
    pub(crate) episode_dir: PathBuf,
    pub(crate) path: PathBuf,
    input: Input,
}

pub(crate) struct Verified {
    pub(crate) path: PathBuf,
    pub(crate) label: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Failure {
    pub(crate) code: u8,
    pub(crate) resume_after_unix: Option<u64>,
    summary: Option<String>,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let status = match self.code {
            2 => "rejected by md2audio argument validation",
            3 => "unresolved",
            4 => "deferred",
            _ => "failed",
        };
        write!(f, "Edge verification {status}.")?;
        if let Some(summary) = &self.summary {
            write!(f, " {summary}")?;
        }
        if let Some(time) = self.resume_after_unix {
            write!(f, " Earliest online retry is Unix time {time}.")?;
        }
        Ok(())
    }
}

impl std::error::Error for Failure {}

fn run_md2audio(command: &mut Command) -> Result<std::process::Output> {
    command
        .env_remove("ELEVENLABS_API_KEY")
        .env_remove("POD2NOTION_TELEGRAM_TOKEN")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .context("starting md2audio for Edge verification")
}

fn capabilities() -> Result<()> {
    let output = run_md2audio(Command::new("md2audio").args(["capabilities", "--json"]))?;
    ensure!(output.status.success(), "md2audio capabilities failed");
    let result: Value = serde_json::from_slice(&output.stdout)?;
    let verification = &result["verification"];
    ensure!(
        result["schema"] == "md2audio.capabilities.v1"
            && verification["strict"] == true
            && verification["report_schema"] == SCHEMA
            && verification["modes"]
                .as_array()
                .is_some_and(|modes| modes.iter().any(|m| m == MODE))
            && verification["mode_policies"][MODE] == POLICY,
        "md2audio lacks strict Edge verification with the required report schema and policy"
    );
    Ok(())
}

fn summary(report: &Value) -> Result<String> {
    let count = |v: &Value| {
        v.as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .context("invalid md2audio report count")
    };
    let coverage = &report["coverage"];
    let verified = count(&coverage[VERIFIED])?;
    let total = [VERIFIED, "unresolved", "deferred", "failed", "pending"]
        .iter()
        .try_fold(0u64, |sum, key| {
            Ok::<_, anyhow::Error>(sum + u64::from(count(&coverage[key])?))
        })?;
    let requests = count(&report["budget"]["requests"])?;
    let seconds = report["budget"]["audio_seconds"]
        .as_f64()
        .filter(|n| (0.0..=f64::from(u32::MAX)).contains(n))
        .context("invalid md2audio report audio duration")?;
    Ok(format!(
        "{verified}/{total} segments ASR-consistent. Recorded ASR uploads {requests}, candidate audio {seconds:.1}s."
    ))
}

fn pinned_file(path: &Path, bytes: &[u8]) -> Result<()> {
    if !path.try_exists()? {
        atomic(path, bytes)?;
    }
    ensure!(
        fs::symlink_metadata(path)?.is_file() && fs::read(path)? == bytes,
        "pinned Edge verification input differs"
    );
    Ok(())
}

impl Request {
    pub(super) fn prepare_edition(
        dir: &Path,
        rev: &Path,
        source: &SourceProvenance<'_>,
        (generation, translation): (u32, &str),
        (canonical, translated): (
            &crate::render::ParsedDocument,
            &crate::render::ParsedDocument,
        ),
        options: &Edition,
    ) -> Result<Self> {
        let casting = tempfile::tempdir_in(dir)?;
        let defaults = dir.join("default-voices.json");
        if defaults.try_exists()? {
            fs::copy(&defaults, casting.path().join("default-voices.json"))?;
        }
        let lang = options
            .translate
            .context("missing Edge translation language")?;
        let plan = build_audio_plan(options, rev, casting.path(), canonical, translated, lang)?;
        let config = options
            .verification_config
            .as_deref()
            .context("missing verification config")?;
        Self::prepare(dir, source, generation, translation, &plan, config)
    }

    #[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
    pub(crate) fn prepare_cached(
        dir: &Path,
        rev: &Path,
        source: &SourceProvenance<'_>,
        generation: u32,
        accepted_label: Option<&str>,
        options: &Edition,
    ) -> Result<Self> {
        use crate::render;
        let canonical = render::parse_canonical_markdown(
            &fs::read_to_string(rev.join("transcript.original.md"))?,
            source.episode,
            source.revision,
            source.asr_fingerprint,
            source.segments_fingerprint,
        )?;
        let markdown = fs::read_to_string(dir.join("transcript.md"))?;
        let lang = options
            .translate
            .context("missing Edge translation language")?;
        let translated = render::parse_translated_markdown(
            &markdown,
            source.episode,
            source.revision,
            source.asr_fingerprint,
            source.segments_fingerprint,
            lang.code(),
        )?;
        ensure!(
            super::translated_matches_canonical(&canonical, &translated),
            "confirmed translation differs from the cached source plan"
        );
        let label = super::translation_label(
            lang,
            source.revision,
            generation,
            &hash(markdown.as_bytes()),
            None,
        );
        Self::prepare_edition(
            dir,
            rev,
            source,
            (generation, accepted_label.unwrap_or(&label)),
            (&canonical, &translated),
            options,
        )
    }

    fn prepare(
        dir: &Path,
        source: &SourceProvenance<'_>,
        generation: u32,
        translation: &str,
        plan: &AudioPlan,
        config: &Path,
    ) -> Result<Self> {
        let (script_name, script, voice, speakers) = match plan {
            AudioPlan::SingleVoice { speech, voice } => {
                ("speech.md", speech, Some(voice.clone()), None)
            }
            AudioPlan::MultiVoice {
                dialogue,
                config,
                provider: None,
                ..
            } => ("dialogue.md", dialogue, None, Some(config.as_bytes())),
            _ => anyhow::bail!("verification supports Edge preset voices only"),
        };
        let config = config
            .canonicalize()
            .context("locating md2audio verification config")?;
        let input = Input {
            episode: source.episode.into(),
            revision: format!("{}/t{generation}", source.revision),
            translation: translation.into(),
            filename: source.filename.into(),
            voice,
            input_sha256: format!("{:x}", Sha256::digest(script.as_bytes())),
            speakers_sha256: speakers.map(|bytes| format!("{:x}", Sha256::digest(bytes))),
            config_sha256: sha256(&config)?,
            config,
        };
        let bytes = serde_json::to_vec_pretty(&input)?;
        let cache = dir.join(format!("edge-verified-v1-{}", hash(&bytes)));
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&cache)?;
        pinned_file(&cache.join(script_name), script.as_bytes())?;
        if let Some(speakers) = speakers {
            pinned_file(&cache.join("voices.toml"), speakers)?;
        }
        let path = cache.join("request.json");
        pinned_file(&path, &bytes)?;
        Ok(Self {
            episode_dir: dir
                .ancestors()
                .nth(4)
                .context("missing episode directory")?
                .to_owned(),
            path: path.canonicalize()?,
            input,
        })
    }

    pub(crate) fn load(root: &Path, path: &Path) -> Result<Self> {
        let path = path.canonicalize()?;
        let episodes = root.join("episodes").canonicalize()?;
        ensure!(
            path.starts_with(&episodes),
            "verification request outside episode storage"
        );
        let bytes = fs::read(&path)?;
        let input: Input = serde_json::from_slice(&bytes)?;
        let episode_dir = crate::episode(root, &input.episode)?.canonicalize()?;
        let (rev, generation) = input
            .revision
            .split_once('/')
            .context("invalid verification revision")?;
        let ordinal = |name: &str, prefix: char| {
            name.strip_prefix(prefix)
                .and_then(|n| n.parse::<u32>().ok())
                .filter(|n| *n != 0)
        };
        let lang = input.translation.split('.').next().unwrap_or_default();
        ensure!(
            ordinal(rev, 'r').is_some()
                && ordinal(generation, 't').is_some()
                && matches!(lang, "en" | "zh")
                && !input.filename.is_empty()
                && !input.filename.contains('/')
                && input.translation.len() <= 128
                && input
                    .translation
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
                && path
                    == episode_dir
                        .join(rev)
                        .join("translations")
                        .join(lang)
                        .join(generation)
                        .join(format!("edge-verified-v1-{}", hash(&bytes)))
                        .join("request.json"),
            "invalid Edge verification request binding"
        );
        Ok(Self {
            episode_dir,
            path,
            input,
        })
    }

    #[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
    pub(crate) fn scope(&self) -> (&str, &str) {
        (&self.input.episode, &self.input.revision)
    }

    fn command(&self, action: &str, script: &Path, report: &Path, mp3: &Path) -> Command {
        let mut cmd = Command::new("md2audio");
        cmd.args([action, "--no-strip"]);
        if let Some(voice) = &self.input.voice {
            cmd.args(["--voice", voice]);
        } else {
            cmd.args(["--multi-speaker", "--speaker-config"])
                .arg(script.with_file_name("voices.toml"));
        }
        cmd.arg("-o")
            .arg(mp3)
            .arg(script)
            .arg("--verification-config")
            .arg(&self.input.config)
            .arg("--verification-report")
            .arg(report);
        cmd
    }

    fn check_input(&self, script: &Path) -> Result<()> {
        ensure!(
            fs::symlink_metadata(script)?.is_file() && sha256(script)? == self.input.input_sha256,
            "approved Edge script SHA-256 mismatch"
        );
        if let Some(expected) = &self.input.speakers_sha256 {
            let voices = script.with_file_name("voices.toml");
            ensure!(
                fs::symlink_metadata(&voices)?.is_file() && sha256(&voices)? == *expected,
                "approved Edge casting SHA-256 mismatch"
            );
        }
        ensure!(
            sha256(&self.input.config)? == self.input.config_sha256,
            "md2audio verification config changed since approval"
        );
        Ok(())
    }

    pub(crate) fn run(
        &self,
        dest: &Path,
        offline: bool,
        stages: &mut Stages<'_>,
    ) -> Result<Verified> {
        if let Some(events) = &mut stages.0 {
            events.edge_verification(&self.path)?;
        } else {
            eprintln!("Edge verification checkpoint {}", self.path.display());
        }
        let cache = self
            .path
            .parent()
            .context("missing verification directory")?;
        let report_path = cache.join("verification-report.json");
        let mp3 = cache.join("verified.mp3");
        let receipt = cache.join("verified-report.sha256.json");
        let failure_path = cache.join("verification-failure.json");
        let script = cache.join(if self.input.voice.is_some() {
            "speech.md"
        } else {
            "dialogue.md"
        });
        let mut previous: Option<Failure> = failure_path
            .try_exists()?
            .then(|| read(&failure_path))
            .transpose()?;
        self.check_input(&script)?;
        let accepted: Option<String> = receipt.try_exists()?.then(|| read(&receipt)).transpose()?;
        if let Some(expected) = &accepted {
            ensure!(
                sha256(&report_path)? == *expected,
                "accepted Edge report SHA-256 mismatch"
            );
        }
        let report: Option<Value> = report_path
            .try_exists()?
            .then(|| read(&report_path))
            .transpose()?;
        if let Some(report) = &report {
            self.check_report(report)?;
            let code = match report["status"].as_str() {
                Some("unresolved") => Some(3),
                Some("deferred") => Some(4),
                _ => None,
            };
            if let Some(code) = code {
                previous = Some(Failure {
                    code,
                    resume_after_unix: retry_time(&report["resume_after_unix"])?
                        .max(previous.and_then(|failure| failure.resume_after_unix)),
                    summary: Some(summary(report)?),
                });
            }
        }
        let validate_only =
            accepted.is_some() || report.as_ref().is_some_and(|r| r["status"] == VERIFIED);
        let offline = offline || mp3.try_exists()?;
        if !validate_only
            && let Some(failure) = &previous
            && (failure.code == 3
                || (!offline
                    && failure.resume_after_unix.is_some_and(|t| {
                        SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs()
                            < t
                    })))
        {
            return Err(failure.clone().into());
        }
        if !validate_only
            && !offline
            && let Some(events) = &mut stages.0
        {
            events.authorize_edge_upload(&self.input.config)?;
        }
        capabilities()?;

        let mut synth_output = None;
        if !validate_only {
            if report.is_some() {
                let bytes = fs::read(&report_path)?;
                let digest = Sha256::digest(&bytes);
                pinned_file(&cache.join(format!("report-{digest:x}.json")), &bytes)?;
            }
            let mut cmd = self.command("synth", &script, &report_path, &mp3);
            cmd.args(["--verify", "--free-tier-only"]);
            if offline {
                cmd.arg("--verify-offline");
            }
            let result = run_md2audio(&mut cmd)?;
            let code = match result.status.code() {
                Some(code @ 0..=4) => code as u8,
                _ => anyhow::bail!("md2audio Edge verification did not exit normally"),
            };
            let expected =
                [VERIFIED, "failed", "bad_args", "unresolved", "deferred"][usize::from(code)];
            if !result.stdout.is_empty() && code != 2 {
                let status: Value = serde_json::from_slice(&result.stdout)?;
                let report: Value = read(&report_path)?;
                self.check_report(&report)?;
                ensure!(
                    status["schema"] == SCHEMA
                        && status["status"] == expected
                        && report["status"] == expected
                        && status["job_sha256"] == report["job_sha256"]
                        && status["output"] == report["output"]
                        && status["resume_after_unix"] == report["resume_after_unix"],
                    "md2audio Edge verification status and report disagree"
                );
                if code != 0 {
                    let failure = Failure {
                        code,
                        resume_after_unix: retry_time(&status["resume_after_unix"])?
                            .max(previous.and_then(|last| last.resume_after_unix)),
                        summary: Some(summary(&report)?),
                    };
                    save(&failure_path, &failure)?;
                    return Err(failure.into());
                }
                synth_output = Some(report["output"].clone());
            } else {
                ensure!(
                    matches!(code, 1 | 2),
                    "md2audio Edge verification status is missing"
                );
                return Err(Failure {
                    code,
                    resume_after_unix: None,
                    summary: None,
                }
                .into());
            }
        }

        eprintln!("Validating Edge verification report");
        let report_sha = sha256(&report_path)?;
        let report: Value = read(&report_path)?;
        self.check_report(&report)?;
        ensure!(
            report["status"] == VERIFIED,
            "Edge report is not ASR-consistent"
        );
        let result = run_md2audio(&mut self.command("verify-report", &script, &report_path, &mp3))?;
        ensure!(
            result.status.success(),
            "md2audio verify-report rejected the Edge edition"
        );
        let verified: Value = serde_json::from_slice(&result.stdout)?;
        ensure!(
            verified["schema"] == SCHEMA
                && verified["status"] == VERIFIED
                && verified["synthesis_mode"] == MODE
                && verified["input_file_sha256"] == self.input.input_sha256
                && ["plan_sha256", "text_sha256", "candidate_sha256"]
                    .iter()
                    .all(
                        |k| verified[k].as_str().is_some_and(is_sha256) && verified[k] == report[k]
                    )
                && verified["voice_map"].is_object()
                && verified["voice_map"] == report["voice_map"]
                && verified["output"] == report["output"]
                && synth_output.is_none_or(|output| output == verified["output"]),
            "invalid md2audio verified Edge result bindings"
        );
        self.check_input(&script)?;
        let output_sha = sha256(&mp3)?;
        ensure!(
            fs::symlink_metadata(&mp3)?.is_file()
                && verified["output"]["sha256"] == output_sha
                && verified["output"]["frames"].as_u64().is_some_and(|n| n > 0)
                && verified["output"]["sample_rate"]
                    .as_u64()
                    .is_some_and(|n| n > 0)
                && sha256(&report_path)? == report_sha,
            "verified Edge MP3 or report SHA-256 mismatch"
        );
        let summary = summary(&report)?;
        save(&receipt, &report_sha)?;

        let edition = hash(&serde_json::to_vec(&(
            MODE,
            POLICY,
            &self.input.input_sha256,
            &output_sha,
            &report_sha,
        ))?);
        let label = format!(
            "{}.audio-edge-verified-{}",
            self.input.translation,
            &edition[..12]
        );
        let suffix = crate::filename::translation_suffix(&label, "", ".mp3");
        let path = dest.join(crate::filename::translated(&self.input.filename, &suffix));
        if !path.try_exists()? {
            let mut tmp = tempfile::NamedTempFile::new_in(dest)?;
            std::io::copy(&mut fs::File::open(&mp3)?, tmp.as_file_mut())?;
            tmp.as_file().sync_all()?;
            ensure!(
                sha256(tmp.path())? == output_sha,
                "verified Edge MP3 changed during export"
            );
            tmp.persist_noclobber(&path)?;
        }
        ensure!(
            fs::symlink_metadata(&path)?.is_file() && sha256(&path)? == output_sha,
            "verified Edge export SHA-256 mismatch"
        );
        eprintln!("Edge verification complete. {summary}");
        if let Some(events) = &mut stages.0 {
            events.edge_verified(&summary)?;
        }
        Ok(Verified { path, label })
    }

    fn check_report(&self, report: &Value) -> Result<()> {
        ensure!(
            report["schema"] == SCHEMA
                && report["mode"] == "strict"
                && report["synthesis_mode"] == MODE
                && report["policy"] == POLICY
                && report["input_file_sha256"] == self.input.input_sha256
                && report["job_sha256"].as_str().is_some_and(is_sha256),
            "invalid strict Edge report mode, policy or input SHA-256"
        );
        Ok(())
    }
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn retry_time(value: &Value) -> Result<Option<u64>> {
    if value.is_null() {
        return Ok(None);
    }
    // md2audio uses time.time() for quota resets. Round up before making a retry eligible.
    value
        .as_f64()
        .filter(|n| (0.0..=9_007_199_254_740_992.0).contains(n))
        .map(|n| Some(n.ceil() as u64))
        .context("invalid md2audio resume time")
}
