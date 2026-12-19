//! Operator-pinned MTProto helper. Only the Bot API worker consumes updates.
use super::Bot;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    io::{self, Read, Write},
    process::{Command, Stdio},
};

pub(super) const CLOUD_DOWNLOAD: u64 = 20_000_000;
pub(super) const CLOUD_UPLOAD: u64 = 50_000_000;
pub(super) const LARGE_LIMIT: u64 = 2_000_000_000;

impl Bot {
    pub(super) fn transfer(
        &self,
        mut request: Value,
        output: &mut impl Write,
        limit: u64,
    ) -> Result<u64> {
        let helper = self
            .large_file_transfer
            .as_ref()
            .context("large transfer disabled")?;
        let mut cmd = Command::new("/usr/bin/timeout");
        cmd.env_clear();
        for name in [
            "HOME",
            "PATH",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
        ] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        let mut child = cmd
            .args(["--kill-after=15", "7200"])
            .arg(helper)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("starting Telegram large file transfer")?;
        request["bot_token"] = Value::String(self.token.clone());
        let result = (|| -> Result<u64> {
            serde_json::to_writer(child.stdin.take().unwrap(), &request)?;
            let n = io::copy(&mut child.stdout.take().unwrap().take(limit + 1), output)?;
            ensure!(n > 0 && n <= limit, "invalid large file transfer length");
            Ok(n)
        })();
        if result.is_err() {
            let _ = child.kill();
        }
        ensure!(
            child.wait()?.success(),
            "Telegram large file transfer failed"
        );
        result
    }
}
