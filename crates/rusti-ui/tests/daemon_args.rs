use std::process::Command;

/// A stray argument must never start a second shell or contact the running one.
#[test]
fn arguments_are_answered_without_starting_the_daemon() {
    let dir = tempfile::tempdir().expect("runtime dir");
    let run = |arg: &str| {
        Command::new(env!("CARGO_BIN_EXE_rustid"))
            .arg(arg)
            .env_clear()
            .env("RUSTI_CONTROL_SOCKET", dir.path().join("ctl"))
            .output()
            .expect("run rustid")
    };
    for flag in ["--version", "-V"] {
        let out = run(flag);
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            concat!("rustid ", env!("CARGO_PKG_VERSION"))
        );
    }
    assert_eq!(run("--help-me").status.code(), Some(2));
    assert!(!dir.path().join("ctl").exists());
}
