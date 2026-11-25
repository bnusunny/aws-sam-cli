//! `--layer-cache-basedir` defaults to `Path.home() / ".aws-sam/layers-pkg"` of the user
//! running the command, not of the machine the table was generated on. Its own test binary
//! (one test) because it sets `HOME`.

use std::ffi::OsString;

use sam_cli::params::{self, ResolveOptions};
use sam_cli::Parsed;

#[test]
fn layer_cache_basedir_follows_home_at_runtime() {
    for home in ["/tmp/otherhome", "/srv/u2"] {
        std::env::set_var("HOME", home);
        let argv: Vec<OsString> = ["sam", "local", "invoke"].map(OsString::from).to_vec();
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
        let inv = params::resolve(&command, spec, &matches, &opts).unwrap();
        assert_eq!(
            inv.str("layer_cache_basedir"),
            Some(format!("{home}/.aws-sam/layers-pkg").as_str())
        );
    }
}
