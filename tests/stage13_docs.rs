mod common;

use std::path::{Path, PathBuf};

use common::{assert_success, tempdir};

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn help(args: &[&str], cwd: &Path) -> String {
    let mut command = assert_cmd::Command::cargo_bin("scripts").expect("binário");
    command
        .current_dir(cwd)
        .env_remove("DATABASE_URL")
        .env("RUST_LOG", "warn")
        .args(args);
    let out = common::output(command);
    assert_success(&out);
    common::stdout(&out)
}

#[test]
fn all_help_commands_work_without_configuration() {
    let dir = tempdir();
    let root = help(&["--help"], dir.path());
    for command in [
        "db",
        "add",
        "list",
        "show",
        "update",
        "enable",
        "disable",
        "network",
        "remove",
        "run",
        "executions",
        "images",
        "recover",
    ] {
        assert!(
            root.contains(command),
            "ajuda raiz não lista '{command}':\n{root}"
        );
    }

    let db = help(&["db", "--help"], dir.path());
    assert!(db.contains("status") && db.contains("migrate"), "{db}");

    let add = help(&["add", "--help"], dir.path());
    for flag in ["--requirements", "--name", "--description"] {
        assert!(add.contains(flag), "add --help não contém {flag}:\n{add}");
    }

    let list = help(&["list", "--help"], dir.path());
    assert!(list.contains("--all"), "{list}");

    let show = help(&["show", "--help"], dir.path());
    assert!(show.contains("--version"), "{show}");

    let update = help(&["update", "--help"], dir.path());
    assert!(update.contains("--requirements"), "{update}");
    assert!(update.contains("--expected-lock-version"), "{update}");

    let run = help(&["run", "--help"], dir.path());
    assert!(run.contains("--payload"), "{run}");
    assert!(!run.contains("--privileged"), "{run}");
    assert!(
        !run.contains("--network"),
        "opções de segurança não podem ser expostas:\n{run}"
    );

    let executions = help(&["executions", "--help"], dir.path());
    assert!(
        executions.contains("list") && executions.contains("show"),
        "{executions}"
    );
    let exec_list = help(&["executions", "list", "--help"], dir.path());
    for flag in ["--script", "--status", "--limit"] {
        assert!(exec_list.contains(flag), "{flag} ausente em:\n{exec_list}");
    }

    let images = help(&["images", "--help"], dir.path());
    for sub in ["list", "inspect", "cleanup"] {
        assert!(
            images.contains(sub),
            "images --help não lista {sub}:\n{images}"
        );
    }
    let images_inspect = help(&["images", "inspect", "--help"], dir.path());
    assert!(images_inspect.contains("<IMAGE_ID>"), "{images_inspect}");

    let network = help(&["network", "--help"], dir.path());
    for sub in ["enable", "disable", "status"] {
        assert!(
            network.contains(sub),
            "network --help não lista {sub}:\n{network}"
        );
    }

    let recover = help(&["recover", "--help"], dir.path());
    assert!(recover.contains("Recupera"), "{recover}");
}

#[test]
fn readme_documents_installation_configuration_and_all_features() {
    let readme = include_str!("../README.md");
    for expected in [
        "## Sumário",
        "## Início rápido",
        "## Requisitos de sistema",
        "## Instalação",
        "## Configuração do PostgreSQL",
        "## Configuração do Docker",
        "## Configuração do `.env`",
        "## Aplicação de migrations",
        "scripts db status",
        "scripts db migrate",
        "scripts add ./script.py",
        "--requirements ./requirements.txt",
        "scripts list",
        "scripts show <id>",
        "scripts update <id> ./new-script.py",
        "scripts update <id> --requirements ./requirements.txt",
        "scripts enable <id>",
        "scripts disable <id>",
        "scripts network enable <id>",
        "scripts network disable <id>",
        "scripts network status <id>",
        "EXECUTION_NETWORK_MODE=none",
        "scripts-egress",
        "scripts remove <id>",
        "scripts run <id> --payload '{\"customer_id\":123}'",
        "scripts run <id> --payload @./payload.json",
        "scripts executions list",
        "scripts executions show",
        "scripts images list",
        "scripts images inspect",
        "scripts images cleanup",
        "/workspace/payload.json",
        "## Política de segurança das execuções",
        "## Limitações de segurança e operacionais",
        "## Compartilhamento do banco entre instalações",
        "## Troubleshooting",
        "## Contribuição e manutenção",
        "Rede: none",
        "Temporary failure in name resolution",
        "Network is unreachable",
        "AGENTS.md",
        "tests/AGENTS.md",
        "src/AGENTS.md",
        "src/execution/AGENTS.md",
        "migrations/AGENTS.md",
        "Docker Engine local",
        "cargo build --release",
        "cargo clippy --all-targets --all-features -- -D warnings",
        "cargo fmt --check",
        "TEST_DATABASE_URL",
        "scripts recover",
    ] {
        assert!(readme.contains(expected), "README não contém: {expected}");
    }
}

#[test]
fn agents_docs_exist_are_concise_and_route_the_maintenance_workflow() {
    let manifest = manifest_dir();
    let required_sections: &[(&str, usize, &[&str])] = &[
        (
            "AGENTS.md",
            150,
            &[
                "## Regras de ouro",
                "## Mapa do repositório",
                "## Comandos",
                "## Receitas de mudança",
                "## Invariantes críticos",
                "## Economia de contexto",
                "## Validação",
                "src/AGENTS.md",
                "src/execution/AGENTS.md",
                "tests/AGENTS.md",
                "migrations/AGENTS.md",
            ],
        ),
        (
            "src/AGENTS.md",
            130,
            &[
                "## Arquitetura e dependências",
                "## Padrões obrigatórios",
                "## Receitas",
                "## Testes por área",
                "execution/AGENTS.md",
                "../migrations/AGENTS.md",
                "../tests/AGENTS.md",
            ],
        ),
        (
            "src/execution/AGENTS.md",
            140,
            &[
                "## Política de segurança obrigatória",
                "## Rede de egresso",
                "## Fluxo de `run_script`",
                "## Recuperação",
                "## Testes obrigatórios",
                "scripts-egress",
                "scripts.scope",
                "stage14",
            ],
        ),
        (
            "tests/AGENTS.md",
            150,
            &[
                "## Infraestrutura",
                "## Cuidados de paralelismo e isolamento",
                "## Mapa das suítes",
                "TestDb::new()",
                "TEST_DATABASE_URL",
                "stage14_network",
            ],
        ),
        (
            "migrations/AGENTS.md",
            120,
            &[
                "## Regras",
                "## Schema atual (versão 2)",
                "## Passos para uma nova migration",
                "CURRENT_SCHEMA_VERSION",
                "0002_network_permission.sql",
            ],
        ),
    ];

    for (relative, max_lines, expected) in required_sections {
        let path = manifest.join(relative);
        let content = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("AGENTS ausente ou ilegível em {relative}: {e}"));
        let lines = content.lines().count();
        assert!(
            lines <= *max_lines,
            "{relative} tem {lines} linhas, acima do limite de {max_lines}; mantenha o guia conciso"
        );
        for needle in *expected {
            assert!(
                content.contains(needle),
                "{relative} não contém a referência obrigatória: {needle}"
            );
        }
        assert_local_markdown_links_exist(&manifest, relative, &content);
    }

    let readme = include_str!("../README.md");
    assert_local_markdown_links_exist(&manifest, "README.md", readme);
    for target in [
        "AGENTS.md",
        "src/AGENTS.md",
        "src/execution/AGENTS.md",
        "tests/AGENTS.md",
        "migrations/AGENTS.md",
    ] {
        assert!(
            readme.contains(target),
            "README não referencia o guia estratégico {target}"
        );
        assert!(manifest.join(target).is_file(), "guia ausente: {target}");
    }
}

fn assert_local_markdown_links_exist(manifest: &Path, relative: &str, content: &str) {
    let base = manifest.join(relative).parent().unwrap().to_path_buf();
    for segment in content.split("](").skip(1) {
        let Some(target) = segment.split(')').next() else {
            continue;
        };
        if target.starts_with("http://")
            || target.starts_with("https://")
            || target.starts_with('#')
        {
            continue;
        }
        let path_part = target.split('#').next().unwrap_or(target);
        if !path_part.ends_with(".md") {
            continue;
        }
        let resolved = base.join(path_part);
        assert!(
            resolved.is_file(),
            "{relative}: link Markdown local quebrado: {target}"
        );
    }
}

#[test]
fn env_example_contains_all_variables_and_ignored_files_are_protected() {
    let manifest = manifest_dir();
    let example = std::fs::read_to_string(manifest.join(".env.example")).expect(".env.example");
    for key in [
        "DATABASE_URL=",
        "DEFAULT_PYTHON_IMAGE=",
        "DOCKER_MEMORY=",
        "DOCKER_CPUS=",
        "DOCKER_PIDS_LIMIT=",
        "EXECUTION_TIMEOUT=",
        "EXECUTION_NETWORK_MODE=",
        "MAX_PAYLOAD_SIZE=",
        "MAX_OUTPUT_SIZE=",
    ] {
        assert!(example.contains(key), ".env.example não contém {key}");
    }
    assert!(example.contains("python:3.13-slim"));
    assert!(example.contains("128m"));
    // O exemplo não deve conter uma senha de produção real; usa placeholder local.
    assert!(!example.to_ascii_lowercase().contains("supabase"));

    let gitignore = std::fs::read_to_string(manifest.join(".gitignore")).expect(".gitignore");
    let ignored: Vec<&str> = gitignore.lines().map(str::trim).collect();
    assert!(
        ignored.contains(&".env"),
        ".env precisa estar no .gitignore"
    );
    assert!(
        ignored.contains(&"/target"),
        "target precisa estar no .gitignore"
    );
    assert!(
        ignored.contains(&"!.env.example"),
        ".env.example precisa ser explicitamente permitido"
    );
    assert!(manifest.join(".env.example").is_file());

    // Se o projeto estiver em um repositório Git, .env não pode estar rastreado.
    if manifest.join(".git").exists() {
        let output = std::process::Command::new("git")
            .current_dir(&manifest)
            .args(["ls-files", "--error-unmatch", ".env"])
            .output();
        if let Ok(output) = output {
            assert!(
                !output.status.success(),
                ".env não pode estar versionado no Git"
            );
        }
    }
}

#[test]
fn source_has_no_placeholders_or_ignored_tests() {
    fn visit(dir: &Path, files: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("ler diretório") {
            let entry = entry.expect("entrada");
            let path = entry.path();
            if path.is_dir() {
                visit(&path, files);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                files.push(path);
            }
        }
    }

    let manifest = manifest_dir();
    let mut files = Vec::new();
    visit(&manifest.join("src"), &mut files);
    visit(&manifest.join("tests"), &mut files);
    assert!(!files.is_empty());
    for file in files {
        let content = std::fs::read_to_string(&file).expect("ler fonte");
        for forbidden in [
            concat!("to", "do!("),
            concat!("unimple", "mented!("),
            concat!("#[ign", "ore]"),
        ] {
            assert!(
                !content.contains(forbidden),
                "{} contém placeholder proibido: {forbidden}",
                file.display()
            );
        }
        for line in content.lines() {
            let trimmed = line.trim_start();
            assert!(
                !(trimmed.starts_with("//")
                    && (trimmed.contains("TODO") || trimmed.contains("FIXME"))),
                "{} contém comentário TODO/FIXME: {line}",
                file.display()
            );
        }
    }

    let migration = std::fs::read_to_string(manifest.join("migrations/0001_initial.sql"))
        .expect("migration inicial");
    assert!(!migration.contains("TODO"));
}

#[test]
fn documented_command_examples_are_parseable() {
    use clap::Parser;
    use scripts::cli::Cli;

    let examples: &[&[&str]] = &[
        &["scripts", "db", "status"],
        &["scripts", "db", "migrate"],
        &["scripts", "list"],
        &["scripts", "list", "--all"],
        &["scripts", "show", "00000000-0000-0000-0000-000000000001"],
        &[
            "scripts",
            "show",
            "00000000-0000-0000-0000-000000000001",
            "--version",
            "1",
        ],
        &[
            "scripts",
            "update",
            "00000000-0000-0000-0000-000000000001",
            "./new-script.py",
        ],
        &[
            "scripts",
            "update",
            "00000000-0000-0000-0000-000000000001",
            "--requirements",
            "./requirements.txt",
        ],
        &[
            "scripts",
            "update",
            "00000000-0000-0000-0000-000000000001",
            "./new-script.py",
            "--requirements",
            "./requirements.txt",
        ],
        &["scripts", "enable", "00000000-0000-0000-0000-000000000001"],
        &["scripts", "disable", "00000000-0000-0000-0000-000000000001"],
        &["scripts", "remove", "00000000-0000-0000-0000-000000000001"],
        &[
            "scripts",
            "run",
            "00000000-0000-0000-0000-000000000001",
            "--payload",
            "{\"customer_id\":123}",
        ],
        &[
            "scripts",
            "run",
            "00000000-0000-0000-0000-000000000001",
            "--payload",
            "@./payload.json",
        ],
        &["scripts", "executions", "list"],
        &[
            "scripts",
            "executions",
            "list",
            "--script",
            "00000000-0000-0000-0000-000000000001",
        ],
        &[
            "scripts",
            "executions",
            "list",
            "--status",
            "failed",
            "--limit",
            "10",
        ],
        &[
            "scripts",
            "executions",
            "show",
            "00000000-0000-0000-0000-000000000001",
        ],
        &["scripts", "images", "list"],
        &[
            "scripts",
            "images",
            "inspect",
            "00000000-0000-0000-0000-000000000001",
        ],
        &["scripts", "images", "cleanup"],
        &["scripts", "recover"],
        &[
            "scripts",
            "add",
            "./script.py",
            "--requirements",
            "./requirements.txt",
            "--name",
            "data-processor",
            "--description",
            "Processamento de dados",
        ],
    ];
    for args in examples {
        Cli::try_parse_from(*args)
            .unwrap_or_else(|e| panic!("exemplo documentado não faz parse: {args:?}: {e}"));
    }
}
