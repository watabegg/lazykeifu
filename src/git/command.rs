//! Run Git with repository-local configuration and literal pathspecs.
use anyhow::{Context, Result};
use git2::Repository;
use std::{
    io::Write,
    process::{Command, Stdio},
};

#[derive(Debug)]
pub struct GitFailure {
    pub operation: String,
    pub status: std::process::ExitStatus,
    pub stdout: String,
    pub stderr: String,
    pub divergence: Option<super::operations::Divergence>,
    /// The branch that has nothing configured to pull from.
    pub no_upstream: Option<String>,
}

impl GitFailure {
    pub fn heading(&self) -> String {
        crate::trf!("{operation} failed", operation = self.operation)
    }

    // Move the reason ahead of Git's advice, but keep ordinary hook logs
    // in order so scrolling to the bottom still shows the last line.
    pub fn details(&self) -> (String, String) {
        let mut lines: Vec<_> = self.stderr.lines().chain(self.stdout.lines()).collect();
        let index = lines
            .iter()
            .position(|line| line.trim_start().starts_with("! ["))
            .or_else(|| {
                self.stderr.lines().position(|line| {
                    let line = line.trim_start();
                    line.starts_with("fatal:") || line.starts_with("error:")
                })
            })
            .or_else(|| {
                lines.iter().rposition(|line| {
                    !line.trim().is_empty() && !line.trim_start().starts_with("hint:")
                })
            });
        let reason = if let Some(i) = index {
            let reason = lines[i].trim().to_owned();
            if lines[..i]
                .iter()
                .any(|line| line.trim_start().starts_with("hint:"))
            {
                lines[..=i].rotate_right(1);
            }
            reason
        } else {
            self.status.to_string()
        };
        (reason, lines.join("\n"))
    }
}

impl std::fmt::Display for GitFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (reason, output) = self.details();
        write!(f, "{}: {reason}", self.heading())?;
        if !output.is_empty() && output.trim() != reason {
            write!(f, "\n{output}")?;
        }
        Ok(())
    }
}

impl std::error::Error for GitFailure {}

pub fn git_output(repo: &Repository, args: &[&std::ffi::OsStr]) -> Result<String> {
    Ok(String::from_utf8_lossy(&git_bytes(repo, args, None)?).into_owned())
}

pub fn git_bytes(
    repo: &Repository,
    args: &[&std::ffi::OsStr],
    input: Option<&[u8]>,
) -> Result<Vec<u8>> {
    let root = repo
        .workdir()
        .context(crate::tr!("A working tree is required"))?;
    let mut child = Command::new("git")
        .arg("--no-pager")
        .args(args)
        .current_dir(root)
        // Stash constructs its own magic pathspecs when cleaning saved untracked
        // files. Literal mode breaks that cleanup; stash calls accept no user paths.
        .env(
            "GIT_LITERAL_PATHSPECS",
            if args
                .first()
                .is_some_and(|arg| *arg == std::ffi::OsStr::new("stash"))
            {
                "0"
            } else {
                "1"
            },
        )
        .env("GIT_MERGE_AUTOEDIT", "no")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context(crate::tr!("Could not run git"))?;
    let writer = input.map(|bytes| {
        let bytes = bytes.to_vec();
        let mut stdin = child.stdin.take().expect("piped stdin");
        std::thread::spawn(move || stdin.write_all(&bytes))
    });
    let output = child.wait_with_output()?;
    let write_result = writer
        .map(|handle| {
            handle
                .join()
                .map_err(|_| anyhow::anyhow!(crate::tr!("Git input worker stopped")))
        })
        .transpose()?;
    // CLI mutations bypass libgit2's cached index. Refresh before any later read.
    repo.index()?.read(true)?;
    if !output.status.success() {
        const COMMANDS: &[&str] = &[
            "pull",
            "push",
            "fetch",
            "commit",
            "stash",
            "switch",
            "restore",
            "branch",
            "add",
            "reset",
            "merge",
            "rebase",
            "cherry-pick",
            "revert",
            "tag",
            "apply",
            "diff",
            "show",
        ];
        let operation = args
            .first()
            .and_then(|arg| arg.to_str())
            .filter(|arg| COMMANDS.contains(arg))
            .unwrap_or_else(|| crate::tr!("Git operation"));
        return Err(GitFailure {
            operation: operation.to_owned(),
            status: output.status,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            divergence: None,
            no_upstream: None,
        }
        .into());
    }
    if let Some(result) = write_result {
        result?;
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_keeps_streams_and_moves_reason_before_advice() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let mut failure = git_output(&repo, &["not-a-command".as_ref()])
            .unwrap_err()
            .downcast::<GitFailure>()
            .unwrap();
        assert_eq!(failure.operation, "Git operation");
        assert!(!failure.status.success());
        assert!(!failure.stderr.is_empty());

        failure.stderr = "hint: advice\nfatal: reason\nhint: more\n".into();
        failure.stdout = "progress\n".into();
        assert_eq!(
            failure.details(),
            (
                "fatal: reason".into(),
                "fatal: reason\nhint: advice\nhint: more\nprogress".into()
            )
        );
        assert_eq!(failure.stderr, "hint: advice\nfatal: reason\nhint: more\n");
        assert_eq!(failure.stdout, "progress\n");
        failure.stderr = " ! [rejected] main -> main\nerror: failed to push\n".into();
        assert_eq!(failure.details().0, "! [rejected] main -> main");
        failure.stdout.clear();
        failure.stderr = "hook\nblocked\nhint: advice\n\n".into();
        assert_eq!(failure.details().0, "blocked");
        failure.stderr = "hook\nblocked\n".into();
        assert_eq!(
            failure.details(),
            ("blocked".into(), "hook\nblocked".into())
        );
    }
}
