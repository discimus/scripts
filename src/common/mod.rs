pub mod docker;

use sha2::{Digest, Sha256};
use std::path::Path;

/// Retorna o SHA-256 em hexadecimal minúsculo.
pub fn sha256_hex(data: impl AsRef<[u8]>) -> String {
    let digest = Sha256::digest(data.as_ref());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Decodifica bytes como UTF-8, garantindo que a string final não ultrapasse `max_bytes`.
pub fn decode_utf8_capped(bytes: &[u8], max_bytes: usize) -> String {
    let slice = if bytes.len() > max_bytes {
        &bytes[..max_bytes]
    } else {
        bytes
    };
    // A conversão lossy pode expandir bytes inválidos/cortados para U+FFFD
    // (3 bytes); por isso o limite é reaplicado sobre a String resultante.
    let mut decoded = String::from_utf8_lossy(slice).into_owned();
    while decoded.len() > max_bytes {
        if decoded.pop().is_none() {
            break;
        }
    }
    decoded
}

/// Mantém o final dos bytes (onde normalmente está o erro real de um build/log
/// longo), decodifica como UTF-8 e garante o limite em bytes.
pub fn decode_utf8_tail_capped(bytes: &[u8], max_bytes: usize) -> String {
    let start = bytes.len().saturating_sub(max_bytes);
    let mut decoded = String::from_utf8_lossy(&bytes[start..]).into_owned();
    while decoded.len() > max_bytes {
        decoded.remove(0);
    }
    decoded
}

/// Lê um arquivo de texto UTF-8 com limite de tamanho e mensagens de erro amigáveis.
pub fn read_utf8_file(path: &Path, kind: &str, max_bytes: Option<u64>) -> Result<String, String> {
    let metadata = std::fs::metadata(path).map_err(|e| {
        format!(
            "não foi possível ler o arquivo de {kind} '{}': {e}",
            path.display()
        )
    })?;
    if !metadata.is_file() {
        return Err(format!(
            "o caminho de {kind} '{}' não é um arquivo regular",
            path.display()
        ));
    }
    if let Some(limit) = max_bytes {
        if metadata.len() > limit {
            return Err(format!(
                "o arquivo de {kind} tem {} bytes, acima do limite de {} bytes",
                metadata.len(),
                limit
            ));
        }
    }
    std::fs::read_to_string(path).map_err(|e| {
        format!(
            "o arquivo de {kind} '{}' não é UTF-8 válido ou não pôde ser lido: {e}",
            path.display()
        )
    })
}
