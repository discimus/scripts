# AGENTS.md — `tests/`

Leia [`../AGENTS.md`](../AGENTS.md) e [`../src/AGENTS.md`](../src/AGENTS.md) antes. Testes de integração usam **PostgreSQL e Docker reais**; não substituir por mocks.

## Infraestrutura

- `tests/common/mod.rs` é incluído via `mod common;` em cada suíte (não é um teste próprio).
- `base_database_url()`: usa `TEST_DATABASE_URL` se definido; padrão `postgresql://scripts:scripts_test_password@127.0.0.1:55432/scripts_test`.
- `TestDb::new()`: cria um **schema único** `test_<uuid>` no banco administrativo e devolve `pool`, `url`, `admin_pool`, `schema`. A URL usa `?options=-c%20search_path%3D<schema>` para isolar todas as conexões, inclusive processos CLI externos.
- `TestDb::migrated()`: aplica as migrations embutidas no schema isolado.
- `TestDb::config()`: `Config` apontando para o schema, `execution_timeout_secs = 10`. Ajuste campos diretamente (ex.: `with_limits`) para cenários específicos.
- **Sempre** chamar `db.cleanup().await` ao final (fecha pools e remove o schema com `CASCADE`). Em teste que falhar antes do cleanup, o schema pode ficar residual; limpe schemas `test_%` ao investigar.
- Se o PostgreSQL padrão não responder e `TEST_DATABASE_URL` não estiver definido, o helper tenta `docker start`/`docker run` do container `scripts-postgres-test` (imagem `postgres:17-alpine`, porta `55432`) e aguarda até ~60s. Docker é obrigatório.
- A imagem-base `python:3.13-slim` precisa existir localmente ou ser acessível no registry. `stage06` e `stage12` usam `six==1.16.0` do PyPI (o `stage06` também testa falha de download).

## Helpers de `tests/common/mod.rs`

- `tempdir()`/`write_text(dir, name, content)` para arquivos e diretórios temporários.
- `with_limits(&mut Config, memory, cpus, pids, timeout)` para limites de execução.
- `cli(&TestDb, cwd)`: `assert_cmd::Command` para `scripts` com `DATABASE_URL` do schema isolado, `DEFAULT_PYTHON_IMAGE=python:3.13-slim`, limites padrão de teste, `EXECUTION_TIMEOUT=10`, `RUST_LOG=warn`.
- `output(&mut cmd)`: executa e captura saída (aceita `Command` ou `&mut Command`); `stdout`, `stderr`, `combined`, `assert_success`, `assert_failure`, `uuid_after(text, prefix)`.
- Processos CLI externos não herdam `.env` do projeto quando `cwd` é um tempdir; para testar configuração use `.env(...)` no comando ou `Config::from_lookup`.

## Cuidados de paralelismo e isolamento

- Cada teste tem schema próprio, mas o **Docker Engine e alguns locks PostgreSQL são globais**.
- `MIGRATION_LOCK_KEY` é global no banco: o teste de advisory lock pode bloquear temporariamente o teste de falha de migration. O teste que verifica liberação do lock deve tentar adquiri-lo em loop até o lock alheio ser liberado (ver `stage03`).
- A rede `scripts-egress` é compartilhada no Docker Engine; `stage14` cria/valida uma única vez e usa ICC desabilitado. Não remova a rede em testes paralelos.
- Containers de execução usam `scripts.scope` (hash de banco+schema); a recuperação de um teste não toca containers de outro schema. Testes de órfãos devem criar containers com o `database_scope` do próprio `TestDb` (ver `create_fake_container` em `stage11`).
- Em `#[tokio::test]` (runtime current-thread), chamar `common::output` bloqueia a runtime. Para servir HTTP a um processo CLI, use uma thread própria (como `TestHttpServer` em `stage14`), não uma task Tokio.
- Containers de teste devem ser removidos com `docker rm -f` no próprio teste; containers da aplicação são removidos por `execute_container`/`recover_orphans`.
- `tests/common/mod.rs` usa `provision_default_test_postgres` async; conflitos de criação concorrente do container são ignorados e a conexão é repetida.

## Mapa das suítes

| Suíte | Cobre |
|---|---|
| `stage01_foundation` | Parsing Clap, help sem config, defaults, `.env`/precedência, segredos em logs |
| `stage02_database` | Config/URL, pool, status, falha/recuperação de conexão, ausência de migrations automáticas |
| `stage03_migrations` | Migrations, idempotência, rollback, advisory lock, concorrência, schema incompatível, CLI `db` |
| `stage04_persistence` | Scripts/versões imutáveis, FKs, unicidade, rollback, lock otimista, estados, remoção lógica |
| `stage05_crud` | CRUD via CLI, arquivos inválidos, versões, conflito, enable/disable, remoção/histórico |
| `stage06_images` | Hash determinístico, build/reuso, falhas de requirements/download, concorrência, rebuild local |
| `stage07_payload` | JSON inline/arquivo, paths com espaços, Unicode, limites, normalização, workspace/limpeza |
| `stage08_execution` | Execução real, streams/exit code, timeout, memória/CPU/PIDs, rede bloqueada, isolamento, output cap, erros Docker |
| `stage09_history` | `pending`/`running`/final, sucesso/falha/timeout/infra, filtros, CLI, histórico após update/remoção |
| `stage10_images_admin` | `images list/inspect/cleanup`, disponibilidade local, imagens em uso/compartilhadas |
| `stage11_recovery` | Órfãos, escopo, registros stale, temporários, queda de DB via proxy TCP, execuções simultâneas, lock |
| `stage12_e2e` | Fluxo completo CLI com dependência real, payload arquivo, update/histórico, cenários de falha, dois processos/instalações |
| `stage13_docs` | Help de todos os comandos, conteúdo do README/.env.example, placeholders proibidos, exemplos parseáveis, AGENTS |
| `stage14_network` | Config `EXECUTION_NETWORK_MODE`, migration v1→v2, permissão administrativa, egress real IPv4, rede não gerenciada fail closed, histórico |

## Regras ao adicionar/alterar testes

- Bug corrigido ganha teste de regressão na suíte da área; comportamento novo entra na suíte existente ou em nova `stage15_*`.
- Não usar `#[ignore]`, `sleep` longo desnecessário, dependência da internet pública quando um servidor local resolver (exceto build de dependência no `stage12`).
- Preferir asserções sobre efeitos reais (linhas no banco, container ausente, arquivo temporário removido, saída/exit code) a mocks.
- Ao mudar README/comandos, atualizar `stage13_docs` com apenas garantias documentais relevantes (novas seções/arquivos estratégicos), evitando testes frágeis de texto longo.
- Novos arquivos `tests/stageXX_*.rs` são detectados automaticamente pelo Cargo; atualize a tabela acima e o README.
- Antes de finalizar: `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test --test <afetada>` e depois `cargo test`.
- Limpeza: sem containers `scripts.managed=true` residuais, sem diretórios `scripts-exec-*`/`scripts-image-build-*`/`scripts-docker-config-*` abandonados no temp e sem schemas `test_%` no banco de teste.
