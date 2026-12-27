mod common;

use scripts::common::docker::{DockerClient, DockerError};
use scripts::images::{
    compute_environment_hash, image_tag_for_hash, requirements_hash, ImageError, ImageService,
    ImageStatus,
};
use scripts::scripts::{add_script, NewScript};

use common::{assert_success, cli, stdout, tempdir, TestDb};

fn service(db: &TestDb) -> ImageService {
    let config = db.config();
    ImageService::new(
        db.pool.clone(),
        DockerClient::new().expect("cliente Docker"),
        &config,
    )
}

async fn image_status_by_hash(db: &TestDb, hash: &str) -> Option<(String, Option<String>)> {
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT status, error FROM images WHERE environment_hash = $1")
            .bind(hash)
            .fetch_optional(&db.pool)
            .await
            .unwrap();
    row
}

#[test]
fn environment_hash_is_deterministic_and_sensitive_to_inputs() {
    let base = compute_environment_hash("python:3.13-slim", "sha256:digest-a", "six==1.16.0\n");
    let same = compute_environment_hash("python:3.13-slim", "sha256:digest-a", "six==1.16.0\n");
    let other_requirements =
        compute_environment_hash("python:3.13-slim", "sha256:digest-a", "six==1.17.0\n");
    let other_base =
        compute_environment_hash("python:3.12-slim", "sha256:digest-a", "six==1.16.0\n");
    let other_digest =
        compute_environment_hash("python:3.13-slim", "sha256:digest-b", "six==1.16.0\n");

    assert_eq!(base, same);
    assert_eq!(base.len(), 64);
    assert!(base.chars().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(base, other_requirements);
    assert_ne!(base, other_base);
    assert_ne!(base, other_digest);
    assert_ne!(requirements_hash("a\n"), requirements_hash("b\n"));
    assert_eq!(
        image_tag_for_hash(&base),
        format!("scripts-env:{}", &base[..24])
    );
}

#[tokio::test]
async fn builds_missing_image_and_reuses_existing_environment() {
    let db = TestDb::migrated().await;
    let images = service(&db);
    let requirements = "# stage6 reuse\n";

    let first = images
        .ensure_for_default_base(requirements)
        .await
        .expect("construir ambiente");
    assert_eq!(first.status, ImageStatus::Ready);
    assert!(first.error.is_none());
    assert!(first.image_tag.starts_with("scripts-env:"));
    assert_eq!(first.environment_hash.len(), 64);
    assert!(images.local_available(&first).await.unwrap());

    let second = images
        .ensure_for_default_base(requirements)
        .await
        .expect("reutilizar ambiente");
    assert_eq!(second.id, first.id);
    assert_eq!(second.image_tag, first.image_tag);
    assert_eq!(second.environment_hash, first.environment_hash);
    assert_eq!(second.created_at, first.created_at);

    let all = images.list_images().await.unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].id, first.id);
    db.cleanup().await;
}

#[tokio::test]
async fn builds_valid_requirements_and_reports_invalid_or_download_failures() {
    let db = TestDb::migrated().await;
    let images = service(&db);

    let anchor = images
        .ensure_for_default_base("# stage6 anchor\n")
        .await
        .expect("ambiente âncora para obter o digest base");

    let valid = images
        .ensure_for_default_base("six==1.16.0\n")
        .await
        .expect("requirements válido deve construir");
    assert_eq!(valid.status, ImageStatus::Ready);
    assert!(images.local_available(&valid).await.unwrap());

    // Requirements sintaticamente inválidos.
    let invalid_requirements = "isto nao e um requirement valido !!!\n";
    let err = images
        .ensure_for_default_base(invalid_requirements)
        .await
        .expect_err("requirements inválido deve falhar");
    assert!(
        matches!(err, ImageError::Docker(DockerError::BuildFailed { .. })),
        "erro inesperado: {err:?}"
    );
    let hash = compute_environment_hash(
        &anchor.base_image,
        &anchor.base_image_digest,
        invalid_requirements,
    );
    let (status, error) = image_status_by_hash(&db, &hash)
        .await
        .expect("registro failed persistido");
    assert_eq!(status, "failed");
    assert!(error.is_some());
    // Nova tentativa continua falhando e não deixa a imagem como ready.
    let err = images
        .ensure_for_default_base(invalid_requirements)
        .await
        .expect_err("nova tentativa também deve falhar");
    assert!(matches!(
        err,
        ImageError::Docker(DockerError::BuildFailed { .. })
    ));
    assert_eq!(image_status_by_hash(&db, &hash).await.unwrap().0, "failed");

    // Falha de download: URL inacessível em 127.0.0.1:1.
    let download_failure = "https://127.0.0.1:1/scripts_missing_package-1.0-py3-none-any.whl\n";
    let err = images
        .ensure_for_default_base(download_failure)
        .await
        .expect_err("falha de download deve construir erro");
    assert!(
        matches!(err, ImageError::Docker(DockerError::BuildFailed { .. })),
        "erro inesperado: {err:?}"
    );
    let hash = compute_environment_hash(
        &anchor.base_image,
        &anchor.base_image_digest,
        download_failure,
    );
    let (status, error) = image_status_by_hash(&db, &hash).await.unwrap();
    assert_eq!(status, "failed");
    assert!(error.is_some());

    // Imagem-base inacessível falha antes de registrar um ambiente.
    let err = images
        .ensure_environment("127.0.0.1:1/nao-existe:latest", "")
        .await
        .expect_err("pull de imagem-base deve falhar");
    assert!(
        matches!(
            err,
            ImageError::Docker(DockerError::PullFailed { .. })
                | ImageError::Docker(DockerError::CommandFailed { .. })
        ),
        "erro inesperado: {err:?}"
    );
    db.cleanup().await;
}

#[tokio::test]
async fn concurrent_builds_are_deduplicated() {
    let db = TestDb::migrated().await;
    let images = service(&db);
    let requirements = "# stage6 concorrente\n";

    let a = images.clone();
    let b = images.clone();
    let c = images.clone();
    let (ra, rb, rc) = tokio::join!(
        a.ensure_for_default_base(requirements),
        b.ensure_for_default_base(requirements),
        c.ensure_for_default_base(requirements)
    );
    let ra = ra.expect("build A");
    let rb = rb.expect("build B");
    let rc = rc.expect("build C");
    assert_eq!(ra.id, rb.id);
    assert_eq!(rb.id, rc.id);
    assert_eq!(ra.status, ImageStatus::Ready);

    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM images WHERE environment_hash = $1")
        .bind(&ra.environment_hash)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        count, 1,
        "builds concorrentes não podem duplicar o ambiente"
    );
    db.cleanup().await;
}

#[tokio::test]
async fn rebuilds_when_database_has_image_but_docker_does_not() {
    let db = TestDb::migrated().await;
    let images = service(&db);
    let requirements = "# stage6 local ausente\n";
    let image = images
        .ensure_for_default_base(requirements)
        .await
        .expect("build inicial");
    assert!(images.local_available(&image).await.unwrap());

    images
        .docker()
        .remove_image(&image.image_tag)
        .await
        .expect("remover tag local");
    assert!(!images.local_available(&image).await.unwrap());

    // O banco continua ready, mas a execução precisa da imagem local.
    let stored = images.get_image(image.id).await.unwrap().unwrap();
    assert_eq!(stored.status, ImageStatus::Ready);
    let rebuilt = images
        .ensure_image_available(&stored, requirements)
        .await
        .expect("reconstruir imagem local ausente");
    assert_eq!(rebuilt.id, image.id);
    assert_eq!(rebuilt.environment_hash, image.environment_hash);
    assert_eq!(rebuilt.status, ImageStatus::Ready);
    assert!(images.local_available(&rebuilt).await.unwrap());
    db.cleanup().await;
}

#[tokio::test]
async fn recovers_incomplete_building_or_pending_state() {
    let db = TestDb::migrated().await;
    let images = service(&db);
    let requirements = "# stage6 estado incompleto\n";
    let image = images
        .ensure_for_default_base(requirements)
        .await
        .expect("build inicial");

    for stale_status in ["building", "pending"] {
        images
            .docker()
            .remove_image(&image.image_tag)
            .await
            .unwrap();
        sqlx::query("UPDATE images SET status = $2, error = 'interrompido' WHERE id = $1")
            .bind(image.id)
            .bind(stale_status)
            .execute(&db.pool)
            .await
            .unwrap();
        let stored = images.get_image(image.id).await.unwrap().unwrap();
        assert_eq!(stored.status, ImageStatus::parse(stale_status).unwrap());

        let recovered = images
            .ensure_image_available(&stored, requirements)
            .await
            .expect("recuperar estado incompleto");
        assert_eq!(recovered.id, image.id);
        assert_eq!(recovered.status, ImageStatus::Ready);
        assert!(recovered.error.is_none());
        assert!(images.local_available(&recovered).await.unwrap());
    }
    db.cleanup().await;
}

#[tokio::test]
async fn multiple_scripts_share_the_same_environment() {
    let db = TestDb::migrated().await;
    let config = db.config();
    let docker = DockerClient::new().unwrap();
    let images = ImageService::new(db.pool.clone(), docker, &config);
    let requirements = "# stage6 compartilhado\n";

    let first = add_script(
        &db.pool,
        &images,
        NewScript {
            name: "compartilhado-a".to_string(),
            description: None,
            content: "print('a')\n".to_string(),
            requirements_content: requirements.to_string(),
        },
    )
    .await
    .expect("script A");
    let second = add_script(
        &db.pool,
        &images,
        NewScript {
            name: "compartilhado-b".to_string(),
            description: None,
            content: "print('b')\n".to_string(),
            requirements_content: requirements.to_string(),
        },
    )
    .await
    .expect("script B");

    assert_eq!(first.version.image_id, second.version.image_id);
    assert_ne!(first.version.id, second.version.id);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM images")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
    let image = images
        .get_image(first.version.image_id)
        .await
        .unwrap()
        .unwrap();
    assert!(images.local_available(&image).await.unwrap());
    let associated = images.associated_scripts(image.id).await.unwrap();
    assert_eq!(associated.len(), 2);

    // CLI images list/inspect exibem o ambiente compartilhado.
    let dir = tempdir();
    let list = common::output(cli(&db, dir.path()).args(["images", "list"]));
    assert_success(&list);
    assert!(
        stdout(&list).contains(&image.id.to_string()),
        "{}",
        stdout(&list)
    );
    let inspect =
        common::output(cli(&db, dir.path()).args(["images", "inspect", &image.id.to_string()]));
    assert_success(&inspect);
    let inspect_text = stdout(&inspect);
    assert!(inspect_text.contains("compartilhado-a"), "{inspect_text}");
    assert!(inspect_text.contains("compartilhado-b"), "{inspect_text}");
    assert!(
        inspect_text.contains("Disponível no Docker Engine local: sim"),
        "{inspect_text}"
    );
    db.cleanup().await;
}
