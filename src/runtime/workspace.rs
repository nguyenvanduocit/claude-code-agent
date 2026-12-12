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
/// Visit every regular file under `root`, by relative path. Skips .git,
/// target and node_modules; a symlink or special file is an error.
fn walk(root: &Path, dir: &Path, visit: &mut dyn FnMut(PathBuf, &fs::DirEntry) -> Result<()>) -> Result<()> {
    for entry in fs::read_dir(root.join(dir))? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" || name == "target" || name == "node_modules" {
            continue;
        }
        let path = dir.join(name);
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk(root, &path, visit)?;
        } else if kind.is_file() {
            visit(path, &entry)?;
        } else {
            return Err(Error::Invalid);
        }
    }
    Ok(())
}
fn read_image(path: &Path, metadata: &fs::Metadata, like: Option<&FileImage>) -> Result<FileImage> {
    let bytes = fs::read(path)?;
    let data = match like {
        Some(known) if *known.data == *bytes => known.data.clone(),
        _ => bytes.into(),
    };
    Ok(FileImage { data, permissions: metadata.permissions() })
}
/// The file at `path` now; `None` when nothing is there. Anything but a
/// regular file is an error, as in a snapshot.
fn current_image(path: &Path, like: Option<&FileImage>) -> Result<Option<FileImage>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => read_image(path, &metadata, like).map(Some),
        Ok(_) => Err(Error::Invalid),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Ok(None),
        Err(e) => Err(e.into()),
    }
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
        walk(root, Path::new(""), &mut |path, entry| {
            files.insert(path, read_image(&entry.path(), &entry.metadata()?, None)?);
            Ok(())
        })?;
        Ok(Self(files))
    }
    /// Compare two snapshots. Also works across separate staging directories.
    pub fn diff(&self, after: &Self) -> Patch {
        let mut changes = BTreeMap::new();
        for (path, before) in &self.0 {
            let next = after.0.get(path);
            if next != Some(before) {
                changes.insert(path.clone(), (Some(before.clone()), next.cloned()));
            }
        }
        for (path, next) in &after.0 {
            if !self.0.contains_key(path) {
                changes.insert(path.clone(), (None, Some(next.clone())));
            }
        }
        Patch(changes)
    }
}

/// What a file held when a proposal started: enough to tell whether it
/// changed, without keeping its bytes.
#[derive(Clone, PartialEq)]
struct Mark {
    hash: u64,
    len: u64,
    permissions: fs::Permissions,
}
impl Mark {
    fn of(bytes: &[u8], permissions: fs::Permissions) -> Self {
        use std::hash::Hasher;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        hasher.write(bytes);
        Self { hash: hasher.finish(), len: bytes.len() as u64, permissions }
    }
}

/// The tree a proposal is made against, as one mark per file. Proposals
/// stage and compare through it, so memory holds one file at a time plus
/// the files a job changed, whatever the size of the tree.
struct Baseline(BTreeMap<PathBuf, Mark>);
impl Baseline {
    async fn capture(root: &Path) -> Result<Arc<Self>> {
        let root = root.to_owned();
        tokio::task::spawn_blocking(move || {
            let mut marks = BTreeMap::new();
            walk(&root, Path::new(""), &mut |path, entry| {
                marks.insert(path, Mark::of(&fs::read(entry.path())?, entry.metadata()?.permissions()));
                Ok(())
            })?;
            Ok(Arc::new(Self(marks)))
        })
        .await
        .map_err(|_| Error::Io)?
    }

    /// The baseline file `path` from `root`; `Conflict` when it is no
    /// longer what the baseline saw.
    fn original(&self, root: &Path, path: &Path, mark: &Mark) -> Result<FileImage> {
        match current_image(&root.join(path), None) {
            Ok(Some(image)) if Mark::of(&image.data, image.permissions.clone()) == *mark => Ok(image),
            Ok(_) | Err(Error::Invalid) => Err(Error::Conflict),
            Err(e) => Err(e),
        }
    }

    /// Copy the baseline tree from `root` into a new directory.
    async fn stage(self: &Arc<Self>, root: PathBuf) -> Result<Staged> {
        let base = self.clone();
        tokio::task::spawn_blocking(move || {
            let dir = Staged(Some(tempfile::tempdir()?));
            if dir.path().canonicalize()?.starts_with(&root) {
                return Err(Error::Invalid);
            }
            for (path, mark) in &base.0 {
                let image = base.original(&root, path, mark)?;
                let target = dir.path().join(path);
                fs::create_dir_all(target.parent().ok_or(Error::Invalid)?)?;
                fs::write(&target, &image.data)?;
                fs::set_permissions(&target, image.permissions)?;
            }
            Ok(dir)
        })
        .await
        .map_err(|_| Error::Io)?
    }

    /// The changes `stage` holds against the baseline. Only changed files
    /// are read from `root`, and only they stay in memory.
    async fn diff(self: &Arc<Self>, root: PathBuf, stage: PathBuf) -> Result<Patch> {
        let base = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut changes = BTreeMap::new();
            let mut kept = std::collections::BTreeSet::new();
            walk(&stage, Path::new(""), &mut |path, entry| {
                let after = read_image(&entry.path(), &entry.metadata()?, None)?;
                match base.0.get(&path) {
                    Some(mark) => {
                        if Mark::of(&after.data, after.permissions.clone()) != *mark {
                            let before = base.original(&root, &path, mark)?;
                            changes.insert(path.clone(), (Some(before), Some(after)));
                        }
                        kept.insert(path);
                    }
                    None => {
                        changes.insert(path, (None, Some(after)));
                    }
                }
                Ok(())
            })?;
            for (path, mark) in base.0.iter().filter(|(path, _)| !kept.contains(*path)) {
                changes.insert(path.clone(), (Some(base.original(&root, path, mark)?), None));
            }
            Ok(Patch(changes))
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
            // Only the files the patch touches are read, not the whole tree.
            for (file, (before, _)) in &patch.0 {
                match current_image(&path.join(file), before.as_ref()) {
                    Ok(current) if current == *before => {}
                    Ok(_) => return Err(Error::Conflict),
                    Err(e) => return Err(e),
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

/// A staging directory, deleted on a blocking worker: removing a large tree
/// must not hold up the async thread that drops it.
struct Staged(Option<tempfile::TempDir>);
impl Staged {
    fn path(&self) -> &Path {
        self.0.as_ref().map_or(Path::new(""), |dir| dir.path())
    }
}
impl Drop for Staged {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn_blocking(move || drop(dir));
        }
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
        let base = Baseline::capture(&root).await?;
        self.stage_candidate(&root, &base, job, checks).await
    }

    async fn stage_candidate(
        &self,
        root: &Path,
        base: &Arc<Baseline>,
        mut job: Job,
        checks: &[Validation],
    ) -> Result<Proposal> {
        let root = root.to_owned();
        let stage = base.stage(root.clone()).await?;
        job.cwd = Some(stage.path().into());
        job.transient = true;
        let mut output = self.run(job).await?;
        output.session = None;
        // Before the checks run: what they write is not part of the patch.
        let patch = base.diff(root.clone(), stage.path().to_owned()).await?;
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
        Ok(Proposal { output, patch, root })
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
        let base = Baseline::capture(&root).await?;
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
