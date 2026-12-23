//! QoS policies as plain values: reading provider rows and replacing policies.
use crate::{Result, TuningConfig, TuningError, backup::QosPolicySpec, plan::valid_windows_exe};

const TCP: i64 = 1;
const UDP: i64 = 2;
/// The provider's value for "TCP and UDP", which restricts nothing.
const ANY_PROTOCOL: i64 = 3;

/// The fields of one provider row. A condition that is not set reads as 0 or not at all.
pub(crate) struct ProviderPolicy<'a> {
    pub name: &'a str,
    pub app: Option<&'a str>,
    pub port: Option<i64>,
    pub protocol: Option<i64>,
    pub dscp: Option<i64>,
}

pub(crate) fn inventory_error(message: impl Into<String>) -> TuningError {
    TuningError::Native {
        operation: "read QoS inventory",
        code: -1,
        message: message.into(),
    }
}

pub(crate) fn parse_policy(row: ProviderPolicy) -> Result<QosPolicySpec> {
    let fail = |reason: &str| inventory_error(format!("managed QoS policy {} {reason}", row.name));
    let dscp = row
        .dscp
        .and_then(|value| u8::try_from(value).ok())
        .filter(|value| *value <= 63)
        .ok_or_else(|| fail("has an invalid or missing DSCPAction"))?;
    let app = row.app.filter(|path| !path.is_empty());
    let port = row.port.filter(|port| *port != 0);
    let protocol = row.protocol.filter(|protocol| *protocol != 0);
    match (app, port, protocol) {
        (Some(path), None, None | Some(ANY_PROTOCOL)) if valid_windows_exe(path) => {
            Ok(QosPolicySpec::app(row.name.into(), path.into(), dscp))
        }
        (Some(_), _, _) => Err(fail(
            "has an invalid application path or conflicting match conditions",
        )),
        (None, Some(port), Some(protocol)) => {
            let port = u16::try_from(port).map_err(|_| fail("has an invalid port"))?;
            let protocol = match protocol {
                TCP => "TCP",
                UDP => "UDP",
                _ => return Err(fail("must match TCP or UDP")),
            };
            Ok(QosPolicySpec::port(
                row.name.into(),
                protocol.into(),
                port,
                dscp,
            ))
        }
        _ => Err(fail("has incomplete match conditions")),
    }
}

/// The policies Apply creates for a plan.
pub(crate) fn desired(config: &TuningConfig) -> Vec<QosPolicySpec> {
    let ports = config.udp_ports.iter().map(|port| {
        QosPolicySpec::port(
            format!("NETWORK_LANTERN_QOS_PORT_{port}"),
            "UDP".into(),
            *port,
            config.dscp,
        )
    });
    let apps = config
        .app_paths
        .iter()
        .enumerate()
        .filter(|_| config.include_app_policies)
        .map(|(index, path)| {
            QosPolicySpec::app(
                format!("NETWORK_LANTERN_QOS_APP_{index}"),
                path.to_string_lossy().into(),
                config.dscp,
            )
        });
    ports.chain(apps).collect()
}

/// Where managed policies live: the provider on Windows, a list in tests.
pub(crate) trait QosStore {
    fn policies(&self) -> Result<Vec<QosPolicySpec>>;
    fn delete(&self, name: &str) -> Result<()>;
    fn create(&self, policy: &QosPolicySpec) -> Result<()>;
}

fn has_name(policies: &[QosPolicySpec], name: &str) -> bool {
    policies
        .iter()
        .any(|policy| policy.name().eq_ignore_ascii_case(name))
}

/// Whether both policies match the same traffic: one application, or one protocol and port.
fn same_traffic(a: &QosPolicySpec, b: &QosPolicySpec) -> bool {
    match (a.app_parts(), b.app_parts()) {
        (Some((a, _)), Some((b, _))) => a.eq_ignore_ascii_case(b),
        (None, None) => {
            let port = |policy: &QosPolicySpec| {
                policy
                    .port_parts()
                    .map(|(protocol, port, _)| (protocol.to_ascii_uppercase(), port))
            };
            port(a) == port(b)
        }
        _ => false,
    }
}

/// Policies to delete and to create so that `desired` is in place. Identical ones stay
/// untouched, and so does any other policy unless `removable` names it.
fn changes<'a>(
    current: &'a [QosPolicySpec],
    desired: &'a [QosPolicySpec],
    removable: impl Fn(&QosPolicySpec) -> bool,
) -> (Vec<&'a QosPolicySpec>, Vec<&'a QosPolicySpec>) {
    let delete = current
        .iter()
        .filter(|policy| !desired.iter().any(|wanted| wanted.same_as(policy)))
        .filter(|policy| has_name(desired, policy.name()) || removable(policy))
        .collect();
    let create = desired
        .iter()
        .filter(|wanted| !current.iter().any(|policy| policy.same_as(wanted)))
        .collect();
    (delete, create)
}

/// Puts `desired` in place and returns the names of all managed policies afterwards.
/// Apply leaves policies for other traffic; an older one for the same application or port
/// has to go, or two DSCP values would compete. Restore sets `remove_others`, because the
/// backup lists every policy there was. A failure undoes the changes.
pub(crate) fn reconcile(
    store: &impl QosStore,
    desired: &[QosPolicySpec],
    remove_others: bool,
) -> Result<Vec<String>> {
    let before = store.policies()?;
    let (delete, create) = changes(&before, desired, |policy| {
        remove_others || desired.iter().any(|wanted| same_traffic(wanted, policy))
    });
    let result = delete
        .iter()
        .try_for_each(|policy| store.delete(policy.name()))
        .and_then(|()| create.iter().try_for_each(|policy| store.create(policy)));
    let Err(error) = result else {
        return Ok(before
            .iter()
            .filter(|policy| !delete.contains(policy))
            .chain(create)
            .map(|policy| policy.name().to_owned())
            .collect());
    };
    let failures = undo(store, &before, desired);
    if failures.is_empty() {
        return Err(error);
    }
    Err(TuningError::Native {
        operation: "rollback QoS policies",
        code: -1,
        message: format!(
            "mutation failed: {error}; rollback failed: {}",
            failures.join("; ")
        ),
    })
}

/// Recreates what is missing from `before`. One failure does not stop the others.
fn undo(
    store: &impl QosStore,
    before: &[QosPolicySpec],
    attempted: &[QosPolicySpec],
) -> Vec<String> {
    let now = match store.policies() {
        Ok(now) => now,
        Err(error) => return vec![error.to_string()],
    };
    let (delete, create) = changes(&now, before, |policy| has_name(attempted, policy.name()));
    let deleted = delete
        .iter()
        .map(|policy| (policy.name(), store.delete(policy.name())));
    let mut failures = deleted
        .filter_map(|(name, result)| Some(format!("{name}: {}", result.err()?)))
        .collect::<Vec<_>>();
    failures.extend(create.iter().filter_map(|policy| {
        let error = store.create(policy).err()?;
        Some(format!("{}: {error}", policy.name()))
    }));
    failures
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn port(port: u16) -> QosPolicySpec {
        QosPolicySpec::port(
            format!("NETWORK_LANTERN_QOS_PORT_{port}"),
            "UDP".into(),
            port,
            46,
        )
    }

    /// Refuses to delete or create the policies named in `locked`.
    struct Fake {
        policies: RefCell<Vec<QosPolicySpec>>,
        locked: Vec<String>,
        writes: RefCell<usize>,
    }

    impl Fake {
        fn new(policies: &[QosPolicySpec], locked: &[QosPolicySpec]) -> Self {
            Self {
                policies: RefCell::new(policies.to_vec()),
                locked: locked.iter().map(|p| p.name().into()).collect(),
                writes: RefCell::new(0),
            }
        }
        fn check(&self, name: &str) -> Result<()> {
            *self.writes.borrow_mut() += 1;
            if self.locked.iter().any(|locked| locked == name) {
                return Err(inventory_error("access denied"));
            }
            Ok(())
        }
        fn names(&self) -> Vec<String> {
            let mut names = self
                .policies
                .borrow()
                .iter()
                .map(|policy| policy.name().to_owned())
                .collect::<Vec<_>>();
            names.sort();
            names
        }
    }

    impl QosStore for Fake {
        fn policies(&self) -> Result<Vec<QosPolicySpec>> {
            Ok(self.policies.borrow().clone())
        }
        fn delete(&self, name: &str) -> Result<()> {
            self.check(name)?;
            self.policies.borrow_mut().retain(|p| p.name() != name);
            Ok(())
        }
        fn create(&self, policy: &QosPolicySpec) -> Result<()> {
            self.check(policy.name())?;
            if has_name(&self.policies.borrow(), policy.name()) {
                return Err(inventory_error("already exists"));
            }
            self.policies.borrow_mut().push(policy.clone());
            Ok(())
        }
    }

    fn names(policies: &[QosPolicySpec]) -> Vec<String> {
        Fake::new(policies, &[]).names()
    }

    #[test]
    fn conditions_that_are_not_set_read_as_zero_or_any() {
        let row = |port, protocol| ProviderPolicy {
            name: "NETWORK_LANTERN_QOS_APP_0",
            app: Some(r"C:\Games\cs2.exe"),
            port,
            protocol,
            dscp: Some(46),
        };
        for (port, protocol) in [(None, None), (Some(0), Some(0)), (Some(0), Some(3))] {
            let policy = parse_policy(row(port, protocol)).unwrap();
            assert!(matches!(policy, QosPolicySpec::App { .. }));
        }
        assert!(parse_policy(row(Some(5201), Some(2))).is_err());
        let mut port_row = row(Some(5201), Some(2));
        port_row.app = Some("");
        assert!(matches!(
            parse_policy(port_row).unwrap(),
            QosPolicySpec::Port { port: 5201, .. }
        ));
        let mut incomplete = row(Some(0), Some(2));
        incomplete.app = None;
        assert!(parse_policy(incomplete).is_err());
    }

    #[test]
    fn application_policies_need_their_switch() {
        let mut config = TuningConfig {
            udp_ports: vec![5201],
            app_paths: vec![r"C:\Games\cs2.exe".into()],
            ..TuningConfig::default()
        };
        assert_eq!(desired(&config), [port(5201)]);
        config.include_app_policies = true;
        assert_eq!(desired(&config)[1].name(), "NETWORK_LANTERN_QOS_APP_0");
    }

    #[test]
    fn apply_leaves_policies_the_plan_does_not_name() {
        let store = Fake::new(&[port(5201), port(9000)], &[]);
        assert_eq!(reconcile(&store, &[], false).unwrap().len(), 2);
        assert_eq!(*store.writes.borrow(), 0);
        let after = reconcile(&store, &[port(7000)], false).unwrap();
        assert_eq!(after.len(), 3);
        assert_eq!(store.names(), names(&[port(5201), port(7000), port(9000)]));
    }

    #[test]
    fn apply_replaces_older_policies_for_the_same_traffic() {
        let app = |index: u8, path: &str, dscp| {
            QosPolicySpec::app(
                format!("NETWORK_LANTERN_QOS_APP_{index}"),
                path.into(),
                dscp,
            )
        };
        let old_port = QosPolicySpec::port("NDS_QOS_PORT_5201".into(), "UDP".into(), 5201, 34);
        let other = app(2, r"C:\Games\b.exe", 34);
        let store = Fake::new(
            &[old_port, app(1, r"C:\Games\A.exe", 34), other.clone()],
            &[],
        );
        let desired = [port(5201), app(0, r"C:\Games\a.exe", 46)];
        reconcile(&store, &desired, false).unwrap();
        let [new_port, new_app] = desired;
        assert_eq!(store.names(), names(&[new_port, new_app, other]));
    }

    #[test]
    fn restore_removes_other_policies_and_skips_identical_ones() {
        let store = Fake::new(&[port(5201), port(9000)], &[]);
        let after = reconcile(&store, &[port(5201)], true).unwrap();
        assert_eq!(after, [port(5201).name()]);
        assert_eq!(*store.writes.borrow(), 1);
    }

    #[test]
    fn a_policy_that_cannot_be_deleted_does_not_cost_another_one() {
        let (a, b) = (port(1), port(2));
        for order in [[a.clone(), b.clone()], [b.clone(), a.clone()]] {
            let store = Fake::new(&order, std::slice::from_ref(&a));
            let error = reconcile(&store, &[port(3)], true).unwrap_err().to_string();
            assert!(!error.contains("rollback failed"), "{error}");
            assert_eq!(store.names(), names(&order));
        }
    }

    #[test]
    fn a_failed_rollback_names_each_policy_and_still_restores_the_rest() {
        // 1 and 2 are deleted, creating 3 fails, and then 1 cannot be created again.
        struct Fails(Fake);
        impl QosStore for Fails {
            fn policies(&self) -> Result<Vec<QosPolicySpec>> {
                self.0.policies()
            }
            fn delete(&self, name: &str) -> Result<()> {
                self.0.policies.borrow_mut().retain(|p| p.name() != name);
                Ok(())
            }
            fn create(&self, policy: &QosPolicySpec) -> Result<()> {
                self.0.create(policy)
            }
        }
        let store = Fails(Fake::new(&[port(1), port(2)], &[port(1), port(3)]));
        let error = reconcile(&store, &[port(3)], true).unwrap_err().to_string();
        assert!(error.contains("NETWORK_LANTERN_QOS_PORT_1: "), "{error}");
        assert_eq!(store.0.names(), names(&[port(2)]));
    }
}
