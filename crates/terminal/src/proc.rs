use std::path::Path;

use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcStat {
    pub pid: u32,
    pub comm: String,
    pub state: char,
    pub ppid: u32,
    pub start_time: u64,
}

impl ProcStat {
    /// Returns true if the process state indicates a live (non-zombie, non-dead) process.
    pub fn is_alive(&self) -> bool {
        self.state != 'Z' && self.state != 'X' && self.state != 'x'
    }
}

#[derive(Debug, Error)]
pub enum ProcError {
    #[error("failed to read {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("malformed /proc stat content")]
    Malformed,
}

/// Parses Linux `/proc/<pid>/stat` content.
///
/// Field layout after the last `)` of `(comm)`:
/// 0: state, 1: ppid, ..., 19: starttime (clock ticks since boot).
pub fn parse_proc_stat(content: &str) -> Result<ProcStat, ProcError> {
    let open_paren = content.find('(').ok_or(ProcError::Malformed)?;
    let close_paren = content.rfind(')').ok_or(ProcError::Malformed)?;
    if close_paren <= open_paren {
        return Err(ProcError::Malformed);
    }

    let pid_str = content[..open_paren].trim();
    let pid = pid_str.parse::<u32>().map_err(|_| ProcError::Malformed)?;
    let comm = content[open_paren + 1..close_paren].to_string();

    let after = content[close_paren + 1..].trim();
    let fields: Vec<&str> = after.split_whitespace().collect();
    if fields.len() <= 19 {
        return Err(ProcError::Malformed);
    }

    let state = fields[0].chars().next().ok_or(ProcError::Malformed)?;
    let ppid = fields[1].parse::<u32>().map_err(|_| ProcError::Malformed)?;
    let start_time = fields[19].parse::<u64>().map_err(|_| ProcError::Malformed)?;

    Ok(ProcStat {
        pid,
        comm,
        state,
        ppid,
        start_time,
    })
}

pub fn read_proc_stat_from(proc_root: &Path, pid: u32) -> Option<ProcStat> {
    let path = proc_root.join(pid.to_string()).join("stat");
    let content = std::fs::read_to_string(path).ok()?;
    parse_proc_stat(&content).ok()
}

pub fn read_proc_stat(pid: u32) -> Option<ProcStat> {
    read_proc_stat_from(Path::new("/proc"), pid)
}

/// Checks whether `pid` is alive (not zombie/dead) and, if `expected_start_time`
/// is provided, verifies it matches `/proc/<pid>/stat` field 19 to guard against PID reuse.
pub fn is_pid_alive_with_start_time(
    proc_root: &Path,
    pid: u32,
    expected_start_time: Option<u64>,
) -> bool {
    let Some(stat) = read_proc_stat_from(proc_root, pid) else {
        return false;
    };
    if !stat.is_alive() {
        return false;
    }
    if let Some(expected) = expected_start_time {
        return stat.start_time == expected;
    }
    true
}
