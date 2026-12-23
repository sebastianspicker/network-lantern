//! Runs one reserved request and publishes its measurement records and summary.
use crate::{
    application::{count, plan_request, throughput, tuning},
    errors::{helper_error, internal, throughput_error, tuning_error},
    manager::RunManager,
    path_config,
    request::{Capability, Request, request},
};
use lantern_contracts::{Error, ErrorCategory, Provenance, RECORD_VERSION, Result, exit, now};
use lantern_platform::{REPORT_LIMIT, atomic_json};
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::HashSet, path::Path};
use tokio_util::sync::CancellationToken;

/// `summary.json`; fields are declared in serialized key order.
#[derive(Serialize)]
struct Summary<'a> {
    completed_utc: String,
    counts: Counts,
    elapsed_seconds: f64,
    exit_code: u8,
    plan: &'a Value,
    provenance: Provenance,
    run_id: &'a str,
    schema_version: u32,
    status: &'static str,
    threshold_breach_count: u64,
    timestamp: &'a str,
    warnings: &'a [String],
}
#[derive(Serialize)]
struct Counts {
    failed: u64,
    planned: u64,
    skipped: u64,
    succeeded: u64,
    total: u64,
}

pub async fn execute_request_with_exit_code(
    value: &Value,
    out: &Path,
    manager: &RunManager,
    cancel: &CancellationToken,
    code: &std::sync::atomic::AtomicU8,
) -> Result<(Value, u8)> {
    let preview = plan_request(value)?;
    precheck(&request(value)?, &preview)?;
    let handle = manager.begin(count(&preview))?;
    execute_prepared_with_exit_code(value, out, handle, cancel, code).await
}

pub fn reserve_request(value: &Value, manager: &RunManager) -> Result<crate::manager::RunHandle> {
    let preview = plan_request(value)?;
    precheck(&request(value)?, &preview)?;
    manager.begin(count(&preview))
}

/// Rejects requests that must not create a run: changed reviewed plans and unsupported hosts.
fn precheck(req: &Request, preview: &Value) -> Result<()> {
    let reviewed = preview["authorization"]["reviewed_operation_hash"].as_str();
    match (&req.expected_operation_hash, reviewed) {
        (Some(_), None) => {
            return Err(Error::validation(
                "A reviewed operation hash applies only to tuning plans",
            ));
        }
        (Some(expected), Some(reviewed)) if !expected.eq_ignore_ascii_case(reviewed) => {
            return Err(Error::validation("Plan changed since it was reviewed"));
        }
        (None, Some(_)) if cfg!(windows) => {
            return Err(Error::validation(
                "Tuning execution requires the reviewed_operation_hash from the plan preview \
                 (CLI: --expect-hash <HASH> from --dry-run)",
            ));
        }
        _ => {}
    }
    let tuning_step = preview["steps"]
        .as_array()
        .is_some_and(|steps| steps.iter().any(|step| step["capability"] == "tuning"));
    if (req.capability == Capability::Tuning || tuning_step) && !cfg!(windows) {
        return Err(Error::validation(format!(
            "Windows tuning cannot run on {}; no run was created",
            std::env::consts::OS
        )));
    }
    Ok(())
}

/// Whether any stage reached the target itself; a router answering a trace hop does not count.
fn basic_reached_target(result: &lantern_path_basic::BasicRunResult) -> bool {
    result
        .ping
        .iter()
        .any(|sample| sample.status == lantern_path_io::SampleStatus::Reply)
        || result.trace.iter().any(|hop| {
            // A target that only rejects probes ends the path but answered nothing.
            hop.reached_destination
                && !hop
                    .samples
                    .iter()
                    .any(|sample| sample.status == lantern_path_io::SampleStatus::Unreachable)
        })
        || result.tcp_443_ok
}

/// Under `sudo` a relative folder would leave root-owned results, and a lock file
/// that blocks every later run without `sudo`, wherever the shell happens to be.
fn check_output(out: &Path, elevated: bool) -> Result<()> {
    if cfg!(unix) && elevated && !out.is_absolute() {
        return Err(Error::validation(format!(
            "Runs with root rights need an absolute output folder; '{}' is relative (CLI: --out /absolute/path)",
            out.display()
        )));
    }
    Ok(())
}

/// Whether a UDP ramp has found its limit: loss above the threshold.
fn ramp_saturated(loss_pct: Option<f64>, threshold_pct: f64) -> bool {
    loss_pct.is_some_and(|loss| loss > threshold_pct)
}

pub async fn execute_prepared(
    value: &Value,
    out: &Path,
    handle: crate::manager::RunHandle,
) -> Result<(Value, u8)> {
    execute_prepared_with_exit_code(
        value,
        out,
        handle,
        &CancellationToken::new(),
        &std::sync::atomic::AtomicU8::new(exit::CANCELLED),
    )
    .await
}

async fn execute_prepared_with_exit_code(
    value: &Value,
    out: &Path,
    handle: crate::manager::RunHandle,
    cancel: &CancellationToken,
    cancel_code: &std::sync::atomic::AtomicU8,
) -> Result<(Value, u8)> {
    let preview = plan_request(value)?;
    let req = request(value)?;
    precheck(&req, &preview)?;
    check_output(out, lantern_platform::is_elevated()?)?;
    let total = count(&preview);
    let run_id = handle.run_id.clone();
    let started = now();
    let elapsed = std::time::Instant::now();
    let root = out.join(&run_id);
    let lock_path = out.join(".measurement.lock");
    let _lock = lantern_platform::SidecarLock::acquire(&lock_path, std::time::Duration::ZERO)
        .map_err(|error| match error.category {
            ErrorCategory::Busy => Error::new(
                ErrorCategory::Busy,
                format!("Another measurement is writing to {}", out.display()),
            ),
            _ => error,
        })?;
    std::fs::create_dir_all(&root)?;
    lantern_platform::check_path(&root)?;
    let run_log = (log::max_level() != log::LevelFilter::Off)
        .then(|| crate::run_log::RunLog::open(&root.join("run.log")));
    log::info!(
        "run {run_id} accepted: capability={} strict={} planned={total}",
        req.capability.as_str(),
        req.strict
    );
    let engine_cancel = handle.cancel.clone();
    if cancel.is_cancelled() {
        engine_cancel.cancel();
    }
    let external = cancel.clone();
    let relay_token = engine_cancel.clone();
    let relay = tokio::spawn(async move {
        external.cancelled().await;
        relay_token.cancel();
    });
    let mut execution = Execution {
        native: crate::native::NativeExecution::new(&run_id).await?,
        handle: &handle,
        root: &root,
        cancel: &engine_cancel,
        completed: 0,
        failed: 0,
        skipped: 0,
        interrupted: 0,
        threshold_breaches: 0,
        degraded: 0,
        warnings: Vec::new(),
        omitted_warnings: 0,
        seen_warnings: Default::default(),
    };
    let result = execution.run(&req, &preview).await;
    relay.abort();
    let cancelled = engine_cancel.is_cancelled();
    let code = if cancelled {
        cancel_code.load(std::sync::atomic::Ordering::SeqCst)
    } else if execution.completed == 0
        && let Err(error) = &result
    {
        exit::throughput(error.category)
    } else if result.is_err() || execution.failed > 0 {
        if execution.completed > execution.failed {
            exit::PARTIAL_FAILURE
        } else {
            exit::TOTAL_FAILURE
        }
    } else if execution.threshold_breaches > 0 || execution.degraded > 0 {
        exit::PARTIAL_FAILURE
    } else {
        exit::SUCCESS
    };
    let code = exit::for_capability(req.capability == Capability::Throughput, code);
    if let Err(error) = result {
        log::error!("run {run_id} stopped: {}", error.message);
        handle.progress(execution.completed, Some(&error.message));
        // The error that stopped the run is never folded into the "… N more" line.
        if execution.seen_warnings.insert(error.message.clone()) {
            execution.warnings.push(error.message);
        }
    }
    execution.finish_warnings();
    let status = if cancelled {
        "Cancelled"
    } else if code == exit::SUCCESS {
        "Success"
    } else if execution.completed > execution.failed {
        "PartialFailure"
    } else {
        "TotalFailure"
    };
    let summary = serde_json::to_value(Summary {
        completed_utc: now(),
        counts: Counts {
            failed: execution.failed,
            planned: total,
            skipped: execution.skipped + execution.interrupted,
            succeeded: execution
                .completed
                .saturating_sub(execution.failed + execution.interrupted),
            total: execution.completed,
        },
        elapsed_seconds: elapsed.elapsed().as_secs_f64(),
        exit_code: code,
        plan: &preview,
        provenance: Provenance::default(),
        run_id: &run_id,
        schema_version: RECORD_VERSION,
        status,
        threshold_breach_count: execution.threshold_breaches,
        timestamp: &started,
        warnings: &execution.warnings,
    })
    .map_err(internal)?;
    let path = root.join("summary.json");
    log::info!(
        "run {run_id} finished: status={status} exit_code={code} completed={} failed={}",
        execution.completed,
        execution.failed
    );
    if let Err(error) = atomic_json(&path, &summary, REPORT_LIMIT) {
        log::error!("run {run_id} summary write failed: {error}");
        drop(run_log);
        handle.finish(exit::INTERNAL, None);
        return Err(error);
    }
    let summary_path = path.to_string_lossy().to_string();
    // Stop mirroring before the manager admits the next run.
    drop(run_log);
    handle.finish_outcome(code, Some(summary_path), status == "PartialFailure");
    Ok((summary, code))
}
struct Execution<'a> {
    native: crate::native::NativeExecution,
    handle: &'a crate::manager::RunHandle,
    root: &'a Path,
    cancel: &'a CancellationToken,
    completed: u64,
    failed: u64,
    skipped: u64,
    /// Recorded measurements that a cancellation cut short: neither a success nor a failure.
    interrupted: u64,
    threshold_breaches: u64,
    /// Measurements with failed stages that still produced reachability data.
    degraded: u64,
    warnings: Vec<String>,
    omitted_warnings: u64,
    seen_warnings: std::collections::HashSet<String>,
}
/// A note for a completed trace that the target never answered. The TTL10 round
/// stops short on purpose.
fn unreached_target(result: &lantern_path_trace::TraceRunResult) -> Option<String> {
    let complete = result.status == lantern_path_trace::TraceRunStatus::Completed
        && result.round != lantern_path_trace::TraceRound::Ttl10;
    let answered = result.hops.iter().any(|hop| {
        hop.responders
            .iter()
            .any(|responder| responder.address == result.target)
    });
    (complete && !answered).then(|| {
        format!(
            "{}: {} trace got no answer from the target {}",
            result.host,
            result.probe_type.name(),
            result.target
        )
    })
}
/// Failure reasons from the serialized shapes of failed measurements, labelled by host or test.
fn failure_messages(value: &Value) -> Vec<String> {
    let label = value["host"]
        .as_str()
        .or_else(|| value["item"]["host"].as_str())
        .map(str::to_owned)
        .or_else(|| {
            value["spec"]["target"]
                .as_str()
                .map(|t| format!("{t} test {}", value["spec"]["id"]))
        })
        .unwrap_or_else(|| "measurement".into());
    let mut messages = Vec::new();
    for stage in value["stage_errors"].as_array().into_iter().flatten() {
        if let Some(message) = stage["message"].as_str() {
            let name = stage["stage"].as_str().unwrap_or("stage");
            messages.push(format!("{label}: {name}: {message}"));
        }
    }
    for error in value["errors"].as_array().into_iter().flatten() {
        if let Some(message) = error.as_str() {
            messages.push(format!("{label}: {message}"));
        }
    }
    // Tuning results keep the reasons in their own warnings.
    for warning in value["Warnings"].as_array().into_iter().flatten() {
        messages.extend(warning.as_str().map(str::to_owned));
    }
    match &value["error"] {
        Value::String(message) => messages.push(format!("{label}: {message}")),
        Value::Object(error) => {
            if let Some(message) = error.get("message").and_then(Value::as_str) {
                messages.push(format!("{label}: {message}"));
            }
        }
        _ => {}
    }
    if messages.is_empty() {
        messages.push(format!(
            "{label}: measurement failed without a recorded reason"
        ));
    }
    messages
}
const WARNING_CAP: usize = 20;
impl Execution<'_> {
    /// Adds a deduplicated warning; entries past the cap are counted for a final summary line.
    fn warn(&mut self, message: String) {
        if !self.seen_warnings.insert(message.clone()) {
            return;
        }
        log::warn!("{message}");
        if self.warnings.len() >= WARNING_CAP {
            self.omitted_warnings += 1;
        } else {
            self.warnings.push(message);
        }
    }
    /// Records a partly failed measurement and surfaces its stage errors.
    async fn record_degraded(&mut self, value: Value) -> Result<()> {
        let messages = failure_messages(&value);
        self.record(value, false).await?;
        self.degraded += 1;
        for message in messages {
            self.warn(message);
        }
        Ok(())
    }
    fn finish_warnings(&mut self) {
        if self.omitted_warnings > 0 {
            self.warnings
                .push(format!("… {} more", self.omitted_warnings));
            self.omitted_warnings = 0;
        }
    }
    /// Writes one measurement record, then counts it: only what is on disk counts.
    async fn record(&mut self, value: Value, failed: bool) -> Result<()> {
        let index = self.completed + 1;
        atomic_json(
            &self.root.join(format!("measurement-{index:08}.json")),
            &json!({
                "schema_version":RECORD_VERSION,"provenance":Provenance::default(),"measurement":value
            }),
            REPORT_LIMIT,
        )?;
        self.completed = index;
        if failed {
            self.failed += 1;
            for message in failure_messages(&value) {
                self.warn(message);
            }
        }
        log::info!(
            "measurement {index} finished: {}",
            if failed { "failed" } else { "ok" }
        );
        self.handle.progress(
            self.completed,
            Some(if failed {
                "Measurement failed"
            } else {
                "Measurement complete"
            }),
        );
        Ok(())
    }
    /// Keeps the partial record of a measurement that a cancellation cut short.
    async fn record_interrupted(&mut self, value: Value) -> Result<()> {
        self.record(value, false).await?;
        self.interrupted += 1;
        Ok(())
    }
    fn run<'a>(
        &'a mut self,
        req: &'a Request,
        preview: &'a Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            if self.cancel.is_cancelled() {
                return Err(Error::new(ErrorCategory::Cancelled, "Run cancelled"));
            }
            match req.capability {
                Capability::Throughput => {
                    let (mut plan, _, thresholds) = throughput(&req.layers, req.strict)?;
                    self.handle.progress(
                        self.completed,
                        Some("Checking native reachability, TCP port and MTU"),
                    );
                    let (address, preflight) =
                        self.native.preflight(&plan.config, self.cancel).await?;
                    atomic_json(
                        &self
                            .root
                            .join(format!("preflight-{:08}.json", self.completed)),
                        &preflight,
                        REPORT_LIMIT,
                    )?;
                    // A link-local address needs its zone, which only the operator's text has.
                    let link_local = matches!(address, std::net::IpAddr::V6(address) if address.is_unicast_link_local());
                    if !link_local {
                        plan.config.target = address.to_string();
                    }
                    plan.config.ip_version = if address.is_ipv4() {
                        lantern_throughput::IpVersion::Ipv4
                    } else {
                        lantern_throughput::IpVersion::Ipv6
                    };
                    let client = lantern_throughput::Iperf3Client::with_config(&plan.config)
                        .map_err(throughput_error)?;
                    let mut saturated = HashSet::new();
                    for spec in plan.tests() {
                        if self.cancel.is_cancelled() {
                            break;
                        }
                        if spec.phase == lantern_throughput::TestPhase::UdpSaturation
                            && saturated.contains(&(spec.dscp, spec.direction))
                        {
                            self.skipped += 1;
                            continue;
                        }
                        log::debug!(
                            "measurement {} start: throughput test {}",
                            self.completed + 1,
                            spec.id
                        );
                        match self
                            .native
                            .throughput(&client, &spec, &plan.config, self.cancel)
                            .await
                        {
                            Ok(result) => {
                                if spec.phase == lantern_throughput::TestPhase::UdpSaturation
                                    && ramp_saturated(
                                        result.loss_pct,
                                        plan.config.udp_loss_threshold_pct,
                                    )
                                {
                                    saturated.insert((spec.dscp, spec.direction));
                                }
                                let breaches = thresholds.breaches(&result);
                                let breached = !breaches.is_empty();
                                self.record(
                                    json!({"result": result, "threshold_breaches": breaches}),
                                    false,
                                )
                                .await?;
                                self.threshold_breaches += u64::from(breached);
                            }
                            Err(error) => {
                                if error.category == ErrorCategory::Cancelled {
                                    self.skipped += 1;
                                    return Err(error);
                                }
                                // Higher rates would fail the same way, each after its own timeouts.
                                if spec.phase == lantern_throughput::TestPhase::UdpSaturation {
                                    saturated.insert((spec.dscp, spec.direction));
                                }
                                self.record(json!({"spec":spec,"error":error}), true)
                                    .await?;
                            }
                        }
                    }
                }
                Capability::PathBasic | Capability::PathTrace => {
                    let (config, _) = path_config::resolve(
                        &req.layers,
                        req.strict,
                        req.capability == Capability::PathTrace,
                    )?;
                    if req.capability == Capability::PathBasic {
                        let (plan, settings) = config.basic()?;
                        for item in plan.items() {
                            if self.cancel.is_cancelled() {
                                break;
                            }
                            log::debug!(
                                "measurement {} start: path basic {}",
                                self.completed + 1,
                                item.host
                            );
                            match self.native.basic(&item, &settings, self.cancel).await {
                                Ok(result)
                                    if result.status
                                        == lantern_path_basic::BasicRunStatus::Cancelled =>
                                {
                                    self.record_interrupted(json!(result)).await?;
                                }
                                Ok(result) => {
                                    let degraded = result.status
                                        != lantern_path_basic::BasicRunStatus::Completed
                                        || !result.failed_stages.is_empty();
                                    // Failed only when no stage reached the target at all.
                                    let reachable = basic_reached_target(&result);
                                    if degraded && reachable {
                                        self.record_degraded(json!(result)).await?;
                                    } else {
                                        self.record(json!(result), degraded).await?;
                                    }
                                }
                                Err(error) if error.category == ErrorCategory::Cancelled => {
                                    return Err(error);
                                }
                                Err(error) => {
                                    self.record(
                                        json!({"item":item,"error":error.to_string()}),
                                        true,
                                    )
                                    .await?
                                }
                            }
                        }
                    } else {
                        let (plan, settings) = config.trace()?;
                        for item in plan.items() {
                            if self.cancel.is_cancelled() {
                                break;
                            }
                            log::debug!(
                                "measurement {} start: path trace {}",
                                self.completed + 1,
                                item.host
                            );
                            match self.native.trace(&item, &settings, self.cancel).await {
                                Ok(result)
                                    if result.status
                                        == lantern_path_trace::TraceRunStatus::Cancelled =>
                                {
                                    self.record_interrupted(json!(result)).await?;
                                }
                                Ok(result) => {
                                    let failed = result.hops.is_empty()
                                        || result.hops.iter().all(|h| h.statistics.received == 0);
                                    if !failed && let Some(warning) = unreached_target(&result) {
                                        self.warn(warning);
                                    }
                                    let degraded = result.status
                                        != lantern_path_trace::TraceRunStatus::Completed;
                                    if degraded && !failed {
                                        self.record_degraded(json!(result)).await?;
                                    } else {
                                        self.record(json!(result), failed).await?;
                                    }
                                }
                                Err(error) if error.category == ErrorCategory::Cancelled => {
                                    return Err(error);
                                }
                                Err(error) => {
                                    self.record(
                                        json!({"item":item,"error":error.to_string()}),
                                        true,
                                    )
                                    .await?
                                }
                            }
                        }
                    }
                }
                Capability::Tuning => {
                    let (plan, _, hash) = tuning(&req.layers, req.strict)?;
                    let result = if plan.requires_helper {
                        let id = uuid::Uuid::parse_str(&self.handle.run_id).map_err(internal)?;
                        lantern_helper::HelperClient::new()
                            .execute_tuning(id, &hash, plan, self.cancel)
                            .await
                            .map_err(helper_error)?
                    } else {
                        lantern_tuning::TuningExecutor::new()
                            .execute(&plan, self.cancel)
                            .await
                            .map_err(tuning_error)?
                    };
                    let failed = !result.success;
                    if !failed {
                        for warning in &result.warnings {
                            self.warn(warning.clone());
                        }
                    }
                    self.record(json!(result), failed).await?;
                }
                Capability::Workflow => {
                    for step in preview["steps"].as_array().unwrap() {
                        let capability = Capability::parse(step["capability"].as_str().unwrap())?;
                        let layer = if capability == Capability::Throughput {
                            let mut layer = step["plan"]["config"].clone();
                            layer["bidirectional"] =
                                step["plan"]["capabilities"]["bidirectional"].clone();
                            if let Some(thresholds) = step["thresholds"].as_object() {
                                for (k, v) in thresholds {
                                    layer[k] = v.clone();
                                }
                            }
                            layer
                        } else {
                            step["settings"].clone()
                        };
                        let sub = Request {
                            capability,
                            layers: vec![layer],
                            strict: true,
                            workflow: None,
                            expected_operation_hash: None,
                        };
                        self.run(&sub, step).await?;
                    }
                }
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_measurements_surface_their_reasons_as_capped_unique_warnings() {
        let failed = json!({
            "host":"host.invalid","status":"Failed","failed_stages":["Ping"],
            "stage_errors":[{"stage":"Ping","message":"native open raw ICMP socket requires permission: Operation not permitted"}]
        });
        assert_eq!(
            failure_messages(&failed),
            [
                "host.invalid: Ping: native open raw ICMP socket requires permission: Operation not permitted"
            ]
        );
        assert_eq!(
            failure_messages(&json!({"host":"h","errors":["no route"]})),
            ["h: no route"]
        );
        assert_eq!(
            failure_messages(&json!({"item":{"host":"h"},"error":"boom"})),
            ["h: boom"]
        );
        assert_eq!(
            failure_messages(
                &json!({"spec":{"id":3,"target":"t"},"error":{"category":"Connectivity","message":"refused"}})
            ),
            ["t test 3: refused"]
        );
        assert_eq!(
            failure_messages(&json!({"Success":false,"Warnings":["QoS policy missing"]})),
            ["QoS policy missing"]
        );
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let manager = RunManager::default();
        let handle = manager.begin(30).unwrap();
        let mut execution = Execution {
            native: crate::native::NativeExecution::new(&handle.run_id)
                .await
                .unwrap(),
            handle: &handle,
            root: &root,
            cancel: &handle.cancel,
            completed: 0,
            failed: 0,
            skipped: 0,
            interrupted: 0,
            threshold_breaches: 0,
            degraded: 0,
            warnings: Vec::new(),
            omitted_warnings: 0,
            seen_warnings: Default::default(),
        };
        execution.record(failed.clone(), true).await.unwrap();
        execution.record(failed, true).await.unwrap();
        for index in 0..25 {
            let value = json!({"host":format!("h{index}"),"errors":["down"]});
            execution.record(value, true).await.unwrap();
        }
        assert_eq!(execution.failed, 27);
        execution.finish_warnings();
        assert_eq!(execution.warnings.len(), 21);
        assert_eq!(execution.warnings[20], "… 6 more");
        assert!(execution.warnings[0].starts_with("host.invalid: Ping: native open raw ICMP"));
    }
    #[test]
    fn root_runs_need_an_absolute_output_folder() {
        assert_eq!(check_output(Path::new("logs"), true).is_err(), cfg!(unix));
        assert!(check_output(Path::new("logs"), false).is_ok());
        assert!(check_output(Path::new("/var/tmp/logs"), true).is_ok());
    }
    #[test]
    fn a_ramp_ends_above_the_loss_limit_not_at_it() {
        assert!(!ramp_saturated(Some(0.0), 0.0));
        assert!(!ramp_saturated(Some(5.0), 5.0));
        assert!(ramp_saturated(Some(5.1), 5.0));
        assert!(!ramp_saturated(None, 5.0));
    }
    #[tokio::test]
    async fn a_measurement_counts_only_once_its_record_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let file = std::fs::canonicalize(dir.path()).unwrap().join("file");
        std::fs::write(&file, b"").unwrap();
        let manager = RunManager::default();
        let handle = manager.begin(1).unwrap();
        let mut execution = Execution {
            native: crate::native::NativeExecution::new(&handle.run_id)
                .await
                .unwrap(),
            handle: &handle,
            root: &file,
            cancel: &handle.cancel,
            completed: 0,
            failed: 0,
            skipped: 0,
            interrupted: 0,
            threshold_breaches: 0,
            degraded: 0,
            warnings: Vec::new(),
            omitted_warnings: 0,
            seen_warnings: Default::default(),
        };
        assert!(execution.record(json!({}), true).await.is_err());
        assert_eq!((execution.completed, execution.failed), (0, 0));
    }
    #[tokio::test]
    async fn tuning_and_changed_plans_are_rejected_before_a_run_exists() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let tuning = json!({"capability":"tuning","layers":[{}]});
        let manager = RunManager::default();
        if !cfg!(windows) {
            let error = reserve_request(&tuning, &manager).err().unwrap();
            assert!(error.message.contains("Windows tuning cannot run on"));
        }
        let mut stale = tuning.clone();
        stale["expected_operation_hash"] = json!("0000");
        let error = reserve_request(&stale, &manager).err().unwrap();
        assert_eq!(error.message, "Plan changed since it was reviewed");
        let cancel = CancellationToken::new();
        let code = std::sync::atomic::AtomicU8::new(130);
        execute_request_with_exit_code(&tuning, &root, &manager, &cancel, &code)
            .await
            .err()
            .unwrap();
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn signal_reason_matches_partial_summary() {
        let dir =
            tempfile::tempdir_in(std::fs::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let request =
            json!({"capability":"throughput","layers":[{"target":"127.0.0.1","single_test":true}]});
        let cancel = CancellationToken::new();
        cancel.cancel();
        let code = std::sync::atomic::AtomicU8::new(143);
        let (summary, status) = execute_request_with_exit_code(
            &request,
            dir.path(),
            &RunManager::default(),
            &cancel,
            &code,
        )
        .await
        .unwrap();
        assert_eq!(status, 143);
        assert_eq!(summary["exit_code"], 143);
        assert_eq!(summary["status"], "Cancelled");
        assert_eq!(summary["counts"]["total"], 0);
    }

    #[tokio::test]
    async fn a_throughput_test_cut_short_counts_as_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        // Accepts the port check and the control connection, then never answers.
        let server = std::thread::spawn(move || {
            drop(listener.accept().unwrap());
            let (mut control, _) = listener.accept().unwrap();
            server_cancel.cancel();
            let _ = std::io::copy(&mut control, &mut std::io::sink());
        });
        let request = json!({"capability":"throughput","layers":[{
            "target":"127.0.0.1","port":port,"single_test":true,
            "skip_reachability_check":true,"disable_mtu_probe":true
        }]});
        let code = std::sync::atomic::AtomicU8::new(130);
        let (summary, status) =
            execute_request_with_exit_code(&request, &root, &RunManager::default(), &cancel, &code)
                .await
                .unwrap();
        server.join().unwrap();
        assert_eq!(status, 130);
        let counts = &summary["counts"];
        assert_eq!(
            (&counts["planned"], &counts["total"], &counts["skipped"]),
            (&json!(1), &json!(0), &json!(1))
        );
    }

    #[test]
    fn workflow_tuning_plan_is_pinned_by_the_reviewed_hash() {
        let request = json!({"capability":"workflow","workflow":"windows_tuning","layers":[{}]});
        let plan = plan_request(&request).unwrap();
        assert!(plan["authorization"].is_object());
        assert_eq!(plan["authorization"], plan["steps"][0]["authorization"]);
        let mut wrong = request.clone();
        wrong["expected_operation_hash"] = json!("0".repeat(64));
        let error = reserve_request(&wrong, &RunManager::default())
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("Plan changed since it was reviewed")
        );
        if !cfg!(windows) {
            let mut right = request;
            right["expected_operation_hash"] =
                plan["authorization"]["reviewed_operation_hash"].clone();
            let error = reserve_request(&right, &RunManager::default())
                .err()
                .unwrap();
            assert!(error.to_string().contains("Windows tuning cannot run"));
        }
    }

    #[test]
    fn basic_target_reachability_ignores_router_hops() {
        let result = |ping: &str,
                      hop_destination: bool,
                      tcp: bool|
         -> lantern_path_basic::BasicRunResult {
            serde_json::from_value(json!({
                "round":"Standard","family":"ipv4","host":"h.invalid","target":"192.0.2.1",
                "ping":[{"sequence":1,"hop":null,"elapsed_ms":null,"status":ping,"next_hop_mtu":null,"mpls":[]}],
                "trace":[{"ttl":1,"address":"192.0.2.254","reached_destination":hop_destination,"samples":[]}],
                "path_statistics":null,"tcp_443_ok":tcp,"failed_stages":[],
                "status":"completed","stage_errors":[]
            }))
            .unwrap()
        };
        assert!(!basic_reached_target(&result("timeout", false, false)));
        assert!(basic_reached_target(&result("reply", false, false)));
        assert!(basic_reached_target(&result("timeout", false, true)));
        assert!(basic_reached_target(&result("timeout", true, false)));
    }
}
