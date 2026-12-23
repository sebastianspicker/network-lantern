use lantern_contracts::{Error, Result};
use lantern_packet::AddressFamily;
use lantern_path_basic::{BasicPlan, BasicRound, BasicSettings};
use lantern_path_trace::{TracePlan, TraceRound, TraceSettings, TraceType};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathConfig {
    pub hosts_ipv4: Vec<String>,
    pub hosts_ipv6: Vec<String>,
    pub protocols: Vec<String>,
    pub rounds: Vec<String>,
    pub types: Vec<String>,
    pub skip_pathping: bool,
    pub ping_count: u16,
    pub max_hops: u8,
    pub timeout_ms: u64,
    pub pathping_probes: u16,
    pub pathping_timeout_ms: u64,
    pub tcp_port: u16,
    pub cycles: u16,
    pub interval_ms: u64,
    pub run_timeout_ms: u64,
}
impl Default for PathConfig {
    fn default() -> Self {
        Self {
            hosts_ipv4: lantern_path_basic::DEFAULT_IPV4_HOSTS
                .iter()
                .map(|s| (*s).into())
                .collect(),
            hosts_ipv6: lantern_path_basic::DEFAULT_IPV6_HOSTS
                .iter()
                .map(|s| (*s).into())
                .collect(),
            protocols: vec!["IPv4".into(), "IPv6".into()],
            rounds: Vec::new(),
            types: TraceType::DEFAULTS
                .iter()
                .map(|t| t.name().into())
                .collect(),
            skip_pathping: false,
            ping_count: 5,
            max_hops: 30,
            timeout_ms: 5000,
            pathping_probes: 50,
            pathping_timeout_ms: 3000,
            tcp_port: 443,
            cycles: 300,
            interval_ms: 1000,
            run_timeout_ms: 360000,
        }
    }
}
impl PathConfig {
    pub fn validate(&self) -> Result<()> {
        if self.hosts_ipv4.len() + self.hosts_ipv6.len() > 1024
            || self.rounds.len() > 256
            || self.types.len() > 256
            || self.protocols.len() > 256
        {
            return Err(Error::validation(
                "Path matrix input exceeds bounded list limits",
            ));
        }
        if self.max_hops == 0
            || self.tcp_port == 0
            || self.ping_count == 0
            || self.ping_count > 1000
            || self.pathping_probes > 1000
            || self.cycles == 0
            || self.cycles > 10000
        {
            return Err(Error::validation(
                "Path counts, hops or port outside supported limits",
            ));
        }
        if self.timeout_ms == 0
            || self.timeout_ms > 300000
            || self.pathping_timeout_ms == 0
            || self.pathping_timeout_ms > 300000
            || self.interval_ms == 0
            || self.interval_ms > 60000
            || self.run_timeout_ms == 0
            || self.run_timeout_ms > 86_400_000
        {
            return Err(Error::validation("Path timing outside supported limits"));
        }
        Ok(())
    }
    /// Notes on changed settings that the selected engine does not read. They are
    /// not rejected, because saved requests carry the settings of both engines.
    pub fn unused_settings(&self, trace: bool) -> Vec<String> {
        let defaults = Self::default();
        let (engine, settings) = if trace {
            let settings = [
                ("ping_count", self.ping_count != defaults.ping_count),
                (
                    "pathping_probes",
                    self.pathping_probes != defaults.pathping_probes,
                ),
                (
                    "pathping_timeout_ms",
                    self.pathping_timeout_ms != defaults.pathping_timeout_ms,
                ),
                (
                    "skip_pathping",
                    self.skip_pathping != defaults.skip_pathping,
                ),
            ];
            ("trace", settings)
        } else {
            let settings = [
                ("cycles", self.cycles != defaults.cycles),
                ("interval_ms", self.interval_ms != defaults.interval_ms),
                (
                    "run_timeout_ms",
                    self.run_timeout_ms != defaults.run_timeout_ms,
                ),
                ("types", self.types != defaults.types),
            ];
            ("basic", settings)
        };
        settings
            .into_iter()
            .filter(|(_, changed)| *changed)
            .map(|(name, _)| format!("'{name}' has no effect on path {engine}"))
            .collect()
    }
    fn families(&self) -> Result<Vec<AddressFamily>> {
        self.protocols
            .iter()
            .map(|protocol| family(protocol))
            .collect()
    }
    pub fn basic(&self) -> Result<(BasicPlan, BasicSettings)> {
        self.validate()?;
        let rounds = if self.rounds.is_empty() {
            vec![BasicRound::Standard]
        } else {
            self.rounds
                .iter()
                .map(|s| {
                    BasicRound::ALL
                        .iter()
                        .find(|r| r.name().eq_ignore_ascii_case(s))
                        .copied()
                        .ok_or_else(|| Error::validation(format!("Unknown basic round {s}")))
                })
                .collect::<Result<_>>()?
        };
        let families = self.families()?;
        let plan =
            lantern_path_basic::build_plan(&rounds, &families, &self.hosts_ipv4, &self.hosts_ipv6)
                .map_err(|e| Error::validation(e.to_string()))?;
        let settings = BasicSettings {
            ping_count: self.ping_count,
            trace_max_hops: self.max_hops,
            trace_timeout: Duration::from_millis(self.timeout_ms),
            pathping_probes: self.pathping_probes,
            pathping_timeout: Duration::from_millis(self.pathping_timeout_ms),
            tcp_port: self.tcp_port,
            skip_pathping: self.skip_pathping,
        };
        settings
            .validate()
            .map_err(|e| Error::validation(e.to_string()))?;
        Ok((plan, settings))
    }
    pub fn trace(&self) -> Result<(TracePlan, TraceSettings)> {
        self.validate()?;
        let rounds = if self.rounds.is_empty() {
            vec![TraceRound::Standard]
        } else {
            self.rounds
                .iter()
                .map(|s| {
                    TraceRound::ALL
                        .iter()
                        .find(|r| r.name().eq_ignore_ascii_case(s))
                        .copied()
                        .ok_or_else(|| Error::validation(format!("Unknown trace round {s}")))
                })
                .collect::<Result<_>>()?
        };
        let types = self
            .types
            .iter()
            .map(|s| {
                TraceType::ALL
                    .iter()
                    .find(|t| t.name().eq_ignore_ascii_case(s))
                    .copied()
                    .ok_or_else(|| Error::validation(format!("Unknown trace type {s}")))
            })
            .collect::<Result<Vec<_>>>()?;
        let families = self.families()?;
        let types = types
            .into_iter()
            .filter(|probe_type| families.contains(&probe_type.family()))
            .collect::<Vec<_>>();
        if types.is_empty() {
            return Err(Error::validation(format!(
                "No selected trace type uses the selected protocols ({})",
                self.protocols.join(", ")
            )));
        }
        let mut plan =
            lantern_path_trace::build_plan(&rounds, &types, &self.hosts_ipv4, &self.hosts_ipv6)
                .map_err(|e| Error::validation(e.to_string()))?;
        let settings = TraceSettings {
            cycles: self.cycles,
            interval: Duration::from_millis(self.interval_ms),
            run_timeout: Duration::from_millis(self.run_timeout_ms),
            probe_timeout: Duration::from_millis(self.timeout_ms),
            max_hops: self.max_hops,
            tcp_port: self.tcp_port,
            ..TraceSettings::default()
        };
        plan.warnings.extend(settings.run_timeout_warning());
        for round in rounds {
            for probe_type in &types {
                round
                    .apply(&settings)
                    .validate_for_type(*probe_type)
                    .map_err(|e| Error::validation(e.to_string()))?;
            }
        }
        Ok((plan, settings))
    }
}
fn family(protocol: &str) -> Result<AddressFamily> {
    match protocol.to_ascii_lowercase().as_str() {
        "ipv4" => Ok(AddressFamily::Ipv4),
        "ipv6" => Ok(AddressFamily::Ipv6),
        _ => Err(Error::validation("Unknown IP family")),
    }
}
/// The families a layer asks for by itself: its `protocols`, else, for a trace,
/// those of its `types`.
fn requested_families(
    layer: &serde_json::Map<String, Value>,
    trace: bool,
) -> Result<Vec<AddressFamily>> {
    let list = |wanted: &str| {
        layer
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(wanted))
            .and_then(|(_, value)| value.as_array())
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
    };
    let protocols = list("protocols").map(family).collect::<Result<Vec<_>>>()?;
    if !protocols.is_empty() || !trace {
        return Ok(protocols);
    }
    Ok(type_families(list("types")))
}
fn type_families<'a>(types: impl Iterator<Item = &'a str>) -> Vec<AddressFamily> {
    types
        .filter_map(|name| {
            TraceType::ALL
                .iter()
                .find(|probe_type| probe_type.name().eq_ignore_ascii_case(name))
        })
        .map(|probe_type| probe_type.family())
        .collect()
}
/// The IP versions that a request probes on built-in hosts, because none of its
/// layers lists hosts for them.
pub fn families_on_built_in_hosts(layers: &[Value], trace: bool) -> Result<Vec<&'static str>> {
    let (config, _) = resolve(layers, false, trace)?;
    let mut probed = config.families()?;
    if trace {
        let types = type_families(config.types.iter().map(String::as_str));
        probed.retain(|family| types.contains(family));
    }
    let layers = layers
        .iter()
        .map(|layer| translate(layer, trace))
        .collect::<Result<Vec<_>>>()?;
    Ok([
        (AddressFamily::Ipv4, "hosts_ipv4", "IPv4"),
        (AddressFamily::Ipv6, "hosts_ipv6", "IPv6"),
    ]
    .into_iter()
    .filter(|(family, hosts, _)| {
        probed.contains(family) && !layers.iter().any(|layer| layer.get(hosts).is_some())
    })
    .map(|(_, _, name)| name)
    .collect())
}
/// Host lists for a single `target`. An address fixes its own family; a name is
/// probed over the families the same layer asks for, or IPv4.
fn target_layer(host: &str, requested: &[AddressFamily]) -> Result<[(&'static str, Value); 3]> {
    let address = host.split('%').next().unwrap_or(host);
    let literal = address.parse::<std::net::IpAddr>().ok().map(|address| {
        if address.is_ipv6() {
            AddressFamily::Ipv6
        } else {
            AddressFamily::Ipv4
        }
    });
    let families = match literal {
        Some(family) if !requested.is_empty() && !requested.contains(&family) => {
            return Err(Error::validation(format!(
                "target {host} does not match the selected protocols or trace types"
            )));
        }
        Some(family) => vec![family],
        None if requested.is_empty() => vec![AddressFamily::Ipv4],
        None => requested.to_vec(),
    };
    let hosts = |family| {
        if families.contains(&family) {
            json!([host])
        } else {
            json!([])
        }
    };
    let protocols = [(AddressFamily::Ipv4, "IPv4"), (AddressFamily::Ipv6, "IPv6")]
        .into_iter()
        .filter(|(family, _)| families.contains(family))
        .map(|(_, name)| name)
        .collect::<Vec<_>>();
    Ok([
        ("hosts_ipv4", hosts(AddressFamily::Ipv4)),
        ("hosts_ipv6", hosts(AddressFamily::Ipv6)),
        ("protocols", json!(protocols)),
    ])
}
pub fn translate(layer: &Value, trace: bool) -> Result<Value> {
    let object = layer
        .as_object()
        .ok_or_else(|| Error::validation("Path settings must be an object"))?;
    let mut output = serde_json::Map::new();
    for (key, value) in object {
        let name = match key.to_ascii_lowercase().as_str() {
            "hostsipv4" => "hosts_ipv4",
            "hostsipv6" => "hosts_ipv6",
            "skippathping" => "skip_pathping",
            _ => key,
        };
        if key == "target" {
            let host = value
                .as_str()
                .ok_or_else(|| Error::validation("target must be a string"))?;
            for (name, value) in target_layer(host, &requested_families(object, trace)?)? {
                output.insert(name.into(), value);
            }
            continue;
        }
        // Legacy workflow aliases omit empty host selections to retain fallbacks.
        // Native host lists are resolved control input: [] excludes that family.
        let legacy_empty_hosts =
            matches!(key.to_ascii_lowercase().as_str(), "hostsipv4" | "hostsipv6");
        if (legacy_empty_hosts || matches!(name, "rounds" | "protocols"))
            && value.as_array().is_some_and(Vec::is_empty)
        {
            continue;
        }
        output.insert(name.into(), value.clone());
    }
    Ok(Value::Object(output))
}
pub fn resolve(layers: &[Value], strict: bool, trace: bool) -> Result<(PathConfig, Vec<String>)> {
    let layers = layers
        .iter()
        .map(|layer| translate(layer, trace))
        .collect::<Result<Vec<_>>>()?;
    let (value, warnings) = crate::config::merge_layers(
        serde_json::to_value(if trace {
            PathConfig {
                timeout_ms: 10000,
                ..PathConfig::default()
            }
        } else {
            PathConfig::default()
        })
        .unwrap(),
        &layers,
        strict,
    )?;
    let config = serde_json::from_value(value).map_err(|e| Error::validation(e.to_string()))?;
    Ok((config, warnings))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_follows_the_families_the_request_asks_for() {
        let resolved = |layer: Value| resolve(&[layer], true, true).unwrap().0;
        let named = resolved(json!({"target":"h.invalid"}));
        assert_eq!((named.hosts_ipv4.len(), named.hosts_ipv6.len()), (1, 0));
        let ipv6 = resolved(json!({"target":"h.invalid","protocols":["IPv6"]}));
        assert_eq!((ipv6.hosts_ipv4.len(), ipv6.hosts_ipv6.len()), (0, 1));
        let types = resolved(json!({"target":"h.invalid","types":["ICMP4","ICMP6"]}));
        assert_eq!((types.hosts_ipv4.len(), types.hosts_ipv6.len()), (1, 1));
        assert_eq!(types.trace().unwrap().0.total_items, 2);
        let zoned = resolved(json!({"target":"fe80::1%en0"}));
        assert_eq!(zoned.hosts_ipv6, ["fe80::1%en0"]);
        let mismatch = json!({"target":"192.0.2.1","protocols":["IPv6"]});
        assert!(resolve(&[mismatch], true, true).is_err());
        // Trace types say nothing about a basic run, which does not read them.
        let basic = json!({"target":"h.invalid","types":["ICMP6"]});
        let basic = resolve(&[basic], true, false).unwrap().0;
        assert_eq!((basic.hosts_ipv4.len(), basic.hosts_ipv6.len()), (1, 0));
    }

    #[test]
    fn trace_honours_protocols_and_reports_settings_without_effect() {
        let layer = json!({"protocols":["IPv4"],"ping_count":3,"cycles":600});
        let (config, _) = resolve(&[layer], true, true).unwrap();
        let plan = config.trace().unwrap().0;
        assert!(plan.types.iter().all(|t| t.family() == AddressFamily::Ipv4));
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
        assert_eq!(
            config.unused_settings(true),
            ["'ping_count' has no effect on path trace"]
        );
        assert_eq!(
            config.unused_settings(false),
            ["'cycles' has no effect on path basic"]
        );
        let (config, _) = resolve(
            &[json!({"protocols":["IPv4"],"types":["ICMP6"]})],
            true,
            true,
        )
        .unwrap();
        assert!(config.trace().is_err());
    }

    #[test]
    fn native_empty_host_lists_override_defaults_and_earlier_layers() {
        let (config, _) = resolve(
            &[
                json!({"hosts_ipv4":["192.0.2.1"],"hosts_ipv6":["2001:db8::1"]}),
                json!({"hosts_ipv6":[]}),
            ],
            true,
            true,
        )
        .unwrap();
        assert_eq!(config.hosts_ipv4, ["192.0.2.1"]);
        assert!(config.hosts_ipv6.is_empty());
        assert_eq!(config.trace().unwrap().0.total_items, 2);

        let (empty, _) = resolve(&[json!({"hosts_ipv4":[],"hosts_ipv6":[]})], true, true).unwrap();
        assert!(empty.trace().is_err());
        assert!(empty.basic().is_err());
    }

    #[test]
    fn legacy_empty_aliases_and_selection_lists_keep_fallbacks() {
        let defaults = PathConfig::default();
        let (config, _) = resolve(
            &[json!({"HostsIPv4":[],"HostsIPv6":[],"protocols":[],"rounds":[]})],
            true,
            false,
        )
        .unwrap();
        assert_eq!(config.hosts_ipv4, defaults.hosts_ipv4);
        assert_eq!(config.hosts_ipv6, defaults.hosts_ipv6);
        assert_eq!(config.protocols, defaults.protocols);
        assert!(config.rounds.is_empty());
        assert!(config.basic().is_ok());
    }
}
