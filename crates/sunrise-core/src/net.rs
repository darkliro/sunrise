//! Network address helpers shared by the server, relay and simulation: CIDR parsing and
//! matching, IPv4-mapped IPv6 unmapping, per-address limit keys, and forwarding secret files.
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    fs::File,
    io::Read,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::{Path, PathBuf},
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

/// The largest forwarding secret file accepted, in bytes.
pub const MAX_FORWARDING_SECRET_BYTES: u64 = 4096;

/// A forwarding secret's bytes, never printed in Debug or errors.
#[derive(Clone)]
pub struct ForwardingSecret {
    bytes: Vec<u8>,
}

impl ForwardingSecret {
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

impl fmt::Debug for ForwardingSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ForwardingSecret(<redacted>)")
    }
}

impl PartialEq for ForwardingSecret {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
    }
}

impl Eq for ForwardingSecret {}

/// Reads a Velocity forwarding secret after validating it is a canonical regular file of at
/// most 4096 bytes, owned with mode 0600 on Unix, not a symlink or hardlink, and nonempty
/// after trailing CR/LF bytes are trimmed. Errors name only the path, never the contents.
pub fn read_forwarding_secret(path: &Path) -> Result<ForwardingSecret, String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("{}: must not be a symlink", path.display()));
    }
    if !meta.file_type().is_file() {
        return Err(format!("{}: must be a regular file", path.display()));
    }
    let canonical = std::fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let meta = std::fs::metadata(&canonical).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: must be a regular file", path.display()));
    }
    if meta.len() > MAX_FORWARDING_SECRET_BYTES {
        return Err(format!(
            "{}: forwarding secret is larger than {MAX_FORWARDING_SECRET_BYTES} bytes",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() > 1 {
            return Err(format!("{}: must not be a hard link", path.display()));
        }
        if meta.mode() & 0o777 != 0o600 {
            return Err(format!(
                "{}: must have mode 0600 (readable and writable by its owner only)",
                path.display()
            ));
        }
    }
    let file = File::open(&canonical).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_FORWARDING_SECRET_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.len() as u64 > MAX_FORWARDING_SECRET_BYTES {
        return Err(format!(
            "{}: forwarding secret is larger than {MAX_FORWARDING_SECRET_BYTES} bytes",
            path.display()
        ));
    }
    while matches!(bytes.last(), Some(b'\n' | b'\r')) {
        bytes.pop();
    }
    if bytes.is_empty() {
        return Err(format!("{}: forwarding secret is empty", path.display()));
    }
    Ok(ForwardingSecret { bytes })
}

/// Why a server's `[transfer]` section cannot safely accept proxy hand-overs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferGateError {
    VelocityForwardingOff,
    ForwardingSecretInvalid,
    TrustedProxiesEmpty,
    OnlineModeOn,
}

impl fmt::Display for TransferGateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::VelocityForwardingOff => "proxy.velocity_forwarding must be true",
            Self::ForwardingSecretInvalid => {
                "proxy.forwarding_secret_file must hold a valid non-empty secret"
            }
            Self::TrustedProxiesEmpty => "proxy.trusted_proxies must list at least one CIDR",
            Self::OnlineModeOn => "server.online_mode must be false",
        })
    }
}

/// `[transfer]` needs the proxy as the only way in: Velocity forwarding with a validated secret,
/// a non-empty trusted proxy list, offline mode and the fail-closed forwarding login path.
pub fn check_transfer_gate(
    velocity_forwarding: bool,
    secret_valid: bool,
    trusted_proxies: usize,
    online_mode: bool,
) -> Result<(), TransferGateError> {
    if !velocity_forwarding {
        return Err(TransferGateError::VelocityForwardingOff);
    }
    if !secret_valid {
        return Err(TransferGateError::ForwardingSecretInvalid);
    }
    if trusted_proxies == 0 {
        return Err(TransferGateError::TrustedProxiesEmpty);
    }
    if online_mode {
        return Err(TransferGateError::OnlineModeOn);
    }
    Ok(())
}

/// Validates a `/transfer` destination: a hostname, IPv4 literal or bracketed IPv6 literal,
/// and a port from 1 to 65535. Control characters, whitespace and URL/authority punctuation
/// are refused so the host and port stay unambiguous in packets and logs.
pub fn validate_transfer_destination(host: &str, port: i32) -> Result<(), String> {
    if !(1..=65535).contains(&port) {
        return Err(format!("port {port} must be from 1 to 65535"));
    }
    if host.is_empty() {
        return Err("host must not be empty".into());
    }
    if host.len() > 253 {
        return Err("host is longer than 253 bytes".into());
    }
    if host.chars().any(char::is_control) {
        return Err("host must not contain control characters".into());
    }
    if host.chars().any(char::is_whitespace) {
        return Err("host must not contain whitespace".into());
    }
    if !host.is_ascii() {
        return Err("host must be ASCII".into());
    }
    if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        inner
            .parse::<Ipv6Addr>()
            .map_err(|_| "host is not a valid IPv6 address".to_string())?;
        return Ok(());
    }
    if host.contains(':') {
        return Err("host must not contain ':' (use a hostname, IPv4, or [IPv6])".into());
    }
    if host.parse::<Ipv4Addr>().is_ok() {
        return Ok(());
    }
    let name = host.strip_suffix('.').unwrap_or(host);
    if name.is_empty() {
        return Err("host must not be empty".into());
    }
    for label in name.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err("host has an empty or overlong label".into());
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err("host label must not start or end with '-'".into());
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("host contains characters outside hostname syntax".into());
        }
    }
    Ok(())
}

/// A server's proxy settings as passed from `sunrise-server` to the game's `--proxy` argument.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxySettings {
    pub proxy_protocol: ProxyProtocol,
    pub trusted_proxies: Vec<IpNet>,
    pub velocity_forwarding: bool,
    pub forwarding_secret_file: PathBuf,
}

impl Default for ProxySettings {
    fn default() -> Self {
        Self {
            proxy_protocol: ProxyProtocol::Off,
            trusted_proxies: Vec::new(),
            velocity_forwarding: false,
            forwarding_secret_file: PathBuf::from("forwarding.secret"),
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
            "proxy_protocol={},trusted_proxies={},velocity_forwarding={},forwarding_secret_file={}",
            self.proxy_protocol.as_str(),
            trusted,
            self.velocity_forwarding,
            escape_arg_component(&self.forwarding_secret_file.to_string_lossy())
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
                "velocity_forwarding" => {
                    settings.velocity_forwarding = match value.trim() {
                        "true" => true,
                        "false" => false,
                        other => {
                            return Err(format!(
                                "velocity_forwarding is {other:?}: use true or false"
                            ));
                        }
                    };
                }
                "forwarding_secret_file" => {
                    settings.forwarding_secret_file = PathBuf::from(unescape_arg_component(value)?);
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
            velocity_forwarding: true,
            forwarding_secret_file: PathBuf::from("dir with,comma/forwarding=secret.txt"),
        };
        let encoded = settings.encode_arg();
        assert_eq!(ProxySettings::parse_arg(&encoded).unwrap(), settings);
        assert!(ProxySettings::parse_arg("nope").is_err());
        assert!(ProxySettings::parse_arg("proxy_protocol=v3").is_err());
        assert!(ProxySettings::parse_arg("trusted_proxies=10.0.0.0/99").is_err());
    }

    #[test]
    fn debug_never_prints_the_secret() {
        let secret = ForwardingSecret {
            bytes: b"super-secret-value".to_vec(),
        };
        assert_eq!(format!("{secret:?}"), "ForwardingSecret(<redacted>)");
    }

    #[cfg(unix)]
    #[test]
    fn forwarding_secret_requires_0600_regular_file_without_links_and_bounded_size() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = std::env::temp_dir().join(format!(
            "sunrise-net-secret-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("forwarding.secret");
        let chmod = |mode: u32| {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        assert!(read_forwarding_secret(&path).is_err());

        std::fs::write(&path, b"secret-value\r\n").unwrap();
        chmod(0o600);
        let secret = read_forwarding_secret(&path).unwrap();
        assert_eq!(secret.as_bytes(), b"secret-value");
        assert!(!format!("{secret:?}").contains("secret-value"));

        let hard = dir.join("hardlink.secret");
        std::fs::hard_link(&path, &hard).unwrap();
        let err = read_forwarding_secret(&path).unwrap_err();
        assert!(err.contains("hard link"), "{err}");
        std::fs::remove_file(&hard).unwrap();

        chmod(0o644);
        let err = read_forwarding_secret(&path).unwrap_err();
        assert!(err.contains("0600"), "{err}");
        assert!(!err.contains("secret-value"), "{err}");
        chmod(0o600);

        std::fs::write(&path, b"\r\n\n").unwrap();
        chmod(0o600);
        assert!(read_forwarding_secret(&path).unwrap_err().contains("empty"));

        std::fs::write(&path, vec![b'x'; MAX_FORWARDING_SECRET_BYTES as usize + 1]).unwrap();
        chmod(0o600);
        assert!(
            read_forwarding_secret(&path)
                .unwrap_err()
                .contains("larger than 4096 bytes")
        );

        std::fs::write(&path, vec![b'y'; MAX_FORWARDING_SECRET_BYTES as usize]).unwrap();
        chmod(0o600);
        let full = read_forwarding_secret(&path).unwrap();
        assert_eq!(full.as_bytes().len(), MAX_FORWARDING_SECRET_BYTES as usize);

        let link = dir.join("link.secret");
        symlink(&path, &link).unwrap();
        let err = read_forwarding_secret(&link).unwrap_err();
        assert!(err.contains("symlink"), "{err}");

        let subdir = dir.join("folder");
        std::fs::create_dir(&subdir).unwrap();
        assert!(
            read_forwarding_secret(&subdir)
                .unwrap_err()
                .contains("regular file")
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn transfer_gate_requires_every_condition_and_names_the_missing_one() {
        assert_eq!(check_transfer_gate(true, true, 1, false), Ok(()));
        for (velocity, secret, trusted, online, expected) in [
            (false, true, 1, false, "velocity_forwarding"),
            (true, false, 1, false, "forwarding_secret_file"),
            (true, true, 0, false, "trusted_proxies"),
            (true, true, 1, true, "online_mode"),
        ] {
            let error = check_transfer_gate(velocity, secret, trusted, online).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }
}
