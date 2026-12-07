use super::{Job, Status, Worker, check_space, control::can_queue, message_topic, store};
use crate::{
    Artifact,
    dubbing::share::{TelegramShare, digest_id},
    edition::Language,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Delivery {
    episode: String,
    approval: String,
}

impl Job {
    pub(super) fn preset_failed_after_translation(&self, fallback: Language) -> bool {
        if self.no_preset
            || self.status != Status::Failed
            || !matches!(self.stage.as_str(), "TTS" | "Speech upload")
        {
            return false;
        }
        let lang = self.translation_language(fallback);
        // Preset synthesis follows delivery of both the original and translated Markdown.
        self.sent.iter().any(|receipt| {
            receipt.delivered && receipt.filename.strip_prefix(&self.filename) == Some(".md")
        }) && self.sent.iter().any(|receipt| {
            receipt.delivered
                && receipt.filename.ends_with(".md")
                && receipt.translation_language(&self.filename) == Some(lang)
        })
    }

    fn dubbing_status_matches(&self, text: &str, fallback: Language) -> bool {
        match self.status {
            Status::Done => text == "Completed." || text.starts_with("Completed.\n"),
            Status::Failed if self.preset_failed_after_translation(fallback) => {
                text.starts_with(&format!("Failed at {}. ", self.stage))
            }
            _ => false,
        }
    }
}

impl Worker<'_> {
    pub(super) fn accept_dubbing(
        &self,
        msg: &Value,
        id: i64,
        epoch: u64,
        approval: &str,
        resend: bool,
    ) -> Result<()> {
        let (Some(chat), Some(user), Some(request)) = (
            msg["chat"]["id"].as_i64(),
            msg["from"]["id"].as_i64(),
            msg["message_id"].as_i64(),
        ) else {
            return Ok(());
        };
        let topic = message_topic(msg);
        let reply = &msg["reply_to_message"];
        let reply_id = reply["message_id"].as_i64().filter(|n| *n > 0);
        if !digest_id(approval)
            || reply_id.is_none()
            || reply["chat"]["id"].as_i64() != Some(chat)
            || reply["from"]["id"].as_i64() != Some(self.bot_id)
            || reply["from"]["is_bot"] != true
            || !reply["forward_origin"].is_null()
            || message_topic(reply) != topic
        {
            return Ok(());
        }
        let cfg = &self.cfg.telegram;
        let owner = cfg.owner_user_id == Some(user);
        let jobs = self.jobs()?;
        let source = jobs.iter().map(|(_, job)| job).find(|job| {
            job.chat == chat
                && (job.user == user || owner)
                && job.topic == topic
                && job.progress_id == reply_id
                && job.notice.is_none()
                && !job.asr_preview
                && job.document.is_none()
                && job.swap.is_none()
                && job.dub.is_none()
                && reply["text"]
                    .as_str()
                    .is_some_and(|s| job.dubbing_status_matches(s, cfg.language))
        });
        let Some(source) = source else {
            return Ok(());
        };
        let episode = if let Some(upload) = &source.upload {
            upload.episode.clone()
        } else {
            let url = crate::url_norm::canonicalize_url(&source.url)?;
            crate::locate_cached(self.root, &source.url, &url)?
        };
        let Some(episode) = episode else {
            return Ok(());
        };
        let ep = crate::episode(self.root, &episode)?;
        let Ok(share) = TelegramShare::read(&ep, &episode, approval, chat, topic) else {
            self.bot.send_text(
                chat,
                "No matching dubbing approval is available for this episode and topic.",
                Some(request),
                topic,
            )?;
            return Ok(());
        };
        let mut job;
        let key = self.job_path(chat, &format!("dub\0{episode}\0{approval}"));
        if key.try_exists()? {
            job = store::read::<Job>(&key)?;
            if job.message_id.is_some_and(|old| request <= old)
                || (epoch == job.epoch && id <= job.update)
            {
                return Ok(());
            }
            if job.status == Status::Done && !resend {
                self.bot.send_text(chat, "This dubbed edition was already delivered. Reply with /resend_dub and its approval to get another copy.", Some(request), topic)?;
                return Ok(());
            }
            if !matches!(job.status, Status::Done | Status::Failed) {
                return Ok(());
            }
        } else {
            if jobs.len() >= cfg.max_jobs {
                self.bot.send_text(
                    chat,
                    "Job history is full. Ask the operator to archive completed job records.",
                    Some(request),
                    topic,
                )?;
                return Ok(());
            }
            job = Job {
                chat,
                topic,
                user: source.user,
                dub: Some(Delivery {
                    episode,
                    approval: approval.into(),
                }),
                title: source.title.clone(),
                filename: source.filename.clone(),
                translated_metadata: (source.translation_language(cfg.language) == share.language)
                    .then(|| source.translated_metadata.clone())
                    .flatten(),
                ..Job::default()
            };
        }
        if !can_queue(cfg, &jobs, job.user, owner) {
            self.bot
                .send_text(chat, "Queue full. Reply again later.", Some(request), topic)?;
            return Ok(());
        }
        check_space(self.root, cfg)?;
        if resend {
            job.start_delivery();
        }
        job.status = Status::Pending;
        job.notice = None;
        job.stage = "approved dubbed audio".into();
        job.message_id = Some(request);
        job.update = id;
        job.epoch = epoch;
        store::save(&key, &job)?;
        self.announce(&key, &mut job)
    }

    pub(super) fn process_dubbing(&self, path: &Path, job: &mut Job, pin: &Delivery) -> Result<()> {
        let ep = crate::episode(self.root, &pin.episode)?;
        let share = TelegramShare::read(&ep, &pin.episode, &pin.approval, job.chat, job.topic)?;
        let (audio, translation) = share.audio(&ep)?;
        let meta: crate::media::Metadata = store::read(&ep.join("metadata.json"))?;
        let title = self.deliver_metadata(job, path, &meta, Some((&ep, share.language)))?;
        let label = format!(
            "{} r{}-{}-{}",
            pin.episode,
            share.revision,
            share.language.code(),
            pin.approval
        );
        self.deliver(
            job,
            path,
            &ep,
            (&label, Some(&title)),
            (Artifact::DubbedSpeech, &audio, Some(&translation)),
        )?;
        job.notice = Some("AI-translated dubbed audio delivered.".into());
        Ok(())
    }

    pub(super) fn dubbing_language(
        &self,
        job: &Job,
        pin: &Delivery,
    ) -> Result<crate::edition::Language> {
        let ep = crate::episode(self.root, &pin.episode)?;
        let share = TelegramShare::read(&ep, &pin.episode, &pin.approval, job.chat, job.topic)
            .context("reading the dubbing language approval")?;
        Ok(share.language)
    }
}
