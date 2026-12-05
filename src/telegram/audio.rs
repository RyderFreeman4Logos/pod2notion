//! Prepare and verify playable delivery files without writing to the input artifact.
use crate::media::audio_input;
use crate::store::{checked, digest, hash, lock, read, save};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Codec {
    Aac,
    Mp3,
}
impl Codec {
    fn ext(self) -> &'static str {
        match self {
            Self::Aac => "m4a",
            Self::Mp3 => "mp3",
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Policy {
    auto_compress: bool,
    target_size_ratio: f64,
    codec: Codec,
    mono: bool,
    min_mono_kbps: u32,
    min_stereo_kbps: u32,
    max_kbps: u32,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            auto_compress: true,
            target_size_ratio: 0.98,
            codec: Codec::Aac,
            mono: false,
            min_mono_kbps: 32,
            min_stereo_kbps: 64,
            max_kbps: 192,
        }
    }
}

impl Policy {
    pub(super) fn validate(&self) -> Result<()> {
        let floor = if self.mono {
            self.min_mono_kbps
        } else {
            self.min_stereo_kbps
        };
        ensure!(
            (0.5..=1.).contains(&self.target_size_ratio)
                && self.min_mono_kbps > 0
                && (self.mono || self.min_stereo_kbps >= self.min_mono_kbps)
                && (floor..=512).contains(&self.max_kbps),
            "invalid audio delivery policy"
        );
        Ok(())
    }
}

struct Stream {
    duration: f64,
    channels: u64,
    bitrate: f64,
    copy_rate: f64,
    copy: Option<Codec>,
    playable: bool,
}
fn inspect(file: &Path) -> Result<Stream> {
    let out = checked(
        audio_input("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name,channels,bit_rate,duration:format=format_name,duration",
                "-of",
                "json",
            ])
            .arg(file),
    )?;
    let info: Value = serde_json::from_slice(&out.stdout)?;
    let streams = info["streams"]
        .as_array()
        .context("missing media streams")?;
    let stream = streams
        .iter()
        .find(|s| s["codec_type"] == "audio")
        .context("missing audio stream")?;
    let single = streams.len() == 1;
    let number = |v: &Value| {
        v.as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.)
    };
    let copy = match stream["codec_name"].as_str() {
        Some("aac") => Some(Codec::Aac),
        Some("mp3") => Some(Codec::Mp3),
        _ => None,
    };
    let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("");
    let fmt = info["format"]["format_name"].as_str().unwrap_or("");
    let playable = match copy {
        Some(Codec::Aac) => ext.eq_ignore_ascii_case("m4a") && fmt.split(',').any(|s| s == "m4a"),
        Some(Codec::Mp3) => ext.eq_ignore_ascii_case("mp3") && fmt == "mp3",
        None => false,
    };
    let mut duration = number(&stream["duration"]);
    let mut bitrate = number(&stream["bit_rate"]);
    // Container size and duration include other tracks. Measure only the mapped packets.
    let mut payload_bytes = None;
    if (!single || (copy.is_some() && !playable)) && (bitrate.is_none() || duration.is_none()) {
        let (bytes, seconds) = audio_packets(file)?;
        duration = duration.or(seconds);
        payload_bytes = Some(bytes);
    }
    let duration = duration
        .or_else(|| number(&info["format"]["duration"]))
        .context("missing audio duration")?;
    if let Some(bytes) = payload_bytes {
        bitrate = Some(8. * bytes as f64 / duration);
    }
    let channels = stream["channels"]
        .as_u64()
        .filter(|n| *n > 0)
        .context("missing audio channels")?;
    Ok(Stream {
        duration,
        channels,
        copy,
        playable: playable && single,
        bitrate: bitrate.unwrap_or(f64::INFINITY),
        copy_rate: bitrate.unwrap_or(8. * file.metadata()?.len() as f64 / duration),
    })
}

fn audio_packets(file: &Path) -> Result<(u64, Option<f64>)> {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    let mut child = audio_input("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_packets",
            "-show_entries",
            "packet=size,pts_time,duration_time",
            "-of",
            "compact=p=0",
        ])
        .arg(file)
        .env_remove("POD2NOTION_TELEGRAM_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut bytes = 0u64;
    let mut first = None;
    let mut end = None;
    let result = (|| -> Result<()> {
        for line in BufReader::new(child.stdout.take().context("missing ffprobe output")?).lines() {
            let line = line?;
            let field = |key: &str| line.split('|').find_map(|s| s.strip_prefix(key));
            if let Some(size) = field("size=") {
                bytes = bytes
                    .checked_add(size.parse()?)
                    .context("audio size overflow")?;
                if let Some(t) = field("pts_time=").and_then(|v| v.parse::<f64>().ok()) {
                    first.get_or_insert(t);
                    end = Some(
                        t + field("duration_time=")
                            .and_then(|v| v.parse::<f64>().ok())
                            .unwrap_or(0.),
                    );
                }
            }
        }
        Ok(())
    })();
    let status = child.wait()?;
    result?;
    ensure!(
        status.success() && bytes > 0,
        "could not measure audio packets"
    );
    let seconds = first.zip(end).map(|(first, end)| end - first);
    Ok((bytes, seconds.filter(|s| s.is_finite() && *s > 0.)))
}

fn ffmpeg(source: &Path) -> Command {
    let mut c = audio_input("ffmpeg");
    c.args(["-nostdin", "-v", "error", "-xerror", "-i"])
        .arg(source)
        .args(["-map", "0:a:0", "-vn", "-sn", "-dn"]);
    c
}
fn decode(file: &Path) -> Result<()> {
    checked(ffmpeg(file).args(["-f", "null", "-"])).context("decoding delivery audio")?;
    Ok(())
}

// The segment muxer partitions one continuous packet stream, including its final packet.
fn convert(
    source: &Path,
    dir: &Path,
    codec: Codec,
    encode: Option<(f64, u64)>,
    seconds: Option<f64>,
) -> Result<Vec<PathBuf>> {
    let mut cmd = ffmpeg(source);
    if let Some((rate, channels)) = encode {
        match codec {
            Codec::Aac => cmd.args(["-c:a", "aac", "-profile:a", "aac_low"]),
            Codec::Mp3 => cmd.args(["-c:a", "libmp3lame"]),
        };
        cmd.args(["-b:a", &format!("{rate:.0}"), "-ac", &channels.to_string()]);
    } else {
        cmd.args(["-c:a", "copy"]);
    }
    let ext = codec.ext();
    if let Some(seconds) = seconds {
        cmd.args([
            "-f",
            "segment",
            "-segment_time",
            &format!("{seconds:.6}"),
            "-reset_timestamps",
            "1",
        ]);
        cmd.arg(dir.join(format!("part-%04d.{ext}")));
    } else {
        cmd.arg(dir.join(format!("part-0000.{ext}")));
    }
    checked(&mut cmd)?;
    let mut paths = fs::read_dir(dir)?
        .map(|e| Ok(e?.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    paths.sort();
    ensure!(
        !paths.is_empty() && paths.len() <= 512,
        "delivery needs more than 512 parts or has no output"
    );
    Ok(paths)
}

#[derive(Deserialize, Serialize)]
struct Manifest {
    ext: String,
    hashes: Vec<String>,
}
fn cached(dir: &Path, budget: u64) -> Result<Vec<PathBuf>> {
    let m: Manifest = read(&dir.join("manifest.json"))?;
    ensure!(
        matches!(m.ext.as_str(), "m4a" | "mp3") && (1..=512).contains(&m.hashes.len()),
        "invalid delivery manifest"
    );
    m.hashes
        .iter()
        .enumerate()
        .map(|(i, sum)| {
            let p = dir.join(format!("part-{i:04}.{}", m.ext));
            ensure!(
                fs::symlink_metadata(&p)?.is_file()
                    && (1..=budget).contains(&p.metadata()?.len())
                    && digest(&p)? == *sum,
                "damaged delivery cache"
            );
            Ok(p)
        })
        .collect()
}

fn verify(paths: &[PathBuf], duration: f64, budget: u64) -> Result<()> {
    let mut total = 0.;
    for path in paths {
        let s = inspect(path)?;
        ensure!(
            s.playable && (1..=budget).contains(&path.metadata()?.len()),
            "invalid delivery part"
        );
        decode(path)?;
        total += s.duration;
    }
    ensure!(
        (total - duration).abs() <= 0.15 + 0.08 * paths.len() as f64,
        "delivery duration mismatch ({total} vs {duration})"
    );
    Ok(())
}

fn publish(
    paths: &[PathBuf],
    staging: tempfile::TempDir,
    dir: &Path,
    budget: u64,
    max_new_bytes: u64,
) -> Result<Vec<PathBuf>> {
    let mut hashes = Vec::new();
    for path in paths {
        hashes.push(digest(path)?);
        fs::File::open(path)?.sync_all()?;
    }
    let ext = paths[0]
        .extension()
        .and_then(|e| e.to_str())
        .context("delivery extension")?
        .to_owned();
    save(
        &staging.path().join("manifest.json"),
        &Manifest { ext, hashes },
    )?;
    let mut bytes = 0u64;
    for file in fs::read_dir(staging.path())? {
        bytes = bytes.saturating_add(file?.metadata()?.len());
    }
    ensure!(
        bytes <= max_new_bytes,
        "delivery cache exceeds remaining storage budget"
    );
    fs::rename(staging.path(), dir)?;
    fs::File::open(dir.parent().context("delivery cache parent")?)?.sync_all()?;
    cached(dir, budget)
}

pub(super) fn prepare(
    root: &Path,
    source: &Path,
    budget: u64,
    policy: &Policy,
    max_new_bytes: u64,
) -> Result<Vec<PathBuf>> {
    policy.validate()?;
    let source = source.canonicalize()?;
    ensure!(source.is_file(), "expected an audio file");
    let size = source.metadata()?.len();
    let key = hash(&serde_json::to_vec(&(
        "telegram-audio-v2",
        digest(&source)?,
        budget,
        policy,
    ))?);
    let entry = root.join(key);
    let _lock = lock(&entry)?;
    for item in fs::read_dir(&entry)? {
        let item = item?;
        if item.file_name() == ".lock" || item.file_name() == "files" {
            continue;
        }
        if item.file_type()?.is_dir() {
            fs::remove_dir_all(item.path())?;
        } else {
            fs::remove_file(item.path())?;
        }
    }
    let files = entry.join("files");
    if files.exists() {
        return cached(&files, budget);
    }
    let stream = inspect(&source)?;
    let can_copy = !policy.mono || stream.channels == 1;
    if size <= budget && stream.playable && can_copy {
        decode(&source)?;
        return Ok(vec![source]);
    }
    let target = budget as f64 * policy.target_size_ratio;
    let channels = if policy.mono {
        1
    } else {
        stream.channels.min(2)
    };
    let floor = 1000.
        * f64::from(if channels == 1 {
            policy.min_mono_kbps
        } else {
            policy.min_stereo_kbps
        });
    let ceiling = (1000. * f64::from(policy.max_kbps)).min(stream.bitrate);
    let usable = (target - 2048.) * 0.97;
    let initial = (usable * 8. / stream.duration).min(ceiling);
    // Avoid materializing a full-size remux when even the audio stream alone exceeds the cap.
    let copy = stream.copy.filter(|_| can_copy);
    if let Some(codec) = copy
        && (size <= budget || stream.copy_rate * stream.duration / 8. <= budget as f64)
    {
        let tmp = tempfile::tempdir_in(&entry)?;
        if let Ok(parts) = convert(&source, tmp.path(), codec, None, None)
            && verify(&parts, stream.duration, budget).is_ok()
        {
            return publish(&parts, tmp, &files, budget, max_new_bytes);
        }
    }
    ensure!(
        policy.auto_compress,
        "audio exceeds upload budget or needs conversion; auto_compress is disabled"
    );
    let mut rate = initial;
    // A low-bitrate input does not benefit from a higher bitrate ceiling.
    let minimum = floor.min(ceiling);
    for _ in 0..3 {
        if rate < minimum {
            break;
        }
        let tmp = tempfile::tempdir_in(&entry)?;
        let Ok(parts) = convert(
            &source,
            tmp.path(),
            policy.codec,
            Some((rate, channels)),
            None,
        ) else {
            break;
        };
        let bytes = parts[0].metadata()?.len();
        if bytes <= budget {
            verify(&parts, stream.duration, budget)?;
            return publish(&parts, tmp, &files, budget, max_new_bytes);
        }
        rate *= target / bytes as f64 * 0.96;
    }
    ensure!(
        usable > 0.,
        "upload budget too small for audio container overhead"
    );
    let split_rate = ceiling.min(floor * 1.5);
    let copy_rate = stream.copy_rate.max(1.);
    let mut seconds = usable * 8. / split_rate;
    // Prefer packet-copy when it can fit in a bounded number of parts.
    if let Some(codec) = copy {
        let slice = usable * 8. / copy_rate;
        if (stream.duration / slice).ceil() <= 510. {
            let tmp = tempfile::tempdir_in(&entry)?;
            if let Ok(parts) = convert(&source, tmp.path(), codec, None, Some(slice))
                && verify(&parts, stream.duration, budget).is_ok()
            {
                return publish(&parts, tmp, &files, budget, max_new_bytes);
            }
        }
    }
    for _ in 0..3 {
        ensure!(
            (stream.duration / seconds).ceil() <= 510.,
            "upload budget needs too many audio parts"
        );
        let tmp = tempfile::tempdir_in(&entry)?;
        let parts = convert(
            &source,
            tmp.path(),
            policy.codec,
            Some((split_rate, channels)),
            Some(seconds),
        )?;
        let bytes = largest(&parts)?;
        if bytes <= budget {
            verify(&parts, stream.duration, budget)?;
            return publish(&parts, tmp, &files, budget, max_new_bytes);
        }
        seconds *= target / bytes as f64 * 0.9;
    }
    bail!("could not fit playable audio within {budget} bytes")
}
fn largest(parts: &[PathBuf]) -> Result<u64> {
    parts
        .iter()
        .try_fold(0, |n, p| Ok(n.max(p.metadata()?.len())))
}

pub(super) fn unsplit_root() -> Result<PathBuf> {
    Ok(crate::store::xdg("XDG_CACHE_HOME", ".cache")?.join("telegram/unsplit"))
}

pub(super) fn preserve_unsplit(
    source: &Path,
    stem: &str,
    cache_limit: u64,
    storage_limit: u64,
    storage_used: impl FnOnce() -> Result<u64>,
) -> Result<PathBuf> {
    use std::io::Read;

    let root = unsplit_root()?;
    if let Ok(meta) = fs::symlink_metadata(&root) {
        ensure!(meta.is_dir(), "full audio cache must be a real directory");
    }
    let _lock = lock(&root)?;
    let size = source.metadata()?.len();
    let hash = digest(source)?;
    let mut entries = Vec::new();
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if kind.is_file() && name.starts_with(".unsplit-copy-") {
            fs::remove_file(entry.path())?;
        }
        if kind.is_dir() && name.len() == 64 && name.bytes().all(|c| c.is_ascii_hexdigit()) {
            let mut files = fs::read_dir(entry.path())?;
            if let Some(file) = files.next() {
                let file = file?;
                ensure!(
                    file.file_type()?.is_file() && files.next().is_none(),
                    "invalid full audio cache entry"
                );
                let metadata = file.metadata()?;
                entries.push((
                    metadata.modified()?,
                    entry.path(),
                    file.path(),
                    metadata.len(),
                ));
            }
        }
    }
    let entry_dir = root.join(&hash);
    let cached = entries.iter().find(|(_, dir, _, _)| dir == &entry_dir);
    let archive_bytes = entries.iter().fold(0u64, |sum, e| sum.saturating_add(e.3));
    let other_bytes = storage_used()?.saturating_sub(archive_bytes);
    let allowed = cache_limit.min(storage_limit.saturating_sub(other_bytes));
    ensure!(
        size <= allowed,
        "full audio needs {size} bytes but at most {allowed} bytes fit in the cache and data limits"
    );
    let verified = cached
        .filter(|(_, _, _, bytes)| *bytes == size)
        .map(|(_, _, file, _)| digest(file).map(|sum| (sum == hash).then_some(file.clone())))
        .transpose()?
        .flatten();
    let cached_path = cached.map(|(_, _, path, _)| path.clone());
    let mut needed = archive_bytes;
    if verified.is_none() {
        needed = needed.saturating_add(size);
    }
    if let Some((_, dir, file, bytes)) = cached
        && verified.is_none()
    {
        // A failed checksum cannot be served. The original is still available at this point.
        fs::remove_file(file)?;
        fs::File::open(dir)?.sync_all()?;
        needed = needed.saturating_sub(*bytes);
    }
    entries.sort();
    for (_, dir, file, bytes) in entries {
        if needed <= allowed {
            break;
        }
        if dir != entry_dir {
            fs::remove_file(file)?;
            fs::remove_dir(dir)?;
            needed = needed.saturating_sub(bytes);
        }
    }
    ensure!(needed <= allowed, "full audio cache quota exceeded");
    if let Some(verified) = verified {
        return Ok(verified);
    }
    let ext = source
        .extension()
        .and_then(|s| s.to_str())
        .context("full audio extension is missing")?;
    ensure!(
        ext.len() <= 12 && ext.bytes().all(|b| b.is_ascii_alphanumeric()),
        "invalid full audio extension"
    );
    let path = cached_path.unwrap_or_else(|| entry_dir.join(format!("{stem}.{ext}")));
    let mut candidate = tempfile::Builder::new()
        .prefix(".unsplit-copy-")
        .tempfile_in(&root)?;
    let mut input = fs::File::open(source)?.take(size.saturating_add(1));
    ensure!(
        std::io::copy(&mut input, &mut candidate)? == size,
        "full audio changed while caching"
    );
    candidate.as_file().sync_all()?;
    ensure!(
        digest(candidate.path())? == hash,
        "full audio cache checksum differs"
    );
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&entry_dir)?;
    candidate.persist(&path)?;
    fs::File::open(&entry_dir)?.sync_all()?;
    fs::File::open(&root)?.sync_all()?;
    Ok(path)
}
