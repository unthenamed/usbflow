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

use crate::sysfs::is_safe_busid;

const LABEL: &str = "usbflow";
const CLI_TIMEOUT: Duration = Duration::from_millis(1500);
const RETRY_INTERVAL: Duration = Duration::from_secs(5);
const RECONCILE_INTERVAL: Duration = Duration::from_secs(5);

struct CliOutput {
    success: bool,
    stdout: String,
    stderr: String,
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
    if !is_safe_busid(busid) {
        return false;
    }
    let rule = format!("via-port \"{busid}\"");
    match run_cli(
        OsStr::new("usbguard"),
        &["allow-device", &rule],
        CLI_TIMEOUT,
    ) {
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct RuleEntry {
    id: u32,
    busid: Option<String>,
}

fn parse_rule_id(stdout: &str) -> Option<u32> {
    stdout.lines().next()?.trim().parse().ok()
}

fn parse_via_port(rule: &str) -> Option<String> {
    let (_, rest) = rule.split_once("via-port")?;
    let rest = rest.trim_start().strip_prefix('"')?;
    let (value, _) = rest.split_once('"')?;
    is_safe_busid(value).then(|| value.to_string())
}

fn parse_rules(stdout: &str) -> Vec<RuleEntry> {
    stdout
        .lines()
        .filter_map(|line| {
            let (id, rule) = line.split_once(':')?;
            let id = id.trim().parse::<u32>().ok()?;
            Some(RuleEntry {
                id,
                busid: parse_via_port(rule),
            })
        })
        .collect()
}

struct Inner {
    initialized: bool,
    available: bool,
    next_reconcile: Option<Instant>,
    rules: BTreeMap<String, u32>,
}

/// Manages temporary per-port USBGuard rules for enabled ports.
pub struct UsbGuard {
    program: OsString,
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

    fn list_rules(&self) -> Result<Vec<RuleEntry>> {
        let output = run_cli(
            &self.program,
            &["list-rules", "--label", LABEL],
            CLI_TIMEOUT,
        )?;
        if !output.success {
            bail!("usbguard list-rules failed: {}", output.stderr.trim());
        }
        Ok(parse_rules(&output.stdout))
    }

    fn append_rule(&self, busid: &str) -> Result<u32> {
        let spec = rule_spec(busid);
        let output = run_cli(
            &self.program,
            &["append-rule", "--after", "0", "--temporary", &spec],
            CLI_TIMEOUT,
        )?;
        if !output.success {
            bail!("usbguard append-rule failed: {}", output.stderr.trim());
        }
        parse_rule_id(&output.stdout).context("usbguard append-rule did not return a rule id")
    }

    fn remove_rule(&self, id: u32) -> Result<()> {
        let id = id.to_string();
        let output = run_cli(&self.program, &["remove-rule", &id], CLI_TIMEOUT)?;
        if !output.success {
            bail!("usbguard remove-rule failed: {}", output.stderr.trim());
        }
        Ok(())
    }

    fn allow_device(&self, busid: &str) -> Result<()> {
        let rule = format!("via-port \"{busid}\"");
        let output = run_cli(&self.program, &["allow-device", &rule], CLI_TIMEOUT)?;
        if !output.success {
            bail!("usbguard allow-device failed: {}", output.stderr.trim());
        }
        Ok(())
    }

    fn refresh_map(entries: &[RuleEntry]) -> BTreeMap<String, u32> {
        let mut map = BTreeMap::new();
        for entry in entries {
            if let Some(busid) = &entry.busid {
                map.entry(busid.clone()).or_insert(entry.id);
            }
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
        match self.append_rule(busid) {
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
            let Some(busid) = entry.busid.clone() else {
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
                match self.append_rule(busid) {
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
    fn parses_labeled_rules_and_via_ports() {
        let entries = parse_rules(
            "7: block via-port \"1-2\" label \"usbflow\"\n\
             8: allow via-port \"2-1\" label \"other\"\n\
             not-a-rule\n\
             9: block label \"usbflow\"\n",
        );
        assert_eq!(
            entries,
            vec![
                RuleEntry {
                    id: 7,
                    busid: Some("1-2".into()),
                },
                RuleEntry {
                    id: 8,
                    busid: Some("2-1".into()),
                },
                RuleEntry { id: 9, busid: None },
            ]
        );
        assert_eq!(parse_rule_id("42\n"), Some(42));
        assert_eq!(rule_spec("1-2"), "block via-port \"1-2\" label \"usbflow\"");
    }

    pub(crate) fn fake_usbguard(dir: &std::path::Path) -> std::path::PathBuf {
        let script = dir.join("usbguard-fake.sh");
        let state = dir.join("rules.state");
        let next = dir.join("rules.next");
        let log = dir.join("cli.log");
        let allow = dir.join("allow.log");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 state=\"{state}\"\n\
                 next=\"{next}\"\n\
                 log=\"{log}\"\n\
                 allow=\"{allow}\"\n\
                 printf '%s|' \"$@\" >> \"$log\"\n\
                 printf '\\n' >> \"$log\"\n\
                 cmd=\"$1\"\n\
                 shift\n\
                 case \"$cmd\" in\n\
                   list-rules)\n\
                     [ -f \"$state\" ] && cat \"$state\"\n\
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
                 esac\n\
                 exit 0\n",
                state = state.display(),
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
            "append-rule|--after|0|--temporary|block via-port \"1-2\" label \"usbflow\"|"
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
        assert!(!try_allow_device("1-2"));
    }
}
