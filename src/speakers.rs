use crate::edition::parse_voice_name;
use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use std::{cmp::Ordering, collections::BTreeMap, fs, io, path::Path};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSpeakerMap {
    episode: String,
    revision: String,
    #[serde(default)]
    speakers: BTreeMap<String, RawEntry>,
    #[serde(default)]
    overrides: Vec<RawOverride>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEntry {
    name: Option<String>,
    role: Option<String>,
    voice: Option<String>,
    evidence: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOverride {
    speaker: String,
    start_segment: usize,
    end_segment: usize,
    name: Option<String>,
    role: Option<String>,
    voice: Option<String>,
    evidence: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Entry {
    name: Option<String>,
    role: Option<String>,
    voice: Option<String>,
    evidence: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct OverrideEntry {
    speaker: String,
    start_segment: usize,
    end_segment: usize,
    entry: Entry,
}

#[derive(Serialize)]
struct CanonicalMap<'a> {
    episode: &'a str,
    revision: &'a str,
    speakers: &'a BTreeMap<String, Entry>,
    overrides: &'a [OverrideEntry],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedSpeaker<'a> {
    pub name: Option<&'a str>,
    pub role: Option<&'a str>,
    pub voice: Option<&'a str>,
    pub override_index: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct SpeakerMap {
    speakers: BTreeMap<String, Entry>,
    overrides: Vec<OverrideEntry>,
    name_voices: BTreeMap<String, String>,
    fingerprint: String,
}

fn clean_label_field(field: &str, value: Option<String>, context: &str) -> Result<Option<String>> {
    let Some(raw) = value else {
        return Ok(None);
    };
    ensure!(
        !raw.contains(['\r', '\n', '|']),
        "{context}: {field} must not contain newlines or '|'"
    );
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_owned()))
    }
}

fn clean_voice_field(value: Option<String>, context: &str) -> Result<Option<String>> {
    let Some(raw) = value else {
        return Ok(None);
    };
    ensure!(
        !raw.contains(['\r', '\n']),
        "{context}: voice must not contain newlines"
    );
    let voice = parse_voice_name(raw.trim())
        .map_err(|msg| anyhow!("{context}: invalid voice {raw:?}: {msg}"))?;
    Ok(Some(voice))
}

fn validate_entry(
    context: &str,
    name: Option<String>,
    role: Option<String>,
    voice: Option<String>,
    evidence: Option<String>,
) -> Result<Entry> {
    let name = clean_label_field("name", name, context)?;
    let role = clean_label_field("role", role, context)?;
    let voice = clean_voice_field(voice, context)?;
    ensure!(
        name.is_some() || role.is_some() || voice.is_some(),
        "{context}: at least one of name, role, or voice must be non-empty"
    );
    Ok(Entry {
        name,
        role,
        voice,
        evidence,
    })
}

fn register_name_voice(
    name_voices: &mut BTreeMap<String, String>,
    entry: &Entry,
    context: &str,
) -> Result<()> {
    if let (Some(name), Some(voice)) = (&entry.name, &entry.voice) {
        if let Some(existing) = name_voices.get(name) {
            ensure!(
                existing == voice,
                "{context}: conflicting voices for speaker {name:?}: {existing} vs {voice}"
            );
        } else {
            name_voices.insert(name.clone(), voice.clone());
        }
    }
    Ok(())
}

impl SpeakerMap {
    pub fn load(path: &Path, expected_episode: &str, expected_revision: &str) -> Result<Self> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("reading speaker mapping {}", path.display()))?;
        Self::parse(&content, expected_episode, expected_revision)
            .with_context(|| format!("invalid speaker mapping {}", path.display()))
    }

    pub fn load_optional(
        explicit: Option<&Path>,
        rev: &Path,
        expected_episode: &str,
        expected_revision: &str,
    ) -> Result<Option<Self>> {
        if let Some(path) = explicit {
            return Ok(Some(Self::load(path, expected_episode, expected_revision)?));
        }
        let auto = rev.join("speakers.toml");
        match fs::read_to_string(&auto) {
            Ok(content) => Self::parse(&content, expected_episode, expected_revision)
                .with_context(|| format!("invalid speaker mapping {}", auto.display()))
                .map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(anyhow::Error::new(e)
                .context(format!("reading speaker mapping {}", auto.display()))),
        }
    }

    pub fn parse(input: &str, expected_episode: &str, expected_revision: &str) -> Result<Self> {
        let raw: RawSpeakerMap = toml::from_str(input).context("parsing speakers.toml")?;
        ensure!(
            raw.episode == expected_episode,
            "speaker mapping episode mismatch: expected {expected_episode}, found {}",
            raw.episode
        );
        ensure!(
            raw.revision == expected_revision,
            "speaker mapping revision mismatch: expected {expected_revision}, found {}",
            raw.revision
        );

        let mut name_voices = BTreeMap::new();
        let mut speakers = BTreeMap::new();
        for (speaker_id, raw_entry) in raw.speakers {
            ensure!(
                !speaker_id.trim().is_empty()
                    && speaker_id.trim() == speaker_id
                    && !speaker_id.contains(['\r', '\n']),
                "invalid speaker ID {speaker_id:?}"
            );
            let ctx = format!("speakers.{speaker_id}");
            let entry = validate_entry(
                &ctx,
                raw_entry.name,
                raw_entry.role,
                raw_entry.voice,
                raw_entry.evidence,
            )?;
            register_name_voice(&mut name_voices, &entry, &ctx)?;
            speakers.insert(speaker_id, entry);
        }

        let mut overrides = Vec::with_capacity(raw.overrides.len());
        for (idx, raw_override) in raw.overrides.into_iter().enumerate() {
            let ctx = format!("overrides[{idx}]");
            ensure!(
                !raw_override.speaker.trim().is_empty()
                    && raw_override.speaker.trim() == raw_override.speaker
                    && !raw_override.speaker.contains(['\r', '\n']),
                "{ctx}: invalid speaker ID {:?}",
                raw_override.speaker
            );
            ensure!(
                raw_override.start_segment >= 1
                    && raw_override.start_segment <= raw_override.end_segment,
                "{ctx}: invalid segment range {}..={}",
                raw_override.start_segment,
                raw_override.end_segment
            );
            let entry = validate_entry(
                &ctx,
                raw_override.name,
                raw_override.role,
                raw_override.voice,
                raw_override.evidence,
            )?;
            register_name_voice(&mut name_voices, &entry, &ctx)?;
            overrides.push(OverrideEntry {
                speaker: raw_override.speaker,
                start_segment: raw_override.start_segment,
                end_segment: raw_override.end_segment,
                entry,
            });
        }

        overrides.sort_by(|a, b| {
            a.speaker
                .cmp(&b.speaker)
                .then(a.start_segment.cmp(&b.start_segment))
                .then(a.end_segment.cmp(&b.end_segment))
        });
        for pair in overrides.windows(2) {
            let (prev, next) = (&pair[0], &pair[1]);
            ensure!(
                prev.speaker != next.speaker || next.start_segment > prev.end_segment,
                "overlapping overrides for speaker {:?}: {}..={} and {}..={}",
                prev.speaker,
                prev.start_segment,
                prev.end_segment,
                next.start_segment,
                next.end_segment
            );
        }

        let canonical = CanonicalMap {
            episode: &raw.episode,
            revision: &raw.revision,
            speakers: &speakers,
            overrides: &overrides,
        };
        let fingerprint = format!(
            "blake3:{}",
            crate::store::hash(&serde_json::to_vec(&canonical)?)
        );

        Ok(Self {
            speakers,
            overrides,
            name_voices,
            fingerprint,
        })
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn override_index(&self, raw_speaker: Option<&str>, segment_id: usize) -> Option<usize> {
        let raw = raw_speaker?;
        self.overrides
            .binary_search_by(|o| {
                o.speaker.as_str().cmp(raw).then_with(|| {
                    if segment_id < o.start_segment {
                        Ordering::Greater
                    } else if segment_id > o.end_segment {
                        Ordering::Less
                    } else {
                        Ordering::Equal
                    }
                })
            })
            .ok()
    }

    fn effective_voice<'a>(&'a self, entry: &'a Entry) -> Option<&'a str> {
        entry.voice.as_deref().or_else(|| {
            entry
                .name
                .as_deref()
                .and_then(|name| self.name_voices.get(name).map(String::as_str))
        })
    }

    pub fn resolve(
        &self,
        raw_speaker: Option<&str>,
        segment_id: usize,
    ) -> Option<ResolvedSpeaker<'_>> {
        let raw = raw_speaker?;
        if let Some(idx) = self.override_index(Some(raw), segment_id) {
            let entry = &self.overrides[idx].entry;
            return Some(ResolvedSpeaker {
                name: entry.name.as_deref(),
                role: entry.role.as_deref(),
                voice: self.effective_voice(entry),
                override_index: Some(idx),
            });
        }
        let entry = self.speakers.get(raw)?;
        Some(ResolvedSpeaker {
            name: entry.name.as_deref(),
            role: entry.role.as_deref(),
            voice: self.effective_voice(entry),
            override_index: None,
        })
    }

    pub fn display_label(&self, raw_speaker: Option<&str>, segment_id: usize) -> String {
        let Some(raw) = raw_speaker else {
            return "Unattributed".into();
        };
        match self.resolve(Some(raw), segment_id) {
            Some(ResolvedSpeaker {
                name: Some(name),
                role: Some(role),
                ..
            }) => format!("{name} ({role}; {raw})"),
            Some(ResolvedSpeaker {
                name: Some(name),
                role: None,
                ..
            }) => format!("{name} ({raw})"),
            Some(ResolvedSpeaker {
                name: None,
                role: Some(role),
                ..
            }) => format!("{role} ({raw})"),
            Some(ResolvedSpeaker {
                name: None,
                role: None,
                ..
            })
            | None => raw.to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EP: &str = "Youtube-5iSl7R6DtaE-be30ee9e0051";

    #[test]
    fn parses_resolves_and_formats_display_labels() -> Result<()> {
        let toml = format!(
            r#"
episode = "{EP}"
revision = "r1"

[speakers.speaker_0]
name = "  John Greer  "
role = "host"
voice = "TW_zh-TW-HsiaoYuNeural.mp3"
evidence = "Introduces himself in S00006"

[speakers.speaker_2]
name = "John Greer"

[speakers.speaker_3]
role = "moderator"

[speakers.speaker_4]
voice = "zh-CN-YunxiNeural"

[speakers.part2-speaker_0]
name = "John Greer"

[[overrides]]
speaker = "speaker_6"
start_segment = 363
end_segment = 364
name = "Audience Q1"
role = "audience"
voice = "zh-CN-XiaoxiaoNeural"
evidence = "Distinct questioner at 00:26:50"

[[overrides]]
speaker = "speaker_6"
start_segment = 365
end_segment = 365
role = "audience"
"#
        );
        let map = SpeakerMap::parse(&toml, EP, "r1")?;
        assert!(map.fingerprint().starts_with("blake3:"));
        assert_eq!(map.fingerprint().len(), 7 + 64);

        // Deterministic fingerprint across parses and key ordering.
        assert_eq!(
            map.fingerprint(),
            SpeakerMap::parse(&toml, EP, "r1")?.fingerprint()
        );

        // Display formatting rules.
        assert_eq!(map.display_label(None, 1), "Unattributed");
        assert_eq!(map.display_label(Some("speaker_99"), 1), "speaker_99");
        assert_eq!(
            map.display_label(Some("speaker_0"), 1),
            "John Greer (host; speaker_0)"
        );
        assert_eq!(
            map.display_label(Some("speaker_2"), 1),
            "John Greer (speaker_2)"
        );
        assert_eq!(
            map.display_label(Some("speaker_3"), 1),
            "moderator (speaker_3)"
        );
        // Voice-only mapping keeps raw speaker ID unchanged.
        assert_eq!(map.display_label(Some("speaker_4"), 1), "speaker_4");
        // Multipart raw ID preserved and never guessed for unmapped parts.
        assert_eq!(
            map.display_label(Some("part2-speaker_0"), 1),
            "John Greer (part2-speaker_0)"
        );
        assert_eq!(
            map.display_label(Some("part3-speaker_0"), 1),
            "part3-speaker_0"
        );

        // Voice normalization + inheritance across entries sharing exact name.
        assert_eq!(
            map.resolve(Some("speaker_0"), 1).unwrap().voice,
            Some("zh-TW-HsiaoYuNeural")
        );
        assert_eq!(
            map.resolve(Some("speaker_2"), 1).unwrap().voice,
            Some("zh-TW-HsiaoYuNeural")
        );
        assert_eq!(
            map.resolve(Some("part2-speaker_0"), 1).unwrap().voice,
            Some("zh-TW-HsiaoYuNeural")
        );
        assert_eq!(
            map.resolve(Some("speaker_4"), 1).unwrap().voice,
            Some("zh-CN-YunxiNeural")
        );

        // Scoped overrides apply strictly inside their inclusive segment bounds.
        assert_eq!(map.display_label(Some("speaker_6"), 362), "speaker_6");
        assert_eq!(
            map.display_label(Some("speaker_6"), 363),
            "Audience Q1 (audience; speaker_6)"
        );
        assert_eq!(
            map.display_label(Some("speaker_6"), 364),
            "Audience Q1 (audience; speaker_6)"
        );
        assert_eq!(
            map.display_label(Some("speaker_6"), 365),
            "audience (speaker_6)"
        );
        assert_eq!(map.display_label(Some("speaker_6"), 366), "speaker_6");
        assert_ne!(
            map.override_index(Some("speaker_6"), 364),
            map.override_index(Some("speaker_6"), 365)
        );
        Ok(())
    }

    #[test]
    fn rejects_invalid_and_stale_mappings() {
        // Wrong episode
        let base = format!(
            r#"
episode = "{EP}"
revision = "r1"
[speakers.speaker_0]
name = "John Greer"
"#
        );
        assert!(SpeakerMap::parse(&base, "Other-ep-000000000000", "r1").is_err());

        // Wrong revision
        assert!(SpeakerMap::parse(&base, EP, "r2").is_err());

        let invalid_cases = [
            // Unknown field rejected by deny_unknown_fields
            format!(
                r#"
episode = "{EP}"
revision = "r1"
extra = true
"#
            ),
            format!(
                r#"
episode = "{EP}"
revision = "r1"
[speakers.speaker_0]
name = "John"
voce = "zh-CN-YunxiNeural"
"#
            ),
            // Empty entry (or evidence-only / whitespace-only)
            format!(
                r#"
episode = "{EP}"
revision = "r1"
[speakers.speaker_0]
evidence = "only a note"
"#
            ),
            format!(
                r#"
episode = "{EP}"
revision = "r1"
[speakers.speaker_0]
name = "   "
role = "  "
"#
            ),
            // Pipe or newline in name or role
            format!(
                r#"
episode = "{EP}"
revision = "r1"
[speakers.speaker_0]
name = "John | Greer"
"#
            ),
            format!(
                r#"
episode = "{EP}"
revision = "r1"
[speakers.speaker_0]
name = "John\nGreer"
"#
            ),
            format!(
                r#"
episode = "{EP}"
revision = "r1"
[speakers.speaker_0]
role = "host|guest"
"#
            ),
            format!(
                r#"
episode = "{EP}"
revision = "r1"
[speakers.speaker_0]
role = "host\r"
"#
            ),
            // Invalid voice name
            format!(
                r#"
episode = "{EP}"
revision = "r1"
[speakers.speaker_0]
voice = "bad voice!"
"#
            ),
            format!(
                r#"
episode = "{EP}"
revision = "r1"
[speakers.speaker_0]
name = "John"
voice = ""
"#
            ),
            // Invalid override speaker / segment range
            format!(
                r#"
episode = "{EP}"
revision = "r1"
[[overrides]]
speaker = ""
start_segment = 1
end_segment = 2
name = "Q1"
"#
            ),
            format!(
                r#"
episode = "{EP}"
revision = "r1"
[[overrides]]
speaker = "speaker_6"
start_segment = 0
end_segment = 2
name = "Q1"
"#
            ),
            format!(
                r#"
episode = "{EP}"
revision = "r1"
[[overrides]]
speaker = "speaker_6"
start_segment = 5
end_segment = 4
name = "Q1"
"#
            ),
            // Overlapping overrides for same raw speaker (touching endpoint)
            format!(
                r#"
episode = "{EP}"
revision = "r1"
[[overrides]]
speaker = "speaker_6"
start_segment = 10
end_segment = 12
name = "Q1"
[[overrides]]
speaker = "speaker_6"
start_segment = 12
end_segment = 14
name = "Q2"
"#
            ),
            // Overlapping overrides for same raw speaker (nested)
            format!(
                r#"
episode = "{EP}"
revision = "r1"
[[overrides]]
speaker = "speaker_6"
start_segment = 10
end_segment = 20
name = "Q1"
[[overrides]]
speaker = "speaker_6"
start_segment = 15
end_segment = 16
name = "Q2"
"#
            ),
            // Conflicting voices for same name across speakers
            format!(
                r#"
episode = "{EP}"
revision = "r1"
[speakers.speaker_0]
name = "John Greer"
voice = "zh-CN-YunxiNeural"
[speakers.speaker_2]
name = "John Greer"
voice = "zh-CN-YunyangNeural"
"#
            ),
            // Conflicting voices for same name between speaker and override
            format!(
                r#"
episode = "{EP}"
revision = "r1"
[speakers.speaker_0]
name = "John Greer"
voice = "zh-CN-YunxiNeural"
[[overrides]]
speaker = "speaker_6"
start_segment = 3
end_segment = 4
name = "John Greer"
voice = "zh-CN-YunyangNeural"
"#
            ),
        ];

        for (i, case) in invalid_cases.iter().enumerate() {
            assert!(
                SpeakerMap::parse(case, EP, "r1").is_err(),
                "expected invalid case #{i} to fail:\n{case}"
            );
        }
    }

    #[test]
    fn override_supersedes_base_speaker_without_inheriting_unrelated_voice() -> Result<()> {
        let toml = format!(
            r#"
episode = "{EP}"
revision = "r1"

[speakers.speaker_6]
name = "Host"
role = "host"
voice = "zh-CN-YunxiNeural"

[[overrides]]
speaker = "speaker_6"
start_segment = 10
end_segment = 11
name = "Audience Q1"
role = "audience"
"#
        );
        let map = SpeakerMap::parse(&toml, EP, "r1")?;
        let base = map.resolve(Some("speaker_6"), 9).unwrap();
        assert_eq!(base.name, Some("Host"));
        assert_eq!(base.voice, Some("zh-CN-YunxiNeural"));
        assert_eq!(base.override_index, None);

        let ov = map.resolve(Some("speaker_6"), 10).unwrap();
        assert_eq!(ov.name, Some("Audience Q1"));
        assert_eq!(ov.role, Some("audience"));
        assert_eq!(ov.voice, None);
        assert_eq!(ov.override_index, Some(0));
        Ok(())
    }

    #[test]
    fn load_and_load_optional_respect_explicit_precedence_and_errors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let rev = dir.path().join("r1");
        fs::create_dir_all(&rev)?;

        // Missing auto-loaded speakers.toml returns Ok(None).
        assert!(SpeakerMap::load_optional(None, &rev, EP, "r1")?.is_none());

        // Missing explicit path errors.
        let missing = dir.path().join("missing.toml");
        assert!(SpeakerMap::load(&missing, EP, "r1").is_err());
        assert!(SpeakerMap::load_optional(Some(&missing), &rev, EP, "r1").is_err());

        // Auto-loaded r1/speakers.toml is picked up when present.
        let auto_path = rev.join("speakers.toml");
        fs::write(
            &auto_path,
            format!(
                r#"
episode = "{EP}"
revision = "r1"
[speakers.speaker_0]
name = "Auto Host"
"#
            ),
        )?;
        let auto = SpeakerMap::load_optional(None, &rev, EP, "r1")?.unwrap();
        assert_eq!(
            auto.display_label(Some("speaker_0"), 1),
            "Auto Host (speaker_0)"
        );

        // Explicit path overrides auto-loaded file.
        let explicit_path = dir.path().join("explicit.toml");
        fs::write(
            &explicit_path,
            format!(
                r#"
episode = "{EP}"
revision = "r1"
[speakers.speaker_0]
name = "Explicit Host"
"#
            ),
        )?;
        let explicit = SpeakerMap::load(&explicit_path, EP, "r1")?;
        let via_opt = SpeakerMap::load_optional(Some(&explicit_path), &rev, EP, "r1")?.unwrap();
        assert_eq!(explicit.fingerprint(), via_opt.fingerprint());
        assert_eq!(
            via_opt.display_label(Some("speaker_0"), 1),
            "Explicit Host (speaker_0)"
        );

        // Stale revision on auto-loaded file returns an error.
        assert!(SpeakerMap::load_optional(None, &rev, EP, "r2").is_err());
        Ok(())
    }
}
