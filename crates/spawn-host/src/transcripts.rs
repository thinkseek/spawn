//! Local filesystem [`TranscriptArchive`] reached descriptor-safely through [`Beneath`].

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use spawn_core::id::AgentId;
use spawn_core::port::{ArchiveError, TranscriptArchive};
use spawn_core::transcripts::{ArchiveProgress, CopySource};

use crate::beneath::Beneath;

/// Workspace-root subdirectory holding transcript copies.
pub const TRANSCRIPT_DIRECTORY: &str = ".transcripts";

/// Local transcript archive with sidecar `-progress` and `-sources` directories.
#[derive(Debug, Clone)]
pub struct LocalTranscriptArchive {
    below: Beneath,
    name: String,
}

impl LocalTranscriptArchive {
    /// Archive under `root`, with progress under `<root>-progress` and sources under `<root>-sources`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let above = root.parent().map(Path::to_path_buf).unwrap_or_default();
        Self::below(Beneath::new(above), &root)
    }

    /// Loop archive `<workspace_root>/.transcripts`, keeping any pin on `workspace_root`.
    #[must_use]
    pub fn for_loop(workspace_root: Beneath) -> Self {
        let root = workspace_root.root().join(TRANSCRIPT_DIRECTORY);
        Self::below(workspace_root, &root)
    }

    fn below(below: Beneath, root: &Path) -> Self {
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Self { below, name }
    }

    fn agent_dir(&self, suffix: &str, agent: &AgentId) -> PathBuf {
        PathBuf::from(format!("{}{suffix}", self.name)).join(agent.as_str())
    }

    fn copy_name(agent: &AgentId, native: &str, copy: usize) -> Result<String, ArchiveError> {
        plain_names(agent, native)?;
        Ok(if copy == 0 {
            format!("{native}.jsonl")
        } else {
            format!("{native}.{copy}.jsonl")
        })
    }

    fn copy_path(
        &self,
        agent: &AgentId,
        native: &str,
        copy: usize,
    ) -> Result<PathBuf, ArchiveError> {
        Ok(self
            .agent_dir("", agent)
            .join(Self::copy_name(agent, native, copy)?))
    }

    fn made(&self, agent: &AgentId, native: &str, copy: usize) -> Result<bool, ArchiveError> {
        Ok(self
            .below
            .open_read(&self.copy_path(agent, native, copy)?)
            .map_err(ArchiveError)?
            .is_some())
    }

    fn put_json(
        &self,
        suffix: &str,
        agent: &AgentId,
        file_name: &str,
        mut line: String,
        durable: bool,
    ) -> Result<(), ArchiveError> {
        let directory = self
            .below
            .make_dir(&self.agent_dir(suffix, agent))
            .map_err(ArchiveError)?;
        line.push('\n');
        Beneath::replace_whole(&directory, file_name, line.as_bytes(), durable)
            .map_err(ArchiveError)
    }
}

fn plain_names(agent: &AgentId, native: &str) -> Result<(), ArchiveError> {
    let plain = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    if !plain(native) || !plain(agent.as_str()) {
        return Err(ArchiveError(format!(
            "{agent}/{native} does not name an archive file"
        )));
    }
    Ok(())
}

fn failed(what: &str, path: &Path, error: &std::io::Error) -> ArchiveError {
    ArchiveError(format!("{what} {}: {error}", path.display()))
}

impl TranscriptArchive for LocalTranscriptArchive {
    fn copies(&self, agent: &AgentId, native: &str) -> Result<Vec<u64>, ArchiveError> {
        let mut lengths = Vec::new();
        loop {
            let path = self.copy_path(agent, native, lengths.len())?;
            let Some(file) = self.below.open_read(&path).map_err(ArchiveError)? else {
                return Ok(lengths);
            };
            let length = file
                .metadata()
                .map_err(|e| failed("stat", &self.below.root().join(&path), &e))?
                .len();
            lengths.push(length);
        }
    }

    fn read(
        &self,
        agent: &AgentId,
        native: &str,
        copy: usize,
        offset: u64,
        limit: usize,
    ) -> Result<Vec<u8>, ArchiveError> {
        let path = self.copy_path(agent, native, copy)?;
        let shown = self.below.root().join(&path);
        let mut file = self
            .below
            .open_read(&path)
            .map_err(ArchiveError)?
            .ok_or_else(|| ArchiveError(format!("open {}: no such copy", shown.display())))?;
        let mut bytes = Vec::new();
        file.seek(SeekFrom::Start(offset))
            .and_then(|_| {
                file.take(u64::try_from(limit).unwrap_or(u64::MAX))
                    .read_to_end(&mut bytes)
            })
            .map_err(|e| failed("read", &shown, &e))?;
        Ok(bytes)
    }

    fn append(
        &self,
        agent: &AgentId,
        native: &str,
        copy: usize,
        at: u64,
        bytes: &[u8],
    ) -> Result<(), ArchiveError> {
        let name = Self::copy_name(agent, native, copy)?;
        if copy > 0 && !self.made(agent, native, copy - 1)? {
            return Err(ArchiveError(format!(
                "copy {copy} of {native} would be past the next"
            )));
        }
        let dir_rel = self.agent_dir("", agent);
        let directory = self.below.make_dir(&dir_rel).map_err(ArchiveError)?;
        let shown = self.below.root().join(&dir_rel).join(&name);
        let Some((mut file, created)) =
            Beneath::open_append(&directory, &name, at == 0).map_err(ArchiveError)?
        else {
            return Err(ArchiveError(format!(
                "copy {copy} of {native} holds 0 bytes, not {at}"
            )));
        };
        file.lock().map_err(|e| failed("lock", &shown, &e))?;
        let length = file
            .metadata()
            .map_err(|e| failed("stat", &shown, &e))?
            .len();
        if length != at {
            return Err(ArchiveError(format!(
                "copy {copy} of {native} holds {length} bytes, not {at}"
            )));
        }
        file.write_all(bytes)
            .and_then(|()| file.sync_data())
            .map_err(|e| failed("write", &shown, &e))?;
        if created {
            directory.sync().map_err(ArchiveError)?;
        }
        Ok(())
    }

    fn put_progress(&self, progress: &ArchiveProgress, durable: bool) -> Result<(), ArchiveError> {
        plain_names(&progress.agent, &progress.native)?;
        self.put_json(
            "-progress",
            &progress.agent,
            &format!("{}.json", progress.native),
            progress.to_json(),
            durable,
        )
    }

    fn progress(&self) -> Result<Vec<ArchiveProgress>, ArchiveError> {
        let root = PathBuf::from(format!("{}-progress", self.name));
        let mut records = Vec::new();
        for (agent, is_dir) in self.below.list(&root).map_err(ArchiveError)? {
            if !is_dir {
                continue;
            }
            let directory = root.join(&agent);
            for (name, is_dir) in self.below.list(&directory).map_err(ArchiveError)? {
                let is_json = Path::new(&name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
                if is_dir || name.starts_with('.') || !is_json {
                    continue;
                }
                if let Some(bytes) = self
                    .below
                    .read(&directory.join(&name))
                    .map_err(ArchiveError)?
                {
                    records.extend(ArchiveProgress::from_json(&bytes));
                }
            }
        }
        records.sort_by(|a, b| (&a.agent, &a.native).cmp(&(&b.agent, &b.native)));
        Ok(records)
    }

    fn source(
        &self,
        agent: &AgentId,
        native: &str,
        copy: usize,
    ) -> Result<Option<CopySource>, ArchiveError> {
        plain_names(agent, native)?;
        let path = self
            .agent_dir("-sources", agent)
            .join(format!("{native}.{copy}.json"));
        Ok(self
            .below
            .read(&path)
            .map_err(ArchiveError)?
            .and_then(|bytes| CopySource::from_json(&bytes)))
    }

    fn put_source(
        &self,
        agent: &AgentId,
        native: &str,
        copy: usize,
        source: &CopySource,
    ) -> Result<(), ArchiveError> {
        if !self.made(agent, native, copy)? {
            return Err(ArchiveError(format!(
                "no copy {copy} of {native} to record"
            )));
        }
        self.put_json(
            "-sources",
            agent,
            &format!("{native}.{copy}.json"),
            source.to_json(),
            true,
        )
    }
}
