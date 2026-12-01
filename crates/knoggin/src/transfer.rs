// SPDX-License-Identifier: AGPL-3.0-only
//! Moving stores in and out: `knoggin export`, `knoggin import`, `knoggin import recalld`
//! and the recovery tools `knoggin admin snapshot inspect | export`.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow};
use axum::body::Body;
use bytes::Bytes;
use http::{Method, Request, header};
use http_body_util::BodyExt;
use knoggin_core::snapshot::{SnapshotFile, SnapshotName};
use knoggin_core::transfer::{OnConflict, TransferRecord};
use knoggin_core::{Store, Timestamp};
use knoggin_crypto::container;
use knoggin_crypto::{KeyProvider, LocalKeyProvider};
use knoggin_import_recalld::Summary;
use serde::Serialize;
use serde_json::Value;

use crate::client::{Client, Failure, api_failure, store_header};
use crate::config::{Config, Home};
use crate::keys;

/// A new file with mode 0600; a path that exists, or is a link, is refused.
pub(crate) fn create_private(path: &Path) -> anyhow::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => anyhow!("{} already exists", path.display()),
            _ => anyhow!("creating {}: {e}", path.display()),
        })
}

fn now() -> Timestamp {
    Timestamp::from_millis((knoggin_state::system_clock())())
}

fn store_headers(
    store: Option<&str>,
) -> Result<Vec<(http::HeaderName, http::HeaderValue)>, Failure> {
    store
        .map(store_header)
        .transpose()
        .map(|h| h.into_iter().collect())
}

/// `knoggin export --out <file>`: streams `GET /v1/export` into a new private file.
/// Returns the bytes written.
pub(crate) async fn export(
    client: &Client,
    store: Option<&str>,
    out: &Path,
) -> anyhow::Result<u64> {
    let mut request = Request::builder().method(Method::GET).uri("/v1/export");
    for (k, v) in store_headers(store)? {
        request = request.header(k, v);
    }
    let (response, conn) = client
        .send(request.body(Body::empty())?)
        .await
        .map_err(Failure::from)?;
    let status = response.status();
    if !status.is_success() {
        let body = response.into_body().collect().await;
        let _ = conn.await;
        let body = body?.to_bytes();
        return Err(api_failure(
            &serde_json::from_slice(&body).unwrap_or(Value::Null),
            status,
        )
        .into());
    }
    let path = out.to_owned();
    let file = tokio::task::spawn_blocking(move || create_private(&path))
        .await
        .map_err(|_| anyhow!("internal error"))
        .and_then(|r| r);
    let file = match file {
        Ok(f) => f,
        Err(e) => {
            conn.abort();
            return Err(e);
        }
    };
    let mut file = tokio::fs::File::from_std(file);
    let mut body = response.into_body();
    let mut written = 0u64;
    let result: anyhow::Result<()> = async {
        use tokio::io::AsyncWriteExt as _;
        while let Some(frame) = body.frame().await {
            if let Ok(data) = frame?.into_data() {
                file.write_all(&data).await?;
                written += data.len() as u64;
            }
        }
        file.sync_all().await?;
        Ok(())
    }
    .await;
    drop(body);
    let _ = conn.await;
    if let Err(e) = result {
        // A cut-off file must not look like an export.
        let _ = tokio::fs::remove_file(out).await;
        return Err(e.context("the export broke off"));
    }
    Ok(written)
}

fn on_conflict_word(c: OnConflict) -> &'static str {
    match c {
        OnConflict::Skip => "skip",
        OnConflict::Error => "error",
    }
}

async fn post_import(
    client: &Client,
    store: Option<&str>,
    on_conflict: OnConflict,
    body: Body,
) -> anyhow::Result<Value> {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(format!(
            "/v1/import?onConflict={}",
            on_conflict_word(on_conflict)
        ))
        .header(header::CONTENT_TYPE, "application/x-ndjson");
    for (k, v) in store_headers(store)? {
        request = request.header(k, v);
    }
    let (response, conn) = client
        .send(request.body(body)?)
        .await
        .map_err(Failure::from)?;
    let status = response.status();
    let bytes = response.into_body().collect().await;
    let _ = conn.await;
    let bytes = bytes?.to_bytes();
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if status.is_success() {
        Ok(value)
    } else {
        Err(api_failure(&value, status).into())
    }
}

/// `knoggin import <file>`: streams the file to `POST /v1/import` and returns its answer.
pub(crate) async fn import_file(
    client: &Client,
    store: Option<&str>,
    on_conflict: OnConflict,
    file: &Path,
) -> anyhow::Result<Value> {
    let f = tokio::fs::File::open(file)
        .await
        .with_context(|| format!("opening {}", file.display()))?;
    let stream = tokio_util::io::ReaderStream::new(f);
    post_import(client, store, on_conflict, Body::from_stream(stream)).await
}

/// `knoggin import recalld <dir>`: reads the stopped recalld directory (copies in
/// `run/import-<random>/`, gone when the reader returns) and feeds the lines to the import
/// route. Returns the counts in the shape of `--json`.
pub(crate) async fn import_recalld(
    client: &Client,
    home: &Home,
    store: Option<&str>,
    dir: &Path,
) -> anyhow::Result<Summary> {
    let (d, run) = (dir.to_owned(), home.run());
    let read = tokio::task::spawn_blocking(move || knoggin_import_recalld::read(&d, &run, now()))
        .await
        .map_err(|_| anyhow!("internal error"))??;
    let mut text = String::new();
    let mut edge_lines = Vec::new();
    for (i, record) in read.records.iter().enumerate() {
        if matches!(record, TransferRecord::Edge(_)) {
            edge_lines.push(i as u64 + 1);
        }
        text.push_str(&serde_json::to_string(record)?);
        text.push('\n');
    }
    let answer = post_import(
        client,
        store,
        OnConflict::Skip,
        Body::from(Bytes::from(text)),
    )
    .await?;
    let error_lines: Vec<u64> = answer
        .get("errors")
        .and_then(Value::as_array)
        .map(|errors| {
            errors
                .iter()
                .filter_map(|e| e.get("line")?.as_u64())
                .collect()
        })
        .unwrap_or_default();
    let mut summary = read.summary;
    // `edges` counts the edge lines the route accepted; its error lines add to `errors`.
    summary.edges = edge_lines
        .iter()
        .filter(|l| !error_lines.contains(l))
        .count() as u64;
    summary.errors += error_lines.len() as u64;
    Ok(summary)
}

/// What `knoggin admin snapshot inspect` prints.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Inspected {
    pub(crate) container_format: u16,
    pub(crate) content_format: u32,
    pub(crate) store_id: String,
    pub(crate) generation: u64,
    pub(crate) sequence: u64,
    pub(crate) created_at: String,
    pub(crate) content_len: u64,
    pub(crate) kek_id: String,
}

/// `knoggin admin snapshot inspect <file>`: the header fields. Needs no key.
pub(crate) fn inspect(file: &Path) -> anyhow::Result<Inspected> {
    let mut f = File::open(file).with_context(|| format!("opening {}", file.display()))?;
    let h = container::read_header_from(&mut f)?;
    Ok(Inspected {
        container_format: h.container_format,
        content_format: h.content_format,
        store_id: h.store_id.to_string(),
        generation: h.generation,
        sequence: h.sequence,
        created_at: Timestamp::from_millis(i64::try_from(h.created_ms).unwrap_or(0)).to_string(),
        content_len: h.content_len,
        kek_id: h.kek_id,
    })
}

/// `knoggin admin snapshot export <file> --out <file>` on a local install: unwraps the
/// header's key with the local key source, decrypts, and writes the store in the export
/// format. Returns the number of lines.
pub(crate) async fn snapshot_export(
    config: &Config,
    home: &Home,
    file: &Path,
    chain_dir: Option<&Path>,
    out: &Path,
) -> anyhow::Result<u64> {
    let record = keys::read_record(&config.local.data_dir)?.ok_or_else(|| {
        anyhow!("no master key is recorded on this install; run `knoggin key import` first")
    })?;
    let (c, h) = (config.clone(), home.clone());
    let master = tokio::task::spawn_blocking(move || keys::load(&c, &h, &record))
        .await
        .map_err(|_| anyhow!("internal error"))??;
    let provider = LocalKeyProvider::new(master);
    let files = export_path(file, chain_dir).await?;
    let mut readers = Vec::with_capacity(files.len());
    let mut store_id = None;
    for (named, path) in files {
        let shown = path.display();
        let header = tokio::task::spawn_blocking({
            let path = path.clone();
            move || {
                let mut file = File::open(&path)?;
                let header = container::read_header_from(&mut file)?;
                Ok::<_, anyhow::Error>(header)
            }
        })
        .await?
        .with_context(|| format!("reading {shown}"))?;
        let store = *store_id.get_or_insert(header.store_id);
        let name = match named {
            Some(file) => file,
            None => SnapshotFile {
                name: SnapshotName::new(header.generation, header.sequence)?,
                prev: None,
            },
        };
        header
            .expect(store, name.name)
            .with_context(|| format!("reading {shown}"))?;
        let key = provider
            .unwrap(
                knoggin_crypto::KeyScope {
                    store,
                    generation: header.generation,
                },
                &header.wrapped_key(),
            )
            .await
            .with_context(|| format!("opening {shown}"))?;
        readers.push((name, header, key, path));
    }
    let out = out.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut readers = readers.into_iter();
        let open = |(name, header, key, path): (_, container::Header, _, PathBuf)| {
            let mut file =
                File::open(&path).with_context(|| format!("reading {}", path.display()))?;
            let read = container::read_header_from(&mut file)?;
            anyhow::ensure!(
                header == read,
                "snapshot {} changed during export",
                path.display()
            );
            let content = container::open(&header, &key, file, u64::MAX)
                .with_context(|| format!("opening {}", path.display()))?;
            Ok::<_, anyhow::Error>((name, header.content_format, content))
        };
        let (base, format, content) = open(readers.next().context("snapshot path is empty")?)?;
        let mut failed = None;
        let changes = readers.map_while(|source| match open(source) {
            Ok(change) => Some(change),
            Err(error) => {
                failed = Some(error);
                None
            }
        });
        let store = Store::decode_chain((base.name, format, &content), changes);
        if let Some(error) = failed {
            return Err(error);
        }
        let store = store?;
        let mut file = create_private(&out)?;
        let mut lines = 0u64;
        let mut after = None;
        let at = now();
        loop {
            let page = store.export_page(after, 1000, at);
            for record in &page.records {
                file.write_all(serde_json::to_string(record)?.as_bytes())?;
                file.write_all(b"\n")?;
                lines += 1;
            }
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        file.sync_all()?;
        Ok::<_, anyhow::Error>(lines)
    })
    .await
    .map_err(|_| anyhow!("internal error"))?
}

async fn export_path(
    file: &Path,
    chain_dir: Option<&Path>,
) -> anyhow::Result<Vec<(Option<SnapshotFile>, PathBuf)>> {
    let parsed = file
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| SnapshotFile::from_file_name(name).ok());
    let Some(tip) = parsed.filter(|f| f.prev.is_some()) else {
        return Ok(vec![(None, file.to_owned())]);
    };
    let dir = chain_dir
        .or_else(|| file.parent().filter(|p| !p.as_os_str().is_empty()))
        .unwrap_or_else(|| Path::new("."));
    let mut entries = tokio::fs::read_dir(dir)
        .await
        .with_context(|| format!("reading {}", dir.display()))?;
    let mut by_name = std::collections::BTreeMap::new();
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        if let Some(file) = name
            .to_str()
            .and_then(|name| SnapshotFile::from_file_name(name).ok())
        {
            by_name
                .entry(file.name)
                .or_insert_with(Vec::new)
                .push((file, entry.path()));
        }
    }
    let mut path = vec![(Some(tip), file.to_owned())];
    let mut child = tip;
    while let Some(prev) = child.prev {
        if prev >= child.name {
            anyhow::bail!("{} has invalid predecessor {prev}", child.file_name());
        }
        match by_name.get(&prev).map(Vec::as_slice) {
            Some([(file, loc)]) => {
                path.push((Some(*file), loc.clone()));
                child = *file;
            }
            None => anyhow::bail!("missing snapshot {prev} needed by {}", child.file_name()),
            Some(_) => anyhow::bail!("snapshot {prev} occurs more than once in {}", dir.display()),
        }
    }
    path.reverse();
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn export_finds_the_full_copy_and_changes_and_names_a_missing_predecessor() {
        let folder =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/snapshots/v1/chain");
        let tip = folder.join("0000000001-0000000003.0000000001-0000000002.kgc");
        let files = export_path(&tip, None).await.unwrap();
        assert_eq!(
            files
                .iter()
                .map(|(file, _)| file.unwrap().file_name())
                .collect::<Vec<_>>(),
            [
                "0000000001-0000000001.kgs",
                "0000000001-0000000002.0000000001-0000000001.kgc",
                "0000000001-0000000003.0000000001-0000000002.kgc",
            ]
        );
        let empty = tempfile::tempdir().unwrap();
        let error = export_path(&tip, Some(empty.path()))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "missing snapshot 0000000001-0000000002 needed by 0000000001-0000000003.0000000001-0000000002.kgc"
        );
        let separate = empty.path().join(tip.file_name().unwrap());
        assert_eq!(
            export_path(&separate, Some(&folder)).await.unwrap()[2].1,
            separate
        );
    }
}
