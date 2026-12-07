use crate::store;
use anyhow::{Context, Result, ensure};
use clap::Args;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{Seek, Write},
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Args, Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Selection {
    /// md2audio's operator-managed provider configuration for a named voice pool.
    #[arg(long, requires_all = ["audio", "voice_alias", "tts_voice_catalog"], conflicts_with_all = ["single_voice", "voice", "swap_voices"])]
    pub(crate) tts_provider_config: Option<PathBuf>,
    /// md2audio speaker config v2 containing the selected aliases.
    #[arg(long, requires = "tts_provider_config")]
    pub(crate) tts_voice_catalog: Option<PathBuf>,
    /// Select a named provider-qualified voice in this order (repeatable).
    #[arg(long, requires = "tts_provider_config")]
    pub(crate) voice_alias: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct VoiceBinding {
    pub(super) provider: String,
    pub(super) voice: String,
}

pub(super) fn voice_config(voices: impl Iterator<Item = VoiceBinding>) -> Result<String> {
    #[derive(Serialize)]
    struct Config {
        schema_version: u32,
        speakers: BTreeMap<String, VoiceBinding>,
    }
    let config = Config {
        schema_version: 2,
        speakers: voices
            .enumerate()
            .map(|(index, binding)| (format!("Voice{}", index + 1), binding))
            .collect(),
    };
    Ok(toml::to_string(&config)?)
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct Pin {
    pub(super) path: PathBuf,
    pub(super) provider_blake3: String,
    catalog: PathBuf,
    catalog_blake3: String,
    aliases: Vec<String>,
}

impl Selection {
    pub(crate) fn validate(&self, single_voice: bool, has_explicit_voices: bool) -> Result<()> {
        if self.tts_provider_config.is_some()
            || self.tts_voice_catalog.is_some()
            || !self.voice_alias.is_empty()
        {
            ensure!(
                !single_voice
                    && !has_explicit_voices
                    && self.tts_provider_config.is_some()
                    && self.tts_voice_catalog.is_some()
                    && !self.voice_alias.is_empty()
                    && self
                        .voice_alias
                        .iter()
                        .all(|alias| !alias.trim().is_empty()),
                "select a provider config, a voice catalog and aliases together for a multi-voice edition"
            );
        }
        Ok(())
    }

    pub(super) fn pin(&self) -> Result<Option<Pin>> {
        let Some(path) = &self.tts_provider_config else {
            return Ok(None);
        };
        let path = path
            .canonicalize()
            .context("locating md2audio provider config")?;
        let catalog = self
            .tts_voice_catalog
            .as_ref()
            .context("missing md2audio voice catalog")?
            .canonicalize()
            .context("locating md2audio voice catalog")?;
        Ok(Some(Pin {
            provider_blake3: store::digest(&path)?,
            path,
            catalog_blake3: store::digest(&catalog)?,
            catalog,
            aliases: self.voice_alias.clone(),
        }))
    }
}

impl Pin {
    pub(super) fn configure(&self, cmd: &mut Command) -> Result<()> {
        let bytes = fs::read(&self.path).context("reading the pinned provider config")?;
        ensure!(
            store::hash(&bytes) == self.provider_blake3,
            "md2audio provider config changed; restore the pinned config or start a new edition"
        );
        let mut config = tempfile::tempfile()?;
        config.write_all(&bytes)?;
        config.rewind()?;
        cmd.args(["--provider-config", "/dev/stdin"]).stdin(config);
        Ok(())
    }

    pub(super) fn pool(&self, dir: &Path) -> Result<Vec<VoiceBinding>> {
        #[derive(Deserialize)]
        struct Catalog {
            schema: String,
            speakers: BTreeMap<String, CatalogEntry>,
        }

        #[derive(Deserialize)]
        struct CatalogEntry {
            provider: String,
            profile: String,
            voice: Option<String>,
        }

        let key = store::hash(&serde_json::to_vec(&(
            "md2audio.voice-catalog.v1",
            &self.provider_blake3,
            &self.catalog_blake3,
            &self.aliases,
        ))?);
        let fp = dir.join("provider-casting").join(format!("{key}.json"));
        if fp.is_file() {
            return store::read(&fp);
        }
        let spec = tempfile::tempdir()?;
        let speakers = spec.path().join("speakers.toml");
        let bytes = fs::read(&self.catalog).context("reading the pinned alias catalog")?;
        ensure!(
            store::hash(&bytes) == self.catalog_blake3,
            "md2audio alias catalog changed; restore the pinned config or start a new edition"
        );
        fs::write(&speakers, bytes)?;
        let caps = store::checked(
            Command::new("md2audio")
                .env_remove("ELEVENLABS_API_KEY")
                .args(["capabilities", "--json"]),
        )
        .context("external preset support requires md2audio with capabilities v1")?;
        let caps: serde_json::Value = serde_json::from_slice(&caps.stdout)?;
        ensure!(
            caps["schema"] == "md2audio.capabilities.v1"
                && caps["provider_config_schema_version"] == 2,
            "md2audio is incompatible with version 2 speaker provider configuration"
        );
        let mut cmd = Command::new("md2audio");
        cmd.args(["voices", "--json", "--speaker-config"])
            .arg(speakers);
        let catalog = self
            .checked_configured(&mut cmd)
            .context("md2audio rejected the configured voice catalog")?;
        let catalog: Catalog = serde_json::from_slice(&catalog.stdout)?;
        ensure!(
            catalog.schema == "md2audio.voice-catalog.v1",
            "unsupported md2audio voice catalog version"
        );
        let mut pool = Vec::new();
        for alias in &self.aliases {
            let entry = catalog
                .speakers
                .get(alias)
                .with_context(|| format!("voice alias {alias} is absent from the catalog"))?;
            ensure!(
                matches!(entry.profile.as_str(), "edge" | "preset"),
                "voice alias {alias} requires a reference; use an approved dubbing plan"
            );
            let binding = VoiceBinding {
                provider: entry.provider.clone(),
                voice: entry
                    .voice
                    .clone()
                    .context("md2audio catalog preset voice has no name")?,
            };
            let duplicate = pool.iter().any(|previous: &VoiceBinding| {
                previous.provider == binding.provider
                    && if binding.provider == "edge" {
                        previous.voice.eq_ignore_ascii_case(&binding.voice)
                    } else {
                        previous.voice == binding.voice
                    }
            });
            if !duplicate {
                pool.push(binding);
            }
        }
        ensure!(!pool.is_empty(), "empty provider-qualified voice pool");
        store::save(&fp, &pool)?;
        Ok(pool)
    }
}

pub(super) fn two_bindings(config: &str) -> Result<Option<[VoiceBinding; 2]>> {
    #[derive(Deserialize)]
    struct Config {
        speakers: BTreeMap<String, VoiceBinding>,
    }
    let config: Config = toml::from_str(config)?;
    let [a, b] = ["Voice1", "Voice2"].map(|name| config.speakers.get(name).cloned());
    Ok(match (a, b) {
        (Some(a), Some(b)) if config.speakers.len() == 2 && a != b => Some([a, b]),
        _ => None,
    })
}

impl Pin {
    fn checked_configured(&self, cmd: &mut Command) -> Result<std::process::Output> {
        self.configure(cmd)?;
        let output = cmd
            .env_remove("ELEVENLABS_API_KEY")
            .env_remove("POD2NOTION_TELEGRAM_TOKEN")
            .output()
            .context("starting md2audio")?;
        ensure!(
            output.status.success(),
            "md2audio failed ({})",
            output.status
        );
        Ok(output)
    }

    pub(super) fn check_plan(&self, script: &Path, voices: &Path) -> Result<()> {
        let mut cmd = Command::new("md2audio");
        cmd.args([
            "plan",
            "--multi-speaker",
            "--no-strip",
            "--json",
            "--speaker-config",
        ])
        .arg(voices)
        .arg(script);
        let plan = self
            .checked_configured(&mut cmd)
            .context("md2audio rejected the planned provider routing")?;
        let plan: serde_json::Value = serde_json::from_slice(&plan.stdout)?;
        ensure!(
            plan["schema"] == "md2audio.turn-preview.v1"
                && plan["turns"]
                    .as_array()
                    .is_some_and(|turns| !turns.is_empty()),
            "unsupported md2audio turn-preview format"
        );
        Ok(())
    }
}
