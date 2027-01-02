use super::*;

fn temp_dir(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("iwrs-live-{name}-{}", std::process::id()))
}

#[test]
fn a_replaced_file_reads_back_and_leaves_no_temporary_files() {
    let dir = temp_dir("replace");
    let path = dir.join("nested/data.json");
    LiveHost.replace(&path, b"old").unwrap();
    LiveHost.replace(&path, b"new").unwrap();
    let file = LiveHost.read(&path, 3).unwrap();
    assert_eq!(file.bytes, b"new");
    assert!(file.modified.is_some());
    assert_eq!(
        std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
        1
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_file_over_the_limit_is_refused() {
    let dir = temp_dir("limit");
    let path = dir.join("data.json");
    LiveHost.replace(&path, b"four").unwrap();
    let error = LiveHost.read(&path, 3).err().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_failed_replace_cleans_up_after_itself() {
    let dir = temp_dir("failed");
    // A directory in the way makes the final rename fail.
    let path = dir.join("taken");
    std::fs::create_dir_all(path.join("child")).unwrap();
    assert!(LiveHost.replace(&path, b"data").is_err());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    std::fs::remove_dir_all(&dir).unwrap();
}
