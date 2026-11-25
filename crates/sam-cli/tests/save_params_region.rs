//! The region `--save-params` writes when none is given: botocore's resolution, which reads
//! `AWS_DEFAULT_REGION` and the config file but never `AWS_REGION`. Its own test binary (one
//! test) because it sets process env vars.

use sam_cli::params::default_aws_region;

#[test]
fn default_region_follows_botocore() {
    let d = tempfile::tempdir().unwrap();
    let cfg = d.path().join("config");
    std::fs::write(
        &cfg,
        "[default]\nregion = ap-south-1\n[profile dev]\ns3 =\n  region = nested\nregion = eu-north-1\n",
    )
    .unwrap();
    for k in [
        "AWS_REGION",
        "AWS_DEFAULT_REGION",
        "AWS_PROFILE",
        "AWS_DEFAULT_PROFILE",
    ] {
        std::env::remove_var(k);
    }
    std::env::set_var("AWS_CONFIG_FILE", "/dev/null");
    // Python (AWS_CONFIG_FILE=/dev/null): AWS_REGION alone is ignored.
    std::env::set_var("AWS_REGION", "eu-west-1");
    assert_eq!(default_aws_region(None), "us-east-1");
    std::env::set_var("AWS_DEFAULT_REGION", "eu-west-2");
    assert_eq!(default_aws_region(None), "eu-west-2");
    std::env::remove_var("AWS_DEFAULT_REGION");
    std::env::remove_var("AWS_REGION");

    std::env::set_var("AWS_CONFIG_FILE", &cfg);
    assert_eq!(default_aws_region(None), "ap-south-1");
    assert_eq!(default_aws_region(Some("dev")), "eu-north-1");
    std::env::set_var("AWS_PROFILE", "dev");
    assert_eq!(default_aws_region(None), "eu-north-1");
    assert_eq!(default_aws_region(Some("nope")), "us-east-1");
    std::env::set_var("AWS_DEFAULT_REGION", "sa-east-1");
    assert_eq!(
        default_aws_region(Some("dev")),
        "sa-east-1",
        "env beats the file"
    );
}
