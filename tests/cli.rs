use std::process::Command;

fn pressure_guard(arguments: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_pressure-guard")).args(arguments).output().unwrap()
}

#[test]
fn help_lists_every_command_and_exits_cleanly() {
    let output = pressure_guard(&["--help"]);
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    for command in ["status", "agents", "log", "summary", "replay", "--since", "--event", "--file", "--version"] {
        assert!(help.contains(command), "{command} missing from {help}");
    }
    let typo = pressure_guard(&["stauts"]);
    assert!(!typo.status.success());
    assert!(String::from_utf8(typo.stderr).unwrap().contains("Did you mean `pressure-guard status`?"));
}

#[test]
fn follow_prints_lines_written_after_it_started_even_across_a_rollover() {
    use std::io::{BufRead, Write};
    let directory = std::env::temp_dir().join(format!("pressure-guard-follow-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let journal = directory.join("pressure-guard.jsonl");
    let entry = |minute: u32| format!("{{\"time\":\"2026-12-15T14:{minute:02}:00.000+01:00\",\"event\":\"woken\",\"message\":\"woken {minute}\"}}\n");
    std::fs::write(&journal, entry(0)).unwrap();
    struct Follower(std::process::Child);
    impl Drop for Follower {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut follower = Follower(
        Command::new(env!("CARGO_BIN_EXE_pressure-guard"))
            .args(["log", "--follow", "--brief", "--file", journal.to_str().unwrap()])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let (lines, received) = std::sync::mpsc::channel();
    let stdout = follower.0.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = lines.send(line);
        }
    });
    let next = || received.recv_timeout(std::time::Duration::from_secs(10)).expect("no line within 10 s");
    assert_eq!(next(), "14:00:00 woken: woken 0");
    std::fs::OpenOptions::new().append(true).open(&journal).unwrap().write_all(entry(1).as_bytes()).unwrap();
    assert_eq!(next(), "14:01:00 woken: woken 1");
    std::fs::rename(&journal, directory.join("pressure-guard.jsonl.1")).unwrap();
    std::fs::write(&journal, entry(2)).unwrap();
    assert_eq!(next(), "14:02:00 woken: woken 2");
    drop(follower);
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn called_by_its_short_name_it_speaks_that_name() {
    let directory = std::env::temp_dir().join(format!("pressure-guard-pgd-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let pgd = directory.join("pgd");
    let _ = std::fs::remove_file(&pgd);
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_pressure-guard"), &pgd).unwrap();
    let typo = Command::new(&pgd).arg("stauts").output().unwrap();
    let help = Command::new(&pgd).output().unwrap();
    std::fs::remove_dir_all(&directory).unwrap();
    assert!(String::from_utf8(typo.stderr).unwrap().contains("Did you mean `pgd status`?"));
    assert!(String::from_utf8(help.stdout).unwrap().starts_with("usage: pgd <command>"));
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
fn log_answers_a_question_in_one_command_and_names_what_it_could_not_find() {
    let directory = std::env::temp_dir().join(format!("pressure-guard-query-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let journal = directory.join("pressure-guard.jsonl");
    let sample = |minute: u32, page_ins: u32| {
        format!("{{\"time\":\"2026-12-15T14:{minute:02}:00.000+01:00\",\"event\":\"sample\",\"user_wait\":{{\"app_page_ins_per_second\":{page_ins}}}}}\n")
    };
    let turns = "{\"time\":\"2026-12-15T14:04:00.000+01:00\",\"event\":\"turns_started\"}\n".to_string();
    std::fs::write(&journal, [sample(1, 900), sample(2, 40), sample(3, 1200), turns].concat()).unwrap();
    let file = journal.to_str().unwrap();
    let first = pressure_guard(&["log", "--file", file, "--event", "sample,turns_started", "--limit", "1"]);
    assert_eq!(String::from_utf8(first.stderr).unwrap(), "", "a limit stops reading early, so it cannot say what the window lacks");
    let top = pressure_guard(&[
        "log", "--file", file, "--where", "user_wait.app_page_ins_per_second>500", "--sort", "-user_wait.app_page_ins_per_second",
        "--limit", "1", "--fields", "time,user_wait.app_page_ins_per_second",
    ]);
    let typo = pressure_guard(&["log", "--file", file, "--event", "smaple", "--fields", "user_wait.app_page_in_per_second"]);
    let refused = pressure_guard(&["summary", "--file", file, "--where", "scan_ms>1"]);
    std::fs::remove_dir_all(&directory).unwrap();
    assert_eq!(String::from_utf8(top.stdout).unwrap(), "time\tuser_wait.app_page_ins_per_second\n2026-12-15 14:03:00\t1200\n");
    let warning = String::from_utf8(typo.stderr).unwrap();
    assert!(typo.status.success());
    assert!(warning.contains("no `smaple` line in that window. Did you mean `sample`?"), "{warning}");
    assert!(!refused.status.success());
}

#[test]
fn version_prints_the_package_version() {
    for flag in ["--version", "-V"] {
        let output = pressure_guard(&[flag]);
        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout).unwrap(), format!("pressure-guard {}\n", env!("CARGO_PKG_VERSION")));
    }
}
