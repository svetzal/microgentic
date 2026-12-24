//! Read-only stash inventories. Object IDs survive reflog index renumbering.
use crate::project_io::{CommandRequest, ProjectCommands, RunIo};
use serde::Serialize;
use std::process::Output;
use std::{collections::BTreeMap, path::Path, time::Duration};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Inventory {
    NotRepository,
    Captured {
        git_directory: String,
        object_ids: Vec<String>,
    },
    Unknown,
}

/// Run one read-only Git command with a timeout and no optional locks.
pub(crate) async fn git(
    commands: &dyn ProjectCommands,
    root: &Path,
    args: &[&str],
) -> Option<Output> {
    let mut request = CommandRequest::new("git", args).in_directory(root);
    request.env = vec![("LC_ALL", "C"), ("GIT_OPTIONAL_LOCKS", "0")];
    tokio::time::timeout(Duration::from_secs(10), commands.run(request))
        .await
        .ok()?
        .ok()
}

pub async fn capture(root: &Path) -> Inventory {
    capture_in(RunIo::current().project.commands.as_ref(), root).await
}

pub(crate) async fn capture_in(commands: &dyn ProjectCommands, root: &Path) -> Inventory {
    let Some(repository) = git(commands, root, &["rev-parse", "--absolute-git-dir"]).await else {
        return Inventory::Unknown;
    };
    let stashes = if repository.status.success() {
        git(commands, root, &["stash", "list", "--format=%H"]).await
    } else {
        None
    };
    inventory_from_output(repository, stashes)
}

/// The inventory in what `git rev-parse --absolute-git-dir` and then
/// `git stash list --format=%H` printed; `None` when the list did not run.
fn inventory_from_output(repository: Output, stashes: Option<Output>) -> Inventory {
    if !repository.status.success() {
        return if String::from_utf8_lossy(&repository.stderr).contains("not a git repository") {
            Inventory::NotRepository
        } else {
            Inventory::Unknown
        };
    }
    let Some(stashes) = stashes else {
        return Inventory::Unknown;
    };
    let (Ok(directory), Ok(ids)) = (
        String::from_utf8(repository.stdout),
        String::from_utf8(stashes.stdout),
    ) else {
        return Inventory::Unknown;
    };
    if !stashes.status.success() || directory.trim().is_empty() {
        return Inventory::Unknown;
    }
    let object_ids = ids.lines().map(str::to_owned).collect::<Vec<_>>();
    if object_ids
        .iter()
        .any(|id| !matches!(id.len(), 40 | 64) || !id.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Inventory::Unknown;
    }
    Inventory::Captured {
        git_directory: directory.trim().to_owned(),
        object_ids,
    }
}

#[derive(Debug, Serialize)]
pub struct Comparison {
    pub added_object_ids: Vec<String>,
    pub removed_baseline_object_ids: Vec<String>,
    pub attribution: &'static str,
    pub inventory_unknown_or_repository_changed: bool,
}

impl Comparison {
    pub fn blocks_done(&self) -> bool {
        self.inventory_unknown_or_repository_changed
            || !self.added_object_ids.is_empty()
            || !self.removed_baseline_object_ids.is_empty()
    }

    /// One line saying what differs, for the run outcome.
    pub fn summary(&self) -> String {
        format!(
            "new stash object IDs: {:?}; missing baseline stash object IDs: {:?}; inventory unknown or repository changed: {}",
            self.added_object_ids,
            self.removed_baseline_object_ids,
            self.inventory_unknown_or_repository_changed
        )
    }

    pub fn prompt(&self) -> String {
        format!(
            "DONE withheld: Git stash state differs from entry or cannot be verified. New unresolved stash object IDs: {:?}. Missing baseline stash object IDs: {:?}. Inventory unknown/repository changed: {}. Compare the current workspace with the entry inventory. Resolve new stashes explicitly and validate the actual working tree before DONE. Do not automatically pop/drop pre-existing stashes or discard work. If ownership or restoration is unclear, report FAIL. Stashes appeared during this run; shared-repository attribution is uncertain.",
            self.added_object_ids,
            self.removed_baseline_object_ids,
            self.inventory_unknown_or_repository_changed
        )
    }
}

pub fn compare(baseline: &Inventory, current: &Inventory) -> Comparison {
    let mut result = Comparison {
        added_object_ids: vec![],
        removed_baseline_object_ids: vec![],
        attribution: "appeared_during_run_shared_repository_risk_accepted",
        inventory_unknown_or_repository_changed: false,
    };
    let (before, after) = match (baseline, current) {
        (Inventory::NotRepository, Inventory::NotRepository) => return result,
        (Inventory::NotRepository, Inventory::Captured { object_ids, .. }) => {
            (&[][..], object_ids.as_slice())
        }
        (
            Inventory::Captured {
                git_directory: a,
                object_ids: before,
            },
            Inventory::Captured {
                git_directory: b,
                object_ids: after,
            },
        ) if a == b => (before.as_slice(), after.as_slice()),
        _ => {
            result.inventory_unknown_or_repository_changed = true;
            return result;
        }
    };
    // Counts also detect a second entry pointing at an identical stash object.
    let counts = |ids: &[String]| {
        let mut counts = BTreeMap::<String, usize>::new();
        for id in ids {
            *counts.entry(id.clone()).or_default() += 1;
        }
        counts
    };
    let before = counts(before);
    let after = counts(after);
    for (id, count) in &after {
        result.added_object_ids.extend(std::iter::repeat_n(
            id.clone(),
            count.saturating_sub(*before.get(id).unwrap_or(&0)),
        ));
    }
    for (id, count) in &before {
        result
            .removed_baseline_object_ids
            .extend(std::iter::repeat_n(
                id.clone(),
                count.saturating_sub(*after.get(id).unwrap_or(&0)),
            ));
    }
    result
}

pub fn entry_prompt(inventory: &Inventory) -> Option<String> {
    match inventory {
        Inventory::NotRepository => None,
        _ => Some(format!(
            "Git stash inventory at entry (captured before agent tools): {}. Preserve pre-existing stashes. Any new unresolved stash or removed baseline stash withholds DONE; restoration/disposal is an explicit agent decision, never automatic. Object IDs, not shifting stash indices, identify entries. Shared-repository attribution is uncertain.",
            serde_json::to_string(inventory).expect("stash inventory serialization")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_io::memory::Reply;
    fn known(ids: &[&str]) -> Inventory {
        Inventory::Captured {
            git_directory: "/repo/.git".into(),
            object_ids: ids.iter().map(|s| s.to_string()).collect(),
        }
    }
    #[test]
    fn existing_stashes_and_index_reordering_do_not_block() {
        assert!(!compare(&known(&["a", "b"]), &known(&["b", "a"])).blocks_done());
    }
    #[test]
    fn identifies_added_removed_and_duplicate_entries() {
        let delta = compare(&known(&["a", "b"]), &known(&["a", "a", "c"]));
        assert_eq!(delta.added_object_ids, ["a", "c"]);
        assert_eq!(delta.removed_baseline_object_ids, ["b"]);
        assert!(delta.blocks_done());
    }
    #[test]
    fn unknown_or_replaced_repository_fails_closed() {
        assert!(compare(&Inventory::Unknown, &known(&[])).blocks_done());
        assert!(compare(&known(&[]), &Inventory::NotRepository).blocks_done());
        assert!(!compare(&Inventory::NotRepository, &Inventory::NotRepository).blocks_done());
        assert!(compare(&Inventory::NotRepository, &known(&["a"])).blocks_done());
    }
    #[test]
    fn git_output_becomes_an_inventory_or_stays_unknown() {
        let directory = || Reply::exit(0).stdout("/repo/.git\n").output();
        let listed = |ids: &str| {
            inventory_from_output(directory(), Some(Reply::exit(0).stdout(ids).output()))
        };
        let (short, long) = ("a1".repeat(20), "b2".repeat(32));
        assert_eq!(listed(""), known(&[]));
        assert_eq!(
            listed(&format!("{short}\n{long}\n")),
            known(&[&short, &long])
        );
        for malformed in ["stash@{0}\n".to_owned(), "g1".repeat(20), "a1".repeat(19)] {
            assert_eq!(listed(&malformed), Inventory::Unknown, "{malformed}");
        }
        assert_eq!(inventory_from_output(directory(), None), Inventory::Unknown);
        assert_eq!(
            inventory_from_output(directory(), Some(Reply::exit(1).output())),
            Inventory::Unknown
        );
        let not_utf8 = Output {
            stdout: vec![0xff],
            ..Reply::exit(0).output()
        };
        assert_eq!(
            inventory_from_output(directory(), Some(not_utf8)),
            Inventory::Unknown
        );
        let empty = Reply::exit(0).stdout("\n").output();
        assert_eq!(
            inventory_from_output(empty, Some(Reply::exit(0).output())),
            Inventory::Unknown
        );
    }

    #[test]
    fn only_a_missing_repository_is_reported_as_one() {
        let failed =
            |stderr: &str| inventory_from_output(Reply::exit(128).stderr(stderr).output(), None);
        assert_eq!(
            failed("fatal: not a git repository (or any of the parent directories): .git\n"),
            Inventory::NotRepository
        );
        assert_eq!(
            failed("fatal: detected dubious ownership in repository\n"),
            Inventory::Unknown
        );
    }

    #[tokio::test]
    #[ignore = "integration: git"]
    async fn real_inventory_preserves_stashes_and_recognizes_resolution() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let run = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        };
        run(&["init"]);
        run(&["config", "user.email", "fixture@example.invalid"]);
        run(&["config", "user.name", "Fixture"]);
        std::fs::write(root.join("file"), "seed").unwrap();
        run(&["add", "file"]);
        run(&["commit", "-m", "seed"]);
        std::fs::write(root.join("file"), "prior").unwrap();
        run(&["stash", "push"]);
        let entry = capture(root).await;
        assert!(!compare(&entry, &capture(root).await).blocks_done());
        std::fs::write(root.join("file"), "new").unwrap();
        run(&["stash", "push"]);
        assert_eq!(
            compare(&entry, &capture(root).await).added_object_ids.len(),
            1
        );
        run(&["stash", "pop"]);
        assert!(!compare(&entry, &capture(root).await).blocks_done());
        run(&["stash", "drop"]);
        assert_eq!(
            compare(&entry, &capture(root).await)
                .removed_baseline_object_ids
                .len(),
            1
        );
        // Inventory operations never change the restored working file.
        assert_eq!(std::fs::read_to_string(root.join("file")).unwrap(), "new");
    }
}
