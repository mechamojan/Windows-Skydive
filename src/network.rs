use anyhow::{Context, Result, bail};
use std::{ffi::CStr, net::Ipv4Addr, ptr};
use windows_sys::Win32::{
    Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA},
    NetworkManagement::{IpHelper::*, Ndis::IfOperStatusUp},
    Networking::WinSock::{AF_INET, IpDadStatePreferred, SOCKADDR_IN},
};

#[derive(serde::Serialize)]
pub struct Adapter {
    pub id: String,
    pub name: String,
    pub ip: Ipv4Addr,
    pub tailscale: bool,
}

pub fn adapters() -> Result<Vec<Adapter>> {
    let mut size = 15 * 1024;
    let mut buffer: Vec<std::mem::MaybeUninit<IP_ADAPTER_ADDRESSES_LH>> = Vec::new();
    loop {
        // Keep the Windows linked list aligned and alive until all fields are copied.
        buffer.resize_with(
            (size as usize).div_ceil(size_of::<IP_ADAPTER_ADDRESSES_LH>()),
            std::mem::MaybeUninit::uninit,
        );
        let status = unsafe {
            GetAdaptersAddresses(
                AF_INET.into(),
                GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER,
                ptr::null(),
                buffer.as_mut_ptr().cast(),
                &mut size,
            )
        };
        match status {
            0 => break,
            ERROR_NO_DATA => return Ok(vec![]),
            ERROR_BUFFER_OVERFLOW => continue,
            _ => bail!("Network adapter lookup failed (Windows error {status})."),
        }
    }
    let mut result = Vec::new();
    // Windows returns pointers into buffer and NUL-terminated adapter names.
    unsafe {
        let mut next = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        while let Some(adapter) = next.as_ref() {
            next = adapter.Next;
            if adapter.OperStatus != IfOperStatusUp {
                continue;
            }
            let mut unicast = adapter.FirstUnicastAddress;
            while let Some(addr) = unicast.as_ref() {
                unicast = addr.Next;
                if addr.DadState != IpDadStatePreferred {
                    continue;
                }
                let socket = &*addr.Address.lpSockaddr.cast::<SOCKADDR_IN>();
                let ip = Ipv4Addr::from(socket.sin_addr.S_un.S_addr.to_ne_bytes());
                if ip.is_loopback() || ip.is_unspecified() {
                    continue;
                }
                let id = CStr::from_ptr(adapter.AdapterName.cast())
                    .to_string_lossy()
                    .into_owned();
                let name = wide_string(adapter.FriendlyName);
                let tailscale = matches!(ip.octets(), [100, 64..=127, _, _])
                    && wide_string(adapter.Description).starts_with("Tailscale Tunnel");
                result.push(Adapter {
                    id,
                    name,
                    ip,
                    tailscale,
                });
                break;
            }
        }
    }
    Ok(result)
}

unsafe fn wide_string(start: *const u16) -> String {
    unsafe {
        let mut len = 0;
        while *start.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(start, len))
    }
}

pub fn validate_custom(host: &str) -> Result<()> {
    if host.parse::<Ipv4Addr>().is_ok() {
        return Ok(());
    }
    if host.len() > 253
        || host.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        || host.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        bail!("Enter an IPv4 address or hostname without a protocol or port.");
    }
    Ok(())
}

pub fn address(network: &str) -> Result<Ipv4Addr> {
    if network == "local" {
        return Ok(Ipv4Addr::LOCALHOST);
    }
    if let Some(host) = network.strip_prefix("custom:") {
        validate_custom(host)?;
        if let Ok(ip) = host.parse::<Ipv4Addr>() {
            return Ok(ip);
        }
        if host.eq_ignore_ascii_case("localhost") {
            return Ok(Ipv4Addr::LOCALHOST);
        }
        let active = adapters()?;
        return std::net::ToSocketAddrs::to_socket_addrs(&(host, 0))
            .context("Custom hostname lookup failed.")?
            .find_map(|addr| match addr.ip() {
                std::net::IpAddr::V4(ip)
                    if ip.is_loopback() || active.iter().any(|a| a.ip == ip) =>
                {
                    Some(ip)
                }
                _ => None,
            })
            .context("Custom hostname must resolve to a local IPv4 address.");
    }
    resolve(network, &adapters()?)
}

pub async fn magic_dns_names(ip: Ipv4Addr) -> Vec<String> {
    // Loopback is the Tailscale Serve setup: Skydive binds 127.0.0.1 and
    // Serve forwards tailnet HTTPS requests with this PC's MagicDNS name
    // as Host, so discover that name even though the bind IP is local.
    if !ip.is_loopback() && !matches!(ip.octets(), [100, 64..=127, _, _]) {
        return vec![];
    }
    let mut command = tokio::process::Command::new("tailscale.exe");
    command
        .args(["status", "--json"])
        .creation_flags(super::HIDDEN)
        .kill_on_drop(true);
    match tokio::time::timeout(std::time::Duration::from_secs(5), command.output()).await {
        Ok(Ok(output)) if output.status.success() => names_from_status((!ip.is_loopback()).then_some(ip), &output.stdout),
        _ => vec![],
    }
}

fn names_from_status(ip: Option<Ipv4Addr>, output: &[u8]) -> Vec<String> {
    let Ok(status) = serde_json::from_slice::<serde_json::Value>(output) else {
        return vec![];
    };
    let own = &status["Self"];
    let matches_ip = ip.is_none_or(|ip| {
        own["TailscaleIPs"].as_array().is_some_and(|ips| {
            ips.iter()
                .any(|v| v.as_str().and_then(|s| s.parse().ok()) == Some(ip))
        })
    });
    let name = own["DNSName"]
        .as_str()
        .unwrap_or_default()
        .trim_end_matches('.');
    if !matches_ip || validate_custom(name).is_err() {
        return vec![];
    }
    match name.split_once('.') {
        Some((short, _)) if name.parse::<Ipv4Addr>().is_err() => vec![short.into(), name.into()],
        _ => vec![],
    }
}

fn resolve(network: &str, adapters: &[Adapter]) -> Result<Ipv4Addr> {
    adapters
        .iter()
        .find(|a| {
            if network == "tailscale" {
                a.tailscale
            } else {
                a.id == network
            }
        })
        .map(|a| a.ip)
        .context("Network adapter unavailable. Reconnect it or choose another adapter in Settings.")
}

#[test]
fn custom_addresses() {
    for host in ["localhost", "127.0.0.1", "0.0.0.0", "192.168.1.20"] {
        let ip = address(&format!("custom:{host}")).unwrap();
        assert_eq!(
            ip.to_string(),
            if host == "localhost" {
                "127.0.0.1"
            } else {
                host
            }
        );
    }
    for host in ["", "http://pc", "pc:8766", "999.1.1.1", "::1"] {
        assert!(validate_custom(host).is_err());
    }
    assert!(validate_custom("office-pc.lan").is_ok());
}

#[test]
fn resolves_saved_adapter_after_dhcp_change() {
    let mut adapters = [Adapter {
        id: "a".into(),
        name: "Wi-Fi".into(),
        ip: Ipv4Addr::new(192, 168, 1, 5),
        tailscale: false,
    }];
    assert_eq!(resolve("a", &adapters).unwrap(), adapters[0].ip);
    adapters[0].ip = Ipv4Addr::new(192, 168, 1, 6);
    assert_eq!(resolve("a", &adapters).unwrap(), adapters[0].ip);
    assert!(resolve("missing", &adapters).is_err());
    assert!(resolve("tailscale", &adapters).is_err());
    adapters[0].tailscale = true;
    assert_eq!(resolve("tailscale", &adapters).unwrap(), adapters[0].ip);
}

#[test]
fn discovers_magic_dns_names_for_own_ipv4() {
    let ip = Ipv4Addr::new(100, 64, 0, 1);
    let status = |name: &str| {
        serde_json::to_vec(&serde_json::json!({
            "Self": {
                "HostName": "old-windows-name",
                "DNSName": name,
                "TailscaleIPs": ["fd7a:115c:a1e0::1", "100.64.0.1"]
            }
        }))
        .unwrap()
    };
    assert_eq!(
        names_from_status(Some(ip), &status("renamed-pc.example.ts.net.")),
        ["renamed-pc", "renamed-pc.example.ts.net"]
    );
    assert_eq!(
        names_from_status(Some(ip), &status("renamed-pc.example.ts.net")),
        ["renamed-pc", "renamed-pc.example.ts.net"]
    );
    assert!(
        names_from_status(
            Some(Ipv4Addr::new(100, 64, 0, 2)),
            &status("renamed-pc.example.ts.net.")
        )
        .is_empty()
    );
    for name in ["", "bad host.example.ts.net.", "100.64.0.1"] {
        assert!(names_from_status(Some(ip), &status(name)).is_empty());
    }
    assert!(names_from_status(Some(ip), b"{}").is_empty());
    assert!(names_from_status(Some(ip), b"invalid json").is_empty());
    // Loopback (Tailscale Serve) discovery skips the bind-IP match.
    assert_eq!(
        names_from_status(None, &status("renamed-pc.example.ts.net.")),
        ["renamed-pc", "renamed-pc.example.ts.net"]
    );
}
