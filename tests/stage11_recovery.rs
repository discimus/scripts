mod common;

use std::ffi::OsString;
use std::net::SocketAddr;
use std::time::Duration;

use scripts::common::docker::DockerClient;
use scripts::database::connect_url;
use scripts::execution::recovery::{database_scope, MANAGED_LABEL, SCOPE_LABEL};
use scripts::execution::{
    get_execution, list_executions, recover_orphans, run_script, ExecutionError, ExecutionFilter,
    ExecutionStatus,
};
use scripts::images::ImageService;
use scripts::scripts::{add_script, update_script, NewScript, ScriptError, UpdateScript};
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use url::Url;
use uuid::Uuid;

use common::{tempdir, TestDb};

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

async fn script_version_image(db: &TestDb, script_id: Uuid) -> Uuid {
    sqlx::query_scalar("SELECT image_id FROM script_versions WHERE script_id = $1 AND version = 1")
        .bind(script_id)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

async fn create_fake_container(
    docker: &DockerClient,
    execution_id: Uuid,
    script_id: Uuid,
    scope: &str,
) -> String {
    let name = format!("scripts-exec-{execution_id}");
    let args: Vec<OsString> = vec![
        "--name".into(),
        name.clone().into(),
        "--label".into(),
        "scripts.managed=true".into(),
        "--label".into(),
        "scripts.kind=execution".into(),
        "--label".into(),
        format!("scripts.execution_id={execution_id}").into(),
        "--label".into(),
        format!("scripts.script_id={script_id}").into(),
        "--label".into(),
        format!("{SCOPE_LABEL}={scope}").into(),
        "--entrypoint".into(),
        "sleep".into(),
        "python:3.13-slim".into(),
        "300".into(),
    ];
    docker
        .create_container(&args)
        .await
        .expect("criar container órfão de teste");
    name
}

async fn insert_execution(
    db: &TestDb,
    execution_id: Uuid,
    script_id: Uuid,
    image_id: Uuid,
    status: &str,
    interval: &str,
) {
    let sql = format!(
        "INSERT INTO executions (id, script_id, script_version, image_id, payload, status, started_at) \
         VALUES ($1, $2, 1, $3, '{{}}'::jsonb, $4, now() - interval '{interval}')"
    );
    sqlx::query(&sql)
        .bind(execution_id)
        .bind(script_id)
        .bind(image_id)
        .bind(status)
        .execute(&db.pool)
        .await
        .unwrap();
}

async fn container_for_execution(docker: &DockerClient, execution_id: &str) -> bool {
    let containers = docker
        .list_containers_by_label(MANAGED_LABEL)
        .await
        .unwrap();
    for container in containers {
        if let Ok(Some(labels)) = docker.inspect_container_labels(&container).await {
            if labels.get("scripts.execution_id").map(String::as_str) == Some(execution_id) {
                return true;
            }
        }
    }
    false
}

#[tokio::test]
async fn recovers_running_execution_and_orphan_containers_idempotently() {
    let db = TestDb::migrated().await;
    let (images, docker, _) = setup(&db).await;
    let script_id = register(&db, &images, "recuperavel", "print(1)\n").await;
    let image_id = script_version_image(&db, script_id).await;
    let root = tempdir();

    let execution_id = Uuid::new_v4();
    insert_execution(&db, execution_id, script_id, image_id, "running", "1 hour").await;
    let scope = database_scope(&db.pool).await.unwrap();
    let orphan_name = create_fake_container(&docker, execution_id, script_id, &scope).await;
    assert!(container_for_execution(&docker, &execution_id.to_string()).await);

    // Container sem registro no banco (por exemplo, execução nunca persistida).
    let unknown_execution = Uuid::new_v4();
    let unknown_name = create_fake_container(&docker, unknown_execution, script_id, &scope).await;

    let report = recover_orphans(&db.pool, &docker, root.path(), Duration::ZERO)
        .await
        .expect("recuperar órfãos");
    assert_eq!(report.containers_removed, 2, "{report:?}");
    assert_eq!(report.executions_marked_failed, vec![execution_id]);
    assert_eq!(report.containers_skipped_active, 0);
    assert!(!container_for_execution(&docker, &execution_id.to_string()).await);
    assert!(!container_for_execution(&docker, &unknown_execution.to_string()).await);
    let _ = orphan_name;
    let _ = unknown_name;

    let recovered = get_execution(&db.pool, execution_id).await.unwrap();
    assert_eq!(recovered.status, ExecutionStatus::Failed);
    assert_ne!(recovered.status, ExecutionStatus::Succeeded);
    assert!(recovered
        .error
        .as_deref()
        .unwrap_or("")
        .contains("recuperada"));
    assert!(recovered.finished_at.is_some());
    assert!(recovered.exit_code.is_none());
    assert!(recovered.duration_ms.unwrap() >= 0);

    // Segunda execução da recuperação é idempotente.
    let again = recover_orphans(&db.pool, &docker, root.path(), Duration::ZERO)
        .await
        .expect("segunda recuperação");
    assert_eq!(again, scripts::execution::RecoveryReport::default());
    let still = get_execution(&db.pool, execution_id).await.unwrap();
    assert_eq!(still.status, ExecutionStatus::Failed);
    assert_eq!(still.updated_at, recovered.updated_at);
    db.cleanup().await;
}

#[tokio::test]
async fn preserves_container_of_recent_active_execution() {
    let db = TestDb::migrated().await;
    let (images, docker, _) = setup(&db).await;
    let script_id = register(&db, &images, "ativa", "print(1)\n").await;
    let image_id = script_version_image(&db, script_id).await;
    let root = tempdir();

    let execution_id = Uuid::new_v4();
    insert_execution(
        &db,
        execution_id,
        script_id,
        image_id,
        "running",
        "0 seconds",
    )
    .await;
    let scope = database_scope(&db.pool).await.unwrap();
    let name = create_fake_container(&docker, execution_id, script_id, &scope).await;

    let report = recover_orphans(&db.pool, &docker, root.path(), Duration::from_secs(3600))
        .await
        .expect("recuperar com limiar alto");
    assert_eq!(report.containers_removed, 0, "{report:?}");
    assert_eq!(report.containers_skipped_active, 1, "{report:?}");
    assert!(report.executions_marked_failed.is_empty());
    assert!(container_for_execution(&docker, &execution_id.to_string()).await);
    let active = get_execution(&db.pool, execution_id).await.unwrap();
    assert_eq!(active.status, ExecutionStatus::Running);
    assert!(active.finished_at.is_none());

    // Limpeza do cenário de teste.
    docker.remove_container_force(&name).await.unwrap();
    sqlx::query("UPDATE executions SET status = 'failed', finished_at = now() WHERE id = $1")
        .bind(execution_id)
        .execute(&db.pool)
        .await
        .unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn recovery_never_touches_containers_from_another_database_scope() {
    let db = TestDb::migrated().await;
    let (images, docker, _) = setup(&db).await;
    let script_id = register(&db, &images, "outro-escopo", "print(1)\n").await;
    let root = tempdir();
    let foreign_execution = Uuid::new_v4();
    let foreign_name = create_fake_container(
        &docker,
        foreign_execution,
        script_id,
        "escopo-de-outro-banco",
    )
    .await;
    assert!(container_for_execution(&docker, &foreign_execution.to_string()).await);

    let report = recover_orphans(&db.pool, &docker, root.path(), Duration::ZERO)
        .await
        .expect("recuperar");
    assert_eq!(report.containers_removed, 0, "{report:?}");
    assert_eq!(report.containers_skipped_active, 0, "{report:?}");
    assert!(report.executions_marked_failed.is_empty());
    assert!(
        container_for_execution(&docker, &foreign_execution.to_string()).await,
        "container de outro banco/schema não pode ser removido"
    );

    docker.remove_container_force(&foreign_name).await.unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn removes_only_abandoned_workspace_directories() {
    let db = TestDb::migrated().await;
    let docker = DockerClient::new().unwrap();
    let root = tempdir();
    for name in [
        "scripts-exec-abandonado-1",
        "scripts-exec-abandonado-2",
        "scripts-image-build-abandonado",
        "scripts-docker-config-abandonado",
    ] {
        std::fs::create_dir(root.path().join(name)).unwrap();
        std::fs::write(root.path().join(name).join("payload.json"), "{}").unwrap();
    }
    let unrelated = root.path().join("outro-diretorio");
    std::fs::create_dir(&unrelated).unwrap();

    // Com limiar alto, diretórios recém-criados são preservados.
    let report = recover_orphans(&db.pool, &docker, root.path(), Duration::from_secs(3600))
        .await
        .expect("recuperar com limiar alto");
    assert_eq!(report.temp_dirs_removed, 0);
    assert!(root.path().join("scripts-exec-abandonado-1").exists());

    // Com limiar zero, apenas diretórios gerenciados abandonados são removidos.
    let report = recover_orphans(&db.pool, &docker, root.path(), Duration::ZERO)
        .await
        .expect("recuperar temporários");
    assert_eq!(report.temp_dirs_removed, 4, "{report:?}");
    assert!(!root.path().join("scripts-exec-abandonado-1").exists());
    assert!(!root.path().join("scripts-exec-abandonado-2").exists());
    assert!(!root.path().join("scripts-image-build-abandonado").exists());
    assert!(!root
        .path()
        .join("scripts-docker-config-abandonado")
        .exists());
    assert!(
        unrelated.exists(),
        "diretório não gerenciado não pode ser removido"
    );

    let again = recover_orphans(&db.pool, &docker, root.path(), Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(again.temp_dirs_removed, 0);
    db.cleanup().await;
}

#[tokio::test]
async fn docker_unavailable_during_execution_is_recorded_as_infra_error_without_orphans() {
    let db = TestDb::migrated().await;
    let (images, _real_docker, config) = setup(&db).await;
    let script_id = register(&db, &images, "docker-caiu", "print('nao roda')\n").await;
    let root = tempdir();
    let bad_docker = DockerClient::with_options("docker".into(), Some("tcp://127.0.0.1:1".into()))
        .expect("cliente inválido");

    let record = run_script(
        &db.pool,
        &images,
        &bad_docker,
        &config,
        script_id,
        "{}",
        Some(root.path()),
    )
    .await
    .expect("erro de Docker deve virar registro de infraestrutura");
    assert_eq!(record.status, ExecutionStatus::InfraError);
    assert!(record
        .error
        .as_deref()
        .unwrap_or("")
        .contains("docker_infrastructure"));
    assert!(record.finished_at.is_some());
    assert_ne!(record.status, ExecutionStatus::Succeeded);
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    let stored = get_execution(&db.pool, record.id).await.unwrap();
    assert_eq!(stored.status, ExecutionStatus::InfraError);
    db.cleanup().await;
}

#[tokio::test]
async fn two_instances_execute_simultaneously_without_interference() {
    let db = TestDb::migrated().await;
    let (images, _docker, config) = setup(&db).await;
    let script_id = register(
        &db,
        &images,
        "duas-instancias",
        "import time\ntime.sleep(0.8)\nprint('ok')\n",
    )
    .await;

    let pool_a = connect_url(&db.url).await.expect("pool A");
    let pool_b = connect_url(&db.url).await.expect("pool B");
    let docker_a = DockerClient::new().unwrap();
    let docker_b = DockerClient::new().unwrap();
    let images_a = ImageService::new(pool_a.clone(), docker_a.clone(), &config);
    let images_b = ImageService::new(pool_b.clone(), docker_b.clone(), &config);
    let root_a = tempdir();
    let root_b = tempdir();
    let path_a = root_a.path().to_path_buf();
    let path_b = root_b.path().to_path_buf();
    let config_a = config.clone();
    let config_b = config.clone();

    let docker_a_task = docker_a.clone();
    let docker_b_task = docker_b.clone();
    let task_a = async move {
        run_script(
            &pool_a,
            &images_a,
            &docker_a_task,
            &config_a,
            script_id,
            "{}",
            Some(&path_a),
        )
        .await
    };
    let task_b = async move {
        run_script(
            &pool_b,
            &images_b,
            &docker_b_task,
            &config_b,
            script_id,
            "{}",
            Some(&path_b),
        )
        .await
    };
    let (result_a, result_b) = tokio::join!(task_a, task_b);
    let record_a = result_a.expect("instância A");
    let record_b = result_b.expect("instância B");

    assert_eq!(
        record_a.status,
        ExecutionStatus::Succeeded,
        "stderr A: {}",
        record_a.stderr
    );
    assert_eq!(
        record_b.status,
        ExecutionStatus::Succeeded,
        "stderr B: {}",
        record_b.stderr
    );
    assert_ne!(record_a.id, record_b.id);
    assert_eq!(record_a.stdout.trim(), "ok");
    assert_eq!(record_b.stdout.trim(), "ok");
    assert_eq!(std::fs::read_dir(root_a.path()).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(root_b.path()).unwrap().count(), 0);
    assert!(!container_for_execution(&docker_a, &record_a.id.to_string()).await);
    assert!(!container_for_execution(&docker_a, &record_b.id.to_string()).await);
    db.cleanup().await;
}

#[tokio::test]
async fn two_instances_updating_same_script_do_not_overwrite_silently() {
    let db = TestDb::migrated().await;
    let (images, _docker, config) = setup(&db).await;
    let script_id = register(&db, &images, "duas-atualizacoes", "print(1)\n").await;
    let pool_a = connect_url(&db.url).await.unwrap();
    let pool_b = connect_url(&db.url).await.unwrap();
    let docker_a = DockerClient::new().unwrap();
    let docker_b = DockerClient::new().unwrap();
    let images_a = ImageService::new(pool_a.clone(), docker_a, &config);
    let images_b = ImageService::new(pool_b.clone(), docker_b, &config);

    let a = update_script(
        &pool_a,
        &images_a,
        script_id,
        UpdateScript {
            content: Some("print('A')\n".to_string()),
            expected_lock_version: Some(0),
            ..Default::default()
        },
    );
    let b = update_script(
        &pool_b,
        &images_b,
        script_id,
        UpdateScript {
            content: Some("print('B')\n".to_string()),
            expected_lock_version: Some(0),
            ..Default::default()
        },
    );
    let (ra, rb) = tokio::join!(a, b);
    assert_eq!([&ra, &rb].iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(
        [&ra, &rb]
            .iter()
            .filter(|r| matches!(r, Err(ScriptError::Conflict { .. })))
            .count(),
        1
    );
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM script_versions WHERE script_id = $1")
            .bind(script_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(count, 2);
    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// Proxy TCP controlável para simular queda do PostgreSQL durante a execução.
// ---------------------------------------------------------------------------

struct TcpProxy {
    port: u16,
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl TcpProxy {
    async fn stop(self) {
        let _ = self.shutdown.send(true);
        let _ = self.task.await;
        // Dá tempo para as tarefas de conexão observarem o desligamento e fecharem os sockets.
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

async fn start_proxy(target: SocketAddr) -> TcpProxy {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
    let port = listener.local_addr().unwrap().port();
    let (shutdown, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut rx_accept = rx.clone();
        loop {
            tokio::select! {
                _ = rx_accept.changed() => {
                    if *rx_accept.borrow() {
                        break;
                    }
                }
                accepted = listener.accept() => {
                    let Ok((mut inbound, _)) = accepted else { break; };
                    let mut rx_conn = rx.clone();
                    tokio::spawn(async move {
                        if let Ok(mut outbound) = TcpStream::connect(target).await {
                            tokio::select! {
                                _ = rx_conn.changed() => {}
                                _ = copy_bidirectional(&mut inbound, &mut outbound) => {}
                            }
                        }
                    });
                }
            }
        }
    });
    TcpProxy {
        port,
        shutdown,
        task,
    }
}

fn proxy_url_for(db: &TestDb, proxy_port: u16) -> String {
    let mut url = Url::parse(&db.url).expect("URL do banco");
    url.set_host(Some("127.0.0.1")).unwrap();
    url.set_port(Some(proxy_port)).unwrap();
    url.to_string()
}

fn postgres_target(db: &TestDb) -> SocketAddr {
    let url = Url::parse(&db.admin_url).expect("admin URL");
    let host = url.host_str().expect("host");
    let port = url.port().unwrap_or(5432);
    let ip: std::net::IpAddr = host.parse().expect("host IP nos testes");
    SocketAddr::new(ip, port)
}

#[tokio::test]
async fn database_outage_during_execution_leaves_running_record_for_recovery() {
    let db = TestDb::migrated().await;
    let (images, docker, config) = setup(&db).await;
    let script_id = register(
        &db,
        &images,
        "banco-cai-durante",
        "import time\nprint('iniciou', flush=True)\ntime.sleep(1.5)\nprint('terminou')\n",
    )
    .await;

    let proxy = start_proxy(postgres_target(&db)).await;
    let flaky_url = proxy_url_for(&db, proxy.port);
    // Timeout de aquisição curto para que a falha de finalização seja rápida e o
    // teste não dependa de quantas tentativas o pool faz antes de desistir.
    let flaky_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(10)
        .acquire_timeout(Duration::from_millis(500))
        .test_before_acquire(true)
        .connect(&flaky_url)
        .await
        .expect("pool via proxy");
    let root = tempdir();
    let root_path = root.path().to_path_buf();
    let task_pool = flaky_pool.clone();
    let task_images = images.clone();
    let task_docker = docker.clone();
    let task_config = config.clone();
    let handle = tokio::spawn(async move {
        run_script(
            &task_pool,
            &task_images,
            &task_docker,
            &task_config,
            script_id,
            "{}",
            Some(&root_path),
        )
        .await
    });

    // Observa o estado running pelo pool direto antes de derrubar o proxy.
    let started = std::time::Instant::now();
    let mut running_record = None;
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
            running_record = Some(record);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let running = running_record.expect("execução deveria estar running antes da queda");
    let execution_id = running.id;

    // Derruba o acesso do processo de execução ao PostgreSQL.
    proxy.stop().await;

    let result = tokio::time::timeout(Duration::from_secs(20), handle)
        .await
        .expect("execução deveria terminar após o timeout")
        .expect("task não deve entrar em pânico");
    let err = result.expect_err("finalização não pode fingir sucesso sem banco");
    match err {
        ExecutionError::Finalize { id, .. } => assert_eq!(id, execution_id),
        other => panic!("erro inesperado: {other:?}"),
    }

    // O container e o workspace foram limpos mesmo sem conseguir gravar o histórico.
    assert!(!container_for_execution(&docker, &execution_id.to_string()).await);
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);

    // O registro permanece running (não é sucesso) até a recuperação.
    let stale = get_execution(&db.pool, execution_id).await.unwrap();
    assert_eq!(stale.status, ExecutionStatus::Running);
    assert!(stale.finished_at.is_none());
    assert!(stale.stdout.is_empty());

    let report = recover_orphans(&db.pool, &docker, root.path(), Duration::ZERO)
        .await
        .expect("recuperar após retorno do banco");
    assert!(
        report.executions_marked_failed.contains(&execution_id),
        "{report:?}"
    );
    let recovered = get_execution(&db.pool, execution_id).await.unwrap();
    assert_eq!(recovered.status, ExecutionStatus::Failed);
    assert_ne!(recovered.status, ExecutionStatus::Succeeded);
    assert!(recovered.finished_at.is_some());
    assert!(recovered
        .error
        .as_deref()
        .unwrap_or("")
        .contains("recuperada"));
    assert!(recovered.exit_code.is_none());

    let _ = flaky_pool.close().await;
    db.cleanup().await;
}
