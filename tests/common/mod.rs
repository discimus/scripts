#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use scripts::config::{ByteSize, Config, ENV_DATABASE_URL};
use scripts::database::{connect_url, run_migrations};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use tempfile::TempDir;
use url::Url;
use uuid::Uuid;

pub const TEST_BASE_URL: &str =
    "postgresql://scripts:scripts_test_password@127.0.0.1:55432/scripts_test";

pub fn base_database_url() -> String {
    std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| TEST_BASE_URL.to_string())
}

/// Banco de teste isolado por schema (`search_path`), com URL própria para
/// processos CLI externos. O schema é removido em `cleanup`.
pub struct TestDb {
    pub pool: PgPool,
    pub admin_pool: PgPool,
    pub url: String,
    pub admin_url: String,
    pub schema: String,
}

impl TestDb {
    pub async fn new() -> Self {
        let admin_url = base_database_url();
        let admin_pool = match connect_admin(&admin_url).await {
            Ok(pool) => pool,
            Err(first_error) => {
                let text = first_error.to_string().to_ascii_lowercase();
                let auth_or_catalog_error = text.contains("password authentication")
                    || text.contains("database") && text.contains("does not exist");
                // Com o banco padrão de teste indisponível, tenta provisionar o
                // container descartável automaticamente (quando Docker está disponível).
                if std::env::var_os("TEST_DATABASE_URL").is_none() && !auth_or_catalog_error {
                    provision_default_test_postgres().await.unwrap_or_else(|e| {
                        panic!(
                            "PostgreSQL de teste indisponível em {admin_url}: {e}. \
                             Inicie o banco de teste (veja README, seção Testes) ou defina TEST_DATABASE_URL."
                        )
                    })
                } else {
                    panic!(
                        "PostgreSQL de teste indisponível em {admin_url}: {first_error}. \
                         Inicie o banco de teste (veja README, seção Testes) ou defina TEST_DATABASE_URL."
                    )
                }
            }
        };
        let schema = format!("test_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(&admin_pool)
            .await
            .expect("criar schema de teste");

        let mut url = Url::parse(&admin_url).expect("TEST_DATABASE_URL válida");
        let preserved: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(key, _)| key != "options")
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        url.set_query(None);
        {
            let mut query = url.query_pairs_mut();
            for (key, value) in preserved {
                query.append_pair(&key, &value);
            }
            query.append_pair("options", &format!("-c search_path={schema}"));
        }
        let url = url.to_string();
        let pool = connect_url(&url)
            .await
            .expect("conectar ao schema de teste");
        // Garante que todas as conexões do pool usam o schema isolado.
        let current_schema: String = sqlx::query_scalar("SELECT current_schema()")
            .fetch_one(&pool)
            .await
            .expect("consultar current_schema");
        assert_eq!(
            current_schema, schema,
            "search_path não foi aplicado pela URL"
        );

        Self {
            pool,
            admin_pool,
            url,
            admin_url,
            schema,
        }
    }

    /// Cria o banco isolado e aplica as migrations embutidas.
    pub async fn migrated() -> Self {
        let db = Self::new().await;
        run_migrations(&db.pool)
            .await
            .expect("aplicar migrations de teste");
        db
    }

    pub fn config(&self) -> Config {
        let mut config = Config::from_lookup(|name| {
            if name == ENV_DATABASE_URL {
                Some(self.url.clone())
            } else {
                None
            }
        })
        .expect("configuração de teste válida");
        config.execution_timeout_secs = 10;
        config
    }

    pub async fn cleanup(self) {
        self.pool.close().await;
        let sql = format!("DROP SCHEMA IF EXISTS {} CASCADE", self.schema);
        let _ = sqlx::query(&sql).execute(&self.admin_pool).await;
        self.admin_pool.close().await;
    }
}

async fn connect_admin(url: &str) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(3)
        .acquire_timeout(Duration::from_secs(5))
        .connect(url)
        .await
}

/// Provisiona o PostgreSQL descartável de testes usando Docker quando o banco
/// padrão em 127.0.0.1:55432 não está acessível. Vários binários de teste podem
/// chamar isto em paralelo: conflitos de nome/porta são ignorados e a conexão é
/// tentada novamente até o servidor ficar pronto.
async fn provision_default_test_postgres() -> Result<PgPool, sqlx::Error> {
    use std::process::Stdio;
    use tokio::process::Command;

    let _ = Command::new("docker")
        .args(["start", "scripts-postgres-test"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    let _ = Command::new("docker")
        .args([
            "run",
            "-d",
            "--name",
            "scripts-postgres-test",
            "-e",
            "POSTGRES_USER=scripts",
            "-e",
            "POSTGRES_PASSWORD=scripts_test_password",
            "-e",
            "POSTGRES_DB=scripts_test",
            "-p",
            "127.0.0.1:55432:5432",
            "postgres:17-alpine",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;

    // Aguarda o PostgreSQL aceitar conexões (até ~60s, incluindo pull inicial).
    let mut last_error = None;
    for _ in 0..120 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        match connect_admin(TEST_BASE_URL).await {
            Ok(pool) => return Ok(pool),
            Err(err) => last_error = Some(err),
        }
    }
    Err(last_error.unwrap_or_else(|| sqlx::Error::Protocol("tempo esgotado".to_string())))
}

pub fn write_text(dir: &Path, name: &str, content: &str) -> PathBuf {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("criar diretório do arquivo de teste");
    }
    std::fs::write(&path, content).expect("escrever arquivo de teste");
    path
}

pub fn tempdir() -> TempDir {
    tempfile::tempdir().expect("criar diretório temporário de teste")
}

/// Configuração explícita de limites usada em testes de execução.
pub fn with_limits(config: &mut Config, memory: &str, cpus: f64, pids: i64, timeout: u64) {
    config.docker_memory =
        ByteSize::parse(memory, "DOCKER_MEMORY").expect("memória de teste válida");
    config.docker_cpus = cpus;
    config.docker_pids_limit = pids;
    config.execution_timeout_secs = timeout;
}

/// Comando CLI externo apontando para o banco de teste isolado.
pub fn cli(db: &TestDb, cwd: &Path) -> assert_cmd::Command {
    let mut command = assert_cmd::Command::cargo_bin("scripts").expect("binário scripts compilado");
    command
        .current_dir(cwd)
        .env("DATABASE_URL", &db.url)
        .env("DEFAULT_PYTHON_IMAGE", "python:3.13-slim")
        .env("DOCKER_MEMORY", "128m")
        .env("DOCKER_CPUS", "0.5")
        .env("DOCKER_PIDS_LIMIT", "32")
        .env("EXECUTION_TIMEOUT", "10")
        .env("MAX_PAYLOAD_SIZE", "1048576")
        .env("MAX_OUTPUT_SIZE", "1048576")
        .env("RUST_LOG", "warn");
    command
}

pub trait CommandOutputExt {
    fn command_mut(&mut self) -> &mut assert_cmd::Command;
}

impl CommandOutputExt for assert_cmd::Command {
    fn command_mut(&mut self) -> &mut assert_cmd::Command {
        self
    }
}

impl CommandOutputExt for &mut assert_cmd::Command {
    fn command_mut(&mut self) -> &mut assert_cmd::Command {
        self
    }
}

/// Aceita tanto um `Command` próprio quanto o `&mut Command` retornado por
/// encadeamentos como `cli(...).args([...])`.
pub fn output<C: CommandOutputExt>(mut command: C) -> Output {
    command
        .command_mut()
        .output()
        .expect("executar processo CLI")
}

pub fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[track_caller]
pub fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "comando falhou (código {:?})\n--- stdout ---\n{}\n--- stderr ---\n{}",
        output.status.code(),
        stdout(output),
        stderr(output)
    );
}

#[track_caller]
pub fn assert_failure(output: &Output) {
    assert!(
        !output.status.success(),
        "comando deveria falhar, mas retornou sucesso\n--- stdout ---\n{}\n--- stderr ---\n{}",
        stdout(output),
        stderr(output)
    );
}

#[track_caller]
pub fn uuid_after(text: &str, prefix: &str) -> Uuid {
    let line = text
        .lines()
        .find(|line| line.trim_start().starts_with(prefix))
        .unwrap_or_else(|| panic!("linha com prefixo '{prefix}' não encontrada em:\n{text}"));
    let value = line.trim_start()[prefix.len()..].trim();
    Uuid::parse_str(value)
        .unwrap_or_else(|e| panic!("UUID inválido após '{prefix}': '{value}' ({e})"))
}

pub fn combined(output: &Output) -> String {
    format!("{}\n{}", stdout(output), stderr(output))
}
