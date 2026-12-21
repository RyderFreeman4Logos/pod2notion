//! Authorized document jobs share the episode queue and delivery receipts.
use super::{Job, Worker, check_space, storage_used, store};
use crate::{
    doc::{self, Options, Target},
    edition::{self, Hymt, Language},
    filename::component,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
};

const CLOUD_LIMIT: u64 = 20 * 1024 * 1024;
const CAPTION_HELP: &str =
    "Use orig-audio, translate, tr-audio or all, optionally followed by --to en or --to zh.";

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Output {
    OrigAudio,
    Translate,
    TranslatedAudio,
}

impl Output {
    fn select(self, options: &mut Options) {
        match self {
            Self::OrigAudio => options.orig_audio = true,
            Self::Translate => options.translate = true,
            Self::TranslatedAudio => {
                options.translate = true;
                options.translated_audio = true;
            }
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    pub(super) enabled: bool,
    full_delivery_chats: Vec<i64>,
    default_outputs: Vec<Output>,
    default_target: Target,
    max_document_bytes: u64,
    ocr_hosted: bool,
    orig_voice_zh: Option<String>,
    orig_voice_en: Option<String>,
    pub(super) local_file_root: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            full_delivery_chats: vec![],
            default_outputs: vec![Output::Translate, Output::TranslatedAudio],
            default_target: Target::Auto,
            max_document_bytes: CLOUD_LIMIT,
            ocr_hosted: false,
            orig_voice_zh: None,
            orig_voice_en: None,
            local_file_root: None,
        }
    }
}

impl Config {
    pub(crate) fn validate(&self, local: bool, transfer: bool) -> Result<()> {
        let limit = if local || transfer {
            crate::telegram::transfer::LARGE_LIMIT
        } else {
            CLOUD_LIMIT
        };
        ensure!(
            (1..=limit).contains(&self.max_document_bytes),
            "max_document_bytes outside document transport limit"
        );
        ensure!(
            !self.default_outputs.is_empty(),
            "configure at least one default document output"
        );
        ensure!(
            self.full_delivery_chats.iter().all(|&id| id < 0),
            "full_delivery_chats requires negative Telegram group IDs"
        );
        if let Some(root) = &self.local_file_root {
            ensure!(
                local
                    && root.is_absolute()
                    && root.is_dir()
                    && root.canonicalize()?.parent().is_some(),
                "local_file_root requires a dedicated absolute directory in local mode"
            );
        }
        for name in [&self.orig_voice_zh, &self.orig_voice_en]
            .into_iter()
            .flatten()
        {
            ensure!(
                !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
                "invalid document voice"
            );
        }
        Ok(())
    }

    fn options(
        &self,
        caption: &str,
        username: &str,
        chat: i64,
        forwarded: bool,
    ) -> Result<Option<Options>> {
        ensure!(caption.chars().count() <= 1024, "{CAPTION_HELP}");
        let full = self.full_delivery_chats.contains(&chat);
        let mut words = caption.split_whitespace();
        let forwarded_note = full
            && forwarded
            && !words
                .clone()
                .next()
                .is_some_and(|w| w.starts_with('/') || w.starts_with("--"));
        let mut options = Options::default();
        let mut target = None;
        while let Some(word) = words.next() {
            let token = if let Some(command) = word.strip_prefix('/') {
                if let Some((name, address)) = command.split_once('@') {
                    if address.is_empty() || !address.eq_ignore_ascii_case(username) {
                        return Ok(None);
                    }
                    name
                } else {
                    command
                }
            } else {
                word
            };
            match token.to_ascii_lowercase().as_str() {
                "orig-audio" | "原文音频" => Output::OrigAudio.select(&mut options),
                "translate" | "tr" | "译文" => Output::Translate.select(&mut options),
                "tr-audio" | "trans-audio" | "译文音频" => {
                    Output::TranslatedAudio.select(&mut options)
                }
                "all" | "全套" if full => options.all = true,
                "all" | "全套" => {
                    Output::OrigAudio.select(&mut options);
                    Output::TranslatedAudio.select(&mut options);
                }
                "zh" | "en" | "--to" => {
                    ensure!(target.is_none(), "{CAPTION_HELP}");
                    let value = if token.eq_ignore_ascii_case("--to") {
                        words.next().context(CAPTION_HELP)?
                    } else {
                        token
                    };
                    target = Some(match value.to_ascii_lowercase().as_str() {
                        "zh" => Target::Zh,
                        "en" => Target::En,
                        _ => bail!("{CAPTION_HELP}"),
                    });
                }
                _ if forwarded_note => {
                    // A forwarded title can start with a selector such as "All".
                    options = Options::default();
                    target = None;
                    break;
                }
                _ => bail!("{CAPTION_HELP}"),
            }
        }
        if !options.orig_audio && !options.translate {
            if full {
                options.all = true;
            } else {
                for output in &self.default_outputs {
                    output.select(&mut options);
                }
            }
        }
        Ok(Some(Options {
            to: target.unwrap_or(if options.all {
                Target::Auto
            } else {
                self.default_target
            }),
            ocr_hosted: self.ocr_hosted,
            orig_voice_zh: self.orig_voice_zh.clone(),
            orig_voice_en: self.orig_voice_en.clone(),
            ..options
        }))
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Document {
    file_id: String,
    unique_id: String,
    name: String,
    pub(super) size: Option<u64>,
    options: Options,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) delivery: Option<String>,
}

impl Document {
    pub(super) fn parse(
        msg: &Value,
        chat: i64,
        cfg: &crate::telegram::Config,
        bot: &str,
        delivery: &str,
    ) -> Result<Option<Self>> {
        let caption = msg["caption"].as_str().unwrap_or("");
        let Some(mut options) =
            cfg.doc
                .options(caption, bot, chat, msg["forward_origin"].is_object())?
        else {
            return Ok(None);
        };
        let file = &msg["document"];
        let raw = file["file_name"]
            .as_str()
            .context("Document requires a filename with a supported extension.")?;
        let leaf = Path::new(raw.rsplit(['/', '\\']).next().unwrap_or(""));
        ensure!(doc::supported(leaf), "Unsupported document extension.");
        let stem = leaf
            .file_stem()
            .and_then(|s| s.to_str())
            .context("Invalid document name.")?;
        let ext = leaf
            .extension()
            .and_then(|s| s.to_str())
            .context("Missing document extension.")?;
        let name = format!("{}.{}", component(stem), ext.to_ascii_lowercase());
        let id = |field: &str| {
            file[field]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 1024 && !s.chars().any(char::is_control))
                .context("Invalid Telegram document identifier.")
        };
        let size = file
            .get("file_size")
            .map(|v| v.as_u64().context("Invalid document size."))
            .transpose()?;
        ensure!(
            size.is_none_or(|n| (1..=cfg.doc.max_document_bytes).contains(&n)),
            "Document exceeds max_document_bytes or is empty."
        );
        options.local_tts = cfg.local_tts;
        options.volume.clone_from(&cfg.volume);
        Ok(Some(Self {
            file_id: id("file_id")?.into(),
            unique_id: id("file_unique_id")?.into(),
            name,
            size,
            options,
            delivery: Some(delivery.to_owned()),
        }))
    }

    // Telegram can renew file_id. Keep receipts scoped to the requester, topic and output package.
    pub(super) fn key(&self, user: i64, topic: Option<i64>) -> Result<String> {
        let digest = store::hash(&serde_json::to_vec(&(
            user,
            topic,
            &self.unique_id,
            &self.name,
            &self.options,
        ))?);
        Ok(format!("document:{digest}"))
    }
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
struct InputReceipt {
    bytes: u64,
    blake3: String,
}

impl InputReceipt {
    fn read_file(file: &Path, limit: u64, declared: Option<u64>) -> Result<Self> {
        let meta = fs::symlink_metadata(file)?;
        ensure!(
            meta.is_file()
                && (1..=limit).contains(&meta.len())
                && declared.is_none_or(|n| n == meta.len()),
            "incomplete or oversized document"
        );
        Ok(Self {
            bytes: meta.len(),
            blake3: store::digest(file)?,
        })
    }
}

impl Worker<'_> {
    fn document_input(&self, workspace: &Path, doc: &Document, job: &Job) -> Result<PathBuf> {
        let cfg = &self.cfg.telegram;
        let cap = cfg.doc.max_document_bytes;
        ensure!(
            doc.size.is_none_or(|n| (1..=cap).contains(&n)),
            "document exceeds current download limit"
        );
        let saved = workspace.join("input");
        let input = saved.join(&doc.name);
        let receipt_path = saved.join("receipt.json");
        let pinned: Option<InputReceipt> = if saved.try_exists()? {
            ensure!(
                saved.canonicalize()? == saved,
                "unexpected document input directory"
            );
            let receipt: InputReceipt = store::read(&receipt_path)?;
            ensure!(
                (1..=cap).contains(&receipt.bytes) && doc.size.is_none_or(|n| n == receipt.bytes),
                "saved document exceeds current limit or differs from declared size"
            );
            if input.try_exists()?
                && InputReceipt::read_file(&input, cap, doc.size).is_ok_and(|r| r == receipt)
            {
                return Ok(input);
            }
            Some(receipt)
        } else {
            None
        };

        // Only discard this job's unpublished staging directory after an interrupted transfer.
        let incoming = workspace.join("incoming");
        if incoming.try_exists()? {
            fs::remove_dir_all(&incoming)?;
        }
        let limit = cap.min(cfg.max_data_bytes.saturating_sub(storage_used(self.root)?));
        let expected_bytes = pinned.as_ref().map(|r| r.bytes).or(doc.size);
        ensure!(
            limit > 0 && expected_bytes.is_none_or(|n| n <= limit),
            "insufficient remaining storage for document download"
        );
        fs::create_dir(&incoming)?;
        let stage = tempfile::tempdir_in(&incoming)?;
        let candidate = self.bot.download_file(
            crate::telegram::download::Attachment {
                id: &doc.file_id,
                unique_id: &doc.unique_id,
                size: expected_bytes,
                chat: job.chat,
                message: job.message_id,
                sender: job.user,
            },
            stage.path(),
            &doc.name,
            limit,
            cfg.doc.local_file_root.as_deref(),
        )?;
        ensure!(
            candidate == stage.path().join(&doc.name),
            "unexpected document download destination"
        );
        let receipt = InputReceipt::read_file(&candidate, limit, doc.size)?;
        if let Some(old) = pinned {
            ensure!(
                receipt == old,
                "replacement document differs from saved checksum"
            );
            fs::rename(candidate, &input)?;
            fs::File::open(&saved)?.sync_all()?;
        } else {
            store::save(&stage.path().join("receipt.json"), &receipt)?;
            fs::rename(stage.path(), &saved)?;
        }
        drop(stage);
        fs::remove_dir(incoming)?;
        fs::File::open(workspace)?.sync_all()?;
        Ok(input)
    }

    pub(super) fn process_document(
        &self,
        path: &Path,
        job: &mut Job,
        doc: &Document,
    ) -> Result<()> {
        let cfg = &self.cfg.telegram;
        ensure!(cfg.doc.enabled, "document processing is disabled");
        ensure!(
            Path::new(&doc.name).file_name().and_then(|s| s.to_str()) == Some(doc.name.as_str())
                && doc::supported(Path::new(&doc.name)),
            "invalid saved document filename"
        );
        let key = path.file_stem().context("invalid document job path")?;
        let workspace = self.dir.with_file_name("documents").join(key);
        fs::create_dir_all(&workspace)?;
        ensure!(
            workspace.canonicalize()? == workspace,
            "unexpected document job directory"
        );
        let input = self.document_input(&workspace, doc, job)?;
        check_space(self.root, cfg)?;
        job.stage = "document processing".into();
        store::save(path, job)?;
        self.progress.set(&job.stage);
        let mut options = doc.options.clone();
        options.ocr_hosted &= cfg.doc.ocr_hosted;
        let output = workspace.join("exports");
        fs::create_dir_all(&output)?;
        ensure!(
            output.canonicalize()? == output,
            "unexpected document export directory"
        );
        doc::run(
            self.root,
            &input,
            &output,
            &options,
            doc.delivery.as_deref(),
            |stage| self.progress.set(stage),
            |kind, file, translated| {
                let (stem, label) = match translated {
                    Some((stem, label)) => (stem, Some(label)),
                    None => (
                        file.file_stem()
                            .and_then(|s| s.to_str())
                            .context("missing document export name")?,
                        None,
                    ),
                };
                job.filename = stem.to_owned();
                if label.is_some_and(|l| l.starts_with("zh."))
                    && job.translated_title.is_none()
                    && stem.chars().any(|ch| ch.is_ascii_alphabetic())
                {
                    // Documents have no translated episode metadata. Name both outputs once.
                    let title = edition::translate_turn(
                        &mut Hymt::default(),
                        &workspace,
                        Language::Zh,
                        stem,
                        false,
                    );
                    job.translated_title = Some(match title {
                        Ok(t) => t.text.chars().take(1024).collect(),
                        Err(_) => {
                            eprintln!(
                                "Document title translation unavailable; keeping the original name"
                            );
                            stem.to_owned()
                        }
                    });
                }
                self.deliver(
                    job,
                    path,
                    &output,
                    ("Document export", None),
                    (kind, file, label),
                )
            },
        )?;
        job.notice = Some("Completed.".into());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_receipt_detects_content_or_size_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("notes.md");
        fs::write(&file, "one")?;
        let receipt = InputReceipt::read_file(&file, 3, Some(3))?;
        assert!(InputReceipt::read_file(&file, 3, None)? == receipt);
        assert!(InputReceipt::read_file(&file, 2, None).is_err());
        fs::write(&file, "two")?;
        assert!(InputReceipt::read_file(&file, 3, Some(3))? != receipt);
        Ok(())
    }

    #[test]
    fn captions_select_outputs_and_target() -> Result<()> {
        let cfg = Config::default();
        let opts = |s| {
            cfg.options(s, "ExampleBot", -1, false)?
                .context("wrong bot")
        };
        let default = opts("")?;
        assert!(default.translate && default.translated_audio && !default.orig_audio);
        let original = opts("/ORIG-AUDIO@examplebot --to EN")?;
        assert!(original.orig_audio && !original.translate && !original.translated_audio);
        assert!(matches!(original.to, Target::En));
        let both = opts("原文音频 译文音频 zh")?;
        assert!(
            both.orig_audio
                && both.translate
                && both.translated_audio
                && matches!(both.to, Target::Zh)
        );
        assert!(cfg.options("/tr@other", "ExampleBot", -1, false)?.is_none());
        assert!(opts("translate --to").is_err());
        assert!(opts("unknown").is_err());
        Ok(())
    }

    #[test]
    fn only_configured_groups_accept_forwarded_titles() -> Result<()> {
        let mut cfg = Config {
            full_delivery_chats: vec![-7],
            ..Default::default()
        };
        let opts = |s| cfg.options(s, "Bot", -7, true)?.context("wrong bot");
        assert!(opts("All about maps")?.all);
        assert!(opts("English / 中文 -- notes")?.all);
        assert!(opts("全套")?.all);
        let en = opts("--to en")?;
        assert!(en.all && en.to == Target::En);
        assert!(opts("/tr --to typo").is_err());
        assert!(cfg.options("/all@other", "Bot", -7, true)?.is_none());
        assert!(cfg.options("title", "Bot", -7, false).is_err());
        assert!(cfg.options("title", "Bot", -8, true).is_err());
        cfg.full_delivery_chats.push(7);
        assert!(cfg.validate(false, false).is_err());
        Ok(())
    }
}
