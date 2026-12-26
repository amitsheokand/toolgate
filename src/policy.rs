//! Deterministic policy: pure `decide` over normalized [`ToolEvent`]s.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{NormalizedArgs, Phase, ToolEvent, ToolKind};
use crate::gate::{self, Rules, Verdict};
use crate::read;
use crate::run;
use crate::shell_deny::ProgramDeny;

/// Enforce applies decisions; observe logs only (vanilla arm).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PolicyMode {
    #[default]
    Enforce,
    Observe,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadRule {
    #[serde(default = "default_max_lines")]
    pub max_lines: u64,
}

impl Default for ReadRule {
    fn default() -> Self {
        Self {
            max_lines: default_max_lines(),
        }
    }
}

fn default_max_lines() -> u64 {
    read::WHOLE_FILE_LIMIT_LINES
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ScopeRule {
    #[serde(default)]
    pub require_path_scope: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipRule {
    #[serde(default = "default_min_bytes")]
    pub min_bytes: usize,
    /// One output cap in bytes for shell/MCP/Grep/Glob/Claude `Poll`
    /// post results. `None` (default) is exactly the `min_bytes` behaviour.
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

impl Default for ClipRule {
    fn default() -> Self {
        Self {
            min_bytes: default_min_bytes(),
            max_bytes: None,
        }
    }
}

fn default_min_bytes() -> usize {
    4096
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ShellRule {
    #[serde(skip)]
    pub rules: Rules,
    /// Programs refused wherever they run in a command (`[shell]` keys).
    #[serde(flatten)]
    pub program_deny: ProgramDeny,
}

/// Full policy (TOML on disk + compiled defaults).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    #[serde(default)]
    pub mode: PolicyMode,
    #[serde(default)]
    pub read: ReadRule,
    #[serde(default)]
    pub glob: ScopeRule,
    #[serde(default)]
    pub grep: ScopeRule,
    #[serde(default)]
    pub clip: ClipRule,
    #[serde(default)]
    pub shell: ShellRule,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            mode: PolicyMode::Enforce,
            read: ReadRule {
                max_lines: read::WHOLE_FILE_LIMIT_LINES,
            },
            glob: ScopeRule {
                require_path_scope: true,
            },
            grep: ScopeRule {
                require_path_scope: false,
            },
            clip: ClipRule {
                min_bytes: default_min_bytes(),
                max_bytes: None,
            },
            shell: ShellRule::default(),
        }
    }
}

/// Policy decision before harness-specific rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Deny {
        agent_message: String,
        rule_id: String,
    },
    Rewrite {
        updated_input: Value,
        rule_id: String,
    },
    ReplaceOutput {
        text: String,
        rule_id: String,
    },
}

/// Raw decision plus what to apply after mode masking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyOutcome {
    pub raw: Decision,
    pub applied: Decision,
    pub rule_id: Option<String>,
}

/// Load policy from `path` when present; missing file → defaults. Parse errors → defaults.
#[must_use]
pub fn load_policy_file(path: &Path) -> Policy {
    let text = std::fs::read_to_string(path).ok();
    let Some(text) = text else {
        return Policy::default();
    };
    toml::from_str(&text).unwrap_or_default()
}

/// Resolve mode: `TOOLGATE_POLICY` overrides file when set to `enforce` or `observe`.
#[must_use]
pub fn resolve_mode(file: &Policy, env_override: Option<&str>) -> PolicyMode {
    if let Some(v) = env_override {
        match v.trim().to_ascii_lowercase().as_str() {
            "enforce" => return PolicyMode::Enforce,
            "observe" => return PolicyMode::Observe,
            _ => {}
        }
    }
    file.mode
}

/// Pure policy evaluation (no I/O except optional archive write via `archive_dir`).
#[must_use]
pub fn decide(event: &ToolEvent, policy: &Policy, archive_dir: Option<&Path>) -> PolicyOutcome {
    let archive_writes = policy.mode != PolicyMode::Observe;
    let raw = decide_inner(event, policy, archive_dir, archive_writes);
    let rule_id = rule_id_of(&raw);
    let applied = if policy.mode == PolicyMode::Observe {
        Decision::Allow
    } else {
        raw.clone()
    };
    PolicyOutcome {
        raw,
        applied,
        rule_id,
    }
}

fn rule_id_of(d: &Decision) -> Option<String> {
    match d {
        Decision::Allow => None,
        Decision::Deny { rule_id, .. }
        | Decision::Rewrite { rule_id, .. }
        | Decision::ReplaceOutput { rule_id, .. } => Some(rule_id.clone()),
    }
}

fn decide_inner(
    event: &ToolEvent,
    policy: &Policy,
    archive_dir: Option<&Path>,
    archive_writes: bool,
) -> Decision {
    match event.phase {
        Phase::Pre => decide_pre(event, policy),
        Phase::Post => decide_post(event, policy, archive_dir, archive_writes),
    }
}

fn decide_pre(event: &ToolEvent, policy: &Policy) -> Decision {
    match &event.tool {
        ToolKind::Read => read_pre(event, policy),
        ToolKind::Glob if policy.glob.require_path_scope => scope_pre(event, "glob.unscoped"),
        ToolKind::Grep if policy.grep.require_path_scope => scope_pre(event, "grep.unscoped"),
        ToolKind::Shell => match program_deny_pre(event, &policy.shell.program_deny) {
            Decision::Allow => shell_pre(event, &policy.shell.rules, &event.cwd),
            deny => deny,
        },
        _ => Decision::Allow,
    }
}

fn decide_post(
    event: &ToolEvent,
    policy: &Policy,
    archive_dir: Option<&Path>,
    archive_writes: bool,
) -> Decision {
    let output = event.output.as_deref().unwrap_or("");
    if let Some(max_bytes) = policy.clip.max_bytes {
        let eligible = match &event.tool {
            ToolKind::Mcp { .. } => true,
            ToolKind::Shell => shell_post_clip_enabled(event.harness),
            // Not `Read`: whoever opens a file has chosen what to see and bounds it by lines.
            ToolKind::Grep | ToolKind::Glob => true,
            ToolKind::Other(name) if name == "Poll" => {
                event.harness == crate::event::Harness::Claude
            }
            _ => false,
        };
        if !eligible || output.len() <= max_bytes {
            return Decision::Allow;
        }
        return clip_output_capped(output, max_bytes, archive_dir, archive_writes);
    }
    if output.len() < policy.clip.min_bytes {
        return Decision::Allow;
    }
    let archive_dir = if archive_writes { archive_dir } else { None };
    match &event.tool {
        ToolKind::Mcp { .. } => clip_output_decision(output, policy.clip.min_bytes, archive_dir),
        ToolKind::Shell if shell_post_clip_enabled(event.harness) => {
            clip_output_decision(output, policy.clip.min_bytes, archive_dir)
        }
        _ => Decision::Allow,
    }
}

fn shell_post_clip_enabled(harness: crate::event::Harness) -> bool {
    matches!(
        harness,
        crate::event::Harness::Claude | crate::event::Harness::Opencode | crate::event::Harness::Pi
    )
}

fn read_pre(event: &ToolEvent, policy: &Policy) -> Decision {
    // Cursor drops offset/limit from the preToolUse payload and also fires a bare
    // `Read {file_path}` before StrReplace, so a windowed read, an edit and a whole-file
    // read look the same here. The cap cannot be judged at pre for this harness.
    if event.harness == crate::event::Harness::Cursor {
        return Decision::Allow;
    }
    if event.args.offset.is_some() || event.args.limit.is_some() {
        return Decision::Allow;
    }
    let path = event.args.path.as_deref();
    let Some(path) = path else {
        return Decision::Allow;
    };
    let cwd = Path::new(&event.cwd);
    let abs = resolve_path(cwd, path);
    let lines = read::count_file_lines(&abs);
    if lines.is_none_or(|n| n <= policy.read.max_lines) {
        return Decision::Allow;
    }
    let total = lines.unwrap_or(policy.read.max_lines + 1);
    Decision::Deny {
        agent_message: format!(
            "{path} has {total} lines; whole-file reads over {} lines are capped. \
             Re-read with offset/limit for the range you need, or call one-grep `context` \
             for the enclosing symbol.",
            policy.read.max_lines
        ),
        rule_id: "read.whole_file_cap".into(),
    }
}

fn scope_pre(event: &ToolEvent, rule_id: &str) -> Decision {
    if args_has_path_scope(&event.args) {
        return Decision::Allow;
    }
    Decision::Deny {
        agent_message: format!(
            "Unscoped {} at repo root floods context. Pass a path scope (directory or \
             path-qualified pattern) so the search stays bounded.",
            rule_id.split('.').next().unwrap_or("search")
        ),
        rule_id: rule_id.to_owned(),
    }
}

fn args_has_path_scope(args: &NormalizedArgs) -> bool {
    if let Some(p) = &args.path {
        let p = p.trim();
        if !p.is_empty() && p != "." && p != "./" {
            return true;
        }
    }
    if let Some(pat) = &args.pattern {
        if pat.contains('/') || pat.contains('\\') {
            return true;
        }
    }
    false
}

fn program_deny_pre(event: &ToolEvent, deny: &ProgramDeny) -> Decision {
    let cmd = event.args.command.as_deref().unwrap_or("");
    let harness = format!("{:?}", event.harness).to_lowercase();
    match deny.for_harness(&harness).denied(cmd) {
        None => Decision::Allow,
        Some(found) => Decision::Deny {
            agent_message: if deny.deny_message.is_empty() {
                format!("`{found}` is refused by policy")
            } else {
                format!("`{found}` is refused: {}", deny.deny_message)
            },
            rule_id: "shell.program_deny".into(),
        },
    }
}

fn shell_pre(event: &ToolEvent, rules: &Rules, root: &str) -> Decision {
    let cmd = event.args.command.as_deref().unwrap_or("");
    let argv = parse_shell_argv(cmd);
    let Some(argv) = argv else {
        return Decision::Allow;
    };
    if let Some(v) = gate::rules_verdict(&argv, rules, root) {
        let msg = match v {
            Verdict::Allow => return Decision::Allow,
            Verdict::Ask(m) | Verdict::Block(m) => m,
        };
        return Decision::Deny {
            agent_message: msg,
            rule_id: "shell.rules_deny".into(),
        };
    }
    Decision::Allow
}

fn parse_shell_argv(cmd: &str) -> Option<Vec<String>> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    for ch in trimmed.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            continue;
        }
        if ch == '\\' && in_double {
            escape = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if ch.is_whitespace() && !in_single && !in_double {
            if !cur.is_empty() {
                out.push(cur.clone());
                cur.clear();
            }
            continue;
        }
        cur.push(ch);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    if out.is_empty() { None } else { Some(out) }
}

fn clip_output_decision(output: &str, min_bytes: usize, archive_dir: Option<&Path>) -> Decision {
    if output.len() < min_bytes {
        return Decision::Allow;
    }
    let clipped = run::clip_utf8(output, run::OUTPUT_CAP_BYTES);
    let text = if let Some(dir) = archive_dir {
        if let Some(path) = archive_output(output, dir) {
            format!(
                "{clipped}\n\n[toolgate] full output archived at {}",
                path.display()
            )
        } else {
            clipped
        }
    } else {
        clipped
    };
    Decision::ReplaceOutput {
        text,
        rule_id: "clip.output".into(),
    }
}

/// `max_bytes` path: clip only when the full output is archived, so an
/// unwritable (or unconfigured) archive passes the result unshortened.
/// In observe mode no archive is written and the raw decision is the
/// would-be clip; `decide` masks it to `Allow`.
fn clip_output_capped(
    output: &str,
    max_bytes: usize,
    archive_dir: Option<&Path>,
    archive_writes: bool,
) -> Decision {
    if output.len() <= max_bytes {
        return Decision::Allow;
    }
    let clipped = run::clip_utf8(output, max_bytes);
    if !archive_writes {
        return Decision::ReplaceOutput {
            text: clipped,
            rule_id: "clip.output".into(),
        };
    }
    let Some(dir) = archive_dir else {
        return Decision::Allow;
    };
    let Some(path) = archive_output(output, dir) else {
        return Decision::Allow;
    };
    Decision::ReplaceOutput {
        text: format!(
            "{clipped}\n\n[toolgate] full output archived at {}",
            path.display()
        ),
        rule_id: "clip.output".into(),
    }
}

fn archive_output(body: &str, dir: &Path) -> Option<PathBuf> {
    use sha2::{Digest, Sha256};
    let hash = format!("{:x}", Sha256::digest(body.as_bytes()));
    if std::fs::create_dir_all(dir).is_err() {
        return None;
    }
    let path = dir.join(format!("{hash}.log"));
    if std::fs::write(&path, body).is_err() {
        return None;
    }
    Some(path)
}

fn resolve_path(cwd: &Path, raw: &str) -> PathBuf {
    if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        cwd.join(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{Harness, NormalizedArgs, Phase};

    fn ev(tool: ToolKind, phase: Phase, args: NormalizedArgs) -> ToolEvent {
        ToolEvent {
            harness: Harness::Cursor,
            phase,
            tool,
            args,
            output: None,
            session_id: "s".into(),
            cwd: "/tmp/ws".into(),
        }
    }

    #[test]
    fn observe_mode_skips_archive_write() {
        let dir = tempfile::tempdir().expect("tempdir");
        let big = "x".repeat(5000);
        let mut policy = Policy::default();
        policy.mode = PolicyMode::Observe;
        let event = ToolEvent {
            output: Some(big),
            harness: Harness::Opencode,
            phase: Phase::Post,
            tool: ToolKind::Shell,
            args: NormalizedArgs::default(),
            session_id: "s".into(),
            cwd: dir.path().to_string_lossy().into_owned(),
        };
        let archive = dir.path().join("archive");
        let out = decide(&event, &policy, Some(&archive));
        assert!(matches!(out.raw, Decision::ReplaceOutput { .. }));
        assert_eq!(out.applied, Decision::Allow);
        assert!(
            !archive.exists() || std::fs::read_dir(&archive).is_ok_and(|mut d| d.next().is_none()),
            "observe must not archive"
        );
    }

    #[test]
    fn observe_mode_masks_decision() {
        let dir = tempfile::tempdir().expect("tempdir");
        let big = "x".repeat(5000);
        let mut policy = Policy::default();
        policy.mode = PolicyMode::Observe;
        let event = ToolEvent {
            output: Some(big),
            harness: Harness::Opencode,
            phase: Phase::Post,
            tool: ToolKind::Shell,
            args: NormalizedArgs::default(),
            session_id: "s".into(),
            cwd: dir.path().to_string_lossy().into_owned(),
        };
        let out = decide(&event, &policy, Some(dir.path()));
        assert!(matches!(out.raw, Decision::ReplaceOutput { .. }));
        assert_eq!(out.applied, Decision::Allow);
    }

    #[test]
    fn glob_unscoped_denied() {
        let policy = Policy::default();
        let event = ev(
            ToolKind::Glob,
            Phase::Pre,
            NormalizedArgs {
                pattern: Some("*.rs".into()),
                ..Default::default()
            },
        );
        let out = decide(&event, &policy, None);
        assert!(matches!(out.raw, Decision::Deny { .. }));
    }

    #[test]
    fn shell_deny_rm_rf() {
        let policy = Policy::default();
        let event = ev(
            ToolKind::Shell,
            Phase::Pre,
            NormalizedArgs {
                command: Some("rm -rf /".into()),
                ..Default::default()
            },
        );
        let out = decide(&event, &policy, None);
        assert!(matches!(out.raw, Decision::Deny { .. }));
    }

    #[test]
    fn shell_program_deny_from_policy_file() {
        let policy: Policy = toml::from_str(
            r#"
mode = "enforce"
[shell]
deny_programs = ["kill", "pkill", "killall"]
deny_subcommands = [["systemctl", "kill"]]
deny_message = "use coord-argon bin/kill-exact"
[[shell.exceptions]]
command = "kill-exact"
reason = "ends one pid only when PID:START matches"
"#,
        )
        .unwrap();
        let run = |cmd: &str| {
            let event = ev(
                ToolKind::Shell,
                Phase::Pre,
                NormalizedArgs {
                    command: Some(cmd.into()),
                    ..Default::default()
                },
            );
            decide(&event, &policy, None).raw
        };
        match run("true; bash -c 'pkill -f x'") {
            Decision::Deny {
                agent_message,
                rule_id,
            } => {
                assert_eq!(rule_id, "shell.program_deny");
                assert!(agent_message.contains("kill-exact"), "{agent_message}");
            }
            other => panic!("not denied: {other:?}"),
        }
        assert_eq!(run("kill-exact --yes 1:2"), Decision::Allow);
        // the compiled rules still apply
        assert!(matches!(run("rm -rf /"), Decision::Deny { .. }));
    }

    fn post_ev(harness: Harness, tool: ToolKind, output: String) -> ToolEvent {
        ToolEvent {
            harness,
            phase: Phase::Post,
            tool,
            args: NormalizedArgs::default(),
            output: Some(output),
            session_id: "s".into(),
            cwd: "/tmp/ws".into(),
        }
    }

    fn capped_policy(max_bytes: usize) -> Policy {
        let mut policy = Policy::default();
        policy.clip.max_bytes = Some(max_bytes);
        policy
    }

    fn capped_tools() -> Vec<(Harness, ToolKind)> {
        vec![
            (Harness::Opencode, ToolKind::Shell),
            (
                Harness::Cursor,
                ToolKind::Mcp {
                    server: "srv".into(),
                    tool: "t".into(),
                },
            ),
            (Harness::Claude, ToolKind::Grep),
            (Harness::Cursor, ToolKind::Glob),
            (Harness::Claude, ToolKind::Other("Poll".into())),
        ]
    }

    fn head_tail_len(clipped: &str) -> usize {
        let (head, rest) = clipped.split_once("... [").expect("elision head");
        let (_, tail) = rest.split_once("] ...").expect("elision tail");
        head.len() + tail.len()
    }

    #[test]
    fn max_bytes_parses_and_defaults_to_none() {
        let policy: Policy = toml::from_str("[clip]\nmax_bytes = 123\n").expect("toml");
        assert_eq!(policy.clip.max_bytes, Some(123));
        assert_eq!(policy.clip.min_bytes, default_min_bytes());
        let policy: Policy = toml::from_str("").expect("empty toml");
        assert_eq!(policy.clip.max_bytes, None);
    }

    #[test]
    fn max_bytes_at_cap_passes_and_over_cap_clips_each_tool() {
        let dir = tempfile::tempdir().expect("tempdir");
        let archive = dir.path().join("archive");
        let policy = capped_policy(128);
        for (harness, tool) in capped_tools() {
            let at = post_ev(harness, tool.clone(), "x".repeat(128));
            assert_eq!(
                decide(&at, &policy, Some(&archive)).applied,
                Decision::Allow,
                "{tool:?} at cap"
            );
            let over_text = "x".repeat(129);
            let over = post_ev(harness, tool.clone(), over_text.clone());
            let out = decide(&over, &policy, Some(&archive));
            let Decision::ReplaceOutput { text, rule_id } = &out.applied else {
                panic!("{tool:?} over cap must clip, got {:?}", out.applied);
            };
            assert_eq!(rule_id, "clip.output", "{tool:?}");
            let (clipped, path) = text
                .split_once("\n\n[toolgate] full output archived at ")
                .expect("archive line");
            assert!(
                head_tail_len(clipped) <= 128,
                "{tool:?} head+tail over cap: {clipped:?}"
            );
            assert_eq!(
                std::fs::read_to_string(path).expect("archive read"),
                over_text,
                "{tool:?} archive must hold the whole output"
            );
        }
    }

    #[test]
    fn max_bytes_unset_leaves_read_grep_glob_poll_untouched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let policy = Policy::default();
        assert_eq!(policy.clip.max_bytes, None);
        for (harness, tool) in [
            (Harness::Claude, ToolKind::Read),
            (Harness::Claude, ToolKind::Grep),
            (Harness::Claude, ToolKind::Glob),
            (Harness::Claude, ToolKind::Other("Poll".into())),
        ] {
            let event = post_ev(harness, tool.clone(), "x".repeat(9000));
            assert_eq!(
                decide(&event, &policy, Some(dir.path())).applied,
                Decision::Allow,
                "{tool:?} without max_bytes"
            );
        }
    }

    #[test]
    fn max_bytes_never_cuts_a_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let policy = capped_policy(128);
        for harness in [
            Harness::Claude,
            Harness::Cursor,
            Harness::Opencode,
            Harness::Pi,
        ] {
            let event = post_ev(harness, ToolKind::Read, "x".repeat(20_000));
            assert_eq!(
                decide(&event, &policy, Some(dir.path())).applied,
                Decision::Allow,
                "{harness:?}"
            );
        }
    }

    #[test]
    fn max_bytes_archive_not_writable_passes_unshortened() {
        let dir = tempfile::tempdir().expect("tempdir");
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "not a directory").expect("blocker file");
        let archive = blocker.join("archive");
        let policy = capped_policy(128);
        for (harness, tool) in capped_tools() {
            let event = post_ev(harness, tool.clone(), "x".repeat(129));
            assert_eq!(
                decide(&event, &policy, Some(&archive)).applied,
                Decision::Allow,
                "{tool:?} with unwritable archive"
            );
            assert_eq!(
                decide(&event, &policy, None).applied,
                Decision::Allow,
                "{tool:?} with no archive dir"
            );
        }
    }

    #[test]
    fn max_bytes_utf8_border_clips_without_replacement_char() {
        let dir = tempfile::tempdir().expect("tempdir");
        let archive = dir.path().join("archive");
        let policy = capped_policy(64);
        let body = format!("a{}", "α".repeat(60));
        assert!(body.len() > 64);
        let event = post_ev(Harness::Claude, ToolKind::Grep, body.clone());
        let out = decide(&event, &policy, Some(&archive));
        let Decision::ReplaceOutput { text, .. } = &out.applied else {
            panic!("must clip, got {:?}", out.applied);
        };
        assert!(!text.contains('\u{FFFD}'), "{text:?}");
        let (clipped, path) = text
            .split_once("\n\n[toolgate] full output archived at ")
            .expect("archive line");
        assert!(head_tail_len(clipped) <= 64, "{clipped:?}");
        assert_eq!(std::fs::read_to_string(path).expect("archive read"), body);
    }

    #[test]
    fn max_bytes_shell_harness_list_and_poll_harness_stay() {
        let dir = tempfile::tempdir().expect("tempdir");
        let policy = capped_policy(128);
        for harness in [Harness::Cursor, Harness::Muse] {
            let event = post_ev(harness, ToolKind::Shell, "x".repeat(500));
            assert_eq!(
                decide(&event, &policy, Some(dir.path())).applied,
                Decision::Allow,
                "shell on {harness:?} is not post-clipped"
            );
        }
        let poll = post_ev(
            Harness::Cursor,
            ToolKind::Other("Poll".into()),
            "x".repeat(500),
        );
        assert_eq!(
            decide(&poll, &policy, Some(dir.path())).applied,
            Decision::Allow,
            "Poll is only capped on Claude"
        );
    }

    #[test]
    fn telemetry_digest_paths_no_raw_in_policy() {
        let policy = Policy::default();
        let event = ev(
            ToolKind::Read,
            Phase::Pre,
            NormalizedArgs {
                path: Some("secret.txt".into()),
                ..Default::default()
            },
        );
        let out = decide(&event, &policy, None);
        assert_eq!(out.applied, Decision::Allow);
    }
}
