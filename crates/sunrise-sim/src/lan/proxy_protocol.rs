//! Strict HAProxy PROXY protocol v1/v2 header decoding for trusted proxy connections.
use std::{
    fmt,
    io::{self, Read},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};
use sunrise_core::net::ProxyProtocol;

/// The longest v1 header, including its trailing CRLF.
pub const V1_MAX_LEN: usize = 108;
/// The v2 binary signature.
pub const V2_SIGNATURE: [u8; 12] = [
    0x0D, 0x0A, 0x0D, 0x0A, 0x00, 0x0D, 0x0A, 0x51, 0x55, 0x49, 0x54, 0x0A,
];
/// The largest v2 header accepted, including the 16-byte prefix.
pub const V2_MAX_LEN: usize = 4096;
/// How long a trusted proxy connection may take to send its header.
pub const HEADER_TIMEOUT: Duration = Duration::from_secs(5);

/// The longest address block in a v2 header (TCP6).
const V2_TCP4_ADDRESS_LEN: usize = 12;
const V2_TCP6_ADDRESS_LEN: usize = 36;
const V2_TYPE_CRC32C: u8 = 0x03;

const CRC32C_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0x82F6_3B78
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

fn crc32c_with_zeroed(bytes: &[u8], zero_at: usize) -> u32 {
    let mut crc = !0u32;
    for (i, _) in bytes.iter().enumerate() {
        let byte = if (zero_at..zero_at + 4).contains(&i) {
            0
        } else {
            bytes[i]
        };
        crc = CRC32C_TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

/// The decoded PROXY header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyHeader {
    /// A TCP4/TCP6 client and server endpoint.
    Tcp {
        source: SocketAddr,
        destination: SocketAddr,
    },
    /// UNKNOWN / LOCAL / UNSPEC: use the real TCP peer.
    Unknown,
}

impl ProxyHeader {
    /// The source address the connection should be treated as coming from.
    pub fn source(self, peer: SocketAddr) -> SocketAddr {
        match self {
            Self::Tcp { source, .. } => source,
            Self::Unknown => peer,
        }
    }
}

/// Why a PROXY header was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyProtocolError {
    Invalid(&'static str),
    Timeout,
    Io(String),
}

impl fmt::Display for ProxyProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(reason) => f.write_str(reason),
            Self::Timeout => f.write_str("timed out waiting for the PROXY header"),
            Self::Io(error) => f.write_str(error),
        }
    }
}

impl std::error::Error for ProxyProtocolError {}

fn invalid<T>(reason: &'static str) -> Result<T, ProxyProtocolError> {
    Err(ProxyProtocolError::Invalid(reason))
}

/// Decodes a complete v1 header, including its CRLF.
pub fn parse_v1(line: &[u8]) -> Result<ProxyHeader, ProxyProtocolError> {
    if line.len() > V1_MAX_LEN {
        return invalid("PROXY v1 header is longer than 108 bytes");
    }
    if line.len() < 2 || !line.ends_with(b"\r\n") {
        return invalid("PROXY v1 header must end in CRLF");
    }
    let body = &line[..line.len() - 2];
    if body.iter().any(|&b| b == 0 || b == b'\r' || b == b'\n') {
        return invalid("PROXY v1 header contains a control byte");
    }
    if body == b"PROXY UNKNOWN" || body.starts_with(b"PROXY UNKNOWN ") {
        return Ok(ProxyHeader::Unknown);
    }
    let mut parts = body.split(|&b| b == b' ');
    let Some(prefix) = parts.next() else {
        return invalid("empty PROXY v1 header");
    };
    if prefix != b"PROXY" {
        return invalid("PROXY v1 header does not start with PROXY");
    }
    let Some(family) = parts.next() else {
        return invalid("PROXY v1 header has no family");
    };
    let v6 = match family {
        b"TCP4" => false,
        b"TCP6" => true,
        _ => return invalid("PROXY v1 family must be TCP4 or TCP6"),
    };
    let Some(source) = parts.next() else {
        return invalid("PROXY v1 header has no source address");
    };
    let Some(destination) = parts.next() else {
        return invalid("PROXY v1 header has no destination address");
    };
    let Some(sport) = parts.next() else {
        return invalid("PROXY v1 header has no source port");
    };
    let Some(dport) = parts.next() else {
        return invalid("PROXY v1 header has no destination port");
    };
    if parts.next().is_some() {
        return invalid("PROXY v1 header has extra fields");
    }
    let source = parse_v1_ip(source, v6)?;
    let destination = parse_v1_ip(destination, v6)?;
    let sport = parse_v1_port(sport)?;
    let dport = parse_v1_port(dport)?;
    Ok(ProxyHeader::Tcp {
        source: SocketAddr::new(source, sport),
        destination: SocketAddr::new(destination, dport),
    })
}

fn parse_v1_ip(token: &[u8], v6: bool) -> Result<IpAddr, ProxyProtocolError> {
    let text = std::str::from_utf8(token)
        .map_err(|_| ProxyProtocolError::Invalid("PROXY v1 address is not valid text"))?;
    if text.is_empty() || text.contains('%') || text.contains('[') || text.contains(']') {
        return invalid("PROXY v1 address has a zone or brackets");
    }
    if v6 {
        let address: Ipv6Addr = text
            .parse()
            .map_err(|_| ProxyProtocolError::Invalid("invalid PROXY v1 IPv6 address"))?;
        Ok(IpAddr::V6(address))
    } else {
        let mut octets = text.split('.');
        let mut count = 0usize;
        while let Some(octet) = octets.next() {
            count += 1;
            if octet.is_empty()
                || octet.len() > 3
                || !octet.bytes().all(|b| b.is_ascii_digit())
                || (octet.len() > 1 && octet.starts_with('0'))
                || octet.parse::<u16>().map_or(true, |v| v > 255)
            {
                return invalid("invalid PROXY v1 IPv4 address");
            }
        }
        if count != 4 {
            return invalid("invalid PROXY v1 IPv4 address");
        }
        let address: Ipv4Addr = text
            .parse()
            .map_err(|_| ProxyProtocolError::Invalid("invalid PROXY v1 IPv4 address"))?;
        Ok(IpAddr::V4(address))
    }
}

fn parse_v1_port(token: &[u8]) -> Result<u16, ProxyProtocolError> {
    if token.is_empty()
        || !token.iter().all(|b| b.is_ascii_digit())
        || (token.len() > 1 && token[0] == b'0')
    {
        return invalid("invalid PROXY v1 port");
    }
    let text = std::str::from_utf8(token)
        .map_err(|_| ProxyProtocolError::Invalid("invalid PROXY v1 port"))?;
    text.parse::<u16>()
        .map_err(|_| ProxyProtocolError::Invalid("PROXY v1 port is out of range"))
}

/// Decodes a complete v2 header, including signature and payload.
pub fn parse_v2(header: &[u8]) -> Result<ProxyHeader, ProxyProtocolError> {
    if header.len() < 16 {
        return invalid("PROXY v2 header is truncated");
    }
    if header[..12] != V2_SIGNATURE {
        return invalid("invalid PROXY v2 signature");
    }
    let version_command = header[12];
    if version_command >> 4 != 2 {
        return invalid("PROXY v2 version must be 2");
    }
    let command = version_command & 0x0F;
    if command > 1 {
        return invalid("PROXY v2 command must be LOCAL or PROXY");
    }
    let family_protocol = header[13];
    let address_len = match family_protocol {
        0x00 => Some((0usize, false)),
        0x11 => Some((V2_TCP4_ADDRESS_LEN, false)),
        0x21 => Some((V2_TCP6_ADDRESS_LEN, true)),
        _ => None,
    };
    let Some((address_len, v6)) = address_len else {
        return invalid("PROXY v2 family/protocol must be UNSPEC, TCP4 or TCP6");
    };
    let payload_len = usize::from(u16::from_be_bytes([header[14], header[15]]));
    let total = 16usize
        .checked_add(payload_len)
        .ok_or(ProxyProtocolError::Invalid(
            "PROXY v2 header length overflow",
        ))?;
    if total > V2_MAX_LEN {
        return invalid("PROXY v2 header is too long");
    }
    if header.len() != total {
        return invalid("PROXY v2 header length does not match its payload");
    }
    if payload_len < address_len {
        return invalid("PROXY v2 header is shorter than its address block");
    }
    let tlv_start = 16 + address_len;
    let mut at = tlv_start;
    let mut crc_at = None;
    let mut crc_value = 0u32;
    while at < total {
        if at + 3 > total {
            return invalid("PROXY v2 TLV is truncated");
        }
        let kind = header[at];
        let len = usize::from(u16::from_be_bytes([header[at + 1], header[at + 2]]));
        let value_at = at + 3;
        let end = value_at
            .checked_add(len)
            .ok_or(ProxyProtocolError::Invalid("PROXY v2 TLV length overflow"))?;
        if end > total {
            return invalid("PROXY v2 TLV is truncated");
        }
        if kind == V2_TYPE_CRC32C {
            if crc_at.is_some() {
                return invalid("duplicate PROXY v2 CRC32C TLV");
            }
            if len != 4 {
                return invalid("PROXY v2 CRC32C TLV must be four bytes");
            }
            crc_at = Some(value_at);
            crc_value = u32::from_be_bytes([
                header[value_at],
                header[value_at + 1],
                header[value_at + 2],
                header[value_at + 3],
            ]);
        }
        at = end;
    }
    if let Some(at) = crc_at
        && crc32c_with_zeroed(&header[..total], at) != crc_value
    {
        return invalid("PROXY v2 CRC32C does not match");
    }
    if command == 0 || family_protocol == 0x00 {
        return Ok(ProxyHeader::Unknown);
    }
    let source_port =
        u16::from_be_bytes([header[16 + address_len - 4], header[16 + address_len - 3]]);
    let destination_port =
        u16::from_be_bytes([header[16 + address_len - 2], header[16 + address_len - 1]]);
    let (source, destination) = if v6 {
        let source = Ipv6Addr::from(
            <[u8; 16]>::try_from(&header[16..32])
                .map_err(|_| ProxyProtocolError::Invalid("truncated PROXY v2 IPv6 source"))?,
        );
        let destination = Ipv6Addr::from(
            <[u8; 16]>::try_from(&header[32..48])
                .map_err(|_| ProxyProtocolError::Invalid("truncated PROXY v2 IPv6 destination"))?,
        );
        (IpAddr::V6(source), IpAddr::V6(destination))
    } else {
        let source = Ipv4Addr::new(header[16], header[17], header[18], header[19]);
        let destination = Ipv4Addr::new(header[20], header[21], header[22], header[23]);
        (IpAddr::V4(source), IpAddr::V4(destination))
    };
    Ok(ProxyHeader::Tcp {
        source: SocketAddr::new(source, source_port),
        destination: SocketAddr::new(destination, destination_port),
    })
}

fn read_exact<R: Read>(input: &mut R, buffer: &mut [u8]) -> Result<(), ProxyProtocolError> {
    input.read_exact(buffer).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => ProxyProtocolError::Invalid("truncated PROXY header"),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => ProxyProtocolError::Timeout,
        _ => ProxyProtocolError::Io(e.to_string()),
    })
}

/// Reads exactly one PROXY header from `input`, without consuming any following bytes.
pub fn read_header<R: Read>(
    input: &mut R,
    mode: ProxyProtocol,
) -> Result<ProxyHeader, ProxyProtocolError> {
    if !mode.is_enabled() {
        return invalid("PROXY protocol is off");
    }
    let mut first = [0u8; 1];
    read_exact(input, &mut first)?;
    let allow_v1 = matches!(mode, ProxyProtocol::V1 | ProxyProtocol::V1V2);
    let allow_v2 = matches!(mode, ProxyProtocol::V2 | ProxyProtocol::V1V2);
    if first[0] == b'P' && allow_v1 {
        let mut line = Vec::with_capacity(V1_MAX_LEN);
        line.push(b'P');
        loop {
            let mut byte = [0u8; 1];
            read_exact(input, &mut byte)?;
            let byte = byte[0];
            line.push(byte);
            if byte == 0 {
                return invalid("PROXY v1 header contains NUL");
            }
            let len = line.len();
            if byte == b'\n' {
                if len >= 2 && line[len - 2] == b'\r' {
                    break;
                }
                return invalid("PROXY v1 header must end in CRLF");
            }
            if len >= 2 && line[len - 2] == b'\r' {
                return invalid("PROXY v1 header has a bare CR");
            }
            if len >= V1_MAX_LEN {
                return invalid("PROXY v1 header is longer than 108 bytes");
            }
        }
        return parse_v1(&line);
    }
    if first[0] == V2_SIGNATURE[0] && allow_v2 {
        let mut signature = [0u8; 12];
        signature[0] = first[0];
        read_exact(input, &mut signature[1..])?;
        if signature != V2_SIGNATURE {
            return invalid("invalid PROXY v2 signature");
        }
        let mut prefix = [0u8; 4];
        read_exact(input, &mut prefix)?;
        let payload_len = usize::from(u16::from_be_bytes([prefix[2], prefix[3]]));
        let total = 16usize
            .checked_add(payload_len)
            .ok_or(ProxyProtocolError::Invalid(
                "PROXY v2 header length overflow",
            ))?;
        if total > V2_MAX_LEN {
            return invalid("PROXY v2 header is too long");
        }
        let mut header = vec![0u8; total];
        header[..12].copy_from_slice(&signature);
        header[12..16].copy_from_slice(&prefix);
        read_exact(input, &mut header[16..])?;
        return parse_v2(&header);
    }
    invalid("input does not start with an allowed PROXY header")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn build_v2(command: u8, family_protocol: u8, payload: &[u8]) -> Vec<u8> {
        let mut header = Vec::new();
        header.extend_from_slice(&V2_SIGNATURE);
        header.push(0x20 | command);
        header.push(family_protocol);
        header.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        header.extend_from_slice(payload);
        header
    }

    fn tcp4_payload() -> Vec<u8> {
        let mut payload = vec![203, 0, 113, 7, 10, 0, 0, 1];
        payload.extend_from_slice(&51000u16.to_be_bytes());
        payload.extend_from_slice(&7000u16.to_be_bytes());
        payload
    }

    #[test]
    fn v1_tcp4_and_tcp6_decode() {
        let header = parse_v1(b"PROXY TCP4 203.0.113.7 10.0.0.1 51000 7000\r\n").unwrap();
        assert_eq!(
            header,
            ProxyHeader::Tcp {
                source: "203.0.113.7:51000".parse().unwrap(),
                destination: "10.0.0.1:7000".parse().unwrap(),
            }
        );
        let header = parse_v1(b"PROXY TCP6 2001:db8::1 2001:db8::2 51000 7000\r\n").unwrap();
        assert_eq!(
            header,
            ProxyHeader::Tcp {
                source: "[2001:db8::1]:51000".parse().unwrap(),
                destination: "[2001:db8::2]:7000".parse().unwrap(),
            }
        );
        assert_eq!(
            parse_v1(b"PROXY UNKNOWN\r\n").unwrap(),
            ProxyHeader::Unknown
        );
        assert_eq!(
            parse_v1(b"PROXY UNKNOWN tcp4 1.2.3.4 5.6.7.8 1 2\r\n").unwrap(),
            ProxyHeader::Unknown
        );
    }

    #[test]
    fn v1_rejects_malformed_headers() {
        let bad: &[&[u8]] = &[
            b"PROXY TCP4 203.0.113.7 10.0.0.1 51000 7000\n",
            b"PROXY TCP4 203.0.113.7 10.0.0.1 51000 7000\r",
            b"PROXY TCP4 203.0.113.7 10.0.0.1 51000 7000 \r\n",
            b"PROXY  TCP4 203.0.113.7 10.0.0.1 51000 7000\r\n",
            b"proxy TCP4 203.0.113.7 10.0.0.1 51000 7000\r\n",
            b"PROXY TCP4 203.0.113.7 10.0.0.1 51000 7000\r\nX",
            b"PROXY TCP4 203.0.113.7 10.0.0.1 51000 7000\0\r\n",
            b"PROXY TCP4 0203.0.113.7 10.0.0.1 51000 7000\r\n",
            b"PROXY TCP4 203.0.113 10.0.0.1 51000 7000\r\n",
            b"PROXY TCP4 203.0.113.7 10.0.0.1 51000\r\n",
            b"PROXY TCP4 203.0.113.7 10.0.0.1 51000 7000 1\r\n",
            b"PROXY TCP4 [203.0.113.7] 10.0.0.1 51000 7000\r\n",
            b"PROXY TCP6 fe80::1%eth0 2001:db8::2 51000 7000\r\n",
            b"PROXY TCP4 203.0.113.7 2001:db8::2 51000 7000\r\n",
            b"PROXY TCP6 203.0.113.7 2001:db8::2 51000 7000\r\n",
            b"PROXY TCP4 203.0.113.7 10.0.0.1 65536 7000\r\n",
            b"PROXY TCP4 203.0.113.7 10.0.0.1 051000 7000\r\n",
            b"PROXY TCP4 203.0.113.7 10.0.0.1 -1 7000\r\n",
            b"PROXY UDP4 203.0.113.7 10.0.0.1 51000 7000\r\n",
        ];
        for header in bad {
            assert!(parse_v1(header).is_err(), "{header:?}");
        }
        let mut too_long = vec![b' '; 109];
        too_long[..15].copy_from_slice(b"PROXY UNKNOWN\r\n");
        assert!(parse_v1(&too_long[..109]).is_err());
        let mut at_limit = b"PROXY UNKNOWN ".to_vec();
        at_limit.resize(106, b'x');
        at_limit.extend_from_slice(b"\r\n");
        assert_eq!(at_limit.len(), 108);
        assert_eq!(parse_v1(&at_limit).unwrap(), ProxyHeader::Unknown);
        assert!(parse_v1(b"PROXY UNKNOWN ").is_err());
    }

    #[test]
    fn v2_tcp4_tcp6_local_unspec_decode() {
        let header = build_v2(1, 0x11, &tcp4_payload());
        assert_eq!(
            parse_v2(&header).unwrap(),
            ProxyHeader::Tcp {
                source: "203.0.113.7:51000".parse().unwrap(),
                destination: "10.0.0.1:7000".parse().unwrap(),
            }
        );
        let mut tcp6 = Vec::new();
        tcp6.extend_from_slice(&Ipv6Addr::LOCALHOST.octets());
        tcp6.extend_from_slice(&Ipv6Addr::UNSPECIFIED.octets());
        tcp6.extend_from_slice(&12345u16.to_be_bytes());
        tcp6.extend_from_slice(&25565u16.to_be_bytes());
        let header = build_v2(1, 0x21, &tcp6);
        assert_eq!(
            parse_v2(&header).unwrap(),
            ProxyHeader::Tcp {
                source: "[::1]:12345".parse().unwrap(),
                destination: "[::]:25565".parse().unwrap(),
            }
        );
        // LOCAL ignores its address block.
        let header = build_v2(0, 0x11, &tcp4_payload());
        assert_eq!(parse_v2(&header).unwrap(), ProxyHeader::Unknown);
        let header = build_v2(0, 0x00, &[]);
        assert_eq!(parse_v2(&header).unwrap(), ProxyHeader::Unknown);
        let header = build_v2(1, 0x00, &[]);
        assert_eq!(parse_v2(&header).unwrap(), ProxyHeader::Unknown);
    }

    #[test]
    fn v2_rejects_bad_frames() {
        let good = build_v2(1, 0x11, &tcp4_payload());
        let mut bad = good.clone();
        bad[12] = 0x31;
        assert!(parse_v2(&bad).is_err());
        bad = good.clone();
        bad[12] = 0x22;
        assert!(parse_v2(&bad).is_err());
        bad = good.clone();
        bad[13] = 0x12;
        assert!(parse_v2(&bad).is_err());
        bad = good.clone();
        bad[13] = 0x22;
        assert!(parse_v2(&bad).is_err());
        bad = good.clone();
        bad[13] = 0x31;
        assert!(parse_v2(&bad).is_err());
        assert!(parse_v2(&good[..15]).is_err());
        assert!(parse_v2(&good[..good.len() - 1]).is_err());
        let mut longer = good.clone();
        longer.push(0);
        assert!(parse_v2(&longer).is_err());
        let mut wrong_signature = good.clone();
        wrong_signature[0] = 0;
        assert!(parse_v2(&wrong_signature).is_err());
        assert!(parse_v2(&build_v2(1, 0x11, &[0u8; 11])).is_err());
        assert!(parse_v2(&build_v2(1, 0x21, &[0u8; 35])).is_err());
        let oversized = {
            let mut h = V2_SIGNATURE.to_vec();
            h.extend_from_slice(&[0x21, 0x21, 0xFF, 0xFF]);
            h
        };
        assert!(parse_v2(&oversized).is_err());
    }

    #[test]
    fn v2_validates_tlvs_and_crc32c() {
        let mut payload = tcp4_payload();
        // Unknown TLV followed by a CRC32C TLV whose value is patched after the header is built.
        payload.extend_from_slice(&[0x01, 0x00, 0x02, b'h', b'i']);
        let crc_offset_in_payload = payload.len() + 3;
        payload.extend_from_slice(&[V2_TYPE_CRC32C, 0x00, 0x04, 0, 0, 0, 0]);
        let mut header = build_v2(1, 0x11, &payload);
        let at = 16 + crc_offset_in_payload;
        let crc = crc32c_with_zeroed(&header, at);
        header[at..at + 4].copy_from_slice(&crc.to_be_bytes());
        assert!(parse_v2(&header).is_ok());

        let mut bad_crc = header.clone();
        bad_crc[at + 3] ^= 1;
        assert!(parse_v2(&bad_crc).is_err());

        // Duplicate CRC TLV.
        let mut duplicate = payload.clone();
        duplicate.extend_from_slice(&[V2_TYPE_CRC32C, 0x00, 0x04, 0, 0, 0, 0]);
        let duplicate = build_v2(1, 0x11, &duplicate);
        assert!(parse_v2(&duplicate).is_err());

        // Truncated TLV header and TLV value.
        let mut truncated_header = payload.clone();
        truncated_header.push(0x01);
        let truncated_header = build_v2(1, 0x11, &truncated_header);
        assert!(parse_v2(&truncated_header).is_err());
        let mut truncated_value = payload.clone();
        truncated_value.extend_from_slice(&[0x01, 0x00, 0x04, 1, 2]);
        let truncated_value = build_v2(1, 0x11, &truncated_value);
        assert!(parse_v2(&truncated_value).is_err());
        let bad_crc_len = build_v2(1, 0x11, &{
            let mut p = tcp4_payload();
            p.extend_from_slice(&[V2_TYPE_CRC32C, 0x00, 0x03, 0, 0, 0]);
            p
        });
        assert!(parse_v2(&bad_crc_len).is_err());
    }

    #[test]
    fn stream_reader_preserves_trailing_bytes_and_honors_modes() {
        for (mode, header) in [
            (
                ProxyProtocol::V1,
                b"PROXY TCP4 203.0.113.7 10.0.0.1 51000 7000\r\n".to_vec(),
            ),
            (ProxyProtocol::V2, build_v2(1, 0x11, &tcp4_payload())),
            (ProxyProtocol::V1V2, build_v2(1, 0x11, &tcp4_payload())),
        ] {
            let mut wire = header.clone();
            let trailing = b"\x10\x00\xf2\x05\x09localhost\x00\x00\x00\x00";
            wire.extend_from_slice(trailing);
            let mut cursor = Cursor::new(wire);
            let decoded = read_header(&mut cursor, mode).unwrap();
            assert!(matches!(decoded, ProxyHeader::Tcp { .. }));
            assert_eq!(cursor.position() as usize, header.len());
            let mut rest = Vec::new();
            cursor.read_to_end(&mut rest).unwrap();
            assert_eq!(rest, trailing, "mode {mode} consumed trailing bytes");
        }
        let mut cursor = Cursor::new(b"PROXY TCP4 203.0.113.7 10.0.0.1 51000 7000\r\n".to_vec());
        assert!(read_header(&mut cursor, ProxyProtocol::V2).is_err());
        let mut cursor = Cursor::new(build_v2(1, 0x11, &tcp4_payload()));
        assert!(read_header(&mut cursor, ProxyProtocol::V1).is_err());
        let mut cursor = Cursor::new(b"PROXY TCP4 203.0.113.7 10.0.0.1 51000 7000\r\n".to_vec());
        assert!(read_header(&mut cursor, ProxyProtocol::Off).is_err());
        let mut cursor = Cursor::new(Vec::new());
        assert!(read_header(&mut cursor, ProxyProtocol::V1V2).is_err());
    }

    #[test]
    fn v1_stream_rejects_bare_lf_and_nul_without_overread() {
        let mut cursor = Cursor::new(b"PROXY UNKNOWN\nGET /".to_vec());
        assert!(read_header(&mut cursor, ProxyProtocol::V1).is_err());
        assert!(cursor.position() <= 16);
        let mut cursor = Cursor::new(b"PROXY UNKNOWN\0\r\nrest".to_vec());
        assert!(read_header(&mut cursor, ProxyProtocol::V1).is_err());
        let mut cursor = Cursor::new(vec![b'x'; 200]);
        assert!(read_header(&mut cursor, ProxyProtocol::V1).is_err());
        assert!(cursor.position() <= V1_MAX_LEN as u64);
    }

    #[test]
    fn v2_accepts_exactly_the_maximum_header_and_rejects_one_more_byte() {
        let mut payload = tcp4_payload();
        // 12-byte address block plus one unknown TLV of 3+4065 bytes reaches the 4096-byte cap.
        payload.extend_from_slice(&[0x02, 0x0F, 0xE1]);
        payload.extend(std::iter::repeat_n(0u8, 4065));
        assert_eq!(payload.len(), V2_MAX_LEN - 16);
        let at_limit = build_v2(1, 0x11, &payload);
        assert_eq!(at_limit.len(), V2_MAX_LEN);
        assert!(parse_v2(&at_limit).is_ok());

        let mut over_payload = payload.clone();
        over_payload.push(0);
        let over = build_v2(1, 0x11, &over_payload);
        assert_eq!(over.len(), V2_MAX_LEN + 1);
        assert!(parse_v2(&over).is_err());
    }

    #[test]
    fn stream_reader_rejects_truncated_oversized_and_malformed_frames() {
        let good = build_v2(1, 0x11, &tcp4_payload());
        let mut truncated = Cursor::new(good[..good.len() - 1].to_vec());
        assert_eq!(
            read_header(&mut truncated, ProxyProtocol::V2).unwrap_err(),
            ProxyProtocolError::Invalid("truncated PROXY header")
        );

        let mut bad_signature = V2_SIGNATURE.to_vec();
        bad_signature[5] = 0;
        bad_signature.extend_from_slice(&[0x21, 0x11, 0, 12]);
        bad_signature.extend_from_slice(&tcp4_payload());
        let mut cursor = Cursor::new(bad_signature);
        assert!(matches!(
            read_header(&mut cursor, ProxyProtocol::V2),
            Err(ProxyProtocolError::Invalid("invalid PROXY v2 signature"))
        ));

        let mut oversized = V2_SIGNATURE.to_vec();
        oversized.extend_from_slice(&[0x21, 0x11, 0xFF, 0xFF]);
        let mut cursor = Cursor::new(oversized);
        assert_eq!(
            read_header(&mut cursor, ProxyProtocol::V2).unwrap_err(),
            ProxyProtocolError::Invalid("PROXY v2 header is too long")
        );

        let mut late_crlf = Cursor::new(b"PROXY TCP4 203.0.113.7 10.0.0.1 51000 7000\r".to_vec());
        assert!(read_header(&mut late_crlf, ProxyProtocol::V1).is_err());

        let mut bare_cr = Cursor::new(b"PROXY TCP4 203.0.113.7\r 10.0.0.1 51000 7000\r\n".to_vec());
        assert!(matches!(
            read_header(&mut bare_cr, ProxyProtocol::V1),
            Err(ProxyProtocolError::Invalid("PROXY v1 header has a bare CR"))
        ));

        let mut long_bytes = vec![b'A'; 200];
        long_bytes[0] = b'P';
        let mut long_v1 = Cursor::new(long_bytes);
        assert_eq!(
            read_header(&mut long_v1, ProxyProtocol::V1).unwrap_err(),
            ProxyProtocolError::Invalid("PROXY v1 header is longer than 108 bytes")
        );
        assert!(long_v1.position() <= V1_MAX_LEN as u64);
    }

    #[test]
    fn header_timeout_is_at_least_three_seconds() {
        assert!(HEADER_TIMEOUT >= Duration::from_secs(3));
    }

    #[test]
    fn stream_read_times_out_without_data() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        server
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let error = read_header(&mut server, ProxyProtocol::V1).unwrap_err();
        assert_eq!(error, ProxyProtocolError::Timeout);
        let _ = client.write_all(b"PROXY ");
    }

    #[test]
    fn stream_read_times_out_mid_header() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        server
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        client.write_all(b"PROXY TCP4 203.0.113.7").unwrap();
        let error = read_header(&mut server, ProxyProtocol::V1).unwrap_err();
        assert_eq!(error, ProxyProtocolError::Timeout);
    }
}
