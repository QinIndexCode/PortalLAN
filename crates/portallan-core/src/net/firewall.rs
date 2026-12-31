use std::path::Path;

/// Builds the explicit Windows Defender Firewall command (PowerShell-safe `;` separator)
/// scoped to the executable path and Private/Domain profiles.
pub fn windows_firewall_allow_command(exe_path: &Path, tcp_port: u16, udp_port: u16) -> String {
    let raw = exe_path.to_string_lossy();
    let exe_clean: String = raw
        .chars()
        .filter(|c| !matches!(c, '\0' | '\r' | '\n' | '"'))
        .collect();
    let exe_ps = exe_clean.replace('\'', "''");
    let tcp_ports = if tcp_port == portallan_proto::DEFAULT_TCP_PORT {
        format!(
            "{}-{}",
            portallan_proto::TCP_PORT_FALLBACK_RANGE.start(),
            portallan_proto::TCP_PORT_FALLBACK_RANGE.end()
        )
    } else {
        tcp_port.to_string()
    };
    format!(
        "netsh advfirewall firewall add rule name=\"PortalLAN TCP\" dir=in action=allow 'program={exe_ps}' protocol=TCP localport={tcp_ports} profile=private,domain; netsh advfirewall firewall add rule name=\"PortalLAN UDP\" dir=in action=allow 'program={exe_ps}' protocol=UDP localport={udp_port} profile=private,domain"
    )
}

/// Diagnostic checklist emitted when discovery/direct connect times out.
pub fn network_diagnostic_hints(tcp_port: u16) -> Vec<&'static str> {
    let _ = tcp_port;
    vec![
        "Confirm both devices are on the same LAN/Wi-Fi subnet.",
        "If on company/campus/hotel Wi-Fi, AP isolation may block UDP discovery — try manual IP:Port direct connect.",
        "Check Windows Defender Firewall allows PortalLAN inbound TCP/UDP (especially if Wi-Fi is marked Public).",
        "If a TUN proxy (Clash/Mihomo/VPN) is running, enable LAN bypass or bind to the physical Wi-Fi/Ethernet adapter.",
    ]
}
