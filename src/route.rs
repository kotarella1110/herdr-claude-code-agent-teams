use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use crate::herdr;
use crate::launcher;
use crate::shell;
use crate::state::State;
use crate::worktree;

const MAX_NAME_LENGTH: usize = 64;
const MAX_CANDIDATES: usize = 50;
const CGROUP_PREFIX: &str = r#"sh -c '{ echo $PPID > "$1"/cgroup.procs; } 2>/dev/null' sh "#;

pub(crate) type Registered = BTreeMap<String, PathBuf>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rule {
    Registered,
    Inside,
    Beside,
}

impl fmt::Display for Rule {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Registered => "registered by the lead",
            Self::Inside => "repository inside the lead's directory",
            Self::Beside => "repository next to the lead's directory",
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Route {
    pub(crate) name: String,
    pub(crate) dir: PathBuf,
    pub(crate) rule: Rule,
}

pub(crate) fn is_teammate_name(name: &str) -> bool {
    name.len() <= MAX_NAME_LENGTH
        && name.chars().next().is_some_and(|first| first.is_ascii_alphanumeric())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn is_repository(dir: &Path) -> bool {
    dir.is_dir() && dir.join(".git").exists()
}

fn without_collision_suffix(name: &str) -> Option<&str> {
    let (base, suffix) = name.rsplit_once('-')?;
    (!base.is_empty() && !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(base)
}

fn find_exact(name: &str, lead_dir: &Path, registered: &Registered) -> Option<(PathBuf, Rule)> {
    if let Some(dir) = registered.get(name).filter(|dir| dir.is_dir()) {
        return Some((dir.clone(), Rule::Registered));
    }
    let inside = lead_dir.join(name);
    if is_repository(&inside) {
        return Some((inside, Rule::Inside));
    }
    let beside = lead_dir.parent()?.join(name);
    (beside != lead_dir && is_repository(&beside)).then_some((beside, Rule::Beside))
}

/// The worktree registered for this teammate, unless a teammate is already running in it: a second `api` that
/// Claude Code renames to `api-2` must not be sent into the pane of the first.
pub(crate) fn registered_worktree(
    worktrees: &BTreeMap<String, worktree::Worktree>,
    panes_in_use: &[&str],
    name: &str,
) -> Option<(String, worktree::Worktree)> {
    let free = |name: &str| {
        worktrees
            .get(name)
            .filter(|worktree| !panes_in_use.contains(&worktree.pane.as_str()))
            .map(|worktree| (name.to_owned(), worktree.clone()))
    };
    free(name).or_else(|| free(without_collision_suffix(name)?))
}

fn find(name: &str, lead_dir: &Path, registered: &Registered) -> Option<Route> {
    if !is_teammate_name(name) {
        return None;
    }
    let (dir, rule) = find_exact(name, lead_dir, registered)
        .or_else(|| find_exact(without_collision_suffix(name)?, lead_dir, registered))?;
    let dir = fs::canonicalize(dir).ok()?;
    Some(Route { name: name.to_owned(), dir, rule })
}

struct Launch {
    cd_at: usize,
    dir: String,
    rest_at: usize,
}

fn parse_launch(line: &str) -> Option<Launch> {
    let cd_at = match line.strip_prefix(CGROUP_PREFIX) {
        Some(after_prefix) => {
            let (_, length) = shell::read_word(after_prefix)?;
            let separator_at = CGROUP_PREFIX.len() + length;
            line[separator_at..].starts_with("; ").then_some(separator_at + "; ".len())?
        }
        None => 0,
    };
    if !line[cd_at..].starts_with("cd ") {
        return None;
    }
    let word_at = cd_at + "cd ".len();
    let (dir, length) = shell::read_word(&line[word_at..])?;
    let rest_at = word_at + length;
    line[rest_at..].starts_with(" && ").then_some(Launch { cd_at, dir, rest_at })
}

fn spanned_words(command: &str) -> Option<Vec<(String, Range<usize>)>> {
    let mut words = Vec::new();
    let mut at = 0;
    loop {
        let rest = &command[at..];
        let trimmed = rest.trim_start();
        if trimmed.is_empty() {
            return Some(words);
        }
        let start = at + rest.len() - trimmed.len();
        let (word, length) = shell::read_word(trimmed)?;
        words.push((word, start..start + length));
        at = start + length;
    }
}

fn words(command: &str) -> Option<Vec<String>> {
    Some(spanned_words(command)?.into_iter().map(|(word, _)| word).collect())
}

fn flag_value(words: &[String], flag: &str) -> Option<String> {
    words.iter().enumerate().find_map(|(index, word)| match word.strip_prefix(flag)? {
        "" => words.get(index + 1).cloned(),
        attached => attached.strip_prefix('=').map(str::to_owned),
    })
}

fn agent_name(command: &str) -> Option<String> {
    flag_value(&words(command)?, "--agent-name")
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Teammate {
    pub(crate) name: String,
    pub(crate) team: Option<String>,
    pub(crate) model: Option<String>,
}

pub(crate) fn teammate(line: &str) -> Option<Teammate> {
    let launch = parse_launch(line)?;
    let words = words(&line[launch.rest_at + " && ".len()..])?;
    Some(Teammate {
        name: flag_value(&words, "--agent-name")?,
        team: flag_value(&words, "--team-name"),
        model: flag_value(&words, "--model"),
    })
}

pub(crate) fn with_prompt_submit_hook(line: &str, hook_command: &str) -> Option<String> {
    // spanned_words treats a newline as a space, but sh would start a new command there.
    if line.contains('\n') {
        return None;
    }
    let launch = parse_launch(line)?;
    let command_at = launch.rest_at + " && ".len();
    let spanned = spanned_words(&line[command_at..])?;
    let words: Vec<String> = spanned.iter().map(|(word, _)| word.clone()).collect();
    flag_value(&words, "--agent-name")?;
    // With several --settings it is unclear which one Claude Code keeps, so the hook could silently not apply.
    let settings_flags = words.iter().filter(|word| *word == "--settings").count();
    if settings_flags > 1 || words.iter().any(|word| word.starts_with("--settings=")) {
        return None;
    }
    let hook = json!({ "hooks": [{ "type": "command", "command": hook_command }] });
    let Some(flag_at) = words.iter().position(|word| word == "--settings") else {
        let settings = json!({ "hooks": { "UserPromptSubmit": [hook] } });
        return Some(format!("{line} --settings {}", shell::quote(&settings.to_string())));
    };
    let (value, span) = spanned.get(flag_at + 1)?;
    let mut settings: Map<String, Value> = serde_json::from_str(value).ok()?;
    let hooks = settings.entry("hooks").or_insert_with(|| json!({})).as_object_mut()?;
    let prompt_submit = hooks.entry("UserPromptSubmit").or_insert_with(|| json!([])).as_array_mut()?;
    // Claude Code passes the lead's --settings on to each teammate; the lead's notices are not the teammate's.
    let lead_notices = format!(" {}", launcher::LEAD_NOTICES);
    prompt_submit.retain(|entry| !entry.to_string().contains(&lead_notices));
    prompt_submit.push(hook);
    let span = command_at + span.start..command_at + span.end;
    Some(format!(
        "{}{}{}",
        &line[..span.start],
        shell::quote(&Value::Object(settings).to_string()),
        &line[span.end..]
    ))
}

pub(crate) fn reroute(line: &str, registered: &Registered) -> Option<(String, Route)> {
    let launch = parse_launch(line)?;
    let name = agent_name(&line[launch.rest_at + " && ".len()..])?;
    let route = find(&name, Path::new(&launch.dir), registered)?;
    if fs::canonicalize(&launch.dir).is_ok_and(|lead_dir| lead_dir == route.dir) {
        return None;
    }
    let rewritten = format!(
        "{}cd {}{}",
        &line[..launch.cd_at],
        shell::quote(route.dir.to_str()?),
        &line[launch.rest_at..]
    );
    Some((rewritten, route))
}

pub(crate) fn register(args: &[String]) -> ExitCode {
    match register_route(args) {
        Ok(message) => {
            println!("{message}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("herdr-claude-code-agent-teams: {error:#}");
            ExitCode::FAILURE
        }
    }
}

const USAGE: &str = "usage: herdr-claude-code-agent-teams route <teammate-name> <directory>\n       \
     herdr-claude-code-agent-teams route <teammate-name> --worktree <repository> [--branch <name>] [--base <ref>]";

#[derive(Debug, PartialEq, Eq)]
enum Destination<'a> {
    Directory(&'a str),
    Worktree { repository: &'a str, branch: Option<&'a str>, base: Option<&'a str> },
}

fn parse_route_args(args: &[String]) -> Result<(&str, Destination<'_>)> {
    let Some((name, rest)) = args.split_first() else {
        bail!(USAGE);
    };
    if !is_teammate_name(name) {
        bail!(
            "{name:?} is not a teammate name; use up to {MAX_NAME_LENGTH} letters, digits, hyphens and underscores"
        );
    }
    let destination = match rest {
        [dir] if !dir.starts_with("--") => Destination::Directory(dir),
        [flag, repository, options @ ..] if flag == "--worktree" && !repository.starts_with('-') => {
            let (mut branch, mut base) = (None, None);
            let mut options = options.iter();
            while let Some(option) = options.next() {
                let slot = match option.as_str() {
                    "--branch" => &mut branch,
                    "--base" => &mut base,
                    _ => bail!(USAGE),
                };
                *slot = Some(
                    options
                        .next()
                        .map(String::as_str)
                        .filter(|value| !value.starts_with('-'))
                        .context(USAGE)?,
                );
            }
            Destination::Worktree { repository, branch, base }
        }
        _ => bail!(USAGE),
    };
    Ok((name, destination))
}

fn existing_dir(dir: &str) -> Result<PathBuf> {
    let dir = fs::canonicalize(dir).with_context(|| format!("{dir} is not an existing directory"))?;
    if !dir.is_dir() {
        bail!("{} is not a directory", dir.display());
    }
    if dir.to_str().is_none() {
        bail!("{} is not valid UTF-8", dir.display());
    }
    Ok(dir)
}

fn lead_workspace_label(state: &State) -> Result<String> {
    let leader = state.with_idmap(|idmap| idmap.leader().map(str::to_owned))?.context("no team lead")?;
    let tab = herdr::pane(&leader)?.tab_id;
    let workspace = tab.split(':').next().unwrap_or(&tab).to_owned();
    let response = herdr::call(&["workspace", "get", &workspace])?;
    Ok(response
        .pointer("/result/workspace/label")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(&workspace)
        .to_owned())
}

fn register_route(args: &[String]) -> Result<String> {
    let (name, destination) = parse_route_args(args)?;
    let state =
        State::from_env().context("run this from the Bash tool of a team lead started by this plugin")?;
    if state.with_idmap(|idmap| idmap.worktrees.contains_key(name))? {
        bail!(
            "teammate {name} already has a worktree; it is removed when that teammate stops, so pick another name"
        );
    }
    match destination {
        Destination::Directory(dir) => {
            let dir = existing_dir(dir)?;
            state.with_idmap(|idmap| idmap.routes.insert(name.to_owned(), dir.clone()))?;
            Ok(format!("teammate {name} will start in {}", dir.display()))
        }
        Destination::Worktree { repository, branch, base } => {
            let repository = existing_dir(repository)?;
            if !is_repository(&repository) {
                bail!("{} is not the top of a git repository", repository.display());
            }
            let label = format!("{}/{name}", lead_workspace_label(&state)?);
            let request = worktree::Request {
                name,
                repository: &repository,
                branch: branch.unwrap_or(name),
                base,
                label: &label,
            };
            let created = worktree::create(&request)?;
            let message = format!(
                "teammate {name} will start in a new worktree at {} on branch {}, in the herdr workspace {label}; \
                 it is removed when the teammate stops unless it has uncommitted or unpushed work or an open pull request",
                created.path.display(),
                created.branch
            );
            state.with_idmap(|idmap| idmap.worktrees.insert(name.to_owned(), created))?;
            Ok(message)
        }
    }
}

fn repositories_in(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| is_repository(&entry.path()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_teammate_name(name))
        .collect();
    names.sort();
    names
}

fn candidates(lead_dir: &Path) -> Vec<String> {
    let mut names = repositories_in(lead_dir);
    if let Some(parent) = lead_dir.parent() {
        for name in repositories_in(parent) {
            if parent.join(&name) != lead_dir && !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names.truncate(MAX_CANDIDATES);
    names
}

pub(crate) fn hint(lead_dir: &Path, launcher: &Path) -> String {
    let command = format!("{} route", shell::quote(&launcher.to_string_lossy()));
    let nearby = match candidates(lead_dir).as_slice() {
        [] => String::new(),
        names => format!(
            " A teammate named after one of these repositories starts there without that step: {}.",
            names.join(", ")
        ),
    };
    format!(
        "Teammates you spawn start in your working directory, so they read its CLAUDE.md and skills. \
         To have a teammate start in another directory, such as another repository, run \
         `{command} <teammate-name> <directory>` with the Bash tool before spawning it, \
         then spawn the teammate with exactly that name. \
         To give a teammate its own git worktree instead, run \
         `{command} <teammate-name> --worktree <repository> [--branch <name>] [--base <ref>]`; \
         it opens in a herdr workspace named after yours and is removed when the teammate stops, \
         unless it has uncommitted or unpushed work or an open pull request.{nearby} \
         When work spans repositories, give each repository its own teammate."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Tree(PathBuf);

    impl Tree {
        fn new(repositories: &[&str], folders: &[&str]) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let root = env::temp_dir().join(format!(
                "herdr-claude-code-agent-teams-route-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            for repository in repositories {
                fs::create_dir_all(root.join(repository).join(".git")).unwrap();
            }
            for folder in folders {
                fs::create_dir_all(root.join(folder)).unwrap();
            }
            Self(fs::canonicalize(root).unwrap())
        }

        fn path(&self, relative: &str) -> PathBuf {
            self.0.join(relative)
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn launch(dir: &Path, name: &str) -> String {
        format!(
            "cd {} && env CLAUDECODE=1 /opt/claude --agent-id {name}@team --agent-name {} --team-name team",
            shell::quote(&dir.to_string_lossy()),
            shell::quote(name)
        )
    }

    fn nothing_registered() -> Registered {
        Registered::new()
    }

    #[test]
    fn find_uses_a_registered_directory_then_a_repository_inside_then_one_beside() {
        let tree = Tree::new(&["work/api", "api", "web"], &["elsewhere/api"]);
        let lead = tree.path("work");
        let registered = Registered::from([
            ("api".into(), tree.path("elsewhere/api")),
            ("web".into(), tree.path("missing")),
        ]);
        let found = |name: &str, registered: &Registered| {
            find(name, &lead, registered).map(|route| (route.dir, route.rule))
        };

        assert_eq!(found("api", &registered), Some((tree.path("elsewhere/api"), Rule::Registered)));
        assert_eq!(found("api", &nothing_registered()), Some((tree.path("work/api"), Rule::Inside)));
        assert_eq!(found("web", &registered), Some((tree.path("web"), Rule::Beside)));
        assert_eq!(found("researcher", &registered), None);
    }

    #[test]
    fn find_falls_back_to_the_name_without_claude_codes_collision_suffix() {
        let tree = Tree::new(&["work/api", "work/api-v2"], &[]);
        let lead = tree.path("work");
        let found = |name: &str| find(name, &lead, &nothing_registered()).map(|route| route.dir);

        assert_eq!(found("api-2"), Some(tree.path("work/api")));
        assert_eq!(found("api-v2"), Some(tree.path("work/api-v2")));
        assert_eq!(found("api-"), None);
    }

    #[test]
    fn find_resolves_symlinks_to_the_real_directory() {
        let tree = Tree::new(&["real/api"], &["work"]);
        std::os::unix::fs::symlink(tree.path("real/api"), tree.path("work/api")).unwrap();

        assert_eq!(
            find("api", &tree.path("work"), &nothing_registered()).map(|route| route.dir),
            Some(tree.path("real/api"))
        );
    }

    #[test]
    fn find_ignores_names_claude_code_would_never_give_a_teammate() {
        let tree = Tree::new(&["work/next.js", "work/a b", "x"], &[]);
        let lead = tree.path("work");

        for name in ["next.js", "a b", "..", ".", "", "../x", "-x"] {
            assert_eq!(find(name, &lead, &nothing_registered()), None, "{name}");
        }
    }

    #[test]
    fn is_teammate_name_accepts_what_claude_code_accepts() {
        for name in ["api", "web-2", "a_b", "A1"] {
            assert!(is_teammate_name(name), "{name}");
        }
        for name in ["", "-api", "a/b", "..", "a b", "日本", &"a".repeat(65)] {
            assert!(!is_teammate_name(name), "{name}");
        }
    }

    #[test]
    fn reroute_rewrites_only_the_cd_target() {
        let tree = Tree::new(&["work/api"], &[]);

        let (line, route) = reroute(&launch(&tree.path("work"), "api"), &nothing_registered()).unwrap();

        assert_eq!(line, launch(&tree.path("work/api"), "api"));
        assert_eq!(route.name, "api");
    }

    #[test]
    fn reroute_keeps_a_cgroup_prefix() {
        let tree = Tree::new(&["work/api"], &[]);
        let prefix = format!("{CGROUP_PREFIX}/sys/fs/cgroup/x; ");

        let (line, _) =
            reroute(&format!("{prefix}{}", launch(&tree.path("work"), "api")), &nothing_registered())
                .unwrap();

        assert_eq!(line, format!("{prefix}{}", launch(&tree.path("work/api"), "api")));
    }

    #[test]
    fn reroute_reads_the_agent_name_as_a_whole_word() {
        let tree = Tree::new(&["work/api", "work/web"], &[]);
        let line = format!(
            "cd {} && env NOTE='x --agent-name web' claude --agent-name api",
            tree.path("work").display()
        );

        let (_, route) = reroute(&line, &nothing_registered()).unwrap();

        assert_eq!(route.dir, tree.path("work/api"));
    }

    #[test]
    fn reroute_never_rewrites_a_cd_inside_a_later_argument() {
        let tree = Tree::new(&["x/api"], &[]);
        let x = tree.path("x");

        for line in [
            format!("cd /w/a*b && env X='q; cd {} && y' claude --agent-name api", x.display()),
            format!("true; cd {} && claude --agent-name api", x.display()),
        ] {
            assert_eq!(reroute(&line, &nothing_registered()), None, "{line}");
        }
    }

    #[test]
    fn reroute_leaves_unmatched_or_unfamiliar_commands_alone() {
        let tree = Tree::new(&["work/api"], &[]);

        assert_eq!(reroute(&launch(&tree.path("work"), "researcher"), &nothing_registered()), None);
        assert_eq!(reroute("claude --agent-name api", &nothing_registered()), None);
        assert_eq!(reroute("cd $HOME && claude --agent-name api", &nothing_registered()), None);
        assert_eq!(reroute(&launch(&tree.path("work/api"), "api"), &nothing_registered()), None);
    }

    #[test]
    fn teammate_reads_the_name_team_and_model_from_the_launch_line() {
        let line =
            format!("{CGROUP_PREFIX}/sys/fs/cgroup/x; {} --model haiku", launch(Path::new("/w"), "api"));

        assert_eq!(
            teammate(&line),
            Some(Teammate { name: "api".into(), team: Some("team".into()), model: Some("haiku".into()) })
        );
        assert_eq!(
            teammate("cd /w && claude --agent-name api"),
            Some(Teammate { name: "api".into(), team: None, model: None })
        );
        assert_eq!(
            teammate("cd /w && claude --agent-name=-x --team-name=-core --model 'opus[1m]'"),
            Some(Teammate { name: "-x".into(), team: Some("-core".into()), model: Some("opus[1m]".into()) })
        );
        assert_eq!(teammate("cd /w && claude --team-name team"), None);
        assert_eq!(teammate("claude --agent-name api"), None);
    }

    #[test]
    fn with_prompt_submit_hook_adds_the_hook_to_the_settings_claude_code_passes_a_teammate() {
        let line =
            "cd /w && env A=1 claude --agent-name api --settings '{\"teammateMode\":\"tmux\"}' --model haiku";

        assert_eq!(
            with_prompt_submit_hook(line, "echo hi").as_deref(),
            Some(
                "cd /w && env A=1 claude --agent-name api --settings \
                 '{\"hooks\":{\"UserPromptSubmit\":[{\"hooks\":[{\"command\":\"echo hi\",\"type\":\"command\"}]}]},\"teammateMode\":\"tmux\"}' \
                 --model haiku"
            )
        );
    }

    #[test]
    fn with_prompt_submit_hook_keeps_the_teammates_own_hooks() {
        let line =
            r#"cd /w && claude --agent-name api --settings '{"hooks":{"UserPromptSubmit":[{"hooks":[]}]}}'"#;

        assert_eq!(
            with_prompt_submit_hook(line, "echo hi").as_deref(),
            Some(
                r#"cd /w && claude --agent-name api --settings '{"hooks":{"UserPromptSubmit":[{"hooks":[]},{"hooks":[{"command":"echo hi","type":"command"}]}]}}'"#
            )
        );
    }

    #[test]
    fn with_prompt_submit_hook_adds_settings_to_a_teammate_launched_without_them() {
        assert_eq!(
            with_prompt_submit_hook("cd /w && claude --agent-name api", "echo hi").as_deref(),
            Some(
                r#"cd /w && claude --agent-name api --settings '{"hooks":{"UserPromptSubmit":[{"hooks":[{"command":"echo hi","type":"command"}]}]}}'"#
            )
        );
    }

    #[test]
    fn parse_route_args_reads_a_directory_or_a_worktree_with_its_options() {
        let args = |words: &[&str]| words.iter().map(|word| (*word).to_owned()).collect::<Vec<_>>();

        assert_eq!(
            parse_route_args(&args(&["api", "/src/api"])).unwrap(),
            ("api", Destination::Directory("/src/api"))
        );
        assert_eq!(
            parse_route_args(&args(&[
                "api",
                "--worktree",
                "/src/api",
                "--base",
                "main",
                "--branch",
                "team/api"
            ]))
            .unwrap(),
            (
                "api",
                Destination::Worktree {
                    repository: "/src/api",
                    branch: Some("team/api"),
                    base: Some("main")
                }
            )
        );
        assert_eq!(
            parse_route_args(&args(&["api", "--worktree", "/src/api"])).unwrap(),
            ("api", Destination::Worktree { repository: "/src/api", branch: None, base: None })
        );
    }

    #[test]
    fn parse_route_args_rejects_bad_names_and_unknown_or_incomplete_options() {
        let args = |words: &[&str]| words.iter().map(|word| (*word).to_owned()).collect::<Vec<_>>();

        assert!(parse_route_args(&args(&["../x", "/src/api"])).is_err());
        assert!(parse_route_args(&args(&["api"])).is_err());
        assert!(parse_route_args(&args(&["api", "--worktree"])).is_err());
        assert!(parse_route_args(&args(&["api", "--worktree", "/src/api", "--branch"])).is_err());
        assert!(parse_route_args(&args(&["api", "--worktree", "/src/api", "--force", "x"])).is_err());
        assert!(parse_route_args(&args(&["api", "/src/api", "extra"])).is_err());
        assert!(parse_route_args(&args(&["api", "--worktree", "/src/api", "--branch", "--force"])).is_err());
    }

    #[test]
    fn registered_worktree_falls_back_to_the_name_without_claude_codes_collision_suffix() {
        let worktree = worktree::Worktree {
            path: PathBuf::from("/wt/api"),
            branch: "api".into(),
            workspace: "w2".into(),
            pane: "w2:p1".into(),
        };
        let worktrees = BTreeMap::from([("api".to_owned(), worktree.clone())]);

        assert_eq!(registered_worktree(&worktrees, &[], "api-2"), Some(("api".to_owned(), worktree)));
        assert_eq!(registered_worktree(&worktrees, &[], "web"), None);
    }

    #[test]
    fn registered_worktree_skips_a_worktree_a_teammate_is_already_running_in() {
        let worktree = worktree::Worktree {
            path: PathBuf::from("/wt/api"),
            branch: "api".into(),
            workspace: "w2".into(),
            pane: "w2:p1".into(),
        };
        let worktrees = BTreeMap::from([("api".to_owned(), worktree)]);

        assert_eq!(registered_worktree(&worktrees, &["w2:p1"], "api-2"), None);
        assert_eq!(registered_worktree(&worktrees, &["w2:p1"], "api"), None);
    }

    #[test]
    fn with_prompt_submit_hook_drops_the_lead_notices_hook_the_teammate_inherits() {
        let line = r#"cd /w && claude --agent-name api --settings '{"hooks":{"UserPromptSubmit":[{"hooks":[{"command":"/bin/x lead-notices","type":"command"}]}]}}'"#;

        let line = with_prompt_submit_hook(line, "echo hi").unwrap();

        assert!(!line.contains("lead-notices"), "{line}");
        assert!(line.contains(r#"{"command":"echo hi","type":"command"}"#), "{line}");
    }

    #[test]
    fn with_prompt_submit_hook_keeps_a_hook_command_with_quotes_intact() {
        let hook_command = r#"printf '%s\n' 'say "hi"; it's fine'"#;
        let line = with_prompt_submit_hook(
            r#"cd /w && claude --agent-name api --settings '{"teammateMode":"tmux"}'"#,
            hook_command,
        )
        .unwrap();

        let words = words(&line["cd /w && ".len()..]).unwrap();
        let settings: Value = serde_json::from_str(&flag_value(&words, "--settings").unwrap()).unwrap();
        assert_eq!(settings["teammateMode"], "tmux");
        assert_eq!(settings["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"], hook_command);
    }

    #[test]
    fn with_prompt_submit_hook_leaves_other_commands_and_settings_it_cannot_read_alone() {
        assert_eq!(with_prompt_submit_hook("cd /w && env SECRET=1 claude", "echo hi"), None);
        assert_eq!(with_prompt_submit_hook("claude --agent-name api", "echo hi"), None);
        assert_eq!(
            with_prompt_submit_hook("cd /w && claude --agent-name api; rm -rf /tmp/x", "echo hi"),
            None
        );
        assert_eq!(
            with_prompt_submit_hook("cd /w && claude --agent-name api --settings /etc/s.json", "echo hi"),
            None
        );
        assert_eq!(
            with_prompt_submit_hook(
                "cd /w && claude --agent-name api --settings '{}' --settings '{}'",
                "echo hi"
            ),
            None
        );
        assert_eq!(
            with_prompt_submit_hook(
                "cd /w && claude --agent-name api --settings '{\"hooks\":[]}'",
                "echo hi"
            ),
            None
        );
        assert_eq!(
            with_prompt_submit_hook(
                "cd /w && claude --agent-name api --settings '{\"hooks\":{\"UserPromptSubmit\":{}}}'",
                "echo hi"
            ),
            None
        );
        assert_eq!(
            with_prompt_submit_hook("cd /w && claude --agent-name api\nrm -rf /tmp/x", "echo hi"),
            None
        );
        assert_eq!(
            with_prompt_submit_hook("cd /w && claude --agent-name api --settings={}", "echo hi"),
            None
        );
    }

    #[test]
    fn candidates_list_repositories_inside_before_those_beside_and_skip_impossible_names() {
        let tree = Tree::new(&["work/zeta", "work/next.js", "alpha", "work", "my repo"], &["work/docs"]);

        assert_eq!(candidates(&tree.path("work")), ["zeta", "alpha"]);
    }

    #[test]
    fn hint_names_the_route_command_and_nearby_repositories() {
        let tree = Tree::new(&["work/api", "web", "work"], &[]);

        let hint = hint(&tree.path("work"), Path::new("/opt/teams bin/teams"));

        assert!(hint.contains("`'/opt/teams bin/teams' route <teammate-name> <directory>`"), "{hint}");
        assert!(hint.contains("without that step: api, web."), "{hint}");
    }

    #[test]
    fn hint_without_nearby_repositories_still_names_the_route_command() {
        let tree = Tree::new(&[], &["lonely/inner"]);

        let hint = hint(&tree.path("lonely/inner"), Path::new("/opt/teams"));

        assert!(hint.contains("`/opt/teams route <teammate-name> <directory>`"), "{hint}");
        assert!(!hint.contains("without that step"), "{hint}");
    }
}
