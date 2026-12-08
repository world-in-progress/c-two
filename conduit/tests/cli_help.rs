use assert_cmd::cargo::cargo_bin_cmd;
use predicates::prelude::*;

#[test]
fn c4_help_lists_daemon_commands() {
    cargo_bin_cmd!("c4")
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("  relay "))
        .stdout(predicate::str::contains("  bridge "))
        .stdout(predicate::str::contains("  contract ").not())
        .stdout(predicate::str::contains("  endpoint ").not())
        .stdout(predicate::str::contains("  registry ").not());
}

#[test]
fn c4_version_prints_package_version() {
    cargo_bin_cmd!("c4")
        .arg("--version")
        .assert()
        .success()
        .stdout(concat!("c4 ", env!("CARGO_PKG_VERSION"), "\n"));
}

#[test]
fn bridge_help_lists_supported_options() {
    let mut command = assert_cmd::cargo::cargo_bin_cmd!("c4");
    let mut result = command.args(["bridge", "--help"]).assert().success();
    for flag in [
        "--bind",
        "--quic-bind",
        "--tls-cert",
        "--tls-key",
        "--state-dir",
        "--token",
        "--dry-run",
    ] {
        result = result.stdout(predicate::str::contains(flag));
    }
}
