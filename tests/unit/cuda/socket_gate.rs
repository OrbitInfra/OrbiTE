use std::io::{Read, Write, copy};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc;

// Hold bytes on a real control connection without stopping the source owner.
// Releasing this gate, rather than requester terminal, permits source EOF cleanup.
pub(super) struct SocketGate {
    pub(super) endpoint: SocketAddr,
    pub(super) reached: mpsc::Receiver<()>,
    pub(super) closed: mpsc::Receiver<()>,
    release: Option<mpsc::Sender<bool>>,
    relay: Option<std::thread::JoinHandle<()>>,
}

pub(super) enum Boundary {
    Pin(usize),
}

impl SocketGate {
    pub(super) fn new(target: SocketAddr, boundary: Boundary) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = listener.local_addr().unwrap();
        let (entered, reached) = mpsc::channel();
        let (gone, closed) = mpsc::channel();
        let (release, resumed) = mpsc::channel();
        let relay = std::thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            let mut server = TcpStream::connect(target).unwrap();
            client.set_nodelay(true).unwrap();
            server.set_nodelay(true).unwrap();
            server
                .set_read_timeout(Some(crate::test_support::EVENTUAL_PROGRESS))
                .unwrap();
            let mut input = client.try_clone().unwrap();
            let mut output = server.try_clone().unwrap();
            let (release_eof, may_close) = mpsc::sync_channel(1);
            let upstream = std::thread::spawn(move || {
                let _ = copy(&mut input, &mut output);
                let _ = gone.send(());
                // Preserve the held boundary until release. Once released, a
                // requester FIN must reach the source without a handler timeout.
                if may_close.recv().is_ok() {
                    let _ = output.shutdown(Shutdown::Write);
                }
            });
            match boundary {
                Boundary::Pin(prefix) => {
                    let mut response = [0; 54];
                    server.read_exact(&mut response).unwrap();
                    client.write_all(&response[..prefix]).unwrap();
                }
            }
            entered.send(()).unwrap();
            let forward = resumed.recv() == Ok(true);
            let _ = release_eof.send(());
            if forward {
                let _ = copy(&mut server, &mut client);
            }
            let _ = client.shutdown(Shutdown::Both);
            let _ = server.shutdown(Shutdown::Both);
            upstream.join().unwrap();
        });
        Self {
            endpoint,
            reached,
            closed,
            release: Some(release),
            relay: Some(relay),
        }
    }
}

impl Drop for SocketGate {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(false);
        }
        if let Some(relay) = self.relay.take() {
            let _ = relay.join();
        }
    }
}
