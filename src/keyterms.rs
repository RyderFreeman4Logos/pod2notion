use anyhow::{Context, Result, ensure};
use clap::Args;
use icu_normalizer::ComposingNormalizer;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Read,
    path::PathBuf,
};

#[derive(Args, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Options {
    /// Derive a bounded shortlist from cached metadata and any glossary
    #[arg(long = "context-keyterms")]
    #[serde(rename = "enabled")]
    pub enabled: bool,
    /// Read a UTF-8 glossary with one term per line (repeatable)
    #[arg(long = "keyterm-glossary")]
    glossary: Vec<PathBuf>,
    /// Limit the contextual shortlist (default 20, maximum 1000)
    #[arg(long = "keyterm-limit")]
    limit: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct Origin {
    pub term: String,
    pub sources: Vec<String>,
}

fn normal(text: &str) -> String {
    ComposingNormalizer::new_nfkc()
        .normalize(text)
        .to_lowercase()
}

fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric() && !matches!(c, '\'' | '’' | '-' | '+'))
        .map(|word| word.trim_matches(['\'', '’', '-']))
        .filter(|word| word.chars().next().is_some_and(char::is_alphanumeric))
}

fn supported_term(term: &str) -> bool {
    !term.is_empty()
        && term.trim() == term
        && !term.starts_with('-')
        && term.chars().count() <= 50
        && (1..=5).contains(&tokens(&normal(term)).count())
        && !term.contains(['<', '>', '{', '}', '[', ']', '\\'])
        && !term.chars().any(char::is_control)
}

pub(crate) fn validate(model: &str, terms: &[String]) -> Result<()> {
    if terms.is_empty() {
        return Ok(());
    }
    validate_model(model)?;
    ensure!(terms.len() <= 1000, "Scribe accepts at most 1000 keyterms");
    ensure!(
        terms.iter().all(|term| supported_term(term)),
        "Scribe keyterms need 1 to 50 characters and up to five words without reserved characters"
    );
    Ok(())
}

pub(crate) fn validate_model(model: &str) -> Result<()> {
    ensure!(
        matches!(model, "scribe_v3" | "scribe_v2" | "scribe_v2_medical"),
        "keyterms require a supported Scribe batch model"
    );
    Ok(())
}

impl Options {
    pub(crate) fn or(&self, defaults: &Self) -> Self {
        Self {
            enabled: self.enabled || defaults.enabled,
            glossary: if self.glossary.is_empty() {
                defaults.glossary.clone()
            } else {
                self.glossary.clone()
            },
            limit: self.limit.or(defaults.limit),
        }
    }

    pub(crate) fn explicit(&self) -> bool {
        self.enabled || !self.glossary.is_empty() || self.limit.is_some()
    }

    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            self.enabled || !self.explicit(),
            "set --context-keyterms to use a glossary or term limit"
        );
        ensure!(
            self.glossary.len() <= 8,
            "at most eight keyterm glossaries are supported"
        );
        ensure!(
            self.limit.is_none_or(|n| (1..=1000).contains(&n)),
            "keyterm limit must be 1 to 1000"
        );
        Ok(())
    }
}

#[derive(Default)]
struct Candidate {
    weight: u32,
    text: String,
    sources: BTreeMap<String, u32>,
}

fn add(choices: &mut BTreeMap<String, Candidate>, term: &str, source: &str, weight: u32) {
    if !supported_term(term) {
        return;
    }
    let row = choices.entry(normal(term)).or_default();
    if weight > row.weight {
        row.text = term.into();
        row.weight = weight;
    }
    row.sources.entry(source.into()).or_insert(weight);
}

fn name(word: &str) -> bool {
    word.chars().next().is_some_and(char::is_uppercase)
        && word.chars().skip(1).any(char::is_alphabetic)
        && !matches!(
            word,
            "The" | "And" | "With" | "What" | "Why" | "How" | "This" | "That"
        )
}

pub(crate) fn select(meta: &crate::media::Metadata, options: &Options) -> Result<Vec<Origin>> {
    options.validate()?;
    if !options.enabled {
        return Ok(Vec::new());
    }
    let title = meta.title.chars().take(4096).collect::<String>();
    let description = meta
        .description
        .as_deref()
        .unwrap_or("")
        .chars()
        .take(24_000)
        .collect::<String>();
    let mut evidence = Vec::new();
    let mut choices = BTreeMap::new();
    for (fields, from, weight) in [
        (vec![title.as_str()], "title", 40),
        (
            meta.tags
                .as_ref()
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .take(256)
                .filter_map(serde_json::Value::as_str)
                .collect(),
            "tag",
            60,
        ),
        (
            meta.chapters
                .iter()
                .flatten()
                .take(128)
                .filter_map(|c| c.title.as_deref())
                .collect(),
            "chapter",
            28,
        ),
        (vec![description.as_str()], "description", 10),
    ] {
        for text in fields {
            let text = text
                .chars()
                .take(if from == "description" { 24_000 } else { 4096 })
                .collect::<String>();
            let safe = text
                .lines()
                .map(|line| {
                    line.split_whitespace()
                        .map(|word| {
                            let token = normal(word);
                            let plain = token.trim_start_matches(|c: char| !c.is_alphanumeric());
                            if token.contains("://")
                                || plain.starts_with("www.")
                                || plain.starts_with("mailto:")
                                || (token.contains('@') && token.contains('.'))
                            {
                                "|"
                            } else {
                                word
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect::<Vec<_>>()
                .join("|");
            for phrase in safe.split(['|', '｜', ';', '；', '。', '!', '！', '?', '？']) {
                let normalized = normal(phrase);
                evidence.push(format!(
                    " {} ",
                    tokens(&normalized).collect::<Vec<_>>().join(" ")
                ));
                if from == "tag" && safe == phrase {
                    add(&mut choices, phrase.trim(), from, weight);
                }
                let words = tokens(phrase).collect::<Vec<_>>();
                for (i, word) in words.iter().enumerate() {
                    if word.chars().filter(|c| c.is_uppercase()).count() >= 2 {
                        add(&mut choices, word, from, weight);
                    }
                    if name(word) && words.get(i + 1).is_some_and(|next| name(next)) {
                        add(
                            &mut choices,
                            &format!("{} {}", word, words[i + 1]),
                            from,
                            weight,
                        );
                    }
                }
            }
        }
    }
    let mut seen = BTreeSet::new();
    for path in &options.glossary {
        let mut bytes = Vec::new();
        File::open(path)
            .with_context(|| format!("reading glossary {}", path.display()))?
            .take(256 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= 256 * 1024,
            "keyterm glossary exceeds 256 KiB"
        );
        let digest = crate::store::hash(&bytes);
        if !seen.insert(digest.clone()) {
            continue;
        }
        let source = format!("glossary:{digest}");
        for term in std::str::from_utf8(&bytes)?
            .lines()
            .map(str::trim)
            .filter(|term| !term.starts_with('#') && supported_term(term))
        {
            let normalized = normal(term);
            let matched = format!(" {} ", tokens(&normalized).collect::<Vec<_>>().join(" "));
            let cjk = normalized
                .chars()
                .all(|c| matches!(c as u32, 0x3040..=0x30ff | 0x3400..=0x9fff | 0x20000..=0x323af));
            if evidence
                .iter()
                .any(|text| text.contains(&matched) || cjk && text.contains(&normalized))
            {
                add(&mut choices, term, &source, 100);
            }
        }
    }
    let mut rows = choices.into_iter().collect::<Vec<_>>();
    rows.sort_by_cached_key(|(key, row)| {
        (
            std::cmp::Reverse(row.sources.values().sum::<u32>()),
            key.clone(),
        )
    });
    Ok(rows
        .into_iter()
        .take(options.limit.unwrap_or(20))
        .map(|(_, row)| Origin {
            term: row.text,
            sources: row.sources.into_keys().collect(),
        })
        .collect())
}
