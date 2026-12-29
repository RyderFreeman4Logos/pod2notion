use super::{
    Job, Status, Worker, check_space, control::can_queue, ensure, message_topic, storage_used,
    store,
};
use crate::{
    Artifact,
    edition::{self, Baseline},
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

#[derive(Serialize, Deserialize)]
pub(super) struct AutoSwap {
    pub(super) baseline: Baseline,
    delivered: bool,
    #[serde(default)]
    pub(super) deferred: bool,
    pub(super) smaller: bool,
}

/// Yield the episode lock after the last primary part is durably acknowledged.
#[derive(Debug)]
pub(super) struct Deferred;

impl std::fmt::Display for Deferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("automatic alternate queued")
    }
}

impl AutoSwap {
    pub(super) fn new(baseline: Baseline) -> Self {
        Self {
            baseline,
            delivered: false,
            deferred: false,
            smaller: false,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct CastMessage {
    id: i64,
    topic: Option<i64>,
    baseline: Baseline,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    alternate_delivered: bool,
}

impl CastMessage {
    pub(super) fn new(id: i64, topic: Option<i64>, baseline: Baseline) -> Self {
        Self {
            id,
            topic,
            baseline,
            alternate_delivered: false,
        }
    }
}

impl Worker<'_> {
    pub(super) fn accept_swap(&self, msg: &Value, id: i64, epoch: u64, raw: &str) -> Result<()> {
        let (Some(chat), Some(user), Some(request_id)) = (
            msg["chat"]["id"].as_i64(),
            msg["from"]["id"].as_i64(),
            msg["message_id"].as_i64(),
        ) else {
            return Ok(());
        };
        let thread = message_topic(msg);
        let from = &msg["reply_to_message"];
        let reply_id = from["message_id"].as_i64().filter(|n| *n > 0);
        if !raw.is_empty()
            || reply_id.is_none()
            || from["chat"]["id"].as_i64() != Some(chat)
            || from["from"]["id"].as_i64() != Some(self.bot_id)
            || from["from"]["is_bot"] != true
            || !from["forward_origin"].is_null()
            || message_topic(from) != thread
        {
            return Ok(());
        }
        let cfg = &self.cfg.telegram;
        let owner = cfg.owner_user_id == Some(user);
        let jobs = self.jobs()?;
        let target = jobs.iter().map(|(_, j)| j).find_map(|j| {
            if j.chat != chat
                || j.swap.is_some()
                || j.document.is_some()
                || j.asr_preview
                || (j.user != user && !owner)
            {
                return None;
            }
            if from["audio"].is_object() {
                j.cast_messages
                    .iter()
                    .find(|r| Some(r.id) == reply_id && r.topic == thread)
                    .map(|r| (j, &r.baseline))
            } else if j.status == Status::Done
                && j.notice.is_none()
                && j.progress_id == reply_id
                && j.topic == thread
                && from["text"]
                    .as_str()
                    .is_some_and(|t| t == "Completed." || t.starts_with("Completed.\n"))
            {
                j.casting.as_ref().map(|baseline| (j, baseline))
            } else {
                None
            }
        });
        let Some((original, pin)) = target else {
            return Ok(());
        };
        let current = original
            .auto_swap
            .as_ref()
            .filter(|s| original.topic == thread && &s.baseline == pin);
        let delivered = current.is_some_and(|swap| swap.delivered)
            || original
                .cast_messages
                .iter()
                .any(|r| r.topic == thread && &r.baseline == pin && r.alternate_delivered);
        if delivered || current.is_some() {
            let message = if delivered {
                "Swapped audio has already been delivered in this topic."
            } else if original.upload.is_some() {
                "Repost the original audio with /resume to continue the alternate audio."
            } else {
                "Send /resume URL to continue the alternate audio."
            };
            self.bot
                .send_text(chat, message, Some(request_id), thread)?;
            return Ok(());
        }
        let fingerprint = store::hash(&serde_json::to_vec(pin)?);
        let path = self.job_path(
            chat,
            &format!("swap\0{}\0{thread:?}\0{fingerprint}", original.url),
        );
        let exists = path.try_exists()?;
        let mut job = if exists {
            let saved: Job = store::read(&path)?;
            if saved.status != Status::Failed
                || saved.message_id.is_some_and(|old| request_id <= old)
                || (epoch == saved.epoch && id <= saved.update)
            {
                if saved.status == Status::Done
                    && saved.message_id.is_some_and(|old| request_id > old)
                {
                    self.bot.send_text(
                        chat,
                        "Swapped audio has already been delivered in this topic.",
                        Some(request_id),
                        thread,
                    )?;
                }
                return Ok(());
            }
            saved
        } else {
            Job {
                chat,
                user,
                url: original.url.clone(),
                filename: original.filename.clone(),
                title: original.title.clone(),
                swap: Some(pin.clone()),
                translated_metadata: original.translated_metadata.clone(),
                topic: thread,
                ..Job::default()
            }
        };
        if (!exists && jobs.len() >= cfg.max_jobs) || !can_queue(cfg, &jobs, job.user, owner) {
            self.bot.send_text(
                chat,
                "Queue or job history full. Reply again later.",
                Some(request_id),
                thread,
            )?;
            return Ok(());
        }
        if storage_used(self.root)? >= cfg.max_data_bytes {
            self.bot.send_text(
                chat,
                "Storage limit reached. Ask the operator to free space.",
                Some(request_id),
                thread,
            )?;
            return Ok(());
        }
        job.status = Status::Pending;
        job.notice = None;
        job.stage = "swapped TTS".into();
        job.message_id = Some(request_id);
        job.update = id;
        job.epoch = epoch;
        store::save(&path, &job)?;
        self.announce(&path, &mut job)
    }

    pub(super) fn process_swap(&self, path: &Path, job: &mut Job, pin: &Baseline) -> Result<()> {
        self.begin_swap(path, job)?;
        let ep = crate::episode(self.root, &pin.episode)?.canonicalize()?;
        ensure!(
            ep.starts_with(self.root.join("episodes")),
            "episode outside data directory"
        );
        let _lock = store::lock(&ep)?;
        self.deliver_swap_locked(path, job, &ep, pin)?;
        job.notice = Some("Swapped voices delivered.".into());
        Ok(())
    }

    pub(super) fn finish_alternate(
        &self,
        path: &Path,
        job: &mut Job,
        pin: &Baseline,
    ) -> Result<()> {
        let ep = crate::episode(self.root, &pin.episode)?.canonicalize()?;
        ensure!(
            ep.starts_with(self.root.join("episodes")),
            "episode outside data directory"
        );
        let _lock = store::lock(&ep)?;
        self.deliver_auto_swap(path, job, &ep)?;
        let mut notice = "Completed.".to_owned();
        if self.publish(job) {
            job.stage = "publication".into();
            store::save(path, job)?;
            self.publish_saved(
                &ep,
                &pin.episode,
                &format!("r{}", pin.revision),
                &mut notice,
            )?;
        }
        if self.cfg.retain_audio == Some(false) {
            job.cleanup_episode = Some(pin.episode.clone());
        }
        job.notice = Some(notice);
        Ok(())
    }

    fn deliver_auto_swap(&self, path: &Path, job: &mut Job, ep: &Path) -> Result<()> {
        let Some(swap) = job.auto_swap.as_ref().filter(|s| !s.delivered) else {
            return Ok(());
        };
        let pin = swap.baseline.clone();
        self.begin_swap(path, job)?;
        self.deliver_swap_locked(path, job, ep, &pin)?;
        job.auto_swap
            .as_mut()
            .expect("automatic swap is saved")
            .delivered = true;
        for receipt in &mut job.cast_messages {
            if receipt.topic == job.topic && receipt.baseline == pin {
                receipt.alternate_delivered = true;
            }
        }
        store::save(path, job)
    }

    fn begin_swap(&self, path: &Path, job: &mut Job) -> Result<()> {
        job.stage = "swapped TTS".into();
        self.progress.set("Synthesizing swapped voices");
        store::save(path, job)
    }

    fn deliver_swap_locked(
        &self,
        path: &Path,
        job: &mut Job,
        ep: &Path,
        pin: &Baseline,
    ) -> Result<()> {
        check_space(self.root, &self.cfg.telegram)?;
        let dest = ep
            .join("delivery/swapped")
            .join(store::hash(&serde_json::to_vec(pin)?));
        let (result, label) =
            edition::swap_saved_locked(ep, &pin.episode, pin.language, &[], Some(pin), &dest)?;
        let meta = store::read(&ep.join("metadata.json"))?;
        self.deliver_metadata(job, path, &meta, Some((ep, pin.language)))?;
        self.deliver(
            job,
            path,
            ep,
            (
                &format!("{} r{}/t{}", pin.episode, pin.revision, pin.generation),
                Some(&meta),
            ),
            (Artifact::Speech, &result, Some(&label)),
        )
    }
}
