//! Engagement scope: target extraction and CIDR/wildcard matching.

use std::net::IpAddr;

use ipnet::IpNet;
use serde::{Deserialize, Serialize};

/// Authorized targets. Set only by the user, never by the model or a project.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Scope {
    pub targets: Vec<String>,
    pub note: Option<String>,
}

impl Scope {
    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    pub fn add(&mut self, target: &str) -> Result<(), String> {
        let target = target.trim();
        if target.is_empty() {
            return Err("scope target is empty; give a host, CIDR, or domain".into());
        }
        if self.targets.iter().any(|t| same_scope_entry(t, target)) {
            return Err(format!("{target} is already in scope"));
        }
        self.targets.push(target.to_string());
        Ok(())
    }

    pub fn remove(&mut self, target: &str) -> bool {
        let before = self.targets.len();
        self.targets.retain(|t| !same_scope_entry(t, target.trim()));
        self.targets.len() != before
    }

    pub fn clear(&mut self) {
        self.targets.clear();
    }

    /// Whether `target` matches an entry exactly, by CIDR, or by wildcard.
    pub fn allows(&self, target: &str) -> bool {
        let normalized = normalize_target(target);
        if normalized.is_empty() {
            return false;
        }
        let ip = parse_ip(&normalized);
        for entry in &self.targets {
            let entry = normalize_target(entry);
            if entry.is_empty() {
                continue;
            }
            if same_target(&entry, &normalized) {
                return true;
            }
            if let Some(net) = entry.parse::<IpNet>().ok()
                && let Some(ip) = ip
                && net.contains(&ip)
            {
                return true;
            }
            if entry.starts_with("*.")
                && normalized.len() > entry.len() - 1
                && normalized
                    .to_ascii_lowercase()
                    .ends_with(&entry[1..].to_ascii_lowercase())
            {
                return true;
            }
        }
        false
    }

    /// Check every target; the first out-of-scope target is reported.
    pub fn check(&self, targets: &[String]) -> Result<(), ScopeViolation> {
        for target in targets {
            if !self.allows(target) {
                return Err(ScopeViolation {
                    target: target.clone(),
                    scope_empty: self.is_empty(),
                });
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeViolation {
    pub target: String,
    pub scope_empty: bool,
}

impl std::fmt::Display for ScopeViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.scope_empty {
            write!(
                f,
                "no engagement scope is set; add the target before running this command: /sec scope add {}",
                self.target
            )
        } else {
            write!(
                f,
                "{} is out of scope; add it with /sec scope add {} or use an in-scope target",
                self.target, self.target
            )
        }
    }
}

fn normalize_target(target: &str) -> String {
    let target = target
        .trim()
        .trim_matches(|c| c == '"' || c == '\'' || c == ',' || c == ';');
    let target = match target.split_once("://") {
        Some((_, rest)) => rest,
        None => target,
    };
    // CIDR ranges keep their prefix; only URLs and host:port forms lose paths.
    if target.parse::<IpNet>().is_ok() {
        return target.to_string();
    }
    let target = target
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(target)
        .split('@')
        .next_back()
        .unwrap_or(target);
    // `[::1]` and `[::1]:8080`: the brackets hold the whole address.
    if let Some((address, _)) = target
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
    {
        return address.to_string();
    }
    // Strip a port unless this is a bare IPv6 address.
    if target.matches(':').count() == 1
        && let Some((host, port)) = target.rsplit_once(':')
        && !host.is_empty()
        && port.chars().all(|c| c.is_ascii_digit())
    {
        return host.trim_end_matches('.').to_string();
    }
    target.trim_end_matches('.').to_string()
}

/// A scoped IPv6 address names an interface as well as an address. Use
/// the numeric address alone for network-range matching and target extraction.
fn parse_ip(value: &str) -> Option<IpAddr> {
    ip_identity(value).map(|(address, _)| address)
}

fn ip_identity(value: &str) -> Option<(IpAddr, Option<&str>)> {
    let (address, zone) = match value.split_once('%') {
        Some((address, zone)) if !zone.is_empty() => (address, Some(zone)),
        Some(_) => return None,
        None => (value, None),
    };
    let address = address.parse::<IpAddr>().ok()?;
    if zone.is_some() && !address.is_ipv6() {
        return None;
    }
    Some((address, zone))
}

fn same_scope_entry(left: &str, right: &str) -> bool {
    let left_normal = normalize_target(left);
    let right_normal = normalize_target(right);
    if ip_identity(&left_normal).is_some_and(|(_, zone)| zone.is_some())
        || ip_identity(&right_normal).is_some_and(|(_, zone)| zone.is_some())
    {
        same_target(&left_normal, &right_normal)
    } else {
        left.eq_ignore_ascii_case(right)
    }
}

fn same_target(left: &str, right: &str) -> bool {
    match (ip_identity(left), ip_identity(right)) {
        // An interface name can be case-sensitive, unlike a DNS name. An
        // exact authorization for one interface does not authorize another.
        (Some(left), Some(right)) => left == right,
        (None, None) => left.eq_ignore_ascii_case(right),
        _ => false,
    }
}

/// Commands whose targets are checked against scope.
const SECURITY_TOOLS: &[&str] = &[
    "nmap",
    "masscan",
    "sqlmap",
    "nikto",
    "nuclei",
    "ffuf",
    "gobuster",
    "feroxbuster",
    "dirb",
    "dirsearch",
    "hydra",
    "medusa",
    "msfconsole",
    "msfvenom",
    "meterpreter",
    "responder",
    "crackmapexec",
    "netexec",
    "bloodhound",
    "certipy",
    "rubeus",
    "chisel",
    "ligolo",
    "pangolin",
];

/// Extract candidate targets from a shell command. Best-effort by design.
pub fn extract_targets(command: &str) -> Vec<String> {
    let mut targets = Vec::new();
    for raw in command.split_whitespace() {
        let token = raw.trim_matches(|c: char| {
            c == '"' || c == '\'' || c == ',' || c == ';' || c == '(' || c == ')'
        });
        if token.is_empty()
            || token.starts_with('-')
            || token.starts_with('<')
            || token.starts_with('>')
        {
            continue;
        }
        // Skip shell operators and assignments.
        if matches!(token, "|" | "||" | "&&" | ";" | "&" | ">" | ">>" | "<") {
            continue;
        }
        if token.contains('=') && !token.contains("://") {
            continue;
        }
        if token.starts_with('/') || token.starts_with('.') || token.starts_with('$') {
            continue;
        }
        let candidate = normalize_target(token);
        if candidate.is_empty() {
            continue;
        }
        // `IpNet` alone needs a `/prefix`; a bare address is a target too.
        let looks_like_ip = candidate.parse::<IpNet>().is_ok() || parse_ip(&candidate).is_some();
        let looks_like_url = token.contains("://");
        let looks_like_domain = !looks_like_ip
            && candidate.contains('.')
            && candidate
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' || c == ':');
        if (looks_like_ip || looks_like_url || looks_like_domain)
            && !targets.iter().any(|t: &String| same_target(t, &candidate))
        {
            targets.push(candidate);
        }
    }
    targets
}

/// True when the command invokes a known offensive tool.
pub fn is_security_command(command: &str) -> bool {
    command
        .split_whitespace()
        .map(|token| token.rsplit('/').next().unwrap_or(token))
        .any(|token| {
            SECURITY_TOOLS.contains(&token)
                || (token.starts_with("impacket-") && token.len() > "impacket-".len())
        })
}

/// A narrow, literal help/description query that cannot start another
/// command through shell syntax. Keep the ordinary scope gate for unknown
/// commands, substitutions, alternate continuations, and any actual target
/// argument on a security tool. This only restores unambiguous help output
/// that is displayed as text or passed through ordinary text filters.
fn literal_help_query(command: &str) -> bool {
    if command.chars().any(|ch| {
        !ch.is_ascii_alphanumeric() && !matches!(ch, ' ' | '\t' | '-' | '_' | '.' | '/' | '|')
    }) {
        return false;
    }
    let mut help = false;
    for stage in command.split('|') {
        let words: Vec<_> = stage.split_whitespace().collect();
        let Some((program, args)) = words.split_first() else {
            return false;
        };
        if SECURITY_TOOLS.contains(program) {
            if !matches!(args, ["--help" | "--version"]) {
                return false;
            }
            help = true;
        } else if matches!(
            *program,
            "echo" | "printf" | "cat" | "grep" | "head" | "tail" | "wc"
        ) {
            help |= args
                .iter()
                .any(|arg| matches!(*arg, "--help" | "--version"));
        } else {
            return false;
        }
    }
    help
}

/// Scope gate for `bash` and `bg`. A command that names no target, such as
/// `nmap --help`, is allowed. Flags never lift the gate: `nikto -h` is a host.
pub fn gate_command(command: &str, scope: &Scope) -> Result<(), String> {
    if !is_security_command(command) || literal_help_query(command) {
        return Ok(());
    }
    let targets = extract_targets(command);
    if targets.is_empty() {
        return Ok(());
    }
    scope
        .check(&targets)
        .map_err(|violation| violation.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_cidr_and_wildcard_match() {
        let mut scope = Scope::default();
        scope.add("10.0.0.0/24").unwrap();
        scope.add("*.example.com").unwrap();
        scope.add("target.test").unwrap();
        assert!(scope.allows("10.0.0.7"));
        assert!(!scope.allows("10.0.1.7"));
        assert!(scope.allows("api.example.com"));
        assert!(!scope.allows("example.com.evil"));
        assert!(scope.allows("TARGET.test"));
        assert!(scope.allows("https://target.test:8443/path"));
    }

    #[test]
    fn extracts_ips_urls_domains() {
        let targets =
            extract_targets("nmap -sV 10.0.0.5 https://app.example.com:443/x example.org");
        assert!(targets.contains(&"10.0.0.5".to_string()));
        assert!(targets.contains(&"app.example.com".to_string()));
        assert!(targets.contains(&"example.org".to_string()));
    }

    #[test]
    fn security_gate_blocks_out_of_scope() {
        let mut scope = Scope::default();
        scope.add("10.0.0.0/24").unwrap();
        assert!(gate_command("nmap 10.0.0.1", &scope).is_ok());
        let err = gate_command("nmap 192.168.1.1", &scope).unwrap_err();
        assert!(err.contains("out of scope"));
        assert!(gate_command("nmap --help", &scope).is_ok());
        assert!(gate_command("nikto -h", &scope).is_ok());
        assert!(gate_command("nikto -h 192.168.1.1", &scope).is_err());
        assert!(gate_command("nmap --version; nmap 192.168.1.1", &scope).is_err());
        assert!(gate_command("cargo test", &scope).is_ok());
    }

    #[test]
    fn empty_scope_blocks_and_names_call() {
        let scope = Scope::default();
        let err = gate_command("sqlmap -u https://victim.test", &scope).unwrap_err();
        assert!(err.contains("/sec scope add"));
    }

    #[test]
    fn ipv6_targets_are_gated_like_ipv4() {
        let mut scope = Scope::default();
        scope.add("10.0.0.0/24").unwrap();
        for command in [
            "nmap 2001:db8::1",
            "nmap -6 ::1",
            "nmap 2001:db8::/64",
            "nikto -h http://[2001:db8::1]:8080/x",
            "nmap fe80::1%eth0",
        ] {
            assert!(gate_command(command, &scope).is_err(), "{command}");
        }
        scope.add("2001:db8::/32").unwrap();
        scope.add("[::1]").unwrap();
        for command in [
            "nmap 2001:db8::1",
            "nmap ::1",
            "nmap 0:0:0:0:0:0:0:1",
            "nikto -h http://[2001:db8::1]:8080/x",
        ] {
            assert!(gate_command(command, &scope).is_ok(), "{command}");
        }
        assert!(scope.allows("http://[::1]:8080/"));
        assert!(!scope.allows("http://[::2]:8080/"));
    }
    #[test]
    fn scoped_ipv6_identity_includes_the_interface() {
        // Only string/IP comparisons, no network operation.
        let mut scope = Scope::default();
        scope.add("fe80::1%lan0").unwrap();
        assert!(scope.allows("fe80:0:0:0:0:0:0:1%lan0"));
        assert!(!scope.allows("fe80::1"));
        assert!(!scope.allows("fe80::1%lan1"));
        assert!(!scope.allows("fe80::1%LAN0"));
        scope.add("fe80::1%LAN0").unwrap();
        assert!(scope.remove("fe80::1%LAN0"));
        assert!(scope.allows("fe80::1%lan0"));
        assert!(!scope.allows("fe80::1%LAN0"));
        // Explicitly authorizing a network remains range-based.
        scope.add("2001:db8::/32").unwrap();
        assert!(scope.allows("2001:db8::1"));
    }
    #[test]
    fn literal_help_and_description_queries_do_not_require_an_engagement_target() {
        let scope = Scope::default();
        // These are classification-only tests. No commands/network run.
        for command in [
            "echo nmap --help README.md",
            "nmap --help | grep example.test",
            "echo nmap --version VERSION.txt",
        ] {
            assert!(gate_command(command, &scope).is_ok(), "{command}");
        }
        assert!(!literal_help_query("nmap --help | unknown-filter"));
        assert!(!literal_help_query("nmap --help; echo README.md"));
    }
}
