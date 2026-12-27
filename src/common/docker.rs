use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use tempfile::TempDir;
use thiserror::Error;
use tokio::process::Command;

use crate::common::decode_utf8_tail_capped;

const MAX_ERROR_MESSAGE_BYTES: usize = 4_096;

#[derive(Debug, Error, Clone)]
pub enum DockerError {
    #[error("Docker Engine indisponível: {0}")]
    Unavailable(String),
    #[error("tempo esgotado no comando Docker '{operation}' após {seconds}s")]
    Timeout { operation: String, seconds: u64 },
    #[error("falha no comando Docker '{operation}': {message}")]
    CommandFailed { operation: String, message: String },
    #[error("falha ao baixar a imagem '{reference}': {message}")]
    PullFailed { reference: String, message: String },
    #[error("falha ao construir a imagem '{tag}': {message}")]
    BuildFailed { tag: String, message: String },
}

struct DockerInner {
    binary: OsString,
    host: Option<OsString>,
    config_dir: TempDir,
}

#[derive(Clone)]
pub struct DockerClient {
    inner: Arc<DockerInner>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawImageInspect {
    #[serde(rename = "Id")]
    id: String,
    #[serde(rename = "RepoDigests", default)]
    repo_digests: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageInfo {
    pub id: String,
    pub repo_digests: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawNetworkInspect {
    name: String,
    driver: String,
    #[serde(default)]
    internal: bool,
    #[serde(default)]
    labels: Option<HashMap<String, String>>,
    #[serde(rename = "IPAM", default)]
    ipam: Option<RawNetworkIpam>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawNetworkIpam {
    #[serde(rename = "Config", default)]
    config: Vec<RawNetworkIpamConfig>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawNetworkIpamConfig {
    #[serde(rename = "Gateway", default)]
    gateway: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkInfo {
    pub name: String,
    pub driver: String,
    pub internal: bool,
    pub labels: HashMap<String, String>,
    pub gateway: Option<String>,
}

/// Valida que uma rede existente é a rede bridge de egresso gerenciada pela
/// aplicação. Qualquer rede com o mesmo nome mas driver/labels diferentes é
/// rejeitada (fail closed), jamais reutilizada silenciosamente.
pub fn validate_egress_network(name: &str, info: &NetworkInfo) -> Result<(), DockerError> {
    let managed = info.labels.get("scripts.managed").map(String::as_str) == Some("true");
    let kind = info.labels.get("scripts.kind").map(String::as_str) == Some("egress");
    if info.driver != "bridge" || info.internal || !managed || !kind {
        return Err(DockerError::CommandFailed {
            operation: "network inspect".to_string(),
            message: format!(
                "a rede '{name}' já existe, mas não é uma rede bridge de egresso gerenciada \
                 (driver={}, internal={}, managed={}, kind={}); remova ou renomeie essa rede",
                info.driver,
                info.internal,
                managed,
                info.labels
                    .get("scripts.kind")
                    .map(String::as_str)
                    .unwrap_or("desconhecido")
            ),
        });
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ContainerState {
    pub status: String,
    pub exit_code: i32,
    #[serde(default)]
    pub error: String,
    #[serde(default, rename = "OOMKilled")]
    pub oom_killed: bool,
}

impl DockerClient {
    /// Cliente padrão: usa `docker` do PATH e respeita `DOCKER_HOST` se definido.
    pub fn new() -> Result<Self, DockerError> {
        Self::with_options(OsString::from("docker"), std::env::var_os("DOCKER_HOST"))
    }

    /// Construtor para testes e cenários controlados. Não usa credenciais do usuário:
    /// o CLI do Docker roda com um `DOCKER_CONFIG` vazio e ambiente sanitizado.
    pub fn with_options(binary: OsString, host: Option<OsString>) -> Result<Self, DockerError> {
        let config_dir = tempfile::Builder::new()
            .prefix("scripts-docker-config-")
            .tempdir()
            .map_err(|e| {
                DockerError::Unavailable(format!(
                    "não foi possível criar diretório temporário: {e}"
                ))
            })?;
        Ok(Self {
            inner: Arc::new(DockerInner {
                binary,
                host,
                config_dir,
            }),
        })
    }

    /// Cria um comando `docker` com ambiente sanitizado, sem variáveis de proxy,
    /// tokens ou credenciais do processo pai.
    pub fn command(&self, args: &[OsString]) -> Command {
        let mut cmd = Command::new(&self.inner.binary);
        cmd.env_clear();
        for key in [
            "PATH",
            "PATHEXT",
            "SystemRoot",
            "WINDIR",
            "COMSPEC",
            "HOME",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramData",
            "CommonProgramFiles",
            "DOCKER_TLS_VERIFY",
            "DOCKER_CERT_PATH",
        ] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.env("DOCKER_CONFIG", self.inner.config_dir.path());
        if let Some(host) = &self.inner.host {
            cmd.env("DOCKER_HOST", host);
        }
        cmd.args(args);
        cmd.stdin(Stdio::null());
        cmd
    }

    fn args<I, S>(items: I) -> Vec<OsString>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        items
            .into_iter()
            .map(|s| s.as_ref().to_os_string())
            .collect()
    }

    async fn run_with_timeout(
        &self,
        operation: &str,
        args: Vec<OsString>,
        seconds: u64,
    ) -> Result<Output, DockerError> {
        let mut cmd = self.command(&args);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd.kill_on_drop(true);
        let child = cmd.spawn().map_err(|e| {
            DockerError::Unavailable(format!("não foi possível executar o CLI do Docker: {e}"))
        })?;
        match tokio::time::timeout(Duration::from_secs(seconds), child.wait_with_output()).await {
            Ok(Ok(output)) => Ok(output),
            Ok(Err(e)) => Err(DockerError::Unavailable(format!(
                "falha ao aguardar o CLI do Docker: {e}"
            ))),
            Err(_) => Err(DockerError::Timeout {
                operation: operation.to_string(),
                seconds,
            }),
        }
    }

    async fn run_checked(
        &self,
        operation: &str,
        args: Vec<OsString>,
        seconds: u64,
    ) -> Result<Output, DockerError> {
        let output = self.run_with_timeout(operation, args, seconds).await?;
        if output.status.success() {
            Ok(output)
        } else {
            Err(Self::error_from_output(operation, &output))
        }
    }

    pub fn error_from_output(operation: &str, output: &Output) -> DockerError {
        let message = message_from_output(output);
        if looks_like_unavailable(&message) {
            DockerError::Unavailable(message)
        } else {
            DockerError::CommandFailed {
                operation: operation.to_string(),
                message,
            }
        }
    }

    pub async fn server_version(&self) -> Result<String, DockerError> {
        let output = self
            .run_checked(
                "version",
                Self::args(["version", "--format", "{{.Server.Version}}"]),
                20,
            )
            .await?;
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    pub async fn inspect_image(&self, reference: &str) -> Result<Option<ImageInfo>, DockerError> {
        let output = self
            .run_with_timeout(
                "image inspect",
                Self::args(["image", "inspect", reference]),
                30,
            )
            .await?;
        if !output.status.success() {
            let message = message_from_output(&output);
            if looks_like_missing(&message) {
                return Ok(None);
            }
            return Err(Self::error_from_output("image inspect", &output));
        }
        let raw: Vec<RawImageInspect> =
            serde_json::from_slice(&output.stdout).map_err(|e| DockerError::CommandFailed {
                operation: "image inspect".to_string(),
                message: format!("resposta JSON inválida do Docker: {e}"),
            })?;
        let first = raw
            .into_iter()
            .next()
            .ok_or_else(|| DockerError::CommandFailed {
                operation: "image inspect".to_string(),
                message: "Docker não retornou dados da imagem".to_string(),
            })?;
        Ok(Some(ImageInfo {
            id: first.id,
            repo_digests: first.repo_digests.unwrap_or_default(),
        }))
    }

    pub async fn pull_image(&self, reference: &str) -> Result<(), DockerError> {
        let output = self
            .run_with_timeout("pull", Self::args(["pull", reference]), 900)
            .await?;
        if output.status.success() {
            Ok(())
        } else {
            let error = Self::error_from_output("pull", &output);
            let message = match error {
                DockerError::Unavailable(msg) => return Err(DockerError::Unavailable(msg)),
                DockerError::Timeout { seconds, .. } => {
                    return Err(DockerError::PullFailed {
                        reference: reference.to_string(),
                        message: format!("timeout após {seconds}s"),
                    })
                }
                DockerError::CommandFailed { message, .. } => message,
                other => other.to_string(),
            };
            Err(DockerError::PullFailed {
                reference: reference.to_string(),
                message,
            })
        }
    }

    pub async fn build_image(
        &self,
        tag: &str,
        context_dir: &Path,
        environment_hash: &str,
    ) -> Result<(), DockerError> {
        let mut args: Vec<OsString> = Self::args([
            "build",
            "--pull=false",
            "--label",
            "scripts.managed=true",
            "--label",
            "scripts.kind=image",
        ]);
        args.push("--label".into());
        args.push(format!("scripts.environment_hash={environment_hash}").into());
        args.push("--tag".into());
        args.push(tag.into());
        args.push(context_dir.as_os_str().to_os_string());

        let mut cmd = self.command(&args);
        cmd.env("DOCKER_BUILDKIT", "1");
        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = cmd.spawn().map_err(|e| {
            DockerError::Unavailable(format!("não foi possível executar o CLI do Docker: {e}"))
        })?;
        let output =
            match tokio::time::timeout(Duration::from_secs(900), child.wait_with_output()).await {
                Ok(Ok(output)) => output,
                Ok(Err(e)) => {
                    return Err(DockerError::Unavailable(format!(
                        "falha ao aguardar o build: {e}"
                    )))
                }
                Err(_) => {
                    return Err(DockerError::BuildFailed {
                        tag: tag.to_string(),
                        message: "tempo esgotado (900s)".to_string(),
                    })
                }
            };
        if output.status.success() {
            Ok(())
        } else {
            let error = Self::error_from_output("build", &output);
            let message = match error {
                DockerError::Unavailable(msg) => return Err(DockerError::Unavailable(msg)),
                DockerError::CommandFailed { message, .. } => message,
                other => other.to_string(),
            };
            Err(DockerError::BuildFailed {
                tag: tag.to_string(),
                message,
            })
        }
    }

    pub async fn remove_image(&self, reference: &str) -> Result<(), DockerError> {
        let output = self
            .run_with_timeout("image rm", Self::args(["image", "rm", reference]), 60)
            .await?;
        if output.status.success() {
            return Ok(());
        }
        let message = message_from_output(&output);
        if looks_like_missing(&message) {
            return Ok(());
        }
        Err(Self::error_from_output("image rm", &output))
    }

    pub async fn inspect_network(&self, name: &str) -> Result<Option<NetworkInfo>, DockerError> {
        let output = self
            .run_with_timeout(
                "network inspect",
                Self::args(["network", "inspect", name]),
                30,
            )
            .await?;
        if !output.status.success() {
            let message = message_from_output(&output);
            if looks_like_missing(&message) {
                return Ok(None);
            }
            return Err(Self::error_from_output("network inspect", &output));
        }
        let raw: Vec<RawNetworkInspect> =
            serde_json::from_slice(&output.stdout).map_err(|e| DockerError::CommandFailed {
                operation: "network inspect".to_string(),
                message: format!("resposta JSON inválida do Docker: {e}"),
            })?;
        let first = raw
            .into_iter()
            .next()
            .ok_or_else(|| DockerError::CommandFailed {
                operation: "network inspect".to_string(),
                message: "Docker não retornou dados da rede".to_string(),
            })?;
        let gateway = first
            .ipam
            .and_then(|ipam| ipam.config.into_iter().next())
            .and_then(|config| config.gateway)
            .filter(|value| !value.trim().is_empty());
        Ok(Some(NetworkInfo {
            name: first.name,
            driver: first.driver,
            internal: first.internal,
            labels: first.labels.unwrap_or_default(),
            gateway,
        }))
    }

    async fn create_egress_bridge(&self, name: &str) -> Result<(), DockerError> {
        // ICC desabilitado impede que scripts autorizados conversem entre si
        // pela rede compartilhada; a saída para a internet continua funcionando.
        self.run_checked(
            "network create",
            Self::args([
                "network",
                "create",
                "--driver",
                "bridge",
                "--opt",
                "com.docker.network.bridge.enable_icc=false",
                "--label",
                "scripts.managed=true",
                "--label",
                "scripts.kind=egress",
                name,
            ]),
            60,
        )
        .await
        .map(|_| ())
    }

    /// Garante a existência da rede dedicada de egresso. É idempotente e falha
    /// fechado se existir uma rede com o mesmo nome que não seja a gerenciada.
    pub async fn ensure_egress_network(&self, name: &str) -> Result<NetworkInfo, DockerError> {
        if let Some(info) = self.inspect_network(name).await? {
            validate_egress_network(name, &info)?;
            return Ok(info);
        }

        if let Err(create_err) = self.create_egress_bridge(name).await {
            // Outra execução/instância pode ter criado a rede em paralelo.
            match self.inspect_network(name).await {
                Ok(Some(info)) => {
                    validate_egress_network(name, &info)?;
                    return Ok(info);
                }
                _ => return Err(create_err),
            }
        }

        let info = self
            .inspect_network(name)
            .await?
            .ok_or_else(|| DockerError::CommandFailed {
                operation: "network inspect".to_string(),
                message: format!("rede '{name}' não foi encontrada após a criação"),
            })?;
        validate_egress_network(name, &info)?;
        Ok(info)
    }

    pub async fn create_container(&self, args: &[OsString]) -> Result<(), DockerError> {
        let mut full = Vec::with_capacity(args.len() + 1);
        full.push(OsString::from("create"));
        full.extend_from_slice(args);
        self.run_checked("create", full, 60).await.map(|_| ())
    }

    pub async fn list_containers_by_label(&self, label: &str) -> Result<Vec<String>, DockerError> {
        let output = self
            .run_checked(
                "ps",
                Self::args([
                    "ps",
                    "-aq",
                    "--no-trunc",
                    "--filter",
                    &format!("label={label}"),
                ]),
                30,
            )
            .await?;
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToOwned::to_owned)
            .collect())
    }

    pub async fn inspect_container_labels(
        &self,
        container: &str,
    ) -> Result<Option<HashMap<String, String>>, DockerError> {
        let output = self
            .run_with_timeout(
                "inspect",
                Self::args(["inspect", "--format", "{{json .Config.Labels}}", container]),
                30,
            )
            .await?;
        if !output.status.success() {
            let message = message_from_output(&output);
            if looks_like_missing(&message) {
                return Ok(None);
            }
            return Err(Self::error_from_output("inspect", &output));
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed == "null" {
            return Ok(Some(HashMap::new()));
        }
        let labels: HashMap<String, String> =
            serde_json::from_str(trimmed).map_err(|e| DockerError::CommandFailed {
                operation: "inspect".to_string(),
                message: format!("labels inválidas do container: {e}"),
            })?;
        Ok(Some(labels))
    }

    pub async fn inspect_container_exit_code(&self, container: &str) -> Result<i32, DockerError> {
        let output = self
            .run_checked(
                "inspect exit code",
                Self::args(["inspect", "--format", "{{.State.ExitCode}}", container]),
                30,
            )
            .await?;
        let text = String::from_utf8_lossy(&output.stdout);
        text.trim()
            .parse::<i32>()
            .map_err(|_| DockerError::CommandFailed {
                operation: "inspect exit code".to_string(),
                message: "exit code inválido retornado pelo Docker".to_string(),
            })
    }

    pub async fn inspect_container_state(
        &self,
        container: &str,
    ) -> Result<Option<ContainerState>, DockerError> {
        let output = self
            .run_with_timeout(
                "inspect state",
                Self::args(["inspect", "--format", "{{json .State}}", container]),
                30,
            )
            .await?;
        if !output.status.success() {
            let message = message_from_output(&output);
            if looks_like_missing(&message) {
                return Ok(None);
            }
            return Err(Self::error_from_output("inspect state", &output));
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let state: ContainerState =
            serde_json::from_str(text.trim()).map_err(|e| DockerError::CommandFailed {
                operation: "inspect state".to_string(),
                message: format!("estado inválido do container: {e}"),
            })?;
        Ok(Some(state))
    }

    /// Opções de segurança reportadas pelo daemon (ex.: `name=seccomp,profile=builtin`).
    pub async fn security_options(&self) -> Result<Vec<String>, DockerError> {
        let output = self
            .run_checked(
                "info",
                Self::args(["info", "--format", "{{json .SecurityOptions}}"]),
                20,
            )
            .await?;
        let text = String::from_utf8_lossy(&output.stdout);
        let options: Vec<String> =
            serde_json::from_str(text.trim()).map_err(|e| DockerError::CommandFailed {
                operation: "info".to_string(),
                message: format!("resposta inválida do Docker: {e}"),
            })?;
        Ok(options)
    }

    pub async fn kill_container(&self, container: &str) -> Result<(), DockerError> {
        let output = self
            .run_with_timeout("kill", Self::args(["kill", container]), 30)
            .await?;
        if output.status.success() {
            return Ok(());
        }
        let message = message_from_output(&output);
        if looks_like_missing(&message) || message.to_ascii_lowercase().contains("is not running") {
            return Ok(());
        }
        Err(Self::error_from_output("kill", &output))
    }

    pub async fn remove_container_force(&self, container: &str) -> Result<(), DockerError> {
        let output = self
            .run_with_timeout("rm", Self::args(["rm", "-f", container]), 60)
            .await?;
        if output.status.success() {
            return Ok(());
        }
        let message = message_from_output(&output);
        if looks_like_missing(&message) {
            return Ok(());
        }
        Err(Self::error_from_output("rm", &output))
    }
}

pub fn message_from_output(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let combined = if !stderr.trim().is_empty() {
        stderr.trim().to_string()
    } else if !stdout.trim().is_empty() {
        stdout.trim().to_string()
    } else {
        format!("comando terminou com {}", output.status)
    };
    let sanitized = redact_url_credentials(&combined);
    decode_utf8_tail_capped(sanitized.as_bytes(), MAX_ERROR_MESSAGE_BYTES)
}

/// Remove usuário/senha embutidos em URLs antes de persistir ou exibir mensagens.
pub fn redact_url_credentials(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(scheme_pos) = rest.find("://") {
        let after_scheme = scheme_pos + 3;
        result.push_str(&rest[..after_scheme]);
        let tail = &rest[after_scheme..];
        let authority_end = tail
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(c, '/' | '?' | '#' | '"' | '\'' | ')' | ']' | ',' | ';')
            })
            .unwrap_or(tail.len());
        let authority = &tail[..authority_end];
        if let Some(at) = authority.rfind('@') {
            let credentials = &authority[..at];
            let host = &authority[at + 1..];
            if credentials.contains(':') {
                let user = credentials.split(':').next().unwrap_or_default();
                result.push_str(user);
                result.push_str(":***@");
            } else {
                result.push_str("***@");
            }
            result.push_str(host);
        } else {
            result.push_str(authority);
        }
        rest = &tail[authority_end..];
    }
    result.push_str(rest);
    result
}

fn looks_like_missing(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("no such image")
        || lower.contains("no such object")
        || lower.contains("no such container")
        || lower.contains("no such network")
        || lower.contains("not found")
}

fn looks_like_unavailable(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    // Não usar "connection refused" genérico: logs de build/pip podem conter
    // isso sem que o daemon Docker esteja indisponível.
    lower.contains("cannot connect to the docker daemon")
        || lower.contains("is the docker daemon running")
        || lower.contains("error during connect")
        || lower.contains("failed to connect to the docker api")
        || lower.contains("open //./pipe/")
        || lower.contains("docker daemon is not running")
}

pub fn path_os(path: &Path) -> OsString {
    path.as_os_str().to_os_string()
}

pub fn join_args(args: &[String]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_url_credentials() {
        let input = "ERROR: could not install from https://alice:topsecret@example.com/simple/";
        let out = redact_url_credentials(input);
        assert!(!out.contains("topsecret"));
        assert!(out.contains("https://alice:***@example.com/simple/"));
    }

    #[test]
    fn leaves_plain_urls_untouched() {
        let input = "baixando https://pypi.org/simple/six/";
        assert_eq!(redact_url_credentials(input), input);
    }
}
