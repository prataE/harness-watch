//! Native and injectable platform services for harness-watch.
use std::{
    fmt,
    fs::{File, TryLockError},
    io::{self, Write},
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
};

pub mod mock;
pub mod platform {
    pub mod linux;
    pub mod macos;
    pub mod windows;
}

#[derive(Debug, Clone)]
pub struct NativePlatform {
    home: PathBuf,
}

impl NativePlatform {
    pub fn new() -> Result<Self, PlatformError> {
        Self::from_home(std::env::home_dir())
    }

    /// Use an explicit absolute home directory without changing the process environment.
    pub fn from_home(home: Option<PathBuf>) -> Result<Self, PlatformError> {
        let home = home
            .filter(|p| p.is_absolute())
            .ok_or(PlatformError::MissingHome)?;
        Ok(Self { home })
    }
}

#[derive(Debug)]
pub enum PlatformError {
    Io(io::Error),
    MissingHome,
    AlreadyRunning,
    InvalidCommand(&'static str),
}

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => error.fmt(f),
            Self::MissingHome => f.write_str("no absolute home directory available"),
            Self::AlreadyRunning => f.write_str("another instance holds the daemon lock"),
            Self::InvalidCommand(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for PlatformError {}

impl From<io::Error> for PlatformError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessLiveness {
    Alive,
    Exited,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessInfo {
    pub pid: u32,
    pub parent_pid: Option<u32>,
    /// Executable basename only.
    pub name: String,
    /// OS creation token (Linux start ticks, Windows FILETIME, macOS start microseconds).
    pub process_start_id: Option<u64>,
}

impl ProcessInfo {
    fn liveness(&self, expected: Option<u64>) -> ProcessLiveness {
        match (expected, self.process_start_id) {
            (Some(_), None) => ProcessLiveness::Unknown,
            (Some(old), Some(actual)) if old != actual => ProcessLiveness::Exited,
            _ => ProcessLiveness::Alive,
        }
    }
}

pub trait ProcessInspector: Send + Sync {
    /// An empty ID means unavailable. Omit it from signals and skip local PID reconciliation.
    fn pid_namespace_id(&self) -> String;
    fn check_liveness(&self, pid: u32, expected_start_id: Option<u64>) -> ProcessLiveness;
    fn inspect(&self, pid: u32) -> Option<ProcessInfo>;
    /// Current process first. Stop on a cycle or a reused parent PID.
    fn current_ancestry(&self, max_depth: usize) -> Vec<ProcessInfo> {
        ancestry(self, std::process::id(), max_depth)
    }
}

fn ancestry(
    inspector: &(impl ProcessInspector + ?Sized),
    mut pid: u32,
    max_depth: usize,
) -> Vec<ProcessInfo> {
    let mut chain: Vec<ProcessInfo> = Vec::new();
    while chain.len() < max_depth && pid != 0 && !chain.iter().any(|p| p.pid == pid) {
        let Some(info) = inspector.inspect(pid) else {
            break;
        };
        if let (Some(child), Some(parent)) = (
            chain.last().and_then(|p| p.process_start_id),
            info.process_start_id,
        ) && parent > child
        {
            break;
        }
        pid = info.parent_pid.unwrap_or(0);
        chain.push(info);
    }
    chain
}

pub trait PathsProvider: Send + Sync {
    fn data_dir(&self) -> PathBuf;
    fn shared_bin_dir(&self) -> PathBuf {
        self.data_dir().join("bin")
    }
    fn hub_registry_path(&self) -> PathBuf {
        self.data_dir().join("hub.json")
    }
    fn chains_config_path(&self) -> PathBuf {
        self.data_dir().join("chains.json")
    }
    fn install_state_path(&self) -> PathBuf {
        self.data_dir().join("install-state.json")
    }
    fn daemon_lock_path(&self) -> PathBuf {
        self.data_dir().join("hub.lock")
    }
    fn harness_config_dir(&self, provider: &str) -> Option<PathBuf>;
    fn host_name(&self) -> String;
}

impl PathsProvider for NativePlatform {
    fn data_dir(&self) -> PathBuf {
        self.home.join(".harness-watch")
    }
    fn harness_config_dir(&self, provider: &str) -> Option<PathBuf> {
        match provider {
            "agy" => std::env::var_os("ANTIGRAVITY_GEMINI_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| Some(self.home.join(".gemini"))),
            _ => None,
        }
    }
    fn host_name(&self) -> String {
        Self::native_host_name()
    }
}

pub trait HookCommandBuilder: Send + Sync {
    fn build_command(&self, executable: &Path, args: &[&str]) -> Result<String, PlatformError>;
    fn build_chained_statusline_command(
        &self,
        hwatch_bin: &Path,
        provider: &str,
        chain_profile_id: &str,
    ) -> Result<String, PlatformError> {
        for id in [provider, chain_profile_id] {
            if id.is_empty()
                || id.starts_with('-')
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                return Err(PlatformError::InvalidCommand(
                    "invalid provider or chain profile ID",
                ));
            }
        }
        self.build_command(
            hwatch_bin,
            &[
                "shim",
                provider,
                "statusline",
                "--chain-profile",
                chain_profile_id,
            ],
        )
    }
}

fn command_path(executable: &Path) -> Result<&str, PlatformError> {
    executable
        .to_str()
        .filter(|p| !p.is_empty() && !p.contains('\0'))
        .ok_or(PlatformError::InvalidCommand(
            "expected a nonempty UTF-8 executable path without NUL",
        ))
}

pub trait SingletonGuard: Send + Sync {}
struct FileGuard(File);
impl SingletonGuard for FileGuard {}
impl Drop for FileGuard {
    fn drop(&mut self) {
        // A concurrent fork may hold a duplicate until exec. Release the lock now,
        // before closing our handle, so a replacement daemon can acquire it.
        let _ = self.0.unlock();
    }
}
pub type ShutdownReceiver = mpsc::Receiver<()>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpawnResult {
    pub pid: u32,
    /// False when the child may still be subject to Windows Job Object lifetime limits.
    pub detached_from_job: bool,
}

pub trait DaemonHost: Send + Sync {
    /// Keep the guard alive for the lifetime of the daemon. Never unlink the lock file.
    fn acquire_singleton_lock(
        &self,
        lock_path: &Path,
    ) -> Result<Box<dyn SingletonGuard>, PlatformError>;
    fn spawn_detached(
        &self,
        executable: &Path,
        args: &[&str],
    ) -> Result<SpawnResult, PlatformError>;
    /// Register once in the daemon process.
    fn install_shutdown_signal(&self) -> Result<ShutdownReceiver, PlatformError>;
}

impl DaemonHost for NativePlatform {
    fn acquire_singleton_lock(
        &self,
        lock_path: &Path,
    ) -> Result<Box<dyn SingletonGuard>, PlatformError> {
        let file = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock_path)?;
        match file.try_lock() {
            Ok(()) => Ok(Box::new(FileGuard(file))),
            Err(TryLockError::WouldBlock) => Err(PlatformError::AlreadyRunning),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn spawn_detached(
        &self,
        executable: &Path,
        args: &[&str],
    ) -> Result<SpawnResult, PlatformError> {
        let mut cmd = Command::new(executable);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Ok(Self::spawn_background(cmd)?)
    }

    fn install_shutdown_signal(&self) -> Result<ShutdownReceiver, PlatformError> {
        let (tx, rx) = mpsc::sync_channel(1);
        ctrlc::try_set_handler(move || {
            let _ = tx.try_send(());
        })
        .map_err(io::Error::other)?;
        Ok(rx)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransportEndpoint {
    Tcp(SocketAddr),
    UnixSocket(PathBuf),
    NamedPipe(String),
}

impl Default for TransportEndpoint {
    fn default() -> Self {
        Self::Tcp((Ipv4Addr::LOCALHOST, 0).into())
    }
}

pub trait LocalTransport: Send + Sync {
    fn default_bind_addr(&self) -> TransportEndpoint {
        TransportEndpoint::default()
    }
    fn supports_ipc(&self) -> bool {
        false
    }
}
impl LocalTransport for NativePlatform {}

/// Replace a file in an existing directory. NamedTempFile uses mode 0600 on Unix.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing filename"))?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}
