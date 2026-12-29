//! GTK4 + libadwaita window over the core actor.

use crate::config::{Channels, OutputMode, Settings};
use crate::core::{Command, CoreHandle};
use crate::shared::{Listener, RunState, Shared, Snapshot};
use crate::singleton::{Activation, InstanceControl};
use gtk4 as gtk;
use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;
use adw::prelude::*;
use std::cell::{Cell, RefCell};
use std::f64::consts::PI;
use std::rc::Rc;
use std::sync::{Arc, Once};
use std::time::Duration;
use tokio::runtime::Handle as RtHandle;
use tokio::sync::mpsc::UnboundedReceiver;

const APP_ID: &str = "io.github.joloham.HamSoundRelay";

const CSS: &str = r#"
.status-card { padding: 16px 18px; border-radius: 14px; }
.status-dot { font-size: 15px; }
.status-dot.idle { color: alpha(#9a9a9a, 0.8); }
.status-dot.busy { color: #f5c211; }
.status-dot.live { color: #2ec27e; }
.status-dot.error { color: #e01b24; }
.error-banner { padding: 10px 14px; border-radius: 12px; background-color: alpha(#e01b24, 0.12); }
.error-banner image { color: #e01b24; }
"#;

static STYLE_INIT: Once = Once::new();

fn install_css() {
    STYLE_INIT.call_once(|| {
        let Some(display) = gtk::gdk::Display::default() else { return };
        let provider = gtk::CssProvider::new();
        provider.load_from_data(CSS);
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    });
}

#[derive(Clone)]
struct Widgets {
    status_dot: gtk::Label,
    state_label: gtk::Label,
    detail_label: gtk::Label,
    stream_row: adw::SwitchRow,
    updating_switch: Rc<Cell<bool>>,
    mode_dd: adw::ComboRow,
    channels_dd: adw::ComboRow,
    phones_group: adw::PreferencesGroup,
    phones_list: gtk::ListBox,
    phones_sig: Rc<RefCell<(Vec<u64>, Option<String>)>>,
    phone_rows: Rc<RefCell<Vec<(u64, adw::ActionRow)>>>,
    error_banner: gtk::Box,
    error_label: gtk::Label,
}

pub fn run(
    rt: &tokio::runtime::Runtime,
    handle: &CoreHandle,
    shared: Arc<Shared>,
    settings: &Settings,
    control: InstanceControl,
    activation_rx: UnboundedReceiver<Activation>,
) {
    let app = adw::Application::builder().application_id(APP_ID).build();
    let window_slot: Rc<RefCell<Option<adw::ApplicationWindow>>> = Rc::new(RefCell::new(None));
    let activation_rx = Rc::new(RefCell::new(Some(activation_rx)));

    {
        let handle = handle.clone();
        let shared = shared.clone();
        let rt_handle = rt.handle().clone();
        let settings = settings.clone();
        let control = control.clone();
        let window_slot = window_slot.clone();
        let activation_rx = activation_rx.clone();
        app.connect_activate(move |app| {
            if let Some(window) = window_slot.borrow().as_ref() {
                window.present();
                return;
            }
            install_css();
            let window = build_window(app, &handle, &shared, &rt_handle, &settings, &control);
            if let Some(rx) = activation_rx.borrow_mut().take() {
                let window = window.clone();
                glib::MainContext::default().spawn_local(async move {
                    let mut rx = rx;
                    while let Some(activation) = rx.recv().await {
                        if let Some(token) = activation.token {
                            window.set_startup_id(&token);
                        }
                        window.present();
                    }
                });
            }
            *window_slot.borrow_mut() = Some(window);
            control.mark_gui_ready();
        });
    }

    // gtk::Application::run never returns until the last window closes.
    let args: Vec<String> = std::env::args().take(1).collect();
    let _ = app.run_with_args::<&str>(&args.iter().map(String::as_str).collect::<Vec<_>>());
}

/// Show a small blocking notice window (best effort; used when the lock is held
/// by a headless instance). Does nothing when no graphical display is available.
pub fn show_message_dialog(title: &str, body: &str) {
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return;
    }
    let app = adw::Application::builder()
        .application_id("io.github.joloham.HamSoundRelay.Notice")
        .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
        .build();
    let title = title.to_string();
    let body = body.to_string();
    app.connect_activate(move |app| {
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title(&title)
            .default_width(420)
            .resizable(false)
            .build();
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&adw::HeaderBar::new());
        let content = gtk::Box::new(gtk::Orientation::Vertical, 14);
        content.set_margin_top(20);
        content.set_margin_bottom(20);
        content.set_margin_start(24);
        content.set_margin_end(24);
        let heading = gtk::Label::new(Some(&title));
        heading.add_css_class("title-3");
        heading.set_wrap(true);
        heading.set_xalign(0.0);
        let detail = gtk::Label::new(Some(&body));
        detail.add_css_class("dim-label");
        detail.set_wrap(true);
        detail.set_xalign(0.0);
        let ok = gtk::Button::with_label("OK");
        ok.add_css_class("pill");
        ok.add_css_class("suggested-action");
        ok.set_halign(gtk::Align::Center);
        let win = window.clone();
        ok.connect_clicked(move |_| {
            win.close();
        });
        content.append(&heading);
        content.append(&detail);
        content.append(&ok);
        toolbar.set_content(Some(&content));
        window.set_content(Some(&toolbar));
        window.present();
    });
    let args: Vec<String> = std::env::args().take(1).collect();
    let _ = app.run_with_args::<&str>(&args.iter().map(String::as_str).collect::<Vec<_>>());
}

fn build_window(
    app: &adw::Application,
    handle: &CoreHandle,
    shared: &Arc<Shared>,
    rt: &RtHandle,
    settings: &Settings,
    control: &InstanceControl,
) -> adw::ApplicationWindow {
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Ham Sound Relay")
        .default_width(480)
        .default_height(720)
        .build();

    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    header.set_title_widget(Some(&adw::WindowTitle::new(
        "Ham Sound Relay",
        "Stream PC audio to your phone",
    )));
    toolbar.add_top_bar(&header);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 18);
    content.set_margin_top(18);
    content.set_margin_bottom(24);
    content.set_margin_start(14);
    content.set_margin_end(14);

    // ---- status hero ----
    let status_card = gtk::Box::new(gtk::Orientation::Horizontal, 14);
    status_card.add_css_class("card");
    status_card.add_css_class("status-card");
    let status_dot = gtk::Label::new(Some("●"));
    status_dot.add_css_class("status-dot");
    status_dot.add_css_class("idle");
    status_dot.set_valign(gtk::Align::Start);
    status_dot.set_margin_top(5);
    let status_texts = gtk::Box::new(gtk::Orientation::Vertical, 2);
    status_texts.set_hexpand(true);
    let state_label = gtk::Label::new(Some("Idle"));
    state_label.add_css_class("title-2");
    state_label.set_xalign(0.0);
    state_label.set_wrap(true);
    let detail_label = gtk::Label::new(Some("Not streaming."));
    detail_label.add_css_class("dim-label");
    detail_label.set_xalign(0.0);
    detail_label.set_wrap(true);
    status_texts.append(&state_label);
    status_texts.append(&detail_label);
    status_card.append(&status_dot);
    status_card.append(&status_texts);
    content.append(&status_card);

    // ---- stream settings ----
    let stream_group = adw::PreferencesGroup::new();
    stream_group.set_title("Stream");

    let stream_row = adw::SwitchRow::builder()
        .title("Stream to phone")
        .subtitle("Play this PC's audio on connected phones")
        .build();
    stream_group.add(&stream_row);

    let mode_model = gtk::StringList::new(&[OutputMode::Both.label(), OutputMode::PhoneOnly.label()]);
    let mode_dd = adw::ComboRow::builder()
        .title("Output")
        .subtitle("Also play on this PC, or send to phones only")
        .model(&mode_model)
        .build();
    mode_dd.set_selected(match settings.mode {
        OutputMode::Both => 0,
        OutputMode::PhoneOnly => 1,
    });
    stream_group.add(&mode_dd);

    let channels_model = gtk::StringList::new(&[Channels::Mono.label(), Channels::Stereo.label()]);
    let channels_dd = adw::ComboRow::builder()
        .title("Channels")
        .subtitle("Mono suits most listening; pick stereo for music")
        .model(&channels_model)
        .build();
    channels_dd.set_selected(match settings.channels {
        Channels::Mono => 0,
        Channels::Stereo => 1,
    });
    stream_group.add(&channels_dd);
    content.append(&stream_group);

    let updating_switch = Rc::new(Cell::new(false));
    {
        let handle = handle.clone();
        let updating = updating_switch.clone();
        stream_row.connect_active_notify(move |row| {
            if !updating.get() {
                let cmd = if row.is_active() { Command::Start } else { Command::Stop };
                handle.send(cmd);
            }
        });
    }
    {
        let handle = handle.clone();
        mode_dd.connect_selected_notify(move |dd| {
            let mode = match dd.selected() {
                1 => OutputMode::PhoneOnly,
                _ => OutputMode::Both,
            };
            handle.send(Command::SetMode(mode));
        });
    }
    {
        let handle = handle.clone();
        channels_dd.connect_selected_notify(move |dd| {
            let ch = match dd.selected() {
                1 => Channels::Stereo,
                _ => Channels::Mono,
            };
            handle.send(Command::SetChannels(ch));
        });
    }

    // ---- connected phones ----
    let phones_group = adw::PreferencesGroup::new();
    phones_group.set_title("Connected phones");
    let phones_list = gtk::ListBox::new();
    phones_list.add_css_class("boxed-list");
    phones_list.set_selection_mode(gtk::SelectionMode::None);
    phones_group.add(&phones_list);
    content.append(&phones_group);

    let connect_btn = gtk::Button::with_label("Connect a phone…");
    connect_btn.add_css_class("pill");
    connect_btn.add_css_class("suggested-action");
    connect_btn.set_halign(gtk::Align::Center);
    {
        let window = window.clone();
        let shared = shared.clone();
        let handle = handle.clone();
        connect_btn.connect_clicked(move |_| {
            open_connect_dialog(&window, &shared, &handle);
        });
    }
    content.append(&connect_btn);

    // ---- error banner ----
    let error_banner = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    error_banner.add_css_class("error-banner");
    let error_icon = gtk::Image::from_icon_name("dialog-warning-symbolic");
    error_icon.set_valign(gtk::Align::Start);
    let error_label = gtk::Label::new(None);
    error_label.add_css_class("error");
    error_label.set_wrap(true);
    error_label.set_xalign(0.0);
    error_label.set_hexpand(true);
    error_banner.append(&error_icon);
    error_banner.append(&error_label);
    error_banner.set_visible(false);
    content.append(&error_banner);

    // ---- footer hint ----
    let note = gtk::Label::new(Some(
        "Closing this window restores your previous audio output. Keep the phone page in the \
         foreground while listening — screen lock may pause audio in some browsers.",
    ));
    note.add_css_class("dim-label");
    note.add_css_class("caption");
    note.set_wrap(true);
    note.set_xalign(0.0);
    note.set_margin_start(4);
    note.set_margin_end(4);
    content.append(&note);

    let privacy = gtk::Label::new(Some(
        "LAN privacy: anyone on your network who can reach the server port can listen to this \
         PC's audio, and the phone page uses unencrypted HTTP. There is no password or pairing token.",
    ));
    privacy.add_css_class("dim-label");
    privacy.add_css_class("caption");
    privacy.set_wrap(true);
    privacy.set_xalign(0.0);
    privacy.set_margin_start(4);
    privacy.set_margin_end(4);
    content.append(&privacy);

    let version_label = gtk::Label::new(Some(&format!(
        "Ham Sound Relay v{}",
        env!("CARGO_PKG_VERSION")
    )));
    version_label.add_css_class("dim-label");
    version_label.add_css_class("caption");
    version_label.set_halign(gtk::Align::Center);
    version_label.set_margin_top(4);
    content.append(&version_label);

    // Keep the preference cards readable when the window is tiled or maximized.
    let clamp = adw::Clamp::builder()
        .maximum_size(560)
        .tightening_threshold(420)
        .child(&content)
        .build();
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&clamp)
        .build();
    toolbar.set_content(Some(&scroller));
    window.set_content(Some(&toolbar));

    let widgets = Widgets {
        status_dot,
        state_label,
        detail_label,
        stream_row,
        updating_switch,
        mode_dd,
        channels_dd,
        phones_group,
        phones_list,
        phones_sig: Rc::new(RefCell::new((Vec::new(), None))),
        phone_rows: Rc::new(RefCell::new(Vec::new())),
        error_banner,
        error_label,
    };

    // Snapshot -> UI.
    let mut rx = shared.snapshot_rx();
    let initial = rx.borrow_and_update().clone();
    apply_snapshot(&widgets, &initial);
    glib::MainContext::default().spawn_local(async move {
        while rx.changed().await.is_ok() {
            let snap = rx.borrow_and_update().clone();
            apply_snapshot(&widgets, &snap);
        }
    });

    // Closing the window: shut the core down (restores the default sink) before exiting.
    {
        let handle = handle.clone();
        let rt = rt.clone();
        let control = control.clone();
        window.connect_close_request(move |_| {
            control.mark_shutting_down();
            let (tx, rx) = tokio::sync::oneshot::channel();
            handle.send(Command::Shutdown(tx));
            let _ = rt.block_on(async { tokio::time::timeout(Duration::from_secs(4), rx).await });
            glib::Propagation::Proceed
        });
    }

    if let Some(token) = crate::singleton::activation_token_from_env() {
        window.set_startup_id(&token);
    }
    window.present();
    window
}

fn listener_subtitle(l: &Listener) -> String {
    let mut parts = vec![l.ip.clone()];
    if let Some(ms) = l.buffer_ms {
        parts.push(format!("buffer {ms} ms"));
    }
    if let Some(u) = l.underruns {
        if u > 0 {
            parts.push(format!("{u} underruns"));
        }
    }
    parts.join(" · ")
}

fn rebuild_phones(w: &Widgets, snap: &Snapshot) {
    while let Some(child) = w.phones_list.first_child() {
        w.phones_list.remove(&child);
    }
    let mut rows = w.phone_rows.borrow_mut();
    rows.clear();
    if snap.listeners.is_empty() {
        let subtitle = match &snap.url {
            Some(url) => format!("Open {url} on your phone to join"),
            None => "The local server is not running yet.".to_string(),
        };
        let empty = adw::ActionRow::builder()
            .title("No phones connected yet")
            .subtitle(&subtitle)
            .build();
        empty.add_prefix(&gtk::Image::from_icon_name("phone-symbolic"));
        w.phones_list.append(&empty);
    } else {
        for l in &snap.listeners {
            let row = adw::ActionRow::builder()
                .title(&l.label)
                .subtitle(listener_subtitle(l))
                .build();
            row.add_prefix(&gtk::Image::from_icon_name("phone-symbolic"));
            w.phones_list.append(&row);
            rows.push((l.id, row));
        }
    }
}

fn apply_snapshot(w: &Widgets, snap: &Snapshot) {
    let state_text = match &snap.state {
        RunState::Error(_) => "Error".to_string(),
        other => other.label(),
    };
    w.state_label.set_text(&state_text);

    let (dot_cls, detail) = match &snap.state {
        RunState::Idle => ("idle", "Not streaming. Flip the switch to start.".to_string()),
        RunState::Starting => {
            ("busy", "Setting up the virtual audio output and capture…".to_string())
        }
        RunState::Stopping => ("busy", "Restoring your previous audio output…".to_string()),
        RunState::Streaming => match snap.mode {
            OutputMode::Both => {
                ("live", "Playing on connected phones and on this PC.".to_string())
            }
            OutputMode::PhoneOnly => (
                "live",
                "Playing on connected phones only — this PC is silent.".to_string(),
            ),
        },
        RunState::Error(_) => {
            ("error", "Streaming stopped because of an error.".to_string())
        }
    };
    w.detail_label.set_text(&detail);
    for cls in ["idle", "busy", "live", "error"] {
        w.status_dot.remove_css_class(cls);
    }
    w.status_dot.add_css_class(dot_cls);

    let active = matches!(snap.state, RunState::Streaming | RunState::Starting);
    if w.stream_row.is_active() != active {
        w.updating_switch.set(true);
        w.stream_row.set_active(active);
        w.updating_switch.set(false);
    }
    w.stream_row.set_sensitive(!snap.state.is_busy());

    let mode_idx = match snap.mode {
        OutputMode::Both => 0,
        OutputMode::PhoneOnly => 1,
    };
    if w.mode_dd.selected() != mode_idx {
        w.mode_dd.set_selected(mode_idx);
    }
    let ch_idx = match snap.channels {
        Channels::Mono => 0,
        Channels::Stereo => 1,
    };
    if w.channels_dd.selected() != ch_idx {
        w.channels_dd.set_selected(ch_idx);
    }

    if snap.listeners.is_empty() {
        w.phones_group.set_title("Connected phones");
    } else {
        w.phones_group
            .set_title(&format!("Connected phones ({})", snap.listeners.len()));
    }
    let sig = (
        snap.listeners.iter().map(|l| l.id).collect::<Vec<_>>(),
        snap.url.clone(),
    );
    if *w.phones_sig.borrow() != sig {
        rebuild_phones(w, snap);
        *w.phones_sig.borrow_mut() = sig;
    } else {
        let rows = w.phone_rows.borrow();
        for (id, row) in rows.iter() {
            if let Some(l) = snap.listeners.iter().find(|l| l.id == *id) {
                let sub = listener_subtitle(l);
                if row.subtitle().as_deref() != Some(sub.as_str()) {
                    row.set_subtitle(&sub);
                }
            }
        }
    }

    match &snap.last_error {
        Some(err) => {
            w.error_label.set_text(err);
            w.error_banner.set_visible(true);
        }
        None => {
            w.error_banner.set_visible(false);
        }
    }
}

fn open_connect_dialog(parent: &adw::ApplicationWindow, shared: &Arc<Shared>, handle: &CoreHandle) {
    let snap = shared.snapshot();
    let url = snap.url.clone().unwrap_or_default();
    let port = snap.port;
    let has_server = snap.url.is_some();

    let dialog = adw::Dialog::builder()
        .title("Connect a phone")
        .content_width(380)
        .build();

    let body = gtk::Box::new(gtk::Orientation::Vertical, 14);
    body.set_margin_top(20);
    body.set_margin_bottom(20);
    body.set_margin_start(24);
    body.set_margin_end(24);

    let hint = gtk::Label::new(Some(if has_server {
        "Scan this code with your phone's camera (same Wi-Fi / LAN), or type the address below."
    } else {
        "The local server is not running. Check the port and the error on the main window."
    }));
    hint.add_css_class("dim-label");
    hint.set_wrap(true);
    hint.set_xalign(0.5);
    hint.set_justify(gtk::Justification::Center);
    body.append(&hint);

    let privacy = gtk::Label::new(Some(
        "Anyone on your network who can reach this address can hear this PC's audio. \
         The connection is unencrypted plain HTTP, with no password or pairing token.",
    ));
    privacy.add_css_class("dim-label");
    privacy.add_css_class("caption");
    privacy.set_wrap(true);
    privacy.set_justify(gtk::Justification::Center);
    body.append(&privacy);

    // QR code rendered with cairo on a rounded white card.
    let qr_data: Option<(usize, Vec<bool>)> = if has_server {
        qrcode::QrCode::new(url.as_bytes()).ok().map(|code| {
            let width = code.width();
            let modules = code.to_colors().iter().map(|c| *c == qrcode::Color::Dark).collect();
            (width, modules)
        })
    } else {
        None
    };

    let qr_side = 264;
    let qr_area = gtk::DrawingArea::new();
    qr_area.set_content_width(qr_side);
    qr_area.set_content_height(qr_side);
    qr_area.set_size_request(qr_side, qr_side);
    qr_area.set_halign(gtk::Align::Center);
    qr_area.set_visible(has_server);
    qr_area.set_draw_func(move |_, cr, w_px, h_px| {
        let w = w_px as f64;
        let h = h_px as f64;
        // Rounded white card.
        let r = 20.0_f64;
        cr.new_path();
        cr.arc(r, r, r, PI, 1.5 * PI);
        cr.arc(w - r, r, r, 1.5 * PI, 2.0 * PI);
        cr.arc(w - r, h - r, r, 0.0, 0.5 * PI);
        cr.arc(r, h - r, r, 0.5 * PI, PI);
        cr.close_path();
        cr.set_source_rgb(1.0, 1.0, 1.0);
        if cr.fill().is_err() {
            return;
        }
        let Some((width, modules)) = qr_data.as_ref() else {
            return;
        };
        let n = *width as f64;
        let pad = 22.0;
        let side = (((w.min(h) - pad * 2.0) / n).floor()) * n;
        let cell = side / n;
        let ox = ((w - side) / 2.0).floor();
        let oy = ((h - side) / 2.0).floor();
        cr.set_source_rgb(0.05, 0.05, 0.07);
        for y in 0..*width {
            for x in 0..*width {
                if modules[y * width + x] {
                    cr.rectangle(
                        ox + x as f64 * cell,
                        oy + y as f64 * cell,
                        cell + 0.35,
                        cell + 0.35,
                    );
                }
            }
        }
        let _ = cr.fill();
    });
    body.append(&qr_area);

    if has_server {
        let url_label = gtk::Label::new(Some(&url));
        url_label.add_css_class("title-5");
        url_label.set_selectable(true);
        url_label.set_wrap(true);
        url_label.set_justify(gtk::Justification::Center);
        url_label.set_xalign(0.5);
        body.append(&url_label);

        let copy_btn = gtk::Button::with_label("Copy address");
        copy_btn.add_css_class("pill");
        copy_btn.set_halign(gtk::Align::Center);
        {
            let parent = parent.clone();
            let url = url.clone();
            let btn = copy_btn.clone();
            copy_btn.connect_clicked(move |_| {
                parent.clipboard().set_text(&url);
                btn.set_label("Copied ✓");
                let btn = btn.clone();
                glib::timeout_add_seconds_local(2, move || {
                    btn.set_label("Copy address");
                    glib::ControlFlow::Break
                });
            });
        }
        body.append(&copy_btn);
    }

    // Port setting (applies immediately; listeners reconnect).
    let port_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let port_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    port_row.set_halign(gtk::Align::Center);
    let port_label = gtk::Label::new(Some("Server port"));
    port_label.add_css_class("dim-label");
    let port_entry = gtk::Entry::new();
    port_entry.set_width_chars(6);
    port_entry.set_max_length(5);
    port_entry.set_input_purpose(gtk::InputPurpose::Digits);
    port_entry.set_text(&port.to_string());
    let apply_btn = gtk::Button::with_label("Apply");
    port_row.append(&port_label);
    port_row.append(&port_entry);
    port_row.append(&apply_btn);
    port_box.append(&port_row);

    let port_hint = gtk::Label::new(Some(
        "1024–65535. Changing the port disconnects connected phones; scan the new QR code/address after reopening this dialog.",
    ));
    port_hint.add_css_class("dim-label");
    port_hint.add_css_class("caption");
    port_hint.set_wrap(true);
    port_hint.set_justify(gtk::Justification::Center);
    port_box.append(&port_hint);
    body.append(&port_box);

    {
        let apply: Rc<dyn Fn()> = {
            let handle = handle.clone();
            let shared = shared.clone();
            let port_entry = port_entry.clone();
            let port_hint = port_hint.clone();
            Rc::new(move || match port_entry.text().trim().parse::<u16>() {
                Ok(p) if p >= 1024 => {
                    let current = shared.snapshot();
                    if current.port == p && current.url.is_some() {
                        port_entry.remove_css_class("error");
                        port_hint.remove_css_class("error");
                        port_hint.add_css_class("dim-label");
                        port_hint.set_text(&format!(
                            "Port is already {p}. Close and reopen this dialog to refresh the QR code and address."
                        ));
                        return;
                    }
                    port_entry.remove_css_class("error");
                    port_hint.remove_css_class("error");
                    port_hint.add_css_class("dim-label");
                    port_hint.set_text(&format!(
                        "Applying port {p}… Connected phones will disconnect and must scan the new QR code."
                    ));
                    let mut rx = shared.snapshot_rx();
                    let _ = rx.borrow_and_update();
                    handle.send(Command::SetPort(p));
                    let port_entry = port_entry.clone();
                    let port_hint = port_hint.clone();
                    glib::MainContext::default().spawn_local(async move {
                        let deadline = std::time::Instant::now() + Duration::from_secs(3);
                        loop {
                            if rx.has_changed().unwrap_or(false) {
                                let snap = rx.borrow_and_update().clone();
                                if snap.port == p
                                    && snap.url.is_some()
                                    && !snap
                                        .last_error
                                        .as_deref()
                                        .is_some_and(|e| e.starts_with("server:"))
                                {
                                    port_entry.remove_css_class("error");
                                    port_hint.remove_css_class("error");
                                    port_hint.add_css_class("dim-label");
                                    port_hint.set_text(&format!(
                                        "Port set to {p}. Connected phones were disconnected — close and reopen this dialog to refresh the QR code, then scan it on your phone."
                                    ));
                                    break;
                                }
                                if let Some(err) = snap.last_error.as_deref()
                                    && err.starts_with("server:")
                                    && err.contains(&format!("cannot listen on port {p}"))
                                {
                                    port_entry.add_css_class("error");
                                    port_hint.remove_css_class("dim-label");
                                    port_hint.add_css_class("error");
                                    port_hint.set_text(&format!(
                                        "Could not use port {p}; kept port {}. {err}",
                                        snap.port
                                    ));
                                    break;
                                }
                            }
                            if std::time::Instant::now() >= deadline {
                                port_hint.set_text(&format!(
                                    "No confirmation for port {p}. Check the main window for errors."
                                ));
                                break;
                            }
                            glib::timeout_future(Duration::from_millis(50)).await;
                        }
                    });
                }
                _ => {
                    port_entry.add_css_class("error");
                    port_hint.remove_css_class("dim-label");
                    port_hint.add_css_class("error");
                    port_hint.set_text("Enter a port between 1024 and 65535.");
                }
            })
        };
        {
            let apply = apply.clone();
            apply_btn.connect_clicked(move |_| apply());
        }
        port_entry.connect_activate(move |_| apply());
    }

    let done_btn = gtk::Button::with_label("Done");
    done_btn.add_css_class("suggested-action");
    done_btn.add_css_class("pill");
    done_btn.set_halign(gtk::Align::Center);
    {
        let dialog = dialog.clone();
        done_btn.connect_clicked(move |_| {
            dialog.close();
        });
    }
    body.append(&done_btn);

    // Let the dialog size to its content while still scrolling on short screens.
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .max_content_height(680)
        .child(&body)
        .build();
    dialog.set_child(Some(&scroller));
    dialog.present(Some(parent));
}
