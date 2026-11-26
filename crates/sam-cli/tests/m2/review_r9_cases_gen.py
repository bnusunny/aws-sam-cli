"""Review r9/langext-build: extra `sam build --language-extensions` M2 cases beyond upstream's
testdata (nested ForEach over parameter lists, compound and colliding dynamic CodeUri, mixed
plain + ForEach resources, layers inside ForEach, --build-dir/--base-dir, --parallel/--cached).

    python3 -I review_r9_cases_gen.py crates/sam-cli/tests/m2/cases/build

Then record expected.json with `oracle.sh review-r9-` and check with `m2 check review-r9-`."""
import json, os, shutil, sys

cases = sys.argv[1]
HANDLER = 'def handler(event, context):\n    return {"from": "%s"}\n'
HDR = """AWSTemplateFormatVersion: '2010-09-09'
Transform:
  - AWS::LanguageExtensions
  - AWS::Serverless-2016-10-31
"""


def case(name, template, code_dirs, args, files, extra=None, tmpl_path="template.yaml"):
    c = os.path.join(cases, name)
    shutil.rmtree(c, ignore_errors=True)
    inp = os.path.join(c, "input")
    os.makedirs(os.path.dirname(os.path.join(inp, tmpl_path)), exist_ok=True)
    with open(os.path.join(inp, tmpl_path), "w") as f:
        f.write(HDR + template)
    for d in code_dirs:
        os.makedirs(os.path.join(inp, d), exist_ok=True)
        with open(os.path.join(inp, d, "main.py"), "w") as f:
            f.write(HANDLER % d)
    spec = {"args": ["build"] + args, "requires": ["python3.12"], "files": files,
            "covers": ["mode:language-extensions"],
            "note": "review r9/langext-build: extra case beyond upstream testdata"}
    spec.update(extra or {})
    with open(os.path.join(c, "case.json"), "w") as f:
        json.dump(spec, f, indent=2)
        f.write("\n")


# 1. Nested ForEach, outer over a CommaDelimitedList parameter (overridden), inner static list.
#    Compound dynamic CodeUri (${Env}/${Svc}), a colliding second dynamic CodeUri (${Svc}),
#    and a static CodeUri in the nested body.
case("review-r9-nested-param-compound", """Parameters:
  Envs:
    Type: CommaDelimitedList
    Default: dev,prod
Globals:
  Function:
    Runtime: python3.12
    Handler: main.handler
Resources:
  Fn::ForEach::EnvLoop:
    - Env
    - !Ref Envs
    - Fn::ForEach::Svcs:
        - Svc
        - [Users, Orders]
        - ${Env}${Svc}Api:
            Type: AWS::Serverless::Function
            Properties:
              CodeUri: src/${Env}/${Svc}
          ${Env}${Svc}Worker:
            Type: AWS::Serverless::Function
            Properties:
              CodeUri: svc/${Svc}
          ${Env}${Svc}Shared:
            Type: AWS::Serverless::Function
            Properties:
              CodeUri: shared/
""", ["src/qa/Users", "src/qa/Orders", "src/prod/Users", "src/prod/Orders",
      "svc/Users", "svc/Orders", "shared"],
     ["--parameter-overrides", "Envs=qa,prod", "--language-extensions"],
     [".aws-sam/build/template.yaml", ".aws-sam/build/qaUsersApi/main.py",
      ".aws-sam/build/prodOrdersApi/main.py", ".aws-sam/build/qaOrdersWorker/main.py",
      ".aws-sam/build/prodUsersShared/main.py"])

# 2. Three-level nesting; CodeUri references the outermost and innermost vars only.
case("review-r9-nested-three-level", """Resources:
  Fn::ForEach::A:
    - X
    - [a1, a2]
    - Fn::ForEach::B:
        - Y
        - [b1]
        - Fn::ForEach::C:
            - Z
            - [c1, c2]
            - Fn${X}${Y}${Z}:
                Type: AWS::Serverless::Function
                Properties:
                  Runtime: python3.12
                  Handler: main.handler
                  CodeUri: code/${X}-${Z}
""", ["code/a1-c1", "code/a1-c2", "code/a2-c1", "code/a2-c2"],
     ["--language-extensions"],
     [".aws-sam/build/template.yaml", ".aws-sam/build/Fna2b1c2/main.py"])

# 3. Mixed plain + ForEach resources, layers inside ForEach (dynamic and static ContentUri),
#    the template's own Mappings (generated ones are appended), Globals CodeUri used by a
#    ForEach body with no CodeUri of its own.
case("review-r9-mixed-layers", """Mappings:
  Own:
    k:
      v: x
Parameters:
  Names:
    Type: CommaDelimitedList
    Default: Alpha,Beta
Globals:
  Function:
    Runtime: python3.12
    Handler: main.handler
    CodeUri: globalsrc/
Resources:
  Plain:
    Type: AWS::Serverless::Function
    Properties:
      CodeUri: plain/
      Layers: [!Ref CommonLayer]
  CommonLayer:
    Type: AWS::Serverless::LayerVersion
    Properties:
      ContentUri: layers/common
      CompatibleRuntimes: [python3.12]
    Metadata:
      BuildMethod: python3.12
  Fn::ForEach::Fns:
    - Name
    - !Ref Names
    - ${Name}Fn:
        Type: AWS::Serverless::Function
        Properties:
          CodeUri: fn/${Name}
          Layers:
            - !Ref CommonLayer
            - !Ref ${Name}Layer
      ${Name}Layer:
        Type: AWS::Serverless::LayerVersion
        Properties:
          ContentUri: layers/${Name}
          CompatibleRuntimes: [python3.12]
        Metadata:
          BuildMethod: python3.12
      ${Name}StaticLayer:
        Type: AWS::Serverless::LayerVersion
        Properties:
          ContentUri: layers/common
        Metadata:
          BuildMethod: python3.12
  Fn::ForEach::G:
    - G
    - [One, Two]
    - ${G}GlobalFn:
        Type: AWS::Serverless::Function
        Properties:
          MemorySize: 256
""", ["plain", "layers/common", "fn/Alpha", "fn/Beta", "layers/Alpha", "layers/Beta",
      "globalsrc"],
     ["--language-extensions"],
     [".aws-sam/build/template.yaml", ".aws-sam/build/Plain/main.py",
      ".aws-sam/build/BetaFn/main.py", ".aws-sam/build/AlphaLayer/python/main.py",
      ".aws-sam/build/CommonLayer/python/main.py", ".aws-sam/build/OneGlobalFn/main.py"])

# 4. --build-dir and --base-dir with the template in a subdirectory.
case("review-r9-build-dir-base-dir", """Resources:
  Fn::ForEach::Fns:
    - Name
    - [Alpha, Beta]
    - ${Name}Fn:
        Type: AWS::Serverless::Function
        Properties:
          Runtime: python3.12
          Handler: main.handler
          CodeUri: ${Name}/
      ${Name}Static:
        Type: AWS::Serverless::Function
        Properties:
          Runtime: python3.12
          Handler: main.handler
          CodeUri: common/
""", ["code/Alpha", "code/Beta", "code/common"],
     ["-t", "tmpl/template.yaml", "--base-dir", "code", "--build-dir", "out/build",
      "--language-extensions"],
     ["out/build/template.yaml", "out/build/AlphaFn/main.py", "out/build/BetaStatic/main.py"],
     {"covers": ["mode:language-extensions", "mode:build-dir"]}, tmpl_path="tmpl/template.yaml")

PARALLEL_T = """Resources:
  Fn::ForEach::Fns:
    - Name
    - [Alpha, Beta, Gamma]
    - ${Name}Fn:
        Type: AWS::Serverless::Function
        Properties:
          Runtime: python3.12
          Handler: main.handler
          CodeUri: fn/${Name}
"""
PFILES = [".aws-sam/build/template.yaml", ".aws-sam/build/GammaFn/main.py"]
# 5. --parallel (log order is scheduling-dependent upstream: stderr not compared).
case("review-r9-parallel", PARALLEL_T, ["fn/Alpha", "fn/Beta", "fn/Gamma"],
     ["--parallel", "--language-extensions"], PFILES, {"ignore_stderr": True})
# 6. --parallel --cached together.
case("review-r9-parallel-cached", PARALLEL_T, ["fn/Alpha", "fn/Beta", "fn/Gamma"],
     ["--parallel", "--cached", "--language-extensions"], PFILES,
     {"ignore_stderr": True, "gap": "--cached is refused by sam-rs build (REFUSED_MODES)"})

# 7. Control for 4: the same --build-dir/--base-dir layout without Language Extensions.

case("review-r9-build-dir-base-dir-nole", """Resources:
  AlphaFn:
    Type: AWS::Serverless::Function
    Properties:
      Runtime: python3.12
      Handler: main.handler
      CodeUri: Alpha/
""", ["code/Alpha"],
     ["-t", "tmpl/template.yaml", "--base-dir", "code", "--build-dir", "out/build"],
     ["out/build/template.yaml", "out/build/AlphaFn/main.py"],
     {"covers": ["mode:build-dir"]}, tmpl_path="tmpl/template.yaml")

# 8. Building one expanded function by its logical id: only its mapping entry is written.
case("review-r9-single-resource", PARALLEL_T, ["fn/Alpha", "fn/Beta", "fn/Gamma"],
     ["BetaFn", "--language-extensions"],
     [".aws-sam/build/template.yaml", ".aws-sam/build/BetaFn/main.py"])

# 9. Fix for F2 (--base-dir): a layer ContentUri and a function Layers reference resolve against
#    --base-dir too (SamLayerProvider / _locate_layer_from_ref with use_raw_codeuri).
case("fix-r9-base-dir-layer", """Resources:
  LibLayer:
    Type: AWS::Serverless::LayerVersion
    Properties:
      ContentUri: lib/
    Metadata:
      BuildMethod: python3.12
  AlphaFn:
    Type: AWS::Serverless::Function
    Properties:
      Runtime: python3.12
      Handler: main.handler
      CodeUri: Alpha/
      Layers:
        - !Ref LibLayer
""", ["code/Alpha", "code/lib"],
     ["-t", "tmpl/template.yaml", "--base-dir", "code", "--build-dir", "out/build"],
     ["out/build/template.yaml", "out/build/AlphaFn/main.py", "out/build/LibLayer/python/main.py"],
     {"covers": ["mode:build-dir", "mode:layer"],
      "note": "fix r9/langext-build F2: --base-dir with a layer"}, tmpl_path="tmpl/template.yaml")
