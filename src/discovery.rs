//! LAN address detection and QR helpers.

use std::net::{IpAddr, UdpSocket};

/// Best-effort LAN IPv4 address: open a UDP socket "connected" to a routable target and read the
/// local address the kernel picked. No packets are sent for UDP connect.
pub fn lan_ip() -> Option<IpAddr> {
    for target in ["192.168.0.1:80", "10.255.255.255:1", "8.8.8.8:80"] {
        let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else { continue };
        if sock.connect(target).is_ok() {
            if let Ok(addr) = sock.local_addr() {
                let ip = addr.ip();
                if !ip.is_unspecified() && !ip.is_loopback() {
                    return Some(ip);
                }
            }
        }
    }
    None
}

/// Terminal-friendly QR code (light modules on a dark background, as most terminals are dark).
pub fn qr_ascii(text: &str) -> String {
    use qrcode::QrCode;
    use qrcode::render::unicode::Dense1x2;
    match QrCode::new(text.as_bytes()) {
        Ok(code) => code
            .render::<Dense1x2>()
            .quiet_zone(true)
            .dark_color(Dense1x2::Light)
            .light_color(Dense1x2::Dark)
            .build(),
        Err(_) => String::new(),
    }
}
