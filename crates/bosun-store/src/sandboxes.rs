//! A team's sandbox templates, its sandboxes and their template jobs. A
//! template is an OpenTofu module the team edits; each save is a new
//! version. A sandbox keeps the version that made it, so its destroy job runs
//! the same module. A job is one apply or destroy that a provisioner claims
//! and reports back on.

use anyhow::Context;
use bosun_common::seal::SealedAt;
use bosun_common::types::JobAction;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use tokio_postgres::Row;
use tokio_postgres::Transaction;
use tokio_postgres::error::SqlState;

use crate::store::StoreError;
use crate::team_store::TeamStore;
use crate::team_store::open_value;
use crate::team_store::seal_value;

/// How a sandbox is separated from the machine it runs on, as its template
/// says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Isolation {
    /// No separation: the sandbox shares the machine.
    Process,
    /// A container: a shared kernel.
    Container,
    /// A virtual machine: a kernel of its own.
    Vm,
}

impl Isolation {
    pub fn as_str(self) -> &'static str {
        match self {
            Isolation::Process => "process",
            Isolation::Container => "container",
            Isolation::Vm => "vm",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "process" => Some(Isolation::Process),
            "container" => Some(Isolation::Container),
            "vm" => Some(Isolation::Vm),
            _ => None,
        }
    }
}

/// One version of a template.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SandboxTemplate {
    pub name: String,
    pub version: i64,
    pub description: String,
    pub isolation: Isolation,
    /// The labels a provisioner must carry to run the template.
    pub labels: Vec<String>,
    pub main_tf: String,
    pub created_by: String,
    pub created_at_secs: i64,
}

/// What a save of a template writes.
pub struct TemplateFields<'a> {
    pub description: &'a str,
    pub isolation: Isolation,
    pub labels: &'a [String],
    pub main_tf: &'a str,
}

/// Where a sandbox is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SandboxStatus {
    /// Its apply job is queued or running, or it has not joined yet.
    Provisioning,
    /// It joined, and the session's tools run in it.
    Ready,
    /// Its apply failed, or it never joined.
    Failed,
    /// Its destroy job is queued or running.
    Destroying,
    /// Its destroy job succeeded.
    Destroyed,
}

impl SandboxStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SandboxStatus::Provisioning => "provisioning",
            SandboxStatus::Ready => "ready",
            SandboxStatus::Failed => "failed",
            SandboxStatus::Destroying => "destroying",
            SandboxStatus::Destroyed => "destroyed",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "provisioning" => Some(SandboxStatus::Provisioning),
            "ready" => Some(SandboxStatus::Ready),
            "failed" => Some(SandboxStatus::Failed),
            "destroying" => Some(SandboxStatus::Destroying),
            "destroyed" => Some(SandboxStatus::Destroyed),
            _ => None,
        }
    }
}

/// A session's sandbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Sandbox {
    pub id: String,
    pub purpose: SandboxPurpose,
    /// The session whose agent made the sandbox. A trial's names no session.
    pub session_id: String,
    /// The conversation the sandbox belongs to: the root session's id. A
    /// trial's is its own id.
    pub conversation_id: String,
    /// The user whose session or trial made the sandbox.
    pub created_by: String,
    pub template: String,
    pub template_version: i64,
    /// The node the sandbox joins the team as.
    pub node_name: String,
    pub status: SandboxStatus,
    pub error: Option<String>,
    pub created_at_secs: i64,
    pub updated_at_secs: i64,
    /// When the sandbox joined and was ready. A trial that has it passed.
    pub ready_at_secs: Option<i64>,
}

/// What a sandbox is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SandboxPurpose {
    /// A session's compute.
    Session,
    /// A test of a template: it is made, checked and destroyed.
    Trial,
}

impl SandboxPurpose {
    fn as_str(self) -> &'static str {
        match self {
            SandboxPurpose::Session => "session",
            SandboxPurpose::Trial => "trial",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "session" => Some(SandboxPurpose::Session),
            "trial" => Some(SandboxPurpose::Trial),
            _ => None,
        }
    }
}

/// The most sandboxes one conversation may have provisioning or ready at
/// once, counted across all its agents.
pub const MAX_CONVERSATION_SANDBOXES: i64 = bosun_common::tool::MAX_CONVERSATION_SANDBOXES as i64;

/// How writing a sandbox ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreatedSandbox {
    Created,
    /// The conversation has `MAX_CONVERSATION_SANDBOXES` sandboxes that are
    /// provisioning or ready: these.
    TooMany {
        sandboxes: Vec<Sandbox>,
    },
}

/// One provisioner's check of one template version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TemplateCheck {
    pub template: String,
    pub version: i64,
    pub provisioner: String,
    pub status: JobStatus,
    /// The end of `tofu init` and `tofu validate`'s output.
    pub log: String,
    pub created_at_secs: i64,
    pub finished_at_secs: Option<i64>,
}

/// Where a job is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
}

impl JobStatus {
    fn as_str(self) -> &'static str {
        match self {
            JobStatus::Queued => "queued",
            JobStatus::Running => "running",
            JobStatus::Succeeded => "succeeded",
            JobStatus::Failed => "failed",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(JobStatus::Queued),
            "running" => Some(JobStatus::Running),
            "succeeded" => Some(JobStatus::Succeeded),
            "failed" => Some(JobStatus::Failed),
            _ => None,
        }
    }
}

/// A template job, as the team sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SandboxJob {
    pub id: String,
    pub sandbox_id: String,
    pub action: JobAction,
    pub status: JobStatus,
    /// The provisioner that claimed the job.
    pub provisioner: Option<String>,
    /// The end of the job's output.
    pub log: String,
    pub created_at_secs: i64,
    pub started_at_secs: Option<i64>,
    pub finished_at_secs: Option<i64>,
}

/// A job a provisioner claimed, with what it needs to run it.
pub struct ClaimedJob {
    pub id: String,
    pub sandbox_id: String,
    pub action: JobAction,
    pub main_tf: String,
    pub state: Option<String>,
}

/// How a finished job left its sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FinishedJob {
    pub action: JobAction,
    pub ok: bool,
}

/// What a sandbox's job log says when its provisioner took another job
/// without reporting this one, which means the provisioner restarted.
const LOST_JOB_LOG: &str = "bosun: the provisioner stopped while the job was running";

/// What a queued apply's log says when its sandbox was removed first.
const CANCELLED_JOB_LOG: &str = "bosun: the sandbox was removed before the job ran";

impl TeamStore {
    /// The newest version of every template, by name.
    pub async fn list_templates(&self) -> Result<Vec<SandboxTemplate>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    "SELECT DISTINCT ON (name) * FROM sandbox_templates
                     ORDER BY name, version DESC",
                    &[],
                )
                .await
                .context("failed to read the templates")?;
            rows.iter().map(template_from_row).collect()
        })
        .await
    }

    /// The newest version of template `name`.
    pub async fn template(&self, name: &str) -> Result<SandboxTemplate, StoreError> {
        self.in_team(async |tx| {
            let row = tx
                .query_opt(
                    "SELECT * FROM sandbox_templates WHERE name = $1
                     ORDER BY version DESC LIMIT 1",
                    &[&name],
                )
                .await
                .context("failed to read the template")?;
            match row {
                Some(row) => template_from_row(&row),
                None => Err(anyhow::Error::new(StoreError::TemplateNotFound {
                    name: name.to_string(),
                })),
            }
        })
        .await
    }

    /// Every version of template `name`, the newest first.
    pub async fn template_versions(&self, name: &str) -> Result<Vec<SandboxTemplate>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    "SELECT * FROM sandbox_templates WHERE name = $1 ORDER BY version DESC",
                    &[&name],
                )
                .await
                .context("failed to read the template's versions")?;
            if rows.is_empty() {
                return Err(anyhow::Error::new(StoreError::TemplateNotFound {
                    name: name.to_string(),
                }));
            }
            rows.iter().map(template_from_row).collect()
        })
        .await
    }

    /// Saves `fields` as the next version of template `name`, made by
    /// `user_id`, and returns it. The first save makes version 1.
    pub async fn save_template(
        &self,
        name: &str,
        fields: &TemplateFields<'_>,
        user_id: &str,
        now_secs: i64,
    ) -> Result<SandboxTemplate, StoreError> {
        self.in_team_write(async |tx| {
            let row = tx
                .query_one(
                    "INSERT INTO sandbox_templates (team_id, name, version, description, isolation,
                       labels, main_tf, created_by, created_at_secs)
                     VALUES ($1, $2,
                       (SELECT COALESCE(MAX(version), 0) + 1 FROM sandbox_templates WHERE name = $2),
                       $3, $4, $5, $6, $7, $8)
                     RETURNING *",
                    &[
                        &self.team(),
                        &name,
                        &fields.description,
                        &fields.isolation.as_str(),
                        &fields.labels,
                        &fields.main_tf,
                        &user_id,
                        &now_secs,
                    ],
                )
                .await
                .context("failed to save the template")?;
            template_from_row(&row)
        })
        .await
    }

    /// Removes every version of template `name`. It fails with
    /// `TemplateInUse`, and removes nothing, while a sandbox made from it
    /// exists.
    pub async fn delete_template(&self, name: &str) -> Result<(), StoreError> {
        self.in_team_write(async |tx| {
            let deleted = tx
                .execute("DELETE FROM sandbox_templates WHERE name = $1", &[&name])
                .await;
            match deleted {
                Ok(0) => Err(anyhow::Error::new(StoreError::TemplateNotFound {
                    name: name.to_string(),
                })),
                Ok(_) => Ok(()),
                Err(error) if error.code() == Some(&SqlState::FOREIGN_KEY_VIOLATION) => {
                    Err(anyhow::Error::new(StoreError::TemplateInUse {
                        name: name.to_string(),
                    }))
                }
                Err(error) => {
                    Err(anyhow::Error::new(error).context("failed to delete the template"))
                }
            }
        })
        .await
    }

    /// Writes a sandbox for `session_id` from `template`, and queues its
    /// apply job, in one transaction. A session's sandbox is refused when its
    /// conversation has `MAX_CONVERSATION_SANDBOXES` that are provisioning or
    /// ready. The team's writes run one at a time, so two calls at once
    /// cannot pass the limit.
    pub async fn create_sandbox(
        &self,
        sandbox: &Sandbox,
        job_id: &str,
    ) -> Result<CreatedSandbox, StoreError> {
        self.in_team_write(async |tx| {
            if sandbox.purpose == SandboxPurpose::Session {
                let rows = tx
                    .query(
                        "SELECT * FROM sandboxes
                         WHERE conversation_id = $1 AND purpose = 'session'
                           AND status IN ('provisioning', 'ready')
                         ORDER BY created_at_secs, id",
                        &[&sandbox.conversation_id],
                    )
                    .await
                    .context("failed to count the conversation's sandboxes")?;
                if rows.len() as i64 >= MAX_CONVERSATION_SANDBOXES {
                    let sandboxes = rows
                        .iter()
                        .map(sandbox_from_row)
                        .collect::<Result<_, _>>()?;
                    return Ok(CreatedSandbox::TooMany { sandboxes });
                }
            }
            tx.execute(
                "INSERT INTO sandboxes (team_id, id, purpose, session_id, created_by, template,
                   template_version, node_name, status, created_at_secs, updated_at_secs,
                   conversation_id)
                 VALUES ($1, $2, $9, $3, $10, $4, $5, $6, $7, $8, $8, $11)",
                &[
                    &self.team(),
                    &sandbox.id,
                    &sandbox.session_id,
                    &sandbox.template,
                    &sandbox.template_version,
                    &sandbox.node_name,
                    &sandbox.status.as_str(),
                    &sandbox.created_at_secs,
                    &sandbox.purpose.as_str(),
                    &sandbox.created_by,
                    &sandbox.conversation_id,
                ],
            )
            .await
            .context("failed to write the sandbox")?;
            insert_job(
                tx,
                self,
                job_id,
                &sandbox.id,
                JobAction::Apply,
                sandbox.created_at_secs,
            )
            .await?;
            Ok(CreatedSandbox::Created)
        })
        .await
    }

    /// The sandboxes of conversation `conversation_id` that are not
    /// destroyed, the oldest first.
    pub async fn conversation_sandboxes(
        &self,
        conversation_id: &str,
    ) -> Result<Vec<Sandbox>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    "SELECT * FROM sandboxes
                     WHERE conversation_id = $1 AND purpose = 'session' AND status <> 'destroyed'
                     ORDER BY created_at_secs, id",
                    &[&conversation_id],
                )
                .await
                .context("failed to read the conversation's sandboxes")?;
            rows.iter().map(sandbox_from_row).collect()
        })
        .await
    }

    /// Sandbox `id`, if it exists.
    pub async fn sandbox(&self, id: &str) -> Result<Option<Sandbox>, StoreError> {
        self.in_team(async |tx| {
            let row = tx
                .query_opt("SELECT * FROM sandboxes WHERE id = $1", &[&id])
                .await
                .context("failed to read the sandbox")?;
            row.as_ref().map(sandbox_from_row).transpose()
        })
        .await
    }

    /// The sandboxes of `session_id`, the newest first.
    pub async fn session_sandboxes(&self, session_id: &str) -> Result<Vec<Sandbox>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    "SELECT * FROM sandboxes WHERE session_id = $1 ORDER BY created_at_secs DESC, id",
                    &[&session_id],
                )
                .await
                .context("failed to read the session's sandboxes")?;
            rows.iter().map(sandbox_from_row).collect()
        })
        .await
    }

    /// The sandboxes that are not destroyed and whose conversation's root no
    /// longer exists: what a stop left behind. A sandbox outlives the child
    /// that made it, because it is the conversation's.
    pub async fn orphaned_sandboxes(&self) -> Result<Vec<Sandbox>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    "SELECT * FROM sandboxes b
                     WHERE b.status <> 'destroyed'
                       AND (b.purpose = 'trial'
                         OR NOT EXISTS (SELECT 1 FROM sessions s WHERE s.id = b.conversation_id))",
                    &[],
                )
                .await
                .context("failed to read the orphaned sandboxes")?;
            rows.iter().map(sandbox_from_row).collect()
        })
        .await
    }

    /// Sets sandbox `id`'s status, and its error when one is given.
    pub async fn set_sandbox_status(
        &self,
        id: &str,
        status: SandboxStatus,
        error: Option<&str>,
        now_secs: i64,
    ) -> Result<(), StoreError> {
        self.in_team_write(async |tx| {
            tx.execute(
                "UPDATE sandboxes SET status = $2, error = COALESCE($3, error), updated_at_secs = $4,
                   ready_at_secs = CASE WHEN $2 = 'ready' THEN $4 ELSE ready_at_secs END
                 WHERE id = $1",
                &[&id, &status.as_str(), &error, &now_secs],
            )
            .await
            .context("failed to set the sandbox's status")?;
            Ok(())
        })
        .await
    }

    /// Queues a destroy job for sandbox `id` and marks it destroying, unless
    /// it is destroyed or a destroy is queued or running already. Answers
    /// whether it queued one.
    pub async fn queue_destroy(
        &self,
        id: &str,
        job_id: &str,
        now_secs: i64,
    ) -> Result<bool, StoreError> {
        self.in_team_write(async |tx| {
            let row = tx
                .query_opt(
                    "SELECT status FROM sandboxes WHERE id = $1 FOR UPDATE",
                    &[&id],
                )
                .await
                .context("failed to read the sandbox")?;
            let Some(row) = row else {
                return Ok(false);
            };
            let status: String = row.try_get("status").context("failed to read the status")?;
            if status == "destroyed" {
                return Ok(false);
            }
            let pending = tx
                .query_opt(
                    "SELECT 1 FROM sandbox_jobs
                     WHERE sandbox_id = $1 AND action = 'destroy' AND status IN ('queued', 'running')",
                    &[&id],
                )
                .await
                .context("failed to read the sandbox's jobs")?;
            if pending.is_some() {
                return Ok(false);
            }
            // An apply that has not started yet will never be needed.
            tx.execute(
                "UPDATE sandbox_jobs SET status = 'failed', log = $2, finished_at_secs = $3
                 WHERE sandbox_id = $1 AND action = 'apply' AND status = 'queued'",
                &[&id, &CANCELLED_JOB_LOG, &now_secs],
            )
            .await
            .context("failed to cancel the sandbox's apply")?;
            insert_job(tx, self, job_id, id, JobAction::Destroy, now_secs).await?;
            tx.execute(
                "UPDATE sandboxes SET status = 'destroying', updated_at_secs = $2 WHERE id = $1",
                &[&id, &now_secs],
            )
            .await
            .context("failed to mark the sandbox destroying")?;
            Ok(true)
        })
        .await
    }

    /// The jobs of sandbox `id`, the oldest first.
    pub async fn sandbox_jobs(&self, id: &str) -> Result<Vec<SandboxJob>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    "SELECT * FROM sandbox_jobs WHERE sandbox_id = $1 ORDER BY created_at_secs, id",
                    &[&id],
                )
                .await
                .context("failed to read the sandbox's jobs")?;
            rows.iter().map(job_from_row).collect()
        })
        .await
    }

    /// Job `id`, if it exists.
    pub async fn sandbox_job(&self, id: &str) -> Result<Option<SandboxJob>, StoreError> {
        self.in_team(async |tx| {
            let row = tx
                .query_opt("SELECT * FROM sandbox_jobs WHERE id = $1", &[&id])
                .await
                .context("failed to read the job")?;
            row.as_ref().map(job_from_row).transpose()
        })
        .await
    }

    /// The trials of template `name`, the newest first, at most `limit`.
    pub async fn template_trials(
        &self,
        name: &str,
        limit: i64,
    ) -> Result<Vec<Sandbox>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    "SELECT * FROM sandboxes WHERE purpose = 'trial' AND template = $1
                     ORDER BY created_at_secs DESC, id LIMIT $2",
                    &[&name, &limit],
                )
                .await
                .context("failed to read the template's trials")?;
            rows.iter().map(sandbox_from_row).collect()
        })
        .await
    }

    /// The checks of version `version` of template `name`, by provisioner.
    pub async fn template_checks(
        &self,
        name: &str,
        version: i64,
    ) -> Result<Vec<TemplateCheck>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    "SELECT * FROM template_checks WHERE template = $1 AND version = $2
                     ORDER BY provisioner",
                    &[&name, &version],
                )
                .await
                .context("failed to read the template's checks")?;
            rows.iter().map(check_from_row).collect()
        })
        .await
    }

    /// Records how check `id`, run by `node`, ended. Answers false when
    /// `node` is not running it.
    pub async fn finish_check(
        &self,
        id: &str,
        node: &str,
        ok: bool,
        log: &str,
        now_secs: i64,
    ) -> Result<bool, StoreError> {
        self.in_team_write(async |tx| {
            let status = if ok {
                JobStatus::Succeeded
            } else {
                JobStatus::Failed
            };
            let updated = tx
                .execute(
                    "UPDATE template_checks SET status = $3, log = $4, finished_at_secs = $5
                     WHERE id = $1 AND provisioner = $2 AND status = 'running'",
                    &[&id, &node, &status.as_str(), &log, &now_secs],
                )
                .await
                .context("failed to finish the check")?;
            Ok(updated > 0)
        })
        .await
    }

    /// Claims the oldest queued job whose template needs only labels from
    /// `labels`, for provisioner `node`. A job `node` claimed earlier and
    /// never reported on is failed first: a provisioner runs one job at a
    /// time, so asking for another means it lost that one.
    pub async fn claim_job(
        &self,
        node: &str,
        labels: &[String],
        now_secs: i64,
    ) -> Result<Option<ClaimedJob>, StoreError> {
        self.in_team_write(async |tx| {
            let lost = tx
                .query(
                    "UPDATE sandbox_jobs SET status = 'failed', log = $2, finished_at_secs = $3
                     WHERE provisioner = $1 AND status = 'running'
                     RETURNING sandbox_id, action",
                    &[&node, &LOST_JOB_LOG, &now_secs],
                )
                .await
                .context("failed to fail the provisioner's lost jobs")?;
            for row in &lost {
                let sandbox_id: String = row
                    .try_get("sandbox_id")
                    .context("failed to read the sandbox")?;
                let action: String = row.try_get("action").context("failed to read the action")?;
                mark_after_job(
                    tx,
                    &sandbox_id,
                    &action,
                    false,
                    Some(LOST_JOB_LOG),
                    now_secs,
                )
                .await?;
            }
            // A check the provisioner did not report is run again.
            tx.execute(
                "DELETE FROM template_checks WHERE provisioner = $1 AND status = 'running'",
                &[&node],
            )
            .await
            .context("failed to forget the provisioner's lost checks")?;
            // A sandbox's job comes first, since a session waits for it. A
            // provisioner whose check of the template version failed gets
            // none of its jobs.
            let row = tx
                .query_opt(
                    "SELECT j.id, j.sandbox_id, j.action, t.main_tf, b.tofu_state
                     FROM sandbox_jobs j
                     JOIN sandboxes b ON b.id = j.sandbox_id
                     JOIN sandbox_templates t
                       ON t.name = b.template AND t.version = b.template_version
                     WHERE j.status = 'queued' AND t.labels <@ $1
                       AND NOT EXISTS (
                         SELECT 1 FROM template_checks c
                         WHERE c.template = t.name AND c.version = t.version
                           AND c.provisioner = $2 AND c.status = 'failed')
                     ORDER BY j.created_at_secs, j.id
                     LIMIT 1
                     FOR UPDATE OF j SKIP LOCKED",
                    &[&labels, &node],
                )
                .await
                .context("failed to find a queued job")?;
            let Some(row) = row else {
                return claim_check(tx, self, node, labels, now_secs).await;
            };
            let id: String = row.try_get("id").context("failed to read the job's id")?;
            let sandbox_id: String = row
                .try_get("sandbox_id")
                .context("failed to read the job's sandbox")?;
            let action: String = row.try_get("action").context("failed to read the action")?;
            let action = JobAction::parse(&action)
                .with_context(|| format!("job {id} has an unknown action {action}"))?;
            let sealed: Option<Vec<u8>> = row
                .try_get("tofu_state")
                .context("failed to read the state")?;
            let state = sealed
                .map(|sealed| open_value(&self.key, tofu_state_at(&sandbox_id), sealed))
                .transpose()?;
            tx.execute(
                "UPDATE sandbox_jobs SET status = 'running', provisioner = $2, started_at_secs = $3
                 WHERE id = $1",
                &[&id, &node, &now_secs],
            )
            .await
            .context("failed to claim the job")?;
            Ok(Some(ClaimedJob {
                id,
                sandbox_id,
                action,
                main_tf: row
                    .try_get("main_tf")
                    .context("failed to read the template")?,
                state,
            }))
        })
        .await
    }

    /// Records how job `id`, run by `node`, ended: its log, the sandbox's
    /// new state, and the sandbox's status after it. Answers None when `node`
    /// is not running the job, so a late or stray outcome changes nothing.
    pub async fn finish_job(
        &self,
        id: &str,
        node: &str,
        ok: bool,
        state: Option<&str>,
        log: &str,
        now_secs: i64,
    ) -> Result<Option<FinishedJob>, StoreError> {
        self.in_team_write(async |tx| {
            let status = if ok {
                JobStatus::Succeeded
            } else {
                JobStatus::Failed
            };
            let row = tx
                .query_opt(
                    "UPDATE sandbox_jobs SET status = $3, log = $4, finished_at_secs = $5
                     WHERE id = $1 AND provisioner = $2 AND status = 'running'
                     RETURNING sandbox_id, action",
                    &[&id, &node, &status.as_str(), &log, &now_secs],
                )
                .await
                .context("failed to finish the job")?;
            let Some(row) = row else {
                return Ok(None);
            };
            let sandbox_id: String = row
                .try_get("sandbox_id")
                .context("failed to read the sandbox")?;
            let action: String = row.try_get("action").context("failed to read the action")?;
            if let Some(state) = state {
                let sealed = seal_value(&self.key, tofu_state_at(&sandbox_id), state)?;
                tx.execute(
                    "UPDATE sandboxes SET tofu_state = $2 WHERE id = $1",
                    &[&sandbox_id, &sealed],
                )
                .await
                .context("failed to keep the sandbox's state")?;
            }
            let error = (!ok).then(|| last_lines(log, 20));
            mark_after_job(tx, &sandbox_id, &action, ok, error.as_deref(), now_secs).await?;
            let action = JobAction::parse(&action)
                .with_context(|| format!("job {id} has an unknown action {action}"))?;
            Ok(Some(FinishedJob { action, ok }))
        })
        .await
    }
}

/// Claims a check for `node`: the newest version of a template whose labels
/// it all carries, and that it has not checked yet.
async fn claim_check(
    tx: &Transaction<'_>,
    store: &TeamStore,
    node: &str,
    labels: &[String],
    now_secs: i64,
) -> Result<Option<ClaimedJob>, anyhow::Error> {
    let row = tx
        .query_opt(
            "SELECT t.name, t.version, t.main_tf
             FROM (SELECT DISTINCT ON (name) * FROM sandbox_templates
                   ORDER BY name, version DESC) t
             WHERE t.labels <@ $1
               AND NOT EXISTS (
                 SELECT 1 FROM template_checks c
                 WHERE c.template = t.name AND c.version = t.version AND c.provisioner = $2)
             ORDER BY t.created_at_secs, t.name
             LIMIT 1",
            &[&labels, &node],
        )
        .await
        .context("failed to find a template to check")?;
    let Some(row) = row else {
        return Ok(None);
    };
    let name: String = row.try_get("name").context("failed to read the template")?;
    let version: i64 = row
        .try_get("version")
        .context("failed to read the version")?;
    let id = format!("check-{}", uuid::Uuid::new_v4());
    let inserted = tx
        .execute(
            "INSERT INTO template_checks (team_id, id, template, version, provisioner, status,
               created_at_secs)
             VALUES ($1, $2, $3, $4, $5, 'running', $6)
             ON CONFLICT DO NOTHING",
            &[&store.team(), &id, &name, &version, &node, &now_secs],
        )
        .await
        .context("failed to start the check")?;
    if inserted == 0 {
        return Ok(None);
    }
    Ok(Some(ClaimedJob {
        id,
        sandbox_id: String::new(),
        action: JobAction::Validate,
        main_tf: row
            .try_get("main_tf")
            .context("failed to read the template")?,
        state: None,
    }))
}

fn check_from_row(row: &Row) -> Result<TemplateCheck, anyhow::Error> {
    let status: String = row.try_get("status").context("failed to read the status")?;
    Ok(TemplateCheck {
        template: row
            .try_get("template")
            .context("failed to read the template")?,
        version: row
            .try_get("version")
            .context("failed to read the version")?,
        provisioner: row
            .try_get("provisioner")
            .context("failed to read the provisioner")?,
        status: JobStatus::parse(&status)
            .with_context(|| format!("a check has an unknown status {status}"))?,
        log: row.try_get("log").context("failed to read the log")?,
        created_at_secs: row
            .try_get("created_at_secs")
            .context("failed to read the time")?,
        finished_at_secs: row
            .try_get("finished_at_secs")
            .context("failed to read the time")?,
    })
}

/// Sets a sandbox's status after one of its jobs ended. A failed destroy
/// leaves the sandbox destroying, so the team sees what still runs.
async fn mark_after_job(
    tx: &Transaction<'_>,
    sandbox_id: &str,
    action: &str,
    ok: bool,
    error: Option<&str>,
    now_secs: i64,
) -> Result<(), anyhow::Error> {
    let status = match (action, ok) {
        ("apply", true) => None,
        ("apply", false) => Some(SandboxStatus::Failed),
        ("destroy", true) => Some(SandboxStatus::Destroyed),
        _ => None,
    };
    tx.execute(
        "UPDATE sandboxes SET status = COALESCE($2, status), error = COALESCE($3, error),
           updated_at_secs = $4
         WHERE id = $1",
        &[
            &sandbox_id,
            &status.map(SandboxStatus::as_str),
            &error,
            &now_secs,
        ],
    )
    .await
    .context("failed to set the sandbox's status")?;
    Ok(())
}

async fn insert_job(
    tx: &Transaction<'_>,
    store: &TeamStore,
    job_id: &str,
    sandbox_id: &str,
    action: JobAction,
    now_secs: i64,
) -> Result<(), anyhow::Error> {
    tx.execute(
        "INSERT INTO sandbox_jobs (team_id, id, sandbox_id, action, status, created_at_secs)
         VALUES ($1, $2, $3, $4, 'queued', $5)",
        &[
            &store.team(),
            &job_id,
            &sandbox_id,
            &action.as_str(),
            &now_secs,
        ],
    )
    .await
    .context("failed to queue the job")?;
    Ok(())
}

/// The last `count` lines of `log`.
fn last_lines(log: &str, count: usize) -> String {
    let lines: Vec<&str> = log.lines().collect();
    lines[lines.len().saturating_sub(count)..].join("\n")
}

/// Where a sandbox's OpenTofu state is sealed.
fn tofu_state_at(sandbox_id: &str) -> SealedAt<'_> {
    SealedAt {
        table: "sandboxes",
        column: "tofu_state",
        row: sandbox_id,
    }
}

fn template_from_row(row: &Row) -> Result<SandboxTemplate, anyhow::Error> {
    let isolation: String = row
        .try_get("isolation")
        .context("failed to read the isolation")?;
    Ok(SandboxTemplate {
        name: row.try_get("name").context("failed to read the name")?,
        version: row
            .try_get("version")
            .context("failed to read the version")?,
        description: row
            .try_get("description")
            .context("failed to read the description")?,
        isolation: Isolation::parse(&isolation)
            .with_context(|| format!("a template has an unknown isolation {isolation}"))?,
        labels: row.try_get("labels").context("failed to read the labels")?,
        main_tf: row.try_get("main_tf").context("failed to read main.tf")?,
        created_by: row
            .try_get("created_by")
            .context("failed to read the author")?,
        created_at_secs: row
            .try_get("created_at_secs")
            .context("failed to read the time")?,
    })
}

pub(crate) fn sandbox_from_row(row: &Row) -> Result<Sandbox, anyhow::Error> {
    let status: String = row.try_get("status").context("failed to read the status")?;
    let purpose: String = row
        .try_get("purpose")
        .context("failed to read the purpose")?;
    Ok(Sandbox {
        id: row.try_get("id").context("failed to read the id")?,
        purpose: SandboxPurpose::parse(&purpose)
            .with_context(|| format!("a sandbox has an unknown purpose {purpose}"))?,
        created_by: row
            .try_get("created_by")
            .context("failed to read who made the sandbox")?,
        ready_at_secs: row
            .try_get("ready_at_secs")
            .context("failed to read when the sandbox was ready")?,
        session_id: row
            .try_get("session_id")
            .context("failed to read the session")?,
        conversation_id: row
            .try_get("conversation_id")
            .context("failed to read the conversation")?,
        template: row
            .try_get("template")
            .context("failed to read the template")?,
        template_version: row
            .try_get("template_version")
            .context("failed to read the template version")?,
        node_name: row
            .try_get("node_name")
            .context("failed to read the node")?,
        status: SandboxStatus::parse(&status)
            .with_context(|| format!("a sandbox has an unknown status {status}"))?,
        error: row.try_get("error").context("failed to read the error")?,
        created_at_secs: row
            .try_get("created_at_secs")
            .context("failed to read the time")?,
        updated_at_secs: row
            .try_get("updated_at_secs")
            .context("failed to read the time")?,
    })
}

fn job_from_row(row: &Row) -> Result<SandboxJob, anyhow::Error> {
    let action: String = row.try_get("action").context("failed to read the action")?;
    let status: String = row.try_get("status").context("failed to read the status")?;
    Ok(SandboxJob {
        id: row.try_get("id").context("failed to read the id")?,
        sandbox_id: row
            .try_get("sandbox_id")
            .context("failed to read the sandbox")?,
        action: JobAction::parse(&action)
            .with_context(|| format!("a job has an unknown action {action}"))?,
        status: JobStatus::parse(&status)
            .with_context(|| format!("a job has an unknown status {status}"))?,
        provisioner: row
            .try_get("provisioner")
            .context("failed to read the provisioner")?,
        log: row.try_get("log").context("failed to read the log")?,
        created_at_secs: row
            .try_get("created_at_secs")
            .context("failed to read the time")?,
        started_at_secs: row
            .try_get("started_at_secs")
            .context("failed to read the time")?,
        finished_at_secs: row
            .try_get("finished_at_secs")
            .context("failed to read the time")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TEST_USER;
    use crate::testing::test_store;

    fn fields<'a>(labels: &'a [String], main_tf: &'a str) -> TemplateFields<'a> {
        TemplateFields {
            description: "A container on the provisioner's Docker",
            isolation: Isolation::Container,
            labels,
            main_tf,
        }
    }

    fn sandbox(id: &str, template: &SandboxTemplate) -> Sandbox {
        Sandbox {
            id: id.to_string(),
            purpose: SandboxPurpose::Session,
            session_id: "s1".to_string(),
            conversation_id: "s1".to_string(),
            created_by: TEST_USER.to_string(),
            template: template.name.clone(),
            template_version: template.version,
            node_name: format!("sandbox-{id}"),
            status: SandboxStatus::Provisioning,
            error: None,
            created_at_secs: 10,
            updated_at_secs: 10,
            ready_at_secs: None,
        }
    }

    #[tokio::test]
    async fn each_save_is_a_new_version_and_the_list_shows_the_newest() {
        let store = test_store().await;
        let first = store
            .save_template("docker", &fields(&[], "# one"), TEST_USER, 1)
            .await
            .unwrap();
        let second = store
            .save_template("docker", &fields(&[], "# two"), TEST_USER, 2)
            .await
            .unwrap();
        assert_eq!((first.version, second.version), (1, 2));
        let listed = store.list_templates().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].main_tf, "# two");
        assert_eq!(store.template_versions("docker").await.unwrap().len(), 2);
        assert!(matches!(
            store.template("missing").await,
            Err(StoreError::TemplateNotFound { .. })
        ));
    }

    #[tokio::test]
    async fn a_template_that_made_a_sandbox_cannot_be_deleted() {
        let store = test_store().await;
        let template = store
            .save_template("docker", &fields(&[], "#"), TEST_USER, 1)
            .await
            .unwrap();
        store
            .create_sandbox(&sandbox("b1", &template), "j1")
            .await
            .unwrap();
        assert!(matches!(
            store.delete_template("docker").await,
            Err(StoreError::TemplateInUse { .. })
        ));
    }

    #[tokio::test]
    async fn a_job_goes_only_to_a_provisioner_with_every_label_of_its_template() {
        let store = test_store().await;
        let labels = vec!["docker".to_string(), "london".to_string()];
        let template = store
            .save_template("docker", &fields(&labels, "# module"), TEST_USER, 1)
            .await
            .unwrap();
        store
            .create_sandbox(&sandbox("b1", &template), "j1")
            .await
            .unwrap();

        // A provisioner without every label gets neither the job nor a check.
        let unlabelled = store
            .claim_job("p1", &["docker".to_string()], 20)
            .await
            .unwrap();
        assert!(unlabelled.is_none());

        let claimed = store
            .claim_job("p2", &["docker".into(), "london".into(), "gpu".into()], 20)
            .await
            .unwrap()
            .expect("a provisioner with every label claims the job");
        assert_eq!(claimed.id, "j1");
        assert_eq!(claimed.action, JobAction::Apply);
        assert_eq!(claimed.main_tf, "# module");
        assert_eq!(claimed.state, None);
        // A claimed job is no longer queued: the next provisioner only gets
        // a check of the template.
        let next = store.claim_job("p3", &labels, 21).await.unwrap().unwrap();
        assert_eq!(next.action, JobAction::Validate);
    }

    #[tokio::test]
    async fn a_finished_job_keeps_its_state_sealed_for_the_next_job() {
        let store = test_store().await;
        let template = store
            .save_template("docker", &fields(&[], "#"), TEST_USER, 1)
            .await
            .unwrap();
        store
            .create_sandbox(&sandbox("b1", &template), "j1")
            .await
            .unwrap();
        store.claim_job("p1", &[], 20).await.unwrap().unwrap();

        // An outcome from a provisioner that is not running the job is ignored.
        let stray = store
            .finish_job("j1", "p2", true, Some("{}"), "", 30)
            .await
            .unwrap();
        assert_eq!(stray, None);

        let finished = store
            .finish_job("j1", "p1", true, Some("{\"serial\":1}"), "applied", 30)
            .await
            .unwrap();
        assert_eq!(
            finished,
            Some(FinishedJob {
                action: JobAction::Apply,
                ok: true
            })
        );

        assert!(store.queue_destroy("b1", "j2", 40).await.unwrap());
        // A second destroy while one is queued queues nothing.
        assert!(!store.queue_destroy("b1", "j3", 41).await.unwrap());
        let destroy = store.claim_job("p1", &[], 50).await.unwrap().unwrap();
        assert_eq!(destroy.action, JobAction::Destroy);
        assert_eq!(destroy.state.as_deref(), Some("{\"serial\":1}"));

        store
            .finish_job("j2", "p1", true, Some("{}"), "destroyed", 60)
            .await
            .unwrap();
        let after = store.sandbox("b1").await.unwrap().unwrap();
        assert_eq!(after.status, SandboxStatus::Destroyed);
    }

    #[tokio::test]
    async fn a_failed_apply_fails_the_sandbox_with_the_end_of_its_log() {
        let store = test_store().await;
        let template = store
            .save_template("docker", &fields(&[], "#"), TEST_USER, 1)
            .await
            .unwrap();
        store
            .create_sandbox(&sandbox("b1", &template), "j1")
            .await
            .unwrap();
        store.claim_job("p1", &[], 20).await.unwrap().unwrap();
        store
            .finish_job("j1", "p1", false, None, "init ok\nError: no image", 30)
            .await
            .unwrap();
        let after = store.sandbox("b1").await.unwrap().unwrap();
        assert_eq!(after.status, SandboxStatus::Failed);
        assert_eq!(after.error.as_deref(), Some("init ok\nError: no image"));
    }

    #[tokio::test]
    async fn a_provisioner_that_asks_again_fails_the_job_it_lost() {
        let store = test_store().await;
        let template = store
            .save_template("docker", &fields(&[], "#"), TEST_USER, 1)
            .await
            .unwrap();
        store
            .create_sandbox(&sandbox("b1", &template), "j1")
            .await
            .unwrap();
        store.claim_job("p1", &[], 20).await.unwrap().unwrap();
        // The provisioner restarted and asks for work without reporting j1.
        // It gets a check of the template, not the lost job.
        let next = store.claim_job("p1", &[], 25).await.unwrap().unwrap();
        assert_eq!(next.action, JobAction::Validate);
        let job = store.sandbox_job("j1").await.unwrap().unwrap();
        assert_eq!(job.status, JobStatus::Failed);
        let after = store.sandbox("b1").await.unwrap().unwrap();
        assert_eq!(after.status, SandboxStatus::Failed);
    }

    #[tokio::test]
    async fn each_provisioner_checks_the_newest_version_once_after_any_sandbox_job() {
        let store = test_store().await;
        let labels = vec!["docker".to_string()];
        let first = store
            .save_template("docker", &fields(&labels, "# one"), TEST_USER, 1)
            .await
            .unwrap();
        store
            .create_sandbox(&sandbox("b1", &first), "j1")
            .await
            .unwrap();
        store
            .save_template("docker", &fields(&labels, "# two"), TEST_USER, 2)
            .await
            .unwrap();

        // The sandbox's job comes before any check.
        let job = store.claim_job("p1", &labels, 10).await.unwrap().unwrap();
        assert_eq!(job.action, JobAction::Apply);
        store
            .finish_job("j1", "p1", true, None, "", 11)
            .await
            .unwrap();

        let check = store.claim_job("p1", &labels, 12).await.unwrap().unwrap();
        assert_eq!(check.action, JobAction::Validate);
        assert_eq!(check.main_tf, "# two");
        assert!(
            store
                .finish_check(&check.id, "p1", false, "Error: bad", 13)
                .await
                .unwrap()
        );
        // p1 has checked the newest version; p2 has not.
        assert!(store.claim_job("p1", &labels, 14).await.unwrap().is_none());
        let other = store.claim_job("p2", &labels, 14).await.unwrap().unwrap();
        assert_eq!(other.action, JobAction::Validate);
        // A provisioner without the labels checks nothing.
        assert!(store.claim_job("p3", &[], 14).await.unwrap().is_none());

        let checks = store.template_checks("docker", 2).await.unwrap();
        let failed = checks
            .iter()
            .find(|check| check.provisioner == "p1")
            .unwrap();
        assert_eq!(failed.status, JobStatus::Failed);
        assert_eq!(failed.log, "Error: bad");
    }

    #[tokio::test]
    async fn a_provisioner_whose_check_failed_gets_no_job_of_that_version() {
        let store = test_store().await;
        let template = store
            .save_template("docker", &fields(&[], "#"), TEST_USER, 1)
            .await
            .unwrap();
        let check = store.claim_job("p1", &[], 2).await.unwrap().unwrap();
        store
            .finish_check(&check.id, "p1", false, "", 3)
            .await
            .unwrap();
        store
            .create_sandbox(&sandbox("b1", &template), "j1")
            .await
            .unwrap();
        assert!(store.claim_job("p1", &[], 4).await.unwrap().is_none());
        let job = store.claim_job("p2", &[], 4).await.unwrap().unwrap();
        assert_eq!(job.id, "j1");
    }

    #[tokio::test]
    async fn a_destroy_cancels_an_apply_that_has_not_started() {
        let store = test_store().await;
        let template = store
            .save_template("docker", &fields(&[], "#"), TEST_USER, 1)
            .await
            .unwrap();
        store
            .create_sandbox(&sandbox("b1", &template), "j1")
            .await
            .unwrap();
        assert!(store.queue_destroy("b1", "j2", 5).await.unwrap());
        let apply = store.sandbox_job("j1").await.unwrap().unwrap();
        assert_eq!(apply.status, JobStatus::Failed);
        let next = store.claim_job("p1", &[], 6).await.unwrap().unwrap();
        assert_eq!(next.action, JobAction::Destroy);
    }

    #[tokio::test]
    async fn a_trial_is_listed_with_its_template_and_is_always_cleaned_up_at_boot() {
        let store = test_store().await;
        let template = store
            .save_template("docker", &fields(&[], "#"), TEST_USER, 1)
            .await
            .unwrap();
        let mut trial = sandbox("t1", &template);
        trial.purpose = SandboxPurpose::Trial;
        trial.session_id = "trial-t1".into();
        store.create_sandbox(&trial, "j1").await.unwrap();
        store
            .set_sandbox_status("t1", SandboxStatus::Ready, None, 20)
            .await
            .unwrap();
        let trials = store.template_trials("docker", 10).await.unwrap();
        assert_eq!(trials.len(), 1);
        assert_eq!(trials[0].ready_at_secs, Some(20));
        let orphans = store.orphaned_sandboxes().await.unwrap();
        assert!(orphans.iter().any(|orphan| orphan.id == "t1"));
    }

    #[tokio::test]
    async fn a_sandbox_is_orphaned_when_its_conversation_ends_not_when_its_maker_does() {
        let store = test_store().await;
        let template = store
            .save_template("docker", &fields(&[], "#"), TEST_USER, 1)
            .await
            .unwrap();
        let mut made_by_child = sandbox("b1", &template);
        made_by_child.session_id = "child".into();
        made_by_child.conversation_id = "root".into();
        store.create_sandbox(&made_by_child, "j1").await.unwrap();
        async fn orphaned(store: &TeamStore) -> bool {
            store
                .orphaned_sandboxes()
                .await
                .unwrap()
                .iter()
                .any(|orphan| orphan.id == "b1")
        }
        assert!(
            orphaned(&store).await,
            "with no root the sandbox is orphaned"
        );
        // The child that made it is gone, but its root is not.
        let root = bosun_common::session::Session {
            id: "root".into(),
            node: String::new(),
            repo_url: None,
            git_ref: None,
            dir: String::new(),
            model: "m".into(),
            persona: None,
            parent_id: None,
            owner_id: "root".into(),
            permission: bosun_common::session::Permission::ReadWrite,
            allowed_tools: "*".into(),
            mcp_servers: String::new(),
            state: bosun_common::session::SessionState::WaitingForInput,
            interrupt_cause: None,
            created_at_secs: 1,
            prompt: None,
            summary: None,
        };
        store.create_session(&root, TEST_USER).await.unwrap();
        assert!(!orphaned(&store).await, "the root keeps its sandbox");
    }

    #[test]
    fn last_lines_keeps_the_end() {
        assert_eq!(last_lines("a\nb\nc", 2), "b\nc");
        assert_eq!(last_lines("a", 5), "a");
    }
}
