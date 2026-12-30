//! Only the Telegram poller promotes requests. The network service writes the inbox only.
use super::{Config, Job, Status, Worker, control, job_key, source};
use crate::{store, telegram::limits};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
};

const MAX_BATCH: usize = 16;
const MAX_INBOX: usize = 32;
pub(super) const TOO_LONG: &str = "episode exceeds MCP daily limit";
pub(super) const WAITING: &str = "waiting for MCP credit";

#[derive(clap::Subcommand)]
pub enum Action {
    /// Read a JSON array of 1 to 16 public episode URLs on stdin
    Submit,
    /// Read a JSON array of job IDs on stdin
    Status,
    /// Show the remaining MCP duration allowance
    Credits,
    /// Restore today's MCP allowance without touching Telegram jobs or ASR billing records
    Reset,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
    bot_id: i64,
    chat_id: i64,
    #[serde(default = "default_limit")]
    daily_seconds: u64,
    pub(super) restricted_downloader: Option<PathBuf>,
}

fn default_limit() -> u64 {
    5 * 3600
}

impl Target {
    pub(crate) fn validate(&self, cfg: &Config) -> Result<()> {
        ensure!(
            self.chat_id < 0
                && self.bot_id > 0
                && cfg
                    .owner_user_id
                    .is_some_and(|owner| owner > 0 && owner != self.bot_id)
                && cfg.allow_owner_groups.unwrap_or(true)
                && self.daily_seconds > 0,
            "MCP requires an owner-managed group, distinct bot ID and positive daily_seconds"
        );
        ensure!(
            self.restricted_downloader
                .as_ref()
                .is_none_or(|p| p.is_absolute()),
            "MCP downloader must be an absolute path"
        );
        Ok(())
    }
    pub(super) fn downloader<'a>(&'a self, cfg: &'a Config) -> Option<&'a Path> {
        self.restricted_downloader
            .as_deref()
            .or(cfg.restricted_downloader.as_deref())
    }
    fn state(&self, root: &Path) -> PathBuf {
        root.join("telegram/bots").join(self.bot_id.to_string())
    }
}

#[derive(Deserialize, Serialize)]
struct Request {
    id: String,
    url: String,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Ticket {
    id: String,
    seconds: u64,
}

#[derive(Default, Deserialize, Serialize)]
struct Ledger {
    day: String,
    charges: BTreeMap<String, u64>,
}

impl Ledger {
    fn read(state: &Path) -> Result<Self> {
        let path = state.join("mcp-credits.json");
        let today = limits::today()?;
        if path.try_exists()? {
            let saved: Self = store::read(&path)?;
            ensure!(saved.day <= today, "MCP clock moved backwards");
            if saved.day == today {
                return Ok(saved);
            }
        }
        Ok(Self {
            day: today,
            ..Self::default()
        })
    }

    fn used(&self) -> u64 {
        self.charges.values().copied().fold(0, u64::saturating_add)
    }

    fn fits(&self, ticket: &Ticket, limit: u64) -> bool {
        let already = self.charges.get(&ticket.id).copied().unwrap_or(0);
        self.used()
            .saturating_sub(already)
            .saturating_add(ticket.seconds)
            <= limit
    }
}

// Short process locks cover atomic read/modify/write only. Never hold over network I/O.
fn locked(dir: &Path) -> Result<File> {
    let file = File::open(dir)?;
    file.lock()?;
    Ok(file)
}

fn inbox(state: &Path) -> Result<(File, PathBuf, Vec<Request>)> {
    let dir = state.join("mcp-inbox");
    fs::create_dir_all(&dir)?;
    let lock = locked(&dir)?;
    let path = dir.join("requests.json");
    let requests = if path.try_exists()? {
        store::read(&path)?
    } else {
        vec![]
    };
    Ok((lock, path, requests))
}

fn request(target: &Target, raw: &str, restricted: bool) -> Result<Request> {
    ensure!(
        !raw.contains('\\') && !raw.chars().any(char::is_control),
        "invalid URL"
    );
    let url = source(raw, restricted)?;
    for value in [raw, &url.fetch] {
        let parsed = url::Url::parse(value)?;
        ensure!(
            !parsed.query_pairs().any(|(key, _)| {
                matches!(
                    key.to_ascii_lowercase().as_str(),
                    "token"
                        | "access_token"
                        | "password"
                        | "secret"
                        | "api_key"
                        | "apikey"
                        | "auth"
                        | "authorization"
                        | "signature"
                        | "x-amz-signature"
                )
            }),
            "send public links only"
        );
    }
    Ok(Request {
        id: job_key(target.chat_id, &url.canonical),
        url: url.fetch,
    })
}

fn describe(state: &Path, id: &str, queue: &[Request], target: &Target) -> Result<Value> {
    let mut reply = json!({"job_id":id,"status":"unknown"});
    let path = state.join("jobs").join(format!("{id}.json"));
    if path.try_exists()? {
        let job: Job = store::read(&path)?;
        if job.chat == target.chat_id
            && let Some(ticket) = job.mcp
        {
            reply["status"] = json!(match job.status {
                Status::Pending if job.stage == WAITING => "waiting_for_credit",
                Status::Pending => "processing",
                Status::AwaitingConfirm => "awaiting_confirm",
                Status::AwaitingOwnerApproval => "awaiting_owner_approval",
                Status::Done => "done",
                Status::Failed => "failed",
            });
            reply["stage"] = json!(job.stage);
            reply["credit_seconds"] = json!(ticket.seconds);
        } else {
            reply["status"] = json!("already_recorded");
        }
    } else if let Some(index) = queue.iter().position(|r| r.id == id) {
        reply["status"] = json!("queued");
        reply["position"] = json!(index + 1);
    }
    Ok(reply)
}

fn execute(root: &Path, cfg: &Config, action: Action) -> Result<Value> {
    let target = cfg.mcp.as_ref().context("configure [telegram.mcp] first")?;
    target.validate(cfg)?;
    let state = target.state(root);
    if matches!(action, Action::Credits | Action::Reset) {
        fs::create_dir_all(&state)?;
        let _lock = locked(&state)?;
        let mut ledger = Ledger::read(&state)?;
        if matches!(action, Action::Reset) {
            ledger.charges.clear();
            store::save(&state.join("mcp-credits.json"), &ledger)?;
        }
        return Ok(
            json!({"day":ledger.day,"limit_seconds":target.daily_seconds,
            "used_seconds":ledger.used(),"remaining_seconds":target.daily_seconds.saturating_sub(ledger.used())}),
        );
    }
    let items: Vec<String> = serde_json::from_reader(std::io::stdin().lock().take(131_073))?;
    if !(1..=MAX_BATCH).contains(&items.len()) {
        return Ok(json!({"error":"Expected 1 to 16 items."}));
    }
    let (_lock, path, mut queue) = inbox(&state)?;
    let initial = queue.len();
    let mut replies = Vec::new();
    for raw in items {
        let id = if matches!(action, Action::Submit) {
            let Ok(item) = request(target, &raw, target.downloader(cfg).is_some()) else {
                return Ok(json!({"error":"Invalid public episode URL. No links queued."}));
            };
            // The worker revalidates this exact normalized URL, including its length.
            if !request(target, &item.url, target.downloader(cfg).is_some())
                .is_ok_and(|again| again.id == item.id)
            {
                return Ok(json!({"error":"Unsupported normalized URL. No links queued."}));
            }
            let id = item.id.clone();
            if !queue.iter().any(|r| r.id == id)
                && !state.join("jobs").join(format!("{id}.json")).try_exists()?
            {
                if queue.len() >= MAX_INBOX {
                    return Ok(json!({"error":"Inbox full. Retry the batch later."}));
                }
                queue.push(item);
            }
            id
        } else {
            if raw.len() != 64 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Ok(json!({"error":"Invalid job ID."}));
            }
            raw
        };
        replies.push(describe(&state, &id, &queue, target)?);
    }
    if initial != queue.len() {
        let jobs = state.join("jobs");
        let recorded = if jobs.try_exists()? {
            fs::read_dir(jobs)?.try_fold(0usize, |n, f| -> Result<_> {
                Ok(n + usize::from(f?.path().extension().is_some_and(|ext| ext == "json")))
            })?
        } else {
            0
        };
        if recorded + queue.len() > cfg.max_jobs {
            return Ok(json!({"error":"Telegram job history full. No new links queued."}));
        }
        store::save(&path, &queue)?;
    }
    Ok(json!({"jobs":replies}))
}

pub(crate) fn run(root: &Path, cfg: &Config, action: Action) -> Result<()> {
    println!("{}", execute(root, cfg, action)?);
    Ok(())
}

#[derive(Debug)]
pub(super) struct WaitForCredit;
impl std::fmt::Display for WaitForCredit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MCP daily credit exhausted")
    }
}
impl std::error::Error for WaitForCredit {}

impl Job {
    pub(super) fn await_credit(&mut self, path: &Path) -> Result<()> {
        self.stage = WAITING.into();
        self.notice = Some(
            "MCP daily credit exhausted. Queued until the next local day or operator reset.".into(),
        );
        store::save(path, self)
    }
}

impl Worker<'_> {
    fn target<'a>(&self, job: &Job, cfg: &'a Config) -> Result<&'a Target> {
        let t = cfg.mcp.as_ref().context("MCP disabled")?;
        ensure!(
            self.bot_id == t.bot_id
                && job.user == self.bot_id
                && job.chat == t.chat_id
                && job.topic.is_none(),
            "MCP destination changed"
        );
        Ok(t)
    }

    pub(super) fn admit_mcp(&self, jobs: &mut Vec<(PathBuf, Job)>) -> Result<()> {
        let cfg = &self.cfg.telegram;
        let Some(t) = &cfg.mcp else { return Ok(()) };
        ensure!(t.bot_id == self.bot_id, "MCP bot ID mismatch");
        if jobs
            .iter()
            .any(|(_, j)| j.mcp.is_some() && (j.status == Status::Pending || j.waiting()))
            || !control::can_queue(cfg, jobs, self.bot_id, false)
        {
            return Ok(());
        }
        let state = t.state(self.root);
        let (_lock, path, mut queue) = inbox(&state)?;
        if queue.is_empty() {
            return Ok(());
        }
        // The poller saved the job but crashed before popping it, or Telegram got there first.
        queue.retain(|r| {
            !jobs
                .iter()
                .any(|(p, _)| p.file_stem().is_some_and(|s| s == r.id.as_str()))
        });
        if let Some(first) = queue.first()
            && jobs.len() < cfg.max_jobs
        {
            let checked = request(t, &first.url, t.downloader(cfg).is_some())?;
            ensure!(checked.id == first.id, "MCP target or source changed");
            let job_path = self.dir.join(format!("{}.json", checked.id));
            ensure!(!job_path.try_exists()?, "MCP job already present");
            let mut job = Job {
                // A dedicated non-owner principal still requires the live group ACL and ASR approvals.
                chat: t.chat_id,
                user: self.bot_id,
                requester: "MCP".into(),
                url: checked.url,
                awaiting_first_pin: true,
                vad_default: Some(self.cfg.vad.unwrap_or(false)),
                stage: "download".into(),
                mcp: Some(Ticket {
                    id: checked.id,
                    seconds: 0,
                }),
                ..Job::default()
            };
            job.enable_auto_swap();
            store::save(&job_path, &job)?;
            jobs.push((job_path, job));
            queue.remove(0);
        }
        store::save(&path, &queue)
    }

    pub(super) fn mcp_ready(&self, job: &Job) -> Result<bool> {
        let t = self.target(job, &self.cfg.telegram)?;
        let ticket = job.mcp.as_ref().context("MCP ticket missing")?;
        let ledger = Ledger::read(&t.state(self.root))?;
        if job.stage == WAITING && ticket.seconds > 0 {
            return Ok(ticket.seconds > t.daily_seconds || ledger.fits(ticket, t.daily_seconds));
        }
        // The reservation can reach disk before the updated job ticket.
        Ok(ticket.seconds > 0
            || ledger.charges.contains_key(&ticket.id)
            || ledger.used() < t.daily_seconds)
    }

    pub(super) fn reserve_mcp(&self, job: &mut Job, seconds: f64, cfg: &Config) -> Result<()> {
        if job.mcp.is_none() {
            return Ok(());
        }
        let t = self.target(job, cfg)?;
        let ticket = job.mcp.as_mut().unwrap();
        ensure!(seconds.is_finite() && seconds > 0., "invalid MCP duration");
        ticket.seconds = ticket.seconds.max(seconds.ceil() as u64);
        if ticket.seconds > t.daily_seconds {
            job.stage = TOO_LONG.into();
            anyhow::bail!("episode exceeds MCP daily limit");
        }
        let state = t.state(self.root);
        let _lock = locked(&state)?;
        let mut ledger = Ledger::read(&state)?;
        if !ledger.fits(ticket, t.daily_seconds) {
            return Err(WaitForCredit.into());
        }
        if ledger.charges.insert(ticket.id.clone(), ticket.seconds) != Some(ticket.seconds) {
            store::save(&state.join("mcp-credits.json"), &ledger)?;
        }
        Ok(())
    }
}
