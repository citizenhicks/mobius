use std::sync::Arc;
use std::time::Duration;

use super::*;

#[tokio::test]
async fn fork_uses_durable_parent_metadata_even_when_the_parent_stopped() {
    let workspace = tempfile::tempdir().expect("workspace");
    let checkpoints: Arc<dyn CheckpointStore> = Arc::new(
        crate::backend::checkpoint::sqlite::SqliteCheckpoint::new(
            workspace.path().join("checkpoints.sqlite3"),
        )
        .expect("checkpoint store"),
    );
    let mut parent = Checkpoint::for_test_owner("parent", "test-bot");
    parent.metadata.insert(
        "gateway.chat".into(),
        serde_json::json!({"workspace": "/srv/project"}),
    );
    checkpoints
        .save(parent.clone(), Vec::new(), None)
        .await
        .expect("save parent");
    let runtime = RuntimeContext {
        children: crate::agent::ChildAgents::default(),
        sender: crate::agent::test_sender(),
        checkpoints: Arc::clone(&checkpoints),
        session_id: parent.session_id.share(),
        model_route: "test".into(),
        model: "model".into(),
        approval_policy: crate::backend::sandbox::ApprovalPolicy::Ask,
        session_context: Arc::clone(&parent.session_context),
        metadata: parent.metadata.clone(),
        role: crate::agent::AgentRole::Main,
        frontend: Arc::new(|_| Ok(())),
    };
    let scope = AgentScope::new(&runtime, None).expect("agent scope");
    parent
        .metadata
        .insert("latest".into(), serde_json::json!("updated after startup"));
    parent.sequence += 1;
    checkpoints
        .save(parent.clone(), Vec::new(), None)
        .await
        .expect("update parent");

    let result = scope
        .fork(
            &"child".parse().expect("session ID"),
            "/root/child",
            "test",
            None,
            ForkTurns::None,
            "turn".into(),
        )
        .await;
    assert!(matches!(result, Err(Error::Stopped(_))));
    let child = checkpoints
        .load(&"child".parse().expect("session ID"))
        .await
        .expect("load child")
        .expect("child checkpoint");
    let identity = AgentIdentity::read(&"child".parse().expect("session ID"), &child.metadata)
        .expect("child identity");

    assert_eq!(
        child.metadata.get("gateway.chat"),
        parent.metadata.get("gateway.chat")
    );
    assert_eq!(identity.root_session_id.as_str(), "parent");
    assert_eq!(child.metadata.get("latest"), parent.metadata.get("latest"));
    assert_eq!(identity.agent_path, "/root/child");
    assert_eq!(identity.depth, 1);
    assert_eq!(
        child.metadata.get(SPAWN_CONTEXT_KEY),
        Some(&Value::String("No context".into()))
    );
}

#[test]
fn forked_context_drops_session_owned_attachment_references() {
    let context = vec![serde_json::json!({
        "role": "user",
        "content": [{"type": "input_text", "text": "inspect"}],
        "_mobius_attachments": [{
            "id": "378b8581-e96c-4413-a138-93e74561cb87",
            "name": "photo.png",
            "size": 1,
            "media_type": "image/png"
        }]
    })];

    let context = context.into_iter().map(Arc::new).collect::<Vec<_>>();
    let fork = fork_context(&context, ForkTurns::All, &BTreeSet::new());

    assert!(fork[0].get("_mobius_attachments").is_none());
}

#[tokio::test]
async fn supervised_lifecycle_outlives_a_cancelled_caller() {
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let (completed_tx, completed_rx) = tokio::sync::oneshot::channel();
    let caller = tokio::spawn(supervise(async move {
        entered_tx.send(()).expect("signal lifecycle start");
        release_rx.await.expect("release lifecycle");
        completed_tx.send(()).expect("signal lifecycle completion");
        Ok(())
    }));

    entered_rx.await.expect("lifecycle started");
    caller.abort();
    assert!(
        caller
            .await
            .expect_err("caller should be cancelled")
            .is_cancelled(),
        "caller should stop before the lifecycle is released"
    );
    release_tx.send(()).expect("release lifecycle");

    tokio::time::timeout(Duration::from_secs(1), completed_rx)
        .await
        .expect("lifecycle continued after caller cancellation")
        .expect("lifecycle completion signal");
}

#[test]
fn fork_selects_shared_history_once_and_excludes_pending_calls() {
    let context = [
        serde_json::json!({"role":"user", "content":"old"}),
        serde_json::json!({"role":"assistant", "content":"prior"}),
        serde_json::json!({"role":"user", "content":"new"}),
        serde_json::json!({"type":"function_call", "call_id":"pending"}),
        serde_json::json!({"type":"function_call", "call_id":"finished"}),
        serde_json::json!({"type":"function_call_output", "call_id":"finished", "output":"ok"}),
    ]
    .map(Arc::new);
    let pending = BTreeSet::from(["pending"]);
    assert!(fork_context(&context, ForkTurns::None, &pending).is_empty());
    let last = fork_context(&context, ForkTurns::Last(1), &pending);
    assert_eq!(last.len(), 3);
    for (forked, index) in last.iter().zip([2, 4, 5]) {
        assert!(Arc::ptr_eq(forked, &context[index]));
    }
    let all = fork_context(&context, ForkTurns::All, &pending);
    assert_eq!(all.len(), 5);
    assert!(Arc::ptr_eq(&all[0], &context[0]));
    assert_eq!(Arc::strong_count(&context[3]), 1);
}

fn run_git(dir: &std::path::Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(args)
        .env("LC_ALL", "C")
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn init_git_repo(dir: &std::path::Path) {
    run_git(dir, &["init", "-q", "-b", "main"]);
    run_git(dir, &["config", "user.name", "Mobius Test"]);
    run_git(dir, &["config", "user.email", "test@mobius.invalid"]);
    std::fs::write(dir.join("base.txt"), "root\n").expect("write base");
    run_git(dir, &["add", "base.txt"]);
    run_git(dir, &["commit", "-qm", "initial"]);
}

#[tokio::test]
async fn worktree_falls_back_cleanly_for_non_git_and_unborn_head() {
    let plain = tempfile::tempdir().expect("plain dir");
    let created = worktree::create_worktree(
        plain.path().to_path_buf(),
        "plain1234".parse().expect("session ID"),
        "scout".into(),
    )
    .await
    .expect("plain dir check");
    assert!(created.is_none());

    let unborn = tempfile::tempdir().expect("unborn repo");
    run_git(unborn.path(), &["init", "-q", "-b", "main"]);
    let created = worktree::create_worktree(
        unborn.path().to_path_buf(),
        "unborn123".parse().expect("session ID"),
        "scout".into(),
    )
    .await
    .expect("unborn head check");
    assert!(created.is_none());
}

#[tokio::test]
async fn nested_worktrees_branch_from_parent_head_and_clean_up() {
    let repo = tempfile::tempdir().expect("repo");
    init_git_repo(repo.path());

    let child_id: SessionId = "child0001".parse().expect("child id");
    let child_wt =
        worktree::create_worktree(repo.path().to_path_buf(), child_id.share(), "scout".into())
            .await
            .expect("create child worktree")
            .expect("git worktree created");

    // Parent working tree stays completely clean despite `.mobius/worktrees/`.
    assert_eq!(run_git(repo.path(), &["status", "--porcelain"]), "");
    assert_eq!(child_wt.branch.as_ref(), "mobius/scout-child000");

    // Commit a change inside child worktree, then branch a depth-2 grandchild from it.
    std::fs::write(child_wt.path.join("child.txt"), "from child\n").expect("write child file");
    run_git(&child_wt.path, &["add", "child.txt"]);
    run_git(&child_wt.path, &["commit", "-qm", "child work"]);
    assert!(!repo.path().join("child.txt").exists());

    let grand_id: SessionId = "grand0002".parse().expect("grand id");
    let grand_wt =
        worktree::create_worktree(child_wt.path.clone(), grand_id.share(), "verify".into())
            .await
            .expect("create grandchild worktree")
            .expect("grandchild git worktree created");

    // Depth-2 inherits child's commit (not root's) and stays flat under `.mobius/worktrees/`.
    assert_eq!(
        std::fs::read_to_string(grand_wt.path.join("child.txt")).expect("read inherited commit"),
        "from child\n"
    );
    assert_eq!(
        grand_wt.worktree_root.parent(),
        child_wt.worktree_root.parent()
    );

    // Sandbox rooted in the child worktree isolates writes and permits Git access.
    let protected = tempfile::tempdir().expect("protected");
    let parent_sandbox = crate::backend::sandbox::local::LocalSandbox::new(repo.path())
        .expect("parent sandbox")
        .deny_read(protected.path())
        .expect("deny protected");
    assert!(
        parent_sandbox
            .isolated_execution_in(protected.path(), &[])
            .is_err()
    );
    let child_sandbox = parent_sandbox
        .isolated_execution_in(
            &child_wt.path,
            std::slice::from_ref(&child_wt.git_common_dir),
        )
        .expect("child sandbox");
    assert_eq!(child_sandbox.workspace_root(), child_wt.path.as_path());

    // Checkpoint-backed cleanup removes both worktrees cleanly.
    let db_dir = tempfile::tempdir().expect("db dir");
    let checkpoints = crate::backend::checkpoint::sqlite::SqliteCheckpoint::new(
        db_dir.path().join("checkpoints.sqlite3"),
    )
    .expect("checkpoints");
    for (id, record) in [(&child_id, &child_wt), (&grand_id, &grand_wt)] {
        let mut checkpoint = Checkpoint::for_test_owner(id.as_str(), "test-bot");
        record
            .write_into(&mut checkpoint.metadata)
            .expect("write metadata");
        checkpoints
            .save(checkpoint, Vec::new(), None)
            .await
            .expect("save checkpoint");
    }
    cleanup_worktrees(&checkpoints, &[child_id, grand_id])
        .await
        .expect("cleanup worktrees");
    assert!(!child_wt.worktree_root.exists());
    assert!(!grand_wt.worktree_root.exists());
}
