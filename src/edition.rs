use crate::{Transcript, media, render, speakers::SpeakerMap, store::*};
use anyhow::{Context, Result, ensure};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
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
    /// Use this Edge voice instead of the defaults; repeat for distinct speakers in order
    #[arg(long,requires="audio",value_parser=parse_voice_name)]
    voice: Vec<String>,
    /// Allow extra speakers to share randomly assigned voices, fixed for this episode
    #[arg(long, requires = "audio", conflicts_with = "single_voice")]
    random_reuse: bool,
    /// Use one voice for every speaker (the preferred voice or one supplied with --voice)
    #[arg(long, requires = "audio")]
    single_voice: bool,
    /// Start a fresh translation and bypass hymt cache for its unfinished turns
    #[arg(long, requires = "translate")]
    retranslate: bool,
    /// Synthesize again, bypassing the md2audio turn cache
    #[arg(long, requires = "audio")]
    resynthesize: bool,
}
pub(crate) fn parse_voice_name(value: &str) -> Result<String, String> {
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

fn audio_root(dir: &Path, dialogue: &str, config: &str) -> Result<PathBuf> {
    let fingerprint = hash(&serde_json::to_vec(&(dialogue, config))?);
    Ok(dir.join(format!("audio-{fingerprint}")))
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CastKey {
    MappedName(String),
    Override(usize),
    Raw(Option<String>),
}

fn same_turn(a: &render::Segment, b: &render::Segment, speakers: Option<&SpeakerMap>) -> bool {
    a.speaker == b.speaker
        && speakers.and_then(|m| m.override_index(a.speaker.as_deref(), a.id))
            == speakers.and_then(|m| m.override_index(b.speaker.as_deref(), b.id))
}

fn assign_cast_slot(
    speaker_map: &mut BTreeMap<CastKey, usize>,
    cast_slots: &mut Vec<Option<String>>,
    speakers: Option<&SpeakerMap>,
    raw_speaker: Option<&str>,
    segment_id: usize,
) -> usize {
    let (key, explicit_voice) = match speakers.and_then(|m| m.resolve(raw_speaker, segment_id)) {
        Some(resolved) if resolved.name.is_some() => (
            CastKey::MappedName(resolved.name.unwrap().to_owned()),
            resolved.voice.map(str::to_owned),
        ),
        Some(resolved) => {
            let key = match resolved.override_index {
                Some(idx) => CastKey::Override(idx),
                None => CastKey::Raw(raw_speaker.map(str::to_owned)),
            };
            (key, resolved.voice.map(str::to_owned))
        }
        None => (CastKey::Raw(raw_speaker.map(str::to_owned)), None),
    };
    if let Some(&label) = speaker_map.get(&key) {
        return label;
    }
    let next = cast_slots.len() + 1;
    speaker_map.insert(key, next);
    cast_slots.push(explicit_voice);
    next
}

impl Edition {
    fn default_pool(&self, dir: &Path, episode: &str, lang: Language) -> Result<Vec<String>> {
        let pin = dir.join("default-voices.json");
        let (catalog, preferred) = lang.voice_catalog();
        let mut pool: Vec<String> = catalog.lines().map(String::from).collect();
        pool[preferred..]
            .sort_by_cached_key(|voice| hash(format!("{episode}\0{voice}").as_bytes()));
        if pin.exists() && !self.resynthesize {
            let mut pinned: Vec<String> = read(&pin)?;
            let prefix = format!("{}-", lang.code());
            ensure!(
                pinned.iter().all(|v| v.starts_with(&prefix)),
                "pinned voice language mismatch"
            );
            // Extend older, shorter pools while preserving existing assignments.
            pool.retain(|voice| !pinned.contains(voice));
            pinned.extend(pool);
            pool = pinned;
        }
        save(&pin, &pool)?;
        Ok(pool)
    }

    fn voice_pool(&self, dir: &Path, episode: &str, lang: Language) -> Result<Vec<String>> {
        let mut pool = if self.voice.is_empty() {
            self.default_pool(dir, episode, lang)?
        } else {
            self.voice.clone()
        };
        let mut seen = BTreeSet::new();
        pool.retain(|voice| seen.insert(voice.to_ascii_lowercase()));
        ensure!(!pool.is_empty(), "empty speaker voice pool");
        Ok(pool)
    }

    fn cast_slots(
        &self,
        dir: &Path,
        episode: &str,
        lang: Language,
        slots: &[Option<String>],
    ) -> Result<String> {
        let mut speakers = BTreeMap::new();
        if self.single_voice {
            let pool = self.voice_pool(dir, episode, lang)?;
            ensure!(
                self.voice.is_empty() || pool.len() == 1,
                "--single-voice accepts at most one distinct --voice"
            );
            for i in 0..slots.len() {
                speakers.insert(
                    format!("Voice{}", i + 1),
                    Voice {
                        voice: pool[0].as_str(),
                    },
                );
            }
            return Ok(toml::to_string(&BTreeMap::from([("speakers", speakers)]))?);
        }

        let explicit_set: BTreeSet<String> = slots
            .iter()
            .filter_map(|v| v.as_deref().map(str::to_ascii_lowercase))
            .collect();
        let unvoiced_count = slots.iter().filter(|v| v.is_none()).count();
        let (pool, remaining_pool) = if unvoiced_count > 0 {
            let pool = self.voice_pool(dir, episode, lang)?;
            let remaining: Vec<String> = pool
                .iter()
                .filter(|v| !explicit_set.contains(&v.to_ascii_lowercase()))
                .cloned()
                .collect();
            let kind = match (explicit_set.is_empty(), unvoiced_count == 1) {
                (true, true) => "speaker",
                (true, false) => "speakers",
                (false, true) => "unvoiced speaker",
                (false, false) => "unvoiced speakers",
            };
            ensure!(
                self.random_reuse || unvoiced_count <= remaining.len(),
                "TTS stopped: {unvoiced_count} {kind}, {} distinct {} available for {}. Supply more --voice values, add --random-reuse to allow sharing, or add --single-voice to use one voice for everyone.",
                remaining.len(),
                if remaining.len() == 1 {
                    "voice"
                } else {
                    "voices"
                },
                lang.code()
            );
            (pool, remaining)
        } else {
            (Vec::new(), Vec::new())
        };
        let reuse_pool = if remaining_pool.is_empty() {
            &pool
        } else {
            &remaining_pool
        };

        let mut next_unvoiced = 0usize;
        for (i, explicit) in slots.iter().enumerate() {
            let voice = if let Some(voice) = explicit {
                voice.as_str()
            } else {
                let chosen = if let Some(voice) = remaining_pool.get(next_unvoiced) {
                    voice.as_str()
                } else {
                    reuse_pool
                        .iter()
                        .max_by_key(|v| hash(format!("{episode}\0{i}\0{v}").as_bytes()))
                        .unwrap()
                        .as_str()
                };
                next_unvoiced += 1;
                chosen
            };
            speakers.insert(format!("Voice{}", i + 1), Voice { voice });
        }
        Ok(toml::to_string(&BTreeMap::from([("speakers", speakers)]))?)
    }

    #[cfg(test)]
    fn cast(&self, dir: &Path, episode: &str, lang: Language, count: usize) -> Result<String> {
        self.cast_slots(dir, episode, lang, &vec![None; count])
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

fn is_audio_event_only(source: &str) -> bool {
    let mut stack = Vec::new();
    let mut saw_tag = false;
    let mut saw_tag_content = false;
    let mut outside_has_alnum = false;
    for ch in source.chars() {
        match ch {
            '[' => {
                if stack.is_empty() {
                    saw_tag_content = false;
                }
                stack.push(']');
            }
            '(' => {
                if stack.is_empty() {
                    saw_tag_content = false;
                }
                stack.push(')');
            }
            ']' | ')' => {
                if stack.pop() != Some(ch) {
                    return false;
                }
                if stack.is_empty() && saw_tag_content {
                    saw_tag = true;
                }
            }
            _ if !stack.is_empty() => {
                if ch.is_alphanumeric() {
                    saw_tag_content = true;
                }
            }
            _ => {
                if ch.is_alphanumeric() {
                    outside_has_alnum = true;
                }
            }
        }
    }
    stack.is_empty() && saw_tag && !outside_has_alnum
}

pub fn generate(
    t: &Transcript,
    rev: &Path,
    dest: &Path,
    id: &str,
    lang: Language,
    opt: &Edition,
    speakers: Option<&SpeakerMap>,
) -> Result<(PathBuf, String)> {
    let root = rev.join("translations").join(lang.code());
    let generation = generation(&root, opt.retranslate)?;
    let dir = root.join(format!("t{generation}"));
    fs::create_dir_all(&dir)?;
    let mut speaker_map = BTreeMap::new();
    let mut cast_slots = Vec::new();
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
        .chunk_by(|a, b| same_turn(a, b, speakers))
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
        let speaker = match speakers {
            Some(map) => map.display_label(first.speaker.as_deref(), first.id),
            None => first
                .speaker
                .as_deref()
                .unwrap_or("Unattributed")
                .to_owned(),
        }
        .replace(['\r', '\n'], " ");
        let range = if first.id == last.id {
            format!("S{:05}", first.id)
        } else {
            format!("S{:05}–S{:05}", first.id, last.id)
        };
        markdown.push_str(&format!(
            "**{range} [{}] {}**\n\n{}\n\n",
            render::time(first.start, '.'),
            render::escape(&speaker),
            render::escape(&text)
        ));
        if opt.audio && !is_audio_event_only(&source) {
            // Internal labels keep arbitrary provider IDs and translated markup out of the dialogue grammar.
            let label = assign_cast_slot(
                &mut speaker_map,
                &mut cast_slots,
                speakers,
                first.speaker.as_deref(),
                first.id,
            );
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
        let config = opt.cast_slots(&dir, id, lang, &cast_slots)?;
        audio(&dir, &dialogue, &config, opt.resynthesize, &mp3)?;
        eprintln!("Translated audio: {}", mp3.display());
        return Ok((mp3, markdown));
    }
    Ok((path, markdown))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_cast_at_and_above_capacity() -> Result<()> {
        for lang in [Language::Zh, Language::En] {
            let (catalog, preferred) = lang.voice_catalog();
            let names: Vec<_> = catalog.lines().collect();
            let count = names.len();
            let cast = |episode: &str, speakers, opts: Edition| -> Result<Vec<String>> {
                let dir = tempfile::tempdir()?;
                let config = opts.cast(dir.path(), episode, lang, speakers)?;
                let parsed: toml::Table = toml::from_str(&config)?;
                Ok((1..=speakers)
                    .map(|i| {
                        parsed["speakers"][format!("Voice{i}")]["voice"]
                            .as_str()
                            .unwrap()
                            .to_owned()
                    })
                    .collect())
            };
            let distinct = cast("one", count, Edition::default())?;
            assert_eq!(distinct[..preferred], names[..preferred]);
            assert_eq!(distinct.iter().collect::<BTreeSet<_>>().len(), count);
            assert!(distinct.iter().all(|v| names.contains(&v.as_str())));
            assert_ne!(distinct, cast("two", count, Edition::default())?);
            let overflow = count + 8;
            let error = cast("one", overflow, Edition::default())
                .unwrap_err()
                .to_string();
            assert!(error.contains(&format!("{overflow} speakers, {count} distinct voices")));
            let random = || Edition {
                random_reuse: true,
                ..Default::default()
            };
            let shared = cast("one", overflow, random())?;
            assert_eq!(shared[..count], distinct);
            assert!(shared[count..].iter().all(|v| distinct.contains(v)));
            assert_eq!(shared, cast("one", overflow, random())?);
            let single = Edition {
                single_voice: true,
                ..Default::default()
            };
            assert_eq!(cast("one", overflow, single)?, vec![names[0]; overflow]);
        }
        Ok(())
    }

    #[test]
    fn shorter_pinned_pool_keeps_its_order_and_gains_distinct_voices() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pin = dir.path().join("default-voices.json");
        let names = ["zh-TW-HsiaoChenNeural", "zh-CN-YunyangNeural"];
        save(&pin, &names)?;
        let opts = Edition::default();
        let config = opts.cast(dir.path(), "episode", Language::Zh, 8)?;
        let parsed: toml::Table = toml::from_str(&config)?;
        assert_eq!(
            parsed["speakers"]["Voice1"]["voice"].as_str(),
            Some(names[0])
        );
        assert_eq!(
            parsed["speakers"]["Voice2"]["voice"].as_str(),
            Some(names[1])
        );
        let pool: Vec<String> = read(&pin)?;
        assert_eq!(pool.iter().collect::<BTreeSet<_>>().len(), 8);
        assert_eq!(config, opts.cast(dir.path(), "episode", Language::Zh, 8)?);
        Ok(())
    }

    #[test]
    fn audio_event_only_detection_is_strict_and_fail_safe() {
        for pure in [
            "[laughing]",
            "[indistinct background chatter]",
            "[laughs] [music]",
            "(applause)",
            "  [music] (soft applause)  ",
            "[sighs], (laughter).",
            "(笑声)",
            "[music (soft)]",
        ] {
            assert!(
                is_audio_event_only(pure),
                "expected audio-event-only for {pure:?}"
            );
        }
        for spoken in [
            "[laughing] Wow.",
            "Really? [laughing]",
            "[laughing] 真的吗？",
            "[unclosed text",
            "unopened text]",
            "(unclosed",
            "[mismatched)",
            "[laughing] (unclosed",
            "[laughing] )",
            "Hello, world!",
            "今天我们来聊聊播客转录。",
            "",
            "   ",
            "...",
            "[]",
            "()",
        ] {
            assert!(
                !is_audio_event_only(spoken),
                "expected spoken (fail-safe false) for {spoken:?}"
            );
        }
    }

    #[test]
    fn speaker_map_tts_casting_shares_named_slots_respects_explicit_voices_and_preserves_legacy()
    -> Result<()> {
        let map = SpeakerMap::parse(
            r#"
episode = "ep1"
revision = "r1"

[speakers.speaker_0]
name = "John Greer"
role = "host"
voice = "zh-CN-YunyangNeural"

[speakers.speaker_2]
name = "John Greer"

[speakers.speaker_3]
role = "audience"

[speakers.speaker_4]
role = "audience"

[[overrides]]
speaker = "speaker_6"
start_segment = 5
end_segment = 6
name = "Audience Q1"
voice = "zh-CN-XiaoxiaoNeural"

[[overrides]]
speaker = "speaker_6"
start_segment = 7
end_segment = 7
role = "audience"
"#,
            "ep1",
            "r1",
        )?;

        let seg = |id: usize, speaker: Option<&str>| render::Segment {
            id,
            start: id as f64,
            end: id as f64 + 0.5,
            speaker: speaker.map(String::from),
            text: format!("line {id}"),
        };

        // Scoped overrides split turns; whole-speaker mappings keep turn boundaries unchanged.
        let s4 = seg(4, Some("speaker_6"));
        let s5 = seg(5, Some("speaker_6"));
        let s6 = seg(6, Some("speaker_6"));
        let s7 = seg(7, Some("speaker_6"));
        assert!(!same_turn(&s4, &s5, Some(&map)));
        assert!(same_turn(&s5, &s6, Some(&map)));
        assert!(!same_turn(&s6, &s7, Some(&map)));
        assert!(same_turn(&s4, &s5, None));

        // Split IDs (speaker_2 before speaker_0) share ONE Voice slot and inherit John Greer's explicit voice.
        // Role-only entries (speaker_3, speaker_4, override@7) do NOT merge.
        let mut labels = BTreeMap::new();
        let mut slots = Vec::new();
        let l_s2 = assign_cast_slot(&mut labels, &mut slots, Some(&map), Some("speaker_2"), 1);
        let l_s1 = assign_cast_slot(&mut labels, &mut slots, Some(&map), Some("speaker_1"), 2);
        let l_s0 = assign_cast_slot(&mut labels, &mut slots, Some(&map), Some("speaker_0"), 3);
        let l_s3 = assign_cast_slot(&mut labels, &mut slots, Some(&map), Some("speaker_3"), 4);
        let l_s4 = assign_cast_slot(&mut labels, &mut slots, Some(&map), Some("speaker_4"), 4);
        let l_ov1 = assign_cast_slot(&mut labels, &mut slots, Some(&map), Some("speaker_6"), 5);
        let l_ov2 = assign_cast_slot(&mut labels, &mut slots, Some(&map), Some("speaker_6"), 7);
        assert_eq!(l_s2, 1);
        assert_eq!(l_s0, 1);
        assert_eq!(l_s1, 2);
        assert_eq!(l_s3, 3);
        assert_eq!(l_s4, 4);
        assert_eq!(l_ov1, 5);
        assert_eq!(l_ov2, 6);
        assert_eq!(
            slots,
            vec![
                Some("zh-CN-YunyangNeural".into()),
                None,
                None,
                None,
                Some("zh-CN-XiaoxiaoNeural".into()),
                None,
            ]
        );

        let dir = tempfile::tempdir()?;
        let config = Edition::default().cast_slots(dir.path(), "ep1", Language::Zh, &slots)?;
        let parsed: toml::Table = toml::from_str(&config)?;
        let voices: Vec<String> = (1..=slots.len())
            .map(|i| {
                parsed["speakers"][format!("Voice{i}")]["voice"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(voices[0], "zh-CN-YunyangNeural");
        assert_eq!(voices[4], "zh-CN-XiaoxiaoNeural");
        // All 6 cast slots get distinct voices (unvoiced slots exclude explicit Yunyang & Xiaoxiao).
        assert_eq!(voices.iter().collect::<BTreeSet<_>>().len(), 6);

        // Explicit voice outside the 8-voice zh pool does not consume a pool slot.
        let mut nine_slots = vec![Some("en-US-GuyNeural".into())];
        nine_slots.extend(vec![None; 8]);
        let nine_dir = tempfile::tempdir()?;
        let nine_cfg =
            Edition::default().cast_slots(nine_dir.path(), "ep1", Language::Zh, &nine_slots)?;
        let nine_parsed: toml::Table = toml::from_str(&nine_cfg)?;
        assert_eq!(
            nine_parsed["speakers"]["Voice1"]["voice"].as_str(),
            Some("en-US-GuyNeural")
        );

        // Split IDs sharing a name without explicit voice still merge into one slot.
        let unvoiced_map = SpeakerMap::parse(
            r#"
episode = "ep1"
revision = "r1"
[speakers.speaker_0]
name = "John Greer"
[speakers.speaker_2]
name = "John Greer"
"#,
            "ep1",
            "r1",
        )?;
        let mut ulabels = BTreeMap::new();
        let mut uslots = Vec::new();
        assert_eq!(
            assign_cast_slot(
                &mut ulabels,
                &mut uslots,
                Some(&unvoiced_map),
                Some("speaker_0"),
                1
            ),
            1
        );
        assert_eq!(
            assign_cast_slot(
                &mut ulabels,
                &mut uslots,
                Some(&unvoiced_map),
                Some("speaker_1"),
                2
            ),
            2
        );
        assert_eq!(
            assign_cast_slot(
                &mut ulabels,
                &mut uslots,
                Some(&unvoiced_map),
                Some("speaker_2"),
                3
            ),
            1
        );
        assert_eq!(uslots, vec![None, None]);

        // Unmapped overflow still errors cleanly without --random-reuse, and --single-voice overrides all.
        let tight = Edition {
            voice: vec!["zh-CN-YunyangNeural".into()],
            ..Default::default()
        };
        let err = tight
            .cast_slots(
                dir.path(),
                "ep1",
                Language::Zh,
                &[Some("zh-CN-YunyangNeural".into()), None],
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("--random-reuse"));
        assert!(err.contains("--single-voice"));

        let reuse = Edition {
            voice: vec!["zh-CN-YunyangNeural".into()],
            random_reuse: true,
            ..Default::default()
        };
        let reuse_cfg = reuse.cast_slots(
            dir.path(),
            "ep1",
            Language::Zh,
            &[Some("zh-CN-YunyangNeural".into()), None],
        )?;
        assert_eq!(reuse_cfg.matches("zh-CN-YunyangNeural").count(), 2);

        let single = Edition {
            voice: vec!["zh-TW-HsiaoChenNeural".into()],
            single_voice: true,
            ..Default::default()
        };
        let single_cfg = single.cast_slots(dir.path(), "ep1", Language::Zh, &slots)?;
        assert_eq!(
            single_cfg.matches("zh-TW-HsiaoChenNeural").count(),
            slots.len()
        );

        // Legacy behavior (speakers = None) keeps distinct raw speaker slots identical.
        let mut legacy_labels = BTreeMap::new();
        let mut legacy_slots = Vec::new();
        assert_eq!(
            assign_cast_slot(
                &mut legacy_labels,
                &mut legacy_slots,
                None,
                Some("speaker_0"),
                1
            ),
            1
        );
        assert_eq!(
            assign_cast_slot(
                &mut legacy_labels,
                &mut legacy_slots,
                None,
                Some("speaker_2"),
                2
            ),
            2
        );
        let legacy_dir = tempfile::tempdir()?;
        assert_eq!(
            Edition::default().cast_slots(legacy_dir.path(), "ep1", Language::Zh, &legacy_slots)?,
            Edition::default().cast(legacy_dir.path(), "ep1", Language::Zh, 2)?
        );
        Ok(())
    }
}
