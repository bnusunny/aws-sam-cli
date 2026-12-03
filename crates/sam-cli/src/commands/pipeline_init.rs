//! `sam pipeline init` (upstream `samcli/commands/pipeline/init/{cli,interactive_init_flow,
//! pipeline_templates_manifest}.py` and `samcli/lib/cookiecutter/{question,interactive_flow,
//! interactive_flow_creator,template}.py`): pick a pipeline template (the
//! aws-sam-cli-pipeline-init-templates repo, cloned with `git` into the shared dir, or a
//! custom local dir / git URL), run its `questions.json` against the stages in
//! `.aws-sam/pipeline/pipelineconfig.toml` (bootstrapping missing ones with `--bootstrap`),
//! and render it with cookiecutter into the current directory.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Map, Value};

use super::pipeline_bootstrap::{
    self, BootstrapArgs, PIPELINE_CONFIG_DIR, PIPELINE_CONFIG_FILENAME,
};
use super::prompt::{self, confirm, echo, py_repr, Prompt};
use super::{user, CmdResult};
use crate::cookiecutter;
use crate::params::Invocation;

const APP_PIPELINE_TEMPLATES_REPO_URL: &str =
    "https://github.com/aws/aws-sam-cli-pipeline-init-templates.git";
const APP_PIPELINE_TEMPLATES_REPO_LOCAL_NAME: &str = "aws-sam-cli-app-pipeline-templates";
const CUSTOM_PIPELINE_TEMPLATE_REPO_LOCAL_NAME: &str = "custom-pipeline-template";
const SAM_SOURCE: &str = "AWS Quick Start Pipeline Templates";
const CUSTOM_SOURCE: &str = "Custom Pipeline Template Location";

pub async fn run(inv: &Invocation) -> CmdResult {
    Flow {
        allow_bootstrap: inv.flag("bootstrap"),
    }
    .do_interactive()
    .await
}

/// `GlobalConfig().config_dir`: `__SAM_CLI_APP_DIR`, else `~/.aws-sam`.
fn shared_dir() -> PathBuf {
    match std::env::var_os("__SAM_CLI_APP_DIR") {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(crate::spec::Dflt::home_path(".aws-sam")),
    }
}

/// `GitRepo.clone(clone_dir, clone_name, replace_existing=True)`: `git clone <url> <name>`
/// in a temp dir, then copied over `clone_dir/clone_name`. Err is git's combined output
/// (`CloneRepoException`).
fn git_clone(url: &str, clone_dir: &Path, name: &str) -> Result<PathBuf, String> {
    {
        use std::os::unix::fs::DirBuilderExt;
        let _ = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(clone_dir);
    }
    let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
    eprintln!("\nCloning from {url} (process may take a moment)");
    // `--`: the URL comes from a prompt and is never read as an option (r24 F20).
    let out = Command::new("git")
        .args(["clone", "--", url, name])
        .current_dir(tmp.path())
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        // `check_output(stderr=STDOUT)`: git writes its progress and errors to stderr.
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        return Err(text);
    }
    let dest = clone_dir.join(name);
    if dest.exists() {
        std::fs::remove_dir_all(&dest).map_err(|e| e.to_string())?;
    }
    copy_tree(&tmp.path().join(name), &dest).map_err(|e| e.to_string())?;
    Ok(dest)
}

/// `shutil.copytree(symlinks=True, dirs_exist_ok=True)`.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let target = to.join(e.file_name());
        let ft = e.file_type()?;
        if ft.is_symlink() {
            let link = std::fs::read_link(e.path())?;
            let _ = std::fs::remove_file(&target);
            std::os::unix::fs::symlink(link, &target)?;
        } else if ft.is_dir() {
            copy_tree(&e.path(), &target)?;
        } else {
            std::fs::copy(e.path(), &target)?;
        }
    }
    Ok(())
}

/// `os.walk(dir)` file paths relative to `dir`, top-down in directory order.
fn walk_files(base: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut dirs = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if is_dir {
            dirs.push(p);
        } else {
            out.push(p.strip_prefix(base).unwrap_or(&p).to_path_buf());
        }
    }
    for d in dirs {
        walk_files(base, &d, out);
    }
}

fn load_yaml(path: &Path) -> Result<Value, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    sam_template::yaml::load_template(&text, sam_template::yaml::LoadMode::Cli)
        .map_err(|e| e.to_string())
}

struct Provider {
    id: String,
    display_name: String,
}

struct TemplateMeta {
    display_name: String,
    provider: String,
    location: String,
}

/// `PipelineTemplatesManifest`.
fn read_manifest(dir: &Path) -> CmdResult<(Vec<Provider>, Vec<TemplateMeta>)> {
    let path = dir.join("manifest.yaml");
    let bad = || {
        user(format!(
            "SAM pipeline templates manifest file is not found or ill-formatted. This could happen if the file {} got deleted or modified.If you believe this is not the case, please file an issue at https://github.com/aws/aws-sam-cli/issues",
            path.display()
        ))
    };
    let m = load_yaml(&path).map_err(|_| bad())?;
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let mut providers = Vec::new();
    for p in m
        .get("providers")
        .and_then(Value::as_array)
        .ok_or_else(bad)?
    {
        providers.push(Provider {
            id: s(p, "id").ok_or_else(bad)?,
            display_name: s(p, "displayName").ok_or_else(bad)?,
        });
    }
    let mut templates = Vec::new();
    for t in m
        .get("templates")
        .and_then(Value::as_array)
        .ok_or_else(bad)?
    {
        templates.push(TemplateMeta {
            display_name: s(t, "displayName").ok_or_else(bad)?,
            provider: s(t, "provider").ok_or_else(bad)?,
            location: s(t, "location").ok_or_else(bad)?,
        });
    }
    Ok((providers, templates))
}

/// samcli's cookiecutter `Choice.prompt`: the options numbered, then `Choice`.
fn choice(text: &str, options: &[String], default: Option<&str>) -> CmdResult<String> {
    echo(text);
    for (i, o) in options.iter().enumerate() {
        echo(&format!("\t{} - {o}", i + 1));
    }
    let idx: Vec<String> = (1..=options.len()).map(|i| i.to_string()).collect();
    let mut p = Prompt::new("Choice")
        .choices(&idx)
        .hide_choices()
        .default(default);
    if default.is_none() {
        p = p.hide_default();
    }
    let c = p.ask()?;
    let i: usize = c.parse().unwrap_or(1);
    Ok(options[i - 1].clone())
}

/// A `questions.json` question.
struct Question {
    key: String,
    text: Value,
    kind: Kind,
    options: Vec<String>,
    default: Option<Value>,
    required: bool,
    autofill: bool,
    next: Map<String, Value>,
    default_next: Option<String>,
}

#[derive(PartialEq)]
enum Kind {
    Info,
    Confirm,
    Choice,
    Question,
}

/// `str(value)` of an answer / context value.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

impl Question {
    fn from_json(q: &Value) -> Result<Self, String> {
        let key = q
            .get("key")
            .and_then(Value::as_str)
            .ok_or("'key'")?
            .to_owned();
        let text = q.get("question").cloned().ok_or("'question'")?;
        let options: Vec<String> = q
            .get("options")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(py_str).collect())
            .unwrap_or_default();
        let kind = match q.get("kind").and_then(Value::as_str) {
            Some("info") => Kind::Info,
            Some("confirm") => Kind::Confirm,
            Some("choice") => Kind::Choice,
            Some("question") => Kind::Question,
            Some(other) => return Err(format!("'{other}' is not a valid QuestionKind")),
            None if !options.is_empty() => Kind::Choice,
            None => Kind::Question,
        };
        if kind == Kind::Choice && options.is_empty() {
            return Err("No defined options".into());
        }
        let required = q
            .get("isRequired")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut default = q.get("default").cloned().filter(|d| !d.is_null());
        if !required && default.is_none() {
            default = Some(Value::String(String::new()));
        }
        Ok(Question {
            key,
            text,
            kind,
            options,
            default,
            required,
            autofill: q
                .get("allowAutofill")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            next: q
                .get("nextQuestion")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            default_next: q
                .get("defaultNextQuestion")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    /// `_resolve_value_from_expression`.
    fn resolve(&self, expr: &Value, ctx: &Map<String, Value>) -> CmdResult<Option<Value>> {
        let Some(obj) = expr.as_object() else {
            return Ok(Some(expr.clone()));
        };
        let Some(path) = obj.get("keyPath") else {
            return Err(user(format!("'Missing key \"keyPath\" in \"{expr}\".'")));
        };
        let Some(path) = path.as_array() else {
            return Err(user(format!(
                "Invalid expression \"{expr}\" in question {}",
                self.key
            )));
        };
        let mut parts = Vec::new();
        for p in path {
            match p {
                Value::String(s) => parts.push(s.clone()),
                Value::Object(o) => {
                    let q = o.get("valueOf").and_then(Value::as_str).unwrap_or("");
                    match ctx.get(q) {
                        Some(v) => parts.push(py_str(v)),
                        None => {
                            return Err(user(format!(
                                "'Invalid question key \"{q}\" referenced in default answer of question {}'",
                                self.key
                            )))
                        }
                    }
                }
                other => return Err(user(format!("Invalid value \"{other}\" in key path"))),
            }
        }
        Ok(ctx.get(&key_path(&parts)).cloned())
    }

    fn ask(&self, ctx: &Map<String, Value>) -> CmdResult<Value> {
        let default = match &self.default {
            Some(d) => self.resolve(d, ctx)?.filter(|v| !v.is_null()),
            None => None,
        };
        if let (Some(d), true) = (&default, self.autofill) {
            return Ok(d.clone());
        }
        let default = match default {
            None if !self.required => Some(Value::String(String::new())),
            d => d,
        };
        let text = match self.resolve(&self.text, ctx)? {
            Some(t) if !t.is_null() => py_str(&t),
            _ => {
                return Err(user(format!(
                    "Cannot resolve value from expression: {}",
                    self.text
                )))
            }
        };
        let default_s = default.as_ref().map(py_str);
        match self.kind {
            Kind::Info => {
                echo(&text);
                Ok(Value::Null)
            }
            Kind::Confirm => Ok(Value::Bool(confirm(&text, false)?)),
            Kind::Choice => Ok(Value::String(choice(
                &text,
                &self.options,
                default_s.as_deref(),
            )?)),
            Kind::Question => Ok(Value::String(
                Prompt::new(&text).default(default_s.as_deref()).ask()?,
            )),
        }
    }
}

/// `str([a, b])`: a context key.
fn key_path(parts: &[String]) -> String {
    let inner: Vec<String> = parts.iter().map(|p| py_repr(p)).collect();
    format!("[{}]", inner.join(", "))
}

/// `InteractiveFlowCreator.create_flow`: the questions of `questions.json`.
fn load_flow(questions_path: &Path) -> CmdResult<Vec<Question>> {
    let def = match std::fs::read_to_string(questions_path) {
        Ok(t) => sam_template::yaml::load_template(&t, sam_template::yaml::LoadMode::Cli)
            .map_err(|e| user(format!("Failed to parse questions: {e}")))?,
        Err(_) => {
            return Err(user(format!(
                "questions definition file not found at {}",
                questions_path.display()
            )))
        }
    };
    let mut questions: Vec<Question> = Vec::new();
    for q in def
        .get("questions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let q =
            Question::from_json(&q).map_err(|e| user(format!("Failed to parse questions: {e}")))?;
        if let Some(prev) = questions.last_mut() {
            if prev.default_next.is_none() {
                prev.default_next = Some(q.key.clone());
            }
        }
        questions.push(q);
    }
    Ok(questions)
}

/// `InteractiveFlow.run`.
fn run_flow(questions: &[Question], ctx: &mut Map<String, Value>) -> CmdResult {
    let find = |k: &str| questions.iter().position(|q| q.key == k);
    let mut answers: Vec<(usize, Value)> = Vec::new();
    let mut cur = if questions.is_empty() { None } else { Some(0) };
    while let Some(i) = cur {
        let q = &questions[i];
        let answer = q.ask(ctx)?;
        ctx.insert(q.key.clone(), answer.clone());
        let next = q
            .next
            .get(&py_str(&answer))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| q.default_next.clone());
        answers.push((i, answer));
        cur = next.and_then(|k| find(&k));
    }
    echo("SUMMARY");
    echo("We will generate a pipeline config file based on the following information:");
    for (i, a) in answers {
        if a.is_null() {
            continue;
        }
        echo(&format!("\t{}: {}", py_str(&questions[i].text), py_str(&a)));
    }
    Ok(())
}

/// `_load_pipeline_bootstrap_resources`.
fn load_bootstrap_resources() -> (Vec<String>, Map<String, Value>) {
    let mut ctx = Map::new();
    let path = Path::new(PIPELINE_CONFIG_DIR).join(PIPELINE_CONFIG_FILENAME);
    let config = match sam_common::samconfig::SamConfig::new(
        PIPELINE_CONFIG_DIR,
        Some(PIPELINE_CONFIG_FILENAME),
    ) {
        Ok(c) if path.exists() => c,
        _ => {
            ctx.insert(
                key_path(&["stage_names_message".into()]),
                Value::String(String::new()),
            );
            return (Vec::new(), ctx);
        }
    };
    let names: Vec<String> = config
        .get_stage_configuration_names()
        .into_iter()
        .filter(|n| n != "default")
        .collect();
    let cmd = ["pipeline", "bootstrap"];
    for (i, stage) in names.iter().enumerate() {
        for (k, v) in config.get_all(&cmd, "parameters", stage) {
            ctx.insert(key_path(&[stage.clone(), k.clone()]), v.clone());
            ctx.insert(key_path(&[(i + 1).to_string(), k]), v);
        }
    }
    for (k, v) in config.get_all(&cmd, "parameters", "default") {
        ctx.insert(key_path(&["default".into(), k]), v);
    }
    let list: Vec<String> = names
        .iter()
        .enumerate()
        .map(|(i, n)| format!("\t{} - {n}", i + 1))
        .collect();
    ctx.insert(
        key_path(&["stage_names_message".into()]),
        Value::String(format!(
            "Here are the stage configuration names detected in {PIPELINE_CONFIG_DIR}/{PIPELINE_CONFIG_FILENAME}:\n{}",
            list.join("\n")
        )),
    );
    (names, ctx)
}

fn draw_stage_diagram(n: usize) {
    let lines = |i: usize| {
        [
            " _________ ".to_string(),
            "|         |".to_string(),
            format!("| Stage {i} |"),
            "|_________|".to_string(),
        ]
    };
    let stages: Vec<[String; 4]> = (1..=n).map(lines).collect();
    for (row, delim) in ["  ", "  ", "->", "  "].iter().enumerate() {
        let parts: Vec<&str> = stages.iter().map(|s| s[row].as_str()).collect();
        echo(&parts.join(delim));
    }
    echo("");
}

struct Flow {
    allow_bootstrap: bool,
}

impl Flow {
    async fn do_interactive(&self) -> CmdResult {
        echo("\nsam pipeline init generates a pipeline configuration file that your CI/CD system\ncan use to deploy serverless applications using AWS SAM.\nWe will guide you through the process to bootstrap resources for each stage,\nthen walk through the details necessary for creating the pipeline config file.\n\nPlease ensure you are in the root folder of your SAM application before you begin.\n");
        let source = choice(
            "Select a pipeline template to get started:",
            &[SAM_SOURCE.to_string(), CUSTOM_SOURCE.to_string()],
            None,
        )?;
        let files = if source == CUSTOM_SOURCE {
            self.gen_from_custom_location().await?
        } else {
            self.gen_from_app_pipeline_templates().await?
        };
        echo("Successfully created the pipeline configuration file(s):");
        for f in files {
            echo(&format!("\t- {f}"));
        }
        Ok(())
    }

    async fn gen_from_app_pipeline_templates(&self) -> CmdResult<Vec<String>> {
        let shared = shared_dir();
        let dir = match git_clone(
            APP_PIPELINE_TEMPLATES_REPO_URL,
            &shared,
            APP_PIPELINE_TEMPLATES_REPO_LOCAL_NAME,
        ) {
            Ok(d) => d,
            Err(e) => {
                let old = shared.join(APP_PIPELINE_TEMPLATES_REPO_LOCAL_NAME);
                if old.exists() {
                    echo("Unable to download updated app pipeline templates, using existing ones");
                    old
                } else {
                    return Err(user(e));
                }
            }
        };
        let (providers, templates) = read_manifest(&dir)?;
        let t = prompt_pipeline_template(&providers, &templates)?;
        self.generate(&dir.join(&t.location), Some(t.provider.clone()))
            .await
    }

    async fn gen_from_custom_location(&self) -> CmdResult<Vec<String>> {
        let loc = Prompt::new("Template Git location").ask()?;
        if Path::new(&loc).exists() {
            return self.select_and_generate(Path::new(&loc)).await;
        }
        let tmp = tempfile::tempdir()?;
        let dir =
            git_clone(&loc, tmp.path(), CUSTOM_PIPELINE_TEMPLATE_REPO_LOCAL_NAME).map_err(user)?;
        self.select_and_generate(&dir).await
    }

    async fn select_and_generate(&self, dir: &Path) -> CmdResult<Vec<String>> {
        if dir.join("manifest.yaml").exists() {
            let (providers, templates) = read_manifest(dir)?;
            let t = prompt_pipeline_template(&providers, &templates)?;
            self.generate(&dir.join(&t.location), None).await
        } else {
            self.generate(dir, None).await
        }
    }

    /// `_prompt_run_bootstrap_within_pipeline_init`.
    async fn prompt_bootstrap(
        &self,
        names: &[String],
        n: u64,
        cicd_provider: Option<String>,
    ) -> CmdResult<bool> {
        if names.is_empty() {
            echo("[!] None detected in this account.");
        } else {
            echo(&format!(
                "Only {} stage(s) were detected, fewer than what the template requires: {n}. If these are incorrect, delete .aws-sam/pipeline/pipelineconfig.toml and rerun",
                names.len()
            ));
        }
        echo("");
        if self.allow_bootstrap {
            if confirm("Do you want to go through stage setup process now? If you choose no, you can still reference other bootstrapped resources.", true)? {
                echo("\nFor each stage, we will ask for [1] stage definition, [2] account details, and [3]\nreference application build resources in order to bootstrap these pipeline\nresources.\n\nWe recommend using an individual AWS account profiles for each stage in your\npipeline. You can set these profiles up using aws configure or ~/.aws/credentials. See\n[https://docs.aws.amazon.com/serverless-application-model/latest/developerguide/serverless-getting-started-set-up-credentials.html].\n");
                echo(&format!("\nStage {} Setup\n", names.len() + 1));
                pipeline_bootstrap::do_cli(
                    BootstrapArgs {
                        interactive: true,
                        confirm_changeset: true,
                        cicd_provider,
                        ..Default::default()
                    },
                    false,
                )
                .await?;
                return Ok(true);
            }
        } else {
            echo("To set up stage(s), please quit the process using Ctrl+C and use one of the following commands:\nsam pipeline init --bootstrap       To be guided through the stage and config file creation process.\nsam pipeline bootstrap              To specify details for an individual stage.\n");
            Prompt::new(
                "To reference stage resources bootstrapped in a different account, press enter to proceed",
            )
            .default(Some(""))
            .ask()?;
        }
        Ok(false)
    }

    async fn generate(&self, dir: &Path, cicd_provider: Option<String>) -> CmdResult<Vec<String>> {
        // `_initialize_pipeline_template`: the interactive flow is read before the metadata.
        let questions = load_flow(&dir.join("questions.json"))?;
        let metadata_path = dir.join("metadata.json");
        if !metadata_path.exists() {
            return Err(user(format!(
                "Cannot find metadata file {}",
                metadata_path.display()
            )));
        }
        let metadata: Value = serde_json::from_str(&std::fs::read_to_string(&metadata_path)?)
            .map_err(|_| user(format!("Invalid JSON found in {}", metadata_path.display())))?;
        if !metadata.is_object() {
            return Err(user(format!(
                "Invalid content found in {}",
                metadata_path.display()
            )));
        }
        let n = metadata
            .get("number_of_stages")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
            .unwrap_or(2);
        echo(&format!("You are using the {n}-stage pipeline template."));
        draw_stage_diagram(n as usize);
        let mut ctx;
        loop {
            echo("Checking for existing stages...\n");
            let (names, c) = load_bootstrap_resources();
            ctx = c;
            if (names.len() as u64) < n
                && self
                    .prompt_bootstrap(&names, n, cicd_provider.clone())
                    .await?
            {
                continue;
            }
            echo(&format!("{n} stage(s) were detected, matching the template requirements. If these are incorrect, delete .aws-sam/pipeline/pipelineconfig.toml and rerun"));
            break;
        }
        // `Template.run_interactive_flows`: any exception, click's Abort included, becomes
        // `UserException(str(e))` (so end of input prints `Error: `).
        ctx.insert("shared_values".into(), Value::String("default".into()));
        let flow = {
            let _guard = prompt::AbortAsUserError::set();
            run_flow(&questions, &mut ctx)
        };
        flow?;
        let tmp = tempfile::tempdir()?;
        // "prevent cookiecutter from generating a sub-folder": the project dir is the temp
        // dir itself, rendered with overwrite_if_exists.
        ctx.insert("outputDir".into(), Value::String(".".into()));
        let opts = cookiecutter::Options {
            template: dir.display().to_string(),
            output_dir: tmp.path().to_path_buf(),
            no_input: true,
            extra_context: Some(ctx),
            overwrite_if_exists: true,
        };
        match cookiecutter::cookiecutter(&opts) {
            Ok(_) => {}
            Err(cookiecutter::CcError::UnknownRepoType) => {
                return Err(user(format!(
                    "The template location specified is not valid: {}",
                    dir.display()
                )))
            }
            Err(
                e @ (cookiecutter::CcError::Hooks(_) | cookiecutter::CcError::PythonExtension(_)),
            ) => return Err(user(e.to_string())),
            Err(cookiecutter::CcError::RepositoryNotFound(_)) => {
                // `generate_non_cookiecutter_project(location, ".")`: the location is always
                // a local dir here (the template is cloned first), which that function does
                // not accept, so upstream ends in ArbitraryProjectDownloadFailed.
                return Err(user(super::init::BAD_LOCATION_ERROR_MSG));
            }
            Err(e) => {
                return Err(user(format!(
                    "An error occurred while generating project from the template {}: {e}",
                    dir.display()
                )))
            }
        }
        copy_to_cwd(tmp.path())
    }
}

fn prompt_pipeline_template<'a>(
    providers: &[Provider],
    templates: &'a [TemplateMeta],
) -> CmdResult<&'a TemplateMeta> {
    let provider = if providers.len() == 1 {
        &providers[0]
    } else {
        let names: Vec<String> = providers.iter().map(|p| p.display_name.clone()).collect();
        let chosen = choice("Select CI/CD system", &names, None)?;
        providers
            .iter()
            .find(|p| p.display_name == chosen)
            .expect("chosen from the list")
    };
    let mine: Vec<&TemplateMeta> = templates
        .iter()
        .filter(|t| t.provider == provider.id)
        .collect();
    if mine.len() == 1 {
        return Ok(mine[0]);
    }
    if mine.is_empty() {
        return Err(user(format!(
            "No pipeline template found for the CI/CD system {}",
            provider.display_name
        )));
    }
    let names: Vec<String> = mine.iter().map(|t| t.display_name.clone()).collect();
    let chosen = choice(
        "Which pipeline template would you like to use?",
        &names,
        Some(""),
    )?;
    Ok(mine
        .into_iter()
        .find(|t| t.display_name == chosen)
        .expect("chosen from the list"))
}

/// `_copy_dir_contents_to_cwd`.
fn copy_to_cwd(source: &Path) -> CmdResult<Vec<String>> {
    let mut rel = Vec::new();
    walk_files(source, source, &mut rel);
    let existing: Vec<&PathBuf> = rel.iter().filter(|p| p.exists()).collect();
    let files: Vec<String> = rel.iter().map(|p| p.display().to_string()).collect();
    if !existing.is_empty() {
        echo("\nThe following files already exist:");
        for p in &existing {
            echo(&format!("\t- {}", p.display()));
        }
        if !confirm("Do you want to override them?", false)? {
            let target = Path::new(PIPELINE_CONFIG_DIR).join("generated-files");
            copy_tree(source, &target)?;
            echo(&format!("All files are saved to {}.", target.display()));
            return Ok(files
                .iter()
                .map(|f| target.join(f).display().to_string())
                .collect());
        }
    }
    copy_tree(source, Path::new("."))?;
    Ok(files)
}
