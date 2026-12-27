use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use clap::{Args, Parser, Subcommand};
use sqlx::PgPool;
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

use crate::common::docker::DockerClient;
use crate::common::read_utf8_file;
use crate::config::Config;
use crate::database::{
    connect_pool, database_status, migration_status, run_migrations, DatabaseError, MIGRATOR,
};
use crate::execution::{
    get_execution, list_executions, recover_orphans, run_script, ExecutionFilter, ExecutionRecord,
    ExecutionStatus,
};
use crate::images::{ImageRecord, ImageService, ImageStatus};
use crate::scripts::{
    add_script, derive_script_name, get_script_details, list_scripts, remove_script,
    set_script_enabled, set_script_network_enabled, update_script, NewScript, ScriptDetails,
    UpdateScript,
};

#[derive(Debug, Parser)]
#[command(
    name = "scripts",
    version,
    about = "Versiona e executa scripts Python em containers Docker isolados",
    long_about = "CLI para cadastrar, versionar, gerenciar e executar scripts Python em containers Docker isolados, usando PostgreSQL como fonte persistente de dados."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Gerencia conexão, estado e migrations do PostgreSQL
    Db {
        #[command(subcommand)]
        command: DbCommand,
    },
    /// Cadastra um script Python e seu arquivo de requirements
    Add(AddArgs),
    /// Lista scripts cadastrados
    List(ListArgs),
    /// Exibe detalhes de um script e de uma versão
    Show(ShowArgs),
    /// Atualiza o código e/ou as dependências, criando uma nova versão
    Update(UpdateArgs),
    /// Habilita a execução de um script
    Enable(ToggleArgs),
    /// Desabilita a execução de um script
    Disable(ToggleArgs),
    /// Gerencia a permissão administrativa de rede por script
    Network {
        #[command(subcommand)]
        command: NetworkCommand,
    },
    /// Remove logicamente um script, preservando o histórico
    Remove(RemoveArgs),
    /// Executa uma versão do script em um container isolado
    Run(RunArgs),
    /// Consulta o histórico de execuções
    Executions {
        #[command(subcommand)]
        command: ExecutionsCommand,
    },
    /// Inspeciona e limpa ambientes Docker gerenciados
    Images {
        #[command(subcommand)]
        command: ImagesCommand,
    },
    /// Recupera containers órfãos, execuções interrompidas e temporários abandonados
    Recover,
}

#[derive(Debug, Subcommand)]
pub enum DbCommand {
    /// Verifica a conectividade e o estado do schema sem aplicar migrations
    Status,
    /// Aplica explicitamente as migrations pendentes com advisory lock
    Migrate,
}

#[derive(Debug, Args)]
pub struct AddArgs {
    /// Arquivo Python a cadastrar
    pub script: PathBuf,
    /// Arquivo de requirements (obrigatório)
    #[arg(long)]
    pub requirements: PathBuf,
    /// Nome do script (padrão: nome do arquivo sem extensão)
    #[arg(long)]
    pub name: Option<String>,
    /// Descrição opcional
    #[arg(long)]
    pub description: Option<String>,
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// Inclui scripts removidos logicamente
    #[arg(long)]
    pub all: bool,
}

#[derive(Debug, Args)]
pub struct ShowArgs {
    pub id: Uuid,
    /// Versão específica (padrão: versão atual)
    #[arg(long)]
    pub version: Option<i32>,
}

#[derive(Debug, Args)]
pub struct UpdateArgs {
    pub id: Uuid,
    /// Novo arquivo Python (opcional se --requirements for informado)
    pub script: Option<PathBuf>,
    /// Novo arquivo de requirements
    #[arg(long)]
    pub requirements: Option<PathBuf>,
    /// Falha com conflito se a versão de bloqueio atual for diferente
    #[arg(long)]
    pub expected_lock_version: Option<i64>,
}

#[derive(Debug, Args)]
pub struct ToggleArgs {
    pub id: Uuid,
    #[arg(long)]
    pub expected_lock_version: Option<i64>,
}

#[derive(Debug, Subcommand)]
pub enum NetworkCommand {
    /// Permite que o script use a rede de egresso quando o modo global for egress
    Enable(ToggleArgs),
    /// Revoga a permissão de rede do script
    Disable(ToggleArgs),
    /// Exibe a permissão e a rede efetiva do script na configuração atual
    Status { id: Uuid },
}

#[derive(Debug, Args)]
pub struct RemoveArgs {
    pub id: Uuid,
    #[arg(long)]
    pub expected_lock_version: Option<i64>,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    pub id: Uuid,
    /// JSON direto ou @caminho/para/payload.json
    #[arg(long, default_value = "{}", allow_hyphen_values = true)]
    pub payload: String,
}

#[derive(Debug, Subcommand)]
pub enum ExecutionsCommand {
    /// Lista execuções, opcionalmente filtrando por script ou status
    List(ExecutionsListArgs),
    /// Exibe todos os detalhes de uma execução
    Show { execution_id: Uuid },
}

#[derive(Debug, Args)]
pub struct ExecutionsListArgs {
    #[arg(long)]
    pub script: Option<Uuid>,
    /// pending, running, succeeded, failed, timeout ou infra_error
    #[arg(long)]
    pub status: Option<ExecutionStatus>,
    #[arg(long)]
    pub limit: Option<i64>,
}

#[derive(Debug, Subcommand)]
pub enum ImagesCommand {
    /// Lista imagens gerenciadas e sua disponibilidade local
    List,
    /// Exibe detalhes de uma imagem e os scripts associados
    Inspect { image_id: Uuid },
    /// Remove imagens sem nenhuma versão ou execução associada
    Cleanup,
}

pub fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .try_init();
}

pub async fn execute(cli: Cli, config: Config) -> Result<ExitCode> {
    match cli.command {
        Command::Db { command } => match command {
            DbCommand::Status => db_status(&config).await,
            DbCommand::Migrate => db_migrate(&config).await,
        },
        Command::Add(args) => cmd_add(&config, args).await,
        Command::List(args) => cmd_list(&config, args).await,
        Command::Show(args) => cmd_show(&config, args).await,
        Command::Update(args) => cmd_update(&config, args).await,
        Command::Enable(args) => cmd_toggle(&config, args, true).await,
        Command::Disable(args) => cmd_toggle(&config, args, false).await,
        Command::Network { command } => match command {
            NetworkCommand::Enable(args) => cmd_network_toggle(&config, args, true).await,
            NetworkCommand::Disable(args) => cmd_network_toggle(&config, args, false).await,
            NetworkCommand::Status { id } => cmd_network_status(&config, id).await,
        },
        Command::Remove(args) => cmd_remove(&config, args).await,
        Command::Run(args) => cmd_run(&config, args).await,
        Command::Executions { command } => match command {
            ExecutionsCommand::List(args) => cmd_executions_list(&config, args).await,
            ExecutionsCommand::Show { execution_id } => {
                cmd_executions_show(&config, execution_id).await
            }
        },
        Command::Images { command } => match command {
            ImagesCommand::List => cmd_images_list(&config).await,
            ImagesCommand::Inspect { image_id } => cmd_images_inspect(&config, image_id).await,
            ImagesCommand::Cleanup => cmd_images_cleanup(&config).await,
        },
        Command::Recover => cmd_recover(&config).await,
    }
}

async fn connect(config: &Config) -> Result<PgPool> {
    connect_pool(&config.database).await.map_err(Into::into)
}

async fn db_status(config: &Config) -> Result<ExitCode> {
    let pool = match connect_pool(&config.database).await {
        Ok(pool) => pool,
        Err(err) => {
            println!("PostgreSQL: indisponível");
            println!("Detalhe: {err}");
            return Ok(ExitCode::from(1));
        }
    };
    let result = database_status(&pool).await;
    pool.close().await;
    let status = result?;

    println!("PostgreSQL: conectado");
    println!("Host: {}", config.database.host);
    println!("Porta: {}", config.database.port);
    println!("Banco: {}", status.server.database);
    println!("Usuário: {}", status.server.user);
    let server_version = status
        .server
        .version
        .split(" on ")
        .next()
        .unwrap_or(&status.server.version);
    println!("Servidor: {server_version}");
    let migrations = &status.migrations;
    println!(
        "Migrations: {} aplicada(s), {} pendente(s)",
        migrations.applied_versions.len(),
        migrations.pending_versions.len()
    );
    if migrations.schema_compatible() {
        println!(
            "Schema: compatível (versão {}, esperada {})",
            migrations.current_schema_version.unwrap_or_default(),
            migrations.expected_schema_version
        );
        Ok(ExitCode::SUCCESS)
    } else if !migrations.schema_info_table {
        println!(
            "Schema: não migrado (esta CLI espera a versão {})",
            migrations.expected_schema_version
        );
        println!("Ação: execute `scripts db migrate`");
        Ok(ExitCode::SUCCESS)
    } else {
        let found = migrations.current_schema_version.unwrap_or_default();
        if found != migrations.expected_schema_version {
            println!(
                "Schema: incompatível (banco na versão {found}, CLI espera {})",
                migrations.expected_schema_version
            );
        } else {
            println!("Schema: migrations pendentes");
        }
        println!("Ação: execute `scripts db migrate` ou atualize a CLI");
        Ok(ExitCode::from(1))
    }
}

async fn db_migrate(config: &Config) -> Result<ExitCode> {
    let pool = connect(config).await?;
    let before = migration_status(&pool, &MIGRATOR).await?;
    let pending_before = before.pending_versions.len();
    let result = run_migrations(&pool).await;
    match result {
        Ok(()) => {
            let after = migration_status(&pool, &MIGRATOR).await?;
            println!("Migrations aplicadas: {pending_before}");
            println!(
                "Schema: versão {} (esperada {})",
                after.current_schema_version.unwrap_or_default(),
                after.expected_schema_version
            );
            println!("Migrations pendentes: {}", after.pending_versions.len());
            pool.close().await;
            Ok(ExitCode::SUCCESS)
        }
        Err(err) => {
            pool.close().await;
            Err(err.into())
        }
    }
}

async fn cmd_add(config: &Config, args: AddArgs) -> Result<ExitCode> {
    let content = read_utf8_file(&args.script, "script", None).map_err(|e| anyhow!(e))?;
    let requirements =
        read_utf8_file(&args.requirements, "requirements", None).map_err(|e| anyhow!(e))?;
    let name = match args.name {
        Some(name) => name,
        None => derive_script_name(&args.script)?,
    };
    let pool = connect(config).await?;
    let docker = DockerClient::new()?;
    let images = ImageService::new(pool.clone(), docker, config);
    let result = add_script(
        &pool,
        &images,
        NewScript {
            name,
            description: args.description,
            content,
            requirements_content: requirements,
        },
    )
    .await;
    pool.close().await;
    let details = result?;
    println!("Script cadastrado: {}", details.script.id);
    println!("Nome: {}", details.script.name);
    println!("Versão: {}", details.version.version);
    println!("Imagem: {}", details.version.image_id);
    Ok(ExitCode::SUCCESS)
}

fn one_line(value: &str) -> String {
    value.replace(['\r', '\n'], " ")
}

fn format_timestamp(value: DateTime<Utc>) -> String {
    value.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

fn enabled_label(enabled: bool) -> &'static str {
    if enabled {
        "habilitado"
    } else {
        "desabilitado"
    }
}

fn network_label(enabled: bool) -> &'static str {
    if enabled {
        "habilitada"
    } else {
        "desabilitada"
    }
}

async fn cmd_list(config: &Config, args: ListArgs) -> Result<ExitCode> {
    let pool = connect(config).await?;
    let scripts = list_scripts(&pool, args.all).await;
    pool.close().await;
    let scripts = scripts?;
    if scripts.is_empty() {
        println!("Nenhum script cadastrado.");
        return Ok(ExitCode::SUCCESS);
    }
    println!(
        "{:<36}  {:<24}  {:>7}  {:<14}  {:<12}  DESCRIÇÃO",
        "ID", "NOME", "VERSÃO", "STATUS", "REDE"
    );
    for script in scripts {
        let status = if script.is_removed() {
            "removido"
        } else {
            enabled_label(script.enabled)
        };
        println!(
            "{:<36}  {:<24}  {:>7}  {:<14}  {:<12}  {}",
            script.id,
            script.name,
            script.current_version,
            status,
            network_label(script.network_enabled),
            one_line(script.description.as_deref().unwrap_or(""))
        );
    }
    Ok(ExitCode::SUCCESS)
}

async fn cmd_show(config: &Config, args: ShowArgs) -> Result<ExitCode> {
    let pool = connect(config).await?;
    let details = get_script_details(&pool, args.id, args.version).await;
    if let Ok(details) = &details {
        let docker = DockerClient::new()?;
        let images = ImageService::new(pool.clone(), docker, config);
        let image = images.get_image(details.version.image_id).await?;
        pool.close().await;
        let details = details.clone();
        print_script_details(&details, image.as_ref());
        Ok(ExitCode::SUCCESS)
    } else {
        pool.close().await;
        Err(details.unwrap_err().into())
    }
}

fn print_script_details(details: &ScriptDetails, image: Option<&ImageRecord>) {
    let script = &details.script;
    let version = &details.version;
    println!("ID: {}", script.id);
    println!("Nome: {}", script.name);
    println!("Descrição: {}", script.description.as_deref().unwrap_or(""));
    println!("Habilitado: {}", if script.enabled { "sim" } else { "não" });
    println!("Rede: {}", network_label(script.network_enabled));
    println!(
        "Removido em: {}",
        script
            .removed_at
            .map(format_timestamp)
            .unwrap_or_else(|| "não".to_string())
    );
    println!("Versão atual: {}", script.current_version);
    println!("Versão exibida: {}", version.version);
    println!("Lock version: {}", script.lock_version);
    println!("Criado em: {}", format_timestamp(script.created_at));
    println!("Atualizado em: {}", format_timestamp(script.updated_at));
    println!(
        "Criado em (versão): {}",
        format_timestamp(version.created_at)
    );
    println!("Imagem ID: {}", version.image_id);
    if let Some(image) = image {
        println!("Imagem tag: {}", image.image_tag);
        println!("Imagem base: {}", image.base_image);
        println!("Imagem status: {}", image.status);
        println!("Ambiente hash: {}", image.environment_hash);
    }
    println!("Requirements hash: {}", version.requirements_hash);
    println!("--- script.py (versão {}) ---", version.version);
    print!("{}", version.content);
    if !version.content.ends_with('\n') {
        println!();
    }
    println!("--- requirements.txt ---");
    print!("{}", version.requirements_content);
    if !version.requirements_content.ends_with('\n') {
        println!();
    }
}

async fn cmd_update(config: &Config, args: UpdateArgs) -> Result<ExitCode> {
    let content = match &args.script {
        Some(path) => Some(read_utf8_file(path, "script", None).map_err(|e| anyhow!(e))?),
        None => None,
    };
    let requirements = match &args.requirements {
        Some(path) => Some(read_utf8_file(path, "requirements", None).map_err(|e| anyhow!(e))?),
        None => None,
    };
    let pool = connect(config).await?;
    let docker = DockerClient::new()?;
    let images = ImageService::new(pool.clone(), docker, config);
    let result = update_script(
        &pool,
        &images,
        args.id,
        UpdateScript {
            content,
            requirements_content: requirements,
            expected_lock_version: args.expected_lock_version,
        },
    )
    .await;
    pool.close().await;
    let details = result?;
    println!("Nova versão criada: {}", details.version.version);
    println!("Script: {}", details.script.id);
    println!("Lock version: {}", details.script.lock_version);
    println!("Imagem: {}", details.version.image_id);
    Ok(ExitCode::SUCCESS)
}

async fn cmd_toggle(config: &Config, args: ToggleArgs, enabled: bool) -> Result<ExitCode> {
    let pool = connect(config).await?;
    let result = set_script_enabled(&pool, args.id, enabled, args.expected_lock_version).await;
    pool.close().await;
    let script = result?;
    println!(
        "Script {}: {}",
        if enabled {
            "habilitado"
        } else {
            "desabilitado"
        },
        script.id
    );
    println!("Lock version: {}", script.lock_version);
    Ok(ExitCode::SUCCESS)
}

async fn cmd_network_toggle(config: &Config, args: ToggleArgs, enabled: bool) -> Result<ExitCode> {
    let pool = connect(config).await?;
    let result =
        set_script_network_enabled(&pool, args.id, enabled, args.expected_lock_version).await;
    pool.close().await;
    let script = result?;
    println!(
        "Rede {} para o script: {}",
        if enabled {
            "habilitada"
        } else {
            "desabilitada"
        },
        script.id
    );
    if enabled && config.execution_network_mode != crate::config::NetworkMode::Egress {
        println!(
            "Aviso: o modo global é '{}', então a rede efetiva continua 'none' até configurar EXECUTION_NETWORK_MODE=egress.",
            config.execution_network_mode
        );
    }
    println!("Lock version: {}", script.lock_version);
    Ok(ExitCode::SUCCESS)
}

async fn cmd_network_status(config: &Config, id: Uuid) -> Result<ExitCode> {
    let pool = connect(config).await?;
    let result = get_script_details(&pool, id, None).await;
    pool.close().await;
    let details = result?;
    let script = &details.script;
    let effective = if config.execution_network_mode == crate::config::NetworkMode::Egress
        && script.network_enabled
        && !script.is_removed()
    {
        crate::config::NetworkMode::Egress
    } else {
        crate::config::NetworkMode::None
    };
    println!("Script: {}", script.id);
    println!("Rede: {}", network_label(script.network_enabled));
    println!("Modo global: {}", config.execution_network_mode);
    println!("Rede efetiva: {effective}");
    Ok(ExitCode::SUCCESS)
}

async fn cmd_remove(config: &Config, args: RemoveArgs) -> Result<ExitCode> {
    let pool = connect(config).await?;
    let result = remove_script(&pool, args.id, args.expected_lock_version).await;
    pool.close().await;
    let script = result?;
    println!("Script removido logicamente: {}", script.id);
    println!("Histórico de versões e execuções preservado.");
    Ok(ExitCode::SUCCESS)
}

async fn cmd_run(config: &Config, args: RunArgs) -> Result<ExitCode> {
    let pool = connect(config).await?;
    let docker = DockerClient::new()?;
    let images = ImageService::new(pool.clone(), docker.clone(), config);

    // Recuperação oportunista antes de executar. Containers de execuções recentes
    // de outras instâncias são preservados pelo limiar de staleness.
    let stale_after = Duration::from_secs(config.execution_timeout_secs.saturating_add(30));
    match recover_orphans(&pool, &docker, &std::env::temp_dir(), stale_after).await {
        Ok(report) if report != Default::default() => {
            tracing::info!(
                containers_removed = report.containers_removed,
                executions_marked_failed = report.executions_marked_failed.len(),
                temp_dirs_removed = report.temp_dirs_removed,
                "recuperação oportunista concluída"
            );
        }
        Ok(_) => {}
        Err(err) => {
            tracing::debug!(error = %err, "recuperação oportunista não pôde ser executada");
        }
    }

    let result = run_script(
        &pool,
        &images,
        &docker,
        config,
        args.id,
        &args.payload,
        None,
    )
    .await;
    pool.close().await;
    let record = result?;
    print_execution_summary(&record);
    Ok(if record.status == ExecutionStatus::Succeeded {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

fn print_execution_summary(record: &ExecutionRecord) {
    println!("Execução: {}", record.id);
    println!(
        "Script: {} (versão {})",
        record.script_id, record.script_version
    );
    println!("Imagem: {}", record.image_id);
    println!("Status: {}", record.status);
    println!(
        "Exit code: {}",
        record
            .exit_code
            .map(|code| code.to_string())
            .unwrap_or_else(|| "-".to_string())
    );
    println!(
        "Duração: {}",
        record
            .duration_ms
            .map(|ms| format!("{ms} ms"))
            .unwrap_or_else(|| "-".to_string())
    );
    if let Some(error) = &record.error {
        println!("Erro: {error}");
    }
    println!("--- stdout ---");
    print!("{}", record.stdout);
    if !record.stdout.is_empty() && !record.stdout.ends_with('\n') {
        println!();
    }
    println!("--- stderr ---");
    print!("{}", record.stderr);
    if !record.stderr.is_empty() && !record.stderr.ends_with('\n') {
        println!();
    }
    println!("--- fim ---");
}

async fn cmd_executions_list(config: &Config, args: ExecutionsListArgs) -> Result<ExitCode> {
    let pool = connect(config).await?;
    let result = list_executions(
        &pool,
        &ExecutionFilter {
            script_id: args.script,
            status: args.status,
            limit: args.limit,
        },
    )
    .await;
    pool.close().await;
    let executions = result?;
    if executions.is_empty() {
        println!("Nenhuma execução encontrada.");
        return Ok(ExitCode::SUCCESS);
    }
    println!(
        "{:<36}  {:<36}  {:>7}  {:<12}  {:<6}  {:>5}  {:>8}  INÍCIO",
        "ID", "SCRIPT", "VERSÃO", "STATUS", "REDE", "EXIT", "DURAÇÃO"
    );
    for execution in executions {
        println!(
            "{:<36}  {:<36}  {:>7}  {:<12}  {:<6}  {:>5}  {:>8}  {}",
            execution.id,
            execution.script_id,
            execution.script_version,
            execution.status.as_str(),
            execution.network_mode.as_str(),
            execution
                .exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "-".to_string()),
            execution
                .duration_ms
                .map(|ms| format!("{ms}ms"))
                .unwrap_or_else(|| "-".to_string()),
            format_timestamp(execution.created_at)
        );
    }
    Ok(ExitCode::SUCCESS)
}

async fn cmd_executions_show(config: &Config, execution_id: Uuid) -> Result<ExitCode> {
    let pool = connect(config).await?;
    let result = get_execution(&pool, execution_id).await;
    pool.close().await;
    let execution = result?;
    println!("ID: {}", execution.id);
    println!("Script: {}", execution.script_id);
    println!("Versão exata: {}", execution.script_version);
    println!("Imagem: {}", execution.image_id);
    println!("Status: {}", execution.status);
    println!("Rede: {}", execution.network_mode);
    println!(
        "Exit code: {}",
        execution
            .exit_code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "-".to_string())
    );
    println!(
        "Duração: {}",
        execution
            .duration_ms
            .map(|ms| format!("{ms} ms"))
            .unwrap_or_else(|| "-".to_string())
    );
    println!(
        "Início: {}",
        execution
            .started_at
            .map(format_timestamp)
            .unwrap_or_else(|| "-".to_string())
    );
    println!(
        "Término: {}",
        execution
            .finished_at
            .map(format_timestamp)
            .unwrap_or_else(|| "-".to_string())
    );
    println!("Erro: {}", execution.error.as_deref().unwrap_or("-"));
    println!(
        "Payload: {}",
        serde_json::to_string(&execution.payload).unwrap_or_else(|_| "null".to_string())
    );
    println!("--- stdout ---");
    print!("{}", execution.stdout);
    if !execution.stdout.is_empty() && !execution.stdout.ends_with('\n') {
        println!();
    }
    println!("--- stderr ---");
    print!("{}", execution.stderr);
    if !execution.stderr.is_empty() && !execution.stderr.ends_with('\n') {
        println!();
    }
    println!("--- fim ---");
    Ok(ExitCode::SUCCESS)
}

fn image_status_label(status: ImageStatus) -> &'static str {
    status.as_str()
}

async fn cmd_images_list(config: &Config) -> Result<ExitCode> {
    let pool = connect(config).await?;
    let docker = DockerClient::new()?;
    let images = ImageService::new(pool.clone(), docker, config);
    let result = images.list_images().await;
    if let Ok(records) = &result {
        if records.is_empty() {
            pool.close().await;
            println!("Nenhuma imagem gerenciada.");
            return Ok(ExitCode::SUCCESS);
        }
        println!(
            "{:<36}  {:<22}  {:<8}  {:<8}  {:<36}  {:<64}  CRIADA",
            "ID", "IMAGEM-BASE", "STATUS", "LOCAL", "TAG", "HASH"
        );
        for image in records {
            let local = match images.local_available(image).await {
                Ok(true) => "sim".to_string(),
                Ok(false) => "não".to_string(),
                Err(err) => format!("erro: {err}"),
            };
            println!(
                "{:<36}  {:<22}  {:<8}  {:<8}  {:<36}  {:<64}  {}",
                image.id,
                image.base_image,
                image_status_label(image.status),
                local,
                image.image_tag,
                image.environment_hash,
                format_timestamp(image.created_at)
            );
        }
    }
    pool.close().await;
    result?;
    Ok(ExitCode::SUCCESS)
}

async fn cmd_images_inspect(config: &Config, image_id: Uuid) -> Result<ExitCode> {
    let pool = connect(config).await?;
    let docker = DockerClient::new()?;
    let images = ImageService::new(pool.clone(), docker, config);
    let image = images.get_image(image_id).await?;
    let Some(image) = image else {
        pool.close().await;
        return Err(anyhow!("imagem não encontrada: {image_id}"));
    };
    let scripts = images.associated_scripts(image.id).await?;
    let local = images.local_available(&image).await;
    pool.close().await;

    println!("ID: {}", image.id);
    println!("Imagem-base: {}", image.base_image);
    println!("Digest da imagem-base: {}", image.base_image_digest);
    println!("Hash do ambiente: {}", image.environment_hash);
    println!("Tag: {}", image.image_tag);
    println!("Estado do build: {}", image.status);
    println!("Erro do build: {}", image.error.as_deref().unwrap_or("-"));
    println!("Criada em: {}", format_timestamp(image.created_at));
    println!("Atualizada em: {}", format_timestamp(image.updated_at));
    match local {
        Ok(true) => println!("Disponível no Docker Engine local: sim"),
        Ok(false) => println!("Disponível no Docker Engine local: não"),
        Err(err) => println!("Disponível no Docker Engine local: erro ({err})"),
    }
    if scripts.is_empty() {
        println!("Scripts associados: nenhum");
    } else {
        println!("Scripts associados:");
        for script in scripts {
            println!(
                "  {}  {}  (versão atual {}, {}, {})",
                script.id,
                script.name,
                script.current_version,
                enabled_label(script.enabled),
                if script.removed { "removido" } else { "ativo" }
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn cmd_images_cleanup(config: &Config) -> Result<ExitCode> {
    let pool = connect(config).await?;
    let docker = DockerClient::new()?;
    let images = ImageService::new(pool.clone(), docker, config);
    let result = images.cleanup_unused_images().await;
    pool.close().await;
    let report = result?;
    println!("Imagens removidas: {}", report.removed.len());
    for id in report.removed {
        println!("  {id}");
    }
    println!("Imagens em uso preservadas: {}", report.skipped_in_use);
    Ok(ExitCode::SUCCESS)
}

async fn cmd_recover(config: &Config) -> Result<ExitCode> {
    let pool = connect(config).await?;
    let docker = DockerClient::new()?;
    let stale_after = Duration::from_secs(config.execution_timeout_secs.saturating_add(30));
    let result = recover_orphans(&pool, &docker, &std::env::temp_dir(), stale_after).await;
    pool.close().await;
    let report = result?;
    println!("Containers removidos: {}", report.containers_removed);
    println!(
        "Containers ativos preservados: {}",
        report.containers_skipped_active
    );
    println!(
        "Execuções marcadas como failed: {}",
        report.executions_marked_failed.len()
    );
    println!(
        "Diretórios temporários removidos: {}",
        report.temp_dirs_removed
    );
    Ok(ExitCode::SUCCESS)
}

pub async fn run_with_config(cli: Cli) -> Result<ExitCode> {
    let config = Config::load().context("falha ao carregar configuração")?;
    execute(cli, config).await
}

pub fn parse_and_prepare() -> std::result::Result<Cli, clap::Error> {
    Cli::try_parse()
}

#[allow(dead_code)]
fn _database_error_is_send(_: DatabaseError) {}
