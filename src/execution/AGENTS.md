# AGENTS.md — `src/execution/`

Leia [`../../AGENTS.md`](../../AGENTS.md) e [`../AGENTS.md`](../AGENTS.md) antes. Esta é a área de maior risco de segurança: alterações aqui exigem testes reais de container e revisão da política.

## Arquivos

- `mod.rs`: `ExecutionStatus`, `ExecutionRecord`, `run_script`, `get_execution`, `list_executions`, `finalize_execution`.
- `container.rs`: `ExecutionLimits`, `ContainerTermination`, `ContainerRun`, `build_create_args`, `execute_container`, `EGRESS_NETWORK_NAME = "scripts-egress"`.
- `payload.rs`: `parse_payload`, `PreparedWorkspace`.
- `recovery.rs`: `database_scope`, `recover_orphans`, `RecoveryReport`, `MANAGED_LABEL = "scripts.managed=true"`, `SCOPE_LABEL = "scripts.scope"`.

## Política de segurança obrigatória (`build_create_args`)

Nunca remover ou enfraquecer sem decisão explícita de segurança, migration de política e testes:

- `--user 65534:65534`, `--memory`/`--memory-swap` iguais, `--cpus`, `--pids-limit`;
- `--network none` por padrão; `--network scripts-egress` somente em `NetworkMode::Egress`;
- `--read-only`, `--cap-drop ALL`, `--security-opt no-new-privileges:true`;
- perfil seccomp padrão do Docker aplicado por omissão: **não** passar `--security-opt seccomp=builtin` (Docker 20.10.x interpreta `builtin` como arquivo e falha no `create`) e **nunca** passar `seccomp=unconfined`; `apparmor=docker-default` somente se `docker info` reportar AppArmor;
- `--tmpfs /tmp:rw,nosuid,nodev,noexec,size=16m`;
- mount bind somente leitura do workspace em `/workspace`, com apenas `script.py` e `payload.json`;
- `--env` apenas `PYTHONDONTWRITEBYTECODE=1`, `PYTHONUNBUFFERED=1`, `HOME=/tmp`, `TMPDIR=/tmp`;
- sem socket Docker, sem diretório arbitrário do host, sem variáveis do host;
- comando final `python3 -B /workspace/script.py`.

`scripts run` não expõe opções de rede/segurança. O payload e o script não podem controlar nenhum argumento do container.

## Rede de egresso

- `NetworkMode::None` → `--network none`; `NetworkMode::Egress` → `--network scripts-egress`.
- `ensure_egress_network("scripts-egress")` em `common/docker.rs` inspeciona/cria a rede bridge com `com.docker.network.bridge.enable_icc=false` e labels `scripts.managed=true`/`scripts.kind=egress`. Qualquer rede existente com driver/labels/internal incompatíveis causa erro **fail closed**.
- `scripts-egress` é IPv4-only (`EnableIPv6: false`). DNS no container com rede usa `127.0.0.11`; em `--network none` o container só tem loopback e DNS falha, mesmo com hostname válido.
- Hostnames diretos do Supabase podem ser IPv6-only; para containers use o pooler IPv4. Não “corrigir” DNS/rotas contornando a política.
- A rede efetiva é calculada em `run_script` sob `SELECT ... FOR KEY SHARE` do script: exige `config.execution_network_mode == Egress` e `network_enabled`; é gravada em `executions.network_mode` desde o `pending`.
- ICC desabilitado bloqueia comunicação direta entre containers na mesma `scripts-egress`, mas a rede continua dando acesso à internet, à LAN e ao gateway do host. Isso é risco documentado; não prometer isolamento de egresso.

## Fluxo de `run_script`

1. `ensure_schema_compatible`, `database_scope` e parsing do payload (limite `MAX_PAYLOAD_SIZE`).
2. Validar script: existe, não removido, `enabled`; buscar versão atual e imagem; `ensure_image_available` (mesmo digest/hash, rebuild se ausente).
3. Criar `PreparedWorkspace` (tempdir `scripts-exec-<id>-*` com `script.py` e `payload.json`).
4. Transação: travar script/imagem (`FOR KEY SHARE`), recalcular rede efetiva, inserir execução `pending`; commit; atualizar para `running` com `started_at`.
5. `execute_container` com `scope` e `effective_network`.
6. Fechar workspace; mapear terminação para `succeeded`/`failed`/`timeout`/`infra_error`; `finalize_execution` com até 3 tentativas.
7. `infra_error`/`container_start` não têm exit code do script (gravar `NULL`).

- `ContainerTermination`: `Exited { exit_code }`, `TimedOut`, `StartError`, `InfrastructureError`. `Exited(0)` é sucesso; código diferente é `failed`. Docker indisponível e falha de rede/limpeza são `infra_error` com prefixo `docker_infrastructure:`; falha de create/start é `container_start:`.
- Timeout: `tokio::time::timeout` sobre `child.wait()`; ao expirar chamar `docker kill` (não apenas abortar a espera), aguardar o CLI, inspecionar estado e remover. Duração medida do início do `start` até o término.
- Saída: ler stdout/stderr concorrentemente, manter apenas `max_output_size` bytes e drenar o resto; `decode_utf8_capped` garante o limite em bytes mesmo com UTF-8 multibyte.
- `finalize_execution`: `UPDATE ... WHERE id = $1 AND status = 'running'`; se falhar após retries, retornar `ExecutionError::Finalize` e deixar `running` para a recuperação (nunca marcar sucesso).
- `ContainerRun`/`execute_container` sempre tentam `docker rm -f`; falha de remoção vira `infra_error`.

## Payload e workspace

- `--payload` aceita JSON inline ou `@caminho` (inclusive espaços). `parse_payload` lê bytes limitados, rejeita vazio/UTF-8 inválido/JSON inválido, normaliza com `serde_json::to_string(&Value)` (chaves ordenadas).
- Caminho original nunca é copiado nem montado; workspace contém somente `script.py` e `payload.json`.
- `PreparedWorkspace::close()` deve ser chamado em todo caminho após a execução; falha de cleanup é logada e o diretório fica para `recover_orphans`.

## Recuperação

- `database_scope(pool)` = primeiros 32 hex de SHA-256(`"scripts-scope-v1\0" + current_database + "\0" + current_schema`); labels de containers incluem `scripts.scope`.
- `recover_orphans(pool, docker, temp_root, stale_after)`:
  - lista containers `scripts.managed=true`; ignora containers de outro `scripts.scope`; remove containers de execuções terminais, inexistentes, sem `execution_id` ou stale (`idade >= stale_after`);
  - para `pending`/`running` stale, atualiza para `failed` com erro `"execução interrompida ou órfã; recuperada pela CLI"`, `finished_at`, `duration_ms`; nunca sucesso;
  - varre `executions` `pending`/`running` antigos mesmo sem container e marca `failed`;
  - remove diretórios em `temp_root` com prefixos `scripts-exec-`, `scripts-image-build-`, `scripts-docker-config-` mais antigos que `stale_after`;
  - é idempotente e preserva execuções ativas recentes de outras instâncias.
- `run` chama recuperação oportunista com `EXECUTION_TIMEOUT + 30s` antes de executar. Instâncias que compartilham banco/schema devem usar timeout compatível.
- Cuidado com testes paralelos: a rede `scripts-egress` e o advisory lock de migration são globais; `database_scope` isola containers por schema de teste.

## Testes obrigatórios

| Alteração | Suítes |
|---|---|
| Container/segurança/timeout/output | `stage08`, `stage11` |
| Payload/workspace | `stage07`, `stage08` |
| Rede/egress/DNS/falha fechada | `stage08`, `stage14` |
| Histórico/finalização | `stage09`, `stage11` |
| Recuperação/cleanup | `stage11` |
| E2E | `stage12` |

Use PostgreSQL e Docker reais. Testes de rede não devem depender da internet pública: `stage14` usa servidor HTTP local, `host.docker.internal` e gateway da rede. Ao alterar argumentos de segurança, atualize os testes unitários de `build_create_args` e execute `stage08`/`stage14`. Os testes reais leem `Seccomp:` de `/proc/self/status` e exigem valor `2` (filtro ativo), garantindo que o perfil padrão continua aplicado sem argumento explícito; os testes unitários exigem ausência de `seccomp=` e de `--privileged`.
