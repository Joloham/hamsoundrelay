//! In-process PulseAudio/PipeWire client used for sink control (no `pactl` subprocesses).
//!
//! Runs on a dedicated thread (the threaded main loop and `Rc<RefCell<..>>` are not `Send`).
//! Operations are started under the main-loop lock and then polled with the lock released, so the
//! background main-loop thread stays free to dispatch events and run callbacks.

use anyhow::{Result, anyhow, bail};
use libpulse_binding as pulse;
use pulse::callbacks::ListResult;
use pulse::context::{Context, FlagSet, State as ContextState};
use pulse::mainloop::threaded::Mainloop;
use pulse::operation::State as OperationState;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

pub const APP_NAME: &str = "ham-sound-relay";
pub const NULL_SINK_NAME: &str = "ham_sound_relay_sink";
/// Old internal sink name; still swept on start/`--restore` so a crash during an upgrade can't
/// strand the virtual output.
pub const LEGACY_NULL_SINK_NAME: &str = "phonespeaker_sink";
pub const SINK_DESCRIPTION: &str = "Ham Sound Relay";
const NULL_SINK_MODULE: &str = "module-null-sink";

/// All virtual sink names this app has ever created.
pub const OUR_SINK_NAMES: &[&str] = &[NULL_SINK_NAME, LEGACY_NULL_SINK_NAME];

pub fn is_our_sink(name: &str) -> bool {
    OUR_SINK_NAMES.contains(&name)
}

#[allow(dead_code)]
fn inside_flatpak() -> bool {
    std::env::var_os("FLATPAK_ID").is_some() || std::path::Path::new("/.flatpak-info").exists()
}

/// Ask the Flatpak portal to run `pactl set-default-sink <name>` on the host.
fn set_default_sink_via_host(name: &str) -> Result<bool> {
    let status = std::process::Command::new("flatpak-spawn")
        .args(["--host", "pactl", "set-default-sink", name])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    Ok(status.success())
}

#[derive(Clone, Debug)]
pub struct SinkEntry {
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct ModuleEntry {
    pub index: u32,
    pub name: String,
    pub argument: String,
}

pub struct PulseControl {
    mainloop: Rc<RefCell<Mainloop>>,
    context: Rc<RefCell<Context>>,
}

impl Drop for PulseControl {
    fn drop(&mut self) {
        self.mainloop.borrow_mut().lock();
        self.context.borrow_mut().disconnect();
        self.mainloop.borrow_mut().unlock();
        self.mainloop.borrow_mut().stop();
    }
}

impl PulseControl {
    /// Connect to the user's PipeWire/PulseAudio server and wait until the context is ready.
    pub fn connect() -> Result<Self> {
        let mut mainloop =
            Mainloop::new().ok_or_else(|| anyhow!("could not allocate PulseAudio mainloop"))?;
        let mut context = Context::new(&mainloop, APP_NAME)
            .ok_or_else(|| anyhow!("could not create PulseAudio context"))?;
        context
            .connect(None, FlagSet::NOAUTOSPAWN | FlagSet::NOFAIL, None)
            .map_err(|e| anyhow!("PulseAudio connect failed: {e:?}"))?;
        mainloop.lock();
        mainloop.start().map_err(|e| anyhow!("PulseAudio mainloop failed to start: {e:?}"))?;
        mainloop.unlock();

        loop {
            mainloop.lock();
            let st = context.get_state();
            mainloop.unlock();
            match st {
                ContextState::Ready => break,
                ContextState::Failed | ContextState::Terminated => {
                    mainloop.stop();
                    bail!("could not connect to the PipeWire/PulseAudio server");
                }
                _ => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        tracing::debug!("pulse: context ready");

        Ok(Self {
            mainloop: Rc::new(RefCell::new(mainloop)),
            context: Rc::new(RefCell::new(context)),
        })
    }

    /// Poll an operation until it is done, then release it (while holding the lock).
    fn wait_op<C: ?Sized>(&self, op: pulse::operation::Operation<C>) {
        loop {
            self.mainloop.borrow_mut().lock();
            let st = op.get_state();
            self.mainloop.borrow_mut().unlock();
            if st == OperationState::Done || st == OperationState::Cancelled {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        self.mainloop.borrow_mut().lock();
        drop(op);
        self.mainloop.borrow_mut().unlock();
    }

    pub fn default_sink(&self) -> Result<Option<String>> {
        let out: Rc<RefCell<Option<Option<String>>>> = Rc::new(RefCell::new(None));
        self.mainloop.borrow_mut().lock();
        let op = {
            let out = out.clone();
            let introspector = self.context.borrow().introspect();
            introspector.get_server_info(move |info| {
                *out.borrow_mut() = Some(info.default_sink_name.as_deref().map(str::to_string));
            })
        };
        self.mainloop.borrow_mut().unlock();
        self.wait_op(op);
        match out.borrow_mut().take() {
            Some(v) => Ok(v),
            None => bail!("server did not return server info"),
        }
    }

    pub fn list_sinks(&self) -> Result<Vec<SinkEntry>> {
        let out: Rc<RefCell<Vec<SinkEntry>>> = Rc::new(RefCell::new(Vec::new()));
        let failed = Rc::new(Cell::new(false));
        self.mainloop.borrow_mut().lock();
        let op = {
            let out = out.clone();
            let failed = failed.clone();
            let introspector = self.context.borrow().introspect();
            introspector.get_sink_info_list(move |res| match res {
                ListResult::Item(i) => out.borrow_mut().push(SinkEntry {
                    name: i.name.as_deref().unwrap_or("").to_string(),
                }),
                ListResult::Error => failed.set(true),
                ListResult::End => {}
            })
        };
        self.mainloop.borrow_mut().unlock();
        self.wait_op(op);
        if failed.get() {
            bail!("could not list sinks");
        }
        Ok(out.borrow().clone())
    }

    pub fn list_modules(&self) -> Result<Vec<ModuleEntry>> {
        let out: Rc<RefCell<Vec<ModuleEntry>>> = Rc::new(RefCell::new(Vec::new()));
        let failed = Rc::new(Cell::new(false));
        self.mainloop.borrow_mut().lock();
        let op = {
            let out = out.clone();
            let failed = failed.clone();
            let introspector = self.context.borrow().introspect();
            introspector.get_module_info_list(move |res| match res {
                ListResult::Item(i) => out.borrow_mut().push(ModuleEntry {
                    index: i.index,
                    name: i.name.as_deref().unwrap_or("").to_string(),
                    argument: i.argument.as_deref().unwrap_or("").to_string(),
                }),
                ListResult::Error => failed.set(true),
                ListResult::End => {}
            })
        };
        self.mainloop.borrow_mut().unlock();
        self.wait_op(op);
        if failed.get() {
            bail!("could not list modules");
        }
        Ok(out.borrow().clone())
    }

    /// Load `module-null-sink`; returns the module index.
    pub fn load_null_sink(&self, sink_name: &str, description: &str) -> Result<u32> {
        tracing::debug!("pulse: loading null sink {sink_name}");
        let args = format!(
            "sink_name={sink_name} sink_properties='device.description=\"{description}\"'"
        );
        let out: Rc<Cell<u32>> = Rc::new(Cell::new(u32::MAX));
        self.mainloop.borrow_mut().lock();
        let op = {
            let out = out.clone();
            let mut introspector = self.context.borrow().introspect();
            introspector.load_module(NULL_SINK_MODULE, &args, move |idx| out.set(idx))
        };
        self.mainloop.borrow_mut().unlock();
        self.wait_op(op);
        let idx = out.get();
        if idx == u32::MAX {
            bail!("the audio server refused to load {NULL_SINK_MODULE}");
        }
        Ok(idx)
    }

    pub fn unload_module(&self, index: u32) -> Result<bool> {
        let ok = Rc::new(Cell::new(false));
        self.mainloop.borrow_mut().lock();
        let op = {
            let ok = ok.clone();
            let mut introspector = self.context.borrow().introspect();
            introspector.unload_module(index, move |success| ok.set(success))
        };
        self.mainloop.borrow_mut().unlock();
        self.wait_op(op);
        Ok(ok.get())
    }

    pub fn set_default_sink(&self, name: &str) -> Result<bool> {
        let ok = Rc::new(Cell::new(false));
        self.mainloop.borrow_mut().lock();
        let op = {
            let ok = ok.clone();
            let mut ctx = self.context.borrow_mut();
            ctx.set_default_sink(name, move |success| ok.set(success))
        };
        self.mainloop.borrow_mut().unlock();
        self.wait_op(op);
        if ok.get() {
            return Ok(true);
        }

        // Inside a Flatpak sandbox PipeWire/WirePlumber treats the application as a restricted
        // client and denies `set-default-sink` ("Access denied"), even though loading a null sink
        // and capturing its monitor are allowed. Fall back to performing just this one operation on
        // the host through the Flatpak portal (`flatpak-spawn --host`), which needs the
        // `org.freedesktop.Flatpak` talk permission. Every other audio call stays in-process.
        if inside_flatpak() {
            match set_default_sink_via_host(name) {
                Ok(true) => {
                    tracing::debug!("pulse: default sink set via host fallback");
                    return Ok(true);
                }
                Ok(false) | Err(_) => {
                    tracing::warn!(
                        "pulse: host fallback for set-default-sink failed (is the \
                         org.freedesktop.Flatpak permission granted and `pactl` installed on the host?)"
                    );
                }
            }
        }
        Ok(false)
    }

    /// Pick a replacement default sink that is not ours: prefer the remembered one, else the
    /// first available hardware sink.
    pub fn replacement_sink(&self, remembered: Option<&str>) -> Result<Option<String>> {
        let sinks = self.list_sinks()?;
        let exists = |name: &str| sinks.iter().any(|s| s.name == name);
        if let Some(prev) = remembered {
            if !is_our_sink(prev) && exists(prev) {
                return Ok(Some(prev.to_string()));
            }
        }
        Ok(sinks
            .iter()
            .find(|s| !is_our_sink(&s.name) && !s.name.starts_with("auto_null"))
            .map(|s| s.name.clone()))
    }

    /// If the current default sink is ours, switch it to `target`.
    pub fn restore_default(&self, target: Option<&str>) -> Result<Option<String>> {
        let current = self.default_sink()?;
        if !current.as_deref().is_some_and(is_our_sink) {
            return Ok(current);
        }
        match target {
            Some(t) => {
                self.set_default_sink(t)?;
                Ok(Some(t.to_string()))
            }
            None => Ok(None),
        }
    }
}
