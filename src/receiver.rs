use crate::{sender::MdnsMsg, Peer, TxtData};
use acto::{ActoCell, ActoRef, ActoRuntime};
use hickory_proto::{
    op::Message,
    rr::{DNSClass, Name, RData, RecordType},
};
use std::{collections::BTreeMap, net::IpAddr, str::FromStr, sync::Arc, time::Instant};
use thiserror::Error;
use tokio::net::UdpSocket;

/// Errors that can occur when receiving on the socket.
#[derive(Debug, Error)]
#[error("Could not receive from the socket")]
pub struct ReceiverError {
    #[from]
    source: std::io::Error,
}

pub async fn receiver(
    _ctx: ActoCell<(), impl ActoRuntime>,
    service_name: Name,
    socket: Arc<UdpSocket>,
    target: ActoRef<MdnsMsg>,
) -> Result<(), ReceiverError> {
    let mut buf = [0; 1472];
    loop {
        let (len, addr) = socket
            .recv_from(&mut buf)
            .await
            .map_err(ReceiverError::from)?;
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
    Some(MdnsMsg::Response(ret))
}

#[cfg(test)]
mod tests {
    use super::handle_msg;
    use crate::sender::MdnsMsg;
    use hickory_proto::{
        op::{Message, MessageType, OpCode},
        rr::{
            rdata::{self, TXT},
            Name, RData, Record,
        },
        serialize::binary::BinEncodable,
    };
    use std::{
        net::{IpAddr, Ipv4Addr},
        str::FromStr,
    };

    fn cache_flush_record(mut record: Record) -> Record {
        record.mdns_cache_flush = true;
        record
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
        let Some(MdnsMsg::Response(peers)) = handle_msg(&bytes, &service_name, IpAddr::V4(ip))
        else {
            panic!("expected MdnsMsg::Response");
        };
        assert!(!peers.contains_key("peer-bye"));
    }
}
