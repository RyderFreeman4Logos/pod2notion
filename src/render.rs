use crate::media::Metadata;
use anyhow::{Context, Result, ensure};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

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
#[derive(Deserialize)]
pub struct Response {
    pub text: String,
    words: Vec<Word>,
}
#[derive(Deserialize)]
struct Word {
    text: String,
    start: Option<f64>,
    end: Option<f64>,
    speaker_id: Option<String>,
}
#[derive(Clone, Serialize, Debug)]
pub struct Segment {
    pub id: usize,
    pub start: f64,
    pub end: f64,
    pub speaker: Option<String>,
    pub text: String,
}

pub fn segments(parts: Vec<(Response, crate::media::Part)>) -> Result<Vec<Segment>> {
    let multiple = parts.len() > 1;
    let mut result = Vec::new();
    for (i, (p, part)) in parts.into_iter().enumerate() {
        let mut current: Option<Segment> = None;
        let mut space = String::new();
        let joined: String = p.words.iter().map(|w| w.text.as_str()).collect();
        ensure!(
            joined.split_whitespace().eq(p.text.split_whitespace()),
            "word list differs from transcript; inspect immutable ASR JSON"
        );
        for word in p.words {
            if word.text.trim().is_empty() {
                space.push_str(&word.text);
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
            let speaker = word.speaker_id.map(|s| {
                if multiple {
                    format!("part{}-{s}", i + 1)
                } else {
                    s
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
        }
        result.extend(current);
    }
    Ok(result)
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
pub(crate) fn public_source(m: &Metadata) -> String {
    let clean = m.webpage_url.split('#').next().unwrap_or("");
    let (base, query) = clean.split_once('?').unwrap_or((clean, ""));
    let authority = base
        .split_once("://")
        .and_then(|(_, rest)| rest.split('/').next());
    if authority.is_none_or(|s| s.contains('@')) {
        return "(private URL omitted)".into();
    }
    if m.extractor_key.eq_ignore_ascii_case("youtube")
        && query
            .split('&')
            .any(|q| q.strip_prefix("v=") == Some(&m.id))
    {
        return format!("https://www.youtube.com/watch?v={}", m.id);
    }
    base.to_owned()
}
pub fn header(m: &Metadata, model: &str, d: f64, count: usize) -> String {
    format!(
        "Source: {}\nPublisher: {}\nPublished: {}\nDuration: {}\nASR: ElevenLabs / {model}\nRaw machine transcription · {count} segments",
        public_source(m),
        m.uploader.as_deref().unwrap_or("unknown"),
        m.upload_date.as_deref().unwrap_or("unknown"),
        time(d, '.')
    )
}
pub(crate) fn escape(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if "\\`*_{}[]<>#!|~".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}
pub fn label(s: &Segment) -> String {
    format!(
        "S{:05} [{}] {}",
        s.id,
        time(s.start, '.'),
        s.speaker.as_deref().unwrap_or("Unattributed")
    )
}
pub fn render(fmt: Format, m: &Metadata, head: &str, segs: &[Segment]) -> String {
    let mut out = match fmt {
        Format::Md => format!(
            "# {}\n\n{}\n\n## Full transcript\n\n",
            escape(&m.title.replace(['\r', '\n'], " ")),
            head.lines().map(escape).collect::<Vec<_>>().join("  \n")
        ),
        Format::Vtt => "WEBVTT\n\n".into(),
        Format::Srt => String::new(),
    };
    for s in segs {
        if fmt == Format::Md {
            out.push_str(&format!(
                "**{}**\n\n{}\n\n",
                escape(&label(s)),
                escape(s.text.trim())
            ));
        } else {
            let sep = if fmt == Format::Srt { ',' } else { '.' };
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
    }
    out
}
