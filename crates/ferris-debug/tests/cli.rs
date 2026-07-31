use std::process::Command;

#[test]
fn help_advertises_the_production_measurement_path() {
    let output = Command::new(env!("CARGO_BIN_EXE_ferris-debug"))
        .args(["--production-path", "--help"])
        .output()
        .expect("run ferris-debug help");

    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--production-path"));
}
