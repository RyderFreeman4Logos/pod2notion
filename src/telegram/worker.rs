//! Single poller per bot. Commit each job mutation before acknowledging its update.
mod control;
pub(super) mod documents;
mod dubbing;
pub(crate) mod mcp;
mod metadata;
mod progress;
mod swap;
mod uploads;
use super::{Bot, Config, Rejected, TooLarge, audio, runtime::Runtime};
use crate::{Artifact, Export, Run, Stages, edition::Edition, store, url_norm};
use anyhow::{Context, Result, ensure};
use control::Delivery;
use progress::Progress;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::HashMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use url::Url;

#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
enum Status {
    #[default]
    Pending,
    AwaitingConfirm,
    AwaitingOwnerApproval,
    Failed,
    Done,
}
#[derive(Clone, Copy, Serialize, Deserialize)]
enum VoiceMode {
    RandomReuse,
    SingleVoice,
}

#[derive(Serialize, Deserialize)]
struct Sent {
    variant: String,
    file_id: String,
    #[serde(default)]
    filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    translation: Option<String>,
    delivered: bool,
}
impl Sent {
    fn translation_language(&self, stem: &str) -> Option<crate::edition::Language> {
        // Both languages are attached regardless of which one was translated.
        if self.filename.ends_with(".srt") {
            return None;
        }
        let label = match &self.translation {
            Some(label) => label.as_str(),
            None => self.filename.strip_prefix(stem)?.strip_prefix('.')?,
        };
        match label.split_once('.')?.0 {
            "zh" => Some(crate::edition::Language::Zh),
            "en" => Some(crate::edition::Language::En),
            _ => None,
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Job {
    chat: i64,
    user: i64,
    url: String,
    #[serde(default)]
    document: Option<documents::Document>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    upload: Option<uploads::Upload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vad: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vad_default: Option<bool>,
    #[serde(default)]
    asr_preview: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    no_preset: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    verify_edge: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    verification_request: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    verification_resume_after: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    verification_summary: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    verification_resend: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    verification_sibling: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    edition: Option<crate::edition::Edition>,
    update: i64,
    #[serde(default)]
    epoch: u64,
    #[serde(default)]
    batch_index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mcp: Option<mcp::Ticket>,
    status: Status,
    stage: String,
    sent: Vec<Sent>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    subtitles_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metadata: Option<metadata::DeliveryState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    translated_metadata: Option<metadata::DeliveryState>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    cached_asr_only: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    awaiting_first_pin: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    voice_mode: Option<VoiceMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    casting: Option<crate::edition::Baseline>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    cast_messages: Vec<swap::CastMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    swap: Option<crate::edition::Baseline>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    auto_swap_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auto_swap: Option<swap::AutoSwap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dub: Option<dubbing::Delivery>,
    smaller: Vec<Artifact>,
    #[serde(default)]
    message_id: Option<i64>,
    #[serde(default)]
    last_event: String,
    #[serde(default)]
    progress_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_cards: Vec<progress::PendingCard>,
    #[serde(default)]
    topic: Option<i64>,
    #[serde(default)]
    requester: String,
    #[serde(default)]
    title: String,
    // Strict Edge retries can run after metadata checkpoints have been removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    translated_title: Option<String>,
    #[serde(default)]
    filename: String,
    #[serde(default)]
    ticket: String,
    #[serde(default)]
    expires: u64,
    #[serde(default)]
    confirmed: bool,
    #[serde(default)]
    approved_by: Option<i64>,
    #[serde(default)]
    quoted_usd: f64,
    #[serde(default)]
    grant_revision: String,
    #[serde(default)]
    notice: Option<String>,
    #[serde(default)]
    owner_notice: Option<String>,
    #[serde(default)]
    cleanup_episode: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Cursor {
    offset: i64,
    epoch: u64,
    received_at: u64,
}

fn unix_seconds(time: SystemTime) -> Result<u64> {
    Ok(time.duration_since(UNIX_EPOCH)?.as_secs())
}

impl Cursor {
    fn for_poll(path: &Path) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Saved {
            Current(Cursor),
            Legacy(i64),
        }
        if !path.try_exists()? {
            return Ok(Self {
                epoch: 1,
                ..Self::default()
            });
        }
        let mut cursor = match store::read(path)? {
            Saved::Current(c) => c,
            Saved::Legacy(offset) => Self {
                offset,
                epoch: 0,
                received_at: unix_seconds(path.metadata()?.modified()?)?,
            },
        };
        // Unconfirmed updates expire after 24 hours. IDs can restart lower after a week.
        if unix_seconds(SystemTime::now())?.saturating_sub(cursor.received_at) > 24 * 60 * 60 {
            cursor.epoch = cursor
                .epoch
                .checked_add(1)
                .context("Telegram cursor epoch overflow")?;
            cursor.offset = 0;
        }
        Ok(cursor)
    }
}

fn authorized(cfg: &Config, user: i64, chat: i64) -> bool {
    user > 0
        && user == chat
        && (cfg.owner_user_id == Some(user)
            || (cfg.allowed_users.contains(&user) && cfg.allowed_chats.contains(&chat)))
}

// Generic sites require the operator-controlled downloader at both network boundaries.
fn source(raw: &str, restricted: bool) -> Result<url_norm::CanonicalUrl> {
    let input = Url::parse(raw)?;
    ensure!(
        raw.len() <= 2048
            && !raw.chars().any(char::is_whitespace)
            && (input.scheme() == "https" || restricted && input.scheme() == "http")
            && input.port().is_none()
            && !url_norm::has_userinfo(raw),
        "expected a public HTTPS episode"
    );
    ensure!(
        restricted || url_norm::direct_platform_episode(&input),
        "expected a direct YouTube video or X status"
    );
    let url = url_norm::canonicalize_url(raw)?;
    ensure!(
        restricted || url.known_episode_key.is_some(),
        "expected a canonical platform URL"
    );
    if restricted {
        for host in [input, Url::parse(&url.fetch)?] {
            let public_name = host.domain().unwrap_or("").trim_end_matches('.');
            ensure!(
                matches!(host.scheme(), "http" | "https")
                    && host.port().is_none()
                    && !url_norm::has_userinfo(host.as_str())
                    && public_name.contains('.')
                    && ![".localhost", ".local", ".internal", ".home.arpa"]
                        .iter()
                        .any(|suffix| public_name.ends_with(suffix)),
                "expected a public DNS episode URL"
            );
        }
    }
    Ok(url)
}

fn usage(dir: &Path) -> std::io::Result<u64> {
    let mut total = 0u64;
    for entry in fs::read_dir(dir)? {
        let bytes = (|| -> std::io::Result<u64> {
            let entry = entry?;
            let ty = entry.file_type()?;
            if ty.is_file() {
                return Ok(entry.metadata()?.len());
            }
            if ty.is_dir() {
                return usage(&entry.path());
            }
            Ok(0)
        })();
        match bytes {
            Ok(bytes) => total = total.saturating_add(bytes),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}
fn check_space(root: &Path, cfg: &Config) -> Result<()> {
    ensure!(
        storage_used(root)? < cfg.max_data_bytes,
        "data directory reached max_data_bytes"
    );
    Ok(())
}
fn storage_used(root: &Path) -> Result<u64> {
    let data = usage(root)?;
    match audio::unsplit_root()?.canonicalize() {
        Ok(cache) if !cache.starts_with(root) => Ok(data.saturating_add(usage(&cache)?)),
        Ok(_) => Ok(data),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(data),
        Err(e) => Err(e.into()),
    }
}
pub(super) fn json_args(body: Value) -> Vec<String> {
    vec![
        "--header".into(),
        "Content-Type: application/json".into(),
        "--data-binary".into(),
        body.to_string(),
    ]
}
fn reply_parameters(id: i64) -> Value {
    json!({"message_id":id, "allow_sending_without_reply":true})
}

fn message_topic(msg: &Value) -> Option<i64> {
    msg["message_thread_id"]
        .as_i64()
        .filter(|id| *id > 0 && msg["is_topic_message"] == true)
}

impl Job {
    fn confirmed_translation(&self) -> Option<(&Sent, crate::edition::Language)> {
        self.sent.iter().rev().find_map(|receipt| {
            (receipt.delivered && receipt.filename.ends_with(".md"))
                .then(|| receipt.translation_language(&self.filename))
                .flatten()
                .map(|lang| (receipt, lang))
        })
    }
    fn translation_language(&self, fallback: crate::edition::Language) -> crate::edition::Language {
        self.swap
            .as_ref()
            .map(|pin| pin.language)
            .or_else(|| self.edition.as_ref().and_then(|edition| edition.translate))
            .or_else(|| self.casting.as_ref().map(|casting| casting.language))
            .or_else(|| {
                self.sent
                    .iter()
                    .find_map(|receipt| receipt.translation_language(&self.filename))
            })
            .unwrap_or(fallback)
    }

    fn deferred_alternate(&self) -> Option<&crate::edition::Baseline> {
        self.auto_swap
            .as_ref()
            .filter(|swap| swap.deferred)
            .map(|swap| &swap.baseline)
    }

    fn start_delivery(&mut self) {
        self.awaiting_first_pin = self.upload.is_none() && self.document.is_none();
        self.smaller.clear();
        self.enable_auto_swap();
        self.metadata = None;
        self.translated_metadata = None;
        if self.document.is_some() {
            self.translated_title = None;
        }
        for part in &mut self.sent {
            part.delivered = false;
        }
    }

    fn enable_auto_swap(&mut self) {
        self.auto_swap_enabled = self.document.is_none()
            && self.dub.is_none()
            && !self.no_preset
            && !self.asr_preview
            && !self.verify_edge;
        self.auto_swap = self
            .casting
            .as_ref()
            .filter(|_| self.auto_swap_enabled)
            .cloned()
            .map(swap::AutoSwap::new);
    }

    fn reply(&self) -> Option<i64> {
        self.message_id.filter(|_| self.chat < 0)
    }
    fn waiting(&self) -> bool {
        matches!(
            self.status,
            Status::AwaitingConfirm | Status::AwaitingOwnerApproval
        )
    }
}

fn text_body(
    chat: i64,
    msg: &str,
    reply: Option<i64>,
    topic: Option<i64>,
    disable_preview: bool,
) -> Value {
    let mut body = json!({"chat_id":chat,"text":msg});
    if disable_preview {
        body["link_preview_options"] = json!({"is_disabled":true});
    }
    if let Some(topic) = topic {
        body["message_thread_id"] = json!(topic);
    }
    if let Some(id) = reply {
        body["reply_parameters"] = reply_parameters(id);
    }
    body
}

fn attachment_caption(title: &str, suffix: &str) -> String {
    let remaining = 1024 - suffix.encode_utf16().count();
    let mut caption: String = title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .scan(remaining, |remaining, c| {
            *remaining = remaining.checked_sub(c.len_utf16())?;
            Some(c)
        })
        .collect();
    caption.push_str(suffix);
    caption
}

impl Bot {
    fn message(&self, chat: i64, msg: &str, reply: Option<i64>) -> Result<()> {
        self.send_text(chat, msg, reply, None)?;
        Ok(())
    }
    fn send_text(
        &self,
        chat: i64,
        msg: &str,
        reply: Option<i64>,
        topic: Option<i64>,
    ) -> Result<Value> {
        self.send_text_with(chat, msg, reply, topic, false)
    }
    fn send_text_with(
        &self,
        chat: i64,
        msg: &str,
        reply: Option<i64>,
        topic: Option<i64>,
        disable_preview: bool,
    ) -> Result<Value> {
        self.request(
            "sendMessage",
            &json_args(text_body(chat, msg, reply, topic, disable_preview)),
        )
    }
    fn upload(
        &self,
        target: (i64, Option<i64>, Option<i64>),
        (file, filename, track_title): (&Path, &str, Option<&str>),
        audio: bool,
        caption: &str,
        budget: u64,
        reuse: Option<&str>,
    ) -> Result<(String, i64)> {
        let (chat, reply, topic) = target;
        let (method, field) = if audio {
            ("sendAudio", "audio")
        } else {
            ("sendDocument", "document")
        };
        let bytes = fs::symlink_metadata(file)?;
        ensure!(
            bytes.is_file() && bytes.len() > 0,
            "invalid delivery artifact"
        );
        if !audio
            && self.large_file_transfer.is_some()
            && budget.min(self.budget) == super::transfer::CLOUD_UPLOAD
            && bytes.len() > super::transfer::CLOUD_UPLOAD
        {
            ensure!(
                bytes.len() <= super::transfer::LARGE_LIMIT,
                "document exceeds large transfer limit"
            );
            let sent = self.uploading(chat, topic, || {
                let request = json!({"action":"send_document", "chat_id":chat, "thread_id":topic,
                    "reply_to_message_id":reply, "path":file, "filename":filename, "caption":caption,
                    "expected_size":bytes.len()});
                let mut response = Vec::new();
                self.transfer(request, &mut response, 4096)?;
                serde_json::from_slice(&response).context("invalid large file acknowledgement")
            })?;
            let message = sent["message_id"]
                .as_i64()
                .filter(|id| *id > 0)
                .context("missing large file receipt")?;
            ensure!(
                sent["chat_id"].as_i64() == Some(chat)
                    && sent.get("thread_id") == Some(&json!(topic))
                    && sent["size"].as_u64() == Some(bytes.len()),
                "wrong large file receipt"
            );
            // MTProto acknowledges a message, but does not issue a reusable Bot API file_id.
            return Ok((String::new(), message));
        }
        if bytes.len() > budget.min(self.budget) {
            return Err(TooLarge.into());
        }
        let upload = || -> Result<Value> {
            let path = file.to_str().context("invalid file path")?;
            ensure!(!path.chars().any(char::is_control), "invalid upload path");
            let escaped = path.replace('\\', "\\\\").replace('"', "\\\"");
            let filename = filename.replace('\\', "\\\\").replace('"', "\\\"");
            let mut args = vec![
                "--form-string".into(),
                format!("chat_id={chat}"),
                "--form-string".into(),
                format!("caption={caption}"),
                "--form".into(),
                format!("{field}=@\"{escaped}\";filename=\"{filename}\""),
            ];
            if let Some(title) = track_title {
                args.extend(["--form-string".into(), format!("title={title}")]);
            }
            if let Some(id) = reply {
                args.extend([
                    "--form-string".into(),
                    format!("reply_parameters={}", reply_parameters(id)),
                ]);
            }
            if let Some(topic) = topic {
                args.extend(["--form-string".into(), format!("message_thread_id={topic}")]);
            }
            self.uploading(chat, topic, || self.request(method, &args))
        };
        let msg = if let Some(id) = reuse {
            let mut body = json!({"chat_id":chat, field:id,"caption":caption});
            if let Some(title) = track_title {
                body["title"] = json!(title);
            }
            if let Some(id) = reply {
                body["reply_parameters"] = reply_parameters(id);
            }
            if let Some(topic) = topic {
                body["message_thread_id"] = json!(topic);
            }
            match self.request(method, &json_args(body)) {
                Err(e) if e.downcast_ref::<Rejected>().is_some_and(|r| r.0 == 400) => upload()?,
                other => other?,
            }
        } else {
            upload()?
        };
        ensure!(
            msg["chat"]["id"].as_i64() == Some(chat),
            "missing delivery chat confirmation"
        );
        let id = msg[field]["file_id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 1024)
            .context("missing Telegram file ID")?;
        ensure!(message_topic(&msg) == topic, "wrong delivery topic");
        let message_id = msg["message_id"]
            .as_i64()
            .filter(|id| *id > 0)
            .context("missing Telegram delivery message ID")?;
        Ok((id.to_owned(), message_id))
    }
}

struct Worker<'a> {
    root: &'a Path,
    cfg: &'a crate::Config,
    runtime: &'a RefCell<Runtime>,
    bot: &'a Bot,
    username: &'a str,
    bot_id: i64,
    progress: Progress,
    ownership: &'a RefCell<HashMap<(i64, i64), Instant>>,
    dir: PathBuf,
}

fn job_key(chat: i64, url: &str) -> String {
    store::hash(format!("{chat}\0{url}").as_bytes())
}

impl Worker<'_> {
    fn job_path(&self, chat: i64, url: &str) -> PathBuf {
        self.dir.join(format!("{}.json", job_key(chat, url)))
    }
    fn jobs(&self) -> Result<Vec<(PathBuf, Job)>> {
        let mut jobs = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            if entry.path().extension().is_some_and(|ext| ext == "json") {
                ensure!(entry.file_type()?.is_file(), "invalid job record");
                jobs.push((entry.path(), store::read::<Job>(&entry.path())?));
            }
        }
        jobs.sort_by_key(|(_, j)| (j.epoch, j.update, j.batch_index));
        Ok(jobs)
    }
    fn publish(&self, job: &Job) -> bool {
        !(job.verification_sibling || (job.cached_asr_only && job.voice_mode.is_some()))
            && self.cfg.telegram.notion_parent.is_some()
            && (job.chat > 0 || self.cfg.telegram.group_notion_publish)
    }
    fn preset_edition(&self, job: &Job) -> Result<Edition> {
        let cfg = &self.cfg.telegram;
        let (random_reuse, single_voice, voices) = match job.voice_mode {
            Some(VoiceMode::RandomReuse) => (Some(true), false, cfg.voices.as_slice()),
            Some(VoiceMode::SingleVoice) => {
                (Some(false), true, &cfg.voices[..cfg.voices.len().min(1)])
            }
            None => (cfg.random_reuse, cfg.single_voice, cfg.voices.as_slice()),
        };
        Edition::delivery(
            job.translation_language(cfg.language),
            voices,
            random_reuse,
            single_voice,
            cfg.local_tts,
            cfg.volume.clone(),
        )?
        .with_casting_preference(cfg.casting_preference())?
        .with_provider_selection(&cfg.external_voices)
    }
    fn make_cached_edge_sibling(&self, job: &mut Job, ordinary: &Job) -> Result<()> {
        use crate::{
            asr,
            edition::{SourceProvenance, verification::Request},
            render,
        };
        ensure!(
            ordinary.status == Status::Done
                && !ordinary.verify_edge
                && !ordinary.asr_preview
                && ordinary.dub.is_none()
                && ordinary.swap.is_none()
                && ordinary.document.is_none(),
            "Edge verification needs a completed ordinary episode"
        );
        let (receipt, lang) = ordinary
            .confirmed_translation()
            .context("no confirmed translation receipt")?;
        let (id, upload) = if let Some(upload) = &ordinary.upload {
            (upload.episode.clone(), Some(upload.clone()))
        } else {
            let norm = url_norm::canonicalize_url(&ordinary.url)?;
            (crate::locate_cached(self.root, &ordinary.url, &norm)?, None)
        };
        let id = id.context("episode cache is missing")?;
        let ep = crate::episode(self.root, &id)?.canonicalize()?;
        ensure!(
            ep.starts_with(self.root.join("episodes")),
            "episode outside data directory"
        );
        let _lock = store::lock(&ep)?;
        let meta: crate::media::Metadata = store::read(&ep.join("metadata.json"))?;
        ensure!(meta.key() == id, "episode identity mismatch");
        let label = receipt.translation.as_deref();
        let (revision, generation) = if let Some(label) = label {
            let mut parts = label.rsplit('-');
            // The right side of a translation label is <revision>-<generation>-<digest>.
            parts.next();
            let mut ordinal = |prefix| -> Result<u32> {
                parts
                    .next()
                    .and_then(|piece| piece.strip_prefix(prefix))
                    .and_then(|number| number.parse().ok())
                    .filter(|n| *n != 0)
                    .context("invalid translation receipt version")
            };
            let generation = ordinal('t')?;
            let revision = ordinal('r')?;
            (revision, generation)
        } else {
            let revision = crate::revision(&ep)?;
            let path = ep.join(format!(
                "r{revision}/translations/{}/revision.json",
                lang.code()
            ));
            (revision, store::read(&path)?)
        };
        let rev_name = format!("r{revision}");
        let rev = ep.join(&rev_name);
        let dir = rev
            .join("translations")
            .join(lang.code())
            .join(format!("t{generation}"));
        let delivered = format!("{id} {rev_name}/t{generation} Translation (1/1)");
        ensure!(
            part_variant(&delivered, &dir.join("transcript.md"))? == receipt.variant,
            "cached translated Markdown does not match its confirmed Telegram receipt"
        );
        let plan: asr::Plan = store::read(&rev.join("plan.json"))?;
        ensure!(
            !plan.parts.is_empty() && asr::checkpoints(&rev, &plan)?.0 == plan.parts.len(),
            "Edge verification needs a complete ASR cache"
        );
        let mut options = match &ordinary.edition {
            Some(options) => options.clone(),
            None => self.preset_edition(ordinary)?,
        };
        options.translate = Some(lang);
        options = self.edge_edition(options)?;
        let source = SourceProvenance {
            filename: &ordinary.filename,
            episode: &id,
            revision: &rev_name,
            asr_fingerprint: &asr::source_fingerprint(&rev, &plan)?,
            segments_fingerprint: &render::fingerprint(&render::segments(asr::replay(
                &rev, &plan,
            )?)?)?,
        };
        let request = Request::prepare_cached(&dir, &rev, &source, generation, label, &options)?;
        job.edition = Some(options);
        job.upload = upload;
        job.verification_request = Some(request.path);
        job.verification_sibling = true;
        job.filename.clone_from(&ordinary.filename);
        job.title.clone_from(&ordinary.title);
        job.translated_title.clone_from(&ordinary.translated_title);
        Ok(())
    }
    fn edge_edition(&self, edition: Edition) -> Result<Edition> {
        edition.with_edge_verification(
            self.cfg
                .telegram
                .edge_verification_config
                .clone()
                .context("Edge verification is disabled")?,
        )
    }
    fn deliver(
        &self,
        job: &mut Job,
        path: &Path,
        artifact_root: &Path,
        (label, meta): (&str, Option<&crate::media::Metadata>),
        (kind, file, translation): (Artifact, &Path, Option<&str>),
    ) -> Result<()> {
        let cfg = &self.cfg.telegram;
        let swapped = translation.is_some_and(|label| label.ends_with(".swapped"));
        let name = if swapped {
            "swapped audio".to_owned()
        } else {
            format!("{kind:?}")
        };
        job.stage = format!("{name} upload");
        self.progress.set(format!("Preparing {name} for delivery"));
        store::save(path, job)?;
        check_space(self.root, cfg)?;
        let file = file.canonicalize()?;
        ensure!(
            file.starts_with(artifact_root),
            "artifact outside delivery source"
        );
        let is_audio = matches!(
            kind,
            Artifact::OriginalAudio | Artifact::Speech | Artifact::DubbedSpeech
        );
        let lang = match &job.dub {
            Some(pin) => self.dubbing_language(job, pin)?,
            None => job.translation_language(cfg.language),
        };
        let subtitle = match kind {
            Artifact::EnglishSubtitle => Some(crate::edition::Language::En),
            Artifact::ChineseSubtitle => Some(crate::edition::Language::Zh),
            _ => None,
        };
        let translated_title = job
            .translated_title
            .as_deref()
            .filter(|_| translation.is_some() || subtitle == Some(lang));
        let title = translated_title
            .or_else(|| meta.map(|m| m.title.as_str()))
            .unwrap_or(&job.title)
            .to_owned();
        let localized_name = translated_title.is_some()
            && (subtitle.is_some() || translation.is_some_and(|l| l.starts_with("zh.")));
        let reduced = cfg.retry_upload_bytes.unwrap_or(self.bot.budget * 4 / 5);
        loop {
            let smaller = job
                .auto_swap
                .as_ref()
                .filter(|_| swapped)
                .map_or_else(|| job.smaller.contains(&kind), |swap| swap.smaller);
            let budget = if smaller { reduced } else { self.bot.budget };
            let translated_name = |suffix: &str| match meta {
                Some(m) if localized_name => {
                    crate::filename::translated_episode(&title, &m.id, suffix)
                }
                None if localized_name => {
                    crate::filename::translated(&crate::filename::component(&title), suffix)
                }
                _ => crate::filename::translated(&job.filename, suffix),
            };
            let parts = if is_audio {
                audio::prepare(
                    &self.root.join("telegram/audio"),
                    &file,
                    budget,
                    &cfg.audio,
                    cfg.max_data_bytes.saturating_sub(storage_used(self.root)?),
                )?
            } else {
                vec![file.clone()]
            };
            check_space(self.root, cfg)?;
            if is_audio && parts.len() > 1 && cfg.unsplit_cache_bytes > 0 {
                let revision = label
                    .rsplit_once(' ')
                    .map_or(label, |(_, revision)| revision);
                let stem = match translation {
                    Some(label) => {
                        let suffix = crate::filename::translation_suffix(label, "", "");
                        translated_name(&suffix)
                    }
                    None => crate::filename::component(&format!(
                        "{}.{revision}-original",
                        job.filename,
                    )),
                };
                let cached = audio::preserve_unsplit(
                    &file,
                    &stem,
                    cfg.unsplit_cache_bytes,
                    cfg.max_data_bytes,
                    || storage_used(self.root),
                )
                .context("preserving the full audio before Telegram delivery")?;
                eprintln!("Full audio cache: {}", cached.display());
            }
            let mut resize = false;
            for (index, part) in parts.iter().enumerate() {
                let edition = if swapped { " · Swapped voices" } else { "" };
                let part_number = format!("({}/{})", index + 1, parts.len());
                let suffix = format!(" {kind:?} {part_number}{edition}");
                let receipt_label = format!("{label}{suffix}");
                let local = match (job.document.is_none(), lang, kind) {
                    (_, _, Artifact::EnglishSubtitle) => "English subtitles",
                    (_, _, Artifact::ChineseSubtitle) => "中文字幕",
                    (true, crate::edition::Language::Zh, Artifact::Translation) => "中文译文",
                    (true, crate::edition::Language::Zh, Artifact::Speech) => "中文配音",
                    (true, crate::edition::Language::Zh, Artifact::DubbedSpeech) => {
                        "中文 AI 合成配音"
                    }
                    (true, crate::edition::Language::En, Artifact::DubbedSpeech) => {
                        "AI-translated synthetic dubbing"
                    }
                    _ => "",
                };
                let localized;
                let shown_suffix = if local.is_empty() {
                    suffix.as_str()
                } else {
                    let variant = if swapped { " · 已交换音色" } else { "" };
                    localized = format!(" {local} {part_number}{variant}");
                    localized.as_str()
                };
                let title = title.as_str();
                let caption = if title.is_empty() {
                    receipt_label.clone()
                } else {
                    attachment_caption(title, &format!(" ·{shown_suffix}"))
                };
                let variant = part_variant(&receipt_label, part)?;
                let full = job.sent.len() >= 4096;
                let stored = job
                    .sent
                    .iter()
                    .position(|s| s.variant == variant && s.translation.as_deref() == translation)
                    .or_else(|| {
                        // Older receipts keyed the same bytes and stage without an edition label.
                        translation.and_then(|_| {
                            job.sent
                                .iter()
                                .position(|s| s.variant == variant && s.translation.is_none())
                        })
                    })
                    .map(|index| &mut job.sent[index]);
                if stored.as_ref().is_some_and(|s| s.delivered) {
                    continue;
                }
                ensure!(!full || stored.is_some(), "job receipt limit reached");
                let casting = job
                    .casting
                    .as_ref()
                    .filter(|_| kind == Artifact::Speech && !swapped && !job.verify_edge);
                ensure!(
                    casting.is_none() || job.cast_messages.len() < 4096,
                    "casting receipt limit reached"
                );
                self.progress
                    .set(format!("Sending {name} ({}/{})", index + 1, parts.len()));
                let ext = part
                    .extension()
                    .and_then(|s| s.to_str())
                    .context("missing attachment extension")?;
                let number = if parts.len() > 1 {
                    format!(".part{:03}-of-{:03}", index + 1, parts.len())
                } else {
                    String::new()
                };
                let extension = format!(".{ext}");
                let (filename, track_title) = if let Some(language) = subtitle {
                    (translated_name(&format!(".{}.srt", language.code())), None)
                } else if let Some(label) = translation {
                    let suffix = crate::filename::translation_suffix(label, &number, &extension);
                    let filename = translated_name(&suffix);
                    let title = if title.is_empty() {
                        &job.filename
                    } else {
                        title
                    };
                    let track_title = is_audio.then(|| {
                        let title: String = title
                            .chars()
                            .filter(|c| !c.is_control())
                            .take(128)
                            .collect();
                        format!("{title}{suffix}")
                    });
                    (filename, track_title)
                } else {
                    (format!("{}{number}{extension}", job.filename), None)
                };
                // A reused Telegram file_id keeps its server-side download name.
                let reuse = stored.as_deref().filter(|s| s.filename == filename);
                let id = self.bot.upload(
                    (job.chat, job.message_id.filter(|_| job.chat < 0), job.topic),
                    (part, &filename, track_title.as_deref()),
                    is_audio,
                    &caption,
                    budget,
                    reuse
                        .map(|s| s.file_id.as_str())
                        .filter(|id| !id.is_empty()),
                );
                match id {
                    Ok((id, message_id)) => {
                        if let Some(casting) = casting {
                            job.cast_messages.push(swap::CastMessage::new(
                                message_id,
                                job.topic,
                                casting.clone(),
                            ));
                        }
                        let receipt = Sent {
                            variant,
                            file_id: id,
                            filename,
                            translation: translation.map(str::to_owned),
                            delivered: true,
                        };
                        if let Some(s) = stored {
                            *s = receipt;
                        } else {
                            job.sent.push(receipt);
                        }
                        // Commit the final primary receipt and the restart point
                        // in one rename, before any progress or publication update.
                        if index + 1 == parts.len()
                            && kind == Artifact::Speech
                            && !swapped
                            && !job.verify_edge
                            && let Some(swap) = &mut job.auto_swap
                        {
                            swap.deferred = true;
                        }
                        store::save(path, job)?;
                    }
                    Err(e)
                        if e.is::<TooLarge>()
                            && is_audio
                            && !smaller
                            && reduced > 0
                            && index == 0 =>
                    {
                        if let Some(swap) = job.auto_swap.as_mut().filter(|_| swapped) {
                            swap.smaller = true;
                        } else {
                            job.smaller.push(kind);
                        }
                        store::save(path, job)?;
                        resize = true;
                        break;
                    }
                    Err(e) => return Err(e),
                }
            }
            if !resize {
                break;
            }
        }
        job.stage = match kind {
            _ if job.swap.is_some() => "completion",
            _ if job.document.is_some() => "document processing",
            Artifact::OriginalAudio => "ASR",
            Artifact::Transcript => "translation",
            Artifact::Translation if job.subtitles_pending => "subtitles",
            Artifact::EnglishSubtitle => "subtitles",
            Artifact::Translation | Artifact::ChineseSubtitle => "TTS",
            Artifact::Speech if self.publish(job) => "publication",
            Artifact::Speech | Artifact::DubbedSpeech => "completion",
        }
        .into();
        self.progress.set(&job.stage);
        store::save(path, job)
    }
    fn process(&self, path: &Path, job: &mut Job) -> Result<()> {
        if let Some(pin) = job.deferred_alternate().cloned() {
            return self.finish_alternate(path, job, &pin);
        }
        if let Some(pin) = job.dub.clone() {
            return self.process_dubbing(path, job, &pin);
        }
        if let Some(request) = job.verification_request.clone() {
            return self.resume_edge_verification(path, job, &request);
        }
        let cfg = &self.cfg.telegram;
        if cfg.local_tts && matches!(job.voice_mode, Some(VoiceMode::RandomReuse)) {
            job.stage = "TTS".into();
            anyhow::bail!("the configured local TTS backend requires a single voice");
        }
        job.stage = "download".into();
        store::save(path, job)?;
        if let Some(document) = job.document.clone() {
            return self.process_document(path, job, &document);
        }
        if let Some(pin) = job.swap.clone() {
            return self.process_swap(path, job, &pin);
        }
        let downloader = if job.mcp.is_some() {
            cfg.mcp.as_ref().context("MCP disabled")?.downloader(cfg)
        } else {
            cfg.restricted_downloader.as_deref()
        };
        check_space(self.root, cfg)?;
        // A restart before the verification checkpoint can reuse the confirmed translation.
        let translated = job.verify_edge && job.confirmed_translation().is_some();
        let uploaded = job.upload.is_some();
        let id = if let Some(upload) = job.upload.as_ref().filter(|_| translated) {
            upload
                .episode
                .clone()
                .context("cached audio episode is missing")?
        } else if uploaded {
            self.uploaded_episode(path, job)?
        } else {
            let url = source(&job.url, downloader.is_some())?;
            if job.cached_asr_only || translated {
                crate::locate_cached(self.root, &url.fetch, &url)?
                    .context("cached episode is missing")?
            } else {
                crate::locate_with(self.root, &url.fetch, downloader)?
            }
        };
        let ep = crate::episode(self.root, &id)?.canonicalize()?;
        ensure!(
            ep.starts_with(self.root.join("episodes")),
            "episode outside data directory"
        );
        let meta: crate::media::Metadata = store::read(&ep.join("metadata.json"))?;
        ensure!(id == meta.key(), "episode identity mismatch");
        // Older aliases may resolve to a different status ID. Revalidate the recorded download URL.
        let download_url = (!uploaded)
            .then(|| source(&meta.webpage_url, downloader.is_some()))
            .transpose()?
            .map(|url| url.fetch);
        job.filename = meta.filename();
        job.title = meta.title.chars().take(1024).collect();
        let publish = self.publish(job);
        let mut edition = match &job.edition {
            Some(edition) => edition.clone(),
            None if job.no_preset => {
                let mut edition = Edition::default();
                edition.translate = Some(job.translation_language(cfg.language));
                job.edition = Some(edition.clone());
                edition
            }
            None => {
                let mut edition = self.preset_edition(job)?;
                if job.verify_edge {
                    edition = self.edge_edition(edition)?;
                }
                job.edition = Some(edition.clone());
                edition
            }
        };
        edition.cached_translation_only = translated;
        let mut settings = self.cfg.clone();
        let vad_default = *job.vad_default.get_or_insert(settings.vad.unwrap_or(false));
        settings.vad = Some(vad_default);
        settings.casting = Default::default();
        store::save(path, job)?;
        let run = Run {
            download_url,
            vad: job.vad,
            asr_preview: job.asr_preview,
            cached_asr_only: job.cached_asr_only || translated,
            cached_recast: translated || (job.cached_asr_only && job.voice_mode.is_some()),
            downloader: downloader.map(Path::to_path_buf),
            download_limit: Some(cfg.max_data_bytes.saturating_sub(storage_used(self.root)?)),
            edition,
            export: Export {
                output_dir: ep.join("delivery"),
                ..Export::default()
            },
            parent: cfg.notion_parent.clone(),
            no_notion: !publish,
            ..Run::default()
        };
        let out = crate::process_stages(
            self.root,
            &id,
            &run,
            &settings,
            &mut Stages(Some(&mut Delivery {
                worker: self,
                duration: 0.0,
                remaining: 0.0,
                job,
                path,
                meta: &meta,
                episode_dir: &ep,
            })),
        )?;
        if job.asr_preview {
            let quote: Value = serde_json::from_str(&out)?;
            let seconds = quote["remaining_billable_seconds"]
                .as_f64()
                .context("invalid ASR preview")?;
            let cost = quote["estimated_usd"]
                .as_f64()
                .context("invalid ASR cost estimate")?;
            let removed = quote["removed_audio_seconds"]
                .as_f64()
                .context("invalid removed audio duration")?;
            let savings = quote["estimated_savings_usd"]
                .as_f64()
                .context("invalid ASR savings estimate")?;
            job.notice = Some(format!(
                "ASR preview. {seconds:.2} billable seconds, estimated ${cost:.6}. Removed {removed:.3} audio seconds, estimated savings ${savings:.6}. No ASR submitted."
            ));
            return Ok(());
        }
        let mut notice = "Completed.".to_owned();
        if let Some(summary) = &job.verification_summary {
            notice.push_str(&format!("\nEdge verification complete. {summary}"));
        }
        if publish {
            notice.push_str(&format!("\n{out}"));
        }
        if self.cfg.retain_audio == Some(false) {
            job.cleanup_episode = Some(id);
        }
        job.notice = Some(notice);
        Ok(())
    }
    fn resume_edge_verification(&self, path: &Path, job: &mut Job, saved: &Path) -> Result<()> {
        use crate::{StageEvents, edition::verification::Request};
        let request = Request::load(self.root, saved)?;
        let ep = &request.episode_dir;
        let _lock = store::lock(ep)?;
        let (id, rev) = request.scope();
        let meta: crate::media::Metadata = store::read(&ep.join("metadata.json"))?;
        ensure!(
            id == meta.key() && job.verify_edge,
            "invalid Telegram Edge verification scope"
        );
        let mut delivery = Delivery {
            worker: self,
            job,
            path,
            duration: 0.0,
            remaining: 0.0,
            meta: &meta,
            episode_dir: ep,
        };
        let dest = ep.join("delivery");
        let verified = request.run(&dest, false, &mut Stages(Some(&mut delivery)))?;
        if delivery.job.verification_resend {
            for part in &mut delivery.job.sent {
                if part.translation.as_deref() == Some(verified.label.as_str()) {
                    part.delivered = false;
                }
            }
            delivery.job.verification_resend = false;
            store::save(path, delivery.job)?;
        }
        delivery.ready(
            id,
            rev,
            Artifact::Speech,
            &verified.path,
            Some(&verified.label),
        )?;
        let summary = job
            .verification_summary
            .as_deref()
            .context("missing verification summary")?;
        let mut notice = format!("Completed.\nEdge verification complete. {summary}");
        if self.publish(job) {
            let (revision, _) = rev
                .split_once('/')
                .context("invalid verification revision")?;
            self.publish_saved(ep, id, revision, &mut notice)?;
        }
        job.notice = Some(notice);
        Ok(())
    }

    fn publish_saved(
        &self,
        ep: &Path,
        id: &str,
        revision: &str,
        notice: &mut String,
    ) -> Result<()> {
        let options = Export {
            output_dir: ep.join("delivery"),
            ..Export::default()
        };
        let dir = ep.join(revision);
        let transcript = crate::export(ep, &dir, id, &options)?;
        let run = Run {
            parent: self.cfg.telegram.notion_parent.clone(),
            ..Run::default()
        };
        let parent = crate::destination(ep, &run, self.cfg)?;
        let url = crate::publish_transcript(ep, &dir, id, &transcript, parent.as_deref(), false)?;
        if let Some(url) = url {
            notice.push_str(&format!("\n{url}"));
        }
        Ok(())
    }
    fn announce(&self, path: &Path, job: &mut Job) -> Result<()> {
        if job.progress_id.is_some() {
            return Ok(());
        }
        match self.bot.card(path, job, "Queued.") {
            Ok(()) => store::save(path, job),
            Err(err) => {
                eprintln!("Telegram progress unavailable: {err:#}");
                Ok(())
            }
        }
    }
    fn notices(&self, path: &Path, job: &mut Job) -> Result<()> {
        if let Some(msg) = job.notice.clone() {
            let text = if job.status == Status::Done
                && job.swap.is_none()
                && !job.asr_preview
                && job.verification_summary.is_none()
                && !self.publish(job)
            {
                "Completed."
            } else {
                &msg
            };
            match self.bot.card(path, job, text) {
                Ok(()) => {
                    job.notice = None;
                    store::save(path, job)?;
                }
                Err(err) => eprintln!("Telegram job notice pending: {err:#}"),
            }
        }
        if let (Some(msg), Some(owner)) = (
            &job.owner_notice,
            self.runtime.borrow().settings.telegram.owner_user_id,
        ) {
            match self.bot.message(owner, msg, None) {
                Ok(()) => {
                    job.owner_notice = None;
                    store::save(path, job)?;
                }
                Err(err) => eprintln!("Telegram owner notice pending: {err:#}"),
            }
        }
        Ok(())
    }
    fn cleanup(&self, path: &Path, job: &mut Job) -> Result<()> {
        let Some(id) = &job.cleanup_episode else {
            return Ok(());
        };
        if self.cfg.retain_audio == Some(false) {
            let ep = crate::episode(self.root, id)?;
            let Ok(_lock) = store::lock(&ep) else {
                return Ok(());
            };
            if let Err(e) = crate::remove_source_audio(&ep, true) {
                eprintln!("Source cleanup pending: {e:#}");
                return Ok(());
            }
        }
        job.cleanup_episode = None;
        store::save(path, job)
    }
    fn drain(&self, once: bool) -> Result<bool> {
        super::limits::reconcile(&self.dir.with_file_name("ledger.json"), self.root)?;
        // A finite snapshot gives waiting primary deliveries priority without
        // starving alternates. New arrivals can overtake a swap for one poll.
        let mut poll_now = false;
        let mut jobs = self.jobs()?;
        if let Err(e) = self.admit_mcp(&mut jobs) {
            eprintln!("MCP inbox unavailable: {e:#}");
        }
        jobs.sort_by_key(|(_, job)| {
            job.status == Status::Pending && job.deferred_alternate().is_some()
        });
        let mut jobs = std::collections::VecDeque::from(jobs);
        while let Some((path, mut job)) = jobs.pop_front() {
            if !job.pending_cards.is_empty() && self.access(job.user, job.chat, false)? {
                self.bot.finish_previous_card(&path, &mut job)?;
            }
            if job.status == Status::Done && job.notice.is_none() {
                self.cleanup(&path, &mut job)?;
                continue;
            }
            if job.status == Status::Failed && job.notice.is_none() && job.owner_notice.is_none() {
                continue;
            }
            if !self.access(job.user, job.chat, false)? {
                // A valid owner rejection may already be waiting in the next poll.
                if job.waiting() && job.expires > unix_seconds(SystemTime::now())? {
                    continue;
                }
                // Losing access while a cancellation notice is pending must not undo it.
                if !matches!(job.status, Status::Done | Status::Failed) {
                    job.status = Status::Failed;
                    job.stage = "authorization".into();
                }
                job.notice = None;
                job.owner_notice = None;
                job.confirmed = false;
                job.approved_by = None;
                store::save(&path, &job)?;
                continue;
            }
            if job.mcp.is_some() && job.status == Status::Pending {
                match self.mcp_ready(&job) {
                    Ok(true) => (),
                    Ok(false) => {
                        if job.stage != mcp::WAITING {
                            job.await_credit(&path)?;
                        }
                        self.notices(&path, &mut job)?;
                        continue;
                    }
                    Err(e) => {
                        eprintln!("MCP job paused: {e:#}");
                        continue;
                    }
                }
            }
            if job.waiting() && job.expires <= unix_seconds(SystemTime::now())? {
                job.status = Status::Failed;
                job.ticket.clear();
                job.owner_notice = None;
                job.stage = "expired".into();
                job.approved_by = None;
                job.confirmed = false;
                job.notice = Some("Approval expired. Send /resume URL to request again.".into());
                store::save(&path, &job)?;
            }
            if job.status == Status::Pending {
                if job.progress_id.is_none() {
                    self.announce(&path, &mut job)?;
                }
                self.progress.set(if job.deferred_alternate().is_some() {
                    "Preparing alternate audio"
                } else if job.document.is_some() {
                    "Downloading document"
                } else {
                    "Downloading episode"
                });
                let result = self.progress.watch(
                    self.bot,
                    &path,
                    (job.chat, job.topic, job.progress_id),
                    || self.process(&path, &mut job),
                );
                match result {
                    Ok(()) => {
                        job.status = Status::Done;
                        job.stage = "done".into();
                        store::save(&path, &job)?;
                    }
                    Err(e) if e.is::<swap::Deferred>() => {
                        if once {
                            jobs.push_back((path, job));
                        } else {
                            poll_now = true;
                        }
                        continue;
                    }
                    Err(e) if e.is::<mcp::WaitForCredit>() => {
                        job.await_credit(&path)?;
                    }
                    Err(_) if job.waiting() => store::save(&path, &job)?,
                    Err(e) => {
                        eprintln!("Telegram job failed at {}: {e:#}", job.stage);
                        job.status = Status::Failed;
                        let url = if job.url.len() <= 512 {
                            &job.url
                        } else {
                            "URL"
                        };
                        let guidance: std::borrow::Cow<'static, str> = if let Some(failure) =
                            e.downcast_ref::<crate::edition::verification::Failure>()
                        {
                            job.verification_resume_after = failure.resume_after_unix;
                            let resume = if failure.code == 3 {
                                "Ask the operator to review the private report."
                            } else if job.upload.is_some() {
                                "Repost the same audio in this topic with /resume --verify-edge in its caption."
                            } else {
                                "Use /resume --verify-edge URL to retry."
                            };
                            format!("{failure} {resume}").into()
                        } else if let Some(shortage) =
                            e.downcast_ref::<crate::edition::VoiceShortage>()
                        {
                            let prefix = format!(
                                "{} speaker labels, {} distinct {} voices.",
                                shortage.speakers,
                                shortage.voices,
                                shortage.language.code()
                            );
                            if job.upload.is_some() {
                                format!("{prefix} Repost the same audio with /resume --random-reuse or /resume --single-voice in its caption.").into()
                            } else {
                                format!("{prefix} Choose how to continue:\n/resume --random-reuse {url}\n/resume --single-voice {url}").into()
                            }
                        } else if job.stage == mcp::TOO_LONG {
                            "Choose a shorter episode. No MCP credits were spent.".into()
                        } else if job.stage == "TTS"
                            && self.cfg.telegram.local_tts
                            && matches!(job.voice_mode, Some(VoiceMode::RandomReuse))
                        {
                            format!("Local TTS requires a single voice. To continue, send:\n/resume --single-voice {url}").into()
                        } else if e.is::<crate::doc::OcrRequired>() {
                            "This document requires OCR. Ask the operator to enable telegram.doc.ocr_hosted, then repost it.".into()
                        } else if job.document.is_some() {
                            "Check the operator log, then repost the document with the same caption to retry.".into()
                        } else if let Some(limit) = e.downcast_ref::<uploads::DownloadLimit>() {
                            limit.to_string().into()
                        } else if job.stage.starts_with("swapped ") && job.swap.is_none() {
                            if job.upload.is_some() {
                                "The original voices were delivered. Repost the original audio with /resume to retry the alternate audio.".into()
                            } else {
                                "The original voices were delivered. Send /resume URL to retry the alternate audio.".into()
                            }
                        } else if job.upload.is_some() && metadata::pending(&job) {
                            uploads::METADATA_RECOVERY.into()
                        } else if job.upload.is_some() {
                            "Check the operator log, then repost the original audio in this topic to retry.".into()
                        } else if job.dub.is_some() {
                            "Check the dubbing approval and local cache. Reply to the original job status with /dub and the approval to retry.".into()
                        } else if job.swap.is_some() {
                            "Check the operator log and reply to the original translated audio with /swapvoices to resume.".into()
                        } else if metadata::pending(&job) {
                            "If the metadata message arrived, reply to it with /resume URL. Otherwise use /resend URL for a fresh set of messages and attachments.".into()
                        } else if job.stage.ends_with("episode metadata") {
                            "Check the operator log, then send /resume URL. If the source metadata changed, use /resend URL.".into()
                        } else if e.is::<TooLarge>()
                            && matches!(
                                job.stage.as_str(),
                                "Transcript upload"
                                    | "Translation upload"
                                    | "EnglishSubtitle upload"
                                    | "ChineseSubtitle upload"
                            )
                        {
                            "Increase the document upload budget or use the local Bot API, then send /resume URL.".into()
                        } else if e.is::<TooLarge>() {
                            "Ask the operator to lower the upload budget, then send /resend URL."
                                .into()
                        } else if job.stage == "ASR" {
                            "Check the operator log, then send /resume URL. Unknown ASR outcomes require operator recovery with --recover-id ID --recover-only.".into()
                        } else {
                            "Check the operator log, then send /resume URL.".into()
                        };
                        let dub_hint =
                            if job.preset_failed_after_translation(self.cfg.telegram.language) {
                                "To deliver approved dubbing, reply here with /dub APPROVAL. "
                            } else {
                                ""
                            };
                        job.notice = Some(format!("Failed at {}. {dub_hint}{guidance}", job.stage));
                        store::save(&path, &job)?;
                    }
                }
            }
            self.notices(&path, &mut job)?;
            if job.status == Status::Done && job.notice.is_none() {
                self.cleanup(&path, &mut job)?;
            }
        }
        Ok(poll_now)
    }
}

fn part_variant(label: &str, part: &Path) -> Result<String> {
    Ok(store::hash(
        format!("{label}\0{}", store::digest(part)?).as_bytes(),
    ))
}

pub(super) fn run(root: &Path, settings: &crate::Config, once: bool, file: &Path) -> Result<()> {
    let runtime = RefCell::new(Runtime::new(settings, file)?);
    let mut bot = Bot::connect(&runtime.borrow().settings.telegram)?;
    let (id, username) = bot.identity()?;
    let state = root.join("telegram/bots").join(id.to_string());
    let _lock = store::lock(&state)?;
    let root = root.canonicalize()?;
    let dir = state.canonicalize()?.join("jobs");
    fs::create_dir_all(&dir)?;
    let path = state.join("offset");
    let ownership = RefCell::new(HashMap::new());
    let mut done = false;
    loop {
        runtime.borrow_mut().reload();
        let cfg = runtime.borrow().settings.clone();
        bot.budget = cfg.telegram.transport()?.1;
        let w = Worker {
            root: &root,
            cfg: &cfg,
            runtime: &runtime,
            bot: &bot,
            dir: dir.clone(),
            username: &username,
            bot_id: id,
            progress: Progress::default(),
            ownership: &ownership,
        };
        let poll_now = w.drain(once)?;
        if done {
            break;
        }
        // Do not acknowledge and reject an arrival just because a deferred
        // alternate still occupies the last global or per-user slot.
        let limit = if poll_now {
            let jobs = w.jobs()?;
            if jobs.iter().any(|(_, job)| {
                job.status == Status::Pending
                    && job.deferred_alternate().is_some()
                    && !control::can_queue(
                        &cfg.telegram,
                        &jobs,
                        job.user,
                        cfg.telegram.owner_user_id == Some(job.user),
                    )
            }) {
                continue;
            }
            1
        } else {
            cfg.telegram.max_queued.min(100)
        };
        let mut cursor = Cursor::default();
        let updates=bot.request_with("getUpdates",false,||{
            cursor=Cursor::for_poll(&path)?;
            Ok(json_args(json!({"offset":cursor.offset,"limit":limit,"timeout":if once || poll_now {0} else {30},"allowed_updates":["message"]})))
        })?;
        // A config edit during a long poll takes effect before accepting its returned messages.
        runtime.borrow_mut().reload();
        let cfg = runtime.borrow().settings.clone();
        bot.budget = cfg.telegram.transport()?.1;
        let w = Worker {
            root: &root,
            cfg: &cfg,
            runtime: &runtime,
            bot: &bot,
            dir: dir.clone(),
            username: &username,
            bot_id: id,
            progress: Progress::default(),
            ownership: &ownership,
        };
        let received_at = unix_seconds(SystemTime::now())?;
        for update in updates.as_array().context("invalid Telegram updates")? {
            let id = update["update_id"].as_i64().context("invalid update ID")?;
            if id < cursor.offset {
                continue;
            }
            if cursor.received_at != received_at {
                cursor.received_at = received_at;
                store::save(&path, &cursor)?;
            }
            w.accept(update, id, cursor.epoch)?;
            cursor.offset = id.checked_add(1).context("Telegram update ID overflow")?;
            store::save(&path, &cursor)?;
        }
        if once && !updates.as_array().is_none_or(Vec::is_empty) {
            // Confirm only the durable batch. Any returned later update stays unconfirmed.
            bot.request("getUpdates",&json_args(json!({"offset":cursor.offset,"limit":1,"timeout":0,"allowed_updates":["message"]})))?;
        }
        done = once;
    }
    Ok(())
}
