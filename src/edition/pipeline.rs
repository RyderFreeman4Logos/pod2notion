//! Speculatively populate the ordinary Edge turn cache. Only the complete,
//! re-parsed translation may determine the published audio and its checksum.
use super::{
    Edition, Language, dialogue_line, diarization, entry_speaker, render, spoken_text, voice_config,
};
use anyhow::{Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

// Keep at most one batch in flight. HYMT never waits for a busy helper
// between passages. Any backlog is picked up by the final cache-aware render.
const BATCH: usize = 4;

pub(super) fn pace(cmd: &mut Command) {
    if env::var_os("MD2AUDIO_EDGE_CONCURRENCY").is_none() {
        cmd.env("MD2AUDIO_EDGE_CONCURRENCY", "2");
    }
}

pub(super) struct Warmer {
    tmp: tempfile::TempDir,
    child: Option<Child>,
    segments: Vec<render::Segment>,
    labels: BTreeMap<Option<String>, usize>,
    next: usize,
}

impl Warmer {
    pub(super) fn prepare(
        opt: &Edition,
        rev: &Path,
        dir: &Path,
        source: &render::ParsedDocument,
        lang: Language,
    ) -> Option<Self> {
        if !opt.audio
            || opt.single_voice
            || opt.local_tts
            || opt.resynthesize
            || opt.verify_edge
            || opt.provider_pin.is_some()
            || opt.selection.tts_provider_config.is_some()
            || source.entries.len() < 2 * BATCH
            || env::var_os("POD2NOTION_EDGE_PIPELINE").is_some_and(|v| v == "0")
        {
            return None;
        }
        // Casting overflow requires the completed document for speaker ranking.
        let segments = diarization(rev, &source.segments_fingerprint).ok()?;
        let count = segments
            .iter()
            .map(|s| &s.speaker)
            .collect::<BTreeSet<_>>()
            .len();
        let pool = opt.resolve_voice_pool(dir, &source.episode, lang).ok()?;
        if count > pool.len() {
            return None;
        }
        let tmp = tempfile::tempdir_in(dir).ok()?;
        let voices = voice_config(pool.iter().take(count).map(String::as_str)).ok()?;
        fs::write(tmp.path().join("voices.toml"), voices).ok()?;
        Some(Self {
            tmp,
            child: None,
            segments,
            labels: BTreeMap::new(),
            next: 0,
        })
    }

    pub(super) fn advance(
        &mut self,
        source: &render::ParsedDocument,
        translated: &[render::ParsedEntry],
    ) -> Result<()> {
        if translated.len() - self.next < BATCH {
            return Ok(());
        }
        if let Some(child) = &mut self.child {
            let Some(status) = child.try_wait()? else {
                return Ok(());
            };
            self.child = None;
            ensure!(status.success(), "prewarm helper failed");
        }
        let mut dialogue = String::new();
        for entry in &translated[self.next..self.next + BATCH] {
            let original = &source.entries[self.next];
            self.next += 1;
            if let Some(text) = spoken_text(&original.text, &entry.text) {
                let speaker = entry_speaker(&self.segments, entry)?;
                let next = self.labels.len() + 1;
                let label = *self.labels.entry(speaker.clone()).or_insert(next);
                dialogue.push_str(&dialogue_line(label, &text));
            }
        }
        if !dialogue.is_empty() {
            let dir = self.tmp.path();
            let script = dir.join("dialogue.md");
            fs::write(&script, dialogue)?;
            let mut cmd = Command::new("md2audio");
            pace(&mut cmd);
            self.child = Some(
                cmd.args([
                    "synth",
                    "--multi-speaker",
                    "--no-strip",
                    "--edge-prewarm",
                    "--speaker-config",
                ])
                .arg(dir.join("voices.toml"))
                .arg("-o")
                .arg(dir.join("scratch.mp3"))
                .arg(script)
                .env_remove("POD2NOTION_TELEGRAM_TOKEN")
                .env_remove("ELEVENLABS_API_KEY")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?,
            );
        }
        Ok(())
    }

    pub(super) fn finish(self) {
        self.settle(Duration::from_secs(45));
    }

    fn settle(mut self, grace: Duration) {
        let started = Instant::now();
        while let Some(child) = &mut self.child {
            match child.try_wait() {
                Ok(Some(_)) => self.child = None,
                Ok(None) if started.elapsed() < grace => {
                    std::thread::sleep(Duration::from_millis(100))
                }
                _ => {
                    eprintln!("Stopping unfinished prewarm. Resuming from saved turns.");
                    break; // Drop kills and reaps before ordinary synthesis starts.
                }
            }
        }
    }
}

impl Drop for Warmer {
    fn drop(&mut self) {
        // A failed translation must not orphan a speculative worker.
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_prewarmer_is_reaped_before_final_render() {
        let child = Command::new("sleep").arg("60").spawn().unwrap();
        let pid = child.id();
        let warmer = Warmer {
            tmp: tempfile::tempdir().unwrap(),
            child: Some(child),
            segments: vec![],
            labels: BTreeMap::new(),
            next: 0,
        };
        warmer.settle(Duration::ZERO);
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }
}
