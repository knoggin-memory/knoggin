// SPDX-License-Identifier: AGPL-3.0-only
//! A two-user browser test against the router and the test identity provider.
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

use stack::{ROOT, Stack};

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Docker and Playwright's Chromium"]
async fn sharing_a_store_through_the_web_ui() {
    let stack = Stack::up().await;
    let owner = stack.session("ana").await;
    let member = stack.session("bo").await;
    let status = Command::new("pnpm")
        .args([
            "exec",
            "playwright",
            "test",
            "--config",
            "playwright.sharing.config.ts",
        ])
        .current_dir(format!("{ROOT}/ui"))
        .env("KNOGGIN_SHARING_URL", &stack.base)
        .env("KNOGGIN_SHARING_OWNER", owner)
        .env("KNOGGIN_SHARING_MEMBER", member)
        .status()
        .expect("pnpm and Playwright must be installed for the browser test");
    assert!(status.success(), "the sharing browser test failed");
}
