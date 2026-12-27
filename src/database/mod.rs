use std::collections::HashSet;
use std::time::Duration;

use sqlx::migrate::{Migrate, MigrateError, Migrator};
use sqlx::postgres::{PgPoolOptions, PgRow};
use sqlx::{PgPool, Postgres, Row};
use thiserror::Error;

use crate::config::DatabaseConfig;

/// Versão de schema esperada por esta versão da CLI.
pub const CURRENT_SCHEMA_VERSION: i32 = 2;

/// Chave fixa do advisory lock de migrations. Compartilhada por todas as instalações.
pub const MIGRATION_LOCK_KEY: i64 = 0x5343_5249_5054_5301;

/// Migrations embutidas no binário.
pub static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

#[derive(Debug, Error)]
pub enum DatabaseError {
    #[error("falha de conexão com PostgreSQL: {0}")]
    Connection(String),
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
    #[error("migração falhou: {0}")]
    Migration(String),
    #[error("schema do banco não foi migrado; execute `scripts db migrate`")]
    SchemaNotMigrated,
    #[error(
        "schema incompatível: banco na versão {found}, esta CLI espera a versão {expected}; \
         atualize a CLI ou aplique as migrations compatíveis"
    )]
    SchemaIncompatible { found: i32, expected: i32 },
    #[error("migrations pendentes: {0:?}; execute `scripts db migrate`")]
    PendingMigrations(Vec<i64>),
}

impl From<MigrateError> for DatabaseError {
    fn from(value: MigrateError) -> Self {
        // A mensagem do sqlx não contém a connection string; ainda assim mantemos curta.
        Self::Migration(value.to_string())
    }
}

/// Cria um pool conectado. Não executa migrations.
pub async fn connect_pool(config: &DatabaseConfig) -> Result<PgPool, DatabaseError> {
    PgPoolOptions::new()
        .max_connections(10)
        .min_connections(0)
        .acquire_timeout(Duration::from_secs(5))
        .test_before_acquire(true)
        .connect(config.connection_string())
        .await
        .map_err(|e| DatabaseError::Connection(e.to_string()))
}

pub async fn connect_url(url: &str) -> Result<PgPool, DatabaseError> {
    PgPoolOptions::new()
        .max_connections(10)
        .acquire_timeout(Duration::from_secs(5))
        .test_before_acquire(true)
        .connect(url)
        .await
        .map_err(|e| DatabaseError::Connection(e.to_string()))
}

#[derive(Debug, Clone)]
pub struct ServerInfo {
    pub version: String,
    pub database: String,
    pub user: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationStatus {
    /// `_sqlx_migrations` existe?
    pub migrations_table: bool,
    /// `schema_info` existe?
    pub schema_info_table: bool,
    pub applied_versions: Vec<i64>,
    pub pending_versions: Vec<i64>,
    pub current_schema_version: Option<i32>,
    pub expected_schema_version: i32,
}

impl MigrationStatus {
    pub fn migrations_applied(&self) -> bool {
        self.migrations_table && self.pending_versions.is_empty()
    }

    pub fn schema_compatible(&self) -> bool {
        self.schema_info_table
            && self.current_schema_version == Some(self.expected_schema_version)
            && self.pending_versions.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct DatabaseStatus {
    pub server: ServerInfo,
    pub migrations: MigrationStatus,
}

pub async fn server_info(pool: &PgPool) -> Result<ServerInfo, DatabaseError> {
    let row = sqlx::query(
        "SELECT version() AS version, current_database() AS database, current_user AS user",
    )
    .fetch_one(pool)
    .await?;
    Ok(ServerInfo {
        version: row.try_get("version")?,
        database: row.try_get("database")?,
        user: row.try_get("user")?,
    })
}

pub async fn table_exists(pool: &PgPool, table: &str) -> Result<bool, DatabaseError> {
    let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(table)
        .fetch_one(pool)
        .await?;
    Ok(exists)
}

async fn migration_versions(pool: &PgPool) -> Result<Vec<i64>, DatabaseError> {
    if !table_exists(pool, "_sqlx_migrations").await? {
        return Ok(Vec::new());
    }
    let rows =
        sqlx::query("SELECT version FROM _sqlx_migrations WHERE success = true ORDER BY version")
            .fetch_all(pool)
            .await?;
    rows.into_iter()
        .map(|row| row.try_get::<i64, _>("version").map_err(Into::into))
        .collect()
}

async fn current_schema_version(pool: &PgPool) -> Result<Option<i32>, DatabaseError> {
    if !table_exists(pool, "schema_info").await? {
        return Ok(None);
    }
    let version: Option<i32> =
        sqlx::query_scalar("SELECT schema_version FROM schema_info WHERE singleton = true")
            .fetch_optional(pool)
            .await?;
    Ok(version)
}

/// Consulta o estado das migrations sem aplicá-las.
pub async fn migration_status(
    pool: &PgPool,
    migrator: &Migrator,
) -> Result<MigrationStatus, DatabaseError> {
    let migrations_table = table_exists(pool, "_sqlx_migrations").await?;
    let schema_info_table = table_exists(pool, "schema_info").await?;
    let applied_versions = migration_versions(pool).await?;
    let applied_set: HashSet<i64> = applied_versions.iter().copied().collect();
    let mut pending_versions: Vec<i64> = migrator
        .migrations
        .iter()
        .map(|m| m.version)
        .filter(|v| !applied_set.contains(v))
        .collect();
    pending_versions.sort_unstable();
    let current_schema_version = current_schema_version(pool).await?;

    Ok(MigrationStatus {
        migrations_table,
        schema_info_table,
        applied_versions,
        pending_versions,
        current_schema_version,
        expected_schema_version: CURRENT_SCHEMA_VERSION,
    })
}

pub async fn database_status(pool: &PgPool) -> Result<DatabaseStatus, DatabaseError> {
    let server = server_info(pool).await?;
    let migrations = migration_status(pool, &MIGRATOR).await?;
    Ok(DatabaseStatus { server, migrations })
}

/// Verifica se o schema é compatível com esta CLI. Deve ser chamada antes de
/// qualquer operação que dependa das tabelas da aplicação.
pub async fn ensure_schema_compatible(pool: &PgPool) -> Result<(), DatabaseError> {
    let status = migration_status(pool, &MIGRATOR).await?;
    if !status.schema_info_table || status.current_schema_version.is_none() {
        return Err(DatabaseError::SchemaNotMigrated);
    }
    let found = status.current_schema_version.unwrap_or_default();
    if found != CURRENT_SCHEMA_VERSION {
        return Err(DatabaseError::SchemaIncompatible {
            found,
            expected: CURRENT_SCHEMA_VERSION,
        });
    }
    if !status.pending_versions.is_empty() {
        return Err(DatabaseError::PendingMigrations(status.pending_versions));
    }
    if !status.migrations_table {
        return Err(DatabaseError::SchemaNotMigrated);
    }
    Ok(())
}

/// Executa migrations usando a sessão dedicada `conn`, com um advisory lock
/// explícito da aplicação. O lock é sempre liberado, inclusive em falhas.
/// O locking interno do sqlx é desativado para não haver locks aninhados.
pub async fn run_migrator_locked(pool: &PgPool, migrator: &Migrator) -> Result<(), DatabaseError> {
    let mut conn = pool.acquire().await?;

    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(MIGRATION_LOCK_KEY)
        .execute(&mut *conn)
        .await?;

    let result: Result<(), DatabaseError> = async {
        let unlocked = Migrator {
            migrations: migrator.migrations.clone(),
            ignore_missing: migrator.ignore_missing,
            locking: false,
            no_tx: migrator.no_tx,
        };
        unlocked
            .run_direct(&mut *conn)
            .await
            .map_err(DatabaseError::from)
    }
    .await;

    // Uma migration que falhou pode ter deixado a transação em estado abortado.
    // O ROLLBACK garante que o comando de unlock volte a ser aceito na sessão.
    if result.is_err() {
        let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
    }

    let unlock = sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock($1)")
        .bind(MIGRATION_LOCK_KEY)
        .fetch_one(&mut *conn)
        .await;

    match unlock {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!("advisory lock de migration não estava mais retido pela sessão");
            close_connection(conn).await;
            if result.is_ok() {
                return Err(DatabaseError::Migration(
                    "advisory lock de migration não estava retido".to_string(),
                ));
            }
        }
        Err(err) => {
            tracing::warn!(error = %err, "falha ao liberar advisory lock; fechando a conexão");
            close_connection(conn).await;
            if result.is_ok() {
                return Err(DatabaseError::Migration(format!(
                    "falha ao liberar advisory lock: {err}"
                )));
            }
        }
    }

    result
}

async fn close_connection(conn: sqlx::pool::PoolConnection<Postgres>) {
    let _ = conn.close().await;
}

/// Aplica as migrations embutidas, de forma explícita e segura para concorrência.
pub async fn run_migrations(pool: &PgPool) -> Result<(), DatabaseError> {
    run_migrator_locked(pool, &MIGRATOR).await
}

/// Sempre libera explicitamente um advisory lock de sessão; usado pelo serviço de imagens.
pub async fn advisory_unlock(conn: &mut sqlx::PgConnection, key: i64) {
    let unlocked = sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock($1)")
        .bind(key)
        .fetch_one(&mut *conn)
        .await;
    match unlocked {
        Ok(true) => {}
        Ok(false) => tracing::warn!(lock_key = key, "advisory lock não estava retido"),
        Err(err) => tracing::warn!(lock_key = key, error = %err, "falha ao liberar advisory lock"),
    }
}

/// Executa um comando que usa `conn` e garante `pg_advisory_unlock` no final.
pub async fn with_advisory_lock<T, E, F, Fut>(pool: &PgPool, key: i64, operation: F) -> Result<T, E>
where
    F: FnOnce(&mut sqlx::PgConnection) -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
    E: From<sqlx::Error>,
{
    let mut conn = pool.acquire().await.map_err(E::from)?;
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(key)
        .execute(&mut *conn)
        .await
        .map_err(E::from)?;

    let result = operation(&mut conn).await;
    let unlock = sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock($1)")
        .bind(key)
        .fetch_one(&mut *conn)
        .await;
    match unlock {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!(
                lock_key = key,
                "advisory lock não estava retido ao final da operação"
            );
            let _ = conn.close().await;
        }
        Err(err) => {
            tracing::warn!(lock_key = key, error = %err, "falha ao liberar advisory lock; conexão será descartada");
            let _ = conn.close().await;
        }
    }
    result
}

/// Extrai o advisory lock de uma chave de 64 bits a partir de um hash hexadecimal.
pub fn advisory_key_from_hash(hash: &str, domain: &str) -> i64 {
    let mut input = Vec::with_capacity(domain.len() + hash.len() + 1);
    input.extend_from_slice(domain.as_bytes());
    input.push(0);
    input.extend_from_slice(hash.as_bytes());
    let digest = crate::common::sha256_hex(input);
    let first = u64::from_str_radix(&digest[..16], 16).unwrap_or(0);
    first as i64
}

/// Helper para testes: verifica se a sessão atual conseguiria obter o lock sem esperar.
pub async fn try_advisory_lock(
    conn: &mut sqlx::PgConnection,
    key: i64,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(key)
        .fetch_one(&mut *conn)
        .await
}

#[allow(dead_code)]
fn _assert_migrate_trait_available<T: Migrate + Send>() {}

#[allow(dead_code)]
fn _row_type_hint(_: &PgRow) {}
