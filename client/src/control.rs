//! Fase C1. Kanal kontrol ENet dari sisi client.
//!
//! Rujukan: `moonlight-common-c/src/ControlStream.c`. Setelah tersambung (membawa `X-SS-Connect-Data`), client
//! mengirim permintaan IDR lalu START_B, kemudian ping tiap 100 ms. Semua pesan terenkripsi bila host menyalakan
//! enkripsi kontrol (selalu, untuk host CGI).

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cgi_stream_common::path_socket::{Demux, PathHandle, PathSocket};
use cgi_stream_common::secure::{open, seal};
use cgi_stream_proto::control::{packet_type, Origin};
use cgi_stream_proto::p2p::normalize_addr;
use rusty_enet as enet;

/// Moonlight membuka 0x30 kanal ENet (`CTRL_CHANNEL_COUNT`).
const CHANNELS: usize = 0x30;
const CHANNEL_GENERIC: u8 = 0;
const CHANNEL_URGENT: u8 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlEvent {
    /// Host mengakhiri sesi dengan kode ini (`0x80030023` = ditutup host).
    Terminated(u32),
    Disconnected,
    /// Getar gamepad `pad`: motor frekuensi rendah dan tinggi, 0..=65535.
    Rumble { pad: u16, low: u16, high: u16 },
    /// Pesan sah lain dari host (HDR, LED, ...): tipenya saja.
    Message(u16),
}

/// Bahan untuk kanal kontrol yang bisa berpindah jalur relay <-> langsung (P2P tahap 2; hanya bila p2p disepakati dan host
/// menawarkan kandidat kontrol). Dibuat oleh `p2p::Runtime::enable_control`.
pub struct ControlAttach {
    /// Soket UDP kontrol dual-stack (port lokalnya sudah diumumkan di ANNOUNCE).
    pub udp: UdpSocket,
    /// Penyaring paket p2p (PROBE/ACK/PING kontrol) yang dipasang di `PathSocket`.
    pub demux: Demux,
    /// Uji (`--test-p2p-drop-direct`): bila menyala, datagram ENet yang datang lewat alamat langsung dibuang.
    pub gate: Arc<AtomicBool>,
}

/// `PathSocket` + pintu uji pembuang datagram dari alamat langsung.
struct GatedPath {
    inner: PathSocket,
    gate: Arc<AtomicBool>,
}

/// Soket ENet: biasa (cara lama, persis seperti sebelum p2p) atau yang bisa berpindah jalur.
enum Wire {
    Plain(UdpSocket),
    Path(GatedPath),
}

impl enet::Socket for Wire {
    type Address = SocketAddr;
    type Error = io::Error;

    fn init(&mut self, options: enet::SocketOptions) -> io::Result<()> {
        match self {
            Wire::Plain(socket) => enet::Socket::init(socket, options),
            Wire::Path(path) => enet::Socket::init(&mut path.inner, options),
        }
    }

    fn send(&mut self, address: SocketAddr, buffer: &[u8]) -> io::Result<usize> {
        match self {
            Wire::Plain(socket) => enet::Socket::send(socket, address, buffer),
            Wire::Path(path) => enet::Socket::send(&mut path.inner, address, buffer),
        }
    }

    fn receive(&mut self, buffer: &mut [u8; enet::MTU_MAX]) -> io::Result<Option<(SocketAddr, enet::PacketReceived)>> {
        match self {
            Wire::Plain(socket) => enet::Socket::receive(socket, buffer),
            Wire::Path(path) => {
                let handle = path.inner.handle();
                loop {
                    let gated = path.gate.load(Ordering::Relaxed);
                    let before = if gated { handle.stats().recv_direct } else { 0 };
                    let received = enet::Socket::receive(&mut path.inner, buffer)?;
                    // Uji: yang tiba lewat alamat langsung dibuang (PathSocket menyajikannya seperti dari relay, jadi dikenali
                    // dari penghitungnya).
                    if received.is_some() && gated && handle.stats().recv_direct > before {
                        continue;
                    }
                    return Ok(received);
                }
            }
        }
    }
}

pub struct ControlLink {
    enet: enet::Host<Wire>,
    peer: enet::PeerID,
    key: [u8; 16],
    seq: u32,
    path: Option<PathHandle>,
}

impl ControlLink {
    /// Sambung ke kanal kontrol dan kirim pembuka (IDR + START_B).
    pub fn connect(address: SocketAddr, connect_data: u32, key: [u8; 16], timeout: Duration) -> Result<ControlLink, String> {
        ControlLink::connect_with(address, connect_data, key, timeout, None)
    }

    /// Seperti `connect`. Dengan `attach`, ENet berjalan di atas `PathSocket`: ENet menyambung SATU kali ke `address` (alamat
    /// relay) dan tidak pernah tahu bila datagramnya berpindah ke alamat langsung (lihat `cgi_stream_common::path_socket`).
    pub fn connect_with(address: SocketAddr, connect_data: u32, key: [u8; 16], timeout: Duration, attach: Option<ControlAttach>) -> Result<ControlLink, String> {
        let (wire, path, address) = match attach {
            None => {
                let bind = if address.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
                (Wire::Plain(UdpSocket::bind(bind).map_err(|e| format!("soket kontrol: {e}"))?), None, address)
            }
            Some(attach) => {
                let address = normalize_addr(address);
                let (socket, handle) = PathSocket::new(attach.udp, Some(address), Some(attach.demux)).map_err(|e| format!("soket kontrol: {e}"))?;
                (Wire::Path(GatedPath { inner: socket, gate: attach.gate }), Some(handle), address)
            }
        };
        let mut enet = enet::Host::new(wire, enet::HostSettings { peer_limit: 1, ..Default::default() }).map_err(|_| "ENet gagal dimulai".to_string())?;
        let peer = enet.connect(address, CHANNELS, connect_data).map_err(|_| "ENet tidak bisa menyambung".to_string())?.id();
        let deadline = Instant::now() + timeout;
        loop {
            match enet.service() {
                Ok(Some(event)) => match event.no_ref() {
                    enet::EventNoRef::Connect { .. } => break,
                    enet::EventNoRef::Disconnect { .. } => return Err("host menolak kanal kontrol".into()),
                    enet::EventNoRef::Receive { .. } => {}
                },
                Ok(None) | Err(_) => std::thread::sleep(Duration::from_millis(2)),
            }
            if Instant::now() >= deadline {
                return Err(format!("kanal kontrol {address} tidak tersambung dalam {} detik", timeout.as_secs()));
            }
        }
        let mut link = ControlLink { enet, peer, key, seq: 0, path };
        link.send(packet_type::REQUEST_IDR_FRAME, &[0, 0], CHANNEL_GENERIC, true);
        link.send(packet_type::START_B, &[0], CHANNEL_GENERIC, true);
        Ok(link)
    }

    /// Pegangan jalur kontrol (hanya bila disambung dengan `attach`).
    pub fn path_handle(&self) -> Option<PathHandle> {
        self.path.clone()
    }

    /// Ping tingkat ENet (diakui host): selama kontrol lewat jalur langsung, ACK-nya bukti bahwa jalur itu hidup dua arah
    /// (ping 100 ms kita tidak diakui, jadi tanpa ini host yang diam tidak pernah menjawab).
    pub fn keepalive(&mut self) {
        self.enet.peer_mut(self.peer).ping();
    }

    fn send(&mut self, kind: u16, payload: &[u8], channel: u8, reliable: bool) {
        let message = seal(&self.key, self.seq, Origin::Client, kind, payload);
        self.seq = self.seq.wrapping_add(1);
        let packet = if reliable { enet::Packet::reliable(message.as_slice()) } else { enet::Packet::unreliable(message.as_slice()) };
        let _ = self.enet.peer_mut(self.peer).send(channel, &packet);
    }

    /// Ping berkala (`0x0200`, payload `[panjang 4][stempel 0]` little-endian), tiap 100 ms seperti Moonlight.
    pub fn ping(&mut self) {
        self.send(packet_type::PERIODIC_PING, &[4, 0, 0, 0, 0, 0, 0, 0], CHANNEL_GENERIC, false);
    }

    /// Minta frame IDR (setelah paket video hilang tak terpulihkan).
    pub fn request_idr(&mut self) {
        self.send(packet_type::REQUEST_IDR_FRAME, &[0, 0], CHANNEL_URGENT, true);
    }

    /// Minta host berhenti merujuk frame `first..=last` (`SS_RFI_REQUEST`: dua indeks 64 bit little-endian + 8 byte nol,
    /// sama dengan Moonlight; host CGI dan Sunshine membaca dua angka pertama).
    pub fn invalidate_reference_frames(&mut self, first: u32, last: u32) {
        let mut payload = [0u8; 24];
        payload[..8].copy_from_slice(&u64::from(first).to_le_bytes());
        payload[8..16].copy_from_slice(&u64::from(last).to_le_bytes());
        self.send(packet_type::INVALIDATE_REF_FRAMES, &payload, CHANNEL_URGENT, true);
    }

    /// Paket input (`INPUT_DATA`) di kanal ENet jenisnya, terkirim pasti dan berurutan seperti Moonlight.
    pub fn send_input(&mut self, channel: u8, packet: &[u8]) {
        self.send(packet_type::INPUT_DATA, packet, channel, true);
    }

    /// Satu paket suara mikrofon (ekstensi CGI, `proto::mic`): kanal sendiri, tidak dijamin sampai. Hanya dipanggil
    /// untuk host yang menawarkan mikrofon.
    pub fn send_mic(&mut self, sequence: u16, opus: &[u8]) {
        let payload = cgi_stream_proto::mic::encode(sequence, opus);
        self.send(cgi_stream_proto::mic::PACKET_TYPE, &payload, cgi_stream_proto::mic::ENET_CHANNEL, false);
    }

    /// Waktu pulang-pergi ENet ke host dan variasinya (milidetik), seperti statistik Moonlight.
    pub fn round_trip(&mut self) -> (u32, u32) {
        let peer = self.enet.peer_mut(self.peer);
        (peer.round_trip_time().as_millis() as u32, peer.round_trip_time_variance().as_millis() as u32)
    }

    /// Kerjakan ENet sampai `budget` habis; kembalikan kejadian dari host.
    pub fn pump(&mut self, budget: Duration) -> Vec<ControlEvent> {
        let deadline = Instant::now() + budget;
        let mut events = Vec::new();
        loop {
            match self.enet.service() {
                Ok(Some(event)) => match event.no_ref() {
                    enet::EventNoRef::Disconnect { .. } => events.push(ControlEvent::Disconnected),
                    enet::EventNoRef::Receive { packet, .. } => match open(&self.key, Origin::Host, packet.data()) {
                        Ok((packet_type::TERMINATION, payload)) => {
                            // Kode terminasi big-endian; payload pendek (host lama) dianggap "ditutup host".
                            let code = payload.get(..4).map(|b| u32::from_be_bytes(b.try_into().unwrap())).unwrap_or(0x8003_0023);
                            events.push(ControlEvent::Terminated(code));
                        }
                        Ok((packet_type::RUMBLE_DATA, payload)) => match cgi_stream_proto::control::parse_rumble(&payload) {
                            Some((pad, low, high)) => events.push(ControlEvent::Rumble { pad, low, high }),
                            None => events.push(ControlEvent::Message(packet_type::RUMBLE_DATA)),
                        },
                        Ok((kind, _)) => events.push(ControlEvent::Message(kind)),
                        Err(_) => {}
                    },
                    enet::EventNoRef::Connect { .. } => {}
                },
                Ok(None) | Err(_) => {
                    if Instant::now() >= deadline {
                        return events;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }

    /// Putus dengan sopan (host melihat client pergi, bukan waktu habis).
    pub fn close(mut self) {
        self.enet.peer_mut(self.peer).disconnect(0);
        let _ = self.pump(Duration::from_millis(200));
    }
}
