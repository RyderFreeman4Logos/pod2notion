//! Project both languages onto the same original-media clock. Never use TTS duration.
use crate::{
    asr,
    edition::{self, Language},
    render::{self, Format, Segment},
    store::{atomic, read},
};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
};

fn units(s: &str) -> usize {
    s.chars().filter(|c| !c.is_whitespace()).count()
}

// Translations have paragraph anchors, not word timestamps. Prefer nearby punctuation
// and whitespace, and leave a long unbroken Latin word intact.
fn boundary(text: &str, goal: usize) -> Option<usize> {
    let mut pos = 0usize;
    let mut best = (usize::MAX, 0);
    for (i, c) in text.char_indices() {
        if !c.is_whitespace() {
            pos += 1;
        }
        let cost = if ".?!。！？".contains(c) {
            0
        } else if ",;:，；：、".contains(c) {
            2
        } else if c.is_whitespace() {
            3
        } else if ('\u{3400}'..='\u{9fff}').contains(&c) {
            5
        } else {
            continue;
        };
        let index = i + c.len_utf8();
        if pos > 0
            && index < text.len()
            && !text[index..].starts_with(['。', '！', '？', '，', '.', '!', '?', ','])
        {
            best = best.min((pos.abs_diff(goal) + cost, index));
        }
    }
    (best.1 != 0).then_some(best.1)
}

fn project(out: &mut Vec<Segment>, original: &[Segment], mut text: &str) {
    let mut left: usize = original.iter().map(|s| units(&s.text)).sum();
    let mut start = original[0].start;
    let mut weight = 0;
    text = text.trim();
    for (i, seg) in original.iter().enumerate() {
        weight += units(&seg.text);
        let split = if i + 1 == original.len() {
            text.len()
        } else {
            let goal = (units(text) * weight + left / 2) / left.max(1);
            let Some(at) = boundary(text, goal) else {
                continue;
            };
            at
        };
        out.push(Segment {
            id: out.len() + 1,
            start,
            end: seg.end,
            speaker: None,
            text: text[..split].trim().to_owned(),
        });
        text = text[split..].trim_start();
        left -= weight;
        weight = 0;
        if let Some(next) = original.get(i + 1) {
            start = next.start;
        }
    }
}

// Some ASR words have zero duration. Merge coincident fragments instead of
// displaying a series of one-millisecond flashes.
fn normalize_times(segs: &mut Vec<Segment>) {
    segs.dedup_by(|next, prev| {
        if next.start <= prev.end + 0.15
            && (prev.end - prev.start < 0.20 || next.end - prev.end < 0.20)
        {
            prev.text.push(' ');
            prev.text.push_str(&next.text);
            prev.end = prev.end.max(next.end);
            true
        } else {
            false
        }
    });
    let mut last = 0.;
    for (index, s) in segs.iter_mut().enumerate() {
        s.id = index + 1;
        s.speaker = None;
        s.start = s.start.max(last);
        s.end = s.end.max(s.start + 0.20);
        last = s.end;
    }
}

// Operator-supplied captions stay attached to the original audio, across retranslations.
fn verified_pair(rev: &Path, audio_hash: &str) -> Result<Option<[PathBuf; 2]>> {
    #[derive(serde::Deserialize)]
    struct Receipt {
        audio_hash: String,
        en_sha256: String,
        zh_sha256: String,
    }
    let dir = rev.join("subtitles");
    let receipt = dir.join("verified.json");
    if !receipt.try_exists()? {
        return Ok(None);
    }
    let proof: Receipt = read(&receipt)?;
    ensure!(
        proof.audio_hash == audio_hash,
        "verified subtitles belong to different audio"
    );
    let files = [dir.join("en.srt"), dir.join("zh.srt")];
    for (path, expected) in files.iter().zip([proof.en_sha256, proof.zh_sha256]) {
        let info = fs::symlink_metadata(path)?;
        ensure!(
            info.is_file() && info.len() > 0 && crate::store::sha256(path)? == expected,
            "verified subtitle checksum mismatch"
        );
    }
    Ok(Some(files))
}

pub(crate) fn prepare(
    rev: &Path,
    translated: &Path,
    target: Language,
    cache_only: bool,
) -> Result<Option<[PathBuf; 2]>> {
    let episode = rev
        .parent()
        .and_then(Path::file_name)
        .and_then(|v| v.to_str())
        .context("missing subtitle episode")?;
    let revision = rev
        .file_name()
        .and_then(|v| v.to_str())
        .context("missing subtitle revision")?;
    let plan: asr::Plan = read(&rev.join("plan.json"))?;
    if let Some(pair) = verified_pair(rev, &plan.audio_hash)? {
        return Ok(Some(pair));
    }
    let parts = asr::replay(rev, &plan)?;
    let other = if target == Language::Zh {
        Language::En
    } else {
        Language::Zh
    };
    let use_original = parts.iter().all(|(r, _)| {
        match r
            .language_code
            .as_deref()
            .or(plan.settings.language.as_deref())
        {
            Some("en" | "eng") => other == Language::En,
            Some("zh" | "cmn" | "zho" | "yue" | "chi") => other == Language::Zh,
            _ => false,
        }
    });
    let mut segs = render::segments(parts)?;
    if segs.is_empty() {
        return Ok(None);
    }
    let fp = asr::source_fingerprint(rev, &plan)?;
    let hash = render::fingerprint(&segs)?;
    let source = render::parse_canonical_markdown(
        &fs::read_to_string(rev.join("transcript.original.md"))?,
        episode,
        revision,
        &fp,
        &hash,
    )?;
    let doc = render::parse_translated_markdown(
        &fs::read_to_string(translated)?,
        episode,
        revision,
        &fp,
        &hash,
        target.code(),
    )?;
    ensure!(
        edition::translated_matches_canonical(&source, &doc) && source.segment_count == segs.len(),
        "subtitle transcript range mismatch"
    );
    let dir = translated
        .parent()
        .context("missing translation directory")?
        .join("subtitles");
    let cache = dir.join(other.code());
    let mut hymt = edition::Hymt::default();
    let mut target_cues = Vec::new();
    let mut extra = Vec::new();
    for (entry, tr) in source.entries.iter().zip(&doc.entries) {
        let span = segs
            .get(entry.first_id - 1..entry.last_id)
            .filter(|s| !s.is_empty())
            .context("invalid subtitle span")?;
        project(&mut target_cues, span, &tr.text);
        if !use_original {
            let missing = if cache_only {
                edition::cached_turn(&cache, &entry.text)?
                    .context("missing cached subtitle translation")?
            } else {
                fs::create_dir_all(&cache)?;
                edition::translate_turn(&mut hymt, &cache, other, &entry.text, false)?
            };
            project(&mut extra, span, &missing.text);
        }
    }
    for track in [&mut segs, &mut target_cues, &mut extra] {
        normalize_times(track);
    }
    let paths = [dir.join("en.srt"), dir.join("zh.srt")];
    for (lang, path) in [Language::En, Language::Zh].into_iter().zip(&paths) {
        let cues = if lang == target {
            &target_cues
        } else if use_original {
            &segs
        } else {
            &extra
        };
        ensure!(
            !cues.is_empty() && cues.iter().all(|c| !c.text.trim().is_empty()),
            "empty subtitle"
        );
        atomic(path, render::subtitle_text(Format::Srt, cues).as_bytes())?;
    }
    Ok(Some(paths))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn seg(t: &str, start: f64, end: f64) -> Segment {
        Segment {
            id: 0,
            text: t.into(),
            start,
            end,
            speaker: Some("s".into()),
        }
    }

    #[test]
    fn manually_timed_tracks_are_atomic_and_bound_to_the_source() -> Result<()> {
        let rev = tempfile::tempdir()?;
        assert!(verified_pair(rev.path(), "audio")?.is_none());
        let dir = rev.path().join("subtitles");
        let en = dir.join("en.srt");
        let zh = dir.join("zh.srt");
        atomic(&en, b"1\n00:00:01,000 --> 00:00:02,000\nTest\n")?;
        atomic(&zh, "1\n00:00:01,000 --> 00:00:02,000\n测试\n".as_bytes())?;
        crate::store::save(
            &dir.join("verified.json"),
            &serde_json::json!({
                "audio_hash":"audio","en_sha256":crate::store::sha256(&en)?,"zh_sha256":crate::store::sha256(&zh)?
            }),
        )?;
        assert_eq!(verified_pair(rev.path(), "audio")?, Some([en, zh.clone()]));
        assert!(verified_pair(rev.path(), "other").is_err());
        atomic(&zh, b"changed")?;
        assert!(verified_pair(rev.path(), "audio").is_err());
        Ok(())
    }

    #[test]
    fn translation_stays_on_source_intervals_and_keeps_all_text() {
        let spans = [seg("Good day.", 1., 3.), seg("Go home.", 9., 11.)];
        let mut cues = Vec::new();
        project(&mut cues, &spans, "早上好。回家吧！");
        normalize_times(&mut cues);
        assert_eq!(
            render::subtitle_text(Format::Srt, &cues),
            "1\n00:00:01,000 --> 00:00:03,000\n早上好。\n\n2\n00:00:09,000 --> 00:00:11,000\n回家吧！\n\n"
        );
        project(&mut cues, &spans, "indivisible");
        assert_eq!(cues.len(), 3);
        assert_eq!((cues[2].start, cues[2].end), (1., 11.));
        assert_eq!(cues[2].text, "indivisible");
    }

    #[test]
    fn overlaps_do_not_drop_words_or_create_zero_length_cues() {
        let mut cues = vec![
            seg("First", 0., 1.5),
            seg("&", 1.5, 1.5),
            seg("second", 1.4, 2.),
            seg("<text>", 5., 5.),
        ];
        normalize_times(&mut cues);
        assert_eq!(cues.len(), 3);
        assert!(cues.iter().all(|s| s.end > s.start && s.speaker.is_none()));
        assert!(cues.windows(2).all(|p| p[0].end <= p[1].start));
        let srt = render::subtitle_text(Format::Srt, &cues);
        assert!(
            srt.contains("First &amp;") && srt.contains("second") && srt.contains("&lt;text&gt;")
        );
    }
}
