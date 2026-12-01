// SPDX-License-Identifier: AGPL-3.0-only
//! The optional WorkOS API key secret on the one-host stack: the stack starts without its
//! file (every other stack test) and with it, and then the router has the secret mounted
//! as the file that was given.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

#[path = "support/stack.rs"]
mod stack;

use stack::Stack;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker"]
async fn the_stack_starts_with_the_workos_key_file() {
    let key = "sk_test_stack_workos_key";
    let s = Stack::up_with_workos_key(key).await;
    let config = s.compose_ok(&["config", "--format", "json"]);
    let config: serde_json::Value = serde_json::from_str(&config).unwrap();
    let file = config["secrets"]["workos_api_key"]["file"]
        .as_str()
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(file).unwrap().trim_end(),
        key,
        "the secret is the file KNOGGIN_WORKOS_API_KEY_FILE names"
    );
    assert!(
        config["services"]["router"]["secrets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["source"] == "workos_api_key"),
        "the router mounts it"
    );
    // The image has no shell or `cat`: copy the file out of the running router instead.
    let out = tempfile::tempdir().unwrap();
    let copy = out.path().join("workos_api_key");
    s.compose_ok(&[
        "cp",
        "router:/run/secrets/workos_api_key",
        copy.to_str().unwrap(),
    ]);
    assert_eq!(
        std::fs::read_to_string(&copy).unwrap().trim_end(),
        key,
        "the running router sees the key at the secret's path"
    );
}
