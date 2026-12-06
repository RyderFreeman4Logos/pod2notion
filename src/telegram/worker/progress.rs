//! Publish fresh progress while blocking external tools run, and keep upload actions alive.
use super::{Bot, Job, json_args, message_topic, text_body};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    sync::{Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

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
        (chat, reply, topic): (i64, Option<i64>, Option<i64>),
        mut id: Option<i64>,
        work: impl FnOnce() -> T,
    ) -> (T, Option<i64>) {
        let started = Instant::now();
        let mut last_stage = String::new();
        let mut last_attempt = None;
        // shortcut: a crash can leave an old status visible, add durable progress receipts if needed.
        let result = during(
            Duration::from_secs(3),
            || {
                let stage = self.0.lock().unwrap().clone();
                let elapsed = started.elapsed().as_secs();
                let interval = if stage == last_stage { 24 } else { 12 };
                if elapsed < 3 || last_attempt.is_some_and(|at| elapsed - at < interval) {
                    return;
                }
                last_attempt = Some(elapsed);
                let text = format!("{stage} · Elapsed {}m {:02}s", elapsed / 60, elapsed % 60);
                let mut body = text_body(chat, &text, reply, topic, false);
                body["disable_notification"] = json!(true);
                if let Ok(sent) = bot.request_short("sendMessage", &json_args(body))
                    && let Ok(next) = status_id(&sent, chat, topic)
                {
                    bot.replace_status(chat, &mut id, next);
                    last_stage = stage;
                }
            },
            work,
        );
        (result, id)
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
    fn replace_status(&self, chat: i64, id: &mut Option<i64>, next: i64) {
        if let Some(old) = id.replace(next).filter(|old| *old != next) {
            let _ = self.request_short(
                "deleteMessage",
                &json_args(json!({"chat_id":chat, "message_id":old})),
            );
        }
    }

    pub(super) fn card(&self, job: &mut Job, text: &str) -> Result<()> {
        let sent = self.send_text(job.chat, text, job.reply(), job.topic)?;
        let next = status_id(&sent, job.chat, job.topic)?;
        self.replace_status(job.chat, &mut job.progress_id, next);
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
