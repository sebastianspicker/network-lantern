use lantern_path_io::ProbeError;
use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

pub(crate) fn system_resolvers() -> Vec<SocketAddr> {
    #[cfg(unix)]
    {
        let Ok(text) = std::fs::read_to_string("/etc/resolv.conf") else {
            return Vec::new();
        };
        parse_resolv_conf(&text)
    }
    #[cfg(windows)]
    {
        windows_system_resolvers()
    }
    #[cfg(not(any(unix, windows)))]
    {
        Vec::new()
    }
}

#[cfg(any(unix, test))]
fn parse_resolv_conf(text: &str) -> Vec<SocketAddr> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            (fields.next()? == "nameserver")
                .then(|| nameserver(fields.next()?))
                .flatten()
        })
        .collect()
}

/// A nameserver address; link-local IPv6 servers carry a `%zone` that only the
/// system resolver can turn into an interface index.
#[cfg(any(unix, test))]
fn nameserver(text: &str) -> Option<SocketAddr> {
    use std::net::{Ipv6Addr, ToSocketAddrs};
    if let Ok(address) = text.parse::<IpAddr>() {
        return Some(SocketAddr::new(address, 53));
    }
    // Only a literal may reach the resolver, so this never sends a query.
    let (address, _zone) = text.split_once('%')?;
    address.parse::<Ipv6Addr>().ok()?;
    (text, 53).to_socket_addrs().ok()?.next()
}

#[cfg(windows)]
fn windows_system_resolvers() -> Vec<SocketAddr> {
    use std::{ffi::CStr, mem::MaybeUninit, ptr};
    use windows_sys::Win32::{
        Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR},
        NetworkManagement::IpHelper::{FIXED_INFO_W2KSP1, GetNetworkParams},
    };

    let mut length = 0u32;
    let first = unsafe { GetNetworkParams(ptr::null_mut(), &mut length) };
    if first != ERROR_BUFFER_OVERFLOW || length < size_of::<FIXED_INFO_W2KSP1>() as u32 {
        return Vec::new();
    }
    let mut storage = vec![MaybeUninit::<u8>::uninit(); length as usize];
    let info = storage.as_mut_ptr().cast::<FIXED_INFO_W2KSP1>();
    if unsafe { GetNetworkParams(info, &mut length) } != NO_ERROR {
        return Vec::new();
    }
    let mut resolvers = Vec::new();
    let mut server = unsafe { ptr::addr_of!((*info).DnsServerList) };
    while !server.is_null() {
        let text = unsafe { CStr::from_ptr((*server).IpAddress.String.as_ptr()) };
        if let Ok(value) = text.to_str()
            && let Ok(address) = value.parse::<IpAddr>()
            && !address.is_unspecified()
        {
            resolvers.push(SocketAddr::new(address, 53));
        }
        server = unsafe { (*server).Next };
    }
    resolvers
}

/// Operation name of a query that a resolver answered with a failure code.
const SERVER_FAILURE: &str = "DNS query";

/// Try each resolver in order; a timeout, I/O error or failure answer falls
/// through to the next.
async fn query_any(
    name: String,
    query_type: u16,
    resolvers: &[SocketAddr],
    timeout: Duration,
    cancellation: &CancellationToken,
) -> Result<Vec<String>, ProbeError> {
    let mut last_error = None;
    for resolver in resolvers {
        match query(name.clone(), query_type, *resolver, timeout, cancellation).await {
            Ok(records) => return Ok(records),
            Err(ProbeError::Cancelled) => return Err(ProbeError::Cancelled),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| ProbeError::Io {
        operation: "select DNS resolver",
        message: "no DNS resolver available".into(),
    }))
}

pub(crate) async fn reverse_name(
    address: IpAddr,
    resolvers: &[SocketAddr],
    timeout: Duration,
    cancellation: &CancellationToken,
) -> Result<Option<String>, ProbeError> {
    let name = reverse_pointer(address);
    match query_any(name, 12, resolvers, timeout, cancellation).await {
        Ok(records) => Ok(records.into_iter().next()),
        // Reverse zones are often broken; that is a missing name, not a failed trace.
        Err(ProbeError::Io {
            operation: SERVER_FAILURE,
            message,
        }) => {
            log::debug!("no reverse name for {address}: {message}");
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Whether an address can be announced on the Internet and so can have an ASN.
/// Private hops are not looked up, which also keeps them from being disclosed.
pub(crate) fn may_have_asn(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            let [first, second, ..] = address.octets();
            !(address.is_private()
                || address.is_loopback()
                || address.is_link_local()
                || address.is_unspecified()
                || (first == 100 && (64..128).contains(&second)))
        }
        IpAddr::V6(address) => {
            !(address.is_loopback()
                || address.is_unspecified()
                || address.is_unique_local()
                || address.is_unicast_link_local())
        }
    }
}

pub(crate) async fn lookup_asn(
    address: IpAddr,
    resolvers: &[SocketAddr],
    timeout: Duration,
    cancellation: &CancellationToken,
) -> Result<Option<String>, ProbeError> {
    let name = match address {
        IpAddr::V4(address) => format!(
            "{}.{}.{}.{}.origin.asn.cymru.com",
            address.octets()[3],
            address.octets()[2],
            address.octets()[1],
            address.octets()[0]
        ),
        IpAddr::V6(address) => {
            let nibbles = address
                .octets()
                .iter()
                .flat_map(|byte| [byte >> 4, byte & 0x0f])
                .collect::<Vec<_>>();
            format!(
                "{}.origin6.asn.cymru.com",
                nibbles
                    .iter()
                    .rev()
                    .map(|nibble| format!("{nibble:x}"))
                    .collect::<Vec<_>>()
                    .join(".")
            )
        }
    };
    query_any(name, 16, resolvers, timeout, cancellation)
        .await
        .map(|records| {
            records.into_iter().next().and_then(|text| {
                text.split('|')
                    .next()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
            })
        })
}

async fn query(
    name: String,
    query_type: u16,
    resolver: SocketAddr,
    timeout: Duration,
    cancellation: &CancellationToken,
) -> Result<Vec<String>, ProbeError> {
    let transaction = rand::random::<u16>();
    let request = build_query(transaction, &name, query_type)?;
    let bind = if resolver.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = tokio::select! {
        _ = cancellation.cancelled() => return Err(ProbeError::Cancelled),
        outcome = tokio::net::UdpSocket::bind(bind) => outcome
    }
    .map_err(|error| ProbeError::Io {
        operation: "bind DNS socket",
        message: error.to_string(),
    })?;
    tokio::select! {
        _ = cancellation.cancelled() => return Err(ProbeError::Cancelled),
        outcome = socket.connect(resolver) => outcome
    }
    .map_err(|error| ProbeError::Io {
        operation: "connect DNS socket",
        message: error.to_string(),
    })?;
    tokio::select! {
        _ = cancellation.cancelled() => return Err(ProbeError::Cancelled),
        outcome = socket.send(&request) => outcome
    }
    .map_err(|error| ProbeError::Io {
        operation: "send DNS query",
        message: error.to_string(),
    })?;
    let mut response = vec![0u8; 4096];
    let received = tokio::select! {
        _ = cancellation.cancelled() => return Err(ProbeError::Cancelled),
        outcome = tokio::time::timeout(timeout, socket.recv(&mut response)) => match outcome {
            Ok(Ok(received)) => received,
            Ok(Err(error)) => return Err(ProbeError::Io { operation: "receive DNS response", message: error.to_string() }),
            Err(_) => return Err(ProbeError::Io { operation: "receive DNS response", message: format!("timed out after {timeout:?} waiting for {resolver}") }),
        }
    };
    response.truncate(received);
    parse_response(transaction, query_type, &response)
}

fn build_query(transaction: u16, name: &str, query_type: u16) -> Result<Vec<u8>, ProbeError> {
    let mut packet = Vec::with_capacity(64);
    packet.extend_from_slice(&transaction.to_be_bytes());
    packet.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(ProbeError::InvalidPlan("invalid DNS query label".into()));
        }
        packet.push(label.len() as u8);
        packet.extend_from_slice(label.as_bytes());
    }
    packet.push(0);
    packet.extend_from_slice(&query_type.to_be_bytes());
    packet.extend_from_slice(&1u16.to_be_bytes());
    Ok(packet)
}

fn parse_response(
    transaction: u16,
    query_type: u16,
    bytes: &[u8],
) -> Result<Vec<String>, ProbeError> {
    if bytes.len() < 12 || u16::from_be_bytes([bytes[0], bytes[1]]) != transaction {
        return Err(dns_parse("header or transaction mismatch"));
    }
    match bytes[3] & 0x0f {
        0 => {}
        // NXDOMAIN: the name has no records.
        3 => return Ok(Vec::new()),
        code => {
            return Err(ProbeError::Io {
                operation: SERVER_FAILURE,
                message: format!("the resolver answered with failure code {code}"),
            });
        }
    }
    let questions = u16::from_be_bytes([bytes[4], bytes[5]]);
    let answers = u16::from_be_bytes([bytes[6], bytes[7]]);
    let mut offset = 12;
    for _ in 0..questions {
        offset = skip_name(bytes, offset)?;
        offset = offset
            .checked_add(4)
            .filter(|value| *value <= bytes.len())
            .ok_or_else(|| dns_parse("truncated question"))?;
    }
    let mut records = Vec::new();
    for _ in 0..answers {
        offset = skip_name(bytes, offset)?;
        if offset + 10 > bytes.len() {
            return Err(dns_parse("truncated answer"));
        }
        let record_type = u16::from_be_bytes([bytes[offset], bytes[offset + 1]]);
        let length = usize::from(u16::from_be_bytes([bytes[offset + 8], bytes[offset + 9]]));
        let data = offset + 10;
        if data + length > bytes.len() {
            return Err(dns_parse("truncated answer data"));
        }
        if record_type == query_type {
            match query_type {
                12 => {
                    let (_, name) = read_name(bytes, data, 0)?;
                    records.push(name);
                }
                16 => {
                    let mut cursor = data;
                    let end = data + length;
                    let mut text = String::new();
                    while cursor < end {
                        let part = usize::from(bytes[cursor]);
                        cursor += 1;
                        if cursor + part > end {
                            return Err(dns_parse("truncated TXT string"));
                        }
                        text.push_str(&String::from_utf8_lossy(&bytes[cursor..cursor + part]));
                        cursor += part;
                    }
                    records.push(text);
                }
                _ => {}
            }
        }
        offset = data + length;
    }
    Ok(records)
}

fn skip_name(bytes: &[u8], offset: usize) -> Result<usize, ProbeError> {
    read_name(bytes, offset, 0).map(|(next, _)| next)
}

fn read_name(bytes: &[u8], mut offset: usize, depth: u8) -> Result<(usize, String), ProbeError> {
    if depth > 16 {
        return Err(dns_parse("compression pointer loop"));
    }
    let mut labels = Vec::new();
    let mut next = None;
    loop {
        let length = *bytes
            .get(offset)
            .ok_or_else(|| dns_parse("truncated name"))?;
        if length & 0xc0 == 0xc0 {
            let low = *bytes
                .get(offset + 1)
                .ok_or_else(|| dns_parse("truncated compression pointer"))?;
            let pointer = (usize::from(length & 0x3f) << 8) | usize::from(low);
            next.get_or_insert(offset + 2);
            let (_, suffix) = read_name(bytes, pointer, depth + 1)?;
            if !suffix.is_empty() {
                labels.push(suffix);
            }
            break;
        }
        offset += 1;
        if length == 0 {
            break;
        }
        let end = offset + usize::from(length);
        if end > bytes.len() {
            return Err(dns_parse("truncated label"));
        }
        labels.push(String::from_utf8_lossy(&bytes[offset..end]).into_owned());
        offset = end;
    }
    Ok((next.unwrap_or(offset), labels.join(".")))
}

fn reverse_pointer(address: IpAddr) -> String {
    match address {
        IpAddr::V4(address) => format!(
            "{}.{}.{}.{}.in-addr.arpa",
            address.octets()[3],
            address.octets()[2],
            address.octets()[1],
            address.octets()[0]
        ),
        IpAddr::V6(address) => format!(
            "{}.ip6.arpa",
            address
                .octets()
                .iter()
                .flat_map(|byte| [byte >> 4, byte & 0x0f])
                .rev()
                .map(|nibble| format!("{nibble:x}"))
                .collect::<Vec<_>>()
                .join(".")
        ),
    }
}

fn dns_parse(message: &str) -> ProbeError {
    ProbeError::Io {
        operation: "parse DNS response",
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resolv_conf_yields_every_nameserver_in_order() {
        let text =
            "# c\nsearch example\nnameserver 192.0.2.1\nnameserver 2001:db8::2\nnameserver bogus\n";
        assert_eq!(
            parse_resolv_conf(text),
            [
                "192.0.2.1:53".parse().unwrap(),
                "[2001:db8::2]:53".parse().unwrap()
            ]
        );
    }
    #[test]
    fn resolv_conf_keeps_the_zone_of_link_local_nameservers() {
        let resolvers = parse_resolv_conf("nameserver fe80::1%1\nnameserver bogus%1\n");
        let [SocketAddr::V6(resolver)] = resolvers[..] else {
            panic!("expected one IPv6 resolver, got {resolvers:?}");
        };
        assert_eq!(resolver.scope_id(), 1);
        assert_eq!(resolver.port(), 53);
    }
    #[test]
    fn private_hops_are_never_looked_up() {
        for private in [
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "169.254.1.1",
            "127.0.0.1",
            "fe80::1",
            "fd00::1",
            "::1",
        ] {
            assert!(!may_have_asn(private.parse().unwrap()), "{private}");
        }
        for public in ["8.8.8.8", "100.128.0.1", "2001:4860:4860::8888"] {
            assert!(may_have_asn(public.parse().unwrap()), "{public}");
        }
    }
    #[test]
    fn only_nxdomain_means_that_no_record_exists() {
        let answer = |code: u8| {
            let mut response = build_query(7, "example.invalid", 12).unwrap();
            response[2] = 0x81;
            response[3] = 0x80 | code;
            parse_response(7, 12, &response)
        };
        assert!(answer(3).unwrap().is_empty());
        assert!(answer(2).is_err(), "SERVFAIL");
        assert!(answer(5).is_err(), "REFUSED");
    }
    #[test]
    fn parses_recorded_txt_fixture_and_ptr_names() {
        let mut response = build_query(0x1234, "8.8.8.8.origin.asn.cymru.com", 16).unwrap();
        response[2] = 0x81;
        response[3] = 0x80;
        response[6] = 0;
        response[7] = 1;
        response.extend_from_slice(&[0xc0, 0x0c, 0, 16, 0, 1, 0, 0, 0, 60, 0, 18, 17]);
        response.extend_from_slice(b"15169 | US | arin");
        assert_eq!(
            parse_response(0x1234, 16, &response).unwrap(),
            ["15169 | US | arin"]
        );
        assert_eq!(
            reverse_pointer("192.0.2.4".parse().unwrap()),
            "4.2.0.192.in-addr.arpa"
        );
        assert!(reverse_pointer(IpAddr::V6("2001:db8::1".parse().unwrap())).ends_with("ip6.arpa"));
    }
}
