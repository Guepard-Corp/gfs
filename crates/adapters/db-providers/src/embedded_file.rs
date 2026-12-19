//! Where an embedded engine's database file is inside a workspace.
//!
//! Shared by every provider whose database is a file the user's own process
//! writes (SQLite, DuckDB). The checks here are the ones a snapshot depends on:
//! the file must be inside the directory the storage layer copies, must not be
//! a symlink (`cp` would copy the link), and must be unambiguous. One copy, so
//! a guard fixed for one engine cannot stay broken in another.

use std::path::{Path, PathBuf};

use gfs_domain::ports::database_provider::{ConnectionParams, LOCAL_DATA_DIR_ENV, ProviderError};

/// Whether the workspace already holds a database, and where.
///
/// Kept distinct so "nothing has been written yet" — a legitimate state for a
/// fresh repository — cannot be confused with "there is a database and I did
/// not find it", which must never be treated as success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Located {
    Existing(PathBuf),
    Absent(PathBuf),
}

impl Located {
    pub(crate) fn into_path(self) -> PathBuf {
        match self {
            Located::Existing(p) | Located::Absent(p) => p,
        }
    }
}

/// Whether `path` is a symbolic link, without following it.
pub(crate) fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// Resolve `p` as far as the filesystem allows, and lexically for the rest.
///
/// `canonicalize` fails outright on a path that does not exist — which is the
/// normal case for a database GFS has not seen written yet. Falling back to the
/// raw path then compares an unresolved candidate against a resolved root, and
/// on macOS, where `/tmp` and `/var` are symlinks into `/private`, a file
/// genuinely inside the workspace reads as outside it.
///
/// So the longest existing ANCESTOR is canonicalised and the remaining names
/// are appended. `.` and `..` are removed first, because a path that cannot be
/// canonicalised keeps them, and `<workspace>/../etc/passwd` starts with
/// `<workspace>` as a string while naming somewhere else entirely.
pub(crate) fn resolved(p: &Path) -> PathBuf {
    if let Ok(real) = p.canonicalize() {
        return real;
    }

    let mut lexical = PathBuf::new();
    for component in p.components() {
        match component {
            std::path::Component::ParentDir => {
                // At the root this is a no-op, which is what POSIX does too.
                lexical.pop();
            }
            std::path::Component::CurDir => {}
            other => lexical.push(other.as_os_str()),
        }
    }

    let mut trailing: Vec<std::ffi::OsString> = Vec::new();
    let mut current: &Path = &lexical;
    while let (Some(parent), Some(name)) = (current.parent(), current.file_name()) {
        trailing.push(name.to_os_string());
        if let Ok(real) = parent.canonicalize() {
            let mut out = real;
            out.extend(trailing.iter().rev());
            return out;
        }
        current = parent;
    }
    lexical
}

pub(crate) fn locked_databases()
-> std::sync::MutexGuard<'static, std::collections::HashSet<PathBuf>> {
    static LOCKED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> =
        std::sync::LazyLock::new(Default::default);
    LOCKED.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether `candidate` lies inside `root`.
///
/// Both sides go through [`resolved`], so `..`, a symlinked workspace, a
/// database that does not exist yet and differing but equivalent spellings all
/// compare correctly.
pub(crate) fn is_within(root: &Path, candidate: &Path) -> bool {
    resolved(candidate).starts_with(resolved(root))
}

/// How one engine names and recognises its database file.
pub(crate) struct FileLayout {
    /// Engine name for messages, e.g. `"SQLite"`.
    pub engine: &'static str,
    /// Conventional filename inside the workspace data directory.
    pub filename: &'static str,
    /// Escape hatch naming the database file outright, read from
    /// [`ConnectionParams`] and then the process environment.
    pub env_override: &'static str,
    /// Whether a regular file is this engine's database, by content.
    pub is_database: fn(&Path) -> bool,
}

impl FileLayout {
    /// Absolute path of the database file.
    ///
    /// Normally the workspace data directory the caller supplied, joined with
    /// this provider's filename — the caller deliberately does not know the
    /// filename. [`FileLayout::env_override`] overrides it outright.
    /// Where this workspace's database is, and whether it exists yet.
    ///
    /// Resolution order: an explicit override, then the conventional
    /// [`FileLayout::filename`], then a single database file discovered anywhere under the
    /// workspace, then "none yet".
    ///
    /// Discovery matters because GFS does not create the database — the user's
    /// application does, under whatever name and in whatever directory it
    /// likes. Rails 7.1 keeps it at `storage/development.sqlite3`, a
    /// SUBDIRECTORY, which is why the search recurses: a top-level-only scan
    /// resolved that layout to "nothing here", so the snapshot guard never ran
    /// and a mid-transaction copy was recorded as a commit, with an empty
    /// schema attached, as though it were the truth.
    ///
    /// Everything this returns must lie inside the directory the storage layer
    /// is about to copy. A path outside it would be locked and inspected but
    /// never snapshotted, so the commit would describe a file it does not
    /// contain. That holds for every way in, the explicit override included:
    /// the workspace directory is required precisely so there is always
    /// something to check containment against.
    pub(crate) fn resolve(
        &self,
        params: &ConnectionParams,
    ) -> std::result::Result<Located, ProviderError> {
        // Required, including when an explicit override is supplied. Making it
        // optional there left one entry shape with no containment check at all:
        // a caller passing only the override got a database locked, read and
        // schema-captured from outside whatever directory was being
        // snapshotted. The guard was not wrong in that shape, it was absent.
        let dir = params
            .get_env(LOCAL_DATA_DIR_ENV)
            .map(Path::new)
            .ok_or_else(|| ProviderError::MissingEnvVar(LOCAL_DATA_DIR_ENV.to_string()))?;

        // A path that exists but is not a regular file is a mistake worth
        // reporting. Treating it as "nothing here yet" would reintroduce the
        // silent no-op this resolver exists to remove.
        let at = |p: PathBuf| -> std::result::Result<Located, ProviderError> {
            if is_symlink(&p) {
                // `cp` copies the link, not the target, so a symlinked database
                // would be committed as a live pointer: mutate the target and
                // the "snapshot" changes; delete it and the snapshot is
                // unreadable.
                return Err(ProviderError::InvalidParams(format!(
                    "'{}' is a symbolic link. GFS snapshots the workspace by copying it, \
                     and a link is copied as a link, not as what it points at — so the \
                     commit would contain no data, and later checkouts would return \
                     whatever that file says at the time rather than what was committed. \
                     Move the database, or the directory holding it, into the workspace",
                    p.display()
                )));
            }
            if p.is_file() {
                Ok(Located::Existing(p))
            } else if p.exists() {
                Err(ProviderError::InvalidParams(format!(
                    "'{}' is not a regular file, so it cannot be a {} database",
                    p.display(),
                    self.engine
                )))
            } else {
                Ok(Located::Absent(p))
            }
        };

        // An explicit choice wins, but is still checked for the one property
        // the caller cannot waive: it has to be in what gets snapshotted. This
        // also catches a stale value, since the workspace directory changes on
        // every checkout while an absolute override does not.
        if let Some(explicit) = params
            .get_env(self.env_override)
            .map(str::to_string)
            .or_else(|| std::env::var(self.env_override).ok())
            .filter(|v| !v.trim().is_empty())
        {
            let chosen = PathBuf::from(explicit);
            if !is_within(dir, &chosen) {
                return Err(ProviderError::InvalidParams(format!(
                    "{} points at '{}', which is outside the workspace '{}'. \
                     Only files inside the workspace are snapshotted, so that database \
                     would be locked and read but never committed. If this value is left \
                     over from an earlier checkout, unset it",
                    self.env_override,
                    chosen.display(),
                    dir.display()
                )));
            }
            return at(chosen);
        }

        let conventional = dir.join(self.filename);
        if conventional.exists() || is_symlink(&conventional) {
            return at(conventional);
        }

        let mut found = Vec::new();
        self.collect(dir, 0, &mut found);
        found.sort();

        match found.len() {
            0 => Ok(Located::Absent(conventional)),
            // Through `at`, not straight to `Existing`: discovery is the one
            // way in that used to skip every check `at` performs, so a
            // discovered symlink was accepted as the database.
            1 => at(found.remove(0)),
            _ => {
                let names: Vec<_> = found
                    .iter()
                    .map(|p| {
                        p.strip_prefix(dir)
                            .unwrap_or(p)
                            .to_string_lossy()
                            .into_owned()
                    })
                    .collect();
                Err(ProviderError::InvalidParams(format!(
                    "the workspace holds {} {} databases ({}); GFS cannot tell which one \
                     to version. Keep one in the workspace, or set {} to choose",
                    names.len(),
                    self.engine,
                    names.join(", "),
                    self.env_override
                )))
            }
        }
    }

    /// Collect every database of this engine under `dir`, recursively.
    ///
    /// Recursion is what finds a Rails-style `storage/development.sqlite3`. Depth
    /// is capped and symlinked directories are not followed, so a cyclic or
    /// pathological tree cannot hang a commit. Errors are ignored deliberately:
    /// an unreadable subdirectory should narrow the search, not fail it — the
    /// ambiguity check below still refuses when the result is not a single file.
    fn collect(&self, dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        const MAX_DEPTH: usize = 16;
        if depth > MAX_DEPTH {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if is_symlink(&path) {
                // Not followed for the snapshot — `cp` copies the link, not what it
                // points at — but a link that LEADS to a database is reported, so
                // the caller refuses instead of concluding the workspace is empty.
                //
                // The previous guard here was `entry.metadata()`, which on Unix is
                // `symlink_metadata`: `is_file()` is false for every symlink, so
                // this arm never once fired. A symlinked database was silently
                // skipped, discovery answered "nothing here", and the commit ran
                // with no snapshot guard over a directory holding only the link —
                // reporting success with an empty snapshot and an empty schema.
                if self.leads_to_a_database(&path, depth) {
                    out.push(path);
                }
                continue;
            }
            match entry.file_type() {
                Ok(t) if t.is_dir() => self.collect(&path, depth + 1, out),
                Ok(t) if t.is_file() && (self.is_database)(&path) => out.push(path),
                _ => {}
            }
        }
    }

    /// Whether `link` reaches a database of this engine, directly or through a directory.
    ///
    /// Both shapes have to be caught, and the second is why this is not simply a
    /// file test. Rails 7.1 keeps its database in `storage/`, and a deployment that
    /// symlinks that directory somewhere persistent is ordinary — the link is then
    /// the only thing in the workspace, `cp` copies the link, and the commit
    /// contains nothing.
    ///
    /// `depth` is the caller's, so a link cycle (`a -> .`) terminates on the same
    /// budget as ordinary recursion rather than spinning.
    fn leads_to_a_database(&self, link: &Path, depth: usize) -> bool {
        let Ok(target) = std::fs::metadata(link) else {
            // A broken link points at nothing, so it hides nothing.
            return false;
        };
        if target.is_file() {
            // `is_database` goes through `Path::is_file`, which follows.
            return (self.is_database)(link);
        }
        if target.is_dir() {
            let mut found = Vec::new();
            self.collect(link, depth + 1, &mut found);
            return !found.is_empty();
        }
        false
    }
}

const CONFINED_DOT_COMMANDS: &[&str] = &[
    ".databases",
    ".dump",
    ".headers",
    ".indexes",
    ".mode",
    ".nullvalue",
    ".schema",
    ".separator",
    ".tables",
    ".width",
];

pub(crate) fn refuse_unlisted_dot_command(
    client: &str,
    query: &str,
) -> std::result::Result<(), ProviderError> {
    let unlisted = query
        .lines()
        .filter(|line| line.starts_with('.'))
        .filter_map(|line| line.split_whitespace().next())
        .find(|command| !CONFINED_DOT_COMMANDS.contains(command));
    match unlisted {
        Some(command) => Err(ProviderError::InvalidParams(format!(
            "the {client} command '{command}' is not available here; a line may start with \
             SQL or one of {}",
            CONFINED_DOT_COMMANDS.join(", ")
        ))),
        None => Ok(()),
    }
}
