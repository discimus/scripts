# AGENTS.md — `src/`

Leia primeiro o [`AGENTS.md`](../AGENTS.md) da raiz. Este guia cobre arquitetura e padrões de código.

## Arquitetura e dependências

```text
main.rs → cli → config/database/images/scripts/execution
config  → (sem dependências de domínio)
database→ config
images  → database, config, common::docker
scripts → database, images
execution → database, config, images, scripts, common::docker
common  → utilitários e wrapper Docker (sem regras de domínio)
```

- `main.rs`: parsing Clap (`try_parse`), logging e `cli::run_with_config`.
- `cli/mod.rs`: `Cli`/`Command`, handlers e saída. Não colocar regra de negócio aqui.
- `config/mod.rs`: `Config::load()` usa `dotenvy::dotenv()` (diretório atual e pais); `Config::load_from_dir`/`from_lookup` são puros para testes. Variáveis de ambiente vencem o `.env`. `Debug` de `DatabaseConfig` redige a URL.
- `database/mod.rs`: pool com `acquire_timeout(5s)` e `test_before_acquire(true)`; `MIGRATOR` embutido; `run_migrations`/`run_migrator_locked` usam advisory lock explícito e `ROLLBACK` antes do unlock em falha; `CURRENT_SCHEMA_VERSION = 2`.
- `images/mod.rs`: `ImageService`; `compute_environment_hash`, `image_tag_for_hash`, `requirements_hash`; build monta contexto temporário apenas com `Dockerfile` e `requirements.txt`; operações de build/remoção usam advisory lock por hash.
- `scripts/mod.rs`: `Script`, `ScriptVersion`, `ScriptDetails`; `add_script`, `update_script`, `set_script_enabled`, `set_script_network_enabled`, `remove_script`, `list_scripts`, `get_script_details`.
- `execution/`: orquestração e container; detalhes em [`execution/AGENTS.md`](execution/AGENTS.md).
- `common/docker.rs`: `DockerClient` com ambiente sanitizado (`env_clear`, allowlist, `DOCKER_CONFIG` temporário vazio); erros classificam Docker indisponível vs falha de comando; mensagens redigem credenciais em URL e mantêm o final do log.
- `common/mod.rs`: `sha256_hex`, `decode_utf8_capped`, `decode_utf8_tail_capped`, `read_utf8_file`.

## Padrões obrigatórios

- Erros de domínio com `thiserror`; `anyhow` apenas na borda CLI/main. Não usar `unwrap`/`expect` em código de produção.
- SQLx com `sqlx::query`/`query_scalar` em runtime e colunas explícitas (`*_COLUMNS`), sem macros que exijam banco no compile-time.
- Toda operação pública de domínio chama `ensure_schema_compatible(pool)` antes de acessar tabelas.
- Transações com `pool.begin()`/`commit()`; rollback implícito ao dropar `Transaction` ou explícito em erro. Em `add_script`/`update_script`, travar a imagem com `SELECT ... FOR KEY SHARE` antes de inserir a versão.
- Atualizações de script usam `WHERE id = $1 AND lock_version = $2 ... RETURNING`; se nenhuma linha for afetada, reler e retornar `NotFound` ou `Conflict { expected, actual }`.
- Não interpolar entrada do usuário em SQL; apenas constantes internas (`SCRIPT_COLUMNS`, `EXECUTION_COLUMNS`).
- `Config` ganha campo + constante `ENV_*` + default + validação + entrada em `.env.example` + README + testes.
- O código Python nunca é incorporado à imagem; o hash do ambiente cobre imagem-base, digest, requirements e flags de build (não o código do script).

## Receitas

### Nova variável de ambiente

1. `src/config/mod.rs`: constante `ENV_*`, default, campo em `Config`, parsing/validação em `from_lookup` (fail closed).
2. `.env.example` e tabela do README.
3. Testes em `tests/stage01_foundation.rs`/`stage02_database.rs` ou suíte da funcionalidade: default, válido, inválido, precedência.
4. Se afetar execução, atualizar `ExecutionLimits`/histórico e `stage08`/`stage14`.

### Novo comando CLI

1. Enum em `src/cli/mod.rs` + `Args`/`Subcommand` + dispatch em `execute`.
2. Serviço em `scripts/`, `images/` ou `execution/`; não acessar SQL diretamente no handler.
3. Saída estável (IDs, status, lock version) e código de saída coerente (`0` sucesso, `1` erro operacional, `2` uso).
4. Testes CLI com `tests/common` (helpers `cli`, `output`, `assert_success`, `uuid_after`), `stage13_docs` para help/exemplos e README.

### Alteração de domínio/persistência

1. Ajustar `migrations/` conforme [`../migrations/AGENTS.md`](../migrations/AGENTS.md).
2. Atualizar structs, `row_to_*`, `*_COLUMNS`, queries e validações em `scripts/`/`images/`/`execution/`.
3. Cobrir persistência, conflito, rollback e compatibilidade em `stage04` e na suíte do fluxo.
4. Atualizar `show`/`list`/histórico e README se o comportamento visível mudar.

### Imagens/ambientes

- `ensure_environment` resolve/puxa a imagem-base, calcula digest/hash, valida/cria registro, serializa builds com advisory lock e retorna `ready`.
- `ensure_image_available` valida se o hash registrado corresponde ao conteúdo, fixa a imagem-base pelo digest e reconstrói a mesma tag se ausente localmente.
- `cleanup_unused_images` só remove imagem sem referência em `script_versions` e `executions`; a remoção local e do banco ocorre sob lock da linha (`FOR UPDATE`) e verificação de referências.
- Falha de build registra status `failed` e mensagem sanitizada (limite 4096 bytes); nunca deixar `building` permanente.

## Testes por área

| Área alterada | Suítes mínimas |
|---|---|
| Config/CLI/docs | `stage01`, `stage02`, `stage13` |
| Migrations/schema | `stage03`, suíte da feature |
| Scripts/CRUD | `stage04`, `stage05`, `stage09`, `stage12` |
| Imagens | `stage06`, `stage10`, `stage12` |
| Execução/payload/histórico | `stage07`, `stage08`, `stage09`, `stage11`, `stage14` |
| Rede | `stage08`, `stage14`, `stage13` |

Siga [`../tests/AGENTS.md`](../tests/AGENTS.md). Não usar mocks para PostgreSQL/Docker; toda alteração relevante precisa de teste real.
