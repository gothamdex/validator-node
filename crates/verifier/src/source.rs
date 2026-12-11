//! Reading the data of a batch from a node that serves it.
//!
//! A source is not trusted: what it serves is only used after the header
//! was compared with L1's hash, and the inputs only prove themselves by
//! giving that header when they are applied (`check`).

use std::time::Duration;

use alloy_primitives::Bytes;
use anyhow::{Context, bail, ensure};
use reqwest::StatusCode;
use serde::Deserialize;
use serde::de::DeserializeOwned;

/// The most one answer may hold. An input carries one micro-batch for each
/// shard; this is far above any of them.
const MAX_BODY: usize = 64 << 20;

/// What a source says of a batch.
#[derive(Debug, Clone)]
pub struct Published {
    /// `abi.encode(header)`.
    pub header: Vec<u8>,
    /// Bitmap of the certificate the batch was posted with.
    pub signers: Vec<u8>,
}

#[derive(Deserialize)]
struct BatchBody {
    header: Bytes,
    signers: Bytes,
}

#[derive(Deserialize)]
struct InputBody {
    input: Bytes,
}

#[derive(Debug, Clone)]
pub struct Source {
    base: String,
    client: reqwest::Client,
}

impl Source {
    /// `base` is the URL of the node's HTTP interface, as
    /// `https://node.example:8645`.
    pub fn new(base: &str) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .context("the HTTP client")?;
        Ok(Self {
            base: base.trim_end_matches('/').to_owned(),
            client,
        })
    }

    pub fn name(&self) -> &str {
        &self.base
    }

    /// The header and the signers of a batch; `None` when the source does
    /// not have the batch.
    pub async fn batch(&self, id: u64) -> anyhow::Result<Option<Published>> {
        let body: Option<BatchBody> = self.get(&format!("/v1/batches/{id}")).await?;
        Ok(body.map(|body| Published {
            header: body.header.to_vec(),
            signers: body.signers.to_vec(),
        }))
    }

    /// The input of a step as it was logged; `None` when the source does
    /// not have the step.
    pub async fn input(&self, step: u64) -> anyhow::Result<Option<Vec<u8>>> {
        let body: Option<InputBody> = self.get(&format!("/v1/steps/{step}/input")).await?;
        Ok(body.map(|body| body.input.to_vec()))
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> anyhow::Result<Option<T>> {
        let url = format!("{}{path}", self.base);
        let mut response = self.client.get(&url).send().await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            bail!("{url} answered {}", response.status());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(
                body.len().saturating_add(chunk.len()) <= MAX_BODY,
                "{url} answered with more than {MAX_BODY} bytes"
            );
            body.extend_from_slice(&chunk);
        }
        let value = serde_json::from_slice(&body).with_context(|| format!("decoding {url}"))?;
        Ok(Some(value))
    }
}
