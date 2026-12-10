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
            audio_tx: Sender::new(key, Direction::HostToClient, Socket::Audio),
        }
    }
}

/// Bagian host yang hanya ada dengan `--p2p`: soket video/audio dual-stack (salinan, untuk mengirim PROBE) dan alamat uji.
pub struct P2pHost {
    /// `--p2p-address` (uji): menimpa deteksi dan mengizinkan alamat bukan-global (mis. `::1`).
    pub address_override: Option<Ipv6Addr>,
    pub video: UdpSocket,
    pub audio: UdpSocket,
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
                    Some(session) => (session.client, session.video_tx.make(Kind::Probe), session.audio_tx.make(Kind::Probe)),
                    None => return,
                }
            };
            let (client, video, audio) = probes;
            let _ = p2p.video.send_to(&video, SocketAddr::V6(client.video));
            let _ = p2p.audio.send_to(&audio, SocketAddr::V6(client.audio));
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
