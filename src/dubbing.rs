#[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
pub(crate) mod share;

use crate::{asr, edition, media, render, store};
use anyhow::{Context, Result, ensure};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime},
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
    #[arg(long, value_enum, required = true)]
    target: Option<edition::Language>,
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
    /// Authorize delivery of the resulting dubbed MP3 to this Telegram chat.
    #[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
    #[arg(long, requires = "provider_config", allow_hyphen_values = true)]
    telegram_chat: Option<i64>,
    /// Restrict authorized delivery to this forum topic.
    #[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
    #[arg(long, requires = "telegram_chat")]
    telegram_topic: Option<i64>,
}

impl Options {
    pub(crate) fn speaker_export(authorization_ref: String) -> Self {
        Self {
            target: None,
            authorization_ref,
            mode: Mode::Xvector,
            icl_chunk: Vec::new(),
            approve_review: None,
            provider_config: None,
            #[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
            telegram_chat: None,
            #[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
            telegram_topic: None,
        }
    }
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

#[derive(Deserialize, Serialize)]
struct WireReference {
    audio_path: String,
    sha256: String,
    frames: u64,
    codec: String,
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
    wire: Option<WireReference>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    target_language: Option<&'a str>,
    default_mode: Mode,
    icl_chunks: &'a BTreeSet<String>,
    sample_rate: u32,
    channels: u32,
    sample_format: &'a str,
    channel_layout: Option<&'a str>,
    chunks: &'a [Chunk],
    #[serde(skip_serializing_if = "Option::is_none")]
    speakers: Option<Vec<SpeakerReferences>>,
}

#[derive(Serialize)]
struct SpeakerReferences {
    voice: String,
    anonymous_id: Option<String>,
    source_words: usize,
    candidate_chunks: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<&'static str>,
}

fn native_anonymous_id(value: &str) -> bool {
    let label = match value.split_once('-') {
        Some((scope, label))
            if scope
                .strip_prefix("part")
                .is_some_and(|part| part.parse::<usize>().is_ok_and(|part| part > 0)) =>
        {
            label
        }
        Some(_) => return false,
        None => value,
    };
    ["speaker_", "channel_"].into_iter().any(|prefix| {
        label
            .strip_prefix(prefix)
            .is_some_and(|index| !index.is_empty() && index.bytes().all(|c| c.is_ascii_digit()))
    })
}

fn speaker_references(
    chunks: &mut Vec<Chunk>,
    segments: &[render::Segment],
) -> Vec<SpeakerReferences> {
    let mut lookup = BTreeMap::new();
    let mut speakers = Vec::<SpeakerReferences>::new();
    let speaker = |word: &Word| &segments[word.segment - 1].speaker;
    for chunk in chunks.iter() {
        for word in &chunk.words {
            let id = speaker(word);
            let index = *lookup.entry(id.clone()).or_insert_with(|| {
                let index = speakers.len();
                speakers.push(SpeakerReferences {
                    voice: format!("Voice{}", index + 1),
                    anonymous_id: id.as_ref().filter(|id| native_anonymous_id(id)).cloned(),
                    source_words: 0,
                    candidate_chunks: vec![],
                    warning: None,
                });
                index
            });
            speakers[index].source_words += 1;
        }
    }
    chunks.retain(|chunk| {
        let label = speaker(&chunk.words[0]);
        if !label.as_deref().is_some_and(native_anonymous_id)
            || !chunk.words.iter().all(|word| speaker(word) == label)
            || chunk.warnings.iter().any(|warning| {
                warning.contains("overlap") || warning.contains("multiple source channels")
            })
        {
            return false;
        }
        speakers[lookup[label]]
            .candidate_chunks
            .push(chunk.id.clone());
        true
    });
    for voice in &mut speakers {
        if voice.candidate_chunks.is_empty() {
            voice.warning =
                Some("no verified contiguous candidate; inspect source and diarization");
        }
    }
    speakers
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChunkPurpose {
    Dubbing,
    SpeakerReferences,
}

fn boundary(
    words: &[Word],
    end: u64,
    next: &Word,
    rate: u64,
    had_event: bool,
    quiet: &[[u64; 2]],
    purpose: ChunkPurpose,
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
    let (normal, long) = match purpose {
        ChunkPurpose::Dubbing => (3, 12),
        ChunkPurpose::SpeakerReferences => (20, 45),
    };
    gap >= rate * 5 / 4
        || duration >= rate * normal && (gap >= rate / 2 || sentence && gap >= rate / 4)
        || duration >= rate * long && gap >= rate / 5
}

fn chunk_words(
    parts: &[(render::Response, media::Part)],
    maps: &[media::PartSamples],
    rate: u32,
    quiet: &[[u64; 2]],
    purpose: ChunkPurpose,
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
            if groups.last().is_none_or(|group| {
                boundary(group, group_end, &next, rate, had_event, quiet, purpose)
            }) {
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
        let mut channel = words.iter().filter_map(|word| word.channel);
        if let Some(first) = channel.next()
            && channel.any(|value| value != first)
        {
            warnings.push("multiple source channels");
        }
        if purpose == ChunkPurpose::Dubbing {
            let duration = end_sample - start_sample;
            if duration < rate * 3 {
                warnings.push("reference shorter than 3 seconds");
            }
            if duration > rate * 15 {
                warnings.push("reference longer than 15 seconds");
            }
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
            wire: None,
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

struct NativePcm {
    file: fs::File,
    codec: &'static str,
    raw: &'static str,
    frame_bytes: u64,
}

impl NativePcm {
    fn decode(dir: &Path, source: &Path, format: &media::Stream, frames: u64) -> Result<Self> {
        let (codec, raw, width) = match format.sample_format.trim_end_matches('p') {
            "u8" => ("pcm_u8", "u8", 1),
            "s16" => ("pcm_s16le", "s16le", 2),
            "s32" => ("pcm_s32le", "s32le", 4),
            "flt" => ("pcm_f32le", "f32le", 4),
            "dbl" => ("pcm_f64le", "f64le", 8),
            _ => anyhow::bail!("unsupported native decoded sample format for lossless reference"),
        };
        let file = tempfile::tempfile_in(dir)?;
        store::checked(
            media::audio_input("ffmpeg")
                .args(["-nostdin", "-v", "error", "-xerror", "-y", "-i"])
                .arg(source)
                .args(["-map", "0:a:0", "-c:a", codec, "-f", raw])
                .arg("pipe:1")
                .stdout(Stdio::from(file.try_clone()?)),
        )?;
        let frame_bytes = u64::from(format.channels) * width;
        ensure!(
            file.metadata()?.len()
                == frames
                    .checked_mul(frame_bytes)
                    .context("PCM spool size overflow")?,
            "native PCM spool disagrees with the source timeline"
        );
        Ok(Self {
            file,
            codec,
            raw,
            frame_bytes,
        })
    }

    fn cut(
        &mut self,
        dir: &Path,
        format: &media::Stream,
        chunk: &Chunk,
        output: &Path,
    ) -> Result<()> {
        let mut clip = tempfile::NamedTempFile::new_in(dir)?;
        self.file
            .seek(SeekFrom::Start(chunk.start_sample * self.frame_bytes))?;
        let bytes = (chunk.end_sample - chunk.start_sample) * self.frame_bytes;
        ensure!(
            io::copy(&mut self.file.by_ref().take(bytes), clip.as_file_mut())? == bytes,
            "native PCM spool ended before the requested interval"
        );
        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-y",
            "-protocol_whitelist",
            "file",
            "-f",
            self.raw,
        ])
        .args([
            "-sample_rate",
            &format.rate.to_string(),
            "-ac",
            &format.channels.to_string(),
        ]);
        if let Some(layout) = &format.channel_layout {
            cmd.args(["-channel_layout", layout]);
        }
        store::checked(
            cmd.arg("-i")
                .arg(clip.path())
                .args(["-c:a", self.codec, "-f", "wav"])
                .arg(output),
        )?;
        Ok(())
    }
}

fn verify_wave(
    path: &Path,
    source: &media::Stream,
    sample_format: &str,
    frames: u64,
) -> Result<()> {
    let actual = media::stream(path)?;
    ensure!(
        actual.rate == source.rate
            && actual.channels == source.channels
            && actual.sample_format == sample_format
            && (actual.channel_layout == source.channel_layout
                || (source.channels <= 2
                    && [
                        source.channel_layout.as_deref(),
                        actual.channel_layout.as_deref()
                    ]
                    .into_iter()
                    .flatten()
                    .all(|layout| layout
                        == if source.channels == 1 {
                            "mono"
                        } else {
                            "stereo"
                        })))
            && media::sample_count(path)? == frames,
        "reference format or frame count differs from the source interval"
    );
    Ok(())
}

fn install_reference(candidate: tempfile::NamedTempFile, target: &Path) -> Result<String> {
    let hash = sha256(candidate.path())?;
    if target.try_exists()? {
        ensure!(
            fs::symlink_metadata(target)?.is_file() && sha256(target)? == hash,
            "cached reference checksum mismatch"
        );
    } else {
        candidate.as_file().sync_all()?;
        candidate.persist_noclobber(target)?;
    }
    Ok(hash)
}

fn verified_digest(bundle: &Path, relative: &str, digest: &str) -> Result<()> {
    let path = bundle.join(relative);
    ensure!(
        fs::symlink_metadata(&path)?.is_file() && sha256(&path)? == digest,
        "saved reference checksum mismatch"
    );
    Ok(())
}

fn prepare(
    bundle: &Path,
    source: &Path,
    source_hash: &str,
    format: &media::Stream,
    (samples, prepare_wire): (u64, bool),
    chunks: &mut [Chunk],
    manifest: &Path,
) -> Result<()> {
    let references = bundle.join("references");
    fs::create_dir_all(&references)?;
    ensure!(
        references.canonicalize()? == bundle.canonicalize()?.join("references"),
        "reference directory outside bundle"
    );
    let saved: Option<serde_json::Value> = manifest
        .try_exists()?
        .then(|| store::read(manifest))
        .transpose()?;
    let mut spool = if saved.is_none() && !chunks.is_empty() {
        Some(NativePcm::decode(bundle, source, format, samples)?)
    } else {
        None
    };
    let wire_supported = prepare_wire
        && (8_000..=48_000).contains(&format.rate)
        && (1..=2).contains(&format.channels)
        && format.channel_layout.as_deref().is_none_or(|layout| {
            layout
                == if format.channels == 1 {
                    "mono"
                } else {
                    "stereo"
                }
        });
    let native_format = format.sample_format.trim_end_matches('p');
    for (index, chunk) in chunks.iter_mut().enumerate() {
        let frames = chunk.end_sample - chunk.start_sample;
        let wire_path = if native_format == "s16" {
            chunk.audio_path.clone()
        } else {
            format!("references/{}.pcm16.wav", chunk.id)
        };
        if let Some(evidence) = &saved {
            let item = &evidence["chunks"][index];
            let digest = item["sha256"]
                .as_str()
                .context("missing saved reference checksum")?;
            ensure!(
                item["id"] == chunk.id
                    && item["audio_path"] == chunk.audio_path
                    && item["start_sample"].as_u64() == Some(chunk.start_sample)
                    && item["end_sample"].as_u64() == Some(chunk.end_sample),
                "saved reference evidence differs for {}",
                chunk.id
            );
            verified_digest(bundle, &chunk.audio_path, digest)?;
            chunk.sha256 = digest.to_owned();
            if wire_supported {
                let wire: WireReference = serde_json::from_value(item["wire"].clone())?;
                ensure!(
                    wire.audio_path == wire_path
                        && wire.codec == "pcm_s16le"
                        && wire.frames == frames,
                    "saved PCM16 reference evidence differs for {}",
                    chunk.id
                );
                verified_digest(bundle, &wire_path, &wire.sha256)?;
                chunk.wire = Some(wire);
            }
            continue;
        }
        let candidate = tempfile::NamedTempFile::new_in(&references)?;
        spool.as_mut().context("missing native PCM spool")?.cut(
            &references,
            format,
            chunk,
            candidate.path(),
        )?;
        verify_wave(candidate.path(), format, native_format, frames)?;
        let target = bundle.join(&chunk.audio_path);
        chunk.sha256 = install_reference(candidate, &target)?;
        if wire_supported {
            let sha256 = if native_format == "s16" {
                chunk.sha256.clone()
            } else {
                let candidate = tempfile::NamedTempFile::new_in(&references)?;
                store::checked(
                    media::audio_input("ffmpeg")
                        .args(["-nostdin", "-v", "error", "-xerror", "-y", "-i"])
                        .arg(&target)
                        .args([
                            "-map",
                            "0:a:0",
                            "-map_metadata",
                            "-1",
                            "-c:a",
                            "pcm_s16le",
                            "-f",
                            "wav",
                        ])
                        .arg(candidate.path()),
                )?;
                verify_wave(candidate.path(), format, "s16", frames)?;
                install_reference(candidate, &bundle.join(&wire_path))?
            };
            chunk.wire = Some(WireReference {
                audio_path: wire_path,
                sha256,
                frames,
                codec: "pcm_s16le".into(),
            });
        }
    }
    fs::File::open(&references)?.sync_all()?;
    ensure!(
        store::digest(source)? == source_hash,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hymt_version: Option<String>,
}

fn translation(
    rev: &Path,
    format: edition::Language,
    evidence: &Evidence<'_>,
    chunks: &mut [SynthesisSegment<'_>],
    cache: &Path,
) -> Result<(Vec<TranslationReceipt>, Option<String>)> {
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
            let saved = fs::read_to_string(&path)?;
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
                path,
            ));
        }
    }
    fs::create_dir_all(cache)?;
    let mut receipts = Vec::with_capacity(chunks.len());
    let mut versions = Vec::with_capacity(chunks.len());
    let mut hymt = edition::Hymt::default();
    for (chunk, evidence) in chunks.iter_mut().zip(evidence.chunks) {
        let first = evidence.words.first().unwrap().segment;
        let last = evidence.words.last().unwrap().segment;
        let get = |doc: &render::ParsedDocument| {
            doc.entries
                .iter()
                .find(|entry| entry.first_id == first && entry.last_id == last)
                .map(|entry| entry.text.clone())
        };
        let verified =
            cached
                .as_ref()
                .and_then(|(original, translated, generation, digest, path)| {
                    let source = get(original)?;
                    if source
                        .split_whitespace()
                        .eq(evidence.text.split_whitespace())
                    {
                        let text = get(translated)?;
                        let version = edition::saved_turn_version(path.parent()?, &source, &text);
                        Some((text, *generation, digest.clone(), version))
                    } else {
                        None
                    }
                });
        let (generation, translation_digest) = match verified {
            Some((exact, generation, digest, version)) => {
                chunk.text = exact;
                versions.push(version);
                (Some(generation), Some(digest))
            }
            None => {
                let translated =
                    edition::translate_turn(&mut hymt, cache, format, &evidence.text, false)?;
                chunk.text = translated.text;
                versions.push(translated.hymt_version);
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
    Ok((receipts, edition::common_hymt_version(versions.into_iter())))
}

const SPEAKER_REFERENCE_DIR: &str = "speaker-references";

pub(crate) fn validate_authorization_ref(authorization_ref: &str) -> Result<()> {
    ensure!(
        !authorization_ref.is_empty()
            && authorization_ref.len() <= 128
            && authorization_ref
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.:/".contains(&b)),
        "provide a non-secret authorization record identifier"
    );
    Ok(())
}

pub(crate) fn run(root: &Path, id: &str, revision: Option<u32>, opt: &Options) -> Result<PathBuf> {
    let ep = crate::episode(root, id)?;
    let _lock = store::lock(&ep)?;
    let number = match revision {
        Some(number) => number,
        None => crate::revision(&ep)?,
    };
    run_locked(&ep, id, number, opt)
}

pub(crate) fn prune_speaker_references(
    root: &Path,
    id: &str,
    revision: Option<u32>,
    retain_days: u32,
) -> Result<usize> {
    let ep = crate::episode(root, id)?;
    let _lock = store::lock(&ep)?;
    let number = match revision {
        Some(number) => number,
        None => crate::revision(&ep)?,
    };
    let expected = ep
        .canonicalize()?
        .join(format!("r{number}"))
        .join(SPEAKER_REFERENCE_DIR);
    let dir = ep.join(format!("r{number}")).join(SPEAKER_REFERENCE_DIR);
    if !dir.try_exists()? {
        return Ok(0);
    }
    ensure!(
        dir.canonicalize()? == expected && fs::symlink_metadata(&dir)?.is_dir(),
        "speaker reference directory is outside the selected source revision"
    );
    let now = SystemTime::now();
    let max_age = Duration::from_secs(u64::from(retain_days) * 86_400);
    let mut removed = 0;
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if !entry.file_type()?.is_dir()
            || !name.to_str().is_some_and(|value| {
                value.len() == 64
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_digit() || b"abcdef".contains(&b))
            })
        {
            continue;
        }
        let modified = entry.metadata()?.modified()?;
        if now.duration_since(modified).is_ok_and(|age| age >= max_age) {
            fs::remove_dir_all(entry.path())?;
            removed += 1;
        }
    }
    if removed > 0 {
        fs::File::open(&dir)?.sync_all()?;
    }
    Ok(removed)
}

/// The caller holds the episode lock so extraction can precede the source cleanup.
pub(crate) fn run_locked(ep: &Path, id: &str, number: u32, opt: &Options) -> Result<PathBuf> {
    validate_authorization_ref(&opt.authorization_ref)?;
    let rev_name = format!("r{number}");
    let rev = ep.join(&rev_name);
    let audio: media::Audio =
        store::read(&ep.join("audio.json")).context("original audio receipt is missing")?;
    let source = audio.path(ep, true)?;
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
    let purpose = if opt.target.is_some() {
        ChunkPurpose::Dubbing
    } else {
        ChunkPurpose::SpeakerReferences
    };
    let (mut chunks, segments) = chunk_words(&parts, &maps, format.rate, &quiet, purpose)?;
    let speakers = opt
        .target
        .is_none()
        .then(|| speaker_references(&mut chunks, &segments));
    let segments_fingerprint = render::fingerprint(&segments)?;
    let algorithm = if speakers.is_some() {
        "speaker-references-v1"
    } else {
        "source-pause-v2"
    };
    let settings = (algorithm, &asr_fingerprint, &opt.authorization_ref);
    let key = store::hash(&serde_json::to_vec(&settings)?);
    let private_dir = match purpose {
        ChunkPurpose::Dubbing => "dubbing",
        ChunkPurpose::SpeakerReferences => SPEAKER_REFERENCE_DIR,
    };
    let bundle = rev.join(private_dir).join(&key);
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
    let target = opt.target.map(edition::Language::code);
    let review_variant = store::hash(&serde_json::to_vec(&(target, opt.mode, &icl_chunks))?);
    let manifest = bundle.join(format!("source-evidence-{review_variant}.json"));
    prepare(
        &bundle,
        &source,
        &audio.hash,
        &format,
        (samples, target.is_some()),
        &mut chunks,
        &manifest,
    )?;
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
        channel_layout: format.channel_layout.as_deref(),
        chunks: &chunks,
        speakers,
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
    let Some(language) = opt.target else {
        return Ok(manifest);
    };
    let target = language.code();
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
        let wire = chunk.wire.as_ref().context(
            "synthesis requires conventional mono/stereo at 8–48 kHz; the native reference is available for review",
        )?;
        records.push(SynthesisSegment {
            id: &chunk.id,
            text: String::new(),
            reference: Reference {
                audio_path: &wire.audio_path,
                sha256: &wire.sha256,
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
    let (path, digest, hymt_version) = if receipt.try_exists()? {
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
        (path, saved.digest, saved.hymt_version)
    } else {
        let (translations, hymt_version) = translation(
            &rev,
            language,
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
                hymt_version: hymt_version.clone(),
            },
        )?;
        (path, digest, hymt_version)
    };
    let Some(config) = &opt.provider_config else {
        return Ok(path);
    };
    #[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
    if let Some(chat) = opt.telegram_chat {
        ensure!(
            chat != 0 && opt.telegram_topic.is_none_or(|id| chat < 0 && id > 0),
            "invalid Telegram chat or forum topic"
        );
    }
    let config = ProviderConfig::read(config)?;
    let output = synthesize(
        &bundle,
        target,
        &path,
        &digest,
        &config,
        hymt_version.as_deref(),
    )?;
    #[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
    if let Some(chat) = opt.telegram_chat {
        let approval = share::TelegramShare::write(
            ep,
            &manifest,
            &output,
            (chat, opt.telegram_topic),
            (id, number, language),
            (&review, &digest, &config.sha256),
        )?;
        eprintln!("Telegram dubbing approval {approval}");
    }
    Ok(output)
}

pub(crate) struct ProviderConfig {
    bytes: Vec<u8>,
    pub(crate) sha256: String,
}

impl ProviderConfig {
    pub(crate) fn read(path: &Path) -> Result<Self> {
        let bytes = fs::read(path).context("reading the selected provider configuration")?;
        let sha256 = format!("{:x}", Sha256::digest(&bytes));
        Ok(Self { bytes, sha256 })
    }
}

#[derive(Deserialize, Serialize)]
struct SynthesisReceipt {
    plan_blake3: String,
    provider_config_sha256: String,
    audio_blake3: String,
}

fn dubbed_name(target: &str, variant: &str, digest: &str, version: Option<&str>) -> String {
    let hymt = edition::hymt_label(version);
    if hymt == "hymt" {
        format!("{target}.synthetic-dub-{variant}-{digest}.mp3")
    } else {
        format!("{target}.{hymt}.synthetic-dub-{variant}-{digest}.mp3")
    }
}

pub(crate) fn synthesize(
    bundle: &Path,
    target: &str,
    path: &Path,
    digest: &str,
    config: &ProviderConfig,
    hymt_version: Option<&str>,
) -> Result<PathBuf> {
    let variant = store::hash(&serde_json::to_vec(&(digest, &config.sha256))?);
    let receipt = bundle.join(format!("synthesized-{variant}.json"));
    let output_path = |hash: &str| bundle.join(dubbed_name(target, &variant, hash, hymt_version));
    if receipt.try_exists()? {
        let saved: SynthesisReceipt = store::read(&receipt)?;
        ensure!(
            saved.plan_blake3 == digest
                && saved.provider_config_sha256 == config.sha256
                && saved.audio_blake3.len() == 64
                && saved
                    .audio_blake3
                    .bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "saved dubbed edition identity differs"
        );
        let path = output_path(&saved.audio_blake3);
        let path = if hymt_version.is_some() && !path.try_exists()? {
            bundle.join(dubbed_name(target, &variant, &saved.audio_blake3, None))
        } else {
            path
        };
        ensure!(
            fs::symlink_metadata(&path)?.is_file() && store::digest(&path)? == saved.audio_blake3,
            "cached dubbed audio checksum mismatch"
        );
        return Ok(path);
    }
    let staging = tempfile::tempdir_in(bundle)?;
    let config_path = staging.path().join("provider.toml");
    fs::write(&config_path, &config.bytes)?;
    let output = staging.path().join("audio.mp3");
    store::checked(
        Command::new("md2audio")
            .env_remove("ELEVENLABS_API_KEY")
            .args(["synth", "--segment-plan"])
            .arg(path)
            .arg("--provider-config")
            .arg(config_path)
            .arg("-o")
            .arg(&output),
    )?;
    media::probe(&output).context("md2audio returned no verified audio")?;
    let audio_blake3 = store::digest(&output)?;
    let final_path = output_path(&audio_blake3);
    if final_path.try_exists()? {
        ensure!(
            fs::symlink_metadata(&final_path)?.is_file()
                && store::digest(&final_path)? == audio_blake3,
            "cached dubbed audio checksum mismatch"
        );
    } else {
        fs::File::open(&output)?.sync_all()?;
        fs::hard_link(&output, &final_path)?;
        fs::File::open(bundle)?.sync_all()?;
    }
    store::save(
        &receipt,
        &SynthesisReceipt {
            plan_blake3: digest.to_owned(),
            provider_config_sha256: config.sha256.clone(),
            audio_blake3,
        },
    )?;
    Ok(final_path)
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
    fn speaker_export_keeps_coverage_and_rejects_mixed_candidates() -> Result<()> {
        let raw = json!({
            "text": "One Two Two again Unknown Extra",
            "words": [
                {"text":"One", "start":0.5, "end":3.5, "speaker_id":"speaker_3"},
                {"text":" "},
                {"text":"Two", "start":3.5, "end":7., "speaker_id":"speaker_1"},
                {"text":" "},
                {"text":"Two again", "start":10., "end":14., "speaker_id":"speaker_1"},
                {"text":" "},
                {"text":"Unknown", "start":17., "end":17.2},
                {"text":" "},
                {"text":"Extra", "start":19.0, "end":19.7, "speaker_id":"unrecognized-label"}
            ]
        });
        let part = media::Part {
            start: 0.,
            end: 20.,
            kept: vec![],
            samples: None,
        };
        let map = media::PartSamples {
            rate: 1000,
            source_frames: 20_000,
            ranges: vec![[0, 20_000]],
        };
        let (mut chunks, segments) = chunk_words(
            &[(serde_json::from_value(raw)?, part)],
            &[map],
            1000,
            &[[7200, 9800], [14_800, 16_400], [17_400, 18_800]],
            ChunkPurpose::SpeakerReferences,
        )?;
        let speakers = speaker_references(&mut chunks, &segments);
        assert_eq!(speakers.len(), 4);
        assert_eq!(speakers[0].voice, "Voice1");
        assert_eq!(speakers[0].anonymous_id.as_deref(), Some("speaker_3"));
        assert_eq!(speakers[0].source_words, 1);
        assert!(speakers[0].candidate_chunks.is_empty() && speakers[0].warning.is_some());
        assert_eq!(speakers[1].voice, "Voice2");
        assert_eq!(speakers[1].source_words, 2);
        assert_eq!(speakers[1].candidate_chunks, ["c000002"]);
        assert!(speakers[2].anonymous_id.is_none() && speakers[2].warning.is_some());
        assert!(speakers[3].anonymous_id.is_none() && speakers[3].warning.is_some());
        assert_eq!(speakers[3].voice, "Voice4");
        assert!(native_anonymous_id("part2-speaker_10"));
        assert!(native_anonymous_id("channel_1"));
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].text, "Two again");
        Ok(())
    }

    #[test]
    fn speaker_export_preserves_long_passages_across_short_breaths() -> Result<()> {
        let mut words = Vec::new();
        for index in 0..24 {
            let start = 0.5 + f64::from(index) * 2.5;
            if index > 0 {
                words.push(json!({"text":" "}));
            }
            words.push(json!({
                "text":"Sentence.",
                "start":start,
                "end":start + 2.2,
                "speaker_id":"speaker_0",
            }));
        }
        let part = media::Part {
            start: 0.,
            end: 62.,
            kept: vec![],
            samples: None,
        };
        let map = media::PartSamples {
            rate: 1000,
            source_frames: 62_000,
            ranges: vec![[0, 62_000]],
        };
        let quiet: Vec<_> = (0..23)
            .map(|index| [2730 + index * 2500, 2950 + index * 2500])
            .collect();
        let parts = [(
            serde_json::from_value(json!({
                "text": vec!["Sentence."; 24].join(" "),
                "words": words,
            }))?,
            part,
        )];
        let (dub, _) = chunk_words(
            &parts,
            std::slice::from_ref(&map),
            1000,
            &quiet,
            ChunkPurpose::Dubbing,
        )?;
        assert!(
            dub.iter()
                .all(|chunk| chunk.end_sample - chunk.start_sample < 15_000)
        );
        let (mut candidates, segments) = chunk_words(
            &parts,
            &[map],
            1000,
            &quiet,
            ChunkPurpose::SpeakerReferences,
        )?;
        let speakers = speaker_references(&mut candidates, &segments);
        assert_eq!(speakers[0].source_words, 24);
        assert_eq!(speakers[0].candidate_chunks.len(), 3);
        assert_eq!(candidates[0].start_sample, 500);
        assert_eq!(candidates[0].end_sample, 22_700);
        assert_eq!(candidates[0].words.len(), 9);
        assert_eq!(
            candidates[0].warnings,
            ["speaker purity requires listening review"]
        );
        Ok(())
    }

    #[test]
    fn no_gap_handoff_requires_review_and_word_overlap_adds_a_warning() -> Result<()> {
        let part = media::Part {
            start: 0.,
            end: 8.,
            kept: vec![],
            samples: None,
        };
        let map = media::PartSamples {
            rate: 1000,
            source_frames: 8000,
            ranges: vec![[0, 8000]],
        };
        let make = |second_start: f64, second_label: &str| -> Result<Vec<Chunk>> {
            let raw = json!({
                "text": "First. Second.",
                "words": [
                    {"text":"First.", "start":0.5, "end":3.5, "speaker_id":"speaker_0"},
                    {"text":" "},
                    {"text":"Second.", "start":second_start, "end":7., "speaker_id":second_label}
                ]
            });
            Ok(chunk_words(
                &[(serde_json::from_value(raw)?, part.clone())],
                std::slice::from_ref(&map),
                map.rate,
                &[],
                ChunkPurpose::Dubbing,
            )?
            .0)
        };
        for label in ["speaker_0", "speaker_1"] {
            let chunks = make(3.5, label)?;
            let [chunk] = chunks.as_slice() else {
                panic!("handoff must not invent a pause")
            };
            assert_eq!([chunk.start_sample, chunk.end_sample], [500, 7000]);
            assert_eq!(chunk.text, "First. Second.");
            assert_eq!(
                chunk.words.iter().map(|w| w.index).collect::<Vec<_>>(),
                [0, 2]
            );
            assert_eq!(chunk.warnings, ["speaker purity requires listening review"]);
        }
        let overlap = make(3.25, "speaker_0")?;
        assert_eq!(overlap.len(), 1);
        assert_eq!(
            overlap[0].warnings,
            [
                "speaker purity requires listening review",
                "overlapping ASR timing"
            ]
        );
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
                ChunkPurpose::Dubbing,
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
