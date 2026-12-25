use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;

pub struct RotatingLogFile {
    path: PathBuf,
    backup_path: PathBuf,
    max_bytes: u64,
    written: u64,
    file: File,
}

impl RotatingLogFile {
    pub fn open(path: &Path, max_bytes: u64) -> io::Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let backup_path = Self::backup_path(path);
        let existing_len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        let written = if max_bytes > 0 && existing_len >= max_bytes {
            rotate_file(path, &backup_path);
            0
        } else {
            existing_len
        };
        let file = open_private_append(path)?;
        Ok(Self {
            path: path.to_path_buf(),
            backup_path,
            max_bytes,
            written,
            file,
        })
    }

    pub fn backup_path(path: &Path) -> PathBuf {
        let mut os: OsString = path.as_os_str().to_os_string();
        os.push(".1");
        PathBuf::from(os)
    }

    fn maybe_rotate(&mut self, incoming_len: u64) {
        if self.max_bytes == 0 || self.written == 0 {
            return;
        }
        if self.written.saturating_add(incoming_len) <= self.max_bytes {
            return;
        }
        let _ = self.file.flush();
        rotate_file(&self.path, &self.backup_path);
        if let Ok(fresh) = open_private_append(&self.path) {
            self.file = fresh;
            self.written = 0;
        }
    }
}

fn rotate_file(path: &Path, backup_path: &Path) {
    if let Err(err) = fs::rename(path, backup_path)
        && err.kind() != io::ErrorKind::NotFound
    {
        // Best-effort rotation; leave the current file intact if rename fails.
    }
}

fn open_private_append(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(file)
}

impl Write for RotatingLogFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.maybe_rotate(buf.len() as u64);
        let n = self.file.write(buf)?;
        self.written = self.written.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

pub fn init_tui_file_logging(log_path: &Path, env_filter: tracing_subscriber::EnvFilter) {
    let Ok(writer) = RotatingLogFile::open(log_path, MAX_LOG_FILE_BYTES) else {
        return;
    };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_ansi(false)
        .with_writer(Mutex::new(writer))
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
