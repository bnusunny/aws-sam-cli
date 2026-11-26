"""Writes the adversarial template.yaml corpus into ./inputs/ (python3 -I make_inputs.py <dir>)."""

import os
import sys

OUT = sys.argv[1]
os.makedirs(OUT, exist_ok=True)

FN = """  HelloFn:
    Type: AWS::Serverless::Function
    Properties:
      Handler: app.handler
      Runtime: python3.12
"""
BASE = "AWSTemplateFormatVersion: '2010-09-09'\nTransform: AWS::Serverless-2016-10-31\nResources:\n" + FN

C = {}
C["c01_comments_everywhere"] = """# top comment 1

# top comment 2
AWSTemplateFormatVersion: '2010-09-09' # eol on root
# before transform
Transform: AWS::Serverless-2016-10-31
Description: >   # comment after folded indicator
  hello
  world

# before Globals
Globals:  # eol on Globals
  # inside globals
  Function:   # eol on Function
    Timeout: 3  # eol timeout
    # trailing in function

  # between function and api
  Api:
    Cors: '*'
# before resources
Resources:
  # inside resources
  HelloFn:
    Type: AWS::Serverless::Function
    Properties:
      Handler: app.handler   # handler
      Runtime: python3.12
      Events:
        # before event
        E:
          Type: Api # api
          Properties:
            Path: /x
            Method: get
  # end of resources at indent 2
# end of file comment
"""
C["c02_comment_after_last_value_no_nl"] = BASE + "# final comment without newline"
C["c03_comments_only_between_resources"] = """Resources:
  A:
    Type: AWS::SNS::Topic
    # c between A props

    # c2 after blank

  B:
    Type: AWS::SNS::Topic
"""
C["c04_flow_mapping_values"] = BASE + """      Environment: {Variables: {A: 1, B: "two", C: 'three'}}
      Tags: {k1: v1, k2: v2}
"""
C["c05_flow_seq_values"] = BASE + """      Layers: [!Ref L1, !Ref L2, arn:aws:lambda:us-east-1:123:layer:x:1]
      Architectures: [x86_64]
"""
C["c06_nested_flow"] = BASE + """      Policies: [{Statement: [{Effect: Allow, Action: [s3:GetObject, 's3:Put*'], Resource: '*'}]}]
"""
C["c07_flow_multiline"] = BASE + """      Environment: {
        Variables: {
          A: 1,
          B: 2
        }
      }
"""
C["c08_quoted_keys"] = """Resources:
  "Quoted":
    Type: AWS::SNS::Topic
    Properties:
      'TopicName': x
      "Display Name": "y"
"""
C["c09_sq_escapes"] = BASE + """      Description: 'it''s a ''quoted'' string with "dq" inside'
"""
C["c10_dq_escapes"] = BASE + """      Description: "tab\\there\\nnewline \\"q\\" \\\\ backslash \\u00e9 \\x41"
"""
C["c11_long_plain_line"] = BASE + """      Description: This is a very long plain scalar line that certainly exceeds the eighty column width limit of ruamel yaml emitter defaults
"""
C["c12_long_dq_line"] = BASE + """      Description: "This is a very long double quoted scalar line that certainly exceeds the eighty column width limit of ruamel"
"""
C["c13_long_sq_line"] = BASE + """      Description: 'This is a very long single quoted scalar line that certainly exceeds the eighty column width limit of ruamel'
"""
C["c14_long_no_spaces"] = BASE + """      CodeUri: s3://bucket/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/x.zip
"""
C["c15_multiline_plain"] = BASE + """      Description: this is a plain
        scalar spread over
        three lines
"""
C["c16_multiline_dq"] = BASE + """      Description: "double quoted
        over two lines"
"""
C["c17_block_literal"] = BASE + """      InlineCode: |
        def handler(e, c):
            return 1
"""
C["c18_block_folded"] = BASE + """      Description: >
        folded text
        continues here

        new paragraph
"""
C["c19_block_strip"] = BASE + """      InlineCode: |-
        no trailing newline
"""
C["c20_block_keep"] = BASE + """      InlineCode: |+
        keep trailing newlines


Outputs:
  O:
    Value: 1
"""
C["c21_block_indent_indicator"] = BASE + """      InlineCode: |2
          indented by indicator
        base
"""
C["c22_block_folded_keep_indicator"] = BASE + """      Description: >2-
           more indented
         text
"""
C["c23_block_with_comment"] = BASE + """      InlineCode: | # comment on indicator
        x = 1
"""
C["c24_doc_start"] = "---\n" + BASE
C["c25_doc_start_end"] = "---\n" + BASE + "...\n"
C["c26_doc_start_comment"] = "# header\n--- # start\n" + BASE
C["c27_empty_values"] = BASE + """      Description:
      Environment:
Outputs:
"""
C["c28_nulls"] = BASE + """      Description: null
      KmsKeyArn: ~
      Role: Null
"""
C["c29_yaml11_bools"] = BASE + """      Environment:
        Variables:
          A: yes
          B: no
          C: on
          D: off
          E: y
          F: N
          G: True
          H: FALSE
"""
C["c30_numbers"] = BASE + """      Timeout: 030
      MemorySize: 0x80
      Weight: 1_000
      Version: 1.10
      Ratio: .5
      Exp: 1e3
      Oct: 0o17
      Neg: -0
"""
C["c31_dates"] = BASE + """      Description: 2024-01-02
      Stamp: 2001-12-14t21:59:43.10-05:00
      Bad: 2024-13-45
"""
C["c32_globals_tracing_already"] = """Globals:
  Function:
    Tracing: PassThrough
    Timeout: 3
  Api:
    TracingEnabled: false
Resources:
""" + FN
C["c33_globals_api_only"] = """Globals:
  Api:
    Cors: '*'
Resources:
""" + FN
C["c34_globals_empty_flow"] = """Globals: {}
Resources:
""" + FN
C["c35_globals_null"] = """Globals:
Resources:
""" + FN
C["c36_globals_function_empty"] = """Globals:
  Function: {}
Resources:
""" + FN
C["c37_globals_function_null"] = """Globals:
  Function:
  Api:
Resources:
""" + FN
C["c38_globals_flow_function"] = """Globals:
  Function: {Timeout: 3, Runtime: python3.12}
Resources:
""" + FN
C["c39_globals_at_end"] = BASE + """Globals:
  Function:
    Timeout: 3 # t
"""
C["c40_globals_is_string"] = """Globals: none
Resources:
""" + FN
C["c41_globals_is_list"] = """Globals:
  - Function
Resources:
""" + FN
C["c42_resources_missing"] = "AWSTemplateFormatVersion: '2010-09-09'\nOutputs:\n  O:\n    Value: 1\n"
C["c43_resources_empty"] = "AWSTemplateFormatVersion: '2010-09-09'\nResources: {}\n"
C["c44_resources_null"] = "AWSTemplateFormatVersion: '2010-09-09'\nResources:\n"
C["c45_crlf"] = BASE.replace("\n", "\r\n")
C["c46_crlf_globals_comment"] = ("# c\nGlobals:\n  Function:\n    Timeout: 3 # x\nResources:\n" + FN).replace("\n", "\r\n")
C["c47_tab_in_value"] = BASE + "      Description: a\tb\n"
C["c48_tab_indent"] = BASE + "\tDescription: bad\n"
C["c49_bom"] = "\ufeff" + BASE
C["c50_unicode"] = BASE + "      Description: héllo wörld — 日本語 🚀\n      Tags:\n        名前: 値\n"
C["c51_unicode_long"] = BASE + "      Description: " + "日本語のテキスト " * 12 + "\n"
C["c52_deep_nesting"] = BASE + "      Metadata:\n" + "".join("        " + "  " * i + f"L{i}:\n" for i in range(30)) + "        " + "  " * 30 + "leaf: 1\n"
C["c53_seq_not_indented"] = BASE + """      Policies:
      - S3ReadPolicy:
          BucketName: b
      - AWSLambdaBasicExecutionRole
"""
C["c54_seq_indented_4"] = BASE + """      Policies:
          - S3ReadPolicy:
                BucketName: b
          - x
"""
C["c55_keys_with_colons"] = BASE + """      Environment:
        Variables:
          "a:b": c
          url: http://example.com:8080/path
          time: 12:30:00
"""
C["c56_intrinsics_short"] = BASE + """      Role: !GetAtt Role.Arn
      Description: !Sub "${AWS::StackName}-fn"
      CodeUri: !If [IsProd, prod/, dev/]
      Layers:
        - !Ref Layer
        - !Select [0, !Split [",", !Ref Csv]]
      Tags:
        a: !Join ["-", [!Ref AWS::Region, x]]
Conditions:
  IsProd: !Equals [!Ref Env, prod]
  NotProd: !Not [!Condition IsProd]
"""
C["c57_sub_block"] = BASE + """      Description: !Sub |
        line ${AWS::Region}
        line2
"""
C["c58_getatt_list"] = BASE + """      Role: !GetAtt [Role, Arn]
"""
C["c59_alias"] = """Resources:
  A: &x
    Type: AWS::SNS::Topic
  B: *x
"""
C["c60_merge_key"] = """Resources:
  A: &x
    Type: AWS::SNS::Topic
  B:
    <<: *x
"""
C["c61_invalid_yaml_unclosed"] = BASE + "      Description: [a, b\n"
C["c62_invalid_indent"] = "Resources:\n  A:\n    Type: x\n   B: y\n"
C["c63_duplicate_keys"] = BASE + "      Runtime: nodejs20.x\n"
C["c64_json_template"] = '{"Resources": {"A": {"Type": "AWS::SNS::Topic"}}}\n'
C["c65_json_pretty"] = '{\n  "AWSTemplateFormatVersion": "2010-09-09",\n  "Resources": {\n    "A": {\n      "Type": "AWS::SNS::Topic",\n      "Properties": {"TopicName": "t"}\n    }\n  }\n}\n'
C["c66_empty_file"] = ""
C["c67_only_comment"] = "# nothing here\n"
C["c68_root_list"] = "- a\n- b\n"
C["c69_root_scalar"] = "hello\n"
C["c70_special_strings"] = BASE + """      Environment:
        Variables:
          A: '@at'
          B: '`tick'
          C: '%pct'
          D: '- dash'
          E: '? q'
          F: ': colon'
          G: 'yes'
          H: '123'
          I: ''
          J: ' lead space'
          K: 'trail space '
          L: 'a # not comment'
          M: '#hash'
          N: '!bang'
          O: '&amp'
          P: '*star'
          Q: '|pipe'
          R: '>gt'
          S: "'"
          T: '"'
          U: '{brace'
          V: '[bracket'
          W: '~'
          X: 'null'
          Y: '1.5'
          Z: '0x1F'
"""
C["c71_trailing_spaces"] = BASE.replace("\n", "   \n")
C["c72_no_trailing_newline"] = BASE.rstrip("\n")
C["c73_many_blank_lines"] = BASE.replace("Resources:\n", "\n\n\n\nResources:\n\n\n") + "\n\n\n"
C["c74_indent_4"] = """Resources:
    HelloFn:
        Type: AWS::Serverless::Function
        Properties:
            Runtime: python3.12
            Events:
                - a
                - b
"""
C["c75_explicit_key"] = BASE + "      ? Complex\n      : value\n"
C["c76_int_keys"] = BASE + "      Mapping:\n        1: one\n        02: two\n"
C["c77_tag_core"] = BASE + "      Description: !!str 123\n"
C["c78_custom_tag_map"] = BASE + "      Metadata: !Custom\n        a: 1\n"
C["c79_directive"] = "%YAML 1.2\n---\n" + BASE
C["c80_multi_doc"] = BASE + "---\nsecond: doc\n"
C["c81_comment_in_flow"] = BASE + """      Layers: [a, # c1
        b]
"""
C["c82_seq_of_seqs"] = BASE + """      Matrix:
        - - a
          - b
        - - c
"""
C["c83_seq_comments"] = BASE + """      Policies:
        # before first
        - a  # eol a
        # between
        - b
        # after last
Outputs:
  O:
    Value: 1
"""
C["c84_long_key"] = BASE + "      " + "K" * 130 + ": v\n"
C["c85_long_flow_seq"] = BASE + "      Layers: [" + ", ".join(f"arn:aws:lambda:us-east-1:123456789012:layer:l{i}:1" for i in range(4)) + "]\n"
C["c86_dq_long_with_escape_near_wrap"] = BASE + '      Description: "' + "word " * 14 + '\\t' + "word " * 6 + '"\n'
C["c87_sq_with_newline_folding"] = BASE + "      Description: 'line one\n\n        line two'\n"
C["c88_globals_comment_tail"] = """Globals:
  Function:
    Timeout: 3
    # trailing comment in Function

# comment before Resources
Resources:
""" + FN
C["c89_globals_function_ends_with_block"] = """Globals:
  Function:
    Description: |
      hi
Resources:
""" + FN
C["c90_loggingconfig_existing"] = """Globals:
  Function:
    LoggingConfig:
      LogFormat: Text
Resources:
""" + FN
C["c91_resources_flow"] = "Resources: {A: {Type: 'AWS::SNS::Topic'}}\n"
C["c92_root_flow"] = "{Resources: {A: {Type: x}}, Globals: {Function: {Timeout: 3}}}\n"
C["c93_cr_only"] = BASE.replace("\n", "\r")
C["c94_nbsp_and_controls"] = BASE + "      Description: a\u00a0b\u2028c\n"
C["c95_surrogate_like_escape"] = BASE + '      Description: "\\ud83d\\ude80"\n'
C["c96_anchor_scalar"] = BASE + "      Description: &d text\n      Handler2: *d\n"
C["c97_deep_flow"] = BASE + "      X: " + "[" * 40 + "]" * 40 + "\n"
C["c98_huge_indent_block"] = BASE + "      InlineCode: |\n" + "".join(" " * (8 + i) + "x\n" for i in range(5))
C["c99_question_plain"] = BASE + "      Description: ?not a key\n      Other: -not seq\n"
C["d01_date_valid"] = BASE + "      Description: 2024-01-02\n"
C["d02_date_bad_day"] = BASE + "      Description: 2024-02-30\n"
C["d03_date_bad_month"] = BASE + "      Description: 2024-13-01\n"
C["d04_date_short"] = BASE + "      Description: 2024-1-2\n"
C["d05_floats"] = BASE + "      A: 1.10\n      B: .5\n      C: 1e3\n      D: -0.0\n      E: .inf\n      F: .nan\n      G: 1_0.5\n"
C["d06_octal_12"] = BASE + "      A: 0o17\n"
C["d07_leading_zero"] = BASE + "      A: 030\n      B: 0009\n"
C["d08_underscore_int"] = BASE + "      A: 1_000\n      B: +12\n      C: -0\n"
C["d09_flow_colon_warn"] = "Resources:\n  P:\n    Type: AWS::S3::BucketPolicy\n    Properties:\n      R: !Join [ \"\", [ \"arn:aws:cloudfront::\", \":distribution/\", !Ref D ] ]\n"
C["d10_flow_colon_warn_globals"] = "Globals:\n  Function:\n    Timeout: 3\nResources:\n  P:\n    Type: X\n    Properties:\n      R: [ \":a\", \"b: c\", \"-x\" ]\n"
C["d11_bool_case"] = BASE + "      A: tRUE\n      B: False\n"
C["d12_dq_unicode_escapes"] = BASE + '      A: "\\u00e9\\U0001F680\\x7f\\0\\a\\e\\N\\_\\L\\P"\n'
C["d13_key_needs_quote"] = BASE + "      Environment:\n        Variables:\n          'yes': 1\n          '1': 2\n          'null': 3\n          '': 4\n"
C["d14_trailing_ws_in_dq"] = BASE + '      A: "trail   "\n      B: "   lead"\n'
C["d15_comment_after_seq_dash"] = BASE + "      Policies:\n        - # comment after dash\n          a\n"
C["d16_globals_comment_only"] = "Globals:\n  # nothing\nResources:\n" + FN
C["d17_eol_comment_on_empty_function"] = "Globals:\n  Function: # empty\n  Api:\n    Cors: x\nResources:\n" + FN
C["d18_long_comment"] = BASE + "      # " + "long comment " * 12 + "\n      Timeout: 3\n"
C["d19_sq_long_with_doubled_quote"] = BASE + "      Description: '" + "it''s " * 20 + "'\n"
C["d20_block_literal_trailing_spaces"] = BASE + "      InlineCode: |\n        a   \n        b\t\n"

for n, t in C.items():
    with open(os.path.join(OUT, n + ".yaml"), "wb") as f:
        f.write(t.encode("utf-8"))
print(len(C))
