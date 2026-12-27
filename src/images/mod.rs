use std::fmt;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row};
use thiserror::Error;
use uuid::Uuid;

use crate::common::docker::{DockerClient, DockerError};
use crate::common::sha256_hex;
use crate::config::Config;
use crate::database::{advisory_key_from_hash, ensure_schema_compatible, DatabaseError};

pub const ENVIRONMENT_SCHEMA_TAG: &str = "scripts-python-env-v1";
pub const PIP_BUILD_FLAGS: &str = "--no-cache-dir --no-compile";

#[derive(Debug, Error)]
pub enum ImageError {
    #[error(transparent)]
    Database(#[from] DatabaseError),
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
    #[error(transparent)]
    Docker(#[from] DockerError),
    #[error("imagem não encontrada: {0}")]
    NotFound(Uuid),
    #[error("imagem {id} está em uso por {references} referência(s) e não pode ser removida")]
    InUse { id: Uuid, references: i64 },
    #[error("falha ao preparar o contexto de build: {0}")]
    BuildPreparation(String),
    #[error("schema do banco não foi migrado; execute `scripts db migrate`")]
    SchemaNotMigrated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageStatus {
    Pending,
    Building,
    Ready,
    Failed,
}

impl ImageStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Building => "building",
            Self::Ready => "ready",
            Self::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Result<Self, sqlx::Error> {
        match value {
            "pending" => Ok(Self::Pending),
            "building" => Ok(Self::Building),
            "ready" => Ok(Self::Ready),
            "failed" => Ok(Self::Failed),
            other => Err(sqlx::Error::Protocol(format!(
                "status de imagem desconhecido: {other}"
            ))),
        }
    }
}

impl fmt::Display for ImageStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRecord {
    pub id: Uuid,
    pub base_image: String,
    pub base_image_digest: String,
    pub environment_hash: String,
    pub image_tag: String,
    pub status: ImageStatus,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptAssociation {
    pub id: Uuid,
    pub name: String,
    pub current_version: i32,
    pub enabled: bool,
    pub removed: bool,
}

const IMAGE_COLUMNS: &str = "id, base_image, base_image_digest, environment_hash, image_tag, status, error, created_at, updated_at";

fn row_to_image(row: &PgRow) -> Result<ImageRecord, sqlx::Error> {
    let status_text: String = row.try_get("status")?;
    Ok(ImageRecord {
        id: row.try_get("id")?,
        base_image: row.try_get("base_image")?,
        base_image_digest: row.try_get("base_image_digest")?,
        environment_hash: row.try_get("environment_hash")?,
        image_tag: row.try_get("image_tag")?,
        status: ImageStatus::parse(&status_text)?,
        error: row.try_get("error")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

/// Hash determinístico do ambiente. Inclui imagem-base, digest, hash do
/// requirements e a versão/flags do builder. O código Python nunca entra aqui.
pub fn compute_environment_hash(base_image: &str, base_digest: &str, requirements: &str) -> String {
    let requirements_hash = sha256_hex(requirements.as_bytes());
    let mut hasher = Sha256::new();
    for field in [
        ENVIRONMENT_SCHEMA_TAG,
        base_image,
        base_digest,
        requirements_hash.as_str(),
        PIP_BUILD_FLAGS,
    ] {
        hasher.update((field.len() as u64).to_be_bytes());
        hasher.update(field.as_bytes());
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub fn image_tag_for_hash(environment_hash: &str) -> String {
    format!(
        "scripts-env:{}",
        &environment_hash[..24.min(environment_hash.len())]
    )
}

pub fn requirements_hash(requirements: &str) -> String {
    sha256_hex(requirements.as_bytes())
}

#[derive(Debug, Clone)]
pub struct CleanupReport {
    pub removed: Vec<Uuid>,
    pub skipped_in_use: usize,
}

#[derive(Clone)]
pub struct ImageService {
    pool: PgPool,
    docker: DockerClient,
    default_python_image: String,
}

impl ImageService {
    pub fn new(pool: PgPool, docker: DockerClient, config: &Config) -> Self {
        Self {
            pool,
            docker,
            default_python_image: config.default_python_image.clone(),
        }
    }

    pub fn docker(&self) -> &DockerClient {
        &self.docker
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Garante o ambiente para a imagem-base configurada atualmente.
    pub async fn ensure_for_default_base(
        &self,
        requirements: &str,
    ) -> Result<ImageRecord, ImageError> {
        self.ensure_environment(&self.default_python_image, requirements)
            .await
    }

    /// Garante que o ambiente exista no PostgreSQL e no Docker Engine local.
    /// Builds concorrentes do mesmo ambiente são serializados por advisory lock.
    pub async fn ensure_environment(
        &self,
        base_image: &str,
        requirements: &str,
    ) -> Result<ImageRecord, ImageError> {
        ensure_schema_compatible(&self.pool).await?;

        let (base_image, digest) = self.resolve_base_image(base_image).await?;
        let environment_hash = compute_environment_hash(&base_image, &digest, requirements);
        let lock_key = advisory_key_from_hash(&environment_hash, "scripts-env");

        let mut conn = self.pool.acquire().await?;
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(lock_key)
            .execute(&mut *conn)
            .await?;

        let result = self
            .ensure_environment_locked(
                &mut conn,
                &base_image,
                &digest,
                &environment_hash,
                requirements,
            )
            .await;

        let unlock = sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock($1)")
            .bind(lock_key)
            .fetch_one(&mut *conn)
            .await;
        let mut unlock_error = None;
        match unlock {
            Ok(true) => {}
            Ok(false) => {
                unlock_error = Some("advisory lock de imagem não estava retido".to_string());
            }
            Err(err) => {
                unlock_error = Some(format!("falha ao liberar advisory lock de imagem: {err}"));
            }
        }
        if let Some(message) = unlock_error {
            tracing::warn!(error = %message, "descartando conexão para liberar advisory lock");
            let _ = conn.close().await;
            if result.is_ok() {
                return Err(ImageError::BuildPreparation(message));
            }
        }
        result
    }

    /// Garante que uma imagem já registrada (e ligada a uma versão de script)
    /// esteja disponível localmente, reconstruindo exatamente o mesmo hash/digest
    /// se ela tiver sido removida do Docker Engine. Nunca troca o digest por uma tag atual.
    pub async fn ensure_image_available(
        &self,
        image: &ImageRecord,
        requirements: &str,
    ) -> Result<ImageRecord, ImageError> {
        ensure_schema_compatible(&self.pool).await?;
        let computed =
            compute_environment_hash(&image.base_image, &image.base_image_digest, requirements);
        if computed != image.environment_hash {
            return Err(ImageError::BuildPreparation(format!(
                "metadados inconsistentes para a imagem {}: hash não corresponde ao conteúdo",
                image.id
            )));
        }

        let fixed_reference = fixed_base_reference(&image.base_image, &image.base_image_digest);
        let mut info = self.docker.inspect_image(&fixed_reference).await?;
        if info.is_none() {
            self.docker.pull_image(&fixed_reference).await?;
            info = self.docker.inspect_image(&fixed_reference).await?;
        }
        if info.is_none() {
            return Err(ImageError::Docker(DockerError::CommandFailed {
                operation: "image inspect".to_string(),
                message: format!("imagem-base fixada '{fixed_reference}' não está disponível"),
            }));
        }

        let lock_key = advisory_key_from_hash(&image.environment_hash, "scripts-env");
        let mut conn = self.pool.acquire().await?;
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(lock_key)
            .execute(&mut *conn)
            .await?;

        let result = self
            .ensure_environment_locked(
                &mut conn,
                &image.base_image,
                &image.base_image_digest,
                &image.environment_hash,
                requirements,
            )
            .await;

        let unlock = sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock($1)")
            .bind(lock_key)
            .fetch_one(&mut *conn)
            .await;
        match unlock {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!("advisory lock de imagem não estava retido");
                let _ = conn.close().await;
            }
            Err(err) => {
                tracing::warn!(error = %err, "falha ao liberar advisory lock de imagem; descartando conexão");
                let _ = conn.close().await;
            }
        }
        result
    }

    async fn resolve_base_image(&self, base_image: &str) -> Result<(String, String), ImageError> {
        let mut info = self.docker.inspect_image(base_image).await?;
        if info.is_none() {
            self.docker.pull_image(base_image).await?;
            info = self.docker.inspect_image(base_image).await?;
        }
        let info = info.ok_or_else(|| {
            ImageError::Docker(DockerError::CommandFailed {
                operation: "image inspect".to_string(),
                message: format!("imagem-base '{base_image}' não está disponível após o pull"),
            })
        })?;

        let digest = if let Some((_, digest)) = base_image.split_once('@') {
            normalize_digest(digest).ok_or_else(|| {
                ImageError::Docker(DockerError::CommandFailed {
                    operation: "image inspect".to_string(),
                    message: format!("digest inválido na imagem-base '{base_image}'"),
                })
            })?
        } else {
            let from_repo = info
                .repo_digests
                .iter()
                .filter_map(|value| value.split_once('@').map(|(_, digest)| digest))
                .find_map(normalize_digest);
            match from_repo {
                Some(digest) => digest,
                None => normalize_digest(&info.id).ok_or_else(|| {
                    ImageError::Docker(DockerError::CommandFailed {
                        operation: "image inspect".to_string(),
                        message: format!(
                            "não foi possível determinar o digest da imagem-base '{base_image}'"
                        ),
                    })
                })?,
            }
        };
        Ok((base_image.to_string(), digest))
    }

    async fn ensure_environment_locked(
        &self,
        conn: &mut PgConnection,
        base_image: &str,
        digest: &str,
        environment_hash: &str,
        requirements: &str,
    ) -> Result<ImageRecord, ImageError> {
        let mut image = self.fetch_by_hash(conn, environment_hash).await?;
        if image.is_none() {
            let tag = image_tag_for_hash(environment_hash);
            let id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO images (id, base_image, base_image_digest, environment_hash, image_tag, status) \
                 VALUES ($1, $2, $3, $4, $5, 'pending') \
                 ON CONFLICT (environment_hash) DO NOTHING",
            )
            .bind(id)
            .bind(base_image)
            .bind(digest)
            .bind(environment_hash)
            .bind(&tag)
            .execute(&mut *conn)
            .await?;
            image = self.fetch_by_hash(conn, environment_hash).await?;
        }
        let image = image.ok_or_else(|| {
            ImageError::BuildPreparation("registro de imagem não pôde ser criado".to_string())
        })?;

        let local = self.docker.inspect_image(&image.image_tag).await?;
        if local.is_some() {
            if image.status != ImageStatus::Ready {
                sqlx::query(
                    "UPDATE images SET status = 'ready', error = NULL, updated_at = now() WHERE id = $1",
                )
                .bind(image.id)
                .execute(&mut *conn)
                .await?;
                return self
                    .get_image_on(conn, image.id)
                    .await?
                    .ok_or(ImageError::NotFound(image.id));
            }
            return Ok(image);
        }

        sqlx::query(
            "UPDATE images SET status = 'building', error = NULL, updated_at = now() WHERE id = $1",
        )
        .bind(image.id)
        .execute(&mut *conn)
        .await?;

        let build_result = self
            .build_environment(base_image, digest, environment_hash, requirements)
            .await;

        match build_result {
            Ok(()) => {
                sqlx::query("UPDATE images SET status = 'ready', error = NULL, updated_at = now() WHERE id = $1")
                    .bind(image.id)
                    .execute(&mut *conn)
                    .await?;
                self.get_image_on(conn, image.id)
                    .await?
                    .ok_or(ImageError::NotFound(image.id))
            }
            Err(err) => {
                let message = err.to_string();
                let update = sqlx::query(
                    "UPDATE images SET status = 'failed', error = $2, updated_at = now() WHERE id = $1",
                )
                .bind(image.id)
                .bind(crate::common::decode_utf8_capped(message.as_bytes(), 4_096))
                .execute(&mut *conn)
                .await;
                if let Err(db_err) = update {
                    tracing::warn!(image_id = %image.id, error = %db_err, "não foi possível registrar a falha do build");
                }
                Err(err)
            }
        }
    }

    async fn build_environment(
        &self,
        base_image: &str,
        digest: &str,
        environment_hash: &str,
        requirements: &str,
    ) -> Result<(), ImageError> {
        let tag = image_tag_for_hash(environment_hash);
        let context = tempfile::Builder::new()
            .prefix("scripts-image-build-")
            .tempdir()
            .map_err(|e| ImageError::BuildPreparation(format!("tempdir: {e}")))?;

        let from_reference = fixed_base_reference(base_image, digest);
        let dockerfile = format!(
            "FROM {from_reference}\n\
             ENV PIP_NO_CACHE_DIR=1 \\\n    PIP_DISABLE_PIP_VERSION_CHECK=1 \\\n    PYTHONDONTWRITEBYTECODE=1\n\
             COPY requirements.txt /tmp/scripts-requirements.txt\n\
             RUN python -m pip install {PIP_BUILD_FLAGS} -r /tmp/scripts-requirements.txt \\\n    && rm -f /tmp/scripts-requirements.txt\n"
        );
        write_context_file(&context.path().join("Dockerfile"), dockerfile.as_bytes())?;
        write_context_file(
            &context.path().join("requirements.txt"),
            requirements.as_bytes(),
        )?;

        self.docker
            .build_image(&tag, context.path(), environment_hash)
            .await?;

        if self.docker.inspect_image(&tag).await?.is_none() {
            return Err(ImageError::BuildPreparation(format!(
                "imagem '{tag}' não foi encontrada após o build"
            )));
        }
        Ok(())
    }

    async fn fetch_by_hash(
        &self,
        conn: &mut PgConnection,
        environment_hash: &str,
    ) -> Result<Option<ImageRecord>, ImageError> {
        let sql = format!("SELECT {IMAGE_COLUMNS} FROM images WHERE environment_hash = $1");
        let row = sqlx::query(&sql)
            .bind(environment_hash)
            .fetch_optional(&mut *conn)
            .await?;
        row.as_ref()
            .map(row_to_image)
            .transpose()
            .map_err(Into::into)
    }

    async fn get_image_on(
        &self,
        conn: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<ImageRecord>, ImageError> {
        let sql = format!("SELECT {IMAGE_COLUMNS} FROM images WHERE id = $1");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
        row.as_ref()
            .map(row_to_image)
            .transpose()
            .map_err(Into::into)
    }

    pub async fn get_image(&self, id: Uuid) -> Result<Option<ImageRecord>, ImageError> {
        ensure_schema_compatible(&self.pool).await?;
        let sql = format!("SELECT {IMAGE_COLUMNS} FROM images WHERE id = $1");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref()
            .map(row_to_image)
            .transpose()
            .map_err(Into::into)
    }

    pub async fn list_images(&self) -> Result<Vec<ImageRecord>, ImageError> {
        ensure_schema_compatible(&self.pool).await?;
        let sql = format!("SELECT {IMAGE_COLUMNS} FROM images ORDER BY created_at, id");
        let rows = sqlx::query(&sql).fetch_all(&self.pool).await?;
        rows.iter()
            .map(row_to_image)
            .collect::<Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub async fn local_available(&self, image: &ImageRecord) -> Result<bool, DockerError> {
        Ok(self.docker.inspect_image(&image.image_tag).await?.is_some())
    }

    pub async fn associated_scripts(
        &self,
        image_id: Uuid,
    ) -> Result<Vec<ScriptAssociation>, ImageError> {
        let rows = sqlx::query(
            "SELECT DISTINCT s.id, s.name, s.current_version, s.enabled, (s.removed_at IS NOT NULL) AS removed \
             FROM scripts s JOIN script_versions v ON v.script_id = s.id \
             WHERE v.image_id = $1 ORDER BY s.name, s.id",
        )
        .bind(image_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok(ScriptAssociation {
                    id: row.try_get("id")?,
                    name: row.try_get("name")?,
                    current_version: row.try_get("current_version")?,
                    enabled: row.try_get("enabled")?,
                    removed: row.try_get("removed")?,
                })
            })
            .collect::<Result<Vec<_>, sqlx::Error>>()
            .map_err(Into::into)
    }

    /// Remove uma imagem somente se nenhuma versão de script ou execução a referenciar.
    /// A checagem e a remoção ocorrem sob lock da linha da imagem.
    pub async fn remove_unused_image(&self, id: Uuid) -> Result<(), ImageError> {
        ensure_schema_compatible(&self.pool).await?;
        let image = self.get_image(id).await?.ok_or(ImageError::NotFound(id))?;
        let lock_key = advisory_key_from_hash(&image.environment_hash, "scripts-env");

        let mut conn = self.pool.acquire().await?;
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(lock_key)
            .execute(&mut *conn)
            .await?;
        let result = self.remove_unused_image_locked(&mut conn, id).await;
        let unlock = sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock($1)")
            .bind(lock_key)
            .fetch_one(&mut *conn)
            .await;
        match unlock {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!("advisory lock de imagem não estava retido na remoção");
                let _ = conn.close().await;
            }
            Err(err) => {
                tracing::warn!(error = %err, "falha ao liberar advisory lock de imagem; descartando conexão");
                let _ = conn.close().await;
            }
        }
        result
    }

    async fn remove_unused_image_locked(
        &self,
        conn: &mut PgConnection,
        id: Uuid,
    ) -> Result<(), ImageError> {
        let mut tx = sqlx::Connection::begin(&mut *conn).await?;
        let sql = format!("SELECT {IMAGE_COLUMNS} FROM images WHERE id = $1 FOR UPDATE");
        let row = sqlx::query(&sql).bind(id).fetch_optional(&mut *tx).await?;
        let image = row
            .as_ref()
            .map(row_to_image)
            .transpose()?
            .ok_or(ImageError::NotFound(id))?;

        let references: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM script_versions WHERE image_id = $1) + \
                    (SELECT count(*) FROM executions WHERE image_id = $1)",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if references > 0 {
            return Err(ImageError::InUse { id, references });
        }

        if self.docker.inspect_image(&image.image_tag).await?.is_some() {
            self.docker.remove_image(&image.image_tag).await?;
        }
        sqlx::query("DELETE FROM images WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Remove imagens sem nenhuma referência. Imagens em uso são preservadas.
    pub async fn cleanup_unused_images(&self) -> Result<CleanupReport, ImageError> {
        ensure_schema_compatible(&self.pool).await?;
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT i.id FROM images i \
             WHERE NOT EXISTS (SELECT 1 FROM script_versions v WHERE v.image_id = i.id) \
               AND NOT EXISTS (SELECT 1 FROM executions e WHERE e.image_id = i.id) \
             ORDER BY i.created_at, i.id",
        )
        .fetch_all(&self.pool)
        .await?;

        let mut report = CleanupReport {
            removed: Vec::new(),
            skipped_in_use: 0,
        };
        for id in ids {
            match self.remove_unused_image(id).await {
                Ok(()) => report.removed.push(id),
                Err(ImageError::InUse { .. }) | Err(ImageError::NotFound(_)) => {
                    report.skipped_in_use += 1;
                }
                Err(err) => return Err(err),
            }
        }
        Ok(report)
    }
}

fn fixed_base_reference(base_image: &str, digest: &str) -> String {
    if base_image.contains('@') {
        base_image.to_string()
    } else {
        format!("{base_image}@{digest}")
    }
}

fn normalize_digest(value: &str) -> Option<String> {
    let value = value.trim();
    if value.starts_with("sha256:") && value.len() > "sha256:".len() {
        Some(value.to_string())
    } else {
        None
    }
}

fn write_context_file(path: &Path, bytes: &[u8]) -> Result<(), ImageError> {
    std::fs::write(path, bytes)
        .map_err(|e| ImageError::BuildPreparation(format!("{}: {e}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_is_deterministic() {
        let a = compute_environment_hash("python:3.13-slim", "sha256:abc", "six==1.17.0\n");
        let b = compute_environment_hash("python:3.13-slim", "sha256:abc", "six==1.17.0\n");
        assert_eq!(a, b);
        assert_eq!(a.len(), 64);
    }

    #[test]
    fn tag_uses_short_hash() {
        let hash = "a".repeat(64);
        assert_eq!(
            image_tag_for_hash(&hash),
            format!("scripts-env:{}", "a".repeat(24))
        );
    }
}
