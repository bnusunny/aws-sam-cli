"""Deterministic generator of fuzzed Language Extensions cases for the differential oracle.

    python3 gen_fuzz.py <crate>/tests/fixtures/fuzz [count]

Writes `<n>.json` files: `{"template", "parameters"?, "pseudo"?, "mode"?, "api"?,
"expect"}`. Cases are built either valid by construction (`expect: ok`) or with one
deliberate defect from `MUTATIONS` (`expect: error`). Pure stdlib; needs no samcli.
"""

import json
import os
import random
import sys

SEED = 20261125
STRINGS = ["a", "b", "Users", "Orders", "x-y", "my_item", "é", "Ünï", "1", "true", "a b", "it's", 'q"t', "Prod"]
TYPES = ["AWS::SNS::Topic", "AWS::SQS::Queue", "AWS::S3::Bucket", "AWS::Serverless::Function", "AWS::Lambda::Function"]


class Gen:
    def __init__(self, rnd):
        self.r = rnd
        self.params = {}
        self.param_values = {}
        self.conditions = {}
        self.mappings = {}

    def ident(self):
        return self.r.choice(["Name", "Item", "X", "Env", "Svc"])

    def scalar(self):
        k = self.r.randrange(6)
        if k == 0:
            return self.r.randrange(-3, 100)
        if k == 1:
            return self.r.choice([1.5, 2.0, 0.1, 1e20, -0.0, 3.25])
        if k == 2:
            return self.r.choice([True, False])
        return self.r.choice(STRINGS)

    def literal_collection(self):
        n = self.r.randrange(0, 4)
        pool = self.r.choice([STRINGS, ["a", "b", "c", "d"], [1, 2, 3, 10], [True, False], ["A", 2, False, 1.5]])
        seen, out = set(), []
        for _ in range(n):
            v = self.r.choice(pool)
            # Dedup on the text `Fn::ForEach` substitutes (`str()`, bools lowercased).
            key = str(v).lower() if isinstance(v, bool) else str(v)
            if key not in seen:
                seen.add(key)
                out.append(v)
        return out

    def add_param(self, kind=None):
        name = f"P{len(self.params)}"
        kind = kind or self.r.choice(["CommaDelimitedList", "List<String>", "String", "Number"])
        decl = {"Type": kind}
        if kind in ("CommaDelimitedList", "List<String>"):
            vals = self.r.sample(["a", "b", "c", "Alpha", "Beta"], self.r.randrange(1, 4))
            if self.r.random() < 0.7:
                decl["Default"] = self.r.choice([", ".join(vals), ",".join(vals), vals])
            else:
                self.param_values[name] = self.r.choice([",".join(vals), vals])
        elif kind == "Number":
            decl["Default"] = self.r.choice([3, "4", 5.5])
        else:
            if self.r.random() < 0.8:
                decl["Default"] = self.r.choice(["Retain", "Delete", "dev", "a,b", "Snapshot"])
            else:
                self.param_values[name] = "prod"
        self.params[name] = decl
        return name

    def list_param(self):
        for n, d in self.params.items():
            if d["Type"] in ("CommaDelimitedList", "List<String>"):
                return n
        return self.add_param("CommaDelimitedList")

    def add_condition(self):
        name = f"C{len(self.conditions)}"
        k = self.r.randrange(4)
        if k == 0:
            p = self.add_param("String")
            self.conditions[name] = {"Fn::Equals": [{"Ref": p}, self.r.choice(["prod", "dev", "Retain"])]}
        elif k == 1:
            self.conditions[name] = {"Fn::Equals": [self.scalar(), self.scalar()]}
        elif k == 2 and self.conditions:
            other = self.r.choice(list(self.conditions))
            self.conditions[name] = {"Fn::Not": [{"Condition": other}]}
        else:
            self.conditions[name] = {"Fn::Or": [{"Fn::Equals": ["a", "b"]}, self.r.choice([True, "true", "false"])]}
        return name

    def add_mapping(self):
        name = f"M{len(self.mappings)}"
        self.mappings[name] = {
            "Users": {"Size": "small", "List": ["u1", "u2"], "Nil": None},
            "Orders": {"Size": "large", "List": ["o1"]},
            "a": {"Size": 1},
        }
        return name

    def collection(self):
        k = self.r.randrange(7)
        if k <= 2:
            return self.literal_collection()
        if k == 3:
            return {"Ref": self.list_param()}
        if k == 4:
            return {"Fn::Split": [",", self.r.choice(["a,b,c", "x", "p,q"])]}
        if k == 5:
            c = self.add_condition()
            return {"Fn::If": [c, ["a", "b"], ["c"]]}
        m = self.add_mapping()
        return {"Fn::FindInMap": [m, self.r.choice(["Users", "Orders"]), "List"]}

    def leaf(self, ids):
        """A property value, possibly using loop identifiers."""
        k = self.r.randrange(16)
        v = self.r.choice(ids) if ids else None
        if v and k == 0:
            return "${" + v + "}-suffix"
        if v and k == 1:
            return {"Ref": v}
        if v and k == 2:
            return "&{" + v + "}"
        if k == 3:
            return {"Fn::Length": self.r.choice([self.literal_collection(), {"Ref": self.list_param()},
                                                 {"Fn::Split": ["-", "a-b-c"]}, {"Ref": "AWS::NotificationARNs"}])}
        if k == 4:
            return {"Fn::ToJsonString": self.json_arg(ids)}
        if k == 5:
            return {"Fn::Sub": self.r.choice(["${AWS::Region}-${AWS::AccountId}", "${!Literal}", "x-${Res.Arn}",
                                              ["${a}-${b}", {"a": "A", "b": {"Ref": "AWS::StackName"}}]])}
        if k == 6:
            return {"Fn::Join": [self.r.choice(["-", ",", ""]), [self.scalar(), self.scalar(), {"Ref": "AWS::Region"}]]}
        if k == 7:
            return {"Fn::Select": [self.r.choice([0, "1", 1]), ["p", "q", "r"]]}
        if k == 8:
            m = self.add_mapping()
            top = self.r.choice(["Users", "Orders", "Missing"])
            return {"Fn::FindInMap": [m, top, self.r.choice(["Size", "Other"]), {"DefaultValue": self.scalar()}]}
        if k == 9:
            c = self.add_condition()
            return {"Fn::If": [c, self.scalar(), {"Ref": "AWS::NoValue"}]}
        if k == 10:
            return {"Fn::GetAtt": [self.r.choice(["Res", "Other"]), "Arn"]}
        if k == 11:
            return {"Ref": self.r.choice(["SomeResource", "AWS::Partition", "AWS::URLSuffix", self.add_param()])}
        if k == 12:
            return {"Fn::Base64": self.r.choice(["hello", "é", {"Ref": "AWS::StackName"}])}
        if k == 13:
            return [self.scalar(), {"Ref": "AWS::NoValue"}, None]
        return self.scalar()

    def json_arg(self, ids):
        d = {"k": self.scalar(), "n": [1, 2.5, None, True]}
        if self.r.random() < 0.5:
            d["ref"] = {"Ref": self.r.choice(["AWS::Region", "AWS::AccountId", self.add_param("String")])}
        if self.r.random() < 0.3:
            d["att"] = {"Fn::GetAtt": ["Res", "Arn"]}
        if ids and self.r.random() < 0.5:
            d["id"] = "${" + self.r.choice(ids) + "}"
        return d if self.r.random() < 0.8 else [d, "é", 3]

    def properties(self, ids):
        props = {f"P{i}": self.leaf(ids) for i in range(self.r.randrange(1, 4))}
        if self.r.random() < 0.15:
            inner = self.ident()
            if inner not in ids:
                props[f"Fn::ForEach::Prop{inner}"] = [inner, ["p1", "p2"], {"Key${" + inner + "}": self.leaf(ids + [inner])}]
        return props

    def resource(self, ids):
        r = {"Type": self.r.choice(TYPES), "Properties": self.properties(ids)}
        if self.r.random() < 0.2:
            r["DeletionPolicy"] = self.r.choice(["Retain", {"Ref": self.add_param("String")}])
        if self.r.random() < 0.1:
            r["UpdateReplacePolicy"] = "Delete"
        # (A false Condition partially resolves `DeletionPolicy: !Ref P` to AWS::NoValue,
        # which upstream rejects: keep the two apart in valid cases.)
        if self.r.random() < 0.15 and not isinstance(r.get("DeletionPolicy"), dict):
            r["Condition"] = self.add_condition()
        return r

    def foreach(self, depth, ids, section="Resources"):
        ident = self.ident()
        while ident in ids:
            ident = ident + "N"
        loop = f"Loop{self.r.randrange(1000)}"
        ids2 = ids + [ident]
        body = {}
        for i in range(self.r.randrange(1, 3)):
            key = "${%s}" % ident + f"{loop}R{i}" + "".join("${%s}" % x for x in ids)
            if section == "Outputs":
                body[key] = {"Value": self.leaf(ids2)}
            elif section == "Conditions":
                body[key] = {"Fn::Equals": [{"Ref": ident} if self.r.random() < 0.5 else "${%s}" % ident, "a"]}
            else:
                body[key] = self.resource(ids2)
        if depth > 1 and self.r.random() < 0.6:
            k, v = self.foreach(depth - 1, ids2, section)
            body[k] = v
        coll = self.collection()
        return f"Fn::ForEach::{loop}", [ident, coll, body]

    def template(self):
        t = {"AWSTemplateFormatVersion": "2010-09-09", "Transform": "AWS::LanguageExtensions"}
        resources = {}
        for _ in range(self.r.randrange(1, 3)):
            k, v = self.foreach(self.r.randrange(1, 4), [])
            resources[k] = v
        if self.r.random() < 0.6:
            resources["Static"] = self.resource([])
        if self.r.random() < 0.4:
            resources["Res"] = {"Type": "AWS::SNS::Topic"}
        t["Resources"] = resources
        if self.r.random() < 0.4:
            k, v = self.foreach(1, [], "Outputs")
            t["Outputs"] = {k: v, "Plain": {"Value": self.leaf([])}}
        if self.r.random() < 0.3:
            k, v = self.foreach(1, [], "Conditions")
            self.conditions[k] = v
        if self.params:
            t["Parameters"] = self.params
        if self.conditions:
            t["Conditions"] = self.conditions
        if self.mappings:
            t["Mappings"] = self.mappings
        return t


def first_foreach(t):
    for k, v in t["Resources"].items():
        if k.startswith("Fn::ForEach::"):
            return k, v
    return None, None


def m_layout(g, t):
    k, v = first_foreach(t)
    t["Resources"][k] = g.r.choice([v[:2], v + ["extra"], {"a": 1}, "str"])


def m_ident(g, t):
    k, v = first_foreach(t)
    v[0] = g.r.choice(["", None, 3, ["X"]])


def m_ident_param(g, t):
    k, v = first_foreach(t)
    t.setdefault("Parameters", {})[v[0]] = {"Type": "String", "Default": "z"}


def m_loopname_param(g, t):
    k, v = first_foreach(t)
    t.setdefault("Parameters", {})[k[len("Fn::ForEach::"):]] = {"Type": "String"}


def m_collection(g, t):
    k, v = first_foreach(t)
    v[1] = g.r.choice([
        None, "single", {"Fn::GetAtt": ["Res", "Names"]}, {"Fn::ImportValue": "Exported"},
        ["{{resolve:ssm:/my/param}}"], "{{resolve:secretsmanager:s:SecretString:k}}", {"Ref": "Undeclared"},
        ["ok", {"Fn::ImportValue": "x"}],
    ])


def m_body(g, t):
    k, v = first_foreach(t)
    v[2] = g.r.choice(["body", ["l"], 7])


def m_collision(g, t):
    k, v = first_foreach(t)
    v[1] = ["a", "b"]
    v[2] = {"Same": {"Type": "AWS::SNS::Topic"}}


def m_collision_static(g, t):
    k, v = first_foreach(t)
    v[1] = ["a"]
    v[2] = {"Static${%s}" % v[0]: {"Type": "AWS::SNS::Topic"}}
    t["Resources"]["Statica"] = {"Type": "AWS::SQS::Queue"}
    items = list(t["Resources"].items())
    t["Resources"] = dict(items[::-1])


def m_depth(g, t):
    body = {"Leaf": {"Type": "AWS::SNS::Topic"}}
    for i in range(6):
        body = {f"Fn::ForEach::D{i}": [f"V{i}", ["x"], body]}
    t["Resources"].update(body)


def m_length(g, t):
    t["Resources"]["Bad"] = {"Type": "AWS::SNS::Topic", "Properties": {"N": {"Fn::Length": g.r.choice(["str", 3, {"a": 1, "b": 2}])}}}


def m_tojson(g, t):
    t["Resources"]["Bad"] = {"Type": "AWS::SNS::Topic", "Properties": {"J": {"Fn::ToJsonString": g.r.choice([
        "str", 5, {"x": {"Fn::Equals": ["a", "a"]}}, [{"Ref": "AWS::NotificationARNs"}], {"s": {"Fn::Split": [",", {"Ref": "Res"}]}},
    ])}}}


def m_findinmap(g, t):
    m = g.add_mapping()
    t["Mappings"] = g.mappings
    t["Resources"]["Bad"] = {"Type": "AWS::SNS::Topic", "Properties": {"F": {"Fn::FindInMap": g.r.choice([
        [m, "Missing", "Size"], ["NoMap", "a", "b"], [m, "Users", "Nil"], [m, "Users"], [m, "Users", "Size", "notadict"],
        [{"Fn::GetAtt": ["Res", "Arn"]}, "a", "b"],
    ])}}}


def m_select(g, t):
    t["Resources"]["Bad"] = {"Type": "AWS::SNS::Topic", "Properties": {"S": {"Fn::Select": g.r.choice([
        [5, ["a"]], ["x", ["a"]], [-1, ["a"]], [0, "notalist"], [1.5, ["a", "b"]],
    ])}}}


def m_split(g, t):
    t["Resources"]["Bad"] = {"Type": "AWS::SNS::Topic", "Properties": {"S": {"Fn::Split": g.r.choice([["", "abc"], [",", 5], [3, "a"]])}}}


def m_policy(g, t):
    t["Resources"]["Bad"] = {"Type": "AWS::SNS::Topic", "DeletionPolicy": g.r.choice([
        ["Retain"], {"Ref": "AWS::NoValue"}, {"Fn::If": ["C", "a", "b"]}, 5, {"Ref": "Missing"},
    ])}


def m_condition(g, t):
    choice = g.r.randrange(5)
    conds = t.setdefault("Conditions", {})
    if choice == 0:
        conds["Ca"] = {"Condition": "Cb"}
        conds["Cb"] = {"Fn::Not": [{"Condition": "Ca"}]}
    elif choice == 1:
        t["Resources"]["Bad"] = {"Type": "AWS::SNS::Topic", "Condition": "Nope"}
    elif choice == 2:
        conds["Cx"] = {"Fn::And": [{"Ref": "AWS::Region"}, True]}
    elif choice == 3:
        conds["Cx"] = {"Fn::Equals": [{"a": 1, "b": 2}, "x"]}
    else:
        t["Resources"]["Bad"] = {"Type": "AWS::SNS::Topic", "Properties": {"V": {"Fn::If": ["Undefined", 1, 2]}}}


def m_structure(g, t):
    choice = g.r.randrange(4)
    if choice == 0:
        t["Resources"] = None
    elif choice == 1:
        t["Resources"] = ["x"]
    elif choice == 2:
        t["Resources"]["Bad"] = "string-resource"
    else:
        t["Outputs"] = {"O": None}


MUTATIONS = [m_layout, m_ident, m_ident_param, m_loopname_param, m_collection, m_body, m_collision,
             m_collision_static, m_depth, m_length, m_tojson, m_findinmap, m_select, m_split, m_policy,
             m_condition, m_structure]


def main():
    out = sys.argv[1]
    count = int(sys.argv[2]) if len(sys.argv) > 2 else 600
    rnd = random.Random(SEED)
    os.makedirs(out, exist_ok=True)
    for f in os.listdir(out):
        if f.endswith(".json"):
            os.remove(os.path.join(out, f))
    for i in range(count):
        g = Gen(rnd)
        t = g.template()
        case = {"expect": "ok"}
        if rnd.random() < 0.35:
            rnd.choice(MUTATIONS)(g, t)
            case["expect"] = "error"
        case["template"] = t
        if g.param_values:
            case["parameters"] = g.param_values
        r = rnd.random()
        if r < 0.15:
            case["pseudo"] = {"region": rnd.choice(["us-east-1", "cn-north-1", "us-gov-west-1", "eusc-de-east-1"]),
                              "account_id": "123456789012", "stack_name": "fuzz"}
        elif r < 0.25:
            case["api"] = "expand"
            case["parameters"] = dict(case.get("parameters") or {}, **{"AWS::Region": "eu-west-1", "AWS::AccountId": "111122223333"})
        with open(os.path.join(out, f"{i:04d}.json"), "w", encoding="utf-8") as fh:
            json.dump(case, fh, ensure_ascii=False, indent=1)
            fh.write("\n")


if __name__ == "__main__":
    main()
