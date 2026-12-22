use hwatch_platform::{mock::MockPlatform, *};
use std::{
    fs,
    path::Path,
    sync::{Arc, Barrier},
    thread,
};

#[test]
fn injected_process_tree_stops_on_cycles_and_pid_reuse() {
    let mut pal = MockPlatform::new("data");
    pal.current_pid = 3;
    for (pid, parent_pid, process_start_id) in [(3, 2, 12), (2, 1, 10), (1, 2, 10)] {
        pal.processes.insert(
            pid,
            ProcessInfo {
                pid,
                parent_pid: Some(parent_pid),
                name: "example".into(),
                process_start_id: Some(process_start_id),
            },
        );
    }
    assert_eq!(
        pal.current_ancestry(8)
            .iter()
            .map(|p| p.pid)
            .collect::<Vec<_>>(),
        [3, 2, 1]
    );
    assert_eq!(pal.current_ancestry(1).len(), 1);
    pal.processes.get_mut(&2).unwrap().process_start_id = Some(13);
    assert_eq!(pal.current_ancestry(8).len(), 1);
    assert_eq!(pal.check_liveness(2, Some(10)), ProcessLiveness::Exited);
    assert_eq!(pal.check_liveness(2, Some(13)), ProcessLiveness::Alive);
    assert_eq!(pal.check_liveness(4, None), ProcessLiveness::Unknown);
    pal.liveness.insert(2, ProcessLiveness::Unknown);
    assert_eq!(pal.check_liveness(2, Some(13)), ProcessLiveness::Unknown);
}

#[test]
fn mock_paths_daemon_and_transport_are_isolated() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let mut pal = MockPlatform::new(data);
    pal.config_dirs.insert("agy".into(), data.join("config"));
    assert_eq!(pal.harness_config_dir("agy"), Some(data.join("config")));
    assert_eq!(pal.harness_config_dir("other"), None);
    assert_eq!(pal.shared_bin_dir(), data.join("bin"));
    assert_eq!(pal.chains_config_path(), data.join("chains.json"));
    assert_eq!(pal.install_state_path(), data.join("install-state.json"));
    assert_eq!(pal.hub_registry_path(), data.join("hub.json"));
    let lock = pal.daemon_lock_path();
    let guard = pal.acquire_singleton_lock(&lock).unwrap();
    assert!(matches!(
        pal.acquire_singleton_lock(&lock),
        Err(PlatformError::AlreadyRunning)
    ));
    drop(guard);
    assert!(pal.acquire_singleton_lock(&lock).is_ok());
    assert_eq!(
        pal.spawn_detached(Path::new("hwatch"), &["daemon"])
            .unwrap(),
        SpawnResult {
            pid: pal.spawn_pid,
            detached_from_job: true
        }
    );
    assert_eq!(pal.spawns.lock().unwrap()[0].args, ["daemon"]);
    let stop = pal.install_shutdown_signal().unwrap();
    pal.signal_shutdown();
    stop.try_recv().unwrap();
    assert_eq!(
        pal.default_bind_addr(),
        TransportEndpoint::Tcp("127.0.0.1:0".parse().unwrap())
    );
    assert!(!pal.supports_ipc());
    assert_eq!(fs::read_dir(data).unwrap().count(), 0);
}

#[test]
fn command_contains_only_profile_reference() {
    let native = NativePlatform::new().unwrap();
    let path = Path::new("hwatch");
    assert_eq!(
        native
            .build_chained_statusline_command(path, "agy", "agy-default")
            .unwrap(),
        "hwatch shim agy statusline --chain-profile agy-default"
    );
    for id in ["", "two words", "\"", "--foo", "a|b"] {
        assert!(
            native
                .build_chained_statusline_command(path, "agy", id)
                .is_err()
        );
    }
}

#[test]
fn native_identity_and_liveness() {
    let native = NativePlatform::new().unwrap();
    let pid = std::process::id();
    assert!(!native.host_name().is_empty());
    assert!(!native.pid_namespace_id().is_empty());
    assert_eq!(native.check_liveness(pid, None), ProcessLiveness::Alive);
    assert_eq!(native.check_liveness(0, None), ProcessLiveness::Unknown);
    assert!(native.current_ancestry(0).is_empty());
    let me = native.inspect(pid).unwrap();
    let start = me.process_start_id.unwrap();
    assert_eq!(
        native.check_liveness(pid, Some(start)),
        ProcessLiveness::Alive
    );
    assert_eq!(
        native.check_liveness(pid, Some(start + 1)),
        ProcessLiveness::Exited
    );
    assert_eq!(native.current_ancestry(1), [me]);
}

#[test]
fn detached_child_exits_and_is_reaped() {
    let native = NativePlatform::new().unwrap();
    let pid = native
        .spawn_detached(&std::env::current_exe().unwrap(), &["--list"])
        .unwrap()
        .pid;
    let start = std::time::Instant::now();
    while native.check_liveness(pid, None) != ProcessLiveness::Exited {
        assert!(start.elapsed().as_secs() < 10);
        thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn isolated_daemon_registration_and_path_override() {
    let native = NativePlatform::new().unwrap();
    const MARKER: &str = "HWATCH_TEST_CHILD_DIR";
    if let Some(expected) = std::env::var_os(MARKER) {
        assert_eq!(native.harness_config_dir("agy"), Some(expected.into()));
        assert_eq!(native.current_ancestry(2).len(), 2);
        let _rx = native.install_shutdown_signal().unwrap();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .env(MARKER, dir.path())
        .env("ANTIGRAVITY_GEMINI_DIR", dir.path())
        .args(["--exact", "isolated_daemon_registration_and_path_override"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stdout)
    );
}

#[test]
fn concurrent_locks_have_one_winner_then_release() {
    let native = NativePlatform::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.lock");
    let barrier = Arc::new(Barrier::new(4));
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let path = path.clone();
            let barrier = barrier.clone();
            let native = native.clone();
            thread::spawn(move || {
                barrier.wait();
                native.acquire_singleton_lock(&path)
            })
        })
        .collect();
    let mut guards = vec![];
    for worker in workers {
        match worker.join().unwrap() {
            Ok(guard) => guards.push(guard),
            Err(PlatformError::AlreadyRunning) => (),
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!(guards.len(), 1);
    drop(guards);
    native.acquire_singleton_lock(&path).unwrap();
}

#[test]
fn atomic_write_replaces_and_cleans_up_failed_rename() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.json");
    atomic_write(&path, b"first").unwrap();
    atomic_write(&path, b"next").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"next");
    let folder = dir.path().join("existing");
    fs::create_dir(&folder).unwrap();
    assert!(atomic_write(&folder, b"oops").is_err());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}
