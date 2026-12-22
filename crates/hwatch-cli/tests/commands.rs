use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
fn cli(home: &Path, args: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hwatch"));
    cmd.env("HWATCH_HOME", home)
        .env("ANTIGRAVITY_GEMINI_DIR", home.join("config-root"))
        .args(args.split_whitespace());
    cmd
}
fn read(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}
fn invoke(home: &Path, args: &str, input: &[u8]) -> Vec<u8> {
    let mut child = cli(home, args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{:?}", output);
    assert!(output.stderr.is_empty(), "{:?}", output);
    output.stdout
}
#[test]
fn install_repair_uninstall() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let settings = home.join("config-root/antigravity-cli/settings.json");
    let hooks = home.join("config-root/config/hooks.json");
    let chains = home.join(".harness-watch/chains.json");
    for path in [&settings, &hooks] {
        fs::create_dir_all(path.parent().unwrap()).unwrap()
    }
    let original = json!({"fastsh-enforce":{"enabled":true}});
    fs::write(&hooks, original.to_string()).unwrap();
    let mut cfg = json!({"statusLine":{"command":"old command","keep":1},"other":true});
    fs::write(&settings, cfg.to_string()).unwrap();
    invoke(home, "install agy --dry-run", b"");
    assert!(!home.join(".harness-watch").exists());
    assert_eq!(read(&settings), cfg);
    invoke(home, "install agy", b"");
    let managed = read(&settings);
    assert!(
        managed["statusLine"]["command"]
            .as_str()
            .unwrap()
            .ends_with("--chain-profile agy-default")
    );
    assert_eq!(read(&hooks)["fastsh-enforce"], original["fastsh-enforce"]);
    assert!(read(&hooks)["harness-watch"].get("PreToolUse").is_none());
    assert_eq!(
        read(&hooks)["harness-watch"]["PostToolUse"][0]["matcher"],
        "*"
    );
    invoke(home, "install agy --enable-pre-tool-use", b"");
    assert!(read(&hooks)["harness-watch"]["PreToolUse"].is_array());
    assert_eq!(read(&chains)["agy-default"], "old command");
    cfg["statusLine"]["command"] = json!("new command");
    fs::write(&settings, cfg.to_string()).unwrap();
    let mut paths = hwatch_platform::mock::MockPlatform::new(home.join(".harness-watch"));
    paths
        .config_dirs
        .insert("agy".into(), home.join("config-root"));
    let native = hwatch_platform::NativePlatform::from_home(Some(home.to_owned())).unwrap();
    let bin = home
        .join(".harness-watch")
        .join("bin")
        .join(format!("hwatch{}", std::env::consts::EXE_SUFFIX));
    let repair = || hwatch_connectors::repair_agy(&paths, &native, &bin).unwrap();
    assert!(repair());
    assert!(!repair());
    assert_eq!(read(&settings), managed);
    assert_eq!(read(&chains)["agy-default"], "new command");
    invoke(home, "install agy --uninstall", b"");
    assert_eq!(read(&settings), cfg);
    assert_eq!(read(&hooks), original);
    assert!(!repair());
}
#[test]
fn offline_fail_open_and_open_stdin() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    assert!(!cli(home, "status").output().unwrap().status.success());
    assert_eq!(invoke(home, "shim agy hook Stop", b"bad"), b"{}");
    fs::create_dir_all(home.join(".harness-watch")).unwrap();
    fs::write(home.join(".harness-watch/hub.json"), b"{}").unwrap();
    let mut child = cli(home, "shim agy statusline")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let _writer = child.stdin.take().unwrap();
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(3) {
            child.kill().unwrap();
            panic!("unbounded stdin")
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(child.wait_with_output().unwrap().stdout.is_empty());
}
struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
#[test]
fn daemon_shim_and_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let _server = Server(
        cli(home, "daemon --foreground --port 0 --keep-alive")
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !home.join(".harness-watch/hub.json").exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    let registry = read(&home.join(".harness-watch/hub.json"));
    let ensured: Value =
        serde_json::from_slice(&invoke(home, "ensure-daemon --json", b"")).unwrap();
    assert_eq!(registry, ensured);
    assert_eq!(
        invoke(
            home,
            "shim agy hook PreInvocation",
            b"\xef\xbb\xbf{\"conversationId\":\"s\"}"
        ),
        b"{}"
    );
    let snapshot: Value = serde_json::from_slice(&invoke(home, "status --json", b"")).unwrap();
    assert_eq!(snapshot["global_state"], "thinking", "{snapshot}");
    for reason in [
        "MAX_INVOCATIONS",
        "MAX_FORCED_INVOCATIONS",
        "MAX_TOKEN_BUDGET_EXCEEDED",
    ] {
        invoke(
            home,
            "shim agy hook PreInvocation",
            br#"{"conversationId":"s"}"#,
        );
        let payload = json!({"conversationId":"s","terminationReason":reason,"fullyIdle":true});
        assert_eq!(
            invoke(home, "shim agy hook Stop", payload.to_string().as_bytes()),
            b"{}"
        );
        let snapshot: Value = serde_json::from_slice(&invoke(home, "status --json", b"")).unwrap();
        assert_eq!(
            snapshot["nodes"][0]["state"], "idle",
            "{reason}: {snapshot}"
        );
    }
}

#[test]
fn fresh_install_and_offline_chain() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    invoke(home, "install agy", b"");
    let path = home.join("config-root/antigravity-cli/settings.json");
    assert!(
        !read(&path)["statusLine"]["command"]
            .as_str()
            .unwrap()
            .contains("--chain-profile")
    );
    invoke(home, "install agy --uninstall", b"");
    assert_eq!(read(&path), json!({}));
    let chains = home.join(".harness-watch/chains.json");
    fs::write(&chains, json!({"agy-default":"echo original"}).to_string()).unwrap();
    let args = "shim agy statusline --chain-profile agy-default";
    let raw = invoke(home, args, b"not json");
    assert!(raw == b"original\r\n" || raw == b"original\n");
    fs::write(
        &chains,
        json!({"agy-default":"hwatch shim agy statusline --chain-profile agy-default"}).to_string(),
    )
    .unwrap();
    assert!(invoke(home, args, b"{}").is_empty());
}

#[test]
fn invalid_config_preserved() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let hooks = home.join("config-root/config/hooks.json");
    fs::create_dir_all(hooks.parent().unwrap()).unwrap();
    fs::write(&hooks, "[]").unwrap();
    assert!(!cli(home, "install agy").output().unwrap().status.success());
    assert_eq!(read(&hooks), json!([]));
    assert!(
        !home
            .join("config-root/antigravity-cli/settings.json")
            .exists()
    );
}

#[test]
#[ignore = "run with cargo test --release -p hwatch-cli --test commands offline_latency -- --ignored --nocapture"]
fn offline_latency() {
    let tmp = tempfile::tempdir().unwrap();
    let mut samples = Vec::new();
    for _ in 0..31 {
        let start = Instant::now();
        let output = invoke(
            tmp.path(),
            "shim agy hook",
            br#"{"hookEventName":"PreInvocation","conversationId":"s"}"#,
        );
        samples.push(start.elapsed());
        assert_eq!(output, b"{}");
    }
    let first = samples[0];
    samples.sort();
    println!(
        "first {first:?} min {:?} median {:?} p95 {:?} max {:?}",
        samples[0], samples[15], samples[29], samples[30]
    );
}

#[test]
fn command_argument_is_not_ownership() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let settings = home.join("config-root/antigravity-cli/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    for cmd in [
        "echo hwatch shim agy statusline",
        "hwatch shim agy statusline && echo test",
        "hwatch shim agy statusline --chain-profile profile extra",
    ] {
        let orig = json!({"statusLine":{"command":cmd}});
        fs::write(&settings, orig.to_string()).unwrap();
        invoke(home, "install agy", b"");
        assert_eq!(
            read(&home.join(".harness-watch/chains.json"))["agy-default"],
            cmd
        );
        invoke(home, "install agy --uninstall", b"");
        assert_eq!(read(&settings), orig);
    }
}
#[test]
fn recover_missing_state() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let settings = home.join("config-root/antigravity-cli/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let orig = json!({"statusLine":{"command":"original"}});
    fs::write(&settings, orig.to_string()).unwrap();
    invoke(home, "install agy", b"");
    fs::remove_file(home.join(".harness-watch/install-state.json")).unwrap();
    invoke(home, "install agy --uninstall", b"");
    assert_eq!(read(&settings), orig);
    assert_eq!(read(&home.join("config-root/config/hooks.json")), json!({}));
}
#[test]
fn upgrade_running_shared_executable() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    invoke(home, "install agy", b"");
    let bin = home
        .join(".harness-watch/bin")
        .join(format!("hwatch{}", std::env::consts::EXE_SUFFIX));
    fs::OpenOptions::new()
        .append(true)
        .open(&bin)
        .unwrap()
        .write_all(b"previous build")
        .unwrap();
    let mut server = Server(
        Command::new(&bin)
            .env("HWATCH_HOME", home)
            .env("ANTIGRAVITY_GEMINI_DIR", home.join("config-root"))
            .args(["daemon", "--foreground"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !home.join(".harness-watch/hub.json").exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    invoke(home, "install agy", b"");
    assert!(server.0.try_wait().unwrap().is_none());
    assert_eq!(
        fs::metadata(&bin).unwrap().len(),
        fs::metadata(env!("CARGO_BIN_EXE_hwatch")).unwrap().len()
    );
}

#[test]
fn installation_waits_for_short_lock_contention() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join(".harness-watch");
    fs::create_dir(&dir).unwrap();
    let file = fs::File::create(dir.join("install.lock")).unwrap();
    file.lock().unwrap();
    let child = cli(tmp.path(), "install agy")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(120));
    drop(file);
    assert!(child.wait_with_output().unwrap().status.success());
}

#[test]
fn stale_registry_and_timeout_are_readable() {
    use hwatch_platform::{NativePlatform, ProcessInspector};
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join(".harness-watch");
    fs::create_dir(&dir).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut child = cli(tmp.path(), "status")
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    child.wait().unwrap();
    let ns = NativePlatform::from_home(Some(tmp.path().to_owned()))
        .unwrap()
        .pid_namespace_id();
    let mut r = json!({"schema_version":1,"protocol_version":1,"binary_version":"test","instance_id":"test","pid":pid,"pid_namespace":ns,"host":"127.0.0.1","port":listener.local_addr().unwrap().port(),"started_at":"test"});
    for expected in ["daemon process exited", "连接超时"] {
        fs::write(dir.join("hub.json"), r.to_string()).unwrap();
        let out = cli(tmp.path(), "status --json").output().unwrap();
        let msg = String::from_utf8(out.stderr).unwrap();
        assert!(
            !out.status.success() && msg.contains("Hub 未运行") && msg.contains(expected),
            "{msg}"
        );
        r["pid_namespace"] = json!("foreign");
    }
}
