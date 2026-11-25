//! Artifact uploaders: S3 (`samcli/lib/package/s3_uploader.py`), ECR
//! (`samcli/lib/package/ecr_uploader.py`, `image_utils.tag_translation`) and the code
//! signer (`samcli/lib/package/code_signer.py`).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use sam_common::aws::ecr::EcrApi;
use sam_common::aws::s3::{BoxFuture, PutObjectRequest, S3Api};
use sam_common::aws::AwsError;

use crate::archive;
use crate::console::Console;
use crate::error::{client_error, error_code, DeployError, Result};
use crate::paths::parse_s3_url;

/// `S3Uploader`.
#[derive(Clone)]
pub struct S3Uploader {
    pub s3: Arc<dyn S3Api>,
    pub bucket_name: Option<String>,
    pub prefix: Option<String>,
    pub kms_key_id: Option<String>,
    pub force_upload: bool,
    pub no_progressbar: bool,
    pub artifact_metadata: Option<BTreeMap<String, String>>,
    pub console: Console,
}

impl S3Uploader {
    pub fn new(
        s3: Arc<dyn S3Api>,
        bucket_name: Option<String>,
        prefix: Option<String>,
        console: Console,
    ) -> Self {
        S3Uploader {
            s3,
            bucket_name,
            prefix,
            kms_key_id: None,
            force_upload: false,
            no_progressbar: true,
            artifact_metadata: None,
            console,
        }
    }

    fn bucket(&self) -> Result<&str> {
        self.bucket_name
            .as_deref()
            .filter(|b| !b.is_empty())
            .ok_or(DeployError::BucketNotSpecified)
    }

    /// `upload(file_name, remote_path)` with the bytes already in hand.
    pub async fn upload_bytes(&self, body: Vec<u8>, remote_path: &str) -> Result<String> {
        let remote_path = match &self.prefix {
            Some(p) if !p.is_empty() => format!("{p}/{remote_path}"),
            _ => remote_path.to_string(),
        };
        if !self.force_upload && self.file_exists(&remote_path).await? {
            self.console.info(&format!(
                "\n\tFile with same data already exists at {remote_path}, skipping upload"
            ));
            return self.make_url(&remote_path);
        }
        let (sse, kms) = match self.kms_key_id.as_deref().filter(|k| !k.is_empty()) {
            Some(k) => ("aws:kms".to_string(), Some(k.to_string())),
            None => ("AES256".to_string(), None),
        };
        let bucket = self.bucket()?.to_string();
        let size = body.len();
        let request = PutObjectRequest {
            bucket,
            key: remote_path.clone(),
            body,
            server_side_encryption: sse,
            sse_kms_key_id: kms,
            metadata: self.artifact_metadata.clone().filter(|m| !m.is_empty()),
        };
        match self.s3.put_object(request).await {
            Ok(_) => {
                if !self.no_progressbar {
                    self.console.err(&format!(
                        "\r\tUploading to {remote_path}  {size} / {size}  (100.00%)\n"
                    ));
                }
                self.make_url(&remote_path)
            }
            Err(e) if error_code(&e) == Some("NoSuchBucket") => Err(DeployError::NoSuchBucket),
            Err(e) => Err(DeployError::Aws(client_error("PutObject", &e))),
        }
    }

    /// `upload(file_name, remote_path)`.
    pub async fn upload(&self, file: &Path, remote_path: &str) -> Result<String> {
        // shortcut: the whole artifact is held in memory and sent as one PutObject
        // (capped at 5 GB by S3); upstream streams through s3transfer with multipart
        // above 8 MB. Stream from a temp file + multipart when large artifacts matter.
        let body = std::fs::read(file)
            .map_err(|e| crate::error::py_oserror(e, &crate::paths::path_str(file)))?;
        self.upload_bytes(body, remote_path).await
    }

    /// `upload_with_dedup(file, extension, precomputed_md5)`.
    pub async fn upload_with_dedup(
        &self,
        file: &Path,
        extension: Option<&str>,
        precomputed_md5: Option<&str>,
    ) -> Result<String> {
        let md5 = match precomputed_md5 {
            Some(m) => m.to_string(),
            None => archive::file_checksum(file)?,
        };
        let remote_path = object_name(&md5, extension);
        self.upload(file, &remote_path).await
    }

    /// `delete_artifact(remote_path, is_key)`.
    pub async fn delete_artifact(&self, remote_path: &str, is_key: bool) -> Result<bool> {
        let bucket = match self.bucket() {
            Ok(b) => b.to_string(),
            Err(e) => {
                self.console.info("Bucket not specified");
                return Err(e);
            }
        };
        let key = match &self.prefix {
            Some(p) if !p.is_empty() && !is_key => format!("{p}/{remote_path}"),
            _ => remote_path.to_string(),
        };
        if self.file_exists(&key).await? {
            self.console
                .info(&format!("\t- Deleting S3 object with key {key}"));
            return match self.s3.delete_object(&bucket, &key).await {
                Ok(()) => Ok(true),
                Err(e) if error_code(&e) == Some("NoSuchBucket") => Err(DeployError::NoSuchBucket),
                Err(e) => Err(DeployError::Aws(client_error("DeleteObject", &e))),
            };
        }
        self.console.info(&format!(
            "\t- Could not find and delete the S3 object with the key {key}"
        ));
        Ok(false)
    }

    /// `delete_prefix_artifacts`.
    pub async fn delete_prefix_artifacts(&self) -> Result<()> {
        let bucket = self.bucket()?.to_string();
        if let Some(prefix) = self.prefix.as_deref().filter(|p| !p.is_empty()) {
            let keys = self
                .s3
                .list_objects_v2(&bucket, &format!("{prefix}/"))
                .await
                .map_err(|e| DeployError::Aws(client_error("ListObjectsV2", &e)))?;
            for k in keys {
                self.delete_artifact(&k, true).await?;
            }
        }
        Ok(())
    }

    /// `file_exists`: `HeadObject` succeeded. A service error (botocore `ClientError`:
    /// 404, 403, ...) is "no"; anything else (no credentials, no connection) propagates
    /// from here, as upstream's does.
    pub async fn file_exists(&self, remote_path: &str) -> Result<bool> {
        let bucket = self.bucket()?.to_string();
        match self.s3.head_object(&bucket, remote_path).await {
            Ok(()) => Ok(true),
            Err(AwsError::Service { .. }) => Ok(false),
            Err(e) => Err(DeployError::Aws(client_error("HeadObject", &e))),
        }
    }

    pub fn make_url(&self, obj_path: &str) -> Result<String> {
        Ok(format!("s3://{}/{obj_path}", self.bucket()?))
    }

    /// `to_path_style_s3_url(key, version)`.
    pub fn to_path_style_s3_url(&self, key: &str, version: Option<&str>) -> String {
        let base = self.s3.endpoint_url();
        let mut r = format!(
            "{base}/{}/{key}",
            self.bucket_name.as_deref().unwrap_or("None")
        );
        if let Some(v) = version {
            r = format!("{r}?versionId={v}");
        }
        r
    }

    /// `get_version_of_artifact(s3_url)`.
    pub async fn get_version_of_artifact(&self, s3_url: &str) -> Result<String> {
        let loc = parse_s3_url(s3_url, false).ok_or_else(|| {
            DeployError::User(format!(
                "URL given to the parse method is not a valid S3 url {s3_url}"
            ))
        })?;
        self.s3
            .get_object_tagging(&loc.bucket, &loc.key)
            .await
            .map_err(|e| DeployError::Aws(client_error("GetObjectTagging", &e)))?
            .ok_or_else(|| DeployError::User(format!("S3 object {s3_url} has no VersionId")))
    }
}

/// `get_uploaded_s3_object_name(precomputed_md5, extension)`.
pub fn object_name(md5: &str, extension: Option<&str>) -> String {
    match extension {
        Some(e) if !e.is_empty() => format!("{md5}.{e}"),
        _ => md5.to_string(),
    }
}

// ---------------------------------------------------------------------------------------
// Images.

/// The Docker side of an image push (upstream uses docker-py). Errors are the
/// message upstream wraps in `DockerPushFailedError`.
pub trait ImageClient: Send + Sync {
    fn login<'a>(
        &'a self,
        username: &'a str,
        password: &'a str,
        registry: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(), String>>;
    /// `load_image_from_archive`: the loaded image's ID (`sha256:...`).
    fn load_archive<'a>(
        &'a self,
        path: &'a Path,
    ) -> BoxFuture<'a, std::result::Result<String, String>>;
    /// `images.get(image).id`.
    fn image_id<'a>(&'a self, image: &'a str)
        -> BoxFuture<'a, std::result::Result<String, String>>;
    fn tag<'a>(
        &'a self,
        image_id: &'a str,
        repository: &'a str,
        tag: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(), String>>;
    fn push<'a>(
        &'a self,
        repository: &'a str,
        tag: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(), String>>;
}

/// A fake Docker: images by name with fixed IDs, and the calls made.
#[derive(Debug, Default)]
pub struct FakeImageClient {
    pub images: BTreeMap<String, String>,
    /// ID answered for an image not in `images` (every local image "exists").
    pub any_image_id: Option<String>,
    pub calls: Mutex<Vec<String>>,
}

impl FakeImageClient {
    pub fn with_image(mut self, name: &str, id: &str) -> Self {
        self.images.insert(name.to_string(), id.to_string());
        self
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn log(&self, s: String) {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).push(s);
    }
}

impl ImageClient for FakeImageClient {
    fn login<'a>(
        &'a self,
        username: &'a str,
        _password: &'a str,
        registry: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(), String>> {
        Box::pin(async move {
            self.log(format!("login {username} {registry}"));
            Ok(())
        })
    }
    fn load_archive<'a>(
        &'a self,
        path: &'a Path,
    ) -> BoxFuture<'a, std::result::Result<String, String>> {
        Box::pin(async move {
            let data = std::fs::read(path).map_err(|e| e.to_string())?;
            self.log(format!("load {}", path.display()));
            Ok(format!("sha256:{}", archive::md5_hex(&data).repeat(2)))
        })
    }
    fn image_id<'a>(
        &'a self,
        image: &'a str,
    ) -> BoxFuture<'a, std::result::Result<String, String>> {
        Box::pin(async move {
            self.images
                .get(image)
                .or(self.any_image_id.as_ref())
                .cloned()
                .ok_or_else(|| format!("404 Client Error: Not Found (\"No such image: {image}\")"))
        })
    }
    fn tag<'a>(
        &'a self,
        image_id: &'a str,
        repository: &'a str,
        tag: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(), String>> {
        Box::pin(async move {
            self.log(format!("tag {image_id} {repository}:{tag}"));
            Ok(())
        })
    }
    fn push<'a>(
        &'a self,
        repository: &'a str,
        tag: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(), String>> {
        Box::pin(async move {
            self.log(format!("push {repository}:{tag}"));
            Ok(())
        })
    }
}

/// `tag_translation(image, docker_image_id, gen_tag)`:
/// `<name>-<first 12 hex of the image ID>-<tag or gen_tag>`.
pub fn tag_translation(image: &str, docker_image_id: &str, gen_tag: &str) -> String {
    let id = docker_image_id.split(':').nth(1).unwrap_or("");
    let id = &id[..id.len().min(12)];
    let (name, tag) = match image.split_once(':') {
        Some((n, t)) => (n, Some(t)),
        None => (image, None),
    };
    let tag = tag.filter(|t| !t.is_empty()).unwrap_or(gen_tag);
    format!("{name}-{id}-{tag}")
}

/// `ECRUploader`.
#[derive(Clone)]
pub struct EcrUploader {
    pub ecr: Option<Arc<dyn EcrApi>>,
    pub docker: Option<Arc<dyn ImageClient>>,
    pub ecr_repo: Option<String>,
    pub ecr_repo_multi: BTreeMap<String, String>,
    pub tag: String,
    pub console: Console,
    logged_in: Arc<Mutex<bool>>,
}

impl EcrUploader {
    pub fn new(
        ecr: Option<Arc<dyn EcrApi>>,
        docker: Option<Arc<dyn ImageClient>>,
        ecr_repo: Option<String>,
        ecr_repo_multi: BTreeMap<String, String>,
        console: Console,
    ) -> Self {
        EcrUploader {
            ecr,
            docker,
            ecr_repo,
            ecr_repo_multi,
            tag: "latest".into(),
            console,
            logged_in: Arc::new(Mutex::new(false)),
        }
    }

    fn ecr(&self) -> Result<&Arc<dyn EcrApi>> {
        self.ecr
            .as_ref()
            .ok_or_else(|| DeployError::EcrAuthorization("no ECR client configured".into()))
    }

    fn docker(&self) -> Result<&Arc<dyn ImageClient>> {
        self.docker
            .as_ref()
            .ok_or_else(|| DeployError::DockerPushFailed("no container client configured".into()))
    }

    async fn login(&self) -> Result<()> {
        let token = self
            .ecr()?
            .get_authorization_token()
            .await
            .map_err(|e| match e {
                sam_common::aws::AwsError::Service { message, .. } => {
                    DeployError::EcrAuthorization(message)
                }
                other => DeployError::EcrAuthorization(other.to_string()),
            })?;
        let decoded = base64_decode(&token.authorization_token)
            .ok_or_else(|| DeployError::EcrAuthorization("invalid authorization token".into()))?;
        let (_, password) = decoded.split_once(':').unwrap_or(("", ""));
        self.docker()?
            .login("AWS", password, &token.proxy_endpoint)
            .await
            .map_err(DeployError::User)?;
        Ok(())
    }

    /// `upload(image, resource_name)`: tag and push a local image (or image archive),
    /// returning `<repository>:<tag>`.
    pub async fn upload(&self, image: &str, resource_name: &str) -> Result<String> {
        let need_login = !*self.logged_in.lock().unwrap_or_else(|e| e.into_inner());
        if need_login {
            self.login().await?;
            *self.logged_in.lock().unwrap_or_else(|e| e.into_inner()) = true;
        }
        let docker = self.docker()?;
        let (image_id, tag) = if Path::new(image).is_file() {
            let id = docker
                .load_archive(Path::new(image))
                .await
                .map_err(DeployError::DockerPushFailed)?;
            let t = tag_translation(resource_name, &id, &self.tag);
            (id, t)
        } else {
            let id = docker
                .image_id(image)
                .await
                .map_err(DeployError::DockerPushFailed)?;
            let name = if image == id { resource_name } else { image };
            let t = tag_translation(name, &id, &self.tag);
            (id, t)
        };
        let repository = if self.ecr_repo_multi.is_empty() {
            self.ecr_repo.clone()
        } else {
            self.ecr_repo_multi.get(resource_name).cloned()
        }
        .unwrap_or_else(|| "None".into());
        docker
            .tag(&image_id, &repository, &tag)
            .await
            .map_err(DeployError::DockerPushFailed)?;
        docker
            .push(&repository, &tag)
            .await
            .map_err(DeployError::DockerPushFailed)?;
        Ok(format!("{repository}:{tag}"))
    }

    /// `delete_artifact(image_uri, resource_id, property_name)`.
    pub async fn delete_artifact(
        &self,
        image_uri: &str,
        resource_id: &str,
        property_name: &str,
    ) -> Result<()> {
        let (repository, image_tag) = parse_image_url(image_uri);
        match self
            .ecr()?
            .batch_delete_image(&repository, &image_tag)
            .await
        {
            Ok(failures) => {
                match failures.first() {
                    Some(f) if f.failure_code == "ImageNotFound" => self.console.echo(&format!(
                        "\t- Could not find image with tag {image_tag} in repository {repository}"
                    )),
                    Some(_) => self.console.echo(&format!(
                        "\t- Could not delete image with tag {image_tag} in repository {repository}"
                    )),
                    None => self.console.echo(&format!(
                        "\t- Deleting ECR image {image_tag} in repository {repository}"
                    )),
                }
                Ok(())
            }
            Err(e) => {
                let msg = client_error("BatchDeleteImage", &e);
                if msg.contains("RepositoryNotFoundException") {
                    Ok(())
                } else {
                    Err(DeployError::DeleteArtifactFailed {
                        resource_id: resource_id.into(),
                        property_name: property_name.into(),
                        ex: msg,
                    })
                }
            }
        }
    }

    /// `delete_ecr_repository(physical_id)`.
    pub async fn delete_ecr_repository(&self, physical_id: &str) -> Result<()> {
        self.console
            .echo(&format!("\t- Deleting ECR repository {physical_id}"));
        match self.ecr()?.delete_repository(physical_id).await {
            Ok(()) => Ok(()),
            Err(e) if error_code(&e) == Some("RepositoryNotFoundException") => Ok(()),
            Err(e) => Err(DeployError::Aws(client_error("DeleteRepository", &e))),
        }
    }
}

/// `ECRUploader.parse_image_url`: `(repository, tag)`, tag defaulting to `latest`.
pub fn parse_image_url(image_uri: &str) -> (String, String) {
    let repo_tag = image_uri
        .split_once('/')
        .map(|(_, r)| r)
        .unwrap_or(image_uri);
    let mut parts = repo_tag.split(':');
    let repo = parts.next().unwrap_or("").to_string();
    let tag = parts.next().unwrap_or("latest").to_string();
    (repo, tag)
}

fn base64_decode(s: &str) -> Option<String> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0;
    for c in s.bytes().filter(|c| *c != b'=') {
        let v = T.iter().position(|t| *t == c)? as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    String::from_utf8(out).ok()
}

// ---------------------------------------------------------------------------------------
// Code signing.

/// `--signing-profiles` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigningProfile {
    pub profile_name: String,
    pub profile_owner: Option<String>,
}

/// AWS Signer calls `CodeSigner` makes. Returns the signed object's key.
pub trait SignerApi: Send + Sync {
    fn sign<'a>(
        &'a self,
        profile: &'a SigningProfile,
        bucket: &'a str,
        key: &'a str,
        version: &'a str,
        target_prefix: &'a str,
    ) -> BoxFuture<'a, std::result::Result<String, String>>;
}

/// `CodeSigner`.
#[derive(Clone, Default)]
pub struct CodeSigner {
    pub signing_profiles: BTreeMap<String, SigningProfile>,
    pub signer: Option<Arc<dyn SignerApi>>,
}

impl CodeSigner {
    pub fn should_sign_package(&self, resource_id: &str) -> bool {
        self.signing_profiles.contains_key(resource_id)
    }

    /// `sign_package(resource_id, s3_url, s3_version)`.
    pub async fn sign_package(
        &self,
        resource_id: &str,
        s3_url: &str,
        s3_version: &str,
    ) -> Result<String> {
        let profile = &self.signing_profiles[resource_id];
        let loc = parse_s3_url(s3_url, false).ok_or_else(|| {
            DeployError::User(format!(
                "URL given to the parse method is not a valid S3 url {s3_url}"
            ))
        })?;
        let prefix = format!(
            "{}/signed_",
            loc.key.rsplit_once('/').map(|(p, _)| p).unwrap_or(&loc.key)
        );
        let signer = self.signer.as_ref().ok_or_else(|| {
            DeployError::CodeSigningInitiation("Initiating job signing job has failed".into())
        })?;
        let key = signer
            .sign(profile, &loc.bucket, &loc.key, s3_version, &prefix)
            .await
            .map_err(|e| DeployError::User(format!("Failed to sign package: {e}")))?;
        Ok(format!("s3://{}/{key}", loc.bucket))
    }
}

/// Bundles what the exporters upload with (`samcli/lib/package/uploaders.py`).
#[derive(Clone)]
pub struct Uploaders {
    pub s3: S3Uploader,
    pub ecr: EcrUploader,
}

#[cfg(test)]
mod tests {
    use super::*;
    use sam_common::aws::s3::{InMemoryS3, S3Call};

    fn uploader(s3: Arc<InMemoryS3>) -> S3Uploader {
        S3Uploader::new(
            s3,
            Some("bucket".into()),
            Some("prefix".into()),
            Console::capture([]),
        )
    }

    // tests/unit/lib/package/test_s3_uploader.py
    #[tokio::test]
    async fn upload_skips_existing_unless_forced() {
        let s3 = Arc::new(InMemoryS3::new("us-east-1").with_bucket("bucket"));
        s3.insert("bucket", "prefix/key", b"x");
        let mut u = uploader(s3.clone());
        let url = u.upload_bytes(b"y".to_vec(), "key").await.unwrap();
        assert_eq!(url, "s3://bucket/prefix/key");
        assert!(!s3.calls().iter().any(|c| matches!(c, S3Call::Put(_))));
        u.force_upload = true;
        u.kms_key_id = Some("kms".into());
        u.upload_bytes(b"y".to_vec(), "key").await.unwrap();
        let put = s3.calls().into_iter().find_map(|c| match c {
            S3Call::Put(p) => Some(p),
            _ => None,
        });
        let put = put.unwrap();
        assert_eq!(put.server_side_encryption, "aws:kms");
        assert_eq!(put.sse_kms_key_id.as_deref(), Some("kms"));
    }

    #[tokio::test]
    async fn upload_errors() {
        let s3 = Arc::new(InMemoryS3::new("us-east-1"));
        let u = uploader(s3.clone());
        assert_eq!(
            u.upload_bytes(vec![], "k").await,
            Err(DeployError::NoSuchBucket)
        );
        let mut u = uploader(s3);
        u.bucket_name = None;
        assert_eq!(
            u.upload_bytes(vec![], "k").await,
            Err(DeployError::BucketNotSpecified)
        );
    }

    #[tokio::test]
    async fn path_style_url_and_delete_prefix() {
        let s3 = Arc::new(InMemoryS3::new("us-west-2").with_bucket("bucket"));
        s3.insert("bucket", "prefix/a", b"1");
        s3.insert("bucket", "prefix/b", b"2");
        s3.insert("bucket", "prefixother/c", b"3");
        let u = uploader(s3.clone());
        assert_eq!(
            u.to_path_style_s3_url("k", Some("v1")),
            "https://s3.us-west-2.amazonaws.com/bucket/k?versionId=v1"
        );
        u.delete_prefix_artifacts().await.unwrap();
        assert_eq!(s3.keys("bucket"), ["prefixother/c"]);
        assert!(!u.delete_artifact("missing", false).await.unwrap());
    }

    // tests/unit/lib/package/test_ecr_uploader.py / test_image_utils.py
    #[test]
    fn image_names() {
        assert_eq!(
            tag_translation("helloworld:v1", "sha256:1234567890abcdef", "latest"),
            "helloworld-1234567890ab-v1"
        );
        assert_eq!(
            tag_translation("helloworld", "sha256:abc", "latest"),
            "helloworld-abc-latest"
        );
        assert_eq!(
            parse_image_url("123456789012.dkr.ecr.us-east-1.amazonaws.com/repo:tag"),
            ("repo".to_string(), "tag".to_string())
        );
        assert_eq!(
            parse_image_url("repo"),
            ("repo".to_string(), "latest".to_string())
        );
        assert_eq!(
            base64_decode("QVdTOnBhc3N3b3Jk").as_deref(),
            Some("AWS:password")
        );
    }
}
