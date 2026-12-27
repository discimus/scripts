# AGENTS.md

Guia operacional para agentes e mantenedores. O [`README.md`](README.md) é a documentação canônica do usuário; este arquivo é um roteador conciso: leia apenas o necessário para a tarefa.

## Projeto e stack

- CLI Rust `scripts` (edição 2021), biblioteca + binário; runtime Tokio.
- Clap para CLI, SQLx 0.8 com queries PostgreSQL em runtime, Docker CLI para imagens/execução.
- SHA-256 para hashes de ambiente/requirements, Chrono, UUID v4, `thiserror`/`anyhow`.
- Schema atual: **versão 2** (`CURRENT_SCHEMA_VERSION = 2`), migrations `0001_initial.sql` e `0002_network_permission.sql`.
- Imagens Docker ficam no Engine local; o PostgreSQL guarda scripts, versões, metadados de imagens, execuções e schema.

## Regras de ouro

- Nunca versionar `.env`, credenciais, connection strings reais ou logs com segredos. Não alterar o `.env` do usuário durante tarefas de código/teste.
- Nunca editar migrations já aplicadas. Crie nova migration, atualize `CURRENT_SCHEMA_VERSION` e `schema_info.schema_version`; siga [`migrations/AGENTS.md`](migrations/AGENTS.md).
- Não usar mocks para substituir PostgreSQL ou Docker nos testes de integração; não adicionar `#[ignore]`, `TODO`, `FIXME`, stubs vazios ou caminhos sem implementação.
- Preservar a política de segurança: `scripts run` não expõe flags de rede/segurança/volumes/root. Rede é decisão administrativa (`EXECUTION_NETWORK_MODE` + `scripts network enable`).
- `scripts-egress` é uma bridge IPv4-only com ICC desabilitado; o Supabase direto pode ser IPv6-only — use o pooler IPv4 em containers.
- Toda mudança de comportamento exige teste direcionado, suíte afetada, atualização do README e, se a manutenção mudar, destes AGENTS.
- Finalize com as validações da seção [Validação](#validação).

## Mapa do repositório

| Caminho | Responsabilidade | Leia antes de |
|---|---|---|
| `src/config/mod.rs` | `Config`, `.env` (cwd/pais), validação, `NetworkMode` | Variável de ambiente/configuração |
| `src/database/mod.rs` | Pool, migrations, advisory lock, `ensure_schema_compatible` | Migration/schema |
| `src/scripts/mod.rs` | Scripts, versões imutáveis, lock otimista, permissão de rede | CRUD/regras de domínio |
| `src/images/mod.rs` | Hash de ambiente, build/cache, status, cleanup | Ambientes Docker |
| `src/execution/container.rs` | Args do container, política de segurança, timeout/output | Execução/isolamento/rede |
| `src/execution/mod.rs` | Orquestração `run_script`, histórico, finalização | Fluxo de execução |
| `src/execution/payload.rs` | Parsing/normalização de JSON, workspace temporário | Payload/arquivos |
| `src/execution/recovery.rs` | Escopo, containers órfãos, registros stale, temporários | Recuperação/cleanup |
| `src/common/docker.rs` | Wrapper do Docker CLI, ambiente sanitizado, redes/imagens | Comandos Docker |
| `src/cli/mod.rs` | Subcomandos, formatação, códigos de saída | Interface CLI |
| `tests/` | Suítes `stage01`…`stage14` e helpers | Qualquer alteração |
| `migrations/` | Schema SQL versionado | Alteração de banco |

Guias locais: [`src/AGENTS.md`](src/AGENTS.md), [`src/execution/AGENTS.md`](src/execution/AGENTS.md), [`tests/AGENTS.md`](tests/AGENTS.md), [`migrations/AGENTS.md`](migrations/AGENTS.md).

## Comandos

```bash
# Desenvolvimento e validação
cargo fmt --all
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo build
cargo build --release
cargo test --test stageXX_nome   # teste direcionado primeiro
cargo test                       # suíte completa ao final
```

- Testes de integração usam PostgreSQL e Docker reais. O helper tenta subir/reutilizar `scripts-postgres-test` em `127.0.0.1:55432`; `TEST_DATABASE_URL` sobrescreve a URL base.
- Docker real é obrigatório para `stage04`–`stage12` e `stage14`; imagem-base `python:3.13-slim` deve estar disponível ou acessível no registry.
- `--help` e parsing não exigem configuração; comandos de domínio exigem schema compatível e banco configurado.

## Receitas de mudança

- **Nova variável de ambiente:** `src/config/mod.rs` (constante, campo, parse/default/validação), `.env.example`, README (tabela), testes de parsing/default/erro/efeito, `stage13_docs`.
- **Novo comando CLI:** `src/cli/mod.rs` (enum Clap + handler), serviço de domínio em `src/`, testes CLI, `stage13_docs` (help/exemplos) e README.
- **Nova migration:** [`migrations/AGENTS.md`](migrations/AGENTS.md); ajustar `CURRENT_SCHEMA_VERSION`, testes que fixam versão e teste de upgrade quando houver dados.
- **Novo campo/regra de domínio:** `src/scripts/mod.rs` + `src/database` se persistido; atualizar `row_to_*`, queries explícitas, `lock_version`, testes e histórico se aplicável.
- **Execução/segurança/rede:** leia [`src/execution/AGENTS.md`](src/execution/AGENTS.md); altere `container.rs` e/ou `execution/mod.rs` e cubra com testes reais de container.
- **Documentação:** README para comportamento do usuário; AGENTS para manutenção/invariantes. Não duplicar tabelas ou regras; use links relativos.

## Invariantes críticos

- Versões de script são imutáveis (trigger no banco); atualização cria nova versão e nunca sobrescreve a anterior.
- `current_version` e `lock_version` são alterados em transação; conflito retorna `ScriptError::Conflict`, nunca sobrescrita silenciosa.
- Remoção de script é lógica (`removed_at`), idempotente, preservando versões, imagens e execuções.
- Imagem é identificada por SHA-256 de: tag do schema de ambiente, imagem-base, digest, hash do requirements e flags do pip. Código Python nunca entra na imagem.
- Rede efetiva = `egress` somente se `EXECUTION_NETWORK_MODE=egress` **e** `scripts.network_enabled = true` (reavaliado sob lock no início da execução); caso contrário `none`.
- Containers usam labels `scripts.managed=true`, `scripts.kind=execution`, `scripts.execution_id`, `scripts.script_id` e `scripts.scope` (hash de banco + schema atual). Recuperação nunca toca outro escopo.
- Execução é registrada como `pending` antes do container, atualizada para `running` e finalizada com resultado real; falha ao finalizar mantém `running` para recuperação, nunca vira sucesso.
- Timeout mata o container (`docker kill`), não apenas a espera; stdout/stderr são limitados em bytes; workspace temporário é sempre limpo.
- Segredos nunca aparecem em `Debug`, logs ou saída; `DATABASE_URL` é redigida.

## Economia de contexto

- Não abrir `target/`, `Cargo.lock` ou arquivos gerados; use `rg` por símbolo e leia apenas os trechos necessários.
- Não carregar o README inteiro para tarefas de código; consulte a âncora/seção relevante.
- Carregar somente o AGENTS da área alterada; evitar exploração ampla quando a receita já lista os arquivos.
- Não repetir a suíte completa antes de o teste direcionado passar; use `cargo test --test stageXX_*`.
- Preferir nomes de funções/módulos a números de linha; mantenha estes arquivos curtos e atualizados.

## Validação

- Mudança de código: `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo build`, testes direcionados e `cargo test`.
- Mudança de dependência: `cargo build --release` também.
- Mudança de docs/CLI: `cargo test --test stage13_docs` e conferir `--help`.
- Antes de encerrar: sem containers gerenciados órfãos, sem temporários `scripts-*` abandonados e `.env` fora do Git.
