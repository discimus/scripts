use std::path::Path;

use chrono::{DateTime, Utc};
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Row};
use thiserror::Error;
use uuid::Uuid;

use crate::database::{ensure_schema_compatible, DatabaseError};
use crate::images::{requirements_hash, ImageError, ImageService};

#[derive(Debug, Error)]
pub enum ScriptError {
    #[error(transparent)]
    Database(#[from] DatabaseError),
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
    #[error(transparent)]
    Image(#[from] ImageError),
    #[error("script não encontrado: {0}")]
    NotFound(Uuid),
    #[error("versão {version} não encontrada para o script {script_id}")]
    VersionNotFound { script_id: Uuid, version: i32 },
    #[error("entrada inválida: {0}")]
    InvalidInput(String),
    #[error("já existe um script ativo com o nome '{0}'")]
    NameAlreadyExists(String),
    #[error(
        "conflito de concorrência no script {id}: versão de bloqueio esperada {expected}, atual {actual}"
    )]
    Conflict {
        id: Uuid,
        expected: i64,
        actual: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Script {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub enabled: bool,
    /// Permissão administrativa para usar a rede de egresso quando o modo
    /// global for `egress`. Padrão: false.
    pub network_enabled: bool,
    pub current_version: i32,
    pub lock_version: i64,
    pub removed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Script {
    pub fn is_removed(&self) -> bool {
        self.removed_at.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptVersion {
    pub id: Uuid,
    pub script_id: Uuid,
    pub version: i32,
    pub content: String,
    pub requirements_content: String,
    pub requirements_hash: String,
    pub image_id: Uuid,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptDetails {
    pub script: Script,
    pub version: ScriptVersion,
}

#[derive(Debug, Clone)]
pub struct NewScript {
    pub name: String,
    pub description: Option<String>,
    pub content: String,
    pub requirements_content: String,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateScript {
    pub content: Option<String>,
    pub requirements_content: Option<String>,
    pub expected_lock_version: Option<i64>,
}

const SCRIPT_COLUMNS: &str = "id, name, description, enabled, network_enabled, current_version, lock_version, removed_at, created_at, updated_at";
const VERSION_COLUMNS: &str =
    "id, script_id, version, content, requirements_content, requirements_hash, image_id, created_at";

fn row_to_script(row: &PgRow) -> Result<Script, sqlx::Error> {
    Ok(Script {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        enabled: row.try_get("enabled")?,
        network_enabled: row.try_get("network_enabled")?,
        current_version: row.try_get("current_version")?,
        lock_version: row.try_get("lock_version")?,
        removed_at: row.try_get("removed_at")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn row_to_version(row: &PgRow) -> Result<ScriptVersion, sqlx::Error> {
    Ok(ScriptVersion {
        id: row.try_get("id")?,
        script_id: row.try_get("script_id")?,
        version: row.try_get("version")?,
        content: row.try_get("content")?,
        requirements_content: row.try_get("requirements_content")?,
        requirements_hash: row.try_get("requirements_hash")?,
        image_id: row.try_get("image_id")?,
        created_at: row.try_get("created_at")?,
    })
}

/// Nome padrão: nome do arquivo sem a extensão. Retorna erro para nomes vazios.
pub fn derive_script_name(path: &Path) -> Result<String, ScriptError> {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().trim().to_string())
        .unwrap_or_default();
    if stem.is_empty() {
        return Err(ScriptError::InvalidInput(
            "não foi possível derivar o nome do script a partir do arquivo; use --name".to_string(),
        ));
    }
    Ok(stem)
}

pub fn validate_script_content(content: &str) -> Result<(), ScriptError> {
    if content.trim().is_empty() {
        return Err(ScriptError::InvalidInput(
            "o conteúdo do script está vazio".to_string(),
        ));
    }
    if content.contains('\0') {
        return Err(ScriptError::InvalidInput(
            "o conteúdo do script contém byte NUL".to_string(),
        ));
    }
    Ok(())
}

pub fn validate_requirements(requirements: &str) -> Result<(), ScriptError> {
    if requirements.contains('\0') {
        return Err(ScriptError::InvalidInput(
            "o arquivo de requirements contém byte NUL".to_string(),
        ));
    }
    Ok(())
}

fn validate_name(name: &str) -> Result<String, ScriptError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(ScriptError::InvalidInput(
            "o nome do script não pode ser vazio".to_string(),
        ));
    }
    if trimmed.chars().count() > 200 {
        return Err(ScriptError::InvalidInput(
            "o nome do script deve ter no máximo 200 caracteres".to_string(),
        ));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(ScriptError::InvalidInput(
            "o nome do script não pode conter caracteres de controle".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

fn normalize_description(description: Option<String>) -> Option<String> {
    description.and_then(|d| {
        let trimmed = d.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn map_unique_violation(err: sqlx::Error, name: &str) -> ScriptError {
    if let Some(db_err) = err.as_database_error() {
        if db_err.code().as_deref() == Some("23505") {
            return ScriptError::NameAlreadyExists(name.to_string());
        }
    }
    ScriptError::Sqlx(err)
}

pub async fn fetch_script(pool: &PgPool, id: Uuid) -> Result<Option<Script>, ScriptError> {
    let sql = format!("SELECT {SCRIPT_COLUMNS} FROM scripts WHERE id = $1");
    let row = sqlx::query(&sql).bind(id).fetch_optional(pool).await?;
    row.as_ref()
        .map(row_to_script)
        .transpose()
        .map_err(Into::into)
}

pub async fn fetch_script_version(
    pool: &PgPool,
    script_id: Uuid,
    version: i32,
) -> Result<Option<ScriptVersion>, ScriptError> {
    let sql = format!(
        "SELECT {VERSION_COLUMNS} FROM script_versions WHERE script_id = $1 AND version = $2"
    );
    let row = sqlx::query(&sql)
        .bind(script_id)
        .bind(version)
        .fetch_optional(pool)
        .await?;
    row.as_ref()
        .map(row_to_version)
        .transpose()
        .map_err(Into::into)
}

/// Lista scripts. Por padrão apenas os logicamente ativos.
pub async fn list_scripts(
    pool: &PgPool,
    include_removed: bool,
) -> Result<Vec<Script>, ScriptError> {
    ensure_schema_compatible(pool).await?;
    let sql = if include_removed {
        format!("SELECT {SCRIPT_COLUMNS} FROM scripts ORDER BY created_at, id")
    } else {
        format!(
            "SELECT {SCRIPT_COLUMNS} FROM scripts WHERE removed_at IS NULL ORDER BY created_at, id"
        )
    };
    let rows = sqlx::query(&sql).fetch_all(pool).await?;
    rows.iter()
        .map(row_to_script)
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
}

pub async fn get_script_details(
    pool: &PgPool,
    id: Uuid,
    version: Option<i32>,
) -> Result<ScriptDetails, ScriptError> {
    ensure_schema_compatible(pool).await?;
    let script = fetch_script(pool, id)
        .await?
        .ok_or(ScriptError::NotFound(id))?;
    let version_number = version.unwrap_or(script.current_version);
    let version = fetch_script_version(pool, id, version_number)
        .await?
        .ok_or(ScriptError::VersionNotFound {
            script_id: id,
            version: version_number,
        })?;
    Ok(ScriptDetails { script, version })
}

/// Cadastra o script e sua primeira versão. O ambiente Docker é preparado antes
/// da transação; se o build falhar, nenhum script é criado.
pub async fn add_script(
    pool: &PgPool,
    images: &ImageService,
    input: NewScript,
) -> Result<ScriptDetails, ScriptError> {
    ensure_schema_compatible(pool).await?;
    let name = validate_name(&input.name)?;
    let description = normalize_description(input.description);
    validate_script_content(&input.content)?;
    validate_requirements(&input.requirements_content)?;

    let duplicate: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM scripts WHERE lower(name) = lower($1) AND removed_at IS NULL)",
    )
    .bind(&name)
    .fetch_one(pool)
    .await?;
    if duplicate {
        return Err(ScriptError::NameAlreadyExists(name));
    }

    let image = images
        .ensure_for_default_base(&input.requirements_content)
        .await?;

    let script_id = Uuid::new_v4();
    let version_id = Uuid::new_v4();
    let mut tx = pool.begin().await?;

    // Impede que uma limpeza concorrente remova a imagem enquanto criamos a versão.
    let image_locked: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM images WHERE id = $1 FOR KEY SHARE")
            .bind(image.id)
            .fetch_optional(&mut *tx)
            .await?;
    if image_locked.is_none() {
        return Err(ScriptError::Image(ImageError::NotFound(image.id)));
    }

    let insert_script = sqlx::query(
        "INSERT INTO scripts (id, name, description, enabled, current_version, lock_version) \
         VALUES ($1, $2, $3, true, 1, 0)",
    )
    .bind(script_id)
    .bind(&name)
    .bind(description.as_deref())
    .execute(&mut *tx)
    .await;
    if let Err(err) = insert_script {
        return Err(map_unique_violation(err, &name));
    }

    sqlx::query(
        "INSERT INTO script_versions \
         (id, script_id, version, content, requirements_content, requirements_hash, image_id) \
         VALUES ($1, $2, 1, $3, $4, $5, $6)",
    )
    .bind(version_id)
    .bind(script_id)
    .bind(&input.content)
    .bind(&input.requirements_content)
    .bind(requirements_hash(&input.requirements_content))
    .bind(image.id)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    load_details(pool, script_id, 1).await
}

async fn load_details(
    pool: &PgPool,
    script_id: Uuid,
    version: i32,
) -> Result<ScriptDetails, ScriptError> {
    let script = fetch_script(pool, script_id)
        .await?
        .ok_or(ScriptError::NotFound(script_id))?;
    let version = fetch_script_version(pool, script_id, version)
        .await?
        .ok_or(ScriptError::VersionNotFound { script_id, version })?;
    Ok(ScriptDetails { script, version })
}

/// Atualiza código e/ou requirements criando uma nova versão imutável.
/// Conflitos de lock otimista nunca são sobrescritos silenciosamente.
pub async fn update_script(
    pool: &PgPool,
    images: &ImageService,
    id: Uuid,
    update: UpdateScript,
) -> Result<ScriptDetails, ScriptError> {
    ensure_schema_compatible(pool).await?;
    if update.content.is_none() && update.requirements_content.is_none() {
        return Err(ScriptError::InvalidInput(
            "informe um novo arquivo de script e/ou --requirements".to_string(),
        ));
    }

    let script = fetch_script(pool, id)
        .await?
        .ok_or(ScriptError::NotFound(id))?;
    if script.is_removed() {
        return Err(ScriptError::NotFound(id));
    }
    if let Some(expected) = update.expected_lock_version {
        if expected != script.lock_version {
            return Err(ScriptError::Conflict {
                id,
                expected,
                actual: script.lock_version,
            });
        }
    }
    let current = fetch_script_version(pool, id, script.current_version)
        .await?
        .ok_or(ScriptError::VersionNotFound {
            script_id: id,
            version: script.current_version,
        })?;

    let new_content = update.content.unwrap_or_else(|| current.content.clone());
    let requirements_changed = update.requirements_content.is_some();
    let new_requirements = update
        .requirements_content
        .unwrap_or_else(|| current.requirements_content.clone());
    validate_script_content(&new_content)?;
    validate_requirements(&new_requirements)?;

    // Só prepara um novo ambiente quando as dependências foram atualizadas.
    // Atualizações apenas de código preservam a imagem já associada à versão.
    let new_image_id = if requirements_changed {
        images.ensure_for_default_base(&new_requirements).await?.id
    } else {
        current.image_id
    };

    let mut tx = pool.begin().await?;
    let image_locked: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM images WHERE id = $1 FOR KEY SHARE")
            .bind(new_image_id)
            .fetch_optional(&mut *tx)
            .await?;
    if image_locked.is_none() {
        return Err(ScriptError::Image(ImageError::NotFound(new_image_id)));
    }

    let updated = sqlx::query(
        "UPDATE scripts \
         SET current_version = current_version + 1, lock_version = lock_version + 1, updated_at = now() \
         WHERE id = $1 AND lock_version = $2 AND removed_at IS NULL \
         RETURNING current_version",
    )
    .bind(id)
    .bind(script.lock_version)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(row) = updated else {
        drop(tx);
        let latest = fetch_script(pool, id)
            .await?
            .ok_or(ScriptError::NotFound(id))?;
        if latest.is_removed() {
            return Err(ScriptError::NotFound(id));
        }
        return Err(ScriptError::Conflict {
            id,
            expected: script.lock_version,
            actual: latest.lock_version,
        });
    };
    let new_version: i32 = row.try_get("current_version")?;

    sqlx::query(
        "INSERT INTO script_versions \
         (id, script_id, version, content, requirements_content, requirements_hash, image_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(Uuid::new_v4())
    .bind(id)
    .bind(new_version)
    .bind(&new_content)
    .bind(&new_requirements)
    .bind(requirements_hash(&new_requirements))
    .bind(new_image_id)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    load_details(pool, id, new_version).await
}

/// Ativa ou desabilita um script de forma idempotente e com lock otimista.
pub async fn set_script_enabled(
    pool: &PgPool,
    id: Uuid,
    enabled: bool,
    expected_lock_version: Option<i64>,
) -> Result<Script, ScriptError> {
    ensure_schema_compatible(pool).await?;
    let script = fetch_script(pool, id)
        .await?
        .ok_or(ScriptError::NotFound(id))?;
    if script.is_removed() {
        return Err(ScriptError::NotFound(id));
    }
    if let Some(expected) = expected_lock_version {
        if expected != script.lock_version {
            return Err(ScriptError::Conflict {
                id,
                expected,
                actual: script.lock_version,
            });
        }
    }
    if script.enabled == enabled {
        return Ok(script);
    }

    let sql = format!(
        "UPDATE scripts SET enabled = $2, lock_version = lock_version + 1, updated_at = now() \
         WHERE id = $1 AND lock_version = $3 AND removed_at IS NULL RETURNING {SCRIPT_COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(id)
        .bind(enabled)
        .bind(script.lock_version)
        .fetch_optional(pool)
        .await?;
    match row {
        Some(row) => row_to_script(&row).map_err(Into::into),
        None => {
            let latest = fetch_script(pool, id)
                .await?
                .ok_or(ScriptError::NotFound(id))?;
            if latest.is_removed() {
                return Err(ScriptError::NotFound(id));
            }
            Err(ScriptError::Conflict {
                id,
                expected: script.lock_version,
                actual: latest.lock_version,
            })
        }
    }
}

/// Concede ou revoga a permissão administrativa de rede do script.
/// Idempotente, com lock otimista; nunca é controlada por payload ou script.
pub async fn set_script_network_enabled(
    pool: &PgPool,
    id: Uuid,
    network_enabled: bool,
    expected_lock_version: Option<i64>,
) -> Result<Script, ScriptError> {
    ensure_schema_compatible(pool).await?;
    let script = fetch_script(pool, id)
        .await?
        .ok_or(ScriptError::NotFound(id))?;
    if script.is_removed() {
        return Err(ScriptError::NotFound(id));
    }
    if let Some(expected) = expected_lock_version {
        if expected != script.lock_version {
            return Err(ScriptError::Conflict {
                id,
                expected,
                actual: script.lock_version,
            });
        }
    }
    if script.network_enabled == network_enabled {
        return Ok(script);
    }

    let sql = format!(
        "UPDATE scripts SET network_enabled = $2, lock_version = lock_version + 1, updated_at = now() \
         WHERE id = $1 AND lock_version = $3 AND removed_at IS NULL RETURNING {SCRIPT_COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(id)
        .bind(network_enabled)
        .bind(script.lock_version)
        .fetch_optional(pool)
        .await?;
    match row {
        Some(row) => row_to_script(&row).map_err(Into::into),
        None => {
            let latest = fetch_script(pool, id)
                .await?
                .ok_or(ScriptError::NotFound(id))?;
            if latest.is_removed() {
                return Err(ScriptError::NotFound(id));
            }
            Err(ScriptError::Conflict {
                id,
                expected: script.lock_version,
                actual: latest.lock_version,
            })
        }
    }
}

/// Remoção lógica: preserva versões, imagens e histórico de execuções.
/// Chamadas repetidas são idempotentes.
pub async fn remove_script(
    pool: &PgPool,
    id: Uuid,
    expected_lock_version: Option<i64>,
) -> Result<Script, ScriptError> {
    ensure_schema_compatible(pool).await?;
    let script = fetch_script(pool, id)
        .await?
        .ok_or(ScriptError::NotFound(id))?;
    if let Some(expected) = expected_lock_version {
        if expected != script.lock_version {
            return Err(ScriptError::Conflict {
                id,
                expected,
                actual: script.lock_version,
            });
        }
    }
    if script.is_removed() {
        return Ok(script);
    }

    let sql = format!(
        "UPDATE scripts SET removed_at = now(), enabled = false, lock_version = lock_version + 1, \
         updated_at = now() WHERE id = $1 AND lock_version = $2 AND removed_at IS NULL \
         RETURNING {SCRIPT_COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(id)
        .bind(script.lock_version)
        .fetch_optional(pool)
        .await?;
    match row {
        Some(row) => row_to_script(&row).map_err(Into::into),
        None => {
            let latest = fetch_script(pool, id)
                .await?
                .ok_or(ScriptError::NotFound(id))?;
            if latest.is_removed() {
                return Ok(latest);
            }
            Err(ScriptError::Conflict {
                id,
                expected: script.lock_version,
                actual: latest.lock_version,
            })
        }
    }
}
