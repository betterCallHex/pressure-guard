use std::process::Command;

fn pressure_guard(arguments: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_pressure-guard")).args(arguments).output().unwrap()
}

#[test]
fn help_lists_every_command_and_exits_cleanly() {
    let output = pressure_guard(&["--help"]);
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    for command in ["status", "agents", "log", "--since", "--event", "--file", "--version"] {
        assert!(help.contains(command), "{command} missing from {help}");
    }
    let typo = pressure_guard(&["stauts"]);
    assert!(!typo.status.success());
    assert!(String::from_utf8(typo.stderr).unwrap().contains("Did you mean `pressure-guard status`?"));
}

#[test]
fn a_bare_run_from_a_shell_prints_the_help_instead_of_starting_a_second_guard() {
    let output = pressure_guard(&[]);
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout).unwrap().starts_with("usage: pressure-guard <command>"));
}

#[test]
fn log_reads_both_files_of_a_rollover_oldest_first_and_keeps_only_the_matching_lines() {
    let directory = std::env::temp_dir().join(format!("pressure-guard-cli-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let journal = directory.join("pressure-guard.jsonl");
    std::fs::write(
        directory.join("pressure-guard.jsonl.1"),
        "{\"time\":\"2026-12-15T14:00:00.000+01:00\",\"event\":\"started\"}\n{\"time\":\"2026-12-15T14:01:00.000+01:00\",\"event\":\"sample\"}\n",
    )
    .unwrap();
    std::fs::write(
        &journal,
        "{\"time\":\"2026-12-15T14:02:00.000+01:00\",\"event\":\"sample\"}\n{\"time\":\"2026-12-15T14:03:00.000+01:00\",\"event\":\"turns_started\"}\n",
    )
    .unwrap();
    let file = journal.to_str().unwrap();
    let output = pressure_guard(&["log", "--file", file, "--event", "sample", "--since", "2026-12-15T14:01", "--until", "2026-12-15T14:03"]);
    std::fs::remove_dir_all(&directory).unwrap();
    assert!(output.status.success());
    let times: Vec<String> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()["time"].as_str().unwrap()[11..16].to_string())
        .collect();
    assert_eq!(times, ["14:01", "14:02"]);
}

#[test]
fn version_prints_the_package_version() {
    for flag in ["--version", "-V"] {
        let output = pressure_guard(&[flag]);
        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout).unwrap(), format!("pressure-guard {}\n", env!("CARGO_PKG_VERSION")));
    }
}
