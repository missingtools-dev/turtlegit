//! Hint for custom merge tools without `mergetool.<name>.trustExitCode`.
//!
//! A tool defined through `mergetool.<name>.cmd` that is not one of git's built-in tools and
//! has no `trustExitCode` makes `git mergetool` ask "Was the merge successful?" on the terminal
//! once the tool exits. TurtleGIT starts the tool without a terminal, so that question can
//! never be answered. [`trust_exit_code_hint`] detects the situation from the output of
//! [`mergetool_config_command`]; the UI shows the text as a short, non-blocking note.

use std::path::Path;

use super::GitCommand;

/// Tools git knows by itself (`git mergetool --tool-help`); their exit code handling is built in.
pub const BUILTIN_MERGETOOLS: [&str; 23] = [
    "araxis",
    "bc",
    "bc3",
    "codecompare",
    "deltawalker",
    "diffmerge",
    "diffuse",
    "ecmerge",
    "emerge",
    "examdiff",
    "guiffy",
    "gvimdiff",
    "kdiff3",
    "meld",
    "nvimdiff",
    "opendiff",
    "p4merge",
    "smerge",
    "tkdiff",
    "tortoisemerge",
    "vimdiff",
    "winmerge",
    "xxdiff",
];

/// `git config --get-regexp ^mergetool\.`: every `mergetool.*` setting, one `key value` per line.
pub fn mergetool_config_command(root: &Path) -> GitCommand {
    GitCommand::new(["config", "--get-regexp", r"^mergetool\."]).cwd(root)
}

/// The note to show before starting `tool`, or `None` when nothing is wrong. `config` is the
/// stdout of [`mergetool_config_command`].
pub fn trust_exit_code_hint(tool: &str, config: &str) -> Option<String> {
    let tool = tool.trim();
    if tool.is_empty() || BUILTIN_MERGETOOLS.contains(&tool) {
        return None;
    }
    let (mut has_cmd, mut has_trust) = (false, false);
    for line in config.lines() {
        let key = line.split_whitespace().next().unwrap_or("");
        let Some(rest) = key.strip_prefix("mergetool.") else {
            continue;
        };
        // `mergetool.<name>.<variable>`: the name may contain dots, the variable never does.
        let Some((name, var)) = rest.rsplit_once('.') else {
            continue;
        };
        if name != tool {
            continue;
        }
        match var.to_ascii_lowercase().as_str() {
            "cmd" => has_cmd = true,
            "trustexitcode" => has_trust = true,
            _ => {}
        }
    }
    (has_cmd && !has_trust).then(|| {
        format!(
            "Hint: merge tool '{tool}' has no mergetool.{tool}.trustExitCode. Without it git asks \
             \"Was the merge successful?\" in a terminal after the tool exits. Set it with \
             'git config mergetool.{tool}.trustExitCode true' if the tool's exit code is reliable."
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::TestRepo;
    use crate::git::GitService;

    #[test]
    fn custom_tool_without_trust_gets_a_hint() {
        let cfg = "mergetool.mine.cmd mytool $MERGED\nmergetool.keepbackup false\n";
        let h = trust_exit_code_hint("mine", cfg).unwrap();
        assert!(h.contains("mergetool.mine.trustExitCode"));
        assert!(h.contains("Was the merge successful?"));
    }

    #[test]
    fn no_hint_when_trusted_builtin_or_not_custom() {
        let cfg = "mergetool.mine.cmd x\nmergetool.mine.trustexitcode true\n";
        assert_eq!(trust_exit_code_hint("mine", cfg), None);
        // Built-in tool, even with a cmd override.
        assert_eq!(
            trust_exit_code_hint("meld", "mergetool.meld.cmd meld\n"),
            None
        );
        // Tool name without any cmd (git would fail differently).
        assert_eq!(
            trust_exit_code_hint("other", "mergetool.mine.cmd x\n"),
            None
        );
        assert_eq!(trust_exit_code_hint("", cfg), None);
        // Another tool's trust setting does not count.
        assert!(trust_exit_code_hint(
            "mine",
            "mergetool.mine.cmd x\nmergetool.other.trustexitcode true\n"
        )
        .is_some());
    }

    #[test]
    fn dotted_tool_names_and_case() {
        let cfg = "mergetool.my.tool.cmd x\nmergetool.my.tool.trustexitcode true\n";
        assert_eq!(trust_exit_code_hint("my.tool", cfg), None);
        assert!(trust_exit_code_hint("my.tool", "mergetool.my.tool.cmd x\n").is_some());
    }

    #[test]
    fn reads_the_real_git_config() {
        let r = TestRepo::new();
        r.git(&["config", "mergetool.fake.cmd", "true"]);
        let svc = GitService::new();
        let out = svc
            .run_checked(&mergetool_config_command(r.path()), None)
            .unwrap();
        assert!(trust_exit_code_hint("fake", &out.stdout_str()).is_some());
        r.git(&["config", "mergetool.fake.trustExitCode", "true"]);
        let out = svc
            .run_checked(&mergetool_config_command(r.path()), None)
            .unwrap();
        assert_eq!(trust_exit_code_hint("fake", &out.stdout_str()), None);
    }
}
