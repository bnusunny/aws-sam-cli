//! `samcli/lib/cfn_language_extensions/serialization.py` (JSON half).
//!
//! `serialize_to_yaml` is not ported: SAM CLI never calls it (commands write templates
//! with `samcli.yamlhelper.yaml_dump`, which sam-deploy's `pyyaml` module ports).

use serde_json::{Map, Value};

use sam_template::pyjson::{dumps, DumpOptions};

/// `serialize_to_json(template, indent=2, sort_keys=False)`: `ensure_ascii=False`.
pub fn serialize_to_json(
    template: &Map<String, Value>,
    indent: Option<usize>,
    sort_keys: bool,
) -> String {
    let opts = DumpOptions {
        sort_keys,
        ensure_ascii: false,
        indent: indent.map(|n| " ".repeat(n)),
        separators: None,
    };
    dumps(&Value::Object(template.clone()), &opts)
}
