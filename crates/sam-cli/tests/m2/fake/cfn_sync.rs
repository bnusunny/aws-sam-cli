//! CloudFormation calls `sam sync`'s infra sync makes (`Deployer.sync`: direct stack
//! operations, no change sets): `CreateStack`, `UpdateStack` and `GetTemplateSummary`.
//!
//! `CreateStack` / `UpdateStack` complete the stack at once, as `ExecuteChangeSet` does in
//! `fake_aws.rs`: one `*_IN_PROGRESS` / `*_COMPLETE` event pair per top-level resource,
//! bracketed by the stack's own events, and outputs from the template. `UpdateStack` with
//! the same template, parameters and tags is the service's "No updates are to be
//! performed." `ValidationError`.

use super::*;

pub(super) fn handles(action: &str) -> bool {
    matches!(action, "CreateStack" | "UpdateStack" | "GetTemplateSummary")
}

fn template_of(form: &[(String, String)], st: &State) -> Result<String, Response> {
    match (get(form, "TemplateBody"), get(form, "TemplateURL")) {
        (Some(b), _) => Ok(b.to_owned()),
        (None, Some(url)) => st
            .objects
            .iter()
            .find(|((b, k), _)| url.contains(b.as_str()) && url.ends_with(k.as_str()))
            .map(|(_, v)| String::from_utf8_lossy(v).into_owned())
            .ok_or_else(|| {
                cfn_err(
                    "ValidationError",
                    "TemplateURL must reference a valid S3 object to which you have access.",
                )
            }),
        _ => Err(cfn_err(
            "ValidationError",
            "Either Template URL or Template Body must be specified.",
        )),
    }
}

/// `Prefix.member.N.{k,v}` pairs by index (a `UsePreviousValue` parameter has no value: it
/// keeps the stack's current one, `""` when there is none).
fn pairs(form: &[(String, String)], prefix: &str, k: &str, v: &str) -> Vec<(String, String)> {
    (1..)
        .map_while(|i| {
            let key = get(form, &format!("{prefix}.member.{i}.{k}"))?;
            let val = get(form, &format!("{prefix}.member.{i}.{v}")).unwrap_or("");
            Some((key.to_owned(), val.to_owned()))
        })
        .collect()
}

/// `(key, default)` of the template's `Parameters`.
fn template_parameters(body: &str) -> Vec<(String, Option<String>)> {
    let Ok(doc) = sam_template::yaml::load_template(body, sam_template::yaml::LoadMode::Cli) else {
        return Vec::new();
    };
    doc.get("Parameters")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(k, v)| {
            let d = v.get("Default").map(|d| match d {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            });
            (k.clone(), d)
        })
        .collect()
}

pub(super) fn handle(
    action: &str,
    form: &[(String, String)],
    name: &str,
    st: &mut State,
) -> Response {
    match action {
        "GetTemplateSummary" => {
            let body = if get(form, "TemplateBody").is_some() || get(form, "TemplateURL").is_some()
            {
                match template_of(form, st) {
                    Ok(b) => b,
                    Err(r) => return r,
                }
            } else {
                // A stack seeded through case.json `stacks` has no history; a real one has
                // at least its creation event (`Deployer.sync` reads the latest one next).
                if st.stacks.get(name).is_some_and(|s| s.events.is_empty()) {
                    let time = st.tick();
                    if let Some(s) = st.stacks.get_mut(name) {
                        s.events.push(Event {
                            id: "event-0".into(),
                            logical_id: name.to_owned(),
                            ty: "AWS::CloudFormation::Stack".into(),
                            status: s.status.clone(),
                            time,
                        });
                    }
                }
                match st.stacks.get(name) {
                    Some(s) => s.template.clone(),
                    None => {
                        return cfn_err(
                            "ValidationError",
                            &format!("Stack with id {name} does not exist"),
                        )
                    }
                }
            };
            let mut x = String::from("<Parameters>");
            for (k, d) in template_parameters(&body) {
                x.push_str(&format!(
                    "<member><ParameterKey>{}</ParameterKey><ParameterType>String</ParameterType><NoEcho>false</NoEcho>{}</member>",
                    xml_escape(&k),
                    d.map(|d| format!("<DefaultValue>{}</DefaultValue>", xml_escape(&d)))
                        .unwrap_or_default()
                ));
            }
            x.push_str("</Parameters><Version>2010-09-09</Version>");
            cfn_ok(action, &x)
        }
        _ => {
            let create = action == "CreateStack";
            let template = match template_of(form, st) {
                Ok(t) => t,
                Err(r) => return r,
            };
            let parameters = pairs(form, "Parameters", "ParameterKey", "ParameterValue");
            let tags = pairs(form, "Tags", "Key", "Value");
            match (create, st.stacks.get(name)) {
                (true, Some(s)) if s.status != "REVIEW_IN_PROGRESS" => {
                    return cfn_err(
                        "AlreadyExistsException",
                        &format!("Stack [{name}] already exists"),
                    )
                }
                (false, None) => {
                    return cfn_err("ValidationError", &format!("Stack [{name}] does not exist"))
                }
                (false, Some(s))
                    if s.template == template && s.parameters == parameters && s.tags == tags =>
                {
                    return cfn_err("ValidationError", "No updates are to be performed.")
                }
                _ => {}
            }
            let (progress, done) = if create {
                ("CREATE_IN_PROGRESS", "CREATE_COMPLETE")
            } else {
                ("UPDATE_IN_PROGRESS", "UPDATE_COMPLETE")
            };
            let mut events = st
                .stacks
                .get_mut(name)
                .map(|s| std::mem::take(&mut s.events))
                .unwrap_or_default();
            let mut n = events.len();
            let mut ev = |st: &mut State, lid: &str, ty: &str, status: &str| {
                n += 1;
                Event {
                    id: format!("event-{n}"),
                    logical_id: lid.into(),
                    ty: ty.into(),
                    status: status.into(),
                    time: st.tick(),
                }
            };
            events.push(ev(st, name, "AWS::CloudFormation::Stack", progress));
            for (lid, ty) in template_resources(&template) {
                events.push(ev(st, &lid, &ty, progress));
                events.push(ev(st, &lid, &ty, done));
            }
            events.push(ev(st, name, "AWS::CloudFormation::Stack", done));
            let outputs = template_outputs(&template, name, &parameters);
            let stack = st.stacks.entry(name.to_owned()).or_default();
            stack.id = stack_arn(name);
            stack.status = done.into();
            stack.template = template;
            stack.parameters = parameters;
            stack.tags = tags;
            stack.outputs = outputs;
            stack.events = events;
            cfn_ok(action, &format!("<StackId>{}</StackId>", stack_arn(name)))
        }
    }
}
