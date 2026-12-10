//! Keeps each gateway container off the internet.
//!
//! Every upstream a test configures is a fake in the test process, which the gateway reaches at
//! [`HOST_FROM_GATEWAY`](crate::HOST_FROM_GATEWAY). Nothing else should be reachable, so an
//! agentgateway upgrade that starts making connections of its own (for example to fetch a price
//! list or report usage) cannot reach the internet: a feature that depends on such a connection
//! fails in the tests. An attempt the gateway quietly ignores fails no test by itself, but the
//! firewall counts it (see `Gateway::refused_packets`).
//!
//! Each gateway runs inside a network that a small holder container owns (the Kubernetes `pause`
//! image, pinned in `deploy/test-network-holder.image`). Before the gateway starts, a one-off
//! container from `deploy/test-firewall.image` loads firewall rules into that network. The rules
//! let connections out only to the gateway's own loopback interface and to the Docker host, and
//! answer every other attempt with a refusal, so a blocked connection fails at once rather than
//! hanging. Connections the test opens to the gateway's published ports are still answered.
//!
//! The Docker host's address differs between setups (the default bridge's gateway on Linux, an
//! address of the virtual machine on Colima or Docker Desktop), so it is read from the holder's
//! `/etc/hosts`, where Docker writes the address it maps `host.docker.internal` to.

use std::net::IpAddr;

use crate::HOST_FROM_GATEWAY;

/// The image that owns each gateway's network: it does nothing but stay running.
pub fn holder_image() -> &'static str {
    include_str!("../../../deploy/test-network-holder.image").trim()
}

/// The image whose `iptables` tools load the firewall rules.
pub fn firewall_image() -> &'static str {
    include_str!("../../../deploy/test-firewall.image").trim()
}

/// The addresses `/etc/hosts` gives for the Docker host, in the order they appear.
pub fn host_addresses(hosts_file: &str) -> Vec<IpAddr> {
    hosts_file
        .lines()
        .filter_map(|line| {
            let line = line.split('#').next().unwrap_or_default();
            let mut fields = line.split_whitespace();
            let address: IpAddr = fields.next()?.parse().ok()?;
            fields
                .any(|name| name == HOST_FROM_GATEWAY)
                .then_some(address)
        })
        .collect()
}

/// Which `iptables` tool, and so which address family, a set of rules is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    V4,
    V6,
}

impl Family {
    /// The tool that loads a rules file for this family. The `nft` variants are used directly:
    /// every supported Docker setup has a kernel with nftables, and naming the variant avoids the
    /// image's wrapper guessing from rules that a fresh network does not have yet.
    pub fn restore_command(self) -> &'static str {
        match self {
            Family::V4 => "iptables-nft-restore",
            Family::V6 => "ip6tables-nft-restore",
        }
    }

    /// The tool that prints the loaded rules with their packet counters.
    pub fn save_command(self) -> &'static str {
        match self {
            Family::V4 => "iptables-nft-save",
            Family::V6 => "ip6tables-nft-save",
        }
    }

    /// The file name the rules are written under in the gateway's staging directory.
    pub fn file_name(self) -> &'static str {
        match self {
            Family::V4 => "firewall-v4.rules",
            Family::V6 => "firewall-v6.rules",
        }
    }

    fn holds(self, address: &IpAddr) -> bool {
        matches!(
            (self, address),
            (Family::V4, IpAddr::V4(_)) | (Family::V6, IpAddr::V6(_))
        )
    }

    fn host_prefix(self) -> u8 {
        match self {
            Family::V4 => 32,
            Family::V6 => 128,
        }
    }

    fn refusal(self) -> &'static str {
        match self {
            Family::V4 => "icmp-admin-prohibited",
            Family::V6 => "icmp6-adm-prohibited",
        }
    }
}

/// Firewall rules, in `iptables-restore` form, that let the gateway's network send only to its
/// loopback interface, as replies on connections made to it, and to `allowed` (the Docker host's
/// addresses of this family). IPv6 also sends neighbour discovery messages, which carry no data
/// but are how IPv6 finds an allowed address on the same network. Everything else is refused:
/// TCP with a reset, anything else (such as DNS over UDP) with an "administratively prohibited"
/// message.
pub fn rules(family: Family, allowed: &[IpAddr]) -> String {
    let mut text = String::from(
        "*filter\n\
         :INPUT ACCEPT [0:0]\n\
         :FORWARD DROP [0:0]\n\
         :OUTPUT DROP [0:0]\n\
         -A OUTPUT -o lo -j ACCEPT\n\
         -A OUTPUT -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT\n",
    );
    if family == Family::V6 {
        text.push_str(
            "-A OUTPUT -p ipv6-icmp --icmpv6-type neighbour-solicitation -j ACCEPT\n\
             -A OUTPUT -p ipv6-icmp --icmpv6-type neighbour-advertisement -j ACCEPT\n",
        );
    }
    for address in allowed.iter().filter(|address| family.holds(address)) {
        text.push_str(&format!(
            "-A OUTPUT -d {address}/{} -j ACCEPT\n",
            family.host_prefix()
        ));
    }
    text.push_str(&format!(
        "-A OUTPUT -p tcp -j REJECT --reject-with tcp-reset\n\
         -A OUTPUT -j REJECT --reject-with {}\n\
         COMMIT\n",
        family.refusal()
    ));
    text
}

/// The number of packets the refusing rules have refused, read from `iptables-save --counters`
/// output, in which each rule starts with `[packets:bytes]`. Output without both refusing rules
/// is an error, so reading the counters also shows the firewall is loaded.
pub fn refused_packets(saved: &str) -> Result<u64, String> {
    let mut total = 0;
    let mut rules = 0;
    for line in saved.lines().filter(|line| line.contains(" -j REJECT")) {
        rules += 1;
        let packets = line
            .strip_prefix('[')
            .and_then(|rest| rest.split_once(':'))
            .and_then(|(packets, _)| packets.parse::<u64>().ok())
            .ok_or_else(|| format!("a refusing rule has no packet counter: {line}"))?;
        total += packets;
    }
    if rules != 2 {
        return Err(format!(
            "expected the firewall's two refusing rules, found {rules}:\n{saved}"
        ));
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOSTS: &str = "127.0.0.1\tlocalhost\n\
                         ::1\tlocalhost ip6-localhost ip6-loopback\n\
                         # 10.0.0.1 host.docker.internal\n\
                         192.168.5.2\thost.docker.internal\n\
                         fd00::2 other host.docker.internal # the same host over IPv6\n\
                         172.17.0.8\td9ef4953268f\n";

    #[test]
    fn reads_every_address_of_the_docker_host() {
        assert_eq!(
            host_addresses(HOSTS),
            vec![
                "192.168.5.2".parse::<IpAddr>().unwrap(),
                "fd00::2".parse().unwrap()
            ]
        );
    }

    #[test]
    fn counts_packets_refused_by_both_refusing_rules() {
        let saved = "*filter\n\
                     :OUTPUT DROP [0:0]\n\
                     [7:420] -A OUTPUT -o lo -j ACCEPT\n\
                     [2:120] -A OUTPUT -p tcp -j REJECT --reject-with tcp-reset\n\
                     [1:76] -A OUTPUT -j REJECT --reject-with icmp-admin-prohibited\n\
                     COMMIT\n";
        assert_eq!(refused_packets(saved), Ok(3));
        assert!(refused_packets("-A OUTPUT -j REJECT\n").is_err());
        assert!(
            refused_packets("*filter\n:OUTPUT ACCEPT [0:0]\nCOMMIT\n").is_err(),
            "a network without the firewall is reported, not counted as zero"
        );
    }

    #[test]
    fn finds_nothing_when_the_host_is_not_mapped() {
        assert!(host_addresses("127.0.0.1 localhost\n").is_empty());
    }

    #[test]
    fn rules_allow_only_loopback_replies_and_the_host_of_their_family() {
        let allowed = host_addresses(HOSTS);
        let v4 = rules(Family::V4, &allowed);
        assert!(v4.contains(":OUTPUT DROP"));
        assert!(v4.contains("-A OUTPUT -d 192.168.5.2/32 -j ACCEPT\n"));
        assert!(!v4.contains("fd00::2"));
        assert!(v4.ends_with("-A OUTPUT -j REJECT --reject-with icmp-admin-prohibited\nCOMMIT\n"));

        let v6 = rules(Family::V6, &allowed);
        assert!(v6.contains("-A OUTPUT -d fd00::2/128 -j ACCEPT\n"));
        assert!(!v6.contains("192.168.5.2"));
        assert!(v6.contains("--reject-with icmp6-adm-prohibited"));
        assert!(v6.contains("--icmpv6-type neighbour-solicitation -j ACCEPT"));
        assert!(!v4.contains("icmpv6"));
    }
}
