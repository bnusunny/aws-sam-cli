//! The ECR calls `sam package`/`sam deploy` (login before a push) and `sam delete`
//! (image and repository cleanup) make (upstream `samcli/lib/package/ecr_uploader.py`),
//! as a trait with an in-memory fake. Pushing the image itself is Docker's job and is
//! not here.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use super::s3::BoxFuture;
use super::AwsError;

/// `GetAuthorizationToken().authorizationData[0]`. Holds a registry credential, so
/// `Debug` redacts it and there is no `Serialize`.
#[derive(Clone, PartialEq, Eq)]
pub struct AuthorizationData {
    /// base64 of `AWS:<password>`.
    pub authorization_token: String,
    pub proxy_endpoint: String,
}

impl std::fmt::Debug for AuthorizationData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorizationData")
            .field("authorization_token", &"<redacted>")
            .field("proxy_endpoint", &self.proxy_endpoint)
            .finish()
    }
}

/// One `BatchDeleteImage` failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageFailure {
    pub failure_code: String,
    pub failure_reason: String,
}

pub trait EcrApi: Send + Sync {
    fn get_authorization_token(&self) -> BoxFuture<'_, Result<AuthorizationData, AwsError>>;
    /// `BatchDeleteImage` of one tag; returns the `failures` list.
    fn batch_delete_image<'a>(
        &'a self,
        repository: &'a str,
        image_tag: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ImageFailure>, AwsError>>;
    /// `DeleteRepository(force=True)`; a missing repository is `RepositoryNotFoundException`.
    fn delete_repository<'a>(&'a self, repository: &'a str) -> BoxFuture<'a, Result<(), AwsError>>;
}

/// Repositories with their tags, and the call log.
#[derive(Debug, Default)]
pub struct InMemoryEcr {
    state: Mutex<EcrState>,
}

#[derive(Debug, Default)]
struct EcrState {
    repos: BTreeMap<String, BTreeSet<String>>,
    calls: Vec<String>,
}

impl InMemoryEcr {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_image(self, repository: &str, tag: &str) -> Self {
        self.lock()
            .repos
            .entry(repository.to_string())
            .or_default()
            .insert(tag.to_string());
        self
    }

    pub fn calls(&self) -> Vec<String> {
        self.lock().calls.clone()
    }

    pub fn repositories(&self) -> Vec<String> {
        self.lock().repos.keys().cloned().collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, EcrState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn repo_not_found(repository: &str) -> AwsError {
    AwsError::Service {
        code: "RepositoryNotFoundException".into(),
        message: format!(
            "The repository with name '{repository}' does not exist in the registry with id '123456789012'"
        ),
    }
}

impl EcrApi for InMemoryEcr {
    fn get_authorization_token(&self) -> BoxFuture<'_, Result<AuthorizationData, AwsError>> {
        Box::pin(async move {
            self.lock().calls.push("GetAuthorizationToken".into());
            Ok(AuthorizationData {
                // base64("AWS:password")
                authorization_token: "QVdTOnBhc3N3b3Jk".into(),
                proxy_endpoint: "https://123456789012.dkr.ecr.us-east-1.amazonaws.com".into(),
            })
        })
    }

    fn batch_delete_image<'a>(
        &'a self,
        repository: &'a str,
        image_tag: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ImageFailure>, AwsError>> {
        Box::pin(async move {
            let mut st = self.lock();
            st.calls
                .push(format!("BatchDeleteImage {repository}:{image_tag}"));
            let Some(tags) = st.repos.get_mut(repository) else {
                return Err(repo_not_found(repository));
            };
            if tags.remove(image_tag) {
                Ok(Vec::new())
            } else {
                Ok(vec![ImageFailure {
                    failure_code: "ImageNotFound".into(),
                    failure_reason: "Requested image not found".into(),
                }])
            }
        })
    }

    fn delete_repository<'a>(&'a self, repository: &'a str) -> BoxFuture<'a, Result<(), AwsError>> {
        Box::pin(async move {
            let mut st = self.lock();
            st.calls.push(format!("DeleteRepository {repository}"));
            st.repos
                .remove(repository)
                .map(|_| ())
                .ok_or_else(|| repo_not_found(repository))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // F10: one stray `{:?}` must not print a registry credential.
    #[test]
    fn authorization_data_debug_redacts_the_token() {
        let a = AuthorizationData {
            authorization_token: "QVdTOnBhc3N3b3Jk".into(),
            proxy_endpoint: "https://123456789012.dkr.ecr.us-east-1.amazonaws.com".into(),
        };
        let s = format!("{a:?} {a:#?}");
        assert!(!s.contains("QVdTOnBhc3N3b3Jk"), "{s}");
        assert!(s.contains("<redacted>") && s.contains("dkr.ecr"), "{s}");
    }
}
