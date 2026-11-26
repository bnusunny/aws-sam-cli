"""Writes the `sam init` M2 cases (case.json + input fixtures) under cases/init/.

    python3 init_cases_gen.py          # then oracle.sh init/ to record expected.json
"""

import json
import os
import shutil
import zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.join(HERE, "cases", "init")
C = {"app_templates_cache": True}
HW = ["--app-template", "hello-world"]
HINT = "click's error hint names '-r' before '--runtime' (declaration order); the spec does not record it"


def case(name, args, **kw):
    d = os.path.join(ROOT, name)
    os.makedirs(os.path.join(d, "input"), exist_ok=True)
    spec = {"args": ["init"] + args}
    spec.update(kw)
    with open(os.path.join(d, "case.json"), "w") as f:
        json.dump(spec, f, indent=2)
        f.write("\n")
    return os.path.join(d, "input")


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)


def cc_template(base):
    write(
        os.path.join(base, "cookiecutter.json"),
        '{\n  "project_name": "proj",\n  "greeting": "hi {{ cookiecutter.project_name }}",\n'
        '  "_copy_without_render": ["raw.txt"]\n}\n',
    )
    p = os.path.join(base, "{{cookiecutter.project_name}}")
    write(os.path.join(p, "README.md"), "Hello {{ cookiecutter.greeting }} from {{ cookiecutter.project_name|upper }}\n")
    write(os.path.join(p, "raw.txt"), "keep {{ cookiecutter.project_name }}\n")


PY = ["--no-interactive", "-r", "python3.12", "-d", "pip"] + HW

# Non-interactive app templates (Zip, several runtimes, Image)
case("zip-python", PY + ["-n", "sam-app"], tree=["sam-app"], files=["sam-app/samconfig.toml"],
     covers=["mode:zip", "mode:app-template"], **C)
case("zip-nodejs", ["--no-interactive", "-r", "nodejs22.x", "-d", "npm"] + HW + ["-n", "node-app"],
     tree=["node-app"], covers=["mode:zip"], **C)
case("zip-java-gradle", ["--no-interactive", "-r", "java21", "-d", "gradle"] + HW + ["-n", "java-app"],
     tree=["java-app"], covers=["mode:zip"], **C)
case("zip-arm64", ["--no-interactive", "-r", "python3.13", "-d", "pip"] + HW + ["-n", "arm-app", "-a", "arm64"],
     tree=["arm-app"], files=["arm-app/template.yaml"], covers=["mode:architecture"], **C)
case("image-python", ["--no-interactive", "--package-type", "Image", "--base-image", "amazon/python3.12-base",
                      "-n", "img-app"], covers=["error:multiple-image-templates"], **C)
case("image-java", ["--no-interactive", "--package-type", "Image", "--base-image", "amazon/java21-base",
                    "-d", "maven", "-n", "jimg"], tree=["jimg"], covers=["mode:image"], **C)
case("clone-templates", PY + ["-n", "sam-app"], tree=["sam-app"], requires=["git"], covers=["mode:clone"])
case("output-dir", PY + ["-n", "app", "-o", "out/dir"], tree=["out"], covers=["mode:output-dir"], **C)
case("output-json", PY + ["-n", "app", "--output", "json"], tree=["app"], covers=["mode:output-json"], **C)
case("extra-context", PY + ["-n", "app", "--extra-context", '{"project_name":"ignored","custom":"v"}'],
     tree=["app"], covers=["mode:extra-context"], **C)

# --location
cc_template(os.path.join(case("location-dir", ["--location", "tmpl", "--no-input"], tree=["."],
                              covers=["mode:location-dir"]), "tmpl"))
cc_template(os.path.join(case("location-dir-name", ["--location", "tmpl", "--no-input", "--name", "named"],
                              tree=["."], covers=["mode:location-dir"]), "tmpl"))
cc_template(os.path.join(case("location-prompts", ["--location", "tmpl"], stdin="my-proj\n\n", tree=["."],
                              covers=["mode:location-prompts"]), "tmpl"))
cc_template(os.path.join(case("location-and-runtime", ["--location", "tmpl", "-r", "python3.12"],
                              covers=["error:incompatible"]), "tmpl"))
zin = case("location-zip", ["--location", "tmpl.zip", "--no-input"], tree=["."], covers=["mode:location-zip"])
tmp = os.path.join(ROOT, "_ztmp")
cc_template(os.path.join(tmp, "ztmpl"))
with zipfile.ZipFile(os.path.join(zin, "tmpl.zip"), "w") as z:
    for dp, ds, fs in sorted(os.walk(tmp)):
        if dp != tmp:
            z.write(dp, os.path.relpath(dp, tmp) + "/")
        for f in sorted(fs):
            full = os.path.join(dp, f)
            z.write(full, os.path.relpath(full, tmp))
shutil.rmtree(tmp)
case("location-git", ["--location", "gh:aws/aws-sam-cli-pipeline-init-templates", "--no-input", "-n", "pt"],
     tree=["pt"], requires=["git"], covers=["mode:location-git"])
pin = case("location-plain-dir", ["--location", "plain", "--no-input", "-n", "copy"], tree=["copy"],
           covers=["error:plain-dir"])
write(os.path.join(pin, "plain", "a.txt"), "plain {{ not rendered }}\n")
write(os.path.join(pin, "plain", "sub", "b.txt"), "b\n")

# samconfig
write(os.path.join(case("samconfig", ["--no-interactive"], tree=["cfg-app"], **C), "samconfig.toml"),
      'version = 0.1\n[default.init.parameters]\nruntime = "python3.12"\ndependency_manager = "pip"\n'
      'app_template = "hello-world"\nname = "cfg-app"\n')
write(os.path.join(case("samconfig-env", ["--no-interactive", "--config-env", "dev"], tree=["dev-app"], **C),
                   "samconfig.toml"),
      'version = 0.1\n[dev.init.parameters]\nruntime = "nodejs22.x"\ndependency_manager = "npm"\n'
      'app_template = "hello-world"\nname = "dev-app"\n')

# Errors
case("missing-dependency-manager", ["--no-interactive", "-r", "python3.12"] + HW + ["-n", "x"],
     covers=["error:missing-dependency-manager"], **C)
case("no-interactive-missing-params", ["--no-interactive"], covers=["error:missing-params"], **C)
case("unknown-app-template", ["--no-interactive", "-r", "python3.12", "-d", "pip", "--app-template", "nope",
                              "-n", "x"], covers=["error:unknown-app-template"], **C)
case("bad-extra-context", PY + ["-n", "x", "--extra-context", "{bad"], covers=["error:bad-extra-context"], **C)
write(os.path.join(case("output-exists", PY + ["-n", "exists"], covers=["error:output-exists"], **C),
                   "exists", "keep"), "x\n")
case("location-invalid", ["--location", "does-not-exist", "--no-input"], covers=["error:invalid-location"])
case("bad-runtime", ["--no-interactive", "-r", "python2.0", "-d", "pip"] + HW + ["-n", "x"],
     covers=["error:bad-runtime"], gap=HINT)
case("deprecated-runtime", ["--no-interactive", "-r", "nodejs14.x", "-d", "npm"] + HW + ["-n", "x"],
     covers=["error:deprecated-runtime"], gap=HINT, **C)
case("image-python-hw", ["--no-interactive", "--package-type", "Image", "--base-image", "amazon/python3.12-base",
                         "--app-template", "hello-world-lambda-image", "-n", "img-app"], tree=["img-app"],
     files=["img-app/samconfig.toml"], covers=["mode:image"], **C)
case("help", ["--help"], help=True)

# Template toggles
for t in ["tracing", "application-insights", "structured-logging"]:
    case(f"toggle-{t}", PY + ["-n", "app", f"--{t}"], files=["app/template.yaml"], covers=[f"mode:{t}"],
         gap="--tracing/--application-insights/--structured-logging refused (ruamel rewrite)", **C)
case("toggles-nodejs", ["--no-interactive", "-r", "nodejs22.x", "-d", "npm"] + HW
     + ["-n", "app", "--tracing", "--application-insights", "--structured-logging"],
     files=["app/template.yaml"], covers=["mode:tracing"],
     gap="--tracing/--application-insights/--structured-logging refused (ruamel rewrite)", **C)

# Interactive (prompts read from stdin)
N3 = "N\nN\nN\n"  # X-Ray, Application Insights, structured logging
NO_TOGGLES = ["--no-tracing", "--no-application-insights", "--no-structured-logging"]
case("interactive-quickstart", [], stdin="1\n1\ny\n" + N3 + "int-app\n", tree=["int-app"],
     files=["int-app/samconfig.toml"], covers=["mode:interactive"], **C)
case("interactive-java-maven", [], stdin="1\n1\nN\n9\n1\n2\n" + N3 + "java-app\n", tree=["java-app"],
     covers=["mode:interactive-runtime"], **C)
case("interactive-image", [], stdin="1\n1\nN\n24\n2\n" + N3 + "img-app\n", tree=["img-app"],
     files=["img-app/samconfig.toml"], covers=["mode:interactive-image"], **C)
case("interactive-partial-runtime", ["-r", "nodejs22.x"], stdin="1\n1\n2\n" + N3 + "node-app\n",
     tree=["node-app"], covers=["mode:interactive-partial"], **C)
case("interactive-partial-flags", ["--app-template", "hello-world", "-r", "python3.12", "-n", "flag-app"]
     + NO_TOGGLES, tree=["flag-app"], covers=["mode:interactive-partial"], **C)
case("interactive-base-image", ["--base-image", "amazon/python3.12-base"], stdin="1\n1\n" + N3 + "bi-app\n",
     tree=["bi-app"], covers=["mode:interactive-partial", "mode:interactive-image"], **C)
cc_template(os.path.join(case("interactive-custom-location", [], stdin="2\ntmpl\nmy-proj\n\n", tree=["."],
                              covers=["mode:interactive-location"]), "tmpl"))
case("interactive-invalid-choice", [], stdin="3\n\n1\n1\nmaybe\ny\n" + N3 + "\n", tree=["sam-app"],
     covers=["mode:interactive-reprompt"], **C)
case("interactive-eof", [], stdin="1\n1\n", covers=["error:interactive-eof"], **C)
case("interactive-output-json", ["--output", "json"], covers=["error:interactive-output-json"], **C)
case("interactive-toggles-yes", [], stdin="1\n1\ny\ny\ny\ny\ntr-app\n", tree=["tr-app"],
     files=["tr-app/template.yaml"], covers=["mode:interactive-toggles"],
     gap="X-Ray / Application Insights / structured logging answered Y: the template modifiers "
         "(commands/init/modifiers.rs, another branch) are no-ops until merged", **C)
case("interactive-eventbridge-schema", ["-r", "python3.12", "--app-template", "eventBridge-schema-app", "-n", "eb"]
     + NO_TOGGLES, covers=["mode:interactive-eventbridge-schema"],
     gap="EventBridge schema template refused (AWS profile/region prompt and EventBridge Schemas API)", **C)
write(os.path.join(case("samconfig-arch", PY + ["-n", "cfg-app"], tree=["cfg-app"], files=["cfg-app/template.yaml"],
                        covers=["mode:samconfig-values"], **C), "samconfig.toml"),
      'version = 0.1\n[default.init.parameters]\narchitecture = "arm64"\n')
