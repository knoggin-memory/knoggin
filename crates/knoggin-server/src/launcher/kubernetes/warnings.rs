// SPDX-License-Identifier: AGPL-3.0-only
//! What a router does with the start-check warnings in a user container's `hello`: it
//! counts each in `knoggin_isolation_warnings_total{check}` and logs it at `warn` (kind
//! `isolation_not_enforced`), at most once every 10 minutes per check. Nothing is refused:
//! the container is used all the same.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

/// The least time between two log lines of one check.
const LOG_EVERY: Duration = Duration::from_secs(10 * 60);

/// When this router process last logged each check.
static LOGGED: Mutex<BTreeMap<String, Instant>> = Mutex::new(BTreeMap::new());

/// Counts and logs the warnings of one checked `hello`. `namespace` is where user pods run.
pub fn report_start_warnings(warnings: &[String], namespace: &str) {
    for check in warnings {
        metrics::counter!("knoggin_isolation_warnings_total", "check" => check.clone())
            .increment(1);
        let now = Instant::now();
        {
            let mut logged = crate::lock(&LOGGED);
            if logged.get(check).is_some_and(|&at| now < at + LOG_EVERY) {
                continue;
            }
            logged.insert(check.clone(), now);
        }
        let unfenced = |what: &str| {
            format!(
                "a user container can reach {what}. NetworkPolicy is not enforced in namespace \
                 {namespace}, so user pods are not fenced off the network. Run \"helm test\" \
                 for the full check."
            )
        };
        let text = match check.as_str() {
            "cluster_api_reachable" => unfenced("the cluster API"),
            "metadata_reachable" => unfenced("the cloud metadata address 169.254.169.254"),
            "swap_enabled" => "a user container may swap. Memory requests equal limits, so the \
                               kubelet should not allow it; check the node's swap settings."
                .to_owned(),
            other => format!(
                "a user container reported a start-check warning this router does not know: {other}"
            ),
        };
        tracing::warn!(kind = "isolation_not_enforced", check = %check, "{text}");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// Log lines written into a shared buffer.
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn every_warning_is_counted_and_each_check_logged_once_in_ten_minutes() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let metrics = recorder.handle();
        let _local = metrics::set_default_local_recorder(&recorder);
        let sink = Arc::new(Mutex::new(Vec::<u8>::new()));
        let writer = sink.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || Sink(writer.clone()))
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let lines = || {
            let text = String::from_utf8(std::mem::take(&mut *sink.lock().unwrap())).unwrap();
            text.lines()
                .filter(|l| l.contains(" WARN ") && l.contains("isolation_not_enforced"))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let count = |check: &str| {
            let prefix = format!("knoggin_isolation_warnings_total{{check=\"{check}\"}} ");
            metrics
                .render()
                .lines()
                .find_map(|l| l.strip_prefix(prefix.as_str())?.parse::<u64>().ok())
        };
        let fence = [
            "cluster_api_reachable".to_owned(),
            "metadata_reachable".to_owned(),
        ];

        report_start_warnings(&fence, "knoggin-users");
        let logged = lines();
        assert_eq!(logged.len(), 2, "{logged:?}");
        assert!(logged[0].contains(
            "a user container can reach the cluster API. NetworkPolicy is not enforced in \
             namespace knoggin-users, so user pods are not fenced off the network. Run \"helm \
             test\" for the full check."
        ));
        assert!(logged[1].contains(
            "a user container can reach the cloud metadata address 169.254.169.254. \
             NetworkPolicy is not enforced in namespace knoggin-users"
        ));

        // Counted every time, logged once in ten minutes per check.
        report_start_warnings(&fence, "knoggin-users");
        tokio::time::advance(LOG_EVERY - Duration::from_secs(1)).await;
        report_start_warnings(&fence[..1], "knoggin-users");
        assert!(lines().is_empty());
        assert_eq!(count("cluster_api_reachable"), Some(3));
        assert_eq!(count("metadata_reachable"), Some(2));
        tokio::time::advance(Duration::from_secs(1)).await;
        report_start_warnings(&fence[..1], "knoggin-users");
        assert_eq!(lines().len(), 1);

        // Swap, and a name this router does not know: counted and logged with its name.
        report_start_warnings(
            &["swap_enabled".to_owned(), "disk_reachable".to_owned()],
            "knoggin-users",
        );
        let logged = lines();
        assert_eq!(logged.len(), 2, "{logged:?}");
        assert!(logged[0].contains(
            "a user container may swap. Memory requests equal limits, so the kubelet should \
             not allow it; check the node's swap settings."
        ));
        assert!(logged[1].contains("disk_reachable"));
        assert_eq!(count("swap_enabled"), Some(1));
        assert_eq!(count("disk_reachable"), Some(1));
    }
}
