use std::{
    io::Write,
    process::{Command, Output, Stdio},
};

fn check(profile: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_nvidia_oc"))
        .args(["--file", "/dev/stdin", "check"])
        .env("PATH", "")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(profile.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn startup_preflight_accepts_complete_ranges_without_authorization() {
    let result =
        check(r#"{"sets":{"0":{"minClock":0,"maxClock":1800},"1":{"powerLimit":220000}}}"#);
    assert!(result.status.success(), "{:?}", result.stderr);
    assert!(String::from_utf8_lossy(&result.stdout).contains("offline validation"));
}

#[test]
fn startup_preflight_identifies_every_gpu_with_an_invalid_range() {
    let result =
        check(r#"{"sets":{"2":{"maxMemClock":5000},"1":{"freqOffset":25},"0":{"minClock":800}}}"#);
    assert_eq!(result.status.code(), Some(1));
    let errors = String::from_utf8(result.stderr).unwrap();
    assert!(errors.contains("GPU 0:"));
    assert!(!errors.contains("GPU 1:"));
    assert!(errors.contains("GPU 2:"));
}
