use crate::{sender::MdnsMsg, Peer, TxtData};
use acto::{ActoCell, ActoRef, ActoRuntime};
use hickory_proto::{
    op::Message,
    rr::{DNSClass, Name, RData, RecordType},
};
use std::{
    collections::BTreeMap,
    net::IpAddr,
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::net::UdpSocket;

const PAUSE_AFTER_ERROR: Duration = Duration::from_millis(100);

pub async fn receiver(
    _ctx: ActoCell<(), impl ActoRuntime>,
    service_name: Name,
    socket: Arc<UdpSocket>,
    target: ActoRef<MdnsMsg>,
) {
    let mut buf = [0; 1472];
    loop {
        let (len, addr) = match socket.recv_from(&mut buf).await {
            Ok(received) => received,
            Err(e) => {
                // one failure, like a packet that is too large on Windows, must not end the discovery
                tracing::debug!("error receiving mDNS packet: {}", e);
                tokio::time::sleep(PAUSE_AFTER_ERROR).await;
                continue;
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

    let mut peer_ports: BTreeMap<Name, Vec<(u16, String)>> = BTreeMap::new();
    let mut peer_txt: BTreeMap<String, TxtData> = BTreeMap::new();
    for response in &packet.answers {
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
    for additional in &packet.additionals {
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

#[cfg(test)]
mod tests {
    use super::{handle_msg, receiver};
    use crate::sender::MdnsMsg;
    use acto::{AcTokio, AcTokioRuntime, ActoCell, ActoHandle, ActoInput, ActoRuntime};
    use hickory_proto::{
        op::{Message, MessageType, OpCode},
        rr::{
            rdata::{A, SRV},
            Name, RData, Record,
        },
    };
    use std::{net::Ipv4Addr, str::FromStr, sync::Arc, time::Duration};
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
}
