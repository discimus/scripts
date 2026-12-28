# scripts

CLI em Rust para cadastrar, versionar, gerenciar e executar scripts Python em containers Docker isolados. O PostgreSQL é a fonte persistente de scripts, versões, metadados de ambientes e histórico de execuções; as imagens Docker ficam em cada Docker Engine local.

## Sumário

- [Início rápido](#início-rápido)
- [Funcionalidades](#funcionalidades)
- [Requisitos de sistema](#requisitos-de-sistema)
- [Instalação](#instalação)
- [Configuração do PostgreSQL](#configuração-do-postgresql)
- [Configuração do Docker](#configuração-do-docker)
- [Configuração do `.env`](#configuração-do-env)
- [Aplicação de migrations](#aplicação-de-migrations)
- [Uso da CLI](#uso-da-cli)
- [Política de segurança das execuções](#política-de-segurança-das-execuções)
- [Limitações de segurança e operacionais](#limitações-de-segurança-e-operacionais)
- [Compartilhamento do banco entre instalações](#compartilhamento-do-banco-entre-instalações)
- [Troubleshooting](#troubleshooting)
- [Códigos de saída](#códigos-de-saída)
- [Testes e validação](#testes-e-validação)
- [Contribuição e manutenção](#contribuição-e-manutenção)
- [Estrutura do projeto](#estrutura-do-projeto)

## Início rápido

Pré-requisitos: PostgreSQL acessível, Docker Engine em execução e `docker` no `PATH`.

```bash
# 1. Compile
cargo build --release

# 2. Crie o .env a partir do exemplo e ajuste DATABASE_URL
cp .env.example .env

# 3. Verifique a conexão e aplique as migrations explícitas
scripts db status
scripts db migrate

# 4. Cadastre um script (requirements é obrigatório; pode ser vazio)
scripts add ./script.py --requirements ./requirements.txt --name meu-script

# 5. Execute
scripts run <script-id> --payload '{"customer_id":123}'
```

Por padrão o script executa **sem rede**. Para permitir acesso externo, veja [Permissão de rede por script](#permissão-de-rede-por-script).

Detalhes de configuração e de cada comando estão nas seções abaixo. Para manutenção e contribuição com agentes, consulte [`AGENTS.md`](AGENTS.md).

## Funcionalidades

- Cadastro de scripts com código e `requirements.txt` armazenados no PostgreSQL.
- Versionamento imutável: toda atualização de código ou dependências cria uma nova versão e preserva as anteriores.
- Remoção lógica: scripts removidos saem da listagem padrão, mas versões, imagens e execuções continuam rastreáveis.
- Ambientes Python identificados por hash determinístico de imagem-base, digest, requirements e flags de build, com reutilização e prevenção de builds duplicados concorrentes.
- Execução isolada com política de segurança fixa: usuário não-root, memória/CPU/PIDs limitados, rede desabilitada por padrão, rootfs somente leitura, `tmpfs` em `/tmp`, `--cap-drop=ALL`, `no-new-privileges`, seccomp e AppArmor quando disponível.
- Acesso à internet opcional e administrativo: modo global `EXECUTION_NETWORK_MODE=none|egress` (padrão `none`) mais permissão por script (`scripts network enable|disable`), usando uma rede bridge dedicada com ICC desabilitado. O modo `run` não aceita opções de rede.
- Payload JSON direto ou em arquivo, normalizado e montado como somente leitura em `/workspace/payload.json`.
- Histórico completo de execuções com stdout, stderr, exit code, duração, payload, versão exata e imagem.
- Inspeção e limpeza segura de imagens não utilizadas.
- Recuperação de containers órfãos, execuções interrompidas e diretórios temporários abandonados.
- Migrations explícitas com advisory lock e verificação de compatibilidade do schema.

## Requisitos de sistema

- Rust estável e Cargo (testado com Rust 1.100; edição 2021).
- PostgreSQL 14 ou superior (testado com PostgreSQL 17).
- Docker Engine com o CLI `docker` no `PATH` (testado com Docker 29 em Linux containers; compatível com Docker 20.10.x, sem usar opções como `seccomp=builtin`).
- Acesso ao registry para a imagem-base e ao PyPI (ou índice configurado no `requirements.txt`) durante a construção de ambientes.
- Sistema operacional do host: Linux, macOS ou Windows com Docker Desktop. Os containers de execução são sempre Linux.

## Instalação

```bash
cargo build --release
# binário em target/release/scripts (scripts.exe no Windows)
```

Para desenvolvimento:

```bash
cargo build
cargo test
```

## Configuração do PostgreSQL

Crie um banco e um usuário dedicados. Exemplo com Docker:

```bash
docker run -d --name scripts-postgres \
  -e POSTGRES_USER=scripts \
  -e POSTGRES_PASSWORD=scripts \
  -e POSTGRES_DB=scripts \
  -p 127.0.0.1:5432:5432 \
  postgres:17-alpine
```

A connection string deve usar `postgres://` ou `postgresql://`, com usuário, host e banco. A senha, quando houver, deve ficar no userinfo da URL; nunca é exibida em logs, `Debug` ou na saída de `scripts db status`.

## Configuração do Docker

- O CLI `docker` precisa estar no `PATH` e conectado ao Docker Engine (`docker info` deve funcionar).
- A aplicação executa o CLI do Docker com ambiente sanitizado e um `DOCKER_CONFIG` temporário vazio: variáveis de proxy, tokens e credenciais do usuário não são repassadas ao processo de build. Pulls de registries privados que dependam de credenciais locais não são suportados por esse modelo.
- `DOCKER_HOST` é respeitado para apontar ao Engine (por exemplo, em testes). O Docker Engine usado precisa ser compatível com containers Linux e com as opções de segurança aplicadas.

## Configuração do `.env`

Copie `.env.example` para `.env` e ajuste os valores. O arquivo `.env` está no `.gitignore`; nunca versione segredos. Variáveis já presentes no ambiente têm precedência sobre o `.env`.

A CLI procura `.env` a partir do **diretório atual de execução** e depois nos diretórios pais. O diretório onde o executável está não é consultado. Portanto, ao rodar `scripts` fora da pasta do projeto, variáveis definidas apenas no `.env` do projeto não serão carregadas: defina-as no ambiente (por exemplo, `EXECUTION_NETWORK_MODE=egress`), execute a partir da pasta do projeto ou copie o `.env` para o diretório atual. Nunca use `git add -f .env`.

```env
DATABASE_URL=postgresql://scripts:scripts@localhost:5432/scripts
DEFAULT_PYTHON_IMAGE=python:3.13-slim
DOCKER_MEMORY=128m
DOCKER_CPUS=0.5
DOCKER_PIDS_LIMIT=32
EXECUTION_TIMEOUT=60
EXECUTION_NETWORK_MODE=none
MAX_PAYLOAD_SIZE=1048576
MAX_OUTPUT_SIZE=1048576
RUST_LOG=info
```

| Variável | Obrigatória | Padrão | Validação |
| --- | --- | --- | --- |
| `DATABASE_URL` | sim | — | URL `postgres://`/`postgresql://` com usuário, host e banco |
| `DEFAULT_PYTHON_IMAGE` | não | `python:3.13-slim` | referência de imagem sem espaços e sem iniciar por `-` |
| `DOCKER_MEMORY` | não | `128m` | inteiro positivo com sufixo opcional `b`, `k`, `m`, `g`; entre `6m` e `1t` |
| `DOCKER_CPUS` | não | `0.5` | número finito maior que zero e no máximo 1024 |
| `DOCKER_PIDS_LIMIT` | não | `32` | inteiro entre 1 e 1.000.000 |
| `EXECUTION_TIMEOUT` | não | `60` | inteiro entre 1 e 86.400 (segundos) |
| `EXECUTION_NETWORK_MODE` | não | `none` | `none` (sem rede) ou `egress` (habilita a rede dedicada somente para scripts autorizados); qualquer outro valor falha |
| `MAX_PAYLOAD_SIZE` | não | `1048576` | inteiro entre 1 e 1.073.741.824 (bytes) |
| `MAX_OUTPUT_SIZE` | não | `1048576` | inteiro entre 1 e 1.073.741.824 (bytes, por stream) |
| `RUST_LOG` | não | `warn` | filtro de logs do `tracing` (`error`, `warn`, `info`, `debug`, `trace`) |

A aplicação não executa migrations automaticamente ao conectar ou ao iniciar. O schema precisa ser migrado explicitamente. A CLI verifica se a versão do schema do banco (`schema_info.schema_version`) é compatível com a versão esperada pela CLI antes de operações de domínio.

## Aplicação de migrations

```bash
scripts db status
scripts db migrate
```

`db status` apenas testa a conectividade e informa host, porta, banco, usuário, versão do servidor, quantidade de migrations aplicadas/pendentes e compatibilidade do schema. `db migrate` obtém um advisory lock PostgreSQL, aplica as migrations pendentes e libera o lock mesmo em caso de falha. Execuções concorrentes do comando são seguras: apenas uma instância aplica cada migration.

## Uso da CLI

### Cadastro

```bash
scripts add ./script.py \
  --requirements ./requirements.txt \
  --name data-processor \
  --description "Processamento de dados"
```

- `--requirements` é obrigatório. Um arquivo de requirements vazio é válido e representa um ambiente sem dependências extras.
- `--name` é opcional; sem ele, é usado o nome do arquivo sem extensão.
- `--description` é opcional.
- O arquivo Python deve ser UTF-8, não vazio e não binário. O arquivo de requirements deve ser UTF-8.
- Os conteúdos são copiados para o PostgreSQL. Os arquivos originais não são necessários depois do cadastro.
- O cadastro prepara o ambiente Docker antes de gravar o script. Se o build falhar (por exemplo, requirements inválido), nenhum script é criado.
- Nomes de scripts ativos são únicos (comparação sem diferenciar maiúsculas/minúsculas). Após remoção lógica, o nome pode ser reutilizado.

### Listagem e consulta

```bash
scripts list
scripts list --all            # inclui scripts removidos logicamente
scripts show <id>
scripts show <id> --version 1 # exibe uma versão específica
```

`show` exibe metadados, imagem associada, hash de requirements, conteúdo do script e requirements da versão solicitada.

### Atualização e versionamento

```bash
scripts update <id> ./new-script.py
scripts update <id> --requirements ./requirements.txt
scripts update <id> ./new-script.py --requirements ./requirements.txt
```

- Toda atualização cria uma nova versão imutável; versões anteriores nunca são sobrescritas.
- Atualizações apenas de código preservam a imagem já associada.
- Atualizações de requirements preparam/reutilizam um novo ambiente e o associam à nova versão.
- O controle é otimista por `lock_version`. Em conflito, a CLI falha com mensagem explícita e não sobrescreve alterações.
- Para exigir uma revisão específica: `--expected-lock-version <n>` em `update`, `enable`, `disable` e `remove`.

### Ativação, desativação e remoção

```bash
scripts enable <id>
scripts disable <id>
scripts remove <id>
```

Scripts desabilitados não podem ser executados. `remove` é uma remoção lógica idempotente: o script sai de `list`, mas continua em `list --all`, `show`, no histórico de execuções e nas imagens associadas. Registros físicos de versões não podem ser alterados nem excluídos (trigger no banco).

### Permissão de rede por script

O acesso à internet é uma política administrativa explícita, desligada por padrão. Ele exige **duas condições**:

1. `EXECUTION_NETWORK_MODE=egress` na configuração da instalação (kill switch global);
2. permissão no script, concedida por comando administrativo:

```bash
scripts network enable <id>
scripts network disable <id>
scripts network status <id>
```

- Scripts novos nascem com `network_enabled = false`.
- `scripts network enable/disable` aceita `--expected-lock-version <n>` e usa o mesmo lock otimista das demais alterações; a operação é idempotente.
- `scripts network enable` apenas com o modo global `none` emite um aviso: a permissão fica registrada, mas a rede efetiva continua `none`.
- `scripts run` não possui nenhuma flag de rede; o script e o payload não conseguem alterar a política.
- A rede efetiva é `egress` somente quando o modo global é `egress` **e** o script tem `network_enabled = true` (e não foi removido). Caso contrário é `none`.
- `scripts list`, `scripts show`, `scripts network status`, `scripts executions list` e `scripts executions show` exibem a permissão e/ou a rede efetiva da execução.

Quando a rede efetiva é `egress`, a aplicação garante a rede Docker bridge dedicada `scripts-egress` (criada automaticamente se ausente, com `com.docker.network.bridge.enable_icc=false` e labels `scripts.managed=true` / `scripts.kind=egress`). Se existir uma rede com esse nome que não seja a rede gerenciada — driver diferente, `internal=true` ou labels ausentes — a execução falha fechada com `infra_error`, sem criar o container. A rede é compartilhada pelas execuções autorizadas da instalação; o ICC desabilitado impede a comunicação direta entre containers nessa rede, mas **não** bloqueia acesso à rede local, ao gateway do host ou à internet.

O modo `egress` dá saída irrestrita à internet (sem proxy ou allowlist por domínio). Use apenas com scripts confiáveis. Para permitir internet, configure `EXECUTION_NETWORK_MODE=egress` no `.env`/ambiente, aplique a migration 2 com `scripts db migrate` e autorize o script com `scripts network enable <id>`.

### Execução com payload direto ou em arquivo

```bash
scripts run <id> --payload '{"customer_id":123}'
scripts run <id> --payload @./payload.json
```

- `--payload` aceita JSON diretamente ou `@caminho` para um arquivo (inclusive caminhos com espaços).
- Se omitido, o payload padrão é `{}`.
- O JSON é validado com `serde_json`, limitado por `MAX_PAYLOAD_SIZE`, normalizado de forma compacta e determinística (chaves ordenadas) e gravado em `payload.json` no diretório temporário da execução.
- O caminho original do arquivo nunca é enviado ao container. Apenas o diretório temporário é montado, como somente leitura, em `/workspace`, junto com `script.py`.
- O script lê os dados com:

```python
import json

with open("/workspace/payload.json", encoding="utf-8") as file:
    payload = json.load(file)
```

A CLI imprime o ID da execução, status, exit code, duração, stdout e stderr. O código de saída do comando é `0` somente quando a execução termina com `succeeded`; falha do script, timeout e erro de infraestrutura retornam código diferente de zero, mas o registro correspondente é persistido no histórico.

### Histórico de execuções

```bash
scripts executions list
scripts executions list --script <script-id>
scripts executions list --status failed
scripts executions list --status timeout --limit 10
scripts executions show <execution-id>
```

Estados possíveis: `pending`, `running`, `succeeded`, `failed`, `timeout`, `infra_error`.

O registro é criado como `pending` antes da execução do container, atualizado para `running` e finalizado com o resultado real. O histórico guarda script, versão exata, imagem, payload, status, rede efetiva (`none` ou `egress`), exit code, stdout, stderr, duração, início, término e erro (de script ou infraestrutura). O histórico permanece disponível após atualização ou remoção lógica do script.

### Gerenciamento de imagens

```bash
scripts images list
scripts images inspect <image-id>
scripts images cleanup
```

- `images list` mostra ID, imagem-base, status do build, disponibilidade no Docker Engine local, tag, hash completo do ambiente e data de criação.
- `images inspect` mostra digest da imagem-base, hash do ambiente, tag, estado, erro de build, disponibilidade local e scripts associados.
- `images cleanup` remove apenas imagens sem nenhuma versão de script e sem nenhuma execução associada. Imagens usadas por versões antigas ou compartilhadas entre scripts são preservadas. A remoção local e a exclusão do registro no banco ocorrem sob lock e verificação de uso; se uma imagem estiver em uso, nada é removido.
- Se o banco tiver a imagem como `ready`, mas o Docker local não a tiver (por exemplo, após limpeza manual), a próxima execução reconstrói a imagem com o mesmo digest/hash registrado.

### Recuperação

```bash
scripts recover
```

`recover` remove containers gerenciados órfãos (identificados por labels `scripts.managed=true`, `scripts.kind=execution`, `scripts.execution_id`, `scripts.script_id` e `scripts.scope`), marca como `failed` execuções `pending`/`running` antigas que ficaram sem processo correspondente — inclusive registros cujo container já não existe — e remove diretórios temporários abandonados `scripts-exec-*` (execuções), `scripts-image-build-*` (contextos de build) e `scripts-docker-config-*` (configuração vazia do CLI Docker). O label `scripts.scope` é um hash estável de `current_database()` + `current_schema()`: instâncias que compartilham o mesmo banco/schema compartilham o escopo, enquanto outro banco/schema no mesmo Docker Engine nunca é tocado pela recuperação. Containers de execuções recentes de outra instância são preservados. O comando é idempotente.

O comando `run` também executa uma recuperação oportunista antes de iniciar, usando como limiar `EXECUTION_TIMEOUT + 30s`. Uma execução interrompida nunca é convertida em sucesso.

## Política de segurança das execuções

A política é definida exclusivamente pela aplicação e não pode ser alterada por argumentos do script, payload ou opções da CLI:

- usuário e grupo `65534:65534` (nobody);
- `--memory` e `--memory-swap` iguais a `DOCKER_MEMORY`;
- `--cpus` igual a `DOCKER_CPUS`;
- `--pids-limit` igual a `DOCKER_PIDS_LIMIT`;
- `--network none` por padrão; somente scripts autorizados, com modo global `egress`, usam `--network scripts-egress` (rede bridge dedicada com ICC desabilitado);
- filesystem raiz somente leitura (`--read-only`);
- `/workspace` montado como bind somente leitura contendo apenas `script.py` e `payload.json`;
- `/tmp` como `tmpfs` com `rw,nosuid,nodev,noexec,size=16m`;
- `--cap-drop=ALL`;
- `--security-opt no-new-privileges:true`;
- perfil seccomp padrão do Docker, aplicado automaticamente por omissão: a CLI não passa `--security-opt seccomp=...` (evita `seccomp=builtin`, incompatível com Docker 20.10.x) e nunca usa `seccomp=unconfined`;
- `--security-opt apparmor=docker-default` somente quando o daemon reporta AppArmor disponível;
- ambiente do container mínimo (`PYTHONDONTWRITEBYTECODE`, `PYTHONUNBUFFERED`, `HOME`, `TMPDIR`), sem variáveis do host, sem socket Docker e sem diretórios arbitrários do host;
- timeout controlado pela aplicação: ao expirar, o container é morto com `docker kill` e removido, não apenas a espera é interrompida;
- stdout e stderr são limitados a `MAX_OUTPUT_SIZE` bytes cada, tanto em memória quanto no histórico; saídas maiores continuam sendo drenadas e o excedente é descartado.

O código Python nunca é incorporado à imagem. O build recebe apenas `Dockerfile` e `requirements.txt`; a imagem é identificada por `SHA-256` de: versão do schema de ambiente, imagem-base, digest da imagem-base, hash do conteúdo de requirements e flags de build do pip.

## Limitações de segurança e operacionais

- O isolamento depende do Docker Engine e das funcionalidades de cgroups/seccomp do kernel do host. Um daemon Docker comprometido ou configurado de forma insegura não é mitigado pela CLI.
- AppArmor é aplicado somente se o daemon reportar suporte; em hosts sem AppArmor, o perfil não é aplicado e isso é refletido pelos recursos disponíveis do host.
- O perfil seccomp aplicado é o perfil padrão do Docker Engine local. Versões mais antigas do Engine podem ter um perfil menos restritivo que versões novas, e um daemon configurado com perfil padrão customizado/permissivo afeta os containers; mantenha o Docker atualizado e confiável. A CLI não passa `seccomp=builtin` para manter compatibilidade com Docker 20.10.x e nunca usa `seccomp=unconfined`.
- O build de imagens precisa de rede para baixar pacotes Python. O container de execução fica sem rede por padrão; no modo `egress` autorizado ele tem saída irrestrita para a internet e potencial acesso à rede local/gateway do host. Índices privados que exijam credenciais não são suportados porque o CLI do Docker roda com configuração vazia e ambiente sanitizado.
- O modo `egress` não possui proxy, allowlist de domínios, bloqueio de IPs privados/metadata nem auditoria de tráfego. Scripts autorizados compartilham a rede `scripts-egress`; o ICC desabilitado impede comunicação direta entre containers dessa rede, mas não impede acesso ao host, à LAN ou a qualquer destino da internet. Para scripts não confiáveis ou restrição de destinos seria necessário um proxy de egresso com allowlist.
- Habilitar rede em um script não concede privilégios de container: usuário não-root, capabilities removidas, filesystem somente leitura e demais limites continuam aplicados. Ainda assim, o script pode exfiltrar qualquer dado a que tenha acesso (payload, stdout, código etc.).
- Requirements com versões fixas e hashes (`--require-hashes`) aumentam a reprodutibilidade, mas a CLI não reescreve nem trava automaticamente as versões do arquivo; o hash do ambiente cobre exatamente o conteúdo informado.
- O `payload.json` é montado somente leitura, mas seu conteúdo é armazenado no histórico (JSONB). Não coloque segredos desnecessários no payload.
- Stdout/stderr acima do limite são truncados no histórico e na saída do comando; o processo não é interrompido apenas por excesso de saída.
- A CLI não oferece opções em `run` para relaxar a política de segurança: não é possível escolher rede, montar volumes arbitrários, executar como root ou alterar limites. A única exceção administrativa é a permissão de rede por script descrita acima, limitada à rede `scripts-egress`.
- O `Dockerfile` usa a imagem-base fixada por digest. Se a tag original apontar para outro digest posteriormente, novos ambientes usarão o novo digest (e novo hash); versões antigas continuam tentando usar o digest registrado.
- O timeout usa `docker kill` e depois inspeção/remoção. Em caso de indisponibilidade do Docker durante a limpeza, o container pode permanecer órfão até `scripts recover` (ou a recuperação oportunista) conseguir removê-lo.
- Falhas de escrita no histórico durante a finalização deixam o registro como `running` e retornam erro; a recuperação posterior marca esse registro como `failed`, nunca como sucesso.
- O banco é compartilhado entre instalações, mas as imagens Docker são locais a cada Docker Engine. Cada instalação precisa construir ou obter localmente a mesma imagem; o hash/digest registrado no banco permite reconstruí-la de forma determinística.

## Compartilhamento do banco entre instalações

Duas ou mais instalações da CLI podem apontar para o mesmo `DATABASE_URL`:

- migrations são protegidas por advisory lock e executadas de forma idempotente;
- o schema é versionado e verificado por todas as instâncias;
- atualizações de scripts usam lock otimista (`lock_version`) e nunca sobrescrevem silenciosamente;
- builds do mesmo ambiente são serializados por advisory lock derivado do hash do ambiente;
- imagens ficam no Docker Engine local de cada instalação; o PostgreSQL guarda apenas metadados (imagem-base, digest, hash, tag, status). Se a imagem local não existir, a instância reconstrói a partir do digest e requirements registrados;
- execuções de instâncias diferentes podem ocorrer simultaneamente; containers usam labels (incluindo o escopo banco/schema) e IDs únicos, e a recuperação preserva execuções ativas recentes e containers de outros escopos;
- instâncias que compartilham o mesmo banco/schema devem usar o mesmo `EXECUTION_TIMEOUT` (ou um valor maior nas instâncias que executam), pois o limiar de recuperação é `EXECUTION_TIMEOUT + 30s`; uma instância com timeout muito menor pode considerar órfã uma execução longa legítima de outra.

## Troubleshooting

### `variável de ambiente obrigatória ausente: DATABASE_URL`

O `.env` é procurado no diretório atual e nos pais, não ao lado do executável. Verifique se você está executando de dentro do projeto ou defina `DATABASE_URL` no ambiente. Confira também se o arquivo se chama exatamente `.env` (não `.env.txt`). Para diagnóstico seguro, não imprima a URL completa; use `scripts db status`, que mascara credenciais.

### Script habilitado para rede, mas a execução mostra `Rede: none`

A rede efetiva exige **duas** condições: `EXECUTION_NETWORK_MODE=egress` na invocação atual e `network_enabled = true` no script. Rode `scripts network status <id>` **no mesmo diretório/ambiente** em que você executa `scripts run`. Se o `.env` do projeto não foi carregado (execução a partir de outra pasta), o modo global volta ao padrão `none`. O histórico (`scripts executions show <execution-id>`) mostra a rede realmente aplicada.

### `Temporary failure in name resolution` ou `could not translate host name`

Confirme primeiro a rede efetiva no histórico. Com `Rede: none`, o container tem apenas loopback e nenhuma rota: o DNS falha mesmo que o host resolva o nome normalmente. Habilite o modo global e a permissão do script conforme [Permissão de rede por script](#permissão-de-rede-por-script). Com `Rede: egress`, o container usa o DNS embutido do Docker (`127.0.0.11`); se o problema persistir, valide DNS e TCP a partir de um container temporário na rede `scripts-egress`:

```bash
docker run --rm --network scripts-egress python:3.13-slim \
  python3 -c "import socket; print(socket.getaddrinfo('aws-1-us-east-2.pooler.supabase.com', 5432))"
```

### `Network is unreachable` ao conectar ao Supabase direto

O hostname direto `db.<projeto>.supabase.co` pode ter somente registro DNS `AAAA` (IPv6), enquanto a rede `scripts-egress` é IPv4-only (`EnableIPv6: false`). O host pode funcionar por IPv6 e o container não. Para uso em container, utilize o endpoint IPv4 do **Supabase Connection Pooler** (Session pooler na porta 5432 é a opção mais compatível com `psycopg2`; Transaction pooler na 6543 tem restrições de sessão/prepared statements). Copie hostname e usuário do painel do Supabase; não versione a connection string.

### `schema incompatível` ou `migrations pendentes`

O banco e a CLI precisam estar na mesma versão de schema. Use o binário correspondente à versão desejada e execute `scripts db migrate` (faça backup antes em bancos compartilhados). Nunca edite uma migration já aplicada nem aplique SQL manualmente no lugar de `scripts db migrate`.

### `a rede 'scripts-egress' já existe, mas não é uma rede bridge de egresso gerenciada`

Existe uma rede com esse nome sem os labels/driver esperados. A aplicação falha fechada e não a reutiliza. Remova ou renomeie a rede conflitante ou permita que a CLI crie a rede gerenciada. Não use uma rede `--internal` ou de outro driver.

### Docker indisponível, imagem ausente ou container órfão

- Verifique `docker info` e `DOCKER_HOST`.
- Se a imagem está no banco como `ready`, mas ausente no Docker local, a próxima execução tenta reconstruí-la com o mesmo digest/hash; é necessário acesso ao registry para a imagem-base.
- Containers e temporários remanescentes de interrupções podem ser limpos com `scripts recover`; ele preserva execuções ativas recentes de outras instâncias e containers de outros bancos/schemas.

## Códigos de saída

- `0`: sucesso; em `run`, somente quando o status final é `succeeded`.
- `1`: erro operacional, falha de validação, conflito, falha de script, timeout ou erro de infraestrutura.
- `2`: erro de uso/argumentos inválidos do clap.

## Testes e validação

Os testes unitários e de integração ficam em `src/` e `tests/`. Testes marcados como integração usam PostgreSQL e Docker reais; não há mocks para substituir esses comportamentos. Convenções e mapa das suítes para manutenção estão em [`tests/AGENTS.md`](tests/AGENTS.md).

Infraestrutura de teste recomendada:

```bash
# PostgreSQL descartável para testes
docker run -d --name scripts-postgres-test \
  -e POSTGRES_USER=scripts \
  -e POSTGRES_PASSWORD=scripts_test_password \
  -e POSTGRES_DB=scripts_test \
  -p 127.0.0.1:55432:5432 \
  postgres:17-alpine

# Imagem-base usada pelos testes
docker pull python:3.13-slim
```

Os testes usam por padrão `postgresql://scripts:scripts_test_password@127.0.0.1:55432/scripts_test`. Para outro banco, defina `TEST_DATABASE_URL`. Quando `TEST_DATABASE_URL` não é definida e o PostgreSQL padrão não está acessível, o helper de testes tenta iniciar/criar automaticamente o container `scripts-postgres-test` com `docker` (o comando acima continua sendo a forma explícita de preparar a infraestrutura). Cada teste cria um schema isolado e o remove ao final. O build de dependências nos testes end-to-end baixa `six==1.16.0` do PyPI.

Comandos de validação:

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo build
cargo build --release
cargo test
```

Suítes por etapa:

```bash
cargo test --test stage01_foundation
cargo test --test stage02_database
cargo test --test stage03_migrations
cargo test --test stage04_persistence
cargo test --test stage05_crud
cargo test --test stage06_images
cargo test --test stage07_payload
cargo test --test stage08_execution
cargo test --test stage09_history
cargo test --test stage10_images_admin
cargo test --test stage11_recovery
cargo test --test stage12_e2e
cargo test --test stage13_docs
cargo test --test stage14_network
```

Em ambientes sem Docker ou sem PostgreSQL acessível, os testes correspondentes falham com mensagem explícita; provisione a infraestrutura acima antes de executá-los.

## Contribuição e manutenção

Antes de alterar código, migrations ou testes, leia os guias operacionais para agentes e mantenedores:

- [`AGENTS.md`](AGENTS.md) — regras de ouro, mapa do repositório, comandos, receitas de mudança e economia de contexto;
- [`src/AGENTS.md`](src/AGENTS.md) — arquitetura, camadas, padrões de erro/SQLx e fluxos de alteração no código;
- [`src/execution/AGENTS.md`](src/execution/AGENTS.md) — política de segurança, rede, timeout, output, labels e recuperação;
- [`tests/AGENTS.md`](tests/AGENTS.md) — infraestrutura de teste, isolamento, paralelismo e suítes;
- [`migrations/AGENTS.md`](migrations/AGENTS.md) — versionamento de schema, imutabilidade e passos para novas migrations.

Regras práticas:

- mantenha README para comportamento visível ao usuário e AGENTS para manutenção/invariantes, sem duplicar conteúdo;
- atualize a documentação na mesma alteração que mudar comando, configuração, schema ou política de segurança;
- não inclua segredos, `.env`, URLs reais de banco ou credenciais em exemplos, testes ou documentação;
- valide com `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test --test stage13_docs` e a suíte afetada antes de finalizar.

## Estrutura do projeto

```text
scripts/
├── Cargo.toml
├── Cargo.lock
├── .gitignore
├── .env.example
├── README.md
├── AGENTS.md
├── migrations/
│   ├── AGENTS.md
│   ├── 0001_initial.sql
│   └── 0002_network_permission.sql
├── src/
│   ├── AGENTS.md
│   ├── main.rs
│   ├── lib.rs
│   ├── cli/mod.rs
│   ├── config/mod.rs
│   ├── database/mod.rs
│   ├── scripts/mod.rs
│   ├── images/mod.rs
│   ├── execution/
│   │   ├── AGENTS.md
│   │   ├── mod.rs
│   │   ├── container.rs
│   │   ├── payload.rs
│   │   └── recovery.rs
│   └── common/
│       ├── mod.rs
│       └── docker.rs
└── tests/
    ├── AGENTS.md
    ├── common/mod.rs
    ├── stage01_foundation.rs
    ├── ...
    ├── stage13_docs.rs
    └── stage14_network.rs
```
