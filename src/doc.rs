//! Content-keyed document conversion, translation, speech, and incremental delivery.
use crate::{Artifact, filename::component, store};
use anyhow::{Context, Result, bail, ensure};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Target {
    #[default]
    Auto,
    Zh,
    En,
}

#[derive(Args, Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Options {
    /// Synthesize the source document.
    #[arg(long)]
    pub orig_audio: bool,
    /// Export translated Markdown.
    #[arg(long)]
    pub translate: bool,
    /// Synthesize and export the translation.
    #[arg(long)]
    pub translated_audio: bool,
    /// Export both audio files and the translation.
    #[arg(long)]
    pub all: bool,
    /// Translation target. Auto translates Chinese to English and other prose to Chinese.
    #[arg(long, value_enum, default_value = "auto")]
    pub to: Target,
    /// Voice for a single audio output.
    #[arg(long)]
    pub voice: Option<String>,
    /// Voice for original audio.
    #[arg(long)]
    pub orig_voice: Option<String>,
    /// Voice for translated audio.
    #[arg(long)]
    pub trans_voice: Option<String>,
    /// Use the local single-voice backend.
    #[arg(long)]
    pub local_tts: bool,
    /// Nonnegative local TTS gain, with up to two decimal places.
    #[arg(long, requires = "local_tts")]
    pub volume: Option<String>,
    /// Permit anydoc to send a document requiring OCR to its hosted OCR service.
    #[arg(long)]
    pub ocr_hosted: bool,
    /// Repeat normalization.
    #[arg(long)]
    pub reconvert: bool,
    /// Repeat translation and bypass hymt caches.
    #[arg(long)]
    pub retranslate: bool,
    /// Repeat synthesis for requested audio.
    #[arg(long)]
    pub resynthesize: bool,
    #[arg(skip)]
    pub orig_voice_zh: Option<String>,
    #[arg(skip)]
    pub orig_voice_en: Option<String>,
}

fn extension(file: &Path) -> String {
    file.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

pub fn supported(file: &Path) -> bool {
    matches!(
        extension(file).as_str(),
        "md" | "markdown"
            | "txt"
            | "docx"
            | "doc"
            | "docm"
            | "pdf"
            | "pptx"
            | "ppt"
            | "pptm"
            | "pps"
            | "ppsx"
            | "ppsm"
            | "xlsx"
            | "xls"
            | "xlsm"
            | "xlsb"
            | "odt"
            | "ods"
            | "odp"
            | "rtf"
            | "epub"
            | "csv"
    )
}

fn chinese(text: &str) -> bool {
    let mut lines = text.trim_start_matches('\u{feff}').lines();
    let mut front = lines.clone();
    if front.next().is_some_and(|l| l.trim_end() == "---")
        && front.any(|l| matches!(l.trim_end(), "---" | "..."))
    {
        lines = front;
    }
    let mut fence = None;
    let (mut cjk, mut total) = (0u64, 0u64);
    for line in lines {
        let mut body = line.trim_start();
        while let Some(quoted) = body.strip_prefix('>') {
            body = quoted.trim_start();
        }
        if let Some(&marker @ (b'`' | b'~')) = body.as_bytes().first() {
            let n = body.bytes().take_while(|&c| c == marker).count();
            if let Some((open, len)) = fence {
                if marker == open && n >= len && body[n..].trim().is_empty() {
                    fence = None;
                }
                continue;
            }
            if n >= 3 {
                fence = Some((marker, n));
                continue;
            }
        }
        if fence.is_some() {
            continue;
        }
        for c in body.chars().filter(|c| !c.is_whitespace()) {
            total += 1;
            // hymt counts CJK scalars among non-whitespace prose at a 60% threshold.
            cjk += u64::from(matches!(c as u32,
                0x1100..=0x11ff | 0x2e80..=0x4dbf | 0x4e00..=0x9fff |
                0xa960..=0xa97f | 0xac00..=0xd7ff | 0xf900..=0xfaff |
                0xfe10..=0xfe1f | 0xfe30..=0xfe4f | 0xff00..=0xffef |
                0x16fe0..=0x16fff | 0x1aff0..=0x1b2ff | 0x1f200..=0x1f2ff |
                0x20000..=0x2a6df | 0x2a700..=0x2ee5f | 0x2f800..=0x2fa1f | 0x30000..=0x3347f));
        }
    }
    cjk * 5 > total * 3
}

/// anydoc exit 3. Safe to identify in a delivery callback without forwarding child diagnostics.
#[derive(Debug)]
pub(crate) struct OcrRequired;

impl std::fmt::Display for OcrRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PDF requires OCR. Use --ocr-hosted to permit hosted processing.")
    }
}

impl std::error::Error for OcrRequired {}

fn invoke(cmd: &mut Command) -> Result<()> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    let status = cmd
        .env_remove("POD2NOTION_TELEGRAM_TOKEN")
        .env_remove("ELEVENLABS_API_KEY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| format!("starting {name}; check that {name} is installed and on PATH"))?;
    check_status(&name, status)
}

fn check_status(name: &str, status: ExitStatus) -> Result<()> {
    if name == "anydoc" && status.code() == Some(3) {
        bail!(OcrRequired);
    }
    ensure!(status.success(), "{name} failed ({status})");
    Ok(())
}

struct Cached {
    path: PathBuf,
    sum: String,
    hymt_version: Option<String>,
}

// A receipt selects one immutable blob. A failed forced run leaves the previous receipt usable.
fn stage(
    dir: &Path,
    ext: &str,
    force: bool,
    produce: impl FnOnce(&Path) -> Result<Option<String>>,
) -> Result<Cached> {
    fs::create_dir_all(dir)?;
    let receipt = dir.join("current.json");
    if !force && receipt.try_exists()? {
        let sum: String = store::read(&receipt)?;
        ensure!(
            sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid document stage checksum"
        );
        let path = dir.join(format!("{sum}.{ext}"));
        ensure!(
            fs::symlink_metadata(&path)?.is_file() && store::digest(&path)? == sum,
            "damaged document cache in {}",
            dir.display()
        );
        let hymt_version =
            store::read(&dir.join(format!("{sum}.hymt-version.json"))).unwrap_or(None);
        return Ok(Cached {
            path,
            sum,
            hymt_version,
        });
    }
    let tmp = tempfile::tempdir_in(dir)?;
    let out = tmp.path().join(format!("output.{ext}"));
    let hymt_version = produce(&out)?;
    let meta = fs::symlink_metadata(&out).context("stage did not produce its output")?;
    ensure!(
        meta.is_file() && meta.len() > 0,
        "stage returned an empty or nonregular file"
    );
    if ext == "md" {
        ensure!(
            !fs::read_to_string(&out)
                .context("expected UTF-8 document")?
                .trim()
                .is_empty(),
            "document contains no text"
        );
    }
    File::open(&out)?.sync_all()?;
    let sum = store::digest(&out)?;
    let path = dir.join(format!("{sum}.{ext}"));
    fs::rename(&out, &path)?;
    File::open(dir)?.sync_all()?;
    let version_path = dir.join(format!("{sum}.hymt-version.json"));
    if hymt_version.is_some() || version_path.try_exists()? {
        store::save(&version_path, &hymt_version)?;
    }
    store::save(&receipt, &sum)?;
    Ok(Cached {
        path,
        sum,
        hymt_version,
    })
}

fn export(blob: &Cached, dest: &Path, source: &fs::Metadata) -> Result<()> {
    if let Ok(existing) = fs::metadata(dest) {
        ensure!(
            (existing.dev(), existing.ino()) != (source.dev(), source.ino()),
            "export would overwrite the input document"
        );
        if fs::symlink_metadata(dest)?.is_file() && store::digest(dest)? == blob.sum {
            return Ok(());
        }
    }
    let parent = dest.parent().context("export directory")?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    io::copy(&mut File::open(&blob.path)?, tmp.as_file_mut())?;
    tmp.as_file().sync_all()?;
    tmp.persist(dest)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

fn synthesize(
    cache: &Path,
    input: &Cached,
    voice: &str,
    options: &Options,
) -> Result<(Cached, String)> {
    let key = store::hash(&serde_json::to_vec(&(
        &input.sum,
        voice,
        options.local_tts,
        &options.volume,
    ))?);
    let audio = stage(
        &cache.join("audio").join(&key),
        "mp3",
        options.resynthesize,
        |out| {
            let mut cmd = Command::new("md2audio");
            cmd.args(["synth", "--voice", voice, "-o"]).arg(out);
            if options.local_tts {
                cmd.arg("--local-tts");
            }
            if let Some(volume) = &options.volume {
                cmd.arg("--volume").arg(volume);
            }
            invoke(cmd.arg(&input.path)).map(|()| None)
        },
    )?;
    Ok((audio, key))
}

fn voice<'a>(options: &'a Options, lang: &str, original: bool) -> Result<&'a str> {
    let specific = if original {
        &options.orig_voice
    } else {
        &options.trans_voice
    };
    if let Some(name) = specific.as_deref().or(options.voice.as_deref()) {
        ensure!(!name.trim().is_empty(), "empty document voice");
        if options.local_tts {
            ensure!(
                name.bytes().all(|b| b == b'0'),
                "the default local TTS model (melo) supports only voice ID 0"
            );
            return Ok("0");
        }
        return Ok(name);
    }
    if options.local_tts {
        return Ok("0");
    }
    let (configured, catalog) = if lang == "zh" {
        (&options.orig_voice_zh, include_str!("../voices/zh.txt"))
    } else {
        (&options.orig_voice_en, include_str!("../voices/en.txt"))
    };
    if original && let Some(name) = configured {
        ensure!(!name.trim().is_empty(), "empty configured document voice");
        return Ok(name);
    }
    catalog.lines().next().context("empty voice catalog")
}

/// Materialize each requested export before invoking its callback under the document lock.
pub fn run(
    root: &Path,
    file: &Path,
    output_dir: &Path,
    options: &Options,
    progress: impl Fn(&str),
    mut ready: impl FnMut(Artifact, &Path, Option<(&str, &str)>) -> Result<()>,
) -> Result<()> {
    ensure!(supported(file), "unsupported document extension");
    let source_meta = fs::metadata(file)?;
    ensure!(source_meta.is_file(), "expected a regular document");
    let orig = options.all || options.orig_audio;
    let speech = options.all || options.translated_audio || (!orig && !options.translate);
    let translate = speech || options.translate;
    ensure!(
        options.voice.is_none() || orig != speech,
        "--voice requires exactly one audio output; use --orig-voice or --trans-voice"
    );
    crate::edition::Edition::validate_volume(options.local_tts, options.volume.as_deref())?;
    let name = file.file_name().context("document name")?.to_string_lossy();
    let stem = component(&file.file_stem().context("document stem")?.to_string_lossy());
    let ext = extension(file);
    let sum = store::digest(file)?;
    let cache = root.join("docs").join(&sum);
    let _lock = store::lock(&cache)?;
    let cache = cache.canonicalize()?;
    let metadata = cache.join("source.json");
    if !metadata.try_exists()? {
        store::save(
            &metadata,
            &serde_json::json!({"name": name, "blake3": sum, "bytes": source_meta.len()}),
        )?;
    }
    let plain = matches!(ext.as_str(), "md" | "markdown" | "txt");
    progress("Reading document");
    let normalized = stage(
        &cache
            .join("normalized")
            .join(if plain { "text" } else { &ext }),
        "md",
        options.reconvert,
        |out| {
            // Bind the converter's actual input to the document key even if the caller edits the file.
            let snapshot = out.with_file_name(format!("input.{ext}"));
            fs::copy(file, &snapshot)?;
            ensure!(
                store::digest(&snapshot)? == sum,
                "document changed while reading"
            );
            if plain {
                fs::rename(snapshot, out)?;
            } else {
                let mut cmd = Command::new("anydoc");
                cmd.arg(snapshot).arg("-o").arg(out);
                if options.ocr_hosted {
                    cmd.args(["--ocr", "hosted"]);
                }
                invoke(&mut cmd)?;
            }
            Ok(None)
        },
    )?;
    let source_lang = if chinese(&fs::read_to_string(&normalized.path)?) {
        "zh"
    } else {
        "en"
    };
    let target = match options.to {
        Target::Auto if source_lang == "zh" => "en",
        Target::Auto | Target::Zh => "zh",
        Target::En => "en",
    };
    let translated_voice = speech.then(|| voice(options, target, false)).transpose()?;
    let output_dir = if output_dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        output_dir
    };
    fs::create_dir_all(output_dir)?;
    let mut deliver = |kind, blob: &Cached, label: Option<&str>, ext: &str| -> Result<()> {
        let name = match label {
            Some(label) => {
                let suffix = crate::filename::translation_suffix(label, "", &format!(".{ext}"));
                crate::filename::translated(&stem, &suffix)
            }
            None => format!("{stem}.original.{ext}"),
        };
        let dest = output_dir.join(name);
        export(blob, &dest, &source_meta)?;
        ready(kind, &dest, label.map(|label| (stem.as_str(), label)))
    };
    if orig {
        progress("Synthesizing original audio");
        let (audio, _) = synthesize(
            &cache,
            &normalized,
            voice(options, source_lang, true)?,
            options,
        )?;
        deliver(Artifact::OriginalAudio, &audio, None, "mp3")?;
    }
    if translate {
        progress("Translating document");
        let translated = stage(
            &cache.join("translation").join(target).join(&normalized.sum),
            "md",
            options.retranslate,
            |out| {
                let (mut cmd, executable) = crate::edition::Hymt::command();
                cmd.args([
                    "translate-doc",
                    "--yes",
                    "--no-stream",
                    "--concurrency",
                    "1",
                    "-l",
                    target,
                    "--output",
                ])
                .arg(out);
                if options.retranslate {
                    cmd.arg("--no-cache");
                }
                invoke(cmd.arg(&normalized.path))?;
                let md = fs::read_to_string(out)?;
                ensure!(!md.lines().any(|s| s == "Translation incomplete. Untranslated original paragraphs were retained unchanged. Body line numbers below exclude this notice."), "hymt returned an incomplete translation");
                Ok(crate::edition::Hymt::default().version(executable))
            },
        )?;
        let identity = store::hash(&serde_json::to_vec(&(
            &sum,
            &normalized.sum,
            &translated.sum,
        ))?);
        let hymt = crate::edition::hymt_label(translated.hymt_version.as_deref());
        let label = format!("{target}.{hymt}-{}", &identity[..12]);
        deliver(Artifact::Translation, &translated, Some(&label), "md")?;
        if let Some(voice) = translated_voice {
            progress("Synthesizing translated audio");
            let (audio, key) = synthesize(&cache, &translated, voice, options)?;
            let identity = store::hash(&serde_json::to_vec(&(key, &audio.sum))?);
            let label = format!("{label}.audio-{}", &identity[..12]);
            deliver(Artifact::Speech, &audio, Some(&label), "mp3")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn only_anydoc_exit_three_identifies_ocr() {
        for (tool, code, needs_ocr) in [
            ("anydoc", 3, true),
            ("anydoc", 1, false),
            ("hymt", 3, false),
            ("md2audio", 3, false),
        ] {
            let err = check_status(tool, ExitStatus::from_raw(code << 8)).unwrap_err();
            assert_eq!(err.context("document stage").is::<OcrRequired>(), needs_ocr);
        }
    }
}
