use super::{ErrorKind, FileHandle, Fs, Roots};
use anyhow::{Context as _, Result, bail, ensure};
use futures::{FutureExt as _, future::BoxFuture};
use git::repository::{GitReadProjection, GitReadSnapshot, RepoPath, projected_git_tracked_paths};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use parking_lot::{Mutex, RwLock};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs::{self, File, Metadata},
    io::{self, Read as _},
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};
use util::ResultExt as _;

const MAX_CONTROL_FILE_BYTES: u64 = 1024 * 1024;

pub(super) struct Projection(Arc<ProjectionState>);

struct ProjectionState {
    roots: Roots,
    checkout_dot_git: PathBuf,
    source: GitSource,
    fs: Arc<dyn Fs>,
    system_git: PathBuf,
    host_line_endings: LineEndings,
    current: RwLock<Arc<Snapshot>>,
    refresh_lock: Mutex<()>,
}

#[derive(PartialEq, Eq)]
struct GitSource {
    worktree: PathBuf,
    git_dir: PathBuf,
    common_dir: PathBuf,
}

struct Snapshot {
    _directory: tempfile::TempDir,
    worktree: PathBuf,
    dot_git: PathBuf,
    files: HashMap<PathBuf, FileStamp>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
    #[cfg(unix)]
    mode: u32,
}

impl FileStamp {
    fn from_metadata(metadata: &Metadata) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        Some(Self {
            size: metadata.len(),
            modified: metadata.modified().ok()?,
            created: metadata.created().ok(),
            #[cfg(unix)]
            mode: metadata.permissions().mode(),
        })
    }
}

impl Projection {
    pub(super) fn new(roots: &Roots, dot_git: &Path, fs: Arc<dyn Fs>) -> Result<Arc<Self>> {
        let source = GitSource::discover(roots, dot_git, &fs)?;
        let search_path =
            std::env::var_os("PATH").context("No system Git search path available")?;
        let executable = if cfg!(windows) { "git.exe" } else { "git" };
        let system_git = std::env::split_paths(&search_path)
            .filter(|directory| directory.is_absolute())
            .filter_map(|directory| std::fs::canonicalize(directory.join(executable)).ok())
            .find(|path| path.is_file() && !path.starts_with(&roots.project))
            .context("No system Git binary outside the writable workspace")?;
        #[cfg(windows)]
        let system_git = dunce::simplified(&system_git).to_owned();
        let initial = Snapshot::new(roots, &source)?;
        fs::write(initial.dot_git.join("HEAD"), "ref: refs/heads/main\n")?;
        let host_line_endings = LineEndings::read_host(&system_git, &initial)
            .log_err()
            .unwrap_or_default();
        fs::write(
            initial.dot_git.join("config"),
            RepositoryConfig::default().render(host_line_endings),
        )?;
        Ok(Arc::new(Self(Arc::new(ProjectionState {
            roots: roots.clone(),
            checkout_dot_git: dot_git.to_owned(),
            source,
            fs,
            system_git,
            host_line_endings,
            current: RwLock::new(Arc::new(initial)),
            refresh_lock: Mutex::new(()),
        }))))
    }

    pub(super) fn source_git_dir(&self) -> &Path {
        &self.0.source.git_dir
    }

    pub(super) fn system_git(&self) -> &Path {
        &self.0.system_git
    }
}

impl GitReadProjection for Projection {
    fn refresh(&self) -> BoxFuture<'_, Result<()>> {
        let state = self.0.clone();
        smol::unblock(move || state.refresh()).boxed()
    }

    fn snapshot(&self) -> Arc<dyn GitReadSnapshot> {
        self.0.current.read().clone()
    }
}

impl GitReadSnapshot for Snapshot {
    fn dot_git(&self) -> &Path {
        #[cfg(windows)]
        {
            // Git for Windows does not accept verbatim Windows prefixes in --git-dir.
            dunce::simplified(&self.dot_git)
        }
        #[cfg(not(windows))]
        &self.dot_git
    }
}

impl GitSource {
    fn discover(roots: &Roots, dot_git: &Path, fs: &Arc<dyn Fs>) -> Result<Self> {
        ensure!(
            dot_git.file_name() == Some(OsStr::new(".git")),
            "Expected a Git checkout"
        );
        let metadata = fs::symlink_metadata(dot_git)?;
        ensure!(!is_link(&metadata), "Linked .git entries are unsupported");
        let dot_git = roots.resolve(dot_git, true)?;
        let worktree = dot_git
            .parent()
            .context("Git checkout has no parent")?
            .to_owned();

        let (git_dir, common_dir) = if metadata.is_dir() {
            ensure!(
                !path_exists(&dot_git.join("commondir"))?,
                "A checkout's .git directory cannot refer to a separate common directory"
            );
            (dot_git.clone(), dot_git)
        } else {
            let gitfile = read_control_file(&dot_git, &worktree, fs)?;
            let target = gitfile
                .trim()
                .strip_prefix("gitdir: ")
                .context("Invalid worktree .git file")?;
            let git_dir = safe_directory(&worktree.join(target))?;
            let worktrees = git_dir
                .parent()
                .context("Invalid worktree metadata directory")?;
            ensure!(
                worktrees.file_name() == Some(OsStr::new("worktrees")),
                "Invalid worktree metadata directory"
            );
            let common_dir = worktrees
                .parent()
                .context("Missing common Git directory")?
                .to_owned();

            let commondir = read_control_file(&git_dir.join("commondir"), &git_dir, fs)?;
            ensure!(
                fs::canonicalize(git_dir.join(commondir.trim()))? == common_dir,
                "Worktree metadata points outside the repository's common Git directory"
            );
            // Trust only the Git metadata directory installed for this exact checkout.
            // The common directory alone is not a grant for sibling checkouts.
            let backlink = read_control_file(&git_dir.join("gitdir"), &git_dir, fs)?;
            ensure!(
                fs::canonicalize(git_dir.join(backlink.trim()))? == dot_git,
                "Worktree metadata does not point back to the authorized checkout"
            );
            (git_dir, common_dir)
        };

        Ok(Self {
            worktree,
            git_dir,
            common_dir,
        })
    }
}

impl ProjectionState {
    fn refresh(&self) -> Result<()> {
        let _refresh = self.refresh_lock.lock();
        ensure!(
            GitSource::discover(&self.roots, &self.checkout_dot_git, &self.fs)? == self.source,
            "The checkout's Git metadata changed location"
        );
        let previous = self.current.read().clone();
        let mut next = Snapshot::new(&self.roots, &self.source)?;
        let source = &self.source;

        for name in ["alternates", "http-alternates"] {
            ensure!(
                !path_exists(&source.common_dir.join("objects/info").join(name))?,
                "Repositories that use external Git object stores are unsupported"
            );
        }

        let config = source.common_dir.join("config");
        let mut config = if path_exists(&config)? {
            RepositoryConfig::parse(
                &read_control_file(&config, &source.common_dir, &self.fs)?,
                false,
            )?
        } else {
            RepositoryConfig::default()
        };
        if config.uses_worktree_config {
            let path = source.git_dir.join("config.worktree");
            if path_exists(&path)? {
                let worktree_config = RepositoryConfig::parse(
                    &read_control_file(&path, &source.git_dir, &self.fs)?,
                    true,
                )?;
                config.line_endings = worktree_config
                    .line_endings
                    .with_fallback(config.line_endings);
            }
        }
        fs::write(
            next.dot_git.join("config"),
            config.render(self.host_line_endings),
        )?;

        for name in ["HEAD", "index"] {
            let path = source.git_dir.join(name);
            if name == "HEAD" || path_exists(&path)? {
                next.copy_file(
                    &path,
                    &source.git_dir,
                    &Path::new(".git").join(name),
                    &previous,
                    &self.fs,
                )?;
            }
        }
        for name in ["packed-refs", "shallow", "info/exclude"] {
            let path = source.common_dir.join(name);
            if path_exists(&path)? {
                next.copy_file(
                    &path,
                    &source.common_dir,
                    &Path::new(".git").join(name),
                    &previous,
                    &self.fs,
                )?;
            }
        }
        for entry in fs::read_dir(&source.git_dir)? {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.strip_prefix("sharedindex.").is_some_and(is_object_id))
            {
                next.copy_file(
                    &entry.path(),
                    &source.git_dir,
                    &Path::new(".git").join(entry.file_name()),
                    &previous,
                    &self.fs,
                )?;
            }
        }

        next.copy_tree(
            &source.common_dir,
            Path::new("objects"),
            Path::new(".git/objects"),
            &previous,
            &self.fs,
            CopyTree::Objects,
        )?;
        if path_exists(&source.common_dir.join("refs"))? {
            next.copy_tree(
                &source.common_dir,
                Path::new("refs"),
                Path::new(".git/refs"),
                &previous,
                &self.fs,
                CopyTree::Refs,
            )?;
        }
        let tracked = if next.dot_git.join("index").is_file() {
            smol::block_on(projected_git_tracked_paths(
                &self.system_git,
                next.dot_git(),
            ))?
        } else {
            Vec::new()
        };
        next.copy_worktree(source, tracked, &previous, &self.fs)?;

        // In-flight Git readers keep their generation alive through its Arc.
        *self.current.write() = Arc::new(next);
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum CopyTree {
    Objects,
    Refs,
}

impl CopyTree {
    fn includes(self, relative: &Path, directory: bool) -> bool {
        match self {
            Self::Refs => relative
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| !name.starts_with('.') && !name.ends_with(".lock")),
            Self::Objects => {
                let mut components = relative.iter().map(OsStr::to_str);
                match (
                    components.next().flatten(),
                    components.next().flatten(),
                    components.next(),
                ) {
                    (Some("pack"), None, None) => directory,
                    (Some("pack"), Some(name), None) => {
                        !directory
                            && name
                                .strip_prefix("pack-")
                                .and_then(|name| name.split_once('.'))
                                .is_some_and(|(hash, extension)| {
                                    is_object_id(hash) && matches!(extension, "pack" | "idx")
                                })
                    }
                    (Some(prefix), None, None) => directory && prefix.len() == 2 && is_hex(prefix),
                    (Some(prefix), Some(name), None) => {
                        !directory
                            && prefix.len() == 2
                            && is_hex(prefix)
                            && matches!(name.len(), 38 | 62)
                            && is_hex(name)
                    }
                    _ => false,
                }
            }
        }
    }
}

impl Snapshot {
    fn new(roots: &Roots, source: &GitSource) -> Result<Self> {
        let temp_root = fs::canonicalize(std::env::temp_dir())?;
        ensure!(
            !temp_root.starts_with(&roots.project) && !temp_root.starts_with(&source.common_dir),
            "The Git projection directory must be outside the source project and metadata"
        );
        let directory = tempfile::Builder::new()
            .prefix("zed-web-git-")
            .tempdir_in(temp_root)?;
        let private_path = fs::canonicalize(directory.path())?;
        ensure!(
            !private_path.starts_with(&roots.project)
                && !private_path.starts_with(&source.common_dir),
            "The Git projection directory must be outside the source project and metadata"
        );
        let worktree = private_path.join("worktree");
        let dot_git = worktree.join(".git");
        fs::create_dir_all(dot_git.join("objects"))?;
        fs::create_dir_all(dot_git.join("refs"))?;
        Ok(Self {
            _directory: directory,
            worktree,
            dot_git,
            files: HashMap::new(),
        })
    }

    fn copy_file(
        &mut self,
        source: &Path,
        scope: &Path,
        destination: &Path,
        previous: &Self,
        fs: &Arc<dyn Fs>,
    ) -> Result<()> {
        let metadata = fs::symlink_metadata(source)?;
        ensure!(
            metadata.is_file() && !is_link(&metadata),
            "Git projection requires regular files"
        );
        let target = self.worktree.join(destination);
        fs::create_dir_all(target.parent().context("Missing projection directory")?)?;
        let stamp = FileStamp::from_metadata(&metadata);
        if let Some(stamp) = stamp
            && previous.files.get(destination) == Some(&stamp)
            && fs::hard_link(previous.worktree.join(destination), &target).is_ok()
        {
            // Both endpoints are private immutable snapshots. Never link a source worktree file.
            self.files.insert(destination.to_owned(), stamp);
            return Ok(());
        }

        let mut source = checked_file(source, scope, fs)?;
        let mut output = File::create_new(&target)?;
        let metadata = source.metadata()?;
        let copied = io::copy(&mut source, &mut output)?;
        ensure!(
            metadata.len() == copied,
            "A file changed size while copying the Git projection"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            output.set_permissions(fs::Permissions::from_mode(
                0o600 | metadata.permissions().mode() & 0o111,
            ))?;
        }
        if let Some(stamp) = FileStamp::from_metadata(&metadata)
            && Some(stamp) == FileStamp::from_metadata(&source.metadata()?)
        {
            self.files.insert(destination.to_owned(), stamp);
        }
        Ok(())
    }

    fn copy_tree(
        &mut self,
        scope: &Path,
        base: &Path,
        destination: &Path,
        previous: &Self,
        fs: &Arc<dyn Fs>,
        policy: CopyTree,
    ) -> Result<()> {
        let mut directories = vec![PathBuf::new()];
        while let Some(relative) = directories.pop() {
            let directory = safe_directory(&scope.join(base).join(&relative))?;
            ensure!(
                directory.starts_with(scope),
                "Git projection directory escaped its authorized root"
            );
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                let name = entry.file_name();
                if !safe_component(&name) {
                    continue;
                }
                let entry_path = relative.join(&name);
                let metadata = fs::symlink_metadata(entry.path())?;
                if is_link(&metadata) || !(metadata.is_file() || metadata.is_dir()) {
                    ensure!(
                        !policy.includes(&entry_path, true) && !policy.includes(&entry_path, false),
                        "Git metadata contains an unsupported link"
                    );
                    continue;
                }
                if !policy.includes(&entry_path, metadata.is_dir()) {
                    continue;
                }
                if metadata.is_dir() {
                    directories.push(entry_path);
                } else {
                    self.copy_file(
                        &entry.path(),
                        scope,
                        &destination.join(entry_path),
                        previous,
                        fs,
                    )?;
                }
            }
        }
        Ok(())
    }
    fn copy_worktree(
        &mut self,
        source: &GitSource,
        tracked_paths: Vec<RepoPath>,
        previous: &Self,
        fs: &Arc<dyn Fs>,
    ) -> Result<()> {
        let project = &source.worktree;
        let tracked_files: HashSet<_> = tracked_paths
            .iter()
            .map(tracked_path_key)
            .collect::<Result<_>>()?;
        let tracked_directories: HashSet<_> = tracked_files
            .iter()
            .flat_map(|path| path.ancestors().skip(1).map(Path::to_owned))
            .collect();
        let exclude = self.dot_git.join("info/exclude");
        let root_rules = if exclude.is_file() {
            let rules = read_control_file(&exclude, &self.dot_git, fs)?;
            vec![Arc::new(ignore_rules(project, &rules)?)]
        } else {
            Vec::new()
        };
        let mut directories = vec![(PathBuf::new(), root_rules, false)];
        while let Some((relative, mut rules, parent_ignored)) = directories.pop() {
            let directory = safe_directory(&project.join(&relative))?;
            ensure!(
                directory.starts_with(project),
                "Git worktree directory escaped its authorized root"
            );
            let gitignore = directory.join(".gitignore");
            if !parent_ignored
                && fs::symlink_metadata(&gitignore)
                    .is_ok_and(|metadata| metadata.is_file() && !is_link(&metadata))
            {
                let text = read_control_file(&gitignore, project, fs)?;
                rules.push(Arc::new(ignore_rules(&directory, &text)?));
            }

            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                let name = entry.file_name();
                if !safe_component(&name) {
                    continue;
                }
                let entry_path = relative.join(name);
                let path = entry.path();
                let metadata = fs::symlink_metadata(&path)?;
                if is_link(&metadata) {
                    continue;
                }
                let directory = metadata.is_dir();
                let ignored = parent_ignored
                    || rules
                        .iter()
                        .rev()
                        .find_map(|rules| {
                            let matched = rules.matched(&path, directory);
                            (!matched.is_none()).then(|| matched.is_ignore())
                        })
                        .unwrap_or_default();
                let tracked = if directory {
                    &tracked_directories
                } else {
                    &tracked_files
                };
                if ignored && !tracked.contains(&match_key(&entry_path)) {
                    continue;
                }
                if directory {
                    directories.push((entry_path, rules.clone(), ignored));
                } else if metadata.is_file() {
                    self.copy_file(&path, project, &entry_path, previous, fs)?;
                }
            }
        }
        Ok(())
    }
}

fn match_key(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        path.to_string_lossy().to_lowercase().into()
    }
    #[cfg(not(windows))]
    path.to_owned()
}

fn tracked_path_key(repo_path: &RepoPath) -> Result<PathBuf> {
    let path = repo_path.as_std_path();
    ensure!(
        repo_path
            .as_unix_str()
            .split('/')
            .all(|component| { !component.is_empty() && safe_component(OsStr::new(component)) })
            && path
                .components()
                .all(|component| matches!(component, std::path::Component::Normal(_))),
        "Git index contains an unsupported working-tree path"
    );
    Ok(match_key(path))
}

fn ignore_rules(directory: &Path, text: &str) -> Result<Gitignore> {
    let mut rules = GitignoreBuilder::new(directory);
    for line in text.lines() {
        if let Err(error) = rules.add_line(None, line) {
            log::debug!("Invalid project Git ignore rule: {error}");
        }
    }
    Ok(rules.build()?)
}

fn checked_file(path: &Path, scope: &Path, fs: &Arc<dyn Fs>) -> Result<File> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_file() && !is_link(&metadata),
        "Git projection requires regular files"
    );
    let file = File::open(path)?;
    let actual_path = file.current_path(fs)?;
    ensure!(
        file.metadata()?.is_file() && actual_path == path && actual_path.starts_with(scope),
        "Git projection file escaped its authorized root"
    );
    Ok(file)
}

fn read_control_file(path: &Path, scope: &Path, fs: &Arc<dyn Fs>) -> Result<String> {
    let mut output = String::new();
    checked_file(path, scope, fs)?
        .take(MAX_CONTROL_FILE_BYTES + 1)
        .read_to_string(&mut output)?;
    ensure!(
        output.len() as u64 <= MAX_CONTROL_FILE_BYTES,
        "Git metadata file is too large"
    );
    Ok(output)
}

fn safe_directory(path: &Path) -> Result<PathBuf> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir() && !is_link(&metadata),
        "Git projection requires ordinary directories"
    );
    Ok(fs::canonicalize(path)?)
}

fn path_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

fn safe_component(name: &OsStr) -> bool {
    if name.eq_ignore_ascii_case(".git") || name == "." || name == ".." {
        return false;
    }
    #[cfg(windows)]
    {
        let name = name.to_string_lossy();
        if name.ends_with(['.', ' ']) || name.contains([':', '\\']) {
            return false;
        }
        let stem = name
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end_matches(' ')
            .to_ascii_lowercase();
        if matches!(
            stem.as_str(),
            "aux" | "con" | "conin$" | "conout$" | "nul" | "prn"
        ) || stem
            .strip_prefix("com")
            .or_else(|| stem.strip_prefix("lpt"))
            .is_some_and(|number| {
                matches!(
                    number,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        {
            return false;
        }
    }
    true
}

fn is_hex(value: &str) -> bool {
    value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn is_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && is_hex(value)
}

#[derive(Clone, Copy, Default)]
struct LineEndings {
    autocrlf: Option<&'static str>,
    eol: Option<&'static str>,
}

impl LineEndings {
    fn read_host(system_git: &Path, snapshot: &Snapshot) -> Result<Self> {
        // An empty private Git directory prevents discovery of project configuration.
        let mut command = util::command::new_std_command(system_git);
        command
            .env_clear()
            .current_dir(snapshot._directory.path())
            .arg("--no-pager")
            .arg("--git-dir")
            .arg(snapshot.dot_git())
            .args([
                "config",
                "--no-includes",
                "--show-scope",
                "--null",
                "--get-regexp",
                "^core[.](autocrlf|eol)$",
            ]);
        for key in [
            "SystemRoot",
            "HOME",
            "HOMEDRIVE",
            "HOMEPATH",
            "USERPROFILE",
            "XDG_CONFIG_HOME",
            "GIT_CONFIG_SYSTEM",
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_NOSYSTEM",
        ] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        let output = command.output().context("Reading host Git line endings")?;
        let mut settings = Self::default();
        if output.status.code() == Some(1) && output.stdout.is_empty() {
            return Ok(settings);
        }
        ensure!(
            output.status.success(),
            "Reading host Git line endings failed: {}",
            output.status
        );
        let output = String::from_utf8_lossy(&output.stdout);
        let mut entries = output.split_terminator('\0');
        while let Some(scope) = entries.next() {
            let entry = entries.next().context("Missing scoped Git config entry")?;
            if matches!(scope, "system" | "global") {
                let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
                if let Some(key) = key.strip_prefix("core.") {
                    settings.set(key, &value.to_ascii_lowercase());
                }
            }
        }
        Ok(settings)
    }

    fn set(&mut self, key: &str, value: &str) {
        match (key, value) {
            ("autocrlf", "true" | "yes" | "on" | "1") => self.autocrlf = Some("true"),
            ("autocrlf", "false" | "no" | "off" | "0" | "") => self.autocrlf = Some("false"),
            ("autocrlf", "input") => self.autocrlf = Some("input"),
            ("eol", "lf") => self.eol = Some("lf"),
            ("eol", "crlf") => self.eol = Some("crlf"),
            ("eol", "native") => self.eol = Some("native"),
            _ => {}
        }
    }

    fn with_fallback(self, fallback: Self) -> Self {
        Self {
            autocrlf: self.autocrlf.or(fallback.autocrlf),
            eol: self.eol.or(fallback.eol),
        }
    }
}

#[derive(Default)]
struct RepositoryConfig {
    sha256: bool,
    line_endings: LineEndings,
    uses_worktree_config: bool,
    filemode: Option<&'static str>,
    ignorecase: Option<&'static str>,
    symlinks: Option<&'static str>,
}

impl RepositoryConfig {
    fn parse(source: &str, line_endings_only: bool) -> Result<Self> {
        let mut result = Self::default();
        let mut section = String::new();
        for line in source.lines().map(str::trim) {
            if line.starts_with('[') {
                section = line
                    .split_once(']')
                    .map_or("", |(name, _)| &name[1..])
                    .to_ascii_lowercase();
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                let key = line.split(['#', ';']).next().unwrap_or_default().trim();
                match (section.as_str(), key.to_ascii_lowercase().as_str()) {
                    ("core", "autocrlf") => result.line_endings.set("autocrlf", "true"),
                    ("extensions", "worktreeconfig") if !line_endings_only => {
                        result.uses_worktree_config = true
                    }
                    _ => {}
                }
                continue;
            };
            let value = value
                .split(['#', ';'])
                .next()
                .unwrap_or_default()
                .trim()
                .trim_matches('"')
                .to_ascii_lowercase();
            let boolean = match value.as_str() {
                "true" | "yes" | "on" | "1" => Some("true"),
                "false" | "no" | "off" | "0" => Some("false"),
                _ => None,
            };
            let key = key.trim().to_ascii_lowercase();
            match (section.as_str(), key.as_str()) {
                ("core", "autocrlf" | "eol") => result.line_endings.set(&key, &value),
                _ if line_endings_only => {}
                ("core", "filemode") => result.filemode = boolean,
                ("core", "ignorecase") => result.ignorecase = boolean,
                ("core", "symlinks") => result.symlinks = boolean,
                ("extensions", "worktreeconfig") => {
                    result.uses_worktree_config = boolean == Some("true")
                }
                ("extensions", "objectformat") => match value.as_str() {
                    "sha1" => result.sha256 = false,
                    "sha256" => result.sha256 = true,
                    _ => bail!("Unsupported Git object format"),
                },
                ("extensions", "refstorage") if value != "files" => {
                    bail!("Unsupported Git reference storage")
                }
                _ => {}
            }
        }
        Ok(result)
    }

    fn render(&self, host_line_endings: LineEndings) -> String {
        let line_endings = self.line_endings.with_fallback(host_line_endings);
        let mut config = format!(
            "[core]\n\trepositoryformatversion = {}\n\tbare = false\n\tfilemode = {}\n\tignorecase = {}\n",
            u8::from(self.sha256),
            self.filemode
                .unwrap_or(if cfg!(windows) { "false" } else { "true" }),
            self.ignorecase
                .unwrap_or(if cfg!(windows) { "true" } else { "false" }),
        );
        for (key, value) in [
            ("autocrlf", line_endings.autocrlf),
            ("eol", line_endings.eol),
            ("symlinks", self.symlinks),
        ] {
            if let Some(value) = value {
                config.push_str(&format!("\t{key} = {value}\n"));
            }
        }
        if self.sha256 {
            config.push_str("[extensions]\n\tobjectformat = sha256\n");
        }
        config
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RealFs;
    use gpui::App;

    fn repository(path: &Path) -> Result<PathBuf> {
        let dot_git = path.join(".git");
        fs::create_dir_all(dot_git.join("objects/pack"))?;
        fs::create_dir_all(dot_git.join("refs/heads"))?;
        fs::write(dot_git.join("HEAD"), "ref: refs/heads/main\n")?;
        fs::write(
            dot_git.join("refs/heads/main"),
            "0123456789012345678901234567890123456789\n",
        )?;
        Ok(dot_git)
    }

    #[gpui::test]
    fn private_git_snapshots_copy_versions_and_omit_source_configuration(cx: &App) {
        let test = || -> Result<()> {
            let source = tempfile::tempdir()?;
            let project = source.path().join("project");
            let dot_git = repository(&project)?;
            fs::write(
                dot_git.join("config"),
                "[core]\n\tautocrlf = input\n\thooksPath = elsewhere\n[include]\n\tpath = outside\n",
            )?;
            fs::create_dir_all(project.join("nested/.git"))?;
            fs::write(project.join("nested/.git/config"), "secret")?;
            fs::create_dir_all(project.join("target"))?;
            fs::write(project.join("target/artifact"), "ignored data")?;
            fs::write(project.join(".gitignore"), "target/\n")?;
            fs::write(project.join("file"), "before")?;
            let roots = Roots::new(&project, &[])?;
            let projection = Projection::new(
                &roots,
                &dot_git,
                RealFs::new(None, cx.background_executor().clone()),
            )?;
            projection.0.refresh()?;
            let before = projection.snapshot();
            let before_worktree = before
                .dot_git()
                .parent()
                .context("Missing projected worktree")?;
            let config = fs::read_to_string(before.dot_git().join("config"))?;
            assert!(config.contains("autocrlf = input"));
            assert!(!config.contains("elsewhere") && !config.contains("outside"));
            assert!(!before_worktree.join("nested/.git").exists());
            assert!(!before_worktree.join("target").exists());
            assert_eq!(fs::read_to_string(before_worktree.join("file"))?, "before");

            fs::write(project.join("file"), "current contents")?;
            projection.0.refresh()?;
            let after = projection.snapshot();
            let after_worktree = after
                .dot_git()
                .parent()
                .context("Missing projected worktree")?;
            assert_eq!(
                fs::read_to_string(after_worktree.join("file"))?,
                "current contents"
            );
            assert_eq!(fs::read_to_string(before_worktree.join("file"))?, "before");
            assert!(after.dot_git().join("refs/heads/main").is_file());
            assert!(!after_worktree.starts_with(&roots.project));
            Ok(())
        };
        test().expect("project the authorized Git checkout");
    }

    #[gpui::test]
    fn linked_metadata_requires_reciprocal_paths_and_omits_siblings(cx: &App) {
        let test = || -> Result<()> {
            let source = tempfile::tempdir()?;
            let common_dir = repository(&source.path().join("main"))?;
            fs::write(
                common_dir.join("config"),
                "[core]\n\tautocrlf = true\n\teol = crlf\n[extensions]\n\tworktreeConfig = true\n",
            )?;
            let working_dir = source.path().join("linked");
            fs::create_dir(&working_dir)?;
            let dot_git = working_dir.join(".git");
            let metadata = common_dir.join("worktrees/name");
            fs::create_dir_all(&metadata)?;
            fs::write(metadata.join("commondir"), "../..\n")?;
            fs::write(metadata.join("HEAD"), "ref: refs/heads/linked\n")?;
            fs::write(
                metadata.join("config.worktree"),
                "[core]\n\tautocrlf = false\n[include]\n\tpath = elsewhere\n[extensions]\n\tobjectFormat = unused\n",
            )?;
            let empty_index = [
                68, 73, 82, 67, 0, 0, 0, 2, 0, 0, 0, 0, 57, 216, 144, 19, 158, 229, 53, 108, 126,
                245, 114, 33, 108, 235, 205, 39, 170, 65, 249, 223,
            ];
            fs::write(metadata.join("index"), empty_index)?;
            fs::write(&dot_git, format!("gitdir: {}\n", metadata.display()))?;
            fs::write(common_dir.join("unrelated-secret"), "secret")?;
            fs::write(
                metadata.join("gitdir"),
                common_dir.join("wrong-checkout").display().to_string(),
            )?;
            let roots = Roots::new(&working_dir, &[])?;
            let fs: Arc<dyn Fs> = RealFs::new(None, cx.background_executor().clone());
            assert!(Projection::new(&roots, &dot_git, fs.clone()).is_err());

            fs::write(metadata.join("gitdir"), format!("{}\n", dot_git.display()))?;
            let projection = Projection::new(&roots, &dot_git, fs)?;
            projection.0.refresh()?;
            let snapshot = projection.snapshot();
            assert_eq!(
                fs::read_to_string(snapshot.dot_git().join("HEAD"))?,
                "ref: refs/heads/linked\n"
            );
            assert_eq!(fs::read(snapshot.dot_git().join("index"))?, empty_index);
            let config = fs::read_to_string(snapshot.dot_git().join("config"))?;
            assert!(config.contains("autocrlf = false"));
            assert!(config.contains("eol = crlf"));
            assert!(!config.contains("elsewhere"));
            assert!(snapshot.dot_git().join("refs/heads/main").is_file());
            assert!(!snapshot.dot_git().join("gitdir").exists());
            assert!(!snapshot.dot_git().join("commondir").exists());
            assert!(!snapshot.dot_git().join("worktrees").exists());
            assert!(!snapshot.dot_git().join("unrelated-secret").exists());

            fs::create_dir_all(common_dir.join("objects/info"))?;
            fs::write(common_dir.join("objects/info/alternates"), "outside")?;
            assert!(projection.0.refresh().is_err());
            assert_eq!(snapshot.dot_git(), projection.snapshot().dot_git());
            Ok(())
        };
        test().expect("project reciprocal Git worktree metadata");
    }
}
