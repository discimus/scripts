mod common;

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use scripts::common::docker::{validate_egress_network, DockerClient, NetworkInfo};
use scripts::config::{
    Config, ConfigError, NetworkMode, DEFAULT_EXECUTION_NETWORK_MODE, ENV_DATABASE_URL,
    ENV_EXECUTION_NETWORK_MODE,
};
use scripts::database::{connect_pool, run_migrations, run_migrator_locked, MIGRATOR};
use scripts::execution::container::EGRESS_NETWORK_NAME;
use scripts::execution::{get_execution, run_script, ExecutionRecord, ExecutionStatus};
use scripts::images::ImageService;
use scripts::scripts::{
    add_script, fetch_script, get_script_details, set_script_network_enabled, update_script,
    NewScript, ScriptError, UpdateScript,
};
use serde_json::{json, Value};
use sqlx::migrate::Migrator;
use uuid::Uuid;

use common::{
    assert_failure, assert_success, cli, combined, stdout, tempdir, uuid_after, write_text, TestDb,
};

const PROBE_SCRIPT: &str = r#"
import json, os, urllib.request

with open('/workspace/payload.json', encoding='utf-8') as f:
    cfg = json.load(f)

def try_write(path):
    try:
        with open(path, 'w') as f:
            f.write('x')
        return 'writable'
    except OSError:
        return 'readonly'

status = {}
with open('/proc/self/status') as f:
    for line in f:
        if line.startswith('CapEff:'):
            status['capeff'] = line.split(':', 1)[1].strip()
        elif line.startswith('NoNewPrivs:'):
            status['nonewprivs'] = int(line.split(':', 1)[1].strip())
        elif line.startswith('Seccomp:'):
            status['seccomp'] = line.split(':', 1)[1].strip()

attempts = {}
ok = False
for label in ('host.docker.internal', 'gateway'):
    host = cfg.get(label)
    if not host:
        continue
    try:
        with urllib.request.urlopen(f'http://{host}:{cfg["port"]}/', timeout=2) as response:
            body = response.read().decode()
            attempts[label] = f'network_ok:{response.status}:{body}'
            ok = True
            break
    except Exception as exc:
        attempts[label] = 'blocked:' + type(exc).__name__

print(json.dumps({
    'ok': ok,
    'attempts': attempts,
    'uid': os.getuid(),
    'etc': try_write('/etc/scripts-evil'),
    'workspace': try_write('/workspace/scripts-evil'),
    'capeff': status.get('capeff'),
    'nonewprivs': status.get('nonewprivs'),
    'seccomp': status.get('seccomp'),
}, sort_keys=True))
"#;

fn config_with_mode(db: &TestDb, mode: NetworkMode) -> Config {
    let mut config = db.config();
    config.execution_network_mode = mode;
    config.execution_timeout_secs = 10;
    config
}

fn services(db: &TestDb, config: &Config) -> (ImageService, DockerClient) {
    let docker = DockerClient::new().expect("Docker");
    let images = ImageService::new(db.pool.clone(), docker.clone(), config);
    (images, docker)
}

/// Servidor HTTP mínimo no host, em thread própria, para funcionar mesmo quando
/// o teste bloqueia a runtime aguardando um processo CLI externo.
struct TestHttpServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl TestHttpServer {
    fn start() -> Self {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind servidor HTTP de teste");
        listener
            .set_nonblocking(true)
            .expect("listener nonblocking");
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let response =
                b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nnetwork";
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
                        let mut buffer = [0u8; 2048];
                        let _ = stream.read(&mut buffer);
                        let _ = stream.write_all(response);
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn probe_payload(port: u16, gateway: Option<&str>) -> String {
    json!({
        "port": port,
        "host.docker.internal": "host.docker.internal",
        "gateway": gateway,
    })
    .to_string()
}

async fn add_probe_script(db: &TestDb, images: &ImageService, name: &str) -> Uuid {
    add_script(
        &db.pool,
        images,
        NewScript {
            name: name.to_string(),
            description: None,
            content: PROBE_SCRIPT.to_string(),
            requirements_content: String::new(),
        },
    )
    .await
    .expect("cadastrar script de probe")
    .script
    .id
}

async fn run_probe(
    db: &TestDb,
    images: &ImageService,
    docker: &DockerClient,
    config: &Config,
    script_id: Uuid,
    payload: &str,
    root: &std::path::Path,
) -> ExecutionRecord {
    run_script(
        &db.pool,
        images,
        docker,
        config,
        script_id,
        payload,
        Some(root),
    )
    .await
    .expect("executar probe")
}

fn parse_probe(record: &ExecutionRecord) -> Value {
    assert_eq!(
        record.status,
        ExecutionStatus::Succeeded,
        "stdout={} stderr={}",
        record.stdout,
        record.stderr
    );
    let value: Value = serde_json::from_str(record.stdout.trim()).unwrap_or_else(|e| {
        panic!(
            "stdout do probe não é JSON ({e}):\nstdout={}\nstderr={}",
            record.stdout, record.stderr
        )
    });
    // O hardening precisa continuar valendo também no modo egress.
    assert_eq!(value["uid"], 65534, "{value}");
    assert_eq!(value["etc"], "readonly", "{value}");
    assert_eq!(value["workspace"], "readonly", "{value}");
    assert_eq!(value["capeff"], "0000000000000000", "{value}");
    assert_eq!(value["nonewprivs"], 1, "{value}");
    assert_eq!(value["seccomp"], "2", "{value}");
    value
}

#[test]
fn network_mode_config_defaults_to_none_and_rejects_invalid_values() {
    let base = |mode: Option<&'static str>| {
        Config::from_lookup(move |name| match name {
            ENV_DATABASE_URL => Some("postgresql://u:p@localhost/db".to_string()),
            ENV_EXECUTION_NETWORK_MODE => mode.map(str::to_string),
            _ => None,
        })
    };

    let default = base(None).expect("default");
    assert_eq!(DEFAULT_EXECUTION_NETWORK_MODE, NetworkMode::None);
    assert_eq!(default.execution_network_mode, NetworkMode::None);
    assert_eq!(
        base(Some("none")).unwrap().execution_network_mode,
        NetworkMode::None
    );
    assert_eq!(
        base(Some("egress")).unwrap().execution_network_mode,
        NetworkMode::Egress
    );
    assert_eq!(
        base(Some("  EGRESS  ")).unwrap().execution_network_mode,
        NetworkMode::Egress
    );
    for invalid in ["", "bridge", "host", "internet", "container:abc", "true"] {
        let err = base(Some(invalid)).expect_err("modo inválido deve falhar");
        match err {
            ConfigError::Invalid { name, .. } => assert_eq!(name, ENV_EXECUTION_NETWORK_MODE),
            other => panic!("erro inesperado para {invalid:?}: {other}"),
        }
    }
    assert_eq!(NetworkMode::None.to_string(), "none");
    assert_eq!(NetworkMode::Egress.to_string(), "egress");
}

#[test]
fn egress_network_validation_accepts_only_managed_external_bridge() {
    let valid = NetworkInfo {
        name: "scripts-egress".to_string(),
        driver: "bridge".to_string(),
        internal: false,
        labels: HashMap::from([
            ("scripts.managed".to_string(), "true".to_string()),
            ("scripts.kind".to_string(), "egress".to_string()),
        ]),
        gateway: Some("172.18.0.1".to_string()),
    };
    validate_egress_network("scripts-egress", &valid).expect("rede válida");

    for invalid in [
        NetworkInfo {
            driver: "overlay".to_string(),
            ..valid.clone()
        },
        NetworkInfo {
            internal: true,
            ..valid.clone()
        },
        NetworkInfo {
            labels: HashMap::new(),
            ..valid.clone()
        },
        NetworkInfo {
            labels: HashMap::from([
                ("scripts.managed".to_string(), "true".to_string()),
                ("scripts.kind".to_string(), "other".to_string()),
            ]),
            ..valid.clone()
        },
    ] {
        assert!(
            validate_egress_network("scripts-egress", &invalid).is_err(),
            "rede inválida foi aceita: {invalid:?}"
        );
    }
}

#[tokio::test]
async fn existing_unmanaged_network_is_rejected_and_not_reused() {
    let docker = DockerClient::new().expect("Docker");
    let suffix = &Uuid::new_v4().simple().to_string()[..12];
    let name = format!("scripts-egress-unmanaged-{suffix}");
    let created = Command::new("docker")
        .args(["network", "create", "--driver", "bridge", &name])
        .output()
        .expect("docker network create");
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );

    let err = docker
        .ensure_egress_network(&name)
        .await
        .expect_err("rede existente sem labels de gerenciamento deve falhar fechado");
    assert!(
        err.to_string()
            .contains("não é uma rede bridge de egresso gerenciada"),
        "{err}"
    );

    // A rede alheia não pode ter sido removida ou alterada.
    let inspected = Command::new("docker")
        .args(["network", "inspect", &name])
        .output()
        .expect("docker network inspect");
    assert!(inspected.status.success());
    let parsed: Value = serde_json::from_slice(&inspected.stdout).unwrap();
    assert!(
        parsed[0]["Labels"]["scripts.managed"].is_null(),
        "{}",
        parsed[0]["Labels"]
    );
    assert!(
        parsed[0]["Labels"]["scripts.kind"].is_null(),
        "{}",
        parsed[0]["Labels"]
    );

    let removed = Command::new("docker")
        .args(["network", "rm", &name])
        .output()
        .expect("docker network rm");
    assert!(removed.status.success());
}

#[tokio::test]
async fn migration_2_upgrades_existing_v1_rows_with_safe_defaults() {
    let db = TestDb::new().await;
    // Aplica apenas a migration 1, simulando um banco já existente na v1.
    let v1_only = Migrator {
        migrations: Cow::Owned(vec![MIGRATOR.migrations[0].clone()]),
        ignore_missing: false,
        locking: false,
        no_tx: false,
    };
    run_migrator_locked(&db.pool, &v1_only)
        .await
        .expect("aplicar schema v1");
    let versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(versions, vec![1]);

    let script_id = Uuid::new_v4();
    let image_id = Uuid::new_v4();
    let execution_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO images (id, base_image, base_image_digest, environment_hash, image_tag, status) \
         VALUES ($1, 'python:3.13-slim', 'sha256:abc', $2, 'scripts-env:aaaaaaaaaaaaaaaaaaaaaaaa', 'ready')",
    )
    .bind(image_id)
    .bind("a".repeat(64))
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO scripts (id, name, current_version, lock_version) VALUES ($1, 'legado', 1, 0)",
    )
    .bind(script_id)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO script_versions (id, script_id, version, content, requirements_content, requirements_hash, image_id) \
         VALUES ($1, $2, 1, 'print(1)', '', $3, $4)",
    )
    .bind(Uuid::new_v4())
    .bind(script_id)
    .bind("b".repeat(64))
    .bind(image_id)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO executions (id, script_id, script_version, image_id, payload, status) \
         VALUES ($1, $2, 1, $3, '{}'::jsonb, 'succeeded')",
    )
    .bind(execution_id)
    .bind(script_id)
    .bind(image_id)
    .execute(&db.pool)
    .await
    .unwrap();

    run_migrations(&db.pool).await.expect("aplicar migration 2");
    let version: i32 = sqlx::query_scalar("SELECT schema_version FROM schema_info")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(version, 2);

    let script = fetch_script(&db.pool, script_id).await.unwrap().unwrap();
    assert!(
        !script.network_enabled,
        "scripts existentes devem continuar sem rede"
    );
    let execution = get_execution(&db.pool, execution_id).await.unwrap();
    assert_eq!(execution.network_mode, NetworkMode::None);
    assert_eq!(execution.status, ExecutionStatus::Succeeded);
    let versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(versions, vec![1, 2]);

    // A constraint de network_mode precisa rejeitar valores desconhecidos.
    let invalid = sqlx::query("UPDATE executions SET network_mode = 'bridge' WHERE id = $1")
        .bind(execution_id)
        .execute(&db.pool)
        .await
        .expect_err("network_mode inválido deve falhar");
    assert_eq!(
        invalid
            .as_database_error()
            .and_then(|e| e.code())
            .as_deref(),
        Some("23514")
    );
    db.cleanup().await;
}

#[tokio::test]
async fn network_permission_is_admin_controlled_idempotent_and_optimistic() {
    let db = TestDb::migrated().await;
    let config = config_with_mode(&db, NetworkMode::None);
    let (images, _) = services(&db, &config);
    let details = add_script(
        &db.pool,
        &images,
        NewScript {
            name: "permissao-rede".to_string(),
            description: None,
            content: "print('ok')\n".to_string(),
            requirements_content: String::new(),
        },
    )
    .await
    .unwrap();
    let id = details.script.id;
    assert!(
        !details.script.network_enabled,
        "novos scripts devem nascer sem permissão de rede"
    );
    let initial_lock = details.script.lock_version;

    let enabled = set_script_network_enabled(&db.pool, id, true, None)
        .await
        .expect("habilitar rede");
    assert!(enabled.network_enabled);
    assert_eq!(enabled.lock_version, initial_lock + 1);

    // Idempotente: repetir não incrementa lock nem atualiza.
    let repeated = set_script_network_enabled(&db.pool, id, true, None)
        .await
        .unwrap();
    assert_eq!(repeated.lock_version, enabled.lock_version);
    assert_eq!(repeated.updated_at, enabled.updated_at);

    // Lock obsoleto falha explicitamente.
    let conflict = set_script_network_enabled(&db.pool, id, false, Some(initial_lock))
        .await
        .expect_err("lock obsoleto");
    assert!(matches!(conflict, ScriptError::Conflict { .. }));
    assert!(
        fetch_script(&db.pool, id)
            .await
            .unwrap()
            .unwrap()
            .network_enabled
    );

    // Atualização de código preserva a permissão de rede.
    let updated = update_script(
        &db.pool,
        &images,
        id,
        UpdateScript {
            content: Some("print('v2')\n".to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(updated.script.network_enabled);
    assert_eq!(updated.script.current_version, 2);

    let disabled =
        set_script_network_enabled(&db.pool, id, false, Some(updated.script.lock_version))
            .await
            .unwrap();
    assert!(!disabled.network_enabled);

    // Script removido não pode ter rede reabilitada.
    scripts::scripts::remove_script(&db.pool, id, None)
        .await
        .unwrap();
    let removed_err = set_script_network_enabled(&db.pool, id, true, None)
        .await
        .expect_err("script removido");
    assert!(matches!(removed_err, ScriptError::NotFound(_)));
    db.cleanup().await;
}

#[tokio::test]
async fn effective_network_requires_global_mode_and_script_permission() {
    let db = TestDb::migrated().await;
    let base_config = config_with_mode(&db, NetworkMode::None);
    let (images, docker) = services(&db, &base_config);
    let network = docker
        .ensure_egress_network(EGRESS_NETWORK_NAME)
        .await
        .expect("garantir rede de egresso");
    assert_eq!(network.driver, "bridge");
    assert!(!network.internal);
    // Idempotente.
    let again = docker
        .ensure_egress_network(EGRESS_NETWORK_NAME)
        .await
        .expect("reutilizar rede");
    assert_eq!(again.name, network.name);

    // A rede criada pela aplicação tem labels e ICC desabilitado.
    let raw = Command::new("docker")
        .args(["network", "inspect", EGRESS_NETWORK_NAME])
        .output()
        .expect("docker network inspect");
    assert!(
        raw.status.success(),
        "{}",
        String::from_utf8_lossy(&raw.stderr)
    );
    let inspected: Value = serde_json::from_slice(&raw.stdout).unwrap();
    assert_eq!(inspected[0]["Driver"], "bridge");
    assert_eq!(inspected[0]["Internal"], false);
    assert_eq!(inspected[0]["Labels"]["scripts.managed"], "true");
    assert_eq!(inspected[0]["Labels"]["scripts.kind"], "egress");
    assert_eq!(
        inspected[0]["Options"]["com.docker.network.bridge.enable_icc"],
        "false"
    );

    let server = TestHttpServer::start();
    let payload = probe_payload(server.port, network.gateway.as_deref());
    let script_id = add_probe_script(&db, &images, "probe-efetivo").await;
    let root = tempdir();

    // 1. Modo global none + permissão do script true -> continua sem rede.
    set_script_network_enabled(&db.pool, script_id, true, None)
        .await
        .unwrap();
    let config_none = config_with_mode(&db, NetworkMode::None);
    let blocked_by_global = run_probe(
        &db,
        &images,
        &docker,
        &config_none,
        script_id,
        &payload,
        root.path(),
    )
    .await;
    let value = parse_probe(&blocked_by_global);
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(blocked_by_global.network_mode, NetworkMode::None);
    assert_eq!(
        get_execution(&db.pool, blocked_by_global.id)
            .await
            .unwrap()
            .network_mode,
        NetworkMode::None
    );

    // 2. Modo global egress + permissão do script false -> sem rede.
    set_script_network_enabled(&db.pool, script_id, false, None)
        .await
        .unwrap();
    let config_egress = config_with_mode(&db, NetworkMode::Egress);
    let blocked_by_script = run_probe(
        &db,
        &images,
        &docker,
        &config_egress,
        script_id,
        &payload,
        root.path(),
    )
    .await;
    let value = parse_probe(&blocked_by_script);
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(blocked_by_script.network_mode, NetworkMode::None);

    // 3. Modo global egress + permissão do script true -> acesso externo funciona.
    set_script_network_enabled(&db.pool, script_id, true, None)
        .await
        .unwrap();
    let allowed = run_probe(
        &db,
        &images,
        &docker,
        &config_egress,
        script_id,
        &payload,
        root.path(),
    )
    .await;
    let value = parse_probe(&allowed);
    assert_eq!(value["ok"], true, "{value}\nattempts={}", value["attempts"]);
    assert_eq!(allowed.network_mode, NetworkMode::Egress);
    let persisted = get_execution(&db.pool, allowed.id).await.unwrap();
    assert_eq!(persisted.network_mode, NetworkMode::Egress);
    assert_eq!(persisted.status, ExecutionStatus::Succeeded);
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);

    server.stop();
    db.cleanup().await;
}

#[tokio::test]
async fn cli_network_commands_and_history_expose_effective_policy() {
    let db = TestDb::migrated().await;
    let dir = tempdir();
    let script = write_text(dir.path(), "cli_rede.py", PROBE_SCRIPT);
    let requirements = write_text(dir.path(), "requirements.txt", "");
    let add = common::output(
        cli(&db, dir.path())
            .arg("add")
            .arg(&script)
            .arg("--requirements")
            .arg(&requirements)
            .args(["--name", "cli-rede"]),
    );
    assert_success(&add);
    let id = uuid_after(&stdout(&add), "Script cadastrado: ");
    let id_text = id.to_string();

    // Padrão: desabilitada e efetiva none.
    let status = common::output(cli(&db, dir.path()).args(["network", "status", &id_text]));
    assert_success(&status);
    let text = stdout(&status);
    assert!(text.contains("Rede: desabilitada"), "{text}");
    assert!(text.contains("Modo global: none"), "{text}");
    assert!(text.contains("Rede efetiva: none"), "{text}");

    // Habilitar com modo global none avisa e não libera efetivamente.
    let enable = common::output(cli(&db, dir.path()).args(["network", "enable", &id_text]));
    assert_success(&enable);
    let enable_text = stdout(&enable);
    assert!(enable_text.contains("Rede habilitada"), "{enable_text}");
    assert!(
        enable_text.contains("EXECUTION_NETWORK_MODE=egress"),
        "{enable_text}"
    );

    // Com modo global egress, a permissão do script passa a valer.
    let mut status_egress = cli(&db, dir.path());
    status_egress
        .env("EXECUTION_NETWORK_MODE", "egress")
        .args(["network", "status", &id_text]);
    let status_egress = common::output(status_egress);
    assert_success(&status_egress);
    let text = stdout(&status_egress);
    assert!(text.contains("Rede: habilitada"), "{text}");
    assert!(text.contains("Modo global: egress"), "{text}");
    assert!(text.contains("Rede efetiva: egress"), "{text}");

    // Listagem e show exibem a permissão.
    let list = common::output(cli(&db, dir.path()).arg("list"));
    assert_success(&list);
    assert!(stdout(&list).contains("habilitada"), "{}", stdout(&list));
    let show = common::output(cli(&db, dir.path()).args(["show", &id_text]));
    assert_success(&show);
    assert!(
        stdout(&show).contains("Rede: habilitada"),
        "{}",
        stdout(&show)
    );

    // Execução real via CLI com egress e registro no histórico.
    let network = DockerClient::new()
        .unwrap()
        .ensure_egress_network(EGRESS_NETWORK_NAME)
        .await
        .unwrap();
    let server = TestHttpServer::start();
    let payload = probe_payload(server.port, network.gateway.as_deref());
    let payload_file = write_text(dir.path(), "probe payload.json", &payload);
    let payload_arg = format!("@{}", payload_file.display());
    let mut run = cli(&db, dir.path());
    run.env("EXECUTION_NETWORK_MODE", "egress")
        .args(["run", &id_text, "--payload", &payload_arg]);
    let run = common::output(run);
    assert_success(&run);
    let run_text = stdout(&run);
    assert!(run_text.contains("Status: succeeded"), "{run_text}");
    assert!(run_text.contains(r#""ok": true"#), "{run_text}");
    let execution_id = uuid_after(&run_text, "Execução: ").to_string();

    let exec_show =
        common::output(cli(&db, dir.path()).args(["executions", "show", &execution_id]));
    assert_success(&exec_show);
    assert!(
        stdout(&exec_show).contains("Rede: egress"),
        "{}",
        stdout(&exec_show)
    );
    let exec_list =
        common::output(cli(&db, dir.path()).args(["executions", "list", "--script", &id_text]));
    assert_success(&exec_list);
    assert!(
        stdout(&exec_list).contains("egress"),
        "{}",
        stdout(&exec_list)
    );

    // Revogar a permissão volta a bloquear.
    let disable = common::output(cli(&db, dir.path()).args(["network", "disable", &id_text]));
    assert_success(&disable);
    assert!(
        stdout(&disable).contains("Rede desabilitada"),
        "{}",
        stdout(&disable)
    );
    let blocked = {
        let mut command = cli(&db, dir.path());
        command.env("EXECUTION_NETWORK_MODE", "egress").args([
            "run",
            &id_text,
            "--payload",
            &payload_arg,
        ]);
        common::output(command)
    };
    assert_success(&blocked);
    let blocked_text = stdout(&blocked);
    assert!(blocked_text.contains(r#""ok": false"#), "{blocked_text}");
    let blocked_exec = uuid_after(&blocked_text, "Execução: ");
    assert_eq!(
        get_execution(&db.pool, blocked_exec)
            .await
            .unwrap()
            .network_mode,
        NetworkMode::None
    );

    // `run` não expõe nenhuma opção de rede.
    let help = common::output(cli(&db, dir.path()).args(["run", "--help"]));
    assert_success(&help);
    let help_text = stdout(&help);
    assert!(!help_text.contains("--network"), "{help_text}");
    assert!(!help_text.contains("--internet"), "{help_text}");

    // Conflito de lock no comando administrativo é explícito.
    let enable_again = common::output(cli(&db, dir.path()).args(["network", "enable", &id_text]));
    assert_success(&enable_again);
    let stale = common::output(cli(&db, dir.path()).args([
        "network",
        "disable",
        &id_text,
        "--expected-lock-version",
        "0",
    ]));
    assert_failure(&stale);
    assert!(
        combined(&stale).contains("conflito"),
        "{}",
        combined(&stale)
    );

    let details = get_script_details(&db.pool, id, None).await.unwrap();
    assert!(details.script.network_enabled);
    server.stop();
    db.cleanup().await;
}

#[tokio::test]
async fn invalid_global_mode_fails_before_any_execution() {
    let db = TestDb::new().await;
    let dir = tempdir();
    let mut command = cli(&db, dir.path());
    command
        .env("EXECUTION_NETWORK_MODE", "host")
        .args(["db", "status"]);
    let out = common::output(command);
    assert_failure(&out);
    assert!(
        combined(&out).contains("EXECUTION_NETWORK_MODE"),
        "{}",
        combined(&out)
    );
    // Nenhum schema/tabela deve ter sido criado por configuração inválida.
    let pool = connect_pool(&db.config().database).await.unwrap();
    let tables: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM information_schema.tables WHERE table_schema = current_schema()",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(tables, 0);
    pool.close().await;
    db.cleanup().await;
}
