mod common;

use scripts::common::docker::DockerClient;
use scripts::execution::payload::{parse_payload, PayloadError, PayloadOrigin, PreparedWorkspace};
use scripts::execution::{run_script, ExecutionStatus};
use scripts::images::ImageService;
use scripts::scripts::{add_script, NewScript};
use serde_json::json;
use uuid::Uuid;

use common::{tempdir, write_text, TestDb};

#[test]
fn accepts_direct_json_and_normalizes_it_consistently() {
    let parsed = parse_payload(
        r#"{ "b": 2, "a": { "z": 1, "y": [true, null, "x"] } }"#,
        1024,
    )
    .expect("JSON direto válido");
    assert_eq!(parsed.origin, PayloadOrigin::Inline);
    assert_eq!(
        parsed.canonical_json,
        r#"{"a":{"y":[true,null,"x"],"z":1},"b":2}"#
    );
    assert_eq!(parsed.value, json!({"a":{"y":[true,null,"x"],"z":1},"b":2}));

    // A mesma estrutura com outra formatação produz o mesmo JSON canônico.
    let other = parse_payload("{\"b\":2,\"a\":{\"y\":[true,null,\"x\"],\"z\":1}}", 1024).unwrap();
    assert_eq!(parsed.canonical_json, other.canonical_json);
}

#[test]
fn rejects_invalid_direct_json_and_empty_input() {
    for input in ["{", "{\"a\":}", "não é json", "1 2", "{\"a\": NaN}", "   "] {
        let err = parse_payload(input, 1024).expect_err("JSON inválido deve falhar");
        if input.trim().is_empty() {
            assert!(matches!(err, PayloadError::Empty), "{err:?}");
        } else {
            assert!(matches!(err, PayloadError::InvalidJson(_)), "{err:?}");
        }
    }
}

#[test]
fn accepts_file_payload_including_paths_with_spaces() {
    let dir = tempdir();
    let path = write_text(
        dir.path(),
        "pasta com espaços/payload teste.json",
        r#"{ "cliente": { "id": 123 }, "ação": "criar" }"#,
    );
    let input = format!("@{}", path.display());
    let parsed = parse_payload(&input, 1024).expect("arquivo válido");
    assert_eq!(parsed.origin, PayloadOrigin::File);
    assert_eq!(
        parsed.canonical_json,
        r#"{"ação":"criar","cliente":{"id":123}}"#
    );
    // O caminho de origem não é incorporado ao conteúdo canônico.
    assert!(!parsed.canonical_json.contains("payload teste"));
    assert!(!parsed.canonical_json.contains(&path.display().to_string()));
}

#[test]
fn reports_missing_empty_and_invalid_file_payloads() {
    let dir = tempdir();
    let missing = dir.path().join("nao existe.json");
    let err = parse_payload(&format!("@{}", missing.display()), 1024).expect_err("arquivo ausente");
    assert!(matches!(err, PayloadError::FileRead { .. }), "{err:?}");

    let empty = write_text(dir.path(), "vazio.json", "");
    let err = parse_payload(&format!("@{}", empty.display()), 1024).expect_err("arquivo vazio");
    assert!(matches!(err, PayloadError::Empty), "{err:?}");

    let whitespace = write_text(dir.path(), "espacos.json", " \n\t ");
    let err = parse_payload(&format!("@{}", whitespace.display()), 1024).unwrap_err();
    assert!(matches!(err, PayloadError::Empty), "{err:?}");

    let invalid = write_text(dir.path(), "invalido.json", "{quebrado");
    let err = parse_payload(&format!("@{}", invalid.display()), 1024).unwrap_err();
    assert!(matches!(err, PayloadError::InvalidJson(_)), "{err:?}");

    let binary = dir.path().join("binario.json");
    std::fs::write(&binary, [0xff, 0xfe]).unwrap();
    let err = parse_payload(&format!("@{}", binary.display()), 1024).unwrap_err();
    assert!(matches!(err, PayloadError::InvalidJson(_)), "{err:?}");

    let directory = dir.path().join("pasta");
    std::fs::create_dir(&directory).unwrap();
    let err = parse_payload(&format!("@{}", directory.display()), 1024).unwrap_err();
    assert!(matches!(err, PayloadError::NotAFile { .. }), "{err:?}");

    let err = parse_payload("@", 1024).unwrap_err();
    assert!(matches!(err, PayloadError::FileRead { .. }), "{err:?}");
}

#[test]
fn preserves_unicode_and_nested_structures() {
    let parsed = parse_payload(
        r#"{"nome":"José 🚀","cidade":"São Paulo","níveis":{"ação":{"itens":[1,2,{"ok":true}]}}}"#,
        4096,
    )
    .expect("unicode válido");
    assert!(parsed.canonical_json.contains("José 🚀"));
    assert!(parsed.canonical_json.contains("São Paulo"));
    let value: serde_json::Value = serde_json::from_str(&parsed.canonical_json).unwrap();
    assert_eq!(value["níveis"]["ação"]["itens"][2]["ok"], true);
    assert_eq!(parsed.source_size_bytes, parsed.canonical_json.len());
}

#[test]
fn enforces_maximum_payload_size_for_inline_and_file_inputs() {
    let dir = tempdir();
    let exactly_two = parse_payload("{}", 2).expect("limite inclusivo");
    assert_eq!(exactly_two.canonical_json, "{}");

    let err = parse_payload(r#"{"a":1}"#, 4).expect_err("inline acima do limite");
    match err {
        PayloadError::TooLarge { size, max } => {
            assert_eq!(size, 7);
            assert_eq!(max, 4);
        }
        other => panic!("erro inesperado: {other:?}"),
    }

    let file = write_text(dir.path(), "grande.json", r#"{"a":"0123456789"}"#);
    let err =
        parse_payload(&format!("@{}", file.display()), 8).expect_err("arquivo acima do limite");
    assert!(
        matches!(err, PayloadError::TooLarge { max: 8, .. }),
        "{err:?}"
    );
}

#[test]
fn creates_payload_and_script_files_in_workspace_and_cleans_up() {
    let root = tempdir();
    let id = Uuid::new_v4();
    let workspace = PreparedWorkspace::create(root.path(), id, "print('oi')\n", r#"{"a":1}"#)
        .expect("criar workspace");

    let dir = workspace.dir().to_path_buf();
    assert!(dir.starts_with(root.path()));
    let dir_name = dir.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        dir_name.starts_with(&format!("scripts-exec-{id}-")),
        "{dir_name}"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.script_path()).unwrap(),
        "print('oi')\n"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.payload_path()).unwrap(),
        r#"{"a":1}"#
    );
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, vec!["payload.json", "script.py"]);

    workspace.close().expect("limpar workspace");
    assert!(
        !dir.exists(),
        "diretório temporário deveria ter sido removido"
    );
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn execution_receives_only_canonical_payload_and_original_path_is_not_shared() {
    let db = TestDb::migrated().await;
    let config = db.config();
    let docker = DockerClient::new().expect("Docker");
    let images = ImageService::new(db.pool.clone(), docker.clone(), &config);
    let script = r#"
import json, os
with open('/workspace/payload.json', encoding='utf-8') as f:
    data = json.load(f)
print(json.dumps({"files": sorted(os.listdir('/workspace')), "data": data}, ensure_ascii=False, sort_keys=True))
"#;
    let details = add_script(
        &db.pool,
        &images,
        NewScript {
            name: "payload-file".to_string(),
            description: None,
            content: script.to_string(),
            requirements_content: String::new(),
        },
    )
    .await
    .expect("cadastrar script");

    let input_dir = tempdir();
    let payload_path = write_text(
        input_dir.path(),
        "pasta com espaços/meu payload.json",
        r#"{ "nome": "João", "itens": [1, { "x": "ç" }] }"#,
    );
    let input = format!("@{}", payload_path.display());
    // O diretório de trabalho da execução também pode conter espaços no caminho.
    let run_root_parent = tempdir();
    let run_root = run_root_parent.path().join("temp com espaços");
    std::fs::create_dir(&run_root).unwrap();
    let record = run_script(
        &db.pool,
        &images,
        &docker,
        &config,
        details.script.id,
        &input,
        Some(&run_root),
    )
    .await
    .expect("executar com payload em arquivo");

    assert_eq!(
        record.status,
        ExecutionStatus::Succeeded,
        "stderr: {}",
        record.stderr
    );
    let printed: serde_json::Value =
        serde_json::from_str(record.stdout.trim()).expect("stdout JSON");
    assert_eq!(printed["files"], json!(["payload.json", "script.py"]));
    assert_eq!(
        printed["data"],
        json!({"nome":"João","itens":[1,{"x":"ç"}]})
    );
    assert_eq!(record.payload, json!({"nome":"João","itens":[1,{"x":"ç"}]}));
    assert!(
        !record.stdout.contains("pasta com espaços"),
        "{}",
        record.stdout
    );
    assert!(
        !record.stdout.contains(&payload_path.display().to_string()),
        "{}",
        record.stdout
    );

    // O diretório temporário da execução foi limpo.
    assert_eq!(
        std::fs::read_dir(&run_root).unwrap().count(),
        0,
        "workspace temporário abandonado após a execução"
    );
    db.cleanup().await;
}
