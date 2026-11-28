//! End-to-end test: run the built binary against local source and destination
//! directories and verify the resulting trees are identical.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// A scratch directory removed when the test finishes.
struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    fn new(label: &str) -> Self {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock after the epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "prsync-e2e-{label}-{}-{timestamp}",
            std::process::id()
        ));
        fs::create_dir(&path).expect("create scratch directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Node {
    Directory,
    File(Vec<u8>),
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Node> {
    let mut nodes = BTreeMap::new();
    collect(root, root, &mut nodes);
    nodes
}

fn collect(root: &Path, current: &Path, nodes: &mut BTreeMap<PathBuf, Node>) {
    for entry in fs::read_dir(current).expect("read directory") {
        let entry = entry.expect("directory entry");
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .expect("entry is below the root")
            .to_path_buf();
        let file_type = entry.file_type().expect("entry type");

        if file_type.is_dir() {
            nodes.insert(relative, Node::Directory);
            collect(root, &path, nodes);
        } else if file_type.is_file() {
            nodes.insert(relative, Node::File(fs::read(&path).expect("read file")));
        }
    }
}

fn run_prsync(source: &Path, destination: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_prsync"))
        .arg("--parallel=3")
        .arg("--recursive")
        .arg("--times")
        .arg(format!("{}/", source.display()))
        .arg(format!("{}/", destination.display()))
        .output()
        .expect("run prsync")
}

#[test]
fn syncs_a_local_tree_including_names_with_spaces() {
    let scratch = ScratchDir::new("sync");
    let source = scratch.path().join("source");
    let destination = scratch.path().join("destination");

    fs::create_dir_all(source.join("nested/deeper")).expect("create source tree");
    fs::create_dir(&destination).expect("create destination");
    fs::write(source.join("alpha.txt"), b"alpha\n").expect("write alpha");
    fs::write(source.join("file with spaces.txt"), b"space content\n")
        .expect("write file with spaces");
    fs::write(source.join("empty.txt"), b"").expect("write empty file");
    fs::write(
        source.join("nested/deeper/data.bin"),
        (0..=255u8).collect::<Vec<u8>>(),
    )
    .expect("write binary data");
    fs::write(source.join("nested/spaced name.txt"), b"nested spaces\n")
        .expect("write nested spaced name");

    let first = run_prsync(&source, &destination);
    assert!(
        first.status.success(),
        "prsync failed: {}\nstdout:\n{}\nstderr:\n{}",
        first.status,
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );

    assert_eq!(
        snapshot(&source),
        snapshot(&destination),
        "source and destination trees must match"
    );

    let second = run_prsync(&source, &destination);
    assert!(
        second.status.success(),
        "second prsync failed: {}\nstdout:\n{}\nstderr:\n{}",
        second.status,
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );

    let stdout = String::from_utf8_lossy(&second.stdout);
    assert!(
        stdout.contains("Nothing to transfer"),
        "an immediate re-run must not transfer anything; stdout was:\n{stdout}"
    );
    assert_eq!(
        snapshot(&source),
        snapshot(&destination),
        "an immediate re-run must leave both trees unchanged"
    );
}

#[test]
fn rejects_an_invalid_parallel_value_without_running_rsync() {
    let output = Command::new(env!("CARGO_BIN_EXE_prsync"))
        .arg("--parallel=0")
        .arg("source")
        .arg("destination")
        .output()
        .expect("run prsync");

    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("usage: prsync"),
        "expected a usage message, got:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "prsync must not start a transfer for an invalid value"
    );
}
