mod audio;
mod download;
mod limits;
mod runtime;
mod transfer;
mod worker;
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde::Deserialize;
use serde_json::Value;
use std::{
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
};
use url::{Host, Url};

#[derive(Subcommand)]
pub enum Action {
    /// Verify the selected endpoint and print the bot ID and upload budget
    Check,
    /// Manage the optional MCP episode inbox and local-day credit limit
    Mcp {
        #[command(subcommand)]
        action: worker::mcp::Action,
    },
    /// Poll authorized chats and process saved requests in order
    Run {
        /// Drain pending jobs, poll once without waiting, and drain new jobs
        #[arg(long)]
        once: bool,
    },
    /// Prepare and list verified delivery files offline using the selected transport budget
    PrepareAudio { source: std::path::PathBuf },
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Cloud,
    Local,
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    mcp: Option<worker::mcp::Target>,
    restricted_downloader: Option<std::path::PathBuf>,
    large_file_transfer: Option<std::path::PathBuf>,
    owner_user_id: Option<i64>,
    allow_owner_groups: Option<bool>,
    group_notion_publish: bool,
    max_pending_per_user: usize,
    confirm_over_secs: u64,
    daily_budget_usd: f64,
    pub(crate) asr_usd_per_hour: f64,
    allowed_users: Vec<i64>,
    allowed_chats: Vec<i64>,
    max_queued: usize,
    max_jobs: usize,
    max_data_bytes: u64,
    unsplit_cache_bytes: u64,
    retry_upload_bytes: Option<u64>,
    language: crate::edition::Language,
    subtitles: bool,
    voices: Vec<String>,
    external_voices: crate::edition::ProviderSelection,
    random_reuse: Option<bool>,
    random_reuse_policy: Option<crate::edition::ReusePolicy>,
    principal_speaker_min_share: Option<f64>,
    single_voice: bool,
    local_tts: bool,
    volume: Option<String>,
    edge_verification_config: Option<std::path::PathBuf>,
    notion_parent: Option<String>,
    audio: audio::Policy,
    doc: worker::documents::Config,
    mode: Option<Mode>,
    endpoint: Option<String>,
    max_upload_bytes: Option<u64>,
    max_audio_input_bytes: Option<u64>,
    local_audio_file_root: Option<std::path::PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mcp: None,
            restricted_downloader: None,
            large_file_transfer: None,
            owner_user_id: None,
            allow_owner_groups: None,
            group_notion_publish: false,
            max_pending_per_user: 2,
            confirm_over_secs: 10_800,
            daily_budget_usd: 3.0,
            asr_usd_per_hour: 0.20,
            allowed_users: vec![],
            allowed_chats: vec![],
            max_queued: 8,
            max_jobs: 128,
            max_data_bytes: 20_000_000_000,
            unsplit_cache_bytes: 5_000_000_000,
            retry_upload_bytes: None,
            language: Default::default(),
            subtitles: true,
            voices: vec![],
            external_voices: Default::default(),
            random_reuse: None,
            random_reuse_policy: None,
            principal_speaker_min_share: None,
            single_voice: false,
            local_tts: false,
            volume: None,
            edge_verification_config: None,
            notion_parent: None,
            audio: Default::default(),
            doc: Default::default(),
            mode: None,
            endpoint: None,
            max_upload_bytes: None,
            max_audio_input_bytes: None,
            local_audio_file_root: None,
        }
    }
}
impl Config {
    fn casting_preference(&self) -> crate::edition::CastingPreference {
        crate::edition::CastingPreference {
            random_reuse_policy: self.random_reuse_policy,
            principal_speaker_min_share: self.principal_speaker_min_share,
        }
    }

    fn mode(&self) -> Mode {
        self.mode.unwrap_or(if cfg!(feature = "telegram-bot") {
            Mode::Cloud
        } else {
            Mode::Local
        })
    }
    fn audio_input_limit(&self) -> u64 {
        self.max_audio_input_bytes.unwrap_or_else(|| {
            if self.mode() == Mode::Local {
                self.max_data_bytes.min(2_000_000_000)
            } else {
                transfer::CLOUD_DOWNLOAD
            }
        })
    }

    fn audio_transport_limit(&self) -> u64 {
        if self.mode() == Mode::Local {
            self.max_data_bytes
        } else if self.large_file_transfer.is_some() {
            transfer::LARGE_LIMIT
        } else {
            transfer::CLOUD_DOWNLOAD
        }
    }

    fn transport(&self) -> Result<(Url, u64)> {
        let (url, limit) = match self.mode() {
            Mode::Cloud => {
                ensure!(
                    cfg!(feature = "telegram-bot"),
                    "cloud mode requires telegram-bot"
                );
                ensure!(
                    self.endpoint.is_none(),
                    "custom endpoint requires local mode"
                );
                (
                    Url::parse("https://api.telegram.org")?,
                    transfer::CLOUD_UPLOAD,
                )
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

#[derive(Debug)]
pub(super) struct Rejected(pub u64);
impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Telegram rejected the request (code {})", self.0)
    }
}
impl std::error::Error for Rejected {}

#[derive(Debug)]
enum EditRejected {
    Unchanged,
    Unavailable,
}

impl std::fmt::Display for EditRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unchanged => "Telegram message already has the requested text",
            Self::Unavailable => "Telegram message is missing or cannot be edited",
        })
    }
}
impl std::error::Error for EditRejected {}

struct Bot {
    local: bool,
    endpoint: Url,
    token: String,
    large_file_transfer: Option<std::path::PathBuf>,
    budget: u64,
}

impl Bot {
    fn connect(cfg: &Config) -> Result<Self> {
        let (endpoint, budget) = cfg.transport()?;
        let token = std::env::var_os("POD2NOTION_TELEGRAM_TOKEN")
            .context("set POD2NOTION_TELEGRAM_TOKEN")?
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid bot token"))?;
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
            local: cfg.mode() == Mode::Local,
            endpoint,
            token,
            large_file_transfer: cfg.large_file_transfer.clone(),
            budget,
        })
    }

    // Pass the credential through a pipe. curl diagnostics and API descriptions can echo URLs.
    fn request(&self, method: &str, args: &[String]) -> Result<Value> {
        self.request_with(method, method == "sendChatAction", || Ok(args.to_vec()))
    }

    fn request_short(&self, method: &str, args: &[String]) -> Result<Value> {
        self.request_with(method, true, || Ok(args.to_vec()))
    }

    fn request_with(
        &self,
        method: &str,
        short: bool,
        mut args: impl FnMut() -> Result<Vec<String>>,
    ) -> Result<Value> {
        for attempt in 0..2 {
            let (status, reply) = self.post(method, &args()?, short)?;
            let code = reply["error_code"].as_u64().unwrap_or(status);
            if status == 413
                || code == 413
                || (status == 400 || code == 400)
                    && reply["description"].as_str().is_some_and(|s| {
                        let description = s.to_ascii_lowercase();
                        description.contains("too big") || description.contains("too large")
                    })
            {
                return Err(TooLarge.into());
            }
            let rejection = if (200..300).contains(&status) {
                code
            } else {
                status
            };
            if method == "editMessageText" && rejection == 400 {
                let description = reply["description"].as_str().unwrap_or_default();
                if description.starts_with("Bad Request: message is not modified") {
                    return Err(EditRejected::Unchanged.into());
                }
                if matches!(
                    description,
                    "Bad Request: message to edit not found"
                        | "Bad Request: message can't be edited"
                ) {
                    return Err(EditRejected::Unavailable.into());
                }
            }
            if matches!(rejection, 400 | 403) {
                return Err(Rejected(rejection).into());
            }
            if status == 429 || code == 429 {
                if short {
                    return Err(Rejected(429).into());
                }
                let delay = reply["parameters"]["retry_after"].as_u64().unwrap_or(1);
                if attempt > 0 || delay > 5 {
                    return Err(Rejected(429).into());
                }
                std::thread::sleep(std::time::Duration::from_secs(delay));
                continue;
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

    fn post(&self, method: &str, args: &[String], short: bool) -> Result<(u64, Value)> {
        ensure!(
            !method.is_empty() && method.bytes().all(|b| b.is_ascii_alphabetic()),
            "invalid Telegram method"
        );
        let mut config = format!("url = \"{}bot{}/{}\"\n", self.endpoint, self.token, method);
        let mut max_time = if short { "3" } else { "60" };
        let (pairs, remainder) = args.as_chunks::<2>();
        for pair in pairs {
            let value = &pair[1];
            let option = match pair[0].as_str() {
                "--header" if value == "Content-Type: application/json" => "header",
                "--data-binary" if value.starts_with('{') => "data-binary",
                "--form-string" => "form-string",
                "--form" => {
                    max_time = "900";
                    "form"
                }
                _ => anyhow::bail!("invalid Telegram request option"),
            };
            ensure!(
                !value.chars().any(char::is_control),
                "invalid control character in Telegram request"
            );
            let quoted = value.replace('\\', "\\\\").replace('"', "\\\"");
            config.push_str(&format!("{option} = \"{quoted}\"\n"));
        }
        ensure!(
            remainder.is_empty(),
            "missing Telegram request option value"
        );
        let body = self
            .curl("POST", max_time, 4_194_304, &config)
            .with_context(|| format!("Telegram {method} request"))?;
        let split = body
            .iter()
            .rposition(|b| *b == b'\n')
            .context("missing HTTP status")?;
        let (body, status) = body.split_at(split);
        let status = std::str::from_utf8(status)?.trim().parse()?;
        let value = serde_json::from_slice(body).unwrap_or(Value::Null);
        Ok((status, value))
    }

    fn curl(&self, verb: &str, max_time: &str, max_bytes: u64, config: &str) -> Result<Vec<u8>> {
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
                max_time,
                "--max-filesize",
                &max_bytes.to_string(),
                "--write-out",
                if verb == "GET" {
                    "%{http_code}"
                } else {
                    "\\n%{http_code}"
                },
                "--request",
                verb,
                "--config",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_remove("POD2NOTION_TELEGRAM_TOKEN")
            .spawn()
            .context("starting curl for Telegram")?;
        let written = child
            .stdin
            .take()
            .context("curl stdin")?
            .write_all(config.as_bytes());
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
        if verb == "GET" && status.code() == Some(63) {
            return Err(TooLarge.into());
        }
        ensure!(status.success(), "Telegram {verb} transport failed");
        Ok(body)
    }

    fn identity(&self) -> Result<(i64, String)> {
        let me = self.request("getMe", &[])?;
        let id = me["id"].as_i64().context("missing bot ID")?;
        Ok((id, me["username"].as_str().unwrap_or_default().to_owned()))
    }

    fn id(&self) -> Result<i64> {
        Ok(self.identity()?.0)
    }
}

pub fn run(action: Action, settings: &crate::Config, root: &Path, file: &Path) -> Result<()> {
    let cfg = &settings.telegram;
    match action {
        Action::Run { once } => return worker::run(root, settings, once, file),
        Action::Mcp { action } => return worker::mcp::run(root, cfg, action),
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
