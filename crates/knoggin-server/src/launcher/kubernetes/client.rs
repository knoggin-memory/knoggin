// SPDX-License-Identifier: AGPL-3.0-only
//! The client of the cluster's API server: HTTPS to one address, trusting only the cluster's
//! CA, with the service account's token read again before every call.

use std::path::PathBuf;
use std::time::Duration;

use bytes::Bytes;
use reqwest::Method;
use serde_json::Value;
use zeroize::Zeroizing;

use crate::launcher::LaunchError;

/// One call to the API server.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Where the kubelet mounts a pod's service account.
const ACCOUNT_DIR: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

/// Where the cluster's API server is, which authority the launcher trusts for it, and the
/// file of its bearer token.
#[derive(Debug, Clone)]
pub struct ApiServer {
    /// `https://<host>:<port>`.
    pub url: String,
    /// PEM of the only authorities trusted. `None` trusts none: only a plain-HTTP address
    /// (a test stub) can then be reached.
    pub ca_pem: Option<Vec<u8>>,
    /// The token file, read again before every call, so a rotated token needs no restart.
    pub token_file: PathBuf,
}

impl ApiServer {
    /// Inside a pod: `KUBERNETES_SERVICE_HOST` and `KUBERNETES_SERVICE_PORT` as the binary
    /// read them, the service account's CA and its token file. An IPv6 host is put in
    /// brackets.
    pub fn in_cluster(host: &str, port: &str) -> std::io::Result<Self> {
        let host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.to_owned()
        };
        Ok(Self {
            url: format!("https://{host}:{port}"),
            ca_pem: Some(std::fs::read(format!("{ACCOUNT_DIR}/ca.crt"))?),
            token_file: format!("{ACCOUNT_DIR}/token").into(),
        })
    }
}

/// The client: one HTTPS connection pool to the API server, trusting only its CA.
#[derive(Debug)]
pub(super) struct Kube {
    http: reqwest::Client,
    base: String,
    token_file: PathBuf,
}

impl Kube {
    pub(super) fn new(api: ApiServer) -> Result<Self, String> {
        let roots = match &api.ca_pem {
            Some(pem) => reqwest::Certificate::from_pem_bundle(pem)
                .ok()
                .filter(|certs| !certs.is_empty())
                .ok_or("the cluster's CA certificate cannot be read")?,
            None => Vec::new(),
        };
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(CALL_TIMEOUT)
            .tls_certs_only(roots)
            .build()
            .map_err(|e| format!("no HTTP client for the cluster API: {e}"))?;
        Ok(Self {
            http,
            base: api.url.trim_end_matches('/').to_owned(),
            token_file: api.token_file,
        })
    }

    /// One call: the status and body of any answer. `Unavailable` when there is no token to
    /// send or no answer in time.
    pub(super) async fn call(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<(u16, Bytes), LaunchError> {
        let token = Zeroizing::new(
            tokio::fs::read_to_string(&self.token_file)
                .await
                .map_err(|_| LaunchError::Unavailable)?,
        );
        let token = token.trim();
        if token.is_empty() {
            return Err(LaunchError::Unavailable);
        }
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(token)
            .header(reqwest::header::ACCEPT, "application/json");
        if !query.is_empty() {
            request = request.query(query);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let answer = request.send().await.map_err(|_| LaunchError::Unavailable)?;
        let status = answer.status().as_u16();
        let body = answer.bytes().await.map_err(|_| LaunchError::Unavailable)?;
        Ok((status, body))
    }
}
