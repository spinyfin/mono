//! Tailscale confinement is checked before binding and before TLS handshakes.

use anyhow::{Context, Result, ensure};
use boss_client_auth::{ListenSpec, is_tailscale_ip};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

const TAILSCALE_RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

pub fn allowed_ip(ip: IpAddr, fixture: bool) -> bool {
    is_tailscale_ip(ip) || (fixture && ip.is_loopback())
}

pub async fn resolve(spec: ListenSpec, fixture: bool) -> Result<SocketAddr> {
    let address = match spec {
        ListenSpec::Addr(address) => address,
        ListenSpec::TailscalePort(port) => {
            let output = tokio::time::timeout(
                TAILSCALE_RESOLVE_TIMEOUT,
                tokio::process::Command::new("tailscale")
                    .args(["ip", "-4"])
                    .kill_on_drop(true)
                    .output(),
            )
            .await
            .context("timed out resolving Tailscale IPv4 address")?
            .context("resolve Tailscale IPv4 address")?;
            ensure!(output.status.success(), "tailscale ip -4 failed: {}", output.status);
            let ip = std::str::from_utf8(&output.stdout)?.trim().parse::<IpAddr>()?;
            SocketAddr::new(ip, port)
        }
    };
    ensure!(
        allowed_ip(address.ip(), fixture),
        "client API bind IP is outside Tailscale ranges"
    );
    Ok(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_and_bind_addresses_use_the_same_boundary() {
        for address in ["100.64.0.0", "100.127.255.255", "fd7a:115c:a1e0::1"] {
            assert!(allowed_ip(address.parse().unwrap(), false));
        }
        for address in [
            "0.0.0.0",
            "::",
            "192.168.1.1",
            "100.63.255.255",
            "100.128.0.0",
            "fd7a:115c:a1e1::1",
            "::ffff:100.64.0.1",
        ] {
            assert!(!allowed_ip(address.parse().unwrap(), false));
            assert!(!allowed_ip(address.parse().unwrap(), true));
        }
        for address in ["127.0.0.1", "::1"] {
            assert!(!allowed_ip(address.parse().unwrap(), false));
            assert!(allowed_ip(address.parse().unwrap(), true));
        }
    }
}
