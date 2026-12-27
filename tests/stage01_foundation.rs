mod common;

use std::collections::HashMap;

use clap::error::ErrorKind;
use clap::Parser;
use scripts::cli::{Cli, Command};
use scripts::config::{
    Config, ConfigError, DEFAULT_DOCKER_CPUS, DEFAULT_DOCKER_MEMORY, DEFAULT_DOCKER_PIDS_LIMIT,
    DEFAULT_EXECUTION_TIMEOUT_SECS, DEFAULT_MAX_OUTPUT_SIZE, DEFAULT_MAX_PAYLOAD_SIZE,
    DEFAULT_PYTHON_IMAGE, ENV_DATABASE_URL, ENV_DEFAULT_PYTHON_IMAGE, ENV_DOCKER_CPUS,
    ENV_DOCKER_MEMORY, ENV_DOCKER_PIDS_LIMIT, ENV_EXECUTION_TIMEOUT, ENV_MAX_OUTPUT_SIZE,
    ENV_MAX_PAYLOAD_SIZE,
};

use common::{assert_failure, combined, tempdir, write_text};

const DB_URL: &str = "postgresql://demo:demo@localhost:5432/scripts_demo";

fn env_map(entries: &[(&str, &str)]) -> HashMap<String, String> {
    entries
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn parses_valid_cli_arguments() {
    let cli = Cli::try_parse_from([
        "scripts",
        "add",
        "script.py",
        "--requirements",
        "requirements.txt",
        "--name",
        "data-processor",
        "--description",
        "Processamento de dados",
    ])
    .expect("argumentos válidos");
    match cli.command {
        Command::Add(args) => {
            assert_eq!(args.script.to_string_lossy(), "script.py");
            assert_eq!(args.requirements.to_string_lossy(), "requirements.txt");
            assert_eq!(args.name.as_deref(), Some("data-processor"));
            assert_eq!(args.description.as_deref(), Some("Processamento de dados"));
        }
        other => panic!("subcomando inesperado: {other:?}"),
    }

    let cli = Cli::try_parse_from([
        "scripts",
        "run",
        "00000000-0000-0000-0000-000000000001",
        "--payload",
        r#"{"customer_id":123}"#,
    ])
    .expect("run válido");
    match cli.command {
        Command::Run(args) => {
            assert_eq!(args.payload, r#"{"customer_id":123}"#);
            assert_eq!(args.id.to_string(), "00000000-0000-0000-0000-000000000001");
        }
        other => panic!("subcomando inesperado: {other:?}"),
    }
}

#[test]
fn rejects_invalid_arguments() {
    let missing_requirements =
        Cli::try_parse_from(["scripts", "add", "script.py"]).expect_err("requirements obrigatório");
    assert_eq!(
        missing_requirements.kind(),
        ErrorKind::MissingRequiredArgument
    );

    let invalid_uuid = Cli::try_parse_from(["scripts", "show", "nao-e-uuid"])
        .expect_err("UUID inválido deve falhar");
    assert_eq!(invalid_uuid.kind(), ErrorKind::ValueValidation);

    let unknown = Cli::try_parse_from(["scripts", "comando-inexistente"])
        .expect_err("subcomando desconhecido");
    assert_eq!(unknown.kind(), ErrorKind::InvalidSubcommand);

    let invalid_status =
        Cli::try_parse_from(["scripts", "executions", "list", "--status", "desconhecido"])
            .expect_err("status inválido");
    assert!(
        matches!(
            invalid_status.kind(),
            ErrorKind::InvalidValue | ErrorKind::ValueValidation
        ),
        "tipo de erro inesperado: {:?}",
        invalid_status.kind()
    );
}

#[test]
fn help_and_version_work_without_configuration() {
    let dir = tempdir();
    let mut help = assert_cmd::Command::cargo_bin("scripts").expect("binário");
    help.current_dir(dir.path())
        .env_remove("DATABASE_URL")
        .env_remove(ENV_DEFAULT_PYTHON_IMAGE)
        .env("RUST_LOG", "warn")
        .arg("--help");
    let out = common::output(help);
    common::assert_success(&out);
    let text = common::stdout(&out);
    for expected in [
        "db",
        "add",
        "list",
        "show",
        "update",
        "run",
        "executions",
        "images",
    ] {
        assert!(
            text.contains(expected),
            "ajuda não menciona '{expected}':\n{text}"
        );
    }

    for args in [
        vec!["add", "--help"],
        vec!["db", "--help"],
        vec!["run", "--help"],
        vec!["executions", "list", "--help"],
        vec!["images", "--help"],
    ] {
        let mut command = assert_cmd::Command::cargo_bin("scripts").expect("binário");
        command
            .current_dir(dir.path())
            .env_remove("DATABASE_URL")
            .env("RUST_LOG", "warn")
            .args(args.clone());
        let out = common::output(command);
        common::assert_success(&out);
    }

    let mut version = assert_cmd::Command::cargo_bin("scripts").expect("binário");
    version
        .current_dir(dir.path())
        .env_remove("DATABASE_URL")
        .arg("--version");
    let out = common::output(version);
    common::assert_success(&out);
    assert!(common::stdout(&out).contains("scripts"));
}

#[test]
fn loads_configuration_with_documented_defaults() {
    let config = Config::from_lookup(|name| (name == ENV_DATABASE_URL).then(|| DB_URL.to_string()))
        .expect("configuração válida");
    assert_eq!(config.default_python_image, DEFAULT_PYTHON_IMAGE);
    assert_eq!(config.docker_memory.docker_arg(), DEFAULT_DOCKER_MEMORY);
    assert_eq!(config.docker_cpus, DEFAULT_DOCKER_CPUS);
    assert_eq!(config.docker_pids_limit, DEFAULT_DOCKER_PIDS_LIMIT);
    assert_eq!(
        config.execution_timeout_secs,
        DEFAULT_EXECUTION_TIMEOUT_SECS
    );
    assert_eq!(config.max_payload_size, DEFAULT_MAX_PAYLOAD_SIZE);
    assert_eq!(config.max_output_size, DEFAULT_MAX_OUTPUT_SIZE);
    assert_eq!(config.database.host, "localhost");
    assert_eq!(config.database.port, 5432);
    assert_eq!(config.database.database, "scripts_demo");
}

#[test]
fn environment_overrides_dotenv_and_dotenv_fills_missing_values() {
    let dir = tempdir();
    write_text(
        dir.path(),
        ".env",
        "DATABASE_URL=postgresql://fileuser:filepass@filehost:5433/filedb\n\
         DEFAULT_PYTHON_IMAGE=python:3.11-slim\n\
         DOCKER_MEMORY=256m\n",
    );

    let env = env_map(&[
        (ENV_DATABASE_URL, DB_URL),
        (ENV_DEFAULT_PYTHON_IMAGE, "python:3.12-slim"),
    ]);
    let config = Config::load_from_dir(dir.path(), |name| env.get(name).cloned())
        .expect("configuração com precedência");
    // Ambiente vence o .env.
    assert_eq!(config.database.host, "localhost");
    assert_eq!(config.database.database, "scripts_demo");
    assert_eq!(config.default_python_image, "python:3.12-slim");
    // Valor ausente no ambiente vem do .env.
    assert_eq!(config.docker_memory.docker_arg(), "256m");

    // Sem ambiente, o .env é a fonte.
    let from_dotenv = Config::load_from_dir(dir.path(), |_| None).expect("configuração do .env");
    assert_eq!(from_dotenv.database.host, "filehost");
    assert_eq!(from_dotenv.database.port, 5433);
    assert_eq!(from_dotenv.default_python_image, "python:3.11-slim");
}

#[test]
fn missing_required_variable_is_reported() {
    let err = Config::from_lookup(|_| None).expect_err("DATABASE_URL é obrigatória");
    match err {
        ConfigError::Missing(name) => assert_eq!(name, ENV_DATABASE_URL),
        other => panic!("erro inesperado: {other}"),
    }

    let dir = tempdir();
    write_text(
        dir.path(),
        ".env",
        &format!("DEFAULT_PYTHON_IMAGE={DEFAULT_PYTHON_IMAGE}\n"),
    );
    let err = Config::load_from_dir(dir.path(), |_| None).expect_err("sem DATABASE_URL");
    assert!(matches!(err, ConfigError::Missing(ENV_DATABASE_URL)));
}

#[test]
fn valid_optional_values_are_parsed() {
    let env = env_map(&[
        (ENV_DATABASE_URL, DB_URL),
        (ENV_DEFAULT_PYTHON_IMAGE, "python:3.12-slim"),
        (ENV_DOCKER_MEMORY, "64m"),
        (ENV_DOCKER_CPUS, "0.25"),
        (ENV_DOCKER_PIDS_LIMIT, "16"),
        (ENV_EXECUTION_TIMEOUT, "30"),
        (ENV_MAX_PAYLOAD_SIZE, "2048"),
        (ENV_MAX_OUTPUT_SIZE, "4096"),
    ]);
    let config = Config::from_lookup(|name| env.get(name).cloned()).expect("configuração válida");
    assert_eq!(config.default_python_image, "python:3.12-slim");
    assert_eq!(config.docker_memory.bytes(), 64 * 1024 * 1024);
    assert_eq!(config.docker_cpus, 0.25);
    assert_eq!(config.docker_pids_limit, 16);
    assert_eq!(config.execution_timeout_secs, 30);
    assert_eq!(config.max_payload_size, 2048);
    assert_eq!(config.max_output_size, 4096);
}

#[test]
fn secrets_are_not_exposed_in_debug_or_cli_output() {
    let secret = "ultra-secret-password-42";
    let env = env_map(&[(
        ENV_DATABASE_URL,
        &format!("postgresql://demo:{secret}@127.0.0.1:1/scripts"),
    )]);
    let config = Config::from_lookup(|name| env.get(name).cloned()).expect("configuração");
    let debug = format!("{config:?}");
    assert!(!debug.contains(secret), "Debug vazou a senha: {debug}");

    let dir = tempdir();
    let mut command = assert_cmd::Command::cargo_bin("scripts").expect("binário");
    command
        .current_dir(dir.path())
        .env(
            "DATABASE_URL",
            format!("postgresql://demo:{secret}@127.0.0.1:1/scripts"),
        )
        .env("RUST_LOG", "trace")
        .args(["db", "status"]);
    let out = common::output(command);
    assert_failure(&out);
    let all = combined(&out);
    assert!(!all.contains(secret), "saída da CLI vazou a senha:\n{all}");
}
