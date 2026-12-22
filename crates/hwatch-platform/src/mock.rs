//! Deterministic services with no filesystem, process, signal or environment access.
use super::*;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnRequest {
    pub executable: PathBuf,
    pub args: Vec<String>,
}

#[derive(Default)]
pub struct MockPlatform {
    pub namespace: String,
    pub current_pid: u32,
    pub processes: HashMap<u32, ProcessInfo>,
    pub liveness: HashMap<u32, ProcessLiveness>,
    pub data_root: PathBuf,
    pub host: String,
    pub config_dirs: HashMap<String, PathBuf>,
    pub spawn_pid: u32,
    pub detached_from_job: bool,
    pub spawns: Mutex<Vec<SpawnRequest>>,
    pub endpoint: Option<TransportEndpoint>,
    pub ipc: bool,
    locks: Arc<Mutex<HashSet<PathBuf>>>,
    shutdown: Mutex<Vec<mpsc::Sender<()>>>,
}

impl MockPlatform {
    pub fn new(data_root: impl Into<PathBuf>) -> Self {
        Self {
            data_root: data_root.into(),
            namespace: "mock:local".into(),
            host: "mock".into(),
            current_pid: 1,
            spawn_pid: 2,
            detached_from_job: true,
            ..Self::default()
        }
    }
    pub fn signal_shutdown(&self) {
        for tx in self.shutdown.lock().unwrap().drain(..) {
            let _ = tx.send(());
        }
    }
}

impl ProcessInspector for MockPlatform {
    fn pid_namespace_id(&self) -> String {
        self.namespace.clone()
    }
    fn check_liveness(&self, pid: u32, expected_start_id: Option<u64>) -> ProcessLiveness {
        if let Some(&state) = self.liveness.get(&pid)
            && state != ProcessLiveness::Alive
        {
            return state;
        }
        self.processes
            .get(&pid)
            .map(|p| p.liveness(expected_start_id))
            .unwrap_or_else(|| {
                if expected_start_id.is_none()
                    && self.liveness.get(&pid) == Some(&ProcessLiveness::Alive)
                {
                    ProcessLiveness::Alive
                } else {
                    ProcessLiveness::Unknown
                }
            })
    }
    fn inspect(&self, pid: u32) -> Option<ProcessInfo> {
        self.processes.get(&pid).cloned()
    }
    fn current_ancestry(&self, max_depth: usize) -> Vec<ProcessInfo> {
        ancestry(self, self.current_pid, max_depth)
    }
}

impl PathsProvider for MockPlatform {
    fn data_dir(&self) -> PathBuf {
        self.data_root.clone()
    }
    fn harness_config_dir(&self, provider: &str) -> Option<PathBuf> {
        self.config_dirs.get(provider).cloned()
    }
    fn host_name(&self) -> String {
        self.host.clone()
    }
}

impl HookCommandBuilder for MockPlatform {
    fn build_command(&self, executable: &Path, args: &[&str]) -> Result<String, PlatformError> {
        Ok(std::iter::once(command_path(executable)?)
            .chain(args.iter().copied())
            .collect::<Vec<_>>()
            .join(" "))
    }
}

struct MockGuard {
    path: PathBuf,
    locks: Arc<Mutex<HashSet<PathBuf>>>,
}
impl SingletonGuard for MockGuard {}
impl Drop for MockGuard {
    fn drop(&mut self) {
        self.locks.lock().unwrap().remove(&self.path);
    }
}

impl DaemonHost for MockPlatform {
    fn acquire_singleton_lock(
        &self,
        path: &Path,
    ) -> Result<Box<dyn SingletonGuard>, PlatformError> {
        if !self.locks.lock().unwrap().insert(path.to_owned()) {
            return Err(PlatformError::AlreadyRunning);
        }
        Ok(Box::new(MockGuard {
            path: path.to_owned(),
            locks: self.locks.clone(),
        }))
    }
    fn spawn_detached(
        &self,
        executable: &Path,
        args: &[&str],
    ) -> Result<SpawnResult, PlatformError> {
        self.spawns.lock().unwrap().push(SpawnRequest {
            executable: executable.to_owned(),
            args: args.iter().map(|s| s.to_string()).collect(),
        });
        Ok(SpawnResult {
            pid: self.spawn_pid,
            detached_from_job: self.detached_from_job,
        })
    }
    fn install_shutdown_signal(&self) -> Result<ShutdownReceiver, PlatformError> {
        let (tx, rx) = mpsc::channel();
        self.shutdown.lock().unwrap().push(tx);
        Ok(rx)
    }
}

impl LocalTransport for MockPlatform {
    fn default_bind_addr(&self) -> TransportEndpoint {
        self.endpoint.clone().unwrap_or_default()
    }
    fn supports_ipc(&self) -> bool {
        self.ipc
    }
}
