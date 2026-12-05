use super::{Job, Rejected, TooLarge, Worker, check_space, ensure, store};
use crate::media::Metadata;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

#[derive(Serialize, Deserialize)]
pub(super) struct DeliveryState {
    reference: String,
    receipts: Vec<Receipt>,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    digest: String,
    message_id: Option<i64>,
}

fn telegram_rewrites(ch: char) -> bool {
    matches!(ch,
        '\0'..='\u{9}' | '\u{b}'..='\u{1f}'
        | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}'
        | '\u{30a}' | '\u{333}' | '\u{33f}')
}

fn chunks(text: &str, escaped: bool) -> Vec<String> {
    let mut result = Vec::new();
    let mut part = String::new();
    let mut units = 0;
    for ch in text.chars() {
        // TDLib rewrites these characters even in literal Bot API messages.
        let replacement = if telegram_rewrites(ch) {
            Some(format!("\\u{{{:x}}}", ch as u32))
        } else if escaped && ch == '\\' {
            Some("\\\\".into())
        } else {
            None
        };
        let width = replacement.as_ref().map_or(ch.len_utf16(), String::len);
        if units + width > 3800 {
            result.push(std::mem::take(&mut part));
            units = 0;
        }
        if let Some(replacement) = replacement {
            part.push_str(&replacement);
        } else {
            part.push(ch);
        }
        units += width;
    }
    result.push(part);
    result
}

fn messages<'a>(meta: &'a Metadata, reference: &'a str) -> impl Iterator<Item = String> + 'a {
    [
        ("title", meta.title.as_str()),
        (
            "description",
            meta.description
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("No description was provided by the source."),
        ),
    ]
    .into_iter()
    .flat_map(move |(label, value)| {
        let escaped = value.chars().any(telegram_rewrites);
        let chunks = chunks(value, escaped);
        let count = chunks.len();
        chunks.into_iter().enumerate().map(move |(i, value)| {
            // Surround the original text so Telegram doesn't trim its edge whitespace.
            let encoding = if escaped { " · Unicode escapes" } else { "" };
            format!(
                "Episode {label} ({}/{count}) · {reference}{encoding}\n{value}\n—",
                i + 1
            )
        })
    })
}

fn proof(msg: &Value, bot_id: i64, chat: i64, topic: Option<i64>, digest: &str) -> Option<i64> {
    let thread = msg["message_thread_id"]
        .as_i64()
        .filter(|_| msg["is_topic_message"] == true);
    if msg["from"]["id"].as_i64() == Some(bot_id)
        && msg["from"]["is_bot"] == true
        && msg["chat"]["id"].as_i64() == Some(chat)
        && msg["forward_origin"].is_null()
        && thread == topic
        && msg["text"]
            .as_str()
            .is_some_and(|text| store::hash(text.as_bytes()) == digest)
    {
        return msg["message_id"].as_i64().filter(|id| *id > 0);
    }
    None
}

pub(super) fn pending(job: &Job) -> bool {
    job.metadata
        .as_ref()
        .and_then(|state| state.receipts.last())
        .is_some_and(|receipt| receipt.message_id.is_none())
}

pub(super) fn recover(job: &mut Job, msg: &Value, bot_id: i64) -> bool {
    let Some(receipt) = job.metadata.as_mut().and_then(|s| s.receipts.last_mut()) else {
        return false;
    };
    receipt.message_id = proof(msg, bot_id, job.chat, job.topic, &receipt.digest);
    receipt.message_id.is_some()
}

impl Worker<'_> {
    pub(super) fn deliver_metadata(
        &self,
        job: &mut Job,
        path: &Path,
        meta: &Metadata,
    ) -> Result<()> {
        let state = job.metadata.get_or_insert_with(|| DeliveryState {
            reference: store::hash(
                format!("{}\0{}\0{}\0{}", job.chat, job.url, job.epoch, job.update).as_bytes(),
            )[..12]
                .into(),
            receipts: Vec::new(),
        });
        let text: Vec<_> = messages(meta, &state.reference).collect();
        ensure!(
            text.len() <= 1024,
            "episode metadata exceeds the job receipt limit"
        );
        job.stage = "episode metadata".into();
        let digests: Vec<_> = text
            .iter()
            .map(|part| store::hash(part.as_bytes()))
            .collect();
        ensure!(
            state.receipts.len() <= digests.len()
                && state
                    .receipts
                    .iter()
                    .zip(&digests)
                    .all(|(r, d)| &r.digest == d),
            "episode metadata changed during delivery; use /resend URL"
        );
        ensure!(
            !pending(job),
            "Telegram metadata delivery outcome is unknown"
        );
        let delivered = job.metadata.as_ref().unwrap().receipts.len();
        for (part, digest) in text.iter().zip(digests).skip(delivered) {
            check_space(self.root, &self.cfg.telegram)?;
            job.metadata.as_mut().unwrap().receipts.push(Receipt {
                digest: digest.clone(),
                message_id: None,
            });
            store::save(path, job)?;
            let result = self
                .bot
                .send_text_with(job.chat, part, job.reply(), job.topic, true);
            let msg = match result {
                Ok(msg) => msg,
                Err(e) if e.is::<Rejected>() || e.is::<TooLarge>() => {
                    job.metadata.as_mut().unwrap().receipts.pop();
                    store::save(path, job)?;
                    return Err(e);
                }
                Err(e) => return Err(e),
            };
            let id = proof(&msg, self.bot_id, job.chat, job.topic, &digest)
                .context("Telegram metadata receipt did not prove delivery")?;
            job.metadata
                .as_mut()
                .unwrap()
                .receipts
                .last_mut()
                .unwrap()
                .message_id = Some(id);
            store::save(path, job)?;
        }
        Ok(())
    }
}
