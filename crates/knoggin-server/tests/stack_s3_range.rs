// SPDX-License-Identifier: AGPL-3.0-only
//! The bundled bucket (SeaweedFS) honours the ranged read the broker makes of a snapshot's
//! header: a link signed by `S3Storage::presign_get`, sent with `Range: bytes=0-4095`, answers
//! 206 with exactly 4096 bytes of a longer object and with the whole of a shorter one. The
//! request is built the way `header_read_key` builds it.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

use std::time::{Duration, Instant};

use aws_config::Region;
use aws_sdk_s3::config::{Credentials, RequestChecksumCalculation, ResponseChecksumValidation};
use aws_sdk_s3::primitives::ByteStream;
use knoggin_core::Timestamp;
use knoggin_server::storage::{ObjectStorage, S3Storage};
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{GenericImage, ImageExt};

/// `<repository>@sha256:<digest>` from `tests/images.toml`.
fn pinned_image(name: &str) -> String {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/images.toml");
    let file: toml::Table = std::fs::read_to_string(path).unwrap().parse().unwrap();
    file["images"][name].as_str().unwrap().to_owned()
}

const BUCKET: &str = "knoggin";
const IDENTITIES: &str = r#"{"identities":[{"name":"admin","credentials":[{"accessKey":"testing","secretKey":"testing-secret"}],"actions":["Admin","Read","Write","List","Tagging"]}]}"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs docker"]
async fn the_bundled_bucket_answers_the_ranged_header_read_with_206() {
    let image = pinned_image("seaweedfs");
    let (name, digest) = image.rsplit_once(':').unwrap();
    let container = GenericImage::new(name, digest)
        .with_exposed_port(8333.tcp())
        .with_wait_for(WaitFor::seconds(1))
        .with_entrypoint("weed")
        .with_copy_to("/etc/s3.json", IDENTITIES.as_bytes().to_vec())
        .with_cmd([
            "server",
            "-dir=/data",
            "-ip.bind=0.0.0.0",
            "-master.telemetry=false",
            "-s3",
            "-s3.port=8333",
            "-s3.config=/etc/s3.json",
        ])
        .start()
        .await
        .unwrap();
    let port = container.get_host_port_ipv4(8333).await.unwrap();
    let conf = aws_sdk_s3::Config::builder()
        .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
        .region(Region::new("us-east-1"))
        .credentials_provider(Credentials::new(
            "testing",
            "testing-secret",
            None,
            None,
            "test",
        ))
        .endpoint_url(format!("http://127.0.0.1:{port}"))
        .force_path_style(true)
        .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
        .response_checksum_validation(ResponseChecksumValidation::WhenRequired)
        .build();
    let raw = aws_sdk_s3::Client::from_conf(conf.clone());
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        match raw.create_bucket().bucket(BUCKET).send().await {
            Ok(_) => break,
            Err(e) if Instant::now() < deadline => {
                eprintln!("waiting for SeaweedFS: {e}");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(e) => panic!("SeaweedFS did not start: {e:?}"),
        }
    }
    let long: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
    let short = long[..1_000].to_vec();
    for (key, body) in [("long", &long), ("short", &short)] {
        raw.put_object()
            .bucket(BUCKET)
            .key(key)
            .body(ByteStream::from(body.clone()))
            .send()
            .await
            .unwrap();
    }

    let storage = S3Storage::from_conf(conf, BUCKET.to_owned());
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let now = Timestamp::from_millis(
        i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap(),
    );
    for (key, whole) in [("long", &long), ("short", &short)] {
        let signed = storage
            .presign_get(key, Duration::from_secs(60), now)
            .await
            .unwrap();
        let mut request = http.get(&signed.url).header("range", "bytes=0-4095");
        for (n, v) in &signed.headers {
            request = request.header(n.as_str(), v.as_str());
        }
        let answer = request.send().await.unwrap();
        assert_eq!(answer.status().as_u16(), 206, "{key}");
        let bytes = answer.bytes().await.unwrap();
        let want = &whole[..whole.len().min(4096)];
        assert_eq!(bytes.len(), want.len(), "{key}");
        assert_eq!(&bytes[..], want, "{key}");
    }
}
