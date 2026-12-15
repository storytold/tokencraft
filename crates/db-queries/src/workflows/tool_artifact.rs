use ids::WorkflowRunId;
use sqlx::PgConnection;

use crate::gateway_requests::managed_files;

pub struct ToolArtifact {
    pub content_type: String,
    pub sha256: String,
    pub ciphertext: Vec<u8>,
}

#[derive(sqlx::FromRow)]
pub struct StoredToolArtifact {
    pub content_type: String,
    pub sha256: String,
    pub ciphertext: Option<Vec<u8>>,
    pub managed_key: Option<String>,
    pub managed_size: Option<i32>,
    pub managed_target: Option<String>,
}

pub async fn read_tool_artifact<'e, E: sqlx::PgExecutor<'e>>(
    exec: E, run: &WorkflowRunId, node: &str,
) -> sqlx::Result<Option<StoredToolArtifact>> {
    sqlx::query_as(
        "SELECT artifact.content_type, artifact.sha256, artifact.ciphertext,
                artifact.managed_key, artifact.managed_size, objects.target AS managed_target
         FROM workflow_tool_artifacts artifact JOIN workflow_runs run ON run.id = artifact.run_id
         LEFT JOIN gateway_managed_files objects ON objects.object_key = artifact.managed_key
         WHERE artifact.run_id = $1 AND artifact.node = $2 AND run.content IS NOT NULL
           AND (run.status NOT IN ('succeeded','failed','canceled','expired')
                OR run.updated_at >= now() - interval '7 days')",
    ).bind(run.as_str()).bind(node).fetch_optional(exec).await
}

pub async fn insert_tool_artifact(
    connection: &mut PgConnection, run: &WorkflowRunId, node: &str, artifact: &StoredToolArtifact,
) -> sqlx::Result<()> {
    if let Some(key) = &artifact.managed_key {
        managed_files::publish(connection, key).await?;
    }
    sqlx::query(
        "INSERT INTO workflow_tool_artifacts (run_id, node, content_type, sha256, ciphertext, managed_key, managed_size)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    ).bind(run.as_str()).bind(node).bind(&artifact.content_type).bind(&artifact.sha256)
        .bind(artifact.ciphertext.as_deref()).bind(artifact.managed_key.as_deref()).bind(artifact.managed_size)
        .execute(connection).await.map(|_| ())
}

pub async fn tool_artifact_type<'e>(
    exec: impl sqlx::PgExecutor<'e>, run: &WorkflowRunId, node: &str,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar!(
        "SELECT artifact.content_type
         FROM workflow_tool_artifacts artifact JOIN workflow_runs run ON run.id = artifact.run_id
         WHERE artifact.run_id = $1 AND artifact.node = $2 AND run.status = 'succeeded'
           AND run.content IS NOT NULL AND run.updated_at >= statement_timestamp() - interval '7 days'",
        run.as_str(), node,
    ).fetch_optional(exec).await
}
