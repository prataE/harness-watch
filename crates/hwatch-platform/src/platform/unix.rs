use crate::*;
use std::os::unix::process::CommandExt;

impl NativePlatform {
    /// Run the trusted original status line verbatim. The caller configures its streams.
    pub fn statusline_command(&self, command: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", command]);
        cmd
    }

    pub(crate) fn native_host_name() -> String {
        let mut name = [0u8; 256];
        // SAFETY: the buffer is writable for the supplied length.
        if unsafe { libc::gethostname(name.as_mut_ptr().cast(), name.len()) } != 0 {
            return String::new();
        }
        let len = name.iter().position(|b| *b == 0).unwrap_or(name.len());
        String::from_utf8_lossy(&name[..len]).into_owned()
    }

    pub(crate) fn spawn_background(mut cmd: Command) -> io::Result<SpawnResult> {
        // SAFETY: only async-signal-safe setsid and errno access occur after fork.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        // Start the reaper first so thread creation failure cannot orphan a running hub.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new().spawn(move || match cmd.spawn() {
            Ok(mut child) => {
                let _ = tx.send(Ok(child.id()));
                let _ = child.wait();
            }
            Err(error) => {
                let _ = tx.send(Err(error));
            }
        })?;
        let pid = rx.recv().map_err(io::Error::other)??;
        Ok(SpawnResult {
            pid,
            detached_from_job: true,
        })
    }
}

impl HookCommandBuilder for NativePlatform {
    fn build_command(&self, executable: &Path, args: &[&str]) -> Result<String, PlatformError> {
        let mut words = Vec::with_capacity(args.len() + 1);
        for word in std::iter::once(command_path(executable)?).chain(args.iter().copied()) {
            if word.contains('\0') {
                return Err(PlatformError::InvalidCommand("NUL in hook argument"));
            }
            if !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/.:_-".contains(&b))
            {
                words.push(word.to_owned());
            } else {
                words.push(format!("'{}'", word.replace('\'', "'\\''")));
            }
        }
        Ok(words.join(" "))
    }
}

pub(super) fn probe(pid: u32) -> ProcessLiveness {
    if pid == 0 || pid > i32::MAX as u32 {
        return ProcessLiveness::Unknown;
    }
    // SAFETY: signal zero only checks whether this positive PID is accessible.
    if unsafe { libc::kill(pid as i32, 0) } == 0 {
        ProcessLiveness::Alive
    } else if io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        ProcessLiveness::Exited
    } else {
        ProcessLiveness::Unknown
    }
}
