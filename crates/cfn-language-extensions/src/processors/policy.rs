//! `processors/resource_policy.py`, `deletion_policy.py`, `update_replace_policy.py`:
//! resolve `DeletionPolicy` / `UpdateReplacePolicy` given as a parameter `Ref`.

use serde_json::Value;

use crate::error::{messages, Error, Result};
use crate::models::TemplateProcessingContext;
use crate::pipeline::TemplateProcessor;
use crate::pyval::check_hashable;

/// `ResourcePolicyProcessor` for one policy attribute.
#[derive(Debug, Clone, Copy)]
pub struct ResourcePolicyProcessor {
    pub policy_name: &'static str,
}

/// `DeletionPolicyProcessor`.
pub const DELETION_POLICY: ResourcePolicyProcessor = ResourcePolicyProcessor {
    policy_name: "DeletionPolicy",
};

/// `UpdateReplacePolicyProcessor`.
pub const UPDATE_REPLACE_POLICY: ResourcePolicyProcessor = ResourcePolicyProcessor {
    policy_name: "UpdateReplacePolicy",
};

impl TemplateProcessor for ResourcePolicyProcessor {
    fn process_template(&self, ctx: &mut TemplateProcessingContext) -> Result<()> {
        let Some(Value::Object(resources)) = ctx.fragment.get("Resources") else {
            return Ok(());
        };
        let mut updates = Vec::new();
        for (id, r) in resources {
            let Some(policy) = r.as_object().and_then(|o| o.get(self.policy_name)) else {
                continue;
            };
            if policy.is_null() {
                continue;
            }
            updates.push((id.clone(), self.resolve(id, policy, ctx)?));
        }
        if let Some(Value::Object(resources)) = ctx.fragment.get_mut("Resources") {
            for (id, v) in updates {
                if let Some(Value::Object(r)) = resources.get_mut(&id) {
                    r.insert(self.policy_name.into(), Value::String(v));
                }
            }
        }
        Ok(())
    }
}

impl ResourcePolicyProcessor {
    fn unresolved(&self, id: &str) -> Error {
        Error::invalid(messages::unresolved_policy(self.policy_name, id))
    }

    /// `_resolve_and_validate_policy`.
    fn resolve(&self, id: &str, policy: &Value, ctx: &TemplateProcessingContext) -> Result<String> {
        match policy {
            Value::String(s) => Ok(s.clone()),
            Value::Array(_) => Err(Error::invalid(messages::invalid_policy_string(
                self.policy_name,
            ))),
            Value::Object(o) => {
                let Some(target) = o.get("Ref") else {
                    return Err(self.unresolved(id));
                };
                check_hashable(target)?;
                let Value::String(target) = target else {
                    // A non-string key is in neither the pseudo set nor the parameter maps.
                    return Err(self.unresolved(id));
                };
                if target == "AWS::NoValue" {
                    return Err(Error::invalid(messages::not_supported_for_policies(target)));
                }
                let value = match ctx.parameter_values.get(target.as_str()) {
                    Some(v) => Some(v),
                    None => ctx.template_parameter_default(target),
                };
                match value {
                    Some(Value::String(s)) => Ok(s.clone()),
                    _ => Err(self.unresolved(id)),
                }
            }
            _ => Err(self.unresolved(id)),
        }
    }
}
