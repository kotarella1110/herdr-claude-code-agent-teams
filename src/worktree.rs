use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::herdr;
use crate::launcher;
use crate::state;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Worktree {
    pub(crate) path: PathBuf,
    pub(crate) branch: String,
    pub(crate) workspace: String,
    pub(crate) pane: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Request<'a> {
    pub(crate) name: &'a str,
    pub(crate) repository: &'a Path,
    pub(crate) branch: &'a str,
    pub(crate) base: Option<&'a str>,
    pub(crate) label: &'a str,
}

// local.worktree-layout and similar plugins start an agent in every new worktree workspace; this file tells them
// the teammate will run in that pane, so a second Claude Code is not started next to it.
pub(crate) fn reservation(path: &Path) -> Result<PathBuf> {
    Ok(launcher::state_root()?.join("reserved-worktrees").join(path.to_string_lossy().replace('/', "%")))
}

pub(crate) fn default_path(repository: &Path, branch: &str) -> Result<PathBuf> {
    let home = env::var_os("HOME").map(PathBuf::from).filter(|home| home.is_absolute());
    let home = home.context("HOME is not an absolute path")?;
    let repository_name =
        repository.file_name().and_then(|name| name.to_str()).context("the repository has no folder name")?;
    Ok(home.join(".herdr/worktrees").join(repository_name).join(branch.replace('/', "-")))
}

pub(crate) fn create_args(request: &Request<'_>, path: &Path) -> Vec<String> {
    let mut args: Vec<String> = ["worktree", "create", "--cwd"].map(str::to_owned).into();
    args.push(request.repository.to_string_lossy().into_owned());
    args.extend(["--branch".to_owned(), request.branch.to_owned()]);
    if let Some(base) = request.base {
        args.extend(["--base".to_owned(), base.to_owned()]);
    }
    args.extend([
        "--path".to_owned(),
        path.to_string_lossy().into_owned(),
        "--label".to_owned(),
        request.label.to_owned(),
        "--no-focus".to_owned(),
    ]);
    args
}

fn parse_created(response: &Value) -> Result<Worktree> {
    let result = &response["result"];
    let text = |pointer: &str| {
        result
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("no {pointer}"))
    };
    Ok(Worktree {
        path: PathBuf::from(text("/worktree/path")?),
        branch: text("/worktree/branch")?,
        workspace: text("/workspace/workspace_id")?,
        pane: text("/root_pane/pane_id")?,
    })
}

pub(crate) fn create(request: &Request<'_>) -> Result<Worktree> {
    let path = default_path(request.repository, request.branch)?;
    if path.exists() {
        bail!("{} already exists; pick another --branch", path.display());
    }
    let marker = reservation(&path)?;
    if let Some(parent) = marker.parent() {
        state::create_private_dir(parent)?;
    }
    state::create_private(&marker, request.name.as_bytes())
        .with_context(|| format!("another teammate is being given {}", path.display()))?;
    let created = herdr::call(&create_args(request, &path)).and_then(|response| parse_created(&response));
    // herdr may have created the worktree before a timeout; dropping the marker then would let another plugin
    // start a second Claude Code in it.
    if created.is_err() && !path.exists() {
        let _ = fs::remove_file(&marker);
    }
    created
}

fn git(path: &Path, args: &[&str]) -> Result<String> {
    let path = path.to_string_lossy();
    let mut full = vec!["-C", &path];
    full.extend_from_slice(args);
    herdr::output("git", "git", &full)
}

fn has_open_pull_request(path: &Path, branch: &str) -> Result<bool> {
    let path = path.to_string_lossy();
    let script = r#"cd "$1" && exec gh pr list --head "$2" --state open --json number --jq length"#;
    let count = herdr::output("gh pr list", "sh", &["-c", script, "sh", &path, branch])?;
    Ok(count.trim() != "0")
}

/// Why the worktree has to stay, or `None` when nothing in it would be lost by removing it.
pub(crate) fn reason_to_keep(worktree: &Worktree, other_agents: Result<usize>) -> Option<String> {
    match other_agents {
        Ok(0) => {}
        Ok(_) => return Some("another agent is running in its workspace".to_owned()),
        Err(error) => return Some(format!("cannot list the agents in its workspace ({error:#})")),
    }
    match git(&worktree.path, &["status", "--porcelain", "--untracked-files=all"]) {
        Ok(changes) if !changes.trim().is_empty() => return Some("it has uncommitted changes".to_owned()),
        Ok(_) => {}
        Err(error) => return Some(format!("cannot read its status ({error:#})")),
    }
    match git(&worktree.path, &["rev-list", "--count", "HEAD", "--not", "--remotes"]) {
        Ok(count) if count.trim() != "0" => return Some("it has commits that are not pushed".to_owned()),
        Ok(_) => {}
        Err(error) => return Some(format!("cannot count unpushed commits ({error:#})")),
    }
    match has_open_pull_request(&worktree.path, &worktree.branch) {
        Ok(true) => Some("its branch has an open pull request".to_owned()),
        Ok(false) => None,
        Err(error) => Some(format!("cannot check for an open pull request ({error:#})")),
    }
}

pub(crate) fn release(path: &Path) {
    if let Ok(marker) = reservation(path) {
        let _ = fs::remove_file(marker);
    }
}

pub(crate) fn remove(worktree: &Worktree) -> Result<()> {
    herdr::call(&["worktree", "remove", "--workspace", &worktree.workspace])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn create_args_open_the_worktree_without_taking_focus() {
        let request = Request {
            name: "api",
            repository: Path::new("/src/my api"),
            branch: "team/api",
            base: Some("origin/main"),
            label: "dotfiles/api",
        };

        assert_eq!(
            create_args(&request, Path::new("/home/me/.herdr/worktrees/my api/team-api")),
            [
                "worktree",
                "create",
                "--cwd",
                "/src/my api",
                "--branch",
                "team/api",
                "--base",
                "origin/main",
                "--path",
                "/home/me/.herdr/worktrees/my api/team-api",
                "--label",
                "dotfiles/api",
                "--no-focus",
            ]
        );
    }

    #[test]
    fn create_args_leave_the_base_to_herdr_when_not_given() {
        let request =
            Request { name: "api", repository: Path::new("/src/api"), branch: "api", base: None, label: "l" };

        assert!(!create_args(&request, Path::new("/w")).contains(&"--base".to_owned()));
    }

    #[test]
    fn parse_created_reads_the_workspace_and_its_first_pane() {
        let response = json!({"result": {
            "root_pane": {"pane_id": "wS:p1"},
            "workspace": {"workspace_id": "wS"},
            "worktree": {"branch": "api", "path": "/home/me/.herdr/worktrees/api/api"}
        }});

        assert_eq!(
            parse_created(&response).unwrap(),
            Worktree {
                path: PathBuf::from("/home/me/.herdr/worktrees/api/api"),
                branch: "api".into(),
                workspace: "wS".into(),
                pane: "wS:p1".into(),
            }
        );
        assert!(parse_created(&json!({"result": {}})).is_err());
    }

    #[test]
    fn reason_to_keep_keeps_a_worktree_another_agent_still_uses() {
        let worktree = Worktree {
            path: PathBuf::from("/nonexistent"),
            branch: "api".into(),
            workspace: "wS".into(),
            pane: "wS:p1".into(),
        };

        assert_eq!(
            reason_to_keep(&worktree, Ok(1)).as_deref(),
            Some("another agent is running in its workspace")
        );
    }

    #[test]
    fn reason_to_keep_keeps_a_worktree_it_cannot_read() {
        let worktree = Worktree {
            path: PathBuf::from("/nonexistent"),
            branch: "api".into(),
            workspace: "wS".into(),
            pane: "wS:p1".into(),
        };

        assert!(reason_to_keep(&worktree, Ok(0)).unwrap().starts_with("cannot read its status"));
    }

    #[test]
    fn reason_to_keep_keeps_a_worktree_whose_agents_it_cannot_list() {
        let worktree = Worktree {
            path: PathBuf::from("/nonexistent"),
            branch: "api".into(),
            workspace: "wS".into(),
            pane: "wS:p1".into(),
        };

        let reason = reason_to_keep(&worktree, Err(anyhow!("herdr is gone"))).unwrap();

        assert!(reason.starts_with("cannot list the agents in its workspace"), "{reason}");
    }
}
