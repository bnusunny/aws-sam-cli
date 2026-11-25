//! The S3 calls `sam package`, `sam deploy` and `sam delete` make
//! (upstream `samcli/lib/package/s3_uploader.py`), as a trait with an in-memory fake.
//!
//! Every method returns a boxed future so the trait stays object-safe
//! (`Arc<dyn S3Api>`) without an async-trait dependency. Nothing here opens a connection:
//! the SDK-backed implementation lives in `sam-deploy::sdk`.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use super::AwsError;

/// A `Send` boxed future, the return type of every AWS trait method.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// `PutObject` as `S3Uploader.upload` issues it through the transfer manager.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PutObjectRequest {
    pub bucket: String,
    pub key: String,
    /// Not serialized into recordings: fixtures pin the MD5 instead.
    #[serde(skip)]
    pub body: Vec<u8>,
    /// `AES256` by default, `aws:kms` when `--kms-key-id` is given.
    pub server_side_encryption: String,
    #[serde(
        rename = "SSEKMSKeyId",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub sse_kms_key_id: Option<String>,
    /// `--metadata`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub metadata: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PutObjectOutput {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub version_id: Option<String>,
}

/// The S3 operations upstream calls.
pub trait S3Api: Send + Sync {
    /// `HeadObject`; a service error means "not there" to the uploader.
    fn head_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, Result<(), AwsError>>;
    fn put_object(
        &self,
        request: PutObjectRequest,
    ) -> BoxFuture<'_, Result<PutObjectOutput, AwsError>>;
    fn delete_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, Result<(), AwsError>>;
    /// `ListObjectsV2`, first page only (upstream reads `response["Contents"]` once).
    fn list_objects_v2<'a>(
        &'a self,
        bucket: &'a str,
        prefix: &'a str,
    ) -> BoxFuture<'a, Result<Vec<String>, AwsError>>;
    /// `GetObjectTagging`, returning the `VersionId` the response carries.
    fn get_object_tagging<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, AwsError>>;
    /// `s3_client.meta.endpoint_url`, used for nested-stack `TemplateURL`s.
    fn endpoint_url(&self) -> String;
}

/// botocore's S3 endpoint for a region (`client.meta.endpoint_url` of the client
/// `PackageContext` builds with `signature_version="s3v4"`): regional for every region,
/// `us-east-1` included; China regions use `amazonaws.com.cn`.
pub fn s3_endpoint_url(region: &str) -> String {
    let suffix = if region.starts_with("cn-") {
        "amazonaws.com.cn"
    } else {
        "amazonaws.com"
    };
    format!("https://s3.{region}.{suffix}")
}

/// One recorded call against [`InMemoryS3`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum S3Call {
    Head { bucket: String, key: String },
    Put(PutObjectRequest),
    Delete { bucket: String, key: String },
    List { bucket: String, prefix: String },
    GetTagging { bucket: String, key: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredObject {
    pub body: Vec<u8>,
    pub version_id: String,
    pub request: PutObjectRequest,
}

/// An in-memory S3: buckets that exist, objects in them, and the call log.
/// A bucket that was not added answers `NoSuchBucket`; versions count up from `v1`.
#[derive(Debug)]
pub struct InMemoryS3 {
    endpoint: String,
    state: Mutex<S3State>,
}

#[derive(Debug, Default)]
struct S3State {
    buckets: BTreeMap<String, BTreeMap<String, StoredObject>>,
    calls: Vec<S3Call>,
    next_version: u64,
}

impl InMemoryS3 {
    pub fn new(region: &str) -> Self {
        InMemoryS3 {
            endpoint: s3_endpoint_url(region),
            state: Mutex::new(S3State::default()),
        }
    }

    pub fn with_bucket(self, bucket: &str) -> Self {
        self.lock().buckets.entry(bucket.to_string()).or_default();
        self
    }

    /// Put an object directly (no call recorded), e.g. to make an upload a cache hit.
    pub fn insert(&self, bucket: &str, key: &str, body: &[u8]) {
        let mut st = self.lock();
        st.next_version += 1;
        let version_id = format!("v{}", st.next_version);
        st.buckets.entry(bucket.to_string()).or_default().insert(
            key.to_string(),
            StoredObject {
                body: body.to_vec(),
                version_id,
                request: PutObjectRequest {
                    bucket: bucket.to_string(),
                    key: key.to_string(),
                    body: body.to_vec(),
                    server_side_encryption: "AES256".into(),
                    sse_kms_key_id: None,
                    metadata: None,
                },
            },
        );
    }

    pub fn calls(&self) -> Vec<S3Call> {
        self.lock().calls.clone()
    }

    /// Keys of `bucket`, sorted.
    pub fn keys(&self, bucket: &str) -> Vec<String> {
        self.lock()
            .buckets
            .get(bucket)
            .map(|b| b.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub fn object(&self, bucket: &str, key: &str) -> Option<StoredObject> {
        self.lock().buckets.get(bucket)?.get(key).cloned()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, S3State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn no_such_bucket() -> AwsError {
    AwsError::Service {
        code: "NoSuchBucket".into(),
        message: "The specified bucket does not exist".into(),
    }
}

fn not_found() -> AwsError {
    AwsError::Service {
        code: "404".into(),
        message: "Not Found".into(),
    }
}

impl S3Api for InMemoryS3 {
    fn head_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, Result<(), AwsError>> {
        Box::pin(async move {
            let mut st = self.lock();
            st.calls.push(S3Call::Head {
                bucket: bucket.into(),
                key: key.into(),
            });
            match st.buckets.get(bucket) {
                Some(b) if b.contains_key(key) => Ok(()),
                Some(_) => Err(not_found()),
                None => Err(no_such_bucket()),
            }
        })
    }

    fn put_object(
        &self,
        request: PutObjectRequest,
    ) -> BoxFuture<'_, Result<PutObjectOutput, AwsError>> {
        Box::pin(async move {
            let mut st = self.lock();
            st.calls.push(S3Call::Put(request.clone()));
            if !st.buckets.contains_key(&request.bucket) {
                return Err(no_such_bucket());
            }
            st.next_version += 1;
            let version_id = format!("v{}", st.next_version);
            let bucket = st.buckets.get_mut(&request.bucket).expect("checked above");
            bucket.insert(
                request.key.clone(),
                StoredObject {
                    body: request.body.clone(),
                    version_id: version_id.clone(),
                    request,
                },
            );
            Ok(PutObjectOutput {
                version_id: Some(version_id),
            })
        })
    }

    fn delete_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, Result<(), AwsError>> {
        Box::pin(async move {
            let mut st = self.lock();
            st.calls.push(S3Call::Delete {
                bucket: bucket.into(),
                key: key.into(),
            });
            match st.buckets.get_mut(bucket) {
                Some(b) => {
                    b.remove(key);
                    Ok(())
                }
                None => Err(no_such_bucket()),
            }
        })
    }

    fn list_objects_v2<'a>(
        &'a self,
        bucket: &'a str,
        prefix: &'a str,
    ) -> BoxFuture<'a, Result<Vec<String>, AwsError>> {
        Box::pin(async move {
            let mut st = self.lock();
            st.calls.push(S3Call::List {
                bucket: bucket.into(),
                prefix: prefix.into(),
            });
            match st.buckets.get(bucket) {
                Some(b) => Ok(b
                    .keys()
                    .filter(|k| k.starts_with(prefix))
                    .cloned()
                    .collect()),
                None => Err(no_such_bucket()),
            }
        })
    }

    fn get_object_tagging<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, AwsError>> {
        Box::pin(async move {
            let mut st = self.lock();
            st.calls.push(S3Call::GetTagging {
                bucket: bucket.into(),
                key: key.into(),
            });
            match st.buckets.get(bucket).and_then(|b| b.get(key)) {
                Some(o) => Ok(Some(o.version_id.clone())),
                None => Err(not_found()),
            }
        })
    }

    fn endpoint_url(&self) -> String {
        self.endpoint.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_follow_botocore() {
        assert_eq!(
            s3_endpoint_url("us-east-1"),
            "https://s3.us-east-1.amazonaws.com"
        );
        assert_eq!(
            s3_endpoint_url("us-west-2"),
            "https://s3.us-west-2.amazonaws.com"
        );
        assert_eq!(
            s3_endpoint_url("cn-north-1"),
            "https://s3.cn-north-1.amazonaws.com.cn"
        );
    }
}
