//! The commit a link fix makes, through the real `GithubClient` against the
//! fake GitHub (PR-14): one commit on the tracked branch, built on the tip it
//! was given, never forced, and every refusal leaves the branch as it was.

use tephra_remote::github::GithubAdapter;
use tephra_remote::github_commit::{CommitError, CommitRequest, FileEdit, GithubCommitter};
use tephra_remote::testing::{FakeGithub, Protection};
use tephra_remote::RemoteError;

use crate::common::{github_env, GhEnv};

const FULL: &str = "octo/hello";

fn edit(path: &str, content: &str) -> FileEdit {
    FileEdit {
        path: path.to_string(),
        mode: "100644".to_string(),
        content: content.to_string(),
    }
}

fn request(env: &GhEnv, edits: Vec<FileEdit>) -> CommitRequest {
    CommitRequest {
        repo: env.repo.clone(),
        branch: "main".to_string(),
        tip: env.fake.head_sha(FULL, "main"),
        message: "Tephra: update links after rename a → b".to_string(),
        edits,
    }
}

#[tokio::test]
async fn a_commit_changes_the_named_files_and_nothing_else() {
    let env = github_env("ghp_x").await;
    let before = env.fake.head_sha(FULL, "main");
    let done = env
        .client
        .commit_files(request(&env, vec![edit("README.md", "# changed\n")]))
        .await
        .unwrap();
    assert_eq!(env.fake.head_sha(FULL, "main"), done.sha);
    assert_eq!(
        env.fake.file(FULL, "main", "README.md").unwrap(),
        b"# changed\n"
    );
    assert_eq!(
        env.fake.file(FULL, "main", "docs/setup.md").unwrap(),
        b"setup\n"
    );
    let log = env.fake.commits(FULL, "main");
    let last = log.last().unwrap();
    assert_eq!(last.parent.as_deref(), Some(before.as_str()));
    assert_eq!(last.message, "Tephra: update links after rename a → b");
    assert_eq!(last.changed, ["README.md"]);
    // The read adapter sees the new tree.
    let tree = env.client.list_tree(&env.repo, "main").await.unwrap();
    assert_eq!(tree.entries.len(), 3);
}

#[tokio::test]
async fn two_commits_chain_the_second_on_the_firsts_tip() {
    let env = github_env("ghp_x").await;
    let a = env
        .client
        .commit_files(request(&env, vec![edit("README.md", "one\n")]))
        .await
        .unwrap();
    let mut second = request(&env, vec![edit("README.md", "two\n")]);
    second.tip = a.sha.clone();
    let b = env.client.commit_files(second).await.unwrap();
    let log = env.fake.commits(FULL, "main");
    assert_eq!(log[log.len() - 1].sha, b.sha);
    assert_eq!(log[log.len() - 1].parent.as_deref(), Some(a.sha.as_str()));
}

#[tokio::test]
async fn a_tip_that_moved_before_the_commit_creates_nothing() {
    let env = github_env("ghp_x").await;
    let req = request(&env, vec![edit("README.md", "mine\n")]);
    env.fake.put_file(FULL, "main", "other.md", b"theirs\n");
    let err = env.client.commit_files(req).await.unwrap_err();
    assert_eq!(err, CommitError::TipMoved);
    assert_eq!(
        env.fake.file(FULL, "main", "README.md").unwrap(),
        b"# hello\n"
    );
}

#[tokio::test]
async fn a_push_between_the_read_and_the_ref_update_is_not_overwritten() {
    let env = github_env("ghp_x").await;
    let req = request(&env, vec![edit("README.md", "mine\n")]);
    env.fake
        .push_before_next_ref_update(FULL, "main", "other.md", b"theirs\n");
    let err = env.client.commit_files(req).await.unwrap_err();
    assert_eq!(err, CommitError::TipMoved);
    // Their push stands, mine did not land.
    assert_eq!(
        env.fake.file(FULL, "main", "other.md").unwrap(),
        b"theirs\n"
    );
    assert_eq!(
        env.fake.file(FULL, "main", "README.md").unwrap(),
        b"# hello\n"
    );
}

#[tokio::test]
async fn a_protected_branch_is_named_and_nothing_lands() {
    for how in [Protection::Unprocessable422, Protection::Forbidden403] {
        let env = github_env("ghp_x").await;
        env.fake.protect_branch(FULL, "main", Some(how));
        let before = env.fake.head_sha(FULL, "main");
        let err = env
            .client
            .commit_files(request(&env, vec![edit("README.md", "mine\n")]))
            .await
            .unwrap_err();
        assert_eq!(err, CommitError::BranchProtected, "{how:?}");
        assert_eq!(env.fake.head_sha(FULL, "main"), before);
    }
}

#[tokio::test]
async fn a_server_error_midway_is_a_remote_error_and_the_branch_is_unchanged() {
    let env = github_env("ghp_x").await;
    let before = env.fake.head_sha(FULL, "main");
    // The tip read, the commit read, then the blob.
    env.fake.fail_next(3, 500);
    let err = env
        .client
        .commit_files(request(&env, vec![edit("README.md", "mine\n")]))
        .await
        .unwrap_err();
    assert!(matches!(err, CommitError::Remote(_)), "{err:?}");
    assert_eq!(env.fake.head_sha(FULL, "main"), before);
}

#[tokio::test]
async fn a_rejected_token_is_auth_rejected_and_not_in_the_error() {
    let env = github_env("ghp_x").await;
    env.fake.fail_next(1, 401);
    let err = env
        .client
        .commit_files(request(&env, vec![edit("README.md", "mine\n")]))
        .await
        .unwrap_err();
    assert_eq!(err, CommitError::Remote(RemoteError::AuthRejected));
    assert!(!format!("{err:?} {err}").contains("ghp_x"));
}

#[tokio::test]
async fn bad_requests_are_refused_before_any_call() {
    let env = github_env("ghp_x").await;
    let seen = env.fake.request_log().count();
    for edits in [
        vec![],
        vec![edit("../x.md", "a")],
        vec![FileEdit {
            mode: "120000".into(),
            ..edit("README.md", "a")
        }],
    ] {
        let err = env
            .client
            .commit_files(request(&env, edits))
            .await
            .unwrap_err();
        assert!(
            matches!(err, CommitError::Remote(RemoteError::InvalidInput(_))),
            "{err:?}"
        );
    }
    assert_eq!(env.fake.request_log().count(), seen);
}

#[tokio::test]
async fn find_commit_matches_by_message_and_the_pinned_parent() {
    let env = github_env("ghp_x").await;
    let msg = "Tephra: update links after rename a → b";
    let req = request(&env, vec![edit("README.md", "x\n")]);
    let tip = req.tip.clone();
    let find = |parent: String| {
        let (client, repo) = (&env.client, &env.repo);
        async move {
            client
                .find_commit(repo, "main", msg, &parent)
                .await
                .unwrap()
        }
    };
    assert_eq!(find(tip.clone()).await, None);
    let done = env.client.commit_files(req).await.unwrap();
    assert_eq!(find(tip.clone()).await, Some(done.sha.clone()));
    // The same message on another parent is no match: the commit is the
    // answer only for the tip it was built on.
    assert_eq!(find("0".repeat(40)).await, None);
    assert_eq!(find(done.sha.clone()).await, None);
    assert_eq!(
        env.client
            .find_commit(&env.repo, "main", "other", &tip)
            .await
            .unwrap(),
        None
    );
    let _ = FakeGithub::blob_sha(b"");
}
