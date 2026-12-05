// SPDX-License-Identifier: AGPL-3.0-only
//! The Python SDK's contract tests against the one-host stack: the same calls the SDK tier makes
//! against a daemon, here against the router, with an app's snapshot-managing key, a user's
//! OAuth access token, and a read-only key. Needs `uv` on `PATH`; the
//! tests run with `uv run --locked pytest tests/contract` in `sdk/python`, and the live tests of the
//! Pydantic AI and OpenAI Agents adapters with their dependency groups, given the address as
//! `KNOGGIN_TEST_URL` and the credential as `KNOGGIN_TEST_API_KEY`.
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

use std::process::Command;

use reqwest::Method;
use serde_json::json;

use stack::{Cred, ROOT, Stack};

fn run_sdk_tests(stack: &Stack, credential: &str, what: &str, only: &[&str], env: &[(&str, &str)]) {
    // The core contract tests, then the live tests of the two adapters that have them, each
    // with its framework's dependency group.
    let runs: [(&[&str], &str); 3] = [
        (&[], "tests/contract"),
        (
            &["--group", "pydantic-ai"],
            "tests/adapters/pydantic_ai/test_live.py",
        ),
        (
            &["--group", "openai-agents"],
            "tests/adapters/openai_agents/test_live.py",
        ),
    ];
    for (group, path) in runs {
        // `only` names the one test the run is for; the adapters' live tests are left out.
        let path = match only {
            [] => path,
            [one] if group.is_empty() => *one,
            _ => continue,
        };
        let mut pytest = Command::new("uv");
        pytest.args(["run", "--locked"]).args(group).args([
            "pytest",
            path,
            "-q",
            "-p",
            "no:cacheprovider",
        ]);
        if !only.is_empty() {
            // The live case only: the fake case would pass even if the key never reached the router.
            pytest.args(["-k", "live"]);
        }
        let output = pytest
            .current_dir(format!("{ROOT}/sdk/python"))
            .env("KNOGGIN_TEST_URL", &stack.base)
            .env("KNOGGIN_TEST_API_KEY", credential)
            .envs(env.iter().copied())
            .env_remove("KNOGGIN_BASE_URL")
            .env_remove("KNOGGIN_API_KEY")
            .env_remove("KNOGGIN_NAMESPACE")
            .env_remove("KNOGGIN_HOME")
            .output()
            .expect("uv must be on PATH to run the SDK contract tests");
        let report = String::from_utf8_lossy(&output.stdout);
        print!("{report}{}", String::from_utf8_lossy(&output.stderr));
        assert!(
            output.status.success(),
            "the SDK tests in {path} failed with {what}"
        );
        if !only.is_empty() {
            // A skipped live test would exit 0 without ever using the key.
            assert!(
                report.contains("1 passed") && !report.contains("skipped"),
                "the live test in {path} did not run with {what}: {report}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker"]
async fn the_sdk_contract_tests_pass_against_the_one_host_stack() {
    let s = Stack::up().await;
    let ana = s.sign_in("ana").await;
    let app = s.app(&ana, "sdk-contract").await;
    let changed = s
        .call(
            Method::PATCH,
            &format!("/v1/stores/{app}"),
            &ana.session,
            &[],
            Some(json!({ "shared": true })),
        )
        .await;
    assert_eq!(changed.status, 200, "{}", changed.body);
    let maker = s.sign_in("sam").await;
    let added = s
        .call(
            Method::POST,
            &format!("/v1/stores/{app}/members"),
            &ana.session,
            &[],
            Some(json!({ "email": "sam@test.example", "role": "admin" })),
        )
        .await;
    assert_eq!(added.status, 201, "{}", added.body);
    let made = s
        .call(
            Method::POST,
            &format!("/v1/stores/{app}/keys"),
            &maker.session,
            &[],
            Some(json!({
                "name": "sdk",
                "permissions": ["memory:read", "memory:write", "snapshots:manage"],
                "expiresInDays": 30,
            })),
        )
        .await;
    assert_eq!(made.status, 201, "{}", made.body);
    let made = made.json();
    let key = made["secret"].as_str().unwrap();
    let expiry = made["key"]["expiresAt"].as_str().unwrap();
    let removed = s
        .call(
            Method::DELETE,
            &format!("/v1/stores/{app}/members/{}?revokeKeys=false", maker.id),
            &ana.session,
            &[],
            None,
        )
        .await;
    assert_eq!(removed.status, 204, "{}", removed.body);
    run_sdk_tests(
        &s,
        key,
        "a shared app's snapshot-managing key",
        &[],
        &[
            ("KNOGGIN_TEST_SHARED_APP", "sdk-contract"),
            ("KNOGGIN_TEST_KEY_EXPIRES_AT", expiry),
        ],
    );
    // A fresh token: the test issuer's tokens live 5 minutes.
    let token = s.token("ana").await;
    run_sdk_tests(&s, &token, "an OAuth access token", &[], &[]);
    // A read-only key: every save is refused and recall works. The contract suite's read-only test
    // takes the writer key (to seed one memory) and the read-only key of the same fresh app.
    let reader = s.app(&ana, "sdk-read-only").await;
    let (_, writer) = s.key(&ana, &reader, "writer").await;
    let Cred::Bearer(writer) = writer else {
        unreachable!("a key is a bearer credential")
    };
    let made = s
        .call(
            Method::POST,
            &format!("/v1/stores/{reader}/keys"),
            &ana.session,
            &[],
            Some(json!({ "name": "read-only", "permissions": ["memory:read"] })),
        )
        .await;
    assert_eq!(made.status, 201, "{}", made.body);
    let read_only = made.json()["secret"].as_str().unwrap().to_owned();
    run_sdk_tests(
        &s,
        &writer,
        "a read-only key",
        &[
            "tests/contract/test_tools.py::test_a_read_only_credential_saves_nothing_and_still_recalls",
        ],
        &[("KNOGGIN_TEST_READ_ONLY_KEY", &read_only)],
    );
}
