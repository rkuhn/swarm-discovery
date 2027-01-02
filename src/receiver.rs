use crate::{sender::MdnsMsg, Peer, TxtData};
use acto::{ActoCell, ActoRef, ActoRuntime};
use hickory_proto::{
    op::Message,
    rr::{DNSClass, Name, RData, RecordType},
};
use std::{
    collections::BTreeMap,
    io,
    net::IpAddr,
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::net::UdpSocket;

const PAUSE_AFTER_ERROR: Duration = Duration::from_millis(100);

/// Errors that can occur when receiving on the socket.
#[derive(Debug, Error)]
#[error("Could not receive from the socket")]
pub struct ReceiverError {
    #[from]
    source: io::Error,
}

pub async fn receiver(
    _ctx: ActoCell<(), impl ActoRuntime>,
    service_name: Name,
    socket: Arc<UdpSocket>,
    target: ActoRef<MdnsMsg>,
) -> Result<(), ReceiverError> {
    let mut buf = [0; 1472];
    loop {
        let (len, addr) = match socket.recv_from(&mut buf).await {
            Ok(received) => received,
            Err(e) if is_transient_recv_error(&e) => {
                // one failure, like a packet that is too large on Windows, must not end the discovery
                tracing::debug!("error receiving mDNS packet: {}", e);
                tokio::time::sleep(PAUSE_AFTER_ERROR).await;
                continue;
            }
            Err(e) => {
                tracing::warn!("error receiving mDNS packet: {}", e);
                return Err(e.into());
            }
        };
        let msg = &buf[..len];
        tracing::trace!("received {} bytes from {}", len, addr);
        if let Some(msg) = handle_msg(msg, &service_name, addr.ip()) {
            target.send(msg);
        }
    }
}

fn handle_msg(buf: &[u8], service_name: &Name, addr: IpAddr) -> Option<MdnsMsg> {
    let packet = match Message::from_vec(buf) {
        Ok(p) => p,
        Err(e) => {
            tracing::debug!("error parsing mDNS packet: {}", e);
            return None;
        }
    };
    for question in &packet.queries {
        if question.query_class() != DNSClass::IN {
            tracing::trace!(
                "received mDNS query with wrong class {}",
                question.query_class()
            );
            continue;
        }
        if question.query_type() != RecordType::PTR {
            tracing::trace!(
                "received mDNS query with wrong type {}",
                question.query_type()
            );
            continue;
        }
        if question.name() != service_name {
            tracing::trace!("received mDNS query for wrong service {}", question.name());
            continue;
        }
        tracing::debug!("received mDNS query for {}", question.name());
        return Some(match addr {
            IpAddr::V4(_) => MdnsMsg::QueryV4,
            IpAddr::V6(_) => MdnsMsg::QueryV6,
        });
    }

    let local = Name::from_str("local.").unwrap();

    // Standard DNS-SD responders (Bonjour/mDNSResponder, Avahi, NSD) may place
    // SRV/TXT/A/AAAA records in the additional section when answering a PTR
    // query, or in answers when announcing. Read both sections.
    // A PTR with TTL 0 is an RFC 6762 goodbye: skip refreshing that instance
    // from other records in the same packet so it expires naturally.
    let records = || packet.answers.iter().chain(packet.additionals.iter());
    let leaving: Vec<Name> = records()
        .filter(|r| r.ttl == 0 && r.name == *service_name)
        .filter_map(|r| match &r.data {
            RData::PTR(ptr) => Some(ptr.0.clone()),
            _ => None,
        })
        .collect();

    let mut peer_ports: BTreeMap<Name, Vec<(u16, String)>> = BTreeMap::new();
    let mut peer_txt: BTreeMap<String, TxtData> = BTreeMap::new();
    for response in records() {
        if leaving.contains(&response.name) {
            continue;
        }
        if response.dns_class != DNSClass::IN {
            tracing::trace!(
                "received mDNS response with wrong class {:?}",
                response.dns_class
            );
            continue;
        }
        let name = &response.name;
        if name.base_name() != *service_name {
            tracing::trace!("received mDNS response with wrong service {}", name);
            continue;
        }
        tracing::debug!("received mDNS response for {}", name);
        let Some(peer_id_bytes) = name.iter().next() else {
            continue;
        };
        let Ok(peer_id) = std::str::from_utf8(peer_id_bytes) else {
            tracing::debug!(
                "received mDNS response with invalid peer ID {:?}",
                peer_id_bytes
            );
            continue;
        };
        match &response.data {
            RData::SRV(srv) => {
                peer_ports
                    .entry(srv.target.clone())
                    .or_default()
                    .push((srv.port, peer_id.to_string()));
            }
            RData::TXT(txt) => {
                for s in txt.txt_data.iter() {
                    let Ok(s) = std::str::from_utf8(s) else {
                        continue;
                    };
                    if s.is_empty() {
                        continue;
                    }
                    let (key, value) = match s.split_once('=') {
                        Some((key, value)) => (key, Some(value)),
                        None => (s, None),
                    };
                    let map = peer_txt.entry(peer_id.to_string()).or_default();
                    if !map.contains_key(key) {
                        map.insert(key.to_string(), value.map(ToString::to_string));
                    }
                }
            }
            _ => {
                tracing::trace!("received mDNS response with wrong data {:?}", response.data);
            }
        }
    }

    let mut peer_addrs: BTreeMap<String, Vec<(IpAddr, u16)>> = BTreeMap::new();
    for additional in records() {
        if additional.dns_class != DNSClass::IN {
            tracing::trace!(
                "received mDNS additional with wrong class {:?}",
                additional.dns_class
            );
            continue;
        }
        let name = &additional.name;
        if name.base_name() != local {
            tracing::trace!("received mDNS additional for wrong service {}", name);
            continue;
        }
        tracing::trace!("received mDNS additional for {}", name);
        let ip: IpAddr = match &additional.data {
            RData::A(a) => a.0.into(),
            RData::AAAA(a) => a.0.into(),
            _ => {
                tracing::debug!(
                    "received mDNS additional with wrong data {:?}",
                    additional.data
                );
                continue;
            }
        };
        for (port, peer_id) in peer_ports.get(name).map(|x| &**x).unwrap_or(&[]) {
            peer_addrs
                .entry(peer_id.clone())
                .or_default()
                .push((ip, *port));
        }
    }
    let mut ret = BTreeMap::new();
    for (peer_id, mut addrs) in peer_addrs {
        addrs.sort_unstable();
        addrs.dedup();
        let txt = peer_txt.remove(&peer_id).unwrap_or_default();
        let last_seen = Instant::now();
        let peer = Peer {
            addrs,
            last_seen,
            txt,
        };
        ret.insert(peer_id, peer);
    }
    if ret.is_empty() {
        // responses of other services would only fill up the mailbox of the sender
        return None;
    }
    Some(MdnsMsg::Response(ret))
}

fn is_transient_recv_error(error: &io::Error) -> bool {
    if is_message_too_long(error) {
        return true;
    }
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::TimedOut
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::NetworkDown
    )
}

fn is_message_too_long(error: &io::Error) -> bool {
    let Some(code) = error.raw_os_error() else {
        return false;
    };
    #[cfg(windows)]
    {
        // Winsock reports an oversized datagram as WSAEMSGSIZE. Current Rust
        // leaves that uncategorized; a later mapping to InvalidInput still
        // keeps the raw code.
        code == 10040
    }
    #[cfg(unix)]
    {
        code == libc::EMSGSIZE
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = code;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::{handle_msg, is_transient_recv_error, receiver};
    use crate::sender::MdnsMsg;
    use acto::{AcTokio, AcTokioRuntime, ActoCell, ActoHandle, ActoInput, ActoRuntime};
    use hickory_proto::{
        op::{Message, MessageType, OpCode},
        rr::{
            rdata::{self, A, SRV, TXT},
            Name, RData, Record,
        },
        serialize::binary::BinEncodable,
    };
    use std::{
        io::{Error, ErrorKind},
        net::{IpAddr, Ipv4Addr},
        str::FromStr,
        sync::Arc,
        time::Duration,
    };
    use tokio::net::UdpSocket;

    fn response(service: &str) -> Vec<u8> {
        let target = Name::from_str("peer-1234.local.").unwrap();
        let mut msg = Message::new(0, MessageType::Response, OpCode::Query);
        msg.add_answer(Record::from_rdata(
            Name::from_str(&format!("peer.{service}")).unwrap(),
            120,
            RData::SRV(SRV::new(0, 0, 1234, target.clone())),
        ));
        msg.add_additional(Record::from_rdata(
            target,
            120,
            RData::A(A::from(Ipv4Addr::LOCALHOST)),
        ));
        msg.to_vec().unwrap()
    }

    fn cache_flush_record(mut record: Record) -> Record {
        record.mdns_cache_flush = true;
        record
    }

    #[test]
    fn responses_of_other_services_are_ignored() {
        let mine = Name::from_str("_mine._udp.local.").unwrap();
        let handle = |buf: &[u8]| handle_msg(buf, &mine, Ipv4Addr::LOCALHOST.into());

        let Some(MdnsMsg::Response(peers)) = handle(&response("_mine._udp.local.")) else {
            panic!("own response was ignored");
        };
        assert!(peers.contains_key("peer"));
        assert!(handle(&response("_other._udp.local.")).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn receiving_goes_on_after_an_error() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let other = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (here, there) = (socket.local_addr().unwrap(), other.local_addr().unwrap());
        // nobody listens there now, so the next receive says that the connection was refused
        drop(other);
        socket.connect(there).await.unwrap();
        socket.send(b"anybody?").await.unwrap();

        let runtime = AcTokio::from_handle("receiver-test", tokio::runtime::Handle::current());
        let target = runtime.spawn_actor(
            "target",
            |mut ctx: ActoCell<MdnsMsg, AcTokioRuntime>| async move {
                matches!(ctx.recv().await, ActoInput::Message(MdnsMsg::Response(_)))
            },
        );
        let mine = Name::from_str("_mine._udp.local.").unwrap();
        let _receiver = runtime.spawn_actor("receiver", move |ctx| {
            receiver(ctx, mine, Arc::new(socket), target.me)
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let other = UdpSocket::bind(there).await.unwrap();
        other
            .send_to(&response("_mine._udp.local."), here)
            .await
            .unwrap();

        let received = tokio::time::timeout(Duration::from_secs(5), target.handle.join())
            .await
            .expect("nothing was received after the error")
            .expect("target panicked");
        assert!(received);
    }

    #[test]
    fn transient_receive_errors_are_retried() {
        assert!(is_transient_recv_error(&Error::from(
            ErrorKind::ConnectionRefused
        )));
        assert!(is_transient_recv_error(&Error::from(
            ErrorKind::ConnectionReset
        )));
        assert!(is_transient_recv_error(&Error::from(
            ErrorKind::Interrupted
        )));
        #[cfg(windows)]
        assert!(is_transient_recv_error(&Error::from_raw_os_error(10040)));
        #[cfg(unix)]
        assert!(is_transient_recv_error(&Error::from_raw_os_error(
            libc::EMSGSIZE
        )));
    }

    #[test]
    fn permanent_receive_errors_stop_the_receiver() {
        assert!(!is_transient_recv_error(&Error::from(
            ErrorKind::NotConnected
        )));
        assert!(!is_transient_recv_error(&Error::from(
            ErrorKind::PermissionDenied
        )));
        assert!(!is_transient_recv_error(&Error::from(
            ErrorKind::InvalidInput
        )));
        #[cfg(unix)]
        assert!(!is_transient_recv_error(&Error::from_raw_os_error(9)));
    }

    #[test]
    fn parses_dns_sd_response_with_cache_flush_and_additionals() {
        let service_name = Name::from_str("_swarm._udp.local.").unwrap();
        let instance_name = Name::from_str("peer-a._swarm._udp.local.").unwrap();
        let host_name = Name::from_str("peer-a-4242.local.").unwrap();
        let ip = Ipv4Addr::new(192, 168, 1, 10);

        let mut msg = Message::new(0, MessageType::Response, OpCode::Query);
        msg.add_answer(Record::from_rdata(
            service_name.clone(),
            120,
            RData::PTR(rdata::PTR(instance_name.clone())),
        ));
        msg.add_additional(cache_flush_record(Record::from_rdata(
            instance_name.clone(),
            120,
            RData::SRV(rdata::SRV::new(0, 0, 4242, host_name.clone())),
        )));
        msg.add_additional(cache_flush_record(Record::from_rdata(
            instance_name,
            120,
            RData::TXT(TXT::try_new([b"k=v".as_slice()].into_iter()).unwrap()),
        )));
        msg.add_additional(cache_flush_record(Record::from_rdata(
            host_name,
            120,
            RData::A(rdata::A::from(ip)),
        )));

        let bytes = msg.to_bytes().unwrap();
        let Some(MdnsMsg::Response(peers)) = handle_msg(&bytes, &service_name, IpAddr::V4(ip))
        else {
            panic!("expected MdnsMsg::Response");
        };
        let peer = peers.get("peer-a").expect("peer-a should be parsed");
        assert_eq!(peer.addrs, vec![(IpAddr::V4(ip), 4242)]);
        assert_eq!(peer.txt.get("k"), Some(&Some("v".to_string())));
    }

    #[test]
    fn skips_peer_with_ptr_goodbye_ttl_zero() {
        let service_name = Name::from_str("_swarm._udp.local.").unwrap();
        let instance_name = Name::from_str("peer-bye._swarm._udp.local.").unwrap();
        let host_name = Name::from_str("peer-bye-4242.local.").unwrap();
        let ip = Ipv4Addr::new(192, 168, 1, 11);

        let mut msg = Message::new(0, MessageType::Response, OpCode::Query);
        msg.add_answer(Record::from_rdata(
            service_name.clone(),
            0,
            RData::PTR(rdata::PTR(instance_name.clone())),
        ));
        msg.add_additional(cache_flush_record(Record::from_rdata(
            instance_name,
            120,
            RData::SRV(rdata::SRV::new(0, 0, 4242, host_name.clone())),
        )));
        msg.add_additional(cache_flush_record(Record::from_rdata(
            host_name,
            120,
            RData::A(rdata::A::from(ip)),
        )));

        let bytes = msg.to_bytes().unwrap();
        // A goodbye that leaves no peer is an empty response, which is not forwarded.
        match handle_msg(&bytes, &service_name, IpAddr::V4(ip)) {
            None => {}
            Some(MdnsMsg::Response(peers)) => assert!(!peers.contains_key("peer-bye")),
            Some(_) => panic!("goodbye produced a non-response message"),
        }
    }
}
