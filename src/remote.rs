//! Access to one bucket, or one prefix of it.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use aws_sdk_s3::Client;
use aws_sdk_s3::config::retry::RetryConfig;
use aws_sdk_s3::config::timeout::TimeoutConfig;
use aws_sdk_s3::config::{
    BehaviorVersion, Credentials, Region, RequestChecksumCalculation, ResponseChecksumValidation,
    StalledStreamProtectionConfig,
};
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::operation::head_object::HeadObjectOutput;
use aws_sdk_s3::primitives::{ByteStream, DateTime};

use crate::engine::cleanup::Time;

pub struct Access {
    pub endpoint: String,
    pub bucket: String,
    /// Empty, or ends with `/`.
    pub prefix: String,
    pub access_key_id: String,
    pub secret_access_key: String,
}

#[derive(Clone)]
pub struct Remote {
    client: Client,
    bucket: String,
    prefix: String,
}

/// What must be true in the bucket for a write to happen.
#[derive(Clone, Copy, Debug)]
pub enum Expect<'a> {
    /// No object with this name.
    Absent,
    /// The object still has this ETag.
    ETag(&'a str),
}

pub enum Body {
    Bytes(Vec<u8>),
    File(PathBuf),
}

/// Tries of a download that breaks off midway. The client itself only repeats requests that
/// fail before the data arrives.
const TRIES: u32 = 5;

/// Waits before a download is tried again. Fails after the last try.
pub async fn wait_to_retry(tries: u32) -> Result<()> {
    if tries >= TRIES {
        bail!("the connection was lost during the download, {TRIES} times in a row");
    }
    tokio::time::sleep(Duration::from_secs(1 << (tries - 1))).await;
    Ok(())
}

pub struct Listed {
    pub name: String,
    pub etag: String,
    pub modified: Time,
}

fn seconds(time: Option<&DateTime>) -> Result<Time> {
    let time = time.context("the storage provider did not say when an object was written")?;
    Ok(time.secs().try_into()?)
}

fn status<E>(e: &SdkError<E>) -> Option<u16> {
    e.raw_response().map(|r| r.status().as_u16())
}

/// The innermost error, which says most.
pub fn cause(error: &dyn std::error::Error) -> String {
    let mut error = error;
    while let Some(source) = error.source() {
        error = source;
    }
    error.to_string()
}

fn explain<E>(e: SdkError<E>) -> anyhow::Error
where
    E: std::error::Error + ProvideErrorMetadata + 'static,
{
    match (status(&e), e.code()) {
        (_, Some("NoSuchBucket")) => anyhow!("the bucket does not exist"),
        (Some(401 | 403), code) => anyhow!(
            "the storage provider refused access ({}): check the bucket name, the keys and \
             their permissions",
            code.unwrap_or("no reason given")
        ),
        (None, _) => anyhow!("no answer from the storage provider ({})", cause(&e)),
        (Some(status), _) => anyhow!(
            "the storage provider answered with an error (HTTP {status}, {})",
            e.message().or(e.code()).unwrap_or("no reason given")
        ),
    }
}

impl Remote {
    pub fn new(access: &Access) -> Self {
        let config = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("auto"))
            .endpoint_url(&access.endpoint)
            .credentials_provider(Credentials::new(
                &access.access_key_id,
                &access.secret_access_key,
                None,
                None,
                "s3-sealed-sync",
            ))
            .force_path_style(true)
            .retry_config(RetryConfig::standard().with_max_attempts(5))
            // No limit on whole requests: a large upload may take hours. The client only gives
            // up on transfers that stall. Its default of 5 s is too short for slow connections.
            .stalled_stream_protection(
                StalledStreamProtectionConfig::enabled()
                    .grace_period(Duration::from_secs(20))
                    .build(),
            )
            .timeout_config(
                TimeoutConfig::builder()
                    .connect_timeout(Duration::from_secs(10))
                    .build(),
            )
            // Not every provider supports the client's own checksums. Everything stored is
            // verified when it is decrypted.
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired)
            .build();
        Self {
            client: Client::from_conf(config),
            bucket: access.bucket.clone(),
            prefix: access.prefix.clone(),
        }
    }

    fn key(&self, name: &str) -> String {
        format!("{}{name}", self.prefix)
    }

    /// All objects whose name starts with `start`.
    pub async fn list(&self, start: &str) -> Result<Vec<Listed>> {
        let mut pages = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(self.key(start))
            .into_paginator()
            .send();
        let mut found = Vec::new();
        while let Some(page) = pages.next().await {
            for object in page.map_err(explain)?.contents() {
                let name = object
                    .key()
                    .and_then(|k| k.strip_prefix(&self.prefix))
                    .context("the storage provider listed an object without a name")?;
                let etag = object
                    .e_tag()
                    .context("the storage provider listed an object without an ETag")?;
                found.push(Listed {
                    name: name.to_owned(),
                    etag: etag.to_owned(),
                    modified: seconds(object.last_modified())?,
                });
            }
        }
        Ok(found)
    }

    /// Whether nothing is stored here yet.
    pub async fn is_empty(&self) -> Result<bool> {
        let page = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(&self.prefix)
            .max_keys(1)
            .send()
            .await
            .map_err(explain)?;
        Ok(page.contents().is_empty())
    }

    /// The object's data and ETag, or None if it does not exist.
    pub async fn get(&self, name: &str) -> Result<Option<(ByteStream, String)>> {
        let request = self.client.get_object();
        match request
            .bucket(&self.bucket)
            .key(self.key(name))
            .send()
            .await
        {
            Ok(object) => {
                let etag = object.e_tag().context("the object has no ETag")?.to_owned();
                Ok(Some((object.body, etag)))
            }
            Err(e) if e.code() == Some("NoSuchKey") => Ok(None),
            Err(e) => Err(explain(e)),
        }
    }

    /// Like [`Remote::get`], for small objects.
    pub async fn get_bytes(&self, name: &str) -> Result<Option<(Vec<u8>, String)>> {
        let mut tries = 0;
        loop {
            let Some((body, etag)) = self.get(name).await? else {
                return Ok(None);
            };
            if let Ok(bytes) = body.collect().await {
                return Ok(Some((bytes.to_vec(), etag)));
            }
            tries += 1;
            wait_to_retry(tries).await?;
        }
    }

    pub async fn exists(&self, name: &str) -> Result<bool> {
        Ok(self.head(name).await?.is_some())
    }

    /// The object's ETag, or None if it does not exist.
    pub async fn etag(&self, name: &str) -> Result<Option<String>> {
        match self.head(name).await? {
            Some(head) => Ok(Some(head.e_tag().context("the object has no ETag")?.into())),
            None => Ok(None),
        }
    }

    /// A time that is not later than now, by the storage server's clock.
    pub async fn time(&self) -> Result<Time> {
        self.put("clock", Body::Bytes(vec![])).await?;
        let head = self.head("clock").await?;
        seconds(head.context("a new object is missing")?.last_modified())
    }

    async fn head(&self, name: &str) -> Result<Option<HeadObjectOutput>> {
        let request = self.client.head_object();
        match request
            .bucket(&self.bucket)
            .key(self.key(name))
            .send()
            .await
        {
            Ok(head) => Ok(Some(head)),
            Err(e) if status(&e) == Some(404) => Ok(None),
            Err(e) => Err(explain(e)),
        }
    }

    /// Writes an object that no other device writes.
    pub async fn put(&self, name: &str, body: Body) -> Result<()> {
        let body = match body {
            Body::Bytes(bytes) => bytes.into(),
            Body::File(path) => ByteStream::from_path(path).await?,
        };
        self.client
            .put_object()
            .bucket(&self.bucket)
            .key(self.key(name))
            .body(body)
            .send()
            .await
            .map_err(explain)?;
        Ok(())
    }

    /// Removes an object. It is not an error if it does not exist.
    pub async fn remove(&self, name: &str) -> Result<()> {
        let request = self.client.delete_object();
        request
            .bucket(&self.bucket)
            .key(self.key(name))
            .send()
            .await
            .map_err(explain)?;
        Ok(())
    }

    /// Writes an object only if the bucket is as expected. Returns the new ETag, or None if
    /// the write was refused.
    ///
    /// A refusal can also follow a success whose answer was lost, because the request is
    /// then repeated. Callers must look at the bucket again, not assume.
    pub async fn put_if(
        &self,
        name: &str,
        bytes: Vec<u8>,
        expect: Expect<'_>,
    ) -> Result<Option<String>> {
        let request = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(self.key(name))
            .body(bytes.into());
        let request = match expect {
            Expect::Absent => request.if_none_match("*"),
            Expect::ETag(etag) => request.if_match(etag),
        };
        match request.send().await {
            Ok(written) => {
                let etag = written.e_tag().context("the written object has no ETag")?;
                Ok(Some(etag.to_owned()))
            }
            Err(e) => match (status(&e), expect) {
                // 409: another write to the same name was in progress.
                (Some(409 | 412), _) => Ok(None),
                (Some(404), Expect::ETag(_)) if e.code() != Some("NoSuchBucket") => Ok(None),
                _ => Err(explain(e)),
            },
        }
    }
}
