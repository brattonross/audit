use std::process::Command;

#[test]
fn detects_both_lockfiles() {
    let out = Command::new(env!("CARGO_BIN_EXE_audit"))
        .arg("--format")
        .arg("json")
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.code() == Some(0) || out.status.code() == Some(2),
        "unexpected exit {:?}\nstderr: {}",
        out.status.code(),
        stderr,
    );
    assert!(stdout.contains("test_package"), "expected npm project");
    assert!(stdout.contains("pnpm"), "expected pnpm project");
}

#[test]
fn exit_code_detects_upgrades() {
    let out = Command::new(env!("CARGO_BIN_EXE_audit"))
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn up_to_date_project_exits_zero() {
    let out = Command::new(env!("CARGO_BIN_EXE_audit"))
        .arg("--max-depth")
        .arg("0")
        .arg("tests/npm")
        .output()
        .unwrap();

    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("all up to date"));
}

#[test]
fn json_output_is_valid() {
    let out = Command::new(env!("CARGO_BIN_EXE_audit"))
        .arg("--format")
        .arg("json")
        .arg("--max-depth")
        .arg("0")
        .arg("tests/npm")
        .output()
        .unwrap();

    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let projects = parsed["projects"].as_array().unwrap();
    assert!(!projects.is_empty());
    for p in projects {
        assert!(p["project"].is_string());
        assert!(p["outdated"].is_array());
    }
}

#[test]
fn markdown_output() {
    let out = Command::new(env!("CARGO_BIN_EXE_audit"))
        .arg("--format")
        .arg("markdown")
        .arg("--max-depth")
        .arg("0")
        .arg("tests/pnpm")
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    let code = out.status.code();
    assert!(
        code == Some(0) || code == Some(2),
        "unexpected exit {:?}\nstderr: {}",
        code,
        stderr,
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("**pnpm**"));
    assert!(stdout.contains("lodash"));
}

#[test]
fn no_color_flag() {
    let out = Command::new(env!("CARGO_BIN_EXE_audit"))
        .arg("--no-color")
        .arg("--max-depth")
        .arg("0")
        .arg("tests/pnpm")
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains('\x1b'));
}

#[test]
fn unknown_path_prints_error() {
    let out = Command::new(env!("CARGO_BIN_EXE_audit"))
        .arg("/nonexistent/path")
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("no package-lock.json"));
}
