#![cfg(target_os = "macos")]
use crate::*;

#[path = "unix.rs"]
mod unix;

impl ProcessInspector for NativePlatform {
    fn pid_namespace_id(&self) -> String {
        let mut buf = [0u8; 64];
        let mut len = buf.len();
        // SAFETY: read-only sysctl with a bounded output buffer.
        let rc = unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return String::new();
        }
        format!(
            "macos:{}",
            String::from_utf8_lossy(&buf[..len]).trim_end_matches('\0')
        )
    }
    fn check_liveness(&self, pid: u32, expected_start_id: Option<u64>) -> ProcessLiveness {
        if let Some(info) = self.inspect(pid) {
            info.liveness(expected_start_id)
        } else if unix::probe(pid) == ProcessLiveness::Exited {
            ProcessLiveness::Exited
        } else {
            ProcessLiveness::Unknown
        }
    }
    fn inspect(&self, pid: u32) -> Option<ProcessInfo> {
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
        let size = size_of::<libc::proc_bsdinfo>() as i32;
        // SAFETY: the output buffer matches PROC_PIDTBSDINFO and its size.
        let n = unsafe {
            libc::proc_pidinfo(
                pid.try_into().ok()?,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if n != size {
            return None;
        }
        // SAFETY: the kernel filled the entire structure.
        let info = unsafe { info.assume_init() };
        let name = info.pbi_name.map(|b| b as u8);
        let len = name.iter().position(|b| *b == 0).unwrap_or(name.len());
        Some(ProcessInfo {
            pid,
            parent_pid: (info.pbi_ppid != 0).then_some(info.pbi_ppid),
            name: String::from_utf8_lossy(&name[..len]).into_owned(),
            process_start_id: Some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec),
        })
    }
}
