//! Relais des ports publiés (vsock 5002) : l'hôte ouvre une connexion par flux TCP entrant, envoie
//! un en-tête (adresse et port du conteneur), l'agent se connecte au conteneur et acquitte, puis
//! les octets circulent dans les deux sens.
//!
//! En UDP, l'hôte ouvre une connexion par client distant (adresse et port d'origine). Chaque
//! datagramme y voyage précédé de sa longueur sur deux octets. L'agent tient un socket UDP par
//! connexion : le conteneur voit ainsi un port source par client et ses réponses reviennent au bon.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::os::fd::IntoRawFd;
use std::sync::Arc;
use std::time::Duration;

use solon_core::protocol::{PORT_PORTS, PortRelayAck, PortRelayHeader};

use crate::forward::pump_fds;
use crate::system::{State, log};
use crate::vsock;

pub fn serve(_state: Arc<State>) {
    let listen_fd = match vsock::listen(PORT_PORTS) {
        Ok(fd) => fd,
        Err(e) => {
            log(&format!("relais de ports : {e}"));
            return;
        }
    };
    log(&format!("relais de ports à l'écoute (vsock {PORT_PORTS})"));
    loop {
        match vsock::accept(listen_fd) {
            Ok(client) => {
                std::thread::spawn(move || handle(client));
            }
            Err(e) => {
                log(&format!("accept relais de ports : {e}"));
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn handle(client: std::fs::File) {
    let mut writer = match client.try_clone() {
        Ok(w) => w,
        Err(_) => return,
    };
    let mut reader = BufReader::new(client);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let header: PortRelayHeader = match serde_json::from_str(line.trim()) {
        Ok(h) => h,
        Err(e) => {
            let _ = writeln!(
                writer,
                "{}",
                serde_json::to_string(&PortRelayAck {
                    ok: false,
                    error: Some(format!("en-tête illisible : {e}"))
                })
                .unwrap()
            );
            return;
        }
    };
    let addr: SocketAddr =
        match format!("{}:{}", header.container_ip, header.container_port).parse() {
            Ok(a) => a,
            Err(e) => {
                let _ = writeln!(
                    writer,
                    "{}",
                    serde_json::to_string(&PortRelayAck {
                        ok: false,
                        error: Some(e.to_string())
                    })
                    .unwrap()
                );
                return;
            }
        };
    if header.protocol == "udp" {
        return handle_udp(reader, writer, addr);
    }
    let target = match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
        Ok(t) => t,
        Err(e) => {
            let _ = writeln!(
                writer,
                "{}",
                serde_json::to_string(&PortRelayAck {
                    ok: false,
                    error: Some(format!("connexion au conteneur {addr} : {e}"))
                })
                .unwrap()
            );
            return;
        }
    };
    let _ = target.set_nodelay(true);
    if writeln!(
        writer,
        "{}",
        serde_json::to_string(&PortRelayAck {
            ok: true,
            error: None
        })
        .unwrap()
    )
    .is_err()
    {
        return;
    }
    // Les octets déjà lus par le BufReader après l'en-tête (rares : le client attend l'accusé)
    // sont transmis avant de passer en copie brute.
    let buffered = reader.buffer().to_vec();
    let client = reader.into_inner();
    let mut target = target;
    if !buffered.is_empty() && target.write_all(&buffered).is_err() {
        return;
    }
    drop(writer);
    pump_fds(client.into_raw_fd(), target.into_raw_fd());
}

/// Relais UDP d'un client distant vers `addr`, jusqu'à ce que l'hôte ferme la connexion (client
/// silencieux depuis trop longtemps, ou port dépublié).
fn handle_udp(mut reader: BufReader<std::fs::File>, mut writer: std::fs::File, addr: SocketAddr) {
    let bind = if addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = match UdpSocket::bind(bind).and_then(|s| s.connect(addr).map(|()| s)) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            let _ = writeln!(
                writer,
                "{}",
                serde_json::to_string(&PortRelayAck {
                    ok: false,
                    error: Some(format!("socket UDP vers {addr} : {e}"))
                })
                .unwrap()
            );
            return;
        }
    };
    if writeln!(
        writer,
        "{}",
        serde_json::to_string(&PortRelayAck {
            ok: true,
            error: None
        })
        .unwrap()
    )
    .is_err()
    {
        return;
    }
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Conteneur → hôte. Le délai de lecture sert seulement à voir passer `done`.
    {
        let socket = socket.clone();
        let done = done.clone();
        std::thread::spawn(move || {
            use std::sync::atomic::Ordering;
            let _ = socket.set_read_timeout(Some(Duration::from_secs(1)));
            let mut buf = vec![0u8; 65_535 + 2];
            while !done.load(Ordering::Relaxed) {
                match socket.recv(&mut buf[2..]) {
                    Ok(n) => {
                        buf[..2].copy_from_slice(&(n as u16).to_be_bytes());
                        if writer.write_all(&buf[..n + 2]).is_err() {
                            break;
                        }
                    }
                    // Délai écoulé, ou « port injoignable » renvoyé par le conteneur pour un envoi
                    // précédent : le relais continue, c'est au client de s'en apercevoir.
                    Err(_) => continue,
                }
            }
            done.store(true, Ordering::Relaxed);
        });
    }
    // Hôte → conteneur.
    let mut len = [0u8; 2];
    let mut datagram = vec![0u8; 65_535];
    while !done.load(std::sync::atomic::Ordering::Relaxed) {
        if reader.read_exact(&mut len).is_err() {
            break;
        }
        let n = u16::from_be_bytes(len) as usize;
        if reader.read_exact(&mut datagram[..n]).is_err() {
            break;
        }
        let _ = socket.send(&datagram[..n]);
    }
    done.store(true, std::sync::atomic::Ordering::Relaxed);
}
