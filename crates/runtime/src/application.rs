//! Request parsing, capability planning and helper status shared by CLI and desktop.
use crate::{
    config,
    errors::{helper_error, internal, throughput_error, tuning_error},
    path_config,
    request::{Capability, Request, request},
    workflow::{self, Step, Workflow, WorkflowPlan},
};
use lantern_contracts::{Error, Result};
use lantern_throughput::{ServerCapabilities, SuiteConfig, ThroughputPlan};
use serde_json::{Value, json};

pub async fn doctor() -> Value {
    let status = lantern_helper::HelperClient::new().status().await;
    let ready = status.as_ref().is_ok_and(helper_ready);
    let helper = match status {
        Ok(status) => json!(status),
        Err(error) => json!({"error":helper_error(error)}),
    };
    let access = lantern_path_io::native_access();
    let tuning_reason = if cfg!(windows) {
        "Windows native providers; mutations require the registered helper and a verified backup"
    } else {
        "Windows tuning requires a Windows host; plans and saved recovery records remain readable"
    };
    let mut capabilities = socket_capabilities(&access, ready);
    capabilities["tuning"] = json!({"available":cfg!(windows),"reason":tuning_reason});
    json!({
        "application":"network-lantern","version":env!("CARGO_PKG_VERSION"),
        "os":std::env::consts::OS,"architecture":std::env::consts::ARCH,
        "engines":{"throughput":"native iperf3 protocol","path_basic":"native sockets","path_trace":"native sockets"},
        "helper":helper,
        "native_access":access,
        "capabilities":capabilities,
        "probes_performed":false
    })
}
/// Whether live runs will use the registered helper, by the rule execution applies.
pub(crate) fn helper_ready(status: &lantern_helper::HelperStatus) -> bool {
    status.service_reachable && status.authorized
}
/// Path and throughput readiness from the sockets this process can open (no packets sent).
fn socket_capabilities(access: &lantern_path_io::NativeAccess, helper_ready: bool) -> Value {
    let raw = access.raw_icmpv4 || access.raw_icmpv6;
    let datagram = access.datagram_icmpv4 || access.datagram_icmpv6;
    let icmp = raw || datagram || helper_ready;
    let icmp_mode = if helper_ready {
        "ICMP through the authorized helper"
    } else if raw {
        "raw ICMP sockets"
    } else if datagram {
        "unprivileged ICMP datagram sockets (no root needed)"
    } else {
        "no ICMP socket access: run with sudo, register the helper, or on Linux allow \
         unprivileged ICMP via the net.ipv4.ping_group_range sysctl"
    };
    let tcp_trace = match access.tcp_trace_mode {
        lantern_path_io::TcpTraceMode::Raw => "TCP traces send raw SYN probes",
        lantern_path_io::TcpTraceMode::Connect => {
            "TCP traces use connect(): the destination sees a completed handshake followed by RST"
        }
    };
    let mut trace_notes = vec![tcp_trace];
    if access.windows_tcp_intermediate_hops == Some(false) {
        trace_notes.push("TCP traces see only the destination without administrator rights");
    }
    if !access.traffic_class_supported {
        trace_notes.push("TOS/traffic-class rounds are not applied on this platform");
    }
    let throughput = if icmp {
        "ICMP reachability preflight available".to_string()
    } else {
        format!(
            "ICMP preflight unavailable ({icmp_mode}); live runs need sudo, the helper, or \
             {{\"skip_reachability_check\":true,\"disable_mtu_probe\":true}}"
        )
    };
    json!({
        "throughput":{"available":true,"permission":throughput},
        "path_basic":{"available":icmp,"permission":icmp_mode},
        "path_trace":{"available":icmp,"permission":icmp_mode,"notes":trace_notes},
    })
}
pub async fn helper_operation(operation: &str) -> Result<Value> {
    let client = lantern_helper::HelperClient::new();
    let status = match operation {
        "status" => client.status().await,
        "register" => client.register().await,
        "remove" => client.remove().await,
        _ => return Err(Error::validation("Unknown helper operation")),
    }
    .map_err(helper_error)?;
    serde_json::to_value(status).map_err(internal)
}
pub(crate) fn tuning(
    layers: &[Value],
    strict: bool,
) -> Result<(lantern_tuning::TuningPlan, Vec<String>, String)> {
    let (value, warnings) = config::merge_layers(
        serde_json::to_value(lantern_tuning::TuningConfig::default()).unwrap(),
        layers,
        strict,
    )?;
    let config = serde_json::from_value(value).map_err(|e| Error::validation(e.to_string()))?;
    let plan = lantern_tuning::plan(&config).map_err(tuning_error)?;
    let hash = lantern_helper::HelperClient::reviewed_hash(
        &lantern_helper::HelperOperation::ExecuteTuning { plan: plan.clone() },
    )
    .map_err(helper_error)?;
    Ok((plan, warnings, hash))
}
pub(crate) fn throughput(
    layers: &[Value],
    strict: bool,
) -> Result<(ThroughputPlan, Vec<String>, crate::thresholds::Thresholds)> {
    let mut defaults = serde_json::to_value(SuiteConfig::default()).unwrap();
    defaults["bidirectional"] = json!(true);
    defaults["min_throughput_mbps"] = Value::Null;
    defaults["max_loss_pct"] = Value::Null;
    defaults["max_jitter_ms"] = Value::Null;
    let translated = layers
        .iter()
        .map(config::legacy_throughput)
        .collect::<Result<Vec<_>>>()?;
    let (mut value, warnings) = config::merge_layers(defaults, &translated, strict)?;
    let bidirectional = value
        .as_object_mut()
        .unwrap()
        .remove("bidirectional")
        .unwrap();
    let bidirectional = bidirectional
        .as_bool()
        .ok_or_else(|| Error::validation("bidirectional must be true or false"))?;
    if value["max_total_tests"] == 0 {
        value["max_total_tests"] = Value::Null;
    }
    let thresholds = crate::thresholds::Thresholds {
        min_throughput_mbps: serde_json::from_value(
            value
                .as_object_mut()
                .unwrap()
                .remove("min_throughput_mbps")
                .unwrap(),
        )
        .map_err(|e| Error::validation(e.to_string()))?,
        max_loss_pct: serde_json::from_value(
            value
                .as_object_mut()
                .unwrap()
                .remove("max_loss_pct")
                .unwrap(),
        )
        .map_err(|e| Error::validation(e.to_string()))?,
        max_jitter_ms: serde_json::from_value(
            value
                .as_object_mut()
                .unwrap()
                .remove("max_jitter_ms")
                .unwrap(),
        )
        .map_err(|e| Error::validation(e.to_string()))?,
    };
    thresholds.validate()?;
    let config = serde_json::from_value(value).map_err(|e| Error::validation(e.to_string()))?;
    let plan = lantern_throughput::plan(&config, ServerCapabilities { bidirectional })
        .map_err(throughput_error)?;
    Ok((plan, warnings, thresholds))
}
pub fn plan_request(value: &Value) -> Result<Value> {
    let plan = build_plan(value)?;
    log::debug!(
        "plan built: capability={} items={}",
        plan["capability"].as_str().unwrap_or("?"),
        count(&plan)
    );
    Ok(plan)
}
fn build_plan(value: &Value) -> Result<Value> {
    let req = request(value)?;
    match req.capability {
        Capability::Throughput => {
            let (plan, mut warnings, thresholds) = throughput(&req.layers, req.strict)?;
            warnings.extend(lantern_throughput::ramp_warning(&plan.config));
            Ok(
                json!({"capability":"throughput","plan":plan,"warnings":warnings,"thresholds":thresholds}),
            )
        }
        Capability::PathBasic | Capability::PathTrace => {
            let (config, mut warnings) = path_config::resolve(
                &req.layers,
                req.strict,
                req.capability == Capability::PathTrace,
            )?;
            warnings.extend(config.unused_settings(req.capability == Capability::PathTrace));
            let plan = if req.capability == Capability::PathBasic {
                serde_json::to_value(config.basic()?.0).unwrap()
            } else {
                let plan = config.trace()?.0;
                warnings.extend(plan.warnings.iter().cloned());
                serde_json::to_value(plan).unwrap()
            };
            Ok(json!({
                "capability":req.capability.as_str(),"plan":plan,"settings":config,"warnings":warnings,
                "asn_disclosure":"AS4/AS6 sends hop IP addresses to Team Cymru DNS only when selected"
            }))
        }
        Capability::Workflow => {
            let workflow = req.workflow.unwrap_or_default();
            let layers = req
                .layers
                .iter()
                .map(|layer| workflow_layer(layer, workflow))
                .collect::<Result<Vec<_>>>()?;
            let plan = resolve_workflow(workflow, &layers, req.strict)?;
            let mut steps = Vec::new();
            let mut warnings = unused_flags(&req.layers, workflow);
            warnings.extend(plan.warnings.iter().cloned());
            for step in &plan.steps {
                let step = plan_request(&step_request(step, req.strict))?;
                for warning in step["warnings"].as_array().into_iter().flatten() {
                    if let Some(text) = warning.as_str()
                        && !warnings.iter().any(|known| known == text)
                    {
                        warnings.push(text.to_owned());
                    }
                }
                steps.push(step);
            }
            let mut authorizations = steps
                .iter()
                .map(|step| &step["authorization"])
                .filter(|authorization| authorization.is_object());
            let authorization = authorizations.next().cloned();
            if authorizations.next().is_some() {
                return Err(Error::validation(
                    "A workflow may contain at most one tuning step",
                ));
            }
            let mut workflow = json!({"capability":"workflow","workflow":plan.workflow,"steps":steps,"warnings":warnings});
            if let Some(authorization) = authorization {
                workflow["authorization"] = authorization;
            }
            Ok(workflow)
        }
        Capability::Tuning => {
            let (plan, mut warnings, hash) = tuning(&req.layers, req.strict)?;
            if !cfg!(windows) {
                warnings.push(format!(
                    "Windows tuning cannot run on {}; this plan is for review only",
                    std::env::consts::OS
                ));
            }
            Ok(json!({
                "capability":"tuning","settings":plan.config,"plan":plan,"warnings":warnings,
                "authorization":{"reviewed_operation_hash":hash},"total_items":1,"platform":"windows"
            }))
        }
    }
}
/// Resolves a workflow, validating its throughput section as a strict throughput request.
pub(crate) fn resolve_workflow(
    workflow: Workflow,
    layers: &[Value],
    strict: bool,
) -> Result<WorkflowPlan> {
    workflow::plan(workflow, layers, strict, check_workflow_throughput)
}
pub(crate) fn check_workflow_throughput(layer: &Value) -> Result<()> {
    plan_request(&json!({"capability":"throughput","layers":[layer],"strict":true})).map(|_| ())
}
/// Settings that a workflow accepts outside its sections: the CLI's flags.
const WORKFLOW_FLAGS: [&str; 8] = [
    "target",
    "port",
    "protocol",
    "max_total_tests",
    "duration_secs",
    "omit_secs",
    "single_test",
    "bidirectional",
];
/// Notes on flat settings that no step of the workflow reads.
fn unused_flags(layers: &[Value], workflow: Workflow) -> Vec<String> {
    WORKFLOW_FLAGS
        .iter()
        .filter(|flag| match workflow {
            Workflow::Triage | Workflow::Throughput | Workflow::Baseline => false,
            Workflow::Path => **flag != "target",
            Workflow::WindowsTuning => true,
        })
        .filter(|flag| layers.iter().any(|layer| layer.get(flag).is_some()))
        .map(|flag| format!("'{flag}' has no effect in this workflow"))
        .collect()
}
/// The path settings of a request, layer by layer; `None` when it probes no path hosts.
pub(crate) fn path_layers(req: &Request) -> Result<Option<Vec<Value>>> {
    let workflow = match req.capability {
        Capability::PathBasic | Capability::PathTrace => return Ok(Some(req.layers.clone())),
        Capability::Workflow => req.workflow.unwrap_or_default(),
        Capability::Throughput | Capability::Tuning => return Ok(None),
    };
    if matches!(workflow, Workflow::Throughput | Workflow::WindowsTuning) {
        return Ok(None);
    }
    let mut sections = Vec::new();
    for layer in &req.layers {
        if let Value::Object(layer) = workflow_layer(layer, workflow)? {
            sections.extend(
                layer
                    .into_iter()
                    .filter(|(name, value)| name.eq_ignore_ascii_case("path") && value.is_object())
                    .map(|(_, value)| value),
            );
        }
    }
    Ok(Some(sections))
}
/// Moves flat overrides into the workflow section they belong to: `target` names
/// the host of the Path workflow, everything else throughput.
fn workflow_layer(layer: &Value, workflow: Workflow) -> Result<Value> {
    let mut value = layer.clone();
    let object = value
        .as_object_mut()
        .ok_or_else(|| Error::validation("Workflow settings must be an object"))?;
    let plain = |name: &str| name.replace('_', "").to_ascii_lowercase();
    for key in WORKFLOW_FLAGS {
        if let Some(value) = object.remove(key) {
            let wanted = if key == "target" && workflow == Workflow::Path {
                "path"
            } else {
                "throughput"
            };
            let name = object
                .keys()
                .find(|name| name.eq_ignore_ascii_case(wanted))
                .map_or_else(|| wanted.to_owned(), Clone::clone);
            let section = object
                .entry(name)
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or_else(|| {
                    Error::validation(format!(
                        "Workflow section '{wanted}' must be an object when applying overrides"
                    ))
                })?;
            // The flag replaces the same setting in any legacy spelling.
            section.retain(|name, _| plain(name) != plain(key));
            section.insert(key.into(), value);
        }
    }
    Ok(value)
}
/// The capability request that plans one resolved workflow step.
fn step_request(step: &Step, strict: bool) -> Value {
    let (capability, layer) = match step {
        Step::Path(v) => (Capability::PathBasic, v),
        Step::Throughput(v) => (Capability::Throughput, v),
        Step::WindowsTuning(v) => (Capability::Tuning, v),
    };
    json!({"capability":capability.as_str(),"layers":[layer],"strict":strict})
}
pub(crate) fn count(preview: &Value) -> u64 {
    preview["plan"]["total_tests"]
        .as_u64()
        .or_else(|| preview["plan"]["total_items"].as_u64())
        .or_else(|| preview["total_items"].as_u64())
        .unwrap_or_else(|| {
            preview["steps"]
                .as_array()
                .map(|v| v.iter().map(count).sum())
                .unwrap_or(0)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_workflow_throughput_with_flat_overrides_returns_validation() {
        for section in [
            Value::Null,
            json!(true),
            json!(42),
            json!("invalid"),
            json!([]),
        ] {
            for overrides in [json!({"target":"fixture.invalid"}), json!({"port":5003})] {
                for strict in [false, true] {
                    let mut layer = overrides.clone();
                    layer["throughput"] = section.clone();
                    let error = plan_request(&json!({
                        "capability":"workflow","layers":[layer],"strict":strict
                    }))
                    .unwrap_err();
                    assert_eq!(error.category, lantern_contracts::ErrorCategory::Validation);
                    assert!(error.message.contains("throughput"));
                }
            }
        }
    }
    fn workflow_plan(workflow: &str, layers: Value) -> Value {
        plan_request(&json!({"capability":"workflow","workflow":workflow,"layers":layers})).unwrap()
    }
    #[test]
    fn later_layers_win_whatever_spelling_a_key_uses() {
        let plan = workflow_plan(
            "path",
            json!([
                {"path":{"hosts_ipv4":["conf.invalid"]}},
                {"path":{"hostsIPv4":["mine.invalid"]}},
                {}
            ]),
        );
        assert_eq!(
            plan["steps"][0]["plan"]["ipv4_hosts"],
            json!(["mine.invalid"])
        );

        for spelling in ["max_total_tests", "maxTotalTests", "maxtotaltests"] {
            let mut layer = json!({"target":"h.invalid","max_total_tests":5,"throughput":{}});
            layer["throughput"][spelling] = json!(1000);
            let plan = workflow_plan("baseline", json!([layer]));
            assert_eq!(plan["steps"][1]["plan"]["max_total_tests"], 5, "{spelling}");
        }
    }
    #[test]
    fn target_names_the_host_of_a_path_workflow() {
        let plan = workflow_plan("path", json!([{"target":"192.0.2.1"}]));
        assert_eq!(plan["steps"][0]["plan"]["ipv4_hosts"], json!(["192.0.2.1"]));
        assert_eq!(plan["steps"].as_array().unwrap().len(), 1);
        assert_eq!(plan["warnings"], json!([]));
        let unused = workflow_plan("path", json!([{"target":"192.0.2.1","port":8443}]));
        assert_eq!(
            unused["warnings"],
            json!(["'port' has no effect in this workflow"])
        );
        let baseline = workflow_plan("baseline", json!([{"target":"192.0.2.1"}]));
        assert_eq!(
            baseline["steps"][1]["plan"]["config"]["target"],
            "192.0.2.1"
        );
        assert_ne!(
            baseline["steps"][0]["plan"]["ipv4_hosts"],
            json!(["192.0.2.1"])
        );
    }
    #[test]
    fn an_authorized_helper_is_recognised() {
        let mut status = lantern_helper::HelperStatus {
            registration: lantern_helper::RegistrationState::Registered,
            service_reachable: true,
            authorized: true,
            detail: None,
        };
        assert!(helper_ready(&status));
        status.authorized = false;
        assert!(!helper_ready(&status));
    }
    #[test]
    fn doctor_reports_socket_access_instead_of_assuming_it() {
        let mut access = lantern_path_io::NativeAccess {
            raw_icmpv4: false,
            raw_icmpv6: false,
            datagram_icmpv4: false,
            datagram_icmpv6: false,
            raw_ip_sender: false,
            tcp_trace_mode: lantern_path_io::TcpTraceMode::Connect,
            elevated: None,
            windows_tcp_intermediate_hops: None,
            traffic_class_supported: true,
        };
        let none = socket_capabilities(&access, false);
        assert_eq!(none["path_basic"]["available"], false);
        assert!(
            none["path_basic"]["permission"]
                .as_str()
                .unwrap()
                .contains("sudo")
        );
        assert!(
            none["throughput"]["permission"]
                .as_str()
                .unwrap()
                .contains("skip_reachability_check")
        );
        assert_eq!(
            socket_capabilities(&access, true)["path_trace"]["available"],
            true
        );
        access.datagram_icmpv4 = true;
        let datagram = socket_capabilities(&access, false);
        assert_eq!(datagram["path_basic"]["available"], true);
        assert!(
            datagram["path_basic"]["permission"]
                .as_str()
                .unwrap()
                .contains("no root")
        );
    }
    #[test]
    fn tuning_plan_warns_when_not_on_windows() {
        let plan = plan_request(&json!({"capability":"tuning","layers":[{}]})).unwrap();
        let warned = plan["warnings"].as_array().unwrap().iter().any(|w| {
            w.as_str()
                .is_some_and(|w| w.contains("Windows tuning cannot run on"))
        });
        assert_eq!(warned, !cfg!(windows));
    }
    #[test]
    fn profile_capability_mismatch_is_rejected_before_planning() {
        assert!(plan_request(&json!({"capability":"path_basic","layers":[{"schema_version":1,"capability":"throughput","parameters":{}}]})).is_err());
    }
}
