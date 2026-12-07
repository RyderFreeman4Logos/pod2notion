use crate::{asr, edition, media, render, store};
use anyhow::{Context, Result, ensure};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Copy, Default, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    Xvector,
    Icl,
}

#[derive(Args)]
pub(crate) struct Options {
    /// Target language supported by the reference-conditioned plan.
    #[arg(long, value_enum)]
    target: edition::Language,
    /// A non-secret record of authorization to use these voice references.
    #[arg(long)]
    authorization_ref: String,
    #[arg(long, value_enum, default_value = "xvector")]
    mode: Mode,
    /// Use ICL with the exact original words for the named chunk (repeatable).
    #[arg(long, value_name = "CHUNK_ID")]
    icl_chunk: Vec<String>,
    /// Acknowledge review of the printed manifest SHA-256 and prepare the final plan.
    #[arg(long)]
    approve_review: Option<String>,
    /// Optionally run md2audio using an operator-managed provider configuration.
    #[arg(long, requires = "approve_review")]
    provider_config: Option<PathBuf>,
}

#[derive(Clone, Serialize)]
struct Word {
    part: usize,
    index: usize,
    segment: usize,
    start_sample: u64,
    end_sample: u64,
    text: String,
    #[serde(skip)]
    run: usize,
    #[serde(skip)]
    separator: String,
    #[serde(skip)]
    punctuation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    channel: Option<u64>,
}

#[derive(Serialize)]
struct Chunk {
    id: String,
    start_sample: u64,
    end_sample: u64,
    text: String,
    words: Vec<Word>,
    warnings: Vec<&'static str>,
    audio_path: String,
    sha256: String,
}

#[derive(Serialize)]
struct Evidence<'a> {
    schema: &'static str,
    episode: &'a str,
    revision: u32,
    audio_blake3: &'a str,
    asr_fingerprint: &'a str,
    segments_fingerprint: &'a str,
    authorization_ref: &'a str,
    target_language: &'a str,
    default_mode: Mode,
    icl_chunks: &'a BTreeSet<String>,
    sample_rate: u32,
    channels: u32,
    sample_format: &'a str,
    chunks: &'a [Chunk],
}

#[derive(Serialize)]
struct Interval {
    start_ms: u64,
    end_ms: u64,
    reference_start_ms: u64,
    reference_end_ms: u64,
}

#[derive(Serialize)]
struct Reference<'a> {
    audio_path: &'a str,
    sha256: &'a str,
    mode: Mode,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_language: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<&'a str>,
}

#[derive(Serialize)]
struct SynthesisSegment<'a> {
    id: &'a str,
    text: String,
    reference: Reference<'a>,
    source: Interval,
}

fn sha256(path: &Path) -> Result<String> {
    let mut sum = Sha256::new();
    io::copy(&mut fs::File::open(path)?, &mut sum)?;
    Ok(format!("{:x}", sum.finalize()))
}

fn source_ranges(
    part: &media::Part,
    samples: u64,
    rate: u32,
    full_input: bool,
) -> Result<media::PartSamples> {
    let ranges = if let Some(exact) = &part.samples {
        ensure!(
            exact.rate == rate && exact.source_frames == samples,
            "saved ASR source sample rate differs"
        );
        exact.clone()
    } else {
        ensure!(
            full_input && part.start == 0. && part.kept.is_empty(),
            "saved derivative predates sample-exact receipts; cannot verify its source mapping"
        );
        media::PartSamples {
            rate,
            source_frames: samples,
            ranges: vec![[0, samples]],
        }
    };
    ensure!(
        !ranges.ranges.is_empty()
            && ranges.ranges.iter().all(|[a, b]| a < b && *b <= samples)
            && ranges.ranges.windows(2).all(|w| w[0][1] <= w[1][0]),
        "invalid saved source sample ranges"
    );
    Ok(ranges)
}

// Starts round down, ends round up. Use the earlier run for a word ending exactly at a splice.
fn map_word(part: &media::PartSamples, start: f64, end: f64) -> Result<(usize, u64, u64)> {
    let rate = f64::from(part.rate);
    let sample = |t: f64, round: fn(f64) -> f64| {
        let scaled = t * rate;
        let nearest = scaled.round();
        if (nearest - scaled).abs() <= f64::EPSILON * scaled.abs().max(1.) * 4. {
            nearest as u64
        } else {
            round(scaled) as u64
        }
    };
    ensure!(
        start.is_finite() && end.is_finite() && start >= 0. && end > start,
        "invalid spoken word time"
    );
    let a = sample(start, f64::floor);
    let b = sample(end, f64::ceil);
    let mut offset = 0;
    for (run, &[start, end]) in part.ranges.iter().enumerate() {
        let next = offset + (end - start);
        if a < next && b <= next {
            return Ok((run, start + (a - offset), start + (b - offset)));
        }
        if a < next {
            break;
        }
        offset = next;
    }
    anyhow::bail!("word crosses a removed interval or extends past its ASR part")
}

fn boundary(
    words: &[Word],
    end: u64,
    next: &Word,
    rate: u64,
    had_event: bool,
    quiet: &[[u64; 2]],
) -> bool {
    let previous = words.last().unwrap();
    if had_event || next.part != previous.part || next.run != previous.run {
        return true;
    }
    let last_end = end;
    let gap = next.start_sample.saturating_sub(last_end);
    let after = quiet.partition_point(|range| range[1] <= last_end);
    if quiet.get(after).is_none_or(|&[a, b]| {
        b.min(next.start_sample).saturating_sub(a.max(last_end)) < rate * 3 / 25
    }) {
        return false;
    }
    let duration = last_end - words[0].start_sample;
    let sentence = ['.', '!', '?', '。', '！', '？'];
    let sentence = previous.text.ends_with(sentence) || previous.punctuation.ends_with(sentence);
    gap >= rate * 5 / 4
        || duration >= rate * 3 && (gap >= rate / 2 || sentence && gap >= rate / 4)
        || duration >= rate * 12 && gap >= rate / 5
}

fn chunk_words(
    parts: &[(render::Response, media::Part)],
    maps: &[media::PartSamples],
    rate: u32,
    quiet: &[[u64; 2]],
) -> Result<(Vec<Chunk>, Vec<render::Segment>)> {
    let mut groups: Vec<Vec<Word>> = Vec::new();
    let mut events = Vec::new();
    let mut had_event = false;
    let mut separators = String::new();
    let rate = u64::from(rate);
    let mut error = None;
    let mut prior_start = 0;
    let mut group_end = 0;
    let segments = render::segments_with_words(parts, |part, index, word, pos| {
        let Some(pos) = pos else {
            separators.push_str(&word.text);
            return;
        };
        let result = (|| -> Result<_> {
            let event =
                word.kind.as_ref().and_then(serde_json::Value::as_str) == Some("audio_event");
            let start = word.start.context("missing raw word start")?;
            let end = word.end.context("missing raw word end")?;
            if event {
                had_event = true;
                if end > start {
                    let (_, a, b) = map_word(&maps[part], start, end)?;
                    events.push([a, b]);
                }
                return Ok(());
            }
            // Scribe can tag standalone punctuation at a zero-duration word boundary.
            let punctuation = start == end && word.text.chars().all(|c| !c.is_alphanumeric());
            if punctuation {
                let last = groups
                    .last_mut()
                    .and_then(|g| g.last_mut())
                    .context("punctuation without a preceding word")?;
                ensure!(
                    last.part == part && !had_event,
                    "unplaced punctuation at an acoustic boundary"
                );
                last.punctuation.push_str(&std::mem::take(&mut separators));
                last.punctuation.push_str(&word.text);
                return Ok(());
            }
            let (run, start_sample, end_sample) = map_word(&maps[part], start, end)
                .with_context(|| format!("mapping part {} word {}", part + 1, index + 1))?;
            ensure!(
                start_sample >= prior_start,
                "ASR words are out of source order"
            );
            prior_start = start_sample;
            let next = Word {
                part,
                index,
                segment: pos.id,
                start_sample,
                end_sample,
                text: word.text.clone(),
                run,
                separator: std::mem::take(&mut separators),
                punctuation: String::new(),
                channel: word
                    .channel_index
                    .as_ref()
                    .and_then(serde_json::Value::as_u64),
            };
            if groups
                .last()
                .is_none_or(|group| boundary(group, group_end, &next, rate, had_event, quiet))
            {
                groups.push(Vec::new());
                group_end = 0;
            }
            group_end = group_end.max(next.end_sample);
            groups.last_mut().unwrap().push(next);
            had_event = false;
            Ok(())
        })();
        if let Err(err) = result
            && error.is_none()
        {
            error = Some(err);
        }
    })?;
    if let Some(error) = error {
        return Err(error);
    }
    let mut chunks = Vec::new();
    for (i, words) in groups.into_iter().enumerate() {
        let start_sample = words[0].start_sample;
        let end_sample = words.iter().map(|w| w.end_sample).max().unwrap();
        let mut text = String::new();
        let mut warnings = vec!["speaker purity requires listening review"];
        let mut high_water = start_sample;
        for (j, word) in words.iter().enumerate() {
            if j > 0 {
                text.push_str(&word.separator);
            }
            text.push_str(&word.text);
            text.push_str(&word.punctuation);
            if word.start_sample < high_water && !warnings.contains(&"overlapping ASR timing") {
                warnings.push("overlapping ASR timing");
            }
            high_water = high_water.max(word.end_sample);
        }
        if events
            .iter()
            .any(|&[a, b]| a < end_sample && b > start_sample)
        {
            warnings.push("overlapping non-speech event");
        }
        let duration = end_sample - start_sample;
        if duration < rate * 3 {
            warnings.push("reference shorter than 3 seconds");
        }
        if duration > rate * 15 {
            warnings.push("reference longer than 15 seconds");
        }
        let id = format!("c{:06}", i + 1);
        let audio_path = format!("references/{id}.wav");
        chunks.push(Chunk {
            id,
            start_sample,
            end_sample,
            text,
            words,
            warnings,
            audio_path,
            sha256: String::new(),
        });
    }
    for i in 1..chunks.len() {
        if chunks[i - 1].end_sample > chunks[i].start_sample {
            chunks[i - 1]
                .warnings
                .push("overlap with adjacent reference");
            chunks[i].warnings.push("overlap with adjacent reference");
        }
    }
    if !separators.trim().is_empty() {
        chunks
            .last_mut()
            .context("punctuation without speech")?
            .text
            .push_str(separators.trim_end());
    }
    ensure!(!chunks.is_empty(), "no spoken words in saved ASR evidence");
    Ok((chunks, segments))
}

fn wave_codec(sample_fmt: &str) -> Result<&'static str> {
    match sample_fmt.trim_end_matches('p') {
        "u8" => Ok("pcm_u8"),
        "s16" => Ok("pcm_s16le"),
        "s32" => Ok("pcm_s32le"),
        "s64" => Ok("pcm_s64le"),
        "flt" => Ok("pcm_f32le"),
        "dbl" => Ok("pcm_f64le"),
        _ => anyhow::bail!("unsupported native decoded sample format for lossless reference"),
    }
}

fn prepare(
    bundle: &Path,
    source: &Path,
    audio: &media::Audio,
    format: &media::Stream,
    chunks: &mut [Chunk],
    manifest: &Path,
) -> Result<()> {
    let references = bundle.join("references");
    fs::create_dir_all(&references)?;
    ensure!(
        references.canonicalize()? == bundle.canonicalize()?.join("references"),
        "reference directory outside bundle"
    );
    let codec = wave_codec(&format.sample_format)?;
    let saved: Option<serde_json::Value> = manifest
        .try_exists()?
        .then(|| store::read(manifest))
        .transpose()?;
    for (index, chunk) in chunks.iter_mut().enumerate() {
        let target = bundle.join(&chunk.audio_path);
        if let Some(evidence) = &saved {
            let item = &evidence["chunks"][index];
            let digest = item["sha256"]
                .as_str()
                .context("missing saved reference checksum")?;
            ensure!(
                item["id"] == chunk.id
                    && item["audio_path"] == chunk.audio_path
                    && item["start_sample"].as_u64() == Some(chunk.start_sample)
                    && item["end_sample"].as_u64() == Some(chunk.end_sample)
                    && fs::symlink_metadata(&target)?.is_file()
                    && sha256(&target)? == digest,
                "saved reference evidence differs for {}",
                chunk.id
            );
            chunk.sha256 = digest.to_owned();
            continue;
        }
        let candidate = tempfile::NamedTempFile::new_in(&references)?;
        media::slice_samples(
            source,
            candidate.path(),
            [chunk.start_sample, chunk.end_sample],
            codec,
            "wav",
        )?;
        ensure!(
            media::sample_count(candidate.path())? == chunk.end_sample - chunk.start_sample,
            "reference sample count differs for {}",
            chunk.id
        );
        let hash = sha256(candidate.path())?;
        if target.try_exists()? {
            ensure!(
                fs::symlink_metadata(&target)?.is_file() && sha256(&target)? == hash,
                "cached reference differs for {}",
                chunk.id
            );
        } else {
            candidate.as_file().sync_all()?;
            candidate.persist_noclobber(&target)?;
        }
        chunk.sha256 = hash;
    }
    fs::File::open(&references)?.sync_all()?;
    ensure!(
        store::digest(source)? == audio.hash,
        "original source changed during reference preparation"
    );
    Ok(())
}

#[derive(Deserialize, Serialize)]
struct TranslationReceipt {
    id: String,
    source_text_blake3: String,
    translated_text_blake3: String,
    canonical_generation: Option<u32>,
    canonical_translation_blake3: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct ApprovedPlan {
    digest: String,
    translations: Vec<TranslationReceipt>,
}

fn translation(
    rev: &Path,
    format: edition::Language,
    evidence: &Evidence<'_>,
    chunks: &mut [SynthesisSegment<'_>],
    cache: &Path,
) -> Result<Vec<TranslationReceipt>> {
    let revision = &format!("r{}", evidence.revision);
    let episode = evidence.episode;
    let asr = evidence.asr_fingerprint;
    let segments = evidence.segments_fingerprint;
    let root = rev.join("translations").join(format.code());
    let mut cached = None;
    if root.join("revision.json").try_exists()?
        && rev.join("transcript.original.md").try_exists()?
    {
        let generation: u32 = store::read(&root.join("revision.json"))?;
        let path = root.join(format!("t{generation}/transcript.md"));
        if path.try_exists()? {
            let original = render::parse_canonical_markdown(
                &fs::read_to_string(rev.join("transcript.original.md"))?,
                episode,
                revision,
                asr,
                segments,
            )?;
            let saved = fs::read_to_string(path)?;
            let translated = render::parse_translated_markdown(
                &saved,
                episode,
                revision,
                asr,
                segments,
                format.code(),
            )?;
            cached = Some((
                original,
                translated,
                generation,
                store::hash(saved.as_bytes()),
            ));
        }
    }
    fs::create_dir_all(cache)?;
    let mut receipts = Vec::with_capacity(chunks.len());
    for (chunk, evidence) in chunks.iter_mut().zip(evidence.chunks) {
        let first = evidence.words.first().unwrap().segment;
        let last = evidence.words.last().unwrap().segment;
        let get = |doc: &render::ParsedDocument| {
            doc.entries
                .iter()
                .find(|entry| entry.first_id == first && entry.last_id == last)
                .map(|entry| entry.text.clone())
        };
        let verified = cached
            .as_ref()
            .and_then(|(original, translated, generation, digest)| {
                let source = get(original)?;
                if source
                    .split_whitespace()
                    .eq(evidence.text.split_whitespace())
                {
                    Some((get(translated)?, *generation, digest.clone()))
                } else {
                    None
                }
            });
        let (generation, translation_digest) = match verified {
            Some((exact, generation, digest)) => {
                chunk.text = exact;
                (Some(generation), Some(digest))
            }
            None => {
                chunk.text = edition::translate_turn(cache, format, &evidence.text, false)?;
                (None, None)
            }
        };
        ensure!(
            chunk.text.chars().count() <= 500,
            "{} translated text exceeds the service's current 500-character bound",
            chunk.id
        );
        receipts.push(TranslationReceipt {
            id: chunk.id.into(),
            source_text_blake3: store::hash(evidence.text.as_bytes()),
            translated_text_blake3: store::hash(chunk.text.as_bytes()),
            canonical_generation: generation,
            canonical_translation_blake3: translation_digest,
        });
    }
    Ok(receipts)
}

pub(crate) fn run(root: &Path, id: &str, revision: Option<u32>, opt: &Options) -> Result<PathBuf> {
    ensure!(
        !opt.authorization_ref.is_empty()
            && opt.authorization_ref.len() <= 128
            && opt
                .authorization_ref
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.:/".contains(&b)),
        "provide a non-secret authorization record identifier"
    );
    let ep = crate::episode(root, id)?;
    let _lock = store::lock(&ep)?;
    let number = match revision {
        Some(number) => number,
        None => crate::revision(&ep)?,
    };
    let rev_name = format!("r{number}");
    let rev = ep.join(&rev_name);
    let audio: media::Audio =
        store::read(&ep.join("audio.json")).context("original audio receipt is missing")?;
    let source = audio.path(&ep, true)?;
    ensure!(
        source.is_file(),
        "cached original audio is missing; restore its verified bytes"
    );
    let plan: asr::Plan = store::read(&rev.join("plan.json"))?;
    ensure!(
        audio.hash == plan.audio_hash && store::digest(&source)? == audio.hash,
        "original audio checksum mismatch"
    );
    let asr_fingerprint = asr::source_fingerprint(&rev, &plan)?;
    let parts = asr::replay(&rev, &plan)?;
    let format = media::stream(&source)?;
    let (samples, quiet) =
        media::quiet_ranges(&source, &format, 0.004, u64::from(format.rate) * 3 / 25, 0)?;
    let full_input =
        media::provider_format(&source) && parts.len() == 1 && parts[0].1.end == plan.duration;
    let maps = parts
        .iter()
        .map(|(_, p)| source_ranges(p, samples, format.rate, full_input))
        .collect::<Result<Vec<_>>>()?;
    let (mut chunks, segments) = chunk_words(&parts, &maps, format.rate, &quiet)?;
    let segments_fingerprint = render::fingerprint(&segments)?;
    let settings = ("source-pause-v1", &asr_fingerprint, &opt.authorization_ref);
    let key = store::hash(&serde_json::to_vec(&settings)?);
    let bundle = rev.join("dubbing").join(&key);
    let _bundle_lock = store::lock(&bundle)?;
    ensure!(
        bundle.canonicalize()?.starts_with(rev.canonicalize()?),
        "private bundle outside source revision"
    );
    let icl_chunks: BTreeSet<_> = opt.icl_chunk.iter().cloned().collect();
    ensure!(
        icl_chunks
            .iter()
            .all(|id| chunks.iter().any(|c| &c.id == id)),
        "unknown ICL chunk ID"
    );
    let target = opt.target.code();
    let review_variant = store::hash(&serde_json::to_vec(&(target, opt.mode, &icl_chunks))?);
    let manifest = bundle.join(format!("source-evidence-{review_variant}.json"));
    prepare(&bundle, &source, &audio, &format, &mut chunks, &manifest)?;
    let evidence = Evidence {
        schema: settings.0,
        episode: id,
        revision: number,
        audio_blake3: &audio.hash,
        asr_fingerprint: &asr_fingerprint,
        segments_fingerprint: &segments_fingerprint,
        authorization_ref: &opt.authorization_ref,
        target_language: target,
        default_mode: opt.mode,
        icl_chunks: &icl_chunks,
        sample_rate: format.rate,
        channels: format.channels,
        sample_format: &format.sample_format,
        chunks: &chunks,
    };
    let bytes = serde_json::to_vec_pretty(&evidence)?;
    if manifest.try_exists()? {
        ensure!(
            fs::read(&manifest)? == bytes,
            "saved source evidence no longer matches the derived bundle"
        );
    } else {
        store::atomic(&manifest, &bytes)?;
    }
    let review = sha256(&manifest)?;
    let Some(expected) = opt.approve_review.as_ref() else {
        eprintln!("Review SHA-256 {review}");
        return Ok(manifest);
    };
    ensure!(
        expected == &review,
        "approval does not match current reference evidence"
    );
    let rate = u64::from(format.rate);
    ensure!(
        (8_000..=48_000).contains(&rate)
            && (1..=2).contains(&format.channels)
            && matches!(format.sample_format.as_str(), "s16" | "s16p"),
        "the current synthesis profile requires mono/stereo native PCM16 at 8–48 kHz; the lossless reference export is available"
    );
    let proven_language = |part: usize| match parts[part]
        .0
        .language_code
        .as_deref()
        .or(plan.settings.language.as_deref())
    {
        Some("en" | "eng") => Some("en"),
        Some("zh" | "zho" | "cmn") => Some("zh"),
        _ => None,
    };
    let mut records = Vec::new();
    let ms = |pos| (pos * 1000 + rate / 2) / rate;
    for chunk in &chunks {
        ensure!(
            chunk.warnings.len() == 1,
            "{} has unresolved reference warnings; see the source evidence",
            chunk.id
        );
        let mode = if icl_chunks.contains(&chunk.id) {
            Mode::Icl
        } else {
            opt.mode
        };
        records.push(SynthesisSegment {
            id: &chunk.id,
            text: String::new(),
            reference: Reference {
                audio_path: &chunk.audio_path,
                sha256: &chunk.sha256,
                mode,
                source_language: proven_language(chunk.words[0].part),
                text: matches!(mode, Mode::Icl).then_some(chunk.text.as_str()),
            },
            source: Interval {
                start_ms: ms(chunk.start_sample),
                end_ms: ms(chunk.end_sample),
                reference_start_ms: ms(chunk.start_sample),
                reference_end_ms: ms(chunk.end_sample),
            },
        });
    }
    let receipt = bundle.join(format!("approved-{review}.json"));
    let plan_path = |digest: &str| bundle.join(format!("plan-{target}-{digest}.json"));
    let (path, digest) = if receipt.try_exists()? {
        let saved: ApprovedPlan = store::read(&receipt)?;
        ensure!(
            saved.digest.len() == 64 && saved.digest.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid approved plan digest"
        );
        let path = plan_path(&saved.digest);
        ensure!(
            store::digest(&path)? == saved.digest,
            "approved dubbing plan checksum mismatch"
        );
        (path, saved.digest)
    } else {
        let translations = translation(
            &rev,
            opt.target,
            &evidence,
            &mut records,
            &bundle.join("translations").join(target),
        )?;
        let json = serde_json::json!({
            "schema":"md2audio.segment-plan.v1", "target_language":target, "provider":"local_hq",
            "authorization_ref":opt.authorization_ref, "segments":records,
        });
        let bytes = serde_json::to_vec_pretty(&json)?;
        let digest = store::hash(&bytes);
        let path = plan_path(&digest);
        store::atomic(&path, &bytes)?;
        store::save(
            &receipt,
            &ApprovedPlan {
                digest: digest.clone(),
                translations,
            },
        )?;
        (path, digest)
    };
    if let Some(config) = &opt.provider_config {
        let staging = tempfile::tempdir_in(&bundle)?;
        let output = staging.path().join("audio.mp3");
        store::checked(
            Command::new("md2audio")
                .env_remove("ELEVENLABS_API_KEY")
                .args(["synth", "--segment-plan"])
                .arg(&path)
                .arg("--provider-config")
                .arg(config)
                .arg("-o")
                .arg(&output),
        )?;
        media::probe(&output).context("md2audio returned no verified audio")?;
        let output_hash = store::digest(&output)?;
        let final_path = bundle.join(format!("{target}.synthetic-dub-{digest}-{output_hash}.mp3"));
        if final_path.try_exists()? {
            ensure!(
                store::digest(&final_path)? == output_hash,
                "cached dubbed audio checksum mismatch"
            );
        } else {
            fs::File::open(&output)?.sync_all()?;
            fs::hard_link(&output, &final_path)?;
            fs::File::open(&bundle)?.sync_all()?;
        }
        return Ok(final_path);
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn source_sample_mapping_is_half_open_at_removed_intervals() -> Result<()> {
        let map = media::PartSamples {
            rate: 1000,
            source_frames: 30_000,
            ranges: vec![[1000, 6000], [8000, 13_000]],
        };
        assert_eq!(map_word(&map, 4.999, 5.)?, (0, 5999, 6000));
        assert_eq!(map_word(&map, 5., 5.001)?, (1, 8000, 8001));
        assert_eq!(map_word(&map, 9.9989, 10.)?, (1, 12_998, 13_000));
        assert!(map_word(&map, 4.999, 5.001).is_err());
        assert!(map_word(&map, 10., 10.001).is_err());
        assert!(map_word(&map, f64::NAN, 5.).is_err());
        Ok(())
    }

    #[test]
    fn chunking_needs_acoustic_quiet_and_flags_ambiguous_or_short_turns() -> Result<()> {
        let mut response = json!({
            "text":"One Two [music] نعم Yes.",
            "words":[
                {"text":"One", "start":0.5, "end":4.0, "speaker_id":"speaker_0"},
                {"text":" "},
                {"text":"Two", "start":4.6, "end":8.5, "speaker_id":"speaker_1"},
                {"text":" "},
                {"text":"[music]", "start":8.0, "end":10.0, "type":"audio_event"},
                {"text":" "},
                {"text":"نعم", "start":11.0, "end":11.35, "speaker_id":"speaker_0"},
                {"text":" "},
                {"text":"Yes.", "start":14.0, "end":17.2}
            ]
        });
        let plan = media::Part {
            start: 0.,
            end: 18.,
            kept: vec![],
            samples: None,
        };
        let map = media::PartSamples {
            rate: 1000,
            source_frames: 18_000,
            ranges: vec![[0, 18_000]],
        };
        let make = |response, quiet: &[[u64; 2]]| {
            chunk_words(
                &[(serde_json::from_value(response)?, plan.clone())],
                std::slice::from_ref(&map),
                map.rate,
                quiet,
            )
        };
        let (without_quiet, _) = make(response.clone(), &[[12_000, 14_000]])?;
        assert_eq!(without_quiet[0].text, "One Two");
        assert!(
            without_quiet[0]
                .warnings
                .contains(&"overlapping non-speech event")
        );
        assert!(
            without_quiet[1]
                .warnings
                .contains(&"reference shorter than 3 seconds")
        );
        assert_eq!(without_quiet[2].text, "Yes.");
        response["words"][2]["speaker_id"] = json!("speaker_0");
        let (with_quiet, _) = make(response, &[[4050, 4560], [12_000, 14_000]])?;
        assert_eq!(
            with_quiet
                .iter()
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>(),
            ["One", "Two", "نعم", "Yes."]
        );
        assert_eq!(
            with_quiet
                .iter()
                .flat_map(|c| c.words.iter().map(|w| w.index))
                .collect::<Vec<_>>(),
            [0, 2, 6, 8]
        );
        Ok(())
    }
}
