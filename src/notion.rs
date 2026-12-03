use crate::{render::verify_blocks, store::*};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value as V, json};
use std::{
    env, fmt,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::Duration,
};

#[derive(Debug)]
struct Rejected(String);
impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Notion rejected the request ({})", self.0)
    }
}
impl std::error::Error for Rejected {}
fn persist_intent<T>(
    path: &Path,
    value: &impl serde::Serialize,
    submit: impl FnOnce() -> Result<T>,
) -> Result<T> {
    save(path, value)?;
    let result = submit();
    if let Err(e) = &result
        && e.is::<Rejected>()
    {
        std::fs::remove_file(path)?;
    }
    result
}
#[derive(Debug)]
pub struct Unavailable;
impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "no authenticated Notion CLI")
    }
}
impl std::error::Error for Unavailable {}
pub struct Notion {
    cli: String,
    file_auth: bool,
}
impl Notion {
    pub fn connect() -> Result<Self> {
        let mut error = anyhow::Error::new(Unavailable);
        for cli in ["nln", "ntn"] {
            if !Command::new(cli)
                .env_remove("POD2NOTION_TELEGRAM_TOKEN")
                .args(["api", "--help"])
                .output()
                .is_ok_and(|o| o.status.success())
            {
                continue;
            }
            for file_auth in [false, true] {
                if file_auth && env::var_os("NOTION_KEYRING").is_some() {
                    continue;
                }
                let n = Self {
                    cli: cli.into(),
                    file_auth,
                };
                match n.api("GET", "v1/users/me", None, &[]) {
                    Ok(_) => return Ok(n),
                    Err(e) if e.is::<Unavailable>() => (),
                    Err(e) => error = e,
                }
            }
        }
        Err(error)
    }
    fn api(&self, method: &str, path: &str, body: Option<&V>, query: &[String]) -> Result<V> {
        for attempt in 0..4 {
            let mut c = Command::new(&self.cli);
            c.env_remove("POD2NOTION_TELEGRAM_TOKEN")
                .args(["api", path, "-X", method])
                .args(query);
            if self.file_auth {
                c.env("NOTION_KEYRING", "0");
            }
            if body.is_some() {
                c.args(["-d", "@-"]).stdin(Stdio::piped());
            } else {
                c.stdin(Stdio::null());
            }
            let mut child = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
            if let Some(v) = body {
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(&serde_json::to_vec(v)?)?;
            }
            let out = child.wait_with_output()?;
            if out.status.success() {
                return Ok(serde_json::from_slice(&out.stdout)?);
            }
            let err = String::from_utf8_lossy(&out.stderr);
            if path == "v1/users/me"
                && [
                    "No workspace selected",
                    "Failed to create keychain entry",
                    "Run `ntn login`",
                    "No authentication",
                ]
                .iter()
                .any(|s| err.contains(s))
            {
                return Err(Unavailable.into());
            }
            let status = err
                .split_once("Public API request failed (")
                .and_then(|(_, s)| s.get(..3))
                .and_then(|s| s.parse::<u16>().ok());
            let retryable = matches!(status, Some(429 | 529))
                || (method == "GET" && matches!(status, Some(500 | 502 | 503 | 504)));
            if !retryable || attempt == 3 {
                if let Some(code @ (400 | 401 | 403 | 404 | 413 | 422 | 429 | 529)) = status {
                    return Err(Rejected(code.to_string()).into());
                }
                bail!(
                    "Notion {method} {path} failed (HTTP {status:?}, {})",
                    out.status
                );
            }
            let wait = err
                .split_once("retry_after")
                .and_then(|(_, v)| {
                    v.trim_start_matches(|c: char| !c.is_ascii_digit())
                        .split(|c: char| !c.is_ascii_digit())
                        .next()?
                        .parse()
                        .ok()
                })
                .unwrap_or(1 << attempt);
            let jitter = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .subsec_millis()
                % 250;
            thread::sleep(Duration::from_secs(wait) + Duration::from_millis(jitter.into()));
        }
        unreachable!()
    }
    pub fn destination(&self, parent: &str) -> Result<(V, String)> {
        if parent == "workspace" {
            return Ok((json!({"type":"workspace","workspace":true}), "title".into()));
        }
        let (kind, id) = parent.split_once(':').unwrap_or(("page", parent));
        validate_id(id)?;
        match kind {
            "page" => {
                self.api("GET", &format!("v1/pages/{id}"), None, &[])?;
                Ok((json!({"page_id":id}), "title".into()))
            }
            "data-source" => {
                let data = self.api("GET", &format!("v1/data_sources/{id}"), None, &[])?;
                let prop = data["properties"]
                    .as_object()
                    .context("missing data source schema")?
                    .iter()
                    .find(|(_, v)| v["type"] == "title")
                    .context("no title property")?
                    .0
                    .clone();
                Ok((json!({"data_source_id":id}), prop))
            }
            _ => bail!("expected page:UUID or data-source:UUID"),
        }
    }
    fn blocks(&self, id: &str) -> Result<Vec<V>> {
        let mut blocks = vec![];
        let mut query = vec!["page_size==100".into()];
        loop {
            let page = self.api("GET", &format!("v1/blocks/{id}/children"), None, &query)?;
            blocks.extend(
                page["results"]
                    .as_array()
                    .context("missing blocks")?
                    .iter()
                    .cloned(),
            );
            if page["has_more"] == false {
                return Ok(blocks);
            }
            let cursor = page["next_cursor"]
                .as_str()
                .context("incomplete block listing")?;
            validate_id(cursor)?;
            let next = vec!["page_size==100".into(), format!("start_cursor=={cursor}")];
            ensure!(next != query, "repeated Notion cursor");
            query = next;
        }
    }
    fn find_page(&self, title: &str, parent: &V) -> Result<Option<V>> {
        let mut body =
            json!({"query":title,"filter":{"property":"object","value":"page"},"page_size":100});
        let mut found = vec![];
        loop {
            let page = self.api("POST", "v1/search", Some(&body), &[])?;
            for hit in page["results"]
                .as_array()
                .context("missing search results")?
            {
                let same_parent = parent
                    .as_object()
                    .unwrap()
                    .iter()
                    .filter(|(k, _)| *k != "type")
                    .all(|(k, v)| {
                        if let (Some(a), Some(b)) = (hit["parent"][k].as_str(), v.as_str()) {
                            a.replace('-', "") == b.replace('-', "")
                        } else {
                            hit["parent"][k] == *v
                        }
                    });
                let prop = hit["properties"]
                    .as_object()
                    .and_then(|p| p.values().find(|x| x["type"] == "title"));
                if same_parent
                    && prop.map(|p| plain(&p["title"])).transpose()?.as_deref() == Some(title)
                {
                    found.push(hit.clone());
                }
            }
            if page["has_more"] == false {
                break;
            }
            let cursor = page["next_cursor"]
                .as_str()
                .context("missing search cursor")?;
            ensure!(
                body["start_cursor"] != cursor,
                "repeated Notion search cursor"
            );
            body["start_cursor"] = json!(cursor);
        }
        ensure!(
            found.len() <= 1,
            "multiple pages match this episode and destination"
        );
        Ok(found.pop())
    }
}
pub fn canonical_parent(parent: &str) -> Result<String> {
    if parent == "workspace" {
        return Ok(parent.into());
    }
    let (kind, id) = parent.split_once(':').unwrap_or(("page", parent));
    ensure!(
        matches!(kind, "page" | "data-source"),
        "expected page:UUID or data-source:UUID"
    );
    validate_id(id)?;
    Ok(format!(
        "{kind}:{}",
        id.replace('-', "").to_ascii_lowercase()
    ))
}
fn validate_id(s: &str) -> Result<()> {
    ensure!(
        s.replace('-', "").len() == 32 && s.chars().all(|c| c == '-' || c.is_ascii_hexdigit()),
        "invalid Notion UUID"
    );
    Ok(())
}
fn plain(rich: &V) -> Result<String> {
    rich.as_array()
        .context("missing rich_text")?
        .iter()
        .map(|v| v["plain_text"].as_str().context("missing plain_text"))
        .collect()
}
fn rich(s: &str) -> Vec<V> {
    s.chars()
        .collect::<Vec<_>>()
        .chunks(900)
        .map(|chunk| json!({"type":"text","text":{"content":chunk.iter().collect::<String>()}}))
        .collect()
}
fn block(kind: &str, text: &str) -> V {
    json!({"object":"block","type":kind,kind:{"rich_text":rich(text)}})
}
pub fn publish(
    n: &Notion,
    dir: &Path,
    parent: &str,
    episode: &str,
    transcript: &crate::Transcript,
) -> Result<String> {
    let revision = dir
        .file_name()
        .context("missing revision")?
        .to_string_lossy();
    let state = dir.parent().context("missing episode")?.join("notion");
    std::fs::create_dir_all(&state)?;
    let title = format!(
        "{} [{episode}]",
        transcript.meta.title.chars().take(220).collect::<String>()
    );
    let pending = state.join("create.json");
    let receipt = state.join("page.json");
    let page: V = if receipt.exists() {
        read(&receipt)?
    } else {
        let (parent_obj, property) = n.destination(parent)?;
        let matches = n.find_page(&title, &parent_obj)?;
        let page = if let Some(page) = matches {
            page
        } else {
            ensure!(
                !pending.exists(),
                "page creation outcome unknown; resume once Notion search indexes the page"
            );
            let body = json!({"parent":parent_obj,"properties":{property:{"type":"title","title":rich(&title)}}});
            persist_intent(
                &pending,
                &json!({"title":title,"parent":parent_obj}),
                || n.api("POST", "v1/pages", Some(&body), &[]),
            )?
        };
        save(&receipt, &page)?;
        page
    };
    let id = page["id"].as_str().context("no page ID")?;
    validate_id(id)?;
    let info = n.api("GET", &format!("v1/pages/{id}"), None, &[])?;
    ensure!(
        info["in_trash"] != true && info["archived"] != true,
        "Notion page is in trash"
    );
    let (title_key, title_value) = info["properties"]
        .as_object()
        .context("missing page properties")?
        .iter()
        .find(|(_, v)| v["type"] == "title")
        .context("missing page title")?;
    if plain(&title_value["title"])? != title {
        n.api(
            "PATCH",
            &format!("v1/pages/{id}"),
            Some(&json!({"properties":{title_key:{"title":rich(&title)}}})),
            &[],
        )?;
        let updated = n.api("GET", &format!("v1/pages/{id}"), None, &[])?;
        ensure!(
            plain(&updated["properties"][title_key]["title"])? == title,
            "Notion title readback differs"
        );
    }
    let url = page["url"]
        .as_str()
        .context("missing page URL")?
        .to_string();
    let expected = &transcript.doc.blocks;
    let expected_refs: Vec<(&str, &str)> = expected.iter().map(|(k, v)| (*k, v.as_str())).collect();
    verify_blocks(
        &expected_refs,
        episode,
        &revision,
        &transcript.doc.asr_fingerprint,
        &transcript.doc.segments_fingerprint,
    )?;
    let remote = n.blocks(id)?;
    let marker = state.join("append.json");
    if marker.exists() {
        let (start, batch): (usize, Vec<(String, String)>) = read(&marker)?;
        let saved = remote
            .get(start..start + batch.len())
            .context("Notion append outcome unknown; resume after readback")?;
        for (row, (kind, text)) in saved.iter().zip(&batch) {
            ensure!(
                row["type"] == *kind && plain(&row[kind]["rich_text"])? == *text,
                "pending Notion append could not be reconciled"
            );
        }
        std::fs::remove_file(&marker)?;
    }
    let mut changed = false;
    let mut count = 0;
    for row in &remote {
        let desired = expected.get(count);
        if let Some((kind, text)) = desired
            && row["type"] == *kind
            && row["has_children"] != true
        {
            if plain(&row[*kind]["rich_text"])? != *text {
                let block_id = row["id"].as_str().context("block has no ID")?;
                validate_id(block_id)?;
                n.api(
                    "PATCH",
                    &format!("v1/blocks/{block_id}"),
                    Some(&json!({*kind:{"rich_text":rich(text)}})),
                    &[],
                )?;
                changed = true;
            }
            count += 1;
        } else {
            let block_id = row["id"].as_str().context("block has no ID")?;
            validate_id(block_id)?;
            n.api("DELETE", &format!("v1/blocks/{block_id}"), None, &[])?;
            changed = true;
        }
    }
    while count < expected.len() {
        let mut batch = vec![];
        let mut size = 0;
        for (kind, text) in expected.iter().skip(count).take(90) {
            let b = block(kind, text);
            let len = serde_json::to_vec(&b)?.len();
            ensure!(len < 400_000, "one transcript block exceeds Notion limits");
            if size + len > 400_000 {
                break;
            }
            size += len;
            batch.push(b);
        }
        let end = count + batch.len();
        let response = persist_intent(&marker, &(count, &expected[count..end]), || {
            n.api(
                "PATCH",
                &format!("v1/blocks/{id}/children"),
                Some(&json!({"children":batch})),
                &[],
            )
        })?;
        ensure!(
            response["results"]
                .as_array()
                .is_some_and(|v| v.len() == batch.len()),
            "incomplete append acknowledgement; resume to reconcile"
        );
        save(&state.join(format!("append-{count}-{end}.json")), &response)?;
        changed = true;
        count = end;
    }
    let verified = if changed { n.blocks(id)? } else { remote };
    ensure!(
        verified.len() == expected.len(),
        "Notion block count differs after publishing"
    );
    let mut readback = Vec::with_capacity(verified.len());
    for (i, (row, (kind, text))) in verified.iter().zip(expected).enumerate() {
        ensure!(
            row["type"] == *kind && row["has_children"] != true,
            "Notion block {} differs after publishing",
            i + 1
        );
        let got = plain(&row[*kind]["rich_text"])?;
        ensure!(
            got == *text,
            "Notion block {} differs after publishing",
            i + 1
        );
        readback.push((*kind, got));
    }
    let readback_refs: Vec<(&str, &str)> = readback.iter().map(|(k, v)| (*k, v.as_str())).collect();
    verify_blocks(
        &readback_refs,
        episode,
        &revision,
        &transcript.doc.asr_fingerprint,
        &transcript.doc.segments_fingerprint,
    )?;
    if marker.exists() {
        std::fs::remove_file(&marker)?;
    }
    save(&state.join("blocks.json"), &verified)?;
    save(
        &state.join("verified.json"),
        &json!({
            "blocks": count,
            "url": url,
            "revision": revision,
            "schema": transcript.doc.view.schema(),
            "segments": transcript.segs.len(),
            "asr_fingerprint": transcript.doc.asr_fingerprint,
            "segments_fingerprint": transcript.doc.segments_fingerprint,
        }),
    )?;
    Ok(url)
}
