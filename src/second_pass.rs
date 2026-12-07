use crate::{Run, Stages, asr, media, quality, render, store};
use anyhow::{Context, Result, ensure};
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const SCHEMA: &str = "second-pass-v1";
const WINDOW_MS: u64 = 30_000;
const MAX_WORDS: usize = 1024;

#[derive(Args)]
pub(crate) struct Options {
    /// Repeat to prioritize these canonical IDs over automatic candidates
    #[arg(long = "segment", value_parser = render::parse_segment_id)]
    segments: Vec<usize>,
    /// Limit selection to the supplied segment IDs
    #[arg(long, requires = "segments")]
    only_segments: bool,
    /// Audio to include on each side of a candidate, in seconds
    #[arg(long, default_value_t = 1.5)]
    context_seconds: f64,
    #[arg(long, default_value_t = 60)]
    max_seconds: u32,
    #[arg(long, default_value_t = 6, value_parser = clap::value_parser!(u32).range(1..=100))]
    max_requests: u32,
    #[arg(long, default_value_t = -0.4, allow_negative_numbers = true)]
    logprob_cutoff: f64,
    #[arg(long, default_value_t = 5.)]
    gap_seconds: f64,
    /// Adapter executable called with one local FLAC path. Write ASR JSON to stdout
    #[arg(
        long,
        conflicts_with = "cloud_model",
        required_unless_present = "cloud_model",
        requires = "local_model"
    )]
    local_cli: Option<PathBuf>,
    /// Adapter model name and immutable version or checksum
    #[arg(long, requires = "local_cli")]
    local_model: Option<String>,
    /// Explicit ElevenLabs model. Inherit the revision's language and other native settings
    #[arg(long)]
    cloud_model: Option<String>,
    #[command(flatten)]
    native: asr::Native,
    /// Run the exact preview with this ID
    #[arg(long)]
    apply: Option<String>,
    /// Upper limit for the complete cloud preview, including already submitted windows
    #[arg(long, requires_all = ["apply", "cloud_model"])]
    max_usd: Option<f64>,
    /// Retrieve a previously submitted window using REQUEST_KEY=PROVIDER_ID
    #[arg(long, requires_all = ["apply", "cloud_model"])]
    recover_id: Option<String>,
    /// Write a compact JSON disagreement report to stdout
    #[arg(long, requires = "apply")]
    stdout: bool,
}

#[derive(Clone, Debug, Serialize)]
struct Window {
    start_ms: u64,
    end_ms: u64,
    segment_ids: BTreeSet<usize>,
    reasons: BTreeSet<&'static str>,
}

impl Window {
    fn new(a: f64, b: f64, duration: u64, pad: u64, segment: usize, reason: &'static str) -> Self {
        let a = (a * 1000.).floor() as u64;
        let b = (b * 1000.).ceil() as u64;
        let start_ms = a.saturating_sub(pad).min(duration.saturating_sub(1));
        // Center oversized candidates within the hard per-request limit.
        let start_ms = start_ms.saturating_add(
            b.saturating_add(pad)
                .min(duration)
                .saturating_sub(start_ms)
                .saturating_sub(WINDOW_MS)
                / 2,
        );
        let end_ms = b
            .saturating_add(pad)
            .max(start_ms + 1)
            .min(duration)
            .min(start_ms + WINDOW_MS);
        Self {
            start_ms,
            end_ms,
            segment_ids: BTreeSet::from([segment]),
            reasons: BTreeSet::from([reason]),
        }
    }

    fn millis(&self) -> u64 {
        self.end_ms - self.start_ms
    }

    fn part(&self) -> media::Part {
        media::Part {
            start: self.start_ms as f64 / 1000.,
            end: self.end_ms as f64 / 1000.,
            kept: Vec::new(),
            samples: None,
        }
    }
}

fn select(mut candidates: Vec<(u8, Window)>, seconds: u32, requests: u32) -> Vec<Window> {
    candidates.sort_by_key(|(priority, w)| (*priority, w.start_ms, w.end_ms));
    let mut selected: Vec<Window> = Vec::new();
    let mut used = 0;
    let limit = u64::from(seconds) * 1000;
    for (_, mut w) in candidates {
        let first = selected.partition_point(|old| old.end_ms < w.start_ms);
        let last = selected.partition_point(|old| old.start_ms <= w.end_ms);
        let overlaps = &selected[first..last];
        if let Some(old) = overlaps.first() {
            w.start_ms = w.start_ms.min(old.start_ms);
        }
        if let Some(old) = overlaps.last() {
            w.end_ms = w.end_ms.max(old.end_ms);
        }
        let total = used - overlaps.iter().map(Window::millis).sum::<u64>() + w.millis();
        if w.millis() > WINDOW_MS
            || total > limit
            || selected.len() - overlaps.len() + 1 > requests as usize
        {
            continue;
        }
        for old in overlaps {
            w.segment_ids.extend(&old.segment_ids);
            w.reasons.extend(&old.reasons);
        }
        selected.splice(first..last, [w]);
        used = total;
    }
    selected
}

#[derive(Serialize)]
#[serde(tag = "provider", rename_all = "snake_case")]
enum Engine {
    Local {
        executable: PathBuf,
        executable_hash: String,
        model: String,
    },
    Elevenlabs {
        settings: asr::Settings,
    },
}

#[derive(Clone, Copy, Serialize)]
struct Origin {
    segment_id: usize,
    part: usize,
    word_index: usize,
}

#[derive(Serialize)]
struct Token {
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    start: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    logprob: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
}

fn normalized(text: &str) -> String {
    text.trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase()
}

#[derive(Serialize, PartialEq, Debug)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Edit {
    Replace { source: usize, alternate: usize },
    Omission { source: usize },
    Insertion { alternate: usize },
}

fn align(source: &[Token], alternate: &[Token]) -> Result<Vec<Edit>> {
    ensure!(
        source.len() <= MAX_WORDS && alternate.len() <= MAX_WORDS,
        "too many words to align in one second-pass window"
    );
    let norm = |tokens: &[Token]| {
        tokens
            .iter()
            .map(|w| normalized(&w.text))
            .collect::<Vec<_>>()
    };
    let a = norm(source);
    let b = norm(alternate);
    let width = b.len() + 1;
    // Primary score is word edit distance. Time distance breaks ties between possible matches.
    let mut matrix = vec![(0_u32, 0_u64, 0_u8); (a.len() + 1) * width];
    for i in 1..=a.len() {
        matrix[i * width] = (i as u32, 0, 1);
    }
    for (j, cell) in matrix[1..width].iter_mut().enumerate() {
        *cell = (j as u32 + 1, 0, 2);
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let k = i * width + j;
            let diag = matrix[k - width - 1];
            let delta = source[i - 1]
                .start
                .zip(alternate[j - 1].start)
                .map_or(0, |(x, y)| ((x - y).abs() * 1000.).round() as u64);
            let up = matrix[k - width];
            let left = matrix[k - 1];
            matrix[k] = (diag.0 + u32::from(a[i - 1] != b[j - 1]), diag.1 + delta, 0)
                .min((up.0 + 1, up.1, 1))
                .min((left.0 + 1, left.1, 2));
        }
    }
    let (mut i, mut j) = (a.len(), b.len());
    let mut edits = Vec::new();
    while i + j > 0 {
        match matrix[i * width + j].2 {
            1 => {
                i -= 1;
                edits.push(Edit::Omission { source: i });
            }
            2 => {
                j -= 1;
                edits.push(Edit::Insertion { alternate: j });
            }
            _ => {
                i -= 1;
                j -= 1;
                if a[i] != b[j] {
                    edits.push(Edit::Replace {
                        source: i,
                        alternate: j,
                    });
                }
            }
        }
    }
    edits.reverse();
    Ok(edits)
}

#[derive(Deserialize)]
struct Alternate {
    text: String,
    #[serde(default)]
    words: Vec<AlternateWord>,
}

#[derive(Deserialize)]
struct AlternateWord {
    text: String,
    start: Option<f64>,
    end: Option<f64>,
    #[serde(rename = "type")]
    kind: Option<Value>,
    logprob: Option<Value>,
}

fn alternate_words(raw: &[u8], part: &media::Part) -> Result<(String, Vec<Token>)> {
    let result: Alternate = serde_json::from_slice(raw)?;
    let mut tokens = Vec::new();
    if result.words.is_empty() {
        for word in result
            .text
            .split_whitespace()
            .filter(|w| w.chars().any(char::is_alphanumeric))
        {
            tokens.push(Token {
                text: word.into(),
                start: None,
                end: None,
                logprob: None,
                origin: None,
            });
        }
    } else {
        for word in result.words {
            if matches!(
                word.kind.as_ref().and_then(Value::as_str),
                Some("spacing" | "audio_event")
            ) || !word.text.chars().any(char::is_alphanumeric)
            {
                continue;
            }
            let (start, end) = match (word.start, word.end) {
                (Some(a), Some(b)) if a >= 0. && b >= a && b <= part.end - part.start + 0.1 => (
                    Some((part.start + a).min(part.end)),
                    Some((part.start + b).min(part.end)),
                ),
                (None, None) => (None, None),
                _ => anyhow::bail!("invalid alternate word timestamps"),
            };
            tokens.push(Token {
                text: word.text,
                start,
                end,
                origin: None,
                logprob: word
                    .logprob
                    .as_ref()
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v <= 0.),
            });
        }
    }
    Ok((result.text, tokens))
}

fn run_local(
    path: &Path,
    binary_hash: &str,
    cache: &Path,
    source: &Path,
    part: &media::Part,
) -> Result<Vec<u8>> {
    let raw = cache.join("local.raw.json");
    if raw.try_exists()? {
        let bytes = fs::read(&raw)?;
        ensure!(
            store::hash(&bytes) == store::read::<String>(&cache.join("local.blake3.json"))?,
            "local ASR response checksum mismatch"
        );
        return Ok(bytes);
    }
    ensure!(
        store::digest(path)? == binary_hash,
        "local adapter changed after preview"
    );
    let tmp = tempfile::tempdir_in(cache)?;
    let input = tmp.path().join("window.flac");
    media::chunk(source, &input, part)?;
    let bytes = store::checked(Command::new(path).arg(input))?.stdout;
    alternate_words(&bytes, part).context("local adapter did not return supported ASR JSON")?;
    store::save(&cache.join("local.blake3.json"), &store::hash(&bytes))?;
    store::atomic(&raw, &bytes)?;
    Ok(bytes)
}

pub(crate) fn run(ep: &Path, episode: &str, revision: u32, opts: Options, rate: f64) -> Result<()> {
    ensure!(
        (0.0..=10.0).contains(&opts.context_seconds),
        "context must be between 0 and 10 seconds"
    );
    ensure!(
        (1..=1800).contains(&opts.max_seconds),
        "maximum duration must be between 1 and 1800 seconds"
    );
    let options = quality::Options {
        logprob_cutoff: opts.logprob_cutoff,
        gap_seconds: opts.gap_seconds,
        index: None,
    };
    options.validate()?;
    let dir = ep.join(format!("r{revision}"));
    let plan: asr::Plan = store::read(&dir.join("plan.json"))?;
    let audio: media::Audio =
        store::read(&ep.join("audio.json")).context("cached original audio is required")?;
    let source = audio.path(ep, true)?;
    ensure!(source.is_file(), "cached original audio is missing");
    ensure!(
        audio.hash == plan.audio_hash && store::digest(&source)? == plan.audio_hash,
        "cached original audio differs from the ASR revision"
    );
    ensure!(
        audio.duration.is_finite()
            && audio.duration >= 0.001
            && audio.duration * 1000. < (u64::MAX / 2) as f64
            && (media::probe(&source)? - audio.duration).abs() < 0.05
            && (audio.duration - plan.duration).abs() < 0.05,
        "invalid cached original duration"
    );
    let engine = if let Some(executable) = opts.local_cli {
        ensure!(
            opts.native == asr::Native::default(),
            "native Scribe flags require --cloud-model"
        );
        let executable = executable.canonicalize()?;
        ensure!(executable.is_file(), "adapter must be a regular executable");
        let model = opts.local_model.context("missing local model label")?;
        ensure!(!model.trim().is_empty(), "model label must be nonempty");
        let executable_hash = store::digest(&executable)?;
        Engine::Local {
            executable,
            executable_hash,
            model,
        }
    } else {
        let mut settings = plan.settings.clone();
        settings.model = opts.cloud_model.context("missing cloud model")?;
        ensure!(!settings.model.trim().is_empty(), "model must be nonempty");
        settings.vad = false;
        settings.native = opts.native.or(&settings.native);
        settings
            .native
            .validate(&settings.model, settings.language.as_deref())?;
        crate::keyterms::validate(&settings.model, &settings.keyterms)?;
        media::verify_channels(&source, settings.native.multi_channel)?;
        ensure!(rate.is_finite() && rate > 0., "invalid cloud ASR rate");
        Engine::Elevenlabs { settings }
    };

    let parts = asr::replay(&dir, &plan)?;
    let asr_fingerprint = asr::source_fingerprint(&dir, &plan)?;
    let mut analysis = quality::Analysis::default();
    let mut original = Vec::new();
    let segments = render::segments_with_words(&parts, |p, i, word, pos| {
        analysis.visit(p, i, word, pos, &plan.parts[p].kept, options);
        if let Some(pos) = pos
            && !matches!(
                word.kind.as_ref().and_then(Value::as_str),
                Some("audio_event" | "spacing")
            )
            && word.text.chars().any(char::is_alphanumeric)
        {
            original.push(Token {
                text: word.text.clone(),
                start: Some(pos.start),
                end: Some(pos.end),
                origin: Some(Origin {
                    segment_id: pos.id,
                    part: p,
                    word_index: i,
                }),
                logprob: word
                    .logprob
                    .as_ref()
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v <= 0.),
            });
        }
    })?;
    let duration = (audio.duration * 1000.).floor() as u64;
    let pad = (opts.context_seconds * 1000.).round() as u64;
    let window = |a, b, id, reason| Window::new(a, b, duration, pad, id, reason);
    let mut candidates = Vec::new();
    for id in opts.segments.iter().copied().collect::<BTreeSet<_>>() {
        let s = segments
            .get(id - 1)
            .context("explicit segment does not belong to this revision")?;
        candidates.push((0, window(s.start, s.end, id, "explicit_segment")));
    }
    let explicit: Vec<_> = candidates
        .iter()
        .map(|(_, w)| (w.start_ms, w.end_ms))
        .collect();
    if !opts.only_segments {
        for g in analysis.gaps {
            candidates.push((
                1,
                window(g.source_start, g.source_end, g.before_segment_id, g.reason),
            ));
        }
        for f in analysis.findings {
            use quality::Reason::*;
            let priority = if f.reasons.contains(&LowNativeLogprob) {
                2
            } else if f.reasons.iter().any(|r| {
                matches!(
                    r,
                    NumericToken | NegationToken | TechnicalTermShape | ConditionalToken
                )
            }) {
                3
            } else {
                4
            };
            let mut w = window(
                f.source_start,
                f.source_end,
                f.segment_id,
                f.reasons[0].code(),
            );
            w.reasons
                .extend(f.reasons.into_iter().map(quality::Reason::code));
            candidates.push((priority, w));
        }
    }
    let windows = select(candidates, opts.max_seconds, opts.max_requests);
    ensure!(
        explicit.iter().all(|&(start, end)| windows
            .iter()
            .any(|w| w.start_ms <= start && w.end_ms >= end)),
        "explicit segments exceed the request or duration limits"
    );
    original.sort_by(|a, b| {
        a.start
            .unwrap_or_default()
            .total_cmp(&b.start.unwrap_or_default())
    });
    let cloud = match &engine {
        Engine::Elevenlabs { settings } => Some(settings),
        _ => None,
    };
    let billed_seconds: f64 = cloud.map_or(0., |s| {
        windows
            .iter()
            .map(|w| s.billable_seconds(w.millis() as f64 / 1000.))
            .sum()
    });
    let usd = cloud.map_or(0., |_| billed_seconds * rate / 3600.);
    let keys: Vec<_> = windows
        .iter()
        .map(|w| {
            let identity = (SCHEMA, &plan.audio_hash, w.start_ms, w.end_ms, &engine);
            Ok(store::hash(&serde_json::to_vec(&identity)?))
        })
        .collect::<Result<_>>()?;
    let preview = json!({
        "schema": SCHEMA, "episode": episode, "revision": revision, "asr_fingerprint": asr_fingerprint,
        "source_audio_blake3": plan.audio_hash, "segments_fingerprint": render::fingerprint(&segments)?,
        "engine": engine, "windows": windows, "request_keys": keys,
        "audio_seconds": windows.iter().map(Window::millis).sum::<u64>() as f64 / 1000.,
        "estimated_billable_seconds": billed_seconds, "estimated_usd_upper_bound": usd,
        "base_usd_per_hour": cloud.map(|_| rate),
        "selection": {"max_seconds": opts.max_seconds, "max_requests": opts.max_requests,
            "context_seconds": opts.context_seconds, "logprob_cutoff": opts.logprob_cutoff,
            "gap_seconds": opts.gap_seconds, "only_segments": opts.only_segments},
    });
    let preview_id = store::hash(&serde_json::to_vec(&preview)?);
    let Some(approval) = opts.apply else {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"preview_id": preview_id, "preview": preview}))?
        );
        return Ok(());
    };
    ensure!(
        approval == preview_id,
        "second-pass preview changed; preview again before applying"
    );
    if cloud.is_some() && opts.recover_id.is_none() {
        let limit = opts.max_usd.context("cloud apply requires --max-usd")?;
        ensure!(
            limit.is_finite() && limit >= 0. && usd <= limit,
            "second-pass estimated cost exceeds --max-usd"
        );
    }

    let cache = ep.join("second-pass-cache");
    let run = Run::default();
    let mut compact = Vec::new();
    let mut evidence = Vec::new();
    for (window, key) in windows.iter().zip(&keys) {
        let request = cache.join(key);
        let part = window.part();
        let raw = match &engine {
            Engine::Local {
                executable,
                executable_hash,
                ..
            } => {
                fs::create_dir_all(&request)?;
                run_local(executable, executable_hash, &request, &source, &part)?
            }
            Engine::Elevenlabs { settings } => {
                let plan = asr::Plan {
                    settings: settings.clone(),
                    audio_hash: audio.hash.clone(),
                    duration: audio.duration,
                    parts: vec![part.clone()],
                };
                if let Some(recover) = &opts.recover_id {
                    let (target, id) = recover
                        .split_once('=')
                        .context("recovery requires REQUEST_KEY=PROVIDER_ID")?;
                    ensure!(!id.is_empty(), "provider ID must be nonempty");
                    if target == key {
                        asr::recover_only(&request, &plan, id)?;
                        println!("Recovered {key}. Apply the same preview to build the report.");
                        return Ok(());
                    }
                    continue;
                }
                let estimate = asr::submissions(&request, &plan, &run)?;
                asr::transcribe(
                    &request,
                    estimate,
                    (&audio, &source),
                    &plan,
                    (episode, &preview_id),
                    &run,
                    &mut Stages(None),
                )
                .with_context(|| format!("second-pass window {key}"))?;
                fs::read(request.join("part-0000/asr.raw.json"))?
            }
        };
        let (alternate_text, alternate) = alternate_words(&raw, &part)?;
        let start = original.partition_point(|t| t.start.is_some_and(|start| start < part.end));
        let source_words: Vec<_> = original[..start]
            .iter()
            .filter(|t| {
                t.end
                    .is_some_and(|end| end > part.start || t.start == Some(part.start))
            })
            .map(|t| Token {
                text: t.text.clone(),
                ..*t
            })
            .collect();
        let edits = align(&source_words, &alternate)?;
        let differences: Vec<_> = edits
            .iter()
            .map(|op| match *op {
                Edit::Replace {
                    source,
                    alternate: a,
                } => json!({"op":"replace","source":source_words[source],"alternate":alternate[a]}),
                Edit::Omission { source } => json!({"op":"omission","source":source_words[source]}),
                Edit::Insertion { alternate: a } => {
                    json!({"op":"insertion","alternate":alternate[a]})
                }
            })
            .collect();
        if !differences.is_empty() {
            compact.push(json!({"request_key":key,"window":window,"differences":differences}));
        }
        evidence.push(json!({"request_key":key,"window":window,"raw_blake3":store::hash(&raw),
            "alternate_text":alternate_text,"source_words":source_words,"alternate_words":alternate,"edits":edits}));
    }
    ensure!(
        opts.recover_id.is_none(),
        "recovery key does not belong to this preview"
    );
    let report = dir.join("second-pass").join(format!("{preview_id}.json"));
    store::save(
        &report,
        &json!({"preview_id":preview_id,"preview":preview,"evidence":evidence}),
    )?;
    if opts.stdout {
        println!(
            "{}",
            serde_json::to_string(
                &json!({"schema":SCHEMA,"asr_fingerprint":asr_fingerprint,"preview_id":preview_id,"windows":compact})
            )?
        );
    } else {
        println!("{}", report.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timed_edit_distance_prefers_the_matching_occurrence() -> Result<()> {
        let word = |start| Token {
            text: "repeat".into(),
            start: Some(start),
            end: Some(start + 0.1),
            logprob: None,
            origin: None,
        };
        assert_eq!(
            align(&[word(1.), word(4.)], &[word(4.01)])?,
            vec![Edit::Omission { source: 0 }],
        );
        Ok(())
    }
}
