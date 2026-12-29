//! Velocity modern forwarding: one signed `velocity:player_info` login query per trusted proxy connection.
use super::{
    conn::LOGIN_TIMEOUT,
    login_profile::{
        MAX_NAME_UNITS, MAX_PROPERTIES, MAX_SIGNATURE_UNITS, MAX_VALUE_UNITS, properties_fit,
    },
};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::{
    fmt,
    net::{IpAddr, Ipv6Addr},
    time::Instant,
};
use sunrise_core::{net::ForwardingSecret, profile::AccountProperty};
use sunrise_protocol::{
    buf::Reader,
    connection::Connection,
    packets::login::{self, CustomQuery, CustomQueryAnswer},
};

/// The login plugin channel Velocity answers.
pub const CHANNEL: &str = "velocity:player_info";
/// Velocity modern forwarding version 4 (lazy session, no key fields).
pub const MAX_SUPPORTED_VERSION: i32 = 4;
const MAX_ADDRESS_CHARS: usize = 255;
const MAX_PUBLIC_KEY_BYTES: usize = 512;
const MAX_PUBLIC_KEY_SIGNATURE_BYTES: usize = 4096;
const HMAC_LEN: usize = 32;

/// Why a Velocity forwarding answer was refused. Never carries payload or secret bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForwardingError {
    RandomUnavailable,
    WriteFailed,
    ReadFailed,
    Timeout,
    Disconnected,
    UnexpectedPacket,
    WrongTransaction,
    MissingPayload,
    ShortPayload,
    InvalidHmac,
    UnsupportedVersion,
    InvalidAddress,
    InvalidUuid,
    InvalidName,
    InvalidProperties,
    InvalidPublicKey,
    TrailingBytes,
    Malformed,
}

impl fmt::Display for ForwardingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::RandomUnavailable => "no secure random source for the query",
            Self::WriteFailed => "could not send the forwarding query",
            Self::ReadFailed => "could not set the login read timeout",
            Self::Timeout => "timed out waiting for the forwarding answer",
            Self::Disconnected => "connection ended before a forwarding answer",
            Self::UnexpectedPacket => "unexpected packet while awaiting forwarding",
            Self::WrongTransaction => "forwarding answer had the wrong transaction id",
            Self::MissingPayload => "forwarding answer had no payload",
            Self::ShortPayload => "forwarding answer was shorter than its HMAC",
            Self::InvalidHmac => "forwarding HMAC did not verify",
            Self::UnsupportedVersion => "unsupported forwarding version",
            Self::InvalidAddress => "invalid forwarded address",
            Self::InvalidUuid => "invalid forwarded UUID",
            Self::InvalidName => "invalid forwarded username",
            Self::InvalidProperties => "invalid forwarded properties",
            Self::InvalidPublicKey => "invalid forwarded public key data",
            Self::TrailingBytes => "trailing bytes after the forwarding answer",
            Self::Malformed => "malformed forwarding answer",
        })
    }
}

impl std::error::Error for ForwardingError {}

/// A verified Velocity player profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardedProfile {
    pub uuid: u128,
    pub name: String,
    pub properties: Vec<AccountProperty>,
    pub address: IpAddr,
    pub version: i32,
    pub public_key_expires_at: Option<i64>,
    pub signer_uuid: Option<u128>,
}

/// Sends the single forwarding query and verifies its signed answer within the login timeout.
pub(crate) fn handshake(
    c: &mut Connection,
    secret: &ForwardingSecret,
) -> Result<ForwardedProfile, ForwardingError> {
    let mut bytes = [0u8; 4];
    sunrise_protocol::crypto::random_bytes(&mut bytes)
        .map_err(|_| ForwardingError::RandomUnavailable)?;
    let transaction = i32::from_be_bytes(bytes);
    c.send(
        &login::Clientbound::CustomQuery(CustomQuery {
            transaction,
            channel: CHANNEL.into(),
            data: vec![u8::try_from(MAX_SUPPORTED_VERSION).expect("version fits a byte")],
        })
        .encode(),
    )
    .map_err(|_| ForwardingError::WriteFailed)?;
    let remaining = (Instant::now() + LOGIN_TIMEOUT).saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(ForwardingError::Timeout);
    }
    c.reader
        .set_read_timeout(Some(remaining))
        .map_err(|_| ForwardingError::ReadFailed)?;
    let response = c.recv();
    let _ = c.reader.set_read_timeout(Some(LOGIN_TIMEOUT));
    let (id, body) = response.map_err(|_| ForwardingError::Disconnected)?;
    let answer = match login::Serverbound::decode(id, &body) {
        Ok(login::Serverbound::CustomQueryAnswer(answer)) => answer,
        Ok(_) => return Err(ForwardingError::UnexpectedPacket),
        Err(_) => return Err(ForwardingError::Malformed),
    };
    let CustomQueryAnswer {
        transaction: got,
        payload,
    } = answer;
    if got != transaction {
        return Err(ForwardingError::WrongTransaction);
    }
    let payload = payload.ok_or(ForwardingError::MissingPayload)?;
    decode(&payload, secret.as_bytes())
}

/// Verifies the HMAC in constant time before parsing any field of the signed payload.
pub fn decode(payload: &[u8], secret: &[u8]) -> Result<ForwardedProfile, ForwardingError> {
    if secret.is_empty() {
        return Err(ForwardingError::InvalidHmac);
    }
    if payload.len() < HMAC_LEN {
        return Err(ForwardingError::ShortPayload);
    }
    let (signature, body) = payload.split_at(HMAC_LEN);
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret).map_err(|_| ForwardingError::InvalidHmac)?;
    mac.update(body);
    mac.verify_slice(signature)
        .map_err(|_| ForwardingError::InvalidHmac)?;
    parse_body(body)
}

fn parse_body(body: &[u8]) -> Result<ForwardedProfile, ForwardingError> {
    let mut r = Reader::new(body);
    let version = r.varint().map_err(|_| ForwardingError::Malformed)?;
    if !(1..=MAX_SUPPORTED_VERSION).contains(&version) {
        return Err(ForwardingError::UnsupportedVersion);
    }
    let address_text = r
        .string(MAX_ADDRESS_CHARS)
        .map_err(|_| ForwardingError::InvalidAddress)?;
    let address = parse_address(&address_text)?;
    let uuid = r.uuid().map_err(|_| ForwardingError::InvalidUuid)?;
    if uuid == 0 {
        return Err(ForwardingError::InvalidUuid);
    }
    let name = r.string(16).map_err(|_| ForwardingError::InvalidName)?;
    if !crate::offline_name::valid_name(&name) {
        return Err(ForwardingError::InvalidName);
    }
    let count = r
        .count(MAX_PROPERTIES)
        .map_err(|_| ForwardingError::InvalidProperties)?;
    let mut properties = Vec::with_capacity(count);
    for _ in 0..count {
        let name = r
            .string(MAX_NAME_UNITS)
            .map_err(|_| ForwardingError::InvalidProperties)?;
        let value = r
            .string(MAX_VALUE_UNITS)
            .map_err(|_| ForwardingError::InvalidProperties)?;
        let signed = read_bool(&mut r).map_err(|_| ForwardingError::InvalidProperties)?;
        let signature = if signed {
            Some(
                r.string(MAX_SIGNATURE_UNITS)
                    .map_err(|_| ForwardingError::InvalidProperties)?,
            )
        } else {
            None
        };
        properties.push(AccountProperty {
            name,
            value,
            signature,
        });
    }
    if !properties_fit(&properties) {
        return Err(ForwardingError::InvalidProperties);
    }
    let mut public_key_expires_at = None;
    let mut signer_uuid = None;
    if version == 2 || version == 3 {
        let expires = r.i64().map_err(|_| ForwardingError::InvalidPublicKey)?;
        let key = r
            .byte_array(MAX_PUBLIC_KEY_BYTES)
            .map_err(|_| ForwardingError::InvalidPublicKey)?;
        if key.is_empty() {
            return Err(ForwardingError::InvalidPublicKey);
        }
        let signature = r
            .byte_array(MAX_PUBLIC_KEY_SIGNATURE_BYTES)
            .map_err(|_| ForwardingError::InvalidPublicKey)?;
        if signature.is_empty() {
            return Err(ForwardingError::InvalidPublicKey);
        }
        public_key_expires_at = Some(expires);
        if version == 3 {
            let has_signer = read_bool(&mut r).map_err(|_| ForwardingError::InvalidPublicKey)?;
            if has_signer {
                let signer = r.uuid().map_err(|_| ForwardingError::InvalidUuid)?;
                if signer == 0 {
                    return Err(ForwardingError::InvalidUuid);
                }
                signer_uuid = Some(signer);
            }
        }
    }
    if r.remaining() != 0 {
        return Err(ForwardingError::TrailingBytes);
    }
    Ok(ForwardedProfile {
        uuid,
        name,
        properties,
        address,
        version,
        public_key_expires_at,
        signer_uuid,
    })
}

fn read_bool(r: &mut Reader<'_>) -> Result<bool, sunrise_protocol::Error> {
    match r.u8()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(sunrise_protocol::Error::new("boolean byte must be 0 or 1")),
    }
}

fn parse_address(text: &str) -> Result<IpAddr, ForwardingError> {
    let ip_text = if let Some(rest) = text.strip_prefix('[') {
        let (inside, tail) = rest
            .split_once(']')
            .ok_or(ForwardingError::InvalidAddress)?;
        if let Some(port) = tail.strip_prefix(':') {
            if !valid_port(port) {
                return Err(ForwardingError::InvalidAddress);
            }
        } else if !tail.is_empty() {
            return Err(ForwardingError::InvalidAddress);
        }
        inside
    } else if sunrise_core::net::canonical_ip(text).is_some() {
        text
    } else if text.bytes().filter(|&b| b == b':').count() == 1 {
        let (host, port) = text
            .split_once(':')
            .ok_or(ForwardingError::InvalidAddress)?;
        if host.parse::<Ipv6Addr>().is_ok() || !valid_port(port) {
            return Err(ForwardingError::InvalidAddress);
        }
        if sunrise_core::net::canonical_ip(host).is_none() {
            return Err(ForwardingError::InvalidAddress);
        }
        host
    } else {
        return Err(ForwardingError::InvalidAddress);
    };
    let canonical = sunrise_core::net::canonical_ip_text(ip_text);
    let ip: IpAddr = canonical
        .parse()
        .map_err(|_| ForwardingError::InvalidAddress)?;
    Ok(sunrise_core::net::unmap_ip(ip))
}

fn valid_port(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 5
        && text.bytes().all(|b| b.is_ascii_digit())
        && text.parse::<u16>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmac::Mac;
    use std::net::Ipv4Addr;

    const SECRET: &[u8] = b"forwarding-secret";
    const UUID: u128 = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210;

    fn write_varint(out: &mut Vec<u8>, mut value: u32) {
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if value == 0 {
                break;
            }
        }
    }

    fn write_string(out: &mut Vec<u8>, text: &str) {
        write_varint(out, text.len() as u32);
        out.extend_from_slice(text.as_bytes());
    }

    fn write_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
        write_varint(out, bytes.len() as u32);
        out.extend_from_slice(bytes);
    }

    fn body(
        version: i32,
        address: &str,
        name: &str,
        properties: &[(&str, &str, Option<&str>)],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        write_varint(&mut out, version as u32);
        write_string(&mut out, address);
        out.extend_from_slice(&UUID.to_be_bytes());
        write_string(&mut out, name);
        write_varint(&mut out, properties.len() as u32);
        for (name, value, signature) in properties {
            write_string(&mut out, name);
            write_string(&mut out, value);
            match signature {
                Some(signature) => {
                    out.push(1);
                    write_string(&mut out, signature);
                }
                None => out.push(0),
            }
        }
        out
    }

    fn signed(mut body: Vec<u8>) -> Vec<u8> {
        let mut mac = Hmac::<Sha256>::new_from_slice(SECRET).unwrap();
        mac.update(&body);
        let mut out = mac.finalize().into_bytes().to_vec();
        out.append(&mut body);
        out
    }

    fn hex(text: &str) -> Vec<u8> {
        assert!(text.len().is_multiple_of(2), "odd hex vector");
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Fixed wire vectors for Velocity 3.4's modern forwarding versions 1 to 4, signed with `SECRET`:
    /// v1 profile with properties, v2 public key, v3 signer UUID, v4 lazy session with mapped IPv4.
    #[test]
    fn golden_wire_vectors_match_velocity_3_4_for_v1_to_v4() {
        let vectors: [(i32, &str, IpAddr, &str, usize, Option<i64>, Option<u128>); 4] = [
            (
                1,
                "eca908a34d0b896b90cfe85b69f341079a6a8b6adca2d4b7c86b65b064d9a627010c3139382e35312e3130302e340123456789abcdeffedcba987654321004416c6578010874657874757265730576616c75650103736967",
                "198.51.100.4".parse().unwrap(),
                "Alex",
                1,
                None,
                None,
            ),
            (
                2,
                "341697b1f80cda0472a87a40bc9116776229401f26233c21acab9d9caecb5e96020b3230332e302e3131332e370123456789abcdeffedcba987654321004416c657800000000006553f1000301020303040506",
                "203.0.113.7".parse().unwrap(),
                "Alex",
                0,
                Some(1_700_000_000),
                None,
            ),
            (
                3,
                "b1e00992a6bb7f6b7f7fdc42795ad9a6189c185540167e4449a956d2886b4749030b3230332e302e3131332e370123456789abcdeffedcba987654321004416c657800000000006553f10003010203030405060111112222333344445555666677778888",
                "203.0.113.7".parse().unwrap(),
                "Alex",
                0,
                Some(1_700_000_000),
                Some(0x1111_2222_3333_4444_5555_6666_7777_8888),
            ),
            (
                4,
                "4b3424e59d959b3f6a066ebbc264a81c40c1dc4a730028d7111502dd9c05ad14041b5b3a3a666666663a3139382e35312e3130302e395d3a32353536350123456789abcdeffedcba9876543210055374657665010874657874757265730361626300",
                "198.51.100.9".parse().unwrap(),
                "Steve",
                1,
                None,
                None,
            ),
        ];
        for (version, wire, address, name, properties, expires, signer) in vectors {
            let payload = hex(wire);
            let profile = decode(&payload, SECRET).unwrap();
            assert_eq!(profile.version, version);
            assert_eq!(profile.address, address);
            assert_eq!(profile.name, name);
            assert_eq!(profile.uuid, UUID);
            assert_eq!(profile.properties.len(), properties);
            assert_eq!(profile.public_key_expires_at, expires);
            assert_eq!(profile.signer_uuid, signer);
        }
        let first = hex(vectors[0].1);
        assert_eq!(first.len(), 32 + 56);
        let profile = decode(&first, SECRET).unwrap();
        assert_eq!(profile.properties[0].signature.as_deref(), Some("sig"));
        assert_eq!(profile.properties[0].name, "textures");
    }

    #[test]
    fn decodes_v1_and_canonicalizes_address_and_properties() {
        let payload = signed(body(
            1,
            "[::ffff:203.0.113.7]:51000",
            "Alex",
            &[("textures", "value", Some("sig"))],
        ));
        let profile = decode(&payload, SECRET).unwrap();
        assert_eq!(profile.version, 1);
        assert_eq!(profile.address, IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)));
        assert_eq!(profile.uuid, UUID);
        assert_eq!(profile.name, "Alex");
        assert_eq!(profile.properties.len(), 1);
        assert_eq!(profile.properties[0].signature.as_deref(), Some("sig"));
        assert_eq!(profile.public_key_expires_at, None);
        assert_eq!(profile.signer_uuid, None);
    }

    #[test]
    fn rejects_bad_hmac_before_parsing_and_never_mentions_payload() {
        let mut payload = signed(vec![0xff, 0xff, 0xff, 0xff, 0xff]);
        payload[0] ^= 1;
        let error = decode(&payload, SECRET).unwrap_err();
        assert_eq!(error, ForwardingError::InvalidHmac);
        let text = error.to_string();
        assert!(!text.contains("forwarding-secret"));
        assert_eq!(
            decode(&payload[..31], SECRET).unwrap_err(),
            ForwardingError::ShortPayload
        );
        assert_eq!(
            decode(&[], SECRET).unwrap_err(),
            ForwardingError::ShortPayload
        );
        assert_eq!(
            decode(&signed(Vec::new()), &[]).unwrap_err(),
            ForwardingError::InvalidHmac
        );
        let payload = signed(body(1, "203.0.113.7", "Alex", &[]));
        let error = decode(&payload, b"another-secret").unwrap_err();
        assert_eq!(error, ForwardingError::InvalidHmac);
        assert!(!error.to_string().contains("another-secret"));
        assert!(!error.to_string().contains("203.0.113.7"));
    }

    #[test]
    fn versions_1_through_4_are_supported_and_others_are_rejected() {
        for version in [1, 4] {
            let payload = signed(body(version, "198.51.100.4", "Steve", &[]));
            let profile = decode(&payload, SECRET).unwrap();
            assert_eq!(profile.version, version);
        }
        for version in [0, 5, -1, 256] {
            let payload = signed(body(version, "198.51.100.4", "Steve", &[]));
            assert_eq!(
                decode(&payload, SECRET).unwrap_err(),
                ForwardingError::UnsupportedVersion
            );
        }
    }

    #[test]
    fn v2_and_v3_parse_key_fields_and_v3_optional_signer() {
        let mut v2 = body(2, "198.51.100.4", "Steve", &[]);
        v2.extend_from_slice(&1234i64.to_be_bytes());
        write_bytes(&mut v2, &[1, 2, 3]);
        write_bytes(&mut v2, &[4, 5, 6]);
        let profile = decode(&signed(v2.clone()), SECRET).unwrap();
        assert_eq!(profile.public_key_expires_at, Some(1234));
        assert_eq!(profile.signer_uuid, None);

        let mut rewritten = v2.clone();
        rewritten[0] = 3;
        rewritten.push(0);
        let profile = decode(&signed(rewritten), SECRET).unwrap();
        assert_eq!(profile.version, 3);
        assert_eq!(profile.signer_uuid, None);

        let mut v3_signer = v2.clone();
        v3_signer[0] = 3;
        v3_signer.push(1);
        let signer = 0x1111_2222_3333_4444_5555_6666_7777_8888u128;
        v3_signer.extend_from_slice(&signer.to_be_bytes());
        let profile = decode(&signed(v3_signer), SECRET).unwrap();
        assert_eq!(profile.signer_uuid, Some(signer));

        let mut bad_bool = v2.clone();
        bad_bool[0] = 3;
        bad_bool.push(2);
        assert_eq!(
            decode(&signed(bad_bool), SECRET).unwrap_err(),
            ForwardingError::InvalidPublicKey
        );

        let mut trailing_v4 = body(4, "198.51.100.4", "Steve", &[]);
        trailing_v4.extend_from_slice(&[0; 8]);
        assert_eq!(
            decode(&signed(trailing_v4), SECRET).unwrap_err(),
            ForwardingError::TrailingBytes
        );

        let mut empty_key = body(2, "198.51.100.4", "Steve", &[]);
        empty_key.extend_from_slice(&0i64.to_be_bytes());
        write_bytes(&mut empty_key, &[]);
        write_bytes(&mut empty_key, &[1]);
        assert_eq!(
            decode(&signed(empty_key), SECRET).unwrap_err(),
            ForwardingError::InvalidPublicKey
        );

        let mut empty_signature = body(2, "198.51.100.4", "Steve", &[]);
        empty_signature.extend_from_slice(&0i64.to_be_bytes());
        write_bytes(&mut empty_signature, &[1]);
        write_bytes(&mut empty_signature, &[]);
        assert_eq!(
            decode(&signed(empty_signature), SECRET).unwrap_err(),
            ForwardingError::InvalidPublicKey
        );

        let mut nil_signer = v2.clone();
        nil_signer[0] = 3;
        nil_signer.push(1);
        nil_signer.extend_from_slice(&[0; 16]);
        assert_eq!(
            decode(&signed(nil_signer), SECRET).unwrap_err(),
            ForwardingError::InvalidUuid
        );

        let mut oversized_key = body(2, "198.51.100.4", "Steve", &[]);
        oversized_key.extend_from_slice(&0i64.to_be_bytes());
        write_bytes(&mut oversized_key, &[0; MAX_PUBLIC_KEY_BYTES + 1]);
        write_bytes(&mut oversized_key, &[1]);
        assert_eq!(
            decode(&signed(oversized_key), SECRET).unwrap_err(),
            ForwardingError::InvalidPublicKey
        );

        let mut oversized_sig = body(2, "198.51.100.4", "Steve", &[]);
        oversized_sig.extend_from_slice(&0i64.to_be_bytes());
        write_bytes(&mut oversized_sig, &[1]);
        write_bytes(
            &mut oversized_sig,
            &vec![0; MAX_PUBLIC_KEY_SIGNATURE_BYTES + 1],
        );
        assert_eq!(
            decode(&signed(oversized_sig), SECRET).unwrap_err(),
            ForwardingError::InvalidPublicKey
        );
    }

    #[test]
    fn rejects_bad_address_uuid_name_properties_and_trailing_bytes() {
        for address in [
            "2001:db8::1",
            "[2001:db8::1]:25565",
            "::ffff:203.0.113.7",
            "203.0.113.7:1",
        ] {
            let profile = decode(&signed(body(1, address, "Alex", &[])), SECRET).unwrap();
            assert!(
                profile.address.is_ipv4()
                    || profile.address == "2001:db8::1".parse::<IpAddr>().unwrap()
            );
        }
        for address in [
            "",
            "hostname",
            "2001:db8::1%eth0",
            "203.0.113.7:notaport",
            "203.0.113.7:99999",
            "[::1",
            "1.2.3.4:",
        ] {
            let payload = signed(body(1, address, "Alex", &[]));
            assert_eq!(
                decode(&payload, SECRET).unwrap_err(),
                ForwardingError::InvalidAddress,
                "{address}"
            );
        }
        let mut nil_uuid = body(1, "203.0.113.7", "Alex", &[]);
        // version + string(203.0.113.7) is 1 + 1 + 11 bytes.
        nil_uuid[13..29].fill(0);
        assert_eq!(
            decode(&signed(nil_uuid), SECRET).unwrap_err(),
            ForwardingError::InvalidUuid
        );
        for name in ["", "has space", "ThisNameIsTooLong17", "Alexé"] {
            assert_eq!(
                decode(&signed(body(1, "203.0.113.7", name, &[])), SECRET).unwrap_err(),
                ForwardingError::InvalidName
            );
        }
        let too_many: Vec<(&str, &str, Option<&str>)> = vec![("p", "v", None); MAX_PROPERTIES + 1];
        assert_eq!(
            decode(&signed(body(1, "203.0.113.7", "Alex", &too_many)), SECRET).unwrap_err(),
            ForwardingError::InvalidProperties
        );
        let long_name = "n".repeat(MAX_NAME_UNITS + 1);
        let payload = signed(body(1, "203.0.113.7", "Alex", &[(&long_name, "v", None)]));
        assert_eq!(
            decode(&payload, SECRET).unwrap_err(),
            ForwardingError::InvalidProperties
        );
        let long_value = "v".repeat(MAX_VALUE_UNITS + 1);
        let payload = signed(body(1, "203.0.113.7", "Alex", &[("p", &long_value, None)]));
        assert_eq!(
            decode(&payload, SECRET).unwrap_err(),
            ForwardingError::InvalidProperties
        );
        let long_sig = "s".repeat(MAX_SIGNATURE_UNITS + 1);
        let payload = signed(body(
            1,
            "203.0.113.7",
            "Alex",
            &[("p", "v", Some(&long_sig))],
        ));
        assert_eq!(
            decode(&payload, SECRET).unwrap_err(),
            ForwardingError::InvalidProperties
        );

        let mut trailing = body(1, "203.0.113.7", "Alex", &[]);
        trailing.push(0);
        assert_eq!(
            decode(&signed(trailing), SECRET).unwrap_err(),
            ForwardingError::TrailingBytes
        );
    }
    fn dispatch_secret() -> (std::sync::Arc<ForwardingSecret>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("forwarding.secret");
        std::fs::write(&path, SECRET).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        (
            std::sync::Arc::new(sunrise_core::net::read_forwarding_secret(&path).unwrap()),
            dir,
        )
    }

    fn start_login(lan: &super::super::Lan, proxy_header: Option<&str>) -> Connection {
        use std::io::Write;
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", lan.port)).unwrap();
        if let Some(header) = proxy_header {
            stream.write_all(header.as_bytes()).unwrap();
        }
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut c = Connection::from_stream(stream).unwrap();
        c.reader
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        c.send(
            &sunrise_protocol::packets::handshake::Serverbound::Intention(
                sunrise_protocol::packets::handshake::Intention {
                    protocol: sunrise_protocol::PROTOCOL_VERSION,
                    host: "localhost".into(),
                    port: lan.port,
                    intent: sunrise_protocol::packets::handshake::LOGIN,
                },
            )
            .encode(),
        )
        .unwrap();
        c.send(
            &login::Serverbound::Hello(login::ServerHello {
                name: "Alex".into(),
                uuid: sunrise_protocol::crypto::offline_uuid("Alex"),
            })
            .encode(),
        )
        .unwrap();
        c
    }

    fn answer_query(c: &mut Connection, transaction: i32, payload: Option<Vec<u8>>) {
        c.send(
            &login::Serverbound::CustomQueryAnswer(CustomQueryAnswer {
                transaction,
                payload,
            })
            .encode(),
        )
        .unwrap();
    }

    fn finish_login(c: &mut Connection) -> Result<login::GameProfile, String> {
        loop {
            let (id, payload) = c.recv().unwrap();
            match login::Clientbound::decode(id, &payload).unwrap() {
                login::Clientbound::Compression(p) => c.set_compression(p.threshold),
                login::Clientbound::LoginFinished(p) => return Ok(p.profile),
                login::Clientbound::Disconnect(d) => return Err(d.reason_json),
                other => panic!("unexpected login packet {other:?}"),
            }
        }
    }

    fn expect_query(c: &mut Connection) -> CustomQuery {
        let (id, payload) = c.recv().unwrap();
        match login::Clientbound::decode(id, &payload).unwrap() {
            login::Clientbound::CustomQuery(q) => {
                assert_eq!(q.channel, CHANNEL);
                assert_eq!(q.data, vec![4u8]);
                q
            }
            other => panic!("expected a forwarding query, got {other:?}"),
        }
    }

    fn wait_until(mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "condition was not met in time");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn velocity_config(
        secret: Option<std::sync::Arc<ForwardingSecret>>,
        trusted: &str,
        proxy_protocol: sunrise_core::net::ProxyProtocol,
        seen: std::sync::Arc<std::sync::Mutex<Vec<std::net::SocketAddr>>>,
        lines: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) -> super::super::NetConfig {
        let seen_gate = seen.clone();
        let into = lines.clone();
        super::super::NetConfig {
            proxy_protocol,
            trusted_proxies: vec![sunrise_core::net::IpNet::parse(trusted).unwrap()],
            velocity_forwarding: true,
            forwarding_secret: secret,
            gate: Some(std::sync::Arc::new(move |stage, address, _, _| {
                if stage == super::super::LoginStage::Verification {
                    seen_gate.lock().unwrap().push(address);
                }
                None
            })),
            log: Some(super::super::NetLog {
                write: std::sync::Arc::new(move |_, _, line| {
                    into.lock().unwrap().push(line.to_owned())
                }),
                lang: std::sync::Arc::new(Default::default()),
                log_ips: true,
            }),
            ..super::super::NetConfig::loopback(0, "Velocity".into(), 8)
        }
    }

    #[test]
    fn trusted_proxy_login_uses_verified_velocity_profile_and_address() {
        let (secret, _dir) = dispatch_secret();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let config = velocity_config(
            Some(secret),
            "127.0.0.0/8",
            sunrise_core::net::ProxyProtocol::V1V2,
            seen.clone(),
            lines,
        );
        let lan = super::super::Lan::start_with(
            std::sync::Arc::new(crate::lan::data::SyncData::empty()),
            config,
        )
        .unwrap();
        let mut c = start_login(&lan, Some("PROXY TCP4 203.0.113.7 10.0.0.1 51000 7000\r\n"));
        let query = expect_query(&mut c);
        let payload = signed(body(
            1,
            "[::ffff:203.0.113.7]:12345",
            "Alex",
            &[("textures", "value", Some("sig"))],
        ));
        answer_query(&mut c, query.transaction, Some(payload));
        let profile = finish_login(&mut c).unwrap();
        assert_eq!(profile.uuid, UUID);
        assert_ne!(profile.uuid, sunrise_protocol::crypto::offline_uuid("Alex"));
        assert_eq!(profile.name, "Alex");
        assert_eq!(profile.properties.len(), 1);
        wait_until(|| !seen.lock().unwrap().is_empty());
        assert_eq!(
            seen.lock().unwrap()[0],
            "203.0.113.7:51000".parse::<std::net::SocketAddr>().unwrap()
        );
        drop(c);
        wait_until(|| {
            lan.shared
                .connections
                .load(std::sync::atomic::Ordering::Acquire)
                == 0
        });
    }

    #[test]
    fn velocity_lazy_session_v4_is_accepted() {
        let (secret, _dir) = dispatch_secret();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let config = velocity_config(
            Some(secret),
            "127.0.0.0/8",
            sunrise_core::net::ProxyProtocol::Off,
            seen,
            lines,
        );
        let lan = super::super::Lan::start_with(
            std::sync::Arc::new(crate::lan::data::SyncData::empty()),
            config,
        )
        .unwrap();
        let mut c = start_login(&lan, None);
        let query = expect_query(&mut c);
        answer_query(
            &mut c,
            query.transaction,
            Some(signed(body(4, "198.51.100.4", "Alex", &[]))),
        );
        let profile = finish_login(&mut c).unwrap();
        assert_eq!(profile.uuid, UUID);
        drop(c);
        wait_until(|| {
            lan.shared
                .connections
                .load(std::sync::atomic::Ordering::Acquire)
                == 0
        });
    }

    #[test]
    fn untrusted_direct_peer_is_refused_before_any_velocity_query() {
        let (secret, _dir) = dispatch_secret();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let config = velocity_config(
            Some(secret),
            "10.0.0.0/8",
            sunrise_core::net::ProxyProtocol::Off,
            seen.clone(),
            lines,
        );
        let lan = super::super::Lan::start_with(
            std::sync::Arc::new(crate::lan::data::SyncData::empty()),
            config,
        )
        .unwrap();
        let mut c = start_login(&lan, None);
        let (id, payload) = c.recv().unwrap();
        assert!(
            !matches!(
                login::Clientbound::decode(id, &payload).unwrap(),
                login::Clientbound::CustomQuery(_) | login::Clientbound::LoginFinished(_)
            ),
            "untrusted peer received a query or login success"
        );
        assert!(seen.lock().unwrap().is_empty());
        drop(c);
        wait_until(|| {
            lan.shared
                .connections
                .load(std::sync::atomic::Ordering::Acquire)
                == 0
        });
    }

    #[test]
    fn bad_hmac_and_wrong_transaction_fail_closed_without_offline_fallback() {
        let (secret, _dir) = dispatch_secret();
        for scenario in 0..6 {
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let config = velocity_config(
                Some(secret.clone()),
                "127.0.0.0/8",
                sunrise_core::net::ProxyProtocol::Off,
                seen.clone(),
                lines.clone(),
            );
            let lan = super::super::Lan::start_with(
                std::sync::Arc::new(crate::lan::data::SyncData::empty()),
                config,
            )
            .unwrap();
            let mut c = start_login(&lan, None);
            let query = expect_query(&mut c);
            match scenario {
                0 => {
                    let mut payload = signed(body(1, "198.51.100.4", "Alex", &[]));
                    payload[0] ^= 1;
                    answer_query(&mut c, query.transaction, Some(payload));
                }
                1 => {
                    let payload = signed(body(1, "198.51.100.4", "Alex", &[]));
                    answer_query(&mut c, query.transaction.wrapping_add(1), Some(payload));
                }
                2 => answer_query(&mut c, query.transaction, None),
                3 => answer_query(&mut c, query.transaction, Some(Vec::new())),
                4 => {
                    let payload = signed(body(4, "198.51.100.4", "Alex", &[]));
                    let mut trailing = payload.clone();
                    trailing.push(0);
                    answer_query(&mut c, query.transaction, Some(trailing));
                }
                _ => {
                    let payload = signed(body(1, "198.51.100.4", "Alex", &[]));
                    answer_query(
                        &mut c,
                        query.transaction.wrapping_sub(1),
                        Some(payload.clone()),
                    );
                    answer_query(&mut c, query.transaction, Some(payload));
                }
            }
            assert!(
                finish_login(&mut c).is_err(),
                "scenario {scenario} let the login through"
            );
            assert!(seen.lock().unwrap().is_empty());
            let logged = lines.lock().unwrap().join("\n");
            assert!(!logged.contains("forwarding-secret"), "{logged}");
            assert!(
                !logged.contains(std::str::from_utf8(SECRET).unwrap()),
                "{logged}"
            );
            drop(c);
            wait_until(|| {
                lan.shared
                    .connections
                    .load(std::sync::atomic::Ordering::Acquire)
                    == 0
            });
        }
    }

    #[test]
    fn proxy_and_velocity_ip_mismatch_is_refused() {
        let (secret, _dir) = dispatch_secret();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let config = velocity_config(
            Some(secret),
            "127.0.0.0/8",
            sunrise_core::net::ProxyProtocol::V1V2,
            seen.clone(),
            lines,
        );
        let lan = super::super::Lan::start_with(
            std::sync::Arc::new(crate::lan::data::SyncData::empty()),
            config,
        )
        .unwrap();
        let mut c = start_login(&lan, Some("PROXY TCP4 203.0.113.7 10.0.0.1 51000 7000\r\n"));
        let query = expect_query(&mut c);
        answer_query(
            &mut c,
            query.transaction,
            Some(signed(body(1, "198.51.100.4", "Alex", &[]))),
        );
        assert!(finish_login(&mut c).is_err());
        assert!(seen.lock().unwrap().is_empty());
        drop(c);
        wait_until(|| {
            lan.shared
                .connections
                .load(std::sync::atomic::Ordering::Acquire)
                == 0
        });
    }

    #[test]
    fn missing_secret_and_client_disconnect_fail_closed() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let config = velocity_config(
            None,
            "127.0.0.0/8",
            sunrise_core::net::ProxyProtocol::Off,
            seen.clone(),
            lines,
        );
        let lan = super::super::Lan::start_with(
            std::sync::Arc::new(crate::lan::data::SyncData::empty()),
            config,
        )
        .unwrap();
        let mut c = start_login(&lan, None);
        let (id, payload) = c.recv().unwrap();
        assert!(!matches!(
            login::Clientbound::decode(id, &payload).unwrap(),
            login::Clientbound::CustomQuery(_) | login::Clientbound::LoginFinished(_)
        ));
        assert!(seen.lock().unwrap().is_empty());
        drop(c);
        wait_until(|| {
            lan.shared
                .connections
                .load(std::sync::atomic::Ordering::Acquire)
                == 0
        });

        let (secret, _dir) = dispatch_secret();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let config = velocity_config(
            Some(secret),
            "127.0.0.0/8",
            sunrise_core::net::ProxyProtocol::Off,
            seen.clone(),
            lines,
        );
        let lan = super::super::Lan::start_with(
            std::sync::Arc::new(crate::lan::data::SyncData::empty()),
            config,
        )
        .unwrap();
        let mut c = start_login(&lan, None);
        let _query = expect_query(&mut c);
        drop(c);
        wait_until(|| {
            lan.shared
                .connections
                .load(std::sync::atomic::Ordering::Acquire)
                == 0
        });
        assert!(seen.lock().unwrap().is_empty());
    }
}
