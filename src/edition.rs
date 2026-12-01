use crate::{Transcript, media, render, store::*};
use anyhow::{Context, Result, ensure};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Clone, Copy, ValueEnum)]
pub enum Language {
    Zh,
    En,
}
impl Language {
    fn code(self) -> &'static str {
        match self {
            Self::Zh => "zh",
            Self::En => "en",
        }
    }
    fn voice_catalog(self) -> (&'static str, usize) {
        match self {
            Self::Zh => (include_str!("../voices/zh.txt"), 2),
            Self::En => (include_str!("../voices/en.txt"), 1),
        }
    }
}
#[derive(Args, Default)]
pub struct Edition {
    /// Translate the transcript with hymt into this language
    #[arg(long, value_enum)]
    pub translate: Option<Language>,
    /// Synthesize the translation with md2audio
    #[arg(long, requires = "translate")]
    audio: bool,
    /// Edge voice, repeat to rotate voices by speaker
    #[arg(long,requires="audio",value_parser=voice_name)]
    voice: Vec<String>,
    /// Start a fresh translation and bypass hymt cache for its unfinished turns
    #[arg(long, requires = "translate")]
    retranslate: bool,
    /// Synthesize again, bypassing the md2audio turn cache
    #[arg(long, requires = "audio")]
    resynthesize: bool,
}
fn voice_name(value: &str) -> Result<String, String> {
    let stem = value.strip_suffix(".mp3").unwrap_or(value);
    let name = stem
        .strip_prefix("TW_")
        .or_else(|| stem.strip_prefix("EN_"))
        .unwrap_or(stem);
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err("expected an Edge voice short name".into());
    }
    Ok(name.into())
}

#[derive(Deserialize, Serialize)]
struct Translation {
    text: String,
    blake3: String,
}

fn translate_turn(dir: &Path, lang: Language, source: &str, fresh: bool) -> Result<String> {
    let cache = dir.join(format!("{}.json", hash(source.as_bytes())));
    if cache.exists() {
        let tr: Translation = read(&cache)?;
        ensure!(
            tr.blake3 == hash(tr.text.as_bytes()),
            "damaged translation checkpoint {}",
            cache.display()
        );
        return Ok(tr.text);
    }
    let tmp = tempfile::tempdir_in(dir)?;
    let input = tmp.path().join("source.txt");
    let output = tmp.path().join("translated.txt");
    fs::write(&input, source)?;
    let mut cmd = Command::new("hymt");
    cmd.args(["--yes", "--no-stream", "-l", lang.code(), "-o"])
        .arg(&output);
    if fresh {
        cmd.arg("--no-cache");
    }
    let result = cmd
        .stdin(fs::File::open(input)?)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .status()
        .context("starting hymt for translation")?;
    ensure!(result.success(), "hymt failed ({result})");
    let text = fs::read_to_string(output)?.trim().to_owned();
    ensure!(
        !text.is_empty()
            && !text.lines().any(|line| line == "Translation incomplete. Untranslated original paragraphs were retained unchanged. Body line numbers below exclude this notice."),
        "hymt returned an incomplete translation"
    );
    let tr = Translation {
        blake3: hash(text.as_bytes()),
        text,
    };
    save(&cache, &tr)?;
    Ok(tr.text)
}

fn generation(root: &Path, force: bool) -> Result<u32> {
    let current = root.join("revision.json");
    let previous = if current.exists() {
        read(&current)?
    } else {
        1u32
    };
    let number = if force {
        previous.checked_add(1).context("too many revisions")?
    } else {
        previous
    };
    if force || !current.exists() {
        save(&current, &number)?;
    }
    Ok(number)
}

#[derive(Serialize)]
struct Voice<'a> {
    voice: &'a str,
}

fn speaker_config(pool: &[String], count: usize) -> Result<String> {
    ensure!(!pool.is_empty(), "empty speaker voice pool");
    let speakers: BTreeMap<_, _> = (0..count)
        .map(|i| {
            (
                format!("Voice{}", i + 1),
                Voice {
                    voice: &pool[i % pool.len()],
                },
            )
        })
        .collect();
    Ok(toml::to_string(&BTreeMap::from([("speakers", speakers)]))?)
}

fn audio_root(dir: &Path, dialogue: &str, config: &str) -> Result<PathBuf> {
    let fingerprint = hash(&serde_json::to_vec(&(dialogue, config))?);
    Ok(dir.join(format!("audio-{fingerprint}")))
}

impl Edition {
    fn cast(
        &self,
        dir: &Path,
        episode: &str,
        lang: Language,
        dialogue: &str,
        count: usize,
    ) -> Result<String> {
        let pin = dir.join("default-voices.json");
        let refresh = self.resynthesize && self.voice.is_empty();
        if refresh || !pin.exists() {
            let (catalog, preferred) = lang.voice_catalog();
            let mut pool: Vec<String> = catalog.lines().map(String::from).collect();
            let prior = speaker_config(&pool[..preferred], count)?;
            if !refresh && audio_root(dir, dialogue, &prior)?.is_dir() {
                // Pre-catalog editions may already have a complete MP3 or resumable turns.
                pool.truncate(preferred);
            } else {
                pool[preferred..]
                    .sort_by_cached_key(|voice| hash(format!("{episode}\0{voice}").as_bytes()));
            }
            save(&pin, &pool)?;
        }
        if !self.voice.is_empty() {
            return speaker_config(&self.voice, count);
        }
        let pool: Vec<String> = read(&pin)?;
        let prefix = format!("{}-", lang.code());
        ensure!(
            pool.iter().all(|v| v.starts_with(&prefix)),
            "pinned voice language mismatch"
        );
        speaker_config(&pool, count)
    }
}

fn audio(dir: &Path, dialogue: &str, config: &str, force: bool, output: &Path) -> Result<()> {
    let root = audio_root(dir, dialogue, config)?;
    let attempt = generation(&root, force)?;
    let cache = if attempt == 1 {
        root
    } else {
        root.join(format!("a{attempt}"))
    };
    fs::create_dir_all(&cache)?;
    let receipt = cache.join("mp3.json");
    let mp3 = if receipt.exists() {
        let sum: String = read(&receipt)?;
        ensure!(
            sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid audio checksum"
        );
        let file = cache.join(format!("{sum}.mp3"));
        ensure!(
            digest(&file)? == sum,
            "translated audio checksum mismatch; use --resynthesize"
        );
        file
    } else {
        let script = cache.join("dialogue.md");
        let voices = cache.join("voices.toml");
        atomic(&script, dialogue.as_bytes())?;
        atomic(&voices, config.as_bytes())?;
        let tmp = tempfile::tempdir_in(&cache)?;
        let candidate = tmp.path().join("audio.mp3");
        let mut cmd = Command::new("md2audio");
        cmd.args(["synth", "--multi-speaker", "--no-strip", "--speaker-config"])
            .arg(&voices)
            .arg("-o")
            .arg(&candidate)
            .arg(&script);
        if attempt > 1 {
            // A fresh cache regenerates the audio and retains checkpoints for interrupted synthesis.
            cmd.env("XDG_CACHE_HOME", cache.canonicalize()?.join("cache"));
        }
        eprintln!("Synthesizing {}", output.display());
        let status = cmd
            .stdin(Stdio::null())
            .stdout(std::io::stderr())
            .stderr(Stdio::inherit())
            .status()
            .context("starting md2audio for translated audio")?;
        ensure!(status.success(), "md2audio failed ({status})");
        media::probe(&candidate).context("validating translated audio")?;
        fs::File::open(&candidate)?.sync_all()?;
        let sum = digest(&candidate)?;
        let file = cache.join(format!("{sum}.mp3"));
        fs::rename(candidate, &file)?;
        save(&receipt, &sum)?;
        file
    };
    if output.is_file() && digest(output)? == mp3.file_stem().unwrap().to_string_lossy() {
        return Ok(());
    }
    let mut tmp =
        tempfile::NamedTempFile::new_in(output.parent().context("audio output directory")?)?;
    std::io::copy(&mut fs::File::open(mp3)?, tmp.as_file_mut())?;
    tmp.as_file().sync_all()?;
    tmp.persist(output)?;
    Ok(())
}

pub fn generate(
    t: &Transcript,
    rev: &Path,
    dest: &Path,
    id: &str,
    lang: Language,
    opt: &Edition,
) -> Result<(PathBuf, String)> {
    let root = rev.join("translations").join(lang.code());
    let generation = generation(&root, opt.retranslate)?;
    let dir = root.join(format!("t{generation}"));
    fs::create_dir_all(&dir)?;
    let mut speaker_map = BTreeMap::new();
    let mut dialogue = String::new();
    let mut markdown = format!(
        "# {}\n\n{} · hymt ({})\n\n",
        render::escape(&t.meta.title.replace(['\r', '\n'], " ")),
        render::escape(&render::public_source(&t.meta)),
        lang.code()
    );
    // Bound checkpoints for long monologues while retaining context across subtitle cues.
    for turn in t
        .segs
        .chunk_by(|a, b| a.speaker == b.speaker)
        .flat_map(|speech| speech.chunks(12))
    {
        let first = &turn[0];
        let last = turn.last().unwrap();
        let source = turn
            .iter()
            .map(|s| s.text.trim())
            .collect::<Vec<_>>()
            .join(" ");
        let text = translate_turn(&dir, lang, &source, generation > 1)
            .with_context(|| format!("translating S{:05}–S{:05}", first.id, last.id))?;
        let speaker = first.speaker.as_deref().unwrap_or("Unattributed");
        let range = if first.id == last.id {
            format!("S{:05}", first.id)
        } else {
            format!("S{:05}–S{:05}", first.id, last.id)
        };
        markdown.push_str(&format!(
            "**{range} [{}] {}**\n\n{}\n\n",
            render::time(first.start, '.'),
            render::escape(speaker),
            render::escape(&text)
        ));
        if opt.audio {
            // Internal labels keep arbitrary provider IDs and translated markup out of the dialogue grammar.
            let next = speaker_map.len() + 1;
            let label = speaker_map.entry(speaker).or_insert(next);
            dialogue.push_str(&format!(
                "**Voice{label}:** {}\n\n",
                text.split_whitespace().collect::<Vec<_>>().join(" ")
            ));
        }
    }
    let filename = format!("{id}.{}", lang.code());
    let path = dest.join(format!("{filename}.md"));
    atomic(&dir.join("transcript.md"), markdown.as_bytes())?;
    atomic(&path, markdown.as_bytes())?;
    eprintln!("Translated Markdown: {}", path.display());
    if opt.audio {
        ensure!(!dialogue.is_empty(), "no spoken text to synthesize");
        let mp3 = dest.join(format!("{filename}.mp3"));
        let config = opt.cast(&dir, id, lang, &dialogue, speaker_map.len())?;
        audio(&dir, &dialogue, &config, opt.resynthesize, &mp3)?;
        eprintln!("Translated audio: {}", mp3.display());
        return Ok((mp3, markdown));
    }
    Ok((path, markdown))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn default_cast_uses_every_voice_before_repeating() -> Result<()> {
        for lang in [Language::Zh, Language::En] {
            let (catalog, preferred) = lang.voice_catalog();
            let names: Vec<_> = catalog.lines().collect();
            let count = names.len();
            let cast = |episode: &str| -> Result<Vec<String>> {
                let dir = tempfile::tempdir()?;
                let config =
                    Edition::default().cast(dir.path(), episode, lang, "test", count + 1)?;
                let parsed: toml::Table = toml::from_str(&config)?;
                Ok((1..=count + 1)
                    .map(|i| {
                        parsed["speakers"][format!("Voice{i}")]["voice"]
                            .as_str()
                            .unwrap()
                            .to_owned()
                    })
                    .collect())
            };
            let first = cast("episode-one")?;
            assert_eq!(first[..preferred], names[..preferred]);
            assert_eq!(first[..count].iter().collect::<BTreeSet<_>>().len(), count);
            assert!(
                first
                    .iter()
                    .all(|v| v.starts_with(lang.code()) && names.contains(&v.as_str()))
            );
            assert_eq!(first[count], first[0]);
            assert_eq!(first, cast("episode-one")?);
            assert_ne!(first, cast("episode-two")?);
        }
        Ok(())
    }

    #[test]
    fn old_default_is_reused_until_explicit_refresh() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let lang = Language::Zh;
        let (catalog, preferred) = lang.voice_catalog();
        let old_pool = catalog
            .lines()
            .take(preferred)
            .map(String::from)
            .collect::<Vec<_>>();
        let old = speaker_config(&old_pool, 15)?;
        fs::create_dir(audio_root(dir.path(), "dialogue", &old)?)?;
        let cast = |opts: Edition| opts.cast(dir.path(), "episode", lang, "dialogue", 15);
        assert_eq!(cast(Edition::default())?, old);
        let refresh = cast(Edition {
            resynthesize: true,
            ..Default::default()
        })?;
        assert_ne!(refresh, old);
        let custom = vec!["zh-TW-HsiaoChenNeural".to_owned()];
        let only = speaker_config(&custom, 15)?;
        assert_eq!(
            cast(Edition {
                voice: custom,
                resynthesize: true,
                ..Default::default()
            })?,
            only
        );
        assert_eq!(cast(Edition::default())?, refresh);
        Ok(())
    }
}
