# AGENTS.md — `migrations/`

Leia [`../AGENTS.md`](../AGENTS.md) e [`../src/AGENTS.md`](../src/AGENTS.md) antes. Schema é versionado e compartilhado entre instalações; migrations são imutáveis após aplicadas.

## Regras

- **Nunca editar** `0001_initial.sql`, `0002_network_permission.sql` ou qualquer migration já aplicada. O SQLx valida o checksum e retorna `VersionMismatch`.
- Nunca aplicar SQL manualmente no banco (Supabase editor/psql) como substituto de `scripts db migrate`: `_sqlx_migrations` ficaria sem versão/checksum e a próxima migration falharia.
- Não usar `BEGIN`/`COMMIT` no arquivo: o SQLx executa cada migration em transação própria.
- Toda migration deve funcionar em banco vazio e em banco populado na versão anterior. Preserve dados existentes com defaults seguros.
- `schema_info` tem uma única linha (`singleton = true`); a migration deve atualizar `schema_version` para o novo número.
- `CURRENT_SCHEMA_VERSION` em `src/database/mod.rs` precisa ser incrementado na mesma alteração. A CLI verifica igualdade exata antes de operações de domínio.
- Migrations rodam sob `MIGRATION_LOCK_KEY` (`pg_advisory_lock`); o lock é liberado mesmo em falha. Não remover o lock nem o `ROLLBACK` antes do unlock.
- Imutabilidade e integridade ficam no banco quando possível: triggers, FKs `RESTRICT`, `CHECK`s e índices únicos. A aplicação não deve contornar essas regras.

## Schema atual (versão 2)

- `schema_info(singleton, schema_version, updated_at)`.
- `images`: metadados do ambiente; `environment_hash`/`image_tag` únicos; `status` em `pending|building|ready|failed`; `error`.
- `scripts`: `name` único entre ativos (`lower(name)` parcial), `enabled`, `network_enabled` (default `false`), `current_version`, `lock_version`, `removed_at` (remoção lógica), timestamps.
- `script_versions`: `UNIQUE(script_id, version)`, FK para script/imagem, conteúdo/requirements/hash/imagem. Trigger `script_versions_immutable` bloqueia `UPDATE`/`DELETE` (erro `55000`).
- `executions`: FK composta `(script_id, script_version)` → `script_versions`, `image_id`, `payload jsonb`, `status` em `pending|running|succeeded|failed|timeout|infra_error`, `network_mode` em `none|egress`, saída/duração/tempos/erro.
- Migrations atuais:
  - `0001_initial.sql`: schema base v1.
  - `0002_network_permission.sql`: adiciona `scripts.network_enabled` e `executions.network_mode`, atualiza `schema_info` para 2.

## Passos para uma nova migration

1. Criar `migrations/000N_descricao.sql` com SQL incremental, sem transação explícita.
2. Atualizar `schema_info.schema_version` ao final do arquivo.
3. Incrementar `CURRENT_SCHEMA_VERSION` em `src/database/mod.rs`.
4. Atualizar testes que fixam versão/quantidade/listas de migrations: `tests/stage03_migrations.rs`, `tests/stage02_database.rs` (`pending_versions`), `tests/stage12_e2e.rs` (contagem no `db migrate`) e `tests/stage13_docs.rs` se o README citar versão.
5. Adicionar teste de upgrade quando houver dados: aplicar somente até a versão anterior (ver `migration_2_upgrades_existing_v1_rows_with_safe_defaults` em `stage14`), inserir dados legados, rodar `run_migrations` e verificar defaults/constraints.
6. Atualizar queries/structs em `src/` afetados e README se o comportamento visível/schema mudar.
7. Executar `cargo test --test stage03_migrations`, a suíte da feature e `cargo test`.

## Compatibilidade e operação

- CLI antiga contra schema novo falha fechada com `SchemaIncompatible`; CLI nova contra schema antigo falha com `SchemaIncompatible`/`PendingMigrations`. Em instalações que compartilham banco, pare instâncias antigas, faça backup e aplique `scripts db migrate` antes de usar a nova versão.
- Rollback não é automático: restaurar backup ou remover manualmente a linha da versão em `_sqlx_migrations`, desfazer o schema e ajustar `schema_info` antes de voltar ao binário antigo. Nunca editar checksum em `_sqlx_migrations`.
- `scripts db status` é somente leitura; não executa migrations. `scripts db migrate` é explícito e idempotente.
