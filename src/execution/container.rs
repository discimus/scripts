use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt};
use uuid::Uuid;

use crate::common::decode_utf8_capped;
use crate::common::docker::{DockerClient, DockerError};
use crate::config::{format_cpus, Config, NetworkMode};

pub const CONTAINER_USER: &str = "65534:65534";
pub const DEFAULT_APPARMOR_PROFILE: &str = "docker-default";
/// Única rede além de `none` que a aplicação aceita. Nunca é escolhida pelo script.
pub const EGRESS_NETWORK_NAME: &str = "scripts-egress";

#[derive(Debug, Clone)]
pub struct ExecutionLimits {
    pub memory: String,
    pub cpus: String,
    pub pids_limit: i64,
    pub timeout_secs: u64,
    pub max_output_size: usize,
}

impl ExecutionLimits {
    pub fn from_config(config: &Config) -> Self {
        Self {
            memory: config.docker_memory.docker_arg().to_string(),
            cpus: format_cpus(config.docker_cpus),
            pids_limit: config.docker_pids_limit,
            timeout_secs: config.execution_timeout_secs,
            max_output_size: config.max_output_size,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerTermination {
    Exited {
        exit_code: i32,
    },
    TimedOut,
    /// Docker Engine ou o CLI falharam antes/durante a operação.
    InfrastructureError(String),
    /// O container foi criado, mas não iniciou corretamente.
    StartError(String),
}

#[derive(Debug, Clone)]
pub struct ContainerRun {
    pub termination: ContainerTermination,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub output_truncated: bool,
}

impl ContainerRun {
    fn failed(termination: ContainerTermination) -> Self {
        Self {
            termination,
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: 0,
            output_truncated: false,
        }
    }
}

pub fn container_name(execution_id: Uuid) -> String {
    format!("scripts-exec-{execution_id}")
}

/// Monta os argumentos de `docker create`. Nenhum parâmetro de segurança vem do
/// script ou do payload; todos são fixados pela aplicação.
#[allow(clippy::too_many_arguments)]
pub fn build_create_args(
    workspace: &Path,
    image_tag: &str,
    execution_id: Uuid,
    script_id: Uuid,
    scope: &str,
    network_mode: NetworkMode,
    limits: &ExecutionLimits,
    apparmor_available: bool,
) -> Vec<OsString> {
    let name = container_name(execution_id);
    let source = workspace.to_string_lossy();
    let mount_source = if source.contains(',') {
        format!("\"{}\"", source.replace('"', "\\\""))
    } else {
        source.into_owned()
    };
    let mount = format!("type=bind,source={mount_source},target=/workspace,readonly");
    let tmpfs = "/tmp:rw,nosuid,nodev,noexec,size=16m".to_string();

    let mut args: Vec<OsString> = Vec::new();
    macro_rules! push {
        ($value:expr) => {
            args.push(OsString::from($value))
        };
    }

    push!("--name");
    push!(&name);
    push!("--label");
    push!("scripts.managed=true");
    push!("--label");
    push!("scripts.kind=execution");
    push!("--label");
    push!(format!("scripts.execution_id={execution_id}"));
    push!("--label");
    push!(format!("scripts.script_id={script_id}"));
    push!("--label");
    push!(format!("scripts.scope={scope}"));

    // Política de segurança obrigatória.
    push!("--user");
    push!(CONTAINER_USER);
    push!("--memory");
    push!(&limits.memory);
    push!("--memory-swap");
    push!(&limits.memory);
    push!("--cpus");
    push!(&limits.cpus);
    push!("--pids-limit");
    push!(limits.pids_limit.to_string());
    push!("--network");
    match network_mode {
        NetworkMode::None => push!("none"),
        NetworkMode::Egress => push!(EGRESS_NETWORK_NAME),
    }
    push!("--read-only");
    push!("--cap-drop");
    push!("ALL");
    push!("--security-opt");
    push!("no-new-privileges:true");
    // O Docker aplica o perfil seccomp padrão automaticamente quando nenhuma
    // opção `seccomp=` é passada. Não usar `seccomp=builtin`: Docker 20.10.x
    // interpreta o valor como caminho de arquivo e falha no create. Nunca
    // passar `seccomp=unconfined`.
    if apparmor_available {
        push!("--security-opt");
        push!(format!("apparmor={DEFAULT_APPARMOR_PROFILE}"));
    }
    push!("--tmpfs");
    push!(&tmpfs);
    push!("--mount");
    push!(&mount);
    push!("--workdir");
    push!("/workspace");

    // Ambiente mínimo, sem credenciais herdadas do host.
    push!("--env");
    push!("PYTHONDONTWRITEBYTECODE=1");
    push!("--env");
    push!("PYTHONUNBUFFERED=1");
    push!("--env");
    push!("HOME=/tmp");
    push!("--env");
    push!("TMPDIR=/tmp");

    push!(image_tag);
    push!("python3");
    push!("-B");
    push!("/workspace/script.py");
    args
}

/// Executa o container, aplica o timeout da aplicação (matando o container, não
/// apenas a espera), limita stdout/stderr e sempre remove o container.
#[allow(clippy::too_many_arguments)]
pub async fn execute_container(
    docker: &DockerClient,
    image_tag: &str,
    execution_id: Uuid,
    script_id: Uuid,
    scope: &str,
    network_mode: NetworkMode,
    workspace: &Path,
    limits: &ExecutionLimits,
) -> ContainerRun {
    // Fail closed: a rede de egresso precisa existir e ser a rede gerenciada.
    // Se a criação/validação falhar, o container nem é criado.
    if network_mode == NetworkMode::Egress {
        if let Err(err) = docker.ensure_egress_network(EGRESS_NETWORK_NAME).await {
            return ContainerRun::failed(ContainerTermination::InfrastructureError(format!(
                "rede de egresso indisponível: {err}"
            )));
        }
    }

    let security_options = match docker.security_options().await {
        Ok(options) => options,
        Err(err) => {
            return ContainerRun::failed(ContainerTermination::InfrastructureError(format!(
                "não foi possível consultar o Docker Engine: {err}"
            )))
        }
    };
    let apparmor_available = security_options
        .iter()
        .any(|option| option.to_ascii_lowercase().contains("apparmor"));

    let create_args = build_create_args(
        workspace,
        image_tag,
        execution_id,
        script_id,
        scope,
        network_mode,
        limits,
        apparmor_available,
    );
    if let Err(err) = docker.create_container(&create_args).await {
        let termination = match err {
            DockerError::Unavailable(message) => ContainerTermination::InfrastructureError(message),
            other => ContainerTermination::StartError(format!("create: {other}")),
        };
        return ContainerRun::failed(termination);
    }

    let name = container_name(execution_id);
    let start_args: Vec<OsString> = ["start", "-a", name.as_str()]
        .into_iter()
        .map(OsString::from)
        .collect();
    let mut command = docker.command(&start_args);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            let _ = docker.remove_container_force(&name).await;
            return ContainerRun::failed(ContainerTermination::InfrastructureError(format!(
                "falha ao iniciar o CLI do Docker: {err}"
            )));
        }
    };

    let started = Instant::now();
    let stdout_handle = tokio::spawn(read_capped(child.stdout.take(), limits.max_output_size));
    let stderr_handle = tokio::spawn(read_capped(child.stderr.take(), limits.max_output_size));

    let mut timed_out = false;
    let mut wait_error: Option<String> = None;
    let mut wait_status: Option<std::process::ExitStatus> = None;

    match tokio::time::timeout(Duration::from_secs(limits.timeout_secs), child.wait()).await {
        Ok(Ok(status)) => wait_status = Some(status),
        Ok(Err(err)) => wait_error = Some(format!("falha ao aguardar o container: {err}")),
        Err(_) => {
            timed_out = true;
            if let Err(err) = docker.kill_container(&name).await {
                wait_error = Some(format!("falha ao encerrar o container após timeout: {err}"));
            }
            match tokio::time::timeout(Duration::from_secs(10), child.wait()).await {
                Ok(Ok(status)) => wait_status = Some(status),
                Ok(Err(err)) => {
                    wait_error
                        .get_or_insert_with(|| format!("falha ao aguardar o container: {err}"));
                }
                Err(_) => {
                    let _ = child.kill().await;
                    wait_error.get_or_insert_with(|| {
                        "o CLI do Docker não terminou após o encerramento do container".to_string()
                    });
                }
            }
        }
    }

    let (stdout_bytes, mut truncated) = collect_reader(stdout_handle).await;
    let (stderr_bytes, stderr_truncated) = collect_reader(stderr_handle).await;
    truncated |= stderr_truncated;
    let stdout = decode_utf8_capped(&stdout_bytes, limits.max_output_size);
    let stderr = decode_utf8_capped(&stderr_bytes, limits.max_output_size);
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    let state = docker.inspect_container_state(&name).await;
    let exit_code = match &state {
        Ok(Some(state)) => Some(state.exit_code),
        _ => wait_status.and_then(|status| status.code()),
    };

    let remove_result = docker.remove_container_force(&name).await;

    let mut termination = if timed_out {
        ContainerTermination::TimedOut
    } else if let Some(message) = wait_error {
        ContainerTermination::InfrastructureError(message)
    } else {
        match &state {
            Ok(Some(state)) if !state.error.trim().is_empty() => {
                ContainerTermination::StartError(format!("container: {}", state.error.trim()))
            }
            Ok(Some(state)) if state.status == "created" => {
                let detail = if stderr.trim().is_empty() {
                    "o container não iniciou".to_string()
                } else {
                    stderr.trim().to_string()
                };
                ContainerTermination::StartError(detail)
            }
            Ok(Some(state)) => ContainerTermination::Exited {
                exit_code: state.exit_code,
            },
            Ok(None) => ContainerTermination::InfrastructureError(
                "container desapareceu antes da inspeção final".to_string(),
            ),
            Err(err) => ContainerTermination::InfrastructureError(format!(
                "falha ao inspecionar o container: {err}"
            )),
        }
    };

    if let Err(err) = remove_result {
        termination = ContainerTermination::InfrastructureError(format!(
            "falha ao remover o container '{name}': {err}"
        ));
    }

    ContainerRun {
        termination,
        exit_code,
        stdout,
        stderr,
        duration_ms,
        output_truncated: truncated,
    }
}

async fn collect_reader(mut handle: tokio::task::JoinHandle<(Vec<u8>, bool)>) -> (Vec<u8>, bool) {
    match tokio::time::timeout(Duration::from_secs(5), &mut handle).await {
        Ok(Ok(result)) => result,
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "tarefa de leitura de saída falhou");
            (Vec::new(), false)
        }
        Err(_) => {
            handle.abort();
            (Vec::new(), false)
        }
    }
}

async fn read_capped<R>(reader: Option<R>, cap: usize) -> (Vec<u8>, bool)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let Some(mut reader) = reader else {
        return (Vec::new(), false);
    };
    let mut kept = Vec::with_capacity(cap.min(8192));
    let mut buffer = [0u8; 8192];
    let mut total: usize = 0;
    let mut truncated = false;
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => break,
            Ok(n) => {
                total = total.saturating_add(n);
                if kept.len() < cap {
                    let remaining = cap - kept.len();
                    let take = remaining.min(n);
                    kept.extend_from_slice(&buffer[..take]);
                }
                if total > cap {
                    truncated = true;
                }
            }
            Err(err) => {
                tracing::debug!(error = %err, "erro ao ler saída do container");
                break;
            }
        }
    }
    (kept, truncated)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> ExecutionLimits {
        ExecutionLimits {
            memory: "64m".to_string(),
            cpus: "0.25".to_string(),
            pids_limit: 16,
            timeout_secs: 5,
            max_output_size: 1024,
        }
    }

    #[test]
    fn create_args_enforce_security_policy() {
        let args = build_create_args(
            Path::new("/tmp/workspace"),
            "scripts-env:abc",
            Uuid::nil(),
            Uuid::nil(),
            "scope-teste",
            NetworkMode::None,
            &limits(),
            true,
        );
        let args: Vec<String> = args
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let joined = args.join(" ");
        for expected in [
            "--user 65534:65534",
            "--memory 64m",
            "--memory-swap 64m",
            "--cpus 0.25",
            "--pids-limit 16",
            "--network none",
            "--read-only",
            "--cap-drop ALL",
            "--security-opt no-new-privileges:true",
            "--security-opt apparmor=docker-default",
            "--tmpfs /tmp:rw,nosuid,nodev,noexec,size=16m",
            "type=bind,source=/tmp/workspace,target=/workspace,readonly",
            "scripts.managed=true",
            "scripts.kind=execution",
            "scripts.execution_id=00000000-0000-0000-0000-000000000000",
            "scripts.script_id=00000000-0000-0000-0000-000000000000",
            "scripts.scope=scope-teste",
            "python3 -B /workspace/script.py",
        ] {
            assert!(
                joined.contains(expected),
                "faltando argumento: {expected}\n{joined}"
            );
        }
        assert!(!joined.contains("docker.sock"));
        assert!(!joined.contains("--privileged"));
        // Compatibilidade com Docker 20.10.x: não passar seccomp=builtin.
        // O perfil seccomp padrão do daemon continua ativo por omissão.
        assert!(!joined.contains("seccomp="), "{joined}");
    }

    #[test]
    fn apparmor_argument_is_optional() {
        let args = build_create_args(
            Path::new("/tmp/workspace"),
            "scripts-env:abc",
            Uuid::nil(),
            Uuid::nil(),
            "scope-teste",
            NetworkMode::None,
            &limits(),
            false,
        );
        let joined = args
            .iter()
            .map(|a| a.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(!joined.contains("apparmor"));
        assert!(!joined.contains("seccomp="), "{joined}");
    }

    #[test]
    fn egress_mode_changes_only_the_network_and_keeps_security_policy() {
        let args = build_create_args(
            Path::new("/tmp/workspace"),
            "scripts-env:abc",
            Uuid::nil(),
            Uuid::nil(),
            "scope-teste",
            NetworkMode::Egress,
            &limits(),
            true,
        );
        let joined = args
            .iter()
            .map(|a| a.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(joined.contains("--network scripts-egress"), "{joined}");
        assert!(!joined.contains("--network none"), "{joined}");
        for expected in [
            "--user 65534:65534",
            "--read-only",
            "--cap-drop ALL",
            "--security-opt no-new-privileges:true",
            "--tmpfs /tmp:rw,nosuid,nodev,noexec,size=16m",
            "--pids-limit 16",
            "--memory 64m",
        ] {
            assert!(joined.contains(expected), "faltando: {expected}\n{joined}");
        }
    }
}
