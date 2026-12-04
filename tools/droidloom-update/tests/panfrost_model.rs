//! Tests the prepared pinned Mesa model lookup against real Mali GPU IDs.
use std::{path::Path, process::Command};

#[test]
#[ignore = "requires prepared .work/arch/build/mesa-source and a host C compiler"]
fn panfrost_recognizes_supported_gpus_without_changing_other_models() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let source = repo.join(".work/arch/build/mesa-source");
    let temp = tempfile::tempdir().unwrap();
    let binary = temp.path().join("model-test");
    let model = "src/panfrost/model/pan_model.c";
    std::fs::create_dir_all(temp.path().join("src/panfrost/model")).unwrap();
    std::fs::copy(source.join(model), temp.path().join(model)).unwrap();
    let patch = repo.join("android/aosp-patches/0042-mesa-panfrost-g78-g710.patch");
    let patched = Command::new("git")
        .env("GIT_CEILING_DIRECTORIES", temp.path().parent().unwrap())
        .arg("-C")
        .arg(temp.path())
        .arg("apply")
        .arg(patch.canonicalize().unwrap())
        .status()
        .unwrap();
    assert!(patched.success());
    let compile = Command::new("cc")
        .args(["-std=gnu11", "-I"])
        .arg(source.join("src"))
        .arg("-I")
        .arg(source.join("src/panfrost/model"))
        .arg(temp.path().join(model))
        .arg(repo.join("android/mesa/tests/panfrost_model.c"))
        .arg("-o")
        .arg(&binary)
        .output()
        .unwrap();
    assert!(
        compile.status.success(),
        "{}",
        String::from_utf8_lossy(&compile.stderr)
    );
    assert!(Command::new(binary).status().unwrap().success());
}
