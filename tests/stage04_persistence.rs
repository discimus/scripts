mod common;

use scripts::common::docker::DockerClient;
use scripts::execution::{get_execution, ExecutionStatus};
use scripts::images::{ImageService, ImageStatus};
use scripts::scripts::{
    add_script, fetch_script, fetch_script_version, get_script_details, list_scripts,
    remove_script, update_script, NewScript, ScriptError, UpdateScript,
};
use sqlx::Row;
use uuid::Uuid;

use common::{with_limits, TestDb};

fn services(db: &TestDb) -> (ImageService, scripts::config::Config) {
    let config = db.config();
    let docker = DockerClient::new().expect("cliente Docker");
    (ImageService::new(db.pool.clone(), docker, &config), config)
}

async fn add_sample(
    db: &TestDb,
    images: &ImageService,
    name: &str,
) -> scripts::scripts::ScriptDetails {
    add_script(
        &db.pool,
        images,
        NewScript {
            name: name.to_string(),
            description: Some("descrição de teste".to_string()),
            content: "print('versao 1')\n".to_string(),
            requirements_content: String::new(),
        },
    )
    .await
    .expect("cadastrar script de teste")
}

fn db_code(err: &sqlx::Error) -> Option<String> {
    err.as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned())
}

#[tokio::test]
async fn persists_scripts_and_immutable_versions() {
    let db = TestDb::migrated().await;
    let (images, _) = services(&db);
    let details = add_sample(&db, &images, "persistente").await;

    let stored = fetch_script(&db.pool, details.script.id)
        .await
        .unwrap()
        .expect("script persistido");
    assert_eq!(stored.name, "persistente");
    assert_eq!(stored.description.as_deref(), Some("descrição de teste"));
    assert!(stored.enabled);
    assert_eq!(stored.current_version, 1);
    assert_eq!(stored.lock_version, 0);
    assert!(stored.removed_at.is_none());

    let v1 = fetch_script_version(&db.pool, stored.id, 1)
        .await
        .unwrap()
        .expect("versão 1");
    assert_eq!(v1.content, "print('versao 1')\n");
    assert_eq!(v1.requirements_content, "");
    assert_eq!(v1.image_id, details.version.image_id);
    assert_eq!(v1.requirements_hash.len(), 64);

    let updated = update_script(
        &db.pool,
        &images,
        stored.id,
        UpdateScript {
            content: Some("print('versao 2')\n".to_string()),
            ..Default::default()
        },
    )
    .await
    .expect("atualizar código");
    assert_eq!(updated.script.current_version, 2);
    assert_eq!(updated.version.version, 2);
    assert_eq!(updated.version.content, "print('versao 2')\n");
    assert_eq!(updated.version.image_id, v1.image_id);
    assert_eq!(updated.script.lock_version, 1);

    let old = get_script_details(&db.pool, stored.id, Some(1))
        .await
        .expect("versão antiga continua disponível");
    assert_eq!(old.version.content, "print('versao 1')\n");
    assert_eq!(old.script.current_version, 2);
    db.cleanup().await;
}

#[tokio::test]
async fn enforces_referential_integrity() {
    let db = TestDb::migrated().await;
    let (images, _) = services(&db);
    let details = add_sample(&db, &images, "integridade").await;
    let script_id = details.script.id;
    let image_id = details.version.image_id;

    // Versão com script inexistente.
    let err = sqlx::query(
        "INSERT INTO script_versions (id, script_id, version, content, requirements_content, requirements_hash, image_id) \
         VALUES ($1, $2, 1, 'x', '', $3, $4)",
    )
    .bind(Uuid::new_v4())
    .bind(Uuid::new_v4())
    .bind("a".repeat(64))
    .bind(image_id)
    .execute(&db.pool)
    .await
    .expect_err("FK de script deve falhar");
    assert_eq!(db_code(&err).as_deref(), Some("23503"));

    // Versão com imagem inexistente.
    let err = sqlx::query(
        "INSERT INTO script_versions (id, script_id, version, content, requirements_content, requirements_hash, image_id) \
         VALUES ($1, $2, 99, 'x', '', $3, $4)",
    )
    .bind(Uuid::new_v4())
    .bind(script_id)
    .bind("a".repeat(64))
    .bind(Uuid::new_v4())
    .execute(&db.pool)
    .await
    .expect_err("FK de imagem deve falhar");
    assert_eq!(db_code(&err).as_deref(), Some("23503"));

    // Execução com versão inexistente.
    let err = sqlx::query(
        "INSERT INTO executions (id, script_id, script_version, image_id, payload, status) \
         VALUES ($1, $2, 99, $3, '{}'::jsonb, 'pending')",
    )
    .bind(Uuid::new_v4())
    .bind(script_id)
    .bind(image_id)
    .execute(&db.pool)
    .await
    .expect_err("FK composta de versão deve falhar");
    assert_eq!(db_code(&err).as_deref(), Some("23503"));

    // Imagem referenciada não pode ser removida.
    let err = sqlx::query("DELETE FROM images WHERE id = $1")
        .bind(image_id)
        .execute(&db.pool)
        .await
        .expect_err("imagem em uso não pode ser removida");
    assert_eq!(db_code(&err).as_deref(), Some("23503"));

    // Script com versões não pode ser removido fisicamente.
    let err = sqlx::query("DELETE FROM scripts WHERE id = $1")
        .bind(script_id)
        .execute(&db.pool)
        .await
        .expect_err("script com versões não pode ser removido fisicamente");
    assert_eq!(db_code(&err).as_deref(), Some("23503"));
    db.cleanup().await;
}

#[tokio::test]
async fn version_number_is_unique_per_script_and_versions_are_immutable() {
    let db = TestDb::migrated().await;
    let (images, _) = services(&db);
    let details = add_sample(&db, &images, "imutavel").await;
    let script_id = details.script.id;
    let image_id = details.version.image_id;
    let version_id = details.version.id;

    let err = sqlx::query(
        "INSERT INTO script_versions (id, script_id, version, content, requirements_content, requirements_hash, image_id) \
         VALUES ($1, $2, 1, 'duplicada', '', $3, $4)",
    )
    .bind(Uuid::new_v4())
    .bind(script_id)
    .bind("b".repeat(64))
    .bind(image_id)
    .execute(&db.pool)
    .await
    .expect_err("versão duplicada deve falhar");
    assert_eq!(db_code(&err).as_deref(), Some("23505"));

    let err = sqlx::query("UPDATE script_versions SET content = 'sobrescrito' WHERE id = $1")
        .bind(version_id)
        .execute(&db.pool)
        .await
        .expect_err("UPDATE em versão deve ser bloqueado");
    assert_eq!(db_code(&err).as_deref(), Some("55000"));

    let err = sqlx::query("DELETE FROM script_versions WHERE id = $1")
        .bind(version_id)
        .execute(&db.pool)
        .await
        .expect_err("DELETE em versão deve ser bloqueado");
    assert_eq!(db_code(&err).as_deref(), Some("55000"));

    let stored = fetch_script_version(&db.pool, script_id, 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.content, "print('versao 1')\n");
    db.cleanup().await;
}

#[tokio::test]
async fn concurrent_updates_use_optimistic_locking() {
    let db = TestDb::migrated().await;
    let (images, _) = services(&db);
    let details = add_sample(&db, &images, "concorrente").await;
    assert_eq!(details.script.lock_version, 0);

    let images_a = images.clone();
    let images_b = images.clone();
    let pool_a = db.pool.clone();
    let pool_b = db.pool.clone();
    let id = details.script.id;
    let update_a = async move {
        update_script(
            &pool_a,
            &images_a,
            id,
            UpdateScript {
                content: Some("print('A')\n".to_string()),
                expected_lock_version: Some(0),
                ..Default::default()
            },
        )
        .await
    };
    let update_b = async move {
        update_script(
            &pool_b,
            &images_b,
            id,
            UpdateScript {
                content: Some("print('B')\n".to_string()),
                expected_lock_version: Some(0),
                ..Default::default()
            },
        )
        .await
    };
    let (result_a, result_b) = tokio::join!(update_a, update_b);

    let successes = [&result_a, &result_b].iter().filter(|r| r.is_ok()).count();
    let conflicts = [&result_a, &result_b]
        .iter()
        .filter(|r| matches!(r, Err(ScriptError::Conflict { .. })))
        .count();
    assert_eq!(successes, 1, "exatamente uma atualização deve vencer");
    assert_eq!(conflicts, 1, "a outra deve receber conflito explícito");

    let stored = fetch_script(&db.pool, id).await.unwrap().unwrap();
    assert_eq!(stored.current_version, 2);
    assert_eq!(stored.lock_version, 1);
    let versions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM script_versions WHERE script_id = $1")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(versions, 2, "a atualização perdedora não pode criar versão");
    db.cleanup().await;
}

#[tokio::test]
async fn explicit_stale_lock_version_is_rejected_without_silent_overwrite() {
    let db = TestDb::migrated().await;
    let (images, _) = services(&db);
    let details = add_sample(&db, &images, "lock-explicito").await;
    let id = details.script.id;
    let _ = update_script(
        &db.pool,
        &images,
        id,
        UpdateScript {
            content: Some("print(2)\n".to_string()),
            expected_lock_version: Some(0),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let err = update_script(
        &db.pool,
        &images,
        id,
        UpdateScript {
            content: Some("print(3)\n".to_string()),
            expected_lock_version: Some(0),
            ..Default::default()
        },
    )
    .await
    .expect_err("lock obsoleto deve falhar");
    assert!(matches!(
        err,
        ScriptError::Conflict {
            expected: 0,
            actual: 1,
            ..
        }
    ));
    let stored = fetch_script(&db.pool, id).await.unwrap().unwrap();
    assert_eq!(stored.current_version, 2);
    db.cleanup().await;
}

#[tokio::test]
async fn transaction_rolls_back_on_failure() {
    let db = TestDb::migrated().await;
    let script_id = Uuid::new_v4();
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO scripts (id, name, current_version, lock_version) VALUES ($1, 'rollback', 1, 0)",
    )
    .bind(script_id)
    .execute(&mut *tx)
    .await
    .unwrap();
    let insert_version = sqlx::query(
        "INSERT INTO script_versions (id, script_id, version, content, requirements_content, requirements_hash, image_id) \
         VALUES ($1, $2, 1, 'print(1)', '', $3, $4)",
    )
    .bind(Uuid::new_v4())
    .bind(script_id)
    .bind("c".repeat(64))
    .bind(Uuid::new_v4())
    .execute(&mut *tx)
    .await;
    assert!(
        insert_version.is_err(),
        "FK inválida deve abortar a transação"
    );
    tx.rollback().await.unwrap();

    assert!(fetch_script(&db.pool, script_id).await.unwrap().is_none());
    let versions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM script_versions WHERE script_id = $1")
            .bind(script_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(versions, 0);
    db.cleanup().await;
}

#[tokio::test]
async fn persists_image_and_execution_states() {
    let db = TestDb::migrated().await;
    let (images, _) = services(&db);
    let details = add_sample(&db, &images, "estados").await;

    // Estados de imagem.
    let env = images
        .ensure_for_default_base("# estado de imagem\n")
        .await
        .expect("imagem de teste");
    assert_eq!(env.status, ImageStatus::Ready);
    for (status, expected) in [
        ("failed", ImageStatus::Failed),
        ("building", ImageStatus::Building),
        ("pending", ImageStatus::Pending),
        ("ready", ImageStatus::Ready),
    ] {
        sqlx::query("UPDATE images SET status = $2 WHERE id = $1")
            .bind(env.id)
            .bind(status)
            .execute(&db.pool)
            .await
            .unwrap();
        let stored = images.get_image(env.id).await.unwrap().unwrap();
        assert_eq!(stored.status, expected);
    }
    let invalid = sqlx::query("UPDATE images SET status = 'invalido' WHERE id = $1")
        .bind(env.id)
        .execute(&db.pool)
        .await
        .expect_err("CHECK de status de imagem");
    assert_eq!(db_code(&invalid).as_deref(), Some("23514"));

    // Estados de execução.
    for (text, expected) in [
        ("pending", ExecutionStatus::Pending),
        ("running", ExecutionStatus::Running),
        ("succeeded", ExecutionStatus::Succeeded),
        ("failed", ExecutionStatus::Failed),
        ("timeout", ExecutionStatus::Timeout),
        ("infra_error", ExecutionStatus::InfraError),
    ] {
        let execution_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO executions (id, script_id, script_version, image_id, payload, status) \
             VALUES ($1, $2, 1, $3, '{\"x\":1}'::jsonb, $4)",
        )
        .bind(execution_id)
        .bind(details.script.id)
        .bind(details.version.image_id)
        .bind(text)
        .execute(&db.pool)
        .await
        .unwrap();
        let stored = get_execution(&db.pool, execution_id).await.unwrap();
        assert_eq!(stored.status, expected);
        assert_eq!(stored.payload["x"], 1);
    }
    let invalid = sqlx::query(
        "INSERT INTO executions (id, script_id, script_version, image_id, payload, status) \
         VALUES ($1, $2, 1, $3, '{}'::jsonb, 'desconhecido')",
    )
    .bind(Uuid::new_v4())
    .bind(details.script.id)
    .bind(details.version.image_id)
    .execute(&db.pool)
    .await
    .expect_err("CHECK de status de execução");
    assert_eq!(db_code(&invalid).as_deref(), Some("23514"));
    db.cleanup().await;
}

#[tokio::test]
async fn logical_removal_preserves_history_and_allows_name_reuse() {
    let db = TestDb::migrated().await;
    let (images, _) = services(&db);
    let details = add_sample(&db, &images, "removivel").await;
    let script_id = details.script.id;

    let execution_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO executions (id, script_id, script_version, image_id, payload, status, exit_code, stdout, duration_ms, started_at, finished_at) \
         VALUES ($1, $2, 1, $3, '{}'::jsonb, 'succeeded', 0, 'ok', 10, now(), now())",
    )
    .bind(execution_id)
    .bind(script_id)
    .bind(details.version.image_id)
    .execute(&db.pool)
    .await
    .unwrap();

    let removed = remove_script(&db.pool, script_id, None)
        .await
        .expect("remoção lógica");
    assert!(removed.removed_at.is_some());
    assert!(!removed.enabled);
    // Remoção repetida é idempotente.
    let again = remove_script(&db.pool, script_id, None).await.unwrap();
    assert_eq!(again.removed_at, removed.removed_at);

    assert!(list_scripts(&db.pool, false).await.unwrap().is_empty());
    assert_eq!(list_scripts(&db.pool, true).await.unwrap().len(), 1);
    let version = fetch_script_version(&db.pool, script_id, 1)
        .await
        .unwrap()
        .expect("versão preservada");
    assert_eq!(version.content, "print('versao 1')\n");
    let execution = get_execution(&db.pool, execution_id)
        .await
        .expect("execução preservada");
    assert_eq!(execution.status, ExecutionStatus::Succeeded);
    assert!(images
        .get_image(details.version.image_id)
        .await
        .unwrap()
        .is_some());

    // O nome pode ser reutilizado por um novo script ativo.
    let reused = add_sample(&db, &images, "removivel").await;
    assert_ne!(reused.script.id, script_id);
    assert_eq!(list_scripts(&db.pool, false).await.unwrap().len(), 1);

    // O script removido não aceita novas atualizações.
    let err = update_script(
        &db.pool,
        &images,
        script_id,
        UpdateScript {
            content: Some("print('nova')\n".to_string()),
            ..Default::default()
        },
    )
    .await
    .expect_err("script removido não pode ser atualizado");
    assert!(matches!(err, ScriptError::NotFound(_)));
    db.cleanup().await;
}

#[tokio::test]
async fn unused_limits_helper_is_valid() {
    // Mantém o helper de limites coberto e documenta que memória mínima é validada.
    let db = TestDb::new().await;
    let mut config = db.config();
    with_limits(&mut config, "64m", 0.25, 16, 5);
    assert_eq!(config.docker_memory.bytes(), 64 * 1024 * 1024);
    assert_eq!(config.docker_pids_limit, 16);
    db.cleanup().await;
}

#[allow(dead_code)]
fn _row_hint(row: &sqlx::postgres::PgRow) -> i32 {
    row.get::<i32, _>(0)
}
