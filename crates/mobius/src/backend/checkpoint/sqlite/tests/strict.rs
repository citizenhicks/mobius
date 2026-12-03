use super::*;

#[test]
fn sqlite_failures_keep_engine_details_out_of_frontend_errors() {
    let connection = Connection::open_in_memory().unwrap();
    let engine = connection
        .execute("SELECT private_checkpoint_secret", [])
        .unwrap_err();
    assert!(engine.to_string().contains("private_checkpoint_secret"));
    let error = Error::from(engine);
    let frontend = crate::protocol::ErrorEvent::from_error(&error);
    assert_eq!(&*frontend.message, "checkpoint storage error");
}

#[test]
fn open_rejects_old_and_foreign_files_without_rewriting_them() {
    use crate::contract::STORAGE;
    use std::fs;

    for (application, storage) in [
        (0, 0),
        (0, 1),
        (0, 15),
        (0x4D42_4254, STORAGE),
        (0x4D42_4350, STORAGE - 1),
        (0x4D42_4350, STORAGE + 1),
    ] {
        let workspace = tempfile::tempdir().expect("create workspace");
        let path = workspace.path().join("checkpoints.sqlite3");
        let connection = Connection::open(&path).expect("open database");
        connection
            .execute("CREATE TABLE kept(value TEXT)", [])
            .unwrap();
        connection
            .pragma_update(None, "application_id", application)
            .unwrap();
        connection
            .pragma_update(None, "user_version", storage)
            .unwrap();
        drop(connection);
        let before = fs::read(&path).expect("read prior database");

        SqliteCheckpoint::new(&path).expect_err("incompatible checkpoint database must fail");

        assert_eq!(
            fs::read(&path).unwrap(),
            before,
            "keep the existing database"
        );
    }
}

#[tokio::test]
async fn load_completes_while_another_connection_holds_a_write_transaction() {
    let workspace = tempfile::tempdir().expect("create workspace");
    let store = Arc::new(
        SqliteCheckpoint::new(workspace.path().join("checkpoints.sqlite3"))
            .expect("open checkpoint database"),
    );
    let checkpoint = checkpoint("session");
    store
        .save(checkpoint.clone(), Vec::new(), None)
        .await
        .expect("seed checkpoint");
    let (ready_tx, ready_rx) = oneshot::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let writer = tokio::spawn({
        let store = Arc::clone(&store);
        async move {
            store
                .run(move |connection, _cache| {
                    let transaction =
                        connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    ready_tx.send(()).expect("signal held transaction");
                    release_rx.recv().expect("release held transaction");
                    transaction.commit()?;
                    Ok(())
                })
                .await
        }
    });

    ready_rx.await.expect("wait for held transaction");
    let loaded = timeout(Duration::from_secs(1), store.load(&session("session"))).await;
    release_tx.send(()).expect("release held transaction");
    writer
        .await
        .expect("join held transaction")
        .expect("commit held transaction");

    assert_eq!(
        loaded
            .expect("reader blocked behind writer")
            .expect("load checkpoint"),
        Some(checkpoint)
    );
}
