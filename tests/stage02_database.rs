mod common;

use std::collections::HashMap;
use std::time::Duration;

use scripts::config::{
    ByteSize, Config, ConfigError, DatabaseConfig, ENV_DATABASE_URL, ENV_DEFAULT_PYTHON_IMAGE,
    ENV_DOCKER_CPUS, ENV_DOCKER_MEMORY, ENV_DOCKER_PIDS_LIMIT, ENV_EXECUTION_TIMEOUT,
    ENV_MAX_OUTPUT_SIZE, ENV_MAX_PAYLOAD_SIZE,
};
use scripts::database::{
    connect_pool, database_status, migration_status, server_info, table_exists, MIGRATOR,
};

use common::TestDb;

fn lookup_with(entries: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<String, String> = entries
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |name| map.get(name).cloned()
}

#[test]
fn parses_connection_strings() {
    let db = DatabaseConfig::parse("postgresql://alice:p%40ss@db.example.com:6432/scripts_db")
        .expect("URL válida");
    assert_eq!(db.host, "db.example.com");
    assert_eq!(db.port, 6432);
    assert_eq!(db.database, "scripts_db");
    assert_eq!(db.username, "alice");
    assert!(db
        .redacted()
        .contains("alice:***@db.example.com:6432/scripts_db"));
    assert!(!db.redacted().contains("p%40ss"));

    let default_port = DatabaseConfig::parse("postgres://bob@localhost/app").expect("porta padrão");
    assert_eq!(default_port.port, 5432);
    assert!(!default_port.redacted().contains(":***@"));
}

#[test]
fn rejects_invalid_connection_strings() {
    for raw in [
        "",
        "   ",
        "mysql://user:pass@localhost/db",
        "postgresql://localhost/db",
        "postgresql://user:pass@/db",
        "postgresql://user:pass@localhost:70000/db",
        "postgresql://user:pass@localhost",
        "postgresql://user:pass@localhost/",
        "not a url",
        "postgresql://user@localhost/db?password=leak",
    ] {
        let result = DatabaseConfig::parse(raw);
        assert!(result.is_err(), "URL deveria ser inválida: {raw:?}");
    }
}

#[test]
fn optional_settings_use_defaults_and_invalid_values_fail() {
    let defaults = Config::from_lookup(lookup_with(&[(
        ENV_DATABASE_URL,
        "postgres://u:p@localhost/db",
    )]))
    .expect("defaults");
    assert_eq!(defaults.default_python_image, "python:3.13-slim");
    assert_eq!(defaults.docker_memory.docker_arg(), "128m");
    assert_eq!(defaults.docker_cpus, 0.5);
    assert_eq!(defaults.docker_pids_limit, 32);
    assert_eq!(defaults.execution_timeout_secs, 60);
    assert_eq!(defaults.max_payload_size, 1_048_576);
    assert_eq!(defaults.max_output_size, 1_048_576);

    for (name, value) in [
        (ENV_DEFAULT_PYTHON_IMAGE, "python 3.13"),
        (ENV_DEFAULT_PYTHON_IMAGE, "-malicioso"),
        (ENV_DOCKER_MEMORY, "banana"),
        (ENV_DOCKER_MEMORY, "0"),
        (ENV_DOCKER_MEMORY, "-1m"),
        (ENV_DOCKER_MEMORY, "1m"),
        (ENV_DOCKER_CPUS, "0"),
        (ENV_DOCKER_CPUS, "-0.5"),
        (ENV_DOCKER_CPUS, "NaN"),
        (ENV_DOCKER_CPUS, "abc"),
        (ENV_DOCKER_PIDS_LIMIT, "0"),
        (ENV_DOCKER_PIDS_LIMIT, "-3"),
        (ENV_DOCKER_PIDS_LIMIT, "1.5"),
        (ENV_EXECUTION_TIMEOUT, "0"),
        (ENV_EXECUTION_TIMEOUT, "999999"),
        (ENV_MAX_PAYLOAD_SIZE, "0"),
        (ENV_MAX_OUTPUT_SIZE, "abc"),
    ] {
        let env = lookup_with(&[
            (ENV_DATABASE_URL, "postgres://u:p@localhost/db"),
            (name, value),
        ]);
        let result = Config::from_lookup(env);
        assert!(
            matches!(result, Err(ConfigError::Invalid { .. })),
            "{name}={value} deveria falhar, obtido: {result:?}"
        );
    }

    assert!(ByteSize::parse("6m", ENV_DOCKER_MEMORY).is_ok());
    assert!(ByteSize::parse("1g", ENV_DOCKER_MEMORY).is_ok());
    assert!(ByteSize::parse("67108864", ENV_DOCKER_MEMORY).is_ok());
}

#[tokio::test]
async fn connects_successfully_and_reports_server_info() {
    let db = TestDb::new().await;
    let config = db.config();
    let pool = connect_pool(&config.database).await.expect("conectar");
    let info = server_info(&pool).await.expect("informações do servidor");
    assert!(info.version.contains("PostgreSQL"));
    assert_eq!(info.user, "scripts");
    assert_eq!(info.database, "scripts_test");
    let status = database_status(&pool).await.expect("status");
    assert_eq!(status.server.database, "scripts_test");
    pool.close().await;
    db.cleanup().await;
}

#[tokio::test]
async fn reports_connection_failure_without_starting_migrations() {
    let db = TestDb::new().await;
    let bad = DatabaseConfig::parse("postgresql://scripts:wrong@127.0.0.1:1/scripts_test").unwrap();
    let err = connect_pool(&bad)
        .await
        .expect_err("porta fechada deve falhar");
    assert!(matches!(
        err,
        scripts::database::DatabaseError::Connection(_)
    ));
    assert!(!table_exists(&db.pool, "scripts").await.unwrap());
    db.cleanup().await;
}

#[tokio::test]
async fn does_not_run_migrations_automatically() {
    let db = TestDb::new().await;
    let config = db.config();
    let pool = connect_pool(&config.database).await.expect("conectar");
    // Conectar, consultar servidor e status não pode criar schema.
    let _ = server_info(&pool).await.expect("servidor");
    let status = migration_status(&pool, &MIGRATOR).await.expect("status");
    assert!(!status.migrations_table);
    assert!(!status.schema_info_table);
    assert_eq!(status.pending_versions, vec![1, 2]);
    assert!(!table_exists(&pool, "_sqlx_migrations").await.unwrap());
    assert!(!table_exists(&pool, "scripts").await.unwrap());
    pool.close().await;
    db.cleanup().await;
}

#[tokio::test]
async fn pool_recovers_after_temporary_connection_loss() {
    let db = TestDb::new().await;
    // Uma única conexão no pool para saber exatamente qual backend será terminado.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .test_before_acquire(true)
        .connect(&db.url)
        .await
        .expect("conectar pool de recuperação");
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&pool)
        .await
        .expect("pid do backend");
    let terminated: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1)")
        .bind(pid)
        .fetch_one(&db.admin_pool)
        .await
        .expect("terminar backend");
    assert!(terminated, "backend deveria ter sido terminado");
    // Pequena espera para o servidor encerrar a sessão.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let value: i32 = sqlx::query_scalar("SELECT 42")
        .fetch_one(&pool)
        .await
        .expect("pool deve reconectar após indisponibilidade temporária");
    assert_eq!(value, 42);
    pool.close().await;
    db.cleanup().await;
}
