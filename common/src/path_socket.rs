//! `PathSocket`: soket UDP untuk kanal kontrol ENet yang bisa berpindah jalur (relay <-> langsung) TANPA ENet tahu.
//! EKSTENSI CGI (P2P IPv6 tahap 2). Tanpa thread sendiri; aman dipakai di thread ENet.
//!
//! # Masalah
//! `rusty_enet` mengunci alamat peer saat connect (peer hanya mau menerima datagram dari alamat itu dan selalu
//! mengirim ke sana). Kanal kontrol karenanya terkunci di jalur relay. Solusi: ENet melihat peer pada SATU "alamat
//! virtual" V; `PathSocket` menerjemahkan di dua arah.
//!
//! # Terjemahan
//! * `send(V, data)` -> tujuan NYATA: alamat langsung bila jalur langsung aktif, selain itu V (relay). Alamat selain V
//!   dikirim apa adanya.
//! * `receive` -> datagram dari V (relay) atau dari alamat langsung yang aktif disajikan ke ENet sebagai berasal dari V.
//! * Datagram dari alamat lain dibuang BILA V sudah diketahui (jadi alamat langsung yang tidak sah tidak pernah sampai
//!   ke ENet). Selama V belum diketahui (host sebelum ada peer) datagram diteruskan apa adanya.
//! * Alamat selalu dinormalisasi (`proto::p2p::normalize_addr`): peer IPv4 di soket dual-stack (`::ffff:a.b.c.d`)
//!   disajikan sebagai IPv4; saat kirim, IPv4 dipetakan lagi bila soket IPv6. Jadi ENet cukup memakai IPv4 biasa.
//! * Paket ENet yang sedang berjalan (reliable) dikirim ulang ENet ke tujuan nyata yang baru karena tujuan dipilih
//!   saat KIRIM. Tidak ada koneksi ENet baru, urutan pesan terenkripsi (penghitung seq) tidak tersentuh.
//! * Galat kirim ke alamat langsung ditelan (dihitung di `PathStats::direct_send_errors`; ENet mengirim ulang);
//!   `ConnectionReset` saat baca (ICMP di Windows) dilewati.
//!
//! # Demux paket p2p
//! Datagram sepanjang tepat `proto::p2p::PROBE_LEN` diberikan dulu ke hook `Demux(src, data) -> bool` (src sudah
//! dinormalisasi). `true` = paket p2p (PROBE/ACK/PING kontrol) sudah ditangani, TIDAK diteruskan ke ENet. Hook
//! biasanya memanggil `p2p::Receiver::classify(.., Socket::Control)` dan boleh memanggil `PathHandle` (kunci tidak
//! dipegang saat hook jalan). Datagram ENet asli tidak pernah sepanjang itu (header ENet + CRC + pesan terenkripsi
//! >= 25 byte; kalaupun hook salah kira, tag GCM harus sah, jadi praktis tidak mungkin).
//!
//! # API (siapa memanggil apa)
//! * `PathSocket::new(udp, virtual_addr, demux) -> io::Result<(PathSocket, PathHandle)>`: `PathSocket` diserahkan ke
//!   `rusty_enet::Host::new` (Host memilikinya; ambil lagi lewat `enet.socket()`), `PathHandle` (Clone, Send+Sync)
//!   dipegang thread lain/mesin jalur.
//!   - Client: `virtual_addr = Some(alamat relay:port kontrol)` yang di-`connect` ENet.
//!   - Host: `None`; setelah event Connect panggil `handle.set_virtual(Some(peer.address()))`, dan
//!     `set_virtual(None)` saat peer putus (supaya client baru dengan alamat relay lain bisa menyambung).
//! * `PathHandle::set_direct(addr, ttl)`: aktifkan jalur langsung ke `addr` selama `ttl` (panggil lagi = perpanjang;
//!   alamat sama tidak mengubah `direct_silence`). Host: tiap PING(Control) sah dengan ttl 1500 ms (jendela pasif,
//!   tidak bisa tersangkut). Client: ttl panjang + `clear_direct()` eksplisit saat kembali ke relay.
//! * `PathHandle::clear_direct()`: kembali ke relay seketika. `direct_addr()`: alamat langsung aktif (None = relay).
//! * `PathHandle::direct_silence()`: sejak kapan tidak ada datagram dari alamat langsung (terhitung dari
//!   `set_direct` pertama untuk alamat itu atau datagram terakhir, mana yang lebih baru; None bila relay). Client
//!   mundur ke relay bila > 1,2 dtk. Datagram yang ditangani hook dari alamat langsung juga dihitung.
//! * `PathHandle::stats()`: penghitung (kirim/terima per jalur, buang, galat).
//! * `PathSocket::udp()`: soket mentah (untuk `wait_readable` di host). `bind_dual_stack(addr)`: soket UDP IPv6
//!   dual-stack (`IPV6_V6ONLY=false`) untuk soket kontrol saat p2p aktif.

use std::io::{self, ErrorKind};
use std::net::{Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cgi_stream_proto::p2p::{normalize_addr, PROBE_LEN};
use rusty_enet::{PacketReceived, Socket, SocketOptions, MTU_MAX};

/// Hook demux: `(alamat sumber ternormalisasi, datagram sepanjang PROBE_LEN) -> true bila paket p2p dan sudah ditangani`.
pub type Demux = Box<dyn FnMut(SocketAddr, &[u8]) -> bool + Send>;

/// Batas datagram yang diproses per panggilan `receive` (hook/pembuangan tidak boleh membuat thread ENet kelaparan).
const MAX_PER_RECEIVE: usize = 256;

/// Penghitung jalur (untuk log/statistik).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PathStats {
    pub sent_relay: u64,
    pub sent_direct: u64,
    pub recv_relay: u64,
    pub recv_direct: u64,
    /// Datagram p2p yang ditangani hook.
    pub handled: u64,
    /// Datagram dari alamat tak sah yang dibuang.
    pub dropped: u64,
    pub direct_send_errors: u64,
}

struct Direct {
    addr: SocketAddr,
    expires: Instant,
    since: Instant,
    last_rx: Option<Instant>,
}

struct State {
    virtual_addr: Option<SocketAddr>,
    direct: Option<Direct>,
    stats: PathStats,
}

impl State {
    /// Alamat langsung bila masih aktif pada `now` (yang kedaluwarsa dibuang).
    fn active_direct(&mut self, now: Instant) -> Option<&mut Direct> {
        if self.direct.as_ref().is_some_and(|d| now >= d.expires) {
            self.direct = None;
        }
        self.direct.as_mut()
    }
}

/// Pegangan bersama untuk mengatur jalur dari thread lain.
#[derive(Clone)]
pub struct PathHandle(Arc<Mutex<State>>);

impl PathHandle {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_virtual(&self, addr: Option<SocketAddr>) {
        self.lock().virtual_addr = addr.map(normalize_addr);
    }

    pub fn virtual_addr(&self) -> Option<SocketAddr> {
        self.lock().virtual_addr
    }

    /// Aktifkan (atau perpanjang) jalur langsung ke `addr` selama `ttl`.
    pub fn set_direct(&self, addr: SocketAddr, ttl: Duration) {
        let addr = normalize_addr(addr);
        let now = Instant::now();
        let mut state = self.lock();
        let expires = now + ttl;
        match state.active_direct(now) {
            Some(d) if d.addr == addr => d.expires = expires,
            _ => state.direct = Some(Direct { addr, expires, since: now, last_rx: None }),
        }
    }

    pub fn clear_direct(&self) {
        self.lock().direct = None;
    }

    /// Alamat langsung yang sedang aktif (None = relay).
    pub fn direct_addr(&self) -> Option<SocketAddr> {
        self.lock().active_direct(Instant::now()).map(|d| d.addr)
    }

    /// Lama tanpa datagram dari alamat langsung (None bila jalur relay).
    pub fn direct_silence(&self) -> Option<Duration> {
        let now = Instant::now();
        self.lock().active_direct(now).map(|d| now.saturating_duration_since(d.last_rx.unwrap_or(d.since)))
    }

    pub fn stats(&self) -> PathStats {
        self.lock().stats
    }
}

/// Soket untuk `rusty_enet::Host`; lihat dokumentasi modul.
pub struct PathSocket {
    udp: UdpSocket,
    v6: bool,
    state: PathHandle,
    demux: Option<Demux>,
}

impl PathSocket {
    pub fn new(udp: UdpSocket, virtual_addr: Option<SocketAddr>, demux: Option<Demux>) -> io::Result<(PathSocket, PathHandle)> {
        let v6 = udp.local_addr()?.is_ipv6();
        let handle = PathHandle(Arc::new(Mutex::new(State { virtual_addr: virtual_addr.map(normalize_addr), direct: None, stats: PathStats::default() })));
        Ok((PathSocket { udp, v6, state: handle.clone(), demux }, handle))
    }

    pub fn udp(&self) -> &UdpSocket {
        &self.udp
    }

    pub fn handle(&self) -> PathHandle {
        self.state.clone()
    }

    /// Alamat untuk kawat: IPv4 dipetakan ke `::ffff:a.b.c.d` bila soketnya IPv6.
    fn wire(&self, addr: SocketAddr) -> SocketAddr {
        match addr {
            SocketAddr::V4(v4) if self.v6 => SocketAddr::new(v4.ip().to_ipv6_mapped().into(), v4.port()),
            other => other,
        }
    }
}

/// Soket UDP IPv6 dual-stack (`IPV6_V6ONLY=false`) pada `[::]:port` (0 = bebas), nonblocking diatur ENet saat `init`.
pub fn bind_dual_stack(port: u16) -> io::Result<UdpSocket> {
    let socket = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
    socket.set_only_v6(false)?;
    socket.bind(&SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port).into())?;
    Ok(socket.into())
}

impl Socket for PathSocket {
    type Address = SocketAddr;
    type Error = io::Error;

    fn init(&mut self, _options: SocketOptions) -> io::Result<()> {
        self.udp.set_nonblocking(true)?;
        let _ = self.udp.set_broadcast(true);
        Ok(())
    }

    fn send(&mut self, address: SocketAddr, buffer: &[u8]) -> io::Result<usize> {
        let address = normalize_addr(address);
        let (target, direct) = {
            let mut state = self.state.lock();
            let is_virtual = state.virtual_addr == Some(address);
            match state.active_direct(Instant::now()).map(|d| d.addr) {
                Some(direct) if is_virtual => (direct, true),
                _ => (address, false),
            }
        };
        let result = self.udp.send_to(buffer, self.wire(target));
        let mut state = self.state.lock();
        match result {
            Ok(n) => {
                if direct {
                    state.stats.sent_direct += 1;
                } else {
                    state.stats.sent_relay += 1;
                }
                Ok(n)
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(0),
            Err(_) if direct => {
                state.stats.direct_send_errors += 1;
                Ok(buffer.len())
            }
            Err(e) => Err(e),
        }
    }

    fn receive(&mut self, buffer: &mut [u8; MTU_MAX]) -> io::Result<Option<(SocketAddr, PacketReceived)>> {
        for _ in 0..MAX_PER_RECEIVE {
            let (len, source) = match self.udp.recv_from(buffer) {
                Ok(r) => r,
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(None),
                Err(e) if matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted) => continue,
                Err(e) => return Err(e),
            };
            let source = normalize_addr(source);
            let from_direct = self.state.lock().active_direct(Instant::now()).is_some_and(|d| d.addr == source);
            if len == PROBE_LEN {
                if let Some(demux) = self.demux.as_mut() {
                    if demux(source, &buffer[..len]) {
                        let mut state = self.state.lock();
                        state.stats.handled += 1;
                        if from_direct {
                            let now = Instant::now();
                            if let Some(d) = state.active_direct(now) {
                                d.last_rx = Some(now);
                            }
                        }
                        continue;
                    }
                }
            }
            let mut state = self.state.lock();
            let now = Instant::now();
            let virtual_addr = state.virtual_addr;
            if from_direct {
                if let Some(d) = state.active_direct(now) {
                    d.last_rx = Some(now);
                }
                state.stats.recv_direct += 1;
                return Ok(Some((virtual_addr.unwrap_or(source), PacketReceived::Complete(len))));
            }
            if virtual_addr.map_or(true, |v| v == source) {
                state.stats.recv_relay += 1;
                return Ok(Some((source, PacketReceived::Complete(len))));
            }
            state.stats.dropped += 1;
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cgi_stream_proto::p2p::{Direction, Kind, P2pKey, Receiver, Sender, Socket as P2pSocket};
    use rusty_enet as enet;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;
    use std::thread;

    const COUNT: u32 = 1200;

    fn v4(port: u16) -> SocketAddr {
        SocketAddr::new("127.0.0.1".parse().unwrap(), port)
    }

    fn v6(port: u16) -> SocketAddr {
        SocketAddr::new("::1".parse().unwrap(), port)
    }

    fn port_of(socket: &UdpSocket) -> u16 {
        socket.local_addr().unwrap().port()
    }

    #[derive(Default)]
    struct Server {
        received: StdMutex<Vec<u32>>,
        disconnects: AtomicUsize,
        connects: AtomicUsize,
        stop: AtomicBool,
    }

    fn run_server(socket: PathSocket, handle: PathHandle, shared: Arc<Server>) {
        let mut host = enet::Host::new(socket, enet::HostSettings { peer_limit: 2, channel_limit: 2, ..Default::default() }).unwrap();
        while !shared.stop.load(Ordering::Relaxed) {
            while let Ok(Some(event)) = host.service() {
                match event.no_ref() {
                    enet::EventNoRef::Connect { peer, .. } => {
                        shared.connects.fetch_add(1, Ordering::SeqCst);
                        handle.set_virtual(host.peer_mut(peer).address());
                    }
                    enet::EventNoRef::Disconnect { .. } => {
                        shared.disconnects.fetch_add(1, Ordering::SeqCst);
                    }
                    enet::EventNoRef::Receive { packet, .. } => {
                        let bytes: [u8; 4] = packet.data()[..4].try_into().unwrap();
                        shared.received.lock().unwrap().push(u32::from_le_bytes(bytes));
                    }
                }
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Bukti inti: aliran reliable berurutan terus mengalir selagi jalur dua sisi berpindah relay (IPv4) <-> langsung
    /// (IPv6) berkali-kali; ENet tidak sadar, tidak ada putus/sambung ulang, tidak ada paket hilang/ganda.
    #[test]
    fn reliable_stream_survives_path_switches_in_both_directions() {
        let server_udp = bind_dual_stack(0).unwrap();
        let client_udp = bind_dual_stack(0).unwrap();
        let (sp, cp) = (port_of(&server_udp), port_of(&client_udp));
        let (server_socket, server_path) = PathSocket::new(server_udp, None, None).unwrap();
        let (client_socket, client_path) = PathSocket::new(client_udp, Some(v4(sp)), None).unwrap();

        let shared = Arc::new(Server::default());
        let server_thread = {
            let (shared, path) = (shared.clone(), server_path.clone());
            thread::spawn(move || run_server(server_socket, path, shared))
        };

        let mut client = enet::Host::new(client_socket, enet::HostSettings { peer_limit: 1, channel_limit: 2, ..Default::default() }).unwrap();
        let peer = client.connect(v4(sp), 2, 7).unwrap().id();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(Some(event)) = client.service() {
                if matches!(event.no_ref(), enet::EventNoRef::Connect { .. }) {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "tidak tersambung lewat relay");
            thread::sleep(Duration::from_millis(1));
        }

        let mut disconnected = false;
        let mut sent = 0u32;
        let started = Instant::now();
        let mut last_tick = Instant::now();
        let mut phase = 0u32;
        while sent < COUNT || shared.received.lock().unwrap().len() < COUNT as usize {
            assert!(started.elapsed() < Duration::from_secs(20), "macet: terkirim {sent}, tiba {}", shared.received.lock().unwrap().len());
            // ganti jalur tiap 300 ms: relay -> langsung -> relay ... (dua sisi serentak, ttl panjang)
            if started.elapsed() > Duration::from_millis(300 * u64::from(phase + 1)) {
                phase += 1;
                if phase % 2 == 1 {
                    client_path.set_direct(v6(sp), Duration::from_secs(60));
                    server_path.set_direct(v6(cp), Duration::from_secs(60));
                } else {
                    client_path.clear_direct();
                    server_path.clear_direct();
                }
            }
            if sent < COUNT && last_tick.elapsed() >= Duration::from_millis(2) {
                last_tick = Instant::now();
                let mut data = sent.to_le_bytes().to_vec();
                data.extend_from_slice(&[0xAB; 60]);
                client.peer_mut(peer).send(0, &enet::Packet::reliable(data.as_slice())).unwrap();
                sent += 1;
            }
            while let Ok(Some(event)) = client.service() {
                if matches!(event.no_ref(), enet::EventNoRef::Disconnect { .. }) {
                    disconnected = true;
                }
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert!(phase >= 4, "uji harus melewati beberapa perpindahan, fase = {phase}");
        shared.stop.store(true, Ordering::Relaxed);
        server_thread.join().unwrap();

        assert!(!disconnected, "klien menerima Disconnect");
        assert_eq!(shared.disconnects.load(Ordering::SeqCst), 0, "server menerima Disconnect");
        assert_eq!(shared.connects.load(Ordering::SeqCst), 1, "tidak boleh ada koneksi ENet baru");
        let got = shared.received.lock().unwrap().clone();
        let want: Vec<u32> = (0..COUNT).collect();
        assert_eq!(got, want, "paket harus tiba lengkap, berurutan, tanpa ganda");
        let (cs, ss) = (client_path.stats(), server_path.stats());
        assert!(cs.sent_relay > 0 && cs.sent_direct > 0, "klien harus memakai kedua jalur: {cs:?}");
        assert!(ss.recv_relay > 0 && ss.recv_direct > 0, "server harus menerima dari kedua jalur: {ss:?}");
        assert!(ss.sent_direct > 0, "server harus mengirim lewat jalur langsung: {ss:?}");
        assert_eq!(cs.direct_send_errors + ss.direct_send_errors, 0);
    }

    /// Dua soket sembarang + helper untuk uji tingkat soket tanpa ENet.
    fn pair() -> (PathSocket, PathHandle, UdpSocket, UdpSocket) {
        let udp = bind_dual_stack(0).unwrap();
        let port = port_of(&udp);
        let (mut socket, handle) = PathSocket::new(udp, Some(v4(40000)), None).unwrap();
        socket.init(SocketOptions { receive_buffer: 0, send_buffer: 0 }).unwrap();
        let relay = UdpSocket::bind("127.0.0.1:40000").or_else(|_| UdpSocket::bind("127.0.0.1:0")).unwrap();
        let direct = UdpSocket::bind("[::1]:0").unwrap();
        relay.connect(v4(port)).ok();
        (socket, handle, relay, direct)
    }

    fn recv_bytes(socket: &UdpSocket) -> Vec<u8> {
        let mut buf = [0u8; 256];
        let (n, _) = socket.recv_from(&mut buf).unwrap();
        buf[..n].to_vec()
    }

    fn drain(socket: &mut PathSocket) -> Vec<(SocketAddr, Vec<u8>)> {
        thread::sleep(Duration::from_millis(30));
        let mut out = Vec::new();
        let mut buffer = [0u8; MTU_MAX];
        while let Some((addr, PacketReceived::Complete(len))) = socket.receive(&mut buffer).unwrap() {
            out.push((addr, buffer[..len].to_vec()));
        }
        out
    }

    #[test]
    fn datagrams_from_unauthorized_addresses_are_dropped() {
        let udp = bind_dual_stack(0).unwrap();
        let port = port_of(&udp);
        let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
        let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
        let direct = UdpSocket::bind("[::1]:0").unwrap();
        let intruder = UdpSocket::bind("[::1]:0").unwrap();
        let (mut socket, handle) = PathSocket::new(udp, Some(relay.local_addr().unwrap()), None).unwrap();
        socket.init(SocketOptions { receive_buffer: 0, send_buffer: 0 }).unwrap();

        // jalur relay: hanya dari V
        relay.send_to(b"dari-relay", v4(port)).unwrap();
        stranger.send_to(b"orang-asing", v4(port)).unwrap();
        // alamat langsung belum aktif: ::1 dibuang walau milik "klien"
        direct.send_to(b"langsung-dini", v6(port)).unwrap();
        let got = drain(&mut socket);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!((got[0].0, got[0].1.as_slice()), (relay.local_addr().unwrap(), &b"dari-relay"[..]));

        // jalur langsung aktif: datagram dari alamat langsung disajikan sebagai dari V; penyusup tetap dibuang
        handle.set_direct(direct.local_addr().unwrap(), Duration::from_secs(5));
        direct.send_to(b"langsung", v6(port)).unwrap();
        intruder.send_to(b"penyusup", v6(port)).unwrap();
        relay.send_to(b"relay-lagi", v4(port)).unwrap();
        let got = drain(&mut socket);
        let texts: Vec<_> = got.iter().map(|(a, d)| (*a, d.clone())).collect();
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(texts.iter().all(|(a, _)| *a == relay.local_addr().unwrap()), "semua disajikan sebagai V");
        assert!(texts.iter().any(|(_, d)| d == b"langsung") && texts.iter().any(|(_, d)| d == b"relay-lagi"));
        let stats = handle.stats();
        assert_eq!(stats.dropped, 3, "{stats:?}");
        assert_eq!((stats.recv_direct, stats.recv_relay), (1, 2));

        // setelah clear_direct alamat langsung kembali tidak sah
        handle.clear_direct();
        direct.send_to(b"setelah-clear", v6(port)).unwrap();
        assert!(drain(&mut socket).is_empty());
    }

    #[test]
    fn send_goes_to_relay_or_direct_by_current_path_and_direct_expires_by_time() {
        let udp = bind_dual_stack(0).unwrap();
        let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
        let direct = UdpSocket::bind("[::1]:0").unwrap();
        for s in [&relay, &direct] {
            s.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        }
        let v = relay.local_addr().unwrap();
        let (mut socket, handle) = PathSocket::new(udp, Some(v), None).unwrap();
        socket.init(SocketOptions { receive_buffer: 0, send_buffer: 0 }).unwrap();
        let mut buf = [0u8; 64];

        assert_eq!(socket.send(v, b"satu").unwrap(), 4);
        assert_eq!(relay.recv_from(&mut buf).unwrap().1.port(), port_of(socket.udp()));
        handle.set_direct(direct.local_addr().unwrap(), Duration::from_millis(200));
        assert_eq!(handle.direct_addr(), Some(direct.local_addr().unwrap()));
        socket.send(v, b"dua").unwrap();
        assert_eq!(recv_bytes(&direct), b"dua");
        assert!(relay.recv_from(&mut buf).is_err(), "tidak boleh ikut ke relay");
        // alamat lain selain V dikirim apa adanya
        socket.send(direct.local_addr().unwrap(), b"apa-adanya").unwrap();
        assert_eq!(recv_bytes(&direct), b"apa-adanya");
        // kedaluwarsa tanpa perpanjangan = kembali ke relay sendiri
        thread::sleep(Duration::from_millis(250));
        assert_eq!(handle.direct_addr(), None);
        assert_eq!(handle.direct_silence(), None);
        socket.send(v, b"tiga").unwrap();
        assert_eq!(recv_bytes(&relay), b"tiga");
        // perpanjangan alamat sama tidak mengulang hitungan hening
        handle.set_direct(direct.local_addr().unwrap(), Duration::from_secs(5));
        thread::sleep(Duration::from_millis(60));
        handle.set_direct(direct.local_addr().unwrap(), Duration::from_secs(5));
        assert!(handle.direct_silence().unwrap() >= Duration::from_millis(50));
        let s = handle.stats();
        assert_eq!((s.sent_relay, s.sent_direct), (3, 1), "{s:?}");
    }

    #[test]
    fn p2p_packets_are_handled_by_the_hook_and_never_reach_enet() {
        let key = P2pKey::derive(&[9u8; 16]);
        let udp = bind_dual_stack(0).unwrap();
        let port = port_of(&udp);
        let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
        let direct = UdpSocket::bind("[::1]:0").unwrap();
        let seen: Arc<StdMutex<Vec<(SocketAddr, Kind, u64)>>> = Arc::default();
        let handle_cell: Arc<StdMutex<Option<PathHandle>>> = Arc::default();
        let demux: Demux = {
            let (seen, cell) = (seen.clone(), handle_cell.clone());
            let mut rx = Receiver::new(key.clone(), Direction::ClientToHost, P2pSocket::Control);
            Box::new(move |src, data| match rx.classify(data) {
                cgi_stream_proto::p2p::Class::P2p(packet) => {
                    seen.lock().unwrap().push((src, packet.kind, packet.counter));
                    // hook boleh memanggil handle (kunci tidak dipegang)
                    if packet.kind == Kind::Ping {
                        cell.lock().unwrap().as_ref().unwrap().set_direct(src, Duration::from_secs(2));
                    }
                    true
                }
                cgi_stream_proto::p2p::Class::Replay => true,
                cgi_stream_proto::p2p::Class::Media => false,
            })
        };
        let (mut socket, handle) = PathSocket::new(udp, Some(relay.local_addr().unwrap()), Some(demux)).unwrap();
        *handle_cell.lock().unwrap() = Some(handle.clone());
        socket.init(SocketOptions { receive_buffer: 0, send_buffer: 0 }).unwrap();

        let mut tx = Sender::new(key.clone(), Direction::ClientToHost, P2pSocket::Control);
        let probe = tx.make(Kind::Probe);
        let ping = tx.make(Kind::Ping);
        // paket p2p dari alamat langsung (belum aktif) dan relay: ditangani hook, tidak ke ENet
        direct.send_to(&probe, v6(port)).unwrap();
        assert!(drain(&mut socket).is_empty());
        relay.send_to(&ping, v4(port)).unwrap();
        assert!(drain(&mut socket).is_empty());
        assert_eq!(seen.lock().unwrap().iter().map(|s| (s.0, s.1)).collect::<Vec<_>>(), vec![(direct.local_addr().unwrap(), Kind::Probe), (relay.local_addr().unwrap(), Kind::Ping)]);
        assert_eq!(handle.direct_addr(), Some(relay.local_addr().unwrap()), "PING sah membuat hook mengaktifkan alamat sumbernya");
        // ulangan dibuang tanpa sampai ke ENet
        relay.send_to(&ping, v4(port)).unwrap();
        assert!(drain(&mut socket).is_empty());
        // paket sepanjang PROBE_LEN dengan tag palsu = bukan p2p, tetap diteruskan sebagai datagram biasa dari V
        let fake = [0x42u8; PROBE_LEN];
        relay.send_to(&fake, v4(port)).unwrap();
        let got = drain(&mut socket);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1, fake);
        // ENet asli (panjang lain) tidak disentuh hook
        relay.send_to(&[1u8; 100], v4(port)).unwrap();
        assert_eq!(drain(&mut socket).len(), 1);
        assert_eq!(handle.stats().handled, 3);
    }

    #[test]
    fn dual_stack_socket_presents_ipv4_peers_unmapped() {
        let (mut socket, _handle, relay, _direct) = pair();
        let port = port_of(socket.udp());
        let _ = relay;
        let other = UdpSocket::bind("127.0.0.1:0").unwrap();
        // tanpa V yang cocok: dibuang; dengan set_virtual alamat IPv4 biasa (bukan ::ffff:) yang dikenali
        let handle = socket.handle();
        handle.set_virtual(Some(other.local_addr().unwrap()));
        other.send_to(b"x", v4(port)).unwrap();
        let got = drain(&mut socket);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, other.local_addr().unwrap());
        assert!(got[0].0.is_ipv4());
    }
}
