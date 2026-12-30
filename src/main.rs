mod asr;
mod doc;
mod dubbing;
mod edition;
mod filename;
mod keyterms;
mod media;
mod notion;
mod quality;
mod render;
mod second_pass;
mod store;
#[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
mod subtitles;
#[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
mod telegram;
mod url_norm;
use anyhow::{Context, Result, bail, ensure};
use asr::{Plan, Settings};
use clap::{Args, Parser, Subcommand, error::ErrorKind};
use render::Format;
use serde::Deserialize;
use serde_json::json;
use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::Command,
};
use store::*;

#[derive(Parser)]
#[command(
    version,
    about = "Archive an episode with resumable ElevenLabs speaker diarization",
    after_help = "Shortcut: pod2notion URL [OPTIONS]"
)]
struct Cli {
    #[arg(long, global = true, env = "POD2NOTION_DATA_DIR")]
    data_dir: Option<PathBuf>,
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Download, transcribe, export and optionally publish an episode
    Ingest {
        url: Option<String>,
        #[arg(long, conflicts_with_all = ["url", "audio_file"], required_unless_present_any = ["url", "audio_file"])]
        batch: Option<PathBuf>,
        /// Ingest a local audio file without a URL
        #[arg(long, conflicts_with = "url")]
        audio_file: Option<PathBuf>,
        #[command(flatten)]
        run: Run,
    },
    /// Translate and narrate a local document using the selected external tools
    Doc {
        file: PathBuf,
        #[arg(short = 'o', long, default_value = ".")]
        output_dir: PathBuf,
        #[command(flatten)]
        options: doc::Options,
    },
    /// Continue from the last durable checkpoint
    #[command(hide = true)]
    Resume {
        episode: String,
        /// Recover one outstanding part without starting another submission or exporting.
        #[arg(long, requires = "recover_id")]
        recover_only: bool,
        #[command(flatten)]
        run: Run,
    },
    /// Resume a saved strict Edge job. Authorizes upload of generated candidates unless offline.
    ResumeEdgeVerification {
        /// request.json printed when strict Edge verification starts
        request: PathBuf,
        #[arg(short = 'o', long, default_value = ".")]
        output_dir: PathBuf,
        /// Use only saved verification evidence
        #[arg(long)]
        verify_offline: bool,
    },
    /// Export directly from saved provider JSON without external tools
    Render {
        episode: String,
        #[command(flatten)]
        export: Export,
        #[arg(long)]
        revision: Option<u32>,
    },
    /// Build an uncertainty report from a saved ASR revision without external tools
    Quality {
        episode: String,
        #[arg(long)]
        revision: Option<u32>,
        #[command(flatten)]
        options: quality::Options,
    },
    /// Preview or run selective second-pass ASR using cached source audio
    SecondPass {
        episode: String,
        #[arg(long)]
        revision: Option<u32>,
        #[command(flatten)]
        options: second_pass::Options,
    },
    /// Prepare reviewed private source references and a translated audio plan
    Dub {
        episode: String,
        #[arg(long)]
        revision: Option<u32>,
        #[command(flatten)]
        options: dubbing::Options,
    },
    /// Prepare local lossless reference candidates grouped by anonymous source label
    SpeakerReferences {
        episode: String,
        #[arg(long)]
        revision: Option<u32>,
        /// Non-secret authorization record for local reference use
        #[arg(long, required_unless_present = "prune")]
        authorization_ref: Option<String>,
        /// Remove private bundles past the configured age in this revision only
        #[arg(long, conflicts_with = "authorization_ref")]
        prune: bool,
    },
    Status {
        episode: String,
    },
    #[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
    /// Run the Telegram worker, check its endpoint, or prepare audio for delivery
    Telegram {
        #[command(subcommand)]
        action: telegram::Action,
    },
    /// Inspect tools, authentication and destination without paid requests
    Doctor,
}
#[derive(Args, Default)]
struct Run {
    #[arg(skip)]
    download_url: Option<String>,
    #[arg(skip)]
    downloader: Option<PathBuf>,
    #[arg(skip)]
    download_limit: Option<u64>,
    #[arg(skip)]
    cached_asr_only: bool,
    #[arg(skip)]
    cached_recast: bool,
    #[command(flatten)]
    edition: edition::Edition,
    #[command(flatten)]
    export: Export,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    language: Option<String>,
    #[command(flatten)]
    native_asr: asr::Native,
    /// Print the planned settings, billable duration and cost estimate without submitting ASR
    #[arg(long, conflicts_with_all = ["retry_unknown", "recover_id", "republish", "swap_voices"])]
    asr_preview: bool,
    #[arg(long="keyterms",value_name="TERM",action=clap::ArgAction::Append)]
    keyterms: Vec<String>,
    #[command(flatten)]
    contextual_keyterms: keyterms::Options,
    #[arg(long)]
    no_notion: bool,
    /// Preview or remove sustained digital silence, retaining 1.5 s margins
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true")]
    vad: Option<bool>,
    #[arg(long, env = "POD2NOTION_PARENT")]
    parent: Option<String>,
    /// Start a new billable ASR revision, retaining the original
    #[arg(long,conflicts_with_all=["retry_unknown","recover_id"])]
    retranscribe: bool,
    /// Explicitly retry an uncertain request; this may incur another charge
    #[arg(long, conflicts_with = "recover_id")]
    retry_unknown: bool,
    /// Recover the first uncertain part from its known ElevenLabs transcription ID
    #[arg(long)]
    recover_id: Option<String>,
    /// Export private speaker references after ASR and before source cleanup
    #[arg(long, conflicts_with_all = ["asr_preview", "recover_id", "swap_voices"])]
    speaker_reference_authorization_ref: Option<String>,
    /// Require publication and synchronize the existing episode page
    #[arg(long, conflicts_with = "no_notion")]
    republish: bool,
}
#[derive(Args, Default)]
struct Export {
    #[arg(short = 'o', long, default_value = ".")]
    output_dir: PathBuf,
    #[arg(long, value_enum, default_value = "md")]
    format: Option<Format>,
    /// Print only the requested document on stdout
    #[arg(long)]
    stdout: bool,
    /// Use legacy per-segment Markdown and Notion blocks instead of compact paragraphs
    #[arg(long)]
    granular: bool,
    /// Include playback times in the original-language compact Markdown and Notion blocks
    #[arg(long, conflicts_with = "granular")]
    timestamped: bool,
}
#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
    #[serde(default)]
    telegram: telegram::Config,
    #[cfg(not(any(feature = "telegram-bot", feature = "telegram-tdlib")))]
    #[serde(rename = "telegram")]
    _telegram: Option<serde::de::IgnoredAny>,
    model: Option<String>,
    language: Option<String>,
    #[serde(default)]
    asr: asr::Native,
    retain_audio: Option<bool>,
    speaker_reference_retention_days: Option<u32>,
    vad: Option<bool>,
    #[serde(default)]
    casting: edition::CastingPreference,
    keyterms: Option<Vec<String>>,
    #[serde(default)]
    contextual_keyterms: keyterms::Options,
    parent: Option<String>,
    data_dir: Option<PathBuf>,
}
fn revision(ep: &Path) -> Result<u32> {
    read(&ep.join("revision.json"))
}
fn episode(root: &Path, id: &str) -> Result<PathBuf> {
    ensure!(
        !id.is_empty()
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)),
        "invalid episode ID"
    );
    let ep = root.join("episodes").join(id);
    ensure!(ep.join("metadata.json").exists(), "unknown episode {id}");
    Ok(ep)
}
fn locate(root: &Path, url: &str) -> Result<String> {
    locate_with(root, url, None)
}
fn locate_cached(root: &Path, url: &str, norm: &url_norm::CanonicalUrl) -> Result<Option<String>> {
    let urls_dir = root.join("urls");
    let canonical_alias = urls_dir.join(hash(norm.canonical.as_bytes()));
    if canonical_alias.exists() {
        return Ok(Some(read(&canonical_alias)?));
    }
    if url != norm.canonical {
        let raw_alias = urls_dir.join(hash(url.as_bytes()));
        if raw_alias.exists() {
            let id: String = read(&raw_alias)?;
            if root
                .join("episodes")
                .join(&id)
                .join("metadata.json")
                .exists()
            {
                save(&canonical_alias, &id)?;
            }
            return Ok(Some(id));
        }
    }
    if let Some(known_id) = &norm.known_episode_key
        && root
            .join("episodes")
            .join(known_id)
            .join("metadata.json")
            .exists()
    {
        save(&canonical_alias, known_id)?;
        return Ok(Some(known_id.clone()));
    }
    Ok(None)
}
fn locate_with(root: &Path, url: &str, downloader: Option<&Path>) -> Result<String> {
    let norm = url_norm::canonicalize_url(url)?;
    if let Some(id) = locate_cached(root, url, &norm)? {
        return Ok(id);
    }
    let m = media::discover(&norm.fetch, downloader)?;
    let id = m.key();
    let ep = root.join("episodes").join(&id);
    let _lock = lock(&ep)?;
    if !ep.join("metadata.json").exists() {
        save(&ep.join("metadata.json"), &m)?;
    }
    let urls_dir = root.join("urls");
    let canonical_alias = urls_dir.join(hash(norm.canonical.as_bytes()));
    save(&canonical_alias, &id)?;
    if let Ok(webpage_norm) = url_norm::canonicalize_url(&m.webpage_url)
        && webpage_norm.canonical != norm.canonical
    {
        let webpage_alias = urls_dir.join(hash(webpage_norm.canonical.as_bytes()));
        save(&webpage_alias, &id)?;
    }
    Ok(id)
}
fn write_stdout(data: &[u8]) -> Result<()> {
    match io::stdout().lock().write_all(data) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => Ok(other?),
    }
}
struct Transcript {
    meta: media::Metadata,
    segs: Vec<render::Segment>,
    doc: render::Document,
    path: PathBuf,
    output: String,
}
fn export(ep: &Path, rev: &Path, id: &str, options: &Export) -> Result<Transcript> {
    let plan: Plan = read(&rev.join("plan.json"))?;
    let (segs, layout) = render::source_layout(asr::replay(rev, &plan)?)?;
    let asr_fp = asr::source_fingerprint(rev, &plan)?;
    let meta: media::Metadata = read(&ep.join("metadata.json"))?;
    let rev_name = rev
        .file_name()
        .context("missing revision")?
        .to_string_lossy()
        .into_owned();
    let info = render::Provenance {
        episode: id,
        revision: &rev_name,
        model: &plan.settings.model,
        duration: plan.duration,
        asr_fingerprint: &asr_fp,
    };
    let (canonical_md, doc) = if options.granular || options.timestamped {
        let compact = render::document_with_source(
            &meta,
            &info,
            render::View::Compact,
            &segs,
            Some(&layout),
        )?;
        let view = if options.granular {
            render::View::Granular
        } else {
            render::View::Timestamped
        };
        let projection = render::document_with_source(&meta, &info, view, &segs, None)?;
        (Some(compact.markdown), projection)
    } else {
        (
            None,
            render::document_with_source(
                &meta,
                &info,
                render::View::Compact,
                &segs,
                Some(&layout),
            )?,
        )
    };
    save(&rev.join("segments.json"), &segs)?;
    save(&rev.join("segment-text.json"), &layout)?;
    atomic(
        &rev.join("transcript.original.md"),
        canonical_md.as_deref().unwrap_or(&doc.markdown).as_bytes(),
    )?;
    let stem = meta.filename();
    atomic(
        &options.output_dir.join(format!("{stem}.md")),
        doc.markdown.as_bytes(),
    )?;
    let fmt = options.format.unwrap_or(Format::Md);
    let path = options.output_dir.join(format!("{stem}.{}", fmt.ext()));
    let output = if fmt == Format::Md {
        doc.markdown.clone()
    } else {
        let s = render::export_format(fmt, &doc, &segs);
        atomic(&path, s.as_bytes())?;
        s
    };
    Ok(Transcript {
        meta,
        segs,
        doc,
        path,
        output,
    })
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Artifact {
    OriginalAudio,
    Transcript,
    Translation,
    Speech,
    #[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
    DubbedSpeech,
    #[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
    EnglishSubtitle,
    #[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
    ChineseSubtitle,
}

/// All callbacks run under the episode lock. Returning an error stops the pipeline.
pub(crate) trait StageEvents {
    fn pin_revision(&mut self, episode: &str, revision: &str) -> Result<()>;
    fn progress(&mut self, stage: &str, index: usize, total: usize);
    fn ready(
        &mut self,
        episode: &str,
        revision: &str,
        kind: Artifact,
        path: &Path,
        translation: Option<&str>,
    ) -> Result<()>;
    fn casting(&mut self, _: Option<edition::Baseline>) -> Result<()> {
        Ok(())
    }
    fn edge_verification(&mut self, _: &Path) -> Result<()> {
        Ok(())
    }
    fn authorize_edge_upload(&mut self, _: &Path) -> Result<()> {
        Ok(())
    }
    fn edge_verified(&mut self, _: &str) -> Result<()> {
        Ok(())
    }
    /// Admit the measured input before any delivery or paid submission, including cached jobs.
    fn measured(&mut self, _duration: f64, _billable: f64) -> Result<()> {
        Ok(())
    }
    /// Estimate approval using episode duration and the audio still requiring new submissions.
    fn preflight(
        &mut self,
        episode: &str,
        revision: &str,
        duration: f64,
        remaining_secs: f64,
    ) -> Result<()>;
    /// Authorize and reserve one submission before its durable request intent is written.
    fn bill(&mut self, episode: &str, revision: &str, part: usize, seconds: f64) -> Result<()>;
    fn rejected(&mut self, episode: &str, revision: &str, part: usize) -> Result<()>;
}
#[derive(Default)]
pub(crate) struct Stages<'a>(pub Option<&'a mut dyn StageEvents>);
impl Stages<'_> {
    fn ready(
        &mut self,
        episode: &str,
        rev: &str,
        kind: Artifact,
        path: &Path,
        translation: Option<&str>,
    ) -> Result<()> {
        if let Some(callback) = self.0.as_mut() {
            callback.ready(episode, rev, kind, path, translation)?;
        }
        Ok(())
    }
}

fn process(root: &Path, id: &str, r: &Run, cfg: &Config) -> Result<()> {
    if r.edition.swap_voices {
        let path = edition::swap_cli(root, id, &r.edition, &r.export.output_dir)?;
        println!("{}", path.display());
        return Ok(());
    }
    let output = process_stages(root, id, r, cfg, &mut Stages::default())?;
    if r.export.stdout {
        write_stdout(output.as_bytes())
    } else {
        writeln!(io::stdout().lock(), "{output}")?;
        Ok(())
    }
}
fn process_url(root: &Path, url: &str, run: &Run, cfg: &Config) -> Result<()> {
    let id = if run.edition.swap_voices {
        locate_cached(root, url, &url_norm::canonicalize_url(url)?)?
            .context("no cached episode for voice swap")?
    } else {
        locate(root, url)?
    };
    process(root, &id, run, cfg)
}
fn destination(ep: &Path, r: &Run, cfg: &Config) -> Result<Option<String>> {
    let dest = ep.join("destination.json");
    let mut parent = if dest.exists() {
        Some(read::<String>(&dest)?)
    } else {
        None
    };
    if let Some(s) = r
        .parent
        .as_ref()
        .or(parent.as_ref())
        .or(cfg.parent.as_ref())
    {
        let normalized = notion::canonical_parent(s)?;
        if ep.join("notion/create.json").exists() || ep.join("notion/page.json").exists() {
            ensure!(
                parent.as_ref().is_none_or(|old| old == &normalized),
                "episode already has a Notion destination; resume without --parent to update its page"
            );
        }
        save(&dest, &normalized)?;
        parent = Some(normalized);
    }
    Ok(parent)
}
fn process_stages(
    root: &Path,
    id: &str,
    r: &Run,
    cfg: &Config,
    stages: &mut Stages<'_>,
) -> Result<String> {
    let edition = r.edition.with_casting_preference(cfg.casting)?;
    edition.validate_backend()?;
    if let Some(authorization) = &r.speaker_reference_authorization_ref {
        dubbing::validate_authorization_ref(authorization)?;
    }
    let ep = episode(root, id)?;
    let _lock = lock(&ep)?;
    eprintln!("Episode {id}");
    let mut meta: media::Metadata = read(&ep.join("metadata.json"))?;
    if let Some(url) = &r.download_url {
        meta.webpage_url = url.clone();
    }
    let defer_publication = stages.0.is_some();
    let parent = if r.no_notion || defer_publication || r.asr_preview {
        None
    } else {
        destination(&ep, r, cfg)?
    };
    let current = ep.join("revision.json");
    let old = if current.exists() { revision(&ep)? } else { 0 };
    let number = if old == 0 || r.retranscribe {
        old + 1
    } else {
        old
    };
    let rev_name = format!("r{number}");
    // Bind even cache hits before download or a recast can skip normal cost preflight.
    if !r.asr_preview
        && let Some(events) = &mut stages.0
    {
        events.pin_revision(id, &rev_name)?;
    }
    let dir = ep.join(&rev_name);
    let plan_path = dir.join("plan.json");
    let had_plan = plan_path.try_exists()?;
    ensure!(
        !r.cached_asr_only || had_plan,
        "cached replay requires a saved ASR plan"
    );
    ensure!(
        old != number || had_plan,
        "active revision has lost its ASR plan"
    );
    if !r.asr_preview {
        fs::create_dir_all(&dir)?;
    }
    let contextual = r.contextual_keyterms.or(&cfg.contextual_keyterms);
    let plan: Plan = if had_plan {
        let p: Plan = read(&plan_path)?;
        let same_context = if r.contextual_keyterms.explicit()
            && r.keyterms.is_empty()
            && cfg.keyterms.is_none()
        {
            keyterms::select(&meta, &contextual)? == p.settings.keyterm_origins
        } else {
            true
        };
        ensure!(
            r.model.as_ref().is_none_or(|s| s == &p.settings.model)
                && r.language
                    .as_ref()
                    .is_none_or(|s| Some(s) == p.settings.language.as_ref())
                && r.vad.is_none_or(|vad| vad == p.settings.vad)
                && (r.keyterms.is_empty() || r.keyterms == p.settings.keyterms)
                && r.native_asr.or(&p.settings.native) == p.settings.native
                && same_context,
            "cached request settings differ; --retranscribe starts a separate billable revision"
        );
        p
    } else {
        let model = r
            .model
            .clone()
            .or(cfg.model.clone())
            .unwrap_or_else(|| "scribe_v3".into());
        let manual = if r.keyterms.is_empty() {
            cfg.keyterms.as_deref().map(|terms| (terms, "config"))
        } else {
            Some((r.keyterms.as_slice(), "cli"))
        };
        let origins = if let Some((terms, source)) = manual {
            terms
                .iter()
                .map(|term| keyterms::Origin {
                    term: term.clone(),
                    sources: vec![source.into()],
                })
                .collect()
        } else {
            if contextual.enabled {
                keyterms::validate_model(&model)?;
            }
            keyterms::select(&meta, &contextual)?
        };
        let settings = Settings {
            vad: r.vad.or(cfg.vad).unwrap_or(false),
            model,
            language: r.language.clone().or(cfg.language.clone()),
            keyterms: origins.iter().map(|origin| origin.term.clone()).collect(),
            keyterm_origins: origins,
            native: r.native_asr.or(&cfg.asr),
        };
        settings
            .native
            .validate(&settings.model, settings.language.as_deref())?;
        keyterms::validate(&settings.model, &settings.keyterms)?;
        if let Some(events) = &mut stages.0
            && r.recover_id.is_none()
            && !r.asr_preview
            && !settings.vad
            && let Some(duration) = meta.duration.filter(|d| d.is_finite() && *d > 0.)
        {
            events.preflight(id, &rev_name, duration, settings.billable_seconds(duration))?;
        }
        let audio = media::download(&ep, &meta, r.download_limit, r.downloader.as_deref())?;
        let source = ep.join(&audio.file);
        let channels = settings.native.multi_channel;
        media::verify_channels(&source, channels)?;
        let p = Plan {
            parts: media::parts(&audio, &source, settings.vad, channels)?,
            duration: audio.duration,
            audio_hash: audio.hash,
            settings,
        };
        if !r.asr_preview {
            save(&plan_path, &p)?;
        }
        p
    };
    if r.asr_preview {
        let estimate = asr::submissions(&dir, &plan, r)?;
        let seconds = estimate.seconds;
        #[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
        let rate = cfg.telegram.asr_usd_per_hour;
        #[cfg(not(any(feature = "telegram-bot", feature = "telegram-tdlib")))]
        let rate = 0.20;
        let original_seconds = plan
            .parts
            .iter()
            .find_map(|part| part.samples.as_ref())
            .map_or(plan.duration, |samples| {
                samples.source_frames as f64 / f64::from(samples.rate)
            });
        let planned_seconds = plan.parts.iter().map(media::Part::duration).sum::<f64>();
        let planned_billable = plan
            .parts
            .iter()
            .map(|part| plan.settings.billable_seconds(part.duration()))
            .sum::<f64>();
        let removed = (original_seconds - planned_seconds).max(0.);
        let savings = if removed > 0. {
            (plan.settings.billable_seconds(original_seconds) - planned_billable).max(0.) * rate
                / 3600.
        } else {
            0.
        };
        return Ok(serde_json::to_string_pretty(&json!({
            "episode": id, "revision": rev_name, "settings": plan.settings,
            "duration_seconds": plan.duration, "original_audio_seconds": original_seconds, "planned_audio_seconds": planned_seconds,
            "removed_audio_seconds": removed, "estimated_savings_usd": savings,
            "remaining_billable_seconds": seconds,
            "remaining_audio_seconds": estimate.audio_seconds,
            "estimated_usd": seconds / 3600. * rate, "base_usd_per_hour": rate,
        }))?);
    }
    let complete = asr::checkpoints(&dir, &plan)?.0 == plan.parts.len();
    ensure!(
        !r.cached_asr_only || (complete && !plan.parts.is_empty()),
        "cached ASR response is incomplete"
    );
    save(&current, &number)?;
    if !complete {
        ensure!(
            !dir.join("transcript.original.md").exists(),
            "rendered revision has lost raw ASR data; restore its backup"
        );
    }
    let cached_source_missing = if r.cached_recast {
        let receipt = ep.join("audio.json");
        !(receipt.try_exists()?
            && read::<media::Audio>(&receipt)?
                .path(&ep, true)?
                .try_exists()?)
    } else {
        false
    };
    if (stages.0.is_some() || !complete) && !cached_source_missing {
        let estimate = if complete {
            asr::Submissions::default()
        } else {
            asr::submissions(&dir, &plan, r)?
        };
        let seconds = estimate.seconds;
        if had_plan
            && seconds > 0.
            && let Some(events) = &mut stages.0
            && let Some(duration) = meta.duration.filter(|d| d.is_finite() && *d > 0.)
        {
            let receipt = ep.join("audio.json");
            if !receipt.try_exists()?
                || !read::<media::Audio>(&receipt)?
                    .path(&ep, true)?
                    .try_exists()?
            {
                events.preflight(id, &rev_name, duration, seconds)?;
            }
        }
        let audio = media::download(&ep, &meta, r.download_limit, r.downloader.as_deref())?;
        ensure!(
            audio.hash == plan.audio_hash,
            "audio differs from planned ASR input"
        );
        if seconds > 0. {
            ensure!(
                (plan.duration - audio.duration).abs() <= 0.05,
                "measured audio duration differs from the ASR plan; restore the verified plan before submitting"
            );
            if let Some(events) = &mut stages.0 {
                events.preflight(id, &rev_name, audio.duration, seconds)?;
            }
        }
        if let Some(events) = &mut stages.0 {
            events.measured(audio.duration, seconds)?;
        }
        stages.ready(
            id,
            &rev_name,
            Artifact::OriginalAudio,
            &ep.join(&audio.file),
            None,
        )?;
        if !complete {
            asr::transcribe(
                &dir,
                estimate,
                (&audio, &ep.join(&audio.file)),
                &plan,
                (id, &rev_name),
                r,
                stages,
            )?;
        }
    }
    if complete {
        ensure!(r.recover_id.is_none(), "no outstanding ASR request");
    }
    if let Some(authorization) = &r.speaker_reference_authorization_ref {
        let options = dubbing::Options::speaker_export(authorization.clone());
        let bundle = dubbing::run_locked(&ep, id, number, &options)?;
        eprintln!("Speaker references: {}", bundle.display());
    }
    let mut result;
    let document;
    let mut for_publication = None;
    if let Some(lang) = edition.translate
        && r.no_notion
        && !defer_publication
        && !r.export.granular
        && !r.export.timestamped
        && r.export.format.unwrap_or(Format::Md) == Format::Md
        && dir.join("transcript.original.md").is_file()
    {
        let asr_fp = asr::source_fingerprint(&dir, &plan)?;
        let seg_fp = render::fingerprint(&render::segments(asr::replay(&dir, &plan)?)?)?;
        let canonical = fs::read_to_string(dir.join("transcript.original.md"))?;
        if render::legacy_compact(&canonical, id, &rev_name, &seg_fp)?
            || !render::parse_canonical_markdown(&canonical, id, &rev_name, &asr_fp, &seg_fp)?
                .duration
                .is_empty()
        {
            export(&ep, &dir, id, &r.export)?;
        }
        let source = edition::SourceProvenance {
            filename: &meta.filename(),
            episode: id,
            revision: &rev_name,
            asr_fingerprint: &asr_fp,
            segments_fingerprint: &seg_fp,
        };
        let (local_output, translated_doc) =
            edition::generate(&source, &dir, &r.export.output_dir, lang, &edition, stages)?;
        let canonical_bytes = fs::read(dir.join("transcript.original.md"))?;
        atomic(
            &r.export.output_dir.join(format!("{}.md", meta.filename())),
            &canonical_bytes,
        )?;
        result = local_output.display().to_string();
        document = translated_doc;
    } else {
        let t = export(&ep, &dir, id, &r.export)?;
        let translated;
        let (local_output, doc_ref) = if let Some(lang) = edition.translate {
            let source = edition::SourceProvenance {
                filename: &meta.filename(),
                episode: id,
                revision: &rev_name,
                asr_fingerprint: &t.doc.asr_fingerprint,
                segments_fingerprint: &t.doc.segments_fingerprint,
            };
            translated =
                edition::generate(&source, &dir, &r.export.output_dir, lang, &edition, stages)?;
            (&translated.0, &translated.1)
        } else {
            (&t.path, &t.output)
        };
        result = local_output.display().to_string();
        document = doc_ref.clone();
        for_publication = Some(t);
    }
    if !r.no_notion {
        let parent = if defer_publication {
            destination(&ep, r, cfg)?
        } else {
            parent
        };
        let t = match for_publication {
            Some(t) => t,
            None => export(&ep, &dir, id, &r.export)?,
        };
        if let Some(url) = publish_transcript(&ep, &dir, id, &t, parent.as_deref(), r.republish)? {
            result = url;
        }
    }
    if !defer_publication && cfg.retain_audio == Some(false) {
        remove_source_audio(&ep, false)?;
    }
    Ok(if r.export.stdout { document } else { result })
}

fn publish_transcript(
    ep: &Path,
    dir: &Path,
    id: &str,
    transcript: &Transcript,
    parent: Option<&str>,
    republish: bool,
) -> Result<Option<String>> {
    match notion::Notion::connect() {
        Ok(n) => {
            let target = parent.unwrap_or("workspace");
            save(&ep.join("destination.json"), &target)?;
            Ok(Some(notion::publish(&n, dir, target, id, transcript)?))
        }
        Err(e) if e.is::<notion::Unavailable>() && parent.is_none() && !republish => {
            eprintln!("{e}; exported locally");
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Remove the downloaded file while holding the episode lock, retaining the receipt for replay.
pub(crate) fn remove_source_audio(ep: &Path, restricted: bool) -> Result<()> {
    let audio: media::Audio = read(&ep.join("audio.json"))?;
    let path = audio.path(ep, restricted)?;
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => Ok(result?),
    }
}
fn run() -> Result<()> {
    let mut args: Vec<_> = env::args_os().collect();
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::InvalidSubcommand | ErrorKind::UnknownArgument
            ) && args.iter().skip(1).any(|s| {
                let value = s.to_string_lossy();
                url_norm::looks_like_http_url(&value)
            }) =>
        {
            args.insert(1, "ingest".into());
            match Cli::try_parse_from(args) {
                Ok(cli) => cli,
                Err(implicit)
                    if err.kind() == ErrorKind::UnknownArgument
                        && implicit.kind() == ErrorKind::UnknownArgument =>
                {
                    err.exit()
                }
                Err(implicit) => implicit.exit(),
            }
        }
        Err(err) => err.exit(),
    };
    let explicit_config = cli.config.is_some();
    let file = cli
        .config
        .unwrap_or(xdg("XDG_CONFIG_HOME", ".config")?.join("config.toml"));
    let cfg: Config = match fs::read_to_string(&file) {
        Ok(s) => toml::from_str(&s).map_err(|e: toml::de::Error| {
            anyhow::anyhow!(
                "invalid configuration in {} at byte {:?}",
                file.display(),
                e.span().map(|r| r.start)
            )
        })?,
        Err(e) if e.kind() == io::ErrorKind::NotFound && !explicit_config => Config::default(),
        Err(e) => return Err(e.into()),
    };
    let root = cli
        .data_dir
        .or(cfg.data_dir.clone())
        .unwrap_or(xdg("XDG_DATA_HOME", ".local/share")?);
    match cli.command {
        Action::Doc {
            file,
            output_dir,
            options,
        } => doc::run(
            &root,
            &file,
            &output_dir,
            &options,
            None,
            |_| {},
            |_, path, _| {
                writeln!(io::stdout().lock(), "{}", path.display())?;
                Ok(())
            },
        ),
        Action::Ingest {
            url,
            batch,
            audio_file,
            run,
        } => {
            if let Some(input) = audio_file {
                let id = media::import(&root, &input)?;
                process(&root, &id, &run, &cfg)
            } else if let Some(url) = url {
                process_url(&root, &url, &run, &cfg)
            } else {
                let text = fs::read_to_string(batch.context("expected --batch or URL")?)?;
                for url in text
                    .lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.starts_with('#'))
                {
                    process_url(&root, url, &run, &cfg)?;
                }
                Ok(())
            }
        }
        Action::Resume {
            episode: id,
            run,
            recover_only,
        } => {
            ensure!(
                !run.edition.verify_edge(),
                "use resume-edge-verification with the saved request.json"
            );
            if recover_only {
                let ep = episode(&root, &id)?;
                let _lock = lock(&ep)?;
                let dir = ep.join(format!("r{}", revision(&ep)?));
                return asr::recover_only(
                    &dir,
                    &read(&dir.join("plan.json"))?,
                    run.recover_id
                        .as_deref()
                        .context("--recover-only requires --recover-id")?,
                );
            }
            process(&root, &id, &run, &cfg)
        }
        Action::ResumeEdgeVerification {
            request,
            output_dir,
            verify_offline,
        } => {
            let request = edition::verification::Request::load(&root, &request)?;
            let _lock = lock(&request.episode_dir)?;
            fs::create_dir_all(&output_dir)?;
            let verified = request.run(&output_dir, verify_offline, &mut Stages::default())?;
            println!("{}", verified.path.display());
            Ok(())
        }
        Action::Render {
            episode: id,
            export: opts,
            revision: version,
        } => {
            let ep = episode(&root, &id)?;
            let _lock = lock(&ep)?;
            let num = match version {
                Some(n) => n,
                None => revision(&ep)?,
            };
            let rev_dir = ep.join(format!("r{num}"));
            let t = export(&ep, &rev_dir, &id, &opts)?;
            if opts.stdout {
                write_stdout(t.output.as_bytes())
            } else {
                println!("{}", t.path.display());
                Ok(())
            }
        }
        Action::Quality {
            episode: id,
            revision: version,
            options,
        } => {
            let ep = episode(&root, &id)?;
            let _lock = lock(&ep)?;
            let num = match version {
                Some(n) => n,
                None => revision(&ep)?,
            };
            quality::run(
                &ep.join(format!("r{num}")),
                &id,
                num,
                options,
                &mut io::stdout().lock(),
            )
        }
        Action::SecondPass {
            episode: id,
            revision: version,
            options,
        } => {
            let ep = episode(&root, &id)?;
            let _lock = lock(&ep)?;
            let num = match version {
                Some(n) => n,
                None => revision(&ep)?,
            };
            #[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
            let rate = cfg.telegram.asr_usd_per_hour;
            #[cfg(not(any(feature = "telegram-bot", feature = "telegram-tdlib")))]
            let rate = 0.20;
            second_pass::run(&ep, &id, num, options, rate)
        }
        Action::Dub {
            episode,
            revision,
            options,
        } => {
            let path = dubbing::run(&root, &episode, revision, &options)?;
            println!("{}", path.display());
            Ok(())
        }
        Action::SpeakerReferences {
            episode,
            revision,
            authorization_ref,
            prune,
        } => {
            if prune {
                let days = cfg
                    .speaker_reference_retention_days
                    .context("set speaker_reference_retention_days before pruning")?;
                let removed = dubbing::prune_speaker_references(&root, &episode, revision, days)?;
                println!("Removed {removed} expired speaker reference bundles.");
                return Ok(());
            }
            let options = dubbing::Options::speaker_export(
                authorization_ref.context("speaker reference authorization is required")?,
            );
            let path = dubbing::run(&root, &episode, revision, &options)?;
            println!("{}", path.display());
            Ok(())
        }
        Action::Status { episode: id } => {
            let ep = episode(&root, &id)?;
            let num = if ep.join("revision.json").exists() {
                revision(&ep)?
            } else {
                0
            };
            let dir = ep.join(format!("r{num}"));
            let mut state = json!({"episode":id,"dir":ep,"revision":num,"downloaded":ep.join("audio.json").is_file()});
            if dir.join("plan.json").exists() {
                let plan: Plan = read(&dir.join("plan.json"))?;
                state["parts"] = json!(plan.parts.len());
                let (saved, pending) = asr::checkpoints(&dir, &plan)?;
                state["saved_parts"] = json!(saved);
                state["model"] = json!(plan.settings.model);
                state["rendered"] = json!(dir.join("transcript.original.md").is_file());
                state["pending_parts"] = json!(pending);
                let receipt = ep.join("notion/verified.json");
                if receipt.exists() {
                    state["verified_publication"] = read(&receipt)?;
                }
            }
            println!("{}", serde_json::to_string_pretty(&state)?);
            Ok(())
        }
        #[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
        Action::Telegram { action } => telegram::run(action, &cfg, &root, &file),
        Action::Doctor => {
            let mut ok = true;
            for (name, flag) in [
                ("yt-dlp", "--version"),
                ("ffmpeg", "-version"),
                ("ffprobe", "-version"),
                ("elevenlabs", "--version"),
            ] {
                let good = checked(Command::new(name).arg(flag)).is_ok();
                println!("{name} {}", if good { "available" } else { "missing" });
                ok &= good;
            }
            let auth = env::var_os("ELEVENLABS_API_KEY").is_some()
                || checked(Command::new("elevenlabs").args(["auth", "status", "--format", "json"]))
                    .ok()
                    .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
                    .is_some_and(|v| {
                        v["schemes"]
                            .as_array()
                            .is_some_and(|a| a.iter().any(|s| s["logged_in"] == true))
                    });
            println!(
                "ElevenLabs credentials {}",
                if auth { "present" } else { "missing" }
            );
            ok &= auth;
            let schema =
                checked(Command::new("elevenlabs").args(["speech-to-text", "convert", "--help"]))
                    .ok()
                    .is_some_and(|v| String::from_utf8_lossy(&v.stdout).contains("--diarize"));
            println!("batch diarization CLI {schema}");
            ok &= schema;
            let parent = env::var("POD2NOTION_PARENT").ok().or(cfg.parent);
            match notion::Notion::connect() {
                Ok(n) => {
                    n.destination(parent.as_deref().unwrap_or("workspace"))?;
                    println!(
                        "Notion authenticated, destination {}",
                        parent.as_deref().unwrap_or("private workspace root")
                    );
                }
                Err(e) => {
                    println!("Notion unavailable ({e})");
                    ok &= e.is::<notion::Unavailable>() && parent.is_none();
                }
            }
            if !ok {
                bail!("required checks failed");
            }
            Ok(())
        }
    }
}
fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("pod2notion: {e:#}");
            e.downcast_ref::<edition::verification::Failure>()
                .map_or(std::process::ExitCode::FAILURE, |failure| {
                    failure.code.into()
                })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_metadata(
        root: &Path,
        extractor_key: &str,
        id: &str,
        webpage_url: &str,
    ) -> Result<String> {
        let meta = media::Metadata {
            output_stem: None,
            extractor_key: extractor_key.into(),
            id: id.into(),
            title: "Sample".into(),
            webpage_url: webpage_url.into(),
            uploader: Some("Host".into()),
            upload_date: Some("20261201".into()),
            description: None,
            tags: None,
            chapters: None,
            duration: None,
        };
        let key = meta.key();
        save(
            &root.join("episodes").join(&key).join("metadata.json"),
            &meta,
        )?;
        Ok(key)
    }

    #[test]
    fn locate_reuses_canonical_alias_legacy_raw_alias_and_known_episode_keys() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();

        // 1. Pre-existing YouTube episode dir with empty urls/ resolves offline via known_episode_key
        //    and backfills the canonical alias for every other variant.
        let yt_key = write_metadata(
            root,
            "Youtube",
            "5iSl7R6DtaE",
            "https://www.youtube.com/watch?v=5iSl7R6DtaE",
        )?;
        assert_eq!(yt_key, "Youtube-5iSl7R6DtaE-be30ee9e0051");
        assert_eq!(
            locate(root, "https://youtu.be/5iSl7R6DtaE?si=abc&t=42")?,
            yt_key
        );
        let yt_canonical_alias = root
            .join("urls")
            .join(hash(b"https://www.youtube.com/watch?v=5iSl7R6DtaE"));
        assert!(yt_canonical_alias.exists());
        assert_eq!(
            locate(
                root,
                "https://m.youtube.com/shorts/5iSl7R6DtaE?feature=share"
            )?,
            yt_key
        );

        // 2. Pre-existing Twitter episode dir resolves offline across x.com/twitter.com variants.
        let tw_key = write_metadata(
            root,
            "Twitter",
            "2122788000832585728",
            "https://x.com/miriberkeley/status/2122788000832585728",
        )?;
        assert_eq!(tw_key, "Twitter-2122788000832585728-5078b92febdb");
        assert_eq!(
            locate(
                root,
                "https://mobile.twitter.com/miriberkeley/status/2122788000832585728/video/1?s=20&t=xyz"
            )?,
            tw_key
        );
        assert!(
            root.join("urls")
                .join(hash(b"https://x.com/i/status/2122788000832585728"))
                .exists()
        );

        // 3. Legacy raw URL alias resolves offline and backfills the canonical alias so reordered
        //    or tracker-bearing variants resolve offline afterwards too.
        let gen_key = write_metadata(
            root,
            "Generic",
            "ep42",
            "https://example.org/ep?episode=7&id=42",
        )?;
        let legacy_raw = "https://example.org/ep?id=42&utm_source=legacy&episode=7";
        save(
            &root.join("urls").join(hash(legacy_raw.as_bytes())),
            &gen_key,
        )?;
        assert_eq!(locate(root, legacy_raw)?, gen_key);
        let gen_canonical_alias = root
            .join("urls")
            .join(hash(b"https://example.org/ep?episode=7&id=42"));
        assert!(gen_canonical_alias.exists());
        assert_eq!(
            locate(
                root,
                "https://example.org/ep?episode=7&fbclid=xyz&id=42#t=10"
            )?,
            gen_key
        );
        Ok(())
    }
}
