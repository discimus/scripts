mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use scripts::common::docker::DockerClient;
use scripts::config::{Config, NetworkMode};
use scripts::execution::container::{execute_container, ContainerTermination, ExecutionLimits};
use scripts::execution::payload::PreparedWorkspace;
use scripts::execution::recovery::MANAGED_LABEL;
use scripts::execution::{get_execution, run_script, ExecutionRecord, ExecutionStatus};
use scripts::images::ImageService;
use scripts::scripts::{add_script, NewScript};
use serde_json::{json, Value};
use uuid::Uuid;

use common::{tempdir, with_limits, TestDb};

async fn run_script_with_config(
    db: &TestDb,
    config: &Config,
    name: &str,
    script: &str,
    payload: &str,
    temp_root: &Path,
) -> (ExecutionRecord, DockerClient) {
    let docker = DockerClient::new().expect("cliente Docker");
    let images = ImageService::new(db.pool.clone(), docker.clone(), config);
    let details = add_script(
        &db.pool,
        &images,
        NewScript {
            name: name.to_string(),
            description: None,
            content: script.to_string(),
            requirements_content: String::new(),
        },
    )
    .await
    .expect("cadastrar script de execução");
    let record = run_script(
        &db.pool,
        &images,
        &docker,
        config,
        details.script.id,
        payload,
        Some(temp_root),
    )
    .await
    .expect("executar script");
    (record, docker)
}

async fn assert_cleaned(
    db: &TestDb,
    docker: &DockerClient,
    record: &ExecutionRecord,
    temp_root: &Path,
) {
    let persisted = get_execution(&db.pool, record.id)
        .await
        .expect("registro persistido");
    assert_eq!(persisted.status, record.status);
    assert_eq!(
        std::fs::read_dir(temp_root).unwrap().count(),
        0,
        "workspace temporário não foi limpo"
    );
    let containers = docker
        .list_containers_by_label(MANAGED_LABEL)
        .await
        .expect("listar containers gerenciados");
    for container in containers {
        if let Ok(Some(labels)) = docker.inspect_container_labels(&container).await {
            assert_ne!(
                labels.get("scripts.execution_id").map(String::as_str),
                Some(record.id.to_string().as_str()),
                "container da execução {} não foi removido",
                record.id
            );
        }
    }
}

#[tokio::test]
async fn successful_execution_captures_streams_exit_code_and_duration() {
    let db = TestDb::migrated().await;
    let config = db.config();
    let root = tempdir();
    let script = "import sys\nprint('saida-padrao')\nprint('aviso-stderr', file=sys.stderr)\n";
    let (record, docker) =
        run_script_with_config(&db, &config, "sucesso", script, "{}", root.path()).await;

    assert_eq!(record.status, ExecutionStatus::Succeeded);
    assert_eq!(record.exit_code, Some(0));
    assert_eq!(record.stdout.trim(), "saida-padrao");
    assert_eq!(record.stderr.trim(), "aviso-stderr");
    assert!(record.duration_ms.unwrap() >= 0);
    assert!(record.started_at.is_some());
    assert!(record.finished_at.is_some());
    assert!(record.error.is_none());
    assert_eq!(record.script_version, 1);
    assert_cleaned(&db, &docker, &record, root.path()).await;
    db.cleanup().await;
}

#[tokio::test]
async fn execution_reads_payload_from_workspace() {
    let db = TestDb::migrated().await;
    let config = db.config();
    let root = tempdir();
    let script = r#"
import json
with open('/workspace/payload.json', encoding='utf-8') as f:
    payload = json.load(f)
print(payload['cliente']['nome'], payload['itens'][1]['valor'])
"#;
    let payload = r#"{"cliente":{"nome":"José"},"itens":[{"valor":1},{"valor":42}]}"#;
    let (record, docker) =
        run_script_with_config(&db, &config, "payload-direto", script, payload, root.path()).await;
    assert_eq!(
        record.status,
        ExecutionStatus::Succeeded,
        "stderr: {}",
        record.stderr
    );
    assert_eq!(record.stdout.trim(), "José 42");
    assert_eq!(
        record.payload,
        json!({"cliente":{"nome":"José"},"itens":[{"valor":1},{"valor":42}]})
    );
    assert_cleaned(&db, &docker, &record, root.path()).await;
    db.cleanup().await;
}

#[tokio::test]
async fn script_exception_and_nonzero_exit_are_failures() {
    let db = TestDb::migrated().await;
    let config = db.config();

    let root_a = tempdir();
    let (exception, docker) = run_script_with_config(
        &db,
        &config,
        "excecao",
        "raise ValueError('falha-controlada')\n",
        "{}",
        root_a.path(),
    )
    .await;
    assert_eq!(exception.status, ExecutionStatus::Failed);
    assert_ne!(exception.exit_code, Some(0));
    assert!(exception.exit_code.is_some());
    assert!(
        exception.stderr.contains("ValueError"),
        "{}",
        exception.stderr
    );
    assert!(exception.error.as_deref().unwrap_or("").contains("código"));
    assert_cleaned(&db, &docker, &exception, root_a.path()).await;

    let root_b = tempdir();
    let script = "import sys\nprint('saida')\nprint('erro', file=sys.stderr)\nsys.exit(3)\n";
    let (exited, docker) =
        run_script_with_config(&db, &config, "exit-code", script, "{}", root_b.path()).await;
    assert_eq!(exited.status, ExecutionStatus::Failed);
    assert_eq!(exited.exit_code, Some(3));
    assert_eq!(exited.stdout.trim(), "saida");
    assert_eq!(exited.stderr.trim(), "erro");
    assert_cleaned(&db, &docker, &exited, root_b.path()).await;
    db.cleanup().await;
}

#[tokio::test]
async fn infinite_loop_is_killed_by_application_timeout() {
    let db = TestDb::migrated().await;
    let mut config = db.config();
    with_limits(&mut config, "128m", 0.5, 32, 2);
    let root = tempdir();
    let script = "import time\nprint('inicio', flush=True)\nwhile True:\n    time.sleep(0.2)\n";
    let started = Instant::now();
    let (record, docker) =
        run_script_with_config(&db, &config, "loop-infinito", script, "{}", root.path()).await;
    let wall = started.elapsed();

    assert_eq!(record.status, ExecutionStatus::Timeout);
    assert!(
        record.error.as_deref().unwrap_or("").contains("timeout"),
        "{:?}",
        record.error
    );
    assert!(record.finished_at.is_some());
    let duration = record.duration_ms.unwrap();
    assert!(
        duration >= 1_500,
        "timeout ocorreu cedo demais: {duration}ms"
    );
    assert!(duration < 12_000, "timeout demorou demais: {duration}ms");
    assert!(
        wall < Duration::from_secs(20),
        "container não foi encerrado: {wall:?}"
    );
    assert!(record.stdout.contains("inicio"), "{}", record.stdout);
    assert_cleaned(&db, &docker, &record, root.path()).await;
    db.cleanup().await;
}

#[tokio::test]
async fn memory_limit_is_enforced() {
    let db = TestDb::migrated().await;
    let mut config = db.config();
    with_limits(&mut config, "64m", 0.5, 32, 15);
    let root = tempdir();
    let script = r#"
try:
    data = bytearray(256 * 1024 * 1024)
    for i in range(0, len(data), 4096):
        data[i] = 1
    print("alocou-memoria-demais")
except MemoryError:
    print("memory-error", flush=True)
    raise SystemExit(42)
"#;
    let (record, docker) =
        run_script_with_config(&db, &config, "limite-memoria", script, "{}", root.path()).await;

    assert_eq!(
        record.status,
        ExecutionStatus::Failed,
        "stdout={} stderr={}",
        record.stdout,
        record.stderr
    );
    assert!(
        matches!(record.exit_code, Some(code) if code != 0),
        "exit={:?}",
        record.exit_code
    );
    assert!(
        record.exit_code == Some(42)
            || record.exit_code == Some(137)
            || record.stderr.contains("MemoryError"),
        "exit={:?} stderr={}",
        record.exit_code,
        record.stderr
    );
    assert!(!record.stdout.contains("alocou-memoria-demais"));
    assert_cleaned(&db, &docker, &record, root.path()).await;
    db.cleanup().await;
}

#[tokio::test]
async fn cpu_limit_is_enforced() {
    let db = TestDb::migrated().await;
    let mut config = db.config();
    with_limits(&mut config, "128m", 0.2, 32, 10);
    let root = tempdir();
    let script = r#"
import time
start = time.monotonic()
cpu_start = time.process_time()
while time.monotonic() - start < 2.0:
    pass
print(f"{time.process_time() - cpu_start:.3f}")
"#;
    let (record, docker) =
        run_script_with_config(&db, &config, "limite-cpu", script, "{}", root.path()).await;
    assert_eq!(
        record.status,
        ExecutionStatus::Succeeded,
        "stderr: {}",
        record.stderr
    );
    let cpu_seconds: f64 = record.stdout.trim().parse().expect("tempo de CPU");
    // Com 0.2 CPU e 2s de parede, o esperado é ~0.4s de CPU. Sem limite seria ~2s.
    assert!(cpu_seconds > 0.02, "cpu medida baixa demais: {cpu_seconds}");
    assert!(
        cpu_seconds < 1.2,
        "limite de CPU não parece aplicado: {cpu_seconds}s de CPU em 2s de parede"
    );
    assert_cleaned(&db, &docker, &record, root.path()).await;
    db.cleanup().await;
}

#[tokio::test]
async fn pids_limit_is_enforced() {
    let db = TestDb::migrated().await;
    let mut config = db.config();
    with_limits(&mut config, "128m", 0.5, 16, 15);
    let root = tempdir();
    let script = r#"
import os, sys, time
children = []
try:
    for _ in range(64):
        pid = os.fork()
        if pid == 0:
            time.sleep(30)
            os._exit(0)
        children.append(pid)
except OSError as exc:
    print(f"fork_failed {len(children)} {exc.errno}", flush=True)
    raise SystemExit(7)
print("sem_limite", flush=True)
raise SystemExit(0)
"#;
    let (record, docker) =
        run_script_with_config(&db, &config, "limite-pids", script, "{}", root.path()).await;
    assert_eq!(
        record.status,
        ExecutionStatus::Failed,
        "stdout={} stderr={}",
        record.stdout,
        record.stderr
    );
    assert_eq!(
        record.exit_code,
        Some(7),
        "stdout={} stderr={}",
        record.stdout,
        record.stderr
    );
    assert!(record.stdout.contains("fork_failed"), "{}", record.stdout);
    let count: usize = record
        .stdout
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .expect("contagem de filhos");
    assert!(count < 32, "PIDs não foram limitados: {count}");
    assert_cleaned(&db, &docker, &record, root.path()).await;
    db.cleanup().await;
}

#[tokio::test]
async fn network_is_disabled_by_default() {
    let db = TestDb::migrated().await;
    let config = db.config();
    let root = tempdir();
    let script = r#"
import socket
try:
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.settimeout(2)
    s.connect(("1.1.1.1", 80))
    print("network_available")
except OSError as exc:
    print("network_blocked", exc.errno)
"#;
    let (record, docker) =
        run_script_with_config(&db, &config, "sem-rede", script, "{}", root.path()).await;
    assert_eq!(
        record.status,
        ExecutionStatus::Succeeded,
        "stderr: {}",
        record.stderr
    );
    assert!(
        record.stdout.contains("network_blocked"),
        "{}",
        record.stdout
    );
    assert!(
        !record.stdout.contains("network_available"),
        "{}",
        record.stdout
    );
    assert_cleaned(&db, &docker, &record, root.path()).await;
    db.cleanup().await;
}

#[tokio::test]
async fn runs_as_non_root_with_readonly_filesystem_no_caps_and_no_docker_socket() {
    let db = TestDb::migrated().await;
    let config = db.config();
    let root = tempdir();
    let script = r#"
import json, os

def try_write(path):
    try:
        with open(path, "w") as f:
            f.write("x")
        return "writable"
    except OSError:
        return "readonly"

status = {}
with open("/proc/self/status") as f:
    for line in f:
        if line.startswith("CapEff:"):
            status["capeff"] = line.split(":", 1)[1].strip()
        if line.startswith("NoNewPrivs:"):
            status["nonewprivs"] = int(line.split(":", 1)[1].strip())
        if line.startswith("Seccomp:"):
            status["seccomp"] = line.split(":", 1)[1].strip()
result = {
    "uid": os.getuid(),
    "gid": os.getgid(),
    "etc": try_write("/etc/scripts-evil"),
    "workspace": try_write("/workspace/scripts-evil"),
    "root": try_write("/root/scripts-evil"),
    "tmp": try_write("/tmp/scripts-allowed"),
    "docker_sock": os.path.exists("/var/run/docker.sock"),
    **status,
}
print(json.dumps(result))
"#;
    let (record, docker) =
        run_script_with_config(&db, &config, "isolamento", script, "{}", root.path()).await;
    assert_eq!(
        record.status,
        ExecutionStatus::Succeeded,
        "stderr: {}",
        record.stderr
    );
    let result: Value = serde_json::from_str(record.stdout.trim()).expect("JSON de isolamento");
    assert_eq!(result["uid"], 65534, "{result}");
    assert_eq!(result["gid"], 65534, "{result}");
    assert_eq!(result["etc"], "readonly", "{result}");
    assert_eq!(result["workspace"], "readonly", "{result}");
    assert_eq!(result["root"], "readonly", "{result}");
    assert_eq!(result["tmp"], "writable", "{result}");
    assert_eq!(result["docker_sock"], false, "{result}");
    assert_eq!(result["capeff"], "0000000000000000", "{result}");
    assert_eq!(result["nonewprivs"], 1, "{result}");
    // O perfil seccomp padrão do Docker é aplicado mesmo sem passar
    // explicitamente --security-opt seccomp=... (modo 2 = filtro).
    assert_eq!(result["seccomp"], "2", "{result}");
    assert_cleaned(&db, &docker, &record, root.path()).await;
    db.cleanup().await;
}

#[tokio::test]
async fn output_size_is_limited_in_memory_and_in_history() {
    let db = TestDb::migrated().await;
    let mut config = db.config();
    config.max_output_size = 100;
    let root = tempdir();
    let script = r#"
import sys
sys.stdout.write("A" * 10000)
sys.stderr.write("B" * 10000)
"#;
    let (record, docker) =
        run_script_with_config(&db, &config, "limite-saida", script, "{}", root.path()).await;
    assert_eq!(
        record.status,
        ExecutionStatus::Succeeded,
        "stderr: {}",
        record.stderr
    );
    assert!(
        record.stdout.len() <= 100,
        "stdout com {} bytes",
        record.stdout.len()
    );
    assert!(
        record.stderr.len() <= 100,
        "stderr com {} bytes",
        record.stderr.len()
    );
    assert_eq!(record.stdout, "A".repeat(100));
    assert_eq!(record.stderr, "B".repeat(100));
    let persisted = get_execution(&db.pool, record.id).await.unwrap();
    assert!(persisted.stdout.len() <= 100);
    assert!(persisted.stderr.len() <= 100);
    assert_cleaned(&db, &docker, &record, root.path()).await;

    // Corte no meio de caractere multibyte não pode exceder o limite em bytes.
    let mut config = db.config();
    config.max_output_size = 51;
    let root = tempdir();
    let (record, docker) = run_script_with_config(
        &db,
        &config,
        "limite-saida-unicode",
        "print('é' * 200)\n",
        "{}",
        root.path(),
    )
    .await;
    assert_eq!(
        record.status,
        ExecutionStatus::Succeeded,
        "stderr: {}",
        record.stderr
    );
    assert!(
        record.stdout.len() <= 51,
        "stdout com {} bytes",
        record.stdout.len()
    );
    assert!(record.stdout.chars().all(|c| c == 'é' || c == '\n'));
    assert_cleaned(&db, &docker, &record, root.path()).await;
    db.cleanup().await;
}

fn direct_limits(timeout: u64) -> ExecutionLimits {
    ExecutionLimits {
        memory: "64m".to_string(),
        cpus: "0.5".to_string(),
        pids_limit: 16,
        timeout_secs: timeout,
        max_output_size: 1024,
    }
}

#[tokio::test]
async fn distinguishes_docker_infrastructure_from_container_start_errors() {
    // Docker Engine indisponível: erro de infraestrutura.
    let unavailable_root = tempdir();
    let workspace = PreparedWorkspace::create(
        unavailable_root.path(),
        Uuid::new_v4(),
        "print('nunca executa')\n",
        "{}",
    )
    .expect("workspace");
    let unavailable = DockerClient::with_options("docker".into(), Some("tcp://127.0.0.1:1".into()))
        .expect("cliente com host inválido");
    let run = execute_container(
        &unavailable,
        "scripts-env:qualquer",
        Uuid::new_v4(),
        Uuid::new_v4(),
        "stage8-scope",
        NetworkMode::None,
        workspace.dir(),
        &direct_limits(5),
    )
    .await;
    assert!(
        matches!(
            run.termination,
            ContainerTermination::InfrastructureError(_)
        ),
        "{:?}",
        run.termination
    );
    workspace.close().unwrap();

    // Container não inicia (imagem inexistente): erro de inicialização, não de infraestrutura.
    let root = tempdir();
    let workspace = PreparedWorkspace::create(root.path(), Uuid::new_v4(), "print(1)\n", "{}")
        .expect("workspace");
    let docker = DockerClient::new().expect("Docker");
    let execution_id = Uuid::new_v4();
    let run = execute_container(
        &docker,
        "scripts-env:nao-existe-stage8",
        execution_id,
        Uuid::new_v4(),
        "stage8-scope",
        NetworkMode::None,
        workspace.dir(),
        &direct_limits(5),
    )
    .await;
    assert!(
        matches!(run.termination, ContainerTermination::StartError(_)),
        "{:?}",
        run.termination
    );
    workspace.close().unwrap();
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}
