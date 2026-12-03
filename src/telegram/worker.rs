//! Single poller per bot. Commit each job mutation before acknowledging its update.
use super::{Bot, Config, TooLarge, audio};
use crate::{Artifact, Export, Run, Stages, edition::Edition, store, url_norm};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use url::Url;

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
enum Status {
    Pending,
    Failed,
    Done,
}
#[derive(Serialize, Deserialize)]
struct Sent {
    variant: String,
    file_id: String,
    delivered: bool,
}
#[derive(Serialize, Deserialize)]
struct Job {
    chat: i64,
    user: i64,
    url: String,
    update: i64,
    #[serde(default)]
    epoch: u64,
    status: Status,
    stage: String,
    sent: Vec<Sent>,
    smaller: Vec<Artifact>,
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
        && cfg.allowed_users.contains(&user)
        && cfg.allowed_chats.contains(&chat)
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

fn usage(dir: &Path) -> Result<u64> {
    let mut total = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        if ty.is_dir() {
            total = total.saturating_add(usage(&entry.path())?);
        } else if ty.is_file() {
            total = total.saturating_add(entry.metadata()?.len());
        }
    }
    Ok(total)
}
fn check_space(root: &Path, cfg: &Config) -> Result<()> {
    ensure!(
        usage(root)? < cfg.max_data_bytes,
        "data directory reached max_data_bytes"
    );
    Ok(())
}
fn json_args(body: Value) -> Vec<String> {
    vec![
        "--header".into(),
        "Content-Type: application/json".into(),
        "--data-binary".into(),
        body.to_string(),
    ]
}
impl Bot {
    fn message(&self, chat: i64, msg: &str) -> Result<()> {
        self.request(
            "sendMessage",
            &json_args(json!({"chat_id":chat,"text":msg,"protect_content":true})),
        )?;
        Ok(())
    }
    fn upload(
        &self,
        chat: i64,
        file: &Path,
        audio: bool,
        caption: &str,
        budget: u64,
        reuse: Option<&str>,
    ) -> Result<String> {
        let (method, field) = if audio {
            ("sendAudio", "audio")
        } else {
            ("sendDocument", "document")
        };
        let bytes = fs::symlink_metadata(file)?;
        ensure!(
            bytes.is_file() && (1..=budget.min(self.budget)).contains(&bytes.len()),
            "artifact exceeds upload budget or is not a regular file"
        );
        let args = if let Some(id) = reuse {
            json_args(json!({"chat_id":chat,field:id,"caption":caption,"protect_content":true}))
        } else {
            let path = file.to_str().context("invalid file path")?;
            ensure!(!path.chars().any(char::is_control), "invalid upload path");
            let escaped = path.replace('\\', "\\\\").replace('"', "\\\"");
            vec![
                "--form-string".into(),
                format!("chat_id={chat}"),
                "--form-string".into(),
                format!("caption={caption}"),
                "--form-string".into(),
                "protect_content=true".into(),
                "--form".into(),
                format!("{field}=@\"{escaped}\""),
            ]
        };
        let msg = self.request(method, &args)?;
        ensure!(
            msg["chat"]["id"].as_i64() == Some(chat),
            "missing delivery chat confirmation"
        );
        let id = msg[field]["file_id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 1024)
            .context("missing Telegram file ID")?;
        Ok(id.to_owned())
    }
}

struct Worker<'a> {
    root: &'a Path,
    cfg: &'a crate::Config,
    bot: Bot,
    dir: PathBuf,
}

impl Worker<'_> {
    fn job_path(&self, chat: i64, url: &str) -> PathBuf {
        self.dir.join(format!(
            "{}.json",
            store::hash(format!("{chat}\0{url}").as_bytes())
        ))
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
        jobs.sort_by_key(|(_, j)| (j.epoch, j.update));
        Ok(jobs)
    }
    fn accept(&self, update: &Value, id: i64, epoch: u64) -> Result<()> {
        let msg = &update["message"];
        let (Some(user), Some(chat), Some(text)) = (
            msg["from"]["id"].as_i64(),
            msg["chat"]["id"].as_i64(),
            msg["text"].as_str(),
        ) else {
            return Ok(());
        };
        let cfg = &self.cfg.telegram;
        if msg["chat"]["type"] != "private"
            || msg["from"]["is_bot"] != false
            || !authorized(cfg, user, chat)
        {
            return Ok(());
        }
        let (cmd, raw) = text.trim().split_once(' ').unwrap_or(("", text.trim()));
        let Ok(url) = source(raw, cfg.restricted_downloader.is_some()) else {
            return self
                .bot
                .message(chat, "Send a public episode URL supported by this bot.");
        };
        let path = self.job_path(chat, &url.canonical);
        let jobs = self.jobs()?;
        let count = jobs
            .iter()
            .filter(|(_, j)| j.status == Status::Pending)
            .count();
        let job = if path.exists() {
            let mut j: Job = store::read(&path)?;
            if epoch == j.epoch && id <= j.update {
                return Ok(());
            }
            match (cmd, j.status) {
                ("/resume", Status::Failed) => {}
                ("/resend", Status::Done | Status::Failed) => {
                    for part in &mut j.sent { part.delivered = false; }
                }
                _ => return self.bot.message(chat,
                    "Already recorded. Use /resume URL after failure or /resend URL for another copy."),
            }
            j.update = id;
            j.epoch = epoch;
            j.status = Status::Pending;
            j
        } else {
            if !cmd.is_empty() {
                return self.bot.message(chat, "Send the episode URL first.");
            }
            if jobs.len() >= cfg.max_jobs {
                return self.bot.message(
                    chat,
                    "Job history is full. Ask the operator to archive completed job records.",
                );
            }
            Job {
                chat,
                user,
                url: url.fetch,
                update: id,
                epoch,
                status: Status::Pending,
                stage: "download".into(),
                sent: vec![],
                smaller: vec![],
            }
        };
        if count >= cfg.max_queued {
            return self
                .bot
                .message(chat, "Queue full. Submit the URL again later.");
        }
        if usage(self.root)? >= cfg.max_data_bytes {
            return self.bot.message(
                chat,
                "Storage limit reached. Ask the operator to free space.",
            );
        }
        store::save(&path, &job)
    }

    fn deliver(
        &self,
        job: &mut Job,
        path: &Path,
        episode: &str,
        rev: &str,
        kind: Artifact,
        file: &Path,
    ) -> Result<()> {
        let cfg = &self.cfg.telegram;
        job.stage = format!("{kind:?} upload");
        store::save(path, job)?;
        check_space(self.root, cfg)?;
        let file = file.canonicalize()?;
        ensure!(
            file.starts_with(self.root.join("episodes").join(episode)),
            "artifact outside episode"
        );
        let is_audio = matches!(kind, Artifact::OriginalAudio | Artifact::Speech);
        let reduced = cfg.retry_upload_bytes.unwrap_or(self.bot.budget / 5 * 4);
        loop {
            let smaller = job.smaller.contains(&kind);
            let budget = if smaller { reduced } else { self.bot.budget };
            let parts = if is_audio {
                audio::prepare(
                    &self.root.join("telegram/audio"),
                    &file,
                    budget,
                    &cfg.audio,
                    cfg.max_data_bytes.saturating_sub(usage(self.root)?),
                )?
            } else {
                vec![file.clone()]
            };
            check_space(self.root, cfg)?;
            let mut resize = false;
            for (index, part) in parts.iter().enumerate() {
                let caption = format!("{episode} {rev} {kind:?} ({}/{})", index + 1, parts.len());
                let variant =
                    store::hash(format!("{caption}\0{}", store::digest(part)?).as_bytes());
                let full = job.sent.len() >= 4096;
                let stored = job.sent.iter_mut().find(|s| s.variant == variant);
                if stored.as_ref().is_some_and(|s| s.delivered) {
                    continue;
                }
                ensure!(!full || stored.is_some(), "job receipt limit reached");
                let id = self.bot.upload(
                    job.chat,
                    part,
                    is_audio,
                    &caption,
                    budget,
                    stored.as_ref().map(|s| s.file_id.as_str()),
                );
                match id {
                    Ok(id) => {
                        if let Some(s) = stored {
                            s.file_id = id;
                            s.delivered = true;
                        } else {
                            job.sent.push(Sent {
                                variant,
                                file_id: id,
                                delivered: true,
                            });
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
                        job.smaller.push(kind);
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
            Artifact::OriginalAudio => "ASR",
            Artifact::Transcript => "translation",
            Artifact::Translation => "TTS",
            Artifact::Speech => "publication",
        }
        .into();
        store::save(path, job)
    }
    fn process(&self, path: &Path, job: &mut Job) -> Result<()> {
        let cfg = &self.cfg.telegram;
        let downloader = cfg.restricted_downloader.as_deref();
        let url = source(&job.url, downloader.is_some())?;
        check_space(self.root, cfg)?;
        let id = crate::locate_with(self.root, &url.fetch, downloader)?;
        let ep = crate::episode(self.root, &id)?.canonicalize()?;
        ensure!(
            ep.starts_with(self.root.join("episodes")),
            "episode outside data directory"
        );
        let meta: crate::media::Metadata = store::read(&ep.join("metadata.json"))?;
        ensure!(id == meta.key(), "episode identity mismatch");
        // Older aliases may resolve to a different status ID. Revalidate the recorded download URL.
        let download_url = Some(source(&meta.webpage_url, downloader.is_some())?.fetch);
        let run = Run {
            download_url,
            downloader: cfg.restricted_downloader.clone(),
            download_limit: Some(cfg.max_data_bytes.saturating_sub(usage(self.root)?)),
            edition: Edition::delivery(
                cfg.language,
                &cfg.voices,
                cfg.random_reuse,
                cfg.single_voice,
                cfg.local_tts,
                cfg.volume.clone(),
            )?,
            export: Export {
                output_dir: ep.join("delivery"),
                ..Export::default()
            },
            parent: cfg.notion_parent.clone(),
            no_notion: cfg.notion_parent.is_none(),
            ..Run::default()
        };
        let out = crate::process_stages(
            self.root,
            &id,
            &run,
            self.cfg,
            &mut Stages(Some(&mut |ep, rev, kind, file| {
                self.deliver(job, path, ep, rev, kind, file)
            })),
        )?;
        if cfg.notion_parent.is_some() {
            self.bot.message(job.chat, &out)?;
        }
        Ok(())
    }
    fn drain(&self) -> Result<()> {
        for (path, mut job) in self.jobs()? {
            if job.status != Status::Pending {
                continue;
            }
            if !authorized(&self.cfg.telegram, job.user, job.chat) {
                job.status = Status::Failed;
                store::save(&path, &job)?;
                continue;
            }
            match self.process(&path, &mut job) {
                Ok(()) => {
                    job.status = Status::Done;
                    store::save(&path, &job)?;
                }
                Err(e) => {
                    eprintln!("Telegram job failed at {}: {e:#}", job.stage);
                    job.status = Status::Failed;
                    store::save(&path, &job)?;
                    let guidance = if e.is::<TooLarge>() {
                        "Ask the operator to lower the upload budget, then send /resend URL."
                    } else {
                        "Check the operator log, then send /resume URL. Unknown ASR outcomes need operator recovery."
                    };
                    self.bot
                        .message(job.chat, &format!("Failed at {}. {guidance}", job.stage))?;
                }
            }
        }
        Ok(())
    }
}

pub(super) fn run(root: &Path, settings: &crate::Config, once: bool) -> Result<()> {
    let cfg = &settings.telegram;
    ensure!(
        !cfg.allowed_users.is_empty() && !cfg.allowed_chats.is_empty(),
        "configure allowed_users and allowed_chats"
    );
    ensure!(
        (1..=128).contains(&cfg.max_queued)
            && (cfg.max_queued..=4096).contains(&cfg.max_jobs)
            && cfg.max_data_bytes > 0,
        "invalid queue or storage limit"
    );
    Edition::delivery(
        cfg.language,
        &cfg.voices,
        cfg.random_reuse,
        cfg.single_voice,
        cfg.local_tts,
        cfg.volume.clone(),
    )?;
    if let Some(p) = &cfg.notion_parent {
        ensure!(
            crate::notion::canonical_parent(p)? != "workspace",
            "configure an explicit private Notion parent"
        );
    }
    if let Some(program) = &cfg.restricted_downloader {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            program.is_absolute()
                && program
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0),
            "restricted_downloader must be an existing absolute executable"
        );
    }
    let bot = Bot::connect(cfg)?;
    if let Some(b) = cfg.retry_upload_bytes {
        ensure!(
            b > 0 && b < bot.budget,
            "retry_upload_bytes must be below max_upload_bytes"
        );
    }
    let state = root.join("telegram/bots").join(bot.id()?.to_string());
    let _lock = store::lock(&state)?;
    let root = root.canonicalize()?;
    let dir = state.canonicalize()?.join("jobs");
    fs::create_dir_all(&dir)?;
    let w = Worker {
        root: &root,
        cfg: settings,
        bot,
        dir,
    };
    let path = state.join("offset");
    w.drain()?;
    loop {
        let mut cursor = Cursor::default();
        let updates = w.bot.request_with("getUpdates", || {
            cursor = Cursor::for_poll(&path)?;
            Ok(json_args(json!({
                "offset": cursor.offset,
                "limit": cfg.max_queued.min(100),
                "timeout": if once { 0 } else { 30 },
                "allowed_updates": ["message"]
            })))
        })?;
        let received_at = unix_seconds(SystemTime::now())?;
        for update in updates.as_array().context("invalid Telegram updates")? {
            let id = update["update_id"].as_i64().context("invalid update ID")?;
            if id < cursor.offset {
                continue;
            }
            // Record this batch before a job can commit ahead of its acknowledgment.
            if cursor.received_at != received_at {
                cursor.received_at = received_at;
                store::save(&path, &cursor)?;
            }
            w.accept(update, id, cursor.epoch)?;
            cursor.offset = id.checked_add(1).context("update ID overflow")?;
            store::save(&path, &cursor)?;
        }
        w.drain()?;
        if once {
            return Ok(());
        }
    }
}
