//! Prepare and verify playable delivery files without writing to the input artifact.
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

#[derive(Deserialize, Serialize)]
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

struct Stream {
    duration: f64,
    channels: u64,
    bitrate: f64,
    copy: Option<Codec>,
    playable: bool,
}
fn inspect(file: &Path) -> Result<Stream> {
    let out = checked(
        Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-protocol_whitelist",
                "file",
                "-select_streams",
                "a:0",
                "-show_entries",
                "stream=codec_name,channels,bit_rate,duration:format=format_name,duration",
                "-of",
                "json",
            ])
            .arg(file),
    )?;
    let info: Value = serde_json::from_slice(&out.stdout)?;
    let stream = &info["streams"][0];
    let number = |v: &Value| {
        v.as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.)
    };
    let duration = number(&stream["duration"])
        .or_else(|| number(&info["format"]["duration"]))
        .context("missing audio duration")?;
    let channels = stream["channels"]
        .as_u64()
        .filter(|n| *n > 0)
        .context("missing audio channels")?;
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
    Ok(Stream {
        duration,
        channels,
        copy,
        playable,
        bitrate: number(&stream["bit_rate"]).unwrap_or(f64::INFINITY),
    })
}

fn ffmpeg(source: &Path) -> Command {
    let mut c = Command::new("ffmpeg");
    c.args([
        "-nostdin",
        "-v",
        "error",
        "-xerror",
        "-protocol_whitelist",
        "file",
        "-i",
    ])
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

fn publish(
    paths: &[PathBuf],
    staging: tempfile::TempDir,
    dir: &Path,
    duration: f64,
    budget: u64,
    max_new_bytes: u64,
) -> Result<Vec<PathBuf>> {
    let mut total = 0.;
    let mut hashes = Vec::new();
    for path in paths {
        let s = inspect(path)?;
        ensure!(
            s.playable && (1..=budget).contains(&path.metadata()?.len()),
            "invalid delivery part"
        );
        decode(path)?;
        total += s.duration;
        hashes.push(digest(path)?);
        fs::File::open(path)?.sync_all()?;
    }
    ensure!(
        (total - duration).abs() <= 0.15 + 0.08 * paths.len() as f64,
        "delivery duration mismatch ({total} vs {duration})"
    );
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
    ensure!(
        (0.5..=1.).contains(&policy.target_size_ratio)
            && policy.min_mono_kbps > 0
            && policy.min_stereo_kbps >= policy.min_mono_kbps
            && (policy.min_stereo_kbps..=512).contains(&policy.max_kbps),
        "invalid audio delivery policy"
    );
    let source = source.canonicalize()?;
    ensure!(source.is_file(), "expected an audio file");
    let size = source.metadata()?.len();
    let key = hash(&serde_json::to_vec(&(
        "telegram-audio-v1",
        digest(&source)?,
        budget,
        policy,
    ))?);
    let entry = root.join(key);
    let _lock = lock(&entry)?;
    let files = entry.join("files");
    if files.exists() {
        return cached(&files, budget);
    }
    let stream = inspect(&source)?;
    if size <= budget && stream.playable {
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
    if let Some(codec) = stream.copy
        && (size <= budget || stream.bitrate * stream.duration / 8. <= budget as f64)
    {
        let tmp = tempfile::tempdir_in(&entry)?;
        if let Ok(parts) = convert(&source, tmp.path(), codec, None, None)
            && parts[0].metadata()?.len() <= budget
        {
            return publish(&parts, tmp, &files, stream.duration, budget, max_new_bytes);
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
            return publish(&parts, tmp, &files, stream.duration, budget, max_new_bytes);
        }
        rate *= target / bytes as f64 * 0.96;
    }
    ensure!(
        usable > 0.,
        "upload budget too small for audio container overhead"
    );
    let split_rate = ceiling.min(floor * 1.5);
    let copy_rate = (8. * size as f64 / stream.duration).max(1.);
    let mut seconds = usable * 8. / split_rate;
    // Prefer packet-copy when it can fit in a bounded number of parts.
    if let Some(codec) = stream.copy {
        let slice = usable * 8. / copy_rate;
        if (stream.duration / slice).ceil() <= 510. {
            let tmp = tempfile::tempdir_in(&entry)?;
            if let Ok(parts) = convert(&source, tmp.path(), codec, None, Some(slice))
                && largest(&parts)? <= budget
            {
                return publish(&parts, tmp, &files, stream.duration, budget, max_new_bytes);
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
            return publish(&parts, tmp, &files, stream.duration, budget, max_new_bytes);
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
