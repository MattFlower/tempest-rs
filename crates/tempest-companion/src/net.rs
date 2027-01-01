//! Which addresses the daemon may listen on (docs/companion-api.md,
//! "Where it listens"): loopback always, and the local network and
//! Tailscale only when Settings chose them. It binds each address by
//! itself, so an interface that was not chosen has no listener at all.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use tempest_core::companion::store::Settings;

/// One IPv4 address of one network interface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interface {
    pub name: String,
    pub index: u32,
    pub address: Ipv4Addr,
    pub up: bool,
    pub loopback: bool,
    /// A tunnel: Tailscale, a VPN.
    pub point_to_point: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Network {
    Loopback,
    Local,
    Tailscale,
}

/// An address to listen on, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub address: SocketAddr,
    pub network: Network,
    pub interface: String,
    pub index: u32,
}

/// Addresses no router passes on: `10/8`, `172.16/12`, `192.168/16` and
/// link-local `169.254/16`.
pub fn is_private(address: Ipv4Addr) -> bool {
    address.is_private() || address.is_link_local()
}

/// `100.64.0.0/10`, where Tailscale gives out addresses.
pub fn is_tailscale(address: Ipv4Addr) -> bool {
    let [a, b, ..] = address.octets();
    a == 100 && (64..128).contains(&b)
}

/// Whether the daemon may ever listen on `address`, whatever is chosen:
/// loopback, a private address or a Tailscale one. Never a public
/// address, never "every interface", never IPv6.
pub fn may_ever_bind(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => v4 == Ipv4Addr::LOCALHOST || is_private(v4) || is_tailscale(v4),
        IpAddr::V6(_) => false,
    }
}

/// Whether `name` is an Ethernet or Wi-Fi interface on this platform (excluding
/// virtual-machine bridges, Docker/container interfaces, AirDrop, and tunnels).
fn is_local_network_interface(name: &str) -> bool {
    // macOS Ethernet / Wi-Fi (`en0`, `en1`, …), also used by cross-platform tests.
    if name.strip_prefix("en").is_some_and(|number| {
        !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
    }) {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        // Linux traditional (`eth0`, `wlan0`) and systemd predictable names
        // (`enp*`, `eno*`, `ens*`, `enx*`, `wlp*`, `wlo*`, `wls*`, `wlx*`).
        // Excludes `docker*`, `br-*`, `virbr*`, `veth*`, `cni*`, `podman*`, `wg*`, `tun*`.
        for prefix in ["eth", "wlan"] {
            if name.strip_prefix(prefix).is_some_and(|number| {
                !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
            }) {
                return true;
            }
        }
        for prefix in ["enp", "eno", "ens", "enx", "wlp", "wlo", "wls", "wlx"] {
            if name.strip_prefix(prefix).is_some_and(|rest| !rest.is_empty()) {
                return true;
            }
        }
    }
    false
}

/// Whether `name` is a Tailscale tunnel interface on this platform.
fn is_tailscale_interface(name: &str) -> bool {
    if name.starts_with("utun") {
        return true;
    }
    #[cfg(target_os = "linux")]
    if name.starts_with("tailscale") {
        return true;
    }
    false
}

/// What to listen on, given what Settings chose and the interfaces this
/// machine has now.
pub fn plan(settings: &Settings, interfaces: &[Interface]) -> Vec<Target> {
    let mut targets = vec![Target {
        address: SocketAddr::from((Ipv4Addr::LOCALHOST, settings.port)),
        network: Network::Loopback,
        interface: if cfg!(target_os = "macos") { "lo0" } else { "lo" }.into(),
        index: 0,
    }];
    for interface in interfaces {
        if !interface.up || interface.loopback {
            continue;
        }
        let network = if interface.point_to_point {
            // Of the tunnels, only Tailscale's.
            let tailscale =
                is_tailscale_interface(&interface.name) && is_tailscale(interface.address);
            if !(settings.tailscale && tailscale) {
                continue;
            }
            Network::Tailscale
        } else {
            // Ethernet and Wi-Fi only: not VM bridges, container networks, or AirDrop.
            if !(settings.local_network
                && is_local_network_interface(&interface.name)
                && is_private(interface.address))
            {
                continue;
            }
            Network::Local
        };
        let target = Target {
            address: SocketAddr::from((interface.address, settings.port)),
            network,
            interface: interface.name.clone(),
            index: interface.index,
        };
        if !targets.iter().any(|known| known.address == target.address) {
            targets.push(target);
        }
    }
    targets
}

/// This Mac's IPv4 interfaces as they are now.
pub fn interfaces() -> Vec<Interface> {
    let mut found = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list` with a linked list that stays valid
    // until freeifaddrs; every pointer read below is checked for null and
    // read only as the type its address family says it is.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return found;
        }
        let mut cursor = list;
        while !cursor.is_null() {
            let entry = &*cursor;
            cursor = entry.ifa_next;
            if entry.ifa_addr.is_null()
                || entry.ifa_name.is_null()
                || i32::from((*entry.ifa_addr).sa_family) != libc::AF_INET
            {
                continue;
            }
            let socket = &*(entry.ifa_addr as *const libc::sockaddr_in);
            let flags = entry.ifa_flags as i32;
            found.push(Interface {
                name: std::ffi::CStr::from_ptr(entry.ifa_name).to_string_lossy().into_owned(),
                index: libc::if_nametoindex(entry.ifa_name),
                address: Ipv4Addr::from(u32::from_be(socket.sin_addr.s_addr)),
                up: flags & libc::IFF_UP != 0 && flags & libc::IFF_RUNNING != 0,
                loopback: flags & libc::IFF_LOOPBACK != 0,
                point_to_point: flags & libc::IFF_POINTOPOINT != 0,
            });
        }
        libc::freeifaddrs(list);
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interface(name: &str, address: [u8; 4], point_to_point: bool) -> Interface {
        Interface {
            name: name.into(),
            index: 7,
            address: Ipv4Addr::from(address),
            up: true,
            loopback: false,
            point_to_point,
        }
    }

    fn this_mac() -> Vec<Interface> {
        vec![
            Interface { loopback: true, ..interface("lo0", [127, 0, 0, 1], false) },
            interface("en0", [192, 168, 1, 20], false),
            interface("en5", [10, 0, 0, 9], false),
            // Tailscale, a company VPN, and a public address.
            interface("utun4", [100, 101, 102, 103], true),
            interface("utun7", [10, 8, 0, 2], true),
            interface("en7", [203, 0, 113, 9], false),
            // A phone carrier's address in Tailscale's range, not on a tunnel.
            interface("en9", [100, 70, 1, 1], false),
            Interface { up: false, ..interface("en8", [192, 168, 9, 9], false) },
            // A virtual machine's network and AirDrop's interface.
            interface("bridge100", [192, 168, 64, 1], false),
            interface("awdl0", [169, 254, 3, 4], false),
        ]
    }

    fn addresses(settings: &Settings) -> Vec<String> {
        plan(settings, &this_mac()).iter().map(|target| target.address.to_string()).collect()
    }

    #[test]
    fn nothing_but_loopback_unless_chosen() {
        let mut settings = Settings { port: 7420, ..Settings::default() };
        assert_eq!(addresses(&settings), ["127.0.0.1:7420"]);
        settings.local_network = true;
        assert_eq!(addresses(&settings), ["127.0.0.1:7420", "192.168.1.20:7420", "10.0.0.9:7420"]);
        settings.local_network = false;
        settings.tailscale = true;
        assert_eq!(addresses(&settings), ["127.0.0.1:7420", "100.101.102.103:7420"]);
        settings.local_network = true;
        let all = plan(&settings, &this_mac());
        assert_eq!(all.len(), 4);
        // Never the VPN, the public address, the carrier's address, an
        // interface that is down, a virtual machine's network or
        // AirDrop's, whatever is chosen.
        for never in [
            "10.8.0.2",
            "203.0.113.9",
            "100.70.1.1",
            "192.168.9.9",
            "192.168.64.1",
            "169.254.3.4",
            "0.0.0.0",
        ] {
            assert!(all.iter().all(|target| target.address.ip().to_string() != never), "{never}");
        }
        assert!(all.iter().all(|target| may_ever_bind(target.address.ip())));
    }

    #[test]
    fn some_addresses_are_never_bound() {
        for refused in ["0.0.0.0", "8.8.8.8", "203.0.113.9", "::", "::1", "fe80::1"] {
            assert!(!may_ever_bind(refused.parse().unwrap()), "{refused}");
        }
        for allowed in ["127.0.0.1", "192.168.1.20", "10.1.2.3", "172.16.0.1", "100.64.0.1"] {
            assert!(may_ever_bind(allowed.parse().unwrap()), "{allowed}");
        }
        assert!(!is_tailscale(Ipv4Addr::new(100, 128, 0, 1)));
    }

    #[test]
    fn this_machine_has_a_loopback_interface() {
        let found = interfaces();
        assert!(
            found.iter().any(|interface| interface.loopback && interface.address.is_loopback())
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_ethernet_wifi_and_tailscale_interfaces_exclude_containers_and_bridges() {
        let linux_ifaces = vec![
            Interface { loopback: true, ..interface("lo", [127, 0, 0, 1], false) },
            interface("eth0", [192, 168, 1, 10], false),
            interface("enp3s0", [192, 168, 1, 11], false),
            interface("wlp2s0", [10, 0, 0, 5], false),
            interface("tailscale0", [100, 101, 102, 103], true),
            // Container, VM, and VPN interfaces that must never be bound.
            interface("docker0", [172, 17, 0, 1], false),
            interface("br-1234abcd", [172, 18, 0, 1], false),
            interface("virbr0", [192, 168, 122, 1], false),
            interface("veth9a1b2c", [10, 244, 0, 2], false),
            interface("wg0", [10, 8, 0, 2], true),
        ];
        let settings =
            Settings { port: 7420, local_network: true, tailscale: true, ..Settings::default() };
        let planned: Vec<String> =
            plan(&settings, &linux_ifaces).iter().map(|t| t.address.to_string()).collect();
        assert_eq!(
            planned,
            [
                "127.0.0.1:7420",
                "192.168.1.10:7420",
                "192.168.1.11:7420",
                "10.0.0.5:7420",
                "100.101.102.103:7420",
            ]
        );
    }
}
