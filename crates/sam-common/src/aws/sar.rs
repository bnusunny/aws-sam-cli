//! Serverless Application Repository calls made by `ServerlessAppPlugin`
//! (`AWS::Serverless::Application` with `{ApplicationId, SemanticVersion}`).
//!
//! Arguments are the raw template values (`serde_json::Value`): upstream passes them
//! through unsanitized to its service-call wrapper, and the test mock reacts to a
//! non-string `ApplicationId` (`1`).

use std::sync::Mutex;

use serde_json::{json, Map, Value};

/// A failed SAR call. `Client` codes `AccessDeniedException` / `NotFoundException` are
/// turned into `InvalidResourceException(logical_id, message)` by the plugin;
/// `TooManyRequestsException` makes it back off.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SarError {
    #[error("{code}: {message}")]
    Client { code: String, message: String },
}

/// Responses are the service's JSON shape (`TemplateId`, `TemplateUrl`, `Status`, ...).
pub trait ServerlessRepo: Send + Sync {
    fn get_application(
        &self,
        application_id: &Value,
        semantic_version: &Value,
    ) -> Result<Map<String, Value>, SarError>;
    fn create_cloud_formation_template(
        &self,
        application_id: &Value,
        semantic_version: &Value,
    ) -> Result<Map<String, Value>, SarError>;
    fn get_cloud_formation_template(
        &self,
        application_id: &Value,
        template_id: &Value,
    ) -> Result<Map<String, Value>, SarError>;

    /// How long the plugin sleeps between status polls and how long it waits in total
    /// (upstream `SLEEP_TIME_SECONDS = 2`, `TEMPLATE_WAIT_TIMEOUT_SECONDS = 105`).
    fn poll_budget(&self) -> PollBudget {
        PollBudget::default()
    }

    /// Upstream's `wait_for_template_active_status` plugin flag: whether the plugin polls
    /// PREPARING templates until ACTIVE after the transform. Off in upstream's translator.
    fn wait_for_template_active_status(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollBudget {
    pub sleep_seconds: u64,
    pub timeout_seconds: u64,
}

impl Default for PollBudget {
    fn default() -> Self {
        PollBudget {
            sleep_seconds: 2,
            timeout_seconds: 105,
        }
    }
}

/// Port of `mock_sar_service_call` from `tests/translator/test_translator.py`:
///
/// * `no-access`, `non-existent`, `invalid-semver` -> `Cannot access application: <id>.`
/// * the integer `1` -> `Type of property 'ApplicationId' is invalid.`
/// * `preparing` -> `PREPARING` on the first call, then `ACTIVE`; sets the poll budget to
///   (0 s, 2 s) as the mock does to the plugin
/// * `preparing-never-ready` -> always `PREPARING`, budget (0 s, 0 s)
/// * `expired` -> `EXPIRED`
/// * anything else -> `ACTIVE` with `TemplateUrl`
///   `https://awsserverlessrepo-changesets-xxx.s3.amazonaws.com/signed-url`
///
/// All three operations answer the same way, like the mock (it replaces the shared call
/// wrapper and keys only on the application ID).
#[derive(Debug)]
pub struct FixtureServerlessRepo {
    state: Mutex<FixtureState>,
}

#[derive(Debug)]
struct FixtureState {
    // Upstream mutates the plugin's `_wait_for_template_active_status` (starts `True` = 1).
    preparing_calls: u32,
    budget: PollBudget,
    // The mock also turns the plugin's wait flag on for the two PREPARING ids.
    wait: bool,
}

impl Default for FixtureServerlessRepo {
    fn default() -> Self {
        FixtureServerlessRepo {
            state: Mutex::new(FixtureState {
                preparing_calls: 1,
                budget: PollBudget::default(),
                wait: false,
            }),
        }
    }
}

impl FixtureServerlessRepo {
    pub fn new() -> Self {
        Self::default()
    }

    fn respond(&self, application_id: &Value) -> Result<Map<String, Value>, SarError> {
        let denied = |message: String| SarError::Client {
            code: "AccessDeniedException".into(),
            message,
        };
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = application_id.as_str();
        let mut status = "ACTIVE";
        match id {
            Some(s @ ("no-access" | "non-existent" | "invalid-semver")) => {
                return Err(denied(format!("Cannot access application: {s}.")))
            }
            _ if application_id == &json!(1) => {
                return Err(denied(
                    "Type of property 'ApplicationId' is invalid.".into(),
                ))
            }
            Some("preparing") if state.preparing_calls < 2 => {
                state.preparing_calls += 1;
                state.wait = true;
                state.budget = PollBudget {
                    sleep_seconds: 0,
                    timeout_seconds: 2,
                };
                status = "PREPARING";
            }
            Some("preparing-never-ready") => {
                state.wait = true;
                state.budget = PollBudget {
                    sleep_seconds: 0,
                    timeout_seconds: 0,
                };
                status = "PREPARING";
            }
            Some("expired") => status = "EXPIRED",
            _ => {}
        }
        let Value::Object(m) = json!({
            "ApplicationId": application_id,
            "CreationTime": "x",
            "ExpirationTime": "x",
            "SemanticVersion": "1.1.1",
            "Status": status,
            "TemplateId": "id-xx-xx",
            "TemplateUrl": "https://awsserverlessrepo-changesets-xxx.s3.amazonaws.com/signed-url",
        }) else {
            unreachable!("json! object literal")
        };
        Ok(m)
    }
}

impl ServerlessRepo for FixtureServerlessRepo {
    fn get_application(&self, id: &Value, _semver: &Value) -> Result<Map<String, Value>, SarError> {
        self.respond(id)
    }
    fn create_cloud_formation_template(
        &self,
        id: &Value,
        _semver: &Value,
    ) -> Result<Map<String, Value>, SarError> {
        self.respond(id)
    }
    fn get_cloud_formation_template(
        &self,
        id: &Value,
        _template_id: &Value,
    ) -> Result<Map<String, Value>, SarError> {
        self.respond(id)
    }
    fn poll_budget(&self) -> PollBudget {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).budget
    }
    fn wait_for_template_active_status(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).wait
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirrors_upstream_mock() {
        let sar = FixtureServerlessRepo::new();
        let v = json!("1.0.0");
        let ok = sar
            .create_cloud_formation_template(&json!("app"), &v)
            .unwrap();
        assert_eq!(ok["Status"], "ACTIVE");
        assert_eq!(ok["TemplateId"], "id-xx-xx");
        assert_eq!(
            sar.get_application(&json!("no-access"), &v),
            Err(SarError::Client {
                code: "AccessDeniedException".into(),
                message: "Cannot access application: no-access.".into()
            })
        );
        assert!(matches!(
            sar.get_application(&json!(1), &v),
            Err(SarError::Client { message, .. }) if message == "Type of property 'ApplicationId' is invalid."
        ));
        let p = json!("preparing");
        assert_eq!(
            sar.create_cloud_formation_template(&p, &v).unwrap()["Status"],
            "PREPARING"
        );
        assert_eq!(
            sar.poll_budget(),
            PollBudget {
                sleep_seconds: 0,
                timeout_seconds: 2
            }
        );
        assert_eq!(
            sar.get_cloud_formation_template(&p, &v).unwrap()["Status"],
            "ACTIVE"
        );
        assert_eq!(
            sar.get_cloud_formation_template(&json!("expired"), &v)
                .unwrap()["Status"],
            "EXPIRED"
        );
        sar.get_application(&json!("preparing-never-ready"), &v)
            .unwrap();
        assert_eq!(sar.poll_budget().timeout_seconds, 0);
    }
}
