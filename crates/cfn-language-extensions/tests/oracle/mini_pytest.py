"""A minimal pytest stand-in that runs upstream's cfn_language_extensions unit tests with
the `record_unit_calls` wrappers installed (the Python with samcli's deps has a pytest
without `pluggy`, so real pytest cannot start).

Supports what those tests use: `@pytest.fixture` (function scope, `yield` fixtures,
fixtures requesting fixtures, `tmp_path`), `pytest.raises(..., match=)`,
`@pytest.mark.parametrize` (stacked, `ids=`), `pytest.fail`, `pytest.skip`, and
`unittest.TestCase` classes. Modules that fail to import (e.g. `hypothesis` property
tests) are reported and skipped.

    cd <upstream>/aws-sam-cli && env -i PATH=/usr/bin:/bin HOME=<scratch> LANG=C.UTF-8 \
      PYTHONPATH=<upstream>/aws-sam-cli:<crate>/tests/oracle \
      LANGEXT_RECORD_OUT=<crate>/tests/fixtures/unit_calls.jsonl \
      unshare -rn python3 <crate>/tests/oracle/mini_pytest.py tests/unit/lib/cfn_language_extensions
"""

import importlib
import inspect
import itertools
import os
import re
import shutil
import sys
import tempfile
import traceback
import types
import unittest

import record_unit_calls

record_unit_calls.install()


class Skip(Exception):
    pass


class _Raises:
    def __init__(self, exc, match=None):
        self.exc, self.match, self.value = exc, match, None

    def __enter__(self):
        return self

    def __exit__(self, et, ev, tb):
        if et is None:
            raise AssertionError(f"DID NOT RAISE {self.exc}")
        if not issubclass(et, self.exc):
            return False
        if self.match and not re.search(self.match, str(ev)):
            raise AssertionError(f"pattern {self.match!r} not in {ev}")
        self.value = ev
        return True


def fixture(*a, **k):
    if a and callable(a[0]) and not k:
        a[0]._is_fixture = True
        return a[0]

    def deco(f):
        f._is_fixture = True
        return f

    return deco


class _Mark:
    def parametrize(self, names, values, ids=None, **_):
        names = [n.strip() for n in names.split(",")] if isinstance(names, str) else list(names)

        def deco(f):
            f.__dict__.setdefault("_params", []).insert(0, (names, list(values), ids))
            return f

        return deco

    def __getattr__(self, name):
        return lambda *a, **k: (lambda f: f)


def fail(msg=""):
    raise AssertionError(msg)


def skip(msg=""):
    raise Skip(msg)


class _Param:
    def __init__(self, *values, id=None, **_):
        self.values, self.id = values, id


fake = types.ModuleType("pytest")
fake.fixture, fake.raises, fake.mark, fake.fail, fake.skip = fixture, _Raises, _Mark(), fail, skip
fake.param = _Param
sys.modules["pytest"] = fake


def expand(fn):
    """[(id suffix, {name: value})] for a parametrized test."""
    combos = [("", {})]
    for names, values, ids in getattr(fn, "_params", []):
        new = []
        for (sid, kw), (i, v) in itertools.product(combos, enumerate(values)):
            vid = None
            if isinstance(v, _Param):
                vid, v = v.id, (v.values if len(names) > 1 else v.values[0])
            vals = tuple(v) if len(names) > 1 else (v,)
            label = vid or (ids[i] if ids else str(i))
            new.append((f"{sid}-{label}" if sid else label, dict(kw, **dict(zip(names, vals)))))
        combos = new
    return combos


def call_with_fixtures(fn, fixtures, given, cleanups, cache):
    kwargs = {}
    for p in inspect.signature(fn).parameters:
        if p in given:
            kwargs[p] = given[p]
        elif p in cache:
            kwargs[p] = cache[p]
        elif p == "tmp_path":
            import pathlib

            d = tempfile.mkdtemp()
            cleanups.append(lambda d=d: shutil.rmtree(d, ignore_errors=True))
            kwargs[p] = cache[p] = pathlib.Path(d)
        elif p in fixtures:
            kwargs[p] = cache[p] = resolve_fixture(fixtures[p], fixtures, given, cleanups, cache)
    return fn(**kwargs)


def resolve_fixture(f, fixtures, given, cleanups, cache):
    r = call_with_fixtures(f, fixtures, given, cleanups, cache)
    if inspect.isgenerator(r):
        v = next(r)
        cleanups.append(lambda g=r: next(g, None))
        return v
    return r


def module_fixtures(mod, base):
    fx = dict(base)
    for name, obj in vars(mod).items():
        if callable(obj) and getattr(obj, "_is_fixture", False):
            fx[name] = obj
    return fx


def main():
    root = sys.argv[1]
    pkg = root.replace("/", ".").rstrip(".")
    conftest = importlib.import_module(pkg + ".conftest")
    base = module_fixtures(conftest, {})
    stats = {"passed": 0, "failed": 0, "skipped": 0}
    failures = []
    per_file = {}
    for f in sorted(os.listdir(root)):
        if not (f.startswith("test_") and f.endswith(".py")):
            continue
        try:
            mod = importlib.import_module(f"{pkg}.{f[:-3]}")
        except Exception as e:  # noqa: BLE001
            print(f"IMPORT-SKIP {f}: {type(e).__name__}: {e}")
            continue
        fx = module_fixtures(mod, base)
        items = []
        for name, obj in vars(mod).items():
            if inspect.isclass(obj) and name.startswith("Test") and obj.__module__ == mod.__name__:
                if issubclass(obj, unittest.TestCase):
                    for m in unittest.TestLoader().getTestCaseNames(obj):
                        items.append((f"{root}/{f}::{name}::{m}", ("unittest", obj, m)))
                    continue
                for m in sorted(n for n in dir(obj) if n.startswith("test")):
                    items.append((f"{root}/{f}::{name}::{m}", ("class", obj, m)))
            elif inspect.isfunction(obj) and name.startswith("test") and obj.__module__ == mod.__name__:
                items.append((f"{root}/{f}::{name}", ("func", None, obj)))
        for nodeid, (kind, cls, target) in items:
            if kind == "unittest":
                per_file[f] = per_file.get(f, 0) + 1
                os.environ["PYTEST_CURRENT_TEST"] = nodeid + " (call)"
                res = unittest.TestResult()
                cls(target).run(res)
                bad = res.failures + res.errors
                stats["failed" if bad else "passed"] += 1
                if bad:
                    failures.append((nodeid, bad[0][1][-800:]))
                continue
            fn = getattr(cls, target) if kind == "class" else target
            for sid, given in expand(fn):
                nid = f"{nodeid}[{sid}]" if sid else nodeid
                per_file[f] = per_file.get(f, 0) + 1
                os.environ["PYTEST_CURRENT_TEST"] = nid + " (call)"
                cleanups = []
                try:
                    if kind == "class":
                        inst = cls()
                        if hasattr(inst, "setup_method"):
                            inst.setup_method(getattr(inst, target))
                        ifx = dict(fx)
                        for n in dir(inst):
                            m = getattr(inst, n, None)
                            if callable(m) and getattr(m, "_is_fixture", False):
                                ifx[n] = m
                        call_with_fixtures(getattr(inst, target), ifx, given, cleanups, {})
                    else:
                        call_with_fixtures(fn, fx, given, cleanups, {})
                    stats["passed"] += 1
                except Skip:
                    stats["skipped"] += 1
                except Exception:  # noqa: BLE001
                    stats["failed"] += 1
                    failures.append((nid, traceback.format_exc()[-800:]))
                finally:
                    for c in reversed(cleanups):
                        try:
                            c()
                        except Exception:  # noqa: BLE001
                            pass
    for nid, tb in failures[:30]:
        print("FAIL", nid, "\n", tb)
    print(stats)
    for f, n in sorted(per_file.items()):
        print(f"TOTAL {f} {n}")
    record_unit_calls.pytest_unconfigure(None)


if __name__ == "__main__":
    main()
