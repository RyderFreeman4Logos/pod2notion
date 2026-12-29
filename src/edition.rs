mod pipeline;
mod provider;
pub(crate) mod verification;
pub(crate) use provider::Selection as ProviderSelection;

use crate::{media, render, store::*};
use anyhow::{Context, Result, ensure};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum, Deserialize, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    #[default]
    Zh,
    En,
}
impl Language {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Zh => "zh",
            Self::En => "en",
        }
    }
    pub(crate) fn voice_catalog(self) -> (&'static str, usize) {
        match self {
            Self::Zh => (include_str!("../voices/zh.txt"), 2),
            Self::En => (include_str!("../voices/en.txt"), 1),
        }
    }
}
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ReusePolicy {
    #[default]
    Ranked,
    Threshold,
}

#[derive(Args, Clone, Copy, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct CastingPreference {
    /// Speaker overflow policy (default: ranked).
    #[arg(long)]
    pub(crate) random_reuse_policy: Option<ReusePolicy>,
    /// Minimum original speech share for additional exclusive voices under threshold.
    #[arg(long)]
    pub(crate) principal_speaker_min_share: Option<f64>,
}

impl CastingPreference {
    pub(crate) fn validate(self) -> Result<Self> {
        ensure!(
            self.principal_speaker_min_share
                .is_none_or(|value| (0. ..=1.).contains(&value)),
            "principal_speaker_min_share must be finite and between 0 and 1"
        );
        Ok(self)
    }

    fn or(self, config: Self) -> Self {
        Self {
            random_reuse_policy: self.random_reuse_policy.or(config.random_reuse_policy),
            principal_speaker_min_share: self
                .principal_speaker_min_share
                .or(config.principal_speaker_min_share),
        }
    }
}

#[derive(Args, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Edition {
    /// Translate the transcript with hymt into this language
    #[arg(long, value_enum)]
    pub translate: Option<Language>,
    /// Synthesize the translation with md2audio (default voice backend is free Microsoft Edge)
    #[arg(
        long,
        requires = "translate",
        long_help = concat!(
            "Synthesize the translation with md2audio. Free Microsoft Edge preset voices are the default. ",
            "As of December 2026, we lack reliable evidence that another service consistently reads ",
            "long-form Mandarin more faithfully. Edge can still make speech errors. ",
            "Use the dub subcommand to request voice cloning."
        )
    )]
    audio: bool,
    /// Use this Edge voice instead of the defaults; repeat for distinct speakers in order
    #[arg(long,requires="audio",value_parser=parse_voice_name)]
    voice: Vec<String>,
    /// Allow speaker voice sharing (the default for CLI synthesis)
    #[arg(long, requires = "audio", conflicts_with = "single_voice")]
    random_reuse: bool,
    #[arg(skip)]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    distinct_voices: bool,
    #[command(flatten)]
    pub(crate) reuse: CastingPreference,
    #[arg(skip)]
    reuse_defaults: CastingPreference,
    #[arg(skip)]
    telegram_delivery: bool,
    #[command(flatten)]
    selection: ProviderSelection,
    #[arg(skip)]
    provider_pin: Option<provider::Pin>,
    /// Use one voice for every speaker (the preferred voice or one supplied with --voice)
    #[arg(long, requires = "audio")]
    single_voice: bool,
    /// Use the md2audio local single-voice backend (numeric voice ID, default 0)
    #[arg(long, requires = "single_voice")]
    local_tts: bool,
    /// Local TTS amplitude multiplier (e.g. 1.50)
    #[arg(long, requires = "local_tts")]
    volume: Option<String>,
    /// Start a fresh translation and bypass hymt cache for its unfinished turns
    #[arg(long, requires = "translate")]
    retranslate: bool,
    /// Synthesize again, bypassing the md2audio turn cache
    #[arg(long, requires = "audio")]
    resynthesize: bool,
    /// Use strict Edge verification. Authorizes sending generated candidate speech to Groq.
    #[arg(long, requires_all = ["audio", "verification_config"], conflicts_with_all = [
        "local_tts", "tts_provider_config", "swap_voices", "resynthesize", "asr_preview"
    ])]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    verify_edge: bool,
    /// md2audio free-tier verification config. Supply credentials in md2audio's environment.
    #[arg(long, requires = "verify_edge")]
    #[serde(skip_serializing_if = "Option::is_none")]
    verification_config: Option<PathBuf>,
    /// Replay verification evidence with zero TTS or ASR requests from md2audio.
    #[arg(long, requires = "verify_edge")]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    verify_offline: bool,
    #[arg(skip)]
    #[serde(skip)]
    pub(crate) cached_translation_only: bool,
    /// Synthesize only the alternate audio using the saved two-speaker casting in reverse
    #[arg(long, requires = "audio", conflicts_with_all = [
        "single_voice", "resynthesize", "retranslate", "retranscribe", "retry_unknown",
        "recover_id", "republish", "stdout"
    ])]
    pub(crate) swap_voices: bool,
}
pub(crate) fn parse_voice_name(value: &str) -> Result<String, String> {
    let stem = value.strip_suffix(".mp3").unwrap_or(value);
    let name = stem
        .strip_prefix("TW_")
        .or_else(|| stem.strip_prefix("EN_"))
        .unwrap_or(stem);
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err("expected an Edge voice short name".into());
    }
    Ok(name.into())
}

pub struct SourceProvenance<'a> {
    pub filename: &'a str,
    pub episode: &'a str,
    pub revision: &'a str,
    pub asr_fingerprint: &'a str,
    pub segments_fingerprint: &'a str,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Translation {
    pub(crate) text: String,
    blake3: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) hymt_version: Option<String>,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
struct TranslationSource {
    asr_fingerprint: String,
    segments_fingerprint: String,
}

fn normalize_paragraph(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_translated_body(raw: &str) -> String {
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn ensure_translation_source(dir: &Path, expected: &TranslationSource) -> Result<bool> {
    let path = dir.join("source.json");
    if path.exists() {
        let saved: TranslationSource = read(&path)?;
        ensure!(
            saved == *expected,
            "translation checkpoint source fingerprint mismatch in {}; use --retranslate",
            dir.display()
        );
        return Ok(true);
    }
    save(&path, expected)?;
    Ok(false)
}

pub(crate) fn translated_matches_canonical(
    canonical: &render::ParsedDocument,
    translated: &render::ParsedDocument,
) -> bool {
    let migrate_timestamps = canonical.duration.is_empty() && !translated.duration.is_empty();
    canonical.title == translated.title
        && canonical.source == translated.source
        && canonical.episode == translated.episode
        && canonical.publisher == translated.publisher
        && canonical.published == translated.published
        && (migrate_timestamps || canonical.duration == translated.duration)
        && canonical.asr == translated.asr
        && canonical.revision == translated.revision
        && canonical.asr_fingerprint == translated.asr_fingerprint
        && canonical.segments_fingerprint == translated.segments_fingerprint
        && canonical.segment_count == translated.segment_count
        && canonical.entries.len() == translated.entries.len()
        && canonical
            .entries
            .iter()
            .zip(&translated.entries)
            .all(|(a, b)| {
                (migrate_timestamps || a.start == b.start)
                    && a.first_id == b.first_id
                    && a.last_id == b.last_id
            })
}

fn valid_hymt_version(version: &str) -> bool {
    version.len() <= 18
        && version.split('.').count() == 3
        && version
            .split('.')
            .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

pub(crate) fn hymt_label(version: Option<&str>) -> String {
    match version.filter(|version| valid_hymt_version(version)) {
        Some(version) => format!("hymt-v{version}"),
        None => "hymt".to_owned(),
    }
}

fn hymt_version(path: &Path) -> Option<String> {
    // This identifies the CLI that emitted the result, including results from its own cache.
    let out = Command::new(path)
        .arg("--version")
        .env_remove("POD2NOTION_TELEGRAM_TOKEN")
        .env_remove("ELEVENLABS_API_KEY")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let version = std::str::from_utf8(&out.stdout)
        .ok()?
        .strip_prefix("hymt ")?
        .split_ascii_whitespace()
        .next()?;
    valid_hymt_version(version).then(|| version.to_owned())
}

#[derive(Default)]
pub(crate) struct Hymt {
    version: Option<(PathBuf, fs::Metadata, Option<String>)>,
}

impl Hymt {
    pub(crate) fn command() -> (Command, Option<(PathBuf, fs::Metadata)>) {
        let executable = env::var_os("PATH").and_then(|path| {
            env::split_paths(&path).find_map(|dir| {
                let path = std::path::absolute(dir.join("hymt")).ok()?;
                let stat = fs::metadata(&path).ok()?;
                (stat.is_file() && stat.mode() & 0o111 != 0).then_some((path, stat))
            })
        });
        let mut command = Command::new("hymt");
        command
            .env_remove("POD2NOTION_TELEGRAM_TOKEN")
            .env_remove("ELEVENLABS_API_KEY");
        (command, executable)
    }

    pub(crate) fn version(
        &mut self,
        executable: Option<(PathBuf, fs::Metadata)>,
    ) -> Option<String> {
        let (path, before) = executable?;
        let unchanged = |stat: &fs::Metadata| {
            (stat.dev(), stat.ino(), stat.ctime(), stat.ctime_nsec())
                == (
                    before.dev(),
                    before.ino(),
                    before.ctime(),
                    before.ctime_nsec(),
                )
        };
        if !unchanged(&fs::metadata(&path).ok()?) {
            return None;
        }
        if let Some((cached_path, stat, version)) = &self.version
            && *cached_path == path
            && unchanged(stat)
        {
            return version.clone();
        }
        let version = hymt_version(&path);
        if !unchanged(&fs::metadata(&path).ok()?) {
            return None;
        }
        self.version = Some((path, before, version.clone()));
        version
    }
}

pub(crate) fn common_hymt_version(
    mut versions: impl Iterator<Item = Option<String>>,
) -> Option<String> {
    let first = versions.next()??;
    versions
        .all(|version| version.as_ref() == Some(&first))
        .then_some(first)
}

fn translation_checkpoint(dir: &Path, source: &str) -> PathBuf {
    dir.join(format!("{}.json", hash(source.as_bytes())))
}

pub(crate) fn saved_turn_version(dir: &Path, source: &str, translated: &str) -> Option<String> {
    let saved: Translation =
        read(&translation_checkpoint(dir, &normalize_paragraph(source))).ok()?;
    (saved.blake3 == hash(saved.text.as_bytes())
        && normalize_translated_body(&saved.text) == translated)
        .then_some(saved.hymt_version)
        .flatten()
}

fn saved_transcript_version(
    dir: &Path,
    original: &render::ParsedDocument,
    translated: &render::ParsedDocument,
) -> Option<String> {
    common_hymt_version(
        original
            .entries
            .iter()
            .zip(&translated.entries)
            .map(|(src, tr)| saved_turn_version(dir, &src.text, &tr.text)),
    )
}

pub(crate) fn cached_turn(dir: &Path, source: &str) -> Result<Option<Translation>> {
    let cache = translation_checkpoint(dir, source);
    if cache.try_exists()? {
        let mut tr: Translation = read(&cache)?;
        ensure!(
            tr.blake3 == hash(tr.text.as_bytes()),
            "damaged translation checkpoint {}",
            cache.display()
        );
        let normalized = normalize_translated_body(&tr.text);
        ensure!(
            !normalized.is_empty(),
            "empty translation checkpoint {}",
            cache.display()
        );
        tr.text = normalized;
        return Ok(Some(tr));
    }
    Ok(None)
}

pub(crate) fn translate_turn(
    hymt: &mut Hymt,
    dir: &Path,
    lang: Language,
    source: &str,
    fresh: bool,
) -> Result<Translation> {
    if let Some(tr) = cached_turn(dir, source)? {
        return Ok(tr);
    }
    let tmp = tempfile::tempdir_in(dir)?;
    let input = tmp.path().join("source.txt");
    let output = tmp.path().join("translated.txt");
    fs::write(&input, source)?;
    let (mut cmd, executable) = Hymt::command();
    cmd.args(["--yes", "--no-stream", "-l", lang.code(), "-o"])
        .arg(&output);
    if fresh {
        cmd.arg("--no-cache");
    }
    let result = cmd
        .stdin(fs::File::open(input)?)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .status()
        .context("starting hymt for translation")?;
    ensure!(result.success(), "hymt failed ({result})");
    let raw = fs::read_to_string(output)?;
    ensure!(
        !raw.trim().is_empty()
            && !raw.lines().any(|line| line == "Translation incomplete. Untranslated original paragraphs were retained unchanged. Body line numbers below exclude this notice."),
        "hymt returned an incomplete translation"
    );
    let text = normalize_translated_body(&raw);
    ensure!(!text.is_empty(), "hymt returned an empty translation");
    let tr = Translation {
        blake3: hash(text.as_bytes()),
        text,
        hymt_version: hymt.version(executable),
    };
    save(&translation_checkpoint(dir, source), &tr)?;
    Ok(tr)
}

fn generation(root: &Path, force: bool) -> Result<u32> {
    let current = root.join("revision.json");
    let previous = if current.exists() {
        read(&current)?
    } else {
        1u32
    };
    let number = if force {
        previous.checked_add(1).context("too many revisions")?
    } else {
        previous
    };
    if force || !current.exists() {
        save(&current, &number)?;
    }
    Ok(number)
}

#[derive(Serialize)]
struct Voice<'a> {
    voice: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Baseline {
    pub(crate) episode: String,
    pub(crate) revision: u32,
    pub(crate) generation: u32,
    pub(crate) language: Language,
    voices: [String; 2],
    translation_digest: String,
    dialogue_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    qualified: Option<QualifiedPair>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct QualifiedPair {
    provider: provider::Pin,
    bindings: [provider::VoiceBinding; 2],
}

#[derive(Debug, PartialEq, Eq)]
enum AudioPlan {
    SingleVoice {
        speech: String,
        voice: String,
    },
    MultiVoice {
        dialogue: String,
        config: String,
        provider: Option<provider::Pin>,
        swap_eligible: bool,
    },
}

fn two_voices(config: &str) -> Option<[String; 2]> {
    let root: toml::Value = toml::from_str(config).ok()?;
    let speakers = root.get("speakers")?.as_table()?;
    let voice = |label| speakers.get(label)?.get("voice")?.as_str();
    let (first, second) = (voice("Voice1")?, voice("Voice2")?);
    (speakers.len() == 2 && !first.eq_ignore_ascii_case(second))
        .then(|| [first.to_owned(), second.to_owned()])
}

fn voice_config<'a>(names: impl Iterator<Item = &'a str>) -> Result<String> {
    let speakers: BTreeMap<_, _> = names
        .enumerate()
        .map(|(i, voice)| (format!("Voice{}", i + 1), Voice { voice }))
        .collect();
    Ok(toml::to_string(&BTreeMap::from([("speakers", speakers)]))?)
}

fn audio_identity(plan: &AudioPlan) -> Result<String> {
    Ok(match plan {
        AudioPlan::SingleVoice { speech, voice } => {
            hash(&serde_json::to_vec(&("single-voice", speech, voice))?)
        }
        AudioPlan::MultiVoice {
            dialogue,
            config,
            provider: Some(pin),
            ..
        } => hash(&serde_json::to_vec(&(
            "md2audio-provider-v2",
            dialogue,
            config,
            &pin.provider_blake3,
        ))?),
        AudioPlan::MultiVoice {
            dialogue, config, ..
        } => hash(&serde_json::to_vec(&("multi-voice", dialogue, config))?),
    })
}

fn translation_label(
    lang: Language,
    revision: &str,
    generation: u32,
    digest: &str,
    version: Option<&str>,
) -> String {
    let hymt = hymt_label(version);
    format!(
        "{}.{hymt}-{revision}-t{generation}-{}",
        lang.code(),
        &digest[..12]
    )
}

#[derive(Debug)]
pub(crate) struct VoiceShortage {
    pub(crate) speakers: usize,
    pub(crate) voices: usize,
    pub(crate) language: Language,
}

impl std::fmt::Display for VoiceShortage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            speakers,
            voices,
            language,
        } = self;
        let noun = if *voices == 1 { "voice" } else { "voices" };
        write!(
            f,
            "TTS stopped: {speakers} speakers, {voices} distinct {noun} available for {}. Supply more --voice values, add --random-reuse to allow sharing, or add --single-voice to use one voice for everyone.",
            language.code()
        )
    }
}

impl std::error::Error for VoiceShortage {}

impl Edition {
    pub(crate) fn verify_edge(&self) -> bool {
        self.verify_edge
    }
    #[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
    pub(crate) fn delivery(
        lang: Language,
        voices: &[String],
        random_reuse: Option<bool>,
        single_voice: bool,
        local_tts: bool,
        volume: Option<String>,
    ) -> Result<Self> {
        let voice = voices
            .iter()
            .map(|v| parse_voice_name(v).map_err(anyhow::Error::msg))
            .collect::<Result<Vec<_>>>()?;
        let options = Self {
            translate: Some(lang),
            audio: true,
            telegram_delivery: true,
            voice,
            random_reuse: random_reuse == Some(true),
            distinct_voices: random_reuse == Some(false) && !single_voice,
            single_voice,
            local_tts,
            volume,
            ..Self::default()
        };
        options.validate_backend()?;
        Ok(options)
    }
    pub(crate) fn with_casting_preference(&self, defaults: CastingPreference) -> Result<Self> {
        let mut edition = self.clone();
        edition.reuse_defaults = edition.reuse_defaults.or(defaults.validate()?);
        edition.reuse.or(edition.reuse_defaults).validate()?;
        Ok(edition)
    }

    #[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
    pub(crate) fn with_provider_selection(mut self, selection: &ProviderSelection) -> Result<Self> {
        if !self.single_voice {
            selection.validate(self.single_voice, !self.voice.is_empty())?;
            self.provider_pin = selection.pin()?;
        }
        Ok(self)
    }

    #[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
    pub(crate) fn with_edge_verification(mut self, config: PathBuf) -> Result<Self> {
        self.verify_edge = true;
        self.verification_config = Some(config);
        self.validate_backend()?;
        Ok(self)
    }

    pub(crate) fn validate_backend(&self) -> Result<()> {
        self.selection
            .validate(self.single_voice, !self.voice.is_empty())?;
        ensure!(
            !self.verify_edge
                || (!self.local_tts
                    && self.selection.tts_provider_config.is_none()
                    && self.provider_pin.is_none()
                    && self.verification_config.is_some()),
            "strict verification requires unqualified Edge preset voices and a verification config"
        );
        ensure!(
            !(self.random_reuse && self.single_voice),
            "random_reuse and single_voice are mutually exclusive"
        );
        if self.local_tts {
            ensure!(
                self.single_voice
                    && self.voice.len() <= 1
                    && self.voice.iter().all(|v| v.parse::<u32>().is_ok()),
                "local TTS requires single_voice and a numeric voice ID"
            );
        }
        Self::validate_volume(self.local_tts, self.volume.as_deref())
    }
    pub(crate) fn validate_volume(local_tts: bool, volume: Option<&str>) -> Result<()> {
        if let Some(vol) = volume {
            let (whole, frac) = vol.split_once('.').unwrap_or((vol, ""));
            ensure!(
                local_tts
                    && !whole.is_empty()
                    && !vol.ends_with('.')
                    && whole.len() <= 6
                    && frac.len() <= 2
                    && whole
                        .bytes()
                        .chain(frac.bytes())
                        .all(|b| b.is_ascii_digit()),
                "volume requires local TTS and a nonnegative decimal (up to two decimal places)"
            );
        }
        Ok(())
    }
    fn default_pool(&self, dir: &Path, episode: &str, lang: Language) -> Result<Vec<String>> {
        let pin = dir.join("default-voices.json");
        let (catalog, preferred) = lang.voice_catalog();
        let mut pool: Vec<String> = catalog.lines().map(String::from).collect();
        pool[preferred..]
            .sort_by_cached_key(|voice| hash(format!("{episode}\0{voice}").as_bytes()));
        if pin.exists() && !self.resynthesize {
            let mut pinned: Vec<String> = read(&pin)?;
            let prefix = format!("{}-", lang.code());
            ensure!(
                pinned.iter().all(|v| v.starts_with(&prefix)),
                "pinned voice language mismatch"
            );
            // Extend older, shorter pools while preserving existing assignments.
            pool.retain(|voice| !pinned.contains(voice));
            pinned.extend(pool);
            pool = pinned;
        }
        save(&pin, &pool)?;
        Ok(pool)
    }

    fn resolve_voice_pool(&self, dir: &Path, episode: &str, lang: Language) -> Result<Vec<String>> {
        let mut pool = if self.voice.is_empty() {
            self.default_pool(dir, episode, lang)?
        } else {
            self.voice.clone()
        };
        let mut seen = BTreeSet::new();
        pool.retain(|voice| seen.insert(voice.to_ascii_lowercase()));
        ensure!(!pool.is_empty(), "empty speaker voice pool");
        Ok(pool)
    }

    fn resolve_single_voice(&self, dir: &Path, episode: &str, lang: Language) -> Result<String> {
        let pool = self.resolve_voice_pool(dir, episode, lang)?;
        ensure!(
            self.voice.is_empty() || pool.len() == 1,
            "--single-voice accepts at most one distinct --voice"
        );
        Ok(pool.into_iter().next().unwrap())
    }

    #[cfg(test)]
    fn cast(&self, dir: &Path, episode: &str, lang: Language, speech: &[usize]) -> Result<String> {
        let pool = self.resolve_voice_pool(dir, episode, lang)?;
        let order = self.cast_order(dir, episode, lang, speech, &pool)?;
        voice_config(order.into_iter().map(|index| pool[index].as_str()))
    }

    fn cast_order(
        &self,
        dir: &Path,
        episode: &str,
        lang: Language,
        speech: &[usize],
        pool: &[String],
    ) -> Result<Vec<usize>> {
        ensure!(!pool.is_empty(), "empty speaker voice pool");
        if speech.len() <= pool.len() {
            return Ok((0..speech.len()).collect());
        }
        if self.distinct_voices {
            return Err(VoiceShortage {
                speakers: speech.len(),
                voices: pool.len(),
                language: lang,
            }
            .into());
        }
        let settings = self.reuse.or(self.reuse_defaults).validate()?;
        let casting = dir.join("casting");
        let selected = if self.telegram_delivery {
            None
        } else {
            let input = if self.selection.tts_provider_config.is_some() {
                hash(&serde_json::to_vec(&(
                    "md2audio-provider-v2",
                    episode,
                    lang,
                    speech,
                    pool,
                    self.reuse,
                ))?)
            } else {
                hash(&serde_json::to_vec(&(
                    episode,
                    lang,
                    speech,
                    &self.voice,
                    self.reuse,
                ))?)
            };
            Some(casting.join(format!("cli-{input}.json")))
        };
        if let Some(path) = &selected
            && !self.resynthesize
            && path.try_exists()?
        {
            let identity: String = read(path)?;
            ensure!(
                identity.len() == 64 && identity.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid pinned casting digest"
            );
            let old: serde_json::Value = read(&casting.join(format!("{identity}.json")))?;
            ensure!(
                hash(&serde_json::to_vec(&old)?) == identity,
                "pinned casting checksum mismatch"
            );
            let mapping: Vec<String> =
                serde_json::from_value(old["voice1_indexed_assignment"].clone())?;
            ensure!(
                mapping.len() == speech.len(),
                "pinned casting does not match the source"
            );
            return mapping
                .iter()
                .map(|voice| {
                    pool.iter()
                        .position(|candidate| candidate == voice)
                        .context("pinned voice is unavailable")
                })
                .collect();
        }
        let policy = settings.random_reuse_policy.unwrap_or_default();
        let threshold = settings.principal_speaker_min_share.unwrap_or(0.10);
        let mut ranked: Vec<_> = (0..speech.len()).collect();
        ranked.sort_by_key(|&label| (std::cmp::Reverse(speech[label]), label));
        let available = pool.len() - 1;
        let exclusive = match policy {
            ReusePolicy::Ranked => available,
            ReusePolicy::Threshold => {
                let total = speech.iter().sum::<usize>().max(1) as f64;
                ranked
                    .iter()
                    .take(available)
                    .enumerate()
                    .take_while(|&(i, label)| i < 2 || speech[*label] as f64 / total >= threshold)
                    .count()
            }
        };
        let mut pool_order: Vec<_> = (0..pool.len()).collect();
        // Overflow jobs from older versions explicitly enabled reuse with this saved pool order.
        if self.voice.is_empty() && !self.random_reuse {
            let (catalog, preferred) = lang.voice_catalog();
            pool_order.sort_by_key(|&index| {
                catalog
                    .lines()
                    .take(preferred)
                    .position(|name| pool[index].eq_ignore_ascii_case(name))
                    .unwrap_or(preferred)
            });
        }
        let mut mapping = vec![0; speech.len()];
        for (index, &label) in ranked[..exclusive].iter().enumerate() {
            mapping[label] = pool_order[index];
        }
        let shared = &mut pool_order[exclusive..];
        shared.sort_by_cached_key(|&index| hash(format!("{episode}\0{}", pool[index]).as_bytes()));
        for (i, &label) in ranked[exclusive..].iter().enumerate() {
            mapping[label] = shared[i % shared.len()];
        }
        let json = serde_json::json!({
            "schema":"speaker-overflow-v1", "policy":policy, "principal_speaker_min_share":threshold,
            "source_spoken_character_counts":speech, "ordered_voice_pool":pool,
            "voice1_indexed_assignment":mapping.iter().map(|&index| &pool[index]).collect::<Vec<_>>()
        });
        let identity = hash(&serde_json::to_vec(&json)?);
        save(&casting.join(format!("{identity}.json")), &json)?;
        if let Some(path) = &selected {
            save(path, &identity)?;
        }
        Ok(mapping)
    }
}

fn audio(
    dir: &Path,
    plan: &AudioPlan,
    opt: &Edition,
    (dest, stem, translation, variant): (&Path, &str, &str, &str),
) -> Result<(PathBuf, String)> {
    let casting = audio_identity(plan)?;
    let root = dir.join(format!("audio-{casting}"));
    let root = if opt.local_tts {
        root.join(hash(&serde_json::to_vec(&("local", &opt.volume))?))
    } else {
        root
    };
    let attempt = generation(&root, opt.resynthesize)?;
    let cache = if attempt == 1 {
        root
    } else {
        root.join(format!("a{attempt}"))
    };
    fs::create_dir_all(&cache)?;
    let receipt = cache.join("mp3.json");
    let (mp3, sum) = if receipt.exists() {
        let sum: String = read(&receipt)?;
        ensure!(
            sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid audio checksum"
        );
        let file = cache.join(format!("{sum}.mp3"));
        ensure!(
            digest(&file)? == sum,
            "translated audio checksum mismatch; use --resynthesize"
        );
        (file, sum)
    } else {
        let tmp = tempfile::tempdir_in(&cache)?;
        let candidate = tmp.path().join("audio.mp3");
        let mut cmd = Command::new("md2audio");
        cmd.stdin(Stdio::null());
        match plan {
            AudioPlan::SingleVoice { speech, voice } => {
                let script = cache.join("speech.md");
                atomic(&script, speech.as_bytes())?;
                cmd.args(["synth", "--no-strip", "--voice", voice, "-o"])
                    .arg(&candidate)
                    .arg(&script);
            }
            AudioPlan::MultiVoice {
                dialogue,
                config,
                provider,
                ..
            } => {
                let script = cache.join("dialogue.md");
                let voices = cache.join("voices.toml");
                atomic(&script, dialogue.as_bytes())?;
                atomic(&voices, config.as_bytes())?;
                cmd.args(["synth", "--multi-speaker", "--no-strip", "--speaker-config"])
                    .arg(&voices)
                    .arg("-o")
                    .arg(&candidate)
                    .arg(&script);
                if provider.is_none() {
                    pipeline::pace(&mut cmd);
                }
                if let Some(pin) = provider {
                    pin.check_plan(&script, &voices)?;
                    pin.configure(&mut cmd)?;
                }
            }
        }
        if opt.local_tts {
            cmd.arg("--local-tts");
        }
        if let Some(vol) = &opt.volume {
            cmd.args(["--volume", vol]);
        }
        if attempt > 1 {
            // A fresh cache regenerates the audio and retains checkpoints for interrupted synthesis.
            cmd.env("XDG_CACHE_HOME", cache.canonicalize()?.join("cache"));
        }
        eprintln!("Synthesizing translated audio");
        let status = cmd
            .env_remove("POD2NOTION_TELEGRAM_TOKEN")
            .env_remove("ELEVENLABS_API_KEY")
            .stdout(std::io::stderr())
            .stderr(Stdio::inherit())
            .status()
            .context("starting md2audio for translated audio")?;
        ensure!(status.success(), "md2audio failed ({status})");
        media::probe(&candidate).context("validating translated audio")?;
        fs::File::open(&candidate)?.sync_all()?;
        let sum = digest(&candidate)?;
        let file = cache.join(format!("{sum}.mp3"));
        fs::rename(candidate, &file)?;
        save(&receipt, &sum)?;
        (file, sum)
    };
    let identity = hash(&serde_json::to_vec(&(
        casting,
        opt.local_tts,
        &opt.volume,
        attempt,
        &sum,
    ))?);
    let label = format!("{translation}.audio-{}{variant}", &identity[..12]);
    let suffix = crate::filename::translation_suffix(&label, "", ".mp3");
    let output = dest.join(crate::filename::translated(stem, &suffix));
    if output.is_file() && digest(&output)? == sum {
        return Ok((output, label));
    }
    let mut tmp = tempfile::NamedTempFile::new_in(dest)?;
    std::io::copy(&mut fs::File::open(mp3)?, tmp.as_file_mut())?;
    tmp.as_file().sync_all()?;
    tmp.persist(&output)?;
    Ok((output, label))
}

fn is_audio_event_only(source: &str) -> bool {
    let mut stack = Vec::new();
    let mut saw_tag = false;
    let mut saw_tag_content = false;
    let mut outside_has_alnum = false;
    for ch in source.chars() {
        match ch {
            '[' => {
                if stack.is_empty() {
                    saw_tag_content = false;
                }
                stack.push(']');
            }
            '(' => {
                if stack.is_empty() {
                    saw_tag_content = false;
                }
                stack.push(')');
            }
            '（' => {
                if stack.is_empty() {
                    saw_tag_content = false;
                }
                stack.push('）');
            }
            '【' => {
                if stack.is_empty() {
                    saw_tag_content = false;
                }
                stack.push('】');
            }
            ']' | ')' | '）' | '】' => {
                if stack.pop() != Some(ch) {
                    return false;
                }
                if stack.is_empty() && saw_tag_content {
                    saw_tag = true;
                }
            }
            _ if !stack.is_empty() => {
                if ch.is_alphanumeric() {
                    saw_tag_content = true;
                }
            }
            _ => {
                if ch.is_alphanumeric() {
                    outside_has_alnum = true;
                }
            }
        }
    }
    stack.is_empty() && saw_tag && !outside_has_alnum
}

fn translate_canonical_document(
    canonical_doc: &render::ParsedDocument,
    dir: &Path,
    lang: Language,
    fresh: bool,
    warmer: &mut Option<pipeline::Warmer>,
    stages: &mut crate::Stages<'_>,
) -> Result<(String, Option<String>)> {
    let mut entries = Vec::with_capacity(canonical_doc.entries.len());
    let mut versions = Vec::with_capacity(entries.capacity());
    let mut hymt = Hymt::default();
    for (i, entry) in canonical_doc.entries.iter().enumerate() {
        if let Some(events) = &mut stages.0 {
            events.progress("Translating passage", i + 1, canonical_doc.entries.len());
        }
        let source = normalize_paragraph(&entry.text);
        let translation = translate_turn(&mut hymt, dir, lang, &source, fresh)
            .with_context(|| format!("translating S{:05}–S{:05}", entry.first_id, entry.last_id))?;
        entries.push(render::ParsedEntry {
            start: entry.start.clone(),
            first_id: entry.first_id,
            last_id: entry.last_id,
            text: translation.text,
        });
        if entries.len() < canonical_doc.entries.len()
            && let Some(active) = warmer.as_mut()
            && active.advance(canonical_doc, &entries).is_err()
        {
            eprintln!("Edge prewarming unavailable. Continuing with ordinary synthesis.");
            *warmer = None;
        }
        versions.push(translation.hymt_version);
    }
    Ok((
        render::render_translated_markdown(canonical_doc, lang.code(), "hymt", &entries)?,
        common_hymt_version(versions.into_iter()),
    ))
}

fn dialogue_line(label: usize, spoken: &str) -> String {
    format!("**Voice{label}:** {spoken}\n\n")
}

fn spoken_text(orig: &str, translated: &str) -> Option<String> {
    if is_audio_event_only(orig) || is_audio_event_only(translated) {
        return None;
    }
    let spoken = normalize_paragraph(translated);
    (!spoken.is_empty()).then_some(spoken)
}

fn spoken_entries<'a>(
    canonical_doc: &render::ParsedDocument,
    translated_doc: &'a render::ParsedDocument,
) -> Result<Vec<(&'a render::ParsedEntry, String)>> {
    ensure!(
        canonical_doc.entries.len() == translated_doc.entries.len()
            && canonical_doc
                .entries
                .iter()
                .zip(&translated_doc.entries)
                .all(|(a, b)| a.first_id == b.first_id && a.last_id == b.last_id),
        "translated Markdown entry ranges do not match canonical Markdown"
    );
    let spoken_entries: Vec<(&render::ParsedEntry, String)> = canonical_doc
        .entries
        .iter()
        .zip(&translated_doc.entries)
        .filter_map(|(orig, tr)| spoken_text(&orig.text, &tr.text).map(|text| (tr, text)))
        .collect();
    ensure!(!spoken_entries.is_empty(), "no spoken text to synthesize");

    Ok(spoken_entries)
}

fn diarization(rev: &Path, fingerprint: &str) -> Result<Vec<render::Segment>> {
    let segs_path = rev.join("segments.json");
    let segs: Vec<render::Segment> = read(&segs_path).with_context(|| {
        format!(
            "reading anonymous diarization sidecar {} (run `pod2notion render` or use `--single-voice`)",
            segs_path.display()
        )
    })?;
    let actual_seg_fp = render::fingerprint(&segs)?;
    ensure!(
        actual_seg_fp == fingerprint,
        "diarization sidecar {} fingerprint mismatch; run `pod2notion render` to rebuild",
        segs_path.display()
    );
    for (idx, seg) in segs.iter().enumerate() {
        ensure!(
            seg.id == idx + 1,
            "diarization sidecar {} has non-sequential segment ID at index {idx}",
            segs_path.display()
        );
    }

    Ok(segs)
}

fn entry_speaker<'a>(
    segs: &'a [render::Segment],
    tr: &render::ParsedEntry,
) -> Result<&'a Option<String>> {
    let range = segs.get(tr.first_id - 1..tr.last_id).with_context(|| {
        format!(
            "segment range S{:05}–S{:05} out of bounds for diarization sidecar",
            tr.first_id, tr.last_id
        )
    })?;
    let first_seg = range.first().context("empty segment range")?;
    let speaker = &first_seg.speaker;
    ensure!(
        range.iter().all(|s| &s.speaker == speaker),
        "segment range S{:05}–S{:05} spans multiple speakers in diarization sidecar",
        tr.first_id,
        tr.last_id
    );
    Ok(speaker)
}

fn multi_dialogue(
    rev: &Path,
    spoken_entries: &[(&render::ParsedEntry, String)],
    fingerprint: &str,
    rank_above: usize,
) -> Result<(String, Vec<usize>, bool)> {
    let segs = diarization(rev, fingerprint)?;
    let mut speaker_map = BTreeMap::new();
    let mut dialogue = String::new();
    let mut scopes = BTreeSet::new();
    let mut valid_speakers = true;
    for (tr, spoken) in spoken_entries {
        let speaker = entry_speaker(&segs, tr)?;
        valid_speakers &= speaker.as_deref().is_some_and(|id| {
            let (scope, anonymous) = id.split_once('-').unwrap_or(("", id));
            scopes.insert(scope.to_owned());
            anonymous
                .strip_prefix("speaker_")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|digit| digit.is_ascii_digit()))
        });
        // Internal anonymous labels keep provider IDs out of public Markdown and spoken prose.
        let next = speaker_map.len() + 1;
        let label = *speaker_map.entry(speaker.clone()).or_insert(next);
        dialogue.push_str(&dialogue_line(label, spoken));
    }
    let count = speaker_map.len();
    let mut speech = vec![0; count];
    let plan = rev.join("plan.json");
    if count <= rank_above {
        return Ok((
            dialogue,
            speech,
            valid_speakers && scopes.len() == 1 && count == 2,
        ));
    }
    if plan.try_exists()? {
        let plan = read::<crate::asr::Plan>(&plan)?;
        let parts = crate::asr::replay(rev, &plan)?;
        let original = render::segments_with_words(&parts, |_, _, word, pos| {
            if let Some(pos) = pos
                && word.kind.as_ref().and_then(serde_json::Value::as_str) != Some("audio_event")
                && !is_audio_event_only(&word.text)
                && let Some(source) = segs.get(pos.id - 1)
                && let Some(&label) = speaker_map.get(&source.speaker)
            {
                speech[label - 1] += word.text.chars().filter(|c| !c.is_whitespace()).count();
            }
        })?;
        ensure!(
            render::fingerprint(&original)? == fingerprint,
            "source words differ from diarization sidecar"
        );
    } else {
        for seg in segs.iter().filter(|seg| !is_audio_event_only(&seg.text)) {
            if let Some(&label) = speaker_map.get(&seg.speaker) {
                speech[label - 1] += seg.text.chars().filter(|c| !c.is_whitespace()).count();
            }
        }
    }
    Ok((
        dialogue,
        speech,
        valid_speakers && scopes.len() == 1 && count == 2,
    ))
}

fn build_audio_plan(
    opt: &Edition,
    rev: &Path,
    dir: &Path,
    canonical_doc: &render::ParsedDocument,
    translated_doc: &render::ParsedDocument,
    lang: Language,
) -> Result<AudioPlan> {
    let entries = spoken_entries(canonical_doc, translated_doc)?;
    if opt.single_voice {
        let voice = if opt.local_tts {
            opt.voice.first().cloned().unwrap_or_else(|| "0".into())
        } else {
            opt.resolve_single_voice(dir, &translated_doc.episode, lang)?
        };
        let mut speech = String::new();
        for (_, spoken) in entries {
            speech.push_str(&spoken);
            speech.push_str("\n\n");
        }
        return Ok(AudioPlan::SingleVoice { speech, voice });
    }
    let provider = match &opt.provider_pin {
        Some(pin) => Some(pin.clone()),
        None => opt.selection.pin()?,
    };
    let voices = provider.as_ref().map(|pin| pin.pool(dir)).transpose()?;
    let pool = match &voices {
        Some(voices) => voices
            .iter()
            .map(|voice| format!("{}:{}", voice.provider, voice.voice))
            .collect(),
        None => opt.resolve_voice_pool(dir, &translated_doc.episode, lang)?,
    };
    let rank_above = if opt.distinct_voices {
        usize::MAX
    } else {
        pool.len()
    };
    let (dialogue, speech, swap_eligible) = multi_dialogue(
        rev,
        &entries,
        &translated_doc.segments_fingerprint,
        rank_above,
    )?;
    let order = opt.cast_order(dir, &translated_doc.episode, lang, &speech, &pool)?;
    let config = match voices {
        Some(voices) => {
            provider::voice_config(order.into_iter().map(|index| voices[index].clone()))?
        }
        None => voice_config(order.into_iter().map(|index| pool[index].as_str()))?,
    };
    Ok(AudioPlan::MultiVoice {
        dialogue,
        config,
        provider,
        swap_eligible,
    })
}

fn verified_casting(dir: &Path, dialogue: &str, voices: &[String; 2]) -> Result<bool> {
    let config = voice_config(voices.iter().map(String::as_str))?;
    verified_casting_plan(
        dir,
        &AudioPlan::MultiVoice {
            dialogue: dialogue.into(),
            config,
            provider: None,
            swap_eligible: true,
        },
    )
}

fn verified_casting_plan(dir: &Path, plan: &AudioPlan) -> Result<bool> {
    let root = dir.join(format!("audio-{}", audio_identity(plan)?));
    let cache = casting_attempt(&root)?;
    let Some(cache) = cache else { return Ok(false) };
    let sum: String = read(&cache.join("mp3.json"))?;
    Ok(sum.len() == 64
        && sum.bytes().all(|b| b.is_ascii_hexdigit())
        && digest(&cache.join(format!("{sum}.mp3")))? == sum)
}

fn casting_attempt(root: &Path) -> Result<Option<PathBuf>> {
    if !root.join("revision.json").is_file() {
        return Ok(None);
    }
    let attempt: u32 = read(&root.join("revision.json"))?;
    let dir = if attempt == 1 {
        root.to_owned()
    } else {
        root.join(format!("a{attempt}"))
    };
    Ok(dir.join("mp3.json").is_file().then_some(dir))
}

fn legacy_voices(dir: &Path, dialogue: &str) -> Result<[String; 2]> {
    let mut voices = None;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir()
            || !entry.file_name().to_string_lossy().starts_with("audio-")
        {
            continue;
        }
        let Some(cache) = casting_attempt(&entry.path())? else {
            continue;
        };
        if !cache.join("voices.toml").is_file()
            || fs::read_to_string(cache.join("dialogue.md"))? != dialogue
        {
            continue;
        }
        let Some(pair) = two_voices(&fs::read_to_string(cache.join("voices.toml"))?) else {
            continue;
        };
        if !verified_casting(dir, dialogue, &pair)? {
            continue;
        }
        ensure!(
            voices.as_ref().is_none_or(|old| old == &pair),
            "multiple cached castings matched; specify the original two --voice values in order"
        );
        voices = Some(pair);
    }
    voices.context("no verified cached audio with two distinct voices")
}

pub(crate) fn swap_saved(
    root: &Path,
    id: &str,
    lang: Language,
    selected: &[String],
    pin: Option<&Baseline>,
    dest: &Path,
) -> Result<(PathBuf, String)> {
    let ep = crate::episode(root, id)?;
    let _lock = lock(&ep)?;
    swap_saved_locked(&ep, id, lang, selected, pin, dest)
}

pub(crate) fn swap_saved_locked(
    ep: &Path,
    id: &str,
    lang: Language,
    selected: &[String],
    pin: Option<&Baseline>,
    dest: &Path,
) -> Result<(PathBuf, String)> {
    let revision = match pin {
        Some(pin) => pin.revision,
        None => crate::revision(ep)?,
    };
    let rev_name = format!("r{revision}");
    let rev = ep.join(&rev_name);
    let tr = rev.join("translations").join(lang.code());
    let generation = match pin {
        Some(pin) => pin.generation,
        None => read(&tr.join("revision.json")).context("first generate translated audio")?,
    };
    let dir = tr.join(format!("t{generation}"));
    let plan: crate::asr::Plan = read(&rev.join("plan.json"))?;
    let asr_fp = crate::asr::source_fingerprint(&rev, &plan)?;
    let seg_fp = render::fingerprint(&render::segments(crate::asr::replay(&rev, &plan)?)?)?;
    let canonical = render::parse_canonical_markdown(
        &fs::read_to_string(rev.join("transcript.original.md"))?,
        id,
        &rev_name,
        &asr_fp,
        &seg_fp,
    )?;
    let translated = fs::read_to_string(dir.join("transcript.md"))?;
    let doc = render::parse_translated_markdown(
        &translated,
        id,
        &rev_name,
        &asr_fp,
        &seg_fp,
        lang.code(),
    )?;
    ensure!(
        translated_matches_canonical(&canonical, &doc),
        "cached translation does not match canonical transcript"
    );
    let expected = TranslationSource {
        asr_fingerprint: asr_fp,
        segments_fingerprint: seg_fp,
    };
    ensure!(
        read::<TranslationSource>(&dir.join("source.json"))? == expected,
        "cached translation provenance mismatch"
    );
    let (dialogue, _, eligible) = multi_dialogue(
        &rev,
        &spoken_entries(&canonical, &doc)?,
        &doc.segments_fingerprint,
        usize::MAX,
    )?;
    ensure!(
        eligible,
        "voice swap requires exactly two spoken anonymous speakers from one diarization scope"
    );
    let translation_digest = hash(translated.as_bytes());
    let dialogue_digest = hash(dialogue.as_bytes());
    let active = dir.join("active-casting.json");
    let saved: Option<Baseline> = if pin.is_none() && selected.is_empty() && active.is_file() {
        Some(
            read::<Option<Baseline>>(&active)?
                .context("the saved audio has no eligible distinct voice pair")?,
        )
    } else {
        None
    };
    let baseline = pin.or(saved.as_ref());
    let pair = if let Some(pin) = baseline {
        ensure!(
            pin.episode == id
                && pin.language == lang
                && pin.revision == revision
                && pin.generation == generation
                && pin.translation_digest == translation_digest
                && pin.dialogue_digest == dialogue_digest,
            "saved casting disagrees with the cached translation"
        );
        pin.voices.clone()
    } else if selected.is_empty() {
        legacy_voices(&dir, &dialogue)?
    } else {
        selected
            .try_into()
            .map(|[a, b]: &[String; 2]| [a.clone(), b.clone()])
            .map_err(|_| anyhow::anyhow!("specify exactly two original --voice values in order"))?
    };
    let plan = if let Some(qualified) = baseline.and_then(|info| info.qualified.as_ref()) {
        let provider = Some(qualified.provider.clone());
        let config = provider::voice_config(qualified.bindings.iter().cloned())?;
        ensure!(
            verified_casting_plan(
                &dir,
                &AudioPlan::MultiVoice {
                    dialogue: dialogue.clone(),
                    config,
                    provider: provider.clone(),
                    swap_eligible: true,
                }
            )?,
            "the original casting does not have verified cached audio"
        );
        let config = provider::voice_config(qualified.bindings.iter().rev().cloned())?;
        AudioPlan::MultiVoice {
            dialogue,
            config,
            provider,
            swap_eligible: false,
        }
    } else {
        ensure!(
            !pair[0].eq_ignore_ascii_case(&pair[1]),
            "voice swap requires two distinct voices"
        );
        ensure!(
            verified_casting(&dir, &dialogue, &pair)?,
            "the original casting does not have verified cached audio"
        );
        let config = voice_config(pair.iter().rev().map(String::as_str))?;
        AudioPlan::MultiVoice {
            dialogue,
            config,
            provider: None,
            swap_eligible: false,
        }
    };
    let meta: media::Metadata = read(&ep.join("metadata.json"))?;
    let version = saved_transcript_version(&dir, &canonical, &doc);
    let translation = translation_label(
        lang,
        &rev_name,
        generation,
        &translation_digest,
        version.as_deref(),
    );
    fs::create_dir_all(dest)?;
    audio(
        &dir.join("swapped"),
        &plan,
        &Edition::default(),
        (dest, &meta.filename(), &translation, ".swapped"),
    )
}

pub(crate) fn swap_cli(root: &Path, id: &str, options: &Edition, dest: &Path) -> Result<PathBuf> {
    let lang = options
        .translate
        .context("voice swap requires --translate")?;
    swap_saved(root, id, lang, &options.voice, None, dest).map(|(path, _)| path)
}

pub fn generate(
    source: &SourceProvenance<'_>,
    rev: &Path,
    dest: &Path,
    lang: Language,
    opt: &Edition,
    stages: &mut crate::Stages<'_>,
) -> Result<(PathBuf, String)> {
    let canonical_path = rev.join("transcript.original.md");
    let canonical_md = fs::read_to_string(&canonical_path)
        .with_context(|| format!("reading canonical Markdown {}", canonical_path.display()))?;
    let canonical_doc = render::parse_canonical_markdown(
        &canonical_md,
        source.episode,
        source.revision,
        source.asr_fingerprint,
        source.segments_fingerprint,
    )
    .with_context(|| format!("validating canonical Markdown {}", canonical_path.display()))?;

    stages.ready(
        source.episode,
        source.revision,
        crate::Artifact::Transcript,
        &canonical_path,
        None,
    )?;
    let root = rev.join("translations").join(lang.code());
    let generation = generation(&root, opt.retranslate)?;
    let dir = root.join(format!("t{generation}"));
    fs::create_dir_all(&dir)?;
    let expected_source = TranslationSource {
        asr_fingerprint: canonical_doc.asr_fingerprint.clone(),
        segments_fingerprint: canonical_doc.segments_fingerprint.clone(),
    };
    let transcript_path = dir.join("transcript.md");
    let cached = if transcript_path.exists() {
        let saved = fs::read_to_string(&transcript_path).with_context(|| {
            format!("reading translated Markdown {}", transcript_path.display())
        })?;
        if render::legacy_translation(&saved, &canonical_doc, lang.code())? {
            None
        } else {
            let mut parsed = render::parse_translated_markdown(
                &saved,
                source.episode,
                source.revision,
                &canonical_doc.asr_fingerprint,
                &canonical_doc.segments_fingerprint,
                lang.code(),
            )
            .with_context(|| {
                format!(
                    "validating translated Markdown {}",
                    transcript_path.display()
                )
            })?;
            let same_passages = parsed.duration.is_empty()
                || canonical_doc.entries.iter().all(|entry| {
                    translation_checkpoint(&dir, &normalize_paragraph(&entry.text)).is_file()
                });
            if same_passages && translated_matches_canonical(&canonical_doc, &parsed) {
                for (entry, source) in parsed.entries.iter_mut().zip(&canonical_doc.entries) {
                    entry.start.clone_from(&source.start);
                }
                Some((
                    render::render_translated_markdown(
                        &canonical_doc,
                        lang.code(),
                        "hymt",
                        &parsed.entries,
                    )?,
                    saved_transcript_version(&dir, &canonical_doc, &parsed),
                ))
            } else {
                eprintln!("Transcript passages changed; reusing translation for matching passages");
                None
            }
        }
    } else {
        None
    };
    ensure!(
        !opt.cached_translation_only || cached.is_some(),
        "Edge verification retry requires the saved translation"
    );
    ensure_translation_source(&dir, &expected_source)?;
    let mut warmer = None;
    let (markdown, version) = match cached {
        Some(saved) => saved,
        None => {
            warmer = pipeline::Warmer::prepare(opt, rev, &dir, &canonical_doc, lang);
            translate_canonical_document(
                &canonical_doc,
                &dir,
                lang,
                generation > 1,
                &mut warmer,
                stages,
            )?
        }
    };
    atomic(&transcript_path, markdown.as_bytes())?;

    let translation_digest = hash(markdown.as_bytes());
    let translation = translation_label(
        lang,
        source.revision,
        generation,
        &translation_digest,
        version.as_deref(),
    );
    let suffix = crate::filename::translation_suffix(&translation, "", ".md");
    let path = dest.join(crate::filename::translated(source.filename, &suffix));
    atomic(&path, markdown.as_bytes())?;
    stages.ready(
        source.episode,
        &format!("{}/t{generation}", source.revision),
        crate::Artifact::Translation,
        &transcript_path,
        Some(&translation),
    )?;
    eprintln!("Translated Markdown: {}", path.display());
    if opt.audio {
        // TTS always consumes the saved, validated translated Markdown from disk.
        let saved_translated_md = fs::read_to_string(&transcript_path).with_context(|| {
            format!("reading translated Markdown {}", transcript_path.display())
        })?;
        let translated_doc = render::parse_translated_markdown(
            &saved_translated_md,
            source.episode,
            source.revision,
            &canonical_doc.asr_fingerprint,
            &canonical_doc.segments_fingerprint,
            lang.code(),
        )
        .with_context(|| {
            format!(
                "validating translated Markdown {}",
                transcript_path.display()
            )
        })?;
        if opt.verify_edge {
            let request = verification::Request::prepare_edition(
                &dir,
                rev,
                source,
                (generation, &translation),
                (&canonical_doc, &translated_doc),
                opt,
            )?;
            let verified = request.run(dest, opt.verify_offline, stages)?;
            stages.ready(
                source.episode,
                &format!("{}/t{generation}", source.revision),
                crate::Artifact::Speech,
                &verified.path,
                Some(&verified.label),
            )?;
            eprintln!("Translated audio: {}", verified.path.display());
            return Ok((verified.path, saved_translated_md));
        }
        let plan = build_audio_plan(opt, rev, &dir, &canonical_doc, &translated_doc, lang)?;
        if let Some(active) = warmer {
            active.finish();
        }
        let (mp3, label) = audio(&dir, &plan, opt, (dest, source.filename, &translation, ""))?;
        let baseline = match &plan {
            AudioPlan::MultiVoice {
                dialogue,
                config,
                provider,
                swap_eligible: true,
            } => {
                let revision = source
                    .revision
                    .strip_prefix('r')
                    .context("invalid revision")?
                    .parse()?;
                let qualified = match provider {
                    Some(pin) => provider::two_bindings(config)?.map(|bindings| QualifiedPair {
                        provider: pin.clone(),
                        bindings,
                    }),
                    None => None,
                };
                let names = match &qualified {
                    Some(voices) => {
                        Some(voices.bindings.each_ref().map(|voice| voice.voice.clone()))
                    }
                    None => two_voices(config),
                };
                names.map(|voices| Baseline {
                    episode: source.episode.into(),
                    revision,
                    generation,
                    language: lang,
                    voices,
                    translation_digest: hash(saved_translated_md.as_bytes()),
                    dialogue_digest: hash(dialogue.as_bytes()),
                    qualified,
                })
            }
            _ => None,
        };
        save(&dir.join("active-casting.json"), &baseline)?;
        if let Some(callback) = stages.0.as_mut() {
            callback.casting(baseline)?;
        }
        stages.ready(
            source.episode,
            &format!("{}/t{generation}", source.revision),
            crate::Artifact::Speech,
            &mp3,
            Some(&label),
        )?;
        eprintln!("Translated audio: {}", mp3.display());
        return Ok((mp3, saved_translated_md));
    }
    Ok((path, markdown))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_cast_at_and_above_capacity() -> Result<()> {
        for lang in [Language::Zh, Language::En] {
            let (catalog, preferred) = lang.voice_catalog();
            let names: Vec<_> = catalog.lines().collect();
            let count = names.len();
            let cast = |episode: &str, speakers, opts: Edition| -> Result<Vec<String>> {
                let dir = tempfile::tempdir()?;
                let config = opts.cast(dir.path(), episode, lang, &vec![1; speakers])?;
                let parsed: toml::Table = toml::from_str(&config)?;
                Ok((1..=speakers)
                    .map(|i| {
                        parsed["speakers"][format!("Voice{i}")]["voice"]
                            .as_str()
                            .unwrap()
                            .to_owned()
                    })
                    .collect())
            };
            let distinct = cast("one", count, Edition::default())?;
            assert_eq!(distinct[..preferred], names[..preferred]);
            assert_eq!(distinct.iter().collect::<BTreeSet<_>>().len(), count);
            assert!(distinct.iter().all(|v| names.contains(&v.as_str())));
            assert_ne!(distinct, cast("two", count, Edition::default())?);
            let overflow = count + 8;
            let shared = cast("one", overflow, Edition::default())?;
            assert_eq!(shared[..count], distinct);
            assert!(shared[count..].iter().all(|v| v == &distinct[count - 1]));
            assert_eq!(shared, cast("one", overflow, Edition::default())?);
            let single = Edition {
                single_voice: true,
                ..Default::default()
            };
            let single_dir = tempfile::tempdir()?;
            assert_eq!(
                single.resolve_single_voice(single_dir.path(), "one", lang)?,
                names[0]
            );
            let single_explicit = Edition {
                single_voice: true,
                voice: vec![names[1].into(), names[1].to_ascii_uppercase()],
                ..Default::default()
            };
            assert_eq!(
                single_explicit.resolve_single_voice(single_dir.path(), "one", lang)?,
                names[1]
            );
            let single_conflict = Edition {
                single_voice: true,
                voice: vec![names[0].into(), names[1].into()],
                ..Default::default()
            };
            assert!(
                single_conflict
                    .resolve_single_voice(single_dir.path(), "one", lang)
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn principal_voices_are_exclusive_even_when_they_appear_late() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let voices = (1..=8).map(|i| format!("voice-{i}")).collect::<Vec<_>>();
        let mut settings = Edition {
            voice: voices.clone(),
            ..Default::default()
        };
        let mut counts = [100; 20];
        for (i, count) in counts[13..].iter_mut().enumerate() {
            *count = 101 + i;
        }
        let read_cast = |settings: &Edition| -> Result<Vec<String>> {
            let parsed: toml::Table =
                toml::from_str(&settings.cast(dir.path(), "panel", Language::Zh, &counts)?)?;
            Ok((1..=20)
                .map(|i| {
                    parsed["speakers"][format!("Voice{i}")]["voice"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
                .collect())
        };
        let ranked = read_cast(&settings)?;
        assert!(ranked[..13].iter().all(|voice| voice == &voices[7]));
        assert!(ranked[13..].iter().rev().eq(&voices[..7]));

        settings.reuse.random_reuse_policy = Some(ReusePolicy::Threshold);
        for (share, exclusive) in [(0., 7), (0.05, 6), (0.1, 2), (1., 2)] {
            settings.reuse.principal_speaker_min_share = Some(share);
            let actual = read_cast(&settings)?;
            assert!(
                actual[20 - exclusive..]
                    .iter()
                    .rev()
                    .eq(&voices[..exclusive])
            );
            assert!(
                actual[..20 - exclusive]
                    .iter()
                    .all(|voice| !voices[..exclusive].contains(voice))
            );
            assert_eq!(actual, read_cast(&settings)?);
        }
        for invalid in [-0.01, 1.01, f64::NAN, f64::INFINITY] {
            settings.reuse.principal_speaker_min_share = Some(invalid);
            assert!(read_cast(&settings).is_err());
        }
        Ok(())
    }

    #[test]
    fn cli_overflow_resumes_the_established_mapping_after_config_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let counts = [100; 20];
        let edition = Edition::default();
        let updated = CastingPreference {
            random_reuse_policy: Some(ReusePolicy::Threshold),
            principal_speaker_min_share: Some(1.),
        };
        let first = edition.cast(dir.path(), "panel", Language::Zh, &counts)?;
        let reloaded = edition.with_casting_preference(updated)?;
        assert_eq!(
            first,
            reloaded.cast(dir.path(), "panel", Language::Zh, &counts)?
        );
        let recast = Edition {
            reuse: updated,
            ..edition
        };
        assert_ne!(
            first,
            recast.cast(dir.path(), "panel", Language::Zh, &counts)?
        );
        Ok(())
    }

    #[test]
    fn shorter_pinned_pool_keeps_its_order_and_gains_distinct_voices() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pin = dir.path().join("default-voices.json");
        let names = ["zh-TW-HsiaoChenNeural", "zh-CN-YunyangNeural"];
        save(&pin, &names)?;
        let opts = Edition::default();
        let config = opts.cast(dir.path(), "episode", Language::Zh, &[1; 8])?;
        let parsed: toml::Table = toml::from_str(&config)?;
        assert_eq!(
            parsed["speakers"]["Voice1"]["voice"].as_str(),
            Some(names[0])
        );
        assert_eq!(
            parsed["speakers"]["Voice2"]["voice"].as_str(),
            Some(names[1])
        );
        let pool: Vec<String> = read(&pin)?;
        assert_eq!(pool.iter().collect::<BTreeSet<_>>().len(), 8);
        assert_eq!(
            config,
            opts.cast(dir.path(), "episode", Language::Zh, &[1; 8])?
        );
        let mut counts = [1; 9];
        counts[6] = 3;
        counts[7] = 2;
        for telegram_delivery in [false, true] {
            let legacy: Edition = serde_json::from_value(serde_json::json!({
                "random_reuse": true,
                "telegram_delivery": telegram_delivery
            }))?;
            let legacy_dir = tempfile::tempdir()?;
            save(&legacy_dir.path().join("default-voices.json"), &names)?;
            let previous: toml::Table = toml::from_str(&legacy.cast(
                legacy_dir.path(),
                "episode",
                Language::Zh,
                &counts,
            )?)?;
            assert_eq!(
                previous["speakers"]["Voice7"]["voice"].as_str(),
                Some(names[0])
            );
            assert_eq!(
                previous["speakers"]["Voice8"]["voice"].as_str(),
                Some(names[1])
            );
        }
        let ranked: toml::Table =
            toml::from_str(&opts.cast(dir.path(), "episode", Language::Zh, &counts)?)?;
        assert_eq!(
            ranked["speakers"]["Voice7"]["voice"].as_str(),
            Some(names[1])
        );
        assert_eq!(
            ranked["speakers"]["Voice8"]["voice"].as_str(),
            Some(names[0])
        );
        Ok(())
    }

    #[test]
    fn audio_event_only_detection_is_strict_and_fail_safe() {
        for pure in [
            "[laughing]",
            "[indistinct background chatter]",
            "[laughs] [music]",
            "(applause)",
            "  [music] (soft applause)  ",
            "[sighs], (laughter).",
            "(笑声)",
            "（掌声）",
            "【笑声】",
            "[music (soft)]",
        ] {
            assert!(
                is_audio_event_only(pure),
                "expected audio-event-only for {pure:?}"
            );
        }
        for spoken in [
            "[laughing] Wow.",
            "Really? [laughing]",
            "[laughing] 真的吗？",
            "（笑声）太好了",
            "【音乐】开场白",
            "[unclosed text",
            "unopened text]",
            "(unclosed",
            "[mismatched)",
            "[laughing] (unclosed",
            "[laughing] )",
            "Hello, world!",
            "今天我们来聊聊播客转录。",
            "",
            "   ",
            "...",
            "[]",
            "()",
        ] {
            assert!(
                !is_audio_event_only(spoken),
                "expected spoken (fail-safe false) for {spoken:?}"
            );
        }
    }

    #[test]
    fn speaker_free_translated_markdown_and_source_guard() -> Result<()> {
        let meta = media::Metadata {
            output_stem: None,
            extractor_key: "Example".into(),
            id: "ep1".into(),
            title: "Test Episode".into(),
            webpage_url: "https://example.org/ep1".into(),
            uploader: Some("Host".into()),
            upload_date: Some("20261201".into()),
            description: None,
            tags: None,
            chapters: None,
            duration: None,
        };
        let asr_fp = format!("blake3:{}", "1".repeat(64));
        let segs = [
            render::Segment {
                id: 1,
                start: 0.0,
                end: 1.0,
                speaker: None,
                text: "Opening note.".into(),
            },
            render::Segment {
                id: 2,
                start: 1.5,
                end: 2.5,
                speaker: Some("part1-speaker_0".into()),
                text: "First part.".into(),
            },
            render::Segment {
                id: 3,
                start: 3.0,
                end: 4.0,
                speaker: Some("part1-speaker_0".into()),
                text: "Still first part.".into(),
            },
            render::Segment {
                id: 4,
                start: 4.5,
                end: 5.0,
                speaker: Some("part2-speaker_9".into()),
                text: "[applause]".into(),
            },
            render::Segment {
                id: 5,
                start: 5.5,
                end: 6.5,
                speaker: Some("part2-speaker_0".into()),
                text: "Second part.".into(),
            },
        ];
        let ep = "Example-ep1-1234567890ab";
        let doc = render::document(
            &meta,
            &render::Provenance {
                episode: ep,
                revision: "r1",
                model: "scribe_v3",
                duration: 10.0,
                asr_fingerprint: &asr_fp,
            },
            render::View::Timestamped,
            &segs,
        )?;
        let canonical = render::parse_canonical_markdown(
            &doc.markdown,
            ep,
            "r1",
            &doc.asr_fingerprint,
            &doc.segments_fingerprint,
        )?;
        let translated_entries: Vec<_> = canonical
            .entries
            .iter()
            .map(|e| render::ParsedEntry {
                start: e.start.clone(),
                first_id: e.first_id,
                last_id: e.last_id,
                text: format!("ZH:{}", e.text),
            })
            .collect();
        let markdown =
            render::render_translated_markdown(&canonical, "zh", "hymt", &translated_entries)?;

        // Translated Markdown uses speaker-free translated-v1 locators and leaks zero speaker IDs.
        assert!(markdown.contains("Schema: translated-v1"));
        assert!(markdown.contains("**00:00:00 | S00001**\n\nZH:Opening note.\n\n"));
        assert!(
            markdown
                .contains("**00:00:01 | S00002–S00003**\n\nZH:First part. Still first part.\n\n")
        );
        assert!(markdown.contains("**00:00:04 | S00004**\n\nZH:\\[applause\\]\n\n"));
        assert!(markdown.contains("**00:00:05 | S00005**\n\nZH:Second part.\n\n"));
        for leaked in ["Unattributed", "speaker_0", "speaker_9", "part1-", "part2-"] {
            assert!(!markdown.contains(leaked), "leaked {leaked} in markdown");
        }

        // Translation source.json records fingerprints and rejects mismatches cleanly.
        let dir = tempfile::tempdir()?;
        let src = TranslationSource {
            asr_fingerprint: doc.asr_fingerprint.clone(),
            segments_fingerprint: doc.segments_fingerprint.clone(),
        };
        assert!(!ensure_translation_source(dir.path(), &src)?);
        assert!(ensure_translation_source(dir.path(), &src)?);
        let mismatched_asr = TranslationSource {
            asr_fingerprint: format!("blake3:{}", "2".repeat(64)),
            segments_fingerprint: doc.segments_fingerprint.clone(),
        };
        assert!(ensure_translation_source(dir.path(), &mismatched_asr).is_err());
        let mismatched_seg = TranslationSource {
            asr_fingerprint: doc.asr_fingerprint.clone(),
            segments_fingerprint: format!("blake3:{}", "3".repeat(64)),
        };
        assert!(ensure_translation_source(dir.path(), &mismatched_seg).is_err());

        // Single-voice TTS derives pure speech prose without reading segments.json.
        let parsed_translated = render::parse_translated_markdown(
            &markdown,
            ep,
            "r1",
            &doc.asr_fingerprint,
            &doc.segments_fingerprint,
            "zh",
        )?;
        let rev_dir = tempfile::tempdir()?;
        let tr_dir = tempfile::tempdir()?;
        let single_opt = Edition {
            single_voice: true,
            voice: vec!["zh-TW-HsiaoChenNeural".into()],
            ..Default::default()
        };
        assert!(
            !rev_dir.path().join("segments.json").exists(),
            "segments.json must not exist for single-voice test"
        );
        let single_plan = build_audio_plan(
            &single_opt,
            rev_dir.path(),
            tr_dir.path(),
            &canonical,
            &parsed_translated,
            Language::Zh,
        )?;
        assert_eq!(
            single_plan,
            AudioPlan::SingleVoice {
                speech:
                    "ZH:Opening note.\n\nZH:First part. Still first part.\n\nZH:Second part.\n\n"
                        .into(),
                voice: "zh-TW-HsiaoChenNeural".into(),
            }
        );

        // Multi-voice fails cleanly when segments.json is missing or mismatched.
        assert!(
            build_audio_plan(
                &Edition::default(),
                rev_dir.path(),
                tr_dir.path(),
                &canonical,
                &parsed_translated,
                Language::Zh,
            )
            .is_err()
        );
        let mut tampered_segs = segs.to_vec();
        tampered_segs[0].text = "Tampered.".into();
        save(&rev_dir.path().join("segments.json"), &tampered_segs)?;
        assert!(
            build_audio_plan(
                &Edition::default(),
                rev_dir.path(),
                tr_dir.path(),
                &canonical,
                &parsed_translated,
                Language::Zh,
            )
            .is_err()
        );

        // Multi-voice succeeds with verified segments.json and assigns 3 anonymous voice slots.
        save(&rev_dir.path().join("segments.json"), &segs)?;
        let multi_plan = build_audio_plan(
            &Edition::default(),
            rev_dir.path(),
            tr_dir.path(),
            &canonical,
            &parsed_translated,
            Language::Zh,
        )?;
        match multi_plan {
            AudioPlan::MultiVoice {
                dialogue, config, ..
            } => {
                assert_eq!(
                    dialogue,
                    "**Voice1:** ZH:Opening note.\n\n\
                     **Voice2:** ZH:First part. Still first part.\n\n\
                     **Voice3:** ZH:Second part.\n\n"
                );
                for leaked in ["Unattributed", "speaker_0", "speaker_9", "part1-", "part2-"] {
                    assert!(!dialogue.contains(leaked));
                    assert!(!config.contains(leaked));
                }
                let parsed_cfg: toml::Table = toml::from_str(&config)?;
                let voices: BTreeSet<&str> = (1..=3)
                    .map(|i| {
                        parsed_cfg["speakers"][format!("Voice{i}")]["voice"]
                            .as_str()
                            .unwrap()
                    })
                    .collect();
                assert_eq!(voices.len(), 3);
            }
            AudioPlan::SingleVoice { .. } => panic!("expected multi-voice plan"),
        }
        Ok(())
    }
}
