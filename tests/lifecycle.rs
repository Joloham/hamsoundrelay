use serde_json::Value;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

static NEXT: AtomicU64 = AtomicU64::new(1);

const BIN: &str = env!("CARGO_BIN_EXE_ham-sound-relay");

fn free_port() -> u16 {
    let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    l.local_addr().unwrap().port()
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "hsr-lifecycle-{}-{}-{}",
            std::process::id(),
            tag,
            n
        ));
        fs::create_dir_all(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct TestEnv {
    _dir: TempDir,
    home: PathBuf,
    config_home: PathBuf,
    cache_home: PathBuf,
    runtime_dir: PathBuf,
    socket: String,
    pulse_server: String,
}

impl TestEnv {
    fn new(tag: &str) -> Self {
        let dir = TempDir::new(tag);
        let home = dir.path.join("home");
        let config_home = dir.path.join("config");
        let cache_home = dir.path.join("cache");
        let runtime_dir = dir.path.join("runtime");
        for p in [&home, &config_home, &cache_home, &runtime_dir] {
            fs::create_dir_all(p).unwrap();
        }
        fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let socket = format!("hsr-it-{}-{}-{}", std::process::id(), tag, n);
        let pulse_server = format!("unix:{}/pulse-native", runtime_dir.display());
        Self { _dir: dir, home, config_home, cache_home, runtime_dir, socket, pulse_server }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_CACHE_HOME", &self.cache_home)
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
            .env("HAM_SOUND_RELAY_SOCKET", &self.socket)
            .env("PULSE_SERVER", &self.pulse_server)
            .env("RUST_LOG", "warn")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("XDG_ACTIVATION_TOKEN")
            .env_remove("DESKTOP_STARTUP_ID");
        cmd
    }

    fn spawn_headless(&self, port: u16) -> Child {
        self.command()
            .args(["--headless", "--port", &port.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn headless")
    }

    fn state_path(&self) -> PathBuf {
        self.cache_home.join("ham-sound-relay").join("state.json")
    }
}

fn query_state(socket: &str) -> Option<String> {
    let addr = SocketAddr::from_abstract_name(socket.as_bytes()).ok()?;
    let mut stream = UnixStream::connect_addr(&addr).ok()?;
    stream.set_read_timeout(Some(Duration::from_millis(500))).ok()?;
    stream.write_all(b"{\"cmd\":\"status\"}\n").ok()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let v: Value = serde_json::from_str(&line).ok()?;
    v.get("state")?.as_str().map(str::to_string)
}

fn wait_for_state(socket: &str, expected: &str, child: &mut Child) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            let mut out = String::new();
            if let Some(mut s) = child.stdout.take() {
                use std::io::Read;
                let _ = s.read_to_string(&mut out);
            }
            if let Some(mut s) = child.stderr.take() {
                use std::io::Read;
                let _ = s.read_to_string(&mut out);
            }
            return Err(format!("process exited early with {status}: {out}"));
        }
        if query_state(socket).as_deref() == Some(expected) {
            return Ok(());
        }
        sleep(Duration::from_millis(25));
    }
    Err(format!("timed out waiting for socket state {expected:?}"))
}

fn wait_output(mut child: Child, timeout: Duration) -> Output {
    let deadline = Instant::now() + timeout;
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let out = child.wait_with_output().unwrap();
            panic!(
                "command timed out; stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        sleep(Duration::from_millis(20));
    }
}

fn kill_and_wait(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn headless_second_launch_is_refused_and_sigkill_releases_lock() {
    let env = TestEnv::new("mutex");
    let mut first = env.spawn_headless(free_port());
    wait_for_state(&env.socket, "headless:ready", &mut first).unwrap();

    let second = env
        .command()
        .args(["--headless", "--port", &free_port().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let out = wait_output(second, Duration::from_secs(5));
    assert!(!out.status.success(), "second instance must fail");
    assert!(
        text(&out.stderr).contains("already running"),
        "stderr was: {}",
        text(&out.stderr)
    );
    assert_eq!(query_state(&env.socket).as_deref(), Some("headless:ready"));

    // SIGKILL leaves no chance to clean up; the kernel must release the abstract socket.
    kill_and_wait(&mut first);
    let deadline = Instant::now() + Duration::from_secs(2);
    while query_state(&env.socket).is_some() && Instant::now() < deadline {
        sleep(Duration::from_millis(20));
    }

    let mut replacement = env.spawn_headless(free_port());
    wait_for_state(&env.socket, "headless:ready", &mut replacement).unwrap();
    kill_and_wait(&mut replacement);
}

#[test]
fn restore_refuses_while_lock_is_held_and_acquires_after_crash() {
    let env = TestEnv::new("restore");
    let stale = env.state_path();
    fs::create_dir_all(stale.parent().unwrap()).unwrap();
    let stale_json =
        r#"{"module_index":4242,"previous_sink":"test_speaker","pid":999999}"#;
    fs::write(&stale, stale_json).unwrap();

    let mut holder = env.spawn_headless(free_port());
    wait_for_state(&env.socket, "headless:ready", &mut holder).unwrap();

    let refused = env
        .command()
        .arg("--restore")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let out = wait_output(refused, Duration::from_secs(5));
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("refusing to restore"),
        "stderr was: {}",
        text(&out.stderr)
    );
    assert_eq!(fs::read_to_string(&stale).unwrap(), stale_json);

    kill_and_wait(&mut holder);
    assert_eq!(query_state(&env.socket).as_deref(), None);

    let restored = env
        .command()
        .arg("--restore")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let out = wait_output(restored, Duration::from_secs(8));
    let stderr = text(&out.stderr);
    assert!(!stderr.contains("already running"), "stderr was: {stderr}");
    assert!(!stderr.contains("refusing to restore"), "stderr was: {stderr}");
    if out.status.success() {
        assert!(!stale.exists(), "successful restore should clear runtime state");
    }
    assert_eq!(query_state(&env.socket).as_deref(), None);
}

#[test]
fn headless_initial_bind_failure_exits_nonzero() {
    let env = TestEnv::new("bindfail");
    let blocker = TcpListener::bind(("0.0.0.0", 0)).unwrap();
    let port = blocker.local_addr().unwrap().port();
    let child = env
        .command()
        .args(["--headless", "--port", &port.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let out = wait_output(child, Duration::from_secs(5));
    assert!(!out.status.success(), "headless bind failure must exit non-zero");
    let combined = format!("{}\n{}", text(&out.stdout), text(&out.stderr));
    assert!(
        combined.contains("HTTP server unavailable") || combined.contains("cannot listen on port"),
        "output was: {combined}"
    );
    assert_eq!(query_state(&env.socket).as_deref(), None);
    drop(blocker);
}

fn pulse_available() -> bool {
    Command::new("pulseaudio")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

struct PrivatePulse {
    child: Child,
    server: String,
}

impl PrivatePulse {
    fn start(env: &TestEnv) -> Self {
        let socket = env.runtime_dir.join("pulse-native");
        let server = format!("unix:{}", socket.display());
        let child = Command::new("pulseaudio")
            .args([
                "--daemonize=no",
                "--fail=yes",
                "--exit-idle-time=-1",
                "-n",
                "--load=module-null-sink sink_name=hsr_test_speaker",
                &format!("--load=module-native-protocol-unix socket={} auth-anonymous=1", socket.display()),
            ])
            .env("HOME", &env.home)
            .env("XDG_CONFIG_HOME", &env.config_home)
            .env("XDG_CACHE_HOME", &env.cache_home)
            .env("XDG_RUNTIME_DIR", &env.runtime_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn pulseaudio");
        let pulse = Self { child, server };
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if socket.exists() && pulse.pactl(&["info"]).status.success() {
                let _ = pulse.pactl(&["set-default-sink", "hsr_test_speaker"]);
                return pulse;
            }
            sleep(Duration::from_millis(50));
        }
        panic!("private pulseaudio did not become ready");
    }

    fn pactl(&self, args: &[&str]) -> Output {
        Command::new("pactl")
            .args(args)
            .env("PULSE_SERVER", &self.server)
            .output()
            .expect("run pactl")
    }

    fn ham_modules(&self) -> Vec<(u32, String)> {
        let out = self.pactl(&["list", "short", "modules"]);
        text(&out.stdout)
            .lines()
            .filter_map(|line| {
                let mut parts = line.split_whitespace();
                let idx: u32 = parts.next()?.parse().ok()?;
                let name = parts.next()?.to_string();
                let args = parts.collect::<Vec<_>>().join(" ");
                (name == "module-null-sink" && args.contains("ham_sound_relay_sink"))
                    .then_some((idx, args))
            })
            .collect()
    }
}

impl Drop for PrivatePulse {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_state_pid(path: &Path) -> Option<(u32, u32)> {
    let raw = fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    Some((v.get("pid")?.as_u64()? as u32, v.get("module_index")?.as_u64()? as u32))
}

fn wait_for_own_state(env: &TestEnv, child: &mut Child, timeout: Duration) -> (u32, u32) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            panic!("streaming instance exited early with {status}");
        }
        if let Some((pid, module)) = read_state_pid(&env.state_path())
            && pid == child.id()
            && module != u32::MAX
        {
            return (pid, module);
        }
        sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for runtime state for pid {}", child.id());
}

#[test]
fn crash_recovery_through_relaunch_and_restore_with_private_pulseaudio() {
    if !pulse_available() {
        eprintln!("skipping private PulseAudio recovery test (pulseaudio binary not installed)");
        return;
    }
    let mut env = TestEnv::new("pulse");
    let pulse = PrivatePulse::start(&env);
    env.pulse_server = pulse.server.clone();

    let mut first = env.spawn_headless(free_port());
    wait_for_state(&env.socket, "headless:ready", &mut first).unwrap();
    let (_pid1, module1) = wait_for_own_state(&env, &mut first, Duration::from_secs(8));
    assert!(pulse.ham_modules().iter().any(|(idx, _)| *idx == module1));

    // Crash hard: the null sink and default-sink change remain on the server.
    kill_and_wait(&mut first);
    assert!(env.state_path().exists());

    // Relaunch: startup stale cleanup must unload the old module before loading a new one.
    let mut second = env.spawn_headless(free_port());
    wait_for_state(&env.socket, "headless:ready", &mut second).unwrap();
    let (_pid2, module2) = wait_for_own_state(&env, &mut second, Duration::from_secs(8));
    assert_ne!(module1, module2, "relaunch should replace the stale null-sink module");
    let modules = pulse.ham_modules();
    assert!(!modules.iter().any(|(idx, _)| *idx == module1), "old module still loaded: {modules:?}");
    assert!(modules.iter().any(|(idx, _)| *idx == module2), "new module missing: {modules:?}");

    // Crash again and recover explicitly with --restore.
    kill_and_wait(&mut second);
    assert!(env.state_path().exists());
    let restored = env
        .command()
        .arg("--restore")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let out = wait_output(restored, Duration::from_secs(8));
    assert!(
        out.status.success(),
        "restore failed: stdout={} stderr={}",
        text(&out.stdout),
        text(&out.stderr)
    );
    assert!(!env.state_path().exists(), "restore should clear runtime state");
    assert!(pulse.ham_modules().is_empty(), "restore should unload our null sink");
    let default_sink = text(&pulse.pactl(&["get-default-sink"]).stdout);
    assert_eq!(default_sink.trim(), "hsr_test_speaker");
}
