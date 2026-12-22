#![cfg(windows)]
use crate::*;
use std::{
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    ptr::null_mut,
};
use windows_sys::{
    Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation},
    Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ERROR_SUCCESS, FILETIME, HANDLE,
            STILL_ACTIVE, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Storage::FileSystem::GetShortPathNameW,
        System::{
            JobObjects::IsProcessInJob, Registry::*, Threading::*,
            WindowsProgramming::GetComputerNameW,
        },
    },
    core::w,
};

pub use crate::NativePlatform as WindowsHookCommandBuilder;

impl NativePlatform {
    /// Expand the executable's home prefix and preserve the original shell arguments.
    pub fn statusline_command(&self, command: &str) -> Command {
        let mut cmd = Command::new("cmd.exe");
        let expanded = self.expand_statusline_home(command);
        let command = expanded.as_deref().unwrap_or(command);
        // /S /C strips one outer pair of quotes. Preserve quotes inside the command.
        cmd.args(["/D", "/S", "/C"])
            .raw_arg(format!(r#""{command}""#))
            .creation_flags(CREATE_NO_WINDOW);
        cmd
    }

    fn expand_statusline_home(&self, command: &str) -> Option<String> {
        let first = command.trim_start();
        let quoted = first.starts_with('"');
        let token = first.strip_prefix('"').unwrap_or(first);
        let path = token
            .strip_prefix("~/")
            .or_else(|| token.strip_prefix("~\\"))?;
        let (executable, args) = if quoted {
            path.split_once('"')?
        } else {
            let end = path
                .find([' ', '\t', '&', '|', '<', '>'])
                .unwrap_or(path.len());
            path.split_at(end)
        };
        let home = self.home.to_str()?.trim_end_matches(['/', '\\']);
        let executable = executable.replace('/', "\\");
        Some(format!(r#""{home}\{executable}"{args}"#))
    }

    pub(crate) fn native_host_name() -> String {
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        // SAFETY: len is the output buffer capacity in UTF-16 units.
        if unsafe { GetComputerNameW(buf.as_mut_ptr(), &mut len) } == 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..len as usize])
    }

    pub(crate) fn spawn_background(mut cmd: Command) -> io::Result<SpawnResult> {
        let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW;
        let child = match cmd
            .creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB)
            .spawn()
        {
            Ok(child) => child,
            Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
                cmd.creation_flags(flags).spawn()?
            }
            Err(error) => return Err(error),
        };
        // Nested jobs can still own a child after a successful breakaway request.
        let mut in_job = 0;
        // SAFETY: child retains the handle and null selects any job.
        let known = unsafe { IsProcessInJob(child.as_raw_handle(), null_mut(), &mut in_job) };
        Ok(SpawnResult {
            pid: child.id(),
            detached_from_job: known != 0 && in_job == 0,
        })
    }
}

fn open_process(pid: u32) -> io::Result<OwnedHandle> {
    // SAFETY: OpenProcess returns a new non-inheritable handle owned by the caller.
    let raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: raw is a valid, uniquely owned process handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

fn process_start_id(handle: HANDLE) -> Option<u64> {
    let [mut creation, mut exit, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: the caller keeps the handle open and all four outputs are distinct.
    if unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) } == 0 {
        return None;
    }
    let ticks = (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
    Some(ticks)
}

fn parent_pid(handle: HANDLE) -> Option<u32> {
    let mut info = PROCESS_BASIC_INFORMATION::default();
    // SAFETY: ProcessBasicInformation writes one PROCESS_BASIC_INFORMATION.
    let status = unsafe {
        NtQueryInformationProcess(
            handle,
            ProcessBasicInformation,
            (&raw mut info).cast(),
            size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            null_mut(),
        )
    };
    if status < 0 {
        return None;
    }
    u32::try_from(info.InheritedFromUniqueProcessId)
        .ok()
        .filter(|pid| *pid != 0)
}

fn is_alive(handle: HANDLE) -> Option<bool> {
    let mut code = 0;
    // SAFETY: code is writable, and the caller retains the process handle.
    if unsafe { GetExitCodeProcess(handle, &mut code) } == 0 {
        return None;
    }
    if code != STILL_ACTIVE as u32 {
        return Some(false);
    }
    // Exit code 259 is also a valid final status. Poll the process object to disambiguate.
    // SAFETY: the handle includes SYNCHRONIZE and stays open during the nonblocking wait.
    match unsafe { WaitForSingleObject(handle, 0) } {
        WAIT_TIMEOUT => Some(true),
        WAIT_OBJECT_0 => Some(false),
        _ => None,
    }
}

impl ProcessInspector for NativePlatform {
    fn pid_namespace_id(&self) -> String {
        let mut buf = [0u16; 64];
        let mut len = size_of_val(&buf) as u32;
        // SAFETY: both strings are NUL terminated and len describes the buffer in bytes.
        let rc = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                w!("SOFTWARE\\Microsoft\\Cryptography"),
                w!("MachineGuid"),
                RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
                null_mut(),
                buf.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if rc != ERROR_SUCCESS || len <= 2 {
            return String::new();
        }
        format!(
            "windows:{}",
            String::from_utf16_lossy(&buf[..len as usize / 2 - 1])
        )
    }

    fn check_liveness(&self, pid: u32, expected_start_id: Option<u64>) -> ProcessLiveness {
        if pid == 0 {
            return ProcessLiveness::Unknown;
        }
        let process = match open_process(pid) {
            Ok(process) => process,
            Err(e) if e.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) => {
                return ProcessLiveness::Exited;
            }
            Err(_) => return ProcessLiveness::Unknown,
        };
        let handle = process.as_raw_handle();
        match is_alive(handle) {
            Some(false) => ProcessLiveness::Exited,
            None => ProcessLiveness::Unknown,
            Some(true) => match expected_start_id {
                None => ProcessLiveness::Alive,
                Some(expected) => match process_start_id(handle) {
                    None => ProcessLiveness::Unknown,
                    Some(actual) if actual != expected => ProcessLiveness::Exited,
                    _ => ProcessLiveness::Alive,
                },
            },
        }
    }

    fn inspect(&self, pid: u32) -> Option<ProcessInfo> {
        let process = open_process(pid).ok()?;
        let handle = process.as_raw_handle();
        if !is_alive(handle)? {
            return None;
        }
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        // SAFETY: len is the buffer capacity and process holds the handle open.
        if unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) } == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        let name = Path::new(&path).file_name()?.to_str()?.to_owned();
        Some(ProcessInfo {
            pid,
            parent_pid: parent_pid(handle),
            name,
            process_start_id: process_start_id(handle),
        })
    }
}

fn short_path(path: &str) -> Option<String> {
    let input: Vec<u16> = path.encode_utf16().chain([0]).collect();
    let mut buf = vec![0u16; 32768];
    // SAFETY: input is NUL terminated and buf has the supplied capacity.
    let len =
        unsafe { GetShortPathNameW(input.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    String::from_utf16(&buf[..len]).ok()
}

fn safe_word(word: &str) -> bool {
    !word.is_empty()
        && !word
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || "\"&|<>^%!()?".contains(c))
}

fn cmd_path(path: &str) -> Option<String> {
    let ordinary = match path.strip_prefix(r"\\?\") {
        Some(rest) if rest.starts_with(r"UNC\") => format!(r"\\{}", &rest[4..]),
        Some(rest)
            if matches!(
                rest.as_bytes(),
                [b'A'..=b'Z' | b'a'..=b'z', b':', b'\\', ..]
            ) =>
        {
            rest.to_owned()
        }
        Some(_) => return None,
        None => path.to_owned(),
    };
    (ordinary.encode_utf16().count() < 260 && safe_word(&ordinary)).then_some(ordinary)
}

impl HookCommandBuilder for NativePlatform {
    fn build_command(&self, executable: &Path, args: &[&str]) -> Result<String, PlatformError> {
        let path = command_path(executable)?;
        let mut cmd = cmd_path(path).or_else(|| short_path(path).and_then(|s| cmd_path(&s)))
            .ok_or(PlatformError::InvalidCommand(
                "no safe Windows command path or 8.3 alias available; copy hwatch.exe to a short path without spaces, quotes or cmd metacharacters"
            ))?;
        for arg in args {
            if !safe_word(arg) {
                return Err(PlatformError::InvalidCommand(
                    "unsafe unquoted Windows hook argument",
                ));
            }
            cmd.push(' ');
            cmd.push_str(arg);
        }
        Ok(cmd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW};

    #[test]
    fn statusline_expands_only_leading_home_token() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home with spaces");
        std::fs::create_dir_all(home.join("bin")).unwrap();
        for script in ["test.cmd", "status line.cmd"] {
            std::fs::write(home.join("bin").join(script), "@echo off\r\necho %~1\r\n").unwrap();
        }
        let native = NativePlatform::from_home(Some(home)).unwrap();
        for command in [
            r#"~/bin/test.cmd "~/argument with spaces""#,
            r#"  ~\bin\test.cmd "~/argument with spaces""#,
            r#""~/bin/status line.cmd" "~/argument with spaces""#,
            r#""~\bin\status line.cmd" "~/argument with spaces""#,
        ] {
            let out = native.statusline_command(command).output().unwrap();
            assert!(
                out.status.success(),
                "{command}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(out.stdout, b"~/argument with spaces\r\n");
        }
    }

    #[test]
    fn statusline_preserves_quoted_path_argument_and_piped_input() {
        let dir = tempfile::tempdir().unwrap();
        let native = NativePlatform::from_home(Some(dir.path().to_owned())).unwrap();
        let script = dir.path().join("status line.cmd");
        std::fs::write(
            &script,
            "@echo off\r\nset /p line=\r\necho %~1\r\necho %line%\r\n",
        )
        .unwrap();
        let command = format!(r#""{}" "value with spaces""#, script.display());
        let mut child = native
            .statusline_command(&command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"{\"test\":1}\r\n")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, b"value with spaces\r\n{\"test\":1}\r\n");
    }

    #[test]
    fn restricted_job_falls_back_and_reports_membership() {
        const CHILD: &str = "HWATCH_TEST_JOB_CHILD";
        if std::env::var_os(CHILD).is_some() {
            // SAFETY: an unnamed job with default limits denies explicit breakaway.
            let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            assert!(!raw.is_null());
            // SAFETY: this subprocess owns the newly created handle.
            let job = unsafe { OwnedHandle::from_raw_handle(raw) };
            // SAFETY: isolate only this test subprocess, with both handles live.
            let assigned =
                unsafe { AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) };
            assert_ne!(assigned, 0, "{}", io::Error::last_os_error());
            let exe = std::env::current_exe().unwrap();
            let denied = Command::new(&exe)
                .arg("--list")
                .creation_flags(CREATE_BREAKAWAY_FROM_JOB)
                .output()
                .unwrap_err();
            assert_eq!(denied.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
            let result = NativePlatform::new()
                .unwrap()
                .spawn_detached(&exe, &["--list"])
                .unwrap();
            assert!(!result.detached_from_job);
            assert_ne!(result.pid, 0);
            return;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .env(CHILD, "1")
            .args([
                "--exact",
                "platform::windows::tests::restricted_job_falls_back_and_reports_membership",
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
    fn verbatim_paths_are_normalized_for_cmd() {
        let native = NativePlatform::new().unwrap();
        assert_eq!(
            native
                .build_command(Path::new(r"\\?\C:\bin\hwatch.exe"), &[])
                .unwrap(),
            r"C:\bin\hwatch.exe"
        );
        assert_eq!(
            native
                .build_command(Path::new(r"\\?\UNC\server\share\hwatch.exe"), &[])
                .unwrap(),
            r"\\server\share\hwatch.exe"
        );
        assert!(
            native
                .build_command(Path::new(r"\\?\GLOBALROOT\invalid"), &[])
                .is_err()
        );
        let path = std::env::current_exe().unwrap().canonicalize().unwrap();
        let cmd = native.build_command(&path, &["--list"]).unwrap();
        assert!(!cmd.contains(r"\\?\"));
        assert!(
            Command::new("cmd.exe")
                .args(["/d", "/c", &cmd])
                .output()
                .unwrap()
                .status
                .success()
        );
    }

    #[test]
    fn creation_token_retains_filetime_precision() {
        let pid = std::process::id();
        let handle = open_process(pid).unwrap();
        let [mut creation, mut exit, mut kernel, mut user] = [FILETIME::default(); 4];
        // SAFETY: each writable time structure is distinct and the process handle is open.
        let ok = unsafe {
            GetProcessTimes(
                handle.as_raw_handle(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        };
        assert_ne!(ok, 0);
        let raw = (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
        assert_eq!(
            NativePlatform::new()
                .unwrap()
                .inspect(pid)
                .unwrap()
                .process_start_id,
            Some(raw)
        );
    }

    #[test]
    fn exit_code_259_is_not_a_live_process() {
        let mut child = Command::new("cmd.exe")
            .args(["/d", "/c", "exit 259"])
            .spawn()
            .unwrap();
        let pid = child.id();
        assert_eq!(child.wait().unwrap().code(), Some(259));
        assert_eq!(is_alive(child.as_raw_handle()), Some(false));
        assert_eq!(
            NativePlatform::new().unwrap().check_liveness(pid, None),
            ProcessLiveness::Exited
        );
    }

    #[test]
    fn unquoted_windows_commands() {
        let path = Path::new(r"C:\bin\hwatch.exe");
        let cmd = WindowsHookCommandBuilder::new()
            .unwrap()
            .build_chained_statusline_command(path, "agy", "agy-default")
            .unwrap();
        assert_eq!(
            cmd,
            r"C:\bin\hwatch.exe shim agy statusline --chain-profile agy-default"
        );
        for invalid in [
            "",
            "two words",
            "a\"b",
            "&other",
            "%PATH%",
            "a\nb",
            "one|two",
        ] {
            assert!(
                NativePlatform::new()
                    .unwrap()
                    .build_command(path, &[invalid])
                    .is_err()
            );
        }
    }

    #[test]
    fn spaced_path_requires_a_real_short_alias() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test path.exe");
        assert!(
            NativePlatform::new()
                .unwrap()
                .build_command(&path, &[])
                .is_err()
        );
        std::fs::write(&path, b"test").unwrap();
        match NativePlatform::new().unwrap().build_command(&path, &[]) {
            Ok(cmd) => {
                assert!(!cmd.contains([' ', '"']));
                assert_eq!(std::fs::read(cmd).unwrap(), b"test");
            }
            Err(PlatformError::InvalidCommand(_)) => {
                assert!(short_path(path.to_str().unwrap()).is_none_or(|name| !safe_word(&name)));
            }
            other => panic!("unexpected command result {other:?}"),
        }
    }
}
