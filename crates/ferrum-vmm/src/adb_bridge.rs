use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// Host-side TCP listener on `127.0.0.1:5555` that accepts `adb connect` clients
/// and exchanges byte streams with the guest network/ADB channel.
pub struct AdbBridge {
    addr: SocketAddr,
    running: Arc<AtomicBool>,
    session_id: Arc<AtomicU64>,
    rx_from_adb: Arc<Mutex<Vec<u8>>>,
    tx_to_adb: Arc<Mutex<Vec<u8>>>,
}

impl AdbBridge {
    pub fn bind(port: u16) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let running = Arc::new(AtomicBool::new(true));
        let session_id = Arc::new(AtomicU64::new(0));
        let rx_from_adb = Arc::new(Mutex::new(Vec::new()));
        let tx_to_adb = Arc::new(Mutex::new(Vec::new()));

        let r_flag = running.clone();
        let sess = session_id.clone();
        let rx_buf = rx_from_adb.clone();
        let tx_buf = tx_to_adb.clone();

        thread::spawn(move || {
            let mut active: Option<TcpStream> = None;
            let mut tmp = vec![0u8; 65536];
            while r_flag.load(Ordering::Relaxed) {
                let mut did_work = false;
                if active.is_none() {
                    if let Ok((stream, _)) = listener.accept() {
                        let _ = stream.set_nonblocking(true);
                        let _ = stream.set_nodelay(true);
                        if let Ok(mut g) = rx_buf.lock() {
                            g.clear();
                        }
                        if let Ok(mut g) = tx_buf.lock() {
                            g.clear();
                        }
                        sess.fetch_add(1, Ordering::Relaxed);
                        active = Some(stream);
                        did_work = true;
                    }
                }
                if let Some(stream) = active.as_mut() {
                    loop {
                        let queued = rx_buf.lock().map(|g| g.len()).unwrap_or(0);
                        if queued >= 256 * 1024 {
                            break;
                        }
                        match stream.read(&mut tmp) {
                            Ok(0) => {
                                active = None;
                                break;
                            }
                            Ok(n) => {
                                did_work = true;
                                if let Ok(mut g) = rx_buf.lock() {
                                    g.extend_from_slice(&tmp[..n]);
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(_) => {
                                active = None;
                                break;
                            }
                        }
                    }
                }
                if let Some(stream) = active.as_mut() {
                    if let Ok(mut g) = tx_buf.lock() {
                        if !g.is_empty() {
                            did_work = true;
                            if stream.write_all(&g).is_ok() {
                                g.clear();
                            } else {
                                active = None;
                            }
                        }
                    }
                }
                thread::sleep(Duration::from_millis(if did_work { 1 } else { 10 }));
            }
        });

        Ok(Self {
            addr,
            running,
            session_id,
            rx_from_adb,
            tx_to_adb,
        })
    }

    pub fn session_id(&self) -> u64 {
        self.session_id.load(Ordering::Relaxed)
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn take_incoming(&self) -> Vec<u8> {
        self.rx_from_adb
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }

    pub fn send_outgoing(&self, data: &[u8]) {
        if let Ok(mut g) = self.tx_to_adb.lock() {
            g.extend_from_slice(data);
        }
    }
}

impl Drop for AdbBridge {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adb_bridge_forwards_bytes_over_localhost() {
        let bridge = AdbBridge::bind(0).unwrap();
        let mut client = TcpStream::connect(bridge.local_addr()).unwrap();
        client.write_all(b"CNXN").unwrap();

        let mut received = Vec::new();
        for _ in 0..30 {
            received.extend(bridge.take_incoming());
            if received == b"CNXN" {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(received, b"CNXN");

        bridge.send_outgoing(b"OKAY");
        let mut resp = [0u8; 4];
        client.read_exact(&mut resp).unwrap();
        assert_eq!(&resp, b"OKAY");
    }
}
