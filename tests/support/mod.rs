#![allow(dead_code)]

use std::env;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

const FAKE_HERDR: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_HERDR_LOG"
terminal_of() {
  if [ -n "$FAKE_HERDR_MOVED" ] && [ "$1" = "${FAKE_HERDR_MOVED#* }" ]; then
    set -- "${FAKE_HERDR_MOVED% *}"
  fi
  printf 'term_%s' "$1" | tr ':' '_'
}
case "$1 $2" in
  "--version ")
    echo "herdr ${FAKE_HERDR_VERSION:-0.9.5}" ;;
  "integration status")
    echo "claude: current (v11) (/home/.claude/hooks/herdr-agent-state.sh)" ;;
  "pane get")
    pane="$3"
    if [ "$pane" = "$FAKE_HERDR_CLOSED" ]; then echo "pane $pane not found" >&2; exit 1; fi
    if [ -n "$FAKE_HERDR_MOVED" ] && [ "$pane" = "${FAKE_HERDR_MOVED% *}" ]; then
      [ -n "$FAKE_HERDR_FORGETS_OLD_IDS" ] && { echo "pane $pane not found" >&2; exit 1; }
      pane="${FAKE_HERDR_MOVED#* }"
    fi
    printf '{"result":{"pane":{"pane_id":"%s","tab_id":"w1:t1","terminal_id":"%s","cwd":"/work","focused":false}}}\n' "$pane" "$(terminal_of "$pane")" ;;
  "pane split")
    while ! mkdir "$FAKE_HERDR_LOG.lock" 2>/dev/null; do sleep 0.01; done
    count=$(($(cat "$FAKE_HERDR_LOG.splits" 2>/dev/null || echo 0) + 1))
    echo "$count" > "$FAKE_HERDR_LOG.splits"
    rmdir "$FAKE_HERDR_LOG.lock"
    printf '{"result":{"pane":{"pane_id":"w1:p%s","tab_id":"w1:t1","terminal_id":"term_w1_p%s"}}}\n' "$((count + 1))" "$((count + 1))" ;;
  "pane list")
    if [ -n "$FAKE_HERDR_MOVED" ]; then
      printf '{"result":{"panes":[{"pane_id":"w1:p1","tab_id":"w1:t1","terminal_id":"term_w1_p1"},{"pane_id":"%s","tab_id":"w1:t1","terminal_id":"%s"}]}}\n' "${FAKE_HERDR_MOVED#* }" "$(terminal_of "${FAKE_HERDR_MOVED#* }")"
    else
      printf '{"result":{"panes":[{"pane_id":"w1:p1","tab_id":"w1:t1"},{"pane_id":"w1:p2","tab_id":"w1:t1"},{"pane_id":"w1:p8","tab_id":"w1:t1"},{"pane_id":"w1:p7","tab_id":"w1:t2"}]}}\n'
    fi ;;
  "pane read")
    printf '{"result":{"text":"screen of %s"}}\n' "$3" ;;
  "pane report-metadata")
    if [ -n "$FAKE_HERDR_FAIL_REPORT" ]; then echo "report failed" >&2; exit 1; fi
    printf '{"result":{}}\n' ;;
  "pane run")
    if [ -n "$FAKE_HERDR_FAIL_RUN" ]; then echo "pane run failed" >&2; exit 1; fi
    printf '{"result":{}}\n' ;;
  *)
    printf '{"result":{}}\n' ;;
esac
"#;

const FAKE_REAL_TMUX: &str = r#"#!/bin/sh
printf '%s|TMUX=%s\n' "$*" "$TMUX" >> "$FAKE_REAL_TMUX_LOG"
"#;

const FAKE_CLAUDE: &str = r#"#!/bin/sh
if [ "$1" = --version ]; then echo "2.1.311 (Claude Code)"; exit 0; fi
printf 'args=%s\n' "$*"
printf 'TMUX=%s\n' "$TMUX"
printf 'TMUX_PANE=%s\n' "$TMUX_PANE"
printf 'TEAMS=%s\n' "$CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS"
printf 'TRUECOLOR=%s\n' "$CLAUDE_CODE_TMUX_TRUECOLOR"
printf 'STATE=%s\n' "$HERDR_CLAUDE_CODE_AGENT_TEAMS_STATE"
printf 'tmux=%s\n' "$(command -v tmux)"
"#;

pub(crate) const LEADER_ONLY: &str =
    r#"{"next_pane":1,"next_window":1,"map":{"%0":"w1:p1","@0":"w1:t1"},"titles":{}}"#;
pub(crate) const LEADER_AND_TEAMMATE: &str =
    r#"{"next_pane":2,"next_window":1,"map":{"%0":"w1:p1","%1":"w1:p2","@0":"w1:t1"},"titles":{}}"#;
pub(crate) const LEADER_AND_TRACKED_TEAMMATE: &str = r#"{"next_pane":2,"next_window":1,"map":{"%0":"w1:p1","%1":"w1:p2","@0":"w1:t1"},"titles":{"w1:p2":"alpha"},"terminals":{"%0":"term_w1_p1","%1":"term_w1_p2"}}"#;

#[derive(Debug)]
pub(crate) struct Sandbox {
    pub(crate) root: PathBuf,
}

impl Sandbox {
    pub(crate) fn new() -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let root = env::temp_dir().join(format!(
            "herdr-claude-code-agent-teams-it-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(root.join("state")).unwrap();
        let fakes = fakes();
        symlink(fakes.join("herdr"), root.join("bin/herdr")).unwrap();
        symlink(fakes.join("claude"), root.join("bin/claude")).unwrap();
        fs::create_dir_all(root.join("real")).unwrap();
        symlink(fakes.join("tmux"), root.join("real/tmux")).unwrap();
        symlink(binary(), root.join("bin/tmux")).unwrap();
        Self { root }
    }

    pub(crate) fn with_idmap(idmap: &str) -> Self {
        let sandbox = Self::new();
        fs::write(sandbox.state_dir().join("idmap.json"), idmap).unwrap();
        sandbox
    }

    pub(crate) fn write_idmap(&self, idmap: &str) {
        fs::write(self.state_dir().join("idmap.json"), idmap).unwrap();
    }

    pub(crate) fn state_dir(&self) -> PathBuf {
        self.root.join("state")
    }

    pub(crate) fn socket(&self) -> String {
        self.state_dir().join("tmux.sock").display().to_string()
    }

    pub(crate) fn idmap(&self) -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(self.state_dir().join("idmap.json")).unwrap()).unwrap()
    }

    pub(crate) fn herdr_calls(&self) -> Vec<String> {
        fs::read_to_string(self.root.join("herdr.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    pub(crate) fn real_tmux_calls(&self) -> Vec<String> {
        fs::read_to_string(self.root.join("real-tmux.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    pub(crate) fn calls_log(&self) -> String {
        fs::read_to_string(self.state_dir().join("calls.log")).unwrap_or_default()
    }

    pub(crate) fn run_scripts(&self) -> Vec<PathBuf> {
        fs::read_dir(self.state_dir())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.file_name().unwrap().to_string_lossy().starts_with("run-"))
            .collect()
    }

    fn command(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env(
                "PATH",
                format!(
                    "{}:{}:/usr/bin:/bin",
                    self.root.join("bin").display(),
                    self.root.join("real").display()
                ),
            )
            .env("HOME", &self.root)
            .env("HERDR_BIN_PATH", self.root.join("bin/herdr"))
            .env("FAKE_HERDR_LOG", self.root.join("herdr.log"))
            .env("FAKE_REAL_TMUX_LOG", self.root.join("real-tmux.log"));
        command
    }

    fn shim(&self) -> Command {
        let mut command = self.command(&self.root.join("bin/tmux"));
        command.env("HERDR_CLAUDE_CODE_AGENT_TEAMS_STATE", self.state_dir()).env("TMUX_PANE", "%0");
        command
    }

    pub(crate) fn tmux(&self, args: &[&str]) -> Output {
        self.shim().arg("-S").arg(self.socket()).args(args).output().unwrap()
    }

    pub(crate) fn tmux_with_env(&self, args: &[&str], envs: &[(&str, &str)]) -> Output {
        self.shim().arg("-S").arg(self.socket()).args(args).envs(envs.iter().copied()).output().unwrap()
    }

    pub(crate) fn tmux_without_socket(&self, args: &[&str]) -> Output {
        self.shim().args(args).output().unwrap()
    }

    pub(crate) fn lead_dir(&self) -> PathBuf {
        self.root.join("work/lead")
    }

    pub(crate) fn launcher(&self, envs: &[(&str, &str)]) -> Output {
        self.launcher_with_args(&["--model", "sonnet"], envs)
    }

    pub(crate) fn launcher_with_args(&self, args: &[&str], envs: &[(&str, &str)]) -> Output {
        fs::create_dir_all(self.lead_dir()).unwrap();
        self.command(&binary())
            .current_dir(self.lead_dir())
            .args(args)
            .envs(envs.iter().copied())
            .output()
            .unwrap()
    }

    pub(crate) fn launcher_in_a_deleted_directory(&self, envs: &[(&str, &str)]) -> Output {
        let gone = self.root.join("gone");
        fs::create_dir_all(&gone).unwrap();
        self.command(Path::new("/bin/sh"))
            .args(["-c", r#"cd "$1" && rmdir "$1" && exec "$2" --model sonnet"#, "sh"])
            .arg(&gone)
            .arg(binary())
            .envs(envs.iter().copied())
            .output()
            .unwrap()
    }

    pub(crate) fn doctor(&self, envs: &[(&str, &str)]) -> Output {
        self.command(&binary())
            .arg("doctor")
            .env("LANG", "en_US.UTF-8")
            .envs(envs.iter().copied())
            .output()
            .unwrap()
    }

    pub(crate) fn route(&self, args: &[&str]) -> Output {
        self.route_in(&self.root, args)
    }

    pub(crate) fn route_in(&self, dir: &Path, args: &[&str]) -> Output {
        self.command(&binary())
            .current_dir(dir)
            .arg("route")
            .args(args)
            .env("HERDR_CLAUDE_CODE_AGENT_TEAMS_STATE", self.state_dir())
            .output()
            .unwrap()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_herdr-claude-code-agent-teams"))
}

/// Linux refuses to run a file that any process holds open for writing ("Text file busy"), and a child forked by
/// another test thread inherits the descriptor until it execs. Writing the fakes once, before any test has spawned
/// anything, keeps them from being written while a test runs them.
fn fakes() -> &'static Path {
    static FAKES: OnceLock<PathBuf> = OnceLock::new();
    FAKES.get_or_init(|| {
        let dir =
            env::temp_dir().join(format!("herdr-claude-code-agent-teams-it-{}-fakes", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        write_executable(&dir.join("herdr"), FAKE_HERDR);
        write_executable(&dir.join("claude"), FAKE_CLAUDE);
        write_executable(&dir.join("tmux"), FAKE_REAL_TMUX);
        dir
    })
}

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

pub(crate) fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim_end().to_owned()
}

pub(crate) fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).trim_end().to_owned()
}

pub(crate) fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}
