//! Shared validation for client API listener addresses.

use anyhow::{Context, Result, bail};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// True when `ip` lies in Tailscale's IPv4 CGNAT prefix (`100.64.0.0/10`).
pub fn is_tailscale_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 100 && (octets[1] & 0b1100_0000) == 0b0100_0000
}

/// True when `ip` lies in Tailscale's IPv6 ULA prefix (`fd7a:115c:a1e0::/48`).
pub fn is_tailscale_ipv6(ip: Ipv6Addr) -> bool {
    let segments = ip.segments();
    segments[0] == 0xfd7a && segments[1] == 0x115c && segments[2] == 0xa1e0
}

/// True when `ip` falls inside either Tailscale prefix.
pub fn is_tailscale_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_tailscale_ipv4(v4),
        IpAddr::V6(v6) => is_tailscale_ipv6(v6),
    }
}

/// Parsed listen target for the client API network listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenSpec {
    /// Auto-resolve the host's active Tailscale IPv4 address on the given port.
    TailscalePort(u16),
    /// Explicit socket address (verified to be Tailscale, or loopback in isolated fixtures).
    Addr(SocketAddr),
}

impl ListenSpec {
    /// Parse a `client_api.listen` / `BOSS_CLIENT_LISTEN` value.
    pub fn parse(raw: &str, allow_loopback: bool) -> Result<Self> {
        let trimmed = raw;
        if trimmed.is_empty() {
            bail!("client API listen spec must not be empty");
        }
        if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
            bail!("client API listen spec must not contain whitespace or control characters: {raw:?}");
        }
        if let Some(port_str) = trimmed.strip_prefix("tailscale:") {
            if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
                bail!("invalid port in `tailscale:<port>`: {raw:?}");
            }
            let port: u16 = port_str
                .parse()
                .with_context(|| format!("port out of range 1..=65535 in {raw:?}"))?;
            if port == 0 {
                bail!("client API listen port must be in 1..=65535: {raw:?}");
            }
            return Ok(Self::TailscalePort(port));
        }
        let addr: SocketAddr = trimmed.parse().with_context(|| {
            format!("invalid client API listen address {raw:?}; expected `tailscale:<port>` or `<tailscale-ip>:<port>`")
        })?;
        if addr.port() == 0 && !(allow_loopback && addr.ip().is_loopback()) {
            bail!("client API listen port must be in 1..=65535: {raw:?}");
        }
        if !is_tailscale_ip(addr.ip()) && !(allow_loopback && addr.ip().is_loopback()) {
            bail!(
                "client API listen IP {} is outside Tailscale ranges (100.64.0.0/10, fd7a:115c:a1e0::/48)",
                addr.ip()
            );
        }
        Ok(Self::Addr(addr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitespace_and_fixture_policy_are_explicit() {
        for raw in [
            " tailscale:443",
            "tailscale:443 ",
            "\ttailscale:443",
            "100.64.0.1:443\n",
            "",
        ] {
            assert!(ListenSpec::parse(raw, false).is_err(), "{raw:?}");
            assert!(ListenSpec::parse(raw, true).is_err(), "{raw:?}");
        }
        assert!(ListenSpec::parse("127.0.0.1:0", false).is_err());
        assert!(ListenSpec::parse("127.0.0.1:0", true).is_ok());
        assert!(ListenSpec::parse("100.64.0.1:0", true).is_err());
        assert!(ListenSpec::parse("tailscale:443", false).is_ok());
    }
}
