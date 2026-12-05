use crate::{asr, render, store};
use anyhow::{Result, ensure};
use clap::Args;
use serde::Serialize;
use serde_json::Value;
use std::{collections::BTreeMap, io::Write, path::Path};

#[derive(Clone, Copy, Args)]
pub(crate) struct Options {
    /// Native word logprob cutoff used to flag candidates for review
    #[arg(long, default_value_t = -0.4, allow_negative_numbers = true)]
    pub(crate) logprob_cutoff: f64,
    /// Minimum gap on audio actually submitted to the provider, in seconds
    #[arg(long, default_value_t = 5.)]
    pub(crate) gap_seconds: f64,
    /// Display a compact index using segment IDs (up to 100 entries)
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=100))]
    pub(crate) index: Option<u32>,
}

impl Options {
    pub(crate) fn validate(self) -> Result<()> {
        ensure!(
            self.logprob_cutoff.is_finite() && self.logprob_cutoff <= 0.,
            "logprob cutoff must be finite and at most zero"
        );
        ensure!(
            self.gap_seconds.is_finite() && self.gap_seconds > 0.,
            "gap duration must be finite and positive"
        );
        Ok(())
    }
}

#[derive(Serialize, Default)]
struct Coverage {
    words: usize,
    spacing: usize,
    audio_events: usize,
    punctuation: usize,
    unknown_kind: usize,
    valid_word_logprobs: usize,
    missing_word_logprobs: usize,
    invalid_word_logprobs: usize,
    mean_word_logprob: Option<f64>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Reason {
    LowNativeLogprob,
    NumericToken,
    NegationToken,
    ConditionalToken,
    ProperNameShape,
    TechnicalTermShape,
}

impl Reason {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::LowNativeLogprob => "low_native_logprob",
            Self::NumericToken => "numeric_token",
            Self::NegationToken => "negation_token",
            Self::ConditionalToken => "conditional_token",
            Self::ProperNameShape => "proper_name_shape",
            Self::TechnicalTermShape => "technical_term_shape",
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Finding {
    part: usize,
    word_index: usize,
    pub(crate) segment_id: usize,
    pub(crate) source_start: f64,
    pub(crate) source_end: f64,
    logprob: Option<f64>,
    pub(crate) reasons: Vec<Reason>,
}

#[derive(Serialize)]
pub(crate) struct Gap {
    part: usize,
    after_word_index: usize,
    before_word_index: usize,
    after_segment_id: usize,
    pub(crate) before_segment_id: usize,
    pub(crate) source_start: f64,
    pub(crate) source_end: f64,
    submitted_seconds: f64,
    pub(crate) reason: &'static str,
}

fn lexical_reasons(text: &str, reasons: &mut Vec<Reason>) {
    if text.chars().any(char::is_numeric) {
        reasons.push(Reason::NumericToken);
    }
    let token = text.trim_matches(|c: char| !c.is_alphanumeric());
    let lower = token.to_lowercase();
    if matches!(
        lower.as_str(),
        "no" | "not" | "never" | "none" | "neither" | "nor" | "不" | "没" | "無" | "无" | "未"
    ) || lower.ends_with("n't")
        || lower.ends_with("n’t")
    {
        reasons.push(Reason::NegationToken);
    }
    if matches!(
        lower.as_str(),
        "if" | "unless" | "provided" | "assuming" | "如果" | "若" | "除非" | "倘若"
    ) {
        reasons.push(Reason::ConditionalToken);
    }
    let mut chars = token.chars();
    if chars.next().is_some_and(char::is_uppercase) && chars.clone().any(char::is_lowercase) {
        reasons.push(Reason::ProperNameShape);
    }
    if token.chars().filter(|c| c.is_uppercase()).take(2).count() == 2
        || (token.contains('-') && token.chars().any(char::is_alphabetic))
    {
        reasons.push(Reason::TechnicalTermShape);
    }
}

#[derive(Default)]
pub(crate) struct Analysis {
    coverage: Coverage,
    logprob_sum: f64,
    pub(crate) findings: Vec<Finding>,
    pub(crate) gaps: Vec<Gap>,
    previous: Option<(usize, usize, render::WordPosition)>,
}

impl Analysis {
    pub(crate) fn visit(
        &mut self,
        part: usize,
        word_index: usize,
        word: &render::Word,
        pos: Option<render::WordPosition>,
        kept: &[[f64; 2]],
        options: Options,
    ) {
        match word.kind.as_ref().and_then(Value::as_str) {
            Some("spacing") => {
                self.coverage.spacing += 1;
                return;
            }
            Some("audio_event") => {
                self.coverage.audio_events += 1;
                return;
            }
            Some("word") => {}
            _ => {
                self.coverage.unknown_kind += 1;
                return;
            }
        }
        if !word.text.chars().any(char::is_alphanumeric) {
            self.coverage.punctuation += 1;
            return;
        }
        self.coverage.words += 1;
        let logprob = match &word.logprob {
            None => {
                self.coverage.missing_word_logprobs += 1;
                None
            }
            Some(value) => match value.as_f64().filter(|v| v.is_finite() && *v <= 0.) {
                Some(p) => {
                    self.coverage.valid_word_logprobs += 1;
                    self.logprob_sum += p;
                    Some(p)
                }
                None => {
                    self.coverage.invalid_word_logprobs += 1;
                    None
                }
            },
        };
        let Some(pos) = pos else {
            return;
        };
        let mut reasons = Vec::new();
        if logprob.is_some_and(|p| p < options.logprob_cutoff) {
            reasons.push(Reason::LowNativeLogprob);
        }
        lexical_reasons(&word.text, &mut reasons);
        if !reasons.is_empty() {
            self.findings.push(Finding {
                part,
                word_index,
                segment_id: pos.id,
                source_start: pos.start,
                source_end: pos.end,
                logprob,
                reasons,
            });
        }
        if let Some((prev_part, prev_index, prev)) = &self.previous
            && *prev_part == part
            && pos.start > prev.end
        {
            let seconds = if kept.is_empty() {
                pos.start - prev.end
            } else {
                kept.iter()
                    .map(|[a, b]| (pos.start.min(*b) - prev.end.max(*a)).max(0.))
                    .sum()
            };
            if seconds >= options.gap_seconds {
                self.gaps.push(Gap {
                    part,
                    after_word_index: *prev_index,
                    before_word_index: word_index,
                    after_segment_id: prev.id,
                    before_segment_id: pos.id,
                    source_start: prev.end,
                    source_end: pos.start,
                    submitted_seconds: seconds,
                    reason: "long_gap_candidate",
                });
            }
        }
        if !self
            .previous
            .as_ref()
            .is_some_and(|(prev_part, _, prev)| *prev_part == part && prev.end > pos.end)
        {
            self.previous = Some((part, word_index, pos));
        }
    }
}

pub(crate) fn run(
    dir: &Path,
    episode: &str,
    revision: u32,
    options: Options,
    mut output: impl Write,
) -> Result<()> {
    options.validate()?;
    let plan: asr::Plan = store::read(&dir.join("plan.json"))?;
    let parts = asr::replay(dir, &plan)?;
    let asr_fingerprint = asr::source_fingerprint(dir, &plan)?;
    let mut analysis = Analysis::default();
    let segments = render::segments_with_words(&parts, |part, index, word, pos| {
        analysis.visit(part, index, word, pos, &plan.parts[part].kept, options);
    })?;
    let segments_fingerprint = render::fingerprint(&segments)?;
    if analysis.coverage.valid_word_logprobs > 0 {
        let mean = analysis.logprob_sum / analysis.coverage.valid_word_logprobs as f64;
        analysis.coverage.mean_word_logprob = mean.is_finite().then_some(mean);
    }
    let path = dir.join("quality.json");
    store::save(
        &path,
        &serde_json::json!({
            "schema": "quality-v1",
            "episode": episode,
            "revision": revision,
            "asr_fingerprint": asr_fingerprint,
            "segments_fingerprint": segments_fingerprint,
            "parameters": {"logprob_cutoff": options.logprob_cutoff, "gap_seconds": options.gap_seconds},
            "coverage": analysis.coverage,
            "word_candidates": analysis.findings,
            "gap_candidates": analysis.gaps,
        }),
    )?;
    if let Some(limit) = options.index {
        let mut by_segment = BTreeMap::new();
        for f in analysis.findings {
            let row = by_segment
                .entry(f.segment_id)
                .or_insert((false, BTreeMap::new()));
            for r in f.reasons {
                row.0 |= r == Reason::LowNativeLogprob;
                *row.1.entry(r.code()).or_insert(0usize) += 1;
            }
        }
        for gap in analysis.gaps {
            let row = by_segment.entry(gap.before_segment_id).or_default();
            *row.1.entry(gap.reason).or_default() += 1;
        }
        let mut rows: Vec<_> = by_segment.into_iter().collect();
        rows.sort_by_key(|(id, (low, _))| (!low, *id));
        for (id, (_, counts)) in rows.into_iter().take(limit as usize) {
            let details = counts
                .into_iter()
                .map(|(reason, n)| format!("{reason}={n}"))
                .collect::<Vec<_>>();
            writeln!(output, "S{id:05} {}", details.join(" "))?;
        }
    } else {
        writeln!(output, "{}", path.display())?;
    }
    Ok(())
}
