mod common;

use std::time::Duration;

use scripts::database::{
    connect_url, ensure_schema_compatible, migration_status, run_migrations, run_migrator_locked,
    table_exists, try_advisory_lock, DatabaseError, MIGRATION_LOCK_KEY, MIGRATOR,
};
use sqlx::migrate::Migrator;
use sqlx::Row;

use common::{assert_success, cli, stdout, tempdir, write_text, TestDb};

#[tokio::test]
async fn applies_migrations_to_empty_database() {
    let db = TestDb::new().await;
    let before = migration_status(&db.pool, &MIGRATOR)
        .await
        .expect("status inicial");
    assert!(!before.migrations_table);
    assert!(!before.schema_info_table);
    assert_eq!(before.pending_versions, vec![1, 2]);
    assert!(matches!(
        ensure_schema_compatible(&db.pool).await,
        Err(DatabaseError::SchemaNotMigrated)
    ));

    run_migrations(&db.pool).await.expect("aplicar migrations");
    assert!(table_exists(&db.pool, "scripts").await.unwrap());
    assert!(table_exists(&db.pool, "script_versions").await.unwrap());
    assert!(table_exists(&db.pool, "images").await.unwrap());
    assert!(table_exists(&db.pool, "executions").await.unwrap());
    ensure_schema_compatible(&db.pool)
        .await
        .expect("schema compatível");

    let after = migration_status(&db.pool, &MIGRATOR)
        .await
        .expect("status final");
    assert!(after.migrations_table);
    assert!(after.schema_info_table);
    assert_eq!(after.current_schema_version, Some(2));
    assert_eq!(after.expected_schema_version, 2);
    assert_eq!(after.applied_versions, vec![1, 2]);
    assert!(after.pending_versions.is_empty());
    assert!(after.schema_compatible());
    db.cleanup().await;
}

#[tokio::test]
async fn repeated_migration_is_idempotent() {
    let db = TestDb::migrated().await;
    let count_before: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let checksum_before: Vec<u8> =
        sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations ORDER BY version")
            .fetch_one(&db.pool)
            .await
            .unwrap();

    run_migrations(&db.pool).await.expect("segunda execução");
    run_migrations(&db.pool).await.expect("terceira execução");

    let count_after: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let checksum_after: Vec<u8> =
        sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations ORDER BY version")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(count_before, count_after);
    assert_eq!(checksum_before, checksum_after);
    assert_eq!(count_after, 2);
    db.cleanup().await;
}

#[tokio::test]
async fn failed_migration_rolls_back_and_releases_advisory_lock() {
    let db = TestDb::new().await;
    let migrations_dir = tempdir();
    write_text(
        migrations_dir.path(),
        "0001_ok.sql",
        "CREATE TABLE migration_ok (id integer PRIMARY KEY); INSERT INTO migration_ok VALUES (1);",
    );
    write_text(
        migrations_dir.path(),
        "0002_bad.sql",
        "CREATE TABLE migration_partial (id integer PRIMARY KEY);\n\
         INSERT INTO tabela_que_nao_existe VALUES (1);",
    );
    let migrator = Migrator::new(migrations_dir.path())
        .await
        .expect("carregar migrations de teste");

    let err = run_migrator_locked(&db.pool, &migrator)
        .await
        .expect_err("migration com erro deve falhar");
    assert!(matches!(err, DatabaseError::Migration(_)));

    assert!(table_exists(&db.pool, "migration_ok").await.unwrap());
    assert!(!table_exists(&db.pool, "migration_partial").await.unwrap());
    let versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(versions, vec![1]);

    // O advisory lock precisa ter sido liberado mesmo com a falha. Como outros
    // testes do mesmo binário podem reter a chave global temporariamente (teste
    // de concorrência), tentamos adquiri-la até o lock alheio ser liberado.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut acquired = false;
    let mut conn = db.pool.acquire().await.unwrap();
    while std::time::Instant::now() < deadline {
        if try_advisory_lock(&mut conn, MIGRATION_LOCK_KEY)
            .await
            .unwrap()
        {
            acquired = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        acquired,
        "advisory lock ficou retido após falha de migration"
    );
    let unlocked: bool = sqlx::query_scalar("SELECT pg_advisory_unlock($1)")
        .bind(MIGRATION_LOCK_KEY)
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    assert!(unlocked);
    db.cleanup().await;
}

#[tokio::test]
async fn concurrent_migrations_are_safe() {
    let db = TestDb::new().await;
    let pool_a = connect_url(&db.url).await.expect("pool A");
    let pool_b = connect_url(&db.url).await.expect("pool B");

    let (result_a, result_b) = tokio::join!(run_migrations(&pool_a), run_migrations(&pool_b));
    result_a.expect("instância A");
    result_b.expect("instância B");

    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 2, "migrations não podem ser aplicadas duas vezes");
    let version: i32 = sqlx::query_scalar("SELECT schema_version FROM schema_info")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(version, 2);
    pool_a.close().await;
    pool_b.close().await;
    db.cleanup().await;
}

#[tokio::test]
async fn migration_waits_for_advisory_lock() {
    let db = TestDb::new().await;
    let mut lock_conn = db.pool.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(MIGRATION_LOCK_KEY)
        .execute(&mut *lock_conn)
        .await
        .unwrap();

    let migration_pool = connect_url(&db.url).await.expect("pool de migration");
    let mut handle = tokio::spawn(async move { run_migrations(&migration_pool).await });

    // Enquanto o lock está retido, a migration não pode terminar.
    let early = tokio::time::timeout(Duration::from_millis(300), &mut handle).await;
    assert!(
        early.is_err(),
        "migration deveria estar bloqueada pelo advisory lock"
    );

    let unlocked: bool = sqlx::query_scalar("SELECT pg_advisory_unlock($1)")
        .bind(MIGRATION_LOCK_KEY)
        .fetch_one(&mut *lock_conn)
        .await
        .unwrap();
    assert!(unlocked);

    let result = tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("migration deveria concluir após liberar o lock")
        .expect("task não deve entrar em pânico");
    result.expect("migration após liberar lock");
    assert!(migration_status(&db.pool, &MIGRATOR)
        .await
        .unwrap()
        .schema_compatible());
    db.cleanup().await;
}

#[tokio::test]
async fn detects_incompatible_schema() {
    let db = TestDb::migrated().await;

    sqlx::query("UPDATE schema_info SET schema_version = 999 WHERE singleton = true")
        .execute(&db.pool)
        .await
        .unwrap();
    let err = ensure_schema_compatible(&db.pool)
        .await
        .expect_err("schema futuro");
    match err {
        DatabaseError::SchemaIncompatible { found, expected } => {
            assert_eq!(found, 999);
            assert_eq!(expected, 2);
        }
        other => panic!("erro inesperado: {other}"),
    }
    let status = migration_status(&db.pool, &MIGRATOR).await.unwrap();
    assert!(!status.schema_compatible());
    assert_eq!(status.current_schema_version, Some(999));

    sqlx::query("UPDATE schema_info SET schema_version = 3 WHERE singleton = true")
        .execute(&db.pool)
        .await
        .unwrap();
    let err = ensure_schema_compatible(&db.pool)
        .await
        .expect_err("schema mais novo");
    assert!(matches!(
        err,
        DatabaseError::SchemaIncompatible {
            found: 3,
            expected: 2
        }
    ));
    db.cleanup().await;
}

#[tokio::test]
async fn missing_schema_info_is_not_migrated() {
    let db = TestDb::migrated().await;
    sqlx::query("DROP TABLE schema_info")
        .execute(&db.pool)
        .await
        .unwrap();
    let err = ensure_schema_compatible(&db.pool)
        .await
        .expect_err("sem schema_info");
    assert!(matches!(err, DatabaseError::SchemaNotMigrated));
    db.cleanup().await;
}

#[tokio::test]
async fn another_instance_uses_the_migrated_schema() {
    let db = TestDb::new().await;
    let pool_a = connect_url(&db.url).await.expect("instância A");
    let pool_b = connect_url(&db.url).await.expect("instância B");
    run_migrations(&pool_a)
        .await
        .expect("migrar pela instância A");

    ensure_schema_compatible(&pool_b)
        .await
        .expect("instância B deve aceitar o schema atualizado");
    let scripts = scripts::scripts::list_scripts(&pool_b, false)
        .await
        .expect("consultar scripts pela instância B");
    assert!(scripts.is_empty());
    let row = sqlx::query("SELECT schema_version FROM schema_info")
        .fetch_one(&pool_b)
        .await
        .unwrap();
    assert_eq!(row.get::<i32, _>("schema_version"), 2);
    pool_a.close().await;
    pool_b.close().await;
    db.cleanup().await;
}

#[tokio::test]
async fn cli_status_does_not_migrate_and_migrate_is_idempotent() {
    let db = TestDb::new().await;
    let dir = tempdir();

    let status = common::output(cli(&db, dir.path()).args(["db", "status"]));
    assert_success(&status);
    let text = stdout(&status);
    assert!(text.contains("PostgreSQL: conectado"), "{text}");
    assert!(text.contains("não migrado"), "{text}");
    assert!(text.contains("2 pendente"), "{text}");
    assert!(!table_exists(&db.pool, "scripts").await.unwrap());
    assert!(!table_exists(&db.pool, "_sqlx_migrations").await.unwrap());

    let first = common::output(cli(&db, dir.path()).args(["db", "migrate"]));
    assert_success(&first);
    assert!(
        stdout(&first).contains("Migrations aplicadas: 2"),
        "{}",
        stdout(&first)
    );

    let second = common::output(cli(&db, dir.path()).args(["db", "migrate"]));
    assert_success(&second);
    assert!(
        stdout(&second).contains("Migrations aplicadas: 0"),
        "{}",
        stdout(&second)
    );

    let status = common::output(cli(&db, dir.path()).args(["db", "status"]));
    assert_success(&status);
    let text = stdout(&status);
    assert!(
        text.contains("Schema: compatível (versão 2, esperada 2)"),
        "{text}"
    );
    assert!(!text.contains("senha"), "{text}");
    assert!(!text.contains("password"), "{text}");
    db.cleanup().await;
}
