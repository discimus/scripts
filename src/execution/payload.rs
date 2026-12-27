use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::Value;
use tempfile::TempDir;
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum PayloadError {
    #[error("o payload está vazio")]
    Empty,
    #[error("o payload tem {size} bytes, acima do limite de {max} bytes")]
    TooLarge { size: usize, max: usize },
    #[error("arquivo de payload não encontrado ou ilegível '{path}': {message}")]
    FileRead { path: String, message: String },
    #[error("o arquivo de payload '{path}' não é um arquivo regular")]
    NotAFile { path: String },
    #[error("JSON inválido: {0}")]
    InvalidJson(String),
    #[error("falha ao preparar arquivos temporários da execução: {0}")]
    Workspace(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadOrigin {
    Inline,
    File,
}

#[derive(Debug, Clone)]
pub struct ParsedPayload {
    /// JSON canônico e compacto (chaves ordenadas pelo serde_json).
    pub canonical_json: String,
    pub value: Value,
    pub origin: PayloadOrigin,
    pub source_size_bytes: usize,
}

/// Resolve a origem, lê o arquivo (se for `@caminho`), valida o JSON e aplica o limite.
/// O caminho original nunca é incluído no conteúdo canônico.
pub fn parse_payload(input: &str, max_size: usize) -> Result<ParsedPayload, PayloadError> {
    let (origin, raw_bytes) = if let Some(path) = input.strip_prefix('@') {
        if path.is_empty() {
            return Err(PayloadError::FileRead {
                path: String::new(),
                message: "caminho vazio após '@'".to_string(),
            });
        }
        let file_path = Path::new(path);
        let metadata = std::fs::metadata(file_path).map_err(|e| PayloadError::FileRead {
            path: path.to_string(),
            message: e.to_string(),
        })?;
        if !metadata.is_file() {
            return Err(PayloadError::NotAFile {
                path: path.to_string(),
            });
        }
        if metadata.len() > max_size as u64 {
            return Err(PayloadError::TooLarge {
                size: usize::try_from(metadata.len()).unwrap_or(usize::MAX),
                max: max_size,
            });
        }
        let file = File::open(file_path).map_err(|e| PayloadError::FileRead {
            path: path.to_string(),
            message: e.to_string(),
        })?;
        let mut bytes = Vec::new();
        file.take(max_size as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| PayloadError::FileRead {
                path: path.to_string(),
                message: e.to_string(),
            })?;
        if bytes.len() > max_size {
            return Err(PayloadError::TooLarge {
                size: bytes.len(),
                max: max_size,
            });
        }
        (PayloadOrigin::File, bytes)
    } else {
        (PayloadOrigin::Inline, input.as_bytes().to_vec())
    };

    if raw_bytes.len() > max_size {
        return Err(PayloadError::TooLarge {
            size: raw_bytes.len(),
            max: max_size,
        });
    }
    if raw_bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(PayloadError::Empty);
    }
    let text = std::str::from_utf8(&raw_bytes)
        .map_err(|_| PayloadError::InvalidJson("o conteúdo não é UTF-8 válido".to_string()))?;
    let value: Value =
        serde_json::from_str(text).map_err(|e| PayloadError::InvalidJson(e.to_string()))?;
    let canonical_json =
        serde_json::to_string(&value).map_err(|e| PayloadError::InvalidJson(e.to_string()))?;
    if canonical_json.len() > max_size {
        return Err(PayloadError::TooLarge {
            size: canonical_json.len(),
            max: max_size,
        });
    }
    Ok(ParsedPayload {
        canonical_json,
        value,
        origin,
        source_size_bytes: raw_bytes.len(),
    })
}

/// Diretório temporário da execução. Contém apenas `script.py` e `payload.json`;
/// nenhum caminho do host é repassado ao container além do próprio diretório montado.
#[derive(Debug)]
pub struct PreparedWorkspace {
    tempdir: Option<TempDir>,
    payload_path: PathBuf,
    script_path: PathBuf,
}

impl PreparedWorkspace {
    pub fn create(
        temp_root: &Path,
        execution_id: Uuid,
        script_content: &str,
        canonical_payload: &str,
    ) -> Result<Self, PayloadError> {
        std::fs::create_dir_all(temp_root).map_err(|e| {
            PayloadError::Workspace(format!(
                "não foi possível criar '{}': {e}",
                temp_root.display()
            ))
        })?;
        let tempdir = tempfile::Builder::new()
            .prefix(&format!("scripts-exec-{execution_id}-"))
            .tempdir_in(temp_root)
            .map_err(|e| PayloadError::Workspace(format!("tempdir: {e}")))?;
        let script_path = tempdir.path().join("script.py");
        let payload_path = tempdir.path().join("payload.json");
        std::fs::write(&script_path, script_content.as_bytes()).map_err(|e| {
            PayloadError::Workspace(format!("não foi possível escrever script.py: {e}"))
        })?;
        std::fs::write(&payload_path, canonical_payload.as_bytes()).map_err(|e| {
            PayloadError::Workspace(format!("não foi possível escrever payload.json: {e}"))
        })?;
        Ok(Self {
            tempdir: Some(tempdir),
            payload_path,
            script_path,
        })
    }

    pub fn dir(&self) -> &Path {
        self.tempdir
            .as_ref()
            .map(TempDir::path)
            .unwrap_or_else(|| Path::new(""))
    }

    pub fn payload_path(&self) -> &Path {
        &self.payload_path
    }

    pub fn script_path(&self) -> &Path {
        &self.script_path
    }

    /// Remove explicitamente o diretório temporário, retornando erro se não for possível.
    pub fn close(mut self) -> Result<(), PayloadError> {
        if let Some(tempdir) = self.tempdir.take() {
            tempdir.close().map_err(|e| {
                PayloadError::Workspace(format!("falha ao remover diretório temporário: {e}"))
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_json_with_sorted_keys() {
        let parsed = parse_payload(r#"{ "b": 2, "a": 1 }"#, 1024).expect("valid");
        assert_eq!(parsed.canonical_json, r#"{"a":1,"b":2}"#);
        assert_eq!(parsed.origin, PayloadOrigin::Inline);
    }
}
