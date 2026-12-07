use super::{
    ApprovedPlan, dubbed_name,
    edition::{Language, hymt_label},
    sha256, store,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct TelegramShare {
    pub(crate) revision: u32,
    pub(crate) language: Language,
    pub(crate) chat: i64,
    pub(crate) topic: Option<i64>,
    episode: String,
    bundle: String,
    manifest: String,
    review_sha256: String,
    plan_blake3: String,
    provider_config_sha256: String,
    audio_blake3: String,
    filename: String,
}

pub(crate) fn digest_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

impl TelegramShare {
    pub(super) fn write(
        ep: &Path,
        manifest: &Path,
        output: &Path,
        scope: (i64, Option<i64>),
        edition: (&str, u32, Language),
        hashes: (&str, &str, &str),
    ) -> Result<String> {
        let path_name = |path: &Path| -> Result<String> {
            Ok(path
                .file_name()
                .and_then(|s| s.to_str())
                .context("invalid dubbing bundle path")?
                .into())
        };
        let (chat, topic) = scope;
        ensure!(
            chat != 0 && topic.is_none_or(|id| chat < 0 && id > 0),
            "invalid Telegram chat or forum topic"
        );
        let (episode, revision, language) = edition;
        let (review_sha256, plan_blake3, provider_config_sha256) = hashes;
        let share = Self {
            revision,
            language,
            chat,
            topic,
            episode: episode.into(),
            bundle: path_name(output.parent().context("dubbing bundle directory")?)?,
            manifest: path_name(manifest)?,
            review_sha256: review_sha256.into(),
            plan_blake3: plan_blake3.into(),
            provider_config_sha256: provider_config_sha256.into(),
            audio_blake3: store::digest(output)?,
            filename: path_name(output)?,
        };
        let bytes = serde_json::to_vec_pretty(&share)?;
        let id = store::hash(&bytes);
        store::atomic(
            &ep.join("dubbing-delivery").join(format!("{id}.json")),
            &bytes,
        )?;
        Ok(id)
    }

    pub(crate) fn read(
        ep: &Path,
        episode: &str,
        id: &str,
        chat: i64,
        topic: Option<i64>,
    ) -> Result<Self> {
        ensure!(digest_id(id), "invalid dubbing delivery identifier");
        let dir = ep.canonicalize()?.join("dubbing-delivery");
        let path = dir.join(format!("{id}.json"));
        ensure!(
            path.canonicalize()? == path && fs::symlink_metadata(&path)?.is_file(),
            "dubbing delivery approval is unavailable"
        );
        let bytes = fs::read(path)?;
        ensure!(
            store::hash(&bytes) == id,
            "dubbing delivery approval checksum mismatch"
        );
        let share: Self = serde_json::from_slice(&bytes)?;
        ensure!(
            share.chat == chat && share.topic == topic && share.episode == episode,
            "dubbing delivery approval is outside this conversation"
        );
        Ok(share)
    }

    fn attachment_label(&self, version: Option<&str>) -> String {
        let identity = store::hash(
            format!(
                "{}:{}:{}",
                self.plan_blake3, self.provider_config_sha256, self.audio_blake3
            )
            .as_bytes(),
        );
        let hymt = hymt_label(version);
        format!(
            "{}.{hymt}-synthetic-dub-{}",
            self.language.code(),
            &identity[..12]
        )
    }

    pub(crate) fn audio(&self, ep: &Path) -> Result<(PathBuf, String)> {
        let manifest_id = self
            .manifest
            .strip_prefix("source-evidence-")
            .and_then(|s| s.strip_suffix(".json"));
        ensure!(
            manifest_id.is_some_and(digest_id)
                && digest_id(&self.bundle)
                && digest_id(&self.review_sha256)
                && digest_id(&self.plan_blake3)
                && digest_id(&self.provider_config_sha256)
                && digest_id(&self.audio_blake3),
            "invalid approved dubbing identity"
        );
        let variant = store::hash(&serde_json::to_vec(&(
            &self.plan_blake3,
            &self.provider_config_sha256,
        ))?);
        let target = self.language.code();
        let bundle = ep
            .canonicalize()?
            .join(format!("r{}/dubbing/{}", self.revision, self.bundle));
        let plan = bundle.join(format!("plan-{target}-{}.json", self.plan_blake3));
        let approval: ApprovedPlan =
            store::read(&bundle.join(format!("approved-{}.json", self.review_sha256)))?;
        let version = approval.hymt_version.as_deref();
        ensure!(
            self.filename == dubbed_name(target, &variant, &self.audio_blake3, version)
                || self.filename == dubbed_name(target, &variant, &self.audio_blake3, None),
            "invalid approved dubbing filename"
        );
        let audio = bundle.join(&self.filename);
        ensure!(
            audio.canonicalize()? == audio && fs::symlink_metadata(&audio)?.is_file(),
            "approved dubbed audio is missing"
        );
        ensure!(
            approval.digest == self.plan_blake3
                && store::digest(&plan)? == self.plan_blake3
                && sha256(&bundle.join(&self.manifest))? == self.review_sha256
                && store::digest(&audio)? == self.audio_blake3,
            "reviewed dubbed edition differs from its approval"
        );
        Ok((audio, self.attachment_label(version)))
    }
}
