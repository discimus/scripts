mod common;

use scripts::common::docker::DockerClient;
use scripts::images::{ImageError, ImageService, ImageStatus};
use scripts::scripts::{add_script, update_script, NewScript, UpdateScript};
use uuid::Uuid;

use common::{assert_failure, assert_success, cli, combined, stdout, tempdir, TestDb};

fn service(db: &TestDb) -> ImageService {
    let config = db.config();
    ImageService::new(
        db.pool.clone(),
        DockerClient::new().expect("Docker"),
        &config,
    )
}

#[tokio::test]
async fn lists_inspects_and_checks_local_availability() {
    let db = TestDb::migrated().await;
    let images = service(&db);
    let details = add_script(
        &db.pool,
        &images,
        NewScript {
            name: "admin-imagem".to_string(),
            description: None,
            content: "print('admin')\n".to_string(),
            requirements_content: "# stage10 admin\n".to_string(),
        },
    )
    .await
    .expect("script");
    let image_id = details.version.image_id;
    let image = images.get_image(image_id).await.unwrap().expect("imagem");
    assert_eq!(image.status, ImageStatus::Ready);
    assert!(images.local_available(&image).await.unwrap());

    let dir = tempdir();
    let list = common::output(cli(&db, dir.path()).args(["images", "list"]));
    assert_success(&list);
    let list_text = stdout(&list);
    assert!(list_text.contains(&image_id.to_string()), "{list_text}");
    assert!(list_text.contains("ready"), "{list_text}");
    assert!(list_text.contains("sim"), "{list_text}");
    assert!(list_text.contains(&image.image_tag), "{list_text}");

    let inspect =
        common::output(cli(&db, dir.path()).args(["images", "inspect", &image_id.to_string()]));
    assert_success(&inspect);
    let inspect_text = stdout(&inspect);
    for expected in [
        "Estado do build: ready",
        "Disponível no Docker Engine local: sim",
        "admin-imagem",
        &image.environment_hash,
    ] {
        assert!(
            inspect_text.contains(expected),
            "faltando '{expected}' em:\n{inspect_text}"
        );
    }

    // Imagem some do Docker local: o banco continua ready, mas a disponibilidade muda.
    images
        .docker()
        .remove_image(&image.image_tag)
        .await
        .unwrap();
    let stored = images.get_image(image_id).await.unwrap().unwrap();
    assert_eq!(stored.status, ImageStatus::Ready);
    assert!(!images.local_available(&stored).await.unwrap());
    let inspect_missing_local =
        common::output(cli(&db, dir.path()).args(["images", "inspect", &image_id.to_string()]));
    assert_success(&inspect_missing_local);
    assert!(
        stdout(&inspect_missing_local).contains("Disponível no Docker Engine local: não"),
        "{}",
        stdout(&inspect_missing_local)
    );

    // Execução/reconstrução restaura a disponibilidade local.
    let rebuilt = images
        .ensure_image_available(&stored, "# stage10 admin\n")
        .await
        .expect("reconstruir");
    assert!(images.local_available(&rebuilt).await.unwrap());

    // Imagem inexistente.
    let missing = Uuid::new_v4();
    assert!(images.get_image(missing).await.unwrap().is_none());
    let inspect_missing =
        common::output(cli(&db, dir.path()).args(["images", "inspect", &missing.to_string()]));
    assert_failure(&inspect_missing);
    assert!(
        combined(&inspect_missing).contains("não encontrada"),
        "{}",
        combined(&inspect_missing)
    );

    // Sem Docker Engine, a listagem ainda funciona e informa o erro de disponibilidade.
    let mut list_no_docker = cli(&db, dir.path());
    list_no_docker
        .env("DOCKER_HOST", "tcp://127.0.0.1:1")
        .args(["images", "list"]);
    let list_no_docker = common::output(list_no_docker);
    assert_success(&list_no_docker);
    let text = stdout(&list_no_docker);
    assert!(text.contains(&image_id.to_string()), "{text}");
    assert!(text.contains("erro:"), "{text}");
    db.cleanup().await;
}

#[tokio::test]
async fn cleanup_removes_only_unused_images() {
    let db = TestDb::migrated().await;
    let images = service(&db);
    let shared_req = "# stage10 compartilhada em uso\n";

    let first = add_script(
        &db.pool,
        &images,
        NewScript {
            name: "uso-a".to_string(),
            description: None,
            content: "print('a')\n".to_string(),
            requirements_content: shared_req.to_string(),
        },
    )
    .await
    .unwrap();
    let second = add_script(
        &db.pool,
        &images,
        NewScript {
            name: "uso-b".to_string(),
            description: None,
            content: "print('b')\n".to_string(),
            requirements_content: shared_req.to_string(),
        },
    )
    .await
    .unwrap();
    let used_id = first.version.image_id;
    assert_eq!(used_id, second.version.image_id);
    let used = images.get_image(used_id).await.unwrap().unwrap();

    // Imagem sem nenhuma versão/execução, presente localmente.
    let unused = images
        .ensure_for_default_base("# stage10 nao usada\n")
        .await
        .unwrap();
    // Imagem sem referências e já ausente no Docker local.
    let unused_missing = images
        .ensure_for_default_base("# stage10 nao usada sem local\n")
        .await
        .unwrap();
    images
        .docker()
        .remove_image(&unused_missing.image_tag)
        .await
        .unwrap();

    // Remoção direta de imagem em uso deve falhar e preservar tudo.
    let err = images
        .remove_unused_image(used_id)
        .await
        .expect_err("imagem em uso");
    match err {
        ImageError::InUse { id, references } => {
            assert_eq!(id, used_id);
            assert!(references >= 2, "referências={references}");
        }
        other => panic!("erro inesperado: {other:?}"),
    }
    assert!(images.get_image(used_id).await.unwrap().is_some());
    assert!(images.local_available(&used).await.unwrap());

    let report = images.cleanup_unused_images().await.expect("cleanup");
    assert_eq!(report.removed.len(), 2, "{report:?}");
    assert!(report.removed.contains(&unused.id));
    assert!(report.removed.contains(&unused_missing.id));
    assert_eq!(report.skipped_in_use, 0);

    assert!(images.get_image(unused.id).await.unwrap().is_none());
    assert!(images.get_image(unused_missing.id).await.unwrap().is_none());
    assert!(!images.local_available(&unused).await.unwrap());
    assert!(images.get_image(used_id).await.unwrap().is_some());
    assert!(images.local_available(&used).await.unwrap());
    let associated = images.associated_scripts(used_id).await.unwrap();
    assert_eq!(associated.len(), 2);

    // Cleanup idempotente.
    let second_report = images.cleanup_unused_images().await.unwrap();
    assert!(second_report.removed.is_empty());
    assert_eq!(second_report.skipped_in_use, 0);

    // CLI cleanup remove uma imagem ociosa e preserva a usada.
    let cli_unused = images
        .ensure_for_default_base("# stage10 cli cleanup\n")
        .await
        .unwrap();
    let cleanup = common::output(cli(&db, tempdir().path()).args(["images", "cleanup"]));
    assert_success(&cleanup);
    let cleanup_text = stdout(&cleanup);
    assert!(
        cleanup_text.contains("Imagens removidas: 1"),
        "{cleanup_text}"
    );
    assert!(
        cleanup_text.contains(&cli_unused.id.to_string()),
        "{cleanup_text}"
    );
    assert!(images.get_image(cli_unused.id).await.unwrap().is_none());
    assert!(images.get_image(used_id).await.unwrap().is_some());

    let list = common::output(cli(&db, tempdir().path()).args(["images", "list"]));
    assert_success(&list);
    let list_text = stdout(&list);
    assert!(list_text.contains(&used_id.to_string()), "{list_text}");
    assert!(
        !list_text.contains(&cli_unused.id.to_string()),
        "{list_text}"
    );
    db.cleanup().await;
}

#[tokio::test]
async fn images_used_only_by_old_versions_are_preserved() {
    let db = TestDb::migrated().await;
    let images = service(&db);
    let details = add_script(
        &db.pool,
        &images,
        NewScript {
            name: "versoes-imagens".to_string(),
            description: None,
            content: "print('v1')\n".to_string(),
            requirements_content: "# stage10 req versao 1\n".to_string(),
        },
    )
    .await
    .unwrap();
    let old_image_id = details.version.image_id;
    let old_image = images.get_image(old_image_id).await.unwrap().unwrap();

    let updated = update_script(
        &db.pool,
        &images,
        details.script.id,
        UpdateScript {
            requirements_content: Some("# stage10 req versao 2\n".to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let new_image_id = updated.version.image_id;
    assert_ne!(old_image_id, new_image_id);

    let report = images.cleanup_unused_images().await.unwrap();
    assert!(report.removed.is_empty(), "{report:?}");
    assert!(images.get_image(old_image_id).await.unwrap().is_some());
    assert!(images.get_image(new_image_id).await.unwrap().is_some());
    assert!(images.local_available(&old_image).await.unwrap());
    let err = images
        .remove_unused_image(old_image_id)
        .await
        .expect_err("versão antiga usa a imagem");
    assert!(matches!(err, ImageError::InUse { .. }));
    let old_associated = images.associated_scripts(old_image_id).await.unwrap();
    assert_eq!(old_associated.len(), 1);
    assert_eq!(old_associated[0].id, details.script.id);
    db.cleanup().await;
}
