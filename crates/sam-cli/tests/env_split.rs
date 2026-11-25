//! click splits the env var of a `multiple` option (`SAM_DEBUG_PORT="5858 5859"` gives
//! `(5858, 5859)`). Its own test binary (one test) because it sets process env vars.

use std::ffi::OsString;

use sam_cli::params::{self, Invocation, ParamsError, ResolveOptions, Source};
use sam_cli::Parsed;
use serde_json::json;

fn resolve(argv: &[&str]) -> Result<Invocation, ParamsError> {
    let argv: Vec<OsString> = std::iter::once("sam")
        .chain(argv.iter().copied())
        .map(OsString::from)
        .collect();
    let (
        Parsed::Leaf {
            spec,
            command,
            matches,
        },
        _,
    ) = sam_cli::parse(argv).unwrap()
    else {
        panic!("not a leaf")
    };
    let opts = ResolveOptions {
        use_config: false,
        check_required: false,
        ..Default::default()
    };
    params::resolve(&command, spec, &matches, &opts)
}

#[test]
fn multiple_option_env_var_is_split_like_click() {
    for cmd in [
        &["local", "invoke"][..],
        &["local", "start-api"],
        &["local", "start-lambda"],
    ] {
        for (env, want) in [
            ("5858 5859", Some(json!([5858, 5859]))),
            ("  5858\t5859\n", Some(json!([5858, 5859]))),
            ("5858", Some(json!([5858]))),
            ("", None), // empty is unset
        ] {
            std::env::set_var("SAM_DEBUG_PORT", env);
            let inv = resolve(cmd).unwrap_or_else(|e| panic!("{cmd:?} {env:?}: {e:?}"));
            let p = inv.param("debug_port").unwrap();
            match want {
                Some(v) => assert_eq!((&p.value, p.source), (&v, Source::Environment), "{env:?}"),
                None => assert_eq!(
                    (&p.value, p.source),
                    (&json!([]), Source::Default),
                    "{env:?}"
                ),
            }
        }
        // The command line still wins over the env var.
        std::env::set_var("SAM_DEBUG_PORT", "1 2");
        let mut argv = cmd.to_vec();
        argv.extend(["-d", "9"]);
        let inv = resolve(&argv).unwrap();
        assert_eq!(inv.get("debug_port"), &json!([9]));
        // A bad piece is click's usage error (exit 2).
        std::env::set_var("SAM_DEBUG_PORT", "5858 x");
        match resolve(cmd) {
            Err(ParamsError::Usage(e)) => {
                assert_eq!(e.exit_code(), 2);
                assert!(e.to_string().contains("'x' is not a valid integer"), "{e}");
            }
            other => panic!("{other:?}"),
        }
    }
    std::env::remove_var("SAM_DEBUG_PORT");
}
