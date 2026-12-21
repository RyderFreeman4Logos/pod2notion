use super::{Job, Rejected, TooLarge, Worker, check_space, ensure, message_topic, store};
use crate::{edition, media::Metadata};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs, path::Path};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct DeliveryState {
    reference: String,
    receipts: Vec<Receipt>,
}

#[derive(Clone, Serialize, Deserialize)]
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

fn messages<'a>(
    heading: &'a str,
    title: &'a str,
    description: Option<&'a str>,
    reference: &'a str,
) -> impl Iterator<Item = String> + 'a {
    [
        ("title", title),
        (
            "description",
            description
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
                "{heading} {label} ({}/{count}) · {reference}{encoding}\n{value}\n—",
                i + 1
            )
        })
    })
}

fn proof(msg: &Value, bot_id: i64, chat: i64, topic: Option<i64>, digest: &str) -> Option<i64> {
    if msg["from"]["id"].as_i64() == Some(bot_id)
        && msg["from"]["is_bot"] == true
        && msg["chat"]["id"].as_i64() == Some(chat)
        && msg["forward_origin"].is_null()
        && message_topic(msg) == topic
        && msg["text"]
            .as_str()
            .is_some_and(|text| store::hash(text.as_bytes()) == digest)
    {
        return msg["message_id"].as_i64().filter(|id| *id > 0);
    }
    None
}

pub(super) fn pending(job: &Job) -> bool {
    [&job.metadata, &job.translated_metadata]
        .into_iter()
        .flatten()
        .filter_map(|state| state.receipts.last())
        .any(|receipt| receipt.message_id.is_none())
}

pub(super) fn retry_original(job: &mut Job) {
    if let Some(delivery) = &mut job.metadata
        && delivery
            .receipts
            .last()
            .is_some_and(|r| r.message_id.is_none())
    {
        delivery.receipts.pop();
    }
}

pub(super) fn recover(job: &mut Job, msg: &Value, bot_id: i64) -> bool {
    let Some(receipt) = [&mut job.metadata, &mut job.translated_metadata]
        .into_iter()
        .flatten()
        .filter_map(|state| state.receipts.last_mut())
        .find(|receipt| receipt.message_id.is_none())
    else {
        return false;
    };
    receipt.message_id = proof(msg, bot_id, job.chat, job.topic, &receipt.digest);
    receipt.message_id.is_some()
}

fn state(job: &mut Job, translated: bool) -> &mut Option<DeliveryState> {
    if translated {
        &mut job.translated_metadata
    } else {
        &mut job.metadata
    }
}

impl Worker<'_> {
    pub(super) fn deliver_metadata(
        &self,
        job: &mut Job,
        path: &Path,
        meta: &Metadata,
        translated_episode: Option<(&Path, edition::Language)>,
    ) -> Result<()> {
        let translated = translated_episode.is_some();
        let mut heading = "Episode";
        let mut title = meta.title.as_str();
        let mut description = meta.description.as_deref();
        let translated_title;
        let translated_description;
        job.stage = if translated {
            "translated episode metadata"
        } else {
            "episode metadata"
        }
        .into();
        if let Some((ep, lang)) = translated_episode {
            self.progress
                .set("Translating episode title and description");
            let dir = ep.join("metadata-translations").join(lang.code());
            fs::create_dir_all(&dir)?;
            let mut hymt = edition::Hymt::default();
            translated_title = edition::translate_turn(&mut hymt, &dir, lang, title, false)?.text;
            translated_description = description
                .filter(|s| !s.trim().is_empty())
                .map(|s| edition::translate_turn(&mut hymt, &dir, lang, s, false).map(|tr| tr.text))
                .transpose()?;
            title = &translated_title;
            description = translated_description.as_deref();
            heading = "Translated episode";
        }
        let reference = || {
            store::hash(
                format!("{}\0{}\0{}\0{}", job.chat, job.url, job.epoch, job.update).as_bytes(),
            )[..12]
                .to_owned()
        };
        let new = DeliveryState {
            reference: reference(),
            receipts: Vec::new(),
        };
        let delivery = state(job, translated).get_or_insert(new);
        let text: Vec<_> = messages(heading, title, description, &delivery.reference).collect();
        ensure!(
            text.len() <= 1024,
            "episode metadata exceeds the job receipt limit"
        );
        let digests: Vec<_> = text
            .iter()
            .map(|part| store::hash(part.as_bytes()))
            .collect();
        ensure!(
            delivery.receipts.len() <= digests.len()
                && delivery
                    .receipts
                    .iter()
                    .zip(&digests)
                    .all(|(r, d)| &r.digest == d),
            "episode metadata changed during delivery; use /resend URL"
        );
        ensure!(
            delivery
                .receipts
                .last()
                .is_none_or(|r| r.message_id.is_some()),
            "Telegram metadata delivery outcome is unknown"
        );
        let delivered = delivery.receipts.len();
        for (part, digest) in text.iter().zip(digests).skip(delivered) {
            check_space(self.root, &self.cfg.telegram)?;
            state(job, translated)
                .as_mut()
                .unwrap()
                .receipts
                .push(Receipt {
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
                    state(job, translated).as_mut().unwrap().receipts.pop();
                    store::save(path, job)?;
                    return Err(e);
                }
                Err(e) => return Err(e),
            };
            let id = proof(&msg, self.bot_id, job.chat, job.topic, &digest)
                .context("Telegram metadata receipt did not prove delivery")?;
            state(job, translated)
                .as_mut()
                .unwrap()
                .receipts
                .last_mut()
                .unwrap()
                .message_id = Some(id);
            store::save(path, job)?;
        }
        if translated {
            job.translated_title = Some(title.chars().take(1024).collect());
        }
        Ok(())
    }
}
