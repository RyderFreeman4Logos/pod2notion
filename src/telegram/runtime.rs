//! Keep the last valid worker configuration and pin transport and storage at startup.
use super::Mode;
use anyhow::{Context, Result, ensure};
use std::{
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

pub(super) struct Runtime {
    pub(super) settings: crate::Config,
    path: PathBuf,
    mode: Option<Mode>,
    endpoint: Option<String>,
    data_dir: Option<PathBuf>,
    accepted: Option<blake3::Hash>,
}

impl Runtime {
    pub(super) fn new(config: &crate::Config, path: &Path) -> Result<Self> {
        validate(config)?;
        let mut runtime = Self {
            settings: config.clone(),
            path: path.to_owned(),
            mode: config.telegram.mode,
            endpoint: config.telegram.endpoint.clone(),
            data_dir: config.data_dir.clone(),
            accepted: None,
        };
        match fs::read_to_string(path) {
            Ok(text) => runtime.apply(&text)?,
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    && crate::store::xdg("XDG_CONFIG_HOME", ".config")?.join("config.toml")
                        == path => {}
            Err(e) => return Err(e).context("reading Telegram configuration"),
        }
        // Keep the startup guard. A valid reload can revoke the last private user.
        let cfg = &runtime.settings.telegram;
        ensure!(
            cfg.owner_user_id.is_some()
                || (!cfg.allowed_users.is_empty() && !cfg.allowed_chats.is_empty()),
            "configure owner_user_id or both allowed_users and allowed_chats"
        );
        Ok(runtime)
    }

    pub(super) fn reload(&mut self) {
        if let Err(e) = self.try_reload() {
            eprintln!("Telegram config reload failed; keeping previous settings: {e:#}");
        }
    }

    pub(super) fn try_reload(&mut self) -> Result<()> {
        let text = fs::read_to_string(&self.path).context("reading Telegram configuration")?;
        self.apply(&text)
    }

    fn apply(&mut self, text: &str) -> Result<()> {
        let digest = blake3::hash(text.as_bytes());
        if self.accepted == Some(digest) {
            return Ok(());
        }
        // TOML's Display includes the source line, which can contain private settings.
        let mut next: crate::Config = toml::from_str(text).map_err(|_: toml::de::Error| {
            anyhow::anyhow!("invalid configuration TOML or field value")
        })?;
        let restart = next.telegram.mode != self.mode
            || next.telegram.endpoint != self.endpoint
            || next.telegram.large_file_transfer != self.settings.telegram.large_file_transfer
            || next.data_dir != self.data_dir;
        if restart {
            next.telegram.mode = self.mode;
            next.telegram.endpoint.clone_from(&self.endpoint);
            next.data_dir.clone_from(&self.data_dir);
            next.telegram
                .large_file_transfer
                .clone_from(&self.settings.telegram.large_file_transfer);
            eprintln!(
                "Telegram mode, endpoint, large_file_transfer or data_dir change requires a restart"
            );
        }
        validate(&next)?;
        self.settings = next;
        self.accepted = Some(digest);
        Ok(())
    }
}

fn validate(settings: &crate::Config) -> Result<()> {
    settings.asr.validate(
        settings.model.as_deref().unwrap_or("scribe_v3"),
        settings.language.as_deref(),
    )?;
    crate::keyterms::validate(
        settings.model.as_deref().unwrap_or("scribe_v3"),
        settings.keyterms.as_deref().unwrap_or_default(),
    )?;
    if settings.keyterms.is_none() {
        settings.contextual_keyterms.validate()?;
        if settings.contextual_keyterms.enabled {
            crate::keyterms::validate_model(settings.model.as_deref().unwrap_or("scribe_v3"))?;
        }
    }
    let cfg = &settings.telegram;
    if let Some(target) = &cfg.mcp {
        target.validate(cfg)?;
    }
    settings.casting.validate()?;
    cfg.casting_preference().validate()?;
    cfg.external_voices
        .validate(cfg.single_voice, !cfg.voices.is_empty())?;
    ensure!(
        cfg.owner_user_id.is_none_or(|id| id > 0),
        "owner_user_id must be positive"
    );
    ensure!(
        cfg.allow_owner_groups != Some(true) || cfg.owner_user_id.is_some(),
        "allow_owner_groups requires owner_user_id"
    );
    ensure!(
        (1..=128).contains(&cfg.max_queued)
            && (cfg.max_queued..=4096).contains(&cfg.max_jobs)
            && cfg.max_data_bytes > 0
            && cfg.max_pending_per_user > 0,
        "invalid queue or storage limit"
    );
    ensure!(
        cfg.daily_budget_usd.is_finite() && cfg.daily_budget_usd >= 0.0,
        "daily_budget_usd must be finite and nonnegative"
    );
    ensure!(
        cfg.asr_usd_per_hour.is_finite() && cfg.asr_usd_per_hour > 0.0,
        "asr_usd_per_hour must be finite and positive"
    );
    let (_, budget) = cfg.transport()?;
    if let Some(program) = &cfg.large_file_transfer {
        ensure!(
            cfg.mode() == Mode::Cloud
                && program.is_absolute()
                && program.metadata().is_ok_and(|m| m.is_file()
                    && m.permissions().mode() & 0o111 != 0
                    && m.permissions().mode() & 0o022 == 0),
            "large_file_transfer requires a trusted absolute executable and cloud mode"
        );
    }
    cfg.doc
        .validate(cfg.mode() == Mode::Local, cfg.large_file_transfer.is_some())?;
    ensure!(
        (1..=cfg.audio_transport_limit()).contains(&cfg.audio_input_limit()),
        "max_audio_input_bytes outside Telegram transport limit"
    );
    if let Some(root) = &cfg.local_audio_file_root {
        ensure!(
            cfg.mode() == super::Mode::Local && root.is_absolute() && root.is_dir(),
            "local_audio_file_root requires an absolute directory in local mode"
        );
    }

    ensure!(
        cfg.retry_upload_bytes.is_none_or(|n| n > 0 && n < budget),
        "retry_upload_bytes must be positive and below max_upload_bytes"
    );
    cfg.audio.validate()?;
    crate::edition::Edition::delivery(
        cfg.language,
        &cfg.voices,
        cfg.random_reuse,
        cfg.single_voice,
        cfg.local_tts,
        cfg.volume.clone(),
    )?;
    if let Some(p) = &cfg.notion_parent {
        crate::notion::canonical_parent(p)?;
    }
    if let Some(program) = &cfg.restricted_downloader {
        ensure!(
            program.is_absolute()
                && program
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0),
            "restricted_downloader must be an existing absolute executable"
        );
    }
    Ok(())
}
