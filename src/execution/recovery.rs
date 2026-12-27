use std::path::Path;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::common::docker::DockerClient;
use crate::database::ensure_schema_compatible;
use crate::execution::{ExecutionError, ExecutionStatus};

pub const MANAGED_LABEL: &str = "scripts.managed=true";
pub const EXECUTION_KIND: &str = "execution";
pub const SCOPE_LABEL: &str = "scripts.scope";

/// Identificador estável do escopo lógico (banco + schema atual). Labels de
/// containers incluem esse escopo para que a recuperação de uma instalação
/// nunca remova containers de outra instalação que use outro banco/schema no
/// mesmo Docker Engine. Instalações que compartilham o mesmo banco/schema
/// compartilham o mesmo escopo e participam da mesma recuperação.
pub async fn database_scope(pool: &PgPool) -> Result<String, sqlx::Error> {
    let row = sqlx::query(
        "SELECT current_database() AS database, COALESCE(current_schema(), 'public') AS schema",
    )
    .fetch_one(pool)
    .await?;
    let database: String = row.try_get("database")?;
    let schema: String = row.try_get("schema")?;
    let mut input = Vec::with_capacity(database.len() + schema.len() + 32);
    input.extend_from_slice(b"scripts-scope-v1\0");
    input.extend_from_slice(database.as_bytes());
    input.push(0);
    input.extend_from_slice(schema.as_bytes());
    let digest = crate::common::sha256_hex(input);
    Ok(digest[..32].to_string())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub containers_removed: usize,
    pub containers_skipped_active: usize,
    pub executions_marked_failed: Vec<Uuid>,
    pub temp_dirs_removed: usize,
}

/// Recupera containers órfãos por labels e registros `pending`/`running` antigos.
/// Containers de execuções recentes de outra instância são preservados.
/// Execuções interrompidas nunca são convertidas em sucesso.
pub async fn recover_orphans(
    pool: &PgPool,
    docker: &DockerClient,
    temp_root: &Path,
    stale_after: Duration,
) -> Result<RecoveryReport, ExecutionError> {
    ensure_schema_compatible(pool).await?;
    let mut report = RecoveryReport::default();
    let scope = database_scope(pool).await.map_err(|e| {
        ExecutionError::Recovery(format!(
            "não foi possível determinar o escopo do banco: {e}"
        ))
    })?;

    let containers = docker
        .list_containers_by_label(MANAGED_LABEL)
        .await
        .map_err(|e| {
            ExecutionError::Recovery(format!("não foi possível listar containers: {e}"))
        })?;

    for container in containers {
        let labels = docker
            .inspect_container_labels(&container)
            .await
            .map_err(|e| {
                ExecutionError::Recovery(format!("não foi possível inspecionar '{container}': {e}"))
            })?;
        let Some(labels) = labels else {
            continue;
        };
        // Containers de outro banco/schema no mesmo Docker Engine não pertencem
        // a esta instalação e não podem ser tocados pela recuperação.
        if labels.get(SCOPE_LABEL).map(String::as_str) != Some(scope.as_str()) {
            continue;
        }
        if labels.get("scripts.kind").map(String::as_str) != Some(EXECUTION_KIND) {
            continue;
        }

        let execution_id = labels
            .get("scripts.execution_id")
            .and_then(|value| Uuid::parse_str(value).ok());

        let should_remove = match execution_id {
            None => true,
            Some(execution_id) => {
                let row = sqlx::query(
                    "SELECT status, started_at, created_at FROM executions WHERE id = $1",
                )
                .bind(execution_id)
                .fetch_optional(pool)
                .await?;
                match row {
                    None => true,
                    Some(row) => {
                        let status_text: String = row.try_get("status")?;
                        let status = ExecutionStatus::parse(&status_text)?;
                        if status.is_terminal() {
                            true
                        } else {
                            let started_at: Option<DateTime<Utc>> = row.try_get("started_at")?;
                            let created_at: DateTime<Utc> = row.try_get("created_at")?;
                            let reference = started_at.unwrap_or(created_at);
                            let age = Utc::now()
                                .signed_duration_since(reference)
                                .to_std()
                                .unwrap_or(Duration::ZERO);
                            if age >= stale_after {
                                let updated = sqlx::query(
                                    "UPDATE executions \
                                     SET status = 'failed', finished_at = now(), \
                                         duration_ms = GREATEST(0, (EXTRACT(EPOCH FROM (now() - COALESCE(started_at, created_at))) * 1000)::bigint), \
                                         error = 'execução interrompida ou órfã; recuperada pela CLI', \
                                         updated_at = now() \
                                     WHERE id = $1 AND status IN ('pending', 'running')",
                                )
                                .bind(execution_id)
                                .execute(pool)
                                .await?;
                                if updated.rows_affected() == 1 {
                                    report.executions_marked_failed.push(execution_id);
                                }
                                true
                            } else {
                                report.containers_skipped_active += 1;
                                false
                            }
                        }
                    }
                }
            }
        };

        if should_remove {
            docker
                .remove_container_force(&container)
                .await
                .map_err(|e| {
                    ExecutionError::Recovery(format!("não foi possível remover '{container}': {e}"))
                })?;
            report.containers_removed += 1;
        }
    }

    // Registros pending/running antigos podem ter perdido o container (por exemplo,
    // o container foi removido, mas a atualização final do histórico falhou).
    // Eles também precisam ser encerrados como failed, nunca como sucesso.
    let stale_seconds = stale_after.as_secs_f64();
    let stale_rows = sqlx::query(
        "SELECT id FROM executions \
         WHERE status IN ('pending', 'running') \
           AND COALESCE(started_at, created_at) <= now() - ($1 * interval '1 second') \
         ORDER BY created_at, id",
    )
    .bind(stale_seconds)
    .fetch_all(pool)
    .await?;
    for row in stale_rows {
        let execution_id: Uuid = row.try_get("id")?;
        let updated = sqlx::query(
            "UPDATE executions \
             SET status = 'failed', finished_at = now(), \
                 duration_ms = GREATEST(0, (EXTRACT(EPOCH FROM (now() - COALESCE(started_at, created_at))) * 1000)::bigint), \
                 error = 'execução interrompida ou órfã; recuperada pela CLI', \
                 updated_at = now() \
             WHERE id = $1 AND status IN ('pending', 'running')",
        )
        .bind(execution_id)
        .execute(pool)
        .await?;
        if updated.rows_affected() == 1 && !report.executions_marked_failed.contains(&execution_id)
        {
            report.executions_marked_failed.push(execution_id);
        }
    }

    report.temp_dirs_removed = cleanup_abandoned_workspaces(temp_root, stale_after)?;
    Ok(report)
}

/// Prefixos de diretórios temporários criados pela aplicação. Os contextos de
/// build e a configuração vazia do CLI Docker também podem ficar órfãos se o
/// processo for encerrado abruptamente.
const MANAGED_TEMP_PREFIXES: [&str; 3] = [
    "scripts-exec-",
    "scripts-image-build-",
    "scripts-docker-config-",
];

fn cleanup_abandoned_workspaces(
    temp_root: &Path,
    stale_after: Duration,
) -> Result<usize, ExecutionError> {
    if !temp_root.exists() {
        return Ok(0);
    }
    let mut removed = 0;
    let entries = std::fs::read_dir(temp_root).map_err(|e| {
        ExecutionError::Recovery(format!(
            "não foi possível listar diretório temporário '{}': {e}",
            temp_root.display()
        ))
    })?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !MANAGED_TEMP_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let age = SystemTime::now()
            .duration_since(modified)
            .unwrap_or(Duration::ZERO);
        if age < stale_after {
            continue;
        }
        match std::fs::remove_dir_all(&path) {
            Ok(()) => removed += 1,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(ExecutionError::Recovery(format!(
                    "não foi possível remover diretório abandonado '{}': {err}",
                    path.display()
                )));
            }
        }
    }
    Ok(removed)
}
