"""Builds small cookiecutter templates for the review (python3 -I make_templates.py <dir>).

Each template is <dir>/<name>/ with cookiecutter.json and a "{{cookiecutter.project_name}}" dir.
"""

import json
import os
import shutil
import sys

ROOT = sys.argv[1]
shutil.rmtree(ROOT, ignore_errors=True)
os.makedirs(ROOT)

P = "{{cookiecutter.project_name}}"


def make(name, ctx, files, extra=None):
    base = os.path.join(ROOT, name)
    os.makedirs(os.path.join(base, P))
    with open(os.path.join(base, "cookiecutter.json"), "w") as f:
        json.dump(dict({"project_name": "proj"}, **ctx), f, indent=2)
    for rel, content in files.items():
        p = os.path.join(base, P, rel)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(p, "wb") as f:
            f.write(content if isinstance(content, bytes) else content.encode())
    if extra:
        extra(base)


make("t01_value_rendering", {"b": True, "bf": False, "n": None, "l": ["a", "b"], "d": {"k": "v", "n": 1},
                             "i": 3, "f": 1.5, "s": "x"},
     {"out.txt": "b={{cookiecutter.b}} bf={{cookiecutter.bf}} n={{cookiecutter.n}} l={{cookiecutter.l}}\n"
                 "d={{cookiecutter.d}} i={{cookiecutter.i}} f={{cookiecutter.f}}\n"
                 "list={{ ['a', 'b'] }} tuple={{ ('a',) }} dict={{ {'a': 1} }} none={{ none }} true={{ true }}\n"
                 "div={{ 7 / 2 }} fdiv={{ 7 // 2 }} even={{ 10 / 5 }} mod={{ 7 % 3 }} pow={{ 2 ** 10 }}\n"
                 "split={{ 'a,b'.split(',') }} items={{ cookiecutter.d.items() | list }}\n"})
make("t02_slugify", {}, {"out.txt": "{{ 'Hello World!' | slugify }}\n"})
make("t03_jsonify", {"d": {"a": 1}}, {"out.txt": "{{ cookiecutter.d | jsonify }}\n"})
make("t04_now", {}, {"out.txt": "{% now 'utc', '%Y' %}\n"})
make("t05_random_ascii", {}, {"out.txt": "{{ random_ascii_string(4) | length }}\n"})
make("t06_uuid", {}, {"out.txt": "{{ uuid4() | length }}\n"})
make("t07_undefined_var", {}, {"out.txt": "a{{ cookiecutter.missing }}b\n"})
make("t08_undefined_in_if", {}, {"out.txt": "{% if cookiecutter.missing %}x{% endif %}\n"})
make("t09_undefined_attr_of_defined", {"s": "x"}, {"out.txt": "{{ cookiecutter.s.nope }}\n"})
make("t10_defined_tests", {}, {"out.txt": "{{ cookiecutter.missing is defined }} {{ cookiecutter.missing | default('dflt') }}\n"})
make("t11_whitespace", {"x": "v"},
     {"out.txt": "a\n{% if true %}\n  in\n{% endif %}\nb\n{%- if true %}\nc\n{%- endif %}\n{%+ if true %}d{% endif +%}\n"
                 "{# comment #}\n  {%- raw %}{{ raw }}{% endraw %}\ntrail",
      "nl.txt": "x\n\n\n",
      "lstrip.txt": "    {% if true %}\nx\n    {% endif %}\n"})
make("t12_methods", {"s": "  Hello World-foo_bar  ", "u": "ÄÖÜ.straße.ß"},
     {"out.txt": "{{ cookiecutter.s.lower() }}|{{ cookiecutter.s.upper() }}|{{ cookiecutter.s.strip() }}|"
                 "{{ cookiecutter.s.title() }}|{{ cookiecutter.s.capitalize() }}|{{ cookiecutter.s.split() }}|"
                 "{{ cookiecutter.s.replace(' ', '-') }}|{{ cookiecutter.s.startswith('  H') }}|"
                 "{{ cookiecutter.s.rfind('o') }}|{{ cookiecutter.s.find('o') }}|{{ cookiecutter.s.count('o') }}\n"
                 "{{ cookiecutter.u.lower() }}|{{ cookiecutter.u.upper() }}|{{ cookiecutter.u.rfind('.') }}|"
                 "{{ cookiecutter.u.lower()[cookiecutter.u.rfind('.')+1:] }}|{{ cookiecutter.u | lower | replace('.', '/') }}\n"
                 "{{ cookiecutter.s | title }}|{{ cookiecutter.s | capitalize }}|{{ cookiecutter.s | trim }}|"
                 "{{ cookiecutter.s | length }}|{{ cookiecutter.s | wordcount }}|{{ cookiecutter.s | reverse }}\n"})
make("t13_filters", {"l": [["x", "y"]], "s": "a<b>&'c\""},
     {"out.txt": "{{ cookiecutter.l | first }}|{{ [3,1,2] | sort }}|{{ [1,2] | join('-') }}|{{ '5' | int + 1 }}|"
                 "{{ 2.567 | round(1) }}|{{ cookiecutter.s | tojson }}|{{ cookiecutter.s | e }}|{{ cookiecutter.s }}|"
                 "{{ 'abc'[::-1] }}|{{ 'x' ~ 1 }}|{{ 'a' * 3 }}|{{ 'abcdefghij' | truncate(5) }}|{{ [1,2,3] | sum }}|"
                 "{{ 'hello' | center(9) }}|{{ {'b':1,'a':2} | dictsort }}|{{ 3 | string }}|{{ 'AbC' | upper }}\n"})
make("t14_percent_format", {"s": "x"}, {"out.txt": "{{ '%s-%d' % (cookiecutter.s, 3) }}\n"})
make("t15_str_format", {"s": "x"}, {"out.txt": "{{ '{}-{}'.format(cookiecutter.s, 3) }} {{ '%05d' | format(42) }}\n"})
make("t16_traversal_file", {"f": "../../escape_file.txt"}, {"{{cookiecutter.f}}": "pwned\n"})
make("t17_traversal_dir", {"d": "../../escape_dir"}, {"{{cookiecutter.d}}/x.txt": "pwned\n"})
make("t18_traversal_project", {"project_name": "../escape_proj"}, {"x.txt": "hi\n"})
make("t19_absolute_file", {"f": os.path.join(os.path.abspath(ROOT), "..", "ABS_ESCAPE.txt")}, {"{{cookiecutter.f}}": "abs\n"})


def hooks(base):
    os.makedirs(os.path.join(base, "hooks"))
    with open(os.path.join(base, "hooks", "post_gen_project.py"), "w") as f:
        f.write("open('HOOK_RAN', 'w').write('yes')\n")


make("t20_hook_post_gen", {}, {"x.txt": "x\n"}, hooks)


def hooks_backup(base):
    os.makedirs(os.path.join(base, "hooks"))
    with open(os.path.join(base, "hooks", "pre_gen_project.py~"), "w") as f:
        f.write("raise SystemExit(1)\n")
    with open(os.path.join(base, "hooks", "README"), "w") as f:
        f.write("not a hook\n")


make("t21_hook_backup_only", {}, {"x.txt": "x\n"}, hooks_backup)


def symlinks(base):
    p = os.path.join(base, P)
    os.makedirs(os.path.join(p, "realdir"))
    with open(os.path.join(p, "realdir", "inner.txt"), "w") as f:
        f.write("{{ cookiecutter.project_name }} inner\n")
    os.symlink("realdir", os.path.join(p, "linkdir"))
    os.symlink("realdir/inner.txt", os.path.join(p, "linkfile.txt"))


make("t22_symlinks", {}, {"x.txt": "x\n"}, symlinks)


def broken_link(base):
    os.symlink("does-not-exist", os.path.join(base, P, "broken.txt"))


make("t23_broken_symlink", {}, {"x.txt": "x\n"}, broken_link)


def loop_link(base):
    os.symlink(".", os.path.join(base, P, "loop"))


make("t24_symlink_loop", {}, {"x.txt": "x\n"}, loop_link)


def copy_only_link(base):
    p = os.path.join(base, P)
    os.makedirs(os.path.join(p, "real"))
    with open(os.path.join(p, "real", "a.txt"), "w") as f:
        f.write("{{ raw }}\n")
    os.makedirs(os.path.join(p, "raw"), exist_ok=True)
    os.symlink("../real", os.path.join(p, "raw", "lnk"))


make("t25_copy_only_dir_with_symlink", {"_copy_without_render": ["raw"]}, {"raw/b.txt": "{{ b }}\n"}, copy_only_link)
make("t26_binary_and_newlines", {"_copy_without_render": ["*.raw"]},
     {"bin.dat": b"\x00\x01{{ cookiecutter.project_name }}\xff",
      "crlf.txt": b"a {{ cookiecutter.project_name }}\r\nb\r\n",
      "mixed.txt": b"a\nb\r\nc\r",
      "cr.txt": b"a\rb {{ cookiecutter.project_name }}\r",
      "x.raw": "{{ not rendered }}\n",
      "sub/y.raw": "{{ not rendered either }}\n"})
make("t27_new_lines", {"_new_lines": "\r\n"}, {"a.txt": "a\nb\n"})
make("t28_copy_globs", {"_copy_without_render": ["sub/*", "*.md", "{{cookiecutter.project_name}}.cfg", "[ab].txt"]},
     {"sub/x.txt": "{{ x }}\n", "sub/deeper/y.txt": "{{ y }}\n", "README.md": "{{ r }}\n", "proj.cfg": "{{ cookiecutter.project_name }}\n",
      "a.txt": "{{ a }}\n", "c.txt": "{{ cookiecutter.project_name }}\n"})
make("t29_templated_names", {"mod": "pkg", "empty": ""},
     {"{{cookiecutter.mod}}/{{cookiecutter.mod}}_init.py": "x\n", "{{cookiecutter.empty}}": "skipped?\n",
      "{% if false %}gone.txt{% endif %}": "cond\n", "{{cookiecutter.mod|upper}}.txt": "u\n"})
make("t30_extensions_missing", {"_extensions": ["jinja2_time.TimeExtension"]}, {"x.txt": "x\n"})
make("t31_extensions_unknown", {"_extensions": ["no_such_module.Ext"]}, {"x.txt": "x\n"})
make("t32_include", {}, {"x.txt": "{% include 'inc.txt' %}|\n", "inc.txt": "included {{ cookiecutter.project_name }}"})
make("t33_syntax_error", {}, {"x.txt": "{% if %}\n"})
make("t34_unknown_filter", {}, {"x.txt": "{{ 'a' | no_such_filter }}\n"})
make("t35_private_vars", {"_priv": "{{ cookiecutter.project_name }}", "__rendered": "{{ cookiecutter.project_name }}-r"},
     {"x.txt": "{{ cookiecutter._priv }}|{{ cookiecutter.__rendered }}|{{ cookiecutter._template | length > 0 }}\n"})
make("t36_dict_var_and_loop", {"architectures": {"value": ["x86_64", "arm64"]}},
     {"x.txt": "{%- for a in cookiecutter.architectures.value %}\n- {{a}}{%- endfor %}\n"
               "{%- if cookiecutter.architectures.value != []%} nonempty{% endif %}"
               "{{ cookiecutter.architectures.value|length == 1 and cookiecutter.architectures.value[0] == 'arm64' }}\n"})
make("t37_loop_vars", {}, {"x.txt": "{% for i in range(3) %}{{ loop.index }}{{ loop.first }}{{ loop.cycle('a','b') }},{% endfor %}"
                                    "{% for k in [] %}x{% else %}empty{% endfor %}\n"})
make("t38_macro_set_namespace", {}, {"x.txt": "{% macro m(a, b='d') %}{{ a }}{{ b }}{% endmacro %}{{ m(1) }}"
                                              "{% set ns = namespace(c=0) %}{% for i in [1,2] %}{% set ns.c = ns.c + i %}{% endfor %}{{ ns.c }}"
                                              "{% set x %}blk{% endset %}{{ x }}\n"})
make("t39_comparisons", {"v": "3"}, {"x.txt": "{{ cookiecutter.v == 3 }} {{ cookiecutter.v == '3' }} {{ 1 == 1.0 }} {{ 'a' in 'abc' }} "
                                              "{{ 'a' < 'b' }} {{ none is none }} {{ 3 is odd }} {{ 'x' is string }}\n"})
make("t40_name_with_spaces_unicode", {"project_name": "Mÿ Pröj"}, {"{{cookiecutter.project_name.lower().replace(' ', '-') }}.txt": "x\n"})
make("t41_file_named_with_jinja_braces_literal", {}, {"a{b}.txt": "x\n", "{%raw%}{{lit}}{%endraw%}.txt": "y\n"})
make("t42_html_autoescape", {"s": "<b>&"}, {"x.html": "{{ cookiecutter.s }}\n", "x.xml": "{{ cookiecutter.s }}\n"})
make("t43_trailing_no_newline_and_crlf_template", {}, {"a.txt": "no newline {{ cookiecutter.project_name }}",
                                                       "b.txt": b"{% if true %}\r\nX\r\n{% endif %}\r\n"})
EXPRS = [
    "cookiecutter.s.lower()", "cookiecutter.s.upper()", "cookiecutter.s.strip()", "cookiecutter.s.title()",
    "cookiecutter.s.capitalize()", "cookiecutter.s.split()", "cookiecutter.s.replace(' ', '-')",
    "cookiecutter.s.startswith('  H')", "cookiecutter.s.rfind('o')", "cookiecutter.s.find('o')", "cookiecutter.s.count('o')",
    "cookiecutter.u.lower()", "cookiecutter.u.upper()", "cookiecutter.u.rfind('.')", "cookiecutter.u.find('.')",
    "cookiecutter.u.lower()[cookiecutter.u.rfind('.')+1:]", "cookiecutter.u | lower | replace('.', '/')",
    "cookiecutter.u | upper", "cookiecutter.u.title()", "cookiecutter.u | title", "cookiecutter.u.capitalize()",
    "cookiecutter.s | title", "cookiecutter.s | capitalize", "cookiecutter.s | trim", "cookiecutter.s | length",
    "cookiecutter.u | length", "cookiecutter.s | wordcount", "cookiecutter.s | reverse", "cookiecutter.s.zfill(30)",
    "cookiecutter.s.isalpha()", "cookiecutter.s.endswith('  ')", "cookiecutter.s.lstrip()", "cookiecutter.s.rstrip()",
    "cookiecutter.s.splitlines()", "cookiecutter.s.partition('-')", "cookiecutter.s.rsplit('-', 1)",
    "cookiecutter.s.ljust(25)", "cookiecutter.s.swapcase()", "cookiecutter.s.casefold()", "cookiecutter.s.index('W')",
    "cookiecutter.s[2:7]", "cookiecutter.s[-3:]", "cookiecutter.s * 2", "cookiecutter.s + '!'",
    "cookiecutter.l | first", "[3,1,2] | sort", "[1,2] | join('-')", "'5' | int + 1", "'x' | int",
    "2.567 | round(1)", "2.5 | round", "cookiecutter.h | tojson", "cookiecutter.h | e", "cookiecutter.h",
    "'abc'[::-1]", "'x' ~ 1", "'a' * 3", "'abcdefghij' | truncate(5)", "[1,2,3] | sum", "'hello' | center(9)",
    "{'b':1,'a':2} | dictsort", "3 | string", "1.0", "1e3", "10 / 4", "-7 // 2", "-7 % 3", "0.1 + 0.2", "2 ** 0.5",
    "[1,2] | list", "'ab' | list", "range(3) | list", "[1, 'a', none, true]", "{'a': none}",
    "'a\\nb' | indent(2)", "'x y' | urlencode", "'%s' | format('q')", "[1,2,3] | max", "[] | first",
    "'abc' | batch(2) | list", "[1,2,3] | map('string') | join(',')", "[{'a':1},{'a':2}] | map(attribute='a') | list",
    "[1,2,3] | select('odd') | list", "'  x  ' | trim('x')", "'Hello' | replace('l', 'L', 1)", "'a-b' | split('-')",
    "cookiecutter.n | default('d')", "cookiecutter.n | default('d', true)", "cookiecutter.e | default('d', true)",
    "cookiecutter.d.k", "cookiecutter.d['k']", "cookiecutter.d.get('zz', 'dflt')", "cookiecutter.d.keys() | list",
    "cookiecutter.d | length", "cookiecutter['s'] | length", "1 if cookiecutter.e else 2", "cookiecutter.e is none",
    "'%-5s|' % 'ab'", "'{:>5}'.format('ab')", "'{0}{0}'.format('ab')", "'{a}'.format(a=1)",
]


for i, e in enumerate(EXPRS):
    make(f"x{i:03d}", {"s": "  Hello World-foo_bar  ", "u": "ÄÖÜ.straße.ß", "l": [["x", "y"]], "h": "a<b>&'c\"",
                       "n": None, "e": "", "d": {"k": "v"}},
         {"o.txt": "{{ " + e + " }}\n", "expr": "{% raw %}" + e + "{% endraw %}"})

make("t26c_newlines_only", {}, {"crlf.txt": b"a {{ cookiecutter.project_name }}\r\nb\r\n", "mixed.txt": b"a\nb\r\nc\rd\n",
                                "cr.txt": b"a\rb {{ cookiecutter.project_name }}\r", "crfirst.txt": b"a\rb\r\nc\n",
                                "lf_then_crlf.txt": b"{% if true %}\nx\r\n{% endif %}\r\n"})
make("t26d_real_binary", {}, {"bin.dat": bytes(range(256)) * 8})
make("t26b_latin1", {}, {"latin1.txt": "caf\xe9 {{ cookiecutter.project_name }}\n".encode("latin-1")})
make("t44_int_keys_bool_extra", {"flag": True}, {"x.txt": "{% if cookiecutter.flag %}on{% else %}off{% endif %} {{ cookiecutter.flag }}\n"})
print(len(os.listdir(ROOT)))
