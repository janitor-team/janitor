use std::process::Command;

/// breezy-debian falls back to a plain export only on exit status 2.
#[test]
fn no_build_system_exits_with_status_2() {
    let td = tempfile::tempdir().unwrap();
    let tree = td.path().join("tree");
    std::fs::create_dir(&tree).unwrap();
    std::fs::write(tree.join("notes.txt"), "nothing to build\n").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_janitor-dist"))
        .arg("--directory")
        .arg(&tree)
        .arg("--target-dir")
        .arg(td.path())
        .env_remove("SCHROOT")
        .env_remove("UNSHARE_TARBALL")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2), "{output:?}");
}
