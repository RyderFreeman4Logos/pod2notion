mod audio;
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde::Deserialize;
use serde_json::Value;
use std::{
    io::Write,
    process::{Command, Stdio},
};
use url::{Host, Url};

#[derive(Subcommand)]
pub enum Action {
    /// Verify the selected endpoint and print the bot ID and upload budget
    Check,
    /// Prepare and list verified delivery files offline using the selected transport budget
    PrepareAudio { source: std::path::PathBuf },
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Cloud,
    Local,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    audio: audio::Policy,
    mode: Option<Mode>,
    endpoint: Option<String>,
    max_upload_bytes: Option<u64>,
}

impl Config {
    fn transport(&self) -> Result<(Url, u64)> {
        let mode = self.mode.unwrap_or(if cfg!(feature = "telegram-bot") {
            Mode::Cloud
        } else {
            Mode::Local
        });
        let (url, limit) = match mode {
            Mode::Cloud => {
                ensure!(
                    cfg!(feature = "telegram-bot"),
                    "cloud mode requires telegram-bot"
                );
                ensure!(
                    self.endpoint.is_none(),
                    "custom endpoint requires local mode"
                );
                (Url::parse("https://api.telegram.org")?, 50_000_000)
            }
            Mode::Local => {
                ensure!(
                    cfg!(feature = "telegram-tdlib"),
                    "local mode requires telegram-tdlib"
                );
                let url = Url::parse(
                    self.endpoint
                        .as_ref()
                        .context("configure the local endpoint, e.g. http://127.0.0.1:8081")?,
                )?;
                let loopback = match url.host() {
                    Some(Host::Ipv4(ip)) => ip.is_loopback(),
                    Some(Host::Ipv6(ip)) => ip.is_loopback(),
                    Some(Host::Domain("localhost")) => true,
                    _ => false,
                };
                ensure!(
                    url.scheme() == "https" || url.scheme() == "http" && loopback,
                    "remote endpoints require HTTPS"
                );
                ensure!(
                    url.username().is_empty()
                        && url.password().is_none()
                        && url.path() == "/"
                        && url.query().is_none()
                        && url.fragment().is_none(),
                    "endpoint must be an origin"
                );
                (url, 2_000_000_000)
            }
        };
        let budget = self.max_upload_bytes.unwrap_or(limit);
        ensure!(
            (1..=limit).contains(&budget),
            "upload budget outside transport limit"
        );
        Ok((url, budget))
    }
}

struct Bot {
    endpoint: Url,
    token: String,
    budget: u64,
}

impl Bot {
    fn connect(cfg: &Config) -> Result<Self> {
        let (endpoint, budget) = cfg.transport()?;
        let token =
            std::env::var("POD2NOTION_TELEGRAM_TOKEN").context("set POD2NOTION_TELEGRAM_TOKEN")?;
        ensure!(
            token
                .split_once(':')
                .is_some_and(|(id, secret)| !id.is_empty()
                    && id.bytes().all(|b| b.is_ascii_digit())
                    && !secret.is_empty()
                    && secret
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))),
            "invalid bot token"
        );
        Ok(Self {
            endpoint,
            token,
            budget,
        })
    }

    // Pass the credential through a pipe. curl diagnostics and API descriptions can echo URLs.
    fn request(&self, method: &str, args: &[String]) -> Result<Value> {
        let mut child = Command::new("curl")
            .args([
                "--disable",
                "--silent",
                "--globoff",
                "--proto",
                "=http,https",
                "--connect-timeout",
                "10",
                "--max-time",
                "900",
                "--max-filesize",
                "4194304",
                "--request",
                "POST",
                "--config",
                "-",
            ])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_remove("POD2NOTION_TELEGRAM_TOKEN")
            .spawn()
            .context("starting curl for Telegram")?;
        let written = writeln!(
            child.stdin.take().context("curl stdin")?,
            "url = \"{}bot{}/{}\"",
            self.endpoint,
            self.token,
            method
        );
        let out = child.wait_with_output()?;
        written?;
        ensure!(out.status.success(), "Telegram {method} transport failed");
        let reply: Value =
            serde_json::from_slice(&out.stdout).context("invalid Telegram response")?;
        ensure!(
            reply["ok"] == true,
            "Telegram {method} rejected (code {})",
            reply["error_code"].as_u64().unwrap_or(0)
        );
        reply
            .get("result")
            .cloned()
            .context("missing Telegram result")
    }

    fn id(&self) -> Result<i64> {
        self.request("getMe", &[])?["id"]
            .as_i64()
            .context("missing bot ID")
    }
}

pub fn run(action: Action, cfg: &Config, root: &std::path::Path) -> Result<()> {
    match action {
        Action::Check => {
            let bot = Bot::connect(cfg)?;
            println!("bot {} | upload budget {} bytes", bot.id()?, bot.budget);
        }
        Action::PrepareAudio { source } => {
            let (_, budget) = cfg.transport()?;
            for file in audio::prepare(&root.join("telegram/audio"), &source, budget, &cfg.audio)? {
                println!("{}", file.display());
            }
        }
    }
    Ok(())
}
