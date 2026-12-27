mod common;

use std::path::Path;
use std::process::Output;

use scripts::scripts::fetch_script_version;
use uuid::Uuid;

use common::{
    assert_failure, assert_success, cli, combined, stderr, stdout, tempdir, uuid_after, write_text,
    TestDb,
};

fn add_command(
    db: &TestDb,
    cwd: &Path,
    script: &Path,
    requirements: &Path,
    extra: &[&str],
) -> Output {
    let mut command = cli(db, cwd);
    command
        .arg("add")
        .arg(script)
        .arg("--requirements")
        .arg(requirements)
        .args(extra);
    common::output(command)
}

fn add_ok(db: &TestDb, cwd: &Path, script: &Path, requirements: &Path, extra: &[&str]) -> Uuid {
    let out = add_command(db, cwd, script, requirements, extra);
    assert_success(&out);
    uuid_after(&stdout(&out), "Script cadastrado: ")
}

#[tokio::test]
async fn valid_registration_default_name_listing_and_show() {
    let db = TestDb::migrated().await;
    let dir = tempdir();
    let script = write_text(
        dir.path(),
        "data_processor.py",
        "import sys\nprint('processando', file=sys.stdout)\n",
    );
    let requirements = write_text(dir.path(), "requirements.txt", "");

    let id = add_ok(
        &db,
        dir.path(),
        &script,
        &requirements,
        &[
            "--name",
            "data-processor",
            "--description",
            "Processamento de dados",
        ],
    );

    let list = common::output(cli(&db, dir.path()).arg("list"));
    assert_success(&list);
    let list_text = stdout(&list);
    assert!(list_text.contains(&id.to_string()), "{list_text}");
    assert!(list_text.contains("data-processor"), "{list_text}");
    assert!(list_text.contains("Processamento de dados"), "{list_text}");
    assert!(list_text.contains("habilitado"), "{list_text}");

    let show = common::output(cli(&db, dir.path()).args(["show", &id.to_string()]));
    assert_success(&show);
    let show_text = stdout(&show);
    assert!(show_text.contains("Nome: data-processor"), "{show_text}");
    assert!(show_text.contains("Versão atual: 1"), "{show_text}");
    assert!(
        show_text.contains("print('processando', file=sys.stdout)"),
        "{show_text}"
    );
    assert!(show_text.contains("Processamento de dados"), "{show_text}");

    // Nome padrão: nome do arquivo sem extensão.
    let script_default = write_text(dir.path(), "meu-script.py", "print('default')\n");
    let default_id = add_ok(&db, dir.path(), &script_default, &requirements, &[]);
    let list = common::output(cli(&db, dir.path()).arg("list"));
    assert_success(&list);
    let list_text = stdout(&list);
    assert!(list_text.contains(&default_id.to_string()), "{list_text}");
    assert!(list_text.contains("meu-script"), "{list_text}");

    let version = fetch_script_version(&db.pool, id, 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(version.requirements_content, "");
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM script_versions")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(total, 2);
    db.cleanup().await;
}

#[tokio::test]
async fn rejects_missing_requirements_and_invalid_files() {
    let db = TestDb::migrated().await;
    let dir = tempdir();
    let script = write_text(dir.path(), "ok.py", "print('ok')\n");
    let requirements = write_text(dir.path(), "req.txt", "");

    // --requirements é obrigatório no cadastro.
    let out = common::output(cli(&db, dir.path()).arg("add").arg(&script));
    assert_failure(&out);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("--requirements"), "{}", stderr(&out));

    // Arquivo de script inexistente.
    let out = add_command(
        &db,
        dir.path(),
        &dir.path().join("nao-existe.py"),
        &requirements,
        &[],
    );
    assert_failure(&out);
    assert!(
        combined(&out).contains("não foi possível ler"),
        "{}",
        combined(&out)
    );

    // Arquivo de requirements inexistente.
    let out = add_command(
        &db,
        dir.path(),
        &script,
        &dir.path().join("nao-existe.txt"),
        &[],
    );
    assert_failure(&out);
    assert!(
        combined(&out).contains("não foi possível ler"),
        "{}",
        combined(&out)
    );

    // Script vazio.
    let empty_script = write_text(dir.path(), "vazio.py", "  \n\t\n");
    let out = add_command(&db, dir.path(), &empty_script, &requirements, &[]);
    assert_failure(&out);
    assert!(combined(&out).contains("vazio"), "{}", combined(&out));

    // Script binário / UTF-8 inválido.
    let binary_script = dir.path().join("binario.py");
    std::fs::write(&binary_script, [0xff, 0xfe, 0x00, 0x01]).unwrap();
    let out = add_command(&db, dir.path(), &binary_script, &requirements, &[]);
    assert_failure(&out);
    assert!(combined(&out).contains("UTF-8"), "{}", combined(&out));

    // Requirements binário.
    let binary_req = dir.path().join("binario.txt");
    std::fs::write(&binary_req, [0xff, 0xfe]).unwrap();
    let out = add_command(&db, dir.path(), &script, &binary_req, &[]);
    assert_failure(&out);
    assert!(combined(&out).contains("UTF-8"), "{}", combined(&out));

    // Diretório no lugar de arquivo.
    let directory = dir.path().join("pasta");
    std::fs::create_dir(&directory).unwrap();
    let out = add_command(&db, dir.path(), &directory, &requirements, &[]);
    assert_failure(&out);
    assert!(
        combined(&out).contains("arquivo regular"),
        "{}",
        combined(&out)
    );

    // Nenhum cadastro inválido pode ter sido persistido.
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM scripts")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);

    // Requirements vazio é válido (ambiente sem dependências extras).
    let valid_id = add_ok(
        &db,
        dir.path(),
        &script,
        &requirements,
        &["--name", "sem-deps"],
    );
    assert!(fetch_script_version(&db.pool, valid_id, 1)
        .await
        .unwrap()
        .is_some());
    db.cleanup().await;
}

#[tokio::test]
async fn updates_create_new_versions_and_preserve_old_content() {
    let db = TestDb::migrated().await;
    let dir = tempdir();
    let v1_file = write_text(dir.path(), "v1.py", "print('versao-1')\n");
    let req1 = write_text(dir.path(), "req1.txt", "");
    let id = add_ok(&db, dir.path(), &v1_file, &req1, &["--name", "versionado"]);
    let id_text = id.to_string();

    // Atualização apenas de código.
    let v2_file = write_text(dir.path(), "v2.py", "print('versao-2')\n");
    let update = common::output(
        cli(&db, dir.path())
            .args(["update", &id_text])
            .arg(&v2_file),
    );
    assert_success(&update);
    assert!(
        stdout(&update).contains("Nova versão criada: 2"),
        "{}",
        stdout(&update)
    );

    let show2 = common::output(cli(&db, dir.path()).args(["show", &id_text]));
    assert_success(&show2);
    let show2_text = stdout(&show2);
    assert!(show2_text.contains("Versão exibida: 2"), "{show2_text}");
    assert!(show2_text.contains("print('versao-2')"), "{show2_text}");
    assert!(!show2_text.contains("print('versao-1')"), "{show2_text}");

    let show1 = common::output(cli(&db, dir.path()).args(["show", &id_text, "--version", "1"]));
    assert_success(&show1);
    let show1_text = stdout(&show1);
    assert!(show1_text.contains("Versão exibida: 1"), "{show1_text}");
    assert!(show1_text.contains("print('versao-1')"), "{show1_text}");
    assert_eq!(
        fetch_script_version(&db.pool, id, 1)
            .await
            .unwrap()
            .unwrap()
            .content,
        "print('versao-1')\n"
    );
    assert_eq!(
        fetch_script_version(&db.pool, id, 2)
            .await
            .unwrap()
            .unwrap()
            .content,
        "print('versao-2')\n"
    );

    // Atualização apenas de dependências.
    let req2 = write_text(dir.path(), "req2.txt", "# dependencia-atualizada\n");
    let update = common::output(
        cli(&db, dir.path())
            .args(["update", &id_text, "--requirements"])
            .arg(&req2),
    );
    assert_success(&update);
    assert!(
        stdout(&update).contains("Nova versão criada: 3"),
        "{}",
        stdout(&update)
    );

    let v1 = fetch_script_version(&db.pool, id, 1)
        .await
        .unwrap()
        .unwrap();
    let v2 = fetch_script_version(&db.pool, id, 2)
        .await
        .unwrap()
        .unwrap();
    let v3 = fetch_script_version(&db.pool, id, 3)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(v3.content, "print('versao-2')\n");
    assert_eq!(v3.requirements_content, "# dependencia-atualizada\n");
    assert_eq!(v1.image_id, v2.image_id, "código não recria o ambiente");
    assert_ne!(
        v2.image_id, v3.image_id,
        "requirements novos geram outro ambiente"
    );
    assert_ne!(v2.requirements_hash, v3.requirements_hash);
    assert_eq!(v1.content, "print('versao-1')\n");

    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM script_versions WHERE script_id = $1")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(count, 3);

    // Nenhum arquivo/requirements informado.
    let no_args = common::output(cli(&db, dir.path()).args(["update", &id_text]));
    assert_failure(&no_args);
    assert!(
        combined(&no_args).contains("informe"),
        "{}",
        combined(&no_args)
    );
    db.cleanup().await;
}

#[tokio::test]
async fn stale_expected_lock_version_fails_loudly() {
    let db = TestDb::migrated().await;
    let dir = tempdir();
    let v1 = write_text(dir.path(), "a.py", "print(1)\n");
    let v2 = write_text(dir.path(), "b.py", "print(2)\n");
    let v3 = write_text(dir.path(), "c.py", "print(3)\n");
    let req = write_text(dir.path(), "req.txt", "");
    let id = add_ok(&db, dir.path(), &v1, &req, &["--name", "lock-cli"]);
    let id_text = id.to_string();

    let first = common::output(
        cli(&db, dir.path())
            .args(["update", &id_text])
            .arg(&v2)
            .args(["--expected-lock-version", "0"]),
    );
    assert_success(&first);

    let second = common::output(
        cli(&db, dir.path())
            .args(["update", &id_text])
            .arg(&v3)
            .args(["--expected-lock-version", "0"]),
    );
    assert_failure(&second);
    assert!(
        combined(&second).contains("conflito"),
        "{}",
        combined(&second)
    );

    let show = common::output(cli(&db, dir.path()).args(["show", &id_text]));
    assert_success(&show);
    let text = stdout(&show);
    assert!(text.contains("Versão atual: 2"), "{text}");
    assert!(text.contains("print(2)"), "{text}");
    assert!(!text.contains("print(3)"), "{text}");
    db.cleanup().await;
}

#[tokio::test]
async fn disable_blocks_execution_and_enable_restores_it() {
    let db = TestDb::migrated().await;
    let dir = tempdir();
    let script = write_text(dir.path(), "executavel.py", "print('executou')\n");
    let req = write_text(dir.path(), "req.txt", "");
    let id = add_ok(&db, dir.path(), &script, &req, &["--name", "executavel"]);
    let id_text = id.to_string();

    let disable = common::output(cli(&db, dir.path()).args(["disable", &id_text]));
    assert_success(&disable);
    assert!(
        stdout(&disable).contains("desabilitado"),
        "{}",
        stdout(&disable)
    );
    let list = common::output(cli(&db, dir.path()).arg("list"));
    assert_success(&list);
    assert!(stdout(&list).contains("desabilitado"), "{}", stdout(&list));

    let blocked = common::output(cli(&db, dir.path()).args(["run", &id_text, "--payload", "{}"]));
    assert_failure(&blocked);
    assert!(
        combined(&blocked).contains("desabilitado"),
        "{}",
        combined(&blocked)
    );
    let history = common::output(cli(&db, dir.path()).arg("executions").arg("list"));
    assert_success(&history);
    assert!(
        stdout(&history).contains("Nenhuma execução encontrada"),
        "{}",
        stdout(&history)
    );

    let enable = common::output(cli(&db, dir.path()).args(["enable", &id_text]));
    assert_success(&enable);
    let list = common::output(cli(&db, dir.path()).arg("list"));
    assert_success(&list);
    assert!(stdout(&list).contains("habilitado"), "{}", stdout(&list));

    let run = common::output(cli(&db, dir.path()).args(["run", &id_text, "--payload", "{}"]));
    assert_success(&run);
    let run_text = stdout(&run);
    assert!(run_text.contains("Status: succeeded"), "{run_text}");
    assert!(run_text.contains("executou"), "{run_text}");

    // Desabilitar de novo é idempotente.
    let d1 = common::output(cli(&db, dir.path()).args(["disable", &id_text]));
    assert_success(&d1);
    let d2 = common::output(cli(&db, dir.path()).args(["disable", &id_text]));
    assert_success(&d2);
    db.cleanup().await;
}

#[tokio::test]
async fn removal_preserves_history_and_allows_idempotent_removal() {
    let db = TestDb::migrated().await;
    let dir = tempdir();
    let script = write_text(dir.path(), "historico.py", "print('historico')\n");
    let req = write_text(dir.path(), "req.txt", "");
    let id = add_ok(&db, dir.path(), &script, &req, &[]);
    let id_text = id.to_string();

    let run = common::output(cli(&db, dir.path()).args(["run", &id_text, "--payload", "{}"]));
    assert_success(&run);
    let execution_id = uuid_after(&stdout(&run), "Execução: ");

    let remove = common::output(cli(&db, dir.path()).args(["remove", &id_text]));
    assert_success(&remove);
    assert!(
        stdout(&remove).contains("removido logicamente"),
        "{}",
        stdout(&remove)
    );

    let list = common::output(cli(&db, dir.path()).arg("list"));
    assert_success(&list);
    assert!(!stdout(&list).contains(&id_text), "{}", stdout(&list));

    let list_all = common::output(cli(&db, dir.path()).args(["list", "--all"]));
    assert_success(&list_all);
    let list_all_text = stdout(&list_all);
    assert!(list_all_text.contains(&id_text), "{list_all_text}");
    assert!(list_all_text.contains("removido"), "{list_all_text}");

    let show = common::output(cli(&db, dir.path()).args(["show", &id_text]));
    assert_success(&show);
    assert!(
        stdout(&show).contains("print('historico')"),
        "{}",
        stdout(&show)
    );

    let history =
        common::output(cli(&db, dir.path()).args(["executions", "list", "--script", &id_text]));
    assert_success(&history);
    assert!(
        stdout(&history).contains(&execution_id.to_string()),
        "{}",
        stdout(&history)
    );

    let execution = common::output(cli(&db, dir.path()).args([
        "executions",
        "show",
        &execution_id.to_string(),
    ]));
    assert_success(&execution);
    assert!(
        stdout(&execution).contains("historico"),
        "{}",
        stdout(&execution)
    );

    let blocked = common::output(cli(&db, dir.path()).args(["run", &id_text, "--payload", "{}"]));
    assert_failure(&blocked);

    // Remoção repetida é idempotente e não apaga versões/execuções.
    let remove_again = common::output(cli(&db, dir.path()).args(["remove", &id_text]));
    assert_success(&remove_again);
    let versions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM script_versions WHERE script_id = $1")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let executions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM executions WHERE script_id = $1")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(versions, 1);
    assert_eq!(executions, 1);

    // Nome pode ser reutilizado após remoção lógica.
    let new_id = add_ok(&db, dir.path(), &script, &req, &[]);
    assert_ne!(new_id, id);
    db.cleanup().await;
}

#[tokio::test]
async fn show_unknown_script_fails() {
    let db = TestDb::migrated().await;
    let dir = tempdir();
    let out =
        common::output(cli(&db, dir.path()).args(["show", "00000000-0000-0000-0000-000000000000"]));
    assert_failure(&out);
    assert!(
        combined(&out).contains("não encontrado"),
        "{}",
        combined(&out)
    );
    db.cleanup().await;
}
