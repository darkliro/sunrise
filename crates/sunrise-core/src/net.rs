//! Network address helpers shared by the server, relay and simulation: CIDR parsing and
//! matching, IPv4-mapped IPv6 unmapping and per-address limit keys.
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

/// A PROXY protocol mode accepted in `server.toml` and on the command line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProxyProtocol {
    #[default]
    #[serde(rename = "off")]
    Off,
    #[serde(rename = "v1")]
    V1,
    #[serde(rename = "v2")]
    V2,
    #[serde(rename = "v1_v2")]
    V1V2,
}

impl ProxyProtocol {
    pub fn parse(text: &str) -> Result<Self, String> {
        match text.trim() {
            "off" => Ok(Self::Off),
            "v1" => Ok(Self::V1),
            "v2" => Ok(Self::V2),
            "v1_v2" => Ok(Self::V1V2),
            other => Err(format!(
                "{other:?} is not a proxy protocol: use off, v1, v2 or v1_v2"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::V1 => "v1",
            Self::V2 => "v2",
            Self::V1V2 => "v1_v2",
        }
    }

    pub fn is_enabled(self) -> bool {
        self != Self::Off
    }
}

impl fmt::Display for ProxyProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An address or CIDR range: `10.1.2.3`, `10.0.0.0/8`, `fd00::/8`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct IpNet {
    address: IpAddr,
    prefix: u8,
}

impl IpNet {
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let (address, prefix) = match text.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (text, None),
        };
        if address.contains('%') {
            return Err(format!("{text:?}: zone IDs are not allowed"));
        }
        let address: IpAddr = address
            .parse()
            .map_err(|_| format!("{text:?} is not an address or a range"))?;
        let bits = if address.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            None => bits,
            Some(p) => p
                .parse::<u8>()
                .ok()
                .filter(|p| *p <= bits)
                .ok_or_else(|| format!("{text:?}: the prefix is 0 to {bits}"))?,
        };
        let (address, prefix) = match address {
            IpAddr::V6(v6) if prefix >= 96 => match v6.to_ipv4_mapped() {
                Some(v4) => (IpAddr::V4(v4), prefix - 96),
                None => (IpAddr::V6(v6), prefix),
            },
            other => (other, prefix),
        };
        let address = mask_address(address, prefix);
        Ok(Self { address, prefix })
    }

    /// A comma-separated list; empty entries are skipped, a bad one is an error.
    pub fn parse_list(text: &str) -> Result<Vec<Self>, String> {
        text.split(',')
            .filter(|t| !t.trim().is_empty())
            .map(Self::parse)
            .collect()
    }

    pub fn address(&self) -> IpAddr {
        self.address
    }

    pub fn prefix(&self) -> u8 {
        self.prefix
    }

    /// Whether the range covers every address of its family (`/0`).
    pub fn is_unrestricted(&self) -> bool {
        self.prefix == 0
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = unmap_ip(ip);
        match (self.address, ip) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.prefix))
                    .unwrap_or(0);
                u32::from(net) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.prefix))
                    .unwrap_or(0);
                u128::from(net) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }
}

impl fmt::Display for IpNet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.address, self.prefix)
    }
}

fn mask_address(address: IpAddr, prefix: u8) -> IpAddr {
    match address {
        IpAddr::V4(v4) => {
            let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
            IpAddr::V4(Ipv4Addr::from(u32::from(v4) & mask))
        }
        IpAddr::V6(v6) => {
            let mask = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
            IpAddr::V6(Ipv6Addr::from(u128::from(v6) & mask))
        }
    }
}

/// `::ffff:a.b.c.d` becomes `a.b.c.d`; every other address is returned as is.
pub fn unmap_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

/// Parses an address without zone IDs and unmaps IPv4-mapped IPv6 to IPv4.
pub fn canonical_ip(text: &str) -> Option<IpAddr> {
    if text.contains('%') {
        return None;
    }
    text.parse::<IpAddr>().ok().map(unmap_ip)
}

/// Canonical text of an IP address, or `text` unchanged when it is not a plain address.
pub fn canonical_ip_text(text: &str) -> String {
    canonical_ip(text).map_or_else(|| text.to_owned(), |ip| ip.to_string())
}

/// IPv4 addresses exactly, IPv6 addresses by /64 (one home network).
pub fn address_limit_key(ip: IpAddr) -> IpAddr {
    match unmap_ip(ip) {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
        v4 => v4,
    }
}

/// A server's proxy settings as passed from `sunrise-server` to the game's `--proxy` argument.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxySettings {
    pub proxy_protocol: ProxyProtocol,
    pub trusted_proxies: Vec<IpNet>,
}

impl Default for ProxySettings {
    fn default() -> Self {
        Self {
            proxy_protocol: ProxyProtocol::Off,
            trusted_proxies: Vec::new(),
        }
    }
}

impl ProxySettings {
    pub fn encode_arg(&self) -> String {
        let trusted = self
            .trusted_proxies
            .iter()
            .map(|net| escape_arg_component(&net.to_string()))
            .collect::<Vec<_>>()
            .join("|");
        format!(
            "proxy_protocol={},trusted_proxies={}",
            self.proxy_protocol.as_str(),
            trusted
        )
    }

    pub fn parse_arg(text: &str) -> Result<Self, String> {
        let mut settings = Self::default();
        for pair in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (key, value) = pair
                .split_once('=')
                .ok_or_else(|| format!("{pair:?} is not key=value"))?;
            let key = key.trim();
            match key {
                "proxy_protocol" => {
                    settings.proxy_protocol = ProxyProtocol::parse(value)?;
                }
                "trusted_proxies" => {
                    let value = unescape_arg_component(value)?;
                    settings.trusted_proxies = if value.is_empty() {
                        Vec::new()
                    } else {
                        value
                            .split('|')
                            .map(|entry| {
                                if entry.trim().is_empty() {
                                    return Err("empty trusted proxy entry".to_string());
                                }
                                IpNet::parse(entry)
                            })
                            .collect::<Result<Vec<_>, _>>()?
                    };
                }
                other => return Err(format!("unknown proxy setting {other:?}")),
            }
        }
        Ok(settings)
    }
}

fn escape_arg_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '%' => out.push_str("%25"),
            ',' => out.push_str("%2C"),
            '=' => out.push_str("%3D"),
            '|' => out.push_str("%7C"),
            _ => out.push(ch),
        }
    }
    out
}

fn unescape_arg_component(text: &str) -> Result<String, String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(format!("{text:?}: incomplete percent escape"));
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3])
                .map_err(|_| format!("{text:?}: invalid percent escape"))?;
            let byte = u8::from_str_radix(hex, 16)
                .map_err(|_| format!("{text:?}: invalid percent escape"))?;
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| format!("{text:?}: invalid UTF-8 escape"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn ipv4_mapped_addresses_match_v4_and_unmap() {
        let mapped = ip("::ffff:192.0.2.7");
        assert_eq!(unmap_ip(mapped), ip("192.0.2.7"));
        assert_eq!(unmap_ip(ip("2001:db8::1")), ip("2001:db8::1"));
        let net = IpNet::parse("192.0.2.0/24").unwrap();
        assert!(net.contains(mapped));
        assert!(!net.contains(ip("198.51.100.7")));
        let mapped_net = IpNet::parse("::ffff:192.0.2.7/120").unwrap();
        assert_eq!(mapped_net.to_string(), "192.0.2.0/24");
        assert!(mapped_net.contains(ip("192.0.2.99")));
        assert_eq!(
            unmap_ip(ip("::ffff:0.0.0.0")),
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        );
    }

    #[test]
    fn ipv6_slash_64_limit_key_and_boundary() {
        let net = IpNet::parse("2001:db8:1:2::/64").unwrap();
        assert!(net.contains(ip("2001:db8:1:2::1")));
        assert!(net.contains(ip("2001:db8:1:2:ffff:ffff:ffff:ffff")));
        assert!(!net.contains(ip("2001:db8:1:3::0")));
        assert_eq!(
            address_limit_key(ip("2001:db8:1:2:abcd::1")),
            ip("2001:db8:1:2::")
        );
        assert_eq!(
            address_limit_key(ip("::ffff:203.0.113.9")),
            ip("203.0.113.9")
        );
        assert_eq!(address_limit_key(ip("203.0.113.9")), ip("203.0.113.9"));
    }

    #[test]
    fn canonical_ipv6_forms_and_zone_ids() {
        let a = IpNet::parse("2001:0DB8:0000:0000:0000:0000:0000:0000/48").unwrap();
        let b = IpNet::parse("2001:db8::/48").unwrap();
        assert_eq!(a, b);
        assert_eq!(a.address(), ip("2001:db8::"));
        assert!(a.contains(ip("2001:db8:0:ffff::1")));
        assert!(!a.contains(ip("2001:db8:1::1")));
        assert!(IpNet::parse("fe80::1%eth0/64").is_err());
        assert!(IpNet::parse("fe80::1%1").is_err());
    }

    #[test]
    fn invalid_cidrs_and_unrestricted_ranges() {
        for bad in [
            "10.0.0.0/33",
            "::/129",
            "nope",
            "10.0.0.1/x",
            "10.0.0.0/",
            "",
        ] {
            assert!(IpNet::parse(bad).is_err(), "{bad}");
        }
        assert!(IpNet::parse("0.0.0.0/0").unwrap().is_unrestricted());
        assert!(IpNet::parse("::/0").unwrap().is_unrestricted());
        assert!(IpNet::parse("::ffff:0.0.0.0/96").unwrap().is_unrestricted());
        assert!(!IpNet::parse("10.0.0.0/8").unwrap().is_unrestricted());
    }

    #[test]
    fn proxy_arg_round_trips_values_with_separators() {
        let settings = ProxySettings {
            proxy_protocol: ProxyProtocol::V1V2,
            trusted_proxies: vec![
                IpNet::parse("10.0.0.0/8").unwrap(),
                IpNet::parse("fd00::/8").unwrap(),
            ],
        };
        let encoded = settings.encode_arg();
        assert_eq!(ProxySettings::parse_arg(&encoded).unwrap(), settings);
        assert!(ProxySettings::parse_arg("nope").is_err());
        assert!(ProxySettings::parse_arg("proxy_protocol=v3").is_err());
        assert!(ProxySettings::parse_arg("trusted_proxies=10.0.0.0/99").is_err());
    }
}
