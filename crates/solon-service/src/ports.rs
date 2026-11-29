//! Relais des ports publiés : pour chaque liaison annoncée par l'agent, un écouteur TCP sur l'hôte
//! (`localhost:8080` ou `0.0.0.0:8080`) dont chaque connexion est relayée par HvSocket vers le
//! conteneur. Aucune dépendance au réseau virtuel ni au pare-feu pour les liaisons locales.
//!
//! En UDP il n'y a pas de connexion : chaque client distant (adresse et port d'origine) reçoit une
//! « session », c'est-à-dire une connexion HvSocket à lui, sur laquelle ses datagrammes voyagent
//! précédés de leur longueur. Une session sans trafic pendant [`UDP_IDLE`] est fermée.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use solon_core::protocol::{PORT_PORTS, PortBinding, PortRelayAck, PortRelayHeader};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::task::JoinHandle;
use windows::core::GUID;

/// Durée sans trafic après laquelle une session UDP est fermée. Assez long pour une connexion
/// QUIC au repos (30 s par défaut) et pour un jeu ou un VPN qui envoie un battement par minute.
const UDP_IDLE: Duration = Duration::from_secs(90);
/// Clients distants servis en même temps sur un même port UDP. Au-delà, les nouveaux sont
/// ignorés : une rafale d'adresses usurpées ne doit pas ouvrir des milliers de connexions.
const UDP_MAX_SESSIONS: usize = 1024;
/// Datagrammes en attente par session ; au-delà ils sont perdus, comme sur un réseau saturé.
const UDP_QUEUE: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    host_ip: String,
    host_port: u16,
    protocol: String,
}

pub struct PortRelays {
    active: HashMap<Key, (PortBinding, JoinHandle<()>)>,
    sleeper: std::sync::Arc<crate::sleep::Sleeper>,
}

impl PortRelays {
    pub fn new(sleeper: std::sync::Arc<crate::sleep::Sleeper>) -> Self {
        Self {
            active: HashMap::new(),
            sleeper,
        }
    }

    /// Applique l'ensemble complet des liaisons : ouvre les nouvelles, ferme celles disparues,
    /// remplace celles dont la cible a changé.
    pub fn apply(&mut self, bindings: &[PortBinding], vm: GUID) {
        let wanted: HashMap<Key, &PortBinding> = bindings
            .iter()
            .filter(|b| b.protocol == "tcp" || b.protocol == "udp")
            .map(|b| {
                (
                    Key {
                        host_ip: b.host_ip.clone(),
                        host_port: b.host_port,
                        protocol: b.protocol.clone(),
                    },
                    b,
                )
            })
            .collect();
        let stale: Vec<Key> = self
            .active
            .iter()
            .filter(|(k, (b, _))| {
                wanted.get(k).is_none_or(|w| {
                    w.container_ip != b.container_ip || w.container_port != b.container_port
                })
            })
            .map(|(k, _)| k.clone())
            .collect();
        for k in stale {
            if let Some((_, task)) = self.active.remove(&k) {
                task.abort();
                tracing::info!(port = k.host_port, ip = %k.host_ip, protocol = %k.protocol, "relais de port fermé");
            }
        }
        for (k, b) in wanted {
            if self.active.contains_key(&k) {
                continue;
            }
            let binding = b.clone();
            let task = if binding.protocol == "udp" {
                tokio::spawn(listen_udp(binding.clone(), vm, self.sleeper.clone()))
            } else {
                tokio::spawn(listen(binding.clone(), vm, self.sleeper.clone()))
            };
            self.active.insert(k, (binding, task));
        }
    }

    pub fn clear(&mut self) {
        for (_, (_, task)) in self.active.drain() {
            task.abort();
        }
    }

    pub fn len(&self) -> usize {
        self.active.len()
    }

    pub fn is_empty(&self) -> bool {
        self.active.is_empty()
    }
}

fn listen_addr(b: &PortBinding) -> Option<SocketAddr> {
    let ip: IpAddr = match b.host_ip.as_str() {
        "" | "0.0.0.0" => IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
        "::" => IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED),
        other => other.parse().ok()?,
    };
    Some(SocketAddr::new(ip, b.host_port))
}

async fn listen(binding: PortBinding, vm: GUID, sleeper: std::sync::Arc<crate::sleep::Sleeper>) {
    let Some(addr) = listen_addr(&binding) else {
        tracing::warn!(?binding, "adresse d'écoute invalide");
        return;
    };
    // Au redémarrage d'un conteneur, l'ancien relais du même port vient d'être annulé et son
    // socket n'est pas toujours déjà libéré : on laisse quelques secondes avant de renoncer.
    let mut listener = None;
    for attempt in 0..15u32 {
        match TcpListener::bind(addr).await {
            Ok(l) => {
                listener = Some(l);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && attempt < 14 => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(e) => {
                tracing::warn!(%addr, "port publié indisponible sur l'hôte : {e}");
                return;
            }
        }
    }
    let Some(listener) = listener else {
        return;
    };
    tracing::info!(%addr, target = %format!("{}:{}", binding.container_ip, binding.container_port), "relais de port ouvert");
    loop {
        let (client, peer) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                tracing::debug!("accept {addr} : {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let b = binding.clone();
        let sleeper = sleeper.clone();
        tokio::spawn(async move {
            // Réveille le conteneur s'il dort ; la garde le maintient éveillé le temps de la connexion.
            let _guard = sleeper.on_connection_name(&b.container_name).await;
            if let Err(e) = relay_connection(client, &b, vm).await {
                tracing::debug!(%peer, "relais terminé : {e}");
            }
        });
    }
}

/// Ouvre une connexion vers l'agent pour cette liaison et attend son accusé.
async fn open_guest(b: &PortBinding, vm: GUID) -> std::io::Result<TcpStream> {
    let std_stream = tokio::task::spawn_blocking(move || {
        solon_hvsock::connect_with_retry(&vm, PORT_PORTS, Duration::from_secs(5))
    })
    .await
    .map_err(std::io::Error::other)??;
    std_stream.set_nonblocking(true)?;
    let mut guest = TcpStream::from_std(std_stream)?;
    let header = PortRelayHeader {
        container_ip: b.container_ip.clone(),
        container_port: b.container_port,
        protocol: b.protocol.clone(),
    };
    let mut line = serde_json::to_string(&header).unwrap();
    line.push('\n');
    guest.write_all(line.as_bytes()).await?;
    let mut reader = BufReader::new(guest);
    let mut ack = String::new();
    reader.read_line(&mut ack).await?;
    let ack: PortRelayAck = serde_json::from_str(ack.trim())
        .map_err(|e| std::io::Error::other(format!("accusé illisible : {e}")))?;
    if !ack.ok {
        return Err(std::io::Error::other(
            ack.error.unwrap_or_else(|| "refusé par l'agent".into()),
        ));
    }
    // Le BufReader n'a rien lu au-delà de l'accusé : l'agent attend nos octets avant d'en envoyer.
    Ok(reader.into_inner())
}

async fn relay_connection(mut client: TcpStream, b: &PortBinding, vm: GUID) -> std::io::Result<()> {
    let _ = client.set_nodelay(true);
    let mut guest = open_guest(b, vm).await?;
    tokio::io::copy_bidirectional(&mut client, &mut guest).await?;
    Ok(())
}

type UdpSessions =
    std::sync::Arc<std::sync::Mutex<HashMap<SocketAddr, tokio::sync::mpsc::Sender<Vec<u8>>>>>;

/// Écoute un port UDP publié et répartit les datagrammes par client distant.
async fn listen_udp(
    binding: PortBinding,
    vm: GUID,
    sleeper: std::sync::Arc<crate::sleep::Sleeper>,
) {
    let Some(addr) = listen_addr(&binding) else {
        tracing::warn!(?binding, "adresse d'écoute invalide");
        return;
    };
    let mut socket = None;
    for attempt in 0..15u32 {
        match UdpSocket::bind(addr).await {
            Ok(s) => {
                socket = Some(s);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && attempt < 14 => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(e) => {
                tracing::warn!(%addr, "port UDP publié indisponible sur l'hôte : {e}");
                return;
            }
        }
    }
    let Some(socket) = socket else {
        return;
    };
    let socket = std::sync::Arc::new(socket);
    tracing::info!(%addr, target = %format!("{}:{}", binding.container_ip, binding.container_port), "relais de port UDP ouvert");
    let sessions: UdpSessions = Default::default();
    let mut buf = vec![0u8; 65_535];
    loop {
        let (n, peer) = match socket.recv_from(&mut buf).await {
            Ok(x) => x,
            // Sous Windows, un « port injoignable » reçu pour un envoi précédent remonte ici
            // (WSAECONNRESET) : ce n'est pas une panne du socket.
            Err(_) => continue,
        };
        let datagram = buf[..n].to_vec();
        let existing = sessions.lock().unwrap().get(&peer).cloned();
        let tx = match existing {
            Some(tx) => tx,
            None => {
                if sessions.lock().unwrap().len() >= UDP_MAX_SESSIONS {
                    continue;
                }
                let (tx, rx) = tokio::sync::mpsc::channel(UDP_QUEUE);
                sessions.lock().unwrap().insert(peer, tx.clone());
                let (b, socket, sessions, sleeper) = (
                    binding.clone(),
                    socket.clone(),
                    sessions.clone(),
                    sleeper.clone(),
                );
                tokio::spawn(async move {
                    // Réveille le conteneur s'il dort ; la garde le tient éveillé le temps de la session.
                    let _guard = sleeper.on_connection_name(&b.container_name).await;
                    if let Err(e) = udp_session(&b, vm, &socket, peer, rx).await {
                        tracing::debug!(%peer, "session UDP terminée : {e}");
                    }
                    sessions.lock().unwrap().remove(&peer);
                });
                tx
            }
        };
        // File pleine : le datagramme est perdu, ce qu'UDP autorise.
        let _ = tx.try_send(datagram);
    }
}

/// Une session UDP : les datagrammes du client `peer` vont à l'agent, ceux du conteneur reviennent
/// au client par le socket d'écoute (même port source que celui qu'il a visé).
async fn udp_session(
    b: &PortBinding,
    vm: GUID,
    socket: &std::sync::Arc<UdpSocket>,
    peer: SocketAddr,
    mut rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
) -> std::io::Result<()> {
    let guest = open_guest(b, vm).await?;
    let (mut from_guest, mut to_guest) = guest.into_split();
    let last = std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
    // Conteneur → client, dans sa propre tâche : la lecture d'une trame (longueur puis contenu) ne
    // doit pas être interrompue à mi-chemin par l'arrivée d'un datagramme dans l'autre sens.
    let replies = {
        let socket = socket.clone();
        let last = last.clone();
        tokio::spawn(async move {
            let mut len = [0u8; 2];
            let mut reply = vec![0u8; 65_535];
            loop {
                if from_guest.read_exact(&mut len).await.is_err() {
                    return;
                }
                let n = u16::from_be_bytes(len) as usize;
                if from_guest.read_exact(&mut reply[..n]).await.is_err() {
                    return;
                }
                let _ = socket.send_to(&reply[..n], peer).await;
                *last.lock().unwrap() = std::time::Instant::now();
            }
        })
    };
    let result = async {
        loop {
            match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                Ok(Some(datagram)) => {
                    let Ok(n) = u16::try_from(datagram.len()) else {
                        continue;
                    };
                    let mut frame = Vec::with_capacity(datagram.len() + 2);
                    frame.extend_from_slice(&n.to_be_bytes());
                    frame.extend_from_slice(&datagram);
                    to_guest.write_all(&frame).await?;
                    *last.lock().unwrap() = std::time::Instant::now();
                }
                Ok(None) => return Ok(()),
                Err(_) => {
                    if replies.is_finished() || last.lock().unwrap().elapsed() >= UDP_IDLE {
                        return Ok(());
                    }
                }
            }
        }
    }
    .await;
    replies.abort();
    result
}
