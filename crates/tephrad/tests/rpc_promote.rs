//! `source.promote` over HTTP and WebSocket against a whole daemon: the
//! reply, the error codes, and the one `graph:changed` with the
//! `sources_changed` and `fixes` entries.

#![allow(dead_code)]

mod account_rw_rig;
mod fix_world;
mod fixtures;
mod remote_support;

use std::time::Duration;

use account_rw_rig::{Acct, ALPHA, BETA, SRC};
use fix_world::{fixes_of, real_writer, Daemon};
use remote_support::{DriveDaemon, MemStore, Tuning};
use serde_json::{json, Value};

const SOURCE_ERROR: i64 = -32011;

fn daemon() -> Daemon {
    Daemon::start(
        &[
            ("proj/A.md", "# A\n\n[[Outside]]\n"),
            ("Outside.md", "# O\n\n[[proj/A]]\n"),
        ],
        &[],
        real_writer(),
        false,
    )
}

fn http(d: &Daemon, body: Value) -> (u16, Value) {
    d.rt.block_on(async {
        let response = reqwest::Client::new()
            .post(format!("http://{}/rpc", d.addr))
            .bearer_auth(&d.token)
            .json(&body)
            .send()
            .await
            .expect("http");
        (
            response.status().as_u16(),
            response.json().await.expect("json"),
        )
    })
}

#[test]
fn promote_over_websocket_replies_and_pushes_once_with_the_fix() {
    let d = daemon();
    let mut client = d.connect();
    let _ = client.drain(Duration::from_millis(300));
    let root = d.notes_root().join("proj");

    let result = client.request(
        "source.promote",
        json!({"name": "proj", "root": root.display().to_string()}),
    );
    assert_eq!(result["name"], "proj");
    assert_eq!(result["parent"], "notes");
    assert_eq!(result["folder"], "proj");
    assert_eq!(result["units_moved"], 1);
    assert_eq!(result["files_changed"], 2);
    assert_eq!(result["status"], "applied");

    // A hang guard, not a latency bound: how long the push takes depends on
    // host load (the promote re-scans the folder first), and the push
    // arriving at all is what this checks.
    let (push, _) = client.next_fix_push(Duration::from_secs(60));
    let push = push.expect("the push");
    assert_eq!(
        push["params"]["sources_changed"],
        json!([{"kind": "promoted", "name": "proj"}])
    );
    let fixes = fixes_of(&push);
    assert_eq!(fixes.len(), 1, "{push}");
    assert_eq!(fixes[0]["kind"], "promote");
    assert_eq!(fixes[0]["files_changed"], 2);
    assert!(
        client
            .drain(Duration::from_millis(600))
            .iter()
            .all(|p| p["params"].get("sources_changed").is_none()),
        "one source-list push"
    );
    d.close();
}

#[test]
fn promote_over_http_works_and_a_refusal_is_a_source_error_with_its_reason() {
    let d = daemon();
    let root = d.notes_root().join("proj");

    let (status, body) = http(
        &d,
        json!({"jsonrpc": "2.0", "id": 1, "method": "source.promote",
               "params": {"name": "proj", "root": root.display().to_string()}}),
    );
    assert_eq!(status, 200);
    assert_eq!(body["result"]["status"], "applied", "{body}");

    // The same folder again: it is a source root now.
    let (status, body) = http(
        &d,
        json!({"jsonrpc": "2.0", "id": 2, "method": "source.promote",
               "params": {"name": "again", "root": root.display().to_string()}}),
    );
    assert_eq!(status, 200);
    assert_eq!(body["error"]["code"], SOURCE_ERROR, "{body}");
    assert_eq!(body["error"]["data"]["reason"], "is_a_source_root");
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("already the root"));
    d.close();
}

#[test]
fn bad_params_are_invalid_params_and_unbuilt_verbs_stay_unknown() {
    let d = daemon();
    let mut client = d.connect();
    for params in [
        json!({}),
        json!({"name": "x"}),
        json!({"name": "", "root": "/x"}),
        json!({"name": 3, "root": "/x"}),
    ] {
        let frame = client.call("source.promote", params.clone());
        assert_eq!(frame["error"]["code"], -32602, "{params}: {frame}");
    }
    // `source.unpromote` (PR-13) and `source.rename` (PR-14) are real
    // methods now, each with its own params check; a verb nobody built is
    // still unknown (F12).
    let frame = client.call("source.unpromote", json!({}));
    assert_eq!(frame["error"]["code"], -32602, "{frame}");
    let frame = client.call("source.rename", json!({"name": "x"}));
    assert_eq!(frame["error"]["code"], -32602, "{frame}");
    let frame = client.call("source.set_name", json!({"name": "x"}));
    assert_eq!(frame["error"]["code"], -32601, "{frame}");
    d.close();
}

#[test]
fn a_refusal_over_websocket_sends_no_push() {
    let d = daemon();
    let mut client = d.connect();
    let _ = client.drain(Duration::from_millis(300));
    let frame = client.call(
        "source.promote",
        json!({"name": "x", "root": d.notes_root().display().to_string()}),
    );
    assert_eq!(frame["error"]["code"], SOURCE_ERROR);
    assert_eq!(frame["error"]["data"]["reason"], "is_a_source_root");
    assert!(client.next_push(Duration::from_millis(600)).is_none());
    d.close();
}

// ---- {name, source, folder}: a repo or a Drive folder -----------------------

const CHILD: &str = "alpha-src";

fn remote_params() -> Value {
    json!({"name": CHILD, "source": SRC, "folder": ALPHA})
}

/// The reply an HTTP call gets, as `{result}` or `{error}` only.
fn http_reply(a: &Acct, params: Value) -> Value {
    a.d.rpc("source.promote", params)
}

fn ws_reply(client: &mut remote_support::Client, params: Value) -> Value {
    client.reply("source.promote", params)
}

fn strip(reply: &Value) -> Value {
    json!({"result": reply.get("result"), "error": reply.get("error")})
}

#[test]
fn the_remote_shape_needs_all_of_its_params_and_never_mixes_with_the_local_one() {
    let a = Acct::start();
    let mut client = a.d.connect();
    let requests = a.fake.requests();
    let sources = a.d.ok("source.list", json!({}));
    let mixed = [
        // Both shapes.
        json!({"name": CHILD, "root": "/x", "source": SRC, "folder": ALPHA}),
        json!({"name": CHILD, "root": "/x", "source": SRC}),
        json!({"name": CHILD, "root": "/x", "folder": ALPHA}),
        // Half of the pair.
        json!({"name": CHILD, "source": SRC}),
        json!({"name": CHILD, "folder": ALPHA}),
        // No shape, no name, a wrong type, an empty string.
        json!({"name": CHILD}),
        json!({"source": SRC, "folder": ALPHA}),
        json!({"name": 3, "source": SRC, "folder": ALPHA}),
        json!({"name": CHILD, "source": 3, "folder": ALPHA}),
        json!({"name": CHILD, "source": SRC, "folder": 3}),
        json!({"name": CHILD, "source": SRC, "folder": ["x"]}),
        json!({"name": CHILD, "source": "", "folder": ALPHA}),
        json!({"name": CHILD, "source": SRC, "folder": ""}),
        json!({"name": "", "source": SRC, "folder": ALPHA}),
    ];
    for params in mixed {
        let over_http = http_reply(&a, params.clone());
        let over_ws = ws_reply(&mut client, params.clone());
        assert_eq!(over_http["error"]["code"], -32602, "{params}: {over_http}");
        assert_eq!(strip(&over_http), strip(&over_ws), "{params}: parity");
        assert!(
            over_http["error"].get("data").is_none(),
            "an invalid_params has no refusal reason: {over_http}"
        );
    }
    // A null is the same as a missing key: with every param null there is
    // no shape at all.
    let nulls = http_reply(
        &a,
        json!({"name": CHILD, "source": null, "folder": null, "root": null}),
    );
    assert_eq!(nulls["error"]["code"], -32602, "{nulls}");
    // Nothing was asked of GitHub, nothing was made.
    assert_eq!(a.fake.requests(), requests, "no request");
    assert_eq!(a.d.ok("source.list", json!({})), sources);
    assert!(a.fixes().iter().all(|f| f["kind"] != "promote"));
    a.d.close();
}

#[test]
fn a_remote_promote_over_websocket_replies_and_pushes_once_with_the_fix() {
    let a = Acct::start();
    let mut client = a.d.connect();
    client.drain_graph_changed(remote_support::QUIET);

    let reply = ws_reply(&mut client, remote_params());
    assert!(reply.get("error").is_none(), "{reply}");
    let result = &reply["result"];
    assert_eq!(result["name"], CHILD);
    assert_eq!(result["kind"], "github");
    assert_eq!(result["parent"], SRC);
    assert_eq!(result["skipped"], json!([]));
    assert!(result["units_moved"].as_u64().unwrap() > 0, "{reply}");

    // Exactly one push carries the new source and the fix with it.
    let push = client
        .next_fixes(std::time::Duration::from_secs(60))
        .expect("the push with the fix");
    assert_eq!(
        push["sources_changed"],
        json!([{"kind": "promoted", "name": CHILD}]),
        "{push}"
    );
    let fixes = push["fixes"].as_array().unwrap();
    assert_eq!(fixes.len(), 1, "{push}");
    assert_eq!(fixes[0]["kind"], "promote");
    // No second push of the source list, however long it is waited for.
    assert!(client
        .next_sources_changed(std::time::Duration::from_millis(800))
        .is_none());
    a.d.close();
}

#[test]
fn a_remote_promote_and_its_refusal_are_the_same_over_http_and_websocket() {
    // The same world twice: one daemon is asked over HTTP, the other over
    // the WebSocket; the answers are equal, field for field.
    let h = Acct::start();
    let w = Acct::start();
    let mut client = w.d.connect();
    client.drain_graph_changed(remote_support::QUIET);

    let over_http = http_reply(&h, remote_params());
    let over_ws = ws_reply(&mut client, remote_params());
    assert!(over_http.get("error").is_none(), "{over_http}");
    assert_eq!(strip(&over_http), strip(&over_ws), "the success");

    // The same repo again: refused, the same code, reason and message, and
    // the refusal sends no push.
    let _ = client.next_fixes(std::time::Duration::from_secs(60));
    client.drain_graph_changed(remote_support::QUIET);
    let again = json!({"name": "again", "source": SRC, "folder": ALPHA});
    let refused_http = http_reply(&h, again.clone());
    let refused_ws = ws_reply(&mut client, again);
    assert_eq!(
        refused_http["error"]["code"], SOURCE_ERROR,
        "{refused_http}"
    );
    assert_eq!(
        refused_http["error"]["data"]["reason"], "already_promoted",
        "{refused_http}"
    );
    assert_eq!(strip(&refused_http), strip(&refused_ws), "the refusal");
    assert!(client
        .next_graph_changed(std::time::Duration::from_millis(800))
        .is_none());

    // Other refusals: the same over both.
    for params in [
        json!({"name": "x", "source": SRC, "folder": "danrfletcher"}),
        json!({"name": "x", "source": "nope", "folder": ALPHA}),
        json!({"name": "x", "source": SRC, "folder": "danrfletcher/nope"}),
        json!({"name": CHILD, "source": SRC, "folder": BETA}),
    ] {
        let a = http_reply(&h, params.clone());
        let b = ws_reply(&mut client, params.clone());
        assert_eq!(a["error"]["code"], SOURCE_ERROR, "{params}: {a}");
        assert!(a["error"]["data"]["reason"].is_string(), "{params}: {a}");
        assert_eq!(strip(&a), strip(&b), "{params}");
    }
    h.d.close();
    w.d.close();
}

#[test]
fn a_drive_folder_promote_is_the_same_over_http_and_websocket() {
    fn start() -> DriveDaemon {
        let rig = DriveDaemon::start_custom(
            MemStore::signed_in(),
            Tuning {
                fixes: true,
                ..Tuning::default()
            },
            None,
            |d| {
                d.add_folder("f-notes", "Notes", None);
                d.add_folder("f-2026", "2026", Some("f-notes"));
                d.add_file(
                    "m1",
                    "x.md",
                    "text/markdown",
                    Some("f-2026"),
                    b"# X\n\nA note.\n",
                );
                d.add_file(
                    "r1",
                    "Ref.md",
                    "text/markdown",
                    Some("f-notes"),
                    b"# Ref\n\nSee [[@gdrive:My Drive/Notes/2026/x.md]].\n",
                );
            },
        );
        rig.d.ok("source.add_drive", json!({"name": "gdrive"}));
        rig.d.wait_active("gdrive");
        rig.d.connect().drain_graph_changed(remote_support::QUIET);
        rig
    }
    let params = json!({"name": "notes", "source": "gdrive", "folder": "My Drive/Notes/2026"});
    let h = start();
    let w = start();
    let mut client = w.d.connect();
    client.drain_graph_changed(remote_support::QUIET);

    let over_http = h.d.rpc("source.promote", params.clone());
    let over_ws = client.reply("source.promote", params.clone());
    assert!(over_http.get("error").is_none(), "{over_http}");
    assert_eq!(over_http["result"]["kind"], "drive", "{over_http}");
    assert_eq!(strip(&over_http), strip(&over_ws), "the success");
    // One push, with the source and the fix.
    let push = client
        .next_fixes(std::time::Duration::from_secs(60))
        .expect("the push");
    assert_eq!(
        push["sources_changed"],
        json!([{"kind": "promoted", "name": "notes"}]),
        "{push}"
    );
    assert_eq!(push["fixes"].as_array().unwrap().len(), 1, "{push}");

    let again = json!({"name": "again", "source": "gdrive", "folder": "My Drive/Notes/2026"});
    let a = h.d.rpc("source.promote", again.clone());
    let b = client.reply("source.promote", again);
    assert_eq!(a["error"]["code"], SOURCE_ERROR, "{a}");
    assert_eq!(strip(&a), strip(&b), "the refusal");
    h.d.close();
    w.d.close();
}
