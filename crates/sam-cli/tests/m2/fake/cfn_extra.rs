//! CloudFormation read calls the r7 commands (`list`, `logs`, `traces`, `remote`, `sync`)
//! make on an existing stack: its resources come from the stored template's top-level
//! `Resources`. A physical id is `<LogicalId>-physical` (as in the stack events) unless
//! case.json `seed.cloudformation.physical.<LogicalId>` names one.

use super::*;

pub(super) fn handles(action: &str) -> bool {
    matches!(
        action,
        "ListStackResources" | "DescribeStackResources" | "DescribeStackResource"
    )
}

fn physical(st: &State, lid: &str) -> String {
    st.ext
        .get("cloudformation")
        .and_then(|c| c["physical"][lid].as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{lid}-physical"))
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
    let resources = template_resources(&stack.template);
    let wanted = get(form, "LogicalResourceId");
    let row = |lid: &str, ty: &str, tag: &str| {
        format!(
            "<{tag}><StackName>{name}</StackName><StackId>{}</StackId><LogicalResourceId>{}</LogicalResourceId><PhysicalResourceId>{}</PhysicalResourceId><ResourceType>{}</ResourceType><LastUpdatedTimestamp>2024-05-06T07:08:09.000Z</LastUpdatedTimestamp><Timestamp>2024-05-06T07:08:09.000Z</Timestamp><ResourceStatus>CREATE_COMPLETE</ResourceStatus><DriftInformation><StackResourceDriftStatus>NOT_CHECKED</StackResourceDriftStatus></DriftInformation></{tag}>",
            stack.id,
            xml_escape(lid),
            xml_escape(&physical(st, lid)),
            xml_escape(ty)
        )
    };
    match action {
        "ListStackResources" => {
            let mut x = String::from("<StackResourceSummaries>");
            for (lid, ty) in &resources {
                x.push_str(&row(lid, ty, "member"));
            }
            x.push_str("</StackResourceSummaries>");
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
