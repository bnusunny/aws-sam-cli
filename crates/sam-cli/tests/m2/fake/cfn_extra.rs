//! CloudFormation read calls the r7 commands (`list`, `logs`, `traces`, `remote`, `sync`)
//! make on an existing stack: its resources come from the stored template's top-level
//! `Resources`. A physical id is `<LogicalId>-physical` (as in the stack events) unless
//! case.json `seed.cloudformation.physical.<LogicalId>` names one; `null` there leaves the
//! resource without a `PhysicalResourceId` (one still being created).
//!
//! As in CloudFormation, a resource whose `Condition` is false under the stack's parameters
//! does not exist, an `AWS::IAM::OIDCProvider`'s physical id is its ARN (from its `Url`;
//! `sam pipeline bootstrap` reads the stage stack's `OidcProvider` that way) and an
//! `AWS::ECR::Repository`'s is its `RepositoryName` (the `--resolve-image-repos` companion stack).

use super::*;

pub(super) fn handles(action: &str) -> bool {
    matches!(
        action,
        "ListStackResources" | "DescribeStackResources" | "DescribeStackResource"
    )
}

fn physical(st: &State, stack: &Stack, lid: &str) -> Option<String> {
    let seeded = st
        .ext
        .get("cloudformation")
        .and_then(|c| c["physical"].as_object())
        .and_then(|m| m.get(lid));
    match seeded {
        Some(Value::Null) => None,
        Some(v) => Some(v.as_str().unwrap_or_default().to_owned()),
        None => Some(stack.default_physical(lid)),
    }
}

/// A stored stack's template, evaluated under its parameters.
struct Stack<'a> {
    name: &'a str,
    doc: Value,
    parameters: &'a [(String, String)],
}

impl Stack<'_> {
    fn eval(&self) -> Evaluator<'_> {
        Evaluator {
            doc: &self.doc,
            stack: self.name,
            parameters: self.parameters,
        }
    }

    /// Top-level `(logical id, type)` of the resources that exist (`Condition` true or none).
    fn resources(&self) -> Vec<(String, String)> {
        let ev = self.eval();
        self.doc
            .get("Resources")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter(|(_, v)| {
                v.get("Condition")
                    .and_then(Value::as_str)
                    .is_none_or(|c| ev.condition(c))
            })
            .map(|(k, v)| {
                let ty = v.get("Type").and_then(Value::as_str).unwrap_or("");
                (k.clone(), ty.to_owned())
            })
            .collect()
    }

    fn default_physical(&self, lid: &str) -> String {
        let res = &self.doc["Resources"][lid];
        // An ECR repository's physical id is its `RepositoryName` (the companion stack).
        if res["Type"] == "AWS::ECR::Repository" && !res["Properties"]["RepositoryName"].is_null() {
            return self.eval().value(&res["Properties"]["RepositoryName"]);
        }
        if res["Type"] == "AWS::IAM::OIDCProvider" {
            let url = self.eval().value(&res["Properties"]["Url"]);
            return format!(
                "arn:aws:iam::{ACCOUNT}:oidc-provider/{}",
                url.trim_start_matches("https://")
            );
        }
        format!("{lid}-physical")
    }
}

pub(super) fn handle(
    action: &str,
    form: &[(String, String)],
    name: &str,
    st: &mut State,
) -> Response {
    let Some(stack) = st.stacks.get(name) else {
        return cfn_err(
            "ValidationError",
            &format!("Stack with id {name} does not exist"),
        );
    };
    let doc = sam_template::yaml::load_template(&stack.template, sam_template::yaml::LoadMode::Cli)
        .unwrap_or(Value::Null);
    let view = Stack {
        name,
        doc,
        parameters: &stack.parameters,
    };
    let resources = view.resources();
    let wanted = get(form, "LogicalResourceId");
    let row = |lid: &str, ty: &str, tag: &str| {
        format!(
            "<{tag}><StackName>{name}</StackName><StackId>{}</StackId><LogicalResourceId>{}</LogicalResourceId>{}<ResourceType>{}</ResourceType><LastUpdatedTimestamp>2024-05-06T07:08:09.000Z</LastUpdatedTimestamp><Timestamp>2024-05-06T07:08:09.000Z</Timestamp><ResourceStatus>CREATE_COMPLETE</ResourceStatus><DriftInformation><StackResourceDriftStatus>NOT_CHECKED</StackResourceDriftStatus></DriftInformation></{tag}>",
            stack.id,
            xml_escape(lid),
            physical(st, &view, lid)
                .map(|p| format!("<PhysicalResourceId>{}</PhysicalResourceId>", xml_escape(&p)))
                .unwrap_or_default(),
            xml_escape(ty)
        )
    };
    match action {
        "ListStackResources" => {
            // `seed.cloudformation.page_size`: pages of that many resources, `NextToken` =
            // the next index.
            let size = st
                .ext
                .get("cloudformation")
                .and_then(|c| c["page_size"].as_u64())
                .filter(|n| *n > 0)
                .map_or(resources.len(), |n| n as usize);
            let from = get(form, "NextToken")
                .and_then(|t| t.parse::<usize>().ok())
                .unwrap_or(0)
                .min(resources.len());
            let to = (from + size).min(resources.len());
            let mut x = String::from("<StackResourceSummaries>");
            for (lid, ty) in &resources[from..to] {
                x.push_str(&row(lid, ty, "member"));
            }
            x.push_str("</StackResourceSummaries>");
            if to < resources.len() {
                x.push_str(&format!("<NextToken>{to}</NextToken>"));
            }
            cfn_ok(action, &x)
        }
        "DescribeStackResources" => {
            let mut x = String::from("<StackResources>");
            for (lid, ty) in resources
                .iter()
                .filter(|(l, _)| wanted.is_none_or(|w| w == l))
            {
                x.push_str(&row(lid, ty, "member"));
            }
            x.push_str("</StackResources>");
            cfn_ok(action, &x)
        }
        _ => match resources.iter().find(|(l, _)| Some(l.as_str()) == wanted) {
            Some((lid, ty)) => cfn_ok(action, &row(lid, ty, "StackResourceDetail")),
            None => cfn_err(
                "ValidationError",
                &format!(
                    "Resource {} does not exist for stack {name}",
                    wanted.unwrap_or("")
                ),
            ),
        },
    }
}
