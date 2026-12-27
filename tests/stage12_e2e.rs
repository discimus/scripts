mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use scripts::common::docker::DockerClient;
use scripts::execution::recovery::MANAGED_LABEL;
use uuid::Uuid;

use common::{
    assert_failure, assert_success, cli, stdout, tempdir, uuid_after, write_text, TestDb,
};

fn add_via_cli(
    db: &TestDb,
    cwd: &Path,
    name: &str,
    script: &Path,
    requirements: &Path,
) -> (Uuid, Uuid) {
    let out = common::output(
        cli(db, cwd)
            .arg("add")
            .arg(script)
            .arg("--requirements")
            .arg(requirements)
            .args(["--name", name, "--description", "cenário end-to-end"]),
    );
    assert_success(&out);
    let text = stdout(&out);
    let script_id = uuid_after(&text, "Script cadastrado: ");
    let image_id = uuid_after(&text, "Imagem: ");
    (script_id, image_id)
}

fn run_via_cli(
    db: &TestDb,
    cwd: &Path,
    script_id: Uuid,
    payload_args: &[&str],
    envs: &[(&str, &str)],
) -> std::process::Output {
    let mut command = cli(db, cwd);
    for (key, value) in envs {
        command.env(key, value);
    }
    command
        .args(["run", &script_id.to_string()])
        .args(payload_args);
    common::output(command)
}

async fn assert_no_execution_artifacts(execution_id: Uuid) {
    let docker = DockerClient::new().expect("Docker");
    let label = execution_id.to_string();
    for container in docker
        .list_containers_by_label(MANAGED_LABEL)
        .await
        .unwrap()
    {
        if let Ok(Some(labels)) = docker.inspect_container_labels(&container).await {
            assert_ne!(
                labels.get("scripts.execution_id").map(String::as_str),
                Some(label.as_str()),
                "container órfão encontrado para a execução {execution_id}"
            );
        }
    }
    let prefix = format!("scripts-exec-{execution_id}-");
    let temp = std::env::temp_dir();
    if let Ok(entries) = std::fs::read_dir(temp) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with(&prefix),
                "workspace temporário abandonado: {name}"
            );
        }
    }
}

#[tokio::test]
async fn full_flow_with_dependencies_payload_file_update_and_history() {
    let db = TestDb::new().await;
    let dir = tempdir();
    let work = dir.path().join("trabalho");
    std::fs::create_dir_all(&work).unwrap();

    // 1-2. Inicializar schema com migration explícita.
    let migrate = common::output(cli(&db, dir.path()).args(["db", "migrate"]));
    assert_success(&migrate);
    assert!(
        stdout(&migrate).contains("Migrations aplicadas: 2"),
        "{}",
        stdout(&migrate)
    );

    // 3. Cadastrar script Python com dependência real (six).
    let script_v1 = write_text(
        &work,
        "data_processor.py",
        r#"
import json
import six

with open('/workspace/payload.json', encoding='utf-8') as f:
    payload = json.load(f)
print(json.dumps({
    "version": 1,
    "six": six.__version__,
    "message": payload["message"],
    "n": payload["n"],
    "nested": payload["nested"]["x"],
}, ensure_ascii=False, sort_keys=True))
"#,
    );
    let requirements = write_text(&work, "requirements.txt", "six==1.16.0\n");
    let (script_id, image_id) =
        add_via_cli(&db, dir.path(), "data-processor", &script_v1, &requirements);
    let script_id_text = script_id.to_string();

    // 4-5. Executar com payload em arquivo (caminho com espaços).
    let payload_path = write_text(
        &work,
        "payloads/meu payload.json",
        r#"{ "message": "olá mundo", "n": 7, "nested": { "x": 42 } }"#,
    );
    let payload_arg = format!("@{}", payload_path.display());
    let run_v1 = run_via_cli(
        &db,
        dir.path(),
        script_id,
        &["--payload", &payload_arg],
        &[],
    );
    assert_success(&run_v1);
    let run_v1_text = stdout(&run_v1);
    assert!(run_v1_text.contains("Status: succeeded"), "{run_v1_text}");
    assert!(run_v1_text.contains(r#""six": "1.16.0""#), "{run_v1_text}");
    assert!(run_v1_text.contains(r#""version": 1"#), "{run_v1_text}");
    assert!(
        run_v1_text.contains(r#""message": "olá mundo""#),
        "{run_v1_text}"
    );
    assert!(run_v1_text.contains(r#""nested": 42"#), "{run_v1_text}");
    assert!(
        !run_v1_text.contains("payload.json"),
        "caminho original não deve ser ecoado: {run_v1_text}"
    );
    let exec_v1 = uuid_after(&run_v1_text, "Execução: ");

    // 7. Consultar histórico.
    let history = common::output(cli(&db, dir.path()).args([
        "executions",
        "list",
        "--script",
        &script_id_text,
    ]));
    assert_success(&history);
    assert!(
        stdout(&history).contains(&exec_v1.to_string()),
        "{}",
        stdout(&history)
    );

    let exec_show =
        common::output(cli(&db, dir.path()).args(["executions", "show", &exec_v1.to_string()]));
    assert_success(&exec_show);
    let exec_show_text = stdout(&exec_show);
    assert!(
        exec_show_text.contains("Status: succeeded"),
        "{exec_show_text}"
    );
    assert!(
        exec_show_text.contains("Versão exata: 1"),
        "{exec_show_text}"
    );
    assert!(
        exec_show_text.contains(r#""message":"olá mundo""#),
        "{exec_show_text}"
    );
    assert!(
        exec_show_text.contains(r#""six": "1.16.0""#),
        "{exec_show_text}"
    );

    // 8-10. Atualizar o script e executar a nova versão.
    let script_v2 = write_text(
        &work,
        "data_processor_v2.py",
        r#"
import json
import six

with open('/workspace/payload.json', encoding='utf-8') as f:
    payload = json.load(f)
print(json.dumps({
    "version": 2,
    "six": six.__version__,
    "message": payload["message"],
}, ensure_ascii=False, sort_keys=True))
"#,
    );
    let update = common::output(
        cli(&db, dir.path())
            .args(["update", &script_id_text])
            .arg(&script_v2),
    );
    assert_success(&update);
    assert!(
        stdout(&update).contains("Nova versão criada: 2"),
        "{}",
        stdout(&update)
    );

    let run_v2 = run_via_cli(
        &db,
        dir.path(),
        script_id,
        &["--payload", r#"{"message":"segunda execução"}"#],
        &[],
    );
    assert_success(&run_v2);
    let run_v2_text = stdout(&run_v2);
    assert!(run_v2_text.contains("Status: succeeded"), "{run_v2_text}");
    assert!(run_v2_text.contains(r#""version": 2"#), "{run_v2_text}");
    assert!(run_v2_text.contains(r#""six": "1.16.0""#), "{run_v2_text}");
    let exec_v2 = uuid_after(&run_v2_text, "Execução: ");
    assert_ne!(exec_v1, exec_v2);

    // 11. Versão anterior continua disponível e o histórico aponta para a versão exata.
    let show_v1 =
        common::output(cli(&db, dir.path()).args(["show", &script_id_text, "--version", "1"]));
    assert_success(&show_v1);
    let show_v1_text = stdout(&show_v1);
    assert!(show_v1_text.contains("Versão exibida: 1"), "{show_v1_text}");
    assert!(show_v1_text.contains(r#""version": 1"#), "{show_v1_text}");
    assert!(!show_v1_text.contains(r#""version": 2"#), "{show_v1_text}");

    let show_current = common::output(cli(&db, dir.path()).args(["show", &script_id_text]));
    assert_success(&show_current);
    assert!(
        stdout(&show_current).contains("Versão exibida: 2"),
        "{}",
        stdout(&show_current)
    );

    let old_exec_show =
        common::output(cli(&db, dir.path()).args(["executions", "show", &exec_v1.to_string()]));
    assert_success(&old_exec_show);
    assert!(
        stdout(&old_exec_show).contains("Versão exata: 1"),
        "{}",
        stdout(&old_exec_show)
    );
    let new_exec_show =
        common::output(cli(&db, dir.path()).args(["executions", "show", &exec_v2.to_string()]));
    assert_success(&new_exec_show);
    assert!(
        stdout(&new_exec_show).contains("Versão exata: 2"),
        "{}",
        stdout(&new_exec_show)
    );

    let history = common::output(cli(&db, dir.path()).args([
        "executions",
        "list",
        "--script",
        &script_id_text,
    ]));
    assert_success(&history);
    let history_text = stdout(&history);
    assert!(
        history_text.contains(&exec_v1.to_string()),
        "{history_text}"
    );
    assert!(
        history_text.contains(&exec_v2.to_string()),
        "{history_text}"
    );

    let versions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM script_versions WHERE script_id = $1")
            .bind(script_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(versions, 2);

    // 12. Consultar imagens e ambientes.
    let images_list = common::output(cli(&db, dir.path()).args(["images", "list"]));
    assert_success(&images_list);
    assert!(
        stdout(&images_list).contains(&image_id.to_string()),
        "{}",
        stdout(&images_list)
    );
    let image_inspect =
        common::output(cli(&db, dir.path()).args(["images", "inspect", &image_id.to_string()]));
    assert_success(&image_inspect);
    let image_text = stdout(&image_inspect);
    assert!(
        image_text.contains("Estado do build: ready"),
        "{image_text}"
    );
    assert!(
        image_text.contains("Disponível no Docker Engine local: sim"),
        "{image_text}"
    );
    assert!(image_text.contains("data-processor"), "{image_text}");

    assert_no_execution_artifacts(exec_v1).await;
    assert_no_execution_artifacts(exec_v2).await;
    db.cleanup().await;
}

#[tokio::test]
async fn scripts_exception_timeout_network_and_filesystem_attempts() {
    let db = TestDb::migrated().await;
    let dir = tempdir();
    let work = dir.path().join("scripts");
    std::fs::create_dir_all(&work).unwrap();
    let requirements = write_text(&work, "requirements.txt", "");

    // Retorno simples.
    let simple = write_text(&work, "simples.py", "print('retorno-simples')\n");
    let (simple_id, _) = add_via_cli(&db, dir.path(), "simples", &simple, &requirements);
    let run = run_via_cli(&db, dir.path(), simple_id, &[], &[]);
    assert_success(&run);
    assert!(
        stdout(&run).contains("Status: succeeded"),
        "{}",
        stdout(&run)
    );
    assert!(stdout(&run).contains("retorno-simples"), "{}", stdout(&run));
    let simple_exec = uuid_after(&stdout(&run), "Execução: ");

    // Exceção Python.
    let exception = write_text(&work, "excecao.py", "raise RuntimeError('falha-e2e')\n");
    let (exception_id, _) = add_via_cli(&db, dir.path(), "excecao", &exception, &requirements);
    let run = run_via_cli(&db, dir.path(), exception_id, &[], &[]);
    assert_failure(&run);
    let run_text = stdout(&run);
    assert!(run_text.contains("Status: failed"), "{run_text}");
    assert!(run_text.contains("RuntimeError: falha-e2e"), "{run_text}");
    let exception_exec = uuid_after(&run_text, "Execução: ");
    let show = common::output(cli(&db, dir.path()).args([
        "executions",
        "show",
        &exception_exec.to_string(),
    ]));
    assert_success(&show);
    assert!(
        stdout(&show).contains("Status: failed"),
        "{}",
        stdout(&show)
    );
    assert!(stdout(&show).contains("RuntimeError"), "{}", stdout(&show));

    // Loop infinito com timeout da aplicação.
    let endless = write_text(
        &work,
        "infinito.py",
        "import time\nwhile True:\n    time.sleep(0.2)\n",
    );
    let (endless_id, _) = add_via_cli(&db, dir.path(), "infinito", &endless, &requirements);
    let started = Instant::now();
    let run = run_via_cli(
        &db,
        dir.path(),
        endless_id,
        &[],
        &[("EXECUTION_TIMEOUT", "2")],
    );
    assert_failure(&run);
    let elapsed = started.elapsed();
    let run_text = stdout(&run);
    assert!(run_text.contains("Status: timeout"), "{run_text}");
    assert!(
        elapsed < Duration::from_secs(20),
        "timeout demorou {elapsed:?}"
    );
    let timeout_exec = uuid_after(&run_text, "Execução: ");
    let by_status =
        common::output(cli(&db, dir.path()).args(["executions", "list", "--status", "timeout"]));
    assert_success(&by_status);
    assert!(
        stdout(&by_status).contains(&timeout_exec.to_string()),
        "{}",
        stdout(&by_status)
    );

    // Tentativa de acesso à rede.
    let network = write_text(
        &work,
        "rede.py",
        r#"
import socket
try:
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.settimeout(2)
    s.connect(("1.1.1.1", 80))
    print("rede-disponivel")
except OSError:
    print("rede-bloqueada")
"#,
    );
    let (network_id, _) = add_via_cli(&db, dir.path(), "rede", &network, &requirements);
    let run = run_via_cli(&db, dir.path(), network_id, &[], &[]);
    assert_success(&run);
    let run_text = stdout(&run);
    assert!(run_text.contains("Status: succeeded"), "{run_text}");
    assert!(run_text.contains("rede-bloqueada"), "{run_text}");
    assert!(!run_text.contains("rede-disponivel"), "{run_text}");
    let network_exec = uuid_after(&run_text, "Execução: ");

    // Tentativa de escrita no filesystem.
    let filesystem = write_text(
        &work,
        "filesystem.py",
        r#"
result = []
for path in ("/etc/e2e-evil", "/workspace/e2e-evil"):
    try:
        with open(path, "w") as f:
            f.write("x")
        result.append(path + ":escrita")
    except OSError:
        result.append(path + ":protegido")
print(" ".join(result))
"#,
    );
    let (filesystem_id, _) = add_via_cli(&db, dir.path(), "filesystem", &filesystem, &requirements);
    let run = run_via_cli(&db, dir.path(), filesystem_id, &[], &[]);
    assert_success(&run);
    let run_text = stdout(&run);
    assert!(run_text.contains("Status: succeeded"), "{run_text}");
    assert!(run_text.contains("/etc/e2e-evil:protegido"), "{run_text}");
    assert!(
        run_text.contains("/workspace/e2e-evil:protegido"),
        "{run_text}"
    );
    assert!(!run_text.contains(":escrita"), "{run_text}");
    let filesystem_exec = uuid_after(&run_text, "Execução: ");

    for execution in [
        simple_exec,
        exception_exec,
        timeout_exec,
        network_exec,
        filesystem_exec,
    ] {
        assert_no_execution_artifacts(execution).await;
    }
    let _ = filesystem_id;
    db.cleanup().await;
}

#[tokio::test]
async fn excessive_resource_consumption_is_contained() {
    let db = TestDb::migrated().await;
    let dir = tempdir();
    let script = write_text(
        dir.path(),
        "recursos.py",
        r#"
try:
    data = bytearray(256 * 1024 * 1024)
    for i in range(0, len(data), 4096):
        data[i] = 1
    print("alocou-demais")
except MemoryError:
    print("memoria-limitada", flush=True)
    raise SystemExit(42)
"#,
    );
    let requirements = write_text(dir.path(), "requirements.txt", "");
    let (id, _) = add_via_cli(&db, dir.path(), "recursos", &script, &requirements);

    let run = run_via_cli(
        &db,
        dir.path(),
        id,
        &[],
        &[("DOCKER_MEMORY", "64m"), ("EXECUTION_TIMEOUT", "15")],
    );
    assert_failure(&run);
    let text = stdout(&run);
    assert!(text.contains("Status: failed"), "{text}");
    assert!(!text.contains("Status: succeeded"), "{text}");
    assert!(!text.contains("alocou-demais"), "{text}");
    assert!(
        text.contains("Exit code: 42") || text.contains("Exit code: 137"),
        "exit code inesperado:\n{text}"
    );
    let execution = uuid_after(&text, "Execução: ");
    assert_no_execution_artifacts(execution).await;
    db.cleanup().await;
}

#[tokio::test]
async fn two_independent_cli_instances_share_the_same_database() {
    let db = TestDb::migrated().await;
    let install_a = tempdir();
    let install_b = tempdir();

    let script = write_text(
        install_a.path(),
        "compartilhado.py",
        "import json\nwith open('/workspace/payload.json') as f:\n    p = json.load(f)\nprint('instancia', p.get('n'))\n",
    );
    let requirements = write_text(install_a.path(), "requirements.txt", "");
    let out = common::output(
        cli(&db, install_a.path())
            .arg("add")
            .arg(&script)
            .arg("--requirements")
            .arg(&requirements)
            .args(["--name", "entre-instalacoes"]),
    );
    assert_success(&out);
    let id = uuid_after(&stdout(&out), "Script cadastrado: ").to_string();

    // A segunda instalação enxerga o script criado pela primeira.
    let list_b = common::output(cli(&db, install_b.path()).arg("list"));
    assert_success(&list_b);
    assert!(
        stdout(&list_b).contains("entre-instalacoes"),
        "{}",
        stdout(&list_b)
    );
    assert!(stdout(&list_b).contains(&id), "{}", stdout(&list_b));

    // Executa pela segunda instalação.
    let run_b =
        common::output(cli(&db, install_b.path()).args(["run", &id, "--payload", r#"{"n":1}"#]));
    assert_success(&run_b);
    assert!(stdout(&run_b).contains("instancia 1"), "{}", stdout(&run_b));
    let exec_1 = uuid_after(&stdout(&run_b), "Execução: ");

    // Atualiza pela segunda instalação e executa pela primeira.
    let script_v2 = write_text(
        install_b.path(),
        "compartilhado_v2.py",
        "import json\nwith open('/workspace/payload.json') as f:\n    p = json.load(f)\nprint('instancia-v2', p.get('n'))\n",
    );
    let update = common::output(
        cli(&db, install_b.path())
            .args(["update", &id])
            .arg(&script_v2),
    );
    assert_success(&update);
    assert!(
        stdout(&update).contains("Nova versão criada: 2"),
        "{}",
        stdout(&update)
    );

    let list_a = common::output(cli(&db, install_a.path()).arg("list"));
    assert_success(&list_a);
    assert!(stdout(&list_a).contains(&id), "{}", stdout(&list_a));

    let run_a =
        common::output(cli(&db, install_a.path()).args(["run", &id, "--payload", r#"{"n":2}"#]));
    assert_success(&run_a);
    let run_a_text = stdout(&run_a);
    assert!(run_a_text.contains("instancia-v2 2"), "{run_a_text}");
    assert!(run_a_text.contains("versão 2"), "{run_a_text}");
    let exec_2 = uuid_after(&run_a_text, "Execução: ");

    // Ambas as execuções, de processos/instalações diferentes, estão no histórico compartilhado.
    let history =
        common::output(cli(&db, install_b.path()).args(["executions", "list", "--script", &id]));
    assert_success(&history);
    let history_text = stdout(&history);
    assert!(history_text.contains(&exec_1.to_string()), "{history_text}");
    assert!(history_text.contains(&exec_2.to_string()), "{history_text}");

    assert_no_execution_artifacts(exec_1).await;
    assert_no_execution_artifacts(exec_2).await;
    db.cleanup().await;
}
