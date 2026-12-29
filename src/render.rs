use crate::media::Metadata;
use anyhow::{Context, Result, bail, ensure};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const PAUSE_SPLIT_SECS: f64 = 2.5;
const SOFT_SPLIT_CHARS: usize = 700;
const HARD_SPLIT_CHARS: usize = 1500;
const BOUNDARY_WINDOW_CHARS: usize = 250;

#[derive(Clone, Copy, ValueEnum, PartialEq, Eq, Debug)]
pub enum Format {
    Md,
    Srt,
    Vtt,
}
impl Format {
    pub fn ext(self) -> &'static str {
        match self {
            Self::Md => "md",
            Self::Srt => "srt",
            Self::Vtt => "vtt",
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum View {
    #[default]
    Compact,
    Timestamped,
    Granular,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SchemaVersion {
    V1,
    V2,
    V3,
}
impl View {
    pub fn schema(self) -> &'static str {
        match self {
            Self::Compact => "compact-v3",
            Self::Timestamped => "compact-v2",
            Self::Granular => "granular-v2",
        }
    }
}
fn parse_schema(s: &str) -> Option<(View, SchemaVersion)> {
    match s {
        "compact-v3" => Some((View::Compact, SchemaVersion::V3)),
        "compact-v2" => Some((View::Timestamped, SchemaVersion::V2)),
        "granular-v2" => Some((View::Granular, SchemaVersion::V2)),
        "compact-v1" => Some((View::Compact, SchemaVersion::V1)),
        "granular-v1" => Some((View::Granular, SchemaVersion::V1)),
        _ => None,
    }
}
#[derive(Deserialize)]
pub struct Response {
    pub text: String,
    pub(crate) language_code: Option<String>,
    words: Vec<Word>,
}
impl Response {
    pub(crate) fn with_channels(mut self, count: Option<u8>) -> Result<Self> {
        let Some(count) = count else { return Ok(self) };
        let mut prev = 0.;
        for word in &mut self.words {
            if word.text.trim().is_empty() {
                continue;
            }
            let channel = word
                .channel_index
                .as_ref()
                .and_then(serde_json::Value::as_u64)
                .filter(|&n| n < u64::from(count))
                .context("missing or invalid channel index in combined ASR response")?;
            let start = word.start.context("multichannel word has no timestamp")?;
            ensure!(start >= prev, "combined ASR words are out of time order");
            prev = start;
            word.speaker_id = Some(format!("channel_{channel}"));
        }
        Ok(self)
    }
}
#[derive(Deserialize)]
pub(crate) struct Word {
    pub(crate) text: String,
    pub(crate) start: Option<f64>,
    pub(crate) end: Option<f64>,
    speaker_id: Option<String>,
    pub(crate) channel_index: Option<serde_json::Value>,
    #[serde(rename = "type")]
    pub(crate) kind: Option<serde_json::Value>,
    pub(crate) logprob: Option<serde_json::Value>,
}
#[derive(Clone, Copy)]
pub(crate) struct WordPosition {
    pub(crate) id: usize,
    pub(crate) start: f64,
    pub(crate) end: f64,
}
#[derive(Clone, Deserialize, Serialize, Debug)]
pub struct Segment {
    pub id: usize,
    pub start: f64,
    pub end: f64,
    pub speaker: Option<String>,
    pub text: String,
}
#[derive(Serialize)]
pub(crate) struct SourceLayout {
    schema: &'static str,
    parts: Vec<String>,
    segment_spans: Vec<SourceSpan>,
}

#[derive(Clone, Copy, Serialize)]
struct SourceSpan {
    part: usize,
    start_byte: usize,
    end_byte: usize,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Paragraph {
    pub first_id: usize,
    pub last_id: usize,
    pub start: f64,
    pub end: f64,
    pub text: String,
}
pub struct Provenance<'a> {
    pub episode: &'a str,
    pub revision: &'a str,
    pub model: &'a str,
    pub duration: f64,
    pub asr_fingerprint: &'a str,
}
pub struct Document {
    pub view: View,
    pub asr_fingerprint: String,
    pub segments_fingerprint: String,
    pub markdown: String,
    pub blocks: Vec<(&'static str, String)>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedEntry {
    pub start: String,
    pub first_id: usize,
    pub last_id: usize,
    pub text: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedDocument {
    pub title: String,
    pub source: String,
    pub episode: String,
    pub publisher: String,
    pub published: String,
    pub duration: String,
    pub asr: String,
    pub revision: String,
    pub asr_fingerprint: String,
    pub segments_fingerprint: String,
    pub segment_count: usize,
    pub entries: Vec<ParsedEntry>,
    pub chapters: Vec<String>,
}

pub fn segments(parts: Vec<(Response, crate::media::Part)>) -> Result<Vec<Segment>> {
    segments_with_words(&parts, |_, _, _, _| {})
}

pub(crate) fn source_layout(
    parts: Vec<(Response, crate::media::Part)>,
) -> Result<(Vec<Segment>, SourceLayout)> {
    let mut layout = SourceLayout {
        schema: "segment-text-v1",
        parts: vec![String::new(); parts.len()],
        segment_spans: Vec::new(),
    };
    let segments = segments_with_words(&parts, |part, _, word, pos| {
        let text = &mut layout.parts[part];
        let start_byte = text.len();
        text.push_str(&word.text);
        if let Some(pos) = pos {
            if layout.segment_spans.len() < pos.id {
                layout.segment_spans.push(SourceSpan {
                    part,
                    start_byte,
                    end_byte: text.len(),
                });
            } else {
                layout.segment_spans[pos.id - 1].end_byte = text.len();
            }
        }
    })?;
    Ok((segments, layout))
}

pub(crate) fn segments_with_words(
    parts: &[(Response, crate::media::Part)],
    mut visit: impl FnMut(usize, usize, &Word, Option<WordPosition>),
) -> Result<Vec<Segment>> {
    let multiple = parts.len() > 1;
    let mut result = Vec::new();
    for (i, (p, part)) in parts.iter().enumerate() {
        let mut current: Option<Segment> = None;
        let mut space = String::new();
        let joined: String = p.words.iter().map(|w| w.text.as_str()).collect();
        ensure!(
            joined.split_whitespace().eq(p.text.split_whitespace()),
            "word list differs from transcript; inspect immutable ASR JSON"
        );
        for (word_index, word) in p.words.iter().enumerate() {
            if word.text.trim().is_empty() {
                space.push_str(&word.text);
                visit(i, word_index, word, None);
                continue;
            }
            let a = word.start.context("word has no start")?;
            let b = word.end.context("word has no end")?;
            let start = part.source_time(a, false);
            let end = if a == b {
                start
            } else {
                part.source_time(b, true)
            };
            ensure!(
                start >= part.start && end >= start && end.is_finite(),
                "invalid ASR times"
            );
            let speaker = word.speaker_id.as_ref().map(|s| {
                if multiple {
                    format!("part{}-{s}", i + 1)
                } else {
                    s.clone()
                }
            });
            if let Some(s) = &current
                && (s.speaker != speaker
                    || start - s.start >= 7.
                    || start - s.end >= 1.5
                    || s.text.chars().count() >= 80)
            {
                result.push(current.take().unwrap());
                space.clear();
            }
            let s = current.get_or_insert_with(|| Segment {
                id: result.len() + 1,
                start,
                end,
                speaker,
                text: String::new(),
            });
            if !s.text.is_empty() {
                s.text.push_str(&space);
            }
            space.clear();
            s.text.push_str(&word.text);
            s.end = s.end.max(end);
            visit(
                i,
                word_index,
                word,
                Some(WordPosition {
                    id: s.id,
                    start,
                    end,
                }),
            );
        }
        result.extend(current);
    }
    Ok(result)
}
fn is_cjk_join_char(c: char) -> bool {
    matches!(
        c as u32,
        0x2E80..=0x2FDF
            | 0x3001..=0x303F
            | 0x3040..=0x30FF
            | 0x3100..=0x312F
            | 0x31A0..=0x31BF
            | 0x31F0..=0x31FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF0F
            | 0xFF1A..=0xFF20
            | 0xFF3B..=0xFF40
            | 0xFF5B..=0xFF64
            | 0x20000..=0x2EBEF
            | 0x2F800..=0x2FA1F
            | 0x30000..=0x323AF
    )
}
fn needs_space(prev: &str, next: &str) -> bool {
    match (prev.chars().next_back(), next.chars().next()) {
        (Some(a), Some(b)) => !(is_cjk_join_char(a) && is_cjk_join_char(b)),
        _ => false,
    }
}
fn ends_with_sentence_punctuation(s: &str) -> bool {
    s.trim_end_matches(['"', '\'', '”', '’', ')', '）', '】', '」', '』'])
        .chars()
        .next_back()
        .is_some_and(|c| matches!(c, '.' | '?' | '!' | '。' | '？' | '！' | '…'))
}
fn hard_paragraph_boundary(prev: &Segment, seg: &Segment, chapters: &BTreeSet<usize>) -> bool {
    prev.speaker != seg.speaker
        || chapters.contains(&seg.id)
        || seg.id != prev.id + 1
        || seg.start < prev.start
        || seg.start - prev.end >= PAUSE_SPLIT_SECS
}
pub fn paragraphs(segs: &[Segment], chapter_boundaries: &BTreeSet<usize>) -> Vec<Paragraph> {
    let mut out = Vec::new();
    let mut current: Option<(Paragraph, usize, &Segment)> = None;
    for seg in segs {
        let next = seg.text.trim();
        let next_chars = next.chars().count();
        let split = if let Some((p, chars, prev)) = &current {
            let sep = usize::from(needs_space(&p.text, next));
            hard_paragraph_boundary(prev, seg, chapter_boundaries)
                || (*chars >= SOFT_SPLIT_CHARS && ends_with_sentence_punctuation(&p.text))
                || *chars + sep + next_chars > HARD_SPLIT_CHARS
        } else {
            false
        };
        if split {
            out.push(current.take().unwrap().0);
        }
        if let Some((p, chars, prev)) = &mut current {
            if !next.is_empty() {
                if needs_space(&p.text, next) {
                    p.text.push(' ');
                    *chars += 1;
                }
                p.text.push_str(next);
                *chars += next_chars;
            }
            p.last_id = seg.id;
            p.end = p.end.max(seg.end);
            *prev = seg;
        } else {
            current = Some((
                Paragraph {
                    first_id: seg.id,
                    last_id: seg.id,
                    start: seg.start,
                    end: seg.end,
                    text: next.to_owned(),
                },
                next_chars,
                seg,
            ));
        }
    }
    if let Some((p, _, _)) = current {
        out.push(p);
    }
    out
}

fn end_of_sentence(text: &str) -> bool {
    let text = text
        .trim_end()
        .trim_end_matches(['"', '\'', '”', '’', ')', '）', '】', '」', '』']);
    if let Some(prefix) = text.strip_suffix('.') {
        let last = prefix.split_whitespace().next_back().unwrap_or_default();
        if matches!(
            last.to_ascii_lowercase().as_str(),
            "dr" | "mr" | "mrs" | "ms" | "prof" | "st" | "vs" | "jr" | "sr"
        ) || (!last.is_empty()
            && last
                .split('.')
                .all(|s| s.len() == 1 && s.as_bytes()[0].is_ascii_alphabetic()))
        {
            return false;
        }
    }
    ends_with_sentence_punctuation(text)
}

fn source_paragraphs(
    segs: &[Segment],
    chapters: &BTreeSet<usize>,
    layout: &SourceLayout,
) -> Vec<Paragraph> {
    let mut out = Vec::new();
    let mut first = 0;
    while first < segs.len() {
        let span = layout.segment_spans[first];
        let source = &layout.parts[span.part];
        let mut last = first;
        let mut chars = source[span.start_byte..span.end_byte].chars().count();
        let mut preferred = None;
        let mut length_limited = false;
        while last + 1 < segs.len() {
            let here = layout.segment_spans[last];
            let next = layout.segment_spans[last + 1];
            if here.part != next.part
                || hard_paragraph_boundary(&segs[last], &segs[last + 1], chapters)
            {
                break;
            }
            if (SOFT_SPLIT_CHARS - BOUNDARY_WINDOW_CHARS..=SOFT_SPLIT_CHARS + BOUNDARY_WINDOW_CHARS)
                .contains(&chars)
            {
                let sentence = end_of_sentence(&source[here.start_byte..here.end_byte]);
                let pause = segs[last + 1].start - segs[last].end >= 0.75;
                if sentence || pause {
                    let rank = (!sentence, chars.abs_diff(SOFT_SPLIT_CHARS), last);
                    if preferred.is_none_or(|previous| rank < previous) {
                        preferred = Some(rank);
                    }
                }
            }
            let after = chars + source[here.end_byte..next.end_byte].chars().count();
            if after > HARD_SPLIT_CHARS {
                length_limited = true;
                break;
            }
            chars = after;
            last += 1;
        }
        if (length_limited || chars > SOFT_SPLIT_CHARS + BOUNDARY_WINDOW_CHARS)
            && let Some((_, _, boundary)) = preferred
        {
            last = boundary;
        }
        let text = &source[span.start_byte..layout.segment_spans[last].end_byte];
        out.push(Paragraph {
            first_id: segs[first].id,
            last_id: segs[last].id,
            start: segs[first].start,
            end: segs[first..=last].iter().map(|s| s.end).fold(0., f64::max),
            text: text.trim().replace("\r\n", " ").replace(['\r', '\n'], " "),
        });
        first = last + 1;
    }
    out
}
pub fn fingerprint(segs: &[Segment]) -> Result<String> {
    Ok(format!(
        "blake3:{}",
        crate::store::hash(&serde_json::to_vec(segs)?)
    ))
}
pub fn time(t: f64, decimal: char) -> String {
    let ms = (t * 1000.).round() as u64;
    format!(
        "{:02}:{:02}:{:02}{decimal}{:03}",
        ms / 3_600_000,
        ms / 60000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}
pub fn short_time(t: f64) -> String {
    let secs = (t * 1000.).round() as u64 / 1000;
    format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}
fn single_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
}
fn id_range(first: usize, last: usize) -> String {
    if first == last {
        format!("S{first:05}")
    } else {
        format!("S{first:05}–S{last:05}")
    }
}
fn segments_summary(count: usize) -> String {
    if count == 0 {
        "0 (none)".into()
    } else {
        format!("{count} ({})", id_range(1, count))
    }
}
pub(crate) fn public_source(m: &Metadata) -> String {
    if m.extractor_key == "LocalAudio" {
        return "(uploaded audio)".into();
    }
    if crate::url_norm::has_userinfo(&m.webpage_url) {
        return "(private URL omitted)".into();
    }
    let Ok(norm) = crate::url_norm::canonicalize_url(&m.webpage_url) else {
        return "(private URL omitted)".into();
    };
    if crate::url_norm::has_userinfo(&norm.canonical) {
        return "(private URL omitted)".into();
    }
    norm.canonical
}
const ESCAPED_CHARS: &str = "\\`*_{}[]<>#!|~";

pub(crate) fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if ESCAPED_CHARS.contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}
pub(crate) fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\'
            && let Some(&next) = chars.peek()
            && ESCAPED_CHARS.contains(next)
        {
            out.push(next);
            chars.next();
        } else {
            out.push(c);
        }
    }
    out
}
pub fn label(s: &Segment) -> String {
    format!("S{:05} [{}]", s.id, time(s.start, '.'))
}
#[derive(Clone, Debug, PartialEq)]
struct ChapterEntry {
    start_time: f64,
    title: String,
    range: Option<(usize, usize)>,
}
fn chapter_entries(meta: &Metadata, duration: f64, segs: &[Segment]) -> Vec<ChapterEntry> {
    let Some(raw) = meta.chapters.as_deref() else {
        return Vec::new();
    };
    let mut valid: Vec<(f64, Option<f64>, String)> = raw
        .iter()
        .filter_map(|c| {
            if !c.start_time.is_finite() || c.start_time < 0.0 {
                return None;
            }
            let title = single_line(c.title.as_deref()?).trim().to_owned();
            if title.is_empty() {
                return None;
            }
            let start_time = if c.start_time == 0.0 {
                0.0
            } else {
                c.start_time
            };
            let end_time = c
                .end_time
                .filter(|end| end.is_finite() && *end > start_time);
            Some((start_time, end_time, title))
        })
        .collect();
    valid.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut deduped: Vec<(f64, Option<f64>, String)> = Vec::with_capacity(valid.len());
    for entry in valid {
        if let Some(prev) = deduped.last_mut()
            && prev.0 == entry.0
            && prev.2 == entry.2
        {
            prev.1 = match (prev.1, entry.1) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) | (None, Some(a)) => Some(a),
                (None, None) => None,
            };
            continue;
        }
        deduped.push(entry);
    }
    let last_idx = deduped.len().saturating_sub(1);
    deduped
        .iter()
        .enumerate()
        .map(|(i, (lo, end_time, title))| {
            let is_last = i == last_idx;
            let hi = match deduped.get(i + 1) {
                Some(next) => match end_time {
                    Some(end) => end.min(next.0),
                    None => next.0,
                },
                None => match end_time {
                    Some(end) if duration.is_finite() && *end >= duration => f64::INFINITY,
                    Some(end) => *end,
                    None => f64::INFINITY,
                },
            };
            let mut range: Option<(usize, usize)> = None;
            for s in segs {
                let in_chapter =
                    s.start >= *lo && if is_last { s.start <= hi } else { s.start < hi };
                if in_chapter {
                    range = Some(match range {
                        Some((first, last)) => (first.min(s.id), last.max(s.id)),
                        None => (s.id, s.id),
                    });
                }
            }
            ChapterEntry {
                start_time: *lo,
                title: title.clone(),
                range,
            }
        })
        .collect()
}
fn chapter_boundaries(chapters: &[ChapterEntry], seg_count: usize) -> BTreeSet<usize> {
    let mut boundaries = BTreeSet::new();
    for ch in chapters {
        if let Some((first, last)) = ch.range {
            boundaries.insert(first);
            if last < seg_count {
                boundaries.insert(last + 1);
            }
        }
    }
    boundaries
}
#[cfg(test)]
pub(crate) fn document(
    meta: &Metadata,
    info: &Provenance<'_>,
    view: View,
    segs: &[Segment],
) -> Result<Document> {
    document_with_source(meta, info, view, segs, None)
}

pub(crate) fn document_with_source(
    meta: &Metadata,
    info: &Provenance<'_>,
    view: View,
    segs: &[Segment],
    layout: Option<&SourceLayout>,
) -> Result<Document> {
    ensure!(
        is_valid_fingerprint(info.asr_fingerprint),
        "invalid ASR fingerprint"
    );
    let asr_fp = info.asr_fingerprint;
    let seg_fp = fingerprint(segs)?;
    let episode = single_line(info.episode);
    let revision = single_line(info.revision);
    let summary = segments_summary(segs.len());
    let expected_title = single_line(&meta.title);
    let expected_source = single_line(&public_source(meta));
    let expected_publisher = single_line(meta.uploader.as_deref().unwrap_or("unknown"));
    let expected_published = single_line(meta.upload_date.as_deref().unwrap_or("unknown"));
    let expected_duration = if view == View::Compact {
        String::new()
    } else {
        time(info.duration, '.')
    };
    let duration = duration_line(&expected_duration);
    let expected_asr = format!("ElevenLabs / {}", single_line(info.model));
    let header = format!(
        "Source: {expected_source}\nEpisode: {episode}\nPublisher: {expected_publisher}\nPublished: {expected_published}\n{duration}ASR: {expected_asr}\nASR revision: {revision}\nASR fingerprint: {asr_fp}\nSchema: {}\nSegments: {summary}\nSegments fingerprint: {seg_fp}",
        view.schema(),
    );
    let footer = format!(
        "END OF TRANSCRIPT | Episode: {episode} | Revision: {revision} | ASR fingerprint: {asr_fp} | Schema: {} | Segments: {summary} | Segments fingerprint: {seg_fp}",
        view.schema(),
    );
    let chapters = chapter_entries(meta, info.duration, segs);
    let chapter_breaks = chapter_boundaries(&chapters, segs.len());
    let mut blocks = vec![("paragraph", header.clone())];
    let mut markdown = format!(
        "# {}\n\n{}\n\n",
        escape(&expected_title),
        header.lines().map(escape).collect::<Vec<_>>().join("  \n")
    );
    if !chapters.is_empty() {
        blocks.push(("heading_2", "Chapters".into()));
        markdown.push_str("## Chapters\n\n");
        let mut current = String::new();
        let mut current_chars = 0usize;
        for ch in &chapters {
            let prefix = if view == View::Compact {
                String::new()
            } else {
                format!("{} ", short_time(ch.start_time))
            };
            let (plain_line, md_line) = match ch.range {
                Some((first, last)) => {
                    let range = id_range(first, last);
                    (
                        format!("- {prefix}{} ({range})", ch.title),
                        format!("- {prefix}{} ({range})", escape(&ch.title)),
                    )
                }
                None => (
                    format!("- {prefix}{}", ch.title),
                    format!("- {prefix}{}", escape(&ch.title)),
                ),
            };
            markdown.push_str(&md_line);
            markdown.push('\n');
            let line_chars = plain_line.chars().count();
            if !current.is_empty() && current_chars + 1 + line_chars > HARD_SPLIT_CHARS {
                blocks.push(("paragraph", std::mem::take(&mut current)));
                current_chars = 0;
            }
            if !current.is_empty() {
                current.push('\n');
                current_chars += 1;
            }
            current.push_str(&plain_line);
            current_chars += line_chars;
        }
        if !current.is_empty() {
            blocks.push(("paragraph", current));
        }
        markdown.push('\n');
    }
    blocks.push(("heading_2", "Full transcript".into()));
    markdown.push_str("## Full transcript\n\n");
    let mut compact_entries = Vec::new();
    match view {
        View::Compact | View::Timestamped => {
            let paragraphs = match (view, layout) {
                (View::Compact, Some(layout)) => source_paragraphs(segs, &chapter_breaks, layout),
                _ => paragraphs(segs, &chapter_breaks),
            };
            for p in paragraphs {
                let ts = if view == View::Compact {
                    String::new()
                } else {
                    short_time(p.start)
                };
                let locator = compact_locator(&ts, p.first_id, p.last_id);
                blocks.push(("paragraph", format!("{locator}\n{}", p.text)));
                markdown.push_str(&format!("**{locator}**\n\n{}\n\n", escape(&p.text)));
                compact_entries.push(ParsedEntry {
                    start: ts,
                    first_id: p.first_id,
                    last_id: p.last_id,
                    text: p.text,
                });
            }
        }
        View::Granular => {
            for s in segs {
                let loc = label(s);
                let body = s.text.trim();
                blocks.push(("paragraph", format!("{loc}\n{body}")));
                markdown.push_str(&format!("**{}**\n\n{}\n\n", escape(&loc), escape(body)));
            }
        }
    }
    blocks.push(("paragraph", footer));
    markdown.push_str(&format!(
        "END OF TRANSCRIPT | Episode: {} | Revision: {} | ASR fingerprint: {asr_fp} | Schema: {} | Segments: {summary} | Segments fingerprint: {seg_fp}\n",
        escape(&episode),
        escape(&revision),
        view.schema(),
    ));
    let refs: Vec<(&str, &str)> = blocks.iter().map(|(k, v)| (*k, v.as_str())).collect();
    verify_blocks(&refs, &episode, &revision, asr_fp, &seg_fp)?;
    if view != View::Granular {
        let parsed = parse_canonical_markdown(&markdown, &episode, &revision, asr_fp, &seg_fp)?;
        ensure!(
            parsed.title == expected_title
                && parsed.source == expected_source
                && parsed.episode == episode
                && parsed.publisher == expected_publisher
                && parsed.published == expected_published
                && parsed.duration == expected_duration
                && parsed.asr == expected_asr
                && parsed.revision == revision
                && parsed.asr_fingerprint == asr_fp
                && parsed.segments_fingerprint == seg_fp
                && parsed.segment_count == segs.len()
                && parsed.entries == compact_entries,
            "canonical Markdown round-trip verification failed"
        );
    }
    Ok(Document {
        view,
        asr_fingerprint: asr_fp.to_owned(),
        segments_fingerprint: seg_fp,
        markdown,
        blocks,
    })
}
fn parse_short_time_secs(s: &str) -> Option<u64> {
    let mut parts = s.split(':');
    let (Some(h), Some(m), Some(sec), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    if h.len() < 2
        || !h.bytes().all(|b| b.is_ascii_digit())
        || m.len() != 2
        || !m.bytes().all(|b| b.is_ascii_digit())
        || sec.len() != 2
        || !sec.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let h: u64 = h.parse().ok()?;
    let m: u64 = m.parse().ok()?;
    let sec: u64 = sec.parse().ok()?;
    if m >= 60 || sec >= 60 {
        return None;
    }
    h.checked_mul(3600)?.checked_add(m * 60 + sec)
}
fn is_valid_short_time(s: &str) -> bool {
    parse_short_time_secs(s).is_some()
}
fn is_valid_full_time(s: &str) -> bool {
    let Some((hms, ms)) = s.split_once('.') else {
        return false;
    };
    is_valid_short_time(hms) && ms.len() == 3 && ms.bytes().all(|b| b.is_ascii_digit())
}
fn is_valid_fingerprint(s: &str) -> bool {
    let Some(hex) = s.strip_prefix("blake3:") else {
        return false;
    };
    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
pub(crate) fn parse_segment_id(s: &str) -> Result<usize> {
    let digits = s
        .strip_prefix('S')
        .with_context(|| format!("invalid segment ID {s}"))?;
    ensure!(
        digits.len() >= 5 && digits.bytes().all(|b| b.is_ascii_digit()),
        "invalid segment ID {s}"
    );
    let id: usize = digits
        .parse()
        .with_context(|| format!("invalid segment ID {s}"))?;
    ensure!(
        id >= 1 && format!("S{id:05}") == s,
        "non-canonical segment ID {s}"
    );
    Ok(id)
}
fn parse_id_range(s: &str) -> Result<(usize, usize)> {
    if let Some((a, b)) = s.split_once('–') {
        let first = parse_segment_id(a)?;
        let last = parse_segment_id(b)?;
        ensure!(first < last, "invalid segment range {s}");
        Ok((first, last))
    } else {
        let id = parse_segment_id(s)?;
        Ok((id, id))
    }
}
fn parse_segments_summary(s: &str) -> Result<usize> {
    let (count_str, rest) = s
        .split_once(" (")
        .with_context(|| format!("invalid segments summary {s}"))?;
    let range_str = rest
        .strip_suffix(')')
        .with_context(|| format!("invalid segments summary {s}"))?;
    let count: usize = count_str
        .parse()
        .with_context(|| format!("invalid segment count in {s}"))?;
    if count == 0 {
        ensure!(range_str == "none", "expected 0 (none) for empty segments");
    } else {
        let (first, last) = parse_id_range(range_str)?;
        ensure!(
            first == 1 && last == count,
            "segment summary range {range_str} disagrees with count {count}"
        );
    }
    Ok(count)
}
fn looks_like_segment_ref(s: &str) -> bool {
    let is_s_digits = |t: &str, min_len: usize| {
        t.strip_prefix('S')
            .is_some_and(|d| d.len() >= min_len && d.bytes().all(|b| b.is_ascii_digit()))
    };
    if let Some((a, b)) = s.split_once('–') {
        is_s_digits(a, 5) || is_s_digits(b, 5) || (is_s_digits(a, 1) && is_s_digits(b, 1))
    } else if let Some((a, b)) = s.split_once('-') {
        is_s_digits(a, 5) || is_s_digits(b, 5)
    } else {
        is_s_digits(s, 5)
    }
}
fn verify_chapter_line(
    line: &str,
    expected_count: usize,
    prev_ts: &mut Option<u64>,
    timestamped: bool,
) -> Result<()> {
    ensure!(!line.contains('\r'), "malformed chapter line: {line}");
    let body = line
        .strip_prefix("- ")
        .with_context(|| format!("malformed chapter line: {line}"))?;
    let rest = if timestamped {
        let (ts_str, rest) = body
            .split_once(' ')
            .with_context(|| format!("malformed chapter line: {line}"))?;
        let secs = parse_short_time_secs(ts_str)
            .with_context(|| format!("invalid chapter timestamp in line: {line}"))?;
        if let Some(prev) = *prev_ts {
            ensure!(
                secs >= prev,
                "chapter timestamps are not non-decreasing: {line}"
            );
        }
        *prev_ts = Some(secs);
        rest
    } else {
        body
    };
    ensure!(
        !rest.is_empty() && rest.trim() == rest,
        "malformed chapter title in line: {line}"
    );
    let title = if let Some(inner) = rest.strip_suffix(')') {
        if let Some((before, ref_str)) = inner.rsplit_once(" (") {
            if looks_like_segment_ref(ref_str) {
                let (_, last) = parse_id_range(ref_str)?;
                ensure!(
                    last <= expected_count,
                    "chapter segment S{last:05} exceeds declared count {expected_count}"
                );
                before
            } else {
                rest
            }
        } else if let Some(ref_str) = inner.strip_prefix('(')
            && looks_like_segment_ref(ref_str)
        {
            bail!("chapter line missing title: {line}");
        } else {
            rest
        }
    } else {
        rest
    };
    ensure!(
        !title.trim().is_empty(),
        "chapter line has empty title: {line}"
    );
    Ok(())
}
pub fn verify_blocks(
    blocks: &[(&str, &str)],
    expected_episode: &str,
    expected_revision: &str,
    expected_asr_fingerprint: &str,
    expected_segments_fingerprint: &str,
) -> Result<usize> {
    verify_blocks_inner(
        blocks,
        expected_episode,
        expected_revision,
        Some(expected_asr_fingerprint),
        expected_segments_fingerprint,
        SchemaVersion::V2,
    )
}
fn verify_blocks_inner(
    blocks: &[(&str, &str)],
    expected_episode: &str,
    expected_revision: &str,
    expected_asr_fingerprint: Option<&str>,
    expected_segments_fingerprint: &str,
    expected_version: SchemaVersion,
) -> Result<usize> {
    if let Some(asr_fp) = expected_asr_fingerprint {
        ensure!(
            is_valid_fingerprint(asr_fp),
            "invalid expected ASR fingerprint"
        );
    }
    ensure!(
        is_valid_fingerprint(expected_segments_fingerprint),
        "invalid expected segments fingerprint"
    );
    ensure!(
        blocks.len() >= 3,
        "incomplete transcript blocks: expected header, heading, and terminal marker"
    );
    ensure!(
        blocks[0].0 == "paragraph",
        "provenance header must be a paragraph block"
    );
    let mut fields = BTreeMap::new();
    let mut multipart_notice = false;
    for line in blocks[0].1.lines() {
        if line == "Speaker IDs are local to each numbered part." {
            ensure!(!multipart_notice, "duplicate multipart speaker notice");
            multipart_notice = true;
            continue;
        }
        let (k, v) = line
            .split_once(": ")
            .with_context(|| format!("malformed provenance header line: {line}"))?;
        ensure!(
            fields.insert(k, v).is_none(),
            "duplicate provenance header field {k}"
        );
    }
    let field = |name: &str| -> Result<&str> {
        fields
            .get(name)
            .copied()
            .with_context(|| format!("missing provenance header field {name}"))
    };
    let schema_str = field("Schema")?;
    let (header_view, header_version) =
        parse_schema(schema_str).context("unknown Schema in provenance header")?;
    if (header_version == SchemaVersion::V1) != (expected_version == SchemaVersion::V1) {
        if header_version == SchemaVersion::V1 {
            bail!(
                "legacy schema {schema_str} contains speaker labels; re-render as {}",
                header_view.schema()
            );
        }
        bail!("unexpected modern schema {schema_str} in legacy check");
    }
    let timestamped = header_version != SchemaVersion::V3;
    ensure!(!field("Source")?.is_empty(), "empty Source in header");
    ensure!(
        field("Episode")? == expected_episode,
        "provenance header episode mismatch"
    );
    let _ = field("Publisher")?;
    let _ = field("Published")?;
    if timestamped {
        ensure!(
            is_valid_full_time(field("Duration")?),
            "invalid Duration in header"
        );
    } else {
        ensure!(
            !fields.contains_key("Duration"),
            "unexpected Duration in compact provenance header"
        );
    }
    ensure!(
        field("ASR")?.starts_with("ElevenLabs / "),
        "invalid ASR in header"
    );
    ensure!(
        field("ASR revision")? == expected_revision,
        "provenance header revision mismatch"
    );
    let expected_count = parse_segments_summary(field("Segments")?)?;
    match header_version {
        SchemaVersion::V2 | SchemaVersion::V3 => {
            ensure!(
                !multipart_notice,
                "unexpected speaker notice in v2 provenance header"
            );
            if fields.contains_key("Source fingerprint")
                && !fields.contains_key("ASR fingerprint")
                && !fields.contains_key("Segments fingerprint")
            {
                bail!(
                    "legacy provenance header uses Source fingerprint without ASR fingerprint; re-render from cached ASR"
                );
            }
            let expected_asr_fp =
                expected_asr_fingerprint.context("missing expected ASR fingerprint")?;
            let header_asr_fp = field("ASR fingerprint")?;
            ensure!(
                is_valid_fingerprint(header_asr_fp) && header_asr_fp == expected_asr_fp,
                "provenance header ASR fingerprint mismatch"
            );
            let header_seg_fp = field("Segments fingerprint")?;
            ensure!(
                is_valid_fingerprint(header_seg_fp)
                    && header_seg_fp == expected_segments_fingerprint,
                "provenance header segments fingerprint mismatch"
            );
            ensure!(
                fields.len() == 10 + usize::from(timestamped),
                "unexpected provenance header fields"
            );
        }
        SchemaVersion::V1 => {
            let header_fp = field("Source fingerprint")?;
            ensure!(
                is_valid_fingerprint(header_fp) && header_fp == expected_segments_fingerprint,
                "provenance header fingerprint mismatch"
            );
            let mut expected_fields = 10usize;
            if let Some(mapping_fp) = fields.get("Speaker mapping").copied() {
                ensure!(
                    is_valid_fingerprint(mapping_fp),
                    "invalid Speaker mapping fingerprint in header"
                );
                expected_fields += 1;
            }
            ensure!(
                fields.len() == expected_fields,
                "unexpected provenance header fields"
            );
        }
    }

    let mut pos = 1usize;
    if blocks.get(pos) == Some(&("heading_2", "Chapters")) {
        pos += 1;
        let chapter_start = pos;
        let mut prev_ts = None;
        while pos < blocks.len() - 1 && blocks[pos] != ("heading_2", "Full transcript") {
            let (kind, text) = blocks[pos];
            ensure!(
                kind == "paragraph",
                "chapter block {} must be a paragraph block",
                pos - chapter_start + 1
            );
            for line in text.split('\n') {
                verify_chapter_line(line, expected_count, &mut prev_ts, timestamped)?;
            }
            pos += 1;
        }
        ensure!(pos > chapter_start, "Chapters section has no chapter lines");
    }
    ensure!(
        blocks.get(pos) == Some(&("heading_2", "Full transcript")),
        "missing Full transcript heading block"
    );

    let (tail_kind, tail_text) = *blocks.last().unwrap();
    ensure!(
        tail_kind == "paragraph" && !tail_text.contains('\n'),
        "missing or malformed terminal completeness marker"
    );
    let parts: Vec<_> = tail_text.split(" | ").collect();
    match header_version {
        SchemaVersion::V2 | SchemaVersion::V3 => {
            ensure!(
                parts.len() == 7 && parts[0] == "END OF TRANSCRIPT",
                "missing or malformed END OF TRANSCRIPT marker"
            );
            ensure!(
                parts[1].strip_prefix("Episode: ") == Some(expected_episode),
                "terminal marker episode mismatch"
            );
            ensure!(
                parts[2].strip_prefix("Revision: ") == Some(expected_revision),
                "terminal marker revision mismatch"
            );
            let expected_asr_fp =
                expected_asr_fingerprint.context("missing expected ASR fingerprint")?;
            let tail_asr_fp = parts[3]
                .strip_prefix("ASR fingerprint: ")
                .context("missing ASR fingerprint in terminal marker")?;
            ensure!(
                is_valid_fingerprint(tail_asr_fp) && tail_asr_fp == expected_asr_fp,
                "terminal marker ASR fingerprint mismatch"
            );
            let (tail_view, tail_version) = parts[4]
                .strip_prefix("Schema: ")
                .and_then(parse_schema)
                .context("unknown schema in terminal marker")?;
            ensure!(
                tail_view == header_view && tail_version == header_version,
                "terminal marker schema differs from provenance header"
            );
            let tail_count = parse_segments_summary(
                parts[5]
                    .strip_prefix("Segments: ")
                    .context("missing Segments in terminal marker")?,
            )?;
            ensure!(
                tail_count == expected_count,
                "terminal marker segment count differs from provenance header"
            );
            let tail_seg_fp = parts[6]
                .strip_prefix("Segments fingerprint: ")
                .context("missing Segments fingerprint in terminal marker")?;
            ensure!(
                is_valid_fingerprint(tail_seg_fp) && tail_seg_fp == expected_segments_fingerprint,
                "terminal marker segments fingerprint mismatch"
            );
        }
        SchemaVersion::V1 => {
            ensure!(
                parts.len() == 6 && parts[0] == "END OF TRANSCRIPT",
                "missing or malformed END OF TRANSCRIPT marker"
            );
            ensure!(
                parts[1].strip_prefix("Episode: ") == Some(expected_episode),
                "terminal marker episode mismatch"
            );
            ensure!(
                parts[2].strip_prefix("Revision: ") == Some(expected_revision),
                "terminal marker revision mismatch"
            );
            let (tail_view, tail_version) = parts[3]
                .strip_prefix("Schema: ")
                .and_then(parse_schema)
                .context("unknown schema in terminal marker")?;
            ensure!(
                tail_view == header_view && tail_version == header_version,
                "terminal marker schema differs from provenance header"
            );
            let tail_count = parse_segments_summary(
                parts[4]
                    .strip_prefix("Segments: ")
                    .context("missing Segments in terminal marker")?,
            )?;
            ensure!(
                tail_count == expected_count,
                "terminal marker segment count differs from provenance header"
            );
            let tail_fp = parts[5]
                .strip_prefix("Source fingerprint: ")
                .context("missing Source fingerprint in terminal marker")?;
            ensure!(
                is_valid_fingerprint(tail_fp) && tail_fp == expected_segments_fingerprint,
                "terminal marker fingerprint mismatch"
            );
        }
    }

    let entries = &blocks[pos + 1..blocks.len() - 1];
    if expected_count == 0 {
        ensure!(
            entries.is_empty(),
            "unexpected transcript entries for empty episode"
        );
        return Ok(0);
    }
    let mut next_id = 1usize;
    for (idx, (kind, text)) in entries.iter().enumerate() {
        ensure!(
            *kind == "paragraph",
            "transcript entry {} must be a paragraph block",
            idx + 1
        );
        let (locator, body) = text
            .split_once('\n')
            .with_context(|| format!("transcript entry {} missing body text", idx + 1))?;
        ensure!(
            !body.trim().is_empty(),
            "transcript entry {} has empty body",
            idx + 1
        );
        let (first, last) = match (header_view, header_version) {
            (View::Compact, SchemaVersion::V3) => parse_id_range(locator)?,
            (View::Timestamped, SchemaVersion::V2) => {
                let (ts, range_str) = locator
                    .split_once(" | ")
                    .with_context(|| format!("invalid compact locator in entry {}", idx + 1))?;
                ensure!(
                    !range_str.contains(" | "),
                    "speaker label not allowed in compact-v2 locator in entry {}",
                    idx + 1
                );
                ensure!(
                    is_valid_short_time(ts),
                    "invalid compact locator in entry {}",
                    idx + 1
                );
                parse_id_range(range_str)?
            }
            (View::Granular, SchemaVersion::V2) => {
                let (id_str, rest) = locator
                    .split_once(" [")
                    .with_context(|| format!("invalid granular locator in entry {}", idx + 1))?;
                let ts = rest.strip_suffix(']').with_context(|| {
                    format!(
                        "speaker label or trailing text not allowed in granular-v2 locator in entry {}",
                        idx + 1
                    )
                })?;
                ensure!(
                    is_valid_full_time(ts),
                    "invalid granular locator in entry {}",
                    idx + 1
                );
                let id = parse_segment_id(id_str)?;
                (id, id)
            }
            (View::Compact, SchemaVersion::V1) => {
                let (ts, rest) = locator
                    .split_once(" | ")
                    .with_context(|| format!("invalid compact locator in entry {}", idx + 1))?;
                let (speaker, range_str) = rest
                    .rsplit_once(" | ")
                    .with_context(|| format!("invalid compact locator in entry {}", idx + 1))?;
                ensure!(
                    is_valid_short_time(ts) && !speaker.is_empty(),
                    "invalid compact locator in entry {}",
                    idx + 1
                );
                parse_id_range(range_str)?
            }
            (View::Granular, SchemaVersion::V1) => {
                let (id_str, rest) = locator
                    .split_once(" [")
                    .with_context(|| format!("invalid granular locator in entry {}", idx + 1))?;
                let (ts, speaker) = rest
                    .split_once("] ")
                    .with_context(|| format!("invalid granular locator in entry {}", idx + 1))?;
                ensure!(
                    is_valid_full_time(ts) && !speaker.is_empty(),
                    "invalid granular locator in entry {}",
                    idx + 1
                );
                let id = parse_segment_id(id_str)?;
                (id, id)
            }
            _ => bail!("invalid transcript view and schema version"),
        };
        ensure!(
            first == next_id,
            "expected segment S{next_id:05} in entry {}, found S{first:05}",
            idx + 1
        );
        ensure!(
            last <= expected_count,
            "segment S{last:05} exceeds declared count {expected_count}"
        );
        next_id = last + 1;
    }
    let covered = next_id - 1;
    ensure!(
        covered == expected_count,
        "incomplete transcript: covered {covered} of {expected_count} segments"
    );
    Ok(covered)
}
fn split_markdown_blocks(md: &str) -> Result<Vec<String>> {
    ensure!(
        !md.contains('\r'),
        "carriage return not allowed in Markdown"
    );
    let mut blocks = Vec::new();
    let mut current = Vec::new();
    for line in md.split('\n') {
        if line.is_empty() {
            if !current.is_empty() {
                blocks.push(current.join("\n"));
                current.clear();
            }
        } else {
            current.push(line);
        }
    }
    if !current.is_empty() {
        blocks.push(current.join("\n"));
    }
    Ok(blocks)
}
fn parse_markdown_title(block: &str) -> Result<String> {
    ensure!(
        !block.contains('\n'),
        "Markdown title must be a single line"
    );
    let raw = block
        .strip_prefix("# ")
        .context("Markdown document missing '# ' title")?;
    Ok(unescape(raw))
}
fn unescape_header_block(block: &str) -> String {
    block
        .split('\n')
        .map(|line| unescape(line.strip_suffix("  ").unwrap_or(line)))
        .collect::<Vec<_>>()
        .join("\n")
}
fn parse_header_fields(plain_header: &str) -> Result<BTreeMap<&str, &str>> {
    let mut fields = BTreeMap::new();
    for line in plain_header.lines() {
        let (k, v) = line
            .split_once(": ")
            .with_context(|| format!("malformed provenance header line: {line}"))?;
        ensure!(
            fields.insert(k, v).is_none(),
            "duplicate provenance header field {k}"
        );
    }
    Ok(fields)
}
fn unescape_pipe_record(raw: &str) -> Result<String> {
    ensure!(!raw.contains('\n'), "terminal marker must be a single line");
    let mut out = Vec::new();
    for (idx, part) in raw.split(" | ").enumerate() {
        if idx == 0 {
            out.push(part.to_owned());
        } else {
            let (k, v) = part
                .split_once(": ")
                .with_context(|| format!("malformed terminal marker field: {part}"))?;
            out.push(format!("{k}: {}", unescape(v)));
        }
    }
    Ok(out.join(" | "))
}
fn duration_line(duration: &str) -> String {
    if duration.is_empty() {
        String::new()
    } else {
        format!("Duration: {duration}\n")
    }
}
fn verified_duration<'a>(fields: &BTreeMap<&str, &'a str>, timestamped: bool) -> Result<&'a str> {
    match fields.get("Duration").copied() {
        Some(duration) if timestamped && is_valid_full_time(duration) => Ok(duration),
        None if !timestamped => Ok(""),
        _ => bail!("invalid Duration in provenance header"),
    }
}
fn compact_locator(ts: &str, first: usize, last: usize) -> String {
    let range = id_range(first, last);
    if ts.is_empty() {
        range
    } else {
        format!("{ts} | {range}")
    }
}
fn parse_bold_compact_locator(raw: &str, timestamped: bool) -> Result<(&str, usize, usize)> {
    ensure!(!raw.contains('\n'), "compact locator must be a single line");
    let inner = raw
        .strip_prefix("**")
        .and_then(|s| s.strip_suffix("**"))
        .with_context(|| format!("expected bold compact locator, got: {raw}"))?;
    let (ts, range_str) = if timestamped {
        let (ts, range_str) = inner
            .split_once(" | ")
            .with_context(|| format!("invalid compact locator: {inner}"))?;
        ensure!(
            is_valid_short_time(ts),
            "invalid timestamp in compact locator: {inner}"
        );
        (ts, range_str)
    } else {
        ("", inner)
    };
    ensure!(
        !range_str.contains(" | "),
        "speaker label not allowed in compact locator: {inner}"
    );
    let (first_id, last_id) = parse_id_range(range_str)?;
    Ok((ts, first_id, last_id))
}
/// Recognize the previous writer's complete compact document before replaying trusted ASR.
pub(crate) fn legacy_compact(md: &str, episode: &str, revision: &str, fp: &str) -> Result<bool> {
    if !md
        .split("\n\n")
        .nth(1)
        .is_some_and(|header| header.lines().any(|l| l.trim_end() == "Schema: compact-v1"))
    {
        return Ok(false);
    }
    let chunks = split_markdown_blocks(md)?;
    parse_markdown_title(&chunks[0])?;
    let mut blocks = vec![("paragraph", unescape_header_block(&chunks[1]))];
    let mut iter = chunks[2..].iter().peekable();
    if iter.next_if(|s| s.as_str() == "## Chapters").is_some() {
        blocks.push(("heading_2", "Chapters".into()));
        while let Some(ch) = iter.next_if(|s| s.as_str() != "## Full transcript") {
            blocks.push(("paragraph", unescape(ch)));
        }
    }
    ensure!(
        iter.next().is_some_and(|s| s == "## Full transcript"),
        "missing legacy transcript heading"
    );
    blocks.push(("heading_2", "Full transcript".into()));
    let tail = iter.next_back().context("missing legacy transcript tail")?;
    while let Some(loc) = iter.next() {
        let loc = loc
            .strip_prefix("**")
            .and_then(|s| s.strip_suffix("**"))
            .context("invalid legacy locator")?;
        let body = iter.next().context("missing legacy transcript body")?;
        blocks.push((
            "paragraph",
            format!("{}\n{}", unescape(loc), unescape(body)),
        ));
    }
    blocks.push(("paragraph", unescape_pipe_record(tail)?));
    let refs = blocks
        .iter()
        .map(|(k, v)| (*k, v.as_str()))
        .collect::<Vec<_>>();
    verify_blocks_inner(&refs, episode, revision, None, fp, SchemaVersion::V1)?;
    Ok(true)
}

pub(crate) fn legacy_translation(md: &str, doc: &ParsedDocument, lang: &str) -> Result<bool> {
    let Some((title, rest)) = md.split_once("\n\n") else {
        return Ok(false);
    };
    let Some((byline, body)) = rest.split_once("\n\n") else {
        return Ok(false);
    };
    let Some(source) = byline.strip_suffix(&format!(" · hymt ({lang})")) else {
        return Ok(false);
    };
    parse_markdown_title(title)?;
    let source = unescape(source);
    ensure!(
        source == doc.source
            || crate::url_norm::canonicalize_url(&source)
                .is_ok_and(|url| url.canonical == doc.source)
            || doc
                .source
                .split_once('?')
                .is_some_and(|(bare, _)| bare == source),
        "legacy translation source mismatch"
    );
    let mut next = 1;
    let mut has_text = false;
    for block in body.trim_end().split("\n\n").filter(|s| !s.is_empty()) {
        if let Some(loc) = block.strip_prefix("**").and_then(|s| s.strip_suffix("**")) {
            ensure!(next == 1 || has_text, "missing legacy translation body");
            let (range, rest) = loc
                .split_once(" [")
                .context("invalid legacy translation locator")?;
            let (time, speaker) = rest
                .split_once(']')
                .context("invalid legacy translation timestamp")?;
            let (first, last) = parse_id_range(range)?;
            ensure!(
                is_valid_full_time(time)
                    && (speaker.is_empty() || speaker.starts_with(' '))
                    && first == next
                    && last <= doc.segment_count,
                "invalid legacy translation range"
            );
            next = last + 1;
            has_text = false;
        } else {
            ensure!(
                next > 1 && !block.trim().is_empty(),
                "invalid legacy translation body"
            );
            has_text = true;
        }
    }
    ensure!(
        next - 1 == doc.segment_count && (has_text || doc.segment_count == 0),
        "incomplete legacy translation"
    );
    Ok(true)
}
pub fn parse_canonical_markdown(
    md: &str,
    expected_episode: &str,
    expected_revision: &str,
    expected_asr_fp: &str,
    expected_segments_fp: &str,
) -> Result<ParsedDocument> {
    let chunks = split_markdown_blocks(md)?;
    ensure!(
        chunks.len() >= 4,
        "incomplete canonical Markdown: expected title, header, heading, and terminal marker"
    );
    let title = parse_markdown_title(&chunks[0])?;
    let header_plain = unescape_header_block(&chunks[1]);
    let schema_line = header_plain
        .lines()
        .find_map(|l| l.strip_prefix("Schema: "))
        .context("missing Schema in canonical Markdown provenance header")?;
    let timestamped = match parse_schema(schema_line) {
        Some((View::Compact, SchemaVersion::V3)) => false,
        Some((View::Timestamped, SchemaVersion::V2)) => true,
        Some((view, SchemaVersion::V1)) => bail!(
            "legacy schema {schema_line} contains speaker labels; re-render as {}",
            view.schema()
        ),
        _ => bail!("expected canonical compact Markdown, found {schema_line}"),
    };
    let mut blocks: Vec<(&'static str, String)> = vec![("paragraph", header_plain.clone())];
    let mut chapters = Vec::new();
    let mut pos = 2usize;
    let last_idx = chunks.len() - 1;
    if chunks.get(pos).map(String::as_str) == Some("## Chapters") {
        blocks.push(("heading_2", "Chapters".into()));
        pos += 1;
        while pos < last_idx && chunks[pos] != "## Full transcript" {
            let plain_chapters = chunks[pos]
                .split('\n')
                .map(unescape)
                .collect::<Vec<_>>()
                .join("\n");
            chapters.extend(plain_chapters.lines().map(str::to_owned));
            blocks.push(("paragraph", plain_chapters));
            pos += 1;
        }
    }
    ensure!(
        chunks.get(pos).map(String::as_str) == Some("## Full transcript"),
        "missing '## Full transcript' heading in canonical Markdown"
    );
    blocks.push(("heading_2", "Full transcript".into()));
    pos += 1;

    let (entry_pairs, remainder) = chunks[pos..last_idx].as_chunks::<2>();
    ensure!(
        remainder.is_empty(),
        "unpaired locator/body entries in canonical Markdown"
    );
    let mut entries = Vec::with_capacity(entry_pairs.len());
    for (idx, [raw_loc, raw_body]) in entry_pairs.iter().enumerate() {
        let (ts, first_id, last_id) = parse_bold_compact_locator(raw_loc, timestamped)
            .with_context(|| format!("invalid locator in canonical Markdown entry {}", idx + 1))?;
        ensure!(
            parse_bold_compact_locator(raw_body, timestamped).is_err(),
            "missing body text before next locator in canonical Markdown entry {}",
            idx + 1
        );
        let text = unescape(raw_body);
        ensure!(
            !text.trim().is_empty(),
            "empty body text in canonical Markdown entry {}",
            idx + 1
        );
        let locator = compact_locator(ts, first_id, last_id);
        blocks.push(("paragraph", format!("{locator}\n{text}")));
        entries.push(ParsedEntry {
            start: ts.to_owned(),
            first_id,
            last_id,
            text,
        });
    }
    let tail_plain = unescape_pipe_record(&chunks[last_idx])?;
    blocks.push(("paragraph", tail_plain));

    let refs: Vec<(&str, &str)> = blocks.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let segment_count = verify_blocks(
        &refs,
        expected_episode,
        expected_revision,
        expected_asr_fp,
        expected_segments_fp,
    )?;

    let fields = parse_header_fields(&header_plain)?;
    let field = |name: &str| -> Result<String> {
        fields
            .get(name)
            .copied()
            .map(str::to_owned)
            .with_context(|| format!("missing provenance header field {name}"))
    };
    Ok(ParsedDocument {
        title,
        source: field("Source")?,
        episode: field("Episode")?,
        publisher: field("Publisher")?,
        published: field("Published")?,
        duration: verified_duration(&fields, timestamped)?.to_owned(),
        asr: field("ASR")?,
        revision: field("ASR revision")?,
        asr_fingerprint: field("ASR fingerprint")?,
        segments_fingerprint: field("Segments fingerprint")?,
        segment_count,
        entries,
        chapters,
    })
}
pub fn render_translated_markdown(
    source_doc: &ParsedDocument,
    lang: &str,
    translator: &str,
    translated_entries: &[ParsedEntry],
) -> Result<String> {
    ensure!(
        is_valid_fingerprint(&source_doc.asr_fingerprint),
        "invalid ASR fingerprint in source document"
    );
    ensure!(
        is_valid_fingerprint(&source_doc.segments_fingerprint),
        "invalid segments fingerprint in source document"
    );
    ensure!(!lang.is_empty(), "empty translation language");
    ensure!(translator == "hymt", "unsupported translator {translator}");
    let title = single_line(&source_doc.title);
    let source = single_line(&source_doc.source);
    let episode = single_line(&source_doc.episode);
    let publisher = single_line(&source_doc.publisher);
    let published = single_line(&source_doc.published);
    let duration = duration_line(&source_doc.duration);
    let schema = if duration.is_empty() {
        "translated-v2"
    } else {
        "translated-v1"
    };
    let asr = single_line(&source_doc.asr);
    let revision = single_line(&source_doc.revision);
    let lang = single_line(lang);
    let summary = segments_summary(source_doc.segment_count);
    let header = format!(
        "Source: {source}\nEpisode: {episode}\nPublisher: {publisher}\nPublished: {published}\n{duration}ASR: {asr}\nASR revision: {revision}\nASR fingerprint: {}\nSegments fingerprint: {}\nLanguage: {lang}\nTranslator: {translator}\nSchema: {schema}\nSegments: {summary}",
        source_doc.asr_fingerprint, source_doc.segments_fingerprint,
    );
    let mut markdown = format!(
        "# {}\n\n{}\n\n",
        escape(&title),
        header.lines().map(escape).collect::<Vec<_>>().join("  \n"),
    );
    if schema == "translated-v2" && !source_doc.chapters.is_empty() {
        markdown.push_str("## Chapters\n\n");
        for chapter in &source_doc.chapters {
            markdown.push_str(&escape(chapter));
            markdown.push('\n');
        }
        markdown.push('\n');
    }
    markdown.push_str("## Full transcript\n\n");
    for (idx, entry) in translated_entries.iter().enumerate() {
        ensure!(
            !entry.text.contains('\r') && !entry.text.contains("\n\n"),
            "translated entry {} contains invalid line breaks",
            idx + 1
        );
        ensure!(
            !entry.text.trim().is_empty(),
            "translated entry {} has empty body",
            idx + 1
        );
        let locator = compact_locator(&entry.start, entry.first_id, entry.last_id);
        markdown.push_str(&format!("**{locator}**\n\n{}\n\n", escape(&entry.text)));
    }
    markdown.push_str(&format!(
        "END OF TRANSCRIPT | Episode: {} | Revision: {} | Language: {} | Schema: {schema} | Segments: {summary} | ASR fingerprint: {} | Segments fingerprint: {}\n",
        escape(&episode),
        escape(&revision),
        escape(&lang),
        source_doc.asr_fingerprint,
        source_doc.segments_fingerprint,
    ));
    let parsed = parse_translated_markdown(
        &markdown,
        &episode,
        &revision,
        &source_doc.asr_fingerprint,
        &source_doc.segments_fingerprint,
        &lang,
    )?;
    ensure!(
        parsed.entries == translated_entries,
        "translated Markdown round-trip entry mismatch"
    );
    Ok(markdown)
}
pub fn parse_translated_markdown(
    md: &str,
    expected_episode: &str,
    expected_revision: &str,
    expected_asr_fp: &str,
    expected_segments_fp: &str,
    expected_lang: &str,
) -> Result<ParsedDocument> {
    ensure!(
        is_valid_fingerprint(expected_asr_fp),
        "invalid expected ASR fingerprint"
    );
    ensure!(
        is_valid_fingerprint(expected_segments_fp),
        "invalid expected segments fingerprint"
    );
    ensure!(!expected_lang.is_empty(), "empty expected language");

    let chunks = split_markdown_blocks(md)?;
    ensure!(
        chunks.len() >= 4,
        "incomplete translated Markdown: expected title, header, heading, and terminal marker"
    );
    let title = parse_markdown_title(&chunks[0])?;
    let header_plain = unescape_header_block(&chunks[1]);
    let fields = parse_header_fields(&header_plain)?;
    let field = |name: &str| -> Result<&str> {
        fields
            .get(name)
            .copied()
            .with_context(|| format!("missing translated provenance header field {name}"))
    };
    let schema = field("Schema")?;
    let timestamped = match schema {
        "translated-v1" => true,
        "translated-v2" => false,
        _ => bail!("unexpected Schema in translated Markdown header: {schema}"),
    };
    let source = field("Source")?;
    ensure!(!source.is_empty(), "empty Source in translated header");
    ensure!(
        field("Episode")? == expected_episode,
        "translated header episode mismatch"
    );
    let publisher = field("Publisher")?;
    let published = field("Published")?;
    let duration = verified_duration(&fields, timestamped)?;
    let asr = field("ASR")?;
    ensure!(
        asr.starts_with("ElevenLabs / "),
        "invalid ASR in translated header"
    );
    ensure!(
        field("ASR revision")? == expected_revision,
        "translated header revision mismatch"
    );
    let header_asr_fp = field("ASR fingerprint")?;
    ensure!(
        is_valid_fingerprint(header_asr_fp) && header_asr_fp == expected_asr_fp,
        "translated header ASR fingerprint mismatch"
    );
    let header_seg_fp = field("Segments fingerprint")?;
    ensure!(
        is_valid_fingerprint(header_seg_fp) && header_seg_fp == expected_segments_fp,
        "translated header segments fingerprint mismatch"
    );
    ensure!(
        field("Language")? == expected_lang,
        "translated header language mismatch"
    );
    ensure!(
        field("Translator")? == "hymt",
        "unexpected Translator in translated header"
    );
    let expected_count = parse_segments_summary(field("Segments")?)?;
    ensure!(
        fields.len() == 12 + usize::from(timestamped),
        "unexpected provenance header fields in translated Markdown"
    );

    let mut pos = 2;
    let mut chapters = Vec::new();
    if !timestamped && chunks[pos] == "## Chapters" {
        pos += 1;
        while pos < chunks.len() - 1 && chunks[pos] != "## Full transcript" {
            for line in chunks[pos].lines() {
                let line = unescape(line);
                verify_chapter_line(&line, expected_count, &mut None, false)?;
                chapters.push(line);
            }
            pos += 1;
        }
        ensure!(
            !chapters.is_empty(),
            "translated Chapters section has no chapter lines"
        );
    }
    ensure!(
        chunks[pos] == "## Full transcript",
        "missing '## Full transcript' heading in translated Markdown"
    );

    let last_idx = chunks.len() - 1;
    let tail_plain = unescape_pipe_record(&chunks[last_idx])?;
    let tail_parts: Vec<_> = tail_plain.split(" | ").collect();
    ensure!(
        tail_parts.len() == 8 && tail_parts[0] == "END OF TRANSCRIPT",
        "missing or malformed END OF TRANSCRIPT marker in translated Markdown"
    );
    ensure!(
        tail_parts[1].strip_prefix("Episode: ") == Some(expected_episode),
        "translated terminal marker episode mismatch"
    );
    ensure!(
        tail_parts[2].strip_prefix("Revision: ") == Some(expected_revision),
        "translated terminal marker revision mismatch"
    );
    ensure!(
        tail_parts[3].strip_prefix("Language: ") == Some(expected_lang),
        "translated terminal marker language mismatch"
    );
    ensure!(
        tail_parts[4].strip_prefix("Schema: ") == Some(schema),
        "translated terminal marker schema mismatch"
    );
    let tail_count = parse_segments_summary(
        tail_parts[5]
            .strip_prefix("Segments: ")
            .context("missing Segments in translated terminal marker")?,
    )?;
    ensure!(
        tail_count == expected_count,
        "translated terminal marker segment count differs from header"
    );
    let tail_asr_fp = tail_parts[6]
        .strip_prefix("ASR fingerprint: ")
        .context("missing ASR fingerprint in translated terminal marker")?;
    ensure!(
        is_valid_fingerprint(tail_asr_fp) && tail_asr_fp == expected_asr_fp,
        "translated terminal marker ASR fingerprint mismatch"
    );
    let tail_seg_fp = tail_parts[7]
        .strip_prefix("Segments fingerprint: ")
        .context("missing Segments fingerprint in translated terminal marker")?;
    ensure!(
        is_valid_fingerprint(tail_seg_fp) && tail_seg_fp == expected_segments_fp,
        "translated terminal marker segments fingerprint mismatch"
    );

    let (entry_pairs, remainder) = chunks[pos + 1..last_idx].as_chunks::<2>();
    ensure!(
        remainder.is_empty(),
        "unpaired locator/body entries in translated Markdown"
    );
    if expected_count == 0 {
        ensure!(
            entry_pairs.is_empty(),
            "unexpected transcript entries for empty translated episode"
        );
        return Ok(ParsedDocument {
            title,
            source: source.to_owned(),
            episode: expected_episode.to_owned(),
            publisher: publisher.to_owned(),
            published: published.to_owned(),
            duration: duration.to_owned(),
            asr: asr.to_owned(),
            revision: expected_revision.to_owned(),
            asr_fingerprint: expected_asr_fp.to_owned(),
            segments_fingerprint: expected_segments_fp.to_owned(),
            segment_count: 0,
            entries: Vec::new(),
            chapters,
        });
    }

    let mut entries = Vec::with_capacity(entry_pairs.len());
    let mut next_id = 1usize;
    for (idx, [raw_loc, raw_body]) in entry_pairs.iter().enumerate() {
        let (ts, first_id, last_id) = parse_bold_compact_locator(raw_loc, timestamped)
            .with_context(|| format!("invalid locator in translated Markdown entry {}", idx + 1))?;
        ensure!(
            parse_bold_compact_locator(raw_body, timestamped).is_err(),
            "missing body text before next locator in translated Markdown entry {}",
            idx + 1
        );
        let text = unescape(raw_body);
        ensure!(
            !text.trim().is_empty(),
            "empty body text in translated Markdown entry {}",
            idx + 1
        );
        ensure!(
            first_id == next_id,
            "expected segment S{next_id:05} in translated entry {}, found S{first_id:05}",
            idx + 1
        );
        ensure!(
            last_id <= expected_count,
            "segment S{last_id:05} exceeds declared count {expected_count} in translated Markdown"
        );
        next_id = last_id + 1;
        entries.push(ParsedEntry {
            start: ts.to_owned(),
            first_id,
            last_id,
            text,
        });
    }
    let covered = next_id - 1;
    ensure!(
        covered == expected_count,
        "incomplete translated Markdown: covered {covered} of {expected_count} segments"
    );

    Ok(ParsedDocument {
        title,
        source: source.to_owned(),
        episode: expected_episode.to_owned(),
        publisher: publisher.to_owned(),
        published: published.to_owned(),
        duration: duration.to_owned(),
        asr: asr.to_owned(),
        revision: expected_revision.to_owned(),
        asr_fingerprint: expected_asr_fp.to_owned(),
        segments_fingerprint: expected_segments_fp.to_owned(),
        segment_count: covered,
        entries,
        chapters,
    })
}
pub fn export_format(fmt: Format, doc: &Document, segs: &[Segment]) -> String {
    if fmt == Format::Md {
        return doc.markdown.clone();
    }
    subtitle_text(fmt, segs)
}

pub(crate) fn subtitle_text(fmt: Format, segs: &[Segment]) -> String {
    let mut out = if fmt == Format::Vtt {
        "WEBVTT\n\n".into()
    } else {
        String::new()
    };
    let sep = if fmt == Format::Srt { ',' } else { '.' };
    for s in segs {
        let mut text = s.text.split_whitespace().collect::<Vec<_>>().join(" ");
        if let Some(who) = &s.speaker {
            text = format!("{who}: {text}");
        }
        text = text
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        out.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            s.id,
            time(s.start, sep),
            time(s.end.max(s.start + 0.001), sep),
            text
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::Chapter;

    fn seg(id: usize, start: f64, end: f64, speaker: Option<&str>, text: &str) -> Segment {
        Segment {
            id,
            start,
            end,
            speaker: speaker.map(String::from),
            text: text.into(),
        }
    }

    fn meta() -> Metadata {
        Metadata {
            output_stem: None,
            duration: None,
            extractor_key: "Example".into(),
            id: "ep1".into(),
            title: "Test Episode".into(),
            webpage_url: "https://example.org/ep1".into(),
            uploader: Some("Host".into()),
            upload_date: Some("20261201".into()),
            description: None,
            tags: None,
            chapters: None,
        }
    }

    const TEST_ASR_FP: &str =
        "blake3:1111111111111111111111111111111111111111111111111111111111111111";

    fn prov<'a>() -> Provenance<'a> {
        Provenance {
            episode: "Example-ep1-1234567890ab",
            revision: "r1",
            model: "scribe_v3",
            duration: 60.5,
            asr_fingerprint: TEST_ASR_FP,
        }
    }

    fn verify_legacy_v1_blocks(
        blocks: &[(&str, &str)],
        expected_episode: &str,
        expected_revision: &str,
        expected_segments_fingerprint: &str,
    ) -> Result<usize> {
        verify_blocks_inner(
            blocks,
            expected_episode,
            expected_revision,
            None,
            expected_segments_fingerprint,
            SchemaVersion::V1,
        )
    }

    fn assert_lossless_coverage(segs: &[Segment], paras: &[Paragraph]) {
        let mut expected_id = 1usize;
        for p in paras {
            assert_eq!(p.first_id, expected_id);
            assert!(p.first_id <= p.last_id);
            expected_id = p.last_id + 1;
        }
        assert_eq!(expected_id - 1, segs.len());
        let seg_no_ws: String = segs
            .iter()
            .flat_map(|s| s.text.chars().filter(|c| !c.is_whitespace()))
            .collect();
        let para_no_ws: String = paras
            .iter()
            .flat_map(|p| p.text.chars().filter(|c| !c.is_whitespace()))
            .collect();
        assert_eq!(para_no_ws, seg_no_ws);
    }

    #[test]
    fn english_cjk_mixed_joining_and_lossless_coverage() -> Result<()> {
        let none = BTreeSet::new();
        assert!(paragraphs(&[], &none).is_empty());

        let english = vec![
            seg(1, 0.0, 2.0, Some("speaker_0"), "Hello there,"),
            seg(2, 2.2, 4.0, Some("speaker_0"), "welcome back."),
            seg(3, 4.5, 5.1, Some("speaker_1"), "Thanks!"),
            seg(4, 5.4, 7.0, Some("speaker_0"), "Let's dive in."),
        ];
        let ep = paragraphs(&english, &none);
        assert_lossless_coverage(&english, &ep);
        assert_eq!(ep.len(), 3);
        assert_eq!(ep[0].first_id, 1);
        assert_eq!(ep[0].last_id, 2);
        assert_eq!(ep[0].start, 0.0);
        assert_eq!(ep[0].end, 4.0);
        assert_eq!(ep[0].text, "Hello there, welcome back.");
        assert_eq!(ep[1].first_id, 3);
        assert_eq!(ep[1].last_id, 3);
        assert_eq!(ep[1].text, "Thanks!");
        assert_eq!(ep[2].first_id, 4);
        assert_eq!(ep[2].last_id, 4);

        let zh = vec![
            seg(1, 0.0, 2.0, Some("speaker_0"), "你好，"),
            seg(2, 2.1, 4.0, Some("speaker_0"), "今天我们聊"),
            seg(3, 4.2, 6.0, Some("speaker_0"), "模型对齐。"),
            seg(4, 6.2, 8.0, Some("speaker_0"), "好的！"),
        ];
        let zp = paragraphs(&zh, &none);
        assert_lossless_coverage(&zh, &zp);
        assert_eq!(zp.len(), 1);
        assert_eq!(zp[0].text, "你好，今天我们聊模型对齐。好的！");
        assert!(!zp[0].text.contains(' '));

        let ja = vec![
            seg(1, 0.0, 2.0, Some("speaker_0"), "こんにちは。"),
            seg(2, 2.2, 4.0, Some("speaker_0"), "今日は"),
            seg(3, 4.3, 6.0, Some("speaker_0"), "カタカナと漢字。"),
        ];
        let jp = paragraphs(&ja, &none);
        assert_lossless_coverage(&ja, &jp);
        assert_eq!(jp.len(), 1);
        assert_eq!(jp[0].text, "こんにちは。今日はカタカナと漢字。");
        assert!(!jp[0].text.contains(' '));

        let mixed = vec![
            seg(1, 0.0, 1.5, Some("speaker_0"), "我用了"),
            seg(2, 1.6, 2.5, Some("speaker_0"), "Rust"),
            seg(3, 2.6, 3.5, Some("speaker_0"), "来写"),
            seg(4, 3.6, 4.5, Some("speaker_0"), "CLI"),
            seg(5, 4.6, 5.5, Some("speaker_0"), "工具。"),
            seg(6, 5.6, 6.5, Some("speaker_0"), "非常快。"),
        ];
        let mp = paragraphs(&mixed, &none);
        assert_lossless_coverage(&mixed, &mp);
        assert_eq!(mp.len(), 1);
        assert_eq!(mp[0].text, "我用了 Rust 来写 CLI 工具。非常快。");

        for fixture in [&english, &zh, &ja, &mixed] {
            for view in [View::Timestamped, View::Granular] {
                let doc = document(&meta(), &prov(), view, fixture)?;
                assert_eq!(doc.view, view);
                assert_eq!(export_format(Format::Md, &doc, fixture), doc.markdown);
                assert!(!doc.markdown.contains("speaker_0"));
                assert!(!doc.markdown.contains("speaker_1"));
                let refs: Vec<(&str, &str)> =
                    doc.blocks.iter().map(|(k, v)| (*k, v.as_str())).collect();
                assert_eq!(
                    verify_blocks(
                        &refs,
                        "Example-ep1-1234567890ab",
                        "r1",
                        &doc.asr_fingerprint,
                        &doc.segments_fingerprint,
                    )?,
                    fixture.len()
                );
            }
        }
        let doc = document(&meta(), &prov(), View::Timestamped, &english)?;
        let srt = export_format(Format::Srt, &doc, &english);
        assert!(srt.contains("00:00:00,000 --> 00:00:02,000\nspeaker_0: Hello there,"));
        let vtt = export_format(Format::Vtt, &doc, &english);
        assert!(vtt.starts_with("WEBVTT\n\n"));
        assert!(vtt.contains("00:00:00.000 --> 00:00:02.000\nspeaker_0: Hello there,"));
        Ok(())
    }

    #[test]
    fn split_boundaries_pauses_speakers_ids_times_and_sizes() -> Result<()> {
        let none = BTreeSet::new();
        // Pause boundary: 2.49s merges, 2.5s splits.
        let pauses = vec![
            seg(1, 0.0, 1.0, Some("s0"), "One."),
            seg(2, 3.49, 4.0, Some("s0"), "Two."),
            seg(3, 6.5, 7.0, Some("s0"), "Three."),
        ];
        let pp = paragraphs(&pauses, &none);
        assert_lossless_coverage(&pauses, &pp);
        assert_eq!(pp.len(), 2);
        assert_eq!((pp[0].first_id, pp[0].last_id), (1, 2));
        assert_eq!((pp[1].first_id, pp[1].last_id), (3, 3));

        // Unknown speakers (None) merge with None, never with Some; locators remain speaker-free.
        let unknown = vec![
            seg(1, 0.0, 1.0, None, "Anon one."),
            seg(2, 1.5, 2.0, None, "Anon two."),
            seg(3, 2.2, 3.0, Some("speaker_0"), "Named."),
            seg(4, 3.2, 4.0, None, "Anon three."),
        ];
        let up = paragraphs(&unknown, &none);
        assert_lossless_coverage(&unknown, &up);
        assert_eq!(up.len(), 3);
        assert_eq!((up[0].first_id, up[0].last_id), (1, 2));
        assert_eq!((up[1].first_id, up[1].last_id), (3, 3));
        assert_eq!((up[2].first_id, up[2].last_id), (4, 4));
        let udoc = document(&meta(), &prov(), View::Timestamped, &unknown)?;
        assert!(udoc.blocks[2].1.starts_with("00:00:00 | S00001–S00002\n"));
        assert!(udoc.blocks[3].1.starts_with("00:00:02 | S00003\n"));
        assert!(!udoc.markdown.contains("Unattributed"));
        assert!(!udoc.markdown.contains("speaker_0"));

        // Multipart speaker prefix change still breaks paragraphs without leaking part prefixes into canonical output.
        let multipart = vec![
            seg(1, 0.0, 2.0, Some("part1-speaker_0"), "End of part one."),
            seg(2, 2.1, 4.0, Some("part2-speaker_0"), "Start of part two."),
        ];
        let mp = paragraphs(&multipart, &none);
        assert_lossless_coverage(&multipart, &mp);
        assert_eq!(mp.len(), 2);
        let mdoc = document(&meta(), &prov(), View::Timestamped, &multipart)?;
        assert_eq!(mdoc.blocks[2].1, "00:00:00 | S00001\nEnd of part one.");
        assert_eq!(mdoc.blocks[3].1, "00:00:02 | S00002\nStart of part two.");
        assert!(!mdoc.markdown.contains("part1-speaker_0"));
        assert!(!mdoc.markdown.contains("part2-speaker_0"));
        assert!(
            !mdoc.blocks[0]
                .1
                .contains("Speaker IDs are local to each numbered part.")
        );
        // Raw multipart IDs stay intact in SRT/VTT exports.
        let msrt = export_format(Format::Srt, &mdoc, &multipart);
        assert!(msrt.contains("part1-speaker_0: End of part one."));
        assert!(msrt.contains("part2-speaker_0: Start of part two."));

        // Non-contiguous IDs and backwards timestamps never merge.
        let non_contig = vec![
            seg(1, 0.0, 1.0, Some("s0"), "A"),
            seg(3, 1.1, 2.0, Some("s0"), "B"),
        ];
        assert_eq!(paragraphs(&non_contig, &none).len(), 2);
        let backwards = vec![
            seg(1, 5.0, 6.0, Some("s0"), "A"),
            seg(2, 4.5, 6.5, Some("s0"), "B"),
        ];
        assert_eq!(paragraphs(&backwards, &none).len(), 2);

        // Soft split at >= 700 chars with closing quotes/brackets after sentence punctuation.
        let s700 = format!("{}。」", "汉".repeat(698));
        assert_eq!(s700.chars().count(), 700);
        let soft = vec![
            seg(1, 0.0, 5.0, Some("s0"), &s700),
            seg(2, 5.1, 6.0, Some("s0"), "下一句。"),
        ];
        let sp = paragraphs(&soft, &none);
        assert_lossless_coverage(&soft, &sp);
        assert_eq!(sp.len(), 2);

        // Punctuation-free long speech hard-splits before exceeding 1500 chars; single >1500 stays intact.
        let chunk = "a".repeat(400);
        let mut long = Vec::new();
        for i in 1..=5 {
            long.push(seg(i, (i - 1) as f64, i as f64, Some("s0"), &chunk));
        }
        let oversized = "b".repeat(1700);
        long.push(seg(6, 5.5, 6.5, Some("s0"), &oversized));
        let lp = paragraphs(&long, &none);
        assert_lossless_coverage(&long, &lp);
        // 400 + 1 + 400 + 1 + 400 = 1202 <= 1500, adding 4th would be 1603 > 1500.
        assert_eq!((lp[0].first_id, lp[0].last_id), (1, 3));
        assert!(lp[0].text.chars().count() <= HARD_SPLIT_CHARS);
        assert_eq!((lp[1].first_id, lp[1].last_id), (4, 5));
        assert!(lp[1].text.chars().count() <= HARD_SPLIT_CHARS);
        assert_eq!((lp[2].first_id, lp[2].last_id), (6, 6));
        assert_eq!(lp[2].text.chars().count(), 1700);
        Ok(())
    }

    #[test]
    fn empty_and_single_segment_documents_verify() -> Result<()> {
        for view in [View::Compact, View::Timestamped, View::Granular] {
            let empty_doc = document(&meta(), &prov(), view, &[])?;
            assert_eq!(empty_doc.blocks.len(), 3);
            assert!(empty_doc.blocks[0].1.contains("Segments: 0 (none)"));
            assert!(empty_doc.blocks[2].1.contains("Segments: 0 (none)"));

            let one = [seg(1, 0.0, 1.0, Some("speaker_0"), "Only line.")];
            let one_doc = document(&meta(), &prov(), view, &one)?;
            assert_eq!(one_doc.blocks.len(), 4);
            assert!(one_doc.blocks[0].1.contains("Segments: 1 (S00001)"));
            assert!(one_doc.blocks[3].1.contains("Segments: 1 (S00001)"));
            match view {
                View::Compact => assert_eq!(one_doc.blocks[2].1, "S00001\nOnly line."),
                View::Timestamped => {
                    assert_eq!(one_doc.blocks[2].1, "00:00:00 | S00001\nOnly line.");
                }
                View::Granular => {
                    assert_eq!(one_doc.blocks[2].1, "S00001 [00:00:00.000]\nOnly line.");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn source_layout_preserves_unicode_spacing_and_picks_a_nearby_sentence() -> Result<()> {
        use serde_json::json;

        let words = json!([
            {"text":"\t "},
            {"text":"中", "start":0.0, "end":0.7},
            {"text":"\u{3000}  "},
            {"text":"English's", "start":2.4, "end":2.7},
            {"text":",", "start":4.3, "end":4.3},
            {"text":"\r\n"},
            {"text":"[laughing]", "start":4.6, "end":4.8},
            {"text":"  "}
        ]);
        let source_text = "\t 中\u{3000}  English's,\r\n[laughing]  ";
        let part = crate::media::Part {
            start: 0.,
            end: 4.9,
            kept: vec![],
            samples: None,
        };
        let later = crate::media::Part {
            start: 4.9,
            end: 9.9,
            kept: vec![],
            samples: None,
        };
        let later_words = json!({"text":"後", "words":[{"text":"後","start":0.0,"end":0.5}]});
        let response = json!({"text":source_text,"words":words});
        let legacy = segments(vec![
            (serde_json::from_value(response.clone())?, part.clone()),
            (serde_json::from_value(later_words.clone())?, later.clone()),
        ])?;
        let (segs, layout) = source_layout(vec![
            (serde_json::from_value(response)?, part),
            (serde_json::from_value(later_words)?, later),
        ])?;
        assert_eq!(fingerprint(&legacy)?, fingerprint(&segs)?);
        assert_eq!(layout.parts, [source_text, "後"]);
        assert_eq!(layout.segment_spans.len(), segs.len());
        let paragraphs = source_paragraphs(&segs, &BTreeSet::new(), &layout);
        assert_eq!(paragraphs.len(), 2);
        assert_eq!(paragraphs[0].text, "中\u{3000}  English's, [laughing]");
        assert_eq!(paragraphs[1].text, "後");
        let chapter = BTreeSet::from([2]);
        assert_eq!(source_paragraphs(&segs, &chapter, &layout)[0].last_id, 1);

        let mut raw_words = Vec::new();
        let mut raw_text = String::new();
        for ord in 0..20 {
            let tail = match ord {
                4 => " Dr.",
                5 | 19 => ".",
                _ => "",
            };
            let block = format!("{}{tail}", "abcdefghij".repeat(10));
            raw_text.push_str(&block);
            raw_text.push(' ');
            raw_words
                .push(json!({"text":block,"start":f64::from(ord)*2.,"end":f64::from(ord)*2.+1.7}));
            raw_words.push(json!({"text":" "}));
        }
        let response = serde_json::from_value(json!({"text":raw_text,"words":raw_words}))?;
        let (segs, layout) = source_layout(vec![(
            response,
            crate::media::Part {
                start: 0.,
                end: 40.,
                kept: vec![],
                samples: None,
            },
        )])?;
        let without_chapters = BTreeSet::new();
        let old = super::paragraphs(&segs, &without_chapters);
        let new = source_paragraphs(&segs, &without_chapters, &layout);
        assert_eq!((old.len(), new.len()), (2, 2));
        assert!(!end_of_sentence(&old[0].text));
        assert!(end_of_sentence(&new[0].text));
        assert_eq!(new[0].last_id, 6);
        assert_eq!(
            new.iter()
                .map(|p| p.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            raw_text.trim()
        );
        Ok(())
    }

    #[test]
    fn verify_blocks_rejects_all_corruption_and_truncation_modes() -> Result<()> {
        let segs = vec![
            seg(1, 0.0, 1.0, Some("s0"), "One."),
            seg(2, 1.1, 2.0, Some("s0"), "Two."),
            seg(3, 2.5, 3.0, Some("s1"), "Three."),
            seg(4, 3.2, 4.0, Some("s0"), "Four."),
            seg(5, 4.1, 5.0, Some("s0"), "Five."),
            seg(6, 5.5, 6.0, Some("s1"), "Six."),
        ];
        let ep = "Example-ep1-1234567890ab";
        for view in [View::Timestamped, View::Granular] {
            let doc = document(&meta(), &prov(), view, &segs)?;
            let asr_fp = doc.asr_fingerprint.as_str();
            let seg_fp = doc.segments_fingerprint.as_str();
            let check = |blks: &[(&str, String)]| {
                let refs: Vec<(&str, &str)> = blks.iter().map(|(k, v)| (*k, v.as_str())).collect();
                verify_blocks(&refs, ep, "r1", asr_fp, seg_fp)
            };
            assert_eq!(check(&doc.blocks)?, 6);

            // Missing header
            assert!(check(&doc.blocks[1..]).is_err());

            // Missing Full transcript heading
            let mut no_heading = doc.blocks.clone();
            no_heading.remove(1);
            assert!(check(&no_heading).is_err());

            // Missing terminal marker
            assert!(check(&doc.blocks[..doc.blocks.len() - 1]).is_err());

            // Extra block after terminal marker
            let mut extra_tail = doc.blocks.clone();
            extra_tail.push(("paragraph", "stray".into()));
            assert!(check(&extra_tail).is_err());

            // Missing middle range
            let mut missing_mid = doc.blocks.clone();
            missing_mid.remove(3);
            assert!(check(&missing_mid).is_err());

            // Header + tail only (all middle entries truncated)
            let header_tail_only = vec![
                doc.blocks[0].clone(),
                doc.blocks[1].clone(),
                doc.blocks.last().unwrap().clone(),
            ];
            assert!(check(&header_tail_only).is_err());

            // Header + first entry + last entry + tail (middle blocks silently omitted)
            let head_and_tail_entries = vec![
                doc.blocks[0].clone(),
                doc.blocks[1].clone(),
                doc.blocks[2].clone(),
                doc.blocks[doc.blocks.len() - 2].clone(),
                doc.blocks.last().unwrap().clone(),
            ];
            assert!(check(&head_and_tail_entries).is_err());

            // Duplicate range
            let mut dup = doc.blocks.clone();
            dup.insert(3, doc.blocks[2].clone());
            assert!(check(&dup).is_err());

            // Out-of-order ranges
            let mut swapped = doc.blocks.clone();
            swapped.swap(2, 3);
            assert!(check(&swapped).is_err());

            // Stale revision (expected r2 against r1 document)
            let refs: Vec<(&str, &str)> =
                doc.blocks.iter().map(|(k, v)| (*k, v.as_str())).collect();
            assert!(verify_blocks(&refs, ep, "r2", asr_fp, seg_fp).is_err());

            // Header/footer revision mismatch
            let mut bad_tail_rev = doc.blocks.clone();
            bad_tail_rev.last_mut().unwrap().1 = bad_tail_rev
                .last()
                .unwrap()
                .1
                .replace("Revision: r1", "Revision: r2");
            assert!(check(&bad_tail_rev).is_err());

            // Fingerprint mismatches (ASR, segments, swapped)
            let other_fp = format!("blake3:{}", "0".repeat(64));
            assert!(verify_blocks(&refs, ep, "r1", &other_fp, seg_fp).is_err());
            assert!(verify_blocks(&refs, ep, "r1", asr_fp, &other_fp).is_err());
            assert!(verify_blocks(&refs, ep, "r1", seg_fp, asr_fp).is_err());

            // Header/footer fingerprint mismatch (both ASR and segments)
            let mut bad_tail_asr_fp = doc.blocks.clone();
            bad_tail_asr_fp.last_mut().unwrap().1 =
                bad_tail_asr_fp.last().unwrap().1.replace(asr_fp, &other_fp);
            assert!(check(&bad_tail_asr_fp).is_err());

            let mut bad_tail_seg_fp = doc.blocks.clone();
            bad_tail_seg_fp.last_mut().unwrap().1 =
                bad_tail_seg_fp.last().unwrap().1.replace(seg_fp, &other_fp);
            assert!(check(&bad_tail_seg_fp).is_err());

            // Legacy Source fingerprint header without ASR/Segments fingerprints is distinguished and rejected.
            let mut legacy_header = doc.blocks.clone();
            legacy_header[0].1 = legacy_header[0]
                .1
                .replace(&format!("ASR fingerprint: {asr_fp}\n"), "")
                .replace("Segments fingerprint: ", "Source fingerprint: ");
            let legacy_err = check(&legacy_header).unwrap_err().to_string();
            assert!(
                legacy_err.contains("legacy provenance header"),
                "unexpected error: {legacy_err}"
            );

            // Episode mismatch
            assert!(verify_blocks(&refs, "Wrong-ep-000000000000", "r1", asr_fp, seg_fp).is_err());

            // Schema mismatch between header and footer
            let mut bad_schema = doc.blocks.clone();
            let other_schema = if view == View::Timestamped {
                "granular-v2"
            } else {
                "compact-v2"
            };
            bad_schema.last_mut().unwrap().1 = bad_schema
                .last()
                .unwrap()
                .1
                .replace(view.schema(), other_schema);
            assert!(check(&bad_schema).is_err());

            // Speaker mapping field is rejected in v2 headers
            let mut mapping_field = doc.blocks.clone();
            mapping_field[0]
                .1
                .push_str(&format!("\nSpeaker mapping: {other_fp}"));
            assert!(check(&mapping_field).is_err());

            // Multipart speaker notice is rejected in v2 headers
            let mut mp_notice = doc.blocks.clone();
            mp_notice[0]
                .1
                .push_str("\nSpeaker IDs are local to each numbered part.");
            assert!(check(&mp_notice).is_err());

            // Unexpected extra header field
            let mut extra_field = doc.blocks.clone();
            extra_field[0].1.push_str("\nExtra: unexpected");
            assert!(check(&extra_field).is_err());

            // Empty body text
            let mut empty_body = doc.blocks.clone();
            let loc = empty_body[2].1.split_once('\n').unwrap().0.to_owned();
            empty_body[2].1 = format!("{loc}\n   ");
            assert!(check(&empty_body).is_err());
        }

        // Overlapping range in compact-v2 (S00001–S00002 followed by S00002–S00003)
        let compact = document(&meta(), &prov(), View::Timestamped, &segs)?;
        let mut overlap = compact.blocks.clone();
        overlap[3].1 = "00:00:02 | S00002–S00003\nThree.".into();
        let refs: Vec<(&str, &str)> = overlap.iter().map(|(k, v)| (*k, v.as_str())).collect();
        assert!(
            verify_blocks(
                &refs,
                ep,
                "r1",
                &compact.asr_fingerprint,
                &compact.segments_fingerprint,
            )
            .is_err()
        );

        // Reversed range in compact-v2
        let mut reversed = compact.blocks.clone();
        reversed[2].1 = "00:00:00 | S00002–S00001\nOne. Two.".into();
        let refs: Vec<(&str, &str)> = reversed.iter().map(|(k, v)| (*k, v.as_str())).collect();
        assert!(
            verify_blocks(
                &refs,
                ep,
                "r1",
                &compact.asr_fingerprint,
                &compact.segments_fingerprint,
            )
            .is_err()
        );

        // Leaked speaker label in compact-v2 locator is rejected.
        let mut leaked_compact = compact.blocks.clone();
        leaked_compact[2].1 = "00:00:00 | speaker_0 | S00001–S00002\nOne. Two.".into();
        let refs: Vec<(&str, &str)> = leaked_compact
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();
        assert!(
            verify_blocks(
                &refs,
                ep,
                "r1",
                &compact.asr_fingerprint,
                &compact.segments_fingerprint,
            )
            .is_err()
        );

        // Leaked speaker label in granular-v2 locator is rejected.
        let granular = document(&meta(), &prov(), View::Granular, &segs)?;
        let mut leaked_granular = granular.blocks.clone();
        leaked_granular[2].1 = "S00001 [00:00:00.000] speaker_0\nOne.".into();
        let refs: Vec<(&str, &str)> = leaked_granular
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();
        assert!(
            verify_blocks(
                &refs,
                ep,
                "r1",
                &granular.asr_fingerprint,
                &granular.segments_fingerprint,
            )
            .is_err()
        );

        // Schema/locator mismatch (compact header with granular locator)
        let mut mixed_loc = compact.blocks.clone();
        mixed_loc[2].1 = granular.blocks[2].1.clone();
        let refs: Vec<(&str, &str)> = mixed_loc.iter().map(|(k, v)| (*k, v.as_str())).collect();
        assert!(
            verify_blocks(
                &refs,
                ep,
                "r1",
                &compact.asr_fingerprint,
                &compact.segments_fingerprint,
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn chapters_mapping_rendering_packing_and_verification() -> Result<()> {
        let segs = vec![
            seg(1, 0.0, 4.0, Some("s0"), "Welcome."),
            seg(2, 5.0, 9.0, Some("s0"), "Overview."),
            seg(3, 10.0, 14.0, Some("s1"), "Deep dive."),
            seg(4, 30.0, 35.0, Some("s0"), "Closing note."),
        ];
        let ep = "Example-ep1-1234567890ab";

        // None, empty, and all-invalid chapters produce identical output with no Chapters section.
        let baseline = document(&meta(), &prov(), View::Timestamped, &segs)?;
        for bad in [
            Some(vec![]),
            Some(vec![
                Chapter {
                    start_time: f64::NAN,
                    end_time: Some(10.0),
                    title: Some("NaN".into()),
                },
                Chapter {
                    start_time: f64::INFINITY,
                    end_time: None,
                    title: Some("Inf".into()),
                },
                Chapter {
                    start_time: -1.0,
                    end_time: Some(5.0),
                    title: Some("Negative".into()),
                },
                Chapter {
                    start_time: 0.0,
                    end_time: Some(5.0),
                    title: None,
                },
                Chapter {
                    start_time: 5.0,
                    end_time: Some(10.0),
                    title: Some("  \r\n\t ".into()),
                },
            ]),
        ] {
            let mut m = meta();
            m.chapters = bad;
            let doc = document(&m, &prov(), View::Timestamped, &segs)?;
            assert_eq!(doc.markdown, baseline.markdown);
            assert_eq!(doc.blocks, baseline.blocks);
        }

        // Unsorted chapters + invalid entries + missing end_time + empty-segment chapter + special chars.
        let mut m = meta();
        m.chapters = Some(vec![
            Chapter {
                start_time: 20.0,
                end_time: Some(25.0),
                title: Some("Interlude (Part 1)".into()),
            },
            Chapter {
                start_time: 30.0,
                end_time: Some(30.0), // invalid end_time == start_time falls back to infinity
                title: Some("Outro\nSummary".into()),
            },
            Chapter {
                start_time: 10.0,
                end_time: None, // falls back to next chapter's start_time (20.0)
                title: Some("Deep <Dive> [1]".into()),
            },
            Chapter {
                start_time: 0.0,
                end_time: Some(10.0),
                title: Some("  Intro  ".into()),
            },
            Chapter {
                start_time: -5.0,
                end_time: Some(1.0),
                title: Some("Ignored".into()),
            },
        ]);
        for view in [View::Timestamped, View::Granular] {
            let doc = document(&m, &prov(), view, &segs)?;
            assert_eq!(doc.blocks[1], ("heading_2", "Chapters".into()));
            assert_eq!(
                doc.blocks[2],
                (
                    "paragraph",
                    [
                        "- 00:00:00 Intro (S00001–S00002)",
                        "- 00:00:10 Deep <Dive> [1] (S00003)",
                        "- 00:00:20 Interlude (Part 1)",
                        "- 00:00:30 Outro Summary (S00004)",
                    ]
                    .join("\n")
                )
            );
            assert_eq!(doc.blocks[3], ("heading_2", "Full transcript".into()));
            assert!(doc.markdown.contains(
                "## Chapters\n\n\
                 - 00:00:00 Intro (S00001–S00002)\n\
                 - 00:00:10 Deep \\<Dive\\> \\[1\\] (S00003)\n\
                 - 00:00:20 Interlude (Part 1)\n\
                 - 00:00:30 Outro Summary (S00004)\n\n\
                 ## Full transcript\n\n"
            ));
            let refs: Vec<(&str, &str)> =
                doc.blocks.iter().map(|(k, v)| (*k, v.as_str())).collect();
            assert_eq!(
                verify_blocks(
                    &refs,
                    ep,
                    "r1",
                    &doc.asr_fingerprint,
                    &doc.segments_fingerprint,
                )?,
                4
            );
        }

        // Long chapter list packs into compact >1 paragraph blocks (each <= 1500 chars).
        let mut long_meta = meta();
        long_meta.chapters = Some(
            (0..40)
                .map(|i| Chapter {
                    start_time: (i * 60) as f64,
                    end_time: Some(((i + 1) * 60) as f64),
                    title: Some(format!("Chapter {:02}: {}", i + 1, "x".repeat(40))),
                })
                .collect(),
        );
        let long_doc = document(&long_meta, &prov(), View::Timestamped, &segs)?;
        let full_idx = long_doc
            .blocks
            .iter()
            .position(|b| *b == ("heading_2", "Full transcript".into()))
            .unwrap();
        let chapter_blocks = &long_doc.blocks[2..full_idx];
        assert!(chapter_blocks.len() >= 2 && chapter_blocks.len() <= 3);
        for (kind, text) in chapter_blocks {
            assert_eq!(*kind, "paragraph");
            assert!(text.chars().count() <= HARD_SPLIT_CHARS);
        }
        let refs: Vec<(&str, &str)> = long_doc
            .blocks
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();
        assert_eq!(
            verify_blocks(
                &refs,
                ep,
                "r1",
                &long_doc.asr_fingerprint,
                &long_doc.segments_fingerprint,
            )?,
            4
        );

        // verify_blocks rejections for chapters.
        let doc = document(&m, &prov(), View::Timestamped, &segs)?;
        let asr_fp = doc.asr_fingerprint.as_str();
        let seg_fp = doc.segments_fingerprint.as_str();
        let check = |blks: &[(&str, String)]| {
            let refs: Vec<(&str, &str)> = blks.iter().map(|(k, v)| (*k, v.as_str())).collect();
            verify_blocks(&refs, ep, "r1", asr_fp, seg_fp)
        };

        // Out-of-range single and range chapter segment IDs
        for bad_line in [
            "- 00:00:00 Intro (S00005)",
            "- 00:00:00 Intro (S00001–S00005)",
            "- 00:00:00 Intro (S00003–S00001)",
            "- 00:00:00 Intro (S00001–S00001)",
            "- 00:00:00 Intro (S00000)",
            "- 00:00:00 Intro (S1–S2)",
            "- 00:00:00 (S00001)",
            "- 00:00:00   ",
            "00:00:00 Missing bullet",
            "- 00:99:00 Invalid timestamp",
            "- 00:00:10 Later\n- 00:00:05 Earlier",
            "- 00:00:00 Trailing newline\n",
        ] {
            let mut mutated = doc.blocks.clone();
            mutated[2].1 = bad_line.into();
            assert!(
                check(&mutated).is_err(),
                "expected verify_blocks to reject chapter block: {bad_line:?}"
            );
        }

        // Empty Chapters section (heading with 0 chapter paragraph blocks)
        let mut empty_chapters = doc.blocks.clone();
        empty_chapters.remove(2);
        assert!(check(&empty_chapters).is_err());

        // Non-paragraph block inside Chapters section
        let mut wrong_kind = doc.blocks.clone();
        wrong_kind[2].0 = "heading_3";
        assert!(check(&wrong_kind).is_err());

        // Misplaced Chapters heading after Full transcript
        let mut misplaced = baseline.blocks.clone();
        misplaced.insert(2, ("heading_2", "Chapters".into()));
        misplaced.insert(3, ("paragraph", "- 00:00:00 Intro (S00001)".into()));
        let refs: Vec<(&str, &str)> = misplaced.iter().map(|(k, v)| (*k, v.as_str())).collect();
        assert!(
            verify_blocks(
                &refs,
                ep,
                "r1",
                &baseline.asr_fingerprint,
                &baseline.segments_fingerprint,
            )
            .is_err()
        );

        // Non-decreasing timestamps enforced across split chapter blocks
        let mut cross_block = doc.blocks.clone();
        cross_block[2].1 = "- 00:01:00 First".into();
        cross_block.insert(3, ("paragraph", "- 00:00:30 Second".into()));
        assert!(check(&cross_block).is_err());
        Ok(())
    }

    #[test]
    fn speaker_free_v2_and_legacy_v1_detection() -> Result<()> {
        let ep = "Example-ep1-1234567890ab";

        // Fragmented IDs (speaker_0, speaker_2, speaker_1) and None still break paragraphs cleanly
        // without leaking any speaker IDs or labels into canonical Markdown or Notion blocks.
        let fragmented = vec![
            seg(1, 0.0, 1.0, Some("speaker_0"), "Welcome back."),
            seg(2, 1.2, 2.0, Some("speaker_2"), "Let's begin."),
            seg(3, 2.2, 3.0, Some("speaker_1"), "Glad to be here."),
            seg(4, 3.2, 4.0, None, "Audience reaction."),
        ];
        let paras = paragraphs(&fragmented, &BTreeSet::new());
        assert_lossless_coverage(&fragmented, &paras);
        assert_eq!(paras.len(), 4);

        let compact = document(&meta(), &prov(), View::Timestamped, &fragmented)?;
        assert_eq!(compact.blocks[2].1, "00:00:00 | S00001\nWelcome back.");
        assert_eq!(compact.blocks[3].1, "00:00:01 | S00002\nLet's begin.");
        assert_eq!(compact.blocks[4].1, "00:00:02 | S00003\nGlad to be here.");
        assert_eq!(compact.blocks[5].1, "00:00:03 | S00004\nAudience reaction.");
        assert!(!compact.blocks[0].1.contains("Speaker mapping:"));
        for leaked in ["speaker_0", "speaker_1", "speaker_2", "Unattributed"] {
            assert!(!compact.markdown.contains(leaked));
        }

        let granular = document(&meta(), &prov(), View::Granular, &fragmented)?;
        assert_eq!(granular.blocks[2].1, "S00001 [00:00:00.000]\nWelcome back.");
        assert_eq!(
            granular.blocks[5].1,
            "S00004 [00:00:03.200]\nAudience reaction."
        );
        for leaked in ["speaker_0", "speaker_1", "speaker_2", "Unattributed"] {
            assert!(!granular.markdown.contains(leaked));
        }

        // SRT/VTT retain raw native speaker IDs unchanged.
        let srt = export_format(Format::Srt, &compact, &fragmented);
        assert!(srt.contains("speaker_0: Welcome back."));
        assert!(srt.contains("speaker_2: Let's begin."));
        assert!(srt.contains("speaker_1: Glad to be here."));

        // Legacy compact-v1 and granular-v1 documents (with speaker labels + Source fingerprint + Speaker mapping)
        // are recognized and rejected by strict v2 verify_blocks, while remaining parseable via legacy v1 readback.
        let seg_fp = &compact.segments_fingerprint;
        let map_fp = format!("blake3:{}", "a".repeat(64));
        let legacy_compact = [
            (
                "paragraph",
                format!(
                    "Source: https://example.org/ep1\nEpisode: {ep}\nPublisher: Host\nPublished: 20261201\nDuration: 00:01:00.500\nASR: ElevenLabs / scribe_v3\nASR revision: r1\nSchema: compact-v1\nSegments: 4 (S00001–S00004)\nSource fingerprint: {seg_fp}\nSpeaker mapping: {map_fp}\nSpeaker IDs are local to each numbered part."
                ),
            ),
            ("heading_2", "Full transcript".into()),
            (
                "paragraph",
                "00:00:00 | John Greer (speaker_0) | S00001\nWelcome back.".into(),
            ),
            (
                "paragraph",
                "00:00:01 | John Greer (speaker_2) | S00002\nLet's begin.".into(),
            ),
            (
                "paragraph",
                "00:00:02 | speaker_1 | S00003\nGlad to be here.".into(),
            ),
            (
                "paragraph",
                "00:00:03 | Unattributed | S00004\nAudience reaction.".into(),
            ),
            (
                "paragraph",
                format!(
                    "END OF TRANSCRIPT | Episode: {ep} | Revision: r1 | Schema: compact-v1 | Segments: 4 (S00001–S00004) | Source fingerprint: {seg_fp}"
                ),
            ),
        ];
        let legacy_refs: Vec<(&str, &str)> = legacy_compact
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();
        let err = verify_blocks(&legacy_refs, ep, "r1", &compact.asr_fingerprint, seg_fp)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("legacy schema compact-v1"),
            "unexpected error: {err}"
        );
        assert_eq!(verify_legacy_v1_blocks(&legacy_refs, ep, "r1", seg_fp)?, 4);

        let legacy_granular = [
            (
                "paragraph",
                format!(
                    "Source: https://example.org/ep1\nEpisode: {ep}\nPublisher: Host\nPublished: 20261201\nDuration: 00:01:00.500\nASR: ElevenLabs / scribe_v3\nASR revision: r1\nSchema: granular-v1\nSegments: 1 (S00001)\nSource fingerprint: {seg_fp}"
                ),
            ),
            ("heading_2", "Full transcript".into()),
            (
                "paragraph",
                "S00001 [00:00:00.000] speaker_0\nWelcome back.".into(),
            ),
            (
                "paragraph",
                format!(
                    "END OF TRANSCRIPT | Episode: {ep} | Revision: r1 | Schema: granular-v1 | Segments: 1 (S00001) | Source fingerprint: {seg_fp}"
                ),
            ),
        ];
        let legacy_g_refs: Vec<(&str, &str)> = legacy_granular
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();
        let g_err = verify_blocks(&legacy_g_refs, ep, "r1", &compact.asr_fingerprint, seg_fp)
            .unwrap_err()
            .to_string();
        assert!(
            g_err.contains("legacy schema granular-v1"),
            "unexpected error: {g_err}"
        );
        assert_eq!(
            verify_legacy_v1_blocks(&legacy_g_refs, ep, "r1", seg_fp)?,
            1
        );
        Ok(())
    }

    #[test]
    fn differential_raw_asr_compact_vs_granular_preserves_content_and_fingerprints() -> Result<()> {
        // Synthetic raw ElevenLabs response covering contractions, split punctuation, CJK, and None speaker.
        let raw_json = serde_json::json!({
            "text": "Don't detect it, wait! It's nuclear treaty. 你好，世界！ 没问题。",
            "words": [
                {"text": "Don't", "start": 0.0, "end": 0.4, "speaker_id": "speaker_0"},
                {"text": " "},
                {"text": "detect", "start": 0.5, "end": 0.9, "speaker_id": "speaker_0"},
                {"text": " "},
                {"text": "it", "start": 1.0, "end": 1.2, "speaker_id": "speaker_0"},
                {"text": ",", "start": 1.2, "end": 1.25, "speaker_id": "speaker_0"},
                {"text": " "},
                {"text": "wait", "start": 3.0, "end": 3.4, "speaker_id": "speaker_0"},
                {"text": "!", "start": 3.4, "end": 3.5, "speaker_id": "speaker_0"},
                {"text": " "},
                {"text": "It's", "start": 3.6, "end": 3.9, "speaker_id": "speaker_0"},
                {"text": " "},
                {"text": "nuclear", "start": 4.0, "end": 4.5, "speaker_id": "speaker_0"},
                {"text": " "},
                {"text": "treaty", "start": 4.6, "end": 5.0, "speaker_id": "speaker_0"},
                {"text": ".", "start": 5.0, "end": 5.1, "speaker_id": "speaker_0"},
                {"text": " "},
                {"text": "你好", "start": 5.5, "end": 6.0, "speaker_id": null},
                {"text": "，", "start": 6.0, "end": 6.1, "speaker_id": null},
                {"text": "世界", "start": 7.7, "end": 8.2, "speaker_id": null},
                {"text": "！", "start": 8.2, "end": 8.3, "speaker_id": null},
                {"text": " "},
                {"text": "没问题", "start": 8.5, "end": 9.0, "speaker_id": null},
                {"text": "。", "start": 9.0, "end": 9.1, "speaker_id": null}
            ]
        });
        let raw_bytes = serde_json::to_vec(&raw_json)?;
        let part = crate::media::Part {
            start: 0.0,
            end: 10.0,
            kept: vec![],
            samples: None,
        };
        let resp1: Response = serde_json::from_slice(&raw_bytes)?;
        let resp2: Response = serde_json::from_slice(&raw_bytes)?;
        let segs1 = segments(vec![(resp1, part.clone())])?;
        let segs2 = segments(vec![(resp2, part)])?;
        assert_eq!(serde_json::to_vec(&segs1)?, serde_json::to_vec(&segs2)?);
        assert!(
            segs1.len() >= 4,
            "expected multi-segment split across 1.5s pauses and speaker change"
        );

        let compact = document(&meta(), &prov(), View::Timestamped, &segs1)?;
        let granular = document(&meta(), &prov(), View::Granular, &segs1)?;
        let compact_repeat = document(&meta(), &prov(), View::Timestamped, &segs2)?;

        assert_eq!(compact.markdown, compact_repeat.markdown);
        assert_eq!(compact.blocks, compact_repeat.blocks);
        assert_eq!(compact.asr_fingerprint, granular.asr_fingerprint);
        assert_eq!(compact.segments_fingerprint, granular.segments_fingerprint);
        assert_ne!(compact.asr_fingerprint, compact.segments_fingerprint);

        let body_text = |doc: &Document| -> Vec<String> {
            doc.blocks[2..doc.blocks.len() - 1]
                .iter()
                .map(|(_, text)| text.split_once('\n').unwrap().1.to_owned())
                .collect()
        };
        let compact_bodies = body_text(&compact);
        let granular_bodies = body_text(&granular);
        assert!(compact_bodies.len() < granular_bodies.len());

        // Non-whitespace character sequence is byte-for-byte identical across views.
        let compact_chars: String = compact_bodies
            .iter()
            .flat_map(|s| s.chars().filter(|c| !c.is_whitespace()))
            .collect();
        let granular_chars: String = granular_bodies
            .iter()
            .flat_map(|s| s.chars().filter(|c| !c.is_whitespace()))
            .collect();
        assert_eq!(compact_chars, granular_chars);
        assert!(
            compact_bodies
                .iter()
                .any(|b| b.contains("Don't detect it,"))
        );
        assert!(
            compact_bodies
                .iter()
                .any(|b| b.contains("It's nuclear treaty."))
        );
        assert!(compact_bodies.iter().any(|b| b.contains("你好，世界！")));

        // Distinct raw ASR text changes both ASR fingerprint and segments fingerprint.
        let alt_json = serde_json::json!({
            "text": "Don't perfect it, wait! It's Lisbon Treaty. 你好，世界！ 没问题。",
            "words": [
                {"text": "Don't", "start": 0.0, "end": 0.4, "speaker_id": "speaker_0"},
                {"text": " "},
                {"text": "perfect", "start": 0.5, "end": 0.9, "speaker_id": "speaker_0"},
                {"text": " "},
                {"text": "it", "start": 1.0, "end": 1.2, "speaker_id": "speaker_0"},
                {"text": ",", "start": 1.2, "end": 1.25, "speaker_id": "speaker_0"},
                {"text": " "},
                {"text": "wait", "start": 3.0, "end": 3.4, "speaker_id": "speaker_0"},
                {"text": "!", "start": 3.4, "end": 3.5, "speaker_id": "speaker_0"},
                {"text": " "},
                {"text": "It's", "start": 3.6, "end": 3.9, "speaker_id": "speaker_0"},
                {"text": " "},
                {"text": "Lisbon", "start": 4.0, "end": 4.5, "speaker_id": "speaker_0"},
                {"text": " "},
                {"text": "Treaty", "start": 4.6, "end": 5.0, "speaker_id": "speaker_0"},
                {"text": ".", "start": 5.0, "end": 5.1, "speaker_id": "speaker_0"},
                {"text": " "},
                {"text": "你好", "start": 5.5, "end": 6.0, "speaker_id": null},
                {"text": "，", "start": 6.0, "end": 6.1, "speaker_id": null},
                {"text": "世界", "start": 7.7, "end": 8.2, "speaker_id": null},
                {"text": "！", "start": 8.2, "end": 8.3, "speaker_id": null},
                {"text": " "},
                {"text": "没问题", "start": 8.5, "end": 9.0, "speaker_id": null},
                {"text": "。", "start": 9.0, "end": 9.1, "speaker_id": null}
            ]
        });
        let alt_resp: Response = serde_json::from_value(alt_json)?;
        let alt_segs = segments(vec![(
            alt_resp,
            crate::media::Part {
                start: 0.0,
                end: 10.0,
                kept: vec![],
                samples: None,
            },
        )])?;
        let alt_asr_fp = format!("blake3:{}", "2".repeat(64));
        let mut alt_prov = prov();
        alt_prov.asr_fingerprint = &alt_asr_fp;
        let alt_doc = document(&meta(), &alt_prov, View::Timestamped, &alt_segs)?;
        assert_ne!(alt_doc.asr_fingerprint, compact.asr_fingerprint);
        assert_ne!(alt_doc.segments_fingerprint, compact.segments_fingerprint);
        Ok(())
    }

    #[test]
    fn compact_paragraphs_align_with_native_chapter_boundaries() -> Result<()> {
        let ep = "Example-ep1-1234567890ab";

        // 1. Chapter start inside a previously mergeable same-speaker span yields 2 contiguous paragraphs.
        let span = [
            seg(1, 0.0, 1.8, Some("speaker_0"), "Opening remark."),
            seg(2, 2.0, 3.8, Some("speaker_0"), "Still opening."),
            seg(3, 4.0, 5.8, Some("speaker_0"), "Main topic starts."),
            seg(4, 6.0, 7.8, Some("speaker_0"), "Main topic continues."),
        ];
        let no_chap_doc = document(&meta(), &prov(), View::Timestamped, &span)?;
        assert_eq!(no_chap_doc.blocks.len(), 4);
        assert_eq!(
            no_chap_doc.blocks[2].1,
            "00:00:00 | S00001–S00004\nOpening remark. Still opening. Main topic starts. Main topic continues."
        );

        let mut split_meta = meta();
        split_meta.chapters = Some(vec![
            Chapter {
                start_time: 0.0,
                end_time: Some(4.0),
                title: Some("Intro".into()),
            },
            Chapter {
                start_time: 4.0,
                end_time: Some(60.5),
                title: Some("Main Topic".into()),
            },
        ]);
        let split_doc = document(&split_meta, &prov(), View::Timestamped, &span)?;
        // Fingerprints and SRT/VTT stay identical to the no-chapter baseline.
        assert_eq!(split_doc.asr_fingerprint, no_chap_doc.asr_fingerprint);
        assert_eq!(
            split_doc.segments_fingerprint,
            no_chap_doc.segments_fingerprint
        );
        assert_eq!(
            export_format(Format::Srt, &split_doc, &span),
            export_format(Format::Srt, &no_chap_doc, &span)
        );
        assert_eq!(
            export_format(Format::Vtt, &split_doc, &span),
            export_format(Format::Vtt, &no_chap_doc, &span)
        );

        // Chapters index and compact blocks share exact aligned ranges in both Notion blocks and Markdown.
        assert_eq!(
            split_doc.blocks[2].1,
            "- 00:00:00 Intro (S00001–S00002)\n- 00:00:04 Main Topic (S00003–S00004)"
        );
        assert_eq!(
            split_doc.blocks[4].1,
            "00:00:00 | S00001–S00002\nOpening remark. Still opening."
        );
        assert_eq!(
            split_doc.blocks[5].1,
            "00:00:04 | S00003–S00004\nMain topic starts. Main topic continues."
        );
        assert!(split_doc.markdown.contains("**00:00:00 | S00001–S00002**"));
        assert!(split_doc.markdown.contains("**00:00:04 | S00003–S00004**"));
        let split_paras = paragraphs(
            &span,
            &chapter_boundaries(&chapter_entries(&split_meta, 60.5, &span), span.len()),
        );
        assert_lossless_coverage(&span, &split_paras);
        let refs: Vec<(&str, &str)> = split_doc
            .blocks
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();
        assert_eq!(
            verify_blocks(
                &refs,
                ep,
                "r1",
                &split_doc.asr_fingerprint,
                &split_doc.segments_fingerprint,
            )?,
            4
        );

        // 2. Chapter boundary falling inside a segment does not split/renumber canonical segments.
        let subseg = [
            seg(1, 0.0, 2.0, Some("speaker_0"), "Alpha."),
            seg(2, 2.2, 6.0, Some("speaker_0"), "Spans five seconds."),
            seg(3, 6.2, 8.0, Some("speaker_0"), "After boundary."),
            seg(4, 8.2, 10.0, Some("speaker_0"), "Ending."),
        ];
        let mut sub_meta = meta();
        sub_meta.chapters = Some(vec![
            Chapter {
                start_time: 0.0,
                end_time: Some(5.0),
                title: Some("Part 1".into()),
            },
            Chapter {
                start_time: 5.0,
                end_time: None,
                title: Some("Part 2".into()),
            },
        ]);
        let sub_chapters = chapter_entries(&sub_meta, 60.5, &subseg);
        assert_eq!(sub_chapters[0].range, Some((1, 2)));
        assert_eq!(sub_chapters[1].range, Some((3, 4)));
        let sub_paras = paragraphs(&subseg, &chapter_boundaries(&sub_chapters, subseg.len()));
        assert_lossless_coverage(&subseg, &sub_paras);
        assert_eq!(sub_paras.len(), 2);
        assert_eq!((sub_paras[0].first_id, sub_paras[0].last_id), (1, 2));
        assert_eq!((sub_paras[1].first_id, sub_paras[1].last_id), (3, 4));

        // 3. Leading, middle, and trailing gaps between chapters never merge backward/forward into chapters.
        let gapped = [
            seg(1, 0.0, 1.0, Some("s0"), "Cold open."),
            seg(2, 2.0, 3.0, Some("s0"), "Ch1 A."),
            seg(3, 3.2, 4.0, Some("s0"), "Ch1 B."),
            seg(4, 5.2, 6.0, Some("s0"), "Gap interlude."),
            seg(5, 7.0, 8.0, Some("s0"), "Ch2."),
            seg(6, 9.2, 10.0, Some("s0"), "Postscript."),
        ];
        let mut gap_meta = meta();
        gap_meta.chapters = Some(vec![
            Chapter {
                start_time: 2.0,
                end_time: Some(5.0),
                title: Some("Chapter 1".into()),
            },
            Chapter {
                start_time: 7.0,
                end_time: Some(9.0),
                title: Some("Chapter 2".into()),
            },
        ]);
        let gap_chapters = chapter_entries(&gap_meta, 60.5, &gapped);
        assert_eq!(gap_chapters[0].range, Some((2, 3)));
        assert_eq!(gap_chapters[1].range, Some((5, 5)));
        let gap_paras = paragraphs(&gapped, &chapter_boundaries(&gap_chapters, gapped.len()));
        assert_lossless_coverage(&gapped, &gap_paras);
        let gap_ranges: Vec<(usize, usize)> =
            gap_paras.iter().map(|p| (p.first_id, p.last_id)).collect();
        assert_eq!(gap_ranges, vec![(1, 1), (2, 3), (4, 4), (5, 5), (6, 6)]);

        // 4. Overlapping and duplicate chapters normalize deterministically without overlapping ranges.
        let overlap_segs = [
            seg(1, 0.0, 1.5, Some("s0"), "One."),
            seg(2, 2.0, 3.5, Some("s0"), "Two."),
            seg(3, 4.0, 5.5, Some("s0"), "Three."),
            seg(4, 6.0, 7.5, Some("s0"), "Four."),
            seg(5, 10.02, 11.0, Some("s0"), "EOF rounding."),
        ];
        let mut ov_meta = meta();
        ov_meta.chapters = Some(vec![
            Chapter {
                start_time: 0.0,
                end_time: Some(6.0), // overlaps chapter at 4.0 -> clamped to 4.0
                title: Some("Intro".into()),
            },
            Chapter {
                start_time: 0.0,
                end_time: Some(6.0), // exact duplicate -> deduplicated
                title: Some("Intro".into()),
            },
            Chapter {
                start_time: 4.0,
                end_time: Some(8.0), // same start_time as next -> clamped to empty
                title: Some("Core".into()),
            },
            Chapter {
                start_time: 4.0,
                end_time: Some(10.0), // final chapter reaching duration EOF (10.0) captures 10.02
                title: Some("Core Final".into()),
            },
        ]);
        let mut eof_prov = prov();
        eof_prov.duration = 10.0;
        let ov_chapters = chapter_entries(&ov_meta, eof_prov.duration, &overlap_segs);
        assert_eq!(ov_chapters.len(), 3);
        assert_eq!(ov_chapters[0].title, "Intro");
        assert_eq!(ov_chapters[0].range, Some((1, 2)));
        assert_eq!(ov_chapters[1].title, "Core");
        assert_eq!(ov_chapters[1].range, None);
        assert_eq!(ov_chapters[2].title, "Core Final");
        assert_eq!(ov_chapters[2].range, Some((3, 5)));
        let ov_paras = paragraphs(
            &overlap_segs,
            &chapter_boundaries(&ov_chapters, overlap_segs.len()),
        );
        assert_lossless_coverage(&overlap_segs, &ov_paras);
        let ov_ranges: Vec<(usize, usize)> =
            ov_paras.iter().map(|p| (p.first_id, p.last_id)).collect();
        assert_eq!(ov_ranges, vec![(1, 2), (3, 4), (5, 5)]); // seg 5 also splits on >=2.5s pause (10.02 - 7.5)
        let ov_doc = document(&ov_meta, &eof_prov, View::Timestamped, &overlap_segs)?;
        let refs: Vec<(&str, &str)> = ov_doc
            .blocks
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();
        assert_eq!(
            verify_blocks(
                &refs,
                ep,
                "r1",
                &ov_doc.asr_fingerprint,
                &ov_doc.segments_fingerprint,
            )?,
            5
        );
        Ok(())
    }

    #[test]
    fn escape_unescape_exact_inverse_on_specials_quotes_negations_cjk_and_events() {
        let cases = [
            "",
            "plain text",
            ESCAPED_CHARS,
            r"\ ` * _ { } [ ] < > # ! | ~",
            r"\\ \* \_ \\* \\a trailing\",
            r#""Don't do it!" she said — it's *not* _never_ `code` {a|b} <1> #2 ~3."#,
            "[laughing] [indistinct background chatter] (applause)",
            "你好，世界！“不要忽略否定词”——[笑声] `Rust_CLI` <v2> #14 | 100%~",
        ];
        for sample in cases {
            let escaped = escape(sample);
            assert_eq!(
                unescape(&escaped),
                sample,
                "round-trip failed for {sample:?} (escaped={escaped:?})"
            );
        }
        // Unescaped stray backslash before non-special char or EOF is preserved safely.
        assert_eq!(unescape(r"a\zb"), r"a\zb");
        assert_eq!(unescape(r"tail\"), r"tail\");
    }

    #[test]
    fn parse_canonical_markdown_roundtrip_and_corruption_rejections() -> Result<()> {
        let ep = "Example-ep_1-1234567890ab";
        let mut m = meta();
        m.title = r#"<Talk> *Special* _Title_ [1] `Code` \ ~ | #!"#.into();
        m.uploader = Some(r"Host_Name <Team>".into());
        m.webpage_url = "https://example.org/ep_1".into();
        m.chapters = Some(vec![
            Chapter {
                start_time: 0.0,
                end_time: Some(3.0),
                title: Some("Intro <1> [A]".into()),
            },
            Chapter {
                start_time: 3.0,
                end_time: None,
                title: Some("Main *Part*".into()),
            },
        ]);
        let segs = vec![
            seg(1, 0.0, 1.0, Some("speaker_0"), r#""Don't" *stop* _now_."#),
            seg(2, 1.2, 2.0, Some("speaker_0"), "[laughing] `ok` <1> | ~ \\"),
            seg(3, 3.2, 4.0, Some("speaker_1"), "你好，世界！"),
            seg(4, 4.2, 5.0, Some("speaker_1"), "[applause]"),
        ];
        let mut p = prov();
        p.episode = ep;
        let doc = document(&m, &p, View::Timestamped, &segs)?;
        let parsed = parse_canonical_markdown(
            &doc.markdown,
            ep,
            "r1",
            &doc.asr_fingerprint,
            &doc.segments_fingerprint,
        )?;
        assert_eq!(parsed.title, m.title);
        assert_eq!(parsed.source, "https://example.org/ep_1");
        assert_eq!(parsed.episode, ep);
        assert_eq!(parsed.publisher, "Host_Name <Team>");
        assert_eq!(parsed.published, "20261201");
        assert_eq!(parsed.duration, "00:01:00.500");
        assert_eq!(parsed.asr, "ElevenLabs / scribe_v3");
        assert_eq!(parsed.revision, "r1");
        assert_eq!(parsed.asr_fingerprint, doc.asr_fingerprint);
        assert_eq!(parsed.segments_fingerprint, doc.segments_fingerprint);
        assert_eq!(parsed.segment_count, 4);
        // Chapters stay outside entries; entries have exact unescaped bodies.
        assert_eq!(
            parsed.entries,
            vec![
                ParsedEntry {
                    start: "00:00:00".into(),
                    first_id: 1,
                    last_id: 2,
                    text: r#""Don't" *stop* _now_. [laughing] `ok` <1> | ~ \"#.into(),
                },
                ParsedEntry {
                    start: "00:00:03".into(),
                    first_id: 3,
                    last_id: 4,
                    text: "你好，世界！ [applause]".into(),
                },
            ]
        );

        // Formatting-only header line breaks and extra blank lines parse identically.
        let reformatted = doc
            .markdown
            .replace("  \n", "\n")
            .replace("## Full transcript\n\n", "\n## Full transcript\n\n\n");
        let reparsed = parse_canonical_markdown(
            &reformatted,
            ep,
            "r1",
            &doc.asr_fingerprint,
            &doc.segments_fingerprint,
        )?;
        assert_eq!(reparsed, parsed);

        // Empty and single-segment canonical Markdown round-trip cleanly.
        let empty = document(&meta(), &p, View::Timestamped, &[])?;
        let empty_parsed = parse_canonical_markdown(
            &empty.markdown,
            ep,
            "r1",
            &empty.asr_fingerprint,
            &empty.segments_fingerprint,
        )?;
        assert_eq!(empty_parsed.segment_count, 0);
        assert!(empty_parsed.entries.is_empty());

        let single = document(
            &meta(),
            &p,
            View::Timestamped,
            &[seg(1, 0.0, 1.0, None, "Only line.")],
        )?;
        let single_parsed = parse_canonical_markdown(
            &single.markdown,
            ep,
            "r1",
            &single.asr_fingerprint,
            &single.segments_fingerprint,
        )?;
        assert_eq!(single_parsed.segment_count, 1);
        assert_eq!(single_parsed.entries.len(), 1);
        assert_eq!(single_parsed.entries[0].text, "Only line.");

        // Reject granular-v2 Markdown.
        let granular = document(&m, &p, View::Granular, &segs)?;
        assert!(
            parse_canonical_markdown(
                &granular.markdown,
                ep,
                "r1",
                &granular.asr_fingerprint,
                &granular.segments_fingerprint,
            )
            .is_err()
        );

        let check = |md: &str| {
            parse_canonical_markdown(
                md,
                ep,
                "r1",
                &doc.asr_fingerprint,
                &doc.segments_fingerprint,
            )
        };

        // Missing title / wrong heading / missing terminal / stray trailer / CR.
        assert!(check(doc.markdown.strip_prefix("# ").unwrap()).is_err());
        assert!(check(&doc.markdown.replace("## Full transcript\n\n", "")).is_err());
        assert!(check(doc.markdown.split("\nEND OF TRANSCRIPT").next().unwrap()).is_err());
        assert!(check(&format!("{}\nstray trailer\n", doc.markdown)).is_err());
        assert!(check(&doc.markdown.replace('\n', "\r\n")).is_err());

        // Speaker label leaked in locator.
        assert!(
            check(&doc.markdown.replace(
                "**00:00:00 | S00001–S00002**",
                "**00:00:00 | speaker_0 | S00001–S00002**"
            ))
            .is_err()
        );

        // Missing middle/last entry (truncated) and overlapping/out-of-order range.
        assert!(
            check(&doc.markdown.replace(
                "**00:00:03 | S00003–S00004**\n\n你好，世界！ \\[applause\\]\n\n",
                ""
            ))
            .is_err()
        );
        assert!(
            check(&doc.markdown.replace(
                "**00:00:03 | S00003–S00004**",
                "**00:00:03 | S00002–S00004**"
            ))
            .is_err()
        );

        // Missing body or whitespace-only body.
        assert!(check(&doc.markdown.replace("你好，世界！ \\[applause\\]", "   ")).is_err());
        assert!(check(&doc.markdown.replace("\n\n你好，世界！ \\[applause\\]", "")).is_err());

        // Corrupted chapter line (out-of-range segment ID).
        assert!(check(&doc.markdown.replace("(S00003–S00004)", "(S00003–S00009)")).is_err());

        // Mismatched expected identity / fingerprints.
        let other_fp = format!("blake3:{}", "0".repeat(64));
        assert!(
            parse_canonical_markdown(
                &doc.markdown,
                "Wrong-ep-000000000000",
                "r1",
                &doc.asr_fingerprint,
                &doc.segments_fingerprint,
            )
            .is_err()
        );
        assert!(
            parse_canonical_markdown(
                &doc.markdown,
                ep,
                "r2",
                &doc.asr_fingerprint,
                &doc.segments_fingerprint,
            )
            .is_err()
        );
        assert!(
            parse_canonical_markdown(
                &doc.markdown,
                ep,
                "r1",
                &other_fp,
                &doc.segments_fingerprint,
            )
            .is_err()
        );
        assert!(
            parse_canonical_markdown(&doc.markdown, ep, "r1", &doc.asr_fingerprint, &other_fp,)
                .is_err()
        );

        // Escaped pipe separator spoofing in terminal marker is rejected.
        assert!(
            check(&doc.markdown.replace(
                "END OF TRANSCRIPT | Episode:",
                r"END OF TRANSCRIPT \| Episode:"
            ))
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn render_and_parse_translated_markdown_roundtrip_and_rejections() -> Result<()> {
        let ep = "Example-ep_1-1234567890ab";
        let mut m = meta();
        m.title = r#"<Talk> *Special* _Title_"#.into();
        m.uploader = Some("Host_Name".into());
        m.chapters = Some(vec![Chapter {
            start_time: 0.0,
            end_time: None,
            title: Some("Chapter One".into()),
        }]);
        let segs = vec![
            seg(1, 0.0, 1.0, Some("speaker_0"), "Don't do it."),
            seg(2, 1.2, 2.0, Some("speaker_0"), "[laughing]"),
            seg(3, 2.5, 3.5, Some("speaker_1"), "Second turn."),
        ];
        let mut p = prov();
        p.episode = ep;
        let canonical = document(&m, &p, View::Timestamped, &segs)?;
        let src_doc = parse_canonical_markdown(
            &canonical.markdown,
            ep,
            "r1",
            &canonical.asr_fingerprint,
            &canonical.segments_fingerprint,
        )?;
        let translated_entries = vec![
            ParsedEntry {
                start: src_doc.entries[0].start.clone(),
                first_id: src_doc.entries[0].first_id,
                last_id: src_doc.entries[0].last_id,
                text: "“不要这样做。” [笑声] *保留* `标记` <1> | ~ \\".into(),
            },
            ParsedEntry {
                start: src_doc.entries[1].start.clone(),
                first_id: src_doc.entries[1].first_id,
                last_id: src_doc.entries[1].last_id,
                text: "第二段。".into(),
            },
        ];

        let translated_md =
            render_translated_markdown(&src_doc, "zh", "hymt", &translated_entries)?;
        assert!(translated_md.contains("Schema: translated-v1"));
        assert!(translated_md.contains("Language: zh"));
        assert!(translated_md.contains("Translator: hymt"));
        assert!(!translated_md.contains("## Chapters"));
        assert!(!translated_md.contains("speaker_0"));
        assert!(!translated_md.contains("speaker_1"));

        let parsed = parse_translated_markdown(
            &translated_md,
            ep,
            "r1",
            &canonical.asr_fingerprint,
            &canonical.segments_fingerprint,
            "zh",
        )?;
        assert_eq!(parsed.title, m.title);
        assert_eq!(parsed.episode, ep);
        assert_eq!(parsed.segment_count, 3);
        assert_eq!(parsed.entries, translated_entries);

        // Formatting-only header line breaks and extra blank lines parse identically.
        let reformatted = translated_md
            .replace("  \n", "\n")
            .replace("## Full transcript\n\n", "\n## Full transcript\n\n\n");
        assert_eq!(
            parse_translated_markdown(
                &reformatted,
                ep,
                "r1",
                &canonical.asr_fingerprint,
                &canonical.segments_fingerprint,
                "zh",
            )?,
            parsed
        );

        // Empty episode translates and parses cleanly.
        let empty = document(&meta(), &p, View::Timestamped, &[])?;
        let empty_src = parse_canonical_markdown(
            &empty.markdown,
            ep,
            "r1",
            &empty.asr_fingerprint,
            &empty.segments_fingerprint,
        )?;
        let empty_tr = render_translated_markdown(&empty_src, "en", "hymt", &[])?;
        let empty_parsed = parse_translated_markdown(
            &empty_tr,
            ep,
            "r1",
            &empty.asr_fingerprint,
            &empty.segments_fingerprint,
            "en",
        )?;
        assert_eq!(empty_parsed.segment_count, 0);
        assert!(empty_parsed.entries.is_empty());

        let check = |md: &str| {
            parse_translated_markdown(
                md,
                ep,
                "r1",
                &canonical.asr_fingerprint,
                &canonical.segments_fingerprint,
                "zh",
            )
        };

        // Reject wrong schema, canonical Markdown, wrong language, wrong translator, extra field, chapters.
        assert!(check(&canonical.markdown).is_err());
        assert!(
            parse_translated_markdown(
                &translated_md,
                ep,
                "r1",
                &canonical.asr_fingerprint,
                &canonical.segments_fingerprint,
                "en",
            )
            .is_err()
        );
        assert!(check(&translated_md.replace("Language: zh", "Language: en")).is_err());
        assert!(check(&translated_md.replace("Translator: hymt", "Translator: llm")).is_err());
        assert!(
            check(&translated_md.replace(
                "Schema: translated-v1",
                "Schema: translated-v1  \nSpeaker mapping: blake3:0000000000000000000000000000000000000000000000000000000000000000"
            ))
            .is_err()
        );
        assert!(
            check(&translated_md.replace(
                "## Full transcript\n\n",
                "## Chapters\n\n- 00:00:00 Intro (S00001–S00002)\n\n## Full transcript\n\n"
            ))
            .is_err()
        );

        // Reject speaker leak, legacy locator, missing entry, overlap, missing/empty body, bad fingerprints, bad tail.
        assert!(
            check(&translated_md.replace(
                "**00:00:00 | S00001–S00002**",
                "**00:00:00 | speaker_0 | S00001–S00002**"
            ))
            .is_err()
        );
        assert!(
            check(&translated_md.replace(
                "**00:00:00 | S00001–S00002**",
                "**S00001–S00002 [00:00:00.000]**"
            ))
            .is_err()
        );
        assert!(
            check(&translated_md.replace("**00:00:02 | S00003**\n\n第二段。\n\n", "")).is_err()
        );
        assert!(
            check(&translated_md.replace("**00:00:02 | S00003**", "**00:00:02 | S00002–S00003**"))
                .is_err()
        );
        assert!(check(&translated_md.replace("第二段。", "   ")).is_err());
        assert!(check(&translated_md.replace("\n\n第二段。", "")).is_err());
        assert!(check(translated_md.split("\nEND OF TRANSCRIPT").next().unwrap()).is_err());
        assert!(check(&format!("{translated_md}\nstray\n")).is_err());
        assert!(check(&translated_md.replace('\n', "\r\n")).is_err());
        assert!(
            check(&translated_md.replace(
                "END OF TRANSCRIPT | Episode:",
                r"END OF TRANSCRIPT \| Episode:"
            ))
            .is_err()
        );
        let other_fp = format!("blake3:{}", "0".repeat(64));
        assert!(
            parse_translated_markdown(
                &translated_md,
                ep,
                "r1",
                &other_fp,
                &canonical.segments_fingerprint,
                "zh",
            )
            .is_err()
        );
        assert!(
            parse_translated_markdown(
                &translated_md,
                ep,
                "r1",
                &canonical.asr_fingerprint,
                &other_fp,
                "zh",
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn public_source_cleans_trackers_and_omits_private_urls() {
        let mut m = meta();
        m.webpage_url = "https://user:pass@example.org/ep?utm_source=x".into();
        assert_eq!(public_source(&m), "(private URL omitted)");

        m.webpage_url = "https://@example.org/ep".into();
        assert_eq!(public_source(&m), "(private URL omitted)");

        m.webpage_url = "ftp://example.org/ep".into();
        assert_eq!(public_source(&m), "(private URL omitted)");

        m.webpage_url = "not-a-url".into();
        assert_eq!(public_source(&m), "(private URL omitted)");

        m.webpage_url = "https://youtu.be/5iSl7R6DtaE?si=abc&t=12#top".into();
        assert_eq!(
            public_source(&m),
            "https://www.youtube.com/watch?v=5iSl7R6DtaE"
        );

        m.webpage_url =
            "https://twitter.com/miriberkeley/status/2122788506519134377?s=20&t=xyz".into();
        assert_eq!(
            public_source(&m),
            "https://x.com/i/status/2122788506519134377"
        );

        m.webpage_url = "https://example.org/ep?b=2&utm_source=rss&a=1&fbclid=fb#chap".into();
        assert_eq!(public_source(&m), "https://example.org/ep?a=1&b=2");

        m.webpage_url = "https://medium.com/@author/post?utm_source=share".into();
        assert_eq!(public_source(&m), "https://medium.com/@author/post");
    }
}
