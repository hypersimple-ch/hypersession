use std::fs;
use std::io::Write;

use hypersession_core::RotatingLogFile;

#[test]
fn creates_parent_dirs_appends_and_sets_0600_mode() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested").join("hypersession.log");

    {
        let mut log = RotatingLogFile::open(&path, 1024).unwrap();
        writeln!(log, "first").unwrap();
        log.flush().unwrap();
    }
    {
        let mut log = RotatingLogFile::open(&path, 1024).unwrap();
        writeln!(log, "second").unwrap();
        log.flush().unwrap();
    }

    let content = fs::read_to_string(&path).unwrap();
    assert_eq!(content, "first\nsecond\n");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn rotates_to_dot_one_on_open_and_during_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hypersession.log");
    let backup = RotatingLogFile::backup_path(&path);
    assert_eq!(backup, dir.path().join("hypersession.log.1"));

    // Rotate during session writes.
    {
        let mut log = RotatingLogFile::open(&path, 12).unwrap();
        log.write_all(b"12345678\n").unwrap(); // 9 bytes
        log.write_all(b"abcdefg\n").unwrap(); // exceeds 12 -> rotates first
        log.flush().unwrap();
    }
    assert_eq!(fs::read_to_string(&backup).unwrap(), "12345678\n");
    assert_eq!(fs::read_to_string(&path).unwrap(), "abcdefg\n");

    // Rotate on open when existing file already meets max_bytes.
    fs::write(&path, b"0123456789ab").unwrap(); // 12 bytes == max_bytes
    {
        let mut log = RotatingLogFile::open(&path, 12).unwrap();
        log.write_all(b"fresh\n").unwrap();
        log.flush().unwrap();
    }
    assert_eq!(fs::read_to_string(&backup).unwrap(), "0123456789ab");
    assert_eq!(fs::read_to_string(&path).unwrap(), "fresh\n");
}

#[test]
fn single_write_larger_than_max_bytes_does_not_loop_and_rotates_next() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hypersession.log");
    let backup = RotatingLogFile::backup_path(&path);

    let mut log = RotatingLogFile::open(&path, 5).unwrap();
    log.write_all(b"oversized-entry\n").unwrap();
    log.flush().unwrap();
    assert!(!backup.exists());
    assert_eq!(fs::read_to_string(&path).unwrap(), "oversized-entry\n");

    log.write_all(b"next\n").unwrap();
    log.flush().unwrap();
    assert_eq!(fs::read_to_string(&backup).unwrap(), "oversized-entry\n");
    assert_eq!(fs::read_to_string(&path).unwrap(), "next\n");
}

#[cfg(unix)]
#[test]
fn tightens_existing_looser_permissions_to_0600_on_open() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hypersession.log");
    fs::write(&path, b"hi\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

    let _log = RotatingLogFile::open(&path, 1024).unwrap();
    let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[cfg(unix)]
#[test]
fn truncates_in_place_when_backup_rename_fails_to_bound_size() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hypersession.log");
    let backup = RotatingLogFile::backup_path(&path);

    // Block fs::rename(path, backup) by placing a non-empty directory at backup.
    fs::create_dir_all(&backup).unwrap();
    fs::write(backup.join("blocker"), b"x").unwrap();

    // 1. Oversized existing file on open truncates in place.
    fs::write(&path, b"0123456789abcdef").unwrap();
    {
        let mut log = RotatingLogFile::open(&path, 10).unwrap();
        log.write_all(b"fresh\n").unwrap();
        log.flush().unwrap();
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), "fresh\n");
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

    // 2. Exceeding max_bytes during writes truncates in place.
    {
        let mut log = RotatingLogFile::open(&path, 10).unwrap();
        log.write_all(b"12345678\n").unwrap(); // 9 bytes -> triggers truncate (6 + 9 > 10)
        log.flush().unwrap();
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), "12345678\n");
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
}
