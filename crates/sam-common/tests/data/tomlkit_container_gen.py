"""Random samconfig.toml shapes that exercise tomlkit's container rules (duplicate keys,
table redefinitions, out-of-order tables, arrays of tables, dotted keys), with
tomlkit 0.15.1's verdict for each: written to tomlkit_container.json.

Run (no network, no environment):
    env -i unshare -rn python3 -I crates/sam-common/tests/data/tomlkit_container_gen.py
"""

import json
import pathlib
import random

import tomlkit
import tomlkit.exceptions

NAMES = ["a", "b", "c"]


def name(rng):
    return ".".join(rng.choice(NAMES) for _ in range(rng.choice([1, 1, 2, 2, 3])))


def line(rng):
    kind = rng.choice(["table", "table", "aot", "kv", "kv", "kv", "inline"])
    if kind == "table":
        return f"[{name(rng)}]"
    if kind == "aot":
        return f"[[{name(rng)}]]"
    if kind == "inline":
        k = rng.choice(NAMES)
        return f"{name(rng)} = {{{k} = 1, {name(rng)} = 2}}"
    return f"{name(rng)} = 1"


def verdict(text):
    try:
        doc = tomlkit.loads(text)
    except tomlkit.exceptions.ParseError as e:
        return str(e)
    except tomlkit.exceptions.TOMLKitError as e:
        return f"<semantic:{e}>"
    except Exception as e:  # noqa: BLE001 - upstream would print a traceback
        return f"<crash:{type(e).__name__}>"
    try:
        doc.unwrap()
    except Exception as e:  # noqa: BLE001 - raised later, outside sam's try
        return f"<lazy:{type(e).__name__}:{e}>"
    return None


def main():
    rng = random.Random(20261126)
    seen = {}
    for _ in range(10000):
        text = "\n".join(line(rng) for _ in range(rng.randint(2, 6))) + "\n"
        if text not in seen:
            seen[text] = verdict(text)
    rows = [{"toml": t, "tomlkit": v} for t, v in seen.items()]
    errors = [r for r in rows if r["tomlkit"] is not None]
    oks = [r for r in rows if r["tomlkit"] is None][: len(errors) // 2]
    out = pathlib.Path(__file__).with_name("tomlkit_container.json")
    out.write_text(json.dumps(errors + oks, indent=0, separators=(",", ":")) + "\n")
    print(len(errors), "errors,", len(oks), "accepted")


main()
