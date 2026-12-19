use super::{Job, Worker, storage_used};
use crate::{media, store};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

pub(super) const METADATA_RECOVERY: &str = "If the metadata message arrived, reply to it in this topic with the original audio attachment. Otherwise send the same audio with /resend in its caption.";

#[derive(Debug)]
pub(super) struct DownloadLimit(pub(super) u64);

impl std::fmt::Display for DownloadLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Audio exceeds the {0}-byte download limit. Send a smaller file or ask the operator about local Bot API uploads.",
            self.0
        )
    }
}

impl std::error::Error for DownloadLimit {}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Upload {
    file_id: String,
    unique_id: String,
    name: String,
    pub(super) size: Option<u64>,
    #[serde(default)]
    pub(super) episode: Option<String>,
}

fn audio_file(file: &Value) -> bool {
    file["mime_type"]
        .as_str()
        .is_some_and(|mime| mime.starts_with("audio/"))
        || file["file_name"]
            .as_str()
            .is_some_and(|name| media::provider_format(Path::new(&name.to_ascii_lowercase())))
}

impl Upload {
    pub(super) fn attachment(message: &Value) -> Option<(&Value, &'static str)> {
        message
            .get("audio")
            .map(|f| (f, "Telegram audio.mp3"))
            .or_else(|| message.get("voice").map(|f| (f, "Telegram voice.ogg")))
            .or_else(|| {
                message
                    .get("document")
                    .filter(|f| audio_file(f))
                    .map(|f| (f, "Telegram audio.bin"))
            })
    }

    pub(super) fn parse(file: &Value, default_name: &str, cap: u64) -> Result<Self> {
        let id = |field: &str| -> Result<String> {
            Ok(file[field]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 1024 && !s.chars().any(char::is_control))
                .context("Invalid Telegram audio identifier.")?
                .into())
        };
        let raw = file["file_name"].as_str().unwrap_or(default_name);
        let leaf = Path::new(raw.rsplit(['/', '\\']).next().unwrap_or(default_name));
        let stem = leaf.file_stem().and_then(|s| s.to_str()).unwrap_or("Audio");
        let ext = leaf
            .extension()
            .and_then(|s| s.to_str())
            .filter(|s| {
                !s.is_empty() && s.len() <= 10 && s.bytes().all(|b| b.is_ascii_alphanumeric())
            })
            .unwrap_or("bin");
        let name = format!(
            "{}.{}",
            crate::filename::component(stem),
            ext.to_ascii_lowercase()
        );
        let size = file
            .get("file_size")
            .map(|v| v.as_u64().context("Invalid Telegram audio size."))
            .transpose()?;
        ensure!(size != Some(0), "The audio attachment is empty.");
        if size.is_some_and(|n| n > cap) {
            return Err(DownloadLimit(cap).into());
        }
        Ok(Self {
            file_id: id("file_id")?,
            unique_id: id("file_unique_id")?,
            name,
            size,
            episode: None,
        })
    }

    pub(super) fn key(&self, user: i64, topic: Option<i64>, preview: bool) -> Result<String> {
        let digest = store::hash(&serde_json::to_vec(&(
            user,
            topic,
            &self.unique_id,
            preview,
        ))?);
        Ok(format!("audio:{digest}"))
    }

    pub(super) fn renew(&mut self, next: Self) {
        self.file_id = next.file_id;
        self.size = next.size;
    }
}

impl Worker<'_> {
    pub(super) fn uploaded_episode(&self, path: &Path, job: &mut Job) -> Result<String> {
        let cfg = &self.cfg.telegram;
        let upload = job.upload.as_mut().context("missing audio job input")?;
        if let Some(id) = &upload.episode {
            let ep = crate::episode(self.root, id)?;
            let audio: media::Audio = store::read(&ep.join("audio.json"))?;
            if audio.path(&ep, true)?.try_exists()?
                || job.cached_asr_only && job.voice_mode.is_some()
            {
                return Ok(id.clone());
            }
        }
        let cap = cfg
            .audio_input_limit()
            .min(cfg.max_data_bytes.saturating_sub(storage_used(self.root)?));
        if cap == 0 || upload.size.is_some_and(|n| n > cap) {
            return Err(DownloadLimit(cap).into());
        }
        let stage = tempfile::tempdir_in(self.dir.parent().context("Telegram job directory")?)?;
        let candidate = self
            .bot
            .download_file(
                crate::telegram::download::Attachment {
                    id: &upload.file_id,
                    unique_id: &upload.unique_id,
                    size: upload.size,
                    chat: job.chat,
                    message: job.message_id,
                    sender: job.user,
                },
                stage.path(),
                &upload.name,
                cap,
                cfg.local_audio_file_root
                    .as_deref()
                    .or(cfg.doc.local_file_root.as_deref()),
            )
            .map_err(|error| {
                if error.is::<super::TooLarge>() {
                    DownloadLimit(cap).into()
                } else {
                    error
                }
            })?;
        ensure!(
            upload
                .size
                .is_none_or(|n| candidate.metadata().is_ok_and(|m| m.len() == n)),
            "Telegram audio differs from declared size"
        );
        if let Some(id) = &upload.episode {
            let ep = crate::episode(self.root, id)?;
            let pinned: media::Audio = store::read(&ep.join("audio.json"))?;
            ensure!(
                pinned.hash == store::digest(&candidate)?,
                "replacement audio differs from saved checksum"
            );
        }
        let id = media::import_snapshot(self.root, &candidate, Path::new(&upload.name))?;
        upload.episode = Some(id.clone());
        store::save(path, job)?;
        Ok(id)
    }
}
