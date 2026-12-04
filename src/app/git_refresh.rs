use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use tracing::warn;

use super::{App, GIT_REMOTE_STATUS_REFRESH_INTERVAL, GIT_REPO_DISCOVERY_REFRESH_INTERVAL};
use crate::events::AppEvent;
use crate::workspace::{
    GitSpaceMetadata, GitStatusCacheEntry, GitStatusRefreshDemand, WorkspaceGitStatus,
};

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkspaceGitRefreshItem {
    workspace_id: String,
    resolved_identity_cwd: PathBuf,
    cache_key_hint: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkspaceGitRefreshTarget {
    workspace_id: String,
    resolved_identity_cwd: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkspaceGitRefreshJob {
    cache_key: PathBuf,
    cached: Option<GitStatusCacheEntry>,
    targets: Vec<WorkspaceGitRefreshTarget>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkspaceGitRefreshOutput {
    results: Vec<WorkspaceGitStatus>,
    cache_updates: Vec<(PathBuf, GitStatusCacheEntry)>,
}

impl App {
    pub(crate) fn refresh_restored_workspace_git_metadata(&mut self) {
        if self.state.workspaces.is_empty() {
            return;
        }
        // Another machine's folders: branch and worktree display read its Git
        // through hc, never through a client-local path.
        if self.terminal_factory.is_saved_source() {
            self.request_git_identity_refresh(Instant::now());
            return;
        }
        self.pending_restored_worktree_spaces = self
            .state
            .workspaces
            .iter()
            .filter_map(|workspace| {
                workspace
                    .worktree_space
                    .clone()
                    .map(|space| (workspace.id.clone(), space))
            })
            .collect();
        let now = Instant::now();
        self.start_restored_worktree_validation(now);
        self.request_git_identity_refresh(now);
        // Start once even without an attached TUI or sidebar Git tokens. Reuse
        // the single detached worker so stalled I/O cannot block server shutdown.
        self.start_git_status_refresh_if_due(now);
    }

    pub(crate) fn start_restored_worktree_validation(&mut self, now: Instant) {
        self.restored_worktree_validation_retry_at = None;
        if self.terminal_factory.is_saved_source() {
            return;
        }
        let jobs = Arc::new(self.pending_restored_worktree_spaces.clone());
        let next = Arc::new(AtomicUsize::new(0));
        let worker_count = jobs.len().min(4);
        let mut started = 0;
        // These one-shot checks are independent of the optional Git cache. A
        // stalled checkout keeps its slot; never retry it on each refresh tick.
        for _ in 0..worker_count {
            let jobs = Arc::clone(&jobs);
            let next = Arc::clone(&next);
            let event_tx = self.event_tx.clone();
            let spawned = crate::thread_spawn::spawn_named("herdr-worktree-check", move || {
                while let Some((workspace_id, expected)) =
                    jobs.get(next.fetch_add(1, Ordering::Relaxed))
                {
                    let valid =
                        crate::persist::restored_worktree_space_membership(Some(expected.clone()))
                            .is_some();
                    if event_tx
                        .blocking_send(AppEvent::RestoredWorktreeSpaceChecked {
                            workspace_id: workspace_id.clone(),
                            expected: expected.clone(),
                            valid,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            });
            match spawned {
                Ok(_) => started += 1,
                Err(err) => {
                    warn!(err = %err, "failed to spawn restored worktree check thread");
                }
            }
        }
        // Any started worker drains the shared queue. With none, memberships
        // stay unvalidated (worktree actions keep waiting) and we retry later.
        if worker_count > 0 && started == 0 {
            self.restored_worktree_validation_retry_at =
                Some(now + GIT_REMOTE_STATUS_REFRESH_INTERVAL);
        }
    }

    pub(crate) fn start_git_status_refresh_if_due(&mut self, now: Instant) {
        let Some(deadline) = self.git_refresh_deadline() else {
            return;
        };

        if now < deadline {
            return;
        }

        let refresh_repo_discovery = self.git_identity_refresh_requested
            || now.saturating_duration_since(self.last_git_repo_discovery_refresh)
                >= GIT_REPO_DISCOVERY_REFRESH_INTERVAL;
        let workspaces = self.workspace_git_refresh_items(refresh_repo_discovery);

        if workspaces.is_empty() {
            self.last_git_remote_status_refresh = now;
            self.git_identity_refresh_requested = false;
            self.git_refresh_spawn_retry_pending = false;
            return;
        }

        let event_tx = self.event_tx.clone();
        let cache = self.git_status_cache.clone();
        let mut demand = self.git_refresh_demand();
        if self.git_identity_refresh_requested {
            demand.branch = true;
        }
        // Another machine's folders: git runs there, through its core.
        if self.terminal_factory.is_saved_source() {
            let dirs: Vec<String> = workspaces
                .iter()
                .map(|item| item.resolved_identity_cwd.display().to_string())
                .collect();
            let started = self.terminal_factory.exec_on_source(
                vec!["sh".into(), "-c".into(), REMOTE_GIT_SCRIPT.into()],
                remote_git_input(&dirs),
                REMOTE_GIT_TIMEOUT_SECS,
                event_tx,
                move |output| {
                    let results = match output {
                        Ok(stdout) => remote_git_statuses(&workspaces, &stdout, demand),
                        Err(error) => {
                            tracing::debug!(%error, "git status of another machine's folders unavailable");
                            Vec::new()
                        }
                    };
                    AppEvent::GitStatusRefreshed {
                        results,
                        cache_updates: Vec::new(),
                    }
                },
            );
            self.last_git_remote_status_refresh = now;
            if started {
                self.git_refresh_in_flight = true;
                self.git_identity_refresh_requested = false;
                self.git_refresh_spawn_retry_pending = false;
            } else {
                // The source is not connected yet; keep the request and retry
                // after the normal interval instead of dropping it.
                self.git_refresh_spawn_retry_pending = true;
            }
            return;
        }
        let spawned = crate::thread_spawn::spawn_named("herdr-git-refresh", move || {
            let output =
                refresh_workspace_git_statuses_with_cache_and_demand(workspaces, &cache, demand);
            let _ = event_tx.blocking_send(AppEvent::GitStatusRefreshed {
                results: output.results,
                cache_updates: output.cache_updates,
            });
        });
        if let Err(err) = spawned {
            // Keep the pending requests and retry after the normal interval.
            warn!(err = %err, "failed to spawn git refresh thread; retrying later");
            self.last_git_remote_status_refresh = now;
            self.git_refresh_spawn_retry_pending = true;
            return;
        }
        self.git_refresh_spawn_retry_pending = false;
        self.git_refresh_in_flight = true;
        self.git_identity_refresh_requested = false;
        if refresh_repo_discovery {
            self.last_git_repo_discovery_refresh = now;
        }
    }

    pub(crate) fn request_git_identity_refresh(&mut self, now: Instant) {
        self.git_identity_refresh_requested = true;
        self.mark_git_status_refresh_due(now);
    }

    pub(crate) fn mark_git_status_refresh_due(&mut self, now: Instant) {
        self.git_status_cache
            .retain(|_, entry| entry.fingerprint.is_some());
        if self.git_refresh_in_flight {
            self.git_refresh_due_after_in_flight = true;
            return;
        }
        self.last_git_remote_status_refresh = now
            .checked_sub(GIT_REMOTE_STATUS_REFRESH_INTERVAL)
            .unwrap_or(now);
        self.git_refresh_due_after_in_flight = false;
    }

    pub(crate) fn git_refresh_deadline(&self) -> Option<Instant> {
        (!self.git_refresh_in_flight
            && !self.state.workspaces.is_empty()
            && (self.git_identity_refresh_requested || !self.git_refresh_demand().is_empty()))
        .then_some(self.last_git_remote_status_refresh + GIT_REMOTE_STATUS_REFRESH_INTERVAL)
    }

    fn git_refresh_demand(&self) -> GitStatusRefreshDemand {
        let mut demand = GitStatusRefreshDemand::default();
        for token in self.state.sidebar_spaces.rows.iter().flatten() {
            match token.parts().0 {
                crate::config::SpaceSidebarToken::Branch => demand.branch = true,
                crate::config::SpaceSidebarToken::GitStatus => demand.ahead_behind = true,
                _ => {}
            }
        }
        demand
    }

    fn workspace_git_refresh_items(
        &self,
        refresh_repo_discovery: bool,
    ) -> Vec<WorkspaceGitRefreshItem> {
        self.state
            .workspaces
            .iter()
            .filter_map(|ws| {
                let cwd =
                    ws.resolved_identity_cwd_from(&self.state.terminals, &self.terminal_runtimes)?;
                let cache_key_hint = (!refresh_repo_discovery && ws.cached_identity_cwd == cwd)
                    .then(|| ws.cached_git_status_key.clone());
                Some(WorkspaceGitRefreshItem {
                    workspace_id: ws.id.clone(),
                    resolved_identity_cwd: cwd,
                    cache_key_hint,
                })
            })
            .collect()
    }
}

/// Run on another machine: for each folder read from stdin (one per line),
/// one line `G<TAB>top<TAB>branch<TAB>ahead<TAB>behind<TAB>git_dir<TAB>common_dir`
/// (ahead/behind empty without an upstream), or `N` outside a git repository.
/// The last two fields keep worktree display on the checkout's own machine;
/// nothing here is resolved against the client's local paths.
const REMOTE_GIT_SCRIPT: &str = r#"while IFS= read -r d; do
  if info=$(git -C "$d" rev-parse --show-toplevel --absolute-git-dir --git-common-dir 2>/dev/null); then
    top=$(printf '%s\n' "$info" | sed -n '1p')
    git_dir=$(printf '%s\n' "$info" | sed -n '2p')
    common_dir=$(printf '%s\n' "$info" | sed -n '3p')
    b=$(git -C "$d" symbolic-ref --short -q HEAD 2>/dev/null || git -C "$d" rev-parse --short HEAD 2>/dev/null)
    ahead=
    behind=
    if ab=$(git -C "$d" rev-list --left-right --count 'HEAD...@{upstream}' 2>/dev/null); then
      ahead=$(printf '%s\n' "$ab" | tr -s ' \t' '\t' | cut -f1)
      behind=$(printf '%s\n' "$ab" | tr -s ' \t' '\t' | cut -f2)
    fi
    top=$(cd "$top" 2>/dev/null && pwd -P) || top=$top
    git_dir=$(cd "$git_dir" 2>/dev/null && pwd -P) || git_dir=$git_dir
    case "$common_dir" in
      /*) ;;
      *) common_dir="$d/$common_dir" ;;
    esac
    common_dir=$(cd "$common_dir" 2>/dev/null && pwd -P) || common_dir=$common_dir
    printf 'G\t%s\t%s\t%s\t%s\t%s\t%s\n' "$top" "$b" "$ahead" "$behind" "$git_dir" "$common_dir"
  else
    printf 'N\n'
  fi
done"#;
const REMOTE_GIT_TIMEOUT_SECS: u64 = 20;

fn remote_git_input(dirs: &[String]) -> Vec<u8> {
    let mut input = Vec::new();
    for dir in dirs {
        // A folder name with a line break cannot be sent one per line.
        input.extend_from_slice(dir.replace('\n', "").as_bytes());
        input.push(b'\n');
    }
    input
}

/// The workspaces' statuses from `REMOTE_GIT_SCRIPT`'s output, in order. A
/// workspace keeps the name its folder gives it.
fn remote_git_statuses(
    items: &[WorkspaceGitRefreshItem],
    stdout: &[u8],
    demand: GitStatusRefreshDemand,
) -> Vec<WorkspaceGitStatus> {
    let text = String::from_utf8_lossy(stdout);
    items
        .iter()
        .zip(text.lines())
        .map(|(item, line)| {
            let mut fields = line.split('\t');
            let (top, branch, ahead_behind, git_dir, common_dir) = match fields.next() {
                Some("G") => {
                    let top = fields
                        .next()
                        .filter(|top| !top.is_empty())
                        .map(PathBuf::from);
                    let branch = fields
                        .next()
                        .filter(|branch| !branch.is_empty())
                        .map(str::to_owned);
                    let ahead = fields.next().and_then(|n| n.trim().parse::<usize>().ok());
                    let behind = fields.next().and_then(|n| n.trim().parse::<usize>().ok());
                    let git_dir = fields
                        .next()
                        .filter(|path| !path.is_empty())
                        .map(PathBuf::from);
                    let common_dir = fields
                        .next()
                        .filter(|path| !path.is_empty())
                        .map(PathBuf::from);
                    (top, branch, ahead.zip(behind), git_dir, common_dir)
                }
                _ => (None, None, None, None, None),
            };
            let space = match (top.as_deref(), git_dir.as_deref(), common_dir.as_deref()) {
                (Some(top), Some(git_dir), Some(common_dir)) => {
                    Some(remote_git_space(top, git_dir, common_dir))
                }
                _ => None,
            };
            let status_cache_key = top
                .clone()
                .unwrap_or_else(|| item.resolved_identity_cwd.clone());
            WorkspaceGitStatus {
                workspace_id: item.workspace_id.clone(),
                resolved_identity_cwd: item.resolved_identity_cwd.clone(),
                status_cache_key,
                demand,
                auto_label: crate::workspace::fallback_label_from_cwd(&item.resolved_identity_cwd),
                branch: branch.filter(|_| demand.branch),
                ahead_behind: ahead_behind.filter(|_| demand.ahead_behind),
                space,
            }
        })
        .collect()
}

/// Worktree identity from the source's own Git facts. These are the source's
/// absolute paths; they are display provenance, never client-local locations.
fn remote_git_space(top: &Path, git_dir: &Path, common_dir: &Path) -> GitSpaceMetadata {
    let repo_name = common_dir
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| match name {
            ".git" | ".bare" => common_dir
                .parent()
                .and_then(|parent| parent.file_name())
                .and_then(|name| name.to_str())
                .unwrap_or("repo")
                .to_owned(),
            _ => name.to_owned(),
        })
        .unwrap_or_else(|| "repo".to_owned());
    GitSpaceMetadata {
        key: common_dir.display().to_string(),
        checkout_key: top.display().to_string(),
        repo_name,
        repo_root: top.to_path_buf(),
        is_linked_worktree: git_dir != common_dir,
    }
}

fn deduplicate_git_refresh_items(
    items: Vec<WorkspaceGitRefreshItem>,
    cache: &HashMap<PathBuf, GitStatusCacheEntry>,
) -> Vec<WorkspaceGitRefreshJob> {
    let mut indexes = HashMap::<PathBuf, usize>::new();
    let mut jobs = Vec::<WorkspaceGitRefreshJob>::new();

    for item in items {
        let reconcile = item.cache_key_hint.is_none();
        let cache_key = item.cache_key_hint.unwrap_or_else(|| {
            crate::workspace::git_status_cache_key(&item.resolved_identity_cwd)
                .unwrap_or_else(|| item.resolved_identity_cwd.clone())
        });
        let target = WorkspaceGitRefreshTarget {
            workspace_id: item.workspace_id,
            resolved_identity_cwd: item.resolved_identity_cwd,
        };
        if let Some(&index) = indexes.get(&cache_key) {
            jobs[index].cached = jobs[index].cached.take().filter(|_| !reconcile);
            jobs[index].targets.push(target);
            continue;
        }

        let cached = cache.get(&cache_key).filter(|_| !reconcile).cloned();
        indexes.insert(cache_key.clone(), jobs.len());
        jobs.push(WorkspaceGitRefreshJob {
            cache_key,
            cached,
            targets: vec![target],
        });
    }

    jobs
}

fn refresh_workspace_git_statuses_with_cache_and_demand(
    items: Vec<WorkspaceGitRefreshItem>,
    cache: &HashMap<PathBuf, GitStatusCacheEntry>,
    demand: GitStatusRefreshDemand,
) -> WorkspaceGitRefreshOutput {
    let mut results = Vec::new();
    let mut cache_updates = Vec::new();

    for job in deduplicate_git_refresh_items(items, cache) {
        let (snapshot, cache_entry) = crate::workspace::git_status_snapshot_for_cwd_with_demand(
            &job.cache_key,
            job.cached.as_ref(),
            demand,
        );
        if let Some(cache_entry) = cache_entry {
            cache_updates.push((job.cache_key.clone(), cache_entry));
        }
        results.extend(job.targets.into_iter().map(move |target| {
            snapshot.clone().into_workspace_status(
                target.workspace_id,
                target.resolved_identity_cwd,
                job.cache_key.clone(),
                demand,
            )
        }));
    }

    WorkspaceGitRefreshOutput {
        results,
        cache_updates,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::Workspace;

    #[test]
    fn another_machines_git_statuses_come_back_in_order() {
        let item = |id: &str, cwd: &str| WorkspaceGitRefreshItem {
            workspace_id: id.into(),
            resolved_identity_cwd: PathBuf::from(cwd),
            cache_key_hint: None,
        };
        let items = [
            item("w1", "/home/u/repo/sub"),
            item("w2", "/home/u/plain"),
            item("w3", "/home/u/nowhere"),
        ];
        let stdout = b"G\t/home/u/repo\tmain\t2\t1\t/home/u/repo/.git\t/home/u/repo/.git\nN\nG\t/home/u/other\tdev\t\t\t/home/u/other/.git\t/home/u/other/.git\n";
        let statuses = remote_git_statuses(&items, stdout, GitStatusRefreshDemand::ALL);
        assert_eq!(statuses.len(), 3);
        assert_eq!(statuses[0].branch.as_deref(), Some("main"));
        assert_eq!(statuses[0].ahead_behind, Some((2, 1)));
        assert_eq!(statuses[0].status_cache_key, PathBuf::from("/home/u/repo"));
        // Named by its folder, as before.
        assert_eq!(statuses[0].auto_label, "sub");
        let space = statuses[0].space.as_ref().expect("source git space");
        assert_eq!(space.key, "/home/u/repo/.git");
        assert_eq!(space.repo_name, "repo");
        assert_eq!(space.repo_root, PathBuf::from("/home/u/repo"));
        assert!(!space.is_linked_worktree);
        assert_eq!(statuses[1].branch, None);
        assert_eq!(statuses[1].space, None, "outside a repository");
        assert_eq!(statuses[2].branch.as_deref(), Some("dev"));
        assert_eq!(statuses[2].ahead_behind, None, "no upstream");
        assert_eq!(
            statuses[2].space.as_ref().map(|space| space.key.as_str()),
            Some("/home/u/other/.git")
        );
        // Only what is shown is kept.
        let branch_only = GitStatusRefreshDemand {
            branch: true,
            ahead_behind: false,
        };
        assert_eq!(
            remote_git_statuses(&items, stdout, branch_only)[0].ahead_behind,
            None
        );
        assert_eq!(
            remote_git_input(&["/a".into(), "/b\nc".into()]),
            b"/a\n/bc\n".to_vec()
        );
    }

    #[test]
    fn another_machines_linked_worktree_is_a_worktree_space() {
        let item = WorkspaceGitRefreshItem {
            workspace_id: "feature".into(),
            resolved_identity_cwd: PathBuf::from("/srv/app/wt/feature"),
            cache_key_hint: None,
        };
        let stdout =
            b"G\t/srv/app/wt/feature\tfeature\t\t\t/srv/app/.git/worktrees/feature\t/srv/app/.git\n";
        let statuses = remote_git_statuses(&[item], stdout, GitStatusRefreshDemand::ALL);
        let space = statuses[0].space.as_ref().expect("source git space");
        assert_eq!(space.key, "/srv/app/.git");
        assert_eq!(space.checkout_key, "/srv/app/wt/feature");
        assert_eq!(space.repo_name, "app");
        assert_eq!(space.repo_root, PathBuf::from("/srv/app/wt/feature"));
        assert!(space.is_linked_worktree);
    }

    #[cfg(unix)]
    #[test]
    fn remote_git_script_reports_branch_and_worktree_space() {
        use std::io::Write as _;

        let root = std::env::temp_dir().join(format!(
            "herdr-remote-git-script-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let repo = root.join("repo");
        let linked = root.join("wt-feature");
        std::fs::create_dir_all(&repo).expect("create repo");
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .expect("run git");
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "test"]);
        std::fs::write(repo.join("README.md"), "x\n").expect("write readme");
        git(&["add", "README.md"]);
        git(&["commit", "-qm", "init"]);
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["worktree", "add", "-q"])
            .arg(&linked)
            .args(["-b", "feature"])
            .output()
            .expect("run git worktree add");
        assert!(
            output.status.success(),
            "git worktree add: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let input = format!("{}\n{}\n", repo.display(), linked.display());
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg(REMOTE_GIT_SCRIPT)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("run remote git script");
        child
            .stdin
            .take()
            .expect("script stdin")
            .write_all(input.as_bytes())
            .expect("write script input");
        let output = child.wait_with_output().expect("script output");

        let items = [
            WorkspaceGitRefreshItem {
                workspace_id: "parent".into(),
                resolved_identity_cwd: repo.clone(),
                cache_key_hint: None,
            },
            WorkspaceGitRefreshItem {
                workspace_id: "feature".into(),
                resolved_identity_cwd: linked.clone(),
                cache_key_hint: None,
            },
        ];
        let statuses = remote_git_statuses(&items, &output.stdout, GitStatusRefreshDemand::ALL);
        let canonical_repo = std::fs::canonicalize(&repo).expect("canonical repo");
        let canonical_linked = std::fs::canonicalize(&linked).expect("canonical linked worktree");
        let common = std::fs::canonicalize(repo.join(".git")).expect("canonical common dir");
        assert!(statuses[0].branch.is_some(), "default branch");
        let parent = statuses[0].space.as_ref().expect("parent space");
        assert_eq!(parent.key, common.display().to_string());
        assert_eq!(parent.repo_root, canonical_repo);
        assert!(!parent.is_linked_worktree);
        assert_eq!(statuses[1].branch.as_deref(), Some("feature"));
        let child = statuses[1].space.as_ref().expect("linked space");
        assert_eq!(child.key, parent.key);
        assert_eq!(child.checkout_key, canonical_linked.display().to_string());
        assert!(child.is_linked_worktree);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn git_refresh_deduplicates_workspaces_with_same_cache_key() {
        let repo =
            std::env::temp_dir().join(format!("herdr-git-refresh-dedupe-{}", std::process::id()));
        let nested = repo.join("nested");
        let other = repo.join("other");
        std::fs::create_dir_all(&nested).expect("create nested dir");
        std::fs::create_dir_all(&other).expect("create other dir");
        std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .arg("init")
            .output()
            .expect("run git init");

        let output = refresh_workspace_git_statuses_with_cache_and_demand(
            vec![
                WorkspaceGitRefreshItem {
                    workspace_id: "one".into(),
                    resolved_identity_cwd: nested.clone(),
                    cache_key_hint: None,
                },
                WorkspaceGitRefreshItem {
                    workspace_id: "two".into(),
                    resolved_identity_cwd: other.clone(),
                    cache_key_hint: None,
                },
            ],
            &HashMap::new(),
            GitStatusRefreshDemand::ALL,
        );

        assert_eq!(output.cache_updates.len(), 1);
        assert_eq!(
            output.cache_updates[0].0,
            std::fs::canonicalize(&repo).expect("canonical repo path")
        );
        assert_eq!(output.results.len(), 2);
        assert_eq!(output.results[0].workspace_id, "one");
        assert_eq!(output.results[0].resolved_identity_cwd, nested);
        assert_eq!(output.results[1].workspace_id, "two");
        assert_eq!(output.results[1].resolved_identity_cwd, other);

        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn shared_root_repo_refresh_keeps_workspace_specific_fallback_labels() {
        let cache_key = PathBuf::from("/");
        let cached = GitStatusCacheEntry {
            fingerprint: None,
            retry_after: Some(Instant::now() + std::time::Duration::from_secs(30)),
            snapshot: crate::workspace::WorkspaceGitStatusSnapshot {
                auto_label: "/".into(),
                branch: Some("main".into()),
                ahead_behind: None,
                space: Some(crate::workspace::GitSpaceMetadata {
                    key: "/.git".into(),
                    checkout_key: "/".into(),
                    repo_name: "repo".into(),
                    repo_root: cache_key.clone(),
                    is_linked_worktree: false,
                }),
            },
        };
        let items = ["alpha", "beta"]
            .into_iter()
            .map(|name| WorkspaceGitRefreshItem {
                workspace_id: name.into(),
                resolved_identity_cwd: cache_key.join(name),
                cache_key_hint: Some(cache_key.clone()),
            })
            .collect();

        let output = refresh_workspace_git_statuses_with_cache_and_demand(
            items,
            &HashMap::from([(cache_key, cached)]),
            GitStatusRefreshDemand::ALL,
        );

        assert_eq!(output.cache_updates.len(), 1);
        assert_eq!(output.results.len(), 2);
        assert_eq!(output.results[0].auto_label, "alpha");
        assert_eq!(output.results[1].auto_label, "beta");
        assert_eq!(output.results[0].branch.as_deref(), Some("main"));
        assert_eq!(output.results[1].branch.as_deref(), Some("main"));
    }

    #[test]
    fn git_refresh_item_collection_does_not_discover_uncached_cwd() {
        let mut app = test_app(&crate::config::Config::default());
        let cwd = std::env::temp_dir().join(format!("herdr-uncached-cwd-{}", std::process::id()));
        let mut ws = Workspace::test_new("test");
        ws.identity_cwd = cwd.clone();
        ws.tabs.clear();
        app.state.workspaces.push(ws);

        let items = app.workspace_git_refresh_items(false);

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].resolved_identity_cwd, cwd);
        assert_eq!(items[0].cache_key_hint, None);
    }

    #[test]
    fn git_refresh_item_collection_reuses_matching_cached_key() {
        let mut app = test_app(&crate::config::Config::default());
        let cwd = PathBuf::from("/repo/deep/nested");
        let cache_key = PathBuf::from("/repo");
        let mut ws = Workspace::test_new("test");
        ws.identity_cwd = cwd.clone();
        ws.cached_identity_cwd = cwd;
        ws.cached_git_status_key = cache_key.clone();
        ws.tabs.clear();
        app.state.workspaces.push(ws);

        let items = app.workspace_git_refresh_items(false);

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].cache_key_hint, Some(cache_key));
    }

    #[test]
    fn periodic_repo_discovery_ignores_cached_key_hints() {
        let mut app = test_app(&crate::config::Config::default());
        let cwd = PathBuf::from("/repo/deep/nested");
        let mut ws = Workspace::test_new("test");
        ws.identity_cwd = cwd.clone();
        ws.cached_identity_cwd = cwd;
        ws.cached_git_status_key = PathBuf::from("/repo");
        ws.tabs.clear();
        app.state.workspaces.push(ws);

        let items = app.workspace_git_refresh_items(true);

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].cache_key_hint, None);
        let cache_key = items[0].resolved_identity_cwd.clone();
        let cached = GitStatusCacheEntry {
            fingerprint: None,
            retry_after: None,
            snapshot: crate::workspace::WorkspaceGitStatusSnapshot {
                auto_label: "stale".into(),
                branch: None,
                ahead_behind: None,
                space: None,
            },
        };
        let jobs = deduplicate_git_refresh_items(items, &HashMap::from([(cache_key, cached)]));
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].cached, None);
    }

    #[test]
    fn failed_git_refresh_spawn_retries_after_interval() {
        let mut config = crate::config::Config::default();
        config.ui.sidebar.spaces.rows = vec![vec![crate::config::SpaceSidebarToken::Workspace]];
        let mut app = test_app(&config);
        app.state.workspaces.push(Workspace::test_new("test"));
        let now = Instant::now();
        app.request_git_identity_refresh(now);

        crate::thread_spawn::test_hook::fail_next_spawns(1);
        app.start_git_status_refresh_if_due(now);

        assert!(!app.git_refresh_in_flight);
        assert!(app.git_identity_refresh_requested);
        assert_eq!(
            app.git_refresh_deadline(),
            Some(now + GIT_REMOTE_STATUS_REFRESH_INTERVAL)
        );

        let retry_at = now + GIT_REMOTE_STATUS_REFRESH_INTERVAL;
        app.start_git_status_refresh_if_due(retry_at);
        assert!(app.git_refresh_in_flight);
        assert!(!app.git_identity_refresh_requested);
    }

    #[test]
    fn failed_restored_worktree_check_spawns_keep_spaces_pending_and_retry() {
        let mut app = test_app(&crate::config::Config::default());
        let mut workspace = Workspace::test_new("restored");
        let membership = crate::workspace::WorktreeSpaceMembership {
            key: "repo".into(),
            label: "repo".into(),
            repo_root: "/nonexistent/repo".into(),
            checkout_path: "/nonexistent/repo".into(),
            is_linked_worktree: false,
        };
        workspace.worktree_space = Some(membership.clone());
        app.pending_restored_worktree_spaces
            .push((workspace.id.clone(), membership.clone()));
        app.state.workspaces.push(workspace);

        let now = Instant::now();
        crate::thread_spawn::test_hook::fail_next_spawns(1);
        app.start_restored_worktree_validation(now);

        assert_eq!(app.pending_restored_worktree_spaces.len(), 1);
        let retry_at = now + GIT_REMOTE_STATUS_REFRESH_INTERVAL;
        assert_eq!(app.restored_worktree_validation_retry_at, Some(retry_at));
        assert!(app
            .next_headless_loop_deadline_with_git_refresh(now, false, false)
            .is_some_and(|deadline| deadline <= retry_at));

        app.start_restored_worktree_validation(retry_at);
        assert_eq!(app.restored_worktree_validation_retry_at, None);
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let event = loop {
            match app.event_rx.try_recv() {
                Ok(event @ AppEvent::RestoredWorktreeSpaceChecked { .. }) => break event,
                Ok(_) => {}
                Err(_) => {
                    assert!(Instant::now() < deadline, "validation retry never reported");
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        };
        app.handle_internal_event(event);
        assert!(app.pending_restored_worktree_spaces.is_empty());
        assert_eq!(app.state.workspaces[0].worktree_space, Some(membership));
    }

    #[test]
    fn cwd_identity_refresh_runs_once_without_sidebar_git_tokens() {
        let mut config = crate::config::Config::default();
        config.ui.sidebar.spaces.rows = vec![vec![crate::config::SpaceSidebarToken::Workspace]];
        let mut app = test_app(&config);
        app.state.workspaces.push(Workspace::test_new("test"));
        let now = Instant::now();

        app.request_git_identity_refresh(now);

        assert!(app.git_refresh_deadline().is_some());
        app.start_git_status_refresh_if_due(now);
        assert!(app.git_refresh_in_flight);
        assert!(!app.git_identity_refresh_requested);
    }

    #[tokio::test]
    async fn restored_workspace_metadata_refresh_runs_once_without_sidebar_git_tokens() {
        let repo =
            std::env::temp_dir().join(format!("herdr-restored-git-refresh-{}", std::process::id()));
        let nested = repo.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(repo.join(".git/objects")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let mut config = crate::config::Config::default();
        config.ui.sidebar.spaces.rows = vec![vec![crate::config::SpaceSidebarToken::Workspace]];
        let mut app = test_app(&config);
        let mut workspace = Workspace::test_new("restored");
        workspace.identity_cwd = nested.clone();
        workspace.worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: "replaced-repo".into(),
            label: "old".into(),
            repo_root: repo.clone(),
            checkout_path: repo.clone(),
            is_linked_worktree: false,
        });
        app.state.workspaces.push(workspace);
        app.state.active = Some(0);
        app.state.ensure_test_terminals();
        for terminal in app.state.terminals.values_mut() {
            terminal.cwd = nested.clone();
        }
        app.state.assert_invariants_for_test();

        app.refresh_restored_workspace_git_metadata();
        assert!(app.git_refresh_in_flight);
        assert_eq!(app.pending_restored_worktree_spaces.len(), 1);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while app.git_refresh_in_flight || !app.pending_restored_worktree_spaces.is_empty() {
                let event = app.event_rx.recv().await.expect("Git worker completion");
                app.handle_internal_event(event);
            }
        })
        .await
        .expect("restored Git metadata refresh completes");

        let workspace = &app.state.workspaces[0];
        assert_eq!(workspace.cached_git_branch.as_deref(), Some("main"));
        assert_eq!(
            workspace.cached_auto_label,
            repo.file_name().unwrap().to_string_lossy()
        );
        assert!(workspace.cached_git_space.is_some());
        assert!(workspace.worktree_space.is_none());
        assert!(app.pending_restored_worktree_spaces.is_empty());
        assert!(app.state.session_dirty);
        assert_eq!(app.git_refresh_deadline(), None);
        app.start_git_status_refresh_if_due(Instant::now());
        assert!(!app.git_refresh_in_flight);
        app.state.assert_invariants_for_test();
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn due_git_refresh_does_not_start_without_sidebar_consumer() {
        let mut config = crate::config::Config::default();
        config.ui.sidebar.spaces.rows = vec![vec![crate::config::SpaceSidebarToken::Workspace]];
        let mut app = test_app(&config);
        app.state.workspaces.push(Workspace::test_new("test"));
        let now = Instant::now();
        app.last_git_remote_status_refresh = now - GIT_REMOTE_STATUS_REFRESH_INTERVAL;

        app.start_git_status_refresh_if_due(now);

        assert!(!app.git_refresh_in_flight);
        assert!(app.event_rx.try_recv().is_err());
    }

    #[test]
    fn restored_worktree_validation_notifies_only_matching_rejections() {
        let mut app = test_app(&crate::config::Config::default());
        app.state = crate::app::AppState::test_with_adversarial_identity_state();
        let workspace_id = app.state.workspaces[0].id.clone();
        let expected = crate::workspace::WorktreeSpaceMembership {
            key: "saved".into(),
            label: "saved".into(),
            repo_root: "/repo".into(),
            checkout_path: "/checkout".into(),
            is_linked_worktree: true,
        };
        app.state.workspaces[0].worktree_space = Some(expected.clone());
        app.pending_restored_worktree_spaces
            .push((workspace_id.clone(), expected.clone()));
        app.handle_internal_event(AppEvent::RestoredWorktreeSpaceChecked {
            workspace_id: workspace_id.clone(),
            expected: expected.clone(),
            valid: true,
        });
        assert!(app.pending_restored_worktree_spaces.is_empty());
        assert!(app.event_hub.events_after(0).is_empty());
        assert_eq!(
            app.state.workspaces[0].worktree_space,
            Some(expected.clone())
        );

        let stale = crate::workspace::WorktreeSpaceMembership {
            key: "stale".into(),
            ..expected.clone()
        };
        app.handle_internal_event(AppEvent::RestoredWorktreeSpaceChecked {
            workspace_id: workspace_id.clone(),
            expected: stale,
            valid: false,
        });
        assert!(app.event_hub.events_after(0).is_empty());
        app.handle_internal_event(AppEvent::RestoredWorktreeSpaceChecked {
            workspace_id,
            expected,
            valid: false,
        });
        let events = app.event_hub.events_after(0);
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].1.event,
            crate::api::schema::EventKind::WorkspaceUpdated
        );
        assert!(app.state.workspaces[0].worktree_space.is_none());
        app.state.assert_invariants_for_test();
    }

    #[test]
    fn git_refresh_demand_matches_sidebar_rows() {
        let cases = [
            (
                crate::config::SpaceSidebarToken::Workspace,
                GitStatusRefreshDemand::default(),
            ),
            (
                crate::config::SpaceSidebarToken::Branch,
                GitStatusRefreshDemand {
                    branch: true,
                    ahead_behind: false,
                },
            ),
            (
                crate::config::SpaceSidebarToken::GitStatus,
                GitStatusRefreshDemand {
                    branch: false,
                    ahead_behind: true,
                },
            ),
        ];

        for (token, expected) in cases {
            let mut config = crate::config::Config::default();
            config.ui.sidebar.spaces.rows = vec![vec![token.clone()]];
            let mut app = test_app(&config);
            app.state.workspaces.push(Workspace::test_new("test"));

            assert_eq!(app.git_refresh_demand(), expected, "token: {token:?}");
            assert_eq!(
                app.git_refresh_deadline().is_some(),
                !expected.is_empty(),
                "token: {token:?}"
            );
        }
    }

    #[test]
    fn unnamed_linked_worktree_does_not_force_periodic_branch_refresh() {
        let mut config = crate::config::Config::default();
        config.ui.sidebar.spaces.rows = vec![vec![crate::config::SpaceSidebarToken::Workspace]];
        let mut app = test_app(&config);
        let mut child = Workspace::test_new("test");
        child.custom_name = None;
        child.worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: "repo".into(),
            label: "repo".into(),
            repo_root: "/repo".into(),
            checkout_path: "/repo-worktree".into(),
            is_linked_worktree: true,
        });
        app.state.workspaces.push(child);

        assert_eq!(app.git_refresh_deadline(), None);
    }

    #[test]
    fn custom_named_linked_worktree_does_not_require_branch_refresh() {
        let mut config = crate::config::Config::default();
        config.ui.sidebar.spaces.rows = vec![vec![crate::config::SpaceSidebarToken::Workspace]];
        let mut app = test_app(&config);
        let mut child = Workspace::test_new("custom");
        child.worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: "repo".into(),
            label: "repo".into(),
            repo_root: "/repo".into(),
            checkout_path: "/repo-worktree".into(),
            is_linked_worktree: true,
        });
        app.state.workspaces.push(child);

        assert_eq!(app.git_refresh_deadline(), None);
    }

    #[test]
    fn headless_deadline_can_suppress_git_refresh_timer() {
        let mut app = test_app(&crate::config::Config::default());
        app.state.workspaces.push(Workspace::test_new("test"));
        let now = Instant::now();
        app.last_git_remote_status_refresh = now - GIT_REMOTE_STATUS_REFRESH_INTERVAL;

        assert_eq!(
            app.next_headless_loop_deadline_with_git_refresh(now, false, false),
            None
        );
        assert_eq!(
            app.next_headless_loop_deadline_with_git_refresh(now, false, true),
            Some(now)
        );
    }

    #[test]
    fn explicit_git_refresh_invalidates_cached_non_git_results() {
        let mut app = test_app(&crate::config::Config::default());
        let cwd = std::env::temp_dir().join(format!("herdr-git-miss-{}", std::process::id()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (_, entry) = crate::workspace::git_status_snapshot_for_cwd_with_demand(
            &cwd,
            None,
            GitStatusRefreshDemand::ALL,
        );
        app.git_status_cache
            .insert(cwd.clone(), entry.expect("non-Git cache entry"));

        app.mark_git_status_refresh_due(Instant::now());

        assert!(app.git_status_cache.is_empty());
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn git_refresh_due_request_survives_in_flight_refresh() {
        let mut app = test_app(&crate::config::Config::default());
        let now = Instant::now();
        app.git_refresh_in_flight = true;

        app.mark_git_status_refresh_due(now);
        assert!(app.git_refresh_due_after_in_flight);

        app.handle_internal_event(AppEvent::GitStatusRefreshed {
            results: Vec::new(),
            cache_updates: Vec::new(),
        });

        assert!(!app.git_refresh_in_flight);
        assert!(!app.git_refresh_due_after_in_flight);
        assert_eq!(app.git_refresh_deadline(), None);

        app.state.workspaces.push(Workspace::test_new("test"));
        let deadline = app
            .git_refresh_deadline()
            .expect("refresh should be due once a workspace exists");
        assert!(deadline <= Instant::now());
    }

    fn test_app(config: &crate::config::Config) -> super::super::App {
        super::super::App::new(
            config,
            crate::app::AppPolicy::TEST,
            None,
            tokio::sync::mpsc::unbounded_channel().1,
            crate::api::EventHub::default(),
        )
    }
}
