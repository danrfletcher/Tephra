//! `GithubClient::stream_tarball` against the fake GitHub and its download
//! host: the path ends at the commit sha, the token goes to the API and
//! never to the download host, one redirect is followed and no more, and
//! the bytes read back through `TarballReader`.

use std::collections::HashMap;

use tephra_remote::github::{git_blob_sha, GithubAdapter, RepoRef};
use tephra_remote::tarball::{Listed, PushError, TarEvent, TarballError, TarballReader};
use tephra_remote::testing::CODELOAD_MARKER;
use tephra_remote::{BodyStream, RemoteError};

use crate::common::{github_env, GhEnv, GH_SENTINEL};

const CAP: u64 = 20 * 1024 * 1024;

/// Reads a whole stream through the reader, with `listed` as the repo's
/// file list. Returns what the reader saw and how it ended.
async fn read_stream(
    mut body: BodyStream,
    listed: HashMap<String, Listed>,
) -> (Vec<TarEvent>, Result<(), String>) {
    let mut reader = TarballReader::new(CAP, move |p: &str| {
        listed.get(p).cloned().unwrap_or(Listed::Unlisted)
    });
    let mut events = Vec::new();
    loop {
        match body.chunk().await {
            Ok(Some(chunk)) => {
                let pushed = reader.push(&chunk, &mut |e| {
                    events.push(e);
                    Ok::<(), ()>(())
                });
                match pushed {
                    Ok(()) => {}
                    Err(PushError::Tarball(e)) => return (events, Err(format!("{e}"))),
                    Err(PushError::Sink(())) => unreachable!(),
                }
            }
            Ok(None) => break,
            Err(e) => return (events, Err(format!("stream: {e:?}"))),
        }
    }
    let end = reader.finish().map_err(|e: TarballError| format!("{e}"));
    (events, end)
}

fn listed_of(env: &GhEnv, names: &[&str]) -> HashMap<String, Listed> {
    let _ = env;
    names
        .iter()
        .map(|n| {
            let bytes: &[u8] = match *n {
                "README.md" => b"# hello\n",
                "docs/setup.md" => b"setup\n",
                _ => b"",
            };
            (
                n.to_string(),
                Listed::Read {
                    sha: git_blob_sha(bytes),
                },
            )
        })
        .collect()
}

#[tokio::test]
async fn the_tarball_of_a_commit_reads_back_as_its_files() {
    let env = github_env(GH_SENTINEL).await;
    let sha = env.fake.head_sha("octo/hello", "main");
    let body = env.client.stream_tarball(&env.repo, &sha).await.unwrap();
    let (events, end) = read_stream(body, listed_of(&env, &["README.md", "docs/setup.md"])).await;
    assert_eq!(end, Ok(()));
    assert_eq!(
        events,
        vec![
            TarEvent::File {
                path: "README.md".into(),
                bytes: b"# hello\n".to_vec()
            },
            TarEvent::File {
                path: "docs/setup.md".into(),
                bytes: b"setup\n".to_vec()
            },
        ]
    );
}

#[tokio::test]
async fn the_request_path_ends_at_the_commit_sha_and_the_token_stays_off_the_download_host() {
    let env = github_env(GH_SENTINEL).await;
    let sha = env.fake.head_sha("octo/hello", "main");
    let body = env.client.stream_tarball(&env.repo, &sha).await.unwrap();
    let _ = read_stream(body, HashMap::new()).await;

    let api = env.fake.tarball_requests();
    assert_eq!(api.len(), 1);
    assert!(
        api[0]
            .path
            .ends_with(&format!("/repos/octo/hello/tarball/{sha}")),
        "path was {}",
        api[0].path
    );
    let auth = api[0]
        .header("authorization")
        .expect("the API got the token");
    assert!(auth.contains(GH_SENTINEL));

    let codeload = env.fake.codeload_log().all();
    assert_eq!(
        codeload.len(),
        1,
        "exactly one request to the download host"
    );
    assert!(codeload[0].header("authorization").is_none());
    assert!(codeload[0].header("cookie").is_none());
    // The signed query is all the download host is given.
    assert!(codeload[0].target().contains(CODELOAD_MARKER));
    for (name, value) in &codeload[0].headers {
        assert!(
            !value.contains(GH_SENTINEL),
            "the token reached the download host in {name}"
        );
    }
}

#[tokio::test]
async fn a_branch_name_or_head_is_refused_before_any_request() {
    let env = github_env(GH_SENTINEL).await;
    for r in ["main", "HEAD", "", "abc", "../x", &"g".repeat(40)] {
        let err = env.client.stream_tarball(&env.repo, r).await.err();
        assert!(
            matches!(err, Some(RemoteError::InvalidInput(_))),
            "ref {r:?} gave {err:?}"
        );
    }
    assert!(env.fake.tarball_requests().is_empty());
}

#[tokio::test]
async fn an_unknown_commit_is_not_found_and_an_empty_repo_is_a_conflict() {
    let env = github_env(GH_SENTINEL).await;
    let unknown = "0123456789abcdef0123456789abcdef01234567";
    let err = env.client.stream_tarball(&env.repo, unknown).await.err();
    assert_eq!(err, Some(RemoteError::NotFound));
    assert!(env.fake.codeload_log().all().is_empty());

    env.fake.add_repo("octo/void", "main");
    env.fake.set_empty("octo/void", true);
    let void = RepoRef::parse("octo/void").unwrap();
    let err = env.client.stream_tarball(&void, unknown).await.err();
    assert_eq!(err, Some(RemoteError::Unexpected { status: 409 }));
}

#[tokio::test]
async fn the_old_commit_is_served_after_the_branch_moves_on() {
    let env = github_env(GH_SENTINEL).await;
    let old = env.fake.head_sha("octo/hello", "main");
    env.fake
        .put_file("octo/hello", "main", "README.md", b"# changed\n");
    let new = env.fake.head_sha("octo/hello", "main");
    assert_ne!(old, new);

    let body = env.client.stream_tarball(&env.repo, &old).await.unwrap();
    let (events, end) = read_stream(body, listed_of(&env, &["README.md"])).await;
    assert_eq!(end, Ok(()));
    assert_eq!(
        events,
        vec![TarEvent::File {
            path: "README.md".into(),
            bytes: b"# hello\n".to_vec()
        }]
    );
}

#[tokio::test]
async fn a_redirect_to_another_host_is_refused_and_nothing_is_sent_there() {
    let env = github_env(GH_SENTINEL).await;
    let sha = env.fake.head_sha("octo/hello", "main");
    for target in [
        "https://evil.example/octo/hello.tar.gz",
        "http://169.254.169.254/latest/meta-data",
        "http://user:pw@127.0.0.1:1/x",
        "ftp://127.0.0.1/x",
        "not a url",
    ] {
        env.fake.redirect_next_tarball_to(target);
        let err = env.client.stream_tarball(&env.repo, &sha).await.err();
        assert!(
            matches!(err, Some(RemoteError::BadResponse(_))),
            "{target}: {err:?}"
        );
        // Nothing of the target in what the error says.
        assert!(!format!("{err:?}").contains("evil.example"));
    }
    assert!(env.fake.codeload_log().all().is_empty());
}

#[tokio::test]
async fn a_second_redirect_fails_the_repo() {
    let env = github_env(GH_SENTINEL).await;
    let sha = env.fake.head_sha("octo/hello", "main");
    env.fake
        .redirect_next_codeload(&format!("{}/elsewhere", env.fake.codeload_url()));
    let err = env.client.stream_tarball(&env.repo, &sha).await.err();
    assert!(matches!(err, Some(RemoteError::BadResponse(_))), "{err:?}");
    // The one hop was made; the second was not.
    assert_eq!(env.fake.codeload_log().all().len(), 1);
}

#[tokio::test]
async fn a_refused_download_is_an_error_that_is_not_about_the_token() {
    let env = github_env(GH_SENTINEL).await;
    let sha = env.fake.head_sha("octo/hello", "main");
    env.fake.fail_next_codeload(1, 403);
    let err = env.client.stream_tarball(&env.repo, &sha).await.err();
    assert_eq!(err, Some(RemoteError::PermissionDenied));
    env.fake.fail_next_codeload(1, 502);
    let err = env.client.stream_tarball(&env.repo, &sha).await.err();
    assert_eq!(err, Some(RemoteError::Server { status: 502 }));
    // The token still works after both.
    env.client.check_token().await.unwrap();
}

#[tokio::test]
async fn a_repo_the_api_refuses_is_the_api_error() {
    let env = github_env(GH_SENTINEL).await;
    let sha = env.fake.head_sha("octo/hello", "main");
    env.fake.refuse_tarball("octo/hello", Some(451));
    let err = env.client.stream_tarball(&env.repo, &sha).await.err();
    assert_eq!(err, Some(RemoteError::Unexpected { status: 451 }));
    assert!(env.fake.codeload_log().all().is_empty());
}

#[tokio::test]
async fn a_body_cut_mid_way_ends_in_an_error_and_not_in_a_short_success() {
    let env = github_env(GH_SENTINEL).await;
    let sha = env.fake.head_sha("octo/hello", "main");
    env.fake.cut_next_tarball_after(1);
    let body = env.client.stream_tarball(&env.repo, &sha).await.unwrap();
    let (events, end) = read_stream(body, listed_of(&env, &["README.md", "docs/setup.md"])).await;
    assert!(end.is_err(), "a cut body read as complete");
    // Whatever was read before the cut is only the first file.
    assert!(events.len() <= 1, "{events:?}");
}

#[tokio::test]
async fn a_token_that_is_gone_fails_before_any_request() {
    let env = github_env(GH_SENTINEL).await;
    let sha = env.fake.head_sha("octo/hello", "main");
    env.creds
        .remove(tephra_remote::credentials::Provider::Github);
    let err = env.client.stream_tarball(&env.repo, &sha).await.err();
    assert!(err.is_some());
    assert!(env.fake.tarball_requests().is_empty());
    assert!(env.fake.codeload_log().all().is_empty());
}
