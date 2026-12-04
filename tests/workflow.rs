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

#[test]
fn document_workflow() {
    assert!(
        std::process::Command::new("python3")
            .args(["tests/doc_workflow.py", env!("CARGO_BIN_EXE_pod2notion")])
            .status()
            .unwrap()
            .success()
    );
}
