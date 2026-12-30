//! Edit the saved progress card while external tools run and keep upload actions alive.
use super::{Bot, Job, Status, json_args, message_topic};
use crate::{
    store,
    telegram::{EditRejected, Rejected, TooLarge},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::ErrorKind,
    path::Path,
    sync::{Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

#[derive(Deserialize, Serialize)]
pub(super) struct PendingCard {
    topic: Option<i64>,
    id: i64,
    // None means a late edit could revive a stale prompt. Retire that card.
    text: Option<String>,
}

impl Job {
    pub(super) fn new_progress_card(&mut self, path: &Path, topic: Option<i64>) -> Result<()> {
        // A cancellation and retry can arrive in the same poll, before drain.
        if let (Some(id), Some(mut text)) = (self.progress_id.take(), self.notice.take()) {
            // Only the current card may include a Notion link under live publication policy.
            if self.status == Status::Done && text.starts_with("Completed.\n") {
                text = "Completed.".into();
                if let Some(summary) = &self.verification_summary {
                    text.push_str(&format!("\nEdge verification complete. {summary}"));
                }
            }
            let unsettled = pending_edit(&path.with_extension("progress-edit"), id)?
                .is_some_and(|old| old.notice != Some(store::hash(text.as_bytes())));
            self.pending_cards.push(PendingCard {
                topic: self.topic,
                id,
                text: (!unsettled).then_some(text),
            });
        }
        self.topic = topic;
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
struct PendingEdit {
    id: i64,
    notice: Option<String>,
}

fn pending_edit(marker: &Path, id: i64) -> Result<Option<PendingEdit>> {
    match fs::read(marker) {
        Ok(bytes) => {
            let intent: PendingEdit = serde_json::from_slice(&bytes)?;
            Ok((intent.id == id).then_some(intent))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).context("reading Telegram progress edit intent"),
    }
}

fn track_edit(
    marker: &Path,
    intent: &PendingEdit,
    edit: impl FnOnce() -> Result<()>,
) -> Result<()> {
    // The request may reach Telegram even when the process is killed before its reply.
    store::save(marker, intent)?;
    let result = edit();
    let settled = match &result {
        Ok(()) => true,
        Err(err) => err.is::<EditRejected>() || err.is::<Rejected>() || err.is::<TooLarge>(),
    };
    if settled {
        fs::remove_file(marker).context("clearing Telegram progress edit intent")?;
    }
    result
}

fn during<T>(interval: Duration, mut tick: impl FnMut() + Send, work: impl FnOnce() -> T) -> T {
    tick();
    thread::scope(|scope| {
        let (stop, timer) = mpsc::channel::<()>();
        scope.spawn(move || {
            while timer.recv_timeout(interval) == Err(mpsc::RecvTimeoutError::Timeout) {
                tick();
            }
        });
        let result = work();
        drop(stop);
        result
    })
}

#[derive(Default)]
pub(super) struct Progress(Mutex<String>);

impl Progress {
    pub(super) fn set(&self, stage: impl Into<String>) {
        *self.0.lock().unwrap() = stage.into();
    }

    pub(super) fn watch<T>(
        &self,
        bot: &Bot,
        path: &Path,
        (chat, topic, id): (i64, Option<i64>, Option<i64>),
        work: impl FnOnce() -> T,
    ) -> T {
        let Some(id) = id else {
            return work();
        };
        let marker = path.with_extension("progress-edit");
        match pending_edit(&marker, id) {
            Ok(None) => (),
            Ok(Some(_)) => return work(),
            Err(err) => {
                eprintln!("Telegram progress unavailable: {err:#}");
                return work();
            }
        }
        let intent = PendingEdit { id, notice: None };
        let started = Instant::now();
        let mut last_stage = String::new();
        let mut last_attempt = None;
        let mut stop_edits = false;
        during(
            Duration::from_secs(3),
            || {
                if stop_edits {
                    return;
                }
                let stage = self.0.lock().unwrap().clone();
                let elapsed = started.elapsed().as_secs();
                let interval = if stage == last_stage { 24 } else { 12 };
                if elapsed < 3 || last_attempt.is_some_and(|at| elapsed - at < interval) {
                    return;
                }
                last_attempt = Some(elapsed);
                let text = format!("{stage} · Elapsed {}m {:02}s", elapsed / 60, elapsed % 60);
                match track_edit(&marker, &intent, || bot.edit_status(chat, topic, id, &text)) {
                    Ok(()) => last_stage = stage,
                    Err(err) if err.is::<Rejected>() || err.is::<TooLarge>() => (),
                    Err(_) => stop_edits = true,
                }
            },
            work,
        )
    }
}

fn status_id(sent: &Value, chat: i64, topic: Option<i64>) -> Result<i64> {
    ensure!(
        sent["chat"]["id"].as_i64() == Some(chat) && message_topic(sent) == topic,
        "missing progress destination confirmation"
    );
    sent["message_id"]
        .as_i64()
        .filter(|id| *id > 0)
        .context("missing progress message ID")
}

impl Bot {
    pub(super) fn finish_previous_card(&self, path: &Path, job: &mut Job) -> Result<()> {
        let Some(card) = job.pending_cards.last() else {
            return Ok(());
        };
        // Only edit the original message. Never post a stale notice as a new reply.
        let result = if let Some(text) = &card.text {
            self.edit_status(job.chat, card.topic, card.id, text)
        } else {
            let args = json_args(json!({"chat_id":job.chat, "message_id":card.id}));
            self.request_short("deleteMessage", &args).map(|_| ())
        };
        match result {
            Ok(()) => (),
            Err(err) if matches!(err.downcast_ref(), Some(EditRejected::Unavailable)) => (),
            Err(err) if matches!(err.downcast_ref(), Some(Rejected(400 | 403))) => (),
            Err(err) => {
                eprintln!("Telegram previous status edit pending: {err:#}");
                return Ok(());
            }
        }
        job.pending_cards.pop();
        store::save(path, job)
    }

    fn edit_status(&self, chat: i64, topic: Option<i64>, id: i64, text: &str) -> Result<()> {
        let args = json_args(json!({"chat_id":chat, "message_id":id, "text":text}));
        match self.request_short("editMessageText", &args) {
            Ok(edited) => {
                ensure!(
                    status_id(&edited, chat, topic)? == id,
                    "wrong edited message ID"
                );
                Ok(())
            }
            Err(err) if matches!(err.downcast_ref(), Some(EditRejected::Unchanged)) => Ok(()),
            Err(err) => Err(err),
        }
    }

    pub(super) fn card(&self, path: &Path, job: &mut Job, text: &str) -> Result<()> {
        let marker = path.with_extension("progress-edit");
        if let Some(id) = job.progress_id {
            let intent = PendingEdit {
                id,
                notice: Some(store::hash(text.as_bytes())),
            };
            let edit = || self.edit_status(job.chat, job.topic, id, text);
            let result = match pending_edit(&marker, id)? {
                None => Some(track_edit(&marker, &intent, edit)),
                // Retrying the same text is safe. Keep the intent for any later, different notice.
                Some(old) if old.notice == intent.notice => Some(edit()),
                Some(_) => None,
            };
            if let Some(result) = result {
                match result {
                    Ok(()) => return Ok(()),
                    Err(err) if matches!(err.downcast_ref(), Some(EditRejected::Unavailable)) => (),
                    Err(err) => return Err(err),
                }
            }
        }
        // An unsettled edit could still overwrite the old message.
        let sent = self.send_text(job.chat, text, job.reply(), job.topic)?;
        let id = status_id(&sent, job.chat, job.topic)?;
        if let Some(previous) = job.progress_id.replace(id) {
            let args = json_args(json!({"chat_id":job.chat, "message_id":previous}));
            let _ = self.request_short("deleteMessage", &args);
        }
        Ok(())
    }

    pub(super) fn uploading(
        &self,
        chat: i64,
        topic: Option<i64>,
        upload: impl FnOnce() -> Result<Value>,
    ) -> Result<Value> {
        let mut body = json!({"chat_id":chat, "action":"upload_document"});
        if let Some(topic) = topic {
            body["message_thread_id"] = json!(topic);
        }
        let args = json_args(body);
        during(
            Duration::from_secs(4),
            || {
                let _ = self.request("sendChatAction", &args);
            },
            upload,
        )
    }
}
