//! Edit the job card while blocking external tools run, and keep upload actions alive.
use super::{Bot, Job, json_args};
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
        chat: i64,
        id: Option<i64>,
        work: impl FnOnce() -> T,
    ) -> T {
        let Some(id) = id else { return work() };
        let started = Instant::now();
        let mut last = None;
        during(
            Duration::from_secs(3),
            || {
                let stage = self.0.lock().unwrap().clone();
                let elapsed = started.elapsed().as_secs();
                // Coalesce short steps and refresh long-running tools even without a new count.
                if last
                    .as_ref()
                    .is_some_and(|(old, at)| old == &stage && elapsed - at < 21)
                {
                    return;
                }
                let text = format!("{stage} · Elapsed {}m {:02}s", elapsed / 60, elapsed % 60);
                let _ = bot.edit(chat, id, &text);
                last = Some((stage, elapsed));
            },
            work,
        )
    }
}

impl Bot {
    fn edit(&self, chat: i64, id: i64, text: &str) -> Result<()> {
        self.request(
            "editMessageText",
            &json_args(json!({
                "chat_id":chat, "message_id":id, "text":text
            })),
        )?;
        Ok(())
    }

    pub(super) fn card(&self, job: &mut Job, text: &str) -> Result<()> {
        if let Some(id) = job.progress_id {
            match self.edit(job.chat, id, text) {
                Err(err) if err.is::<super::super::MissingMessage>() => {}
                result => return result,
            }
        }
        let sent = self.send_text(job.chat, text, job.reply(), job.topic)?;
        ensure!(
            sent["chat"]["id"].as_i64() == Some(job.chat),
            "missing progress chat confirmation"
        );
        job.progress_id = Some(
            sent["message_id"]
                .as_i64()
                .filter(|id| *id > 0)
                .context("missing progress message ID")?,
        );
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
