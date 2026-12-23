use super::*;
use std::collections::HashSet;

pub(super) fn build_result(
    spec: TestSpec,
    attempts: u8,
    elapsed: Duration,
    outcomes: Vec<StreamOutcome>,
    server_result: Value,
) -> Result<TestResult> {
    let streams = server_result
        .get("streams")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("Missing streams array"))?;
    if streams.len() != outcomes.len() {
        return Err(bad("Peer stream count does not match established streams"));
    }
    let mut ids = HashSet::new();
    let mut remote_bytes = 0u64;
    let mut remote_rate = 0.0;
    let mut retransmits = None;
    for stream in streams {
        let id = integer(stream, "id")?;
        if !ids.insert(id) || !outcomes.iter().any(|o| o.id as u64 == id) {
            return Err(bad("Unknown or duplicate stream ID"));
        }
        let bytes = integer(stream, "bytes")?;
        remote_bytes = remote_bytes
            .checked_add(bytes)
            .ok_or_else(|| bad("Peer byte count overflow"))?;
        let start = number(stream, "start_time")?;
        let end = number(stream, "end_time")?;
        if end <= start {
            return Err(bad("Non-positive peer measurement duration"));
        }
        remote_rate += bytes as f64 * 8.0 / (end - start) / 1_000_000.0;
        if let Some(value) = stream
            .get("retransmits")
            .and_then(Value::as_i64)
            .filter(|n| *n >= 0)
        {
            retransmits = Some(
                retransmits
                    .unwrap_or(0u64)
                    .checked_add(value as u64)
                    .ok_or_else(|| bad("Retransmit counter overflow"))?,
            );
        }
        if spec.protocol == Protocol::Udp {
            let packets = integer(stream, "packets")?;
            let errors = integer(stream, "errors")?;
            if errors > packets {
                return Err(bad("Peer loss count exceeds packets"));
            }
            number(stream, "jitter")?;
        }
    }
    let sum_bytes = |sender| {
        outcomes
            .iter()
            .filter(|o| o.sender == sender)
            .try_fold(0u64, |sum, o| {
                sum.checked_add(o.bytes)
                    .ok_or_else(|| bad("Local byte count overflow"))
            })
    };
    let sum_rate = |sender| {
        outcomes
            .iter()
            .filter(|o| o.sender == sender)
            .try_fold(0.0, |sum, o| {
                if !o.duration_seconds.is_finite() || o.duration_seconds <= 0.0 {
                    return Err(bad("Invalid local measurement duration"));
                }
                Ok(sum + o.bytes as f64 * 8.0 / o.duration_seconds / 1_000_000.0)
            })
    };
    let (bytes_sent, bytes_received, tx_mbps, rx_mbps) = match spec.direction {
        Direction::Tx => (
            sum_bytes(true)?,
            remote_bytes,
            Some(sum_rate(true)?),
            Some(remote_rate),
        ),
        Direction::Rx => (
            remote_bytes,
            sum_bytes(false)?,
            Some(remote_rate),
            Some(sum_rate(false)?),
        ),
        Direction::Bidirectional => (
            sum_bytes(true)?,
            sum_bytes(false)?,
            Some(sum_rate(true)?),
            Some(sum_rate(false)?),
        ),
    };
    let UdpMetrics {
        loss_pct,
        loss_scope,
        jitter_ms,
    } = udp_metrics(&spec, &outcomes, streams)?;
    let mut unavailable_metrics = Vec::new();
    if spec.omit_secs > 0 && loss_scope == Some("whole_run") {
        unavailable_metrics.push("Post-omission receiver loss: iperf3 control results omit the receiver's warm-up loss baseline".into());
    }
    unavailable_metrics.extend(unseen_tail(&spec, &outcomes, streams)?);
    if spec.protocol == Protocol::Tcp && retransmits.is_none() {
        unavailable_metrics.push("TCP sender retransmit counter not supplied by the peer".into());
    }
    let encoded = serde_json::to_string(&server_result)?;
    let (server_result, server_result_truncated) = bounded_diagnostic(&encoded, 16 * 1024);
    Ok(TestResult {
        spec,
        attempts,
        elapsed_ms: elapsed.as_millis().min(u64::MAX as u128) as u64,
        bytes_sent,
        bytes_received,
        tx_mbps,
        rx_mbps,
        retransmits,
        loss_pct,
        loss_scope: loss_scope.map(Into::into),
        jitter_ms,
        server_result,
        server_result_truncated,
        unavailable_metrics,
    })
}
fn bad(message: &str) -> ThroughputError {
    ThroughputError::MalformedResult(message.into())
}
fn integer(value: &Value, key: &str) -> Result<u64> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| bad(&format!("Invalid {key} counter")))
}
fn number(value: &Value, key: &str) -> Result<f64> {
    value
        .get(key)
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n >= 0.0)
        .ok_or_else(|| bad(&format!("Invalid {key} metric")))
}
pub(super) fn bounded_diagnostic(text: &str, maximum: usize) -> (String, bool) {
    if text.len() <= maximum {
        return (text.into(), false);
    }
    let mut end = maximum;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].into(), true)
}
#[derive(Default)]
struct UdpMetrics {
    loss_pct: Option<f64>,
    loss_scope: Option<&'static str>,
    jitter_ms: Option<f64>,
}

fn datagrams<'a>(mut streams: impl Iterator<Item = &'a Value>, key: &str) -> Result<u64> {
    streams.try_fold(0u64, |sum, stream| {
        sum.checked_add(integer(stream, key)?)
            .ok_or_else(|| bad("Datagram count overflow"))
    })
}

/// Loss as a percentage. A receiver that saw nothing cannot count what it
/// missed, so datagrams known to be sent then make the loss complete.
fn loss_percent(errors: u64, packets: u64, sent_unseen: bool) -> Option<f64> {
    if packets > 0 {
        Some(errors as f64 * 100.0 / packets as f64)
    } else {
        sent_unseen.then_some(100.0)
    }
}

/// The receiver counts up to the last datagram it saw. When the path fails during
/// a test, the rest is missing from the loss, so the result says how much that is.
fn unseen_tail(
    spec: &TestSpec,
    local: &[StreamOutcome],
    remote: &[Value],
) -> Result<Option<String>> {
    if spec.protocol != Protocol::Udp || spec.direction != Direction::Tx {
        return Ok(None);
    }
    let sent = local
        .iter()
        .map(|outcome| outcome.wire_packets)
        .sum::<u64>();
    let seen = datagrams(remote.iter(), "packets")?;
    // Datagrams still under way when the test ends are normal.
    let unseen = sent.saturating_sub(seen);
    Ok((seen > 0 && unseen > sent / 10).then(|| {
        format!("Loss after the last datagram the server saw: {unseen} of {sent} sent datagrams are not counted")
    }))
}

fn udp_metrics(spec: &TestSpec, local: &[StreamOutcome], remote: &[Value]) -> Result<UdpMetrics> {
    if spec.protocol != Protocol::Udp {
        return Ok(UdpMetrics::default());
    }
    if spec.direction != Direction::Tx {
        let received = || local.iter().filter(|outcome| !outcome.sender);
        let packets = received().map(|outcome| outcome.packets).sum::<u64>();
        let errors = received().map(|outcome| outcome.errors).sum::<u64>();
        let seen = received().map(|outcome| outcome.wire_packets).sum::<u64>();
        let peers = remote.iter().filter(|stream| {
            let id = stream.get("id").and_then(Value::as_u64);
            received().any(|outcome| id == Some(outcome.id as u64))
        });
        let sent = datagrams(peers, "packets")?;
        return Ok(UdpMetrics {
            loss_pct: loss_percent(errors, packets, sent > seen),
            loss_scope: Some("post_omit"),
            jitter_ms: received()
                .map(|outcome| outcome.jitter_seconds * 1000.0)
                .reduce(f64::max),
        });
    }
    let mut packets = datagrams(remote.iter(), "packets")?;
    let mut errors = datagrams(remote.iter(), "errors")?;
    // Newer servers report how much of both counters belongs to the warm-up.
    let baseline = |key| {
        remote
            .iter()
            .map(|stream| stream.get(key).and_then(Value::as_u64))
            .try_fold(0u64, |sum, value| sum.checked_add(value?))
    };
    let mut loss_scope = "whole_run";
    if let (Some(omitted_packets), Some(omitted_errors)) =
        (baseline("omitted_packets"), baseline("omitted_errors"))
    {
        packets = packets
            .checked_sub(omitted_packets)
            .ok_or_else(|| bad("Peer warm-up count exceeds packets"))?;
        // A warm-up datagram that arrives late lowers the error count again.
        errors = errors.saturating_sub(omitted_errors).min(packets);
        loss_scope = "post_omit";
    }
    let sent = local.iter().any(|outcome| outcome.packets > 0);
    let jitter = remote
        .iter()
        .map(|stream| number(stream, "jitter"))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .reduce(f64::max);
    Ok(UdpMetrics {
        loss_pct: loss_percent(errors, packets, sent),
        loss_scope: Some(loss_scope),
        jitter_ms: jitter.map(|jitter| jitter * 1000.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn spec() -> TestSpec {
        crate::plan(
            &crate::SuiteConfig {
                target: "127.0.0.1".into(),
                single_test: true,
                ..Default::default()
            },
            Default::default(),
        )
        .unwrap()
        .tests()
        .next()
        .unwrap()
    }
    fn local() -> Vec<StreamOutcome> {
        vec![StreamOutcome {
            id: 1,
            sender: true,
            bytes: 1_000_000,
            packets: 0,
            errors: 0,
            jitter_seconds: 0.0,
            duration_seconds: 2.0,
            wire_packets: 0,
            wire_errors: 0,
        }]
    }
    #[test]
    fn rates_use_measured_local_and_peer_time() {
        let result=build_result(spec(),1,Duration::from_secs(12),local(),json!({"streams":[{"id":1,"bytes":900000,"start_time":0,"end_time":3,"retransmits":-1}]})).unwrap();
        assert_eq!(result.tx_mbps, Some(4.0));
        assert_eq!(result.rx_mbps, Some(2.4));
        assert_eq!(result.retransmits, None);
    }
    fn udp_spec(direction: Direction) -> TestSpec {
        TestSpec {
            protocol: Protocol::Udp,
            direction,
            omit_secs: 1,
            ..spec()
        }
    }
    fn udp_local(sender: bool, packets: u64, wire_packets: u64) -> Vec<StreamOutcome> {
        vec![StreamOutcome {
            sender,
            packets,
            wire_packets,
            ..local().remove(0)
        }]
    }
    fn peer(packets: u64, errors: u64) -> Value {
        json!({"id":1,"bytes":0,"packets":packets,"errors":errors,"jitter":0,"start_time":0,"end_time":10})
    }
    fn measure(direction: Direction, local: Vec<StreamOutcome>, peer: Value) -> TestResult {
        let server = json!({"streams":[peer]});
        build_result(
            udp_spec(direction),
            1,
            Duration::from_secs(12),
            local,
            server,
        )
        .unwrap()
    }
    #[test]
    fn a_udp_test_that_loses_every_datagram_reports_full_loss() {
        let sent = measure(Direction::Tx, udp_local(true, 900, 1000), peer(0, 0));
        assert_eq!(sent.loss_pct, Some(100.0));
        let received = measure(Direction::Rx, udp_local(false, 0, 0), peer(1000, 0));
        assert_eq!(received.loss_pct, Some(100.0));
        // Nothing was sent, so there is no loss to report.
        let idle = measure(Direction::Tx, udp_local(true, 0, 0), peer(0, 0));
        assert_eq!(idle.loss_pct, None);
    }
    #[test]
    fn warm_up_loss_is_excluded_when_the_peer_reports_its_baseline() {
        let mut stream = peer(94_178, 5_000);
        let whole = measure(
            Direction::Tx,
            udp_local(true, 85_616, 94_178),
            stream.clone(),
        );
        assert_eq!(whole.loss_scope.as_deref(), Some("whole_run"));
        assert!(whole.loss_pct.unwrap() > 5.0);
        assert_eq!(whole.unavailable_metrics.len(), 1);

        stream["omitted_packets"] = 8_562.into();
        stream["omitted_errors"] = 5_000.into();
        let measured = measure(Direction::Tx, udp_local(true, 85_616, 94_178), stream);
        assert_eq!(measured.loss_pct, Some(0.0));
        assert_eq!(measured.loss_scope.as_deref(), Some("post_omit"));
        assert!(measured.unavailable_metrics.is_empty());
    }
    #[test]
    fn a_warm_up_datagram_that_arrives_late_keeps_the_result() {
        let mut stream = peer(1_000, 0);
        stream["omitted_packets"] = 100.into();
        stream["omitted_errors"] = 1.into();
        let measured = measure(Direction::Tx, udp_local(true, 900, 1_000), stream);
        assert_eq!(measured.loss_pct, Some(0.0));
    }
    #[test]
    fn a_path_that_fails_during_the_test_is_noted() {
        let mut stream = peer(200, 0);
        stream["omitted_packets"] = 100.into();
        stream["omitted_errors"] = 0.into();
        let measured = measure(Direction::Tx, udp_local(true, 900, 1_000), stream);
        assert_eq!(measured.loss_pct, Some(0.0));
        assert!(measured.unavailable_metrics[0].contains("800 of 1000"));
    }
    #[test]
    fn malformed_peer_results_fail() {
        for result in [
            json!({}),
            json!({"streams":[]}),
            json!({"streams":[{"id":9,"bytes":1,"start_time":0,"end_time":1}]}),
            json!({"streams":[{"id":1,"bytes":-1,"start_time":0,"end_time":1}]}),
            json!({"streams":[{"id":1,"bytes":1,"start_time":1,"end_time":0}]}),
        ] {
            assert!(build_result(spec(), 1, Duration::from_secs(1), local(), result).is_err());
        }
    }
}
