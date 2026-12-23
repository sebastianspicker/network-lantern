use crate::{Result, TuningError, plan::valid_windows_exe};
use quick_xml::{Reader, XmlVersion, events::Event};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryValue {
    Missing,
    Dword(u32),
    String(String),
}

pub type RegistryBackup = BTreeMap<String, BTreeMap<String, RegistryValue>>;

pub fn parse_registry_backup(bytes: &[u8], system_profile: bool) -> Result<RegistryBackup> {
    let expected = if system_profile {
        vec![
            (
                "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Multimedia\\SystemProfile",
                vec![
                    ("SystemResponsiveness", false),
                    ("NetworkThrottlingIndex", false),
                ],
            ),
            (
                "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Multimedia\\SystemProfile\\Tasks\\Audio",
                vec![
                    ("Priority", false),
                    ("BackgroundOnly", false),
                    ("Clock Rate", false),
                    ("SchedulingCategory", true),
                    ("SFIOPriority", true),
                ],
            ),
        ]
    } else {
        vec![(
            "HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Services\\AFD\\Parameters",
            vec![("FastSendDatagramThreshold", false)],
        )]
    };
    parse_registry_sections(bytes, &expected)
}

/// Parses the schema-4 `Tcpip_QoS.reg` export: only `Do not use NLA` (a string).
pub fn parse_tcpip_qos_backup(bytes: &[u8]) -> Result<RegistryBackup> {
    parse_registry_sections(
        bytes,
        &[(
            "HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Services\\Tcpip\\QoS",
            vec![("Do not use NLA", true)],
        )],
    )
}

/// Renders a `.reg` export of HKLM keys (given as relative paths) in the format
/// the registry parsers accept. A string with a line break or NUL cannot be written.
#[cfg(any(windows, test))]
pub fn render_registry_export(groups: &[(&str, Vec<(&str, RegistryValue)>)]) -> Result<String> {
    let mut output = String::from("Windows Registry Editor Version 5.00\r\n");
    for (key, values) in groups {
        output.push_str(&format!("\r\n[HKEY_LOCAL_MACHINE\\{key}]\r\n"));
        for (name, value) in values {
            match value {
                RegistryValue::Missing => output.push_str(&format!("\"{name}\"=-\r\n")),
                RegistryValue::Dword(value) => {
                    output.push_str(&format!("\"{name}\"=dword:{value:08x}\r\n"))
                }
                RegistryValue::String(value) if value.contains(['\0', '\r', '\n']) => {
                    return invalid(&format!(
                        "registry value {name} contains a control character"
                    ));
                }
                RegistryValue::String(value) => output.push_str(&format!(
                    "\"{name}\"=\"{}\"\r\n",
                    value.replace('\\', "\\\\").replace('"', "\\\"")
                )),
            }
        }
    }
    Ok(output)
}

fn parse_registry_sections(
    bytes: &[u8],
    expected: &[(&str, Vec<(&str, bool)>)],
) -> Result<RegistryBackup> {
    let text = decode_reg(bytes)?;
    let mut allowed = BTreeMap::new();
    for (section, values) in expected {
        allowed.insert(*section, values.iter().copied().collect::<BTreeMap<_, _>>());
    }
    let mut result: RegistryBackup = BTreeMap::new();
    let mut current: Option<&str> = None;
    let mut header = false;
    for raw in text.lines() {
        let line = raw.trim().trim_start_matches('\u{feff}');
        if line.is_empty() {
            continue;
        }
        if !header {
            if line != "Windows Registry Editor Version 5.00" {
                return invalid("registry backup has an invalid header");
            }
            header = true;
            continue;
        }
        if let Some(section) = line.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
            if !allowed.contains_key(section) || result.contains_key(section) {
                return invalid("registry backup contains an unknown or duplicate key");
            }
            result.insert(section.to_owned(), BTreeMap::new());
            current = Some(section);
            continue;
        }
        let section = current.ok_or_else(|| {
            TuningError::BackupInvalid("registry value appears before a key".into())
        })?;
        let (quoted_name, data) = line
            .split_once('=')
            .ok_or_else(|| TuningError::BackupInvalid("malformed registry value".into()))?;
        let name = quoted_name
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .ok_or_else(|| TuningError::BackupInvalid("malformed registry value name".into()))?;
        let string_type = *allowed
            .get(section)
            .and_then(|values| values.get(name))
            .ok_or_else(|| TuningError::BackupInvalid("unapproved registry value".into()))?;
        let value = if data == "-" {
            RegistryValue::Missing
        } else if string_type {
            RegistryValue::String(parse_reg_string(data)?)
        } else {
            let hex = data
                .strip_prefix("dword:")
                .filter(|value| value.len() == 8 && value.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or_else(|| TuningError::BackupInvalid("invalid registry DWORD".into()))?;
            RegistryValue::Dword(
                u32::from_str_radix(hex, 16)
                    .map_err(|_| TuningError::BackupInvalid("invalid registry DWORD".into()))?,
            )
        };
        let entries = result.get_mut(section).expect("current section exists");
        if entries.insert(name.to_owned(), value).is_some() {
            return invalid("duplicate registry value");
        }
    }
    if !header || result.len() != allowed.len() {
        return invalid("registry backup is missing a required key");
    }
    for (section, values) in allowed {
        let parsed = result
            .get(section)
            .expect("section count and names validated");
        if parsed.len() != values.len() || values.keys().any(|name| !parsed.contains_key(*name)) {
            return invalid("registry backup is missing required value state");
        }
    }
    Ok(result)
}

fn decode_reg(bytes: &[u8]) -> Result<String> {
    if bytes.starts_with(&[0xff, 0xfe]) {
        if !(bytes.len() - 2).is_multiple_of(2) {
            return invalid("registry backup has malformed UTF-16");
        }
        let words = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect::<Vec<_>>();
        String::from_utf16(&words)
            .map_err(|_| TuningError::BackupInvalid("registry backup has invalid UTF-16".into()))
    } else {
        let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| TuningError::BackupInvalid("registry backup is not text".into()))
    }
}

fn parse_reg_string(data: &str) -> Result<String> {
    let inner = data
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .ok_or_else(|| TuningError::BackupInvalid("invalid registry string".into()))?;
    let mut result = String::new();
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => result.push('\\'),
                Some('"') => result.push('"'),
                _ => return invalid("registry string has an unsupported escape"),
            }
        } else if matches!(ch, '\0' | '\r' | '\n') {
            return invalid("registry string contains a control character");
        } else {
            result.push(ch);
        }
    }
    Ok(result)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QosPolicySpec {
    Port {
        name: String,
        protocol: String,
        port: u16,
        dscp: u8,
    },
    App {
        name: String,
        app_path: String,
        dscp: u8,
    },
}

impl QosPolicySpec {
    pub fn name(&self) -> &str {
        match self {
            Self::Port { name, .. } | Self::App { name, .. } => name,
        }
    }

    /// Equal apart from the case of the name, which the provider ignores.
    #[cfg(any(windows, test))]
    pub(crate) fn same_as(&self, other: &Self) -> bool {
        self.name().eq_ignore_ascii_case(other.name())
            && self.port_parts() == other.port_parts()
            && self.app_parts() == other.app_parts()
    }

    #[cfg(any(windows, test))]
    pub(crate) fn port_parts(&self) -> Option<(&str, u16, u8)> {
        match self {
            Self::Port {
                protocol,
                port,
                dscp,
                ..
            } => Some((protocol, *port, *dscp)),
            Self::App { .. } => None,
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) fn app_parts(&self) -> Option<(&str, u8)> {
        match self {
            Self::App { app_path, dscp, .. } => Some((app_path, *dscp)),
            Self::Port { .. } => None,
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) fn port(name: String, protocol: String, port: u16, dscp: u8) -> Self {
        Self::Port {
            name,
            protocol,
            port,
            dscp,
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) fn app(name: String, app_path: String, dscp: u8) -> Self {
        Self::App {
            name,
            app_path,
            dscp,
        }
    }
}

/// Encodes policies in the CLIXML subset that both engines read.
#[cfg(any(windows, test))]
pub fn write_qos_clixml(policies: &[QosPolicySpec]) -> String {
    let mut xml = String::from("<Objs><LST>");
    for policy in policies {
        xml.push_str("<Obj><MS>");
        xml_field(&mut xml, "Name", policy.name());
        if let Some((protocol, port, dscp)) = policy.port_parts() {
            xml_field(&mut xml, "Type", "Port");
            xml_field(&mut xml, "Protocol", protocol);
            xml_field(&mut xml, "Port", &port.to_string());
            xml_field(&mut xml, "Dscp", &dscp.to_string());
        } else if let Some((app_path, dscp)) = policy.app_parts() {
            xml_field(&mut xml, "Type", "App");
            xml_field(&mut xml, "AppPath", app_path);
            xml_field(&mut xml, "Dscp", &dscp.to_string());
        }
        xml.push_str("</MS></Obj>");
    }
    xml.push_str("</LST></Objs>");
    xml
}

#[cfg(any(windows, test))]
fn xml_field(output: &mut String, name: &str, value: &str) {
    output.push_str(&format!("<S N=\"{name}\">"));
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&apos;"),
            // CLIXML reads `_x0041_` as a character code, so a literal `_x` is escaped.
            '_' if matches!(characters.peek(), Some('x' | 'X')) => output.push_str("_x005F_"),
            other => output.push(other),
        }
    }
    output.push_str("</S>");
}

/// Decodes the `_xHHHH_` escapes of CLIXML strings, each one UTF-16 code unit.
fn decode_clixml(text: &str) -> Result<String> {
    if !text.contains("_x") && !text.contains("_X") {
        return Ok(text.to_owned());
    }
    let units = text.encode_utf16().collect::<Vec<_>>();
    let mut output = Vec::with_capacity(units.len());
    let mut index = 0;
    while index < units.len() {
        let escape = units.get(index..index + 7).and_then(|escape| {
            let text = String::from_utf16(escape).ok()?;
            let digits = text
                .strip_prefix("_x")
                .or_else(|| text.strip_prefix("_X"))?
                .strip_suffix('_')?;
            digits
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
                .then(|| u16::from_str_radix(digits, 16).ok())?
        });
        output.push(escape.unwrap_or(units[index]));
        index += if escape.is_some() { 7 } else { 1 };
    }
    String::from_utf16(&output)
        .map_err(|_| TuningError::BackupInvalid("invalid QoS CLIXML escape".into()))
}

/// The character of a predefined entity or character reference.
fn resolve_reference(reference: &quick_xml::events::BytesRef) -> Option<char> {
    if let Ok(Some(character)) = reference.resolve_char_ref() {
        return Some(character);
    }
    match &**reference {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => None,
    }
}

/// Longer than any start tag of either engine. Reading attributes takes quadratic time.
const MAX_START_TAG: usize = 1024;
const MAX_PROPERTY: usize = 32 * 1024;

pub fn parse_qos_clixml(bytes: &[u8]) -> Result<Vec<QosPolicySpec>> {
    if bytes.len() as u64 > super::MAX_QOS_BYTES {
        return invalid("QoS CLIXML exceeds 4 MiB");
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| TuningError::BackupInvalid("QoS CLIXML must be UTF-8".into()))?;
    let mut reader = Reader::from_str(text.trim_start_matches('\u{feff}'));
    let mut stack = Vec::<String>::new();
    let mut item: Option<BTreeMap<String, String>> = None;
    let mut property: Option<(String, String)> = None;
    let mut raw_items = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => {
                if stack.len() >= 32 || !allowed_xml_tag(event.name().as_ref()) {
                    return invalid("QoS CLIXML has an unsupported element or depth");
                }
                if event.len() > MAX_START_TAG {
                    return invalid("QoS CLIXML start tag is too long");
                }
                let name = event.name().as_ref().to_owned();
                if name == "MS" {
                    if item.is_some() {
                        return invalid("QoS CLIXML has nested property bags");
                    }
                    item = Some(BTreeMap::new());
                }
                if scalar_tag(&name) {
                    let mut prop_name = None;
                    for attribute in event.attributes().with_checks(true) {
                        let attribute = attribute.map_err(|_| {
                            TuningError::BackupInvalid("invalid QoS CLIXML attribute".into())
                        })?;
                        if attribute.key.as_ref() == "N" {
                            prop_name = Some(
                                attribute
                                    .normalized_value(XmlVersion::Implicit1_0)
                                    .map_err(|_| {
                                        TuningError::BackupInvalid(
                                            "invalid QoS property name".into(),
                                        )
                                    })?
                                    .into_owned(),
                            );
                        }
                    }
                    if let Some(prop_name) = prop_name {
                        if item.is_none() || property.is_some() {
                            return invalid("QoS CLIXML property is outside an item");
                        }
                        property = Some((prop_name, String::new()));
                    }
                }
                stack.push(name);
            }
            Ok(Event::Empty(event)) => {
                if !allowed_xml_tag(event.name().as_ref()) {
                    return invalid("QoS CLIXML has an unsupported empty element");
                }
            }
            Ok(Event::Text(value)) => {
                if let Some((_, text)) = property.as_mut() {
                    if text.len() + value.len() > MAX_PROPERTY {
                        return invalid("QoS CLIXML property is too long");
                    }
                    text.push_str(&value);
                }
            }
            Ok(Event::GeneralRef(reference)) => {
                let character = resolve_reference(&reference).ok_or_else(|| {
                    TuningError::BackupInvalid("QoS CLIXML has an unknown entity".into())
                })?;
                if let Some((_, text)) = property.as_mut() {
                    if text.len() + character.len_utf8() > MAX_PROPERTY {
                        return invalid("QoS CLIXML property is too long");
                    }
                    text.push(character);
                }
            }
            Ok(Event::End(event)) => {
                let name = stack
                    .pop()
                    .ok_or_else(|| TuningError::BackupInvalid("unbalanced QoS CLIXML".into()))?;
                if name != event.name().as_ref() {
                    return invalid("unbalanced QoS CLIXML");
                }
                if scalar_tag(&name) && property.is_some() {
                    let (name, value) = property.take().expect("checked");
                    let value = decode_clixml(&value)?;
                    if item
                        .as_mut()
                        .expect("property requires item")
                        .insert(name, value)
                        .is_some()
                    {
                        return invalid("QoS CLIXML has duplicate fields");
                    }
                }
                if name == "MS" {
                    raw_items.push(item.take().expect("MS created item"));
                    if raw_items.len() > 512 {
                        return invalid("QoS CLIXML has more than 512 policies");
                    }
                }
            }
            Ok(Event::Decl(_) | Event::Comment(_)) => {}
            Ok(Event::Eof) => break,
            Ok(_) => return invalid("QoS CLIXML contains unsupported XML content"),
            Err(_) => return invalid("QoS CLIXML could not be parsed"),
        }
    }
    if !stack.is_empty() || item.is_some() || property.is_some() {
        return invalid("QoS CLIXML is incomplete");
    }
    let mut names = HashSet::new();
    raw_items
        .into_iter()
        .map(normalize_qos)
        .map(|result| {
            let spec = result?;
            if !names.insert(spec.name().to_ascii_lowercase()) {
                return invalid("QoS CLIXML has duplicate policy names");
            }
            Ok(spec)
        })
        .collect()
}

fn normalize_qos(mut values: BTreeMap<String, String>) -> Result<QosPolicySpec> {
    let name = values
        .remove("Name")
        .filter(|value| managed_name(value))
        .ok_or_else(|| TuningError::BackupInvalid("QoS policy has an unapproved name".into()))?;
    let dscp = take_number(&mut values, &["Dscp", "DSCPAction", "DSCPValue"])?;
    if dscp > 63 {
        return invalid("QoS DSCP must be in 0..=63");
    }
    let kind = values.remove("Type");
    let port = values
        .remove("Port")
        .or_else(|| values.remove("IPPortMatchCondition"));
    let app = values
        .remove("AppPath")
        .or_else(|| values.remove("AppPathNameMatchCondition"));
    let result = if kind.as_deref() == Some("Port") || (kind.is_none() && port.is_some()) {
        let protocol = values
            .remove("Protocol")
            .or_else(|| values.remove("IPProtocolMatchCondition"))
            .ok_or_else(|| TuningError::BackupInvalid("QoS protocol is missing".into()))?;
        if !matches!(protocol.as_str(), "TCP" | "UDP") {
            return invalid("QoS protocol must be TCP or UDP");
        }
        let port = port
            .ok_or_else(|| TuningError::BackupInvalid("QoS port is missing".into()))?
            .parse::<u16>()
            .map_err(|_| TuningError::BackupInvalid("QoS port is invalid".into()))?;
        if port == 0 {
            return invalid("QoS port must be in 1..=65535");
        }
        QosPolicySpec::Port {
            name,
            protocol,
            port,
            dscp,
        }
    } else if kind.as_deref() == Some("App") || (kind.is_none() && app.is_some()) {
        let app_path =
            app.ok_or_else(|| TuningError::BackupInvalid("QoS app path is missing".into()))?;
        if !valid_windows_exe(&app_path) {
            return invalid("QoS app path must be an absolute local .exe path");
        }
        QosPolicySpec::App {
            name,
            app_path,
            dscp,
        }
    } else {
        return invalid("QoS policy has no supported match condition");
    };
    if !values.is_empty() {
        return invalid("QoS policy has unknown fields");
    }
    Ok(result)
}

fn take_number(values: &mut BTreeMap<String, String>, names: &[&str]) -> Result<u8> {
    let mut found = None;
    for name in names {
        if let Some(value) = values.remove(*name) {
            if found.is_some() {
                return invalid("QoS policy has duplicate DSCP representations");
            }
            found = Some(value);
        }
    }
    found
        .ok_or_else(|| TuningError::BackupInvalid("QoS DSCP is missing".into()))?
        .parse::<u8>()
        .map_err(|_| TuningError::BackupInvalid("invalid QoS DSCP".into()))
}

fn managed_name(name: &str) -> bool {
    // A backup may carry legacy-generic names, so list the name itself as restorable.
    crate::native::managed_qos_name(name, &[name.to_owned()])
}

fn allowed_xml_tag(name: &str) -> bool {
    matches!(
        name,
        "Objs"
            | "Obj"
            | "TN"
            | "T"
            | "TNRef"
            | "LST"
            | "MS"
            | "S"
            | "I32"
            | "I64"
            | "U32"
            | "U64"
            | "B"
    )
}

fn scalar_tag(name: &str) -> bool {
    matches!(name, "S" | "I32" | "I64" | "U32" | "U64" | "B")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
pub struct NicAdvancedRow {
    pub adapter: String,
    pub display_name: String,
    pub registry_keyword: String,
    pub display_value: String,
    pub registry_value: String,
}

/// Column names and `True`/`False` as the legacy engine writes them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RscRow {
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "IPv4Enabled", with = "legacy_bool")]
    pub ipv4_enabled: bool,
    #[serde(rename = "IPv6Enabled", with = "legacy_bool")]
    pub ipv6_enabled: bool,
}

impl RscRow {
    /// What Restore has to switch, as (IPv4, IPv6) for enabling and for disabling.
    #[cfg(any(windows, test))]
    pub fn changes_from(&self, ipv4: bool, ipv6: bool) -> [(bool, bool); 2] {
        [
            (self.ipv4_enabled && !ipv4, self.ipv6_enabled && !ipv6),
            (!self.ipv4_enabled && ipv4, !self.ipv6_enabled && ipv6),
        ]
    }
}

/// The registry values of a NIC property in one CSV field, separated by `;` as in
/// legacy backups.
#[cfg(any(windows, test))]
pub fn join_registry_values(values: &[String]) -> String {
    values.join(";")
}
#[cfg(any(windows, test))]
pub fn split_registry_values(field: &str) -> Vec<String> {
    field.split(';').map(str::to_owned).collect()
}

impl NicAdvancedRow {
    /// Older PowerShell versions exported the type name in place of the value.
    #[cfg(any(windows, test))]
    pub(crate) fn has_registry_value(&self) -> bool {
        !self.registry_keyword.is_empty() && self.registry_value != "System.String[]"
    }

    /// Shared by the writer and the validator: a row Restore can write back.
    pub fn is_restorable(&self) -> bool {
        let has_keyword = !self.registry_keyword.trim().is_empty();
        let has_display = !self.display_name.trim().is_empty();
        !(self.adapter.trim().is_empty()
            || (!has_keyword && !has_display)
            || (has_keyword && self.registry_value.trim().is_empty())
            || (has_display && self.display_value.trim().is_empty()))
    }
}

pub const MAX_NIC_ROWS: usize = 512;

pub fn parse_nic_csv(bytes: &[u8]) -> Result<Vec<NicAdvancedRow>> {
    let rows = parse_csv::<NicAdvancedRow>(bytes, MAX_NIC_ROWS, "NIC advanced")?;
    if rows.is_empty() {
        return invalid("NIC advanced CSV must contain at least one row");
    }
    if rows.iter().any(|row| !row.is_restorable()) {
        return invalid("NIC advanced CSV contains an incomplete row");
    }
    Ok(rows)
}

#[cfg(any(windows, test))]
pub struct NicCsv {
    /// Empty when no restorable row exists.
    pub bytes: Vec<u8>,
    /// Rows left out because Restore could not write them back.
    pub skipped: usize,
    /// Restorable rows left out because of the row limit.
    pub truncated: usize,
}

/// Encodes the restorable rows, up to the validator's row limit.
///
/// Restore needs only the keyword and its value. A row without display text loses its
/// display name too, because both engines refuse a name without a text.
#[cfg(any(windows, test))]
pub fn write_nic_csv(rows: impl IntoIterator<Item = NicAdvancedRow>) -> Result<NicCsv> {
    let (mut rows, skipped): (Vec<_>, Vec<_>) = rows
        .into_iter()
        .map(|mut row| {
            if row.display_value.trim().is_empty() {
                row.display_name.clear();
            }
            row
        })
        .partition(NicAdvancedRow::is_restorable);
    let truncated = rows.len().saturating_sub(MAX_NIC_ROWS);
    rows.truncate(MAX_NIC_ROWS);
    let mut output = NicCsv {
        bytes: Vec::new(),
        skipped: skipped.len(),
        truncated,
    };
    if rows.is_empty() {
        return Ok(output);
    }
    output.bytes = write_csv(&rows, "NIC")?;
    Ok(output)
}

pub const MAX_RSC_ROWS: usize = 64;

/// Encodes RSC rows; empty when there are none.
#[cfg(any(windows, test))]
pub fn write_rsc_csv(rows: &[RscRow]) -> Result<Vec<u8>> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    write_csv(rows, "RSC")
}

#[cfg(any(windows, test))]
fn write_csv<T: Serialize>(rows: &[T], label: &str) -> Result<Vec<u8>> {
    let mut writer = csv::Writer::from_writer(Vec::new());
    for row in rows {
        writer
            .serialize(row)
            .map_err(|error| TuningError::BackupInvalid(format!("encode {label} CSV: {error}")))?;
    }
    writer
        .into_inner()
        .map_err(|error| TuningError::BackupInvalid(format!("finish {label} CSV: {error}")))
}

pub fn parse_rsc_csv(bytes: &[u8]) -> Result<Vec<RscRow>> {
    let rows = parse_csv::<RscRow>(bytes, MAX_RSC_ROWS, "RSC")?;
    if rows.is_empty() || rows.iter().any(|row| row.name.trim().is_empty()) {
        return invalid("RSC CSV contains an invalid row");
    }
    Ok(rows)
}

fn parse_csv<T: for<'de> Deserialize<'de>>(
    bytes: &[u8],
    maximum: usize,
    label: &str,
) -> Result<Vec<T>> {
    if bytes.len() as u64 > super::MAX_CSV_BYTES {
        return invalid(&format!("{label} CSV exceeds 1 MiB"));
    }
    let mut reader = csv::ReaderBuilder::new().flexible(false).from_reader(bytes);
    let mut rows = Vec::new();
    for value in reader.deserialize() {
        rows.push(value.map_err(|error| {
            TuningError::BackupInvalid(format!("invalid {label} CSV: {error}"))
        })?);
        if rows.len() > maximum {
            return invalid(&format!("{label} CSV exceeds {maximum} rows"));
        }
    }
    Ok(rows)
}

mod legacy_bool {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(value: &bool, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(if *value { "True" } else { "False" })
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
        match String::deserialize(deserializer)?.as_str() {
            "True" => Ok(true),
            "False" => Ok(false),
            _ => Err(D::Error::custom("boolean must be exactly True or False")),
        }
    }
}

fn invalid<T>(message: &str) -> Result<T> {
    Err(TuningError::BackupInvalid(message.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(fields: &str) -> Vec<u8> {
        format!("<Objs><LST><Obj><MS>{fields}</MS></Obj></LST></Objs>").into_bytes()
    }

    #[test]
    fn qos_policy_requires_name_dscp_and_protocol() {
        let cases = [
            r#"<S N="Type">Port</S><S N="Protocol">UDP</S><U32 N="Port">3074</U32><U32 N="Dscp">46</U32>"#,
            r#"<S N="Name">NETWORK_LANTERN_QOS_PORT_3074</S><S N="Type">Port</S><S N="Protocol">UDP</S><U32 N="Port">3074</U32>"#,
            r#"<S N="Name">NETWORK_LANTERN_QOS_PORT_3074</S><S N="Type">Port</S><U32 N="Port">3074</U32><U32 N="Dscp">46</U32>"#,
        ];
        for fields in cases {
            assert!(matches!(
                parse_qos_clixml(&policy(fields)),
                Err(TuningError::BackupInvalid(_))
            ));
        }
    }

    fn nic(keyword: &str, registry_value: &str) -> NicAdvancedRow {
        NicAdvancedRow {
            adapter: "Ethernet".into(),
            display_name: String::new(),
            registry_keyword: keyword.into(),
            display_value: String::new(),
            registry_value: registry_value.into(),
        }
    }

    #[test]
    fn managed_name_handles_non_ascii_names_without_panicking() {
        assert!(managed_name("QoS_APP_0"));
        assert!(!managed_name("QoS_APPé_x"));
    }

    #[test]
    fn nic_writer_keeps_a_setting_without_display_text() {
        let mut plain = nic("*EEE", "1");
        plain.display_value.clear();
        let csv = write_nic_csv([plain]).unwrap();
        assert_eq!(csv.skipped, 0);
        let rows = parse_nic_csv(&csv.bytes).unwrap();
        assert_eq!(
            (
                rows[0].registry_keyword.as_str(),
                rows[0].registry_value.as_str()
            ),
            ("*EEE", "1")
        );
    }
    #[test]
    fn nic_writer_skips_rows_the_validator_rejects() {
        let unset = nic("NetworkAddress", "");
        assert!(!unset.is_restorable());
        let csv = write_nic_csv([nic("*EEE", "1"), unset]).unwrap();
        assert_eq!((csv.skipped, csv.truncated), (1, 0));
        assert_eq!(parse_nic_csv(&csv.bytes).unwrap(), vec![nic("*EEE", "1")]);
        assert!(
            write_nic_csv([nic("NetworkAddress", "")])
                .unwrap()
                .bytes
                .is_empty()
        );
    }

    #[test]
    fn a_type_name_in_an_old_backup_is_no_registry_value() {
        assert!(nic("*EEE", "1").has_registry_value());
        assert!(!nic("*EEE", "System.String[]").has_registry_value());
        assert!(!nic("", "1").has_registry_value());
        // The rest of such a backup stays usable.
        assert!(nic("*EEE", "System.String[]").is_restorable());
    }
    #[test]
    fn nic_writer_caps_rows_at_the_validator_limit() {
        let rows = (0..MAX_NIC_ROWS + 3).map(|index| nic(&format!("K{index}"), "1"));
        let csv = write_nic_csv(rows).unwrap();
        assert_eq!(csv.truncated, 3);
        assert_eq!(parse_nic_csv(&csv.bytes).unwrap().len(), MAX_NIC_ROWS);
    }

    #[test]
    fn registry_export_round_trips_through_the_parsers() {
        const QOS: &str = "SYSTEM\\CurrentControlSet\\Services\\Tcpip\\QoS";
        for value in [
            RegistryValue::Missing,
            RegistryValue::String("1".into()),
            RegistryValue::String("a\\b\"c".into()),
        ] {
            let text =
                render_registry_export(&[(QOS, vec![("Do not use NLA", value.clone())])]).unwrap();
            let parsed = parse_tcpip_qos_backup(text.as_bytes()).unwrap();
            assert_eq!(parsed.values().next().unwrap()["Do not use NLA"], value);
        }
        let text = render_registry_export(&[(
            "SYSTEM\\CurrentControlSet\\Services\\AFD\\Parameters",
            vec![("FastSendDatagramThreshold", RegistryValue::Dword(0x5dc))],
        )])
        .unwrap();
        let broken = RegistryValue::String("1\n".into());
        assert!(render_registry_export(&[(QOS, vec![("Do not use NLA", broken)])]).is_err());
        let parsed = parse_registry_backup(text.as_bytes(), false).unwrap();
        assert_eq!(
            parsed.values().next().unwrap()["FastSendDatagramThreshold"],
            RegistryValue::Dword(0x5dc)
        );
    }

    #[test]
    fn rsc_rows_round_trip_and_match_the_legacy_format() {
        let row = RscRow {
            name: "Ethernet".into(),
            ipv4_enabled: true,
            ipv6_enabled: false,
        };
        let legacy =
            b"\"Name\",\"IPv4Enabled\",\"IPv6Enabled\"\r\n\"Ethernet\",\"True\",\"False\"\r\n";
        assert_eq!(parse_rsc_csv(legacy).unwrap(), std::slice::from_ref(&row));
        let written = write_rsc_csv(std::slice::from_ref(&row)).unwrap();
        assert_eq!(parse_rsc_csv(&written).unwrap(), std::slice::from_ref(&row));
        assert_eq!(row.changes_from(true, false), [(false, false); 2]);
        assert_eq!(
            row.changes_from(false, true),
            [(true, false), (false, true)]
        );
        assert!(write_rsc_csv(&[]).unwrap().is_empty());
    }

    #[test]
    fn registry_values_round_trip_as_a_list() {
        let values = ["1".to_owned(), "2".to_owned()];
        assert_eq!(join_registry_values(&values), "1;2");
        assert_eq!(split_registry_values("1;2"), values);
        assert_eq!(split_registry_values("0"), ["0"]);
    }

    #[test]
    fn written_policies_read_back_unchanged() {
        let policies = [
            QosPolicySpec::app(
                "NETWORK_LANTERN_QOS_APP_0".into(),
                "C:\\R & D\\it's <a> _x0041_.exe".into(),
                46,
            ),
            QosPolicySpec::port("NDS_QOS_PORT_1".into(), "TCP".into(), 1, 0),
        ];
        let written = write_qos_clixml(&policies);
        assert_eq!(parse_qos_clixml(written.as_bytes()).unwrap(), policies);
    }

    fn app_policy(path: &str) -> Vec<u8> {
        policy(&format!(
            r#"<S N="Name">NETWORK_LANTERN_QOS_APP_0</S><S N="Type">App</S><S N="AppPath">{path}</S><U32 N="Dscp">46</U32>"#
        ))
    }

    fn app_path(bytes: &[u8]) -> String {
        match parse_qos_clixml(bytes).unwrap().remove(0) {
            QosPolicySpec::App { app_path, .. } => app_path,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn application_paths_survive_xml_and_clixml_escapes() {
        let entities = app_policy("C:\\R &amp; D\\it&apos;s &#x41;.exe");
        assert_eq!(app_path(&entities), "C:\\R & D\\it's A.exe");
        let clixml = app_policy("C:\\Games\\game_x005F_x64.exe");
        assert_eq!(app_path(&clixml), "C:\\Games\\game_x64.exe");
        assert!(parse_qos_clixml(&app_policy("C:\\a&nbsp;b.exe")).is_err());
    }

    #[test]
    fn oversized_start_tags_are_refused() {
        let attributes = (0..1000)
            .map(|i| format!(" a{i}=\"1\""))
            .collect::<String>();
        let fields = format!("<S N=\"Name\"{attributes}>NETWORK_LANTERN_QOS_PORT_1</S>");
        let error = parse_qos_clixml(&policy(&fields)).unwrap_err().to_string();
        assert!(error.contains("too long"), "{error}");
    }

    #[test]
    fn qos_policy_accepts_complete_tcp_and_udp_provider_values() {
        for protocol in ["TCP", "UDP"] {
            let fields = format!(
                r#"<S N="Name">NETWORK_LANTERN_QOS_PORT_3074</S><S N="Type">Port</S><S N="Protocol">{protocol}</S><U32 N="Port">3074</U32><U32 N="Dscp">46</U32>"#
            );
            let parsed = parse_qos_clixml(&policy(&fields)).unwrap();
            assert_eq!(parsed.len(), 1);
        }
    }
}
