//! Admission, confirmations, and the last authorization check at the ASR submission boundary.
use super::{
    Job, Status, VoiceMode, Worker, authorized, documents, json_args, message_topic, metadata,
    source, storage_used, unix_seconds, uploads::Upload,
};
use crate::{
    Artifact, StageEvents, asr, store,
    telegram::{Config, Rejected, limits},
    url_norm,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

impl Worker<'_> {
    pub(super) fn access(&self, user: i64, chat: i64, live: bool) -> Result<bool> {
        self.access_with(&self.cfg.telegram, user, chat, live)
    }
    fn access_with(&self, cfg: &Config, user: i64, chat: i64, live: bool) -> Result<bool> {
        if chat >= 0 {
            return Ok(authorized(cfg, user, chat));
        }
        let Some(owner) = cfg
            .owner_user_id
            .filter(|_| cfg.allow_owner_groups.unwrap_or(true) && user > 0)
        else {
            return Ok(false);
        };
        let key = (chat, owner);
        let mut cache = self.ownership.borrow_mut();
        cache.retain(|_, verified| verified.elapsed() < Duration::from_secs(300));
        if !live && cache.contains_key(&key) {
            return Ok(true);
        }
        cache.remove(&key);
        let member = match self.bot.request(
            "getChatMember",
            &json_args(json!({"chat_id":chat,"user_id":owner})),
        ) {
            Err(e)
                if e.downcast_ref::<Rejected>()
                    .is_some_and(|r| matches!(r.0, 400 | 403)) =>
            {
                return Ok(false);
            }
            other => other?,
        };
        let ok = member["status"] == "creator" && member["user"]["id"].as_i64() == Some(owner);
        if ok && cache.len() < 1024 {
            cache.insert(key, Instant::now());
        }
        Ok(ok)
    }
    fn asr_plan(&self, job: &Job) -> Result<Option<(PathBuf, asr::Plan)>> {
        let id = if let Some(upload) = &job.upload {
            upload.episode.clone()
        } else {
            let norm = url_norm::canonicalize_url(&job.url)?;
            crate::locate_cached(self.root, &job.url, &norm)?
        };
        let Some(id) = id else { return Ok(None) };
        let ep = crate::episode(self.root, &id)?;
        if !ep.join("revision.json").try_exists()? {
            return Ok(None);
        }
        let dir = ep.join(format!("r{}", crate::revision(&ep)?));
        let plan: asr::Plan = store::read(&dir.join("plan.json"))?;
        Ok(Some((dir, plan)))
    }

    fn cached_response(&self, job: &Job) -> Result<bool> {
        let Some((dir, plan)) = self.asr_plan(job)? else {
            return Ok(false);
        };
        Ok(!plan.parts.is_empty() && asr::checkpoints(&dir, &plan)?.0 == plan.parts.len())
    }

    fn before_uploaded_asr(&self, job: &Job) -> Result<bool> {
        if job.status != Status::Failed
            || job.cached_asr_only
            || job.stage != "episode metadata"
            || job.metadata.is_none()
            || job.translated_metadata.is_some()
        {
            return Ok(false);
        }
        let Some((dir, plan)) = self.asr_plan(job)? else {
            return Ok(false);
        };
        let (complete, pending) = asr::checkpoints(&dir, &plan)?;
        Ok(!plan.parts.is_empty() && complete == 0 && pending.is_empty())
    }

    pub(super) fn accept(&self, update: &Value, id: i64, epoch: u64) -> Result<()> {
        let msg = &update["message"];
        let (Some(user), Some(chat)) = (msg["from"]["id"].as_i64(), msg["chat"]["id"].as_i64())
        else {
            return Ok(());
        };
        let group =
            matches!(msg["chat"]["type"].as_str(), Some("group" | "supergroup")) && chat < 0;
        if !(group || msg["chat"]["type"] == "private" && chat > 0) {
            return Ok(());
        }
        let audio_attachment = Upload::attachment(msg);
        let attachment = msg.get("document").filter(|_| audio_attachment.is_none());
        let text = if audio_attachment.is_some() {
            msg["caption"].as_str().unwrap_or("").trim()
        } else {
            match (attachment, msg["text"].as_str()) {
                (Some(_), _) => "",
                (None, Some(text)) => text.trim(),
                _ => return Ok(()),
            }
        };
        let (cmd, raw) = if text.starts_with('/') {
            let (address, raw) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
            let (cmd, who) = address.split_once('@').unwrap_or((address, ""));
            if address.contains('@') && (who.is_empty() || !who.eq_ignore_ascii_case(self.username))
            {
                return Ok(());
            }
            (cmd, raw.trim())
        } else {
            ("", text)
        };
        let reply = msg["message_id"].as_i64().filter(|_| group);
        if !msg["sender_chat"].is_null() || msg["from"]["is_bot"] != false {
            if group
                && matches!(cmd, "/approve" | "/reject" | "/budget")
                && msg["from"]["username"] == "GroupAnonymousBot"
                && self.access(user, chat, false)?
            {
                self.bot
                    .message(chat, "Approve from your private chat with this bot.", reply)?;
            }
            return Ok(());
        }
        if !self.access(user, chat, false)? {
            return Ok(());
        }
        let cfg = &self.cfg.telegram;
        let owner = cfg.owner_user_id == Some(user);
        if cmd == "/help" {
            self.bot.send_text(
                chat,
                concat!(
                    "Send audio, a voice message, or /pod URL. ",
                    "Separate up to 16 episode URLs with spaces or newlines. Queue limits apply. ",
                    "Send the link again to resume a failed job. Use /resend URL for another copy.\n\n",
                    "Free Microsoft Edge preset voices are the default. As of December 2026, we lack reliable ",
                    "evidence that another service consistently reads long-form Mandarin more faithfully. ",
                    "Edge can still make speech errors. Use /dub for a separate, approved voice-cloned edition."
                ),
                reply,
                message_topic(msg),
            )?;
            return Ok(());
        }
        if matches!(cmd, "/dub" | "/resend_dub") {
            return self.accept_dubbing(msg, id, epoch, raw, cmd == "/resend_dub");
        }
        if cmd == "/swapvoices" {
            return self.accept_swap(msg, id, epoch, raw);
        }
        if cmd == "/budget" {
            if owner {
                let spent = limits::spent(&self.dir.with_file_name("ledger.json"))?;
                self.bot.message(
                    chat,
                    &format!(
                        "Today's estimated ASR spend: ${spent:.2} / ${:.2}",
                        cfg.daily_budget_usd
                    ),
                    reply,
                )?;
            }
            return Ok(());
        }
        if matches!(cmd, "/approve" | "/reject" | "/confirm" | "/cancel") {
            if matches!(cmd, "/approve" | "/reject") && !owner {
                return Ok(());
            }
            let quoted = &msg["reply_to_message"];
            let quoted_id = quoted["message_id"].as_i64().filter(|id| *id > 0);
            let topic = message_topic(msg);
            let own_reply = raw.is_empty()
                && matches!(cmd, "/confirm" | "/cancel")
                && quoted_id.is_some()
                && quoted["from"]["id"].as_i64() == Some(self.bot_id)
                && quoted["from"]["is_bot"] == true
                && quoted["chat"]["id"].as_i64() == Some(chat)
                && quoted["forward_origin"].is_null();
            for (path, mut job) in self.jobs()? {
                if !job.waiting() || job.ticket.is_empty() {
                    continue;
                }
                // An authentic prompt can arrive even when Telegram's response is lost.
                let by_reply = own_reply
                    && chat == job.chat
                    && job.status == Status::AwaitingConfirm
                    && job.topic == topic
                    && message_topic(quoted) == topic
                    && quoted["text"].as_str().is_some_and(|text| {
                        text.ends_with(&format!(
                            " /confirm {0} or /cancel {0} (valid for one hour).",
                            job.ticket
                        ))
                    });
                if raw != job.ticket && !by_reply {
                    continue;
                }
                if chat != job.chat && !(owner && chat == user) {
                    return Ok(());
                }
                if user != job.user && !owner {
                    return Ok(());
                }
                if job.expires <= unix_seconds(SystemTime::now())? {
                    return Ok(());
                }
                match (cmd, job.status) {
                    ("/approve", Status::AwaitingOwnerApproval) if owner => {
                        job.approved_by = Some(user);
                        job.confirmed = true;
                        job.status = Status::Pending;
                    }
                    ("/confirm", Status::AwaitingConfirm) => {
                        job.confirmed = true;
                        job.status = Status::Pending;
                    }
                    ("/cancel", _) | ("/reject", Status::AwaitingOwnerApproval) => {
                        job.status = Status::Failed;
                        job.stage = "cancelled".into();
                        job.approved_by = None;
                        job.confirmed = false;
                    }
                    _ => return Ok(()),
                }
                job.ticket.clear();
                job.owner_notice = None;
                job.notice = if job.status == Status::Failed {
                    Some("Request cancelled.".into())
                } else {
                    None
                };
                return store::save(&path, &job);
            }
            return Ok(());
        }
        if !matches!(cmd, "" | "/pod" | "/resume" | "/resend") {
            if !group {
                self.bot.message(
                    chat,
                    "Send episode audio, a voice message, or /pod URL.",
                    reply,
                )?;
            }
            return Ok(());
        }
        if group && reply.is_none() {
            return Ok(());
        }
        let fingerprint = store::hash(&serde_json::to_vec(update)?);
        let message_id = msg["message_id"].as_i64();
        let topic = message_topic(msg);
        let mut voice_mode = None;
        let mut vad = None;
        let mut asr_preview = false;
        let mut no_preset = false;
        let mut verify_edge = false;
        let mut raw = raw;
        while raw.starts_with("--") {
            let (flag, rest) = raw.split_once(char::is_whitespace).unwrap_or((raw, ""));
            match flag {
                "--random-reuse" if cmd == "/resume" && !cfg.local_tts && voice_mode.is_none() => {
                    voice_mode = Some(VoiceMode::RandomReuse);
                }
                "--single-voice" if cmd == "/resume" && voice_mode.is_none() => {
                    voice_mode = Some(VoiceMode::SingleVoice);
                }
                "--vad" | "--no-vad" if vad.is_none() => vad = Some(flag == "--vad"),
                "--asr-preview" if cmd != "/resume" && cmd != "/resend" => asr_preview = true,
                "--no-preset" if cmd == "/pod" && !no_preset => no_preset = true,
                "--verify-edge"
                    if matches!(cmd, "/pod" | "/resume" | "/resend") && !verify_edge =>
                {
                    verify_edge = true
                }
                _ => {
                    self.bot.send_text(chat, "Use --vad, --no-vad or --asr-preview before the URL or in the audio caption. Use /pod --no-preset to skip preset audio. /resume accepts --single-voice or --random-reuse for cached TTS.", reply, topic)?;
                    return Ok(());
                }
            }
            raw = rest.trim();
        }
        if verify_edge
            && (no_preset
                || asr_preview
                || attachment.is_some()
                || voice_mode.is_some()
                || (cmd == "/pod"
                    && (cfg.edge_verification_config.is_none()
                        || cfg.local_tts
                        || cfg.external_voices.tts_provider_config.is_some())))
        {
            self.bot.send_text(chat, "Strict Edge verification needs an operator-configured verification profile and Edge preset audio.", reply, topic)?;
            return Ok(());
        }
        if no_preset && asr_preview {
            self.bot.send_text(
                chat,
                "Use /pod --no-preset to start an episode job without preset audio. For a quote, use /pod --asr-preview.",
                reply,
                topic,
            )?;
            return Ok(());
        }
        let mut inputs = Vec::new();
        if let Some((file, name)) = audio_attachment {
            let upload = match Upload::parse(file, name, cfg.audio_input_limit()) {
                Ok(upload) => upload,
                Err(err) => {
                    self.bot.send_text(chat, &err.to_string(), reply, topic)?;
                    return Ok(());
                }
            };
            inputs.push((
                upload.key(user, topic, asr_preview)?,
                String::new(),
                None,
                Some(upload),
            ));
        } else if attachment.is_some() {
            if !cfg.doc.enabled {
                return Ok(());
            }
            let doc = match documents::Document::parse(msg, chat, cfg, self.username, &fingerprint)
            {
                Ok(Some(doc)) => doc,
                Ok(None) => return Ok(()),
                Err(e) => {
                    self.bot.send_text(chat, &e.to_string(), reply, topic)?;
                    return Ok(());
                }
            };
            inputs.push((doc.key(user, topic)?, String::new(), Some(doc), None));
        } else {
            let links: Vec<_> = if matches!(cmd, "" | "/pod") && !raw.is_empty() {
                raw.split_whitespace().collect()
            } else {
                vec![raw]
            };
            let batch = links.len() > 1;
            if batch
                && group
                && cmd.is_empty()
                && !links.iter().all(|s| url_norm::looks_like_http_url(s))
            {
                return Ok(());
            }
            for link in links {
                let parsed = source(link, cfg.restricted_downloader.is_some()).or_else(|err| {
                    // The MCP downloader may allow more sites, but only for its own saved jobs.
                    if owner
                        && matches!(cmd, "/resume" | "/resend")
                        && cfg
                            .mcp
                            .as_ref()
                            .is_some_and(|t| t.restricted_downloader.is_some())
                    {
                        let url = source(link, true)?;
                        let path = self.job_path(chat, &url.canonical);
                        if path.try_exists()? && store::read::<Job>(&path)?.mcp.is_some() {
                            return Ok(url);
                        }
                    }
                    Err(err)
                });
                let Ok(url) = parsed else {
                    if batch {
                        self.bot.send_text(chat, "No episodes queued. Send only supported public episode URLs separated by spaces or newlines.", reply, topic)?;
                    } else if !group || !cmd.is_empty() {
                        self.bot.message(
                            chat,
                            "Send a public episode URL supported by this bot.",
                            reply,
                        )?;
                    }
                    return Ok(());
                };
                let key = if asr_preview {
                    format!("preview:{}", url.canonical)
                } else {
                    url.canonical
                };
                if inputs.iter().any(|(seen, ..)| seen == &key) {
                    continue;
                }
                if inputs.len() == 16 {
                    self.bot.send_text(
                        chat,
                        "No episodes queued. Send up to 16 distinct episode URLs at a time.",
                        reply,
                        topic,
                    )?;
                    return Ok(());
                }
                inputs.push((key, url.fetch, None, None));
            }
        }
        // Check the entire message before saving any jobs. A replay skips durable entries.
        let mut jobs = self.jobs()?;
        let first_new = jobs.len();
        let mut history = first_new;
        let batch = inputs.len() > 1;
        for (batch_index, (key, url, document, upload)) in inputs.into_iter().enumerate() {
            let ordinary_path = self.job_path(chat, &key);
            let strict_path = self.job_path(chat, &format!("edge-verified:{key}"));
            let path = if verify_edge
                || (matches!(cmd, "/resume" | "/resend")
                    && !ordinary_path.try_exists()?
                    && strict_path.try_exists()?)
            {
                strict_path
            } else {
                ordinary_path.clone()
            };
            // A redelivered update keeps its identity even if the default package has changed.
            if (document.is_some() || upload.is_some())
                && jobs.iter().any(|(_, job)| job.last_event == fingerprint)
            {
                return Ok(());
            }
            let existing = path.try_exists()?;
            let ordinary = (verify_edge && cmd == "/pod" && !existing)
                .then(|| jobs.iter().find(|(path, _)| path == &ordinary_path))
                .flatten()
                .map(|(_, job)| job);
            if let Some(job) = ordinary
                && ((job.chat, job.topic) != (chat, topic) || (!owner && job.user != user))
            {
                self.bot.send_text(
                    chat,
                    "Request Edge verification in the original authorized chat and topic.",
                    reply,
                    topic,
                )?;
                return Ok(());
            }
            let mut job = if existing {
                let mut j: Job = store::read(&path)?;
                if (epoch == j.epoch && id <= j.update)
                    || j.last_event == fingerprint
                    || message_id
                        .zip(j.message_id)
                        .is_some_and(|(new, old)| new <= old)
                {
                    continue;
                }
                if j.user != user && !owner {
                    if batch {
                        self.bot.send_text(
                            chat,
                            "Cannot queue this batch. Submit the URLs separately.",
                            reply,
                            topic,
                        )?;
                    }
                    return Ok(());
                }
                if j.mcp.is_some() && j.topic != topic {
                    self.bot.send_text(
                        chat,
                        "MCP delivery is pinned to its original group and topic.",
                        reply,
                        topic,
                    )?;
                    return Ok(());
                }
                if (verify_edge && !j.verify_edge)
                    || (j.verify_edge && (j.topic != topic || voice_mode.is_some()))
                {
                    self.bot.send_text(
                        chat,
                        "Edge verification and its casting are pinned to the original job and topic.",
                        reply,
                        topic,
                    )?;
                    return Ok(());
                }
                if j.verify_edge && j.status == Status::Failed && cmd != "/resume" {
                    self.bot.send_text(
                        chat,
                        "Use /resume --verify-edge to continue the strict Edge job.",
                        reply,
                        topic,
                    )?;
                    return Ok(());
                }
                if no_preset && !j.no_preset {
                    self.bot.send_text(
                        chat,
                        "Preset selection is pinned for this job. You can request an approved dub from its job status.",
                        reply,
                        topic,
                    )?;
                    return Ok(());
                }
                if let Some(requested) = vad
                    && j.vad.or(j.vad_default) != Some(requested)
                {
                    self.bot.send_text(
                        chat,
                        "VAD is pinned for this job. Retry with its original setting.",
                        reply,
                        topic,
                    )?;
                    return Ok(());
                }
                let cached_replay = document.is_none()
                    && !j.verify_edge
                    && matches!(
                        (cmd, j.status),
                        ("/pod", Status::Done) | ("" | "/pod", Status::Failed)
                    );
                let can_recast = !j.no_preset
                    && j.status == Status::Failed
                    && j.stage == "TTS"
                    && j.swap.is_none();
                let cached = (upload.is_none() && cached_replay
                    || voice_mode.is_some() && can_recast)
                    && match self.cached_response(&j) {
                        Ok(complete) => complete,
                        Err(err) => {
                            eprintln!("Cannot check cached ASR response: {err:#}");
                            false
                        }
                    };
                if let Some(mode) = voice_mode {
                    if !can_recast || !cached {
                        self.bot.send_text(chat, "Voice options are available for a failed TTS job with a complete ASR cache.", reply, topic)?;
                        return Ok(());
                    }
                    j.voice_mode = Some(mode);
                    j.edition = None;
                    j.cached_asr_only = true;
                }
                if j.verification_request.is_some() && cmd == "/resend" && j.status == Status::Done
                {
                    j.verification_resend = true;
                } else if j.verification_request.is_some() && j.status == Status::Done {
                    return self.bot.message(chat, "Edge verification is complete. Use /resend --verify-edge for another copy of the verified audio.", reply);
                } else if let Some(upload) = upload {
                    if !matches!(j.status, Status::Done | Status::Failed)
                        || j.chat != chat
                        || j.user != user
                        || j.topic != topic
                        || j.upload.as_ref().context("audio job input missing")?.key(
                            user,
                            topic,
                            asr_preview,
                        )? != key
                    {
                        return Ok(());
                    }
                    if j.status == Status::Done || cmd == "/resend" {
                        if cmd == "/resend" && self.before_uploaded_asr(&j)? {
                            metadata::retry_original(&mut j);
                            j.enable_auto_swap();
                        } else {
                            j.start_delivery();
                            j.cached_asr_only = !asr_preview;
                        }
                    } else if metadata::pending(&j) {
                        if !metadata::recover(&mut j, &msg["reply_to_message"], self.bot_id) {
                            self.bot.send_text(
                                chat,
                                super::uploads::METADATA_RECOVERY,
                                reply,
                                topic,
                            )?;
                            return Ok(());
                        }
                        j.cached_asr_only |= j.translated_metadata.is_some();
                    }
                    j.upload
                        .as_mut()
                        .context("audio job input missing")?
                        .renew(upload);
                } else if let Some(mut doc) = document {
                    let previous = j.document.as_ref().context("document job input missing")?;
                    if j.chat != chat
                        || j.user != user
                        || j.topic != topic
                        || previous.key(user, topic)? != key
                    {
                        return Ok(());
                    }
                    match j.status {
                        Status::Done => j.start_delivery(),
                        Status::Failed => doc.delivery.clone_from(&previous.delivery),
                        _ => return Ok(()),
                    }
                    j.document = Some(doc);
                } else {
                    match (cmd, j.status) {
                        ("" | "/pod" | "/resume", Status::Failed)
                            if cmd == "/resume" || j.stage != "cancelled" =>
                        {
                            if (j.metadata.is_some() || j.translated_metadata.is_some())
                                && j.topic != topic
                            {
                                self.bot.send_text(
                                    chat,
                                    "Resume in the original topic, or use /resend URL.",
                                    reply,
                                    topic,
                                )?;
                                return Ok(());
                            }
                            if metadata::pending(&j)
                                && !metadata::recover(&mut j, &msg["reply_to_message"], self.bot_id)
                            {
                                self.bot.send_text(chat, "Reply to the metadata message with /resume URL, or use /resend URL.", reply, topic)?;
                                return Ok(());
                            }
                            // A legacy job can deliver metadata or audio before ASR.
                            // Only a complete cache or a transcript proves ASR finished.
                            j.cached_asr_only |= cached
                                || j.sent
                                    .iter()
                                    .any(|s| s.delivered && s.filename.ends_with(".md"));
                        }
                        ("/resend", Status::Done | Status::Failed) => {
                            j.start_delivery();
                            j.grant_revision.clear();
                        }
                        ("/pod", Status::Done) if cached => {
                            j.start_delivery();
                            j.grant_revision.clear();
                            j.cached_asr_only = true;
                        }
                        _ => {
                            if !batch {
                                let status = match j.status {
                                    Status::Pending => "Already queued or in progress.",
                                    Status::AwaitingConfirm => "Waiting for your confirmation.",
                                    Status::AwaitingOwnerApproval => "Waiting for owner approval.",
                                    Status::Done => "Completed. Use /resend URL for another copy.",
                                    Status::Failed => {
                                        "Cancelled. Use /resume URL to request again."
                                    }
                                };
                                self.bot.send_text(chat, status, reply, topic)?;
                            }
                            continue;
                        }
                    }
                }
                j.update = id;
                j.epoch = epoch;
                j.message_id = message_id;
                j.new_progress_card(&path, topic)?;
                j.last_event.clone_from(&fingerprint);
                j.status = Status::Pending;
                j.owner_notice = None;
                j
            } else {
                if !matches!(cmd, "" | "/pod") {
                    let hint = if upload.is_some() {
                        "Send the original audio in this topic first."
                    } else {
                        "Send the episode URL first."
                    };
                    self.bot.send_text(chat, hint, reply, topic)?;
                    return Ok(());
                }
                if history >= cfg.max_jobs {
                    self.bot.send_text(
                        chat,
                        "Job history is full. Ask the operator to archive completed job records.",
                        reply,
                        topic,
                    )?;
                    return Ok(());
                }
                history += 1;
                let mut job = Job {
                    chat,
                    user,
                    url,
                    awaiting_first_pin: document.is_none() && upload.is_none(),
                    document,
                    upload,
                    vad,
                    vad_default: Some(self.cfg.vad.unwrap_or(false)),
                    asr_preview,
                    no_preset,
                    verify_edge,
                    update: id,
                    epoch,
                    status: Status::Pending,
                    stage: "download".into(),
                    message_id,
                    topic,
                    last_event: fingerprint.clone(),
                    requester: msg["from"]["username"]
                        .as_str()
                        .or(msg["from"]["first_name"].as_str())
                        .unwrap_or("")
                        .chars()
                        .take(80)
                        .collect(),
                    ..Job::default()
                };
                job.enable_auto_swap();
                job
            };
            job.batch_index = batch_index;
            if !can_queue(cfg, &jobs, job.user, owner) {
                let hint = if batch {
                    "Queue full. No new episodes queued. Send fewer URLs or try again later."
                } else if job.upload.is_some() {
                    "Queue full. Repost the audio later."
                } else if job.document.is_some() {
                    "Queue full. Repost the document later."
                } else {
                    "Queue full. Submit the URL again later."
                };
                self.bot.send_text(chat, hint, reply, topic)?;
                return Ok(());
            }
            if jobs.len() == first_new {
                let available = cfg.max_data_bytes.saturating_sub(storage_used(self.root)?);
                if available == 0
                    || !existing
                        && job
                            .document
                            .as_ref()
                            .and_then(|doc| doc.size)
                            .or_else(|| job.upload.as_ref().and_then(|upload| upload.size))
                            .is_some_and(|n| n > available)
                {
                    self.bot.send_text(
                        chat,
                        "Storage limit reached. Ask the operator to free space.",
                        reply,
                        topic,
                    )?;
                    return Ok(());
                }
            }
            if let Some(ordinary) = ordinary
                && let Err(error) = self.make_cached_edge_sibling(&mut job, ordinary)
            {
                eprintln!("Cannot use the confirmed translation for Edge verification: {error:#}");
                self.bot.send_text(chat, "A strict sibling requires a completed ordinary job and its confirmed cached translation. Check the operator log.", reply, topic)?;
                return Ok(());
            }
            jobs.push((path, job));
        }
        for (path, mut job) in jobs.into_iter().skip(first_new) {
            store::save(&path, &job)?;
            self.announce(&path, &mut job)?;
        }
        Ok(())
    }
}

pub(super) fn can_queue(
    cfg: &Config,
    jobs: &[(std::path::PathBuf, Job)],
    user: i64,
    owner: bool,
) -> bool {
    let active = || {
        jobs.iter()
            .map(|(_, j)| j)
            .filter(|j| j.status == Status::Pending || j.waiting())
    };
    active().count() < cfg.max_queued
        && (owner
            || cfg.max_pending_per_user == 0
            || active().filter(|j| j.user == user).count() < cfg.max_pending_per_user)
}

pub(super) struct Delivery<'a, 'b> {
    pub(super) worker: &'a Worker<'b>,
    pub(super) job: &'a mut Job,
    pub(super) path: &'a Path,
    pub(super) meta: &'a crate::media::Metadata,
    pub(super) episode_dir: &'a Path,
    pub(super) duration: f64,
    pub(super) remaining: f64,
}
impl Delivery<'_, '_> {
    fn deliver_translation(
        &mut self,
        episode: &str,
        revision: &str,
        translated: &Path,
        lang: crate::edition::Language,
        translation: Option<&str>,
        confirmed: bool,
    ) -> Result<()> {
        // Cache any missing language before the Markdown receipt makes Edge retries cache-only.
        if self.job.confirmed_translation().is_none() {
            self.job.subtitles_pending = self.worker.cfg.telegram.subtitles;
        }
        let rev = revision.split('/').next().unwrap_or(revision);
        let pair = if self.job.subtitles_pending {
            self.job.stage = "subtitle preparation".into();
            self.worker.progress.set(&self.job.stage);
            crate::subtitles::prepare(&self.episode_dir.join(rev), translated, lang, confirmed)?
        } else {
            None
        };
        if !confirmed {
            self.worker.deliver(
                self.job,
                self.path,
                self.episode_dir,
                (&format!("{episode} {revision}"), Some(self.meta)),
                (Artifact::Translation, translated, translation),
            )?;
        }
        if !self.job.subtitles_pending {
            return Ok(());
        }
        if let Some([en, zh]) = pair {
            for (kind, file) in [
                (Artifact::EnglishSubtitle, en),
                (Artifact::ChineseSubtitle, zh),
            ] {
                self.worker.deliver(
                    self.job,
                    self.path,
                    self.episode_dir,
                    (&format!("{episode} {rev}"), Some(self.meta)),
                    (kind, &file, None),
                )?;
            }
        }
        self.job.subtitles_pending = false;
        self.job.stage = "TTS".into();
        store::save(self.path, self.job)
    }

    fn check_cost(
        &mut self,
        episode: &str,
        rev: &str,
        duration: f64,
        remaining: f64,
        cfg: &Config,
    ) -> Result<()> {
        let job = &mut self.job;
        ensure!(
            job.grant_revision == format!("{episode}/{rev}"),
            "ASR revision changed before billing"
        );
        let ledger = self.worker.dir.with_file_name("ledger.json");
        let spent = limits::spent(&ledger)?;
        let estimate = limits::estimate(remaining, cfg.asr_usd_per_hour)?;
        // A larger measured input or an edited plan rate can exceed the price shown in the prompt.
        if estimate > job.quoted_usd + 0.005 {
            job.approved_by = None;
            job.confirmed = false;
        }
        let over = Some(job.user) != cfg.owner_user_id
            && !(job.approved_by.is_some() && job.approved_by == cfg.owner_user_id)
            && (cfg.daily_budget_usd == 0.0 || spent + estimate > cfg.daily_budget_usd);
        let long =
            cfg.confirm_over_secs > 0 && duration > cfg.confirm_over_secs as f64 && !job.confirmed;
        if !over && !long {
            return Ok(());
        }
        if over && cfg.owner_user_id.is_none() {
            job.stage = "budget (configure owner_user_id)".into();
            anyhow::bail!("daily budget reached; configure owner_user_id and resume");
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
        job.ticket =
            store::hash(format!("{}:{}:{rev}:{}", job.chat, job.update, now.as_nanos()).as_bytes())
                [..12]
                .into();
        job.expires = now.as_secs() + 3600;
        job.quoted_usd = estimate;
        let ticket = &job.ticket;
        let detail = format!(
            "{} — {:.2} hours, estimated ASR ${estimate:.4}.",
            job.title,
            duration / 3600.0
        );
        if over {
            job.status = Status::AwaitingOwnerApproval;
            job.notice = Some(format!(
                "{detail} Daily budget reached. Awaiting owner approval ({ticket})."
            ));
            job.owner_notice = Some(format!(
                "{detail} Requester {} {}. Today's estimated spend ${spent:.2}. /approve {ticket} or /reject {ticket} (valid for one hour).",
                job.user, job.requester
            ));
        } else {
            job.status = Status::AwaitingConfirm;
            job.notice = Some(format!(
                "{detail} /confirm {ticket} or /cancel {ticket} (valid for one hour)."
            ));
        }
        store::save(self.path, job)?;
        anyhow::bail!("waiting for Telegram confirmation")
    }
}
impl StageEvents for Delivery<'_, '_> {
    // Under the episode lock, keep a resumed delivery on its original ASR revision.
    // A separate CLI retranscription can move revision.json even while this job waits.
    fn pin_revision(&mut self, episode: &str, rev: &str) -> Result<()> {
        let job = &mut self.job;
        let revision = format!("{episode}/{rev}");
        if job.grant_revision != revision {
            if job.upload.is_none() {
                ensure!(
                    job.grant_revision.is_empty(),
                    "ASR revision changed during delivery"
                );
                // Lock contention can fail before the first pin. Older jobs lack this
                // evidence and must prove the revision from a receipt if multiple exist.
                if (!job.awaiting_first_pin || job.sent.iter().any(|s| s.delivered))
                    && (rev != "r1" || self.episode_dir.join("r2/plan.json").try_exists()?)
                {
                    let label = format!("{episode} {rev} Transcript (1/1)");
                    let file = self.episode_dir.join(rev).join("transcript.original.md");
                    let variant = super::part_variant(&label, &file)?;
                    ensure!(
                        job.sent.iter().any(|s| s.delivered && s.variant == variant),
                        "cannot verify the original delivery revision"
                    );
                }
            }
            job.confirmed = false;
            job.approved_by = None;
            job.grant_revision = revision;
            job.awaiting_first_pin = false;
            store::save(self.path, job)?;
        }
        Ok(())
    }

    fn casting(&mut self, baseline: Option<crate::edition::Baseline>) -> Result<()> {
        let pin = baseline.as_ref().filter(|_| self.job.auto_swap_enabled);
        if self.job.auto_swap.as_ref().map(|swap| &swap.baseline) != pin {
            self.job.auto_swap = pin.cloned().map(super::swap::AutoSwap::new);
        }
        self.job.casting = baseline;
        store::save(self.path, self.job)
    }
    fn edge_verification(&mut self, request: &Path) -> Result<()> {
        ensure!(self.job.verify_edge, "Edge verification was not requested");
        self.job.verification_request = Some(request.to_owned());
        self.job.stage = "Edge verification".into();
        self.worker.progress.set("Verifying Edge preset speech");
        store::save(self.path, self.job)
    }
    fn authorize_edge_upload(&mut self, config: &Path) -> Result<()> {
        let mut runtime = self.worker.runtime.borrow_mut();
        runtime.try_reload()?;
        let cfg = &runtime.settings.telegram;
        ensure!(
            cfg.edge_verification_config
                .as_ref()
                .and_then(|path| path.canonicalize().ok())
                .as_deref()
                == Some(config)
                && self
                    .worker
                    .access_with(cfg, self.job.user, self.job.chat, true)?,
            "Telegram Edge verification upload authorization revoked"
        );
        Ok(())
    }
    fn edge_verified(&mut self, summary: &str) -> Result<()> {
        self.job.verification_resume_after = None;
        self.job.verification_summary = Some(summary.into());
        store::save(self.path, self.job)
    }
    fn progress(&mut self, stage: &str, index: usize, total: usize) {
        self.worker
            .progress
            .set(format!("{stage} ({index}/{total})"));
    }
    fn ready(
        &mut self,
        ep: &str,
        rev: &str,
        kind: Artifact,
        file: &Path,
        translation: Option<&str>,
    ) -> Result<()> {
        if self.job.verify_edge
            && let Some((receipt, lang)) = self.job.confirmed_translation()
        {
            match kind {
                Artifact::OriginalAudio | Artifact::Transcript => return Ok(()),
                Artifact::Translation => {
                    let label = format!("{ep} {rev} Translation (1/1)");
                    ensure!(
                        super::part_variant(&label, file)? == receipt.variant,
                        "saved translation differs from its confirmed Telegram receipt"
                    );
                    return self.deliver_translation(ep, rev, file, lang, translation, true);
                }
                _ => {}
            }
        }
        let lang = self
            .job
            .translation_language(self.worker.cfg.telegram.language);
        match kind {
            Artifact::OriginalAudio => self
                .worker
                .deliver_metadata(self.job, self.path, self.meta, None)?,
            Artifact::Transcript | Artifact::EnglishSubtitle | Artifact::ChineseSubtitle => (),
            Artifact::Speech if self.job.verify_edge => {
                // Legacy receipts predate translated_title. Never run HYMT during verified replay.
                if self.job.translated_title.is_none() && lang == crate::edition::Language::Zh {
                    let dir = self
                        .episode_dir
                        .join("metadata-translations")
                        .join(lang.code());
                    if let Ok(Some(title)) = crate::edition::cached_turn(&dir, &self.meta.title) {
                        self.job.translated_title = Some(title.text.chars().take(1024).collect());
                    }
                }
            }
            Artifact::Translation | Artifact::Speech | Artifact::DubbedSpeech => {
                self.worker.deliver_metadata(
                    self.job,
                    self.path,
                    self.meta,
                    Some((self.episode_dir, lang)),
                )?
            }
        };
        if kind == Artifact::Translation {
            return self.deliver_translation(ep, rev, file, lang, translation, false);
        }
        self.worker.deliver(
            self.job,
            self.path,
            &self.worker.root.join("episodes").join(ep),
            (&format!("{ep} {rev}"), Some(self.meta)),
            (kind, file, translation),
        )?;
        if kind == Artifact::Speech
            && !self.job.verify_edge
            && let Some(swap) = &mut self.job.auto_swap
        {
            swap.deferred = true;
            self.job.stage = "alternate queued".into();
            store::save(self.path, self.job)?;
            return Err(anyhow::Error::msg(super::swap::Deferred));
        }
        Ok(())
    }
    fn measured(&mut self, duration: f64, billable: f64) -> Result<()> {
        self.worker
            .reserve_mcp(self.job, duration.max(billable), &self.worker.cfg.telegram)
    }
    fn preflight(&mut self, ep: &str, rev: &str, duration: f64, remaining_secs: f64) -> Result<()> {
        self.duration = duration;
        self.remaining = remaining_secs;
        self.check_cost(ep, rev, duration, remaining_secs, &self.worker.cfg.telegram)
    }
    fn bill(&mut self, ep: &str, rev: &str, part: usize, seconds: f64) -> Result<()> {
        let mut runtime = self.worker.runtime.borrow_mut();
        runtime.reload();
        let cfg = &runtime.settings.telegram;
        ensure!(
            self.worker
                .access_with(cfg, self.job.user, self.job.chat, true)?,
            "paid ASR authorization revoked"
        );
        self.check_cost(ep, rev, self.duration, self.remaining.max(seconds), cfg)?;
        // Recheck the active limit and a possible day change before a paid request.
        self.worker
            .reserve_mcp(self.job, self.remaining.max(seconds), cfg)?;
        limits::reserve(
            &self.worker.dir.with_file_name("ledger.json"),
            ep,
            rev,
            part,
            limits::estimate(seconds, cfg.asr_usd_per_hour)?,
        )?;
        self.remaining = (self.remaining - seconds).max(0.0);
        Ok(())
    }
    fn rejected(&mut self, ep: &str, rev: &str, part: usize) -> Result<()> {
        limits::rejected(
            &self.worker.dir.with_file_name("ledger.json"),
            &format!("{ep}/{rev}/{part}"),
        )
    }
}
