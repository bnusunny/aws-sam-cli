//! Embeds SAM CLI's bundled `sam init` templates (`assets/init-templates`, copied from
//! aws-sam-cli 1.174.1 `samcli/lib/init/templates`) as `(path, bytes, executable)` entries.

use std::fmt::Write as _;
use std::path::Path;

fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, std::path::PathBuf, bool)>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .expect("read assets dir")
        .flatten()
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let p = e.path();
        let ft = e.file_type().expect("file type");
        if ft.is_dir() {
            walk(base, &p, out);
        } else if ft.is_file() {
            use std::os::unix::fs::PermissionsExt;
            let exec = e.metadata().expect("metadata").permissions().mode() & 0o111 != 0;
            let rel = p
                .strip_prefix(base)
                .expect("under base")
                .to_string_lossy()
                .into_owned();
            out.push((rel, p, exec));
        }
    }
}

fn main() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/init-templates");
    println!("cargo:rerun-if-changed={}", base.display());
    let mut files = Vec::new();
    walk(&base, &base, &mut files);
    let mut src = String::from(
        "/// SAM CLI's bundled init templates: (path under `templates/`, content, executable).\npub static FILES: &[(&str, &[u8], bool)] = &[\n",
    );
    for (rel, path, exec) in files {
        println!("cargo:rerun-if-changed={}", path.display());
        writeln!(
            src,
            "    ({rel:?}, include_bytes!({:?}), {exec}),",
            path.display().to_string()
        )
        .expect("write");
    }
    src.push_str("];\n");
    let out = Path::new(&std::env::var("OUT_DIR").expect("OUT_DIR")).join("bundled_templates.rs");
    std::fs::write(out, src).expect("write bundled_templates.rs");
}
