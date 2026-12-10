//! Jalur langsung IPv6 untuk video dan audio (P2P tahap 1), sisi client. MATI bawaan: baru berlaku bila client dijalankan
//! dengan `--p2p`, punya IPv6 global, dan host menawarkan atribut SDP `x-cgi-p2p` di DESCRIBE. Kontrol, RTSP, dan HTTP tetap
//! lewat alamat relay; hanya soket UDP video dan audio yang bisa pindah jalur. Format kawat ada di `proto::p2p`.
//!
//! Isi modul ini:
//! - `PathMachine`: mesin keadaan MURNI (waktu masuk sebagai `Duration`, aksi keluar sebagai `Action`), tanpa soket.
//! - `Runtime`: perekat ke soket (demux paket p2p, balas ACK, kirim PROBE dan PING bertanda).
//! - alat kecil: deteksi IPv6 sendiri, soket dual-stack, pemetaan alamat.

use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6, UdpSocket};
use std::time::Duration;

use cgi_stream_proto::p2p::{self as wire, Candidate, Class, Direction, Kind, P2pKey, Receiver, Sender, Socket};

/// PROBE tiap 200 ms selama 5 detik sejak percobaan dimulai (membuka lubang di router rumah kedua sisi).
pub const PROBE_EVERY: Duration = Duration::from_millis(200);
pub const PROBE_FOR: Duration = Duration::from_secs(5);
/// Jalur langsung dianggap mati bila tidak ada paket audio sah dari sumber mana pun selama ini. Audio, bukan video: video
/// bisa berhenti saat layar host ganti mode, audio selalu terkirim (hening pun dikirim).
pub const DEAD_AFTER: Duration = Duration::from_secs(1);
/// Pelindung kedua: audio hidup tetapi video tidak ada dari sumber mana pun selama ini (mis. jalur langsung meloloskan datagram
/// kecil tetapi menjatuhkan datagram video besar). Lebih longgar dari audio karena video memang bisa berhenti sebentar saat
/// layar host ganti mode. Hanya berlaku bila video pernah diterima di sesi ini.
pub const VIDEO_DEAD_AFTER: Duration = Duration::from_secs(3);
/// Jarak minimum antar percobaan langsung setelah mundur, dan batas percobaan per sesi (percobaan pertama ikut dihitung).
pub const RETRY_EVERY: Duration = Duration::from_secs(10);
pub const MAX_ATTEMPTS: u32 = 5;
/// Saat pindah ke langsung: tiga ping bertanda berjarak 50 ms supaya host cepat mengikuti.
pub const BURST_COUNT: u8 = 3;
pub const BURST_GAP: Duration = Duration::from_millis(50);
/// Penghitungan paket hilang diabaikan selama ini setelah tiap perpindahan jalur.
pub const LOSS_GRACE: Duration = Duration::from_millis(200);

/// Opsi dari baris perintah. Bawaan = mati.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct P2pOptions {
    /// `--p2p`.
    pub enabled: bool,
    /// `--p2p-address ADDR` (uji): menimpa deteksi alamat sendiri; alamat bukan-global (mis. `::1`) diizinkan.
    pub address: Option<Ipv6Addr>,
    /// `--test-p2p-drop-direct DETIK` (uji): buang semua datagram dari alamat langsung host mulai sekian detik setelah
    /// jalur langsung siap, untuk menguji mundur.
    pub drop_direct_after: Option<Duration>,
}

/// Alamat IPv6 global sendiri lewat trik "UDP connect": tidak ada paket yang dikirim, OS hanya memilih alamat asal rute ke
/// internet. Hanya global unicast (2000::/3) yang dipakai; `fe80::`, `::1`, `fc00::/7` ditolak.
pub fn detect_global_ipv6() -> Option<Ipv6Addr> {
    let socket = UdpSocket::bind("[::]:0").ok()?;
    socket.connect("[2001:4860:4860::8888]:9").ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V6(addr) if wire::is_global_ipv6(&addr) => Some(addr),
        _ => None,
    }
}

/// Alamat sendiri untuk sesi ini: (alamat, mode uji). Mode uji (`--p2p-address`) mengizinkan alamat yang bukan global.
pub fn own_address(options: &P2pOptions) -> Option<(Ipv6Addr, bool)> {
    if !options.enabled {
        return None;
    }
    match options.address {
        Some(addr) => Some((addr, true)),
        None => detect_global_ipv6().map(|addr| (addr, false)),
    }
}

/// P2P hanya ditawarkan bila alamat relay/tujuan RTSP adalah IPv4 (atau IPv4-mapped): host mengabaikan ping polos dari alamat
/// IPv6 asli dalam sesi p2p, jadi relay yang sendiri berupa IPv6 (jalur "Langsung", LAN IPv6) tidak akan pernah mendapat
/// video bila p2p dinyalakan. Mode uji (`--p2p-address`) dikecualikan: uji loopback memakai `::1` untuk keduanya.
pub fn relay_allows_p2p(relay: IpAddr, test_mode: bool) -> bool {
    test_mode || match relay {
        IpAddr::V4(_) => true,
        IpAddr::V6(v6) => v6.to_ipv4_mapped().is_some(),
    }
}

/// Kandidat host boleh dipakai: global, atau apa saja dalam mode uji.
pub fn host_usable(candidate: &Candidate, test_mode: bool) -> bool {
    test_mode || candidate.is_global()
}

/// Soket UDP dual-stack (`[::]`, `IPV6_V6ONLY=false`): satu soket menerima/mengirim ke relay IPv4 (muncul sebagai alamat
/// IPv4-mapped) dan ke IPv6 langsung. Tak-blok, penyangga terima besar seperti soket biasa.
pub fn dual_stack_socket(recv_buffer: usize) -> Result<UdpSocket, String> {
    use socket2::{Domain, Protocol, Socket as RawSocket, Type};
    let socket = RawSocket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP)).map_err(|e| format!("soket UDP dual-stack: {e}"))?;
    socket.set_only_v6(false).map_err(|e| format!("soket UDP dual-stack: {e}"))?;
    let any: SocketAddr = "[::]:0".parse().map_err(|_| "alamat".to_string())?;
    socket.bind(&any.into()).map_err(|e| format!("soket UDP dual-stack: {e}"))?;
    let _ = socket.set_recv_buffer_size(recv_buffer);
    socket.set_nonblocking(true).map_err(|e| format!("soket UDP dual-stack: {e}"))?;
    Ok(socket.into())
}

/// Alamat tujuan untuk soket dual-stack: IPv4 dikirim sebagai IPv4-mapped (Windows menolak `sockaddr_in` di soket IPv6).
pub fn dual_target(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V4(v4) => SocketAddr::V6(SocketAddrV6::new(v4.ip().to_ipv6_mapped(), v4.port(), 0, 0)),
        v6 => v6,
    }
}

/// Dua alamat sama (IP dan port) setelah dinormalkan; `flowinfo`/`scope_id` tidak ikut dibandingkan.
pub fn same_endpoint(a: SocketAddr, b: SocketAddr) -> bool {
    let (a, b) = (wire::normalize_addr(a), wire::normalize_addr(b));
    a.ip() == b.ip() && a.port() == b.port()
}

// ---------------------------------------------------------------------------------------------------------------------
// Mesin keadaan jalur (murni)

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Video/audio lewat relay; ping polos ke relay.
    Relay,
    /// Masih lewat relay sambil mengirim PROBE ke host.
    Probing,
    /// Video/audio lewat jalur langsung; ping bertanda ke alamat langsung host.
    Direct,
}

/// Perintah dari mesin ke pemanggil.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Kirim PROBE dari soket video dan audio ke kandidat host.
    SendProbes,
    /// Kirim PING bertanda dari kedua soket (perpindahan: 3 kali berjarak 50 ms).
    SendDirectPing,
    /// Baru pindah ke langsung: catat dan mulai jadwal ping bertanda.
    SwitchedToDirect,
    /// Langsung -> relay (alasan untuk log): kembali ke ping polos ke relay segera.
    SwitchedToRelay(&'static str),
    /// Fase probing habis tanpa jawaban di kedua soket; tetap di relay (tidak ada perpindahan jalur nyata).
    ProbeFailed,
    /// 200 ms setelah perpindahan: lupakan "paket hilang" yang muncul karena perpindahan.
    ForgiveLoss,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PathStats {
    /// Detik di jalur langsung (termasuk yang sedang berjalan).
    pub direct_secs: f64,
    /// Perpindahan nyata relay <-> langsung.
    pub switches: u32,
    /// Percobaan probing yang dimulai.
    pub attempts: u32,
    pub direct_now: bool,
}

/// Mesin keadaan jalur. Semua waktu = `Duration` sejak awal sesi stream (nilainya hanya dibandingkan, jadi tes bebas jam).
#[derive(Debug, Clone)]
pub struct PathMachine {
    mode: Mode,
    attempts: u32,
    probe_started: Duration,
    next_probe: Duration,
    ready_video: bool,
    ready_audio: bool,
    retry_at: Duration,
    last_audio: Duration,
    last_video: Duration,
    /// Audio pernah diterima di sesi ini.
    audio_ever: bool,
    /// Video pernah diterima di sesi ini.
    video_ever: bool,
    /// Audio dipakai sebagai tanda hidup. Mati bila host ternyata tidak mengirim audio sama sekali (capture WASAPI gagal):
    /// sesudah satu kali mundur karena "audio berhenti" tanpa pernah ada audio, hanya video yang menjadi tanda hidup,
    /// supaya jalur tidak berkedip tiap 10 detik.
    audio_expected: bool,
    direct_since: Duration,
    direct_total: Duration,
    switches: u32,
    announce_direct: bool,
    burst_left: u8,
    next_burst: Duration,
    forgive_at: Option<Duration>,
}

impl PathMachine {
    /// Mulai langsung dalam fase probing (percobaan pertama) pada waktu `now`: ACK host bisa tiba segera setelah probe pertama
    /// client dan tetap harus dihitung.
    pub fn start(now: Duration) -> PathMachine {
        let mut machine = PathMachine {
            mode: Mode::Relay,
            attempts: 0,
            probe_started: now,
            next_probe: now,
            ready_video: false,
            ready_audio: false,
            retry_at: now,
            last_audio: now,
            last_video: now,
            audio_ever: false,
            video_ever: false,
            audio_expected: true,
            direct_since: now,
            direct_total: Duration::ZERO,
            switches: 0,
            announce_direct: false,
            burst_left: 0,
            next_burst: now,
            forgive_at: None,
        };
        machine.begin_probing(now);
        machine
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    fn begin_probing(&mut self, now: Duration) {
        self.mode = Mode::Probing;
        self.attempts += 1;
        self.probe_started = now;
        self.next_probe = now;
        self.ready_video = false;
        self.ready_audio = false;
    }

    /// ACK sah dari alamat host (kandidat) untuk PROBE KITA terdengar di `socket`: bukti dua arah (PROBE kita sampai ke host
    /// dan jawabannya kembali). PROBE host saja tidak cukup: itu hanya membuktikan host -> kita. Siap di keduanya = pindah.
    pub fn heard(&mut self, now: Duration, socket: Socket) {
        if self.mode != Mode::Probing {
            return;
        }
        match socket {
            Socket::Video => self.ready_video = true,
            Socket::Audio => self.ready_audio = true,
        }
        if self.ready_video && self.ready_audio {
            self.mode = Mode::Direct;
            self.direct_since = now;
            self.last_audio = now; // masa tenggang: audio/video pertama dari jalur baru boleh datang setelah ini
            self.last_video = now;
            self.switches += 1;
            self.announce_direct = true;
            self.burst_left = BURST_COUNT;
            self.next_burst = now;
            self.forgive_at = Some(now + LOSS_GRACE);
        }
    }

    /// Satu paket AUDIO sah (media, bukan p2p) tiba dari sumber mana pun.
    pub fn audio_media(&mut self, now: Duration) {
        self.last_audio = now;
        self.audio_ever = true;
        self.audio_expected = true;
    }

    /// Satu paket VIDEO sah (media, bukan p2p) tiba dari sumber mana pun.
    pub fn video_media(&mut self, now: Duration) {
        self.last_video = now;
        self.video_ever = true;
    }

    pub fn tick(&mut self, now: Duration) -> Vec<Action> {
        let mut actions = Vec::new();
        if self.announce_direct {
            self.announce_direct = false;
            actions.push(Action::SwitchedToDirect);
        }
        if self.mode == Mode::Relay && self.attempts < MAX_ATTEMPTS && now >= self.retry_at {
            self.begin_probing(now);
        }
        match self.mode {
            Mode::Relay => {}
            Mode::Probing => {
                if now >= self.probe_started + PROBE_FOR {
                    self.mode = Mode::Relay;
                    self.retry_at = now + RETRY_EVERY;
                    actions.push(Action::ProbeFailed);
                } else if now >= self.next_probe {
                    self.next_probe = now + PROBE_EVERY;
                    actions.push(Action::SendProbes);
                }
            }
            Mode::Direct => {
                let audio_dead = self.audio_expected && now.saturating_sub(self.last_audio) >= DEAD_AFTER;
                let video_dead = self.video_ever && now.saturating_sub(self.last_video) >= VIDEO_DEAD_AFTER;
                if audio_dead || video_dead {
                    if audio_dead && !self.audio_ever {
                        // Host tidak pernah mengirim audio: jangan jadikan audio tanda hidup lagi di percobaan berikut.
                        self.audio_expected = false;
                    }
                    self.mode = Mode::Relay;
                    self.direct_total += now.saturating_sub(self.direct_since);
                    self.switches += 1;
                    self.retry_at = now + RETRY_EVERY;
                    self.burst_left = 0;
                    self.forgive_at = Some(now + LOSS_GRACE);
                    actions.push(Action::SwitchedToRelay(if audio_dead { "audio dari jalur langsung berhenti" } else { "video dari jalur langsung berhenti" }));
                } else if self.burst_left > 0 && now >= self.next_burst {
                    self.burst_left -= 1;
                    self.next_burst = now + BURST_GAP;
                    actions.push(Action::SendDirectPing);
                }
            }
        }
        if self.forgive_at.is_some_and(|at| now >= at) {
            self.forgive_at = None;
            actions.push(Action::ForgiveLoss);
        }
        actions
    }

    pub fn stats(&self, now: Duration) -> PathStats {
        let running = if self.mode == Mode::Direct { now.saturating_sub(self.direct_since) } else { Duration::ZERO };
        PathStats { direct_secs: (self.direct_total + running).as_secs_f64(), switches: self.switches, attempts: self.attempts, direct_now: self.mode == Mode::Direct }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Perekat ke soket

/// Keadaan p2p satu sesi stream: kunci, kandidat host, penerima/pengirim per soket, dan mesin jalur.
pub struct Runtime {
    host: Candidate,
    video_rx: Receiver,
    audio_rx: Receiver,
    video_tx: Sender,
    audio_tx: Sender,
    machine: PathMachine,
    drop_after: Option<Duration>,
    first_direct: Option<Duration>,
}

impl Runtime {
    /// `rikey` = kunci sesi (sama dengan yang dipakai host); `host` = kandidat dari DESCRIBE.
    pub fn new(rikey: &[u8; 16], host: Candidate, drop_after: Option<Duration>, now: Duration) -> Runtime {
        let key = P2pKey::derive(rikey);
        Runtime {
            host,
            video_rx: Receiver::new(key.clone(), Direction::HostToClient, Socket::Video),
            audio_rx: Receiver::new(key.clone(), Direction::HostToClient, Socket::Audio),
            video_tx: Sender::new(key.clone(), Direction::ClientToHost, Socket::Video),
            audio_tx: Sender::new(key, Direction::ClientToHost, Socket::Audio),
            machine: PathMachine::start(now),
            drop_after,
            first_direct: None,
        }
    }

    pub fn mode(&self) -> Mode {
        self.machine.mode()
    }

    pub fn stats(&self, now: Duration) -> PathStats {
        self.machine.stats(now)
    }

    fn host_addr(&self, which: Socket) -> SocketAddr {
        SocketAddr::V6(match which {
            Socket::Video => self.host.video,
            Socket::Audio => self.host.audio,
        })
    }

    /// Jalankan jam mesin; pemanggil menangani aksi logging/jadwal, tetapi pengiriman PROBE/PING dikerjakan di sini.
    pub fn tick(&mut self, now: Duration, video: &UdpSocket, audio: &UdpSocket) -> Vec<Action> {
        let actions = self.machine.tick(now);
        for action in &actions {
            match action {
                Action::SendProbes => {
                    let _ = video.send_to(&self.video_tx.make(Kind::Probe), self.host_addr(Socket::Video));
                    let _ = audio.send_to(&self.audio_tx.make(Kind::Probe), self.host_addr(Socket::Audio));
                }
                Action::SendDirectPing => {
                    self.send_ping(Socket::Video, video);
                    self.send_ping(Socket::Audio, audio);
                }
                Action::SwitchedToDirect => {
                    self.first_direct.get_or_insert(now);
                }
                _ => {}
            }
        }
        actions
    }

    /// Ping bertanda ke alamat langsung host dari `socket` (pengganti ping polos ke relay).
    pub fn send_ping(&mut self, which: Socket, socket: &UdpSocket) {
        let packet = match which {
            Socket::Video => self.video_tx.make(Kind::Ping),
            Socket::Audio => self.audio_tx.make(Kind::Ping),
        };
        let _ = socket.send_to(&packet, self.host_addr(which));
    }

    /// Satu datagram yang baru dibaca dari `socket` (`which`). `true` = media biasa, lanjutkan ke VideoLoss/depacketizer
    /// atau AudioDepacketizer seperti biasa; `false` = paket p2p (sudah ditangani) atau dibuang: JANGAN diproses lagi.
    pub fn datagram(&mut self, which: Socket, socket: &UdpSocket, src: SocketAddr, data: &[u8], now: Duration) -> bool {
        let from_host = same_endpoint(src, self.host_addr(which));
        // Uji mundur: setelah N detik langsung, semua yang datang dari alamat langsung host dibuang (probe, ack, media).
        if from_host {
            if let (Some(after), Some(first)) = (self.drop_after, self.first_direct) {
                if now >= first + after {
                    return false;
                }
            }
        }
        let class = match which {
            Socket::Video => self.video_rx.classify(data),
            Socket::Audio => self.audio_rx.classify(data),
        };
        match class {
            Class::Media => {
                match which {
                    Socket::Audio => self.machine.audio_media(now),
                    Socket::Video => self.machine.video_media(now),
                }
                true
            }
            Class::Replay => false,
            Class::P2p(packet) => {
                match packet.kind {
                    Kind::Probe => {
                        // Balas ACK ke alamat pengirim (juga membuka lubang di router kita).
                        let ack = match which {
                            Socket::Video => self.video_tx.make(Kind::Ack),
                            Socket::Audio => self.audio_tx.make(Kind::Ack),
                        };
                        let _ = socket.send_to(&ack, src);
                        // Sengaja TIDAK menandai siap: PROBE host hanya bukti host -> kita; tunggu ACK untuk PROBE kita.
                    }
                    Kind::Ack => {
                        if from_host {
                            self.machine.heard(now, which);
                        }
                    }
                    // Host tidak mengirim PING ke client; abaikan.
                    Kind::Ping => {}
                }
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn probes_every_200ms_for_five_seconds_then_gives_up() {
        let mut m = PathMachine::start(ms(0));
        assert_eq!(m.mode(), Mode::Probing);
        let mut probes = 0;
        let mut failed_at = None;
        let mut t = 0;
        while t <= 6000 {
            for a in m.tick(ms(t)) {
                match a {
                    Action::SendProbes => probes += 1,
                    Action::ProbeFailed => failed_at = Some(t),
                    other => panic!("aksi tak terduga {other:?}"),
                }
            }
            t += 10;
        }
        assert_eq!(probes, 25, "0, 200, ... 4800 ms");
        assert_eq!(failed_at, Some(5000));
        assert_eq!(m.mode(), Mode::Relay);
        assert_eq!(m.stats(ms(6000)).switches, 0, "gagal probing bukan perpindahan jalur");
    }

    #[test]
    fn needs_both_sockets_to_go_direct() {
        let mut m = PathMachine::start(ms(0));
        m.tick(ms(0));
        m.heard(ms(100), Socket::Video);
        assert_eq!(m.mode(), Mode::Probing, "video saja belum cukup");
        m.heard(ms(120), Socket::Video);
        assert_eq!(m.mode(), Mode::Probing);
        m.heard(ms(300), Socket::Audio);
        assert_eq!(m.mode(), Mode::Direct);
        let actions = m.tick(ms(300));
        assert_eq!(actions[0], Action::SwitchedToDirect);
        assert!(actions.contains(&Action::SendDirectPing), "ping pertama langsung");
    }

    #[test]
    fn switch_sends_three_pings_50ms_apart() {
        let mut m = PathMachine::start(ms(0));
        m.heard(ms(10), Socket::Video);
        m.heard(ms(10), Socket::Audio);
        let mut pings = Vec::new();
        for t in 10..400 {
            m.audio_media(ms(t)); // audio mengalir
            if m.tick(ms(t)).contains(&Action::SendDirectPing) {
                pings.push(t);
            }
        }
        assert_eq!(pings, vec![10, 60, 110]);
    }

    #[test]
    fn falls_back_after_one_second_without_audio_and_ignores_video() {
        let mut m = PathMachine::start(ms(0));
        m.heard(ms(0), Socket::Video);
        m.heard(ms(0), Socket::Audio);
        m.tick(ms(0));
        m.audio_media(ms(500));
        // Video tidak dipakai sebagai tanda hidup: tidak ada panggilan, hanya audio terakhir (500 ms) yang dihitung.
        assert!(!m.tick(ms(1499)).iter().any(|a| matches!(a, Action::SwitchedToRelay(_))));
        let actions = m.tick(ms(1500));
        assert!(actions.iter().any(|a| matches!(a, Action::SwitchedToRelay(_))), "{actions:?}");
        assert_eq!(m.mode(), Mode::Relay);
        let stats = m.stats(ms(1500));
        assert_eq!((stats.switches, stats.direct_now), (2, false));
        assert!((stats.direct_secs - 1.5).abs() < 1e-9);
    }

    #[test]
    fn retries_no_sooner_than_ten_seconds_and_at_most_five_attempts() {
        let mut m = PathMachine::start(ms(0));
        let mut starts = vec![0u64];
        let mut t = 0u64;
        let mut last_mode = m.mode();
        // Tidak ada yang menjawab: probing 5 dtk, jeda 10 dtk, dan seterusnya.
        while t < 200_000 {
            m.tick(ms(t));
            if last_mode != Mode::Probing && m.mode() == Mode::Probing {
                starts.push(t);
            }
            last_mode = m.mode();
            t += 100;
        }
        assert_eq!(m.stats(ms(t)).attempts, 5, "maksimum 5 percobaan per sesi");
        assert_eq!(starts.len(), 5);
        for pair in starts.windows(2) {
            assert!(pair[1] - pair[0] >= 15_000, "5 dtk probing + 10 dtk jeda: {starts:?}");
        }
    }

    #[test]
    fn retry_after_fallback_can_go_direct_again_and_clears_old_readiness() {
        let mut m = PathMachine::start(ms(0));
        m.heard(ms(0), Socket::Video);
        m.heard(ms(0), Socket::Audio);
        m.tick(ms(0));
        m.tick(ms(1000)); // tanpa audio -> mundur
        assert_eq!(m.mode(), Mode::Relay);
        let early = m.tick(ms(10_999));
        assert!(!early.contains(&Action::SendProbes) && m.mode() == Mode::Relay, "belum 10 detik");
        let actions = m.tick(ms(11_000));
        assert!(actions.contains(&Action::SendProbes));
        assert_eq!(m.mode(), Mode::Probing);
        m.heard(ms(11_050), Socket::Audio);
        assert_eq!(m.mode(), Mode::Probing, "kesiapan percobaan lama sudah dihapus: video belum terdengar");
        m.heard(ms(11_060), Socket::Video);
        assert_eq!(m.mode(), Mode::Direct);
        assert_eq!(m.stats(ms(11_060)).switches, 3);
    }

    #[test]
    fn loss_is_forgiven_200ms_after_each_switch() {
        let mut m = PathMachine::start(ms(0));
        m.heard(ms(1000), Socket::Video);
        m.heard(ms(1000), Socket::Audio);
        let early = m.tick(ms(1100));
        assert!(!early.contains(&Action::ForgiveLoss));
        m.audio_media(ms(1190));
        assert!(m.tick(ms(1200)).contains(&Action::ForgiveLoss));
        assert!(!m.tick(ms(1300)).contains(&Action::ForgiveLoss), "sekali per perpindahan");
        // Mundur juga memicu jendela yang sama.
        let down = m.tick(ms(2300));
        assert!(down.iter().any(|a| matches!(a, Action::SwitchedToRelay(_))));
        assert!(m.tick(ms(2500)).contains(&Action::ForgiveLoss));
    }

    #[test]
    fn video_silence_with_healthy_audio_falls_back_only_after_video_was_seen() {
        let mut m = PathMachine::start(ms(0));
        m.heard(ms(0), Socket::Video);
        m.heard(ms(0), Socket::Audio);
        m.tick(ms(0));
        // Video tidak pernah terlihat di sesi ini (mis. host memang tanpa video): audio hidup = tetap langsung.
        for t in (100..10_000).step_by(100) {
            m.audio_media(ms(t));
            assert!(!m.tick(ms(t)).iter().any(|a| matches!(a, Action::SwitchedToRelay(_))), "t={t}");
        }
        assert_eq!(m.mode(), Mode::Direct);

        // Video pernah mengalir lalu berhenti, audio tetap hidup: mundur setelah 3 detik, bukan 1.
        let mut m = PathMachine::start(ms(0));
        m.heard(ms(0), Socket::Video);
        m.heard(ms(0), Socket::Audio);
        m.tick(ms(0));
        m.video_media(ms(500));
        let mut fell = None;
        for t in (500..6000).step_by(50) {
            m.audio_media(ms(t));
            for a in m.tick(ms(t)) {
                if let Action::SwitchedToRelay(why) = a {
                    fell = Some((t, why));
                }
            }
            if fell.is_some() {
                break;
            }
        }
        let (at, why) = fell.expect("harus mundur");
        assert_eq!(at, 3500, "3 detik sejak video terakhir (500 ms)");
        assert!(why.contains("video"), "{why}");
        assert_eq!(m.mode(), Mode::Relay);
    }

    #[test]
    fn healthy_video_and_audio_never_fall_back() {
        let mut m = PathMachine::start(ms(0));
        m.heard(ms(0), Socket::Video);
        m.heard(ms(0), Socket::Audio);
        for t in (0..20_000).step_by(20) {
            m.audio_media(ms(t));
            m.video_media(ms(t));
            assert!(!m.tick(ms(t)).iter().any(|a| matches!(a, Action::SwitchedToRelay(_))));
        }
    }

    #[test]
    fn host_without_audio_flaps_at_most_once_then_video_is_the_liveness_signal() {
        let mut m = PathMachine::start(ms(0));
        // Percobaan 1: langsung, tanpa audio sama sekali -> mundur setelah 1 detik (video mengalir).
        m.heard(ms(0), Socket::Video);
        m.heard(ms(0), Socket::Audio);
        let mut t = 0;
        while m.mode() == Mode::Direct {
            m.video_media(ms(t));
            m.tick(ms(t));
            t += 50;
        }
        assert_eq!(t, 1050, "mundur sekali karena audio tidak ada");
        // Percobaan 2 (>= 10 dtk kemudian): audio tidak lagi jadi tanda hidup; video yang mengalir menahannya di langsung.
        while m.mode() != Mode::Probing {
            m.video_media(ms(t));
            m.tick(ms(t));
            t += 50;
        }
        m.heard(ms(t), Socket::Video);
        m.heard(ms(t), Socket::Audio);
        let switched = m.stats(ms(t)).switches;
        let end = t + 30_000;
        while t < end {
            m.video_media(ms(t));
            assert!(!m.tick(ms(t)).iter().any(|a| matches!(a, Action::SwitchedToRelay(_))), "t={t}: tanpa audio, video hidup cukup");
            t += 50;
        }
        assert_eq!((m.mode(), m.stats(ms(t)).switches), (Mode::Direct, switched));
        // Video juga berhenti -> mundur (setelah 3 detik).
        let stopped = t;
        while m.mode() == Mode::Direct {
            m.tick(ms(t));
            t += 50;
        }
        assert!(t - stopped >= 3000 && t - stopped <= 3100, "{}", t - stopped);
    }

    #[test]
    fn audio_ever_heard_keeps_audio_as_a_liveness_signal() {
        let mut m = PathMachine::start(ms(0));
        m.audio_media(ms(0));
        m.heard(ms(0), Socket::Video);
        m.heard(ms(0), Socket::Audio);
        m.tick(ms(1000)); // audio berhenti -> mundur
        assert_eq!(m.mode(), Mode::Relay);
        m.tick(ms(11_000));
        m.heard(ms(11_050), Socket::Video);
        m.heard(ms(11_050), Socket::Audio);
        assert_eq!(m.mode(), Mode::Direct);
        m.tick(ms(12_100));
        assert_eq!(m.mode(), Mode::Relay, "audio pernah ada: tetap tanda hidup");
    }

    #[test]
    fn heard_outside_probing_is_ignored() {
        let mut m = PathMachine::start(ms(0));
        m.tick(ms(5000)); // probing habis -> relay
        assert_eq!(m.mode(), Mode::Relay);
        m.heard(ms(5100), Socket::Video);
        m.heard(ms(5100), Socket::Audio);
        assert_eq!(m.mode(), Mode::Relay);
    }

    #[test]
    fn dual_target_maps_ipv4_only() {
        let v4: SocketAddr = "203.0.113.10:47998".parse().unwrap();
        let mapped = dual_target(v4);
        assert!(wire::is_mapped_v4(&mapped));
        assert_eq!(wire::normalize_addr(mapped), v4);
        let v6: SocketAddr = "[2402:1::1]:48000".parse().unwrap();
        assert_eq!(dual_target(v6), v6);
        assert!(same_endpoint(mapped, v4));
        assert!(!same_endpoint(v4, "203.0.113.10:47999".parse().unwrap()));
    }

    #[test]
    fn own_address_is_off_by_default_and_test_address_overrides() {
        assert_eq!(own_address(&P2pOptions::default()), None);
        let options = P2pOptions { enabled: true, address: Some(Ipv6Addr::LOCALHOST), drop_direct_after: None };
        assert_eq!(own_address(&options), Some((Ipv6Addr::LOCALHOST, true)));
        // Tanpa timpa, hasil deteksi (bila ada) selalu global.
        if let Some((addr, test)) = own_address(&P2pOptions { enabled: true, ..Default::default() }) {
            assert!(!test && wire::is_global_ipv6(&addr));
        }
    }

    #[test]
    fn p2p_is_offered_only_when_the_relay_itself_is_ipv4() {
        let v4: IpAddr = "203.0.113.10".parse().unwrap();
        let mapped: IpAddr = "::ffff:203.0.113.10".parse().unwrap();
        let v6: IpAddr = "2402:1::1".parse().unwrap();
        assert!(relay_allows_p2p(v4, false) && relay_allows_p2p(mapped, false));
        assert!(!relay_allows_p2p(v6, false), "relay IPv6 asli: host akan membuang ping polos kita");
        assert!(relay_allows_p2p(v6, true), "mode uji loopback boleh");
    }

    #[test]
    fn host_candidate_must_be_global_outside_test_mode() {
        let global = Candidate::parse("v=[2402:1::1]:48000;a=[2402:1::1]:48002").unwrap();
        let loopback = Candidate::parse("v=[::1]:48000;a=[::1]:48002").unwrap();
        assert!(host_usable(&global, false) && !host_usable(&loopback, false) && host_usable(&loopback, true));
    }

    // --- Uji demux dengan soket loopback IPv6 sungguhan (dilewati bila IPv6 loopback tidak ada) ---

    fn pair() -> Option<(UdpSocket, UdpSocket)> {
        let a = UdpSocket::bind("[::1]:0").ok()?;
        let b = UdpSocket::bind("[::1]:0").ok()?;
        for s in [&a, &b] {
            s.set_read_timeout(Some(ms(500))).ok()?;
        }
        Some((a, b))
    }

    fn v6(addr: SocketAddr) -> SocketAddrV6 {
        match addr {
            SocketAddr::V6(a) => a,
            _ => panic!("harus IPv6"),
        }
    }

    #[test]
    fn p2p_packets_never_reach_media_and_probe_gets_an_ack() {
        let Some((client_video, host_video)) = pair() else { return };
        let Some((client_audio, host_audio)) = pair() else { return };
        let rikey = [7u8; 16];
        let host = Candidate { video: v6(host_video.local_addr().unwrap()), audio: v6(host_audio.local_addr().unwrap()) };
        let mut runtime = Runtime::new(&rikey, host, None, ms(0));

        // Sisi host (tiruan): Sender arah host -> client memakai kunci yang sama.
        let key = P2pKey::derive(&rikey);
        let mut host_video_tx = Sender::new(key.clone(), Direction::HostToClient, Socket::Video);
        let mut host_audio_tx = Sender::new(key.clone(), Direction::HostToClient, Socket::Audio);
        let mut buf = [0u8; 2048];

        // PROBE dari host ke soket video client.
        let probe = host_video_tx.make(Kind::Probe);
        let src = host_video.local_addr().unwrap();
        assert!(!runtime.datagram(Socket::Video, &client_video, src, &probe, ms(10)), "paket p2p bukan media");
        let (n, from) = host_video.recv_from(&mut buf).expect("harus ada ACK");
        assert_eq!(n, wire::PROBE_LEN);
        assert!(same_endpoint(from, client_video.local_addr().unwrap()));
        let ack = wire::open(&key, Direction::ClientToHost, Socket::Video, &buf[..n]).unwrap();
        assert_eq!(ack.kind, Kind::Ack);

        // Ulang paket yang sama (anti-ulang): dibuang tanpa ACK baru dan tanpa jadi media.
        assert!(!runtime.datagram(Socket::Video, &client_video, src, &probe, ms(11)));
        host_video.set_read_timeout(Some(ms(100))).unwrap();
        assert!(host_video.recv_from(&mut buf).is_err(), "replay tidak dijawab");

        // PROBE host (di kedua soket) hanya dibalas ACK: belum bukti client -> host, jadi belum langsung siap.
        assert_eq!(runtime.mode(), Mode::Probing);
        let probe_a = host_audio_tx.make(Kind::Probe);
        assert!(!runtime.datagram(Socket::Audio, &client_audio, host_audio.local_addr().unwrap(), &probe_a, ms(20)));
        assert_eq!(runtime.mode(), Mode::Probing, "PROBE host saja tidak cukup");
        // ACK host untuk PROBE client di kedua soket = bukti dua arah -> langsung.
        assert!(!runtime.datagram(Socket::Video, &client_video, src, &host_video_tx.make(Kind::Ack), ms(21)));
        assert_eq!(runtime.mode(), Mode::Probing, "audio belum");
        assert!(!runtime.datagram(Socket::Audio, &client_audio, host_audio.local_addr().unwrap(), &host_audio_tx.make(Kind::Ack), ms(22)));
        assert_eq!(runtime.mode(), Mode::Direct);

        // Media (panjang lain atau tag salah) lewat apa adanya; paket 25 byte dengan tag salah tetap media.
        let rtp = vec![0x80u8; 40];
        assert!(runtime.datagram(Socket::Audio, &client_audio, host_audio.local_addr().unwrap(), &rtp, ms(30)));
        let fake = vec![1u8; wire::PROBE_LEN];
        assert!(runtime.datagram(Socket::Video, &client_video, src, &fake, ms(30)), "tag GCM salah = media biasa");
    }

    #[test]
    fn probe_from_a_stranger_is_acked_but_does_not_mark_ready() {
        let Some((client_video, host_video)) = pair() else { return };
        let Some((_client_audio, host_audio)) = pair() else { return };
        let Ok(stranger) = UdpSocket::bind("[::1]:0") else { return };
        let rikey = [9u8; 16];
        let host = Candidate { video: v6(host_video.local_addr().unwrap()), audio: v6(host_audio.local_addr().unwrap()) };
        let mut runtime = Runtime::new(&rikey, host, None, ms(0));
        let key = P2pKey::derive(&rikey);
        let mut tx = Sender::new(key, Direction::HostToClient, Socket::Video);
        let probe = tx.make(Kind::Probe);
        assert!(!runtime.datagram(Socket::Video, &client_video, stranger.local_addr().unwrap(), &probe, ms(1)));
        assert_eq!(runtime.mode(), Mode::Probing);
        assert!(!runtime.machine.ready_video, "bukan dari alamat kandidat host");
    }

    #[test]
    fn host_probe_alone_never_marks_ready_but_its_ack_does() {
        let Some((client_video, host_video)) = pair() else { return };
        let Some((client_audio, host_audio)) = pair() else { return };
        let rikey = [5u8; 16];
        let host = Candidate { video: v6(host_video.local_addr().unwrap()), audio: v6(host_audio.local_addr().unwrap()) };
        let mut runtime = Runtime::new(&rikey, host, None, ms(0));
        let key = P2pKey::derive(&rikey);
        let mut vtx = Sender::new(key.clone(), Direction::HostToClient, Socket::Video);
        let mut atx = Sender::new(key, Direction::HostToClient, Socket::Audio);
        let (vsrc, asrc) = (host_video.local_addr().unwrap(), host_audio.local_addr().unwrap());
        runtime.datagram(Socket::Video, &client_video, vsrc, &vtx.make(Kind::Probe), ms(1));
        runtime.datagram(Socket::Audio, &client_audio, asrc, &atx.make(Kind::Probe), ms(1));
        runtime.tick(ms(2), &client_video, &client_audio);
        assert_eq!(runtime.mode(), Mode::Probing);
        runtime.datagram(Socket::Video, &client_video, vsrc, &vtx.make(Kind::Ack), ms(3));
        runtime.datagram(Socket::Audio, &client_audio, asrc, &atx.make(Kind::Ack), ms(3));
        runtime.tick(ms(4), &client_video, &client_audio);
        assert_eq!(runtime.mode(), Mode::Direct);
    }

    #[test]
    fn test_drop_discards_everything_from_the_direct_host_after_the_delay() {
        let Some((client_video, host_video)) = pair() else { return };
        let Some((client_audio, host_audio)) = pair() else { return };
        let rikey = [3u8; 16];
        let host = Candidate { video: v6(host_video.local_addr().unwrap()), audio: v6(host_audio.local_addr().unwrap()) };
        let mut runtime = Runtime::new(&rikey, host, Some(secs(2)), ms(0));
        let key = P2pKey::derive(&rikey);
        let mut vtx = Sender::new(key.clone(), Direction::HostToClient, Socket::Video);
        let mut atx = Sender::new(key, Direction::HostToClient, Socket::Audio);
        let (vsrc, asrc) = (host_video.local_addr().unwrap(), host_audio.local_addr().unwrap());
        runtime.datagram(Socket::Video, &client_video, vsrc, &vtx.make(Kind::Ack), ms(100));
        runtime.datagram(Socket::Audio, &client_audio, asrc, &atx.make(Kind::Ack), ms(100));
        runtime.tick(ms(100), &client_video, &client_audio);
        assert_eq!(runtime.mode(), Mode::Direct);
        let rtp = vec![0x80u8; 40];
        assert!(runtime.datagram(Socket::Audio, &client_audio, asrc, &rtp, ms(2000)), "belum 2 detik sejak langsung siap");
        assert!(!runtime.datagram(Socket::Audio, &client_audio, asrc, &rtp, ms(2100)), "sesudah itu dibuang");
        // Sumber lain (relay) tidak dibuang.
        let relay: SocketAddr = "[::ffff:127.0.0.1]:47999".parse().unwrap();
        assert!(runtime.datagram(Socket::Audio, &client_audio, relay, &rtp, ms(2100)));
    }
}
