use crate::backup::QosPolicySpec;
use crate::{ComponentStatus, TuningComponent, TuningConfig, TuningResult};

pub(crate) fn evaluate(
    config: &TuningConfig,
    managed_policies: &[QosPolicySpec],
    local_qos_enabled: Option<bool>,
) -> TuningResult {
    let mut result = TuningResult::empty(config);
    result.managed_policies = managed_policies
        .iter()
        .map(|policy| policy.name().into())
        .collect();
    result.missing_ports = config
        .udp_ports
        .iter()
        .copied()
        .filter(|port| !has_port_policy(managed_policies, *port, config.dscp))
        .collect();

    let missing_apps = config
        .app_paths
        .iter()
        .filter(|_| config.include_app_policies)
        .map(|path| path.to_string_lossy().into_owned())
        .filter(|path| !has_app_policy(managed_policies, path, config.dscp))
        .collect::<Vec<_>>();

    let local_status = match local_qos_enabled {
        Some(true) => ComponentStatus::Ok,
        Some(false) => ComponentStatus::Warn,
        None => ComponentStatus::Unknown,
    };
    let status = |complete: bool| {
        if complete {
            ComponentStatus::Ok
        } else {
            ComponentStatus::Warn
        }
    };
    let port_status = status(result.missing_ports.is_empty());
    let policy_status = status(result.missing_ports.is_empty() && missing_apps.is_empty());
    result
        .components
        .insert(TuningComponent::LocalQos, local_status);
    result
        .components
        .insert(TuningComponent::QosPortPolicies, port_status);
    result
        .components
        .insert(TuningComponent::QosPolicies, policy_status);
    if config.include_app_policies {
        result.components.insert(
            TuningComponent::QosAppPolicies,
            status(missing_apps.is_empty()),
        );
    }

    if !result.missing_ports.is_empty() {
        result.warnings.push(format!(
            "Missing managed QoS policies for UDP ports (or DSCP differs from {}): {}",
            config.dscp,
            result
                .missing_ports
                .iter()
                .map(u16::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !missing_apps.is_empty() {
        result.warnings.push(format!(
            "Missing managed QoS policies for applications (or DSCP differs from {}): {}",
            config.dscp,
            missing_apps.join(", ")
        ));
    }
    match local_status {
        ComponentStatus::Ok => {}
        ComponentStatus::Unknown => result
            .warnings
            .push("\"Do not use NLA\" is not set or could not be read, so Windows may ignore QoS policies outside a domain".into()),
        _ => result
            .warnings
            .push("\"Do not use NLA\" is not 1, so Windows may ignore QoS policies outside a domain".into()),
    }
    result.success = local_status == ComponentStatus::Ok && policy_status == ComponentStatus::Ok;
    result
}

/// Name and match conditions both count: a policy can carry the right name and match
/// something else.
fn has_port_policy(policies: &[QosPolicySpec], wanted: u16, wanted_dscp: u8) -> bool {
    let current = format!("NETWORK_LANTERN_QOS_PORT_{wanted}");
    let legacy = format!("NDS_QOS_PORT_{wanted}");
    policies.iter().any(|policy| match policy {
        QosPolicySpec::Port {
            name,
            protocol,
            port,
            dscp,
        } => {
            (protocol == "UDP" && *port == wanted && *dscp == wanted_dscp)
                && (name.eq_ignore_ascii_case(&current) || name.eq_ignore_ascii_case(&legacy))
        }
        QosPolicySpec::App { .. } => false,
    })
}

fn has_app_policy(policies: &[QosPolicySpec], path: &str, wanted_dscp: u8) -> bool {
    policies.iter().any(|policy| match policy {
        QosPolicySpec::App { app_path, dscp, .. } => {
            *dscp == wanted_dscp && app_path.eq_ignore_ascii_case(path)
        }
        QosPolicySpec::Port { .. } => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TuningAction, TuningProfile};

    fn port(name: &str, dscp: u8) -> QosPolicySpec {
        QosPolicySpec::Port {
            name: name.into(),
            protocol: "UDP".into(),
            port: name.rsplit('_').next().unwrap().parse().unwrap(),
            dscp,
        }
    }

    fn config() -> TuningConfig {
        TuningConfig {
            action: TuningAction::Verify,
            profile: TuningProfile::Safe,
            udp_ports: vec![3074, 3478, 40000],
            ..TuningConfig::default()
        }
    }

    #[test]
    fn verification_accepts_current_and_legacy_port_names_case_insensitively() {
        let result = evaluate(
            &config(),
            &[
                port("network_lantern_qos_port_3074", 46),
                port("NDS_QOS_PORT_3478", 46),
                port("NETWORK_LANTERN_QOS_PORT_40000", 46),
            ],
            Some(true),
        );
        assert!(result.success);
        assert!(result.missing_ports.is_empty());
        assert_eq!(
            result.components.get(&TuningComponent::LocalQos),
            Some(&ComponentStatus::Ok)
        );
        assert_eq!(
            result.components.get(&TuningComponent::QosPortPolicies),
            Some(&ComponentStatus::Ok)
        );
        assert!(!result.components.contains_key(&TuningComponent::Manifest));
    }

    #[test]
    fn verification_reports_missing_ports_and_disabled_local_qos() {
        let result = evaluate(
            &config(),
            &[port("NETWORK_LANTERN_QOS_PORT_3074", 46)],
            Some(false),
        );
        assert!(!result.success);
        assert_eq!(result.missing_ports, vec![3478, 40000]);
        assert_eq!(
            result.components.get(&TuningComponent::LocalQos),
            Some(&ComponentStatus::Warn)
        );
        assert_eq!(
            result.components.get(&TuningComponent::QosPolicies),
            Some(&ComponentStatus::Warn)
        );
        assert!(result.warnings[0].contains("3478, 40000"));
    }

    #[test]
    fn verification_flags_policies_with_a_different_dscp() {
        let result = evaluate(
            &config(),
            &[
                port("NETWORK_LANTERN_QOS_PORT_3074", 34),
                port("NETWORK_LANTERN_QOS_PORT_3478", 46),
                port("NETWORK_LANTERN_QOS_PORT_40000", 46),
            ],
            Some(true),
        );
        assert!(!result.success);
        assert_eq!(result.missing_ports, vec![3074]);
    }

    #[test]
    fn verification_checks_what_a_policy_matches() {
        let mut config = config();
        config.udp_ports = vec![3074];
        let spec = |protocol: &str, port| QosPolicySpec::Port {
            name: "NETWORK_LANTERN_QOS_PORT_3074".into(),
            protocol: protocol.into(),
            port,
            dscp: 46,
        };
        assert!(evaluate(&config, &[spec("UDP", 3074)], Some(true)).success);
        for wrong in [spec("UDP", 9999), spec("TCP", 3074)] {
            assert_eq!(
                evaluate(&config, &[wrong], Some(true)).missing_ports,
                [3074]
            );
        }
    }

    #[test]
    fn verification_covers_requested_applications() {
        let config = TuningConfig {
            include_app_policies: true,
            app_paths: vec![r"C:\Games\a.exe".into(), r"C:\Games\b.exe".into()],
            udp_ports: Vec::new(),
            ..config()
        };
        let app = |path: &str, dscp| QosPolicySpec::App {
            name: "NETWORK_LANTERN_QOS_APP_0".into(),
            app_path: path.into(),
            dscp,
        };
        let both = [app(r"c:\games\A.exe", 46), app(r"C:\Games\b.exe", 46)];
        assert!(evaluate(&config, &both, Some(true)).success);
        let result = evaluate(&config, &both[..1], Some(true));
        assert!(!result.success);
        assert!(result.warnings[0].contains(r"C:\Games\b.exe"));
        assert_eq!(
            result.components.get(&TuningComponent::QosAppPolicies),
            Some(&ComponentStatus::Warn)
        );
    }

    #[test]
    fn unreadable_local_qos_is_unknown_and_unsuccessful() {
        let result = evaluate(&config(), &[], None);
        assert!(!result.success);
        assert!(result.warnings[1].contains("Do not use NLA"));
        assert_eq!(
            result.components.get(&TuningComponent::LocalQos),
            Some(&ComponentStatus::Unknown)
        );
    }
}
