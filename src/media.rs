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
pub(crate) fn import(root: &Path, input: &Path) -> Result<String> {
    ensure!(input.metadata()?.is_file(), "expected a regular audio file");
    fs::create_dir_all(root)?;
    let mut staged = tempfile::NamedTempFile::new_in(root.canonicalize()?)?;
    let mut input_file = fs::File::open(input)?;
    ensure!(
        input_file.metadata()?.is_file(),
        "expected a regular audio file"
    );
    std::io::copy(&mut input_file, &mut staged)?;
    import_snapshot(root, staged.path(), input)
}

pub(crate) fn import_snapshot(root: &Path, staged: &Path, input: &Path) -> Result<String> {
    let meta = staged.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.len() > 0,
        "empty or invalid audio input"
    );
    let bytes = meta.len();
    let hash = digest(staged)?;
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
    let duration = probe(staged)?;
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
    install_audio(&ep, staged, audio)?;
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub samples: Option<PartSamples>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PartSamples {
    pub rate: u32,
    pub source_frames: u64,
    pub ranges: Vec<[u64; 2]>,
}

impl PartSamples {
    pub(crate) fn length(&self) -> u64 {
        self.ranges.iter().map(|[a, b]| b - a).sum()
    }
}

impl Part {
    pub(crate) fn duration(&self) -> f64 {
        if let Some(samples) = &self.samples {
            samples.length() as f64 / f64::from(samples.rate)
        } else if self.kept.is_empty() {
            self.end - self.start
        } else {
            self.kept.iter().map(|[a, b]| b - a).sum()
        }
    }

    pub fn source_time(&self, mut t: f64, end: bool) -> f64 {
        if let Some(samples) = &self.samples {
            let rate = f64::from(samples.rate);
            let position = t * rate;
            let rounded = position.round();
            let position =
                if (position - rounded).abs() <= 4. * f64::EPSILON * position.abs().max(1.) {
                    rounded
                } else {
                    position
                };
            let mut offset = 0;
            for &[a, b] in &samples.ranges {
                let next = offset + b - a;
                if position < next as f64 || (end && position <= next as f64) {
                    return (a as f64 + (position - offset as f64)) / rate;
                }
                offset = next;
            }
            if let Some([_, b]) = samples.ranges.last() {
                return (*b as f64 + (position - offset as f64)) / rate;
            }
        }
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

pub(crate) struct Stream {
    pub rate: u32,
    pub channels: u32,
    pub sample_format: String,
    pub channel_layout: Option<String>,
    flac_preserves_precision: bool,
}

pub(crate) fn stream(source: &Path) -> Result<Stream> {
    let out = checked(
        audio_input("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "a:0",
                "-show_entries",
                "stream=sample_rate,channels,sample_fmt,channel_layout,codec_name,bits_per_raw_sample",
                "-of",
                "json",
            ])
            .arg(source),
    )?;
    let info: Value = serde_json::from_slice(&out.stdout)?;
    let stream = &info["streams"][0];
    let rate: u32 = stream["sample_rate"]
        .as_str()
        .context("missing sample rate")?
        .parse()?;
    let channels = stream["channels"]
        .as_u64()
        .context("missing channel count")?;
    ensure!(
        rate > 0 && (1..=64).contains(&channels),
        "invalid source audio format"
    );
    let sample_format = stream["sample_fmt"]
        .as_str()
        .context("missing sample format")?;
    // FFmpeg's FLAC encoder stores at most 24 bits. A 24-bit PCM
    // decoder uses an s32 container, so the sample format alone is insufficient.
    let flac_preserves_precision = match sample_format {
        "u8" | "u8p" | "s16" | "s16p" => true,
        "s32" | "s32p" => {
            matches!(
                stream["codec_name"].as_str(),
                Some("pcm_s24le" | "pcm_s24be" | "flac" | "alac")
            ) && stream["bits_per_raw_sample"]
                .as_str()
                .and_then(|bits| bits.parse::<u32>().ok())
                .is_some_and(|bits| (1..=24).contains(&bits))
        }
        _ => false,
    };
    Ok(Stream {
        rate,
        channels: channels as u32,
        sample_format: sample_format.into(),
        channel_layout: stream["channel_layout"].as_str().map(str::to_owned),
        flac_preserves_precision,
    })
}

pub(crate) fn sample_count(source: &Path) -> Result<u64> {
    let out = checked(
        audio_input("ffmpeg")
            .args(["-nostdin", "-nostats", "-hide_banner", "-xerror", "-i"])
            .arg(source)
            .args([
                "-map",
                "0:a:0",
                "-af",
                "astats=measure_perchannel=none:measure_overall=Number_of_samples",
                "-f",
                "null",
                "-",
            ]),
    )?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    let n: u64 = stderr
        .lines()
        .find_map(|line| {
            line.strip_prefix("[Parsed_astats_")?
                .split_once("] Number of samples: ")
                .map(|(_, n)| n)
        })
        .context("missing decoded sample count")?
        .parse()?;
    ensure!(n > 0, "empty decoded source audio");
    Ok(n)
}

pub fn parts(audio: &Audio, source: &Path, vad: bool, channels: Option<u8>) -> Result<Vec<Part>> {
    let duration_limit = channels.map_or(54_000., |n| 53_999. / f64::from(n));
    let derivative =
        audio.duration > duration_limit || audio.bytes >= 5_000_000_000 || !provider_format(source);
    let unprocessed = || {
        vec![Part {
            start: 0.,
            end: audio.duration,
            kept: vec![],
            samples: None,
        }]
    };
    if !vad && !derivative {
        return Ok(unprocessed());
    }
    let format = stream(source);
    if !derivative
        && format
            .as_ref()
            .is_ok_and(|format| !format.flac_preserves_precision)
    {
        eprintln!(
            "VAD kept the original audio because FLAC would not preserve its decoded precision"
        );
        return Ok(unprocessed());
    }
    let analysis = if vad {
        format.as_ref().ok().and_then(|format| {
            let rate = u64::from(format.rate);
            match quiet_ranges(source, format, 0., 8 * rate, 3 * rate / 2) {
                Ok(result) => Some(result),
                Err(err) => {
                    eprintln!("VAD kept all audio because silence could not be verified: {err:#}");
                    None
                }
            }
        })
    } else {
        None
    };
    if !derivative
        && analysis
            .as_ref()
            .is_none_or(|(_, removed)| removed.is_empty())
    {
        return Ok(unprocessed());
    }
    let format = format?;
    let (total, removed) = match analysis {
        Some(analysis) => analysis,
        None => (sample_count(source)?, vec![]),
    };
    let rate = f64::from(format.rate);
    let seconds = total as f64 / rate;
    let count = (seconds / duration_limit)
        .max(audio.bytes as f64 / 4_999_999_999.)
        .max(total as f64 * f64::from(format.channels) * 4. / 2_500_000_000.)
        .ceil()
        .max(1.) as u64;
    let time = |n| n as f64 / rate;
    let mut parts = vec![];
    for i in 0..count {
        let boundary = |i| (u128::from(total) * u128::from(i) / u128::from(count)) as u64;
        let [start, end] = [boundary(i), boundary(i + 1)];
        let mut ranges = vec![];
        let mut at = start;
        for &[a, b] in &removed {
            if b <= start || a >= end {
                continue;
            }
            if a > at {
                ranges.push([at, a]);
            }
            at = b.min(end);
        }
        if at < end {
            ranges.push([at, end]);
        }
        if ranges.is_empty() {
            continue;
        }
        let kept = if ranges == [[start, end]] {
            vec![]
        } else {
            ranges.iter().map(|&[a, b]| [time(a), time(b)]).collect()
        };
        parts.push(Part {
            start: time(start),
            end: time(end),
            kept,
            samples: Some(PartSamples {
                rate: format.rate,
                source_frames: total,
                ranges,
            }),
        });
    }
    ensure!(!parts.is_empty(), "no audio intervals");
    Ok(parts)
}

// Scan decoded native samples in every channel without downmixing.
pub(crate) fn quiet_ranges(
    source: &Path,
    format: &Stream,
    peak: f64,
    minimum: u64,
    padding: u64,
) -> Result<(u64, Vec<[u64; 2]>)> {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = audio_input("ffmpeg")
        .args(["-nostdin", "-v", "error", "-xerror", "-i"])
        .arg(source)
        .args([
            "-map",
            "0:a:0",
            "-af",
            "asetpts=N/SR/TB",
            "-c:a",
            "pcm_f64le",
            "-f",
            "f64le",
            "pipe:1",
        ])
        .env_remove("POD2NOTION_TELEGRAM_TOKEN")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut pipe = child.stdout.take().context("missing decoded audio pipe")?;
    let analysis = (|| -> Result<_> {
        let frame = format.channels as usize * 8;
        let mut buffer = vec![0; frame * 4096];
        let mut pending = 0;
        let mut count = 0_u64;
        let mut silence_start = 0_u64;
        let mut heard_signal = false;
        let mut removed = vec![];
        let mut end_silence = |a, b| {
            if b - a >= minimum {
                removed.push([a + padding, b - padding]);
            }
        };
        loop {
            let n = pipe.read(&mut buffer[pending..])?;
            if n == 0 {
                break;
            }
            let bytes = pending + n;
            let complete = bytes - bytes % frame;
            for samples in buffer[..complete].chunks_exact(frame) {
                let mut quiet = true;
                for value in samples.as_chunks::<8>().0 {
                    let sample = f64::from_le_bytes(*value);
                    ensure!(sample.is_finite(), "nonfinite decoded sample");
                    quiet &= sample.abs() <= peak;
                }
                if !quiet {
                    end_silence(silence_start, count);
                    silence_start = count + 1;
                    heard_signal = true;
                }
                count += 1;
            }
            buffer.copy_within(complete..bytes, 0);
            pending = bytes - complete;
        }
        ensure!(pending == 0 && count > 0, "incomplete decoded audio frames");
        end_silence(silence_start, count);
        if !heard_signal {
            removed.clear();
        }
        Ok((count, removed))
    })();
    drop(pipe);
    ensure!(child.wait()?.success(), "source decode did not complete");
    analysis
}

pub fn chunk(source: &Path, out: &Path, part: &Part) -> Result<()> {
    if let Some(samples) = &part.samples {
        let temp = tempfile::tempdir_in(out.parent().context("part directory")?)?;
        let mut list = String::new();
        ensure!(!samples.ranges.is_empty(), "empty sample intervals");
        for (i, &range) in samples.ranges.iter().enumerate() {
            let name = format!("{i}.flac");
            let path = if samples.ranges.len() == 1 {
                out.to_owned()
            } else {
                temp.path().join(&name)
            };
            slice_samples(source, &path, range, "flac", "flac")?;
            list.push_str(&format!("file '{name}'\n"));
        }
        if samples.ranges.len() > 1 {
            let manifest = temp.path().join("list");
            fs::write(&manifest, list)?;
            checked(concat_input().arg(manifest).args(["-c:a", "flac"]).arg(out))?;
        }
        ensure!(
            sample_count(out)? == samples.length(),
            "trimmed audio sample count mismatch"
        );
        ensure!(
            fs::metadata(out)?.len() < 5_000_000_000,
            "lossless part exceeds the provider upload limit"
        );
        return Ok(());
    }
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

pub(crate) fn slice_samples(
    source: &Path,
    out: &Path,
    [start, end]: [u64; 2],
    codec: &str,
    container: &str,
) -> Result<()> {
    ensure!(start < end, "empty source sample interval");
    checked(
        audio_input("ffmpeg")
            .args(["-nostdin", "-v", "error", "-xerror", "-y", "-i"])
            .arg(source)
            .args([
                "-map",
                "0:a:0",
                "-map_metadata",
                "-1",
                "-map_chapters",
                "-1",
                "-filter:a",
                &format!("atrim=start_sample={start}:end_sample={end},asetpts=N/SR/TB"),
                "-c:a",
                codec,
                "-f",
                container,
            ])
            .arg(out),
    )?;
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
        let samples = p.samples.as_ref().context("sample-exact ASR part")?;
        assert_eq!(samples.rate, 16_000);
        assert_eq!(sample_count(&out)?, samples.length());
        assert_eq!(samples.ranges[0][0], 0);
        assert_eq!(samples.ranges[1][1], 176_000);
        let native = stream(&source)?;
        let (total, all) = quiet_ranges(&source, &native, 0., 8 * 16_000, 24_000)?;
        assert_eq!(total, 176_000);
        assert_eq!(all, [[samples.ranges[0][1], samples.ranges[1][0]]]);
        Ok(())
    }

    #[test]
    fn ultraquiet_antiphase_acknowledgement_vetoes_a_cut() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("quiet.wav");
        let speech = r"if(between(t\,8\,8.3)\,0.00000001*sin(2*PI*440*t)\,if(lt(t\,0.5)\,0.1*sin(2*PI*440*t)\,0))";
        checked(
            Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("aevalsrc={speech}|-({speech}):s=16000:d=16"),
                    "-c:a",
                    "pcm_f64le",
                ])
                .arg(&source),
        )?;
        let format = stream(&source)?;
        let (_, removed) = quiet_ranges(&source, &format, 0., 8 * 16_000, 24_000)?;
        assert!(
            removed
                .iter()
                .all(|&[a, b]| b <= 8 * 16_000 || a >= 83 * 1600)
        );
        let (_, old_threshold) = quiet_ranges(&source, &format, 0.000001, 8 * 16_000, 24_000)?;
        assert!(
            old_threshold
                .iter()
                .any(|&[a, b]| a <= 8 * 16_000 && b >= 83 * 1600)
        );
        Ok(())
    }

    #[test]
    fn optional_vad_preserves_float_audio_that_flac_would_round() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("precise.wav");
        checked(
            Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    r"aevalsrc=if(between(t\,1\,10)\,0\,0.00000001*sin(2*PI*440*t)):s=16000:d=11",
                    "-c:a",
                    "pcm_f32le",
                ])
                .arg(&source),
        )?;
        let format = stream(&source)?;
        let (frames, removed) = quiet_ranges(&source, &format, 0., 8 * 16_000, 24_000)?;
        assert!(!removed.is_empty());
        let flac = dir.path().join("roundtrip.flac");
        slice_samples(&source, &flac, [0, frames], "flac", "flac")?;
        assert_eq!(sample_count(&flac)?, frames);
        let decode = |path: &Path| -> Result<Vec<u8>> {
            Ok(checked(
                audio_input("ffmpeg")
                    .args(["-nostdin", "-v", "error", "-i"])
                    .arg(path)
                    .args(["-map", "0:a:0", "-f", "f64le", "pipe:1"]),
            )?
            .stdout)
        };
        assert_ne!(decode(&source)?, decode(&flac)?);
        let audio = Audio {
            file: String::new(),
            bytes: source.metadata()?.len(),
            duration: probe(&source)?,
            hash: digest(&source)?,
        };
        let planned = parts(&audio, &source, true, None)?;
        let [part] = planned.as_slice() else {
            panic!("expected one ASR part")
        };
        assert_eq!(part.duration(), audio.duration);
        assert!(part.samples.is_none());
        assert!(part.kept.is_empty());
        assert_eq!(digest(&source)?, audio.hash);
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
