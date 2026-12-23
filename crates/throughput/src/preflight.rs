//! Throughput connectivity checks, separately recorded from throughput measurements.
use crate::{IpVersion, SuiteConfig};
use lantern_contracts::{Error, ErrorCategory};
use lantern_packet::AddressFamily;
use lantern_path_io::{RoundParameters, SampleStatus};
use serde_json::{Value, json};
use std::{net::IpAddr, time::Duration};
use tokio_util::sync::CancellationToken;

pub async fn preflight_check(
    config: &SuiteConfig,
    cancel: &CancellationToken,
) -> Result<(IpAddr, Value), Error> {
    let child = cancel.child_token();
    let _guard = child.clone().drop_guard();
    let families = match config.ip_version {
        IpVersion::Ipv4 => vec![AddressFamily::Ipv4],
        IpVersion::Ipv6 => vec![AddressFamily::Ipv6],
        IpVersion::Auto => vec![AddressFamily::Ipv4, AddressFamily::Ipv6],
    };
    let timeout = Duration::from_millis(config.connect_timeout_ms);
    let mut selected = None;
    let mut attempts = Vec::new();
    let mut prerequisite_error = None;
    for family in families {
        let address = tokio::select! {_ = child.cancelled()=>return Err(cancelled()), value=tokio::time::timeout(timeout,lantern_path_io::resolve_target_scoped(&config.target,family,&child))=>match value {
            Ok(Ok(address))=>address,
            Ok(Err(error))=>{attempts.push(error.to_string());continue;}
            Err(_)=>{attempts.push(format!("{family:?} name resolution timed out after {} ms",config.connect_timeout_ms));continue;}
        }};
        if !config.skip_reachability_check {
            let token = child.clone();
            let samples = tokio::task::spawn_blocking(move || {
                lantern_path_io::ping_scoped_with_ttl(
                    address,
                    1,
                    Some(128),
                    &parameters(32, false, Duration::from_secs(4)),
                    &token,
                )
            })
            .await
            .map_err(|e| Error::new(ErrorCategory::Internal, e.to_string()))?;
            match samples {
                Ok(samples) if samples.iter().any(|s| s.status == SampleStatus::Reply) => (),
                Err(lantern_path_io::ProbeError::Permission { .. }) => {
                    prerequisite_error = Some(Error::new(
                        ErrorCategory::Permission,
                        "Native ICMP requires platform authorization; register the helper or explicitly skip reachability checks",
                    ));
                    continue;
                }
                Err(lantern_path_io::ProbeError::Unsupported { message, .. }) => {
                    prerequisite_error = Some(Error::new(ErrorCategory::Prerequisite, message));
                    continue;
                }
                result => {
                    attempts.push(format!("ICMP to {}: {}", address.ip(), describe(result)));
                    continue;
                }
            }
        }
        selected = Some(address);
        break;
    }
    if child.is_cancelled() {
        return Err(cancelled());
    }
    let mut target =
        selected.ok_or_else(|| {
            prerequisite_error.unwrap_or_else(|| Error::new(
            ErrorCategory::Connectivity,
            format!(
                "Reachability failed; skip_reachability_check permits TCP-only networks. {}",
                attempts.join("; ")
            ),
        ))
        })?;
    let address = target.ip();
    target.set_port(config.port);
    if !lantern_path_io::test_tcp_scoped(target, timeout, &child)
        .await
        .map_err(|e| Error::new(ErrorCategory::Connectivity, format!("{target}: {e}")))?
    {
        return Err(Error::new(
            ErrorCategory::Connectivity,
            format!(
                "iperf3 TCP port {} on {address} is not reachable; check that the server is running and the port is not blocked",
                config.port
            ),
        ));
    }
    let trace_token = child.child_token();
    let _trace_guard = trace_token.clone().drop_guard();
    let token = trace_token.clone();
    let trace = tokio::task::spawn_blocking(move || {
        lantern_path_io::trace_scoped(
            target,
            1,
            &parameters(32, false, Duration::from_secs(1)),
            &token,
        )
    });
    let trace = tokio::select! {_ = child.cancelled()=>return Err(cancelled()), value=tokio::time::timeout(Duration::from_secs(10),trace)=>match value {
        Ok(Ok(Ok(hops)))=>json!({"hops":hops}),
        result=>{trace_token.cancel();json!({"error":match result {
            Ok(Ok(Err(error)))=>error.to_string(),
            Ok(Err(error))=>error.to_string(),
            _=>"trace timed out after 10 s".into(),
        }})}
    }};
    let mut mtu = Vec::new();
    if !config.disable_mtu_probe {
        for size in &config.mtu_sizes {
            if child.is_cancelled() {
                return Err(cancelled());
            }
            let size = *size;
            if address.is_ipv6() {
                // The sizes are IPv4 payloads: 1472 bytes fill a 1500-byte packet there, but not with the longer IPv6 header.
                mtu.push(json!({"payload_size":size,"succeeded":false,"error":"MTU probing is not supported for IPv6 targets"}));
                continue;
            }
            let token = child.clone();
            let result = tokio::task::spawn_blocking(move || {
                lantern_path_io::ping_scoped_with_ttl(
                    target,
                    4,
                    Some(128),
                    &parameters(usize::from(size), address.is_ipv4(), Duration::from_secs(4)),
                    &token,
                )
            })
            .await
            .map_err(|e| Error::new(ErrorCategory::Internal, e.to_string()))?;
            match result {
                Ok(samples)=>mtu.push(json!({"payload_size":size,"succeeded":samples.iter().any(|s|s.status==SampleStatus::Reply),"samples":samples})),
                Err(error)=>mtu.push(json!({"payload_size":size,"succeeded":false,"error":error.to_string()})),
            }
        }
    }
    Ok((
        address,
        json!({"target":config.target,"address":address,"reachability_skipped":config.skip_reachability_check,"tcp_port":config.port,"tcp_reachable":true,"trace":trace,"mtu_probe_disabled":config.disable_mtu_probe,"mtu":mtu}),
    ))
}
fn parameters(payload_size: usize, dont_fragment: bool, timeout: Duration) -> RoundParameters {
    RoundParameters {
        payload_size,
        dont_fragment,
        timeout,
        max_hops: 5,
        traffic_class: None,
    }
}
/// What an unanswered reachability ping observed, in words.
fn describe(result: Result<Vec<lantern_path_io::Sample>, lantern_path_io::ProbeError>) -> String {
    let samples = match result {
        Ok(samples) => samples,
        Err(error) => return error.to_string(),
    };
    match samples.first() {
        Some(sample) if sample.status == SampleStatus::Timeout => "no reply within 4 s".into(),
        Some(sample) => match sample.hop {
            Some(hop) => format!("unreachable, reported by {hop}"),
            None => "no route from this host".into(),
        },
        None => "no probe was sent".into(),
    }
}
fn cancelled() -> Error {
    Error::new(ErrorCategory::Cancelled, "Connectivity checks cancelled")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_reachability_is_described_in_words() {
        let sample = |status, hop: Option<&str>| lantern_path_io::Sample {
            sequence: 0,
            hop: hop.map(|hop| hop.parse().unwrap()),
            elapsed_ms: None,
            status,
            next_hop_mtu: None,
            mpls: Vec::new(),
        };
        let silent = describe(Ok(vec![sample(SampleStatus::Timeout, None)]));
        assert_eq!(silent, "no reply within 4 s");
        let rejected = describe(Ok(vec![sample(
            SampleStatus::Unreachable,
            Some("192.0.2.1"),
        )]));
        assert_eq!(rejected, "unreachable, reported by 192.0.2.1");
    }
}
