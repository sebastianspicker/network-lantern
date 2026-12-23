use super::{
    begin_probe, cancelled_sample, elapsed_ms, is_udp_arrival, reply_sample, response_sample,
    timeout_sample, unreachable_sample,
};
use crate::{
    NativeAccess, ProbeError, ProbeIdentity, RoundParameters, Sample, SampleStatus, TcpTraceMode,
};
use lantern_packet::{
    AddressFamily, ParsedIcmp, ProbeKey, TransportProtocol, build_icmpv4_echo, build_icmpv6_echo,
    parse_icmp_response,
};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::{
    io,
    mem::MaybeUninit,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    os::windows::io::AsRawSocket,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

type ReceivedPacket = Option<(Vec<u8>, Option<IpAddr>)>;

/// How long one wait may block before cancellation is checked again.
const POLL_SLICE: Duration = Duration::from_millis(25);
const WSAEMSGSIZE: i32 = 10_040;

pub(super) fn probe_once(
    target: SocketAddr,
    identifier: u16,
    sequence: u16,
    ttl: Option<u8>,
    parameters: &RoundParameters,
    cancellation: &CancellationToken,
) -> Result<Sample, ProbeError> {
    let family = family(target.ip());
    let socket = RawSocket::new_icmp(family)?;
    if let Some(ttl) = ttl {
        socket.set_hop_limit(family, ttl)?;
    }
    socket.set_traffic_class(family, parameters.traffic_class)?;
    if parameters.dont_fragment {
        // IP_DONTFRAGMENT and IPV6_DONTFRAG share the value 14.
        let level = if family == AddressFamily::Ipv4 { 0 } else { 41 };
        set_windows_option(&socket.socket, level, 14, 1, "forbid probe fragmentation")?;
    }
    let payload = vec![0x4c; parameters.payload_size];
    let packet = match target.ip() {
        IpAddr::V4(_) => build_icmpv4_echo(identifier, sequence, &payload),
        IpAddr::V6(destination) => {
            let source = match source_for(target) {
                Ok(IpAddr::V6(source)) => source,
                Ok(IpAddr::V4(_)) => {
                    return Err(ProbeError::Io {
                        operation: "select IPv6 source",
                        message: "source family mismatch".into(),
                    });
                }
                Err(error) => return unsent_sample(sequence, "select IPv6 source", error),
            };
            build_icmpv6_echo(source, destination, identifier, sequence, &payload)
        }
    };
    let started = Instant::now();
    match begin_probe(cancellation, || {
        Ok(socket.send_to(&packet, with_port(target, 0)))
    })? {
        Ok(()) => {}
        // The probe exceeds the MTU of the local interface, which answers the
        // question a do-not-fragment probe asks.
        Err(error) if parameters.dont_fragment && error.raw_os_error() == Some(WSAEMSGSIZE) => {
            return Ok(unreachable_sample(sequence));
        }
        Err(error) => return unsent_sample(sequence, "send raw probe", error),
    }
    let key = ProbeKey::icmp(family, identifier, sequence);
    let deadline = started + parameters.timeout;
    while Instant::now() < deadline {
        if cancellation.is_cancelled() {
            return Ok(cancelled_sample(sequence));
        }
        let response = socket.next_response(&key, deadline, cancellation)?;
        if cancellation.is_cancelled() {
            return Ok(cancelled_sample(sequence));
        }
        if let Some(response) = response {
            return Ok(response_sample(sequence, response, elapsed_ms(started)));
        }
    }
    Ok(timeout_sample(sequence))
}

pub(super) fn udp_trace_probe(
    target: SocketAddr,
    ttl: u8,
    parameters: &RoundParameters,
    destination_port: u16,
    cancellation: &CancellationToken,
) -> Result<Sample, ProbeError> {
    let family = family(target.ip());
    let sequence = u16::from(ttl);
    let sender = UdpSocket::bind(unspecified(family))
        .map_err(|error| io_error("bind UDP trace socket", error))?;
    let source_port = sender
        .local_addr()
        .map_err(|error| io_error("read UDP source port", error))?
        .port();
    let listener = RawSocket::new_icmp(family)?;
    let reference = socket2::SockRef::from(&sender);
    match family {
        AddressFamily::Ipv4 => reference.set_ttl_v4(u32::from(ttl)),
        AddressFamily::Ipv6 => reference.set_unicast_hops_v6(u32::from(ttl)),
    }
    .map_err(|error| io_error("set UDP hop limit", error))?;
    set_socket_traffic_class(&reference, family, parameters.traffic_class)?;
    let payload = vec![0x4c; parameters.payload_size];
    let destination = with_port(target, destination_port);
    let started = Instant::now();
    if let Err(error) = begin_probe(cancellation, || Ok(sender.send_to(&payload, destination)))? {
        return unsent_sample(sequence, "send UDP trace probe", error);
    }
    let key = ProbeKey::ports(
        family,
        TransportProtocol::Udp,
        source_port,
        destination_port,
    );
    let deadline = started + parameters.timeout;
    while Instant::now() < deadline {
        if cancellation.is_cancelled() {
            return Ok(cancelled_sample(sequence));
        }
        let response = listener.next_response(&key, deadline, cancellation)?;
        if cancellation.is_cancelled() {
            return Ok(cancelled_sample(sequence));
        }
        if let Some(response) = response {
            let arrived =
                is_udp_arrival(target.ip(), response.kind, response.code, response.source);
            let mut sample = response_sample(sequence, response, elapsed_ms(started));
            if arrived {
                sample.status = SampleStatus::Reply;
            }
            return Ok(sample);
        }
    }
    Ok(timeout_sample(sequence))
}

pub(super) fn tcp_trace_probe(
    target: SocketAddr,
    ttl: u8,
    parameters: &RoundParameters,
    destination_port: u16,
    _identity: ProbeIdentity,
    cancellation: &CancellationToken,
) -> Result<Sample, ProbeError> {
    let family = family(target.ip());
    let sequence = u16::from(ttl);
    // Without raw ICMP access an unelevated trace detects only the destination.
    let icmp = match RawSocket::new_icmp(family) {
        Ok(socket) => Some(socket),
        Err(ProbeError::Permission { .. } | ProbeError::Unsupported { .. }) => None,
        Err(error) => return Err(error),
    };
    if let Some(icmp) = &icmp {
        icmp.socket
            .set_nonblocking(true)
            .map_err(|error| io_error("set ICMP listener nonblocking", error))?;
    }
    let connector = Socket::new(domain(family), Type::STREAM, Some(Protocol::TCP))
        .map_err(|error| io_error("open TCP trace socket", error))?;
    connector
        .bind(&SockAddr::from(unspecified(family)))
        .map_err(|error| io_error("bind TCP trace source port", error))?;
    // Windows supplies the TCP sequence number, so the source port it assigned
    // is the correlation identity for quoted TCP headers.
    let source_port = connector
        .local_addr()
        .map_err(|error| io_error("read TCP trace source port", error))?
        .as_socket()
        .map(|address| address.port())
        .ok_or_else(|| ProbeError::Io {
            operation: "read TCP trace source port",
            message: "socket has no IP address".into(),
        })?;
    connector
        .set_nonblocking(true)
        .map_err(|error| io_error("set TCP trace nonblocking", error))?;
    match family {
        AddressFamily::Ipv4 => connector.set_ttl_v4(ttl.into()),
        AddressFamily::Ipv6 => connector.set_unicast_hops_v6(ttl.into()),
    }
    .map_err(|error| io_error("set TCP trace hop limit", error))?;
    set_socket_traffic_class(&connector, family, parameters.traffic_class)?;
    let started = Instant::now();
    let destination = SockAddr::from(with_port(target, destination_port));
    match begin_probe(cancellation, || Ok(connector.connect(&destination)))? {
        Ok(()) => return Ok(reply_sample(sequence, target.ip(), elapsed_ms(started))),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        Err(error) => {
            return connect_error_sample(sequence, target.ip(), &error, elapsed_ms(started))
                .ok_or_else(|| io_error("start TCP trace connection", error));
        }
    }
    let key = ProbeKey::tcp(family, source_port, destination_port, None);
    let deadline = started + parameters.timeout;
    while Instant::now() < deadline {
        if cancellation.is_cancelled() {
            return Ok(cancelled_sample(sequence));
        }
        wait_ready(&connector, icmp.as_ref());
        if cancellation.is_cancelled() {
            return Ok(cancelled_sample(sequence));
        }
        if let Some(icmp) = &icmp
            && let Some(response) = icmp.next_response(&key, deadline, cancellation)?
        {
            return Ok(response_sample(sequence, response, elapsed_ms(started)));
        }
        if let Some(error) = connector
            .take_error()
            .map_err(|error| io_error("read TCP trace connection status", error))?
        {
            return connect_error_sample(sequence, target.ip(), &error, elapsed_ms(started))
                .ok_or_else(|| io_error("complete TCP trace connection", error));
        }
        if connector.peer_addr().is_ok() {
            return Ok(reply_sample(sequence, target.ip(), elapsed_ms(started)));
        }
    }
    Ok(timeout_sample(sequence))
}

/// Wait until the connection finishes, an ICMP message arrives or one slice
/// passes. The short sleep keeps a socket that stays ready from spinning, and
/// it is the whole wait should polling itself fail.
fn wait_ready(connector: &Socket, icmp: Option<&RawSocket>) {
    const POLLWRNORM: i16 = 0x0010;
    const POLLRDNORM: i16 = 0x0100;
    let mut fds = vec![PollFd {
        socket: connector.as_raw_socket() as usize,
        events: POLLWRNORM,
        revents: 0,
    }];
    if let Some(icmp) = icmp {
        fds.push(PollFd {
            socket: icmp.socket.as_raw_socket() as usize,
            events: POLLRDNORM,
            revents: 0,
        });
    }
    let ready = unsafe {
        WSAPoll(
            fds.as_mut_ptr(),
            fds.len() as u32,
            POLL_SLICE.as_millis() as i32,
        )
    };
    if ready != 0 && fds[0].revents == 0 {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// What a failed connection says about the path when no ICMP message explains
/// it: a refusal or reset comes from the target itself.
fn connect_error_sample(
    sequence: u16,
    target: IpAddr,
    error: &io::Error,
    elapsed_ms: f64,
) -> Option<Sample> {
    match error.kind() {
        io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionReset => {
            Some(reply_sample(sequence, target, elapsed_ms))
        }
        io::ErrorKind::TimedOut => Some(timeout_sample(sequence)),
        _ => is_route_error(error).then(|| unreachable_sample(sequence)),
    }
}

/// No route, link down, full queue or lost address: one unanswered probe.
fn is_route_error(error: &io::Error) -> bool {
    // WSAEADDRNOTAVAIL, WSAENETDOWN, WSAENETUNREACH, WSAENOBUFS, WSAEHOSTDOWN, WSAEHOSTUNREACH
    matches!(
        error.raw_os_error(),
        Some(10_049 | 10_050 | 10_051 | 10_055 | 10_064 | 10_065)
    )
}

fn unsent_sample(
    sequence: u16,
    operation: &'static str,
    error: io::Error,
) -> Result<Sample, ProbeError> {
    if is_route_error(&error) {
        Ok(unreachable_sample(sequence))
    } else {
        Err(io_error(operation, error))
    }
}

/// Report which native sockets this process may open. Each socket is opened and
/// immediately closed; no packet is sent.
pub fn native_access() -> NativeAccess {
    let opens = |domain, protocol| Socket::new(domain, Type::RAW, Some(protocol)).is_ok();
    let raw_icmpv4 = opens(Domain::IPV4, Protocol::ICMPV4);
    let raw_icmpv6 = opens(Domain::IPV6, Protocol::ICMPV6);
    let raw_ip_sender = opens(Domain::IPV4, Protocol::from(255));
    // Windows grants raw sockets only to elevated (administrator) tokens.
    let elevated = raw_icmpv4 || raw_icmpv6;
    NativeAccess {
        raw_icmpv4,
        raw_icmpv6,
        datagram_icmpv4: false,
        datagram_icmpv6: false,
        raw_ip_sender,
        tcp_trace_mode: TcpTraceMode::Connect,
        elevated: Some(elevated),
        windows_tcp_intermediate_hops: Some(elevated),
        traffic_class_supported: false,
    }
}

struct RawSocket {
    socket: Socket,
}
impl RawSocket {
    fn new_icmp(family: AddressFamily) -> Result<Self, ProbeError> {
        Self::new(
            family,
            if family == AddressFamily::Ipv4 {
                Protocol::ICMPV4
            } else {
                Protocol::ICMPV6
            },
        )
    }
    fn new(family: AddressFamily, protocol: Protocol) -> Result<Self, ProbeError> {
        let socket = Socket::new(domain(family), Type::RAW, Some(protocol))
            .map_err(|error| io_error("open raw socket", error))?;
        // Winsock refuses to receive on a socket that was neither bound nor sent from.
        socket
            .bind(&SockAddr::from(unspecified(family)))
            .map_err(|error| io_error("bind raw socket", error))?;
        socket
            .set_read_timeout(Some(POLL_SLICE))
            .map_err(|error| io_error("set raw socket timeout", error))?;
        Ok(Self { socket })
    }

    /// The next received ICMP message that answers or quotes the probe `key`,
    /// or `None` once nothing more is waiting. Unrelated messages can arrive
    /// without a pause, so the deadline and a cancellation end the search too.
    fn next_response(
        &self,
        key: &ProbeKey,
        deadline: Instant,
        cancellation: &CancellationToken,
    ) -> Result<Option<ParsedIcmp>, ProbeError> {
        while Instant::now() < deadline
            && !cancellation.is_cancelled()
            && let Some((bytes, source)) = self.receive()?
        {
            if let Ok(mut response) = parse_icmp_response(&bytes, key.family)
                && response.correlates(key)
            {
                response.source = response.source.or(source);
                return Ok(Some(response));
            }
        }
        Ok(None)
    }
    fn set_hop_limit(&self, family: AddressFamily, ttl: u8) -> Result<(), ProbeError> {
        match family {
            AddressFamily::Ipv4 => self.socket.set_ttl_v4(ttl.into()),
            AddressFamily::Ipv6 => self.socket.set_unicast_hops_v6(ttl.into()),
        }
        .map_err(|error| io_error("set hop limit", error))
    }
    fn set_traffic_class(
        &self,
        family: AddressFamily,
        value: Option<u8>,
    ) -> Result<(), ProbeError> {
        set_socket_traffic_class(&self.socket, family, value)
    }
    fn send_to(&self, bytes: &[u8], target: SocketAddr) -> io::Result<()> {
        if self.socket.send_to(bytes, &SockAddr::from(target))? == bytes.len() {
            Ok(())
        } else {
            Err(io::Error::other("short write"))
        }
    }
    fn receive(&self) -> Result<ReceivedPacket, ProbeError> {
        let mut buffer = vec![MaybeUninit::<u8>::uninit(); 65_535];
        match self.socket.recv_from(&mut buffer) {
            Ok((length, source)) => {
                let bytes =
                    unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), length) }
                        .to_vec();
                Ok(Some((
                    bytes,
                    source.as_socket().map(|address| address.ip()),
                )))
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(io_error("receive raw response", error)),
        }
    }
}

fn set_socket_traffic_class(
    socket: &Socket,
    family: AddressFamily,
    value: Option<u8>,
) -> Result<(), ProbeError> {
    let Some(value) = value else {
        return Ok(());
    };
    // Windows accepts these options but ignores them unless QoS policy allows
    // user-set TOS; `native_access()` reports `traffic_class_supported: false`.
    match family {
        AddressFamily::Ipv4 => socket
            .set_tos_v4(value.into())
            .map_err(|error| io_error("set IPv4 traffic class", error)),
        AddressFamily::Ipv6 => {
            set_windows_option(socket, 41, 39, value.into(), "set IPv6 traffic class")
        }
    }
}
fn set_windows_option(
    socket: &Socket,
    level: i32,
    option: i32,
    value: i32,
    operation: &'static str,
) -> Result<(), ProbeError> {
    let status = unsafe {
        setsockopt(
            socket.as_raw_socket() as usize,
            level,
            option,
            (&raw const value).cast(),
            std::mem::size_of::<i32>() as i32,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(ProbeError::Io {
            operation,
            message: format!("WinSock error {}", unsafe { WSAGetLastError() }),
        })
    }
}
fn family(address: IpAddr) -> AddressFamily {
    if address.is_ipv4() {
        AddressFamily::Ipv4
    } else {
        AddressFamily::Ipv6
    }
}
fn domain(family: AddressFamily) -> Domain {
    if family == AddressFamily::Ipv4 {
        Domain::IPV4
    } else {
        Domain::IPV6
    }
}
fn unspecified(family: AddressFamily) -> SocketAddr {
    match family {
        AddressFamily::Ipv4 => SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0),
        AddressFamily::Ipv6 => SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 0),
    }
}
fn with_port(mut address: SocketAddr, port: u16) -> SocketAddr {
    address.set_port(port);
    address
}

fn source_for(mut target: SocketAddr) -> io::Result<IpAddr> {
    let socket = UdpSocket::bind(unspecified(family(target.ip())))?;
    target.set_port(9);
    socket.connect(target)?;
    Ok(socket.local_addr()?.ip())
}

fn io_error(operation: &'static str, error: io::Error) -> ProbeError {
    if error.kind() == io::ErrorKind::PermissionDenied {
        ProbeError::Permission {
            operation,
            message: error.to_string(),
        }
    } else {
        ProbeError::Io {
            operation,
            message: error.to_string(),
        }
    }
}

/// `WSAPOLLFD`
#[repr(C)]
struct PollFd {
    socket: usize,
    events: i16,
    revents: i16,
}

#[link(name = "Ws2_32")]
unsafe extern "system" {
    fn WSAPoll(fds: *mut PollFd, count: u32, timeout: i32) -> i32;
    fn setsockopt(socket: usize, level: i32, option: i32, value: *const i8, length: i32) -> i32;
    fn WSAGetLastError() -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icmp_listener_reports_silence_instead_of_an_unbound_socket_error() {
        match RawSocket::new_icmp(AddressFamily::Ipv4) {
            Ok(listener) => {
                let key = ProbeKey::icmp(AddressFamily::Ipv4, 1, 1);
                let deadline = Instant::now() + Duration::from_secs(1);
                assert!(
                    listener
                        .next_response(&key, deadline, &CancellationToken::new())
                        .unwrap()
                        .is_none()
                );
            }
            Err(ProbeError::Permission { .. }) => {}
            Err(error) => panic!("{error}"),
        }
    }
}
