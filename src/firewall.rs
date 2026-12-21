//! Detects a Linux firewall that would stop phones from connecting.
//!
//! The AirPlay receiver listens on ports picked at random for each session, so
//! only a rule that lets in the whole local network works. Many desktop
//! distributions (CachyOS, Fedora, openSUSE, Ubuntu with UFW turned on) block
//! incoming connections by default. The phone then still sees the receiver in
//! its Screen Mirroring list, because mDNS is allowed, but cannot connect.

use std::net::Ipv4Addr;
use std::path::Path;
use std::process::Command;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirewallWarning {
    /// Which firewall is in the way, e.g. "UFW".
    pub firewall: &'static str,
    /// A command that lets the local network in.
    pub command: String,
}

impl FirewallWarning {
    pub fn message(&self) -> String {
        format!(
            "The {} firewall blocks devices on your network, so iPhones see this computer but cannot connect",
            self.firewall
        )
    }
}

/// The local network the computer reaches the internet through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Network {
    addr: Ipv4Addr,
    prefix: u8,
}

impl Network {
    fn base(&self) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(self.addr) & mask(self.prefix))
    }

    fn cidr(&self) -> String {
        format!("{}/{}", self.base(), self.prefix)
    }
}

fn mask(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix.min(32) as u32)
    }
}

fn parse_cidr(text: &str) -> Option<Network> {
    let (addr, prefix) = match text.split_once('/') {
        Some((a, p)) => (a, p.parse().ok()?),
        None => (text, 32),
    };
    Some(Network { addr: addr.parse().ok()?, prefix })
}

fn contains(net: &Network, addr: Ipv4Addr) -> bool {
    let m = mask(net.prefix);
    u32::from(net.addr) & m == u32::from(addr) & m
}

/// Returns a warning when a firewall would block phones. Returns `None` when
/// none is found, when it already lets the local network in, or on systems
/// other than Linux.
pub fn check() -> Option<FirewallWarning> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let (iface, net) = default_network()?;
    if let Some(enabled) = read("/etc/ufw/ufw.conf") {
        if ufw_enabled(&enabled) {
            let policy = read("/etc/default/ufw").unwrap_or_default();
            let rules = read("/etc/ufw/user.rules").unwrap_or_default();
            if ufw_blocks(&policy, &rules, &iface, net.addr) {
                return Some(FirewallWarning {
                    firewall: "UFW",
                    command: format!("sudo ufw allow from {} comment 'BLK AirServer'", net.cidr()),
                });
            }
            return None;
        }
    }
    if firewalld_running() && !firewalld_trusts(net.addr) {
        return Some(FirewallWarning {
            firewall: "firewalld",
            command: format!(
                "sudo firewall-cmd --permanent --zone=trusted --add-source={} && sudo firewall-cmd --reload",
                net.cidr()
            ),
        });
    }
    None
}

fn read(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

fn run(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The interface of the default route and its IPv4 network.
fn default_network() -> Option<(String, Network)> {
    let route = run("ip", &["-4", "route", "show", "default"])?;
    let iface = default_interface(&route)?;
    let addrs = run("ip", &["-4", "-o", "addr", "show", "dev", &iface])?;
    let net = interface_network(&addrs)?;
    Some((iface, net))
}

/// From `ip -4 route show default`: "default via 192.168.1.1 dev wlan0 ...".
fn default_interface(route: &str) -> Option<String> {
    let line = route.lines().next()?;
    let mut words = line.split_whitespace();
    words.by_ref().find(|w| *w == "dev")?;
    words.next().map(str::to_string)
}

/// From `ip -4 -o addr show dev wlan0`: "3: wlan0    inet 192.168.1.108/24 brd ...".
fn interface_network(addrs: &str) -> Option<Network> {
    addrs.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        words.by_ref().find(|w| *w == "inet")?;
        parse_cidr(words.next()?)
    })
}

fn ufw_enabled(conf: &str) -> bool {
    conf.lines()
        .map(str::trim)
        .any(|l| l.eq_ignore_ascii_case("ENABLED=yes"))
}

/// True when UFW drops incoming connections by default and no rule lets in
/// `addr` on every port. An unreadable rules file counts as blocking.
fn ufw_blocks(policy: &str, rules: &str, iface: &str, addr: Ipv4Addr) -> bool {
    let input = policy
        .lines()
        .filter_map(|l| l.trim().strip_prefix("DEFAULT_INPUT_POLICY="))
        .last()
        .map(|v| v.trim_matches('"').to_ascii_uppercase())
        .unwrap_or_else(|| "DROP".to_string());
    if input == "ACCEPT" {
        return false;
    }
    !rules.lines().any(|line| ufw_rule_admits(line, iface, addr))
}

/// Whether one `ufw-user-input` rule accepts everything from `addr`.
fn ufw_rule_admits(line: &str, iface: &str, addr: Ipv4Addr) -> bool {
    let words: Vec<&str> = line.split_whitespace().collect();
    if words.first() != Some(&"-A") || words.get(1) != Some(&"ufw-user-input") {
        return false;
    }
    if !line.ends_with("-j ACCEPT") {
        return false;
    }
    let mut source_ok = true;
    let mut iface_ok = true;
    for pair in words.windows(2) {
        match pair[0] {
            // Port rules do not help: the receiver's ports change every time.
            "-p" | "--dport" | "--dports" | "--sport" | "--sports" => return false,
            "-s" => source_ok = parse_cidr(pair[1]).is_some_and(|n| contains(&n, addr)),
            "-i" => iface_ok = pair[1] == iface,
            _ => {}
        }
    }
    source_ok && iface_ok
}

fn firewalld_running() -> bool {
    Path::new("/run/firewalld").is_dir()
        && Command::new("systemctl")
            .args(["is-active", "--quiet", "firewalld"])
            .status()
            .is_ok_and(|s| s.success())
}

/// Whether firewalld puts `addr` in its trusted zone. If firewall-cmd cannot
/// answer, assume it does not.
fn firewalld_trusts(addr: Ipv4Addr) -> bool {
    run("firewall-cmd", &["--zone=trusted", "--list-sources"])
        .map(|out| {
            out.split_whitespace()
                .filter_map(parse_cidr)
                .any(|n| contains(&n, addr))
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAN: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 108);
    const DROP_POLICY: &str = "# comment\nDEFAULT_INPUT_POLICY=\"DROP\"\nDEFAULT_OUTPUT_POLICY=\"ACCEPT\"\n";

    #[test]
    fn finds_the_default_route_network() {
        let route = "default via 192.168.1.1 dev wlan0 proto dhcp src 192.168.1.108 metric 600\n";
        assert_eq!(default_interface(route).as_deref(), Some("wlan0"));
        let addrs = "3: wlan0    inet 192.168.1.108/24 brd 192.168.1.255 scope global dynamic wlan0\\       valid_lft 80000sec\n";
        let net = interface_network(addrs).unwrap();
        assert_eq!(net.cidr(), "192.168.1.0/24");
    }

    #[test]
    fn default_ufw_blocks_phones() {
        let rules = "*filter\n:ufw-user-input - [0:0]\n### RULES ###\n\n### END RULES ###\nCOMMIT\n";
        assert!(ufw_blocks(DROP_POLICY, rules, "wlan0", LAN));
        assert!(ufw_blocks(DROP_POLICY, "", "wlan0", LAN));
    }

    #[test]
    fn a_lan_rule_lets_phones_in() {
        let rules = "### tuple ### allow any any 0.0.0.0/0 any 192.168.1.0/24 in\n-A ufw-user-input -s 192.168.1.0/24 -j ACCEPT\n";
        assert!(!ufw_blocks(DROP_POLICY, rules, "wlan0", LAN));
        assert!(ufw_blocks(DROP_POLICY, rules, "wlan0", Ipv4Addr::new(10, 0, 0, 5)));
        let iface_rule = "-A ufw-user-input -i wlan0 -j ACCEPT\n";
        assert!(!ufw_blocks(DROP_POLICY, iface_rule, "wlan0", LAN));
        assert!(ufw_blocks(DROP_POLICY, iface_rule, "eth0", LAN));
    }

    #[test]
    fn port_rules_are_not_enough() {
        let rules = "-A ufw-user-input -p tcp --dport 7000 -j ACCEPT\n-A ufw-user-input -p udp --dport 5353 -s 192.168.1.0/24 -j ACCEPT\n";
        assert!(ufw_blocks(DROP_POLICY, rules, "wlan0", LAN));
    }

    #[test]
    fn accept_policy_never_blocks() {
        assert!(!ufw_blocks("DEFAULT_INPUT_POLICY=\"ACCEPT\"\n", "", "wlan0", LAN));
    }

    #[test]
    fn reads_ufw_enabled_flag() {
        assert!(ufw_enabled("# comment\nENABLED=yes\nLOGLEVEL=low\n"));
        assert!(!ufw_enabled("ENABLED=no\n"));
    }

    /// Prints what the check finds on this computer:
    /// `cargo test -- --ignored reports_this_computer --nocapture`
    #[test]
    #[ignore]
    fn reports_this_computer() {
        eprintln!("network: {:?}", default_network());
        eprintln!("warning: {:?}", check());
    }
}
