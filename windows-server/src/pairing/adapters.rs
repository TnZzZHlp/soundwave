use std::{
    mem::{MaybeUninit, size_of},
    net::Ipv4Addr,
};

use windows::Win32::{
    Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR},
    NetworkManagement::{
        IpHelper::{
            GAA_FLAG_INCLUDE_GATEWAYS, GetAdaptersAddresses, IF_TYPE_SOFTWARE_LOOPBACK,
            IF_TYPE_TUNNEL, IP_ADAPTER_ADDRESSES_LH, IP_ADAPTER_GATEWAY_ADDRESS_LH,
        },
        Ndis::{IfOperStatusUp, TUNNEL_TYPE_NONE},
    },
    Networking::WinSock::{AF_INET, SOCKADDR_IN, SOCKET_ADDRESS},
};

use super::{AdapterCandidate, PairingError};

pub(super) fn enumerate() -> Result<Vec<AdapterCandidate>, PairingError> {
    let mut buffer_size = 0_u32;
    let status = unsafe {
        GetAdaptersAddresses(
            AF_INET.0 as u32,
            GAA_FLAG_INCLUDE_GATEWAYS,
            None,
            None,
            &mut buffer_size,
        )
    };
    if status == NO_ERROR.0 {
        return Ok(Vec::new());
    }
    if status != ERROR_BUFFER_OVERFLOW.0 {
        return Err(PairingError::AdapterEnumeration { status });
    }

    for _ in 0..3 {
        let entry_count = (buffer_size as usize).div_ceil(size_of::<IP_ADAPTER_ADDRESSES_LH>());
        let mut buffer: Vec<MaybeUninit<IP_ADAPTER_ADDRESSES_LH>> =
            Vec::with_capacity(entry_count.max(1));
        unsafe { buffer.set_len(entry_count.max(1)) };

        let mut returned_size = buffer_size;
        let status = unsafe {
            GetAdaptersAddresses(
                AF_INET.0 as u32,
                GAA_FLAG_INCLUDE_GATEWAYS,
                None,
                Some(buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>()),
                &mut returned_size,
            )
        };
        if status == NO_ERROR.0 {
            return Ok(collect_adapter_candidates(
                buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
            ));
        }
        if status != ERROR_BUFFER_OVERFLOW.0 {
            return Err(PairingError::AdapterEnumeration { status });
        }
        buffer_size = returned_size;
    }

    Err(PairingError::AdapterEnumeration {
        status: ERROR_BUFFER_OVERFLOW.0,
    })
}

fn collect_adapter_candidates(mut adapter: *mut IP_ADAPTER_ADDRESSES_LH) -> Vec<AdapterCandidate> {
    let mut candidates = Vec::new();

    while !adapter.is_null() {
        let adapter_ref = unsafe { &*adapter };
        let is_eligible = adapter_ref.OperStatus == IfOperStatusUp
            && adapter_ref.IfType != IF_TYPE_SOFTWARE_LOOPBACK
            && adapter_ref.IfType != IF_TYPE_TUNNEL
            && adapter_ref.TunnelType == TUNNEL_TYPE_NONE;
        if is_eligible {
            let has_gateway = has_ipv4_gateway(adapter_ref.FirstGatewayAddress);
            let mut unicast = adapter_ref.FirstUnicastAddress;
            while !unicast.is_null() {
                let unicast_ref = unsafe { &*unicast };
                if let Some(address) = ipv4_from_socket_address(&unicast_ref.Address) {
                    candidates.push(AdapterCandidate {
                        address,
                        has_gateway,
                    });
                }
                unicast = unicast_ref.Next;
            }
        }
        adapter = adapter_ref.Next;
    }

    candidates
}

fn has_ipv4_gateway(mut gateway: *mut IP_ADAPTER_GATEWAY_ADDRESS_LH) -> bool {
    while !gateway.is_null() {
        let gateway_ref = unsafe { &*gateway };
        if ipv4_from_socket_address(&gateway_ref.Address).is_some_and(|ip| !ip.is_unspecified()) {
            return true;
        }
        gateway = gateway_ref.Next;
    }
    false
}

fn ipv4_from_socket_address(address: &SOCKET_ADDRESS) -> Option<Ipv4Addr> {
    if address.lpSockaddr.is_null() || address.iSockaddrLength < size_of::<SOCKADDR_IN>() as i32 {
        return None;
    }

    let sockaddr = unsafe { &*address.lpSockaddr.cast::<SOCKADDR_IN>() };
    if sockaddr.sin_family != AF_INET {
        return None;
    }
    let octets = unsafe { sockaddr.sin_addr.S_un.S_un_b };
    Some(Ipv4Addr::new(
        octets.s_b1,
        octets.s_b2,
        octets.s_b3,
        octets.s_b4,
    ))
}
