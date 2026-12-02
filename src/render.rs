use crate::media::Metadata;
use anyhow::{Context, Result, ensure};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

#[cfg_attr(not(test), allow(dead_code))]
const PAUSE_SPLIT_SECS: f64 = 2.5;
#[cfg_attr(not(test), allow(dead_code))]
const SOFT_SPLIT_CHARS: usize = 700;
#[cfg_attr(not(test), allow(dead_code))]
const HARD_SPLIT_CHARS: usize = 1500;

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
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug, PartialEq)]
pub struct Paragraph {
    pub first_id: usize,
    pub last_id: usize,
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
#[cfg_attr(not(test), allow(dead_code))]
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
#[cfg_attr(not(test), allow(dead_code))]
fn needs_space(prev: &str, next: &str) -> bool {
    match (prev.chars().next_back(), next.chars().next()) {
        (Some(a), Some(b)) => !(is_cjk_join_char(a) && is_cjk_join_char(b)),
        _ => false,
    }
}
#[cfg_attr(not(test), allow(dead_code))]
fn ends_with_sentence_punctuation(s: &str) -> bool {
    s.trim_end_matches(['"', '\'', '”', '’', ')', '）', '】', '」', '』'])
        .chars()
        .next_back()
        .is_some_and(|c| matches!(c, '.' | '?' | '!' | '。' | '？' | '！' | '…'))
}
#[cfg_attr(not(test), allow(dead_code))]
pub fn paragraphs(segs: &[Segment]) -> Vec<Paragraph> {
    let mut out = Vec::new();
    let mut current: Option<(Paragraph, usize, &Segment)> = None;
    for seg in segs {
        let next = seg.text.trim();
        let next_chars = next.chars().count();
        let split = if let Some((p, chars, prev)) = &current {
            let sep = usize::from(needs_space(&p.text, next));
            prev.speaker != seg.speaker
                || seg.id != prev.id + 1
                || seg.start < prev.start
                || seg.start - prev.end >= PAUSE_SPLIT_SECS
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
                    speaker: seg.speaker.clone(),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(id: usize, start: f64, end: f64, speaker: Option<&str>, text: &str) -> Segment {
        Segment {
            id,
            start,
            end,
            speaker: speaker.map(String::from),
            text: text.into(),
        }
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
    fn english_cjk_mixed_joining_and_lossless_coverage() {
        assert!(paragraphs(&[]).is_empty());

        let english = vec![
            seg(1, 0.0, 2.0, Some("speaker_0"), "Hello there,"),
            seg(2, 2.2, 4.0, Some("speaker_0"), "welcome back."),
            seg(3, 4.5, 5.1, Some("speaker_1"), "Thanks!"),
            seg(4, 5.4, 7.0, Some("speaker_0"), "Let's dive in."),
        ];
        let ep = paragraphs(&english);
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
        let zp = paragraphs(&zh);
        assert_lossless_coverage(&zh, &zp);
        assert_eq!(zp.len(), 1);
        assert_eq!(zp[0].text, "你好，今天我们聊模型对齐。好的！");
        assert!(!zp[0].text.contains(' '));

        let ja = vec![
            seg(1, 0.0, 2.0, Some("speaker_0"), "こんにちは。"),
            seg(2, 2.2, 4.0, Some("speaker_0"), "今日は"),
            seg(3, 4.3, 6.0, Some("speaker_0"), "カタカナと漢字。"),
        ];
        let jp = paragraphs(&ja);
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
        let mp = paragraphs(&mixed);
        assert_lossless_coverage(&mixed, &mp);
        assert_eq!(mp.len(), 1);
        assert_eq!(mp[0].text, "我用了 Rust 来写 CLI 工具。非常快。");
    }

    #[test]
    fn split_boundaries_pauses_speakers_ids_times_and_sizes() {
        // Pause boundary: 2.49s merges, 2.5s splits.
        let pauses = vec![
            seg(1, 0.0, 1.0, Some("s0"), "One."),
            seg(2, 3.49, 4.0, Some("s0"), "Two."),
            seg(3, 6.5, 7.0, Some("s0"), "Three."),
        ];
        let pp = paragraphs(&pauses);
        assert_lossless_coverage(&pauses, &pp);
        assert_eq!(pp.len(), 2);
        assert_eq!((pp[0].first_id, pp[0].last_id), (1, 2));
        assert_eq!((pp[1].first_id, pp[1].last_id), (3, 3));

        // Unknown speakers (None) merge with None, never with Some.
        let unknown = vec![
            seg(1, 0.0, 1.0, None, "Anon one."),
            seg(2, 1.5, 2.0, None, "Anon two."),
            seg(3, 2.2, 3.0, Some("speaker_0"), "Named."),
            seg(4, 3.2, 4.0, None, "Anon three."),
        ];
        let up = paragraphs(&unknown);
        assert_lossless_coverage(&unknown, &up);
        assert_eq!(up.len(), 3);
        assert_eq!(
            (up[0].first_id, up[0].last_id, up[0].speaker.as_deref()),
            (1, 2, None)
        );
        assert_eq!(
            (up[1].first_id, up[1].last_id, up[1].speaker.as_deref()),
            (3, 3, Some("speaker_0"))
        );
        assert_eq!(
            (up[2].first_id, up[2].last_id, up[2].speaker.as_deref()),
            (4, 4, None)
        );

        // Multipart speaker prefix change never merges.
        let multipart = vec![
            seg(1, 0.0, 2.0, Some("part1-speaker_0"), "End of part one."),
            seg(2, 2.1, 4.0, Some("part2-speaker_0"), "Start of part two."),
        ];
        let mp = paragraphs(&multipart);
        assert_lossless_coverage(&multipart, &mp);
        assert_eq!(mp.len(), 2);

        // Non-contiguous IDs and backwards timestamps never merge.
        let non_contig = vec![
            seg(1, 0.0, 1.0, Some("s0"), "A"),
            seg(3, 1.1, 2.0, Some("s0"), "B"),
        ];
        assert_eq!(paragraphs(&non_contig).len(), 2);
        let backwards = vec![
            seg(1, 5.0, 6.0, Some("s0"), "A"),
            seg(2, 4.5, 6.5, Some("s0"), "B"),
        ];
        assert_eq!(paragraphs(&backwards).len(), 2);

        // Soft split at >= 700 chars with closing quotes/brackets after sentence punctuation.
        let s700 = format!("{}。」", "汉".repeat(698));
        assert_eq!(s700.chars().count(), 700);
        let soft = vec![
            seg(1, 0.0, 5.0, Some("s0"), &s700),
            seg(2, 5.1, 6.0, Some("s0"), "下一句。"),
        ];
        let sp = paragraphs(&soft);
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
        let lp = paragraphs(&long);
        assert_lossless_coverage(&long, &lp);
        // 400 + 1 + 400 + 1 + 400 = 1202 <= 1500, adding 4th would be 1603 > 1500.
        assert_eq!((lp[0].first_id, lp[0].last_id), (1, 3));
        assert!(lp[0].text.chars().count() <= HARD_SPLIT_CHARS);
        assert_eq!((lp[1].first_id, lp[1].last_id), (4, 5));
        assert!(lp[1].text.chars().count() <= HARD_SPLIT_CHARS);
        assert_eq!((lp[2].first_id, lp[2].last_id), (6, 6));
        assert_eq!(lp[2].text.chars().count(), 1700);
    }
}
