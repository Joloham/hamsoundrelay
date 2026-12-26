//! GTK4 + libadwaita window over the core actor.

use crate::config::{Channels, OutputMode, Settings};
use crate::core::{Command, CoreHandle};
use crate::shared::{RunState, Shared, Snapshot};
use gtk4 as gtk;
use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;
use adw::prelude::*;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use tokio::runtime::Handle as RtHandle;

const APP_ID: &str = "io.github.joloham.PhoneSpeaker";

#[derive(Clone)]
struct Widgets {
    state_label: gtk::Label,
    detail_label: gtk::Label,
    stream_switch: gtk::Switch,
    updating_switch: Rc<Cell<bool>>,
    mode_dd: gtk::DropDown,
    channels_dd: gtk::DropDown,
    phones_label: gtk::Label,
    error_label: gtk::Label,
}

pub fn run(
    rt: &tokio::runtime::Runtime,
    handle: &CoreHandle,
    shared: Arc<Shared>,
    settings: &Settings,
) {
    let app = adw::Application::builder().application_id(APP_ID).build();

    {
        let handle = handle.clone();
        let shared = shared.clone();
        let rt_handle = rt.handle().clone();
        let settings = settings.clone();
        app.connect_activate(move |app| {
            build_window(app, &handle, &shared, &rt_handle, &settings);
        });
    }

    // gtk::Application::run never returns until the last window closes.
    let args: Vec<String> = std::env::args().take(1).collect();
    let _ = app.run_with_args::<&str>(&args.iter().map(String::as_str).collect::<Vec<_>>());
}

fn build_window(
    app: &adw::Application,
    handle: &CoreHandle,
    shared: &Arc<Shared>,
    rt: &RtHandle,
    settings: &Settings,
) {
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Phone Speaker")
        .default_width(480)
        .default_height(660)
        .build();

    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    header.set_title_widget(Some(&adw::WindowTitle::new(
        "Phone Speaker",
        "Stream PC audio to your phone",
    )));
    toolbar.add_top_bar(&header);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 14);
    content.set_margin_top(18);
    content.set_margin_bottom(24);
    content.set_margin_start(16);
    content.set_margin_end(16);

    // ---- status card ----
    let status_card = gtk::Box::new(gtk::Orientation::Vertical, 6);
    status_card.add_css_class("card");
    status_card.set_margin_top(4);
    status_card.set_margin_bottom(4);
    let state_label = gtk::Label::new(Some("Idle"));
    state_label.add_css_class("title-3");
    state_label.set_xalign(0.0);
    let detail_label = gtk::Label::new(Some("Not streaming."));
    detail_label.add_css_class("dim-label");
    detail_label.set_xalign(0.0);
    detail_label.set_wrap(true);
    status_card.append(&state_label);
    status_card.append(&detail_label);
    content.append(&status_card);

    // ---- stream switch ----
    let stream_card = gtk::Box::new(gtk::Orientation::Vertical, 12);
    stream_card.add_css_class("card");

    let switch_row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let switch_title = gtk::Label::new(Some("Stream to phone"));
    switch_title.add_css_class("heading");
    switch_title.set_hexpand(true);
    switch_title.set_xalign(0.0);
    let stream_switch = gtk::Switch::new();
    stream_switch.set_valign(gtk::Align::Center);
    switch_row.append(&switch_title);
    switch_row.append(&stream_switch);
    stream_card.append(&switch_row);

    let updating_switch = Rc::new(Cell::new(false));
    {
        let handle = handle.clone();
        let updating = updating_switch.clone();
        stream_switch.connect_state_set(move |_, want| {
            if !updating.get() {
                let cmd = if want { Command::Start } else { Command::Stop };
                handle.send(cmd);
            }
            glib::Propagation::Proceed
        });
    }

    // Output mode
    let mode_row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let mode_label = gtk::Label::new(Some("Output"));
    mode_label.add_css_class("dim-label");
    mode_label.set_hexpand(true);
    mode_label.set_xalign(0.0);
    let mode_dd = gtk::DropDown::from_strings(&[
        OutputMode::Both.label(),
        OutputMode::PhoneOnly.label(),
    ]);
    mode_row.append(&mode_label);
    mode_row.append(&mode_dd);
    stream_card.append(&mode_row);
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

    // Channels
    let ch_row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let ch_label = gtk::Label::new(Some("Channels"));
    ch_label.add_css_class("dim-label");
    ch_label.set_hexpand(true);
    ch_label.set_xalign(0.0);
    let channels_dd = gtk::DropDown::from_strings(&[Channels::Mono.label(), Channels::Stereo.label()]);
    ch_row.append(&ch_label);
    ch_row.append(&channels_dd);
    stream_card.append(&ch_row);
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

    content.append(&stream_card);

    // ---- phones card ----
    let phones_card = gtk::Box::new(gtk::Orientation::Vertical, 8);
    phones_card.add_css_class("card");
    let phones_title = gtk::Label::new(Some("Connected phones"));
    phones_title.add_css_class("heading");
    phones_title.set_xalign(0.0);
    let phones_label = gtk::Label::new(Some("No phones connected yet."));
    phones_label.add_css_class("dim-label");
    phones_label.set_xalign(0.0);
    phones_label.set_wrap(true);
    phones_label.set_selectable(true);
    phones_card.append(&phones_title);
    phones_card.append(&phones_label);

    let connect_btn = gtk::Button::with_label("Connect a phone…");
    connect_btn.add_css_class("pill");
    connect_btn.add_css_class("suggested-action");
    connect_btn.set_halign(gtk::Align::Start);
    {
        let window = window.clone();
        let shared = shared.clone();
        let handle = handle.clone();
        connect_btn.connect_clicked(move |_| {
            open_connect_dialog(&window, &shared, &handle);
        });
    }
    phones_card.append(&connect_btn);
    content.append(&phones_card);

    // ---- error ----
    let error_label = gtk::Label::new(None);
    error_label.add_css_class("error");
    error_label.set_wrap(true);
    error_label.set_xalign(0.0);
    error_label.set_visible(false);
    content.append(&error_label);

    // ---- footer hint ----
    let note = gtk::Label::new(Some(
        "Open the Connect dialog, scan the QR code with the phone's camera and tap “Tap to start \
         audio”. Keep the tab in the foreground while listening — screen lock may pause audio in \
         some browsers. Closing this window restores your previous audio output.",
    ));
    note.add_css_class("dim-label");
    note.add_css_class("caption");
    note.set_wrap(true);
    note.set_xalign(0.0);
    content.append(&note);

    toolbar.set_content(Some(&content));
    window.set_content(Some(&toolbar));

    // Apply the initial settings to the dropdowns without emitting commands for them.
    mode_dd.set_selected(match settings.mode {
        OutputMode::Both => 0,
        OutputMode::PhoneOnly => 1,
    });
    channels_dd.set_selected(match settings.channels {
        Channels::Mono => 0,
        Channels::Stereo => 1,
    });

    let widgets = Widgets {
        state_label,
        detail_label,
        stream_switch,
        updating_switch,
        mode_dd,
        channels_dd,
        phones_label,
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
        window.connect_close_request(move |_| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            handle.send(Command::Shutdown(tx));
            let _ = rt.block_on(async { tokio::time::timeout(Duration::from_secs(4), rx).await });
            glib::Propagation::Proceed
        });
    }

    window.present();
}

fn apply_snapshot(w: &Widgets, snap: &Snapshot) {
    w.state_label.set_text(&snap.state.label());

    let detail = match &snap.state {
        RunState::Idle => "Not streaming.".to_string(),
        RunState::Starting => "Setting up the virtual output and capture…".to_string(),
        RunState::Stopping => "Restoring your audio output…".to_string(),
        RunState::Streaming => match (snap.mode, snap.previous_sink.as_deref()) {
            (OutputMode::Both, Some(prev)) => {
                format!("Playing on this PC too ({prev}) and on the connected phones.")
            }
            (OutputMode::Both, None) => {
                "Playing on the connected phones (local playback sink unknown).".to_string()
            }
            (OutputMode::PhoneOnly, _) => {
                "Phone only — this PC's speakers are silent while streaming.".to_string()
            }
        },
        RunState::Error(_) => "Streaming stopped because of an error.".to_string(),
    };
    w.detail_label.set_text(&detail);

    let active = matches!(snap.state, RunState::Streaming | RunState::Starting);
    if w.stream_switch.is_active() != active {
        w.updating_switch.set(true);
        w.stream_switch.set_active(active);
        w.updating_switch.set(false);
    }
    w.stream_switch.set_sensitive(!snap.state.is_busy());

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
        let msg = match &snap.url {
            Some(url) => format!("No phones connected yet.\nOpen {url} on your phone."),
            None => "No phones connected yet.".to_string(),
        };
        w.phones_label.set_text(&msg);
    } else {
        let lines: Vec<String> = snap.listeners.iter().map(|l| format!("• {}", l.display())).collect();
        w.phones_label.set_text(&lines.join("\n"));
    }

    match &snap.last_error {
        Some(err) => {
            w.error_label.set_text(err);
            w.error_label.set_visible(true);
        }
        None => {
            w.error_label.set_visible(false);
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
        .content_width(360)
        .content_height(560)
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

    // QR code rendered with cairo on a DrawingArea.
    let qr_data: Option<(usize, Vec<bool>)> = if has_server {
        qrcode::QrCode::new(url.as_bytes()).ok().map(|code| {
            let width = code.width();
            let modules = code.to_colors().iter().map(|c| *c == qrcode::Color::Dark).collect();
            (width, modules)
        })
    } else {
        None
    };

    let qr_area = gtk::DrawingArea::new();
    qr_area.set_content_width(260);
    qr_area.set_content_height(260);
    qr_area.set_size_request(260, 260);
    qr_area.set_halign(gtk::Align::Center);
    qr_area.set_draw_func(move |_, cr, w_px, h_px| {
        let w_px = w_px as f64;
        let h_px = h_px as f64;
        cr.set_source_rgb(1.0, 1.0, 1.0);
        if cr.paint().is_err() {
            return;
        }
        let Some((width, modules)) = qr_data.as_ref() else {
            return;
        };
        let n = *width as f64;
        let side = (w_px.min(h_px) * 0.94).floor();
        let cell = side / n;
        let ox = ((w_px - side) / 2.0).floor();
        let oy = ((h_px - side) / 2.0).floor();
        cr.set_source_rgb(0.05, 0.05, 0.07);
        for y in 0..*width {
            for x in 0..*width {
                if modules[y * width + x] {
                    cr.rectangle(ox + x as f64 * cell, oy + y as f64 * cell, cell + 0.3, cell + 0.3);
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
        copy_btn.set_halign(gtk::Align::Center);
        {
            let parent = parent.clone();
            let url = url.clone();
            copy_btn.connect_clicked(move |_| {
                parent.clipboard().set_text(&url);
            });
        }
        body.append(&copy_btn);
    }

    // Port setting (applies immediately; listeners reconnect).
    let port_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    port_row.set_halign(gtk::Align::Center);
    let port_label = gtk::Label::new(Some("Server port"));
    port_label.add_css_class("dim-label");
    let port_entry = gtk::Entry::new();
    port_entry.set_width_chars(6);
    port_entry.set_max_length(5);
    port_entry.set_text(&port.to_string());
    let apply_btn = gtk::Button::with_label("Apply");
    port_row.append(&port_label);
    port_row.append(&port_entry);
    port_row.append(&apply_btn);
    body.append(&port_row);
    {
        let handle = handle.clone();
        let port_entry = port_entry.clone();
        apply_btn.connect_clicked(move |_| {
            match port_entry.text().trim().parse::<u16>() {
                Ok(p) if p >= 1024 => {
                    port_entry.remove_css_class("error");
                    handle.send(Command::SetPort(p));
                }
                _ => {
                    port_entry.add_css_class("error");
                }
            }
        });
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

    dialog.set_child(Some(&body));
    dialog.present(Some(parent));
}
