#![cfg(target_os = "linux")]
use crate::*;
use std::fs;

#[path = "unix.rs"]
mod unix;

fn parse_stat(pid: u32, bytes: &[u8]) -> Option<(ProcessInfo, bool)> {
    // comm may contain spaces, newlines, non-UTF8 bytes and closing parentheses.
    let start = bytes.iter().position(|&c| c == b'(')? + 1;
    let end = bytes.iter().rposition(|&c| c == b')')?;
    let name = String::from_utf8_lossy(bytes.get(start..end)?).into_owned();
    let mut fields = std::str::from_utf8(&bytes[end + 1..])
        .ok()?
        .split_ascii_whitespace();
    let dead = matches!(fields.next()?, "Z" | "X" | "x");
    let ppid = fields.next()?.parse().ok()?;
    let ticks: u64 = fields.nth(17)?.parse().ok()?; // field 22 after state and ppid
    Some((
        ProcessInfo {
            pid,
            parent_pid: (ppid != 0).then_some(ppid),
            name,
            process_start_id: Some(ticks),
        },
        dead,
    ))
}

fn read_stat(proc_root: &Path, pid: u32) -> io::Result<(ProcessInfo, bool)> {
    // A bind-mounted outer procfs may resolve the same PID to an unrelated process.
    let local_pid = std::process::id().to_string();
    if !fs::read_link(proc_root.join("self")).is_ok_and(|link| link == Path::new(&local_pid)) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let bytes = fs::read(proc_root.join(format!("{pid}/stat")))?;
    parse_stat(pid, &bytes).ok_or_else(|| io::ErrorKind::InvalidData.into())
}

fn liveness_at(proc_root: &Path, pid: u32, expected_start_id: Option<u64>) -> ProcessLiveness {
    match read_stat(proc_root, pid) {
        Ok((_, true)) => ProcessLiveness::Exited,
        Ok((info, false)) => info.liveness(expected_start_id),
        // hidepid can report ENOENT even for a running process.
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                && unix::probe(pid) == ProcessLiveness::Exited =>
        {
            ProcessLiveness::Exited
        }
        Err(_) => ProcessLiveness::Unknown,
    }
}

impl ProcessInspector for NativePlatform {
    fn pid_namespace_id(&self) -> String {
        let Ok(boot) = fs::read_to_string("/proc/sys/kernel/random/boot_id") else {
            return String::new();
        };
        let Ok(ns) = fs::read_link("/proc/self/ns/pid") else {
            return String::new();
        };
        let Some(inode) = ns
            .to_str()
            .and_then(|s| s.strip_prefix("pid:[")?.strip_suffix(']'))
        else {
            return String::new();
        };
        // /proc/<pid>/stat start ticks are relative to the reader's time namespace.
        match fs::read_link("/proc/self/ns/time") {
            Ok(time) => format!("linux:{}:{inode}:{}", boot.trim(), time.display()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                format!("linux:{}:{inode}", boot.trim())
            }
            Err(_) => String::new(),
        }
    }

    fn check_liveness(&self, pid: u32, expected_start_id: Option<u64>) -> ProcessLiveness {
        liveness_at(Path::new("/proc"), pid, expected_start_id)
    }
    fn inspect(&self, pid: u32) -> Option<ProcessInfo> {
        let (info, dead) = read_stat(Path::new("/proc"), pid).ok()?;
        (!dead).then_some(info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn statusline_preserves_quoted_argument_and_piped_input() {
        let dir = tempfile::tempdir().unwrap();
        let native = NativePlatform::from_home(Some(dir.path().to_owned())).unwrap();
        let mut child = native
            .statusline_command(r#"printf '%s\n' 'value with spaces'; cat"#)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"{\"test\":1}\n")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"value with spaces\n{\"test\":1}\n");
    }

    #[test]
    fn namespace_includes_time_namespace_when_available() {
        if let Ok(time) = fs::read_link("/proc/self/ns/time") {
            let id = NativePlatform::new().unwrap().pid_namespace_id();
            assert!(id.ends_with(&format!(":{}", time.display())));
        }
    }

    #[test]
    fn sigterm_notifies_an_isolated_daemon() {
        const CHILD: &str = "HWATCH_SIGTERM_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let rx = NativePlatform::new()
                .unwrap()
                .install_shutdown_signal()
                .unwrap();
            // SAFETY: signal only this test subprocess after its handler is installed.
            assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            return;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .env(CHILD, "1")
            .args([
                "--exact",
                "platform::linux::tests::sigterm_notifies_an_isolated_daemon",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    #[test]
    fn stat_handles_parentheses_and_zombies() {
        let (p, dead) = parse_stat(
            8,
            b"8 (hi) there) Z 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 235",
        )
        .unwrap();
        assert!(dead);
        assert_eq!(p.name, "hi) there");
        assert_eq!(p.parent_pid, Some(4));
        assert_eq!(p.process_start_id, Some(235));
    }

    #[test]
    fn mounted_proc_requires_local_pid_mapping() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let pid = std::process::id();
        let process_dir = root.join(pid.to_string());
        fs::create_dir(&process_dir).unwrap();
        fs::write(
            process_dir.join("stat"),
            format!("{pid} (example) S 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 235"),
        )
        .unwrap();
        let link = root.join("self");
        assert_eq!(liveness_at(root, pid, Some(234)), ProcessLiveness::Unknown);
        std::os::unix::fs::symlink((pid + 1).to_string(), &link).unwrap();
        assert_eq!(liveness_at(root, pid, Some(234)), ProcessLiveness::Unknown);
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(pid.to_string(), &link).unwrap();
        assert_eq!(liveness_at(root, pid, Some(234)), ProcessLiveness::Exited);
        assert_eq!(liveness_at(root, pid, Some(235)), ProcessLiveness::Alive);
    }

    #[test]
    fn unavailable_home_returns_an_error() {
        for home in [None, Some(PathBuf::new()), Some(PathBuf::from("relative"))] {
            assert!(matches!(
                NativePlatform::from_home(home),
                Err(PlatformError::MissingHome)
            ));
        }
    }

    #[test]
    fn replacement_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.json");
        fs::write(&path, b"old").unwrap();
        atomic_write(&path, b"new").unwrap();
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn posix_arguments_are_literal() {
        let command = NativePlatform::new()
            .unwrap()
            .build_command(Path::new("/usr/bin/printf"), &["%s", "a b'$(false)"])
            .unwrap();
        let output = Command::new("/bin/sh")
            .args(["-c", &command])
            .output()
            .unwrap();
        assert_eq!(output.stdout, b"a b'$(false)");
    }
}
