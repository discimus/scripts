mod common;

use std::time::{Duration, Instant};

use scripts::common::docker::DockerClient;
use scripts::execution::{
    get_execution, list_executions, run_script, ExecutionError, ExecutionFilter, ExecutionStatus,
};
use scripts::images::ImageService;
use scripts::scripts::{
    add_script, fetch_script_version, get_script_details, remove_script, update_script, NewScript,
    UpdateScript,
};
use uuid::Uuid;

use common::{
    assert_failure, assert_success, cli, combined, stderr, stdout, tempdir, uuid_after, write_text,
    TestDb,
};

async fn setup(db: &TestDb) -> (ImageService, DockerClient, scripts::config::Config) {
    let config = db.config();
    let docker = DockerClient::new().expect("Docker");
    let images = ImageService::new(db.pool.clone(), docker.clone(), &config);
    (images, docker, config)
}

async fn register(db: &TestDb, images: &ImageService, name: &str, script: &str) -> Uuid {
    add_script(
        &db.pool,
        images,
        NewScript {
            name: name.to_string(),
            description: None,
            content: script.to_string(),
            requirements_content: String::new(),
        },
    )
    .await
    .expect("cadastrar script")
    .script
    .id
}

#[tokio::test]
async fn persists_pending_and_running_states_before_finishing() {
    let db = TestDb::migrated().await;
    let (images, docker, config) = setup(&db).await;
    let script_id = register(
        &db,
        &images,
        "estado-running",
        "import time\nprint('iniciou', flush=True)\ntime.sleep(1.5)\nprint('terminou')\n",
    )
    .await;
    let version = fetch_script_version(&db.pool, script_id, 1)
        .await
        .unwrap()
        .unwrap();

    // Registro pendente pode existir antes de qualquer container.
    let pending_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO executions (id, script_id, script_version, image_id, payload, status) \
         VALUES ($1, $2, 1, $3, '{\"manual\":true}'::jsonb, 'pending')",
    )
    .bind(pending_id)
    .bind(script_id)
    .bind(version.image_id)
    .execute(&db.pool)
    .await
    .unwrap();
    let pending = get_execution(&db.pool, pending_id).await.unwrap();
    assert_eq!(pending.status, ExecutionStatus::Pending);
    assert!(pending.started_at.is_none());
    assert!(pending.finished_at.is_none());
    assert_eq!(pending.payload["manual"], true);

    let root = tempdir();
    let root_path = root.path().to_path_buf();
    let pool_task = db.pool.clone();
    let images_task = images.clone();
    let docker_task = docker.clone();
    let config_task = config.clone();
    let handle = tokio::spawn(async move {
        run_script(
            &pool_task,
            &images_task,
            &docker_task,
            &config_task,
            script_id,
            "{}",
            Some(&root_path),
        )
        .await
    });

    let started = Instant::now();
    let mut observed_running = None;
    while started.elapsed() < Duration::from_secs(8) {
        let running = list_executions(
            &db.pool,
            &ExecutionFilter {
                script_id: Some(script_id),
                status: Some(ExecutionStatus::Running),
                limit: None,
            },
        )
        .await
        .unwrap();
        if let Some(record) = running.into_iter().next() {
            observed_running = Some(record);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let running =
        observed_running.expect("estado running deveria ser observável durante a execução");
    assert_eq!(running.status, ExecutionStatus::Running);
    assert!(running.started_at.is_some());
    assert!(running.finished_at.is_none());
    assert!(running.exit_code.is_none());

    let finished = handle.await.expect("task").expect("execução");
    assert_eq!(finished.status, ExecutionStatus::Succeeded);
    assert_eq!(finished.id, running.id);
    assert!(finished.started_at.is_some());
    assert!(finished.finished_at.is_some());
    assert!(finished.stdout.contains("iniciou"));
    assert!(finished.stdout.contains("terminou"));
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    db.cleanup().await;
}

#[tokio::test]
async fn persists_success_failure_timeout_and_infrastructure_error() {
    let db = TestDb::migrated().await;
    let (images, docker, mut config) = setup(&db).await;
    let root = tempdir();

    // Sucesso.
    let ok_id = register(&db, &images, "hist-ok", "print('ok')\n").await;
    let ok = run_script(
        &db.pool,
        &images,
        &docker,
        &config,
        ok_id,
        "{\"a\":1}",
        Some(root.path()),
    )
    .await
    .unwrap();
    assert_eq!(ok.status, ExecutionStatus::Succeeded);
    assert_eq!(ok.exit_code, Some(0));
    assert_eq!(ok.stdout.trim(), "ok");
    assert_eq!(ok.payload["a"], 1);
    assert!(ok.duration_ms.is_some());
    assert!(ok.started_at.is_some() && ok.finished_at.is_some());

    // Falha do script.
    let fail_id = register(
        &db,
        &images,
        "hist-fail",
        "import sys\nprint('falhou', file=sys.stderr)\nsys.exit(9)\n",
    )
    .await;
    let failed = run_script(
        &db.pool,
        &images,
        &docker,
        &config,
        fail_id,
        "{}",
        Some(root.path()),
    )
    .await
    .unwrap();
    assert_eq!(failed.status, ExecutionStatus::Failed);
    assert_eq!(failed.exit_code, Some(9));
    assert!(failed.stderr.contains("falhou"));
    assert!(failed.error.is_some());

    // Timeout.
    config.execution_timeout_secs = 2;
    let timeout_id = register(
        &db,
        &images,
        "hist-timeout",
        "import time\nwhile True:\n    time.sleep(0.2)\n",
    )
    .await;
    let timed_out = run_script(
        &db.pool,
        &images,
        &docker,
        &config,
        timeout_id,
        "{}",
        Some(root.path()),
    )
    .await
    .unwrap();
    assert_eq!(timed_out.status, ExecutionStatus::Timeout);
    assert!(timed_out.duration_ms.unwrap() >= 1_500);
    assert!(timed_out.error.as_deref().unwrap_or("").contains("timeout"));

    // Erro de infraestrutura: imagem é garantida pelo cliente real, mas a execução
    // usa um cliente Docker apontando para um endpoint indisponível.
    config.execution_timeout_secs = 10;
    let infra_id = register(&db, &images, "hist-infra", "print('nao roda')\n").await;
    let bad_docker = DockerClient::with_options("docker".into(), Some("tcp://127.0.0.1:1".into()))
        .expect("cliente inválido");
    let infra = run_script(
        &db.pool,
        &images,
        &bad_docker,
        &config,
        infra_id,
        "{}",
        Some(root.path()),
    )
    .await
    .unwrap();
    assert_eq!(infra.status, ExecutionStatus::InfraError);
    assert!(infra
        .error
        .as_deref()
        .unwrap_or("")
        .contains("docker_infrastructure"));
    assert!(infra.finished_at.is_some());
    assert!(infra.exit_code.is_none());
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);

    // Os quatro registros foram persistidos com seus estados.
    let persisted = get_execution(&db.pool, ok.id).await.unwrap();
    assert_eq!(persisted.status, ExecutionStatus::Succeeded);
    assert_eq!(
        get_execution(&db.pool, failed.id).await.unwrap().status,
        ExecutionStatus::Failed
    );
    assert_eq!(
        get_execution(&db.pool, timed_out.id).await.unwrap().status,
        ExecutionStatus::Timeout
    );
    assert_eq!(
        get_execution(&db.pool, infra.id).await.unwrap().status,
        ExecutionStatus::InfraError
    );

    let missing = get_execution(&db.pool, Uuid::new_v4()).await.unwrap_err();
    assert!(matches!(missing, ExecutionError::NotFound(_)));
    db.cleanup().await;
}

#[tokio::test]
async fn cli_lists_and_shows_history_with_filters() {
    let db = TestDb::migrated().await;
    let dir = tempdir();
    let script = write_text(
        dir.path(),
        "hist_cli.py",
        "import sys\nprint('conteudo-stdout')\nprint('conteudo-stderr', file=sys.stderr)\n",
    );
    let requirements = write_text(dir.path(), "req.txt", "");
    let add = common::output(
        cli(&db, dir.path())
            .arg("add")
            .arg(&script)
            .arg("--requirements")
            .arg(&requirements)
            .args(["--name", "hist-cli"]),
    );
    assert_success(&add);
    let id = uuid_after(&stdout(&add), "Script cadastrado: ");
    let id_text = id.to_string();

    let run =
        common::output(cli(&db, dir.path()).args(["run", &id_text, "--payload", "{\"x\":7}"]));
    assert_success(&run);
    let execution_id = uuid_after(&stdout(&run), "Execução: ");
    let exec_text = execution_id.to_string();

    let list_ok =
        common::output(cli(&db, dir.path()).args(["executions", "list", "--status", "succeeded"]));
    assert_success(&list_ok);
    let list_ok_text = stdout(&list_ok);
    assert!(list_ok_text.contains(&exec_text), "{list_ok_text}");
    assert!(list_ok_text.contains("succeeded"), "{list_ok_text}");

    let list_failed =
        common::output(cli(&db, dir.path()).args(["executions", "list", "--status", "failed"]));
    assert_success(&list_failed);
    assert!(
        !stdout(&list_failed).contains(&exec_text),
        "{}",
        stdout(&list_failed)
    );

    let list_script =
        common::output(cli(&db, dir.path()).args(["executions", "list", "--script", &id_text]));
    assert_success(&list_script);
    assert!(stdout(&list_script).contains(&exec_text));

    let list_other = common::output(cli(&db, dir.path()).args([
        "executions",
        "list",
        "--script",
        &Uuid::new_v4().to_string(),
    ]));
    assert_success(&list_other);
    assert!(!stdout(&list_other).contains(&exec_text));

    let show = common::output(cli(&db, dir.path()).args(["executions", "show", &exec_text]));
    assert_success(&show);
    let show_text = stdout(&show);
    for expected in [
        "Status: succeeded",
        "Exit code: 0",
        "Versão exata: 1",
        "Payload: {\"x\":7}",
        "conteudo-stdout",
        "conteudo-stderr",
        "Duração:",
        "Início:",
        "Término:",
    ] {
        assert!(
            show_text.contains(expected),
            "faltando '{expected}' em:\n{show_text}"
        );
    }

    let unknown = common::output(cli(&db, dir.path()).args([
        "executions",
        "show",
        &Uuid::new_v4().to_string(),
    ]));
    assert_failure(&unknown);
    assert!(
        combined(&unknown).contains("não encontrada"),
        "{}",
        combined(&unknown)
    );
    db.cleanup().await;
}

#[tokio::test]
async fn failed_execution_via_cli_is_stored_even_though_command_returns_nonzero() {
    let db = TestDb::migrated().await;
    let dir = tempdir();
    let script = write_text(dir.path(), "falha.py", "raise RuntimeError('explodiu')\n");
    let requirements = write_text(dir.path(), "req.txt", "");
    let add = common::output(
        cli(&db, dir.path())
            .arg("add")
            .arg(&script)
            .arg("--requirements")
            .arg(&requirements)
            .args(["--name", "falha-cli"]),
    );
    assert_success(&add);
    let id = uuid_after(&stdout(&add), "Script cadastrado: ").to_string();

    let run = common::output(cli(&db, dir.path()).args(["run", &id]));
    assert_failure(&run);
    let run_text = stdout(&run);
    assert!(run_text.contains("Status: failed"), "{run_text}");
    assert!(run_text.contains("RuntimeError"), "{run_text}");
    let execution_id = uuid_after(&run_text, "Execução: ").to_string();

    let list =
        common::output(cli(&db, dir.path()).args(["executions", "list", "--status", "failed"]));
    assert_success(&list);
    assert!(stdout(&list).contains(&execution_id), "{}", stdout(&list));

    let show = common::output(cli(&db, dir.path()).args(["executions", "show", &execution_id]));
    assert_success(&show);
    assert!(stdout(&show).contains("RuntimeError"), "{}", stdout(&show));
    assert!(
        stderr(&run).is_empty() || !stderr(&run).contains("erro:"),
        "{}",
        stderr(&run)
    );
    db.cleanup().await;
}

#[tokio::test]
async fn history_survives_updates_and_logical_removal() {
    let db = TestDb::migrated().await;
    let (images, docker, config) = setup(&db).await;
    let root = tempdir();
    let id = register(&db, &images, "hist-versao", "print('versao-1')\n").await;

    let v1_exec = run_script(
        &db.pool,
        &images,
        &docker,
        &config,
        id,
        "{\"v\":1}",
        Some(root.path()),
    )
    .await
    .unwrap();
    assert_eq!(v1_exec.script_version, 1);
    assert_eq!(v1_exec.stdout.trim(), "versao-1");

    let updated = update_script(
        &db.pool,
        &images,
        id,
        UpdateScript {
            content: Some("print('versao-2')\n".to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(updated.version.version, 2);
    let v2_exec = run_script(
        &db.pool,
        &images,
        &docker,
        &config,
        id,
        "{\"v\":2}",
        Some(root.path()),
    )
    .await
    .unwrap();
    assert_eq!(v2_exec.script_version, 2);
    assert_eq!(v2_exec.stdout.trim(), "versao-2");

    let all_for_script = list_executions(
        &db.pool,
        &ExecutionFilter {
            script_id: Some(id),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(all_for_script.len(), 2);
    let versions: Vec<i32> = all_for_script.iter().map(|e| e.script_version).collect();
    assert!(versions.contains(&1) && versions.contains(&2));

    // A versão 1 continua exatamente como executada.
    let old = get_script_details(&db.pool, id, Some(1)).await.unwrap();
    assert_eq!(old.version.content, "print('versao-1')\n");
    assert_eq!(old.script.current_version, 2);
    assert_eq!(
        fetch_script_version(&db.pool, id, 1)
            .await
            .unwrap()
            .unwrap()
            .content,
        "print('versao-1')\n"
    );

    // Remoção lógica não apaga histórico nem versões.
    remove_script(&db.pool, id, None).await.unwrap();
    let after_remove = list_executions(
        &db.pool,
        &ExecutionFilter {
            script_id: Some(id),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(after_remove.len(), 2);
    let old_execution = get_execution(&db.pool, v1_exec.id).await.unwrap();
    assert_eq!(old_execution.script_version, 1);
    assert_eq!(old_execution.payload["v"], 1);
    assert_eq!(old_execution.image_id, v1_exec.image_id);
    let details = get_script_details(&db.pool, id, None).await.unwrap();
    assert!(details.script.is_removed());

    // Limite de listagem.
    let limited = list_executions(
        &db.pool,
        &ExecutionFilter {
            script_id: Some(id),
            limit: Some(1),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(limited.len(), 1);
    db.cleanup().await;
}
