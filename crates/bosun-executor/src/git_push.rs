//! Pushes the working copy's branch to `origin` for the reader. It is not a
//! model tool: the control plane calls it for the Edits view's Push, so the
//! session's permission does not gate it. Git runs with fixed arguments,
//! never through a shell of Bosun's own.

use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use bosun_common::edits::GITHUB_TOKEN_SECRET;
use bosun_common::secrets::Redactor;
use bosun_common::secrets::SecretEnv;
use serde::Serialize;

use crate::tools::ToolError;

const PUSH_TIMEOUT: Duration = Duration::from_secs(120);

/// The most push output kept. Git prints a few lines; a hook can print more.
const MAX_PUSH_OUTPUT_BYTES: usize = 16 * 1024;

/// The exit code reported when git did not finish within `PUSH_TIMEOUT`, as
/// `timeout(1)` reports it.
const TIMED_OUT_EXIT_CODE: i32 = 124;

/// The credential helper git runs for `https://github.com` only. It answers
/// with the token from the environment git was given.
const GITHUB_CREDENTIAL_HELPER: &str = "credential.https://github.com.helper=!f() { echo username=x-access-token; echo \"password=$GITHUB_TOKEN\"; }; f";

#[derive(Debug, Serialize)]
pub struct PushOutcome {
    /// What git printed, with each value of `env` replaced.
    pub output: String,
    pub exit_code: i32,
}

/// The arguments of `git push -u origin HEAD`. With the token, the empty
/// helper first stops a helper the node configures from answering for
/// GitHub, and the token goes to `https://github.com` and no other host.
fn push_args(with_github_token: bool) -> Vec<&'static str> {
    let mut args = Vec::new();
    if with_github_token {
        args.extend(["-c", "credential.helper=", "-c", GITHUB_CREDENTIAL_HELPER]);
    }
    args.extend(["push", "-u", "origin", "HEAD"]);
    args
}

/// Runs `git push -u origin HEAD` in `dir` with `env` set for git only.
pub async fn push_branch(dir: &Path, env: &SecretEnv) -> Result<PushOutcome, ToolError> {
    let args = push_args(env.0.contains_key(GITHUB_TOKEN_SECRET));
    let run = tokio::process::Command::new("git")
        .args(&args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .envs(&env.0)
        .kill_on_drop(true)
        .output();
    let Ok(output) = tokio::time::timeout(PUSH_TIMEOUT, run).await else {
        return Ok(PushOutcome {
            output: format!(
                "git push did not finish within {} seconds",
                PUSH_TIMEOUT.as_secs()
            ),
            exit_code: TIMED_OUT_EXIT_CODE,
        });
    };
    let output = output.with_context(|| format!("failed to run git push in {}", dir.display()))?;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    if text.len() > MAX_PUSH_OUTPUT_BYTES {
        let mut end = MAX_PUSH_OUTPUT_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    Ok(PushOutcome {
        output: Redactor::new(env.0.clone()).redact_text(&text),
        exit_code: output.status.code().unwrap_or(-1),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn run(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Ann")
            .env("GIT_AUTHOR_EMAIL", "ann@example.com")
            .env("GIT_COMMITTER_NAME", "Ann")
            .env("GIT_COMMITTER_EMAIL", "ann@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn the_token_helper_answers_for_github_only() {
        let args = push_args(true);
        assert!(args.contains(&"credential.helper="));
        assert!(
            args.iter()
                .any(|arg| arg.starts_with("credential.https://github.com.helper=!"))
        );
        assert!(
            !args
                .iter()
                .any(|arg| arg.starts_with("credential.helper=!")),
            "no helper answers every host"
        );
        assert_eq!(push_args(false), ["push", "-u", "origin", "HEAD"]);
    }

    #[tokio::test]
    async fn a_branch_is_pushed_and_set_as_the_upstream() {
        let base = tempfile::tempdir().unwrap();
        let remote = base.path().join("remote.git");
        run(
            base.path(),
            &["init", "-q", "--bare", remote.to_str().unwrap()],
        );
        let copy = base.path().join("copy");
        std::fs::create_dir(&copy).unwrap();
        run(&copy, &["init", "-q", "-b", "feature"]);
        std::fs::write(copy.join("a.txt"), "one\n").unwrap();
        run(&copy, &["add", "a.txt"]);
        run(&copy, &["commit", "-q", "-m", "First"]);
        run(
            &copy,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        let env = SecretEnv(BTreeMap::from([(
            GITHUB_TOKEN_SECRET.to_string(),
            "ghp_secret_value".to_string(),
        )]));

        let outcome = push_branch(&copy, &env).await.unwrap();

        assert_eq!(outcome.exit_code, 0, "{}", outcome.output);
        let upstream = std::process::Command::new("git")
            .args(["rev-parse", "--abbrev-ref", "feature@{upstream}"])
            .current_dir(&copy)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&upstream.stdout).trim(),
            "origin/feature"
        );
    }

    #[tokio::test]
    async fn a_failed_push_reports_its_exit_code_and_hides_the_token() {
        let base = tempfile::tempdir().unwrap();
        run(base.path(), &["init", "-q", "-b", "feature"]);
        // The origin URL holds the token, so git's error prints it.
        let token = "ghp_secret_value";
        run(
            base.path(),
            &[
                "remote",
                "add",
                "origin",
                &format!("{}/missing-{token}", base.path().display()),
            ],
        );
        let env = SecretEnv(BTreeMap::from([(
            GITHUB_TOKEN_SECRET.to_string(),
            token.to_string(),
        )]));

        let outcome = push_branch(base.path(), &env).await.unwrap();

        assert_ne!(outcome.exit_code, 0);
        assert!(!outcome.output.contains(token), "{}", outcome.output);
        assert!(
            outcome.output.contains("[secret GITHUB_TOKEN]"),
            "{}",
            outcome.output
        );
    }
}
