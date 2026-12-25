//! What the tools can see of the workspace: scope path rules, ignore rules,
//! directory trees and file snapshots, all read through [`ProjectFiles`].

use super::{FileFingerprint, ToolScope};
use crate::project_io::{DirectoryEntry, FileInfo, ProjectFiles};
use anyhow::{Context, Result, anyhow, bail};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::io::BufRead;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

const MAX_SHELL_MUTATION_HASH_BYTES: u64 = 2_000_000;

/// Shared workspace visibility policy for model-facing file tools and
/// mutation sensing. Rules are reloaded per operation so a newly-created
/// `.gitignore` takes effect immediately.
pub(super) struct WorkspaceIgnore {
    gitignore: Gitignore,
}

#[derive(Debug)]
pub(super) struct PathRule {
    pub(super) path: PathBuf,
    pub(super) recursive: bool,
}

pub(super) struct TreeCollectContext<'a> {
    pub(super) scope: &'a ToolScope,
    pub(super) max_depth: usize,
    pub(super) max_entries: usize,
    pub(super) include_hidden: bool,
    pub(super) ignore: WorkspaceIgnore,
}

/// A directory's children in path order.
fn sorted_children(files: &dyn ProjectFiles, dir: &Path) -> Result<Vec<DirectoryEntry>> {
    let mut children = files
        .list(dir)
        .with_context(|| format!("reading directory {}", dir.display()))?
        .into_iter()
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("collecting directory {}", dir.display()))?;
    children.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(children)
}

pub(super) fn collect_tree(
    context: &mut TreeCollectContext<'_>,
    dir: &Path,
    depth: usize,
    entries: &mut Vec<Value>,
    truncated: &mut bool,
) -> Result<()> {
    if depth > context.max_depth || entries.len() >= context.max_entries {
        *truncated = true;
        return Ok(());
    }
    let children = sorted_children(context.scope.files(), dir)?;
    for child in children {
        if entries.len() >= context.max_entries {
            *truncated = true;
            return Ok(());
        }
        let name = child.path.file_name().unwrap_or_default().to_string_lossy();
        if !context.include_hidden && name.starts_with('.') {
            continue;
        }
        let path = child.path;
        let metadata = child
            .info
            .with_context(|| format!("reading metadata {}", path.display()))?;
        if context
            .ignore
            .is_ignored(context.scope, &path, metadata.is_dir())?
        {
            continue;
        }
        if !context.scope.is_read_allowed_by_scope(&path) {
            continue;
        }
        let kind = if metadata.is_dir() {
            "dir"
        } else if metadata.is_file() {
            "file"
        } else {
            "other"
        };
        entries.push(json!({
            "path": context.scope.relative_display(&path),
            "kind": kind,
            "depth": depth,
            "size_bytes": if metadata.is_file() { Some(metadata.len) } else { None },
        }));
        if metadata.is_dir() && depth < context.max_depth {
            collect_tree(context, &path, depth + 1, entries, truncated)?;
        }
    }
    Ok(())
}

fn load_gitignore(files: &dyn ProjectFiles, root: &Path) -> Result<Gitignore> {
    let path = root.join(".gitignore");
    let content = if files.is_file(&path) {
        files
            .read(&path)
            .map_err(|error| anyhow!("loading {0}: {0}: {error}", path.display()))?
    } else {
        Vec::new()
    };
    parse_gitignore(root, &path, &content)
}

/// Rules from the text of the ignore file at `path`, as
/// `GitignoreBuilder::add` reads them from disk: a byte order mark is
/// skipped, and every bad line is reported with its number.
fn parse_gitignore(root: &Path, path: &Path, content: &[u8]) -> Result<Gitignore> {
    let mut builder = GitignoreBuilder::new(root);
    let mut problems = Vec::new();
    for (index, line) in content.lines().enumerate() {
        let added = line.map_err(|error| error.to_string()).and_then(|line| {
            let line = if index == 0 {
                line.trim_start_matches('\u{feff}')
            } else {
                &line
            };
            builder
                .add_line(Some(path.to_path_buf()), line)
                .map(drop)
                .map_err(|error| error.to_string())
        });
        if let Err(problem) = added {
            problems.push(format!("{}: line {}: {problem}", path.display(), index + 1));
        }
    }
    if !problems.is_empty() {
        bail!("loading {}: {}", path.display(), problems.join("\n"));
    }
    builder
        .build()
        .with_context(|| format!("loading gitignore rules from {}", root.display()))
}

impl WorkspaceIgnore {
    pub(super) fn load(files: &dyn ProjectFiles, root: &Path) -> Result<Self> {
        Ok(Self {
            gitignore: load_gitignore(files, root)?,
        })
    }

    pub(super) fn is_ignored(&self, scope: &ToolScope, path: &Path, is_dir: bool) -> Result<bool> {
        let relative = scope.relative_path(path)?;
        if relative == Path::new(".") || relative == Path::new(".gitignore") {
            return Ok(false);
        }

        let components = relative
            .components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name),
                _ => None,
            })
            .collect::<Vec<_>>();
        let directory_components = if is_dir {
            components.as_slice()
        } else {
            &components[..components.len().saturating_sub(1)]
        };
        if directory_components
            .iter()
            .any(|name| scope.profile().is_ignored_dir(&name.to_string_lossy()))
        {
            return Ok(true);
        }

        let mut ancestor = PathBuf::new();
        for name in directory_components {
            ancestor.push(name);
            if self
                .gitignore
                .matched(scope.root.join(&ancestor), true)
                .is_ignore()
            {
                return Ok(true);
            }
        }

        Ok(self.gitignore.matched(path, is_dir).is_ignore())
    }
}

/// Which visible files a snapshot keeps.
pub(super) struct SnapshotFilter<'a> {
    /// Keep a file by its project-relative path.
    pub(super) include: &'a dyn Fn(&str) -> bool,
    /// Absolute paths (files or directories) to skip entirely.
    pub(super) excluded: &'a [PathBuf],
    /// Stop with an error beyond this many kept files.
    pub(super) max_files: Option<usize>,
}

pub(super) fn collect_snapshot(
    scope: &ToolScope,
    dir: &Path,
    ignore: &WorkspaceIgnore,
    filter: &SnapshotFilter<'_>,
    snapshot: &mut BTreeMap<String, FileFingerprint>,
) -> Result<()> {
    let children = sorted_children(scope.files(), dir)?;
    for child in children {
        let path = child.path;
        if filter
            .excluded
            .iter()
            .any(|excluded| path.starts_with(excluded))
        {
            continue;
        }
        let metadata = child
            .info
            .with_context(|| format!("reading metadata {}", path.display()))?;
        if ignore.is_ignored(scope, &path, metadata.is_dir())? {
            continue;
        }
        if !scope.is_read_allowed_by_scope(&path) {
            continue;
        }
        if metadata.is_dir() {
            collect_snapshot(scope, &path, ignore, filter, snapshot)?;
        } else if metadata.is_file() {
            let relative = scope.relative_display(&path);
            if (filter.include)(&relative) {
                if let Some(max) = filter.max_files
                    && snapshot.len() >= max
                {
                    bail!("more than {max} files; changes not tracked");
                }
                snapshot.insert(relative, file_fingerprint(scope.files(), &path, &metadata)?);
            }
        }
    }
    Ok(())
}

fn file_fingerprint(
    files: &dyn ProjectFiles,
    path: &Path,
    metadata: &FileInfo,
) -> Result<FileFingerprint> {
    let modified_nanos = metadata
        .modified
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos());
    let content_hash = if metadata.len <= MAX_SHELL_MUTATION_HASH_BYTES {
        let bytes = files
            .read(path)
            .with_context(|| format!("hashing {}", path.display()))?;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hasher);
        Some(hasher.finish())
    } else {
        None
    };
    Ok(FileFingerprint {
        len: metadata.len,
        modified_nanos,
        content_hash,
    })
}

pub(super) fn changed_shell_mutation_paths(
    before: &BTreeMap<String, FileFingerprint>,
    after: &BTreeMap<String, FileFingerprint>,
) -> Vec<String> {
    let mut paths = before.keys().chain(after.keys()).collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    paths
        .into_iter()
        .filter(|path| before.get(*path) != after.get(*path))
        .cloned()
        .collect()
}

pub(super) fn parse_path_rules(values: Vec<String>) -> Result<Vec<PathRule>> {
    values
        .into_iter()
        .map(|value| {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                bail!("packet scope path must not be empty");
            }
            let (raw_path, recursive) = trimmed
                .strip_suffix("/**")
                .map(|path| (path, true))
                .unwrap_or((trimmed, false));
            let path = Path::new(raw_path);
            if path.is_absolute() {
                bail!("packet scope path must be relative: {trimmed}");
            }
            for component in path.components() {
                match component {
                    Component::Normal(_) | Component::CurDir => {}
                    _ => bail!("packet scope path escapes root: {trimmed}"),
                }
            }
            Ok(PathRule {
                path: if raw_path == "." {
                    PathBuf::from(".")
                } else {
                    PathBuf::from(raw_path)
                },
                recursive,
            })
        })
        .collect()
}

impl PathRule {
    pub(super) fn matches(&self, path: &Path) -> bool {
        if self.recursive {
            self.path == Path::new(".") || path == self.path || path.starts_with(&self.path)
        } else {
            path == self.path
        }
    }

    pub(super) fn is_descendant_of(&self, path: &Path) -> bool {
        self.path.starts_with(path)
    }
}
