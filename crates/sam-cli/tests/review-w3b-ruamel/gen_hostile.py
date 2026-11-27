"""Hostile / large inputs (not committed as files; review_r10_w3b_hostile.rs builds the same).

    python3 -I gen_hostile.py <dir>
"""

import os
import sys

D = sys.argv[1]
os.makedirs(D, exist_ok=True)
FN = "  Fn:\n    Type: AWS::Serverless::Function\n    Properties:\n      Handler: app.handler\n"


def put(n, t):
    with open(os.path.join(D, n + ".yaml"), "w", newline="") as f:
        f.write(t)


for n in (200, 2000, 100000):  # block_* use min(n, 5000): indentation grows with depth
    put(f"h_flow_seq_{n}", "Resources:\n" + FN + "      L: " + "[" * n + "]" * n + "\n")
    put(f"h_flow_map_{n}", "Resources:\n" + FN + "      L: " + "{a: " * n + "x" + "}" * n + "\n")
    b = min(n, 5000)
    put(f"h_block_map_{b}", "Resources:\n" + FN + "".join(" " * (6 + i) + "k:\n" for i in range(b)) + " " * (6 + b) + "v\n")
    put(f"h_block_seq_{b}", "Resources:\n" + FN + "      L:\n" + "".join(" " * (8 + 2 * i) + "-\n" for i in range(b)))
put("h_laughs_6", "".join(f"l{i}: &l{i} [" + ", ".join([f"*l{i-1}" if i else "x"] * 10) + "]\n" for i in range(6)) + "Resources:\n" + FN)
put("h_big_5000", "AWSTemplateFormatVersion: '2010-09-09'\nGlobals:\n  Function:\n    Timeout: 3\nResources:\n" + "".join(
    f"  Fn{i}:  # fn {i}\n    Type: AWS::Serverless::Function\n    Properties:\n      Handler: app.h{i}\n      Code: |\n        line\n      Tags: {{a: '{i}', b: !Ref X}}\n      Events:\n        - &e{i} {{Type: Api}}\n" for i in range(5000)))
put("h_long_line_1m", "Resources:\n" + FN + "      D: " + "a" * 1_000_000 + "\n")
put("h_long_words_200k", "Resources:\n" + FN + "      D: " + "ab " * 200_000 + "\n")
put("h_many_comments_50k", "Resources:\n" + FN + "".join(f"      # c{i}\n" for i in range(50_000)) + "      X: 1\n")
put("h_many_anchors_20k", "Resources:\n" + FN + "".join(f"      K{i}: &a{i} v\n" for i in range(20_000)))
