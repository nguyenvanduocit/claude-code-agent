//! Conservative file-level merge. The application owns exclusive access to the
//! destination during commit. Only regular files participate in snapshots.
use super::*;
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
};

#[derive(Clone)]
struct FileImage {
    data: Arc<[u8]>,
    permissions: fs::Permissions,
}
impl PartialEq for FileImage {
    fn eq(&self, b: &Self) -> bool {
        self.data == b.data && self.permissions == b.permissions
    }
}
type Files = BTreeMap<PathBuf, FileImage>;
fn scan(root: &Path, dir: &Path, out: &mut Files) -> Result<()> {
    for entry in fs::read_dir(root.join(dir))? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" || name == "target" || name == "node_modules" {
            continue;
        }
        let path = dir.join(name);
        let kind = entry.file_type()?;
        if kind.is_dir() {
            scan(root, &path, out)?;
        } else if kind.is_file() {
            out.insert(
                path,
                FileImage { data: fs::read(entry.path())?.into(), permissions: entry.metadata()?.permissions() },
            );
        } else {
            return Err(Error::Invalid);
        }
    }
    Ok(())
}
fn write_image(path: &Path, image: Option<&FileImage>) -> Result<()> {
    if let Some(file) = image {
        let parent = path.parent().ok_or(Error::Invalid)?;
        fs::create_dir_all(parent)?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        use std::io::Write;
        temp.write_all(&file.data)?;
        temp.as_file().set_permissions(file.permissions.clone())?;
        temp.persist(path).map_err(|_| Error::Io)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}
/// In-memory baseline, including file bytes and permissions. Skips .git,
/// target and node_modules. Rejects symlinks and special files.
#[derive(Clone)]
pub struct Snapshot(Files);
impl Snapshot {
    /// Read a trusted, quiescent directory on a blocking worker.
    pub async fn capture(root: impl AsRef<Path>) -> Result<Self> {
        let path = root.as_ref().to_owned();
        tokio::task::spawn_blocking(move || Self::read(&path)).await.map_err(|_| Error::Io)?
    }
    fn read(root: &Path) -> Result<Self> {
        let mut files = Files::new();
        scan(root, Path::new(""), &mut files)?;
        Ok(Self(files))
    }
    /// Compare two snapshots. Also works across separate staging directories.
    pub fn diff(&self, after: &Self) -> Patch {
        let mut changes = BTreeMap::new();
        for path in self.0.keys().chain(after.0.keys()) {
            let before = self.0.get(path);
            let next = after.0.get(path);
            if before != next {
                changes.insert(path.clone(), (before.cloned(), next.cloned()));
            }
        }
        Patch(changes)
    }
    async fn stage(&self, root: PathBuf) -> Result<tempfile::TempDir> {
        let files = self.clone();
        tokio::task::spawn_blocking(move || {
            let dir = tempfile::tempdir()?;
            if dir.path().canonicalize()?.starts_with(root) {
                return Err(Error::Invalid);
            }
            for (path, file) in files.0 {
                write_image(&dir.path().join(path), Some(&file))?;
            }
            Ok(dir)
        })
        .await
        .map_err(|_| Error::Io)?
    }
}
/// One added, deleted or edited file. None denotes an absent file.
pub struct Change<'a> {
    /// Relative path.
    pub path: &'a Path,
    /// Original bytes.
    pub before: Option<&'a [u8]>,
    /// Proposed bytes.
    pub after: Option<&'a [u8]>,
}
/// A reversible set of file changes. Arbitrary paths cannot be supplied by a model.
#[derive(Default, Clone)]
pub struct Patch(BTreeMap<PathBuf, (Option<FileImage>, Option<FileImage>)>);
static COMMIT: Mutex<()> = Mutex::new(());
impl Patch {
    /// Inspect the changed files in path order.
    pub fn changes(&self) -> impl Iterator<Item = Change<'_>> {
        self.0.iter().map(|(path, (before, after))| Change {
            path,
            before: before.as_ref().map(|f| f.data.as_ref()),
            after: after.as_ref().map(|f| f.data.as_ref()),
        })
    }
    /// Combine proposals with identical or disjoint file edits. Conflicting
    /// edits to the same file require a host decision.
    pub fn merge(&self, other: &Self) -> Result<Self> {
        let mut merged = self.clone();
        for (path, change) in &other.0 {
            if merged.0.get(path).is_some_and(|prior| prior != change) {
                return Err(Error::Conflict);
            }
            merged.0.insert(path.clone(), change.clone());
        }
        Ok(merged)
    }
    /// Reverse all changes for a checked rollback.
    pub fn inverse(&self) -> Self {
        Self(self.0.iter().map(|(p, (a, b))| (p.clone(), (b.clone(), a.clone()))).collect())
    }
    /// Apply after checking every original file. Commits are serialized in
    /// this process. A started commit finishes even if the caller is dropped.
    /// A multi-file commit is not crash-atomic.
    pub async fn apply(&self, root: impl AsRef<Path>) -> Result<()> {
        let path = root.as_ref().to_owned();
        let patch = self.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = COMMIT.lock().map_err(|_| Error::Conflict)?;
            let current = Snapshot::read(&path)?;
            for (file, (before, _)) in &patch.0 {
                if current.0.get(file) != before.as_ref() {
                    return Err(Error::Conflict);
                }
            }
            let mut written: Vec<(PathBuf, Option<&FileImage>)> = Vec::new();
            for (file, (before, after)) in &patch.0 {
                let target = path.join(file);
                if let Err(err) = write_image(&target, after.as_ref()) {
                    let mut failed = false;
                    for (p, old) in written.into_iter().rev() {
                        failed |= write_image(&p, old).is_err();
                    }
                    return Err(if failed { Error::Rollback } else { err });
                }
                written.push((target, before.as_ref()));
            }
            Ok(())
        })
        .await
        .map_err(|_| Error::Io)?
    }
}

/// A host-specified executable and arguments. No shell interpolation.
#[derive(Clone)]
pub struct Validation {
    /// Executable found on PATH or absolute path.
    pub program: String,
    /// Arguments supplied verbatim.
    pub args: Vec<String>,
    /// Per-command deadline.
    pub timeout: Duration,
}
/// Staged output and changes. Dropping a proposal leaves the original untouched.
pub struct Proposal {
    /// Model response and usage.
    pub output: Output,
    /// Reviewed changes, also usable with [Patch::merge].
    pub patch: Patch,
    root: PathBuf,
}
impl Proposal {
    /// Apply the validated patch and retain it for possible reversal.
    pub async fn commit(self) -> Result<Self> {
        self.patch.apply(&self.root).await?;
        Ok(self)
    }
    /// Request human approval with a list of paths before committing.
    pub async fn approve(self, queue: &ApprovalQueue) -> Result<Self> {
        let paths: Vec<_> = self.patch.changes().map(|c| c.path.to_string_lossy().into_owned()).collect();
        queue.ask("apply changes", serde_json::json!({"paths":paths})).await?;
        self.commit().await
    }
}
impl Runtime {
    /// Run a job in a copy and validate the result. The executor must honor
    /// job.cwd. Only files in the staged tree are tracked. External effects,
    /// empty directories and skipped paths are outside the transaction.
    pub async fn propose(&self, root: impl AsRef<Path>, job: Job, checks: &[Validation]) -> Result<Proposal> {
        if job.branch.is_some() {
            return Err(Error::Invalid);
        }
        let root = tokio::fs::canonicalize(root).await?;
        let base = Snapshot::capture(&root).await?;
        self.stage_candidate(&root, &base, job, checks).await
    }

    async fn stage_candidate(
        &self,
        root: &Path,
        base: &Snapshot,
        mut job: Job,
        checks: &[Validation],
    ) -> Result<Proposal> {
        let root = root.to_owned();
        let stage = base.stage(root.clone()).await?;
        job.cwd = Some(stage.path().into());
        job.transient = true;
        let mut output = self.run(job).await?;
        output.session = None;
        let candidate = Snapshot::capture(stage.path()).await?;
        for check in checks {
            let mut cmd = tokio::process::Command::new(&check.program);
            cmd.args(&check.args)
                .current_dir(stage.path())
                .kill_on_drop(true)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let status = tokio::time::timeout(check.timeout, cmd.status()).await.map_err(|_| Error::Timeout)??;
            if !status.success() {
                return Err(Error::Validation);
            }
        }
        Ok(Proposal { output, patch: base.diff(&candidate), root })
    }
    /// Run, validate and commit. To inspect edits first use [Self::propose].
    pub async fn transaction(&self, root: impl AsRef<Path>, job: Job, checks: &[Validation]) -> Result<Proposal> {
        self.propose(root, job, checks).await?.commit().await
    }
}

impl Runtime {
    /// Compare validated, independent edits of the same baseline. Only the
    /// returned proposal can be committed. Failed validations are eliminated.
    /// Runs sequentially to limit staging space and validation contention.
    pub async fn best_proposal(
        &self,
        root: impl AsRef<Path>,
        job: Job,
        checks: &[Validation],
        n: usize,
        score: impl Fn(&Proposal) -> f64,
    ) -> Result<Proposal> {
        if n == 0 || job.branch.is_some() {
            return Err(Error::Invalid);
        }
        let root = tokio::fs::canonicalize(root).await?;
        let base = Snapshot::capture(&root).await?;
        let mut winner = None;
        for _ in 0..n {
            let proposal = match self.stage_candidate(&root, &base, job.clone(), checks).await {
                Ok(p) => p,
                Err(Error::Validation) => continue,
                Err(e) => return Err(e),
            };
            let value = score(&proposal);
            if value.is_finite() && winner.as_ref().is_none_or(|(best, _)| value > *best) {
                winner = Some((value, proposal));
            }
        }
        winner.map(|(_, p)| p).ok_or(Error::Validation)
    }
}
