//! Program deny for shell commands: a small parser of the command line, so a
//! denied program is found wherever the shell would run it, not only as the
//! first word.
//!
//! The command is split into simple commands at the shell's separators
//! (`;` `&` `|` `&&` `||` newlines, `(` `)` `{` `}`, `$(` and backticks, also
//! inside double quotes, since the shell runs those). Each simple command is
//! then unwrapped: leading `NAME=value` assignments and grammar words (`if`,
//! `then`, `!` …) are skipped, a wrapper from [`UNWRAP`] is stepped over with
//! its options, and `bash -c`, `sh -c`, `zsh -c`, `dash -c` and `eval` strings
//! are parsed again as commands. What is left is the program the shell runs;
//! its basename is compared with the policy's deny set.
//!
//! The only name lists are the policy's deny set and [`UNWRAP`] / [`SHELLS`].
//! The hook sees the command a worker types, not the body of a script file it
//! runs, so a script's own `trap 'kill "$child"' EXIT` is not seen.

use serde::{Deserialize, Serialize};

/// Wrappers that run their argument as a program, with the options of each
/// that take a value (so the value is not read as the program).
const UNWRAP: &[(&str, &[&str])] = &[
    ("command", &[]),
    ("builtin", &[]),
    ("exec", &["-a"]),
    (
        "env",
        &["-u", "--unset", "-C", "--chdir", "-S", "--split-string"],
    ),
    (
        "xargs",
        &[
            "-I",
            "-i",
            "-n",
            "-P",
            "-L",
            "-l",
            "-d",
            "-s",
            "-E",
            "-e",
            "-a",
            "--arg-file",
            "--delimiter",
            "--max-args",
            "--max-procs",
            "--max-lines",
            "--replace",
            "--eof",
            "--max-chars",
        ],
    ),
    ("nice", &["-n", "--adjustment"]),
    ("nohup", &[]),
    ("setsid", &[]),
    ("stdbuf", &["-i", "-o", "-e"]),
    (
        "sudo",
        &["-u", "-g", "-h", "-p", "-C", "-D", "-U", "-T", "-r", "-t"],
    ),
    ("doas", &["-u", "-C"]),
    ("time", &["-f", "-o", "--format", "--output"]),
    (
        "setpriv",
        &[
            "--reuid",
            "--regid",
            "--groups",
            "--inh-caps",
            "--ambient-caps",
            "--bounding-set",
            "--securebits",
            "--pdeathsig",
            "--selinux-label",
            "--apparmor-profile",
        ],
    ),
    (
        "systemd-run",
        &[
            "-p",
            "--property",
            "-E",
            "--setenv",
            "-u",
            "--unit",
            "-M",
            "--machine",
            "-H",
            "--host",
            "--uid",
            "--gid",
            "--slice",
            "--description",
            "--working-directory",
            "--nice",
            "--service-type",
            "--on-active",
            "--on-calendar",
            "--on-boot",
            "--on-startup",
            "--on-unit-active",
            "--on-unit-inactive",
            "--path-property",
            "--socket-property",
            "--timer-property",
        ],
    ),
    ("timeout", &["-s", "-k", "--signal", "--kill-after"]),
];

/// Shells whose `-c` string is itself a command line.
const SHELLS: &[&str] = &["bash", "sh", "zsh", "dash", "ksh"];

/// Shell grammar words that may start a simple command before the program.
const GRAMMAR: &[&str] = &[
    "if", "then", "else", "elif", "do", "while", "until", "!", "fi", "done", "esac",
];

/// One allowed command, named with the reason it is allowed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exception {
    /// The program exactly as typed (a basename or a full path).
    pub command: String,
    /// Why it is allowed; shown in the policy, never matched.
    pub reason: String,
}

/// `[shell]` keys of the policy file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ProgramDeny {
    /// Program basenames refused wherever they run in a command.
    #[serde(default)]
    pub deny_programs: Vec<String>,
    /// `[program, subcommand]` pairs refused, e.g. `["systemctl", "kill"]`.
    #[serde(default)]
    pub deny_subcommands: Vec<Vec<String>>,
    /// Longer commands refused, e.g. `["gh", "pr", "create"]`; options before and between the words are skipped.
    #[serde(default)]
    pub deny_commands: Vec<CommandDeny>,
    /// Named commands always allowed, each with its reason.
    #[serde(default)]
    pub exceptions: Vec<Exception>,
    /// Text shown to the agent on a deny; it should name the allowed route.
    #[serde(default)]
    pub deny_message: String,
}

/// One refused command prefix, for every harness unless `harnesses` names some.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CommandDeny {
    pub words: Vec<String>,
    #[serde(default)]
    pub harnesses: Vec<String>,
}

const RTK_RUNNERS: &[&str] = &["proxy", "run", "err", "test", "summary"];

/// Options of the refused programs that take the next word as their value.
const VALUED_GLOBALS: &[&str] = &[
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--exec-path",
    "--config-env",
    "-R",
    "--repo",
    "--hostname",
];

fn starts_with_operands(args: &[String], want: &[String]) -> bool {
    let mut want = want.iter();
    let Some(mut next) = want.next() else {
        return true;
    };
    let mut i = 0;
    while i < args.len() {
        let word = args[i].as_str();
        if word.starts_with('-') {
            i += if VALUED_GLOBALS.contains(&word) { 2 } else { 1 };
            continue;
        }
        if word != next {
            return false;
        }
        match want.next() {
            Some(n) => next = n,
            None => return true,
        }
        i += 1;
    }
    false
}

impl ProgramDeny {
    /// The policy as `harness` sees it: command rules limited to other harnesses are left out.
    #[must_use]
    pub fn for_harness(&self, harness: &str) -> Self {
        let mut out = self.clone();
        out.deny_commands
            .retain(|r| r.harnesses.is_empty() || r.harnesses.iter().any(|h| h == harness));
        out
    }

    /// The first denied program found in `cmd`, as `program` or `program sub`.
    #[must_use]
    pub fn denied(&self, cmd: &str) -> Option<String> {
        if self.deny_programs.is_empty()
            && self.deny_subcommands.is_empty()
            && self.deny_commands.is_empty()
        {
            return None;
        }
        self.scan(cmd, 0)
    }

    fn scan(&self, cmd: &str, depth: usize) -> Option<String> {
        if depth > 8 {
            return None;
        }
        split_simple_commands(cmd)
            .into_iter()
            .find_map(|words| self.check_words(&words, depth))
    }

    fn check_words(&self, words: &[String], depth: usize) -> Option<String> {
        let mut i = 0;
        loop {
            // assignments and grammar words before the program
            while i < words.len()
                && (is_assignment(&words[i]) || GRAMMAR.contains(&words[i].as_str()))
            {
                i += 1;
            }
            let prog = words.get(i)?;
            if self.exceptions.iter().any(|e| &e.command == prog) {
                return None;
            }
            let base = basename(prog);
            if self.deny_programs.iter().any(|d| d == base) {
                return Some(base.to_string());
            }
            if let Some(sub) = first_operand(&words[i + 1..]) {
                if self
                    .deny_subcommands
                    .iter()
                    .any(|p| p.len() == 2 && p[0] == base && p[1] == sub)
                {
                    return Some(format!("{base} {sub}"));
                }
            }
            if let Some(rule) = self.deny_commands.iter().find(|r| {
                r.words.first().is_some_and(|w| w == base)
                    && starts_with_operands(&words[i + 1..], &r.words[1..])
            }) {
                return Some(rule.words.join(" "));
            }
            // `rtk <program> ...` runs the program (a Pi extension rewrites commands into this form), as do
            // `rtk proxy|run|err|test|summary <command>`.
            if base == "rtk" {
                i += 1;
                while words.get(i).is_some_and(|w| w.starts_with('-')) {
                    i += 1;
                }
                if words
                    .get(i)
                    .is_some_and(|w| RTK_RUNNERS.contains(&w.as_str()))
                {
                    i += 1;
                    while let Some(w) = words.get(i).filter(|w| w.starts_with('-')) {
                        if w == "-c" {
                            return self.shell_c(&words[i..], depth);
                        }
                        i += 1;
                    }
                }
                continue;
            }
            let rest = &words[i + 1..];
            // the command follows -c / --command
            if base == "nix" || base == "script" {
                let at = rest.iter().position(|w| {
                    // `script -qc` bundles the flag
                    w == "--command"
                        || w == "-c"
                        || (base == "script"
                            && !w.starts_with("--")
                            && w.starts_with('-')
                            && w.ends_with('c'))
                })?;
                let after = &rest[at + 1..];
                return if base == "script" {
                    self.scan(after.first()?, depth + 1)
                } else {
                    self.check_words(after, depth + 1)
                };
            }
            if base == "direnv" {
                return match rest {
                    [exec, _dir, cmd @ ..] if exec == "exec" => self.check_words(cmd, depth + 1),
                    _ => None,
                };
            }
            // watch hands its arguments to `sh -c`
            if base == "watch" {
                let mut at = 0;
                while let Some(w) = rest.get(at).filter(|w| w.starts_with('-')) {
                    at += if ["-n", "--interval", "-q", "--equexit"].contains(&w.as_str()) {
                        2
                    } else {
                        1
                    };
                }
                return self.scan(&rest.get(at..)?.join(" "), depth + 1);
            }
            if SHELLS.contains(&base) {
                return self.shell_c(&words[i + 1..], depth);
            }
            if base == "eval" {
                return self.scan(&words[i + 1..].join(" "), depth + 1);
            }
            let (_, valued) = UNWRAP.iter().find(|(w, _)| *w == base)?;
            i += 1;
            // options of the wrapper; `timeout` then takes its duration
            while i < words.len() {
                let w = &words[i];
                if w == "--" {
                    i += 1;
                    break;
                }
                if base == "env" && is_assignment(w) {
                    i += 1;
                    continue;
                }
                if !w.starts_with('-') || w == "-" {
                    break;
                }
                i += if valued.contains(&w.as_str()) { 2 } else { 1 };
            }
            if base == "timeout" && i < words.len() {
                i += 1;
            }
        }
    }

    fn shell_c(&self, args: &[String], depth: usize) -> Option<String> {
        let mut it = args.iter();
        while let Some(a) = it.next() {
            if a.starts_with('-') && !a.starts_with("--") && a.contains('c') {
                return it.next().and_then(|s| self.scan(s, depth + 1));
            }
            if !a.starts_with('-') {
                return None; // a script file: its body is not seen
            }
        }
        None
    }
}

fn basename(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

fn is_assignment(w: &str) -> bool {
    match w.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !name.starts_with(|c: char| c.is_ascii_digit())
        }
        None => false,
    }
}

fn first_operand(args: &[String]) -> Option<&str> {
    args.iter()
        .map(String::as_str)
        .find(|a| !a.starts_with('-'))
}

/// Split a command line into simple commands (lists of words, quotes
/// removed). Command substitutions start a new simple command even inside
/// double quotes; single quotes keep everything literal.
fn split_simple_commands(cmd: &str) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut has_word = false;
    let (mut single, mut double) = (false, false);
    // quoting state outside each open `$(`: inside it the shell starts unquoted again
    let mut outer: Vec<bool> = Vec::new();
    let mut chars = cmd.chars().peekable();

    fn end_word(words: &mut Vec<String>, cur: &mut String, has_word: &mut bool) {
        if *has_word {
            words.push(std::mem::take(cur));
            *has_word = false;
        }
    }
    fn end_cmd(out: &mut Vec<Vec<String>>, words: &mut Vec<String>) {
        if !words.is_empty() {
            out.push(std::mem::take(words));
        }
    }

    while let Some(c) = chars.next() {
        if single {
            if c == '\'' {
                single = false;
            } else {
                cur.push(c);
            }
            continue;
        }
        match c {
            '\\' => {
                if let Some(n) = chars.next() {
                    if n != '\n' {
                        cur.push(n);
                        has_word = true;
                    }
                }
            }
            '\'' if !double => {
                single = true;
                has_word = true;
            }
            '"' => {
                double = !double;
                has_word = true;
            }
            '$' if chars.peek() == Some(&'(') => {
                chars.next();
                end_word(&mut words, &mut cur, &mut has_word);
                end_cmd(&mut out, &mut words);
                outer.push(double);
                double = false;
            }
            '`' => {
                end_word(&mut words, &mut cur, &mut has_word);
                end_cmd(&mut out, &mut words);
            }
            ')' if !double || !outer.is_empty() => {
                end_word(&mut words, &mut cur, &mut has_word);
                end_cmd(&mut out, &mut words);
                if let Some(d) = outer.pop() {
                    double = d;
                }
            }
            _ if double => {
                cur.push(c);
                has_word = true;
            }
            ';' | '&' | '|' | '\n' | '(' | '{' | '}' => {
                end_word(&mut words, &mut cur, &mut has_word);
                end_cmd(&mut out, &mut words);
            }
            _ if c.is_whitespace() => end_word(&mut words, &mut cur, &mut has_word),
            _ => {
                cur.push(c);
                has_word = true;
            }
        }
    }
    end_word(&mut words, &mut cur, &mut has_word);
    end_cmd(&mut out, &mut words);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> ProgramDeny {
        ProgramDeny {
            deny_programs: vec!["kill".into(), "pkill".into(), "killall".into()],
            deny_subcommands: vec![vec!["systemctl".into(), "kill".into()]],
            deny_commands: vec![],
            exceptions: vec![Exception {
                command: "/home/u/work/coord-argon/bin/kill-exact".into(),
                reason: "ends one pid only when PID:START matches".into(),
            }],
            deny_message: "use kill-exact".into(),
        }
    }

    #[test]
    fn a_command_rule_skips_options_and_keeps_to_its_harnesses() {
        let rule = |words: &[&str], harnesses: &[&str]| CommandDeny {
            words: words.iter().map(ToString::to_string).collect(),
            harnesses: harnesses.iter().map(ToString::to_string).collect(),
        };
        let p = ProgramDeny {
            deny_commands: vec![
                rule(&["git", "push"], &["cursor", "pi"]),
                rule(&["gh", "pr", "create"], &[]),
            ],
            ..ProgramDeny::default()
        };
        let worker = p.for_harness("pi");
        for cmd in [
            "git push",
            "git -C /tmp/x push origin main",
            "git -c a=b --git-dir /x push",
            "timeout 5 git push",
            "bash -c 'git push'",
            "true && gh pr create --fill",
            "gh -R o/r pr create",
            "gh pr -R o/r create",
        ] {
            assert!(worker.denied(cmd).is_some(), "not denied: {cmd}");
        }
        for cmd in [
            "git log push",
            "git stash push",
            "echo git push",
            "gh pr view 1",
            "gh pr list",
        ] {
            assert_eq!(worker.denied(cmd), None, "denied: {cmd}");
        }
        let driver = p.for_harness("claude");
        assert_eq!(driver.denied("git push"), None);
        assert!(driver.denied("gh pr create").is_some());
    }

    #[test]
    fn rtk_does_not_hide_the_program() {
        let p = policy();
        for cmd in [
            "rtk kill 1",
            "rtk -v kill 1",
            "rtk proxy kill 1",
            "rtk proxy -- kill 1",
            "rtk err pkill x",
            "rtk test kill 1",
            "rtk summary killall x",
            "rtk run -c 'kill 1'",
            "rtk systemctl --user kill x",
            "timeout 5 rtk proxy env A=1 kill 1",
        ] {
            assert!(p.denied(cmd).is_some(), "not denied: {cmd}");
        }
        for cmd in [
            "rtk git log",
            "rtk grep kill src",
            "rtk proxy echo kill",
            "rtk gain",
        ] {
            assert_eq!(p.denied(cmd), None, "denied: {cmd}");
        }
    }

    #[test]
    fn other_wrappers_do_not_hide_the_program() {
        let p = policy();
        for cmd in [
            "nix develop -c kill 1",
            "nix develop .#pe --command kill 1",
            "nix shell nixpkgs#procps -c pkill x",
            "nix develop -c bash -c 'kill 1'",
            "direnv exec . kill 1",
            "setpriv --no-new-privs kill 1",
            "setpriv --reuid 1000 -- kill 1",
            "systemd-run --user --wait -p A=b -E X=1 --unit=u kill 1",
            "systemd-run --user --unit u -- kill 1",
            "watch -n 1 kill 1",
            "watch 'kill 1'",
            "script -qc 'kill 1' /dev/null",
            "script -c \"kill 1\"",
        ] {
            assert!(p.denied(cmd).is_some(), "not denied: {cmd}");
        }
        for cmd in [
            "nix build .#kill",
            "nix develop -c cargo test",
            "direnv allow",
            "systemd-run --user echo kill",
            "watch -n 1 ls",
            "script -c 'echo kill' log",
        ] {
            assert_eq!(p.denied(cmd), None, "denied: {cmd}");
        }
    }

    #[test]
    fn each_spelling_is_denied() {
        let p = policy();
        for cmd in [
            "kill 123",
            "kill -9 123",
            "pkill -f nix-guarded-build",
            "killall python3",
            "command kill 1",
            "/bin/kill 1",
            "/run/current-system/sw/bin/kill -TERM 1",
            "\\kill 1",
            "'kill' 1",
            "env kill 1",
            "env -i PATH=/bin FOO=1 kill 1",
            "FOO=1 kill 1",
            "pgrep x | xargs kill",
            "pgrep x | xargs -r -n 1 kill -9",
            "bash -c 'kill 1'",
            "sh -c \"sleep 1; kill $!\"",
            "zsh -lc 'pkill x'",
            "systemctl kill foo.service",
            "systemctl --user kill foo.service",
            "sudo kill 1",
            "nohup kill 1",
            "nice -n 5 kill 1",
            "timeout 5 kill 1",
            "timeout -s KILL 5 pkill x",
            "true; kill 1",
            "true && kill 1",
            "false || killall x",
            "sleep 1 & kill %1",
            "echo $(kill 1)",
            "echo \"$(pkill x)\"",
            "echo `kill 1`",
            "(kill 1)",
            "{ kill 1; }",
            "if true; then kill 1; fi",
            "for p in 1 2; do kill $p; done",
            "eval kill 1",
            "eval 'pkill x'",
            "exec kill 1",
            "x=1\nkill 1",
        ] {
            assert!(p.denied(cmd).is_some(), "not denied: {cmd}");
        }
        assert_eq!(
            p.denied("systemctl --user kill x").as_deref(),
            Some("systemctl kill")
        );
    }

    #[test]
    fn kill_exact_and_ordinary_commands_are_allowed() {
        let p = policy();
        for cmd in [
            "/home/u/work/coord-argon/bin/kill-exact 123:456",
            "/home/u/work/coord-argon/bin/kill-exact --yes 123:456",
            "kill-exact 123:456",
            "timeout 30 cargo test",
            "systemctl --user restart foo.service",
            "systemctl --user stop foo.service",
            "echo 'kill 1'",
            "echo \"do not kill it\"",
            "git commit -m 'kill the old path'",
            "grep -n kill src/main.rs",
            "rg 'pkill|killall' .",
            "bash tools/run.sh",
            "./scripts/with-trap.sh",
            "skill 1",
            "man kill",
            "",
        ] {
            assert_eq!(p.denied(cmd), None, "denied: {cmd}");
        }
    }

    #[test]
    fn an_empty_policy_denies_nothing() {
        assert_eq!(ProgramDeny::default().denied("kill 1"), None);
    }
}
