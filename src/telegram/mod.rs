mod audio;
mod worker;
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde::Deserialize;
use serde_json::Value;
use std::{
    io::{Read, Write},
    process::{Command, Stdio},
};
use url::{Host, Url};

#[derive(Subcommand)]
pub enum Action {
    /// Verify the selected endpoint and print the bot ID and upload budget
    Check,
    /// Poll private messages and process the durable queue serially
    Run {
        /// Drain pending jobs, poll once without waiting, and drain new jobs
        #[arg(long)]
        once: bool,
    },
    /// Prepare and list verified delivery files offline using the selected transport budget
    PrepareAudio { source: std::path::PathBuf },
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Cloud,
    Local,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    restricted_downloader: Option<std::path::PathBuf>,
    allowed_users: Vec<i64>,
    allowed_chats: Vec<i64>,
    max_queued: usize,
    max_jobs: usize,
    max_data_bytes: u64,
    retry_upload_bytes: Option<u64>,
    language: crate::edition::Language,
    voices: Vec<String>,
    random_reuse: bool,
    single_voice: bool,
    local_tts: bool,
    volume: Option<String>,
    notion_parent: Option<String>,
    audio: audio::Policy,
    mode: Option<Mode>,
    endpoint: Option<String>,
    max_upload_bytes: Option<u64>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            restricted_downloader: None,
            allowed_users: vec![],
            allowed_chats: vec![],
            max_queued: 8,
            max_jobs: 128,
            max_data_bytes: 20_000_000_000,
            retry_upload_bytes: None,
            language: Default::default(),
            voices: vec![],
            random_reuse: false,
            single_voice: false,
            local_tts: false,
            volume: None,
            notion_parent: None,
            audio: Default::default(),
            mode: None,
            endpoint: None,
            max_upload_bytes: None,
        }
    }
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

#[derive(Debug)]
struct TooLarge;
impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Telegram rejected the upload size")
    }
}
impl std::error::Error for TooLarge {}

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
        self.request_with(method, || Ok(args.to_vec()))
    }

    fn request_with(
        &self,
        method: &str,
        mut args: impl FnMut() -> Result<Vec<String>>,
    ) -> Result<Value> {
        for attempt in 0..2 {
            let (status, reply) = self.post(method, &args()?)?;
            let code = reply["error_code"].as_u64().unwrap_or(status);
            if code == 429 {
                let delay = reply["parameters"]["retry_after"].as_u64().unwrap_or(1);
                std::thread::sleep(std::time::Duration::from_secs(delay));
                ensure!(
                    attempt == 0,
                    "Telegram {method} rate limit persisted after retry"
                );
                continue;
            }
            if code == 413
                || code == 400
                    && reply["description"].as_str().is_some_and(|s| {
                        s.to_ascii_lowercase().contains("too big")
                            || s.to_ascii_lowercase().contains("too large")
                    })
            {
                return Err(TooLarge.into());
            }
            ensure!(
                (200..300).contains(&status) && reply["ok"] == true,
                "Telegram {method} rejected (code {code})"
            );
            return reply
                .get("result")
                .cloned()
                .context("missing Telegram result");
        }
        anyhow::bail!("Telegram retry exhausted")
    }

    fn post(&self, method: &str, args: &[String]) -> Result<(u64, Value)> {
        let mut curl = Command::new("curl");
        curl.arg("--disable");
        // Keep the loopback token off environment-configured HTTP proxies.
        if self.endpoint.scheme() == "http" {
            curl.args(["--noproxy", "*"]);
        }
        let mut child = curl
            .args([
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
                "--write-out",
                "\\n%{http_code}",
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
        let mut body = Vec::new();
        let read = child
            .stdout
            .take()
            .context("curl stdout")?
            .take(4_194_305)
            .read_to_end(&mut body);
        let status = child.wait()?;
        written?;
        read?;
        ensure!(body.len() <= 4_194_304, "Telegram response too large");
        ensure!(status.success(), "Telegram {method} transport failed");
        let split = body
            .iter()
            .rposition(|b| *b == b'\n')
            .context("missing HTTP status")?;
        let (body, status) = body.split_at(split);
        let status = std::str::from_utf8(status)?.trim().parse()?;
        let value = serde_json::from_slice(body).unwrap_or(Value::Null);
        Ok((status, value))
    }

    fn id(&self) -> Result<i64> {
        self.request("getMe", &[])?["id"]
            .as_i64()
            .context("missing bot ID")
    }
}

pub fn run(action: Action, settings: &crate::Config, root: &std::path::Path) -> Result<()> {
    let cfg = &settings.telegram;
    match action {
        Action::Run { once } => return worker::run(root, settings, once),
        Action::Check => {
            let bot = Bot::connect(cfg)?;
            println!("bot {} | upload budget {} bytes", bot.id()?, bot.budget);
        }
        Action::PrepareAudio { source } => {
            let (_, budget) = cfg.transport()?;
            for file in audio::prepare(
                &root.join("telegram/audio"),
                &source,
                budget,
                &cfg.audio,
                u64::MAX,
            )? {
                println!("{}", file.display());
            }
        }
    }
    Ok(())
}
