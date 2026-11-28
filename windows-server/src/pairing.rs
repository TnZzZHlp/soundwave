#[cfg(windows)]
mod adapters;

use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, SocketAddr},
};

use audio_stream_transport::encode_pairing_uri;
use thiserror::Error;

/// Connection data that is safe to put in a pairing QR code.
#[derive(Clone, Debug)]
pub(crate) struct PairingInfo {
    pub(crate) endpoint: SocketAddr,
    pub(crate) uri: String,
}

pub(crate) struct PairingCandidates {
    candidates: Vec<PairingInfo>,
    selected: usize,
}

impl PairingCandidates {
    fn new(hosts: Vec<Ipv4Addr>, port: u16, fingerprint: [u8; 32]) -> Result<Self, PairingError> {
        if hosts.is_empty() {
            return Err(PairingError::NoCandidate);
        }

        Ok(Self {
            candidates: hosts
                .into_iter()
                .map(|host| PairingInfo {
                    endpoint: SocketAddr::from((host, port)),
                    uri: encode_pairing_uri(host, port, fingerprint),
                })
                .collect(),
            selected: 0,
        })
    }

    pub(crate) fn candidates(&self) -> &[PairingInfo] {
        &self.candidates
    }

    pub(crate) fn selected(&self) -> &PairingInfo {
        &self.candidates[self.selected]
    }

    pub(crate) fn select(&mut self, index: usize) -> Option<&PairingInfo> {
        if index == self.selected || index >= self.candidates.len() {
            return None;
        }
        self.selected = index;
        Some(self.selected())
    }
}

#[derive(Debug, Error)]
pub(crate) enum PairingError {
    #[error("二维码配对仅支持 IPv4，请使用 IPv4 --bind 地址")]
    Ipv6Bind,
    #[error("{address} 不是可用于二维码配对的局域网 IPv4 地址")]
    UnusableAddress { address: Ipv4Addr },
    #[error("--pairing-host {pairing_host} 与非通配的 --bind 地址 {bind_host} 不匹配")]
    IncompatibleBind {
        pairing_host: Ipv4Addr,
        bind_host: Ipv4Addr,
    },
    #[cfg(windows)]
    #[error("无法枚举 Windows 网卡（Win32 错误 {status}）")]
    AdapterEnumeration { status: u32 },
    #[error("未找到可用的局域网 IPv4 地址，请指定 --pairing-host <IPv4>")]
    NoCandidate,
}

struct AdapterCandidate {
    address: Ipv4Addr,
    has_gateway: bool,
}

/// Resolves QR code candidates after QUIC has selected its actual port.
#[cfg(windows)]
pub(crate) fn resolve_pairing_candidates(
    requested_bind: SocketAddr,
    port: u16,
    pairing_host: Option<Ipv4Addr>,
    fingerprint: [u8; 32],
) -> Result<PairingCandidates, PairingError> {
    let hosts = match requested_pairing_host(requested_bind, pairing_host)? {
        Some(host) => vec![host],
        None => ordered_pairing_hosts(adapters::enumerate()?),
    };
    PairingCandidates::new(hosts, port, fingerprint)
}

fn requested_pairing_host(
    requested_bind: SocketAddr,
    pairing_host: Option<Ipv4Addr>,
) -> Result<Option<Ipv4Addr>, PairingError> {
    let IpAddr::V4(bind_host) = requested_bind.ip() else {
        return Err(PairingError::Ipv6Bind);
    };
    let Some(host) = pairing_host.or_else(|| (!bind_host.is_unspecified()).then_some(bind_host))
    else {
        return Ok(None);
    };
    if !is_usable_pairing_address(host) {
        return Err(PairingError::UnusableAddress { address: host });
    }
    if !bind_host.is_unspecified() && bind_host != host {
        return Err(PairingError::IncompatibleBind {
            pairing_host: host,
            bind_host,
        });
    }
    Ok(Some(host))
}

fn is_usable_pairing_address(address: Ipv4Addr) -> bool {
    !address.is_unspecified()
        && !address.is_loopback()
        && !address.is_multicast()
        && !address.is_broadcast()
        && !address.is_link_local()
}

fn ordered_pairing_hosts(mut candidates: Vec<AdapterCandidate>) -> Vec<Ipv4Addr> {
    candidates.sort_unstable_by_key(|candidate| {
        (
            !candidate.has_gateway,
            !candidate.address.is_private(),
            candidate.address,
        )
    });
    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .map(|candidate| candidate.address)
        .filter(|&address| is_usable_pairing_address(address) && seen.insert(address))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_address_rejects_non_lan_endpoints() {
        for address in [
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::BROADCAST,
            Ipv4Addr::new(224, 0, 0, 1),
            Ipv4Addr::new(169, 254, 1, 1),
        ] {
            assert!(!is_usable_pairing_address(address));
        }
        assert!(is_usable_pairing_address(Ipv4Addr::new(192, 168, 1, 42)));
    }

    #[test]
    fn pairing_host_must_match_a_specific_bind() {
        let host = Ipv4Addr::new(192, 168, 1, 42);
        let bind = SocketAddr::from((host, 48_400));
        assert_eq!(requested_pairing_host(bind, None).unwrap(), Some(host));
        assert_eq!(
            requested_pairing_host(bind, Some(host)).unwrap(),
            Some(host)
        );
        assert!(matches!(
            requested_pairing_host(bind, Some(Ipv4Addr::new(192, 168, 1, 43))),
            Err(PairingError::IncompatibleBind { .. })
        ));
    }

    #[test]
    fn wildcard_bind_uses_an_explicit_override_instead_of_automatic_discovery() {
        let bind = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 48_400));
        let host = Ipv4Addr::new(192, 168, 1, 42);
        assert_eq!(requested_pairing_host(bind, None).unwrap(), None);
        assert_eq!(
            requested_pairing_host(bind, Some(host)).unwrap(),
            Some(host)
        );
    }

    #[test]
    fn automatic_pairing_orders_all_distinct_usable_hosts() {
        let wifi = Ipv4Addr::new(192, 168, 1, 42);
        let ethernet = Ipv4Addr::new(10, 0, 0, 2);
        let public = Ipv4Addr::new(203, 0, 113, 42);
        let direct = Ipv4Addr::new(172, 16, 0, 3);
        let candidates = [
            (wifi, false),
            (direct, false),
            (wifi, true),
            (public, true),
            (ethernet, true),
            (Ipv4Addr::LOCALHOST, true),
        ]
        .into_iter()
        .map(|(address, has_gateway)| AdapterCandidate {
            address,
            has_gateway,
        })
        .collect();
        let pairing =
            PairingCandidates::new(ordered_pairing_hosts(candidates), 48_401, [0; 32]).unwrap();
        let endpoints: Vec<_> = pairing.candidates().iter().map(|p| p.endpoint).collect();
        assert_eq!(
            endpoints,
            [ethernet, wifi, public, direct].map(|ip| SocketAddr::from((ip, 48_401)))
        );
        assert_eq!(pairing.selected().endpoint, endpoints[0]);
    }

    #[test]
    fn selecting_a_candidate_switches_both_endpoint_and_pairing_uri() {
        let first = Ipv4Addr::new(10, 0, 0, 2);
        let second = Ipv4Addr::new(192, 168, 1, 42);
        let port = 48_401;
        let fingerprint = [0xAB; 32];
        let mut pairing = PairingCandidates::new(vec![first, second], port, fingerprint).unwrap();

        pairing.select(1).unwrap();
        assert_eq!(
            pairing.selected().endpoint,
            SocketAddr::from((second, port))
        );
        assert_eq!(
            pairing.selected().uri,
            encode_pairing_uri(second, port, fingerprint)
        );
        assert!(pairing.select(2).is_none());
        assert_eq!(
            pairing.selected().endpoint,
            SocketAddr::from((second, port))
        );

        pairing.select(0).unwrap();
        assert_eq!(
            pairing.selected().uri,
            encode_pairing_uri(first, port, fingerprint)
        );
    }
}
