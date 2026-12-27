use crate::{
    receiver::receiver,
    sender::{self, sender},
    socket::Sockets,
    updater::updater,
    Discoverer,
};
use acto::{AcTokioRuntime, ActoCell, ActoInput, ActoRef};
use hickory_proto::rr::Name;
use std::{collections::HashMap, mem::replace, net::IpAddr};

pub enum Input {
    RemoveAll,
    RemovePort(u16),
    RemoveAddr(IpAddr),
    AddAddr(u16, Vec<IpAddr>),
    SetTxt(String, Option<String>),
    RemoveTxt(String),
    AddInterface(IpAddr),
    RemoveInterface(IpAddr),
}

pub async fn guardian(
    mut ctx: ActoCell<Input, AcTokioRuntime>,
    mut discoverer: Discoverer,
    sockets: Sockets,
    service_name: Name,
) {
    let callback = replace(&mut discoverer.callback, Box::new(|_, _| {}));
    let tau = discoverer.tau;
    let phi = discoverer.phi;
    let upd_ref = ctx.spawn_supervised("updater", move |ctx| updater(ctx, tau, phi, callback));

    let sockets2 = sockets.clone();
    let sn = service_name.clone();
    let snd_ref = ctx.spawn_supervised("sender", move |ctx| {
        sender(ctx, sockets, upd_ref, discoverer, sn)
    });

    if let Some(v4) = sockets2.v4() {
        let service_name = service_name.clone();
        let snd_ref = snd_ref.clone();
        ctx.spawn_supervised("receiver_v4", move |ctx| {
            receiver(ctx, service_name, v4, snd_ref)
        });
    }

    if let Some(v6) = sockets2.v6() {
        let service_name = service_name.clone();
        let snd_ref = snd_ref.clone();
        ctx.spawn_supervised("receiver_v6", move |ctx| {
            receiver(ctx, service_name, v6, snd_ref)
        });
    }

    // Track interface receivers so we can stop them when interfaces are removed
    let mut interface_receivers: HashMap<IpAddr, ActoRef<()>> = HashMap::new();

    // Start receivers for initial interface sockets
    let initial_interfaces = sockets2.get_all_interface_addresses_v4();
    for addr in initial_interfaces {
        if let Some(socket) = sockets2.get_interface_socket_v4(addr) {
            let service_name = service_name.clone();
            let snd_ref = snd_ref.clone();
            let addr_str = addr.to_string();
            let receiver_ref = ctx
                .spawn_supervised(&format!("receiver_interface_{}", addr_str), move |ctx| {
                    receiver(ctx, service_name, socket, snd_ref)
                });
            interface_receivers.insert(IpAddr::V4(addr), receiver_ref);
            tracing::info!("Started receiver for initial interface {}", addr);
        }
    }

    // only stop when a supervised actor stops
    loop {
        let msg = ctx.recv().await;
        match msg {
            ActoInput::NoMoreSenders => {}
            ActoInput::Supervision { id, name, result } => {
                match result {
                    Ok(()) => tracing::warn!("actor {:?} ({}) stopped", id, name),
                    Err(e) => {
                        tracing::warn!("actor {:?} ({}) aborted: {}", id, name, e);
                    }
                }
                break;
            }
            ActoInput::Message(msg) => match &msg {
                Input::AddInterface(addr) => {
                    if let IpAddr::V4(ipv4) = addr {
                        if let Err(e) = sockets2.add_interface_v4(*ipv4) {
                            tracing::warn!("Failed to add interface {}: {}", addr, e);
                        } else {
                            // Start a receiver for the new interface socket
                            if let Some(socket) = sockets2.get_interface_socket_v4(*ipv4) {
                                let service_name = service_name.clone();
                                let snd_ref = snd_ref.clone();
                                let addr_str = addr.to_string();
                                let receiver_ref = ctx.spawn_supervised(
                                    &format!("receiver_interface_{}", addr_str),
                                    move |ctx| receiver(ctx, service_name, socket, snd_ref),
                                );
                                interface_receivers.insert(*addr, receiver_ref);
                                tracing::info!("Started receiver for interface {}", addr);
                            }
                        }
                    }
                }
                Input::RemoveInterface(addr) => {
                    if let IpAddr::V4(ipv4) = addr {
                        sockets2.remove_interface_v4(*ipv4);
                        // Remove the receiver reference for this interface
                        if interface_receivers.remove(addr).is_some() {
                            tracing::info!("Removed receiver reference for interface {}", addr);
                        }
                    }
                }
                _ => {
                    // must not be dropped due to a full mailbox: nothing repeats it
                    snd_ref.send_wait(sender::MdnsMsg::Update(msg)).await;
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{guardian, Input};
    use crate::{socket::Sockets, Discoverer, IpClass};
    use acto::{AcTokio, ActoRuntime, MailboxSize};
    use hickory_proto::rr::Name;
    use std::{
        net::{IpAddr, Ipv4Addr},
        str::FromStr,
        time::Duration,
    };
    use tokio::sync::mpsc;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn every_change_arrives_through_the_smallest_mailboxes() {
        const CHANGES: usize = 20;
        let runtime = AcTokio::from_handle("guardian-test", tokio::runtime::Handle::current());
        let smallest = runtime.with_mailbox_size(1);
        let lo = Ipv4Addr::LOCALHOST;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let discoverer = Discoverer::new("test_mailbox".to_string(), "changed".to_string())
            .with_addrs(8000, vec![IpAddr::V4(lo)])
            .with_cadence(Duration::from_millis(200))
            .with_callback(move |_, peer| {
                tx.send(peer.clone()).ok();
            });
        let sockets = Sockets::new(IpClass::V4Only, vec![lo]).unwrap();
        let name = Name::from_str("_test_mailbox._udp.local.").unwrap();
        // it hears itself
        let changed =
            smallest.spawn_actor("guardian", |ctx| guardian(ctx, discoverer, sockets, name));

        // with so many addresses, the sender is still busy with one change when the next one comes
        let many = (0..5000).map(|n| IpAddr::V4(Ipv4Addr::from_bits(0x0a00_0000 + n)));
        let mut changes = vec![Input::AddAddr(8000, many.collect())];
        changes.extend((0..CHANGES).map(|n| Input::SetTxt(format!("k{n}"), None)));
        // the response fits into a packet again
        changes.push(Input::RemovePort(8000));
        changes.push(Input::AddAddr(8000, vec![IpAddr::V4(lo)]));
        for change in changes {
            assert!(changed.me.send_wait(change).await);
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(peer) = rx.recv().await {
                if peer.txt_attributes().count() == CHANGES {
                    return;
                }
            }
            panic!("discovery stopped");
        })
        .await
        .expect("a change did not arrive");
    }
}
