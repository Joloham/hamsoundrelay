mod audio;
mod config;
mod core;
mod discovery;
mod server;
mod shared;
mod singleton;
#[cfg(feature = "gui")]
mod ui;

use anyhow::{Result, anyhow};
use config::{RuntimeState, Settings};
use core::{Command, CoreHandle};
use shared::{RunState, Shared};
use singleton::{
    AcquireOutcome, Activation, InstanceControl, InstanceLock, InstanceState,
};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedReceiver;
use tracing_subscriber::EnvFilter;

const USAGE: &str = "\
Ham Sound Relay — use a phone (browser) as a speaker for this PC.

USAGE:
    ham-sound-relay [OPTIONS]

OPTIONS:
    --headless        Run without a window: print the URL + QR code and log state changes
    --port <PORT>     HTTP/WebSocket port to listen on (default 8765, >= 1024)
    --restore         Undo a null sink / default-sink change left behind by a crashed run, then exit
    -h, --help        Show this help
    -V, --version     Show version

The phone opens http://<lan-ip>:<port>/ in its browser and taps \"Tap to start audio\".
Set RUST_LOG=ham_sound_relay=debug for more logging.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum LaunchMode {
    Restore,
    Headless,
    Gui,
}

enum GuiLaunch {
    Owner {
        lock: InstanceLock,
        control: InstanceControl,
        activation_rx: UnboundedReceiver<Activation>,
    },
    Presented,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("ham_sound_relay=info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let mut headless = false;
    let mut restore = false;
    let mut port_override: Option<u16> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--headless" => headless = true,
            "--restore" => restore = true,
            "--port" => {
                let v = args.next().ok_or_else(|| anyhow!("--port needs a value"))?;
                port_override = Some(v.parse().map_err(|_| anyhow!("invalid port: {v}"))?);
            }
            other if other.starts_with("--port=") => {
                let v = &other["--port=".len()..];
                port_override = Some(v.parse().map_err(|_| anyhow!("invalid port: {v}"))?);
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            "--version" | "-V" => {
                println!("ham-sound-relay {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            other => {
                eprintln!("unknown argument: {other}\n\n{USAGE}");
                std::process::exit(2);
            }
        }
    }
    if let Some(p) = port_override {
        if p < 1024 {
            return Err(anyhow!("port must be >= 1024"));
        }
    }

    let mode = if restore {
        LaunchMode::Restore
    } else if headless || !cfg!(feature = "gui") {
        LaunchMode::Headless
    } else {
        LaunchMode::Gui
    };

    // Take the instance lock before creating the runtime, audio thread, or GTK window.
    let socket_name = singleton::socket_name();
    let (lock, control, activation_rx) = match mode {
        LaunchMode::Restore => match singleton::acquire_with_name(&socket_name)? {
            AcquireOutcome::Acquired(lock) => {
                let control = lock.control();
                (lock, control, None)
            }
            AcquireOutcome::InUse(_) => {
                return Err(anyhow!(
                    "Ham Sound Relay is already running; refusing to restore while it is active."
                ));
            }
        },
        LaunchMode::Headless => match singleton::acquire_with_name(&socket_name)? {
            AcquireOutcome::Acquired(lock) => {
                let control = lock.control();
                (lock, control, None)
            }
            AcquireOutcome::InUse(_) => {
                eprintln!("Ham Sound Relay is already running.");
                std::process::exit(1);
            }
        },
        LaunchMode::Gui => match acquire_for_gui(&socket_name)? {
            GuiLaunch::Presented => return Ok(()),
            GuiLaunch::Owner { lock, control, activation_rx } => {
                (lock, control, Some(activation_rx))
            }
        },
    };
    let _lock = lock;
    let _ = &activation_rx;

    let mut settings = Settings::load();
    if let Some(p) = port_override {
        settings.port = p;
    }

    if mode == LaunchMode::Restore {
        control.mark_shutting_down();
        let rt = build_runtime()?;
        return restore_now(&rt);
    }

    let rt = build_runtime()?;
    let shared = Shared::new(&settings);
    let handle = core::spawn(rt.handle(), shared.clone(), settings.clone());

    if mode == LaunchMode::Headless {
        control.mark_headless_ready();
        return run_headless(&rt, &shared, &handle, &control);
    }

    #[cfg(feature = "gui")]
    {
        let activation_rx = activation_rx.expect("GUI launch must have an activation receiver");
        ui::run(&rt, &handle, shared, &settings, control, activation_rx);
    }

    Ok(())
}

fn build_runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("hsr-rt")
        .build()?)
}

fn owner_from(lock: InstanceLock) -> GuiLaunch {
    let mut lock = lock;
    let control = lock.control();
    let activation_rx = lock.take_activation_rx();
    GuiLaunch::Owner { lock, control, activation_rx }
}

fn acquire_for_gui(socket_name: &str) -> Result<GuiLaunch> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut state = match singleton::acquire_with_name(socket_name)? {
        AcquireOutcome::Acquired(lock) => return Ok(owner_from(lock)),
        AcquireOutcome::InUse(s) => s,
    };

    loop {
        match state {
            InstanceState::GuiReady => {
                let token = singleton::activation_token_from_env();
                match singleton::request_present(socket_name, token.as_deref()) {
                    Ok(reply) if reply.accepted => return Ok(GuiLaunch::Presented),
                    Ok(reply) => {
                        if Instant::now() >= deadline {
                            return Err(anyhow!("Ham Sound Relay is already running (not responding)"));
                        }
                        state = reply.state;
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(e) => {
                        tracing::debug!("present request failed: {e}");
                        if Instant::now() >= deadline {
                            return Err(anyhow!("cannot contact the running instance: {e}"));
                        }
                        match singleton::acquire_with_name(socket_name) {
                            Ok(AcquireOutcome::Acquired(lock)) => {
                                return Ok(owner_from(lock));
                            }
                            Ok(AcquireOutcome::InUse(s)) => state = s,
                            Err(e) => return Err(e.into()),
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
            InstanceState::HeadlessReady => {
                let msg = "Ham Sound Relay is already running in headless mode. Stop the \
                           headless instance before opening the window.";
                eprintln!("{msg}");
                #[cfg(feature = "gui")]
                ui::show_message_dialog("Ham Sound Relay is already running", msg);
                std::process::exit(1);
            }
            InstanceState::Starting => {
                if Instant::now() >= deadline {
                    return Err(anyhow!("Ham Sound Relay is already running (starting up)"));
                }
                std::thread::sleep(Duration::from_millis(50));
                match singleton::query_state(socket_name) {
                    Ok(s) => state = s,
                    Err(_) => match singleton::acquire_with_name(socket_name) {
                        Ok(AcquireOutcome::Acquired(lock)) => {
                            return Ok(owner_from(lock));
                        }
                        Ok(AcquireOutcome::InUse(s)) => state = s,
                        Err(e) => return Err(e.into()),
                    },
                }
            }
            InstanceState::ShuttingDown => {
                return Err(anyhow!("Ham Sound Relay is already running (shutting down)"));
            }
        }
    }
}

/// `--restore`: unload a stale null sink and put the default sink back, then exit.
fn restore_now(rt: &tokio::runtime::Runtime) -> Result<()> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("audio-ctl".into())
        .spawn(move || audio::audio_thread_main(rx))
        .map_err(|e| anyhow!("could not start audio thread: {e}"))?;

    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    tx.send(audio::AudioCmd::Cleanup { state: RuntimeState::load(), reply: reply_tx })
        .map_err(|_| anyhow!("audio thread is not running"))?;

    match rt.block_on(reply_rx) {
        Ok(Ok(note)) => {
            println!("{note}");
            Ok(())
        }
        Ok(Err(e)) => Err(e),
        Err(_) => Err(anyhow!("audio thread did not answer")),
    }
}

/// Resolves on Ctrl-C (SIGINT) or SIGTERM so the headless loop always restores audio.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

fn run_headless(
    rt: &tokio::runtime::Runtime,
    shared: &Arc<Shared>,
    handle: &CoreHandle,
    control: &InstanceControl,
) -> Result<()> {
    let mut rx = shared.snapshot_rx();

    // Wait briefly for the HTTP server to bind (or fail).
    rt.block_on(async {
        for _ in 0..30 {
            let s = rx.borrow_and_update().clone();
            if s.url.is_some() || s.last_error.is_some() {
                break;
            }
            let _ = tokio::time::timeout(Duration::from_millis(100), rx.changed()).await;
        }
    });

    let s = rx.borrow_and_update().clone();
    match (&s.url, &s.last_error) {
        (Some(url), _) => {
            println!("Ham Sound Relay is ready.\n");
            println!("Open on your phone (same Wi-Fi / LAN):\n  {url}\n");
            print!("{}", discovery::qr_ascii(url));
            println!("\n");
        }
        (None, Some(err)) => {
            control.mark_shutting_down();
            let (tx, _done) = tokio::sync::oneshot::channel();
            handle.send(Command::Shutdown(tx));
            return Err(anyhow!("HTTP server unavailable: {err}"));
        }
        _ => {}
    }
    if s.url.is_some() {
        println!("Starting to stream system audio to the null sink…");
        handle.send(Command::Start);
    }
    println!("Press Ctrl-C to stop and restore audio.\n");

    let mut last_label = String::new();
    rt.block_on(async {
        loop {
            tokio::select! {
                _ = shutdown_signal() => break,
                r = rx.changed() => {
                    if r.is_err() {
                        break;
                    }
                    let s = rx.borrow_and_update().clone();
                    let label = s.state.label();
                    if label != last_label {
                        last_label = label.clone();
                        if s.state == RunState::Streaming {
                            eprintln!("[state] {label}");
                            if let Some(prev) = &s.previous_sink {
                                eprintln!("[audio] local playback tee -> {prev}");
                            }
                        } else {
                            eprintln!("[state] {label}");
                        }
                    }
                }
            }
        }
    });

    control.mark_shutting_down();
    let (tx, done) = tokio::sync::oneshot::channel();
    handle.send(Command::Shutdown(tx));
    match rt.block_on(async { tokio::time::timeout(Duration::from_secs(5), done).await }) {
        Ok(Ok(())) => eprintln!("\nStopped; default audio output restored."),
        _ => eprintln!("\nShutdown timed out; if audio is missing, run `ham-sound-relay --restore`."),
    }
    Ok(())
}
