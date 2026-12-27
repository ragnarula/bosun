//! The provisioner: a node with `[provisioner] enabled` claims template jobs
//! from the control plane, runs each with OpenTofu in a directory of its own,
//! and sends back the outcome and the new state. It keeps nothing between
//! jobs: the template, the state and the variables come with each job.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use bosun_common::config::ProvisionerConfig;
use bosun_common::error::ErrorExt;
use bosun_common::types::ClaimJobResponse;
use bosun_common::types::JobAction;
use bosun_common::types::JobOutcome;
use bosun_common::types::ProvisionJob;
use bosun_common::types::ProvisionerInfo;
use rustls::ClientConfig;
use serde::Deserialize;
use tracing::info;
use tracing::warn;

use crate::node_token::Unauthenticated;

/// How long the provisioner waits before it asks again when there was no job.
const IDLE_DELAY: Duration = Duration::from_secs(2);
/// How long the provisioner waits after a failed request.
const RETRY_DELAY: Duration = Duration::from_secs(5);
/// The longest a job may run, `init` included. A job past it is killed and
/// reported as failed.
pub const JOB_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// The most output a job sends back: the end of it, where errors are.
pub const LOG_LIMIT: usize = 64 * 1024;
/// The variable every job gets that names the provisioner's own `bosun`
/// binary, so a template on the same machine can copy it into a sandbox.
pub const BOSUN_BINARY_VARIABLE: &str = "bosun_binary";

/// What the node offers as a provisioner, found once at start: the OpenTofu
/// version and the platforms the machine has.
pub async fn detect(config: &ProvisionerConfig) -> ProvisionerInfo {
    let mut info = ProvisionerInfo {
        only: config.only,
        labels: config.labels.clone(),
        tofu_version: None,
        platforms: platforms(Path::new("/")),
        problem: None,
    };
    match tofu_version(&config.tofu).await {
        Ok(version) => info.tofu_version = Some(version),
        Err(error) => {
            info.problem = Some(format!(
                "OpenTofu at {} does not run: {}",
                config.tofu.display(),
                error.display_chain()
            ))
        }
    }
    info
}

/// The platforms a template on this machine can use, found from the files
/// they leave under `root`.
fn platforms(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    if root.join("var/run/docker.sock").exists() || std::env::var_os("DOCKER_HOST").is_some() {
        found.push("docker".to_string());
    }
    if root.join("dev/kvm").exists() {
        found.push("kvm".to_string());
    }
    found
}

#[derive(Deserialize)]
struct TofuVersion {
    terraform_version: String,
}

async fn tofu_version(tofu: &Path) -> anyhow::Result<String> {
    let output = tokio::process::Command::new(tofu)
        .args(["version", "-json"])
        .kill_on_drop(true)
        .output()
        .await
        .context("failed to start it")?;
    anyhow::ensure!(
        output.status.success(),
        "`tofu version` exited with {}",
        output.status
    );
    let version: TofuVersion =
        serde_json::from_slice(&output.stdout).context("failed to read `tofu version -json`")?;
    Ok(version.terraform_version)
}

/// Claims jobs and runs them one at a time, until the control plane refuses
/// the node's token.
pub async fn run_provisioner_loop(
    cp_url: String,
    node_name: String,
    node_token: String,
    tls_config: Option<Arc<ClientConfig>>,
    config: ProvisionerConfig,
    work_dir: PathBuf,
) -> Unauthenticated {
    let client = bosun_common::tls::reqwest_client_with_tls(tls_config)
        .expect("failed to build the provisioner HTTP client");
    let base = cp_url.trim_end_matches('/').to_string();
    let jobs_dir = work_dir.join("provision");
    let bosun_binary = std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    loop {
        let claimed = client
            .post(format!("{base}/node/v1/jobs/claim"))
            .bearer_auth(&node_token)
            .json(&serde_json::json!({ "node_name": node_name }))
            .send()
            .await;
        let job = match claimed {
            Ok(response) if response.status() == reqwest::StatusCode::UNAUTHORIZED => {
                return Unauthenticated;
            }
            Ok(response) if response.status().is_success() => {
                match response.json::<ClaimJobResponse>().await {
                    Ok(answer) => answer.job,
                    Err(error) => {
                        warn!(error = %error, "the control plane sent a job this node cannot read");
                        tokio::time::sleep(RETRY_DELAY).await;
                        continue;
                    }
                }
            }
            Ok(response) => {
                warn!(status = %response.status(), "the control plane refused to hand out a job");
                tokio::time::sleep(RETRY_DELAY).await;
                continue;
            }
            Err(error) => {
                warn!(error = %error, "failed to ask the control plane for a job");
                tokio::time::sleep(RETRY_DELAY).await;
                continue;
            }
        };
        let Some(mut job) = job else {
            tokio::time::sleep(IDLE_DELAY).await;
            continue;
        };
        job.variables
            .insert(BOSUN_BINARY_VARIABLE.to_string(), bosun_binary.clone());
        info!(job_id = %job.id, sandbox_id = %job.sandbox_id, action = job.action.as_str(), "running a template job");
        let outcome = run_job(&config.tofu, &jobs_dir, &job).await;
        info!(job_id = %job.id, ok = outcome.ok, "template job finished");
        // The outcome holds the only copy of the new state, so it is sent
        // until the control plane takes it.
        loop {
            let sent = client
                .post(format!("{base}/node/v1/jobs/{}", job.id))
                .bearer_auth(&node_token)
                .json(&outcome)
                .send()
                .await;
            match sent {
                Ok(response) if response.status() == reqwest::StatusCode::UNAUTHORIZED => {
                    return Unauthenticated;
                }
                Ok(response) if response.status().is_success() => break,
                Ok(response) if response.status() == reqwest::StatusCode::NOT_FOUND => {
                    warn!(job_id = %job.id, "the control plane no longer knows the job; its outcome is dropped");
                    break;
                }
                Ok(response) => {
                    warn!(job_id = %job.id, status = %response.status(), "the control plane refused a job's outcome");
                }
                Err(error) => {
                    warn!(job_id = %job.id, error = %error, "failed to send a job's outcome");
                }
            }
            tokio::time::sleep(RETRY_DELAY).await;
        }
    }
}

/// Runs one job in `jobs_dir/<job id>` and removes the directory after.
pub async fn run_job(tofu: &Path, jobs_dir: &Path, job: &ProvisionJob) -> JobOutcome {
    let dir = jobs_dir.join(&job.id);
    let mut log = String::new();
    let result = tokio::time::timeout(JOB_TIMEOUT, run_job_in(tofu, jobs_dir, &dir, job, &mut log))
        .await
        .unwrap_or_else(|_| {
            Err(anyhow::anyhow!(
                "the job ran longer than {} minutes and was stopped",
                JOB_TIMEOUT.as_secs() / 60
            ))
        });
    let ok = match result {
        Ok(ok) => ok,
        Err(error) => {
            log.push_str(&format!("\nbosun: {}\n", error.display_chain()));
            false
        }
    };
    let state = std::fs::read_to_string(dir.join("terraform.tfstate")).ok();
    if let Err(error) = std::fs::remove_dir_all(&dir)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        warn!(job_id = %job.id, error = %error, "failed to remove a job's directory");
    }
    JobOutcome {
        ok,
        state,
        log: tail(&log, LOG_LIMIT),
    }
}

/// Writes the job's files and runs `init`, then `apply` or `destroy`.
/// Answers whether both commands succeeded; their output goes to `log`.
async fn run_job_in(
    tofu: &Path,
    jobs_dir: &Path,
    dir: &Path,
    job: &ProvisionJob,
    log: &mut String,
) -> anyhow::Result<bool> {
    let plugin_cache = jobs_dir.join("plugin-cache");
    std::fs::create_dir_all(&plugin_cache).context("failed to make the plugin cache")?;
    std::fs::create_dir_all(dir).context("failed to make the job's directory")?;
    std::fs::write(dir.join("main.tf"), &job.main_tf).context("failed to write main.tf")?;
    if let Some(state) = &job.state {
        std::fs::write(dir.join("terraform.tfstate"), state)
            .context("failed to write the state")?;
    }
    let variables = serde_json::to_vec(&job.variables).context("failed to write the variables")?;
    std::fs::write(dir.join("bosun.auto.tfvars.json"), variables)
        .context("failed to write the variables")?;

    let (action, flags): (&str, &[&str]) = match job.action {
        JobAction::Apply => ("apply", &["-auto-approve", "-input=false", "-no-color"]),
        JobAction::Destroy => ("destroy", &["-auto-approve", "-input=false", "-no-color"]),
        JobAction::Validate => ("validate", &["-no-color"]),
    };
    for args in [
        vec!["init", "-input=false", "-no-color"],
        std::iter::once(action)
            .chain(flags.iter().copied())
            .collect(),
    ] {
        let output = run_tofu(tofu, &args, dir, &plugin_cache)
            .await
            .with_context(|| format!("failed to start {}", tofu.display()))?;
        log.push_str(&format!("$ tofu {}\n", args.join(" ")));
        log.push_str(&String::from_utf8_lossy(&output.stdout));
        log.push_str(&String::from_utf8_lossy(&output.stderr));
        if !output.status.success() {
            log.push_str(&format!("tofu {} exited with {}\n", args[0], output.status));
            return Ok(false);
        }
    }
    Ok(true)
}

/// Runs `tofu` with `args` in `dir`. A start that fails because the binary
/// is open for writing, as it is for a moment after it is installed or
/// updated, is tried again.
async fn run_tofu(
    tofu: &Path,
    args: &[&str],
    dir: &Path,
    plugin_cache: &Path,
) -> std::io::Result<std::process::Output> {
    /// Linux's ETXTBSY: "text file busy".
    const TEXT_FILE_BUSY: i32 = 26;
    let mut tries = 0;
    loop {
        let output = tokio::process::Command::new(tofu)
            .args(args)
            .current_dir(dir)
            .env("TF_PLUGIN_CACHE_DIR", plugin_cache)
            .env("TF_IN_AUTOMATION", "1")
            .env("TF_INPUT", "0")
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output()
            .await;
        match output {
            Err(error) if error.raw_os_error() == Some(TEXT_FILE_BUSY) && tries < 5 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            other => return other,
        }
    }
}

/// The last `limit` bytes of `text`, cut at a character boundary.
fn tail(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut start = text.len() - limit;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_string()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn tail_keeps_the_end_and_cuts_at_a_character_boundary() {
        assert_eq!(tail("short", 10), "short");
        assert_eq!(tail("abcdef", 3), "def");
        // "é" is two bytes; a cut inside it moves past it.
        assert_eq!(tail("aé", 1), "");
        assert_eq!(tail("aéb", 2), "b");
    }

    #[test]
    fn platforms_are_found_from_their_files() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("dev")).unwrap();
        std::fs::write(root.path().join("dev/kvm"), "").unwrap();
        let found = platforms(root.path());
        assert!(found.contains(&"kvm".to_string()));
    }

    #[tokio::test]
    async fn detect_reports_a_problem_when_tofu_does_not_run() {
        let config = ProvisionerConfig {
            enabled: true,
            tofu: "/nonexistent/tofu".into(),
            ..ProvisionerConfig::default()
        };
        let info = detect(&config).await;
        assert_eq!(info.tofu_version, None);
        assert!(info.problem.is_some());
        assert!(!info.ready());
    }

    /// A stand-in for `tofu` that records its arguments, writes a state on
    /// `apply`, and fails `apply` when the variables ask it to.
    fn fake_tofu(dir: &Path) -> PathBuf {
        let path = dir.join("tofu");
        std::fs::write(
            &path,
            "#!/bin/sh\n\
             echo \"ran $1\"\n\
             if [ \"$1\" = apply ]; then\n\
               grep -q '\"fail\":\"yes\"' bosun.auto.tfvars.json && { echo boom >&2; exit 1; }\n\
               echo '{\"version\":4}' > terraform.tfstate\n\
             fi\n\
             exit 0\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn job(action: JobAction, fail: bool) -> ProvisionJob {
        let mut variables = BTreeMap::new();
        variables.insert(
            "fail".to_string(),
            if fail { "yes" } else { "no" }.to_string(),
        );
        ProvisionJob {
            id: "job-1".into(),
            action,
            sandbox_id: "sb-1".into(),
            main_tf: "# empty\n".into(),
            variables,
            state: None,
        }
    }

    #[tokio::test]
    async fn a_job_runs_init_then_apply_and_returns_the_state() {
        let tmp = tempfile::tempdir().unwrap();
        let tofu = fake_tofu(tmp.path());
        let jobs = tmp.path().join("jobs");
        let outcome = run_job(&tofu, &jobs, &job(JobAction::Apply, false)).await;
        assert!(outcome.ok);
        assert_eq!(outcome.state.as_deref(), Some("{\"version\":4}\n"));
        assert!(outcome.log.contains("ran init"));
        assert!(outcome.log.contains("ran apply"));
        assert!(!jobs.join("job-1").exists());
    }

    #[tokio::test]
    async fn a_check_runs_init_then_validate_and_makes_no_state() {
        let tmp = tempfile::tempdir().unwrap();
        let tofu = fake_tofu(tmp.path());
        let outcome = run_job(
            &tofu,
            &tmp.path().join("jobs"),
            &job(JobAction::Validate, false),
        )
        .await;
        assert!(outcome.ok);
        assert!(outcome.log.contains("ran init"));
        assert!(outcome.log.contains("ran validate"));
        assert!(!outcome.log.contains("ran apply"));
        assert_eq!(outcome.state, None);
    }

    #[tokio::test]
    async fn a_failed_apply_is_not_ok_and_keeps_its_output() {
        let tmp = tempfile::tempdir().unwrap();
        let tofu = fake_tofu(tmp.path());
        let outcome = run_job(
            &tofu,
            &tmp.path().join("jobs"),
            &job(JobAction::Apply, true),
        )
        .await;
        assert!(!outcome.ok);
        assert!(outcome.log.contains("boom"));
    }

    #[tokio::test]
    async fn a_destroy_starts_from_the_state_it_is_given() {
        let tmp = tempfile::tempdir().unwrap();
        let tofu = tmp.path().join("tofu");
        // Destroy succeeds only when the state was written before it ran.
        std::fs::write(
            &tofu,
            "#!/bin/sh\n[ \"$1\" = destroy ] && { test -f terraform.tfstate || exit 3; }\nexit 0\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tofu, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut destroy = job(JobAction::Destroy, false);
        destroy.state = Some("{\"version\":4}".into());
        let outcome = run_job(&tofu, &tmp.path().join("jobs"), &destroy).await;
        assert!(outcome.ok, "{}", outcome.log);
    }
}
