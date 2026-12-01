#[test]
fn offline_workflows() {
    assert!(
        std::process::Command::new("python3")
            .args(["tests/workflow.py", env!("CARGO_BIN_EXE_pod2notion")])
            .status()
            .unwrap()
            .success()
    );
}
