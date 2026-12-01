// SPDX-License-Identifier: Apache-2.0

//! Shared Git invocation policy. Callers still select the executable, the
//! repository trust boundary, and the process runner and its resource limits.

use std::{path::Path, process::Command};

const DISABLE_HOOKS: &str = "core.hooksPath=/dev/null";
const DISABLE_FSMONITOR: &str = "core.fsmonitor=false";
const DISABLE_PAGER: &str = "core.pager=cat";

const ISOLATED_ENV: [(&str, &str); 4] = [
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("LC_ALL", "C"),
];

/// Command-line settings used with an explicitly bound repository. Git
/// applies them after repository config and forwards them to any Git it starts.
pub const REPOSITORY_HARDENING: &[&str] = &[
    // Programs Git would otherwise run.
    DISABLE_HOOKS,
    DISABLE_FSMONITOR,
    DISABLE_PAGER,
    "core.editor=/bin/false",
    "sequence.editor=/bin/false",
    "core.askPass=/bin/false",
    "core.sshCommand=/bin/false",
    "credential.helper=",
    "gpg.program=/bin/false",
    "gpg.ssh.program=/bin/false",
    "gpg.x509.program=/bin/false",
    "commit.gpgSign=false",
    "tag.gpgSign=false",
    "log.showSignature=false",
    "core.attributesFile=/dev/null",
    // Use Git's built-in three-way text merge.
    "merge.default=text",
    "core.excludesFile=/dev/null",
    // Prevent network operations and recursion into other repositories.
    "protocol.allow=never",
    "submodule.recurse=false",
    "fetch.recurseSubmodules=false",
    "diff.ignoreSubmodules=all",
    "status.submoduleSummary=false",
    // Keep reads stable and prevent background work.
    "gc.auto=0",
    "maintenance.auto=false",
    "core.untrackedCache=false",
    "core.splitIndex=false",
    "core.quotePath=false",
    "color.ui=never",
    "advice.detachedHead=false",
    "worktree.useRelativePaths=false",
    "i18n.logOutputEncoding=UTF-8",
];

/// Prepare the environment and global flags for a repository command.
/// The caller checks that `absent_home` is missing and applies
/// [`REPOSITORY_HARDENING`] before binding the repository and invoking Git.
pub fn repository_command_base(program: &Path, absent_home: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .envs(ISOLATED_ENV)
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", absent_home)
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_ASKPASS", "/bin/false")
        .env("SSH_ASKPASS", "/bin/false")
        .env("GIT_SSH_COMMAND", "/bin/false")
        .env("GIT_EDITOR", "/bin/false")
        .env("GIT_SEQUENCE_EDITOR", "/bin/false")
        .env("GIT_ALLOW_PROTOCOL", "none")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_PAGER", "cat")
        .env("GIT_ADVICE", "0")
        .arg("--no-pager")
        .arg("--no-replace-objects")
        .arg("--literal-pathspecs")
        .arg("--no-lazy-fetch");
    #[cfg(windows)]
    command.env("PATH", r"C:\Program Files\Git\cmd;C:\Windows\System32");
    command
}

/// Override a discovered filter driver. The argument is its full config
/// prefix, for example `filter.lfs`.
pub fn disabled_filter_settings(driver: &str) -> [(String, &'static str); 4] {
    [
        ("clean", ""),
        ("smudge", ""),
        ("process", ""),
        ("required", "false"),
    ]
    .map(|(key, value)| (format!("{driver}.{key}"), value))
}

/// Read-only operations used to check a runner's worktree.
#[derive(Clone, Copy)]
pub enum WorktreeProbe {
    /// Discover possible executable filters, including conditional config.
    FilterKeys,
    /// Locate initialized submodules in the index.
    Index,
    /// Read changes and upstream ahead/behind information for the worktree.
    Status,
}

/// The prepared inputs for the runner's bounded, environment-clearing launcher.
pub struct ProbeCommand {
    /// Global flags and selected read-only operation with its arguments.
    pub args: Vec<String>,
    /// The complete environment for the probe.
    pub env: Vec<(String, String)>,
}

impl WorktreeProbe {
    /// Prepare a probe without optional Git writes or explicitly trusting
    /// another owner's directory. Filters are disabled before checking status.
    pub fn prepare<'a>(self, filters: impl IntoIterator<Item = &'a str>) -> ProbeCommand {
        let mut args = Vec::new();
        for setting in [DISABLE_FSMONITOR, DISABLE_HOOKS, DISABLE_PAGER] {
            args.extend(["-c".into(), setting.into()]);
        }
        args.push("--no-optional-locks".into());
        for setting in filters {
            args.extend(["-c".into(), setting.into()]);
        }
        let operation: &[&str] = match self {
            Self::FilterKeys => &[
                "config",
                "--includes",
                "--null",
                "--name-only",
                "--get-regexp",
                r"^filter\..*\.(clean|smudge|process|required)$",
            ],
            Self::Index => &["ls-files", "--stage", "-z"],
            Self::Status => &[
                "status",
                "--porcelain=v1",
                "--branch",
                "--untracked-files=normal",
            ],
        };
        args.extend(operation.iter().map(|arg| (*arg).to_owned()));
        let env = ISOLATED_ENV
            .into_iter()
            .chain([("GIT_OPTIONAL_LOCKS", "0")])
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect();
        ProbeCommand { args, env }
    }
}
