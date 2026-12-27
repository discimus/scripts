use std::fmt;
use std::path::Path;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

pub const ENV_DATABASE_URL: &str = "DATABASE_URL";
pub const ENV_DEFAULT_PYTHON_IMAGE: &str = "DEFAULT_PYTHON_IMAGE";
pub const ENV_DOCKER_MEMORY: &str = "DOCKER_MEMORY";
pub const ENV_DOCKER_CPUS: &str = "DOCKER_CPUS";
pub const ENV_DOCKER_PIDS_LIMIT: &str = "DOCKER_PIDS_LIMIT";
pub const ENV_EXECUTION_TIMEOUT: &str = "EXECUTION_TIMEOUT";
pub const ENV_MAX_PAYLOAD_SIZE: &str = "MAX_PAYLOAD_SIZE";
pub const ENV_MAX_OUTPUT_SIZE: &str = "MAX_OUTPUT_SIZE";
pub const ENV_EXECUTION_NETWORK_MODE: &str = "EXECUTION_NETWORK_MODE";

pub const DEFAULT_EXECUTION_NETWORK_MODE: NetworkMode = NetworkMode::None;
pub const DEFAULT_PYTHON_IMAGE: &str = "python:3.13-slim";
pub const DEFAULT_DOCKER_MEMORY: &str = "128m";
pub const DEFAULT_DOCKER_CPUS: f64 = 0.5;
pub const DEFAULT_DOCKER_PIDS_LIMIT: i64 = 32;
pub const DEFAULT_EXECUTION_TIMEOUT_SECS: u64 = 60;
pub const DEFAULT_MAX_PAYLOAD_SIZE: usize = 1_048_576;
pub const DEFAULT_MAX_OUTPUT_SIZE: usize = 1_048_576;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("variável de ambiente obrigatória ausente: {0}")]
    Missing(&'static str),
    #[error("valor inválido para {name}: {reason}")]
    Invalid { name: &'static str, reason: String },
    #[error("não foi possível ler o arquivo .env: {0}")]
    Dotenv(String),
}

/// Política de rede disponível para execuções. `None` é o padrão seguro.
/// `Egress` só tem efeito para scripts com `network_enabled = true` e usa
/// exclusivamente a rede bridge dedicada da aplicação.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkMode {
    None,
    Egress,
}

impl NetworkMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Egress => "egress",
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "egress" => Ok(Self::Egress),
            other => Err(format!("valor inválido '{other}'; use 'none' ou 'egress'")),
        }
    }
}

impl fmt::Display for NetworkMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for NetworkMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

/// Connection string PostgreSQL validada. O valor bruto nunca aparece em Debug/display.
#[derive(Clone)]
pub struct DatabaseConfig {
    raw_url: String,
    pub host: String,
    pub port: u16,
    pub database: String,
    pub username: String,
    has_password: bool,
}

impl DatabaseConfig {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        let invalid = |reason: &str| ConfigError::Invalid {
            name: ENV_DATABASE_URL,
            reason: reason.to_string(),
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ConfigError::Missing(ENV_DATABASE_URL));
        }
        let url = Url::parse(trimmed).map_err(|_| invalid("connection string malformada"))?;
        if !matches!(url.scheme(), "postgres" | "postgresql") {
            return Err(invalid("o esquema deve ser postgres:// ou postgresql://"));
        }
        if url
            .query_pairs()
            .any(|(k, _)| k.eq_ignore_ascii_case("password"))
        {
            return Err(invalid("senha deve estar no userinfo, não na query string"));
        }
        let host = url
            .host_str()
            .filter(|h| !h.trim().is_empty())
            .ok_or_else(|| invalid("host ausente"))?
            .to_string();
        let port = url.port().unwrap_or(5432);
        if port == 0 {
            return Err(invalid("porta inválida"));
        }
        let username = {
            let user = url.username();
            if user.is_empty() {
                return Err(invalid("usuário ausente"));
            }
            percent_decode(user).map_err(|_| invalid("usuário malformado"))?
        };
        let database = {
            let path = url.path().trim_start_matches('/');
            if path.is_empty() {
                return Err(invalid("nome do banco ausente"));
            }
            let first = path.split('/').next().unwrap_or_default();
            percent_decode(first).map_err(|_| invalid("nome do banco malformado"))?
        };
        let has_password = url.password().is_some_and(|p| !p.is_empty());
        Ok(Self {
            raw_url: trimmed.to_string(),
            host,
            port,
            database,
            username,
            has_password,
        })
    }

    /// Usada apenas para abrir conexões; não deve ser logada.
    pub fn connection_string(&self) -> &str {
        &self.raw_url
    }

    pub fn redacted(&self) -> String {
        let auth = if self.has_password {
            format!("{}:***@", self.username)
        } else {
            format!("{}@", self.username)
        };
        format!(
            "postgresql://{auth}{}:{}/{}",
            self.host, self.port, self.database
        )
    }
}

impl fmt::Debug for DatabaseConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DatabaseConfig")
            .field("url", &self.redacted())
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database", &self.database)
            .field("username", &self.username)
            .field("has_password", &self.has_password)
            .finish()
    }
}

fn percent_decode(input: &str) -> Result<String, ()> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(());
            }
            let hi = hex_value(bytes[i + 1]).ok_or(())?;
            let lo = hex_value(bytes[i + 2]).ok_or(())?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ())
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Memória no formato aceito pelo Docker (`b`, `k`, `m`, `g`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ByteSize {
    normalized: String,
    bytes: u64,
}

impl ByteSize {
    pub fn parse(raw: &str, name: &'static str) -> Result<Self, ConfigError> {
        let value = raw.trim().to_ascii_lowercase();
        if value.is_empty() {
            return Err(ConfigError::Invalid {
                name,
                reason: "valor vazio".to_string(),
            });
        }
        let (digits, multiplier) = match value.chars().last() {
            Some('b') => (&value[..value.len() - 1], 1u64),
            Some('k') => (&value[..value.len() - 1], 1024u64),
            Some('m') => (&value[..value.len() - 1], 1024u64 * 1024),
            Some('g') => (&value[..value.len() - 1], 1024u64 * 1024 * 1024),
            _ => (value.as_str(), 1u64),
        };
        if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
            return Err(ConfigError::Invalid {
                name,
                reason: "use um inteiro positivo com sufixo opcional b, k, m ou g (ex.: 128m)"
                    .to_string(),
            });
        }
        let amount: u64 = digits.parse().map_err(|_| ConfigError::Invalid {
            name,
            reason: "valor numérico fora do intervalo".to_string(),
        })?;
        let bytes = amount.checked_mul(multiplier).ok_or(ConfigError::Invalid {
            name,
            reason: "valor numérico fora do intervalo".to_string(),
        })?;
        // Mínimo de 6 MiB é necessário para o runtime Python; máximo de 1 TiB.
        const MIN_BYTES: u64 = 6 * 1024 * 1024;
        const MAX_BYTES: u64 = 1024u64 * 1024 * 1024 * 1024;
        if !(MIN_BYTES..=MAX_BYTES).contains(&bytes) {
            return Err(ConfigError::Invalid {
                name,
                reason: "memória deve estar entre 6m e 1t".to_string(),
            });
        }
        let normalized = if value.ends_with(['b', 'k', 'm', 'g']) {
            value
        } else {
            format!("{bytes}b")
        };
        Ok(Self { normalized, bytes })
    }

    pub fn docker_arg(&self) -> &str {
        &self.normalized
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub database: DatabaseConfig,
    pub default_python_image: String,
    pub docker_memory: ByteSize,
    pub docker_cpus: f64,
    pub docker_pids_limit: i64,
    pub execution_timeout_secs: u64,
    pub execution_network_mode: NetworkMode,
    pub max_payload_size: usize,
    pub max_output_size: usize,
}

impl Config {
    /// Carrega `.env` (se presente, pesquisando diretórios pais) e variáveis de ambiente.
    /// Variáveis já presentes no ambiente sempre têm precedência sobre o `.env`.
    pub fn load() -> Result<Self, ConfigError> {
        match dotenvy::dotenv() {
            Ok(_) => {}
            Err(dotenvy::Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(ConfigError::Dotenv(err.to_string())),
        }
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Carrega a configuração a partir de `dir/.env` e de um lookup de ambiente explícito.
    /// O lookup de ambiente tem precedência sobre o arquivo. Não altera o processo.
    pub fn load_from_dir<F>(dir: &Path, env_lookup: F) -> Result<Self, ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let dotenv_path = dir.join(".env");
        let mut dotenv_values = std::collections::HashMap::new();
        if dotenv_path.exists() {
            let iter = dotenvy::from_path_iter(&dotenv_path)
                .map_err(|e| ConfigError::Dotenv(e.to_string()))?;
            for item in iter {
                let (key, value) = item.map_err(|e| ConfigError::Dotenv(e.to_string()))?;
                dotenv_values.insert(key, value);
            }
        }
        Self::from_lookup(|name| env_lookup(name).or_else(|| dotenv_values.get(name).cloned()))
    }

    /// Lookup puro: a primeira fonte que fornecer uma variável vence.
    pub fn from_lookup<F>(lookup: F) -> Result<Self, ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let database_url = lookup(ENV_DATABASE_URL)
            .filter(|v| !v.trim().is_empty())
            .ok_or(ConfigError::Missing(ENV_DATABASE_URL))?;
        let database = DatabaseConfig::parse(&database_url)?;

        let default_python_image = lookup(ENV_DEFAULT_PYTHON_IMAGE)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_PYTHON_IMAGE.to_string());
        validate_image_reference(&default_python_image)?;

        let docker_memory = match lookup(ENV_DOCKER_MEMORY) {
            Some(v) => ByteSize::parse(&v, ENV_DOCKER_MEMORY)?,
            None => ByteSize::parse(DEFAULT_DOCKER_MEMORY, ENV_DOCKER_MEMORY)?,
        };

        let docker_cpus = match lookup(ENV_DOCKER_CPUS) {
            Some(v) => parse_cpus(&v)?,
            None => DEFAULT_DOCKER_CPUS,
        };

        let docker_pids_limit = match lookup(ENV_DOCKER_PIDS_LIMIT) {
            Some(v) => parse_bounded_i64(&v, ENV_DOCKER_PIDS_LIMIT, 1, 1_000_000)?,
            None => DEFAULT_DOCKER_PIDS_LIMIT,
        };

        let execution_timeout_secs = match lookup(ENV_EXECUTION_TIMEOUT) {
            Some(v) => parse_bounded_u64(&v, ENV_EXECUTION_TIMEOUT, 1, 86_400)?,
            None => DEFAULT_EXECUTION_TIMEOUT_SECS,
        };

        let max_payload_size = match lookup(ENV_MAX_PAYLOAD_SIZE) {
            Some(v) => parse_size_usize(&v, ENV_MAX_PAYLOAD_SIZE)?,
            None => DEFAULT_MAX_PAYLOAD_SIZE,
        };

        let max_output_size = match lookup(ENV_MAX_OUTPUT_SIZE) {
            Some(v) => parse_size_usize(&v, ENV_MAX_OUTPUT_SIZE)?,
            None => DEFAULT_MAX_OUTPUT_SIZE,
        };

        let execution_network_mode = match lookup(ENV_EXECUTION_NETWORK_MODE) {
            Some(v) => NetworkMode::parse(&v).map_err(|reason| ConfigError::Invalid {
                name: ENV_EXECUTION_NETWORK_MODE,
                reason,
            })?,
            None => DEFAULT_EXECUTION_NETWORK_MODE,
        };

        Ok(Self {
            database,
            default_python_image,
            docker_memory,
            docker_cpus,
            docker_pids_limit,
            execution_timeout_secs,
            execution_network_mode,
            max_payload_size,
            max_output_size,
        })
    }
}

fn validate_image_reference(value: &str) -> Result<(), ConfigError> {
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(ConfigError::Invalid {
            name: ENV_DEFAULT_PYTHON_IMAGE,
            reason: "referência de imagem não pode conter espaços ou caracteres de controle"
                .to_string(),
        });
    }
    if value.starts_with('-') {
        return Err(ConfigError::Invalid {
            name: ENV_DEFAULT_PYTHON_IMAGE,
            reason: "referência de imagem inválida".to_string(),
        });
    }
    Ok(())
}

fn parse_cpus(raw: &str) -> Result<f64, ConfigError> {
    let value: f64 = raw.trim().parse().map_err(|_| ConfigError::Invalid {
        name: ENV_DOCKER_CPUS,
        reason: "use um número decimal positivo (ex.: 0.5)".to_string(),
    })?;
    if !value.is_finite() || value <= 0.0 || value > 1024.0 {
        return Err(ConfigError::Invalid {
            name: ENV_DOCKER_CPUS,
            reason: "CPUs deve ser um número finito maior que zero e no máximo 1024".to_string(),
        });
    }
    Ok(value)
}

fn parse_bounded_i64(
    raw: &str,
    name: &'static str,
    min: i64,
    max: i64,
) -> Result<i64, ConfigError> {
    let value: i64 = raw.trim().parse().map_err(|_| ConfigError::Invalid {
        name,
        reason: "use um número inteiro".to_string(),
    })?;
    if !(min..=max).contains(&value) {
        return Err(ConfigError::Invalid {
            name,
            reason: format!("valor deve estar entre {min} e {max}"),
        });
    }
    Ok(value)
}

fn parse_bounded_u64(
    raw: &str,
    name: &'static str,
    min: u64,
    max: u64,
) -> Result<u64, ConfigError> {
    let value: u64 = raw.trim().parse().map_err(|_| ConfigError::Invalid {
        name,
        reason: "use um número inteiro".to_string(),
    })?;
    if !(min..=max).contains(&value) {
        return Err(ConfigError::Invalid {
            name,
            reason: format!("valor deve estar entre {min} e {max}"),
        });
    }
    Ok(value)
}

fn parse_size_usize(raw: &str, name: &'static str) -> Result<usize, ConfigError> {
    parse_bounded_u64(raw, name, 1, 1_073_741_824).map(|v| v as usize)
}

/// Formata CPUs de forma estável para os argumentos do Docker.
pub fn format_cpus(value: f64) -> String {
    let mut s = format!("{value:.6}");
    while s.contains('.') && s.ends_with('0') {
        s.pop();
    }
    if s.ends_with('.') {
        s.pop();
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_cpus_remove_zeros() {
        assert_eq!(format_cpus(0.5), "0.5");
        assert_eq!(format_cpus(2.0), "2");
        assert_eq!(format_cpus(0.250000), "0.25");
    }

    #[test]
    fn debug_database_hides_password() {
        let db = DatabaseConfig::parse("postgresql://alice:super-secret@db.local:5433/app")
            .expect("valid url");
        let rendered = format!("{db:?}");
        assert!(!rendered.contains("super-secret"));
        assert!(rendered.contains("alice:***@db.local:5433/app"));
    }
}
