//! Dynamic USBGuard integration for exporting USB ports safely.
//!
//! While a port is enabled, usbflow keeps a temporary USBGuard rule at the top
//! of the rule set:
//!
//! ```text
//! block via-port "<busid>" label "usbflow"
//! ```
//!
//! New devices on that port stay unauthorized until `usbip-host` owns them.
//! Android phones reset their USB gadget when a generic host driver configures
//! and then releases them, so holding the device back avoids that disconnect
//! during ADB/MTP mode switches. After binding, usbflow authorizes the device
//! with `usbguard allow-device`; when the port is disabled the temporary rule
//! is removed again and the device is released back to local drivers.
//!
//! The rule is appended with `--temporary` and labeled so leftovers from an
//! unclean shutdown are cleaned up on the next start. If USBGuard is not
//! installed or its daemon is not running, all operations become no-ops and
//! the sysfs authorization fallback still works.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::sysfs::is_safe_busid;

const LABEL: &str = "usbflow";
const CLI_TIMEOUT: Duration = Duration::from_millis(1500);
const MAX_RULE_LEN: usize = 4096;

/// Parameters exposed by the USBGuard daemon and their accepted values.
pub const PARAMETERS: &[(&str, &[&str])] = &[
    ("ImplicitPolicyTarget", &["allow", "block", "reject"]),
    ("InsertedDevicePolicy", &["block", "reject", "apply-policy"]),
];
const RETRY_INTERVAL: Duration = Duration::from_secs(5);
const RECONCILE_INTERVAL: Duration = Duration::from_secs(5);

struct CliOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

fn cli_detail(output: &CliOutput) -> String {
    let stderr = output.stderr.trim();
    if !stderr.is_empty() {
        return stderr.to_string();
    }
    let stdout = output.stdout.trim();
    if !stdout.is_empty() {
        return stdout.to_string();
    }
    "command failed".into()
}

/// One USBGuard device or policy rule as reported by the CLI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsbguardRule {
    pub id: u32,
    pub target: String,
    pub rule: String,
    pub name: Option<String>,
    pub serial: Option<String>,
    pub vid_pid: Option<String>,
    pub via_port: Option<String>,
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsbguardParameter {
    pub name: String,
    pub value: String,
}

/// Snapshot used by the dashboard and TUI to manage USBGuard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsbguardSnapshot {
    pub available: bool,
    pub error: Option<String>,
    pub auto_authorize: bool,
    pub devices: Vec<UsbguardRule>,
    pub rules: Vec<UsbguardRule>,
    pub parameters: Vec<UsbguardParameter>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceTarget {
    Allow,
    Block,
    Reject,
}

impl DeviceTarget {
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "allow" => Ok(Self::Allow),
            "block" => Ok(Self::Block),
            "reject" => Ok(Self::Reject),
            other => bail!("unknown USBGuard target {other:?} (expected allow, block or reject)"),
        }
    }

    fn command(self) -> &'static str {
        match self {
            Self::Allow => "allow-device",
            Self::Block => "block-device",
            Self::Reject => "reject-device",
        }
    }
}

fn run_cli(program: &OsStr, args: &[&str], timeout: Duration) -> Result<CliOutput> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot execute {}", program.to_string_lossy()))?;
    let mut stdout_pipe = child.stdout.take().context("missing stdout pipe")?;
    let mut stderr_pipe = child.stderr.take().context("missing stderr pipe")?;
    let stdout_reader = thread::spawn(move || {
        let mut buf = String::new();
        let _ = stdout_pipe.read_to_string(&mut buf);
        buf
    });
    let stderr_reader = thread::spawn(move || {
        let mut buf = String::new();
        let _ = stderr_pipe.read_to_string(&mut buf);
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_reader.join();
                    let _ = stderr_reader.join();
                    bail!("usbguard CLI timed out");
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(err).context("cannot wait for usbguard CLI");
            }
        }
    };
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    Ok(CliOutput {
        success: status.success(),
        stdout,
        stderr,
    })
}

/// Ask USBGuard to authorize the device behind `busid`.
///
/// Used after `usbip-host` owns the device. Returns false when the CLI or
/// daemon is unavailable so callers can fall back to sysfs authorization.
pub fn try_allow_device(busid: &str) -> bool {
    try_allow_device_with(OsStr::new("usbguard"), busid)
}

fn try_allow_device_with(program: &OsStr, busid: &str) -> bool {
    if !is_safe_busid(busid) {
        return false;
    }
    let rule = format!("via-port \"{busid}\"");
    match run_cli(program, &["allow-device", &rule], CLI_TIMEOUT) {
        Ok(output) if output.success => true,
        Ok(output) => {
            tracing::debug!(
                busid,
                stderr = %output.stderr.trim(),
                "usbguard allow-device failed; using sysfs authorization"
            );
            false
        }
        Err(err) => {
            tracing::debug!(
                busid,
                error = %err,
                "usbguard CLI is not available; using sysfs authorization"
            );
            false
        }
    }
}

fn rule_spec(busid: &str) -> String {
    format!("block via-port \"{busid}\" label \"{LABEL}\"")
}

fn parse_rule_id(stdout: &str) -> Option<u32> {
    stdout.lines().next()?.trim().parse().ok()
}

struct RuleToken {
    text: String,
    quoted: bool,
}

fn tokenize_rule(rule: &str) -> Vec<RuleToken> {
    let mut tokens = Vec::new();
    let mut chars = rule.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        if ch == '"' {
            chars.next();
            let mut value = String::new();
            while let Some(inner) = chars.next() {
                match inner {
                    '\\' => {
                        if let Some(escaped) = chars.next() {
                            value.push(escaped);
                        }
                    }
                    '"' => break,
                    other => value.push(other),
                }
            }
            tokens.push(RuleToken {
                text: value,
                quoted: true,
            });
        } else if ch == '{' || ch == '}' {
            chars.next();
            tokens.push(RuleToken {
                text: ch.to_string(),
                quoted: false,
            });
        } else {
            let mut value = String::new();
            while let Some(&next) = chars.peek() {
                if next.is_whitespace() || matches!(next, '{' | '}' | '"') {
                    break;
                }
                value.push(next);
                chars.next();
            }
            tokens.push(RuleToken {
                text: value,
                quoted: false,
            });
        }
    }
    tokens
}

fn display_text(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { '\u{fffd}' } else { ch })
        .collect()
}

fn parse_entry(id: u32, rule: &str) -> UsbguardRule {
    let trimmed = display_text(rule.trim());
    let tokens = tokenize_rule(&trimmed);
    let target = tokens
        .first()
        .map(|token| token.text.clone())
        .unwrap_or_else(|| "unknown".into());
    let mut name = None;
    let mut serial = None;
    let mut vid_pid = None;
    let mut via_port = None;
    let mut label = None;
    let mut index = 0;
    while index < tokens.len() {
        if tokens[index].quoted {
            index += 1;
            continue;
        }
        let value = tokens.get(index + 1).map(|token| token.text.clone());
        match tokens[index].text.as_str() {
            "name" => name = value,
            "serial" => serial = value,
            "id" => vid_pid = value,
            "via-port" => via_port = value,
            "label" => label = value,
            _ => {}
        }
        if matches!(
            tokens[index].text.as_str(),
            "name" | "serial" | "id" | "via-port" | "label"
        ) {
            index += 2;
        } else {
            index += 1;
        }
    }
    UsbguardRule {
        id,
        target: display_text(&target),
        rule: trimmed,
        name: name.map(|value| display_text(&value)),
        serial: serial.map(|value| display_text(&value)),
        vid_pid: vid_pid.map(|value| display_text(&value)),
        via_port: via_port.map(|value| display_text(&value)),
        label: label.map(|value| display_text(&value)),
    }
}

fn parse_rule_line(line: &str) -> Option<UsbguardRule> {
    let (id, rule) = line.split_once(':')?;
    let id = id.trim().parse::<u32>().ok()?;
    Some(parse_entry(id, rule))
}

fn parse_rules(stdout: &str) -> Vec<UsbguardRule> {
    stdout.lines().filter_map(parse_rule_line).collect()
}

fn validate_rule(rule: &str) -> Result<String> {
    if rule.chars().any(|ch| ch.is_control() || ch == '\u{0}') {
        bail!("USBGuard rule contains control characters");
    }
    let trimmed = rule.trim();
    if trimmed.is_empty() {
        bail!("USBGuard rule must not be empty");
    }
    if trimmed.len() > MAX_RULE_LEN {
        bail!("USBGuard rule is longer than {MAX_RULE_LEN} bytes");
    }
    let target = trimmed.split_whitespace().next().unwrap_or("");
    if !matches!(target, "allow" | "block" | "reject" | "match") {
        bail!("USBGuard rule must start with allow, block, reject or match");
    }
    Ok(trimmed.to_string())
}

fn parameter_values(name: &str) -> Option<&'static [&'static str]> {
    PARAMETERS
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .map(|(_, values)| *values)
}

fn validate_parameter(name: &str, value: Option<&str>) -> Result<&'static [&'static str]> {
    let values =
        parameter_values(name).with_context(|| format!("unknown USBGuard parameter {name:?}"))?;
    if let Some(value) = value {
        if !values.contains(&value) {
            bail!(
                "invalid value {value:?} for USBGuard parameter {name} (expected {})",
                values.join(", ")
            );
        }
    }
    Ok(values)
}

struct Inner {
    initialized: bool,
    available: bool,
    next_reconcile: Option<Instant>,
    rules: BTreeMap<String, u32>,
}

/// Manages USBGuard temporary port guards and interactive policy changes.
pub struct UsbGuard {
    program: OsString,
    cli: Mutex<()>,
    inner: Mutex<Inner>,
}

impl Default for UsbGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl UsbGuard {
    pub fn new() -> Self {
        Self::with_program("usbguard")
    }

    pub(crate) fn with_program(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            cli: Mutex::new(()),
            inner: Mutex::new(Inner {
                initialized: false,
                available: false,
                next_reconcile: None,
                rules: BTreeMap::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn run(&self, args: &[&str]) -> Result<CliOutput> {
        let _guard = self.cli.lock().unwrap_or_else(|e| e.into_inner());
        run_cli(&self.program, args, CLI_TIMEOUT)
    }

    fn list_rules_for(&self, label: Option<&str>) -> Result<Vec<UsbguardRule>> {
        let output = match label {
            Some(label) => self.run(&["list-rules", "--label", label])?,
            None => self.run(&["list-rules"])?,
        };
        if !output.success {
            bail!("usbguard list-rules failed: {}", cli_detail(&output));
        }
        Ok(parse_rules(&output.stdout))
    }

    fn list_rules(&self) -> Result<Vec<UsbguardRule>> {
        self.list_rules_for(Some(LABEL))
    }

    fn list_rules_all(&self) -> Result<Vec<UsbguardRule>> {
        self.list_rules_for(None)
    }

    fn list_devices(&self) -> Result<Vec<UsbguardRule>> {
        let output = self.run(&["list-devices"])?;
        if !output.success {
            bail!("usbguard list-devices failed: {}", cli_detail(&output));
        }
        Ok(parse_rules(&output.stdout))
    }

    /// Collect devices, rules and parameters for the management UI.
    pub fn snapshot(&self, auto_authorize: bool) -> UsbguardSnapshot {
        let unavailable = |err: anyhow::Error| UsbguardSnapshot {
            available: false,
            error: Some(format!("{err:#}")),
            auto_authorize,
            devices: Vec::new(),
            rules: Vec::new(),
            parameters: Vec::new(),
        };
        let devices = match self.list_devices() {
            Ok(devices) => devices,
            Err(err) => return unavailable(err),
        };
        let mut errors = Vec::new();
        let rules = match self.list_rules_all() {
            Ok(rules) => rules,
            Err(err) => {
                errors.push(format!("{err:#}"));
                Vec::new()
            }
        };
        let mut parameters = Vec::new();
        for (name, _) in PARAMETERS {
            match self.get_parameter(name) {
                Ok(value) => parameters.push(UsbguardParameter {
                    name: (*name).to_string(),
                    value,
                }),
                Err(err) => errors.push(format!("{err:#}")),
            }
        }
        UsbguardSnapshot {
            available: true,
            error: (!errors.is_empty()).then(|| errors.join("; ")),
            auto_authorize,
            devices,
            rules,
            parameters,
        }
    }

    /// Return the safe busid attached to a current device ID.
    pub fn device_busid(&self, id: u32) -> Result<Option<String>> {
        Ok(self
            .list_devices()?
            .into_iter()
            .find(|device| device.id == id)
            .and_then(|device| device.via_port)
            .filter(|busid| is_safe_busid(busid)))
    }

    /// Apply allow/block/reject to a current device ID.
    pub fn apply_device(&self, id: u32, target: &str, permanent: bool) -> Result<()> {
        let target = DeviceTarget::parse(target)?;
        let id = id.to_string();
        let mut args = vec![target.command()];
        if permanent {
            args.push("--permanent");
        }
        args.push(&id);
        let output = self.run(&args)?;
        if !output.success {
            bail!(
                "usbguard {} failed: {}",
                target.command(),
                cli_detail(&output)
            );
        }
        tracing::info!(
            device_id = id,
            target = target.command(),
            permanent,
            "USBGuard device policy applied"
        );
        Ok(())
    }

    /// Add a rule to the policy. Temporary rules disappear on USBGuard restart.
    pub fn append_rule(&self, rule: &str, after: Option<u32>, temporary: bool) -> Result<u32> {
        let rule = validate_rule(rule)?;
        let after = after.map(|id| id.to_string());
        let mut args = vec!["append-rule"];
        if let Some(after) = after.as_deref() {
            args.push("--after");
            args.push(after);
        }
        if temporary {
            args.push("--temporary");
        }
        args.push("--");
        args.push(&rule);
        let output = self.run(&args)?;
        if !output.success {
            bail!("usbguard append-rule failed: {}", cli_detail(&output));
        }
        parse_rule_id(&output.stdout).context("usbguard append-rule did not return a rule id")
    }

    pub fn remove_rule(&self, id: u32) -> Result<()> {
        let id = id.to_string();
        let output = self.run(&["remove-rule", &id])?;
        if !output.success {
            bail!("usbguard remove-rule failed: {}", cli_detail(&output));
        }
        Ok(())
    }

    fn allow_device(&self, busid: &str) -> Result<()> {
        let rule = format!("via-port \"{busid}\"");
        let output = self.run(&["allow-device", &rule])?;
        if !output.success {
            bail!("usbguard allow-device failed: {}", cli_detail(&output));
        }
        Ok(())
    }

    pub fn get_parameter(&self, name: &str) -> Result<String> {
        validate_parameter(name, None)?;
        let output = self.run(&["get-parameter", name])?;
        if !output.success {
            bail!("usbguard get-parameter failed: {}", cli_detail(&output));
        }
        Ok(output.stdout.trim().to_string())
    }

    pub fn set_parameter(&self, name: &str, value: &str) -> Result<()> {
        validate_parameter(name, Some(value))?;
        let output = self.run(&["set-parameter", "--", name, value])?;
        if !output.success {
            bail!("usbguard set-parameter failed: {}", cli_detail(&output));
        }
        tracing::info!(parameter = name, value, "USBGuard parameter updated");
        Ok(())
    }

    fn refresh_map(entries: &[UsbguardRule]) -> BTreeMap<String, u32> {
        let mut map = BTreeMap::new();
        for entry in entries {
            let Some(busid) = entry
                .via_port
                .as_deref()
                .filter(|busid| is_safe_busid(busid))
            else {
                continue;
            };
            map.entry(busid.to_string()).or_insert(entry.id);
        }
        map
    }

    /// Probe USBGuard if needed and make sure `busid` has a guard rule.
    ///
    /// Called when a port is enabled, before the device is handed to
    /// `usbip-host`.
    pub fn protect_port(&self, busid: &str) {
        if !is_safe_busid(busid) {
            return;
        }
        let mut inner = self.lock();
        if !inner.available {
            let now = Instant::now();
            if inner.next_reconcile.map(|at| now < at).unwrap_or(false) {
                return;
            }
            match self.list_rules() {
                Ok(entries) => {
                    if !inner.available {
                        tracing::info!("USBGuard is available; managing temporary port rules");
                    }
                    inner.initialized = true;
                    inner.available = true;
                    inner.rules = Self::refresh_map(&entries);
                }
                Err(err) => {
                    if !inner.initialized {
                        tracing::debug!(error = %err, "USBGuard unavailable; using sysfs authorization");
                    }
                    inner.initialized = true;
                    inner.available = false;
                    inner.rules.clear();
                    inner.next_reconcile = Some(now + RETRY_INTERVAL);
                    return;
                }
            }
        }
        if inner.rules.contains_key(busid) {
            return;
        }
        let spec = rule_spec(busid);
        match self.append_rule(&spec, Some(0), true) {
            Ok(id) => {
                inner.rules.insert(busid.to_string(), id);
                tracing::info!(%busid, rule_id = id, "USBGuard temporary port guard installed");
            }
            Err(err) => {
                inner.available = false;
                inner.rules.clear();
                inner.next_reconcile = Some(Instant::now() + RETRY_INTERVAL);
                tracing::debug!(
                    %busid,
                    error = %err,
                    "cannot install USBGuard temporary port guard"
                );
            }
        }
    }

    /// Reconcile temporary rules with the currently enabled port set.
    ///
    /// When `auto_authorize` is off or a port is no longer enabled, stale
    /// usbflow rules are removed and matching devices are authorized again so
    /// they can return to their local drivers. `force` bypasses the periodic
    /// retry interval (used on daemon startup).
    ///
    /// Returns the busids whose guard was removed while their port was not
    /// active, so the caller can apply a sysfs authorization fallback.
    pub fn reconcile(
        &self,
        enabled: &BTreeSet<String>,
        auto_authorize: bool,
        force: bool,
    ) -> Vec<String> {
        let mut released = Vec::new();
        let mut inner = self.lock();
        let now = Instant::now();
        if !force && inner.next_reconcile.map(|at| now < at).unwrap_or(false) {
            return released;
        }

        let entries = match self.list_rules() {
            Ok(entries) => entries,
            Err(err) => {
                if inner.available {
                    tracing::warn!(error = %err, "USBGuard became unavailable");
                } else if !inner.initialized {
                    tracing::debug!(error = %err, "USBGuard unavailable; using sysfs authorization");
                }
                inner.initialized = true;
                inner.available = false;
                inner.rules.clear();
                inner.next_reconcile = Some(now + RETRY_INTERVAL);
                return released;
            }
        };
        if !inner.available {
            tracing::info!("USBGuard is available; managing temporary port rules");
        }
        inner.initialized = true;
        inner.available = true;

        let mut kept = BTreeMap::new();
        for entry in entries {
            let Some(busid) = entry
                .via_port
                .as_deref()
                .filter(|busid| is_safe_busid(busid))
                .map(str::to_string)
            else {
                continue;
            };
            let active = auto_authorize && enabled.contains(&busid);
            if active && !kept.contains_key(&busid) {
                kept.insert(busid, entry.id);
                continue;
            }
            if let Err(err) = self.remove_rule(entry.id) {
                tracing::debug!(
                    %busid,
                    rule_id = entry.id,
                    error = %err,
                    "cannot remove stale USBGuard temporary port guard"
                );
                if active && !kept.contains_key(&busid) {
                    kept.insert(busid, entry.id);
                }
                continue;
            }
            tracing::info!(
                %busid,
                rule_id = entry.id,
                "USBGuard temporary port guard removed"
            );
            if !active {
                match self.allow_device(&busid) {
                    Ok(()) => tracing::debug!(
                        %busid,
                        "USBGuard device authorization restored after removing port guard"
                    ),
                    Err(err) => tracing::debug!(
                        %busid,
                        error = %err,
                        "cannot restore USBGuard device authorization"
                    ),
                }
                released.push(busid);
            }
        }

        if auto_authorize {
            for busid in enabled {
                if kept.contains_key(busid) {
                    continue;
                }
                let spec = rule_spec(busid);
                match self.append_rule(&spec, Some(0), true) {
                    Ok(id) => {
                        kept.insert(busid.clone(), id);
                        tracing::info!(
                            %busid,
                            rule_id = id,
                            "USBGuard temporary port guard installed"
                        );
                    }
                    Err(err) => {
                        tracing::debug!(
                            %busid,
                            error = %err,
                            "cannot install USBGuard temporary port guard"
                        );
                    }
                }
            }
        }
        inner.rules = kept;
        inner.next_reconcile = Some(now + RECONCILE_INTERVAL);
        released
    }

    /// Remove the temporary rule for a disabled port and let its device be
    /// used by local drivers again.
    pub fn release_port(&self, busid: &str) {
        if !is_safe_busid(busid) {
            return;
        }
        let mut inner = self.lock();
        if !inner.available {
            return;
        }
        let Some(id) = inner.rules.remove(busid) else {
            return;
        };
        if let Err(err) = self.remove_rule(id) {
            inner.rules.insert(busid.to_string(), id);
            tracing::debug!(
                %busid,
                rule_id = id,
                error = %err,
                "cannot remove USBGuard temporary port guard"
            );
            return;
        }
        tracing::info!(
            %busid,
            rule_id = id,
            "USBGuard temporary port guard removed"
        );
        match self.allow_device(busid) {
            Ok(()) => tracing::debug!(
                %busid,
                "USBGuard device authorization restored after disabling port"
            ),
            Err(err) => tracing::debug!(
                %busid,
                error = %err,
                "cannot restore USBGuard device authorization after disabling port"
            ),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn parses_labeled_rules_and_device_attributes() {
        let entries = parse_rules(
            "7: block via-port \"1-2\" label \"usbflow\"\n\
             8: allow id 18d1:4ee7 serial \"abc\" name \"Pixel \\\"7\\\"\" via-port \"2-1\" label \"other\"\n\
             not-a-rule\n\
             9: block label \"usbflow\"\n",
        );
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].id, 7);
        assert_eq!(entries[0].target, "block");
        assert_eq!(entries[0].via_port.as_deref(), Some("1-2"));
        assert_eq!(entries[0].label.as_deref(), Some("usbflow"));
        assert_eq!(entries[1].id, 8);
        assert_eq!(entries[1].target, "allow");
        assert_eq!(entries[1].vid_pid.as_deref(), Some("18d1:4ee7"));
        assert_eq!(entries[1].serial.as_deref(), Some("abc"));
        assert_eq!(entries[1].name.as_deref(), Some("Pixel \"7\""));
        assert_eq!(entries[1].via_port.as_deref(), Some("2-1"));
        assert_eq!(entries[1].label.as_deref(), Some("other"));
        assert_eq!(entries[2].id, 9);
        assert_eq!(entries[2].via_port, None);
        assert_eq!(entries[2].label.as_deref(), Some("usbflow"));
        assert_eq!(parse_rule_id("42\n"), Some(42));
        assert_eq!(rule_spec("1-2"), "block via-port \"1-2\" label \"usbflow\"");
        let nasty = parse_entry(1, "allow name \"bad\u{1b}[31m\"");
        assert_eq!(nasty.name.as_deref(), Some("bad\u{fffd}[31m"));
        assert!(!nasty.rule.contains('\u{1b}'));
    }

    pub(crate) fn fake_usbguard(dir: &std::path::Path) -> std::path::PathBuf {
        let script = dir.join("usbguard-fake.sh");
        let state = dir.join("rules.state");
        let devices = dir.join("devices.state");
        let next = dir.join("rules.next");
        let log = dir.join("cli.log");
        let allow = dir.join("allow.log");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 state=\"{state}\"\n\
                 devices=\"{devices}\"\n\
                 next=\"{next}\"\n\
                 log=\"{log}\"\n\
                 allow=\"{allow}\"\n\
                 printf '%s|' \"$@\" >> \"$log\"\n\
                 printf '\\n' >> \"$log\"\n\
                 cmd=\"$1\"\n\
                 shift\n\
                 case \"$cmd\" in\n\
                   list-rules)\n\
                     label=\"\"\n\
                     while [ $# -gt 0 ]; do\n\
                       if [ \"$1\" = \"--label\" ]; then label=\"$2\"; shift 2; else shift; fi\n\
                     done\n\
                     if [ -n \"$label\" ]; then\n\
                       if [ -f \"$state\" ]; then grep \"label \\\"$label\\\"\" \"$state\" || true; fi\n\
                     else\n\
                       if [ -f \"$state\" ]; then cat \"$state\"; fi\n\
                     fi\n\
                     ;;\n\
                   list-devices)\n\
                     if [ -f \"$devices\" ]; then cat \"$devices\"; fi\n\
                     ;;\n\
                   append-rule)\n\
                     rule=\"\"\n\
                     for arg in \"$@\"; do rule=\"$arg\"; done\n\
                     id=$(cat \"$next\" 2>/dev/null || echo 100)\n\
                     echo $((id + 1)) > \"$next\"\n\
                     echo \"$id: $rule\" >> \"$state\"\n\
                     echo \"$id\"\n\
                     ;;\n\
                   remove-rule)\n\
                     id=\"$1\"\n\
                     tmp=\"$state.tmp\"\n\
                     if [ -f \"$state\" ]; then\n\
                       grep -v \"^$id: \" \"$state\" > \"$tmp\" || true\n\
                       mv \"$tmp\" \"$state\"\n\
                     fi\n\
                     ;;\n\
                   allow-device)\n\
                     printf '%s ' \"$@\" >> \"$allow\"\n\
                     printf '\\n' >> \"$allow\"\n\
                     ;;\n\
                   get-parameter)\n\
                     case \"$1\" in\n\
                       ImplicitPolicyTarget) echo block ;;\n\
                       InsertedDevicePolicy) echo apply-policy ;;\n\
                       *) echo \"unknown parameter\" >&2; exit 1 ;;\n\
                     esac\n\
                     ;;\n\
                   set-parameter)\n\
                     ;;\n\
                 esac\n\
                 exit 0\n",
                state = state.display(),
                devices = devices.display(),
                next = next.display(),
                log = log.display(),
                allow = allow.display(),
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
        fs::write(&state, "5: block via-port \"1-9\" label \"usbflow\"\n").unwrap();
        script
    }

    #[test]
    fn snapshot_lists_devices_rules_and_parameters() {
        let tmp = tempfile::tempdir().unwrap();
        let script = fake_usbguard(tmp.path());
        fs::write(
            tmp.path().join("devices.state"),
            "12: allow id 18d1:4ee7 serial \"abc\" name \"Pixel 7\" via-port \"1-2\"\n\
             13: block id 1d6b:0002 name \"Root Hub\" via-port \"1-0:1.0\"\n",
        )
        .unwrap();
        let guard = UsbGuard::with_program(&script);
        let snapshot = guard.snapshot(true);
        assert!(snapshot.available);
        assert_eq!(snapshot.error, None);
        assert!(snapshot.auto_authorize);
        assert_eq!(snapshot.devices.len(), 2);
        assert_eq!(snapshot.devices[0].id, 12);
        assert_eq!(snapshot.devices[0].target, "allow");
        assert_eq!(snapshot.devices[0].name.as_deref(), Some("Pixel 7"));
        assert_eq!(snapshot.devices[0].vid_pid.as_deref(), Some("18d1:4ee7"));
        assert_eq!(snapshot.devices[0].via_port.as_deref(), Some("1-2"));
        assert_eq!(snapshot.devices[1].target, "block");
        assert_eq!(snapshot.rules.len(), 1);
        assert_eq!(snapshot.rules[0].label.as_deref(), Some("usbflow"));
        assert_eq!(
            snapshot.parameters,
            vec![
                UsbguardParameter {
                    name: "ImplicitPolicyTarget".into(),
                    value: "block".into(),
                },
                UsbguardParameter {
                    name: "InsertedDevicePolicy".into(),
                    value: "apply-policy".into(),
                },
            ]
        );
    }

    #[test]
    fn management_actions_validate_and_call_usbguard_cli() {
        let tmp = tempfile::tempdir().unwrap();
        let script = fake_usbguard(tmp.path());
        let guard = UsbGuard::with_program(&script);
        guard.apply_device(12, "allow", true).unwrap();
        guard.apply_device(13, "block", false).unwrap();
        guard.apply_device(14, "reject", true).unwrap();
        assert!(guard.apply_device(15, "bogus", false).is_err());
        let id = guard
            .append_rule("allow id 1234:5678 name \"Test\"", Some(4), false)
            .unwrap();
        assert_eq!(id, 100);
        assert!(guard.append_rule("-bad", None, false).is_err());
        assert!(guard.append_rule("oops", None, false).is_err());
        assert!(guard
            .append_rule("allow id 1234:5678\n", None, false)
            .is_err());
        guard.remove_rule(5).unwrap();
        guard
            .set_parameter("ImplicitPolicyTarget", "reject")
            .unwrap();
        assert!(guard
            .set_parameter("ImplicitPolicyTarget", "invalid")
            .is_err());
        assert!(guard.set_parameter("Unknown", "x").is_err());
        let log = fs::read_to_string(tmp.path().join("cli.log")).unwrap();
        assert!(log.contains("allow-device|--permanent|12|"));
        assert!(log.contains("block-device|13|"));
        assert!(log.contains("reject-device|--permanent|14|"));
        assert!(log.contains("append-rule|--after|4|--|allow id 1234:5678 name \"Test\"|"));
        assert!(log.contains("remove-rule|5|"));
        assert!(log.contains("set-parameter|--|ImplicitPolicyTarget|reject|"));
        assert!(!log.contains("bogus"));
        assert!(!log.contains("|bad|"));
        let state = fs::read_to_string(tmp.path().join("rules.state")).unwrap();
        assert!(state.contains("100: allow id 1234:5678 name \"Test\""));
        assert!(!state.contains("5:"));
    }

    #[test]
    fn missing_cli_reports_unavailable_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = UsbGuard::with_program(tmp.path().join("missing-usbguard"));
        let snapshot = guard.snapshot(false);
        assert!(!snapshot.available);
        assert!(snapshot.error.unwrap().contains("cannot execute"));
        assert!(snapshot.devices.is_empty());
        assert!(guard.apply_device(1, "allow", false).is_err());
        assert!(guard.append_rule("allow id 1234:5678", None, true).is_err());
        assert!(guard
            .set_parameter("ImplicitPolicyTarget", "block")
            .is_err());
    }

    #[test]
    fn reconcile_installs_and_cleans_temporary_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let script = fake_usbguard(tmp.path());
        let guard = UsbGuard::with_program(&script);

        let enabled: BTreeSet<String> = ["1-2".to_string()].into_iter().collect();
        let released = guard.reconcile(&enabled, true, true);
        assert_eq!(released, ["1-9"]);

        let state = fs::read_to_string(tmp.path().join("rules.state")).unwrap();
        assert!(
            !state.contains("1-9"),
            "stale guard must be removed: {state}"
        );
        assert!(state.contains(": block via-port \"1-2\" label \"usbflow\""));
        let log = fs::read_to_string(tmp.path().join("cli.log")).unwrap();
        assert!(log.contains(
            "append-rule|--after|0|--temporary|--|block via-port \"1-2\" label \"usbflow\"|"
        ));
        let allow = fs::read_to_string(tmp.path().join("allow.log")).unwrap();
        assert!(allow.contains("via-port \"1-9\""));

        guard.release_port("1-2");
        let state = fs::read_to_string(tmp.path().join("rules.state")).unwrap();
        assert!(
            !state.contains("1-2"),
            "released guard must be removed: {state}"
        );
        let allow = fs::read_to_string(tmp.path().join("allow.log")).unwrap();
        assert!(allow.contains("via-port \"1-2\""));
    }

    #[test]
    fn disabling_auto_authorize_clears_usbflow_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let script = fake_usbguard(tmp.path());
        fs::write(
            tmp.path().join("rules.state"),
            "7: block via-port \"1-2\" label \"usbflow\"\n",
        )
        .unwrap();
        let guard = UsbGuard::with_program(&script);
        let enabled: BTreeSet<String> = ["1-2".to_string()].into_iter().collect();
        let released = guard.reconcile(&enabled, false, true);
        assert_eq!(released, ["1-2"]);
        let state = fs::read_to_string(tmp.path().join("rules.state")).unwrap();
        assert!(
            state.trim().is_empty(),
            "leftover rules must be removed: {state}"
        );
        let log = fs::read_to_string(tmp.path().join("cli.log")).unwrap();
        assert!(!log.contains("append-rule"));
    }

    #[test]
    fn protect_port_is_idempotent_and_restores_lost_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let script = fake_usbguard(tmp.path());
        let guard = UsbGuard::with_program(&script);
        guard.protect_port("1-2");
        guard.protect_port("1-2");

        let state = fs::read_to_string(tmp.path().join("rules.state")).unwrap();
        assert_eq!(
            state
                .lines()
                .filter(|line| line.contains("via-port \"1-2\""))
                .count(),
            1,
            "protect_port must not duplicate a rule: {state}"
        );

        // Simulate a USBGuard restart losing its in-memory temporary rules.
        fs::write(tmp.path().join("rules.state"), "").unwrap();
        let enabled: BTreeSet<String> = ["1-2".to_string()].into_iter().collect();
        guard.reconcile(&enabled, true, true);
        let state = fs::read_to_string(tmp.path().join("rules.state")).unwrap();
        assert_eq!(
            state
                .lines()
                .filter(|line| line.contains("via-port \"1-2\""))
                .count(),
            1,
            "reconcile must restore a lost guard: {state}"
        );

        // The next reconcile keeps the existing rule instead of adding another.
        guard.reconcile(&enabled, true, true);
        let state = fs::read_to_string(tmp.path().join("rules.state")).unwrap();
        assert_eq!(
            state
                .lines()
                .filter(|line| line.contains("via-port \"1-2\""))
                .count(),
            1,
            "reconcile must keep an existing guard: {state}"
        );
    }

    #[test]
    fn missing_usbguard_is_a_silent_noop() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = UsbGuard::with_program(tmp.path().join("missing-usbguard"));
        let enabled: BTreeSet<String> = ["1-2".to_string()].into_iter().collect();
        guard.protect_port("1-2");
        guard.reconcile(&enabled, true, true);
        guard.release_port("1-2");
        assert!(!try_allow_device_with(guard.program.as_os_str(), "1-2"));
    }
}
