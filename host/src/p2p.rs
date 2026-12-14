//! Jalur langsung IPv6 untuk video dan audio (P2P tahap 1). Format paket dan atribut SDP: `cgi_stream_proto::p2p`.
//!
//! MATI bawaan: hanya aktif bila host dijalankan dengan `--p2p`. Yang menjadi langsung HANYA video dan audio UDP;
//! kontrol ENet, HTTP(S), dan RTSP tetap lewat alamat relay. Tanpa `--p2p` (atau bila client tidak mengirim atribut
//! `x-cgi-p2p`) tidak satu pun perilaku di sini berjalan dan host persis seperti sebelumnya.
//!
//! Alur di host: DESCRIBE menawarkan alamat IPv6 global host; ANNOUNCE membawa alamat client; host lalu mengirim PROBE dari
//! soket video dan audionya ke client tiap 200 ms selama 5 detik (membuka lubang di router rumah host) dan membalas ACK untuk
//! tiap PROBE sah. PING BERTANDA yang sah dari alamat mana pun memindahkan tujuan video/audio ke alamat itu; ping polos
//! dari alamat IPv6 asli diabaikan dalam sesi p2p (hanya relay IPv4 yang boleh memakai ping polos), kecuali dari alamat soket
//! client sendiri (relay yang sendiri IPv6).
//!
//! # Kontrol langsung (tahap 2)
//! Bila KEDUA sisi menawarkan `c=` (host: soket kontrol dual-stack berhasil dibuka), kanal kontrol ENet ikut bisa lewat jalur
//! langsung. Soket kontrol dibungkus `PathSocket` (crate common): ENet selalu melihat client pada alamat relay (alamat virtual
//! V), `PathSocket` yang menerjemahkan. Host memutuskan tujuan kirim murni berdasar waktu: PING(Control) bertanda yang sah dari
//! alamat IPv6 asli X memberi jendela 1500 ms (`CONTROL_DIRECT_TTL`) tempat tujuan = X; tanpa PING baru tujuan kembali ke V.
//! PROBE(Control) dibalas ACK dan, paling sering tiap 3 dtk, memicu semburan PROBE (video, audio, kontrol) ke kandidat client
//! dari ANNOUNCE; PROBE tidak pernah mengubah tujuan. Fungsi murni: `on_control_datagram_at`; hook demux: `control_demux`.

use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use cgi_stream_proto::p2p::{is_global_ipv6, is_mapped_v4, normalize_addr, Candidate, Class, Direction, Kind, P2pKey, Receiver, Sender, Socket, PROBE_LEN};

use crate::nvhttp::Host;
use crate::session::StreamSession;

/// Jarak antar PROBE.
pub const PROBE_INTERVAL: Duration = Duration::from_millis(200);
/// Lama PROBE dikirim setelah ANNOUNCE.
pub const PROBE_DURATION: Duration = Duration::from_secs(5);
/// Jarak minimal antar semburan ulang yang dipicu PROBE client (per sesi).
pub const REBURST_MIN_INTERVAL: Duration = Duration::from_secs(3);
/// Jendela tujuan kirim kontrol langsung setelah satu PING(Control) bertanda yang sah.
pub const CONTROL_DIRECT_TTL: Duration = Duration::from_millis(1500);
/// Tujuan untuk deteksi alamat sendiri: UDP `connect` tidak mengirim paket, hanya memilih alamat sumber.
const DETECT_TARGET: &str = "[2001:4860:4860::8888]:80";

/// Keadaan p2p satu sesi (ada hanya bila kedua sisi menyepakatinya).
pub struct P2pSession {
    /// Alamat client yang dikirim di ANNOUNCE.
    pub client: Candidate,
    pub video_rx: Receiver,
    pub audio_rx: Receiver,
    pub video_tx: Sender,
    pub audio_tx: Sender,
    /// Kontrol langsung: penerima (dari client) dan pengirim (ke client) dengan ruang nonce/penghitung sendiri.
    pub control_rx: Receiver,
    pub control_tx: Sender,
    /// Kapan semburan PROBE terakhir dimulai atau diminta ulang (semburan awal ANNOUNCE dihitung sejak sesi dibuat).
    last_burst: Instant,
    /// Ada thread semburan yang masih berjalan (mencegah semburan menumpuk).
    burst_running: Arc<AtomicBool>,
}

impl P2pSession {
    pub fn new(rikey: &[u8; 16], client: Candidate) -> P2pSession {
        let key = P2pKey::derive(rikey);
        P2pSession {
            last_burst: Instant::now(),
            burst_running: Arc::new(AtomicBool::new(false)),
            client,
            video_rx: Receiver::new(key.clone(), Direction::ClientToHost, Socket::Video),
            audio_rx: Receiver::new(key.clone(), Direction::ClientToHost, Socket::Audio),
            video_tx: Sender::new(key.clone(), Direction::HostToClient, Socket::Video),
            audio_tx: Sender::new(key.clone(), Direction::HostToClient, Socket::Audio),
            control_rx: Receiver::new(key.clone(), Direction::ClientToHost, Socket::Control),
            control_tx: Sender::new(key, Direction::HostToClient, Socket::Control),
        }
    }

    /// Client menawarkan `c=` (kandidat kontrol). Host-nya sendiri menawarkan kontrol bila `P2pHost::control` ada; hook demux
    /// hanya dipasang dalam keadaan itu, jadi tanpa salah satunya kontrol tetap lewat relay seperti dulu.
    pub fn control_enabled(&self) -> bool {
        self.client.control.is_some()
    }
}

/// Bagian host yang hanya ada dengan `--p2p`: soket video/audio dual-stack (salinan, untuk mengirim PROBE) dan alamat uji.
pub struct P2pHost {
    /// `--p2p-address` (uji): menimpa deteksi dan mengizinkan alamat bukan-global (mis. `::1`).
    pub address_override: Option<Ipv6Addr>,
    pub video: UdpSocket,
    pub audio: UdpSocket,
    /// Salinan soket kontrol dual-stack (untuk PROBE kontrol dan ACK). `None` = kontrol tidak ditawarkan (tetap relay).
    pub control: Option<UdpSocket>,
}

/// Buat soket UDP dual-stack (`[::]`, `IPV6_V6ONLY=false`): satu soket melayani relay IPv4 (alamat IPv4-mapped) dan IPv6 langsung.
pub fn bind_dual_stack(port: u16) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Type};
    let socket = socket2::Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_only_v6(false)?;
    socket.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)).into())?;
    Ok(socket.into())
}

/// Alamat IPv6 global milik mesin ini, atau `None` (tanpa IPv6 global, atau hanya link-local/ULA).
pub fn detect_global_ipv6() -> Option<Ipv6Addr> {
    let socket = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect(DETECT_TARGET).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V6(address) if is_global_ipv6(&address) => Some(address),
        _ => None,
    }
}

/// Alamat di soket dual-stack: IPv4 harus ditulis IPv4-mapped, kalau tidak pengiriman gagal.
pub fn to_wire(address: SocketAddr) -> SocketAddr {
    match address {
        SocketAddr::V4(v4) => SocketAddr::V6(SocketAddrV6::new(v4.ip().to_ipv6_mapped(), v4.port(), 0, 0)),
        v6 => v6,
    }
}

/// Alamat IPv6 asli (bukan IPv4-mapped) = jalur langsung.
pub fn is_direct(address: &SocketAddr) -> bool {
    matches!(address, SocketAddr::V6(_)) && !is_mapped_v4(address)
}

/// Sumber datagram untuk log: `relay <alamat>` (IPv4/IPv4-mapped, lewat VPS) atau `jalur langsung <alamat>` (IPv6 asli).
pub(crate) fn source_label(from: SocketAddr) -> String {
    let normalized = normalize_addr(from);
    format!("{} {normalized}", if is_direct(&normalized) { "jalur langsung" } else { "relay" })
}

/// Penanda PROBE yang tiba lewat jalur langsung, untuk log: hanya alamat yang berbeda dari yang terakhir dicatat yang
/// dilaporkan, supaya PROBE tiap 200 ms tidak membanjiri log. Satu per soket (video, audio, kontrol).
#[derive(Debug, Default)]
pub(crate) struct DirectProbeLog(Option<SocketAddr>);

impl DirectProbeLog {
    /// `true` bila PROBE dari `from` datang lewat jalur langsung dan alamatnya belum dicatat.
    pub(crate) fn first_from(&mut self, from: SocketAddr) -> bool {
        let normalized = normalize_addr(from);
        if !is_direct(&normalized) || self.0 == Some(normalized) {
            return false;
        }
        self.0 = Some(normalized);
        true
    }
}

/// Hasil memproses satu datagram di soket ping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Handled {
    /// Tidak ada yang perlu dikerjakan pemanggil.
    Nothing,
    /// Kirim paket ini kembali ke alamat pengirim (ACK untuk PROBE).
    Reply([u8; PROBE_LEN]),
    /// Seperti `Reply`, dan pemanggil WAJIB memanggil `spawn_probes(host, launch_id)`: PROBE sah dari sumber mana pun
    /// (mis. relay) menandakan client baru menyalakan jalur langsung lagi, jadi lubang di router host dibuka ulang.
    ReplyAndProbe { ack: [u8; PROBE_LEN], launch_id: u32 },
    /// Tujuan berpindah antara relay dan langsung (`direct` = tujuan baru).
    PathChanged { direct: bool },
}

fn destination(session: &mut StreamSession, which: Socket) -> &mut Option<SocketAddr> {
    match which {
        Socket::Video => &mut session.video_client,
        Socket::Audio => &mut session.audio_client,
        Socket::Control => unreachable!("soket kontrol ditangani PathSocket, bukan soket media"),
    }
}

/// Satu datagram yang tiba di soket video atau audio. Menggantikan pemeriksaan ping polos lama:
/// 1. sesi p2p: paket p2p (PROBE/ACK/PING) dikenali dulu dan TIDAK PERNAH dianggap ping biasa;
/// 2. sesi p2p: ping polos dari alamat IPv6 asli diabaikan;
/// 3. selain itu: ping polos yang sah mengatur tujuan (alamat dinormalkan, IPv4-mapped menjadi IPv4).
pub(crate) fn on_datagram(session: &mut StreamSession, which: Socket, datagram: &[u8], from: SocketAddr) -> Handled {
    on_datagram_at(session, which, datagram, from, Instant::now())
}

/// `on_datagram` dengan waktu yang bisa disuntik (tes pembatas semburan ulang).
pub(crate) fn on_datagram_at(session: &mut StreamSession, which: Socket, datagram: &[u8], from: SocketAddr, now: Instant) -> Handled {
    let launch_id = session.launch_id;
    let normalized = normalize_addr(from);
    let before = *destination(session, which);
    let moved = |session: &mut StreamSession| {
        *destination(session, which) = Some(normalized);
        let direct = is_direct(&normalized);
        if before.is_some_and(|b| is_direct(&b)) != direct {
            Handled::PathChanged { direct }
        } else {
            Handled::Nothing
        }
    };
    if let Some(p2p) = session.p2p.as_mut() {
        let (receiver, sender) = match which {
            Socket::Video => (&mut p2p.video_rx, &mut p2p.video_tx),
            Socket::Audio => (&mut p2p.audio_rx, &mut p2p.audio_tx),
            Socket::Control => unreachable!("soket kontrol ditangani PathSocket, bukan soket media"),
        };
        match receiver.classify(datagram) {
            Class::P2p(packet) => {
                return match packet.kind {
                    Kind::Probe => {
                        let ack = sender.make(Kind::Ack);
                        // PROBE sah (lolos classify + anti-ulang) dari sumber mana pun: buka lagi lubang di router host ke kandidat
                        // client dari ANNOUNCE (bukan alamat pengirim). Tujuan video/audio TIDAK berubah; hanya PING bertanda yang boleh.
                        if now.saturating_duration_since(p2p.last_burst) >= REBURST_MIN_INTERVAL && !p2p.burst_running.load(Ordering::SeqCst) {
                            p2p.last_burst = now;
                            Handled::ReplyAndProbe { ack, launch_id }
                        } else {
                            Handled::Reply(ack)
                        }
                    }
                    Kind::Ack => Handled::Nothing,
                    Kind::Ping => moved(session),
                };
            }
            Class::Replay => return Handled::Nothing,
            Class::Media => {}
        }
        // Pengamat jalur bisa menyalin ping polos lewat IPv6 untuk membelokkan aliran: hanya ping bertanda yang boleh.
        // Pengecualian: dari alamat soket client itu sendiri (kandidat di ANNOUNCE, IP dan port). Itu terjadi bila relay client memang IPv6
        // (jalur "Langsung"/LAN IPv6); tanpa ini sesi semacam itu tidak punya tujuan video/audio dan layarnya hitam.
        let own = match which {
            Socket::Video => p2p.client.video,
            Socket::Audio => p2p.client.audio,
            Socket::Control => unreachable!("soket kontrol ditangani PathSocket, bukan soket media"),
        };
        if is_direct(&from) && !(from.ip() == IpAddr::V6(*own.ip()) && from.port() == own.port()) {
            return Handled::Nothing;
        }
    }
    if crate::video::is_ping(datagram, &session.ping_payload) {
        return moved(session);
    }
    Handled::Nothing
}

/// Hasil memproses satu datagram p2p di soket kontrol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ControlHandled {
    /// Bukan paket p2p kontrol (tag tidak sah, sesi tanpa kontrol langsung): serahkan ke ENet.
    NotP2p,
    /// Paket p2p kontrol sudah ditangani/dibuang (ulangan, ACK, PING dari relay): jangan teruskan ke ENet.
    Nothing,
    /// Kirim ACK kembali ke pengirim.
    Reply([u8; PROBE_LEN]),
    /// Seperti `Reply`, dan pemanggil WAJIB memanggil `spawn_probes(host, launch_id)`.
    ReplyAndProbe { ack: [u8; PROBE_LEN], launch_id: u32 },
    /// PING(Control) bertanda yang sah dari alamat IPv6 asli: tujuan kirim kontrol = `from` selama `CONTROL_DIRECT_TTL`.
    Direct,
}

/// Satu datagram sepanjang PROBE_LEN di soket kontrol. Tidak ada keadaan yang berubah kecuali anti-ulang dan pembatas semburan;
/// tujuan kirim ENet hanya diubah pemanggil untuk `Direct`.
pub(crate) fn on_control_datagram_at(session: &mut StreamSession, datagram: &[u8], from: SocketAddr, now: Instant) -> ControlHandled {
    let launch_id = session.launch_id;
    let Some(p2p) = session.p2p.as_mut().filter(|p| p.control_enabled()) else { return ControlHandled::NotP2p };
    match p2p.control_rx.classify(datagram) {
        Class::Media => ControlHandled::NotP2p,
        Class::Replay => ControlHandled::Nothing,
        Class::P2p(packet) => match packet.kind {
            Kind::Probe => {
                let ack = p2p.control_tx.make(Kind::Ack);
                // Sama dengan video/audio: PROBE sah dari sumber mana pun (mis. relay) membuka lagi lubang ke kandidat ANNOUNCE.
                if now.saturating_duration_since(p2p.last_burst) >= REBURST_MIN_INTERVAL && !p2p.burst_running.load(Ordering::SeqCst) {
                    p2p.last_burst = now;
                    ControlHandled::ReplyAndProbe { ack, launch_id }
                } else {
                    ControlHandled::Reply(ack)
                }
            }
            Kind::Ack => ControlHandled::Nothing,
            // Hanya alamat IPv6 asli yang berarti "langsung"; PING bertanda dari relay tidak menggeser apa pun.
            Kind::Ping if is_direct(&normalize_addr(from)) => ControlHandled::Direct,
            Kind::Ping => ControlHandled::Nothing,
        },
    }
}

/// Hook demux untuk `PathSocket` kontrol (berjalan di thread ENet; kunci sesi tidak dipegang saat membalas/memicu semburan).
pub(crate) fn control_demux(host: Arc<Host>, reply: UdpSocket, handle: Arc<std::sync::OnceLock<cgi_stream_common::path_socket::PathHandle>>) -> cgi_stream_common::path_socket::Demux {
    let mut direct_probes = DirectProbeLog::default();
    Box::new(move |source, datagram| {
        let outcome = {
            let mut stream = host.stream.lock().unwrap();
            match stream.as_mut() {
                Some(session) => on_control_datagram_at(session, datagram, source, Instant::now()),
                None => return false,
            }
        };
        match outcome {
            ControlHandled::NotP2p => false,
            ControlHandled::Nothing => true,
            ControlHandled::Reply(ack) => {
                let _ = reply.send_to(&ack, to_wire(source));
                if direct_probes.first_from(source) {
                    host.log(|| format!("p2p: PROBE tiba di kontrol dari {} (arah client -> host tembus)", source_label(source)));
                }
                true
            }
            ControlHandled::ReplyAndProbe { ack, launch_id } => {
                let _ = reply.send_to(&ack, to_wire(source));
                direct_probes.first_from(source);
                host.log(|| format!("p2p: PROBE sah di kontrol dari {}, semburan PROBE ke kandidat client dimulai lagi", source_label(source)));
                spawn_probes(host.clone(), launch_id);
                true
            }
            ControlHandled::Direct => {
                if let Some(handle) = handle.get() {
                    handle.set_direct(source, CONTROL_DIRECT_TTL);
                }
                true
            }
        }
    })
}

/// Kirim PROBE ke client dari soket video dan audio: tiap 200 ms selama 5 detik, berhenti bila sesi berganti/berakhir.
/// Hanya satu semburan berjalan per sesi: bila sudah ada, panggilan ini tidak melakukan apa-apa.
pub(crate) fn spawn_probes(host: Arc<Host>, launch_id: u32) {
    let running = {
        let stream = host.stream.lock().unwrap();
        match stream.as_ref().filter(|s| s.launch_id == launch_id).and_then(|s| s.p2p.as_ref()) {
            Some(session) => session.burst_running.clone(),
            None => return,
        }
    };
    if running.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return;
    }
    thread::spawn(move || {
        struct Done(Arc<AtomicBool>);
        impl Drop for Done {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _done = Done(running);
        let Some(p2p) = host.p2p.as_ref() else { return };
        let rounds = (PROBE_DURATION.as_millis() / PROBE_INTERVAL.as_millis()) as usize;
        for round in 0..rounds {
            if round > 0 {
                thread::sleep(PROBE_INTERVAL);
            }
            let probes = {
                let mut stream = host.stream.lock().unwrap();
                match stream.as_mut().filter(|s| s.launch_id == launch_id).and_then(|s| s.p2p.as_mut()) {
                    Some(session) => {
                        let control = if session.control_enabled() { Some(session.control_tx.make(Kind::Probe)) } else { None };
                        (session.client, session.video_tx.make(Kind::Probe), session.audio_tx.make(Kind::Probe), control)
                    }
                    None => return,
                }
            };
            let (client, video, audio, control) = probes;
            let _ = p2p.video.send_to(&video, SocketAddr::V6(client.video));
            let _ = p2p.audio.send_to(&audio, SocketAddr::V6(client.audio));
            // Kontrol: hanya ke kandidat `c=` dari ANNOUNCE, dan hanya bila host menawarkan kontrol langsung.
            if let (Some(packet), Some(target), Some(socket)) = (control, client.control, p2p.control.as_ref()) {
                let _ = socket.send_to(&packet, SocketAddr::V6(target));
            }
        }
        host.log(|| "p2p: PROBE selesai dikirim".into());
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tests::moonlight_sdp;
    use crate::session::StreamConfig;
    use cgi_stream_proto::p2p::{Packet, Sender as ClientSender};
    use cgi_stream_proto::rtp::write_ping;

    const RIKEY: [u8; 16] = [7; 16];
    const PAYLOAD: &str = "0123456789ABCDEF";

    fn candidate() -> Candidate {
        Candidate::parse("v=[2001:db8::2]:5000;a=[2001:db8::2]:5002").unwrap()
    }

    fn session(p2p: bool) -> StreamSession {
        StreamSession {
            launch_id: 1,
            key: RIKEY,
            key_id: 1,
            connect_data: 1,
            ping_payload: PAYLOAD.into(),
            video_client: None,
            audio_client: None,
            client_name: "uji".into(),
            config: StreamConfig::from_sdp(&moonlight_sdp()).unwrap(),
            peer: None,
            out_seq: 0,
            messages: Default::default(),
            p2p: p2p.then(|| P2pSession::new(&RIKEY, candidate())),
        }
    }

    fn client_sender(socket: Socket) -> ClientSender {
        ClientSender::new(P2pKey::derive(&RIKEY), Direction::ClientToHost, socket)
    }

    fn addr(text: &str) -> SocketAddr {
        text.parse().unwrap()
    }

    fn plain_ping() -> [u8; 20] {
        write_ping(b"0123456789ABCDEF", 1)
    }

    #[test]
    fn without_p2p_plain_pings_behave_as_before_and_mapped_addresses_are_normalized() {
        let mut s = session(false);
        // Ping polos dari IPv4 biasa: persis seperti dulu.
        assert_eq!(on_datagram(&mut s, Socket::Video, &plain_ping(), addr("203.0.113.5:4000")), Handled::Nothing);
        assert_eq!(s.video_client, Some(addr("203.0.113.5:4000")));
        // Soket dual-stack melihat relay sebagai IPv4-mapped: disimpan sebagai IPv4.
        assert_eq!(on_datagram(&mut s, Socket::Audio, &plain_ping(), addr("[::ffff:203.0.113.5]:4001")), Handled::Nothing);
        assert_eq!(s.audio_client, Some(addr("203.0.113.5:4001")));
        // Payload salah atau panjang salah tetap bukan ping.
        let mut other = session(false);
        let bad = write_ping(b"FEDCBA9876543210", 1);
        assert_eq!(on_datagram(&mut other, Socket::Video, &bad, addr("203.0.113.5:1")), Handled::Nothing);
        assert_eq!(other.video_client, None);
        // Paket berukuran PROBE_LEN tanpa p2p tidak berarti apa pun.
        assert_eq!(on_datagram(&mut other, Socket::Video, &[0u8; PROBE_LEN], addr("203.0.113.5:1")), Handled::Nothing);
        assert_eq!(other.video_client, None);
    }

    #[test]
    fn probe_gets_an_ack_that_the_client_can_open_and_does_not_move_the_destination() {
        let mut s = session(true);
        let mut client = client_sender(Socket::Video);
        let probe = client.make(Kind::Probe);
        let Handled::Reply(ack) = on_datagram(&mut s, Socket::Video, &probe, addr("[2001:db8::2]:5000")) else { panic!("PROBE harus dibalas ACK") };
        let key = P2pKey::derive(&RIKEY);
        assert_eq!(cgi_stream_proto::p2p::open(&key, Direction::HostToClient, Socket::Video, &ack), Some(Packet { kind: Kind::Ack, counter: 1 }));
        assert_eq!(s.video_client, None, "PROBE bukan ping: tujuan tidak berubah");
        // PROBE yang sama diulang (ulangan) dibuang tanpa balasan.
        assert_eq!(on_datagram(&mut s, Socket::Video, &probe, addr("[2001:db8::2]:5000")), Handled::Nothing);
        // ACK dari client tidak mengubah apa pun.
        let ack_from_client = client.make(Kind::Ack);
        assert_eq!(on_datagram(&mut s, Socket::Video, &ack_from_client, addr("[2001:db8::2]:5000")), Handled::Nothing);
        assert_eq!(s.video_client, None);
    }

    #[test]
    fn valid_probe_from_a_non_candidate_source_triggers_one_burst_per_interval_and_never_moves_the_destination() {
        let mut s = session(true);
        let t0 = s.p2p.as_ref().unwrap().last_burst;
        let relay = addr("[::ffff:198.51.100.7]:6000"); // relay IPv4 (bentuk mapped), bukan kandidat client
        let mut client = client_sender(Socket::Video);

        // Dalam 3 dtk dari semburan awal: hanya ACK.
        assert!(matches!(on_datagram_at(&mut s, Socket::Video, &client.make(Kind::Probe), relay, t0 + Duration::from_secs(1)), Handled::Reply(_)));
        // Lewat 3 dtk: ACK + semburan ke kandidat ANNOUNCE (launch_id sesi).
        let at = t0 + Duration::from_secs(4);
        assert!(matches!(on_datagram_at(&mut s, Socket::Video, &client.make(Kind::Probe), relay, at), Handled::ReplyAndProbe { launch_id: 1, .. }));
        // PROBE sah berikutnya dalam 3 dtk tidak memicu lagi (soket audio juga memakai batas yang sama per sesi).
        let mut audio = client_sender(Socket::Audio);
        assert!(matches!(on_datagram_at(&mut s, Socket::Video, &client.make(Kind::Probe), relay, at + Duration::from_millis(2900)), Handled::Reply(_)));
        assert!(matches!(on_datagram_at(&mut s, Socket::Audio, &audio.make(Kind::Probe), relay, at + Duration::from_millis(2900)), Handled::Reply(_)));
        // Setelah 3 dtk lagi, memicu lagi.
        assert!(matches!(on_datagram_at(&mut s, Socket::Video, &client.make(Kind::Probe), relay, at + Duration::from_secs(3)), Handled::ReplyAndProbe { .. }));
        // Tujuan video/audio tidak pernah berubah oleh PROBE.
        assert_eq!((s.video_client, s.audio_client), (None, None));
    }

    #[test]
    fn probe_does_not_trigger_while_a_burst_is_still_running() {
        let mut s = session(true);
        let t0 = s.p2p.as_ref().unwrap().last_burst;
        s.p2p.as_ref().unwrap().burst_running.store(true, Ordering::SeqCst);
        let probe = client_sender(Socket::Video).make(Kind::Probe);
        assert!(matches!(on_datagram_at(&mut s, Socket::Video, &probe, addr("[::ffff:198.51.100.7]:6000"), t0 + Duration::from_secs(10)), Handled::Reply(_)));
    }

    #[test]
    fn replayed_forged_and_wrong_direction_probes_never_trigger_a_burst() {
        let mut s = session(true);
        let t0 = s.p2p.as_ref().unwrap().last_burst;
        let late = t0 + Duration::from_secs(10);
        let relay = addr("[::ffff:198.51.100.7]:6000");
        let mut client = client_sender(Socket::Video);
        let probe = client.make(Kind::Probe);
        // Ulangan: pertama memicu, salinannya (jauh sesudahnya) dibuang anti-ulang tanpa memicu.
        assert!(matches!(on_datagram_at(&mut s, Socket::Video, &probe, relay, late), Handled::ReplyAndProbe { .. }));
        assert_eq!(on_datagram_at(&mut s, Socket::Video, &probe, relay, late + Duration::from_secs(10)), Handled::Nothing);
        // Kunci salah, arah salah, dan soket salah.
        let forged = cgi_stream_proto::p2p::seal(&P2pKey::derive(&[9; 16]), Direction::ClientToHost, Socket::Video, Kind::Probe, 50);
        assert_eq!(on_datagram_at(&mut s, Socket::Video, &forged, relay, late + Duration::from_secs(20)), Handled::Nothing);
        let wrong_dir = cgi_stream_proto::p2p::seal(&P2pKey::derive(&RIKEY), Direction::HostToClient, Socket::Video, Kind::Probe, 51);
        assert_eq!(on_datagram_at(&mut s, Socket::Video, &wrong_dir, relay, late + Duration::from_secs(20)), Handled::Nothing);
        let wrong_socket = client_sender(Socket::Audio).make(Kind::Probe);
        assert_eq!(on_datagram_at(&mut s, Socket::Video, &wrong_socket, relay, late + Duration::from_secs(20)), Handled::Nothing);
        // Ping polos dan ACK tidak memicu.
        assert_eq!(on_datagram_at(&mut s, Socket::Video, &plain_ping(), relay, late + Duration::from_secs(20)), Handled::Nothing);
        assert_eq!(on_datagram_at(&mut s, Socket::Video, &client.make(Kind::Ack), relay, late + Duration::from_secs(20)), Handled::Nothing);
    }

    #[test]
    fn probes_without_p2p_never_trigger_anything() {
        let mut s = session(false);
        let probe = client_sender(Socket::Video).make(Kind::Probe);
        assert_eq!(on_datagram_at(&mut s, Socket::Video, &probe, addr("[::ffff:198.51.100.7]:6000"), Instant::now() + Duration::from_secs(30)), Handled::Nothing);
    }

    #[test]
    fn video_and_audio_packets_do_not_cross_over() {
        let mut s = session(true);
        let probe_for_audio = client_sender(Socket::Audio).make(Kind::Probe);
        // Tag dihitung dengan jenis soket audio; di soket video harus jatuh sebagai bukan-p2p.
        assert_eq!(on_datagram(&mut s, Socket::Video, &probe_for_audio, addr("[2001:db8::2]:5000")), Handled::Nothing);
        assert!(matches!(on_datagram(&mut s, Socket::Audio, &probe_for_audio, addr("[2001:db8::2]:5002")), Handled::Reply(_)));
    }

    #[test]
    fn plain_ping_from_the_clients_own_ipv6_socket_is_accepted_so_an_ipv6_relay_still_gets_video() {
        let mut s = session(true);
        // Kandidat client: video [2001:db8::2]:5000, audio [2001:db8::2]:5002 (relay IPv6 milik client itu sendiri).
        assert_eq!(on_datagram(&mut s, Socket::Video, &plain_ping(), addr("[2001:db8::2]:5000")), Handled::PathChanged { direct: true });
        assert_eq!(s.video_client, Some(addr("[2001:db8::2]:5000")));
        assert_eq!(on_datagram(&mut s, Socket::Audio, &plain_ping(), addr("[2001:db8::2]:5002")), Handled::PathChanged { direct: true });
        // Soket video client tidak boleh mengatur tujuan audio (dan sebaliknya), alamat/port lain pun ditolak.
        let mut other = session(true);
        assert_eq!(on_datagram(&mut other, Socket::Audio, &plain_ping(), addr("[2001:db8::2]:5000")), Handled::Nothing);
        assert_eq!(on_datagram(&mut other, Socket::Video, &plain_ping(), addr("[2001:db8::2]:5555")), Handled::Nothing, "IP sama, port lain = pengamat");
        assert_eq!(on_datagram(&mut other, Socket::Video, &plain_ping(), addr("[2001:db8::3]:5000")), Handled::Nothing);
        assert_eq!((other.video_client, other.audio_client), (None, None));
    }

    #[test]
    fn signed_ping_moves_the_destination_and_back_pings_from_relay_move_it_back() {
        let mut s = session(true);
        // Relay dulu (ping polos dari IPv4-mapped tetap diterima dalam sesi p2p).
        assert_eq!(on_datagram(&mut s, Socket::Video, &plain_ping(), addr("[::ffff:198.51.100.7]:6000")), Handled::Nothing);
        assert_eq!(s.video_client, Some(addr("198.51.100.7:6000")));

        let mut client = client_sender(Socket::Video);
        let ping = client.make(Kind::Ping);
        assert_eq!(on_datagram(&mut s, Socket::Video, &ping, addr("[2001:db8::2]:5000")), Handled::PathChanged { direct: true });
        assert_eq!(s.video_client, Some(addr("[2001:db8::2]:5000")));
        // Ping bertanda berikutnya dari alamat yang sama: tidak ada perubahan jalur.
        assert_eq!(on_datagram(&mut s, Socket::Video, &client.make(Kind::Ping), addr("[2001:db8::2]:5000")), Handled::Nothing);
        // Audio tidak ikut berpindah sampai ping bertanda audio tiba.
        assert_eq!(s.audio_client, None);

        // Mundur: ping polos dari relay lagi.
        assert_eq!(on_datagram(&mut s, Socket::Video, &plain_ping(), addr("[::ffff:198.51.100.7]:6000")), Handled::PathChanged { direct: false });
        assert_eq!(s.video_client, Some(addr("198.51.100.7:6000")));
    }

    #[test]
    fn plain_ping_over_real_ipv6_is_ignored_in_a_p2p_session_but_signed_ping_replay_is_not_enough() {
        let mut s = session(true);
        assert_eq!(on_datagram(&mut s, Socket::Video, &plain_ping(), addr("[2001:db8::99]:7000")), Handled::Nothing);
        assert_eq!(s.video_client, None, "pengamat jalur tidak boleh membelokkan aliran dengan menyalin ping polos");
        // Ping bertanda yang disalin (ulangan) ditolak oleh anti-ulang.
        let ping = client_sender(Socket::Video).make(Kind::Ping);
        assert!(matches!(on_datagram(&mut s, Socket::Video, &ping, addr("[2001:db8::2]:5000")), Handled::PathChanged { .. }));
        s.video_client = None;
        assert_eq!(on_datagram(&mut s, Socket::Video, &ping, addr("[2001:db8::99]:7000")), Handled::Nothing);
        assert_eq!(s.video_client, None);
    }

    #[test]
    fn forged_or_wrong_key_packets_never_move_anything() {
        let mut s = session(true);
        let other = P2pKey::derive(&[9; 16]);
        let forged = cgi_stream_proto::p2p::seal(&other, Direction::ClientToHost, Socket::Video, Kind::Ping, 5);
        assert_eq!(on_datagram(&mut s, Socket::Video, &forged, addr("[2001:db8::99]:7000")), Handled::Nothing);
        assert_eq!(s.video_client, None);
        // Arah salah (paket host->client dilempar ke host).
        let wrong_dir = cgi_stream_proto::p2p::seal(&P2pKey::derive(&RIKEY), Direction::HostToClient, Socket::Video, Kind::Ping, 5);
        assert_eq!(on_datagram(&mut s, Socket::Video, &wrong_dir, addr("[2001:db8::99]:7000")), Handled::Nothing);
        assert_eq!(s.video_client, None);
    }

    fn control_candidate() -> Candidate {
        Candidate::parse("v=[2001:db8::2]:5000;a=[2001:db8::2]:5002;c=[2001:db8::2]:5004").unwrap()
    }

    fn control_session() -> StreamSession {
        let mut s = session(false);
        s.p2p = Some(P2pSession::new(&RIKEY, control_candidate()));
        s
    }

    fn control_sender() -> ClientSender {
        client_sender(Socket::Control)
    }

    const DIRECT: &str = "[2001:db8::2]:5004";
    const RELAY: &str = "[::ffff:198.51.100.7]:6000";

    #[test]
    fn control_probe_gets_an_ack_the_client_can_open_and_never_moves_anything() {
        let mut s = control_session();
        let mut client = control_sender();
        let probe = client.make(Kind::Probe);
        let ControlHandled::Reply(ack) = on_control_datagram_at(&mut s, &probe, addr(DIRECT), Instant::now()) else { panic!("PROBE(Control) harus dibalas ACK") };
        let key = P2pKey::derive(&RIKEY);
        assert_eq!(cgi_stream_proto::p2p::open(&key, Direction::HostToClient, Socket::Control, &ack), Some(Packet { kind: Kind::Ack, counter: 1 }));
        // Ruang nonce terpisah: ACK kontrol tidak terbaca sebagai paket video.
        assert_eq!(cgi_stream_proto::p2p::open(&key, Direction::HostToClient, Socket::Video, &ack), None);
        // Ulangan dibuang; ACK dari client tidak berarti apa pun.
        assert_eq!(on_control_datagram_at(&mut s, &probe, addr(DIRECT), Instant::now()), ControlHandled::Nothing);
        assert_eq!(on_control_datagram_at(&mut s, &client.make(Kind::Ack), addr(DIRECT), Instant::now()), ControlHandled::Nothing);
        assert_eq!((s.video_client, s.audio_client), (None, None), "PROBE kontrol tidak menyentuh tujuan video/audio");
    }

    #[test]
    fn control_ping_from_a_real_ipv6_address_requests_the_direct_window_and_a_relay_ping_does_not() {
        let mut s = control_session();
        let mut client = control_sender();
        assert_eq!(on_control_datagram_at(&mut s, &client.make(Kind::Ping), addr(DIRECT), Instant::now()), ControlHandled::Direct);
        // Alamat IPv6 lain dengan PING baru yang sah tetap sah (NAT bisa mengganti port); pemanggil memakai alamat sumber.
        assert_eq!(on_control_datagram_at(&mut s, &client.make(Kind::Ping), addr("[2001:db8::99]:7000"), Instant::now()), ControlHandled::Direct);
        // Dari relay IPv4 (mapped atau polos): ditangani tetapi tidak membuka jendela langsung.
        assert_eq!(on_control_datagram_at(&mut s, &client.make(Kind::Ping), addr(RELAY), Instant::now()), ControlHandled::Nothing);
        assert_eq!(on_control_datagram_at(&mut s, &client.make(Kind::Ping), addr("198.51.100.7:6000"), Instant::now()), ControlHandled::Nothing);
    }

    #[test]
    fn control_packets_that_are_replayed_forged_or_aimed_wrong_never_open_the_direct_window() {
        let mut s = control_session();
        let now = Instant::now();
        let mut client = control_sender();
        let ping = client.make(Kind::Ping);
        assert_eq!(on_control_datagram_at(&mut s, &ping, addr(DIRECT), now), ControlHandled::Direct);
        // Ulangan (disalin pengamat, dari alamat mana pun) dibuang anti-ulang dan tidak diteruskan ke ENet.
        assert_eq!(on_control_datagram_at(&mut s, &ping, addr("[2001:db8::99]:7000"), now), ControlHandled::Nothing);
        // Kunci salah, arah salah (host->client), dan soket salah (video/audio) = bukan paket kontrol: diserahkan ke ENet (dibuang di sana).
        let forged = cgi_stream_proto::p2p::seal(&P2pKey::derive(&[9; 16]), Direction::ClientToHost, Socket::Control, Kind::Ping, 50);
        assert_eq!(on_control_datagram_at(&mut s, &forged, addr(DIRECT), now), ControlHandled::NotP2p);
        let wrong_dir = cgi_stream_proto::p2p::seal(&P2pKey::derive(&RIKEY), Direction::HostToClient, Socket::Control, Kind::Ping, 51);
        assert_eq!(on_control_datagram_at(&mut s, &wrong_dir, addr(DIRECT), now), ControlHandled::NotP2p);
        for other in [Socket::Video, Socket::Audio] {
            let wrong_socket = client_sender(other).make(Kind::Ping);
            assert_eq!(on_control_datagram_at(&mut s, &wrong_socket, addr(DIRECT), now), ControlHandled::NotP2p);
        }
        // Tanpa tag sah (acak sepanjang PROBE_LEN) = ENet.
        assert_eq!(on_control_datagram_at(&mut s, &[0xAB; PROBE_LEN], addr(DIRECT), now), ControlHandled::NotP2p);
        // Paket kontrol tidak diterima oleh jalur video (dan sebaliknya): ping kontrol tidak memindahkan tujuan video.
        let control_ping = client.make(Kind::Ping);
        assert_eq!(on_datagram(&mut s, Socket::Video, &control_ping, addr(DIRECT)), Handled::Nothing);
        assert_eq!(s.video_client, None);
    }

    #[test]
    fn control_is_ignored_without_p2p_or_without_the_client_control_candidate() {
        let probe = control_sender().make(Kind::Probe);
        let ping = control_sender().make(Kind::Ping);
        // Tanpa sesi p2p sama sekali.
        let mut plain = session(false);
        assert_eq!(on_control_datagram_at(&mut plain, &probe, addr(DIRECT), Instant::now()), ControlHandled::NotP2p);
        // Sesi p2p tetapi client tidak menawarkan `c=` (kandidat lama): kontrol tetap relay.
        let mut no_c = session(true);
        assert!(!no_c.p2p.as_ref().unwrap().control_enabled());
        assert_eq!(on_control_datagram_at(&mut no_c, &probe, addr(DIRECT), Instant::now()), ControlHandled::NotP2p);
        assert_eq!(on_control_datagram_at(&mut no_c, &ping, addr(DIRECT), Instant::now()), ControlHandled::NotP2p);
    }

    #[test]
    fn control_probe_burst_is_limited_to_one_per_interval_and_shared_with_video_and_audio() {
        let mut s = control_session();
        let t0 = s.p2p.as_ref().unwrap().last_burst;
        let mut client = control_sender();
        assert!(matches!(on_control_datagram_at(&mut s, &client.make(Kind::Probe), addr(RELAY), t0 + Duration::from_secs(1)), ControlHandled::Reply(_)));
        let at = t0 + Duration::from_secs(4);
        assert!(matches!(on_control_datagram_at(&mut s, &client.make(Kind::Probe), addr(RELAY), at), ControlHandled::ReplyAndProbe { launch_id: 1, .. }));
        assert!(matches!(on_control_datagram_at(&mut s, &client.make(Kind::Probe), addr(RELAY), at + Duration::from_millis(2900)), ControlHandled::Reply(_)));
        // Pembatas dipakai bersama: PROBE video dalam jendela yang sama tidak memicu lagi.
        assert!(matches!(on_datagram_at(&mut s, Socket::Video, &client_sender(Socket::Video).make(Kind::Probe), addr(RELAY), at + Duration::from_millis(2900)), Handled::Reply(_)));
        assert!(matches!(on_control_datagram_at(&mut s, &client.make(Kind::Probe), addr(RELAY), at + Duration::from_secs(3)), ControlHandled::ReplyAndProbe { .. }));
        // Semburan masih berjalan: tidak menumpuk.
        s.p2p.as_ref().unwrap().burst_running.store(true, Ordering::SeqCst);
        assert!(matches!(on_control_datagram_at(&mut s, &client.make(Kind::Probe), addr(RELAY), at + Duration::from_secs(30)), ControlHandled::Reply(_)));
    }

    #[test]
    fn address_helpers() {
        assert_eq!(to_wire(addr("203.0.113.5:4000")), addr("[::ffff:203.0.113.5]:4000"));
        assert_eq!(to_wire(addr("[2001:db8::2]:5")), addr("[2001:db8::2]:5"));
        assert_eq!(normalize_addr(to_wire(addr("203.0.113.5:4000"))), addr("203.0.113.5:4000"));
        assert!(is_direct(&addr("[2001:db8::2]:5")));
        assert!(!is_direct(&addr("[::ffff:203.0.113.5]:4000")));
        assert!(!is_direct(&addr("203.0.113.5:4000")));
    }

    #[test]
    fn source_label_and_direct_probe_log_tell_relay_from_direct() {
        assert_eq!(source_label(addr("[::ffff:203.0.113.5]:4000")), "relay 203.0.113.5:4000");
        assert_eq!(source_label(addr("[2001:db8::2]:5000")), "jalur langsung [2001:db8::2]:5000");
        let mut log = DirectProbeLog::default();
        // Relay tidak pernah dicatat sebagai jalur langsung.
        assert!(!log.first_from(addr("[::ffff:203.0.113.5]:4000")));
        // Alamat langsung pertama dicatat sekali; PROBE berikut dari alamat sama tidak.
        assert!(log.first_from(addr("[2001:db8::2]:5000")));
        assert!(!log.first_from(addr("[2001:db8::2]:5000")));
        // Alamat lain (sesi baru, port baru) dicatat lagi.
        assert!(log.first_from(addr("[2001:db8::2]:5004")));
    }

    #[test]
    fn dual_stack_socket_receives_from_ipv4_and_ipv6_loopback() {
        let Ok(socket) = bind_dual_stack(0) else { return }; // mesin tanpa IPv6: lewati
        let port = socket.local_addr().unwrap().port();
        socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let v4 = UdpSocket::bind("127.0.0.1:0").unwrap();
        v4.send_to(b"a", ("127.0.0.1", port)).unwrap();
        let mut buffer = [0u8; 8];
        let (_, from) = socket.recv_from(&mut buffer).unwrap();
        assert_eq!(normalize_addr(from), v4.local_addr().unwrap(), "IPv4 muncul sebagai IPv4-mapped");
        assert!(!is_direct(&from));
        if let Ok(v6) = UdpSocket::bind("[::1]:0") {
            v6.send_to(b"b", ("::1", port)).unwrap();
            let (_, from) = socket.recv_from(&mut buffer).unwrap();
            assert_eq!(from, v6.local_addr().unwrap());
            assert!(is_direct(&from));
        }
        // Balasan ke IPv4 harus lewat alamat mapped.
        socket.send_to(b"c", to_wire(v4.local_addr().unwrap())).unwrap();
        v4.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert_eq!(v4.recv_from(&mut buffer).unwrap().0, 1);
    }
}
