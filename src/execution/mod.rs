pub mod container;
pub mod payload;
pub mod recovery;

use std::fmt;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Row};
use thiserror::Error;
use uuid::Uuid;

pub use container::{execute_container, ExecutionLimits};
pub use payload::{parse_payload, PayloadError, PreparedWorkspace};
pub use recovery::{recover_orphans, RecoveryReport};

use crate::common::docker::{DockerClient, DockerError};
use crate::config::{Config, NetworkMode};
use crate::database::{ensure_schema_compatible, DatabaseError};
use crate::images::{ImageError, ImageService};
use crate::scripts::{fetch_script, fetch_script_version, ScriptError};

#[derive(Debug, Error)]
pub enum ExecutionError {
    #[error(transparent)]
    Database(#[from] DatabaseError),
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
    #[error(transparent)]
    Script(#[from] ScriptError),
    #[error(transparent)]
    Image(#[from] ImageError),
    #[error(transparent)]
    Payload(#[from] PayloadError),
    #[error(transparent)]
    Docker(#[from] DockerError),
    #[error("execução não encontrada: {0}")]
    NotFound(Uuid),
    #[error("script não encontrado: {0}")]
    ScriptNotFound(Uuid),
    #[error("o script {0} está desabilitado e não pode ser executado")]
    ScriptDisabled(Uuid),
    #[error("falha ao finalizar o registro da execução {id}: {message}")]
    Finalize { id: Uuid, message: String },
    #[error("falha na recuperação: {0}")]
    Recovery(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    Timeout,
    InfraError,
}

impl ExecutionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Timeout => "timeout",
            Self::InfraError => "infra_error",
        }
    }

    pub fn parse(value: &str) -> Result<Self, sqlx::Error> {
        match value {
            "pending" => Ok(Self::Pending),
            "running" => Ok(Self::Running),
            "succeeded" => Ok(Self::Succeeded),
            "failed" => Ok(Self::Failed),
            "timeout" => Ok(Self::Timeout),
            "infra_error" => Ok(Self::InfraError),
            other => Err(sqlx::Error::Protocol(format!(
                "status de execução desconhecido: {other}"
            ))),
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Timeout | Self::InfraError
        )
    }
}

impl fmt::Display for ExecutionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ExecutionStatus {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).map_err(|_| {
            format!(
                "status inválido '{value}'; use pending, running, succeeded, failed, timeout ou infra_error"
            )
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionRecord {
    pub id: Uuid,
    pub script_id: Uuid,
    pub script_version: i32,
    pub image_id: Uuid,
    pub payload: Value,
    pub status: ExecutionStatus,
    /// Política de rede efetivamente aplicada ao container desta execução.
    pub network_mode: NetworkMode,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: Option<i64>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default)]
pub struct ExecutionFilter {
    pub script_id: Option<Uuid>,
    pub status: Option<ExecutionStatus>,
    pub limit: Option<i64>,
}

const EXECUTION_COLUMNS: &str = "id, script_id, script_version, image_id, payload, status, network_mode, exit_code, stdout, stderr, duration_ms, started_at, finished_at, error, created_at, updated_at";

fn row_to_execution(row: &PgRow) -> Result<ExecutionRecord, sqlx::Error> {
    let status_text: String = row.try_get("status")?;
    let network_text: String = row.try_get("network_mode")?;
    let network_mode = network_text
        .parse::<NetworkMode>()
        .map_err(sqlx::Error::Protocol)?;
    Ok(ExecutionRecord {
        id: row.try_get("id")?,
        script_id: row.try_get("script_id")?,
        script_version: row.try_get("script_version")?,
        image_id: row.try_get("image_id")?,
        payload: row.try_get("payload")?,
        status: ExecutionStatus::parse(&status_text)?,
        network_mode,
        exit_code: row.try_get("exit_code")?,
        stdout: row.try_get("stdout")?,
        stderr: row.try_get("stderr")?,
        duration_ms: row.try_get("duration_ms")?,
        started_at: row.try_get("started_at")?,
        finished_at: row.try_get("finished_at")?,
        error: row.try_get("error")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

pub async fn get_execution(pool: &PgPool, id: Uuid) -> Result<ExecutionRecord, ExecutionError> {
    ensure_schema_compatible(pool).await?;
    let sql = format!("SELECT {EXECUTION_COLUMNS} FROM executions WHERE id = $1");
    let row = sqlx::query(&sql).bind(id).fetch_optional(pool).await?;
    row.as_ref()
        .map(row_to_execution)
        .transpose()?
        .ok_or(ExecutionError::NotFound(id))
}

pub async fn list_executions(
    pool: &PgPool,
    filter: &ExecutionFilter,
) -> Result<Vec<ExecutionRecord>, ExecutionError> {
    ensure_schema_compatible(pool).await?;
    let limit = filter.limit.unwrap_or(50).clamp(1, 1000);
    let sql = format!(
        "SELECT {EXECUTION_COLUMNS} FROM executions \
         WHERE ($1::uuid IS NULL OR script_id = $1) \
           AND ($2::text IS NULL OR status = $2) \
         ORDER BY created_at DESC, id DESC LIMIT $3"
    );
    let status = filter.status.map(|s| s.as_str());
    let rows = sqlx::query(&sql)
        .bind(filter.script_id)
        .bind(status)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    rows.iter()
        .map(row_to_execution)
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/// Executa um script de ponta a ponta. O registro é criado como `pending` antes
/// do container, atualizado para `running` e finalizado com o resultado real.
pub async fn run_script(
    pool: &PgPool,
    images: &ImageService,
    docker: &DockerClient,
    config: &Config,
    script_id: Uuid,
    payload_input: &str,
    temp_root: Option<&Path>,
) -> Result<ExecutionRecord, ExecutionError> {
    ensure_schema_compatible(pool).await?;
    // O escopo é resolvido antes de qualquer registro de execução: depois que o
    // container começa, não deve haver consultas desnecessárias ao banco antes
    // da finalização (uma queda de banco não pode impedir a execução em si).
    let scope = recovery::database_scope(pool).await?;
    let parsed = parse_payload(payload_input, config.max_payload_size)?;

    let script = fetch_script(pool, script_id)
        .await?
        .ok_or(ExecutionError::ScriptNotFound(script_id))?;
    if script.is_removed() {
        return Err(ExecutionError::ScriptNotFound(script_id));
    }
    if !script.enabled {
        return Err(ExecutionError::ScriptDisabled(script_id));
    }
    let version = fetch_script_version(pool, script_id, script.current_version)
        .await?
        .ok_or(ExecutionError::ScriptNotFound(script_id))?;
    let image = images
        .get_image(version.image_id)
        .await?
        .ok_or_else(|| ImageError::NotFound(version.image_id))?;

    // Garante a imagem exata associada à versão (mesmo digest/hash), mesmo que
    // ela tenha sido removida do Docker Engine local.
    let image = images
        .ensure_image_available(&image, &version.requirements_content)
        .await?;

    let execution_id = Uuid::new_v4();
    let root = temp_root
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let workspace = PreparedWorkspace::create(
        &root,
        execution_id,
        &version.content,
        &parsed.canonical_json,
    )?;

    // Cria o registro pending em transação, travando script e imagem para evitar
    // que sejam desabilitados/removidos nesse intervalo.
    let mut tx = pool.begin().await?;
    let script_state = sqlx::query(
        "SELECT enabled, network_enabled, (removed_at IS NOT NULL) AS removed \
         FROM scripts WHERE id = $1 FOR KEY SHARE",
    )
    .bind(script_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(script_state) = script_state else {
        return Err(ExecutionError::ScriptNotFound(script_id));
    };
    if script_state.try_get::<bool, _>("removed")? {
        return Err(ExecutionError::ScriptNotFound(script_id));
    }
    if !script_state.try_get::<bool, _>("enabled")? {
        return Err(ExecutionError::ScriptDisabled(script_id));
    }
    // A permissão é reavaliada sob o lock do script: uma revogação concorrente
    // nunca é ignorada. O modo global funciona como teto.
    let network_allowed = script_state.try_get::<bool, _>("network_enabled")?;
    let effective_network =
        if config.execution_network_mode == NetworkMode::Egress && network_allowed {
            NetworkMode::Egress
        } else {
            NetworkMode::None
        };
    let image_exists: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM images WHERE id = $1 FOR KEY SHARE")
            .bind(image.id)
            .fetch_optional(&mut *tx)
            .await?;
    if image_exists.is_none() {
        return Err(ExecutionError::Image(ImageError::NotFound(image.id)));
    }
    sqlx::query(
        "INSERT INTO executions (id, script_id, script_version, image_id, payload, status, network_mode) \
         VALUES ($1, $2, $3, $4, $5, 'pending', $6)",
    )
    .bind(execution_id)
    .bind(script_id)
    .bind(version.version)
    .bind(image.id)
    .bind(&parsed.value)
    .bind(effective_network.as_str())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    sqlx::query(
        "UPDATE executions SET status = 'running', started_at = now(), updated_at = now() \
         WHERE id = $1 AND status = 'pending'",
    )
    .bind(execution_id)
    .execute(pool)
    .await?;

    let limits = ExecutionLimits::from_config(config);
    let run = execute_container(
        docker,
        &image.image_tag,
        execution_id,
        script_id,
        &scope,
        effective_network,
        workspace.dir(),
        &limits,
    )
    .await;

    if let Err(err) = workspace.close() {
        tracing::warn!(execution_id = %execution_id, error = %err, "diretório temporário abandonado");
    }

    let (status, error) = match &run.termination {
        container::ContainerTermination::Exited { exit_code: 0 } => {
            (ExecutionStatus::Succeeded, None)
        }
        container::ContainerTermination::Exited { exit_code } => (
            ExecutionStatus::Failed,
            Some(format!("o script terminou com código {exit_code}")),
        ),
        container::ContainerTermination::TimedOut => {
            let message = format!(
                "timeout de {}s excedido; o container foi encerrado pela aplicação",
                limits.timeout_secs
            );
            (ExecutionStatus::Timeout, Some(message))
        }
        container::ContainerTermination::StartError(message) => (
            ExecutionStatus::InfraError,
            Some(format!("container_start: {message}")),
        ),
        container::ContainerTermination::InfrastructureError(message) => (
            ExecutionStatus::InfraError,
            Some(format!("docker_infrastructure: {message}")),
        ),
    };

    // Erros de infraestrutura/inicialização não têm exit code do script; um
    // container que nem chegou a iniciar pode reportar 0 no estado "created".
    let recorded_exit_code = match run.termination {
        container::ContainerTermination::StartError(_)
        | container::ContainerTermination::InfrastructureError(_) => None,
        _ => run.exit_code,
    };
    finalize_execution(
        pool,
        execution_id,
        status,
        recorded_exit_code,
        &run.stdout,
        &run.stderr,
        i64::try_from(run.duration_ms).unwrap_or(i64::MAX),
        error.as_deref(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn finalize_execution(
    pool: &PgPool,
    id: Uuid,
    status: ExecutionStatus,
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
    duration_ms: i64,
    error: Option<&str>,
) -> Result<ExecutionRecord, ExecutionError> {
    let mut last_error: Option<String> = None;
    for attempt in 0..3 {
        let result = sqlx::query(
            "UPDATE executions \
             SET status = $2, exit_code = $3, stdout = $4, stderr = $5, duration_ms = $6, \
                 finished_at = now(), error = $7, updated_at = now() \
             WHERE id = $1 AND status = 'running'",
        )
        .bind(id)
        .bind(status.as_str())
        .bind(exit_code)
        .bind(stdout)
        .bind(stderr)
        .bind(duration_ms)
        .bind(error)
        .execute(pool)
        .await;
        match result {
            Ok(done) if done.rows_affected() == 1 => {
                return get_execution(pool, id).await;
            }
            Ok(_) => {
                return Err(ExecutionError::Finalize {
                    id,
                    message: "o registro não estava mais em estado running".to_string(),
                })
            }
            Err(err) => {
                last_error = Some(err.to_string());
                if attempt < 2 {
                    tokio::time::sleep(Duration::from_millis(150 * (attempt as u64 + 1))).await;
                }
            }
        }
    }
    let message = last_error.unwrap_or_else(|| "erro desconhecido".to_string());
    tracing::error!(execution_id = %id, error = %message, "falha ao persistir o resultado da execução");
    Err(ExecutionError::Finalize { id, message })
}
