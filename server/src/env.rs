//! Detection of the environment the server runs in (local, WSL, SSH session)
//! and the resulting default port / listen addresses / URL host.
//!
//! Everything here is pure: the environment is passed in as a lookup closure
//! so that it can be unit tested without touching the real process environment.

use std::net::{IpAddr, SocketAddr, SocketAddrV6};

use crate::config::RemoteAccess;

/// Default port for local (non-remote) sessions.
pub const PORT_LOCAL: u16 = 8910;
/// Default port for WSL and SSH sessions. It differs from [`PORT_LOCAL`] so a
/// local Zed window and a remote one never fight for the same port on the
/// client machine.
pub const PORT_REMOTE: u16 = 8911;

/// An address of this host as seen by the SSH client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerAddr {
    pub ip: IpAddr,
    /// IPv6 zone (`fe80::1%eth0` -> `eth0`). Only used for binding.
    pub zone: Option<String>,
}

impl ServerAddr {
    /// Parses `1.2.3.4`, `::1` or `fe80::1%eth0`.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (ip_text, zone) = match text.split_once('%') {
            Some((ip, zone)) => (ip, Some(zone).filter(|z| !z.is_empty()).map(str::to_owned)),
            None => (text, None),
        };
        let ip: IpAddr = ip_text.parse().ok()?;
        Some(Self { ip, zone })
    }

    /// Host part of a URL: IPv6 addresses are bracketed and have no zone.
    pub fn url_host(&self) -> String {
        match self.ip {
            IpAddr::V4(ip) => ip.to_string(),
            IpAddr::V6(ip) => format!("[{ip}]"),
        }
    }

    /// Socket address for binding. A numeric IPv6 zone becomes the scope id;
    /// symbolic zone names cannot be resolved without OS calls, so binding a
    /// link-local address with an interface name will fail and the caller falls
    /// back to localhost-only.
    pub fn socket_addr(&self, port: u16) -> SocketAddr {
        match (self.ip, &self.zone) {
            (IpAddr::V6(ip), Some(zone)) => {
                let scope = zone.parse::<u32>().unwrap_or(0);
                SocketAddr::V6(SocketAddrV6::new(ip, port, 0, scope))
            }
            (ip, _) => SocketAddr::new(ip, port),
        }
    }

    /// Plain textual form for logs and messages.
    pub fn display(&self) -> String {
        match &self.zone {
            Some(z) => format!("{}%{z}", self.ip),
            None => self.ip.to_string(),
        }
    }
}

/// Which variable revealed the SSH session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshSource {
    Connection,
    Client,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Environment {
    Local,
    Wsl {
        distro: String,
    },
    Ssh {
        source: SshSource,
        /// Address the client used to reach this host, if known.
        server: Option<ServerAddr>,
    },
}

fn non_empty(get: &impl Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    get(key)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

impl Environment {
    /// Detects the environment from environment variables.
    pub fn detect(get: impl Fn(&str) -> Option<String>) -> Self {
        if let Some(conn) = non_empty(&get, "SSH_CONNECTION") {
            // "client_ip client_port server_ip server_port"
            let server = conn.split_whitespace().nth(2).and_then(ServerAddr::parse);
            return Self::Ssh {
                source: SshSource::Connection,
                server,
            };
        }
        if non_empty(&get, "SSH_CLIENT").is_some() {
            return Self::Ssh {
                source: SshSource::Client,
                server: None,
            };
        }
        if let Some(distro) = non_empty(&get, "WSL_DISTRO_NAME") {
            return Self::Wsl { distro };
        }
        Self::Local
    }

    /// Detects the environment of the current process.
    pub fn detect_current() -> Self {
        Self::detect(|k| std::env::var(k).ok())
    }

    /// Short human readable description including the reason for the detection.
    pub fn describe(&self) -> String {
        match self {
            Self::Local => "Local session detected".to_owned(),
            Self::Wsl { distro } => format!("WSL session detected (WSL_DISTRO_NAME={distro})"),
            Self::Ssh { source, server } => {
                let var = match source {
                    SshSource::Connection => "SSH_CONNECTION",
                    SshSource::Client => "SSH_CLIENT",
                };
                match server {
                    Some(s) => format!(
                        "SSH session detected ({var}, server address {})",
                        s.display()
                    ),
                    None => format!("SSH session detected ({var}, server address unknown)"),
                }
            }
        }
    }
}

/// What to listen on, derived from the environment and the settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub port: u16,
    /// Extra non-loopback address to listen on (SSH direct access).
    pub direct: Option<ServerAddr>,
    /// True if the port came from the `port` setting.
    pub explicit_port: bool,
    /// True for SSH sessions that are served via port forwarding only.
    pub forward_mode: bool,
    /// Description of the detected environment.
    pub environment: String,
}

/// Computes the listen plan. An explicit `port` always wins over the defaults.
///
/// SSH sessions are served on 127.0.0.1 only unless `remote_access` is
/// [`RemoteAccess::Direct`] (opt-in) and the server address of the SSH
/// connection is known and not a loopback/unspecified address.
pub fn plan(env: &Environment, port: Option<u16>, access: RemoteAccess) -> Plan {
    let default_port = match env {
        Environment::Local => PORT_LOCAL,
        Environment::Wsl { .. } | Environment::Ssh { .. } => PORT_REMOTE,
    };
    let (direct, forward_mode) = match env {
        // SSH to this very machine: the browser reaches us via localhost anyway.
        Environment::Ssh {
            server: Some(server),
            ..
        } if server.ip.is_loopback() => (None, false),
        Environment::Ssh {
            server: Some(server),
            ..
        } if access == RemoteAccess::Direct && !server.ip.is_unspecified() => {
            (Some(server.clone()), false)
        }
        // Forward mode (the default), or direct access without a usable address.
        Environment::Ssh { .. } => (None, true),
        _ => (None, false),
    };
    Plan {
        port: port.unwrap_or(default_port),
        direct,
        explicit_port: port.is_some(),
        forward_mode,
        environment: env.describe(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn env_of(vars: &[(&str, &str)]) -> Environment {
        Environment::detect(|k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_owned())
        })
    }

    fn addr(s: &str) -> ServerAddr {
        ServerAddr::parse(s).unwrap()
    }

    #[test]
    fn detects_local() {
        assert_eq!(env_of(&[]), Environment::Local);
        assert_eq!(
            env_of(&[("SSH_CONNECTION", "  "), ("WSL_DISTRO_NAME", "")]),
            Environment::Local
        );
    }

    #[test]
    fn detects_ssh_connection() {
        assert_eq!(
            env_of(&[("SSH_CONNECTION", "192.168.1.5 50000 192.168.1.20 22")]),
            Environment::Ssh {
                source: SshSource::Connection,
                server: Some(addr("192.168.1.20")),
            }
        );
    }

    #[test]
    fn detects_ssh_ipv6_with_zone() {
        let env = env_of(&[("SSH_CONNECTION", "fe80::1 5000 fe80::2%eth0 22")]);
        let Environment::Ssh {
            server: Some(server),
            ..
        } = env
        else {
            panic!("expected ssh");
        };
        assert_eq!(server.zone.as_deref(), Some("eth0"));
        assert_eq!(server.url_host(), "[fe80::2]");
        assert_eq!(server.display(), "fe80::2%eth0");

        let env = env_of(&[("SSH_CONNECTION", "::1 5000 2001:db8::7 22")]);
        let Environment::Ssh {
            server: Some(server),
            ..
        } = env
        else {
            panic!("expected ssh");
        };
        assert_eq!(server.url_host(), "[2001:db8::7]");
        assert_eq!(server.socket_addr(8911).to_string(), "[2001:db8::7]:8911");
        let numeric = addr("fe80::2%3");
        assert_eq!(numeric.socket_addr(1).to_string(), "[fe80::2%3]:1");
    }

    #[test]
    fn ssh_fallbacks() {
        assert_eq!(
            env_of(&[("SSH_CLIENT", "1.2.3.4 5000 22")]),
            Environment::Ssh {
                source: SshSource::Client,
                server: None
            }
        );
        // Garbage server address: still an SSH session.
        assert_eq!(
            env_of(&[("SSH_CONNECTION", "garbage")]),
            Environment::Ssh {
                source: SshSource::Connection,
                server: None
            }
        );
        // SSH wins over WSL.
        assert!(matches!(
            env_of(&[
                ("SSH_CONNECTION", "a b 10.0.0.1 22"),
                ("WSL_DISTRO_NAME", "Ubuntu")
            ]),
            Environment::Ssh { .. }
        ));
    }

    #[test]
    fn detects_wsl() {
        assert_eq!(
            env_of(&[("WSL_DISTRO_NAME", "Ubuntu")]),
            Environment::Wsl {
                distro: "Ubuntu".into()
            }
        );
    }

    #[test]
    fn plans_for_each_environment() {
        let p = plan(&Environment::Local, None, RemoteAccess::Forward);
        assert_eq!(
            (p.port, p.direct.clone(), p.forward_mode),
            (8910, None, false)
        );
        // remote_access is irrelevant outside SSH sessions.
        let p = plan(&Environment::Local, None, RemoteAccess::Direct);
        assert_eq!((p.direct.clone(), p.forward_mode), (None, false));

        let wsl = env_of(&[("WSL_DISTRO_NAME", "Ubuntu")]);
        let p = plan(&wsl, None, RemoteAccess::Forward);
        assert_eq!((p.port, p.direct.clone()), (8911, None));
        assert!(!p.forward_mode);

        let ssh = env_of(&[("SSH_CONNECTION", "10.0.0.2 4000 10.0.0.9 22")]);
        // Default (forward): loopback only.
        let p = plan(&ssh, None, Config::default().remote_access);
        assert_eq!(
            (p.port, p.direct.clone(), p.forward_mode),
            (8911, None, true)
        );
        assert!(p.environment.contains("SSH_CONNECTION"));
        assert!(p.environment.contains("10.0.0.9"));

        // Direct access is opt-in.
        let p = plan(&ssh, None, RemoteAccess::Direct);
        assert_eq!(p.port, 8911);
        assert_eq!(p.direct, Some(addr("10.0.0.9")));
        assert!(!p.forward_mode);

        // Server address unknown: direct access is impossible.
        let unknown = env_of(&[("SSH_CLIENT", "10.0.0.2 4000 22")]);
        for access in [RemoteAccess::Direct, RemoteAccess::Forward] {
            let p = plan(&unknown, None, access);
            assert_eq!(
                (p.port, p.direct.clone(), p.forward_mode),
                (8911, None, true)
            );
        }
        let unspecified = env_of(&[("SSH_CONNECTION", "10.0.0.2 4000 0.0.0.0 22")]);
        let p = plan(&unspecified, None, RemoteAccess::Direct);
        assert_eq!((p.direct.clone(), p.forward_mode), (None, true));
    }

    #[test]
    fn explicit_port_wins() {
        let ssh = env_of(&[("SSH_CONNECTION", "10.0.0.2 4000 10.0.0.9 22")]);
        let p = plan(&ssh, Some(9999), RemoteAccess::Direct);
        assert_eq!(p.port, 9999);
        assert!(p.explicit_port);
        assert_eq!(p.direct, Some(addr("10.0.0.9")));
        let p = plan(&ssh, Some(9999), RemoteAccess::Forward);
        assert_eq!(
            (p.port, p.direct.clone(), p.forward_mode),
            (9999, None, true)
        );
        assert_eq!(
            plan(&Environment::Local, Some(1234), RemoteAccess::Forward).port,
            1234
        );
    }

    #[test]
    fn loopback_server_address_is_not_direct() {
        let ssh = env_of(&[("SSH_CONNECTION", "127.0.0.1 4000 127.0.0.1 22")]);
        for access in [RemoteAccess::Direct, RemoteAccess::Forward] {
            let p = plan(&ssh, None, access);
            assert_eq!(p.direct, None);
            assert!(!p.forward_mode);
        }
    }
}
