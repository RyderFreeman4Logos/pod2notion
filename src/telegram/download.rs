//! Stage Telegram files atomically inside the worker's job directory.
use super::{Bot, TooLarge, worker::json_args};
use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

impl Bot {
    pub(super) fn download_file(
        &self,
        file_id: &str,
        dir: &Path,
        filename: &str,
        limit: u64,
        local_root: Option<&Path>,
    ) -> Result<PathBuf> {
        ensure!(
            Path::new(filename)
                .file_name()
                .and_then(|name| name.to_str())
                == Some(filename)
                && !filename.chars().any(char::is_control),
            "invalid Telegram filename"
        );
        let info = self.request("getFile", &json_args(json!({"file_id":file_id})))?;
        let expected = info["file_size"].as_u64();
        if expected.is_some_and(|n| n > limit) {
            return Err(TooLarge.into());
        }
        let path = info["file_path"]
            .as_str()
            .context("Telegram did not return a file path")?;
        fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        if Path::new(path).is_absolute() {
            ensure!(self.local, "unexpected absolute hosted file path");
            let root = local_root
                .context("configure the Telegram local file root for local Bot API files")?
                .canonicalize()?;
            let file = Path::new(path).canonicalize()?;
            ensure!(
                file.starts_with(&root) && file.is_file(),
                "file outside local Bot API directory"
            );
            let input = fs::File::open(file)?;
            if input.metadata()?.len() > limit {
                return Err(TooLarge.into());
            }
            io::copy(&mut input.take(limit.saturating_add(1)), tmp.as_file_mut())?;
        } else {
            ensure!(
                path.split('/').all(|part| !part.is_empty()
                    && part != "."
                    && part != ".."
                    && part
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))),
                "invalid Telegram file path"
            );
            let output = tmp.path().to_str().context("invalid temporary path")?;
            ensure!(
                !output.chars().any(char::is_control),
                "invalid temporary path"
            );
            let output = output.replace('\\', "\\\\").replace('"', "\\\"");
            let config = format!(
                "url = \"{}file/bot{}/{}\"\noutput = \"{output}\"\n",
                self.endpoint, self.token, path
            );
            let status = self.curl("GET", "900", limit, &config)?;
            if std::str::from_utf8(&status)?.trim() == "413" {
                return Err(TooLarge.into());
            }

            ensure!(
                std::str::from_utf8(&status)?.trim() == "200",
                "Telegram file download failed"
            );
        }
        let size = tmp.as_file().metadata()?.len();
        if size > limit {
            return Err(TooLarge.into());
        }
        ensure!(
            expected.is_none_or(|n| size == n),
            "invalid downloaded file size"
        );
        tmp.as_file().sync_all()?;
        let dest = dir.join(filename);
        tmp.persist(&dest)?;
        fs::File::open(dir)?.sync_all()?;
        Ok(dest)
    }
}
