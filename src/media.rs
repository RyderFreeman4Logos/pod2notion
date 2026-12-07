use crate::store::*;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs, path::Path, process::Command};

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Chapter {
    pub start_time: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_time: Option<f64>,
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Metadata {
    pub extractor_key: String,
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_stem: Option<String>,
    pub webpage_url: String,
    pub uploader: Option<String>,
    pub upload_date: Option<String>,
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chapters: Option<Vec<Chapter>>,
}
pub fn episode_key(extractor_key: &str, id: &str) -> String {
    let readable: String = format!("{extractor_key}-{id}")
        .chars()
        .take(90)
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!(
        "{readable}-{}",
        &hash(format!("{extractor_key}\0{id}").as_bytes())[..12]
    )
}
impl Metadata {
    pub fn filename(&self) -> String {
        self.output_stem
            .as_deref()
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 220
                    && !s.starts_with('.')
                    && !s.contains(['/', '\\'])
                    && !s.chars().any(char::is_control)
            })
            .map(str::to_owned)
            .unwrap_or_else(|| crate::filename::stem(&self.title, &self.id))
    }
    pub fn key(&self) -> String {
        episode_key(&self.extractor_key, &self.id)
    }
}
fn ytdlp(program: Option<&Path>) -> Command {
    let mut c = Command::new(program.unwrap_or(Path::new("yt-dlp")));
    c.env_remove("POD2NOTION_TELEGRAM_TOKEN");
    c.arg("--ignore-config");
    if program.is_none()
        && let Some(file) = std::env::var_os("POD2NOTION_YTDLP_CONFIG")
    {
        c.arg("--config-locations").arg(file);
    }
    c.args([
        "--no-playlist",
        "--abort-on-unavailable-fragments",
        "-f",
        "bestaudio/best",
    ]);
    c
}
pub fn discover(url: &str, program: Option<&Path>) -> Result<Metadata> {
    let fetch = crate::url_norm::canonicalize_url(url)?.fetch;
    let data: Value = serde_json::from_slice(
        &checked(ytdlp(program).args([
            "--dump-single-json",
            "--skip-download",
            "-o",
            crate::filename::TEMPLATE,
            "--",
            &fetch,
        ]))?
        .stdout,
    )?;
    ensure!(
        data["entries"].is_null() && data["is_live"] != true,
        "provide one finished episode"
    );
    let filename = data["requested_downloads"][0]["_filename"]
        .as_str()
        .and_then(|s| Path::new(s).file_stem())
        .and_then(|s| s.to_str())
        .map(str::to_owned);
    let mut meta: Metadata = serde_json::from_value(data)?;
    meta.output_stem = filename;
    meta.output_stem = Some(meta.filename());
    Ok(meta)
}

#[derive(Serialize, Deserialize)]
pub struct Audio {
    pub file: String,
    pub bytes: u64,
    pub duration: f64,
    pub hash: String,
}
pub(crate) const AUDIO_FORMAT_WHITELIST: &str =
    "mov,mp4,m4a,3gp,3g2,mj2,mp3,matroska,webm,ogg,flac,wav,aac,ac3,eac3,aiff,asf,ape,mpc,mpegts";

pub(crate) fn audio_input(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.args([
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        AUDIO_FORMAT_WHITELIST,
    ]);
    cmd
}

pub fn probe(path: &Path) -> Result<f64> {
    let mut cmd = audio_input("ffprobe");
    let out = checked(
        cmd.args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=index:format=duration",
            "-of",
            "json",
        ])
        .arg(path),
    )?;
    let v: Value = serde_json::from_slice(&out.stdout)?;
    ensure!(v["streams"][0]["index"].is_number(), "no audio stream");
    let d: f64 = v["format"]["duration"]
        .as_str()
        .context("media has no duration")?
        .parse()?;
    ensure!(d.is_finite() && d > 0., "invalid media duration");
    Ok(d)
}
impl Audio {
    pub(crate) fn path(&self, dir: &Path, restricted: bool) -> Result<std::path::PathBuf> {
        let leaf = self
            .file
            .strip_prefix("download/")
            .context("invalid cached download path")?;
        let (stem, ext) = leaf
            .rsplit_once('.')
            .context("invalid cached download extension")?;
        if stem != "source" {
            let meta: Metadata = read(&dir.join("metadata.json"))?;
            ensure!(stem == meta.filename(), "invalid cached download name");
        }
        ensure!(
            !ext.is_empty() && ext.bytes().all(|c| c.is_ascii_alphanumeric()),
            "invalid cached audio extension"
        );
        let parent = dir.join("download");
        if restricted && parent.exists() {
            ensure!(
                parent.canonicalize()?.starts_with(dir.canonicalize()?),
                "unexpected download directory"
            );
        }
        let path = dir.join(&self.file);
        if let Ok(meta) = fs::symlink_metadata(&path) {
            ensure!(meta.is_file(), "expected regular source audio");
        }
        Ok(path)
    }
}
pub fn download(
    dir: &Path,
    meta: &Metadata,
    limit: Option<u64>,
    program: Option<&Path>,
) -> Result<Audio> {
    let receipt = dir.join("audio.json");
    if receipt.exists() {
        let mut audio: Audio = read(&receipt)?;
        if audio.path(dir, limit.is_some())?.exists() {
            if limit.is_some() {
                audio.duration = probe(&dir.join(&audio.file))?;
            }
            ensure!(
                digest(&dir.join(&audio.file))? == audio.hash,
                "cached audio checksum mismatch"
            );
            return Ok(audio);
        }
    }
    ensure!(
        meta.extractor_key != "LocalAudio",
        "cached uploaded source is missing; supply the original audio file again"
    );
    let destination = dir.join("download");
    fs::create_dir_all(&destination)?;
    ensure!(
        limit.is_none() || destination.canonicalize()?.starts_with(dir.canonicalize()?),
        "unexpected download directory"
    );
    let staging = tempfile::tempdir_in(&destination)?;
    let mut cmd = ytdlp(program);
    if let Some(bytes) = limit {
        cmd.args(["--max-filesize", &bytes.to_string()]);
    }
    let out = checked(cmd.current_dir(staging.path()).args([
        "-x",
        "--audio-format",
        "best",
        "--no-simulate",
        "--print",
        "after_move:%(.{id,extractor_key,filepath})j",
        "-o",
        "source.%(ext)s",
        "--",
        &meta.webpage_url,
    ]))?;
    let info: Value = serde_json::from_slice(&out.stdout)?;
    ensure!(
        info["id"] == meta.id && info["extractor_key"] == meta.extractor_key,
        "source identity changed"
    );
    let file = Path::new(info["filepath"].as_str().context("missing file path")?)
        .file_name()
        .and_then(|s| s.to_str())
        .context("invalid file name")?;
    ensure!(
        file.strip_prefix("source.")
            .is_some_and(|ext| !ext.is_empty() && ext.bytes().all(|b| b.is_ascii_alphanumeric())),
        "unexpected download path"
    );
    let path = staging.path().join(file);
    let metadata = fs::symlink_metadata(&path)?;
    ensure!(metadata.is_file(), "expected regular downloaded audio");
    let bytes = metadata.len();
    ensure!(
        limit.is_none_or(|max| bytes <= max),
        "download exceeds remaining storage budget"
    );
    ensure!(bytes > 0, "empty download");
    let filename = format!("{}.{}", meta.filename(), &file["source.".len()..]);
    let audio = Audio {
        file: format!("download/{filename}"),
        bytes,
        duration: probe(&path)?,
        hash: digest(&path)?,
    };
    install_audio(dir, &path, audio)
}

/// Copy the upload before hashing or probing so later changes to the input cannot alter the cache.
pub(crate) fn import(root: &Path, input: &Path, limit: Option<u64>) -> Result<String> {
    use std::io::Read;
    ensure!(input.metadata()?.is_file(), "expected a regular audio file");
    fs::create_dir_all(root)?;
    let mut staged = tempfile::NamedTempFile::new_in(root.canonicalize()?)?;
    let mut input_file = fs::File::open(input)?;
    ensure!(
        input_file.metadata()?.is_file(),
        "expected a regular audio file"
    );
    let bytes = if let Some(limit) = limit {
        std::io::copy(&mut input_file.take(limit.saturating_add(1)), &mut staged)?
    } else {
        std::io::copy(&mut input_file, &mut staged)?
    };
    ensure!(
        bytes > 0 && limit.is_none_or(|limit| bytes <= limit),
        "empty or oversized audio input"
    );
    let hash = digest(staged.path())?;
    let title = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Uploaded audio")
        .to_owned();
    let ext = input
        .extension()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && s.len() <= 10 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
        .unwrap_or("bin")
        .to_ascii_lowercase();
    let mut meta = Metadata {
        extractor_key: "LocalAudio".into(),
        id: hash.clone(),
        title,
        output_stem: None,
        webpage_url: String::new(),
        uploader: None,
        upload_date: None,
        description: None,
        tags: None,
        duration: None,
        chapters: None,
    };
    let id = meta.key();
    let ep = root.join("episodes").join(&id);
    let _lock = lock(&ep)?;
    let metadata = ep.join("metadata.json");
    let receipt = ep.join("audio.json");
    let existing: Option<Audio> = receipt.try_exists()?.then(|| read(&receipt)).transpose()?;
    if let Some(audio) = &existing
        && audio.path(&ep, true)?.try_exists()?
    {
        ensure!(
            audio.hash == hash && digest(&audio.path(&ep, true)?)? == hash,
            "cached audio checksum mismatch"
        );
        return Ok(id);
    }
    if metadata.try_exists()? {
        meta = read(&metadata)?;
        ensure!(
            meta.id == hash && meta.extractor_key == "LocalAudio",
            "cached upload identity mismatch"
        );
    }
    let duration = probe(staged.path())?;
    meta.duration = Some(duration);
    if !metadata.try_exists()? {
        save(&metadata, &meta)?;
    }
    let file = existing.map_or_else(
        || format!("download/{}.{ext}", meta.filename()),
        |audio| audio.file,
    );
    fs::create_dir_all(ep.join("download"))?;
    let audio = Audio {
        file,
        bytes,
        duration,
        hash,
    };
    audio.path(&ep, true)?;
    install_audio(&ep, staged.path(), audio)?;
    Ok(id)
}

fn install_audio(dir: &Path, path: &Path, audio: Audio) -> Result<Audio> {
    let destination = dir.join("download");
    let receipt = dir.join("audio.json");
    if receipt.exists() {
        ensure!(
            read::<Audio>(&receipt)?.hash == audio.hash,
            "downloaded source differs from cached audio"
        );
    }
    let original = dir.join(&audio.file);
    // Recover a verified original left between publication and receipt creation.
    let installed = match fs::hard_link(path, &original) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            ensure!(
                fs::symlink_metadata(&original)?.is_file() && digest(&original)? == audio.hash,
                "existing original differs from download"
            );
            false
        }
        Err(e) => return Err(e.into()),
    };
    let commit = || -> Result<()> {
        fs::File::open(&original)?.sync_all()?;
        fs::File::open(&destination)?.sync_all()?;
        save(&receipt, &audio)
    };
    if let Err(e) = commit() {
        if installed
            && !read::<Audio>(&receipt).is_ok_and(|a| a.file == audio.file && a.hash == audio.hash)
        {
            fs::remove_file(&original)?;
        }
        return Err(e);
    }
    Ok(audio)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Part {
    pub start: f64,
    pub end: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<[f64; 2]>,
}
impl Part {
    pub fn source_time(&self, mut t: f64, end: bool) -> f64 {
        for &[a, b] in &self.kept {
            let length = b - a;
            if t < length || (end && t <= length) {
                return a + t;
            }
            t -= length;
        }
        self.kept
            .last()
            .map_or(self.start + t, |range| range[1] + t)
    }
}
pub fn provider_format(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|s| s.to_str()),
        Some(
            "aac"
                | "aif"
                | "aiff"
                | "flac"
                | "m4a"
                | "mp3"
                | "mp4"
                | "oga"
                | "ogg"
                | "opus"
                | "wav"
                | "webm"
                | "mkv"
        )
    )
}
pub fn verify_channels(source: &Path, channel_count: Option<u8>) -> Result<()> {
    let Some(channels) = channel_count else {
        return Ok(());
    };
    let output = checked(
        audio_input("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "a:0",
                "-show_entries",
                "stream=channels",
                "-of",
                "json",
            ])
            .arg(source),
    )?;
    let info: Value = serde_json::from_slice(&output.stdout)?;
    let measured = info["streams"][0]["channels"]
        .as_u64()
        .context("missing audio channel count")?;
    ensure!(
        measured == u64::from(channels),
        "expected {channels} isolated channels, found {measured}"
    );
    Ok(())
}

pub fn parts(audio: &Audio, source: &Path, vad: bool, channels: Option<u8>) -> Result<Vec<Part>> {
    let duration_limit = channels.map_or(54_000., |n| 53_999. / f64::from(n));
    let needs_split = audio.duration > duration_limit || audio.bytes >= 5_000_000_000;
    let removed = if vad {
        silences(source, audio.duration)?
    } else {
        Vec::new()
    };
    let count = if needs_split || !removed.is_empty() || !provider_format(source) {
        let out = checked(
            audio_input("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "a:0",
                    "-show_entries",
                    "stream=sample_rate,channels",
                    "-of",
                    "json",
                ])
                .arg(source),
        )?;
        let info: Value = serde_json::from_slice(&out.stdout)?;
        let stream = &info["streams"][0];
        let rate: f64 = stream["sample_rate"]
            .as_str()
            .context("sample rate")?
            .parse()?;
        let channels = stream["channels"].as_u64().context("audio channels")?;
        (audio.duration / duration_limit)
            .max(audio.bytes as f64 / 4_999_999_999.)
            .max(audio.duration * rate * channels as f64 * 4. / 2_500_000_000.)
            .ceil()
            .max(1.) as usize
    } else {
        1
    };
    let mut result = vec![];
    for i in 0..count {
        let start = audio.duration * i as f64 / count as f64;
        let end = audio.duration * (i + 1) as f64 / count as f64;
        let mut kept = vec![];
        let mut at = start;
        for &[a, b] in &removed {
            if b <= start || a >= end {
                continue;
            }
            if a > at {
                kept.push([at, a]);
            }
            at = b.min(end);
        }
        if at < end {
            kept.push([at, end]);
        }
        if kept.is_empty() {
            continue;
        }
        if kept == [[start, end]] {
            kept.clear();
        }
        result.push(Part { start, end, kept });
    }
    ensure!(!result.is_empty(), "no audio intervals");
    Ok(result)
}
// Silence must last eight seconds across all channels. Leave generous margins at both ends.
fn silences(source: &Path, duration: f64) -> Result<Vec<[f64; 2]>> {
    let out = checked(
        audio_input("ffmpeg")
            .args(["-nostdin", "-nostats", "-hide_banner", "-i"])
            .arg(source)
            .args([
                "-map",
                "0:a:0",
                "-af",
                "asetpts=PTS-STARTPTS,aformat=sample_fmts=flt,silencedetect=noise=-120dB:d=8",
                "-f",
                "null",
                "-",
            ]),
    )?;
    let mut start = None;
    let mut removed = vec![];
    for line in String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter(|s| s.starts_with("[silencedetect @"))
    {
        if let Some((_, time)) = line.split_once("silence_start: ") {
            start = Some(time.trim().parse::<f64>()?);
        }
        if let Some((_, time)) = line.split_once("silence_end: ")
            && let Some(a) = start.take()
        {
            let end = time
                .split_whitespace()
                .next()
                .context("silence end")?
                .parse::<f64>()?
                .min(duration);
            if end - a >= 8. && a >= 0. {
                removed.push([a + 1.5, end - 1.5]);
            }
        }
    }
    Ok(removed)
}
pub fn chunk(source: &Path, out: &Path, part: &Part) -> Result<()> {
    if part.kept.is_empty() {
        return slice(source, out, part.start, part.end);
    }
    let tmp = tempfile::tempdir_in(out.parent().context("part directory")?)?;
    let mut list = String::new();
    for (i, &[start, end]) in part.kept.iter().enumerate() {
        let file = format!("{i}.flac");
        let path = tmp.path().join(&file);
        slice(source, &path, start, end)?;
        ensure!(
            (probe(&path)? - (end - start)).abs() < 0.05,
            "trimmed audio duration mismatch"
        );
        list.push_str(&format!("file '{file}'\n"));
    }
    let manifest = tmp.path().join("list");
    fs::write(&manifest, list)?;
    checked(concat_input().arg(manifest).args(["-c:a", "flac"]).arg(out))?;
    Ok(())
}
fn concat_input() -> Command {
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-nostdin",
        "-v",
        "error",
        "-y",
        "-protocol_whitelist",
        "file",
        "-safe",
        "1",
        "-f",
        "concat",
        "-i",
    ]);
    cmd
}

fn slice(source: &Path, out: &Path, start: f64, end: f64) -> Result<()> {
    checked(
        audio_input("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-ss",
                &start.to_string(),
                "-i",
            ])
            .arg(source)
            .args([
                "-t",
                &(end - start).to_string(),
                "-map",
                "0:a:0",
                "-c:a",
                "flac",
                "-f",
                "flac",
            ])
            .arg(out),
    )?;
    if fs::metadata(out)?.len() >= 5_000_000_000 {
        bail!("lossless part exceeds the provider upload limit");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_media_input_arguments() {
        for tool in ["ffmpeg", "ffprobe"] {
            let command = audio_input(tool);
            let args: Vec<_> = command.get_args().map(|s| s.to_str().unwrap()).collect();
            assert_eq!(
                args,
                [
                    "-protocol_whitelist",
                    "file",
                    "-format_whitelist",
                    AUDIO_FORMAT_WHITELIST
                ]
            );
            assert!(
                AUDIO_FORMAT_WHITELIST
                    .split(',')
                    .all(|f| !matches!(f, "hls" | "concat"))
            );
        }
        let command = concat_input();
        let args: Vec<_> = command.get_args().map(|s| s.to_str().unwrap()).collect();
        assert!(args.ends_with(&[
            "-protocol_whitelist",
            "file",
            "-safe",
            "1",
            "-f",
            "concat",
            "-i"
        ]));
    }

    #[test]
    fn rejected_downloads_clean_only_their_staging_directory() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir()?;
        let episode = root.path().join("episode");
        let dir = episode.join("download");
        fs::create_dir_all(&dir)?;
        let fixture = root.path().join("tone.wav");
        checked(
            Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=duration=0.2",
                ])
                .arg(&fixture),
        )?;
        let program = root.path().join("download-fixture");
        fs::write(
            &program,
            r#"#!/bin/sh
set -eu
cp "${0%/*}/tone.wav" source.wav.part
test ! -f "${0%/*}/interrupted"
mv source.wav.part source.wav
echo '{"id":"1","extractor_key":"Fixture","filepath":"source.wav"}'
"#,
        )?;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700))?;
        let meta: Metadata = serde_json::from_value(serde_json::json!({
            "id":"1", "extractor_key":"Fixture", "title":"Tone", "webpage_url":"fixture"
        }))?;
        save(&episode.join("metadata.json"), &meta)?;
        let fetch = |cap| download(&episode, &meta, Some(cap), Some(&program));
        let interrupted = root.path().join("interrupted");
        fs::write(&interrupted, "")?;
        assert!(fetch(u64::MAX).is_err());
        fs::remove_file(interrupted)?;
        assert!(fetch(1).is_err());
        assert_eq!(fs::read_dir(&dir)?.count(), 0);
        let original = dir.join("Tone_1.wav");
        checked(
            Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=880:duration=0.2",
                ])
                .arg(&original),
        )?;
        let previous = digest(&original)?;
        assert!(fetch(u64::MAX).is_err());
        assert_eq!(digest(&original)?, previous);
        assert!(!episode.join("audio.json").exists());
        fs::rename(&original, root.path().join("alternate.wav"))?;
        let audio = fetch(u64::MAX)?;
        assert_eq!(audio.hash, digest(&fixture)?);
        fs::remove_file(&original)?;
        // A retry with different valid media must keep the previous receipt.
        fs::rename(root.path().join("alternate.wav"), &fixture)?;
        assert!(fetch(u64::MAX).is_err());
        assert_eq!(fs::read_dir(&dir)?.count(), 0);
        assert_eq!(read::<Audio>(&episode.join("audio.json"))?.hash, audio.hash);
        Ok(())
    }

    #[test]
    fn quiet_speech_survives_and_original_times_are_restored() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source.wav");
        // Quiet tone, nine seconds of silence, quiet tone, all in just one stereo channel.
        checked(
            Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "aevalsrc=0|if(between(t\\,1\\,10)\\,0\\,0.0001*sin(2*PI*440*t)):s=16000:d=11",
                    "-c:a",
                    "pcm_s24le",
                ])
                .arg(&source),
        )?;
        let audio = Audio {
            file: String::new(),
            bytes: source.metadata()?.len(),
            duration: probe(&source)?,
            hash: String::new(),
        };
        let plan = parts(&audio, &source, true, None)?;
        assert_eq!(plan.len(), 1);
        let p = &plan[0];
        assert_eq!(p.kept.len(), 2);
        assert!((p.kept[0][1] - 2.5).abs() < 0.01);
        assert!((p.kept[1][0] - 8.5).abs() < 0.01);
        let splice = p.kept[0][1];
        assert_eq!(p.source_time(splice, true), splice);
        assert_eq!(p.source_time(splice, false), p.kept[1][0]);
        let out = dir.path().join("input.flac");
        chunk(&source, &out, p)?;
        assert!((probe(&out)? - 5.).abs() < 0.01);
        Ok(())
    }

    #[test]
    fn metadata_chapters_deserialize_legacy_null_and_valid() -> Result<()> {
        let base = serde_json::json!({
            "extractor_key": "Youtube",
            "id": "abc123",
            "title": "Sample",
            "webpage_url": "https://www.youtube.com/watch?v=abc123",
            "uploader": "Host",
            "upload_date": "20261201",
            "description": "00:00 Ignored description timestamp"
        });
        let legacy: Metadata = serde_json::from_value(base.clone())?;
        assert_eq!(legacy.chapters, None);
        assert_eq!(legacy.duration, None);
        assert!(serde_json::to_value(&legacy)?.get("chapters").is_none());

        let mut with_null = base.clone();
        with_null["chapters"] = Value::Null;
        let null_chapters: Metadata = serde_json::from_value(with_null)?;
        assert_eq!(null_chapters.chapters, None);

        let mut with_chapters = base;
        with_chapters["duration"] = serde_json::json!(125.25);
        with_chapters["chapters"] = serde_json::json!([
            {"start_time": 0, "end_time": 42.5, "title": "Intro"},
            {"start_time": 42.5, "title": null}
        ]);
        let parsed: Metadata = serde_json::from_value(with_chapters)?;
        assert_eq!(
            parsed.chapters,
            Some(vec![
                Chapter {
                    start_time: 0.0,
                    end_time: Some(42.5),
                    title: Some("Intro".into()),
                },
                Chapter {
                    start_time: 42.5,
                    end_time: None,
                    title: None,
                },
            ])
        );
        let roundtrip: Metadata = serde_json::from_value(serde_json::to_value(&parsed)?)?;
        assert_eq!(roundtrip.chapters, parsed.chapters);
        assert_eq!(roundtrip.duration, Some(125.25));
        Ok(())
    }
}
