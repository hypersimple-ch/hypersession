use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;

/// Append-only log file writer that enforces `0600` permissions on Unix and
/// rotates to `<path>.1` when exceeding `max_bytes`. If renaming to the backup
/// fails, falls back to truncating in place so log size stays bounded.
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
        let (file, written) = if max_bytes > 0 && existing_len >= max_bytes {
            let truncate = rotate_or_need_truncate(path, &backup_path);
            (open_private(path, truncate)?, 0)
        } else {
            (open_private(path, false)?, existing_len)
        };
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
        let truncate = rotate_or_need_truncate(&self.path, &self.backup_path);
        if let Ok(fresh) = open_private(&self.path, truncate) {
            self.file = fresh;
            self.written = 0;
        }
    }
}

/// Attempts to rotate `path` to `backup_path`.
/// Returns `true` when the rename failed for a reason other than `NotFound`,
/// signaling the caller to truncate `path` in place to keep disk usage bounded.
fn rotate_or_need_truncate(path: &Path, backup_path: &Path) -> bool {
    match fs::rename(path, backup_path) {
        Ok(()) => false,
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

fn open_private(path: &Path, truncate: bool) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    if truncate {
        opts.create(true).write(true).truncate(true);
    } else {
        opts.create(true).append(true);
    }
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
