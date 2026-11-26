"""Reviewer's own differential cases for cfn-language-extensions (independent of gen_fuzz.py).

    python3 gen_review_cases.py <out_dir> [fuzz_count]

Writes `<id>.json` = {"template", "parameters"?, "pseudo"?, "mode"?, "api"?, "expect"}.
`hand-*`: targeted cases (nested loops, collections from Ref/Split/GetAZs/FindInMap/params,
&{} / ${} substitution, Outputs, Fn::Length, Fn::ToJsonString, FindInMap DefaultValue,
DeletionPolicy/UpdateReplacePolicy intrinsics, Conditions, invalid loops, deep nesting).
`tree-*`: a structural fuzzer that builds random intrinsic trees from a pool of function
names and argument shapes, valid or not (expect "unknown": only identity with Python counts).
Pure stdlib.
"""

import json
import os
import random
import sys

LE = "AWS::LanguageExtensions"
CASES = {}


def case(name, template, expect="ok", **kw):
    t = {"AWSTemplateFormatVersion": "2010-09-09", "Transform": LE}
    t.update(template)
    CASES["hand-" + name] = dict(template=t, expect=expect, **kw)


def topic(props=None, **attrs):
    r = {"Type": "AWS::SNS::Topic"}
    r.update(attrs)
    if props is not None:
        r["Properties"] = props
    return r


CDL = {"Names": {"Type": "CommaDelimitedList", "Default": "Alpha, Beta,Gamma"}}
LST = {"Names": {"Type": "List<String>", "Default": "a,b"}}

# --- nested Fn::ForEach -----------------------------------------------------------------
case("nested2", {"Resources": {"Fn::ForEach::Outer": ["Env", ["Dev", "Prod"], {
    "Fn::ForEach::Inner": ["Svc", ["Api", "Worker"], {
        "${Env}${Svc}Topic": topic({"TopicName": {"Fn::Sub": "${Env}-${Svc}"}})}]}]}})
case("nested3-outputs", {"Resources": {"T": topic()}, "Outputs": {"Fn::ForEach::A": ["X", ["1", "2"], {
    "Fn::ForEach::B": ["Y", ["a", "b"], {"Fn::ForEach::C": ["Z", ["p", "q"], {
        "O${X}${Y}${Z}": {"Value": {"Fn::Join": ["-", ["${X}", {"Ref": "Y"}, "${Z}"]]}}}]}]}]}})
case("nested-inner-uses-outer", {"Resources": {"Fn::ForEach::Outer": ["Env", ["a,b", "c"], {
    "Fn::ForEach::Inner": ["Item", {"Fn::Split": [",", {"Ref": "Env"}]}, {"T${Item}": topic()}]}]}})
case("nested-inner-ref-outer-as-list", {"Resources": {"Fn::ForEach::Outer": ["Env", ["a", "b"], {
    "Fn::ForEach::Inner": ["Item", [{"Ref": "Env"}, "z"], {"T${Env}${Item}": topic()}]}]}})
case("nested-depth6", {"Resources": {"Fn::ForEach::L1": ["A", ["1"], {"Fn::ForEach::L2": ["B", ["2"], {
    "Fn::ForEach::L3": ["C", ["3"], {"Fn::ForEach::L4": ["D", ["4"], {"Fn::ForEach::L5": ["E", ["5"], {
        "Fn::ForEach::L6": ["F", ["6"], {"T${A}${B}${C}${D}${E}${F}": topic()}]}]}]}]}]}]}}, expect="unknown")
case("nested-dup-identifier", {"Resources": {"Fn::ForEach::Outer": ["X", ["a"], {
    "Fn::ForEach::Inner": ["X", ["b"], {"T${X}": topic()}]}]}}, expect="error")
case("nested-dup-loopname", {"Resources": {"Fn::ForEach::Same": ["X", ["a"], {
    "Fn::ForEach::Same": ["Y", ["b"], {"T${X}${Y}": topic()}]}]}}, expect="unknown")

# --- collections ------------------------------------------------------------------------
case("coll-ref-cdl-default", {"Parameters": CDL, "Resources": {"Fn::ForEach::L": ["N", {"Ref": "Names"}, {"${N}": topic()}]}})
case("coll-ref-cdl-override", {"Parameters": CDL, "Resources": {"Fn::ForEach::L": ["N", {"Ref": "Names"}, {"${N}": topic()}]}},
     parameters={"Names": "x, y ,z"})
case("coll-ref-cdl-override-list", {"Parameters": CDL, "Resources": {"Fn::ForEach::L": ["N", {"Ref": "Names"}, {"${N}": topic()}]}},
     parameters={"Names": ["p", "q"]})
case("coll-ref-list-string", {"Parameters": LST, "Resources": {"Fn::ForEach::L": ["N", {"Ref": "Names"}, {"${N}": topic()}]}})
case("coll-ref-list-number", {"Parameters": {"Ns": {"Type": "List<Number>", "Default": "1,2,30"}},
     "Resources": {"Fn::ForEach::L": ["N", {"Ref": "Ns"}, {"T${N}": topic()}]}})
case("coll-ref-ssm-list", {"Parameters": {"Ns": {"Type": "AWS::SSM::Parameter::Value<List<String>>", "Default": "/a/b"}},
     "Resources": {"Fn::ForEach::L": ["N", {"Ref": "Ns"}, {"T${N}": topic()}]}}, expect="unknown")
case("coll-ref-string-param", {"Parameters": {"S": {"Type": "String", "Default": "a,b"}},
     "Resources": {"Fn::ForEach::L": ["N", {"Ref": "S"}, {"T${N}": topic()}]}}, expect="unknown")
case("coll-ref-no-default", {"Parameters": {"Names": {"Type": "CommaDelimitedList"}},
     "Resources": {"Fn::ForEach::L": ["N", {"Ref": "Names"}, {"T${N}": topic()}]}}, expect="error")
case("coll-ref-unknown-param", {"Resources": {"Fn::ForEach::L": ["N", {"Ref": "Nope"}, {"T${N}": topic()}]}}, expect="error")
case("coll-split", {"Resources": {"Fn::ForEach::L": ["N", {"Fn::Split": ["|", "a|b|c"]}, {"T${N}": topic()}]}})
case("coll-split-ref", {"Parameters": {"S": {"Type": "String", "Default": "a;b"}},
     "Resources": {"Fn::ForEach::L": ["N", {"Fn::Split": [";", {"Ref": "S"}]}, {"T${N}": topic()}]}})
case("coll-split-empty-items", {"Resources": {"Fn::ForEach::L": ["N", {"Fn::Split": [",", "a,,b"]}, {"T${N}": topic()}]}}, expect="unknown")
case("coll-getazs-partial", {"Resources": {"Fn::ForEach::L": ["N", {"Fn::GetAZs": ""}, {"T${N}": topic()}]}}, expect="unknown")
case("coll-getazs-full", {"Resources": {"Fn::ForEach::L": ["N", {"Fn::GetAZs": {"Ref": "AWS::Region"}}, {"T${N}": topic()}]}},
     mode="full", pseudo={"region": "us-west-2", "account_id": "123456789012"}, expect="unknown")
case("coll-findinmap", {"Mappings": {"M": {"K": {"V": ["a", "b"]}}},
     "Resources": {"Fn::ForEach::L": ["N", {"Fn::FindInMap": ["M", "K", "V"]}, {"T${N}": topic()}]}})
case("coll-findinmap-default", {"Mappings": {"M": {"K": {"V": ["a"]}}},
     "Resources": {"Fn::ForEach::L": ["N", {"Fn::FindInMap": ["M", "K", "Missing", {"DefaultValue": ["d1", "d2"]}]}, {"T${N}": topic()}]}})
case("coll-findinmap-ref-key", {"Parameters": {"E": {"Type": "String", "Default": "prod"}},
     "Mappings": {"M": {"prod": {"V": ["x", "y"]}}},
     "Resources": {"Fn::ForEach::L": ["N", {"Fn::FindInMap": ["M", {"Ref": "E"}, "V"]}, {"T${N}": topic()}]}})
case("coll-if", {"Conditions": {"C": {"Fn::Equals": ["a", "a"]}},
     "Resources": {"Fn::ForEach::L": ["N", {"Fn::If": ["C", ["a"], ["b", "c"]]}, {"T${N}": topic()}]}})
case("coll-string", {"Resources": {"Fn::ForEach::L": ["N", "abc", {"T${N}": topic()}]}}, expect="error")
case("coll-dict", {"Resources": {"Fn::ForEach::L": ["N", {"a": 1}, {"T${N}": topic()}]}}, expect="error")
case("coll-number", {"Resources": {"Fn::ForEach::L": ["N", 3, {"T${N}": topic()}]}}, expect="error")
case("coll-null", {"Resources": {"Fn::ForEach::L": ["N", None, {"T${N}": topic()}]}}, expect="error")
case("coll-item-dict", {"Resources": {"Fn::ForEach::L": ["N", ["a", {"b": 1}], {"T${N}": topic()}]}}, expect="unknown")
case("coll-item-list", {"Resources": {"Fn::ForEach::L": ["N", ["a", ["b"]], {"T${N}": topic()}]}}, expect="unknown")
case("coll-empty", {"Resources": {"X": topic(), "Fn::ForEach::L": ["N", [], {"T${N}": topic()}]}})
case("coll-dup-values", {"Resources": {"Fn::ForEach::L": ["N", ["a", "a"], {"T${N}": topic()}]}}, expect="unknown")
case("coll-mixed-scalars", {"Resources": {"Fn::ForEach::L": ["N", [1, True, 2.5, "s", -0.0, 1e20], {"T${N}": topic({"V": "${N}", "R": {"Ref": "N"}})}]}}, expect="unknown")
case("coll-unicode", {"Resources": {"Fn::ForEach::L": ["N", ["é", "日本"], {"T&{N}": topic({"V": "${N}"})}]}}, expect="unknown")

# --- identifier substitution ------------------------------------------------------------
case("amp-key", {"Resources": {"Fn::ForEach::L": ["N", ["a-b.c", "d_e", "f/g"], {"T&{N}": topic({"V": "${N}"})}]}})
case("amp-in-value", {"Resources": {"Fn::ForEach::L": ["N", ["a-b"], {"T&{N}": topic({"V": "&{N}", "S": {"Fn::Sub": "&{N}-${N}"}})}]}}, expect="unknown")
case("dollar-key-nonalnum", {"Resources": {"Fn::ForEach::L": ["N", ["a-b"], {"T${N}": topic()}]}}, expect="unknown")
case("sub-vars-map", {"Resources": {"Fn::ForEach::L": ["N", ["a"], {"T${N}": topic({
    "V": {"Fn::Sub": ["${N}-${X}-${!Lit}-${AWS::Region}", {"X": {"Ref": "N"}}]}})}]}}, pseudo={"region": "eu-west-1", "account_id": "1"})
case("sub-shadow", {"Resources": {"Fn::ForEach::L": ["N", ["a"], {"T${N}": topic({
    "V": {"Fn::Sub": ["${N}", {"N": "shadow"}]}})}]}}, expect="unknown")
case("ident-no-use-in-key", {"Resources": {"Fn::ForEach::L": ["N", ["a", "b"], {"Static": topic()}]}}, expect="error")
case("ident-partial-match", {"Resources": {"Fn::ForEach::L": ["N", ["a"], {"T${N}${NN}${ N}": topic({"V": "${NN}"})}]}}, expect="unknown")
case("ident-ref-in-getatt", {"Resources": {"Fn::ForEach::L": ["N", ["a"], {"T${N}": topic({"V": {"Fn::GetAtt": ["${N}Res", "Arn"]}})}]}})

# --- Outputs ----------------------------------------------------------------------------
case("outputs-foreach", {"Resources": {"Fn::ForEach::R": ["N", ["a", "b"], {"T${N}": topic()}]},
                         "Outputs": {"Fn::ForEach::O": ["N", ["a", "b"], {"${N}Arn": {
                             "Value": {"Ref": {"Fn::Sub": "T${N}"}}, "Export": {"Name": {"Fn::Sub": "${AWS::StackName}-${N}"}}}}]}})
case("outputs-key-collides", {"Resources": {"T": topic()}, "Outputs": {"aOut": {"Value": "x"},
     "Fn::ForEach::O": ["N", ["a"], {"${N}Out": {"Value": "y"}}]}}, expect="error")
case("outputs-ref-ident", {"Resources": {"T": topic()}, "Outputs": {
    "Fn::ForEach::O": ["N", ["a"], {"${N}Out": {"Value": {"Ref": "N"}, "Condition": "C${N}"}}]}}, expect="unknown")

# --- Fn::Length -------------------------------------------------------------------------
case("len-ref", {"Parameters": CDL, "Resources": {"T": topic({"N": {"Fn::Length": {"Ref": "Names"}}})}})
case("len-split", {"Resources": {"T": topic({"N": {"Fn::Length": {"Fn::Split": [",", "a,b,c,d"]}}})}})
case("len-if", {"Conditions": {"C": {"Fn::Equals": [1, 2]}},
     "Resources": {"T": topic({"N": {"Fn::Length": {"Fn::If": ["C", [1], [1, 2]]}}})}})
case("len-findinmap", {"Mappings": {"M": {"K": {"V": [1, 2, 3]}}},
     "Resources": {"T": topic({"N": {"Fn::Length": {"Fn::FindInMap": ["M", "K", "V"]}}})}})
case("len-getazs", {"Resources": {"T": topic({"N": {"Fn::Length": {"Fn::GetAZs": ""}}})}}, expect="unknown")
case("len-string", {"Resources": {"T": topic({"N": {"Fn::Length": "abc"}})}}, expect="error")
case("len-nested-intrinsics-in-list", {"Resources": {"T": topic({"N": {"Fn::Length": [{"Ref": "AWS::Region"}, {"Fn::GetAtt": ["X", "Y"]}]}})}})
case("len-of-len", {"Resources": {"T": topic({"N": {"Fn::Length": {"Fn::Length": [1]}}})}}, expect="error")
case("len-in-foreach-coll", {"Resources": {"Fn::ForEach::L": ["N", [{"Fn::Length": [1, 2]}], {"T${N}": topic()}]}}, expect="unknown")

# --- Fn::ToJsonString -------------------------------------------------------------------
case("tojson-nested", {"Parameters": {"P": {"Type": "String", "Default": "v\"q"}},
     "Conditions": {"C": {"Fn::Equals": [{"Ref": "P"}, "v\"q"]}},
     "Resources": {"T": topic({"J": {"Fn::ToJsonString": {"a": {"Ref": "P"}, "b": {"Fn::Sub": "${P}-${AWS::Region}"},
                                                          "c": {"Fn::Join": ["", ["x", {"Ref": "P"}]]},
                                                          "d": {"Fn::If": ["C", [1, 2.5, True, None], "no"]},
                                                          "e": {"Fn::Length": [1, 2]}, "é": "ü"}}})}},
     pseudo={"region": "us-east-1", "account_id": "1"})
case("tojson-getatt-preserved", {"Resources": {"T": topic({"J": {"Fn::ToJsonString": [{"Fn::GetAtt": ["A", "Arn"]}, {"Ref": "A"}]}}),
                                               "A": topic()}})
case("tojson-string", {"Resources": {"T": topic({"J": {"Fn::ToJsonString": "s"}})}}, expect="unknown")
case("tojson-novalue", {"Resources": {"T": topic({"J": {"Fn::ToJsonString": {"a": {"Ref": "AWS::NoValue"}, "b": 1}}})}}, expect="unknown")
case("tojson-in-foreach", {"Resources": {"Fn::ForEach::L": ["N", ["a", "b"], {"T${N}": topic({"J": {"Fn::ToJsonString": {"k": "${N}", "r": {"Ref": "N"}}}})}]}})

# --- Fn::FindInMap DefaultValue ---------------------------------------------------------
M = {"M": {"prod": {"Size": "large", "L": [1, 2]}}}
case("fim-hit", {"Mappings": M, "Resources": {"T": topic({"V": {"Fn::FindInMap": ["M", "prod", "Size", {"DefaultValue": "d"}]}})}})
case("fim-miss-2nd", {"Mappings": M, "Resources": {"T": topic({"V": {"Fn::FindInMap": ["M", "dev", "Size", {"DefaultValue": "d"}]}})}})
case("fim-miss-map", {"Mappings": M, "Resources": {"T": topic({"V": {"Fn::FindInMap": ["Nope", "dev", "Size", {"DefaultValue": "d"}]}})}}, expect="unknown")
case("fim-default-intrinsic", {"Mappings": M, "Resources": {"T": topic({"V": {"Fn::FindInMap": ["M", "dev", "Size", {"DefaultValue": {"Fn::Sub": "${AWS::Region}-x"}}]}})}},
     pseudo={"region": "ap-south-1", "account_id": "1"})
case("fim-default-list", {"Mappings": M, "Resources": {"T": topic({"V": {"Fn::FindInMap": ["M", "x", "L", {"DefaultValue": [3]}]}})}})
case("fim-miss-no-default", {"Mappings": M, "Resources": {"T": topic({"V": {"Fn::FindInMap": ["M", "dev", "Size"]}})}}, expect="error")
case("fim-bad-default-key", {"Mappings": M, "Resources": {"T": topic({"V": {"Fn::FindInMap": ["M", "dev", "Size", {"Default": "d"}]}})}}, expect="unknown")
case("fim-ref-keys", {"Parameters": {"E": {"Type": "String", "Default": "dev"}}, "Mappings": M,
     "Resources": {"T": topic({"V": {"Fn::FindInMap": ["M", {"Ref": "E"}, "Size", {"DefaultValue": "small"}]}})}})
case("fim-five-args", {"Mappings": M, "Resources": {"T": topic({"V": {"Fn::FindInMap": ["M", "a", "b", {"DefaultValue": 1}, 5]}})}}, expect="error")

# --- policies ---------------------------------------------------------------------------
PP = {"Pol": {"Type": "String", "Default": "Retain", "AllowedValues": ["Retain", "Delete", "Snapshot"]}}
case("pol-ref", {"Parameters": PP, "Resources": {"T": topic(DeletionPolicy={"Ref": "Pol"}, UpdateReplacePolicy={"Ref": "Pol"})}})
case("pol-ref-override", {"Parameters": PP, "Resources": {"T": topic(DeletionPolicy={"Ref": "Pol"})}}, parameters={"Pol": "Delete"})
case("pol-if", {"Conditions": {"C": {"Fn::Equals": ["a", "b"]}},
     "Resources": {"T": topic(DeletionPolicy={"Fn::If": ["C", "Retain", "Delete"]})}})
case("pol-findinmap", {"Mappings": {"P": {"x": {"y": "Snapshot"}}}, "Resources": {"T": topic(UpdateReplacePolicy={"Fn::FindInMap": ["P", "x", "y"]})}})
case("pol-sub", {"Parameters": PP, "Resources": {"T": topic(DeletionPolicy={"Fn::Sub": "${Pol}"})}}, expect="unknown")
case("pol-getatt", {"Resources": {"T": topic(DeletionPolicy={"Fn::GetAtt": ["A", "B"]})}}, expect="error")
case("pol-invalid-literal", {"Resources": {"T": topic(DeletionPolicy="Foo")}}, expect="unknown")
case("pol-list", {"Resources": {"T": topic(DeletionPolicy=["Retain"])}}, expect="unknown")
case("pol-in-foreach", {"Parameters": PP, "Resources": {"Fn::ForEach::L": ["N", ["a", "Retain"], {"T${N}": topic(DeletionPolicy={"Ref": "Pol"}, UpdateReplacePolicy="${N}")}]}}, expect="unknown")
case("pol-novalue", {"Resources": {"T": topic(DeletionPolicy={"Ref": "AWS::NoValue"})}}, expect="error")
case("pol-condition-false-ref", {"Parameters": PP, "Conditions": {"C": {"Fn::Equals": [1, 2]}},
     "Resources": {"T": topic(DeletionPolicy={"Ref": "Pol"}, Condition="C")}}, expect="unknown")

# --- Conditions -------------------------------------------------------------------------
case("cond-ops", {"Parameters": {"E": {"Type": "String", "Default": "prod"}},
     "Conditions": {"IsProd": {"Fn::Equals": [{"Ref": "E"}, "prod"]}, "NotProd": {"Fn::Not": [{"Condition": "IsProd"}]},
                    "Both": {"Fn::And": [{"Condition": "IsProd"}, {"Fn::Or": [{"Condition": "NotProd"}, {"Fn::Equals": ["a", "a"]}]}]}},
     "Resources": {"T": topic({"A": {"Fn::If": ["Both", "y", "n"]}, "B": {"Fn::If": ["NotProd", "y", {"Ref": "AWS::NoValue"}]}})}})
case("cond-cycle", {"Conditions": {"A": {"Condition": "B"}, "B": {"Fn::Not": [{"Condition": "A"}]}},
     "Resources": {"T": topic({"V": {"Fn::If": ["A", 1, 2]}})}}, expect="error")
case("cond-self", {"Conditions": {"A": {"Fn::Not": [{"Condition": "A"}]}}, "Resources": {"T": topic({"V": {"Fn::If": ["A", 1, 2]}})}}, expect="error")
case("cond-missing", {"Resources": {"T": topic({"V": {"Fn::If": ["Nope", 1, 2]}})}}, expect="error")
case("cond-foreach-section", {"Conditions": {"Fn::ForEach::C": ["N", ["a", "b"], {"Is${N}": {"Fn::Equals": ["${N}", "a"]}}]},
     "Resources": {"Fn::ForEach::R": ["N", ["a", "b"], {"T${N}": topic({"V": {"Fn::If": ["Is${N}", "yes", "no"]}}, Condition="Is${N}")}]}})
case("cond-equals-arity", {"Conditions": {"A": {"Fn::Equals": ["a"]}}, "Resources": {"T": topic({"V": {"Fn::If": ["A", 1, 2]}})}}, expect="error")
case("cond-and-one", {"Conditions": {"A": {"Fn::And": [{"Fn::Equals": [1, 1]}]}}, "Resources": {"T": topic({"V": {"Fn::If": ["A", 1, 2]}})}}, expect="unknown")
case("cond-long-chain", {"Conditions": dict([("C0", {"Fn::Equals": [1, 1]})] + [(f"C{i}", {"Fn::Not": [{"Condition": f"C{i-1}"}]}) for i in range(1, 60)]),
     "Resources": {"T": topic({"V": {"Fn::If": ["C59", 1, 2]}})}})

# --- invalid loops / collisions ---------------------------------------------------------
case("collide-existing", {"Resources": {"Ta": topic(), "Fn::ForEach::L": ["N", ["a"], {"T${N}": topic()}]}}, expect="error")
case("collide-two-loops", {"Resources": {"Fn::ForEach::L1": ["N", ["a"], {"T${N}": topic()}], "Fn::ForEach::L2": ["M", ["a"], {"T${M}": topic()}]}}, expect="error")
case("ident-is-param", {"Parameters": {"N": {"Type": "String", "Default": "x"}}, "Resources": {"Fn::ForEach::L": ["N", ["a"], {"T${N}": topic()}]}}, expect="error")
case("ident-equals-loopname", {"Resources": {"Fn::ForEach::N": ["N", ["a"], {"T${N}": topic()}]}}, expect="unknown")
case("ident-is-resource", {"Resources": {"N": topic(), "Fn::ForEach::L": ["N", ["a"], {"T${N}": topic()}]}}, expect="unknown")
case("ident-pseudo", {"Resources": {"Fn::ForEach::L": ["AWS::Region", ["a"], {"T${AWS::Region}": topic()}]}}, expect="unknown")
case("layout-2", {"Resources": {"Fn::ForEach::L": ["N", ["a"]]}}, expect="error")
case("layout-body-list", {"Resources": {"Fn::ForEach::L": ["N", ["a"], [1]]}}, expect="error")
case("layout-not-list", {"Resources": {"Fn::ForEach::L": {"N": ["a"]}}}, expect="error")
case("loopname-empty", {"Resources": {"Fn::ForEach::": ["N", ["a"], {"T${N}": topic()}]}}, expect="unknown")
case("foreach-in-properties", {"Resources": {"T": topic({"Fn::ForEach::P": ["N", ["A", "B"], {"Prop${N}": "${N}"}]})}})
case("foreach-in-list-value", {"Resources": {"T": topic({"L": [{"Fn::ForEach::P": ["N", ["A"], {"K${N}": 1}]}]})}}, expect="unknown")
case("foreach-in-parameters", {"Parameters": {"Fn::ForEach::P": ["N", ["A"], {"P${N}": {"Type": "String"}}]}, "Resources": {"T": topic()}}, expect="unknown")
case("foreach-in-mappings", {"Mappings": {"Fn::ForEach::P": ["N", ["A"], {"M${N}": {"a": {"b": 1}}}]}, "Resources": {"T": topic()}}, expect="unknown")
case("foreach-type-intrinsic", {"Resources": {"Fn::ForEach::L": ["N", ["SNS", "SQS"], {"T${N}": {"Type": "AWS::${N}::Topic"}}]}}, expect="unknown")
case("resources-null", {"Resources": None}, expect="error")
case("resources-list", {"Resources": []}, expect="unknown")
case("no-transform-foreach", {"Resources": {"Fn::ForEach::L": ["N", ["a"], {"T${N}": topic()}]}}, api="expand", expect="unknown")
case("expand-codeuri-dynamic", {"Transform": [LE, "AWS::Serverless-2016-10-31"], "Parameters": CDL,
     "Resources": {"Fn::ForEach::Fns": ["N", {"Ref": "Names"}, {"${N}Fn": {"Type": "AWS::Serverless::Function",
                   "Properties": {"CodeUri": "./src/${N}", "Handler": "app.h", "Runtime": "python3.12"}}}]}},
     api="expand", parameters={"AWS::Region": "us-east-1"})
case("expand-codeuri-nested", {"Transform": [LE, "AWS::Serverless-2016-10-31"],
     "Resources": {"Fn::ForEach::Env": ["E", ["dev", "prod"], {"Fn::ForEach::Svc": ["S", ["a", "b"], {"${E}${S}Fn": {"Type": "AWS::Serverless::Function",
                   "Properties": {"CodeUri": "./${E}/${S}", "Handler": "app.h", "Runtime": "python3.12"}}}]}]}},
     api="expand")
case("expand-layer-image", {"Transform": [LE, "AWS::Serverless-2016-10-31"],
     "Resources": {"Fn::ForEach::L": ["N", ["a", "b"], {"${N}Layer": {"Type": "AWS::Serverless::LayerVersion", "Properties": {"ContentUri": "layers/${N}"}},
                                                        "${N}Img": {"Type": "AWS::Serverless::Function", "Properties": {"PackageType": "Image", "ImageUri": "repo:${N}"}}}]}},
     api="expand")

# --- recursion / size -------------------------------------------------------------------
def deep(depth, leaf, wrap):
    v = leaf
    for _ in range(depth):
        v = wrap(v)
    return v


for d in (20, 40):
    case(f"deep-select-{d}", {"Resources": {"T": topic({"V": deep(d, ["x"], lambda v: {"Fn::Select": [0, [v]]})})}}, expect="unknown")
    case(f"deep-list-{d}", {"Resources": {"T": topic({"V": deep(d, "x", lambda v: [v])})}}, expect="unknown")
    case(f"deep-tojson-{d}", {"Resources": {"T": topic({"V": {"Fn::ToJsonString": deep(d, {"a": 1}, lambda v: {"k": v})}})}}, expect="unknown")
case("deep-foreach-12", {"Resources": deep(12, {"T" + "".join("${I%d}" % i for i in range(12)): topic()},
                                           lambda v, c=[12]: (c.__setitem__(0, c[0] - 1), {f"Fn::ForEach::L{c[0]}": [f"I{c[0]}", ["a"], v]})[1])}, expect="unknown")
case("wide-product", {"Resources": {"Fn::ForEach::A": ["X", [str(i) for i in range(30)], {"Fn::ForEach::B": ["Y", [str(i) for i in range(30)], {"T${X}x${Y}": topic()}]}]}})


# --- structural fuzzer ------------------------------------------------------------------
FNS = ["Ref", "Fn::Sub", "Fn::Join", "Fn::Split", "Fn::Select", "Fn::If", "Fn::FindInMap", "Fn::Length",
       "Fn::ToJsonString", "Fn::Base64", "Fn::GetAtt", "Fn::GetAZs", "Fn::Equals", "Fn::Not", "Fn::And",
       "Fn::Or", "Condition", "Fn::ImportValue", "Fn::Cidr", "Fn::ForEach::Z"]
SCALARS = ["a", "b", "", ",", "${X}", "&{X}", "${P}", "${AWS::Region}", "${!X}", "x,y", 0, 1, -1, 2.5, True, False, None,
           "AWS::NoValue", "AWS::Region", "AWS::AccountId", "AWS::Partition", "P", "L", "X", "M", "C", "T", "Arn", "0", "1"]


def rnd_value(r, depth):
    k = r.random()
    if depth <= 0 or k < 0.3:
        return r.choice(SCALARS)
    if k < 0.45:
        return [rnd_value(r, depth - 1) for _ in range(r.randrange(0, 4))]
    if k < 0.55:
        return {r.choice(["k", "${X}", "Value", "DefaultValue"]): rnd_value(r, depth - 1) for _ in range(r.randrange(1, 3))}
    fn = r.choice(FNS)
    shape = r.random()
    if shape < 0.6:
        arg = [rnd_value(r, depth - 1) for _ in range(r.choice([1, 2, 2, 3, 3, 4]))]
        if fn == "Fn::FindInMap" and r.random() < 0.5:
            arg = ["M", r.choice(["k1", "k2", "zz", {"Ref": "P"}]), r.choice(["v", "l", "q"])] + ([{"DefaultValue": rnd_value(r, 1)}] if r.random() < 0.5 else [])
        if fn == "Fn::If":
            arg = [r.choice(["C", "D", "Nope"]), rnd_value(r, depth - 1), rnd_value(r, depth - 1)]
    else:
        arg = rnd_value(r, depth - 1)
    return {fn: arg}


def rnd_template(r):
    t = {"AWSTemplateFormatVersion": "2010-09-09", "Transform": LE,
         "Parameters": {"P": {"Type": r.choice(["String", "CommaDelimitedList", "List<String>", "Number"]), "Default": r.choice(["a", "a,b", "1", ""])},
                        "L": {"Type": "CommaDelimitedList", "Default": "x,y"}},
         "Mappings": {"M": {"k1": {"v": "one", "l": ["p", "q"]}, "k2": {"v": 2, "l": []}}},
         "Conditions": {"C": {"Fn::Equals": [{"Ref": "P"}, "a"]}, "D": rnd_value(r, 2)},
         "Resources": {}}
    res = t["Resources"]
    for i in range(r.randrange(1, 4)):
        body = {"Type": "AWS::SNS::Topic", "Properties": {f"p{j}": rnd_value(r, 4) for j in range(r.randrange(1, 4))}}
        if r.random() < 0.2:
            body["DeletionPolicy"] = rnd_value(r, 2)
        if r.random() < 0.15:
            body["Condition"] = r.choice(["C", "D", "Nope"])
        if r.random() < 0.6:
            coll = r.choice([["a", "b"], {"Ref": "L"}, {"Ref": "P"}, rnd_value(r, 2), {"Fn::Split": [",", rnd_value(r, 1)]},
                             {"Fn::FindInMap": ["M", "k1", "l"]}])
            key = r.choice(["T${X}", "T&{X}", "T", "${X}"])
            if r.random() < 0.3:
                body = {"Fn::ForEach::In": ["Y", r.choice([["c"], {"Ref": "X"}, [{"Ref": "X"}]]), {key + "${Y}": body}]}
                res[f"Fn::ForEach::L{i}"] = ["X", coll, body]
            else:
                res[f"Fn::ForEach::L{i}"] = ["X", coll, {key: body}]
        else:
            res[f"R{i}"] = body
    if r.random() < 0.3:
        t["Outputs"] = {"O": {"Value": rnd_value(r, 3)}}
    return t


def wf_value(r, depth, ids):
    """A well-formed value: intrinsics with the right arity and argument kinds, so most
    templates expand and the success paths (values, key order, number text) are compared."""
    k = r.random()
    if depth <= 0 or k < 0.35:
        return r.choice(["a", "b-c", "é", 0, 7, 2.5, -0.0, 1e16, True, None] + ["${%s}" % i for i in ids] + ["&{%s}" % i for i in ids])
    if k < 0.45:
        return [wf_value(r, depth - 1, ids) for _ in range(r.randrange(0, 3))]
    if k < 0.5:
        return {"k": wf_value(r, depth - 1, ids), "${X}" if "X" in ids else "j": wf_value(r, depth - 1, ids)}
    lst = lambda: r.choice([["p", "q", "r"], {"Ref": "L"}, {"Fn::Split": [",", "u,v"]}, {"Fn::FindInMap": ["M", "k1", "l"]},
                            {"Fn::If": ["C", ["a"], ["b", "c"]]}])
    s = lambda: r.choice(["s", {"Ref": "AWS::Region"}, {"Ref": "P0"}] + [{"Ref": i} for i in ids])
    fn = r.choice(["Sub", "SubMap", "Join", "Select", "If", "FindInMap", "FindInMapDefault", "Length", "ToJsonString",
                   "Base64", "GetAtt", "Split", "RefNoValue", "Cidr", "ImportValue"])
    if fn == "Sub":
        return {"Fn::Sub": r.choice(["${P0}-${AWS::AccountId}", "x${!y}", "${R0.Arn}"] + ["${%s}z" % i for i in ids])}
    if fn == "SubMap":
        return {"Fn::Sub": ["${A}/${P0}", {"A": s()}]}
    if fn == "Join":
        return {"Fn::Join": [r.choice(["", "-", ","]), r.choice([lst(), [s(), wf_value(r, depth - 1, ids)]])]}
    if fn == "Select":
        return {"Fn::Select": [r.choice([0, 1, "0", {"Fn::Length": [1]}]), lst()]}
    if fn == "If":
        return {"Fn::If": [r.choice(["C", "D"]), wf_value(r, depth - 1, ids), wf_value(r, depth - 1, ids)]}
    if fn == "FindInMap":
        return {"Fn::FindInMap": ["M", r.choice(["k1", "k2", {"Ref": "K"}]), r.choice(["v", "l"])]}
    if fn == "FindInMapDefault":
        return {"Fn::FindInMap": ["M", r.choice(["k1", "nokey", {"Ref": "K"}]), r.choice(["v", "zz"]), {"DefaultValue": wf_value(r, depth - 1, ids)}]}
    if fn == "Length":
        return {"Fn::Length": lst()}
    if fn == "ToJsonString":
        return {"Fn::ToJsonString": {"a": wf_value(r, depth - 1, ids), "b": [s(), wf_value(r, depth - 1, ids)]}}
    if fn == "Base64":
        return {"Fn::Base64": s()}
    if fn == "GetAtt":
        return {"Fn::GetAtt": ["R0", "Arn"]}
    if fn == "Split":
        return {"Fn::Split": [",", {"Fn::Join": [",", lst()]}]}
    if fn == "RefNoValue":
        return {"Ref": "AWS::NoValue"}
    if fn == "Cidr":
        return {"Fn::Cidr": ["10.0.0.0/16", 2, 8]}
    return {"Fn::ImportValue": {"Fn::Sub": "${AWS::StackName}-x"}}


def wf_template(r):
    t = {"AWSTemplateFormatVersion": "2010-09-09", "Transform": LE,
         "Parameters": {"P0": {"Type": "String", "Default": r.choice(["a", "1", "x y"])},
                        "K": {"Type": "String", "Default": r.choice(["k1", "k2"])},
                        "L": {"Type": r.choice(["CommaDelimitedList", "List<String>"]), "Default": r.choice(["x,y", "a, b ,c", "solo"])},
                        "Pol": {"Type": "String", "Default": r.choice(["Retain", "Delete"])}},
         "Mappings": {"M": {"k1": {"v": "one", "l": ["p", "q"]}, "k2": {"v": 2, "l": ["r"]}}},
         "Conditions": {"C": {"Fn::Equals": [{"Ref": "P0"}, "a"]}, "D": {"Fn::Or": [{"Condition": "C"}, {"Fn::Not": [{"Fn::Equals": [{"Ref": "K"}, "k1"]}]}]}},
         "Resources": {"R0": {"Type": "AWS::SNS::Topic", "Properties": {"V": wf_value(r, 3, [])}}}}
    res = t["Resources"]
    for i in range(r.randrange(1, 3)):
        outer = ["X"]
        nested = r.random() < 0.35
        ids = ["X", "Y"] if nested else ["X"]
        body = {"Type": "AWS::SNS::Topic", "Properties": {f"p{j}": wf_value(r, 3, ids) for j in range(r.randrange(1, 3))}}
        if r.random() < 0.25:
            body["DeletionPolicy"] = r.choice([{"Ref": "Pol"}, {"Fn::If": ["C", "Retain", "Delete"]}, {"Fn::FindInMap": ["P", "x", "y"]}, "Retain"])
            t["Mappings"]["P"] = {"x": {"y": "Snapshot"}}
        if r.random() < 0.25:
            body["UpdateReplacePolicy"] = r.choice([{"Ref": "Pol"}, "Delete"])
        if r.random() < 0.15:
            body["Condition"] = r.choice(["C", "D"])
        coll = r.choice([["a", "b"], ["1", "2", "3"], {"Ref": "L"}, {"Fn::Split": [",", "m,n"]}, {"Fn::FindInMap": ["M", "k1", "l"]},
                         {"Fn::FindInMap": ["M", "zz", "l", {"DefaultValue": ["d"]}]}])
        key = r.choice(["T%d${X}" % i, "T%d&{X}" % i])
        if nested:
            inner = r.choice([["c", "d"], {"Ref": "L"}, [{"Ref": "X"}]])
            res[f"Fn::ForEach::L{i}"] = ["X", coll, {f"Fn::ForEach::In{i}": ["Y", inner, {key + "${Y}": body}]}]
        else:
            res[f"Fn::ForEach::L{i}"] = ["X", coll, {key: body}]
        del outer
    if r.random() < 0.5:
        t["Outputs"] = {"Fn::ForEach::O": ["X", ["a", "b"], {"Out${X}": {"Value": wf_value(r, 2, ["X"])}}], "Plain": {"Value": wf_value(r, 2, [])}}
    return t


def main():
    out = sys.argv[1]
    n = int(sys.argv[2]) if len(sys.argv) > 2 else 400
    os.makedirs(out, exist_ok=True)
    r = random.Random(424242)
    for i in range(n):
        spec = {"template": wf_template(r), "expect": "unknown", "mode": r.choice(["partial", "partial", "full"])}
        if spec["mode"] == "full" or r.random() < 0.3:
            spec["pseudo"] = {"region": r.choice(["us-east-1", "cn-north-1", "us-gov-west-1"]), "account_id": "123456789012"}
        if r.random() < 0.2:
            spec["api"] = "expand"
            spec["parameters"] = {"P0": r.choice(["a", "b"]), "L": r.choice(["e,f", ["g"]])}
        CASES[f"wf-{i:04d}"] = spec
    for i in range(n):
        t = rnd_template(r)
        spec = {"template": t, "expect": "unknown", "mode": r.choice(["partial", "partial", "full"])}
        if spec["mode"] == "full" or r.random() < 0.3:
            spec["pseudo"] = {"region": r.choice(["us-east-1", "cn-north-1", "us-gov-west-1"]), "account_id": "123456789012"}
        if r.random() < 0.2:
            spec["api"] = "expand"
            spec["parameters"] = {"P": r.choice(["a", "b,c"])}
        CASES[f"tree-{i:04d}"] = spec
    for k, v in CASES.items():
        with open(os.path.join(out, k + ".json"), "w", encoding="utf-8") as fh:
            json.dump(v, fh, ensure_ascii=False)
    print(f"{len(CASES)} cases")


if __name__ == "__main__":
    main()
