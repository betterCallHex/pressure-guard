use std::process::Command;

#[test]
fn version_prints_the_package_version() {
    for flag in ["--version", "-V"] {
        let output = Command::new(env!("CARGO_BIN_EXE_pressure-guard")).arg(flag).output().unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout).unwrap(), format!("pressure-guard {}\n", env!("CARGO_PKG_VERSION")));
    }
}
