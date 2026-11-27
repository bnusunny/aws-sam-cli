//! `sam init --tracing / --application-insights / --structured-logging`: upstream
//! `samcli/lib/init/template_modifiers/*.py`, run by `generate_project` (in that order,
//! each a separate load -> modify -> dump of `<output_dir>/<name>/template.yaml`).
//!
//! Every modifier round-trips the whole template through ruamel.yaml, which reformats it
//! (comments re-attached, quotes dropped, long lines folded, ...); [`super::ruamel`]
//! reproduces that byte for byte. After writing, `TemplateModifier.modify_template` parses
//! the file with PyYAML (`parse_yaml_file`); on a `ParserError` it logs a warning and calls
//! `_write(copy_of_original_template)`, whose argument every modifier ignores: the
//! modified template is dumped a second time, so the warning is the only effect.

use std::path::Path;

use super::ruamel::{self, Check, Data, Error};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Modifier {
    Tracing,
    ApplicationInsights,
    StructuredLogging,
}

const TRACING_COMMENT: &str = "# More info about Globals: https://github.com/awslabs/serverless-application-model/blob/master/docs/globals.rst\n";
const LOGGING_COMMENT: &str = "More info about Globals: https://github.com/awslabs/serverless-application-model/blob/master/docs/globals.rst\n";
const LOGGING_MESSAGE: &str = "You can add LoggingConfig parameters such as the Logformat, Log Group, and SystemLogLevel or ApplicationLogLevel. Learn more here https://docs.aws.amazon.com/serverless-application-model/latest/developerguide/sam-resource-function.html#sam-function-loggingconfig.\n";

impl Modifier {
    /// `_print_sanity_check_error` (the structured-logging message is not an f-string
    /// upstream, hence the literal `{self.DOC_LINK}`).
    pub fn sanity_warning(self) -> &'static str {
        match self {
            Modifier::Tracing => "Warning: Unable to add Tracing to the project. To learn more about Tracing visit https://docs.aws.amazon.com/serverless-application-model/latest/developerguide/sam-resource-function.html#sam-function-tracing",
            Modifier::ApplicationInsights => "Warning: Unable to add Application Insights monitoring to the application.\nTo learn more about Application Insights, visit https://docs.aws.amazon.com/AmazonCloudWatch/latest/monitoring/cloudwatch-application-insights.html",
            Modifier::StructuredLogging => "Warning: Unable to add LoggingConfig to the project. To learn more about LoggingConfig visit {self.DOC_LINK}",
        }
    }
}

fn py(msg: impl Into<String>) -> Error {
    Error::Python(msg.into())
}

fn s(v: &str) -> Data {
    Data::Str(v.to_owned())
}

/// A `CommentedSet` (`!!set`) is a `MutableSet`: no `.get`, no `[key]`.
fn is_set(m: &ruamel::MapRef) -> bool {
    m.borrow().kind == ruamel::MapKind::Set
}

/// `CommentedMap.get(key)` / `dict.get(key)` on a value (or the root) that must be a mapping.
fn map_of(d: &Data) -> Result<ruamel::MapRef, Error> {
    match d {
        Data::Map(m) if !is_set(m) => Ok(m.clone()),
        other => Err(py(format!(
            "AttributeError: '{}' object has no attribute 'get'",
            other.kind_name()
        ))),
    }
}

/// `container[key] = value` where `container` came out of the template.
fn setitem(container: &Data, key: &str, value: Data) -> Result<(), Error> {
    match container {
        Data::Map(m) if !is_set(m) => {
            let mut m = m.borrow_mut();
            // CommentedMap.__setitem__ keeps a ScalarString subtype for a plain str
            let existing = m.get(key).map(|d| d.inner().clone());
            let value = match (existing.as_ref(), &value, m.plain) {
                (Some(Data::Block(b)), Data::Str(v), false) => {
                    Data::Block(std::rc::Rc::new(ruamel::BlockStr {
                        literal: b.literal,
                        value: v.clone(),
                        fold_pos: Vec::new(),
                        comment: None,
                    }))
                }
                _ => value,
            };
            m.insert(key, value);
            Ok(())
        }
        Data::Seq(_) => Err(py(
            "TypeError: list indices must be integers or slices, not str",
        )),
        other => Err(py(format!(
            "TypeError: '{}' object does not support item assignment",
            other.kind_name()
        ))),
    }
}

/// `CommentedBase.yaml_set_comment_before_after_key(key, before=..., indent=...)`.
fn set_comment_before_key(
    target: &Data,
    key: &str,
    before: &str,
    indent: i64,
) -> Result<(), Error> {
    let m = match target {
        Data::Map(m) if !m.borrow().plain => m.clone(),
        other => {
            return Err(py(format!(
                "AttributeError: '{}' object has no attribute 'yaml_set_comment_before_after_key'",
                other.kind_name()
            )))
        }
    };
    let mut before = before.to_owned();
    if before.chars().count() > 1 && before.ends_with('\n') {
        before.pop();
    }
    let ca = m.borrow_mut().ca_mut_ptr();
    let mut ca = ca.borrow_mut();
    let c = match ca.items.iter().find(|(k, _)| k.is_str(key)) {
        Some((_, c)) => c.clone(),
        None => {
            let c = ruamel::clist(vec![
                ruamel::Slot::None,
                ruamel::Slot::Toks(ruamel::toklist(Vec::new())),
                ruamel::Slot::None,
                ruamel::Slot::None,
            ]);
            ca.items.push((ruamel::Key::Str(key.to_owned()), c.clone()));
            c
        }
    };
    let list = match c.borrow()[1].clone() {
        ruamel::Slot::Toks(l) => l,
        ruamel::Slot::None => ruamel::toklist(Vec::new()),
        ruamel::Slot::Tok(_) => {
            return Err(py(
                "AttributeError: 'CommentToken' object has no attribute 'append'",
            ))
        }
    };
    c.borrow_mut()[1] = ruamel::Slot::Toks(list.clone());
    let token = |line: &str| {
        let v = if line.is_empty() {
            "\n".to_owned()
        } else {
            format!("# {line}\n")
        };
        ruamel::ct(v, 0, indent)
    };
    if before == "\n" {
        list.borrow_mut().push(token(""));
    } else {
        for line in before.split('\n') {
            list.borrow_mut().push(token(line));
        }
    }
    Ok(())
}

/// `CommentedMap(self.template)`: same items (merged ones become own keys), no
/// comments / format / tag / merge of the root.
fn rewrap(template: &Data) -> Result<Data, Error> {
    let m = map_of(template)?;
    let items = m.borrow().items.clone();
    let new = ruamel::CMap {
        items,
        ..ruamel::CMap::default()
    };
    Ok(Data::Map(std::rc::Rc::new(std::cell::RefCell::new(new))))
}

fn get(m: &ruamel::MapRef, key: &str) -> Option<Data> {
    m.borrow().get(key).cloned()
}

fn xray(template: Data) -> Result<Data, Error> {
    let root = map_of(&template)?;
    match get(&root, "Globals").filter(Data::truthy) {
        Some(globals) => {
            let g = map_of(&globals)?;
            if !get(&g, "Function").is_some_and(|f| f.truthy()) {
                setitem(&globals, "Function", Data::new_map(vec![], true))?;
            }
            let f = get(&g, "Function").expect("Function");
            setitem(&f, "Tracing", s("Active"))?;
            if !get(&g, "Api").is_some_and(|a| a.truthy()) {
                setitem(&globals, "Api", Data::new_map(vec![], true))?;
            }
            let a = get(&g, "Api").expect("Api");
            setitem(&a, "TracingEnabled", Data::Bool(true))?;
            Ok(template)
        }
        None => {
            let t = rewrap(&template)?;
            let section = Data::new_map(
                vec![
                    (
                        "Function",
                        Data::new_map(vec![("Tracing", s("Active"))], true),
                    ),
                    (
                        "Api",
                        Data::new_map(vec![("TracingEnabled", Data::Bool(true))], true),
                    ),
                ],
                false,
            );
            setitem(&t, "Globals", section)?;
            set_comment_before_key(&t, "Globals", TRACING_COMMENT, 0)?;
            Ok(t)
        }
    }
}

fn app_insights(template: Data) -> Result<Data, Error> {
    // `self.template[...]`: subscripting, not `.get`
    let root = match &template {
        Data::Map(m) if !is_set(m) => m.clone(),
        Data::Seq(_) => {
            return Err(py(
                "TypeError: list indices must be integers or slices, not str",
            ))
        }
        d if d.str_value().is_some() => {
            return Err(py("TypeError: string indices must be integers, not 'str'"))
        }
        other => {
            return Err(py(format!(
                "TypeError: '{}' object is not subscriptable",
                other.kind_name()
            )))
        }
    };
    let resources = get(&root, "Resources").ok_or_else(|| py("KeyError: 'Resources'"))?;
    let group = Data::new_map(
        vec![
            ("Type", s("AWS::ResourceGroups::Group")),
            (
                "Properties",
                Data::new_map(
                    vec![
                        (
                            "Name",
                            Data::new_map(
                                vec![("Fn::Sub", s("ApplicationInsights-SAM-${AWS::StackName}"))],
                                true,
                            ),
                        ),
                        (
                            "ResourceQuery",
                            Data::new_map(vec![("Type", s("CLOUDFORMATION_STACK_1_0"))], true),
                        ),
                    ],
                    true,
                ),
            ),
        ],
        false,
    );
    let app = Data::new_map(
        vec![
            ("Type", s("AWS::ApplicationInsights::Application")),
            (
                "Properties",
                Data::new_map(
                    vec![
                        (
                            "ResourceGroupName",
                            Data::new_map(vec![("Ref", s("ApplicationResourceGroup"))], true),
                        ),
                        ("AutoConfigurationEnabled", s("true")),
                    ],
                    true,
                ),
            ),
        ],
        false,
    );
    setitem(&resources, "ApplicationResourceGroup", group)?;
    setitem(&resources, "ApplicationInsightsMonitoring", app)?;
    Ok(template)
}

fn structured_logging(template: Data) -> Result<Data, Error> {
    let root = map_of(&template)?;
    let json_format = || Data::new_map(vec![("LogFormat", s("JSON"))], false);
    match get(&root, "Globals").filter(Data::truthy) {
        Some(globals) => {
            let g = map_of(&globals)?;
            if !get(&g, "Function").is_some_and(|f| f.truthy()) {
                setitem(&globals, "Function", Data::new_map(vec![], true))?;
            }
            let f = get(&g, "Function").expect("Function");
            setitem(&f, "LoggingConfig", json_format())?;
            set_comment_before_key(&f, "LoggingConfig", LOGGING_MESSAGE, 4)?;
            Ok(template)
        }
        None => {
            let t = rewrap(&template)?;
            let section = Data::new_map(
                vec![(
                    "Function",
                    Data::new_map(
                        vec![(
                            "LoggingConfig",
                            Data::new_map(vec![("LogFormat", s("JSON"))], true),
                        )],
                        true,
                    ),
                )],
                false,
            );
            setitem(&t, "Globals", section.clone())?;
            set_comment_before_key(&section, "LoggingConfig", LOGGING_MESSAGE, 0)?;
            set_comment_before_key(&t, "Globals", LOGGING_COMMENT, 0)?;
            Ok(t)
        }
    }
}

/// The result of one modifier on a template's text.
#[derive(Debug)]
pub struct Modified {
    pub text: String,
    /// The sanity-check warning (`LOG.warning`), when PyYAML cannot parse the output.
    pub warning: Option<&'static str>,
}

/// `Modifier(location).modify_template()` on text (stream name `<unicode string>`).
pub fn modify(text: &str, m: Modifier) -> Result<Modified, Error> {
    modify_named(text, m, "<unicode string>")
}

/// [`modify`] on the (universal-newline) text of the file `name`, which a load error names.
/// On an error after the dump (the sanity check's own), the file would hold the dump: see
/// [`apply`].
pub fn modify_named(text: &str, m: Modifier, name: &str) -> Result<Modified, Error> {
    let mut out = String::new();
    let warning = modify_with(text, m, name, &mut |t| {
        out = t.to_owned();
        Ok(())
    })
    .map_err(|e| match e {
        Failed::Yaml(e) => e,
        Failed::Write(e) => unreachable!("{e}"),
    })?;
    Ok(Modified { text: out, warning })
}

enum Failed {
    Yaml(Error),
    Write(std::io::Error),
}

impl From<Error> for Failed {
    fn from(e: Error) -> Failed {
        Failed::Yaml(e)
    }
}

/// `TemplateModifier(location).modify_template()`: load and edit, then `_write` the dump
/// (`write`) *before* the PyYAML sanity check, so a check that raises (anything but a
/// `ParserError`) leaves the modified template in the file.
fn modify_with(
    text: &str,
    m: Modifier,
    name: &str,
    write: &mut dyn FnMut(&str) -> std::io::Result<()>,
) -> Result<Option<&'static str>, Failed> {
    let (template, info) = ruamel::load(text).map_err(|e| e.with_name(name))?;
    let template = match m {
        Modifier::Tracing => xray(template)?,
        Modifier::ApplicationInsights => app_insights(template)?,
        Modifier::StructuredLogging => structured_logging(template)?,
    };
    // shortcut: a dump error leaves the file as it was; Python has already truncated it
    // and may have written part of the dump (no template seen so far fails the dump).
    let out = ruamel::dump(&template, &info)?;
    write(&out).map_err(Failed::Write)?;
    match ruamel::pyyaml_check(&out)? {
        Check::Ok => Ok(None),
        Check::ParserError(_) => {
            // `_write(copy_of_original_template)`: the argument is ignored, the same dump
            write(&ruamel::dump(&template, &info)?).map_err(Failed::Write)?;
            Ok(Some(m.sanity_warning()))
        }
    }
}

/// Python text-mode read (UTF-8): universal newlines.
fn read_text(path: &Path) -> Result<String, (&'static str, String)> {
    let raw = std::fs::read(path)
        .map_err(|e| ("FileNotFoundError", format!("{}: {e}", path.display())))?;
    let raw = String::from_utf8(raw).map_err(|e| ("UnicodeDecodeError", decode_error(&e)))?;
    Ok(raw.replace("\r\n", "\n").replace('\r', "\n"))
}

/// The message of the `UnicodeDecodeError` Python's utf-8 codec raises.
/// shortcut: the position is counted from the start of the file; Python counts from its
/// 8 KiB read chunk, so it differs past the first chunk (the class is the contract).
fn decode_error(e: &std::string::FromUtf8Error) -> String {
    let bytes = e.as_bytes();
    let pos = e.utf8_error().valid_up_to();
    let b = bytes[pos];
    let (span, why) = match e.utf8_error().error_len() {
        None if bytes.len() - pos > 1 => (
            format!("bytes in position {pos}-{}", bytes.len() - 1),
            "unexpected end of data",
        ),
        None => (
            format!("byte {b:#04x} in position {pos}"),
            "unexpected end of data",
        ),
        Some(_) if (0xC2..=0xF4).contains(&b) => (
            format!("byte {b:#04x} in position {pos}"),
            "invalid continuation byte",
        ),
        Some(_) => (
            format!("byte {b:#04x} in position {pos}"),
            "invalid start byte",
        ),
    };
    format!("UnicodeDecodeError: 'utf-8' codec can't decode {span}: {why}")
}

/// Apply `m` to the template at `path`, printing the sanity warning to stderr. The error
/// is `(exception class, message)`.
pub fn apply(path: &Path, m: Modifier) -> Result<(), (&'static str, String)> {
    let text = read_text(path)?;
    let warning = modify_with(&text, m, &path.display().to_string(), &mut |t| {
        std::fs::write(path, t)
    })
    .map_err(|e| match e {
        Failed::Yaml(e) => (e.class(), e.to_string()),
        Failed::Write(e) => ("OSError", e.to_string()),
    })?;
    if let Some(w) = warning {
        eprintln!("{w}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Expected outputs recorded from samcli 1.174.1's modifiers (ruamel.yaml 0.19.1).
    const NO_GLOBALS: &str = "# header\nAWSTemplateFormatVersion: \"2010-09-09\"\nResources:\n  F:\n    Type: AWS::Serverless::Function # fn\n    Properties:\n      Runtime: python3.12\n";
    const FLOW_COLON: &str = "Resources:\n  P:\n    Type: AWS::S3::BucketPolicy\n    Properties:\n      R: !Join [ \"\", [ \"arn:aws:cloudfront::\", \":distribution/\", !Ref D ] ]\n";
    const GLOBALS_TAIL: &str =
        "Globals:\n  Function:\n    Tracing: Active\n  Api:\n    TracingEnabled: true\n";

    #[test]
    fn tracing_without_globals_drops_root_comments_and_appends_globals() {
        let r = modify(NO_GLOBALS, Modifier::Tracing).unwrap();
        assert_eq!(
            r.text,
            format!("AWSTemplateFormatVersion: '2010-09-09'\nResources:\n  F:\n    Type: AWS::Serverless::Function # fn\n    Properties:\n      Runtime: python3.12\n# {TRACING_COMMENT}{GLOBALS_TAIL}")
        );
        assert_eq!(r.warning, None);
    }

    #[test]
    fn structured_logging_without_globals() {
        let r = modify(NO_GLOBALS, Modifier::StructuredLogging).unwrap();
        assert_eq!(
            r.text,
            format!("AWSTemplateFormatVersion: '2010-09-09'\nResources:\n  F:\n    Type: AWS::Serverless::Function # fn\n    Properties:\n      Runtime: python3.12\n# {LOGGING_COMMENT}Globals:\n  Function:\n    LoggingConfig:\n      LogFormat: JSON\n")
        );
    }

    #[test]
    fn application_insights_keeps_root_comments() {
        let r = modify(NO_GLOBALS, Modifier::ApplicationInsights).unwrap();
        assert!(r
            .text
            .starts_with("# header\nAWSTemplateFormatVersion: '2010-09-09'\n"));
        assert!(r.text.ends_with("      ResourceGroupName:\n        Ref: ApplicationResourceGroup\n      AutoConfigurationEnabled: 'true'\n"));
    }

    #[test]
    fn unparseable_output_warns_but_keeps_the_modified_template() {
        let r = modify(FLOW_COLON, Modifier::Tracing).unwrap();
        assert_eq!(
            r.text,
            format!("Resources:\n  P:\n    Type: AWS::S3::BucketPolicy\n    Properties:\n      R: !Join ['', ['arn:aws:cloudfront::', :distribution/, !Ref D]]\n# {TRACING_COMMENT}{GLOBALS_TAIL}")
        );
        assert_eq!(r.warning, Some(Modifier::Tracing.sanity_warning()));
        let r = modify(FLOW_COLON, Modifier::StructuredLogging).unwrap();
        assert!(r.warning.unwrap().ends_with("visit {self.DOC_LINK}"));
    }

    #[test]
    fn python_errors_fail() {
        // structured logging assigns into the plain dict it created for Function
        let e = modify(
            "Globals:\n  Api:\n    Cors: x\nResources: {}\n",
            Modifier::StructuredLogging,
        )
        .unwrap_err();
        assert_eq!(e.class(), "AttributeError");
        let e = modify("Globals: {}\n", Modifier::ApplicationInsights).unwrap_err();
        assert_eq!(e.class(), "KeyError");
        // the dump writes `&x` on both values; PyYAML's sanity check rejects the anchor
        let e = modify("Resources:\n  A: &x 1\n  B: *x\n", Modifier::Tracing).unwrap_err();
        assert_eq!(e.class(), "ComposerError");
        let e = modify("CodeUri: Hello:\n", Modifier::Tracing).unwrap_err();
        assert_eq!(e.class(), "ScannerError");
    }
}
