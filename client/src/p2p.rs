//! Jalur langsung IPv6 untuk video dan audio (P2P tahap 1) dan kanal kontrol ENet (tahap 2), sisi client. MATI bawaan: baru
//! berlaku bila client dijalankan dengan `--p2p`, punya IPv6 global, dan host menawarkan atribut SDP `x-cgi-p2p` di DESCRIBE.
//! RTSP dan HTTP tetap lewat alamat relay. Kontrol ikut pindah HANYA bila host juga menawarkan kandidat kontrol (kunci `c=`);
//! tanpa itu kontrol tetap di relay seperti tahap 1. Format kawat ada di `proto::p2p`.
//!
//! Aturan kontrol: kontrol langsung hanya bila video/audio sedang `Direct` DAN "kontrol siap" (ACK kontrol sah dari alamat
//! kontrol langsung host). Keluar dari `Direct` (mundur otomatis, pemain mematikan jalur, audio/video mati) = kontrol kembali
//! ke relay pada tick yang sama. Kontrol juga mundur sendiri (dan menunda 10 detik) bila alamat langsung diam > 1,2 detik.
//! Isi modul ini:
//! - `PathMachine`: mesin keadaan MURNI (waktu masuk sebagai `Duration`, aksi keluar sebagai `Action`), tanpa soket.
//! - `Runtime`: perekat ke soket (demux paket p2p, balas ACK, kirim PROBE dan PING bertanda).
//! - alat kecil: deteksi IPv6 sendiri, soket dual-stack, pemetaan alamat.

use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cgi_stream_common::path_socket::PathHandle;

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
/// Kontrol langsung mundur sendiri bila tidak ada datagram sah dari alamat langsung host selama ini (lalu ditunda `RETRY_EVERY`).
pub const CONTROL_DEAD_AFTER: Duration = Duration::from_millis(1200);
/// Selama kontrol langsung, PING(Control) bertanda tiap ini (host mengikuti pengirimnya selama ping terakhir < 1,5 detik).
pub const CONTROL_PING_EVERY: Duration = Duration::from_millis(500);
/// Selama kontrol langsung, satu PING(Control) bertanda ke alamat RELAY tiap ini: menjaga pemetaan NAT rumah pemain dan conntrack
/// relay tetap hidup, supaya alamat virtual V di host (alamat sumber relay saat connect) masih benar ketika kontrol mundur ke relay.
pub const CONTROL_RELAY_KEEPALIVE: Duration = Duration::from_secs(5);
/// Kegagalan kontrol langsung (diam > `CONTROL_DEAD_AFTER`) yang ditoleransi per sesi; sesudahnya kontrol dikunci ke relay.
pub const MAX_CONTROL_FAILURES: u32 = 3;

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
    /// `--test-p2p-toggle S1,S2,...` (uji): detik-detik setelah stream mulai saat pintasan ganti jalur "ditekan" otomatis.
    pub test_toggle_at: Vec<Duration>,
}

/// Permintaan pemain (Ctrl+Alt+Shift+P) untuk mengganti jalur langsung/relay. Dipasang oleh jendela, diambil loop sesi.
static TOGGLE_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Minta penggantian jalur (dipanggil penangan pintasan di jendela).
pub fn request_toggle() {
    TOGGLE_REQUESTED.store(true, Ordering::SeqCst);
}

/// Ambil (dan hapus) permintaan penggantian jalur; `true` sekali per permintaan.
pub fn take_toggle() -> bool {
    TOGGLE_REQUESTED.swap(false, Ordering::SeqCst)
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
    /// Pemain menyalakan jalur langsung lagi: percobaan baru dimulai (PROBE dikirim pada tick berikutnya).
    ProbingByPlayer,
    /// Kontrol belum siap padahal video/audio sudah langsung: kirim PROBE(Control) lagi (ke relay lalu alamat langsung).
    SendControlProbes,
    /// Kirim PING(Control) bertanda ke alamat kontrol langsung host (perpindahan: 3 kali berjarak 50 ms, lalu tiap 500 ms).
    SendControlPing,
    /// Selama kontrol langsung: PING(Control) bertanda ke alamat relay kontrol (penjaga pemetaan NAT/conntrack jalur relay).
    SendControlRelayPing,
    /// Kontrol pindah ke jalur langsung (video/audio langsung DAN kontrol siap).
    ControlDirect,
    /// Kontrol kembali ke relay seketika (alasan untuk log).
    ControlRelay(&'static str),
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
    /// Percobaan sejak batas terakhir (batas `MAX_ATTEMPTS`); di-reset saat pemain menyalakan jalur langsung.
    attempts: u32,
    /// Semua percobaan di sesi ini (untuk ringkasan).
    attempts_total: u32,
    /// Pemain mengizinkan jalur langsung (Ctrl+Alt+Shift+P). Mati = tidak pernah memulai probing.
    enabled: bool,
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
    /// Host menawarkan kandidat kontrol dan soket kontrol client siap: kontrol boleh ikut pindah.
    control_supported: bool,
    /// ACK kontrol sah dari alamat kontrol langsung host sudah terdengar di percobaan ini.
    ready_control: bool,
    /// Kontrol sedang lewat jalur langsung.
    control_direct: bool,
    /// Sebelum waktu ini kontrol tidak boleh pindah ke langsung (penundaan setelah kontrol langsung mati).
    control_blocked_until: Duration,
    /// Batas PROBE(Control) tambahan saat video/audio sudah langsung tetapi kontrol belum siap.
    ctrl_probe_until: Duration,
    next_ctrl_probe: Duration,
    ctrl_burst_left: u8,
    ctrl_next_burst: Duration,
    ctrl_next_ping: Duration,
    ctrl_next_relay_ping: Duration,
    /// Berapa kali kontrol langsung gagal di sesi ini; mencapai `MAX_CONTROL_FAILURES` = kontrol tetap relay sampai sesi usai.
    control_failures: u32,
}

impl PathMachine {
    /// Mulai langsung dalam fase probing (percobaan pertama) pada waktu `now`: ACK host bisa tiba segera setelah probe pertama
    /// client dan tetap harus dihitung.
    pub fn start(now: Duration) -> PathMachine {
        PathMachine::start_with(now, false)
    }

    /// Seperti `start`; `control` = kontrol ikut dikelola mesin (tanpa itu perilakunya persis tahap 1).
    pub fn start_with(now: Duration, control: bool) -> PathMachine {
        let mut machine = PathMachine {
            mode: Mode::Relay,
            attempts: 0,
            attempts_total: 0,
            enabled: true,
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
            control_supported: control,
            ready_control: false,
            control_direct: false,
            control_blocked_until: Duration::ZERO,
            ctrl_probe_until: Duration::ZERO,
            next_ctrl_probe: now,
            ctrl_burst_left: 0,
            ctrl_next_burst: now,
            ctrl_next_ping: now,
            ctrl_next_relay_ping: now,
            control_failures: 0,
        };
        machine.begin_probing(now);
        machine
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Kontrol sedang lewat jalur langsung.
    pub fn control_direct(&self) -> bool {
        self.control_direct
    }

    pub fn control_supported(&self) -> bool {
        self.control_supported
    }

    /// Aktifkan pengelolaan kontrol (dipanggil sebelum tick pertama, setelah soket kontrol dan kandidat host diketahui).
    pub fn set_control_supported(&mut self, on: bool) {
        self.control_supported = on;
    }

    /// ACK kontrol sah dari alamat kontrol langsung host terdengar (bukti dua arah: PROBE kita sampai dan jawabannya kembali).
    /// Diabaikan di luar probing/langsung dan selama penundaan setelah kontrol langsung mati.
    pub fn heard_control(&mut self, now: Duration) {
        if self.control_supported && !self.control_locked() && self.mode != Mode::Relay && now >= self.control_blocked_until {
            self.ready_control = true;
        }
    }

    /// Kontrol langsung diam terlalu lama (> `CONTROL_DEAD_AFTER`): kembali ke relay dan tunda percobaan `RETRY_EVERY`.
    pub fn control_failed(&mut self, now: Duration) -> Option<Action> {
        if !self.control_direct {
            return None;
        }
        self.control_direct = false;
        self.ready_control = false;
        self.control_failures += 1;
        self.control_blocked_until = now + RETRY_EVERY;
        self.ctrl_probe_until = self.control_blocked_until + PROBE_FOR;
        self.next_ctrl_probe = self.control_blocked_until;
        self.ctrl_burst_left = 0;
        if self.control_locked() {
            // Tanpa batas, jalur yang menjatuhkan datagram ENet besar (PMTU) akan berkedip tiap ~12 dtk selama sesi.
            self.ctrl_probe_until = Duration::ZERO;
            return Some(Action::ControlRelay("kontrol langsung gagal berulang, tetap di relay"));
        }
        Some(Action::ControlRelay("kontrol langsung tidak menjawab"))
    }

    /// Kontrol sudah gagal `MAX_CONTROL_FAILURES` kali: tetap relay untuk sisa sesi.
    pub fn control_locked(&self) -> bool {
        self.control_failures >= MAX_CONTROL_FAILURES
    }

    /// Samakan jalur kontrol dengan keadaan video/audio: langsung hanya bila `Direct` + kontrol siap; selain itu relay.
    fn sync_control(&mut self, now: Duration) -> Vec<Action> {
        let want = self.control_supported && !self.control_locked() && self.mode == Mode::Direct && self.ready_control && now >= self.control_blocked_until;
        if want && !self.control_direct {
            self.control_direct = true;
            self.ctrl_burst_left = BURST_COUNT;
            self.ctrl_next_burst = now;
            self.ctrl_next_ping = now + CONTROL_PING_EVERY;
            self.ctrl_next_relay_ping = now;
            vec![Action::ControlDirect]
        } else if !want && self.control_direct {
            self.control_direct = false;
            self.ctrl_burst_left = 0;
            if self.mode != Mode::Direct {
                self.ready_control = false;
            }
            vec![Action::ControlRelay("video/audio kembali ke relay")]
        } else {
            Vec::new()
        }
    }

    fn begin_probing(&mut self, now: Duration) {
        self.mode = Mode::Probing;
        self.attempts += 1;
        self.attempts_total += 1;
        self.probe_started = now;
        self.next_probe = now;
        self.ready_video = false;
        self.ready_audio = false;
        self.ready_control = false;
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
            Socket::Control => unreachable!("soket kontrol ditangani PathSocket, bukan soket media"),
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
            self.ctrl_probe_until = now + PROBE_FOR;
            self.next_ctrl_probe = now;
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

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Langsung -> relay: hitung perpindahan dan waktu langsung, jadwalkan percobaan berikut, maafkan paket hilang.
    fn fall_back(&mut self, now: Duration, reason: &'static str) -> Action {
        self.mode = Mode::Relay;
        self.direct_total += now.saturating_sub(self.direct_since);
        self.switches += 1;
        self.retry_at = now + RETRY_EVERY;
        self.burst_left = 0;
        self.forgive_at = Some(now + LOSS_GRACE);
        self.ready_control = false;
        Action::SwitchedToRelay(reason)
    }

    /// Pemain mengizinkan (`on`) atau melarang jalur langsung. Larangan dari Direct = pindah ke relay (dihitung sebagai
    /// perpindahan); dari Probing = batal ke relay; selama dilarang `tick` tidak pernah memulai probing. Izin = jumlah
    /// percobaan di-reset lalu probing langsung dimulai.
    pub fn set_enabled(&mut self, now: Duration, on: bool) -> Vec<Action> {
        let mut actions = self.set_enabled_inner(now, on);
        actions.extend(self.sync_control(now));
        actions
    }

    fn set_enabled_inner(&mut self, now: Duration, on: bool) -> Vec<Action> {
        if on == self.enabled {
            return Vec::new();
        }
        self.enabled = on;
        if !on {
            return match self.mode {
                Mode::Direct => vec![self.fall_back(now, "dimatikan pemain")],
                Mode::Probing => {
                    self.mode = Mode::Relay;
                    self.ready_video = false;
                    self.ready_audio = false;
                    self.ready_control = false;
                    vec![Action::SwitchedToRelay("dimatikan pemain")]
                }
                Mode::Relay => Vec::new(),
            };
        }
        self.attempts = 0;
        if self.mode == Mode::Relay {
            self.begin_probing(now);
        }
        vec![Action::ProbingByPlayer]
    }

    /// Tekanan Ctrl+Alt+Shift+P: arahnya mengikuti jalur yang TAMPIL di panel, bukan bendera `enabled`. Langsung -> relay
    /// (dimatikan); selain itu (relay, termasuk setelah mundur otomatis atau percobaan habis) -> coba langsung sekarang.
    /// Sedang probing = sudah dalam perjalanan ke langsung, jadi tidak diapa-apakan.
    pub fn toggle(&mut self, now: Duration) -> Vec<Action> {
        let mut actions = self.toggle_inner(now);
        actions.extend(self.sync_control(now));
        actions
    }

    fn toggle_inner(&mut self, now: Duration) -> Vec<Action> {
        match self.mode {
            Mode::Direct => self.set_enabled(now, false),
            Mode::Probing => {
                self.enabled = true;
                Vec::new()
            }
            Mode::Relay if !self.enabled => self.set_enabled(now, true),
            Mode::Relay => {
                self.attempts = 0;
                self.begin_probing(now);
                vec![Action::ProbingByPlayer]
            }
        }
    }

    pub fn tick(&mut self, now: Duration) -> Vec<Action> {
        let mut actions = Vec::new();
        if self.announce_direct {
            self.announce_direct = false;
            actions.push(Action::SwitchedToDirect);
        }
        if self.mode == Mode::Relay && self.enabled && self.attempts < MAX_ATTEMPTS && now >= self.retry_at {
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
                    actions.push(self.fall_back(now, if audio_dead { "audio dari jalur langsung berhenti" } else { "video dari jalur langsung berhenti" }));
                } else {
                    if self.burst_left > 0 && now >= self.next_burst {
                        self.burst_left -= 1;
                        self.next_burst = now + BURST_GAP;
                        actions.push(Action::SendDirectPing);
                    }
                    // Kontrol belum siap padahal video/audio sudah langsung (PROBE kontrol lebih awal tidak terjawab): coba lagi
                    // selama `PROBE_FOR` (PROBE di fase probing hanya jalan sampai video/audio siap).
                    if self.control_supported && !self.control_locked() && !self.ready_control && now >= self.control_blocked_until && now < self.ctrl_probe_until && now >= self.next_ctrl_probe {
                        self.next_ctrl_probe = now + PROBE_EVERY;
                        actions.push(Action::SendControlProbes);
                    }
                }
            }
        }
        // Kontrol mengikuti video/audio pada tick yang sama (mundur = relay seketika), lalu jadwal ping bertanda kontrol.
        actions.extend(self.sync_control(now));
        if self.control_direct {
            if now >= self.ctrl_next_relay_ping {
                self.ctrl_next_relay_ping = now + CONTROL_RELAY_KEEPALIVE;
                actions.push(Action::SendControlRelayPing);
            }
            if self.ctrl_burst_left > 0 {
                if now >= self.ctrl_next_burst {
                    self.ctrl_burst_left -= 1;
                    self.ctrl_next_burst = now + BURST_GAP;
                    actions.push(Action::SendControlPing);
                }
            } else if now >= self.ctrl_next_ping {
                self.ctrl_next_ping = now + CONTROL_PING_EVERY;
                actions.push(Action::SendControlPing);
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
        PathStats { direct_secs: (self.direct_total + running).as_secs_f64(), switches: self.switches, attempts: self.attempts_total, direct_now: self.mode == Mode::Direct }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Perekat ke soket

/// Keadaan p2p satu sesi stream: kunci, kandidat host, penerima/pengirim per soket, dan mesin jalur.
pub struct Runtime {
    host: Candidate,
    key: P2pKey,
    video_rx: Receiver,
    audio_rx: Receiver,
    video_tx: Sender,
    audio_tx: Sender,
    machine: PathMachine,
    drop_after: Option<Duration>,
    first_direct: Option<Duration>,
    /// Alamat relay host untuk video/audio (tujuan ping polos). PROBE bertanda juga dikirim ke sini supaya host tahu client
    /// ingin jalur langsung lagi dan membuka lubang di router-nya, walau alamat langsung sudah lama tidak dikirimi apa pun.
    relay: Option<(SocketAddr, SocketAddr)>,
    /// Kanal kontrol di jalur langsung (tahap 2); `None` = kontrol selalu di relay.
    control: Option<ControlPath>,
}

/// Keadaan bersama antara `Runtime` (loop sesi) dan penyaring paket di `PathSocket` (thread ENet = thread yang sama, tetapi
/// dipegang lewat kunci karena `Demux` harus `Send`).
struct ControlShared {
    rx: Receiver,
    tx: Sender,
    /// Alamat kontrol langsung host (dinormalkan).
    host: SocketAddr,
    /// Salinan soket kontrol untuk mengirim PROBE/ACK/PING bertanda (soket yang sama dengan milik ENet).
    udp: UdpSocket,
    /// ACK kontrol sah dari alamat langsung host sudah terdengar (diambil `Runtime::tick`).
    acked: bool,
    /// Uji: buang semua paket kontrol dari alamat langsung host.
    gate: Arc<AtomicBool>,
}

struct ControlPath {
    shared: Arc<Mutex<ControlShared>>,
    /// Alamat relay kontrol (tujuan ENet saat relay; PROBE bertanda juga dikirim ke sini).
    relay: SocketAddr,
    host: SocketAddr,
    handle: Option<PathHandle>,
    gate: Arc<AtomicBool>,
}

impl ControlShared {
    fn send(&self, packet: &[u8], to: SocketAddr) {
        let _ = self.udp.send_to(packet, dual_target(to));
    }
}

impl ControlPath {
    /// PROBE(Control): relay DULU (penghitung lebih kecil), langsung SESUDAHNYA; alasan sama dengan video/audio.
    fn probe(&self) {
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let packet = shared.tx.make(Kind::Probe);
        shared.send(&packet, self.relay);
        let packet = shared.tx.make(Kind::Probe);
        shared.send(&packet, self.host);
    }

    fn ping(&self) {
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let packet = shared.tx.make(Kind::Ping);
        shared.send(&packet, self.host);
    }

    /// PING(Control) ke alamat relay: host mengabaikannya (bukan alamat IPv6 asli), tetapi lalu lintasnya menjaga jalur relay hidup.
    fn ping_relay(&self) {
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let packet = shared.tx.make(Kind::Ping);
        shared.send(&packet, self.relay);
    }

    fn take_ack(&self) -> bool {
        std::mem::take(&mut self.shared.lock().unwrap_or_else(|e| e.into_inner()).acked)
    }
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
            audio_tx: Sender::new(key.clone(), Direction::ClientToHost, Socket::Audio),
            key,
            machine: PathMachine::start(now),
            drop_after,
            first_direct: None,
            relay: None,
            control: None,
        }
    }

    /// Nyalakan kontrol di jalur langsung. `udp` = soket kontrol dual-stack (port lokalnya sudah diumumkan di ANNOUNCE),
    /// `relay` = alamat relay kontrol yang disambung ENet. Hanya bila host menawarkan kandidat kontrol (`c=`); kalau tidak
    /// `None`/tidak berbuat apa-apa dan kontrol tetap di relay. Hasilnya diserahkan ke `ControlLink::connect_with`; sesudah
    /// tersambung panggil `attach_path`.
    pub fn enable_control(&mut self, udp: UdpSocket, relay: SocketAddr) -> Option<crate::control::ControlAttach> {
        let host = SocketAddr::V6(self.host.control?);
        let sender = udp.try_clone().ok()?;
        let key = self.key.clone();
        let gate = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Mutex::new(ControlShared {
            rx: Receiver::new(key.clone(), Direction::HostToClient, Socket::Control),
            tx: Sender::new(key, Direction::ClientToHost, Socket::Control),
            host: wire::normalize_addr(host),
            udp: sender,
            acked: false,
            gate: gate.clone(),
        }));
        let demux_state = shared.clone();
        let demux: cgi_stream_common::path_socket::Demux = Box::new(move |src, data| control_datagram(&demux_state, src, data));
        self.control = Some(ControlPath { shared, relay: wire::normalize_addr(relay), host, handle: None, gate: gate.clone() });
        self.machine.set_control_supported(true);
        Some(crate::control::ControlAttach { udp, demux, gate })
    }

    /// Sambungkan pegangan jalur dari `ControlLink` (sesudah ENet tersambung).
    pub fn attach_path(&mut self, handle: PathHandle) {
        if let Some(control) = self.control.as_mut() {
            control.handle = Some(handle);
        }
    }

    /// Kontrol sedang lewat jalur langsung (untuk panel statistik dan ping ENet).
    pub fn control_is_direct(&self) -> bool {
        self.machine.control_direct()
    }

    /// Tes: tandai audio hidup supaya mesin tidak mundur karena audio.
    #[cfg(test)]
    fn audio_media_for_test(&mut self, now: Duration) {
        self.machine.audio_media(now);
        self.machine.video_media(now);
    }

    /// Terapkan aksi kontrol dari mesin ke `PathSocket`/soket kontrol.
    fn apply_control(&mut self, actions: &[Action]) {
        let Some(control) = self.control.as_ref() else { return };
        for action in actions {
            match action {
                Action::SendControlProbes => control.probe(),
                Action::SendControlPing => control.ping(),
                Action::SendControlRelayPing => control.ping_relay(),
                // TTL panjang: kembali ke relay selalu eksplisit (`clear_direct`), bukan karena waktu.
                Action::ControlDirect => {
                    if let Some(handle) = &control.handle {
                        handle.set_direct(control.host, Duration::from_secs(3600));
                    }
                }
                Action::ControlRelay(_) => {
                    if let Some(handle) = &control.handle {
                        handle.clear_direct();
                    }
                }
                _ => {}
            }
        }
    }

    /// Alamat relay host (sama dengan `video_target`/`audio_target` sesi, sudah dipetakan untuk soket dual-stack).
    pub fn set_relay(&mut self, video: SocketAddr, audio: SocketAddr) {
        self.relay = Some((video, audio));
    }

    pub fn enabled(&self) -> bool {
        self.machine.enabled()
    }

    /// Pemain mengganti jalur (lihat `PathMachine::set_enabled`). Pemanggil menangani log dan ping polos ke relay.
    pub fn set_enabled(&mut self, now: Duration, on: bool) -> Vec<Action> {
        let actions = self.machine.set_enabled(now, on);
        self.apply_control(&actions);
        actions
    }

    /// Tekanan pintasan ganti jalur (lihat `PathMachine::toggle`).
    pub fn toggle(&mut self, now: Duration) -> Vec<Action> {
        let actions = self.machine.toggle(now);
        self.apply_control(&actions);
        actions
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
            Socket::Control => unreachable!("soket kontrol ditangani PathSocket, bukan soket media"),
        })
    }

    /// Jalankan jam mesin; pemanggil menangani aksi logging/jadwal, tetapi pengiriman PROBE/PING dikerjakan di sini.
    pub fn tick(&mut self, now: Duration, video: &UdpSocket, audio: &UdpSocket) -> Vec<Action> {
        // Kontrol: ACK sah dari alamat langsung host = siap; uji buang paket langsung; diam > 1,2 dtk = kembali ke relay.
        let mut early = Vec::new();
        if let Some(control) = self.control.as_ref() {
            if control.take_ack() {
                self.machine.heard_control(now);
            }
            if let (Some(after), Some(first)) = (self.drop_after, self.first_direct) {
                if now >= first + after {
                    control.gate.store(true, Ordering::Relaxed);
                }
            }
            if self.machine.control_direct() && control.handle.as_ref().and_then(|h| h.direct_silence()).is_some_and(|silence| silence > CONTROL_DEAD_AFTER) {
                early.extend(self.machine.control_failed(now));
            }
        }
        let mut actions = self.machine.tick(now);
        actions.splice(0..0, early);
        for action in &actions {
            match action {
                Action::SendProbes => {
                    // PROBE bertanda juga lewat relay yang masih hidup: host membalas ACK dan mengirim PROBE ke kandidat kita.
                    // URUTAN PENTING: relay DULU (penghitung lebih kecil), langsung SESUDAHNYA (lebih besar). Jendela anti-ulang
                    // host hanya menerima penghitung naik; bila PROBE relay yang lebih cepat tiba, PROBE langsung tetap lolos,
                    // dan bila PROBE langsung yang lebih cepat, PROBE relay hanya jadi ulangan yang tidak berbahaya.
                    if let Some((relay_video, relay_audio)) = self.relay {
                        let _ = video.send_to(&self.video_tx.make(Kind::Probe), relay_video);
                        let _ = audio.send_to(&self.audio_tx.make(Kind::Probe), relay_audio);
                    }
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
        // PROBE kontrol ikut tiap PROBE video/audio (juga ke relay kontrol: host membuka lubang ke kandidat kontrol kita).
        if actions.contains(&Action::SendProbes) {
            if let Some(control) = self.control.as_ref() {
                control.probe();
            }
        }
        self.apply_control(&actions);
        actions
    }

    /// Ping bertanda ke alamat langsung host dari `socket` (pengganti ping polos ke relay).
    pub fn send_ping(&mut self, which: Socket, socket: &UdpSocket) {
        let packet = match which {
            Socket::Video => self.video_tx.make(Kind::Ping),
            Socket::Audio => self.audio_tx.make(Kind::Ping),
            Socket::Control => unreachable!("soket kontrol ditangani PathSocket, bukan soket media"),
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
            Socket::Control => unreachable!("soket kontrol ditangani PathSocket, bukan soket media"),
        };
        match class {
            Class::Media => {
                match which {
                    Socket::Audio => self.machine.audio_media(now),
                    Socket::Video => self.machine.video_media(now),
                    Socket::Control => unreachable!("soket kontrol ditangani PathSocket, bukan soket media"),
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
                            Socket::Control => unreachable!("soket kontrol ditangani PathSocket, bukan soket media"),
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

/// Penyaring paket kontrol di `PathSocket` (dipanggil untuk datagram sepanjang PROBE_LEN). `true` = paket p2p, sudah ditangani
/// (bukan milik ENet). PROBE dibalas ACK ke pengirimnya; ACK dari alamat kontrol langsung host = "kontrol siap". PROBE tidak
/// pernah menandai siap (hanya bukti host -> kita).
fn control_datagram(state: &Mutex<ControlShared>, src: SocketAddr, data: &[u8]) -> bool {
    let mut shared = state.lock().unwrap_or_else(|e| e.into_inner());
    let from_host = same_endpoint(src, shared.host);
    // Uji mundur: paket kontrol dari alamat langsung host dibuang (tidak dibalas, tidak dihitung).
    if from_host && shared.gate.load(Ordering::Relaxed) {
        return true;
    }
    match shared.rx.classify(data) {
        Class::Media => false,
        Class::Replay => true,
        Class::P2p(packet) => {
            match packet.kind {
                Kind::Probe => {
                    let ack = shared.tx.make(Kind::Ack);
                    shared.send(&ack, src);
                }
                Kind::Ack if from_host => shared.acked = true,
                Kind::Ack | Kind::Ping => {}
            }
            true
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
        let options = P2pOptions { enabled: true, address: Some(Ipv6Addr::LOCALHOST), drop_direct_after: None, ..Default::default() };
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
        let host = Candidate { video: v6(host_video.local_addr().unwrap()), audio: v6(host_audio.local_addr().unwrap()), control: None };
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
        let host = Candidate { video: v6(host_video.local_addr().unwrap()), audio: v6(host_audio.local_addr().unwrap()), control: None };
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
        let host = Candidate { video: v6(host_video.local_addr().unwrap()), audio: v6(host_audio.local_addr().unwrap()), control: None };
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
        let host = Candidate { video: v6(host_video.local_addr().unwrap()), audio: v6(host_audio.local_addr().unwrap()), control: None };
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

    #[test]
    fn disabling_from_direct_goes_to_relay_counts_a_switch_and_never_retries() {
        let mut m = PathMachine::start(ms(0));
        m.heard(ms(0), Socket::Video);
        m.heard(ms(0), Socket::Audio);
        m.tick(ms(0));
        m.audio_media(ms(2000));
        let actions = m.set_enabled(ms(2000), false);
        assert_eq!(actions, vec![Action::SwitchedToRelay("dimatikan pemain")]);
        assert_eq!(m.mode(), Mode::Relay);
        let stats = m.stats(ms(2000));
        assert_eq!((stats.switches, stats.direct_now), (2, false));
        assert!((stats.direct_secs - 2.0).abs() < 1e-9, "waktu langsung dicatat");
        // Maafkan paket hilang 200 ms kemudian, tetapi tidak ada probing walau jauh melewati RETRY_EVERY.
        let mut t = 2000;
        while t < 120_000 {
            let actions = m.tick(ms(t));
            assert!(!actions.contains(&Action::SendProbes) && m.mode() == Mode::Relay, "t={t}: tidak boleh mencoba lagi saat dimatikan");
            t += 100;
        }
        assert_eq!(m.stats(ms(t)).attempts, 1);
        // Mematikan lagi tidak berbuat apa-apa.
        assert!(m.set_enabled(ms(t), false).is_empty());
    }

    #[test]
    fn disabling_while_probing_goes_to_relay_without_a_switch() {
        let mut m = PathMachine::start(ms(0));
        m.heard(ms(10), Socket::Video);
        let actions = m.set_enabled(ms(100), false);
        assert_eq!(actions, vec![Action::SwitchedToRelay("dimatikan pemain")]);
        assert_eq!(m.mode(), Mode::Relay);
        assert_eq!(m.stats(ms(100)).switches, 0);
        // ACK yang datang terlambat tidak menghidupkan jalur langsung.
        m.heard(ms(120), Socket::Video);
        m.heard(ms(120), Socket::Audio);
        assert_eq!(m.mode(), Mode::Relay);
        assert!(!m.tick(ms(200)).contains(&Action::SendProbes));
    }

    #[test]
    fn enabling_resets_attempts_and_starts_probing_at_once() {
        let mut m = PathMachine::start(ms(0));
        // Habiskan semua percobaan tanpa jawaban.
        let mut t = 0;
        while t < 200_000 {
            m.tick(ms(t));
            t += 100;
        }
        assert_eq!((m.attempts, m.mode()), (MAX_ATTEMPTS, Mode::Relay));
        assert!(m.set_enabled(ms(t), false).is_empty(), "sudah relay: tidak ada aksi");
        let actions = m.set_enabled(ms(t), true);
        assert_eq!(actions, vec![Action::ProbingByPlayer]);
        assert_eq!((m.mode(), m.attempts), (Mode::Probing, 1), "batas percobaan di-reset");
        assert_eq!(m.stats(ms(t)).attempts, MAX_ATTEMPTS + 1, "ringkasan tetap menghitung semua percobaan");
        assert!(m.tick(ms(t)).contains(&Action::SendProbes), "probe pertama langsung");
        m.heard(ms(t + 50), Socket::Video);
        m.heard(ms(t + 50), Socket::Audio);
        assert_eq!(m.mode(), Mode::Direct);
        // Menyalakan saat sudah nyala tidak berbuat apa-apa.
        assert!(m.set_enabled(ms(t + 60), true).is_empty());
    }

    #[test]
    fn toggle_flag_is_taken_once_per_request() {
        assert!(!take_toggle());
        request_toggle();
        request_toggle();
        assert!(take_toggle());
        assert!(!take_toggle());
    }

    #[test]
    fn probes_also_go_to_the_relay_but_an_ack_from_the_relay_never_marks_ready() {
        let Some((client_video, host_video)) = pair() else { return };
        let Some((client_audio, host_audio)) = pair() else { return };
        let Some((relay_video, _)) = pair() else { return };
        let Some((relay_audio, _)) = pair() else { return };
        let rikey = [11u8; 16];
        let host = Candidate { video: v6(host_video.local_addr().unwrap()), audio: v6(host_audio.local_addr().unwrap()), control: None };
        let mut runtime = Runtime::new(&rikey, host, None, ms(0));
        runtime.set_relay(relay_video.local_addr().unwrap(), relay_audio.local_addr().unwrap());
        let key = P2pKey::derive(&rikey);
        let mut vtx = Sender::new(key.clone(), Direction::HostToClient, Socket::Video);
        let mut atx = Sender::new(key.clone(), Direction::HostToClient, Socket::Audio);

        // Tick pertama: PROBE bertanda tiba di alamat langsung DAN di alamat relay.
        runtime.tick(ms(0), &client_video, &client_audio);
        let mut buf = [0u8; 2048];
        for (socket, direction_socket) in [(&host_video, Socket::Video), (&relay_video, Socket::Video), (&host_audio, Socket::Audio), (&relay_audio, Socket::Audio)] {
            let (n, _) = socket.recv_from(&mut buf).expect("PROBE harus tiba");
            let probe = wire::open(&key, Direction::ClientToHost, direction_socket, &buf[..n]).expect("PROBE bertanda sah");
            assert_eq!(probe.kind, Kind::Probe);
        }

        // ACK sah dari alamat RELAY (kunci benar) tidak menandai siap, di kedua soket.
        let relay_v = relay_video.local_addr().unwrap();
        let relay_a = relay_audio.local_addr().unwrap();
        assert!(!runtime.datagram(Socket::Video, &client_video, relay_v, &vtx.make(Kind::Ack), ms(5)));
        assert!(!runtime.datagram(Socket::Audio, &client_audio, relay_a, &atx.make(Kind::Ack), ms(5)));
        runtime.tick(ms(6), &client_video, &client_audio);
        assert_eq!(runtime.mode(), Mode::Probing, "ACK dari relay bukan bukti jalur langsung");
        // ACK dari alamat langsung tetap bekerja.
        runtime.datagram(Socket::Video, &client_video, host_video.local_addr().unwrap(), &vtx.make(Kind::Ack), ms(7));
        runtime.datagram(Socket::Audio, &client_audio, host_audio.local_addr().unwrap(), &atx.make(Kind::Ack), ms(7));
        runtime.tick(ms(8), &client_video, &client_audio);
        assert_eq!(runtime.mode(), Mode::Direct);
    }

    #[test]
    fn runtime_disable_stops_probes_and_enable_probes_again() {
        let Some((client_video, host_video)) = pair() else { return };
        let Some((client_audio, host_audio)) = pair() else { return };
        let host = Candidate { video: v6(host_video.local_addr().unwrap()), audio: v6(host_audio.local_addr().unwrap()), control: None };
        let mut runtime = Runtime::new(&[1u8; 16], host, None, ms(0));
        assert!(runtime.enabled());
        assert!(!runtime.set_enabled(ms(10), false).is_empty());
        assert!(!runtime.enabled() && runtime.mode() == Mode::Relay);
        assert!(!runtime.tick(ms(20_000), &client_video, &client_audio).contains(&Action::SendProbes));
        runtime.set_enabled(ms(20_000), true);
        assert!(runtime.tick(ms(20_000), &client_video, &client_audio).contains(&Action::SendProbes));
        host_video.set_read_timeout(Some(ms(200))).unwrap();
        let mut buf = [0u8; 64];
        assert!(host_video.recv_from(&mut buf).is_ok(), "PROBE ke alamat langsung host");
    }

    #[test]
    fn direct_probe_survives_the_relay_probe_arriving_first() {
        let Some((client_video, host_video)) = pair() else { return };
        let Some((client_audio, host_audio)) = pair() else { return };
        let Some((relay_video, _)) = pair() else { return };
        let Some((relay_audio, _)) = pair() else { return };
        let rikey = [13u8; 16];
        let host = Candidate { video: v6(host_video.local_addr().unwrap()), audio: v6(host_audio.local_addr().unwrap()), control: None };
        let mut runtime = Runtime::new(&rikey, host, None, ms(0));
        runtime.set_relay(relay_video.local_addr().unwrap(), relay_audio.local_addr().unwrap());
        runtime.tick(ms(0), &client_video, &client_audio);
        let key = P2pKey::derive(&rikey);
        let mut buf = [0u8; 2048];
        for (direct, relay, socket) in [(&host_video, &relay_video, Socket::Video), (&host_audio, &relay_audio, Socket::Audio)] {
            let (n, _) = relay.recv_from(&mut buf).expect("PROBE relay");
            let via_relay = buf[..n].to_vec();
            let (n, _) = direct.recv_from(&mut buf).expect("PROBE langsung");
            let via_direct = buf[..n].to_vec();
            // Sisi host tiruan: PROBE relay tiba LEBIH DULU daripada PROBE langsung.
            let mut rx = Receiver::new(key.clone(), Direction::ClientToHost, socket);
            assert!(matches!(rx.classify(&via_relay), Class::P2p(_)));
            assert!(matches!(rx.classify(&via_direct), Class::P2p(_)), "PROBE langsung harus tetap lolos walau relay lebih cepat");
        }
    }

    #[test]
    fn toggle_follows_the_shown_path_not_the_enabled_flag() {
        // Langsung -> dimatikan -> dinyalakan lagi.
        let mut m = PathMachine::start(ms(0));
        m.heard(ms(10), Socket::Video);
        m.heard(ms(10), Socket::Audio);
        assert_eq!(m.mode(), Mode::Direct);
        assert_eq!(m.toggle(ms(100)), vec![Action::SwitchedToRelay("dimatikan pemain")]);
        assert!(!m.enabled());
        assert_eq!(m.toggle(ms(200)), vec![Action::ProbingByPlayer]);
        assert_eq!(m.mode(), Mode::Probing);
        // Sedang probing: tekan P tidak membatalkan.
        assert!(m.toggle(ms(250)).is_empty());
        assert!(m.enabled() && m.mode() == Mode::Probing);
        // Percobaan habis (enabled tetap true, tampil "Relay"): satu tekanan langsung mencoba lagi.
        let mut t = 300;
        while t < 200_000 {
            m.tick(ms(t));
            t += 100;
        }
        assert_eq!((m.attempts, m.mode(), m.enabled()), (MAX_ATTEMPTS, Mode::Relay, true));
        assert_eq!(m.toggle(ms(t)), vec![Action::ProbingByPlayer]);
        assert_eq!((m.mode(), m.attempts), (Mode::Probing, 1));
        assert!(m.tick(ms(t)).contains(&Action::SendProbes));
        // Mundur otomatis (enabled true) lalu P: coba langsung tanpa menunggu jadwal ulang.
        m.heard(ms(t + 10), Socket::Video);
        m.heard(ms(t + 10), Socket::Audio);
        assert_eq!(m.mode(), Mode::Direct);
        m.tick(ms(t + 20_000)); // audio/video mati -> relay otomatis
        assert_eq!((m.mode(), m.enabled()), (Mode::Relay, true));
        assert_eq!(m.toggle(ms(t + 20_001)), vec![Action::ProbingByPlayer]);
        assert_eq!(m.mode(), Mode::Probing);
    }

    // --- Kontrol di jalur langsung (tahap 2) ---

    /// Mesin dengan kontrol, video/audio langsung pada `at`.
    fn direct_with_control(at: u64) -> PathMachine {
        let mut m = PathMachine::start_with(ms(0), true);
        m.heard(ms(at), Socket::Video);
        m.heard(ms(at), Socket::Audio);
        assert_eq!(m.mode(), Mode::Direct);
        m
    }

    fn has(actions: &[Action], wanted: Action) -> bool {
        actions.contains(&wanted)
    }

    fn falls_back(actions: &[Action]) -> bool {
        actions.iter().any(|a| matches!(a, Action::SwitchedToRelay(_)))
    }

    #[test]
    fn control_never_goes_direct_without_being_ready() {
        let mut m = direct_with_control(100);
        let mut t = 100;
        while t < 4000 {
            m.audio_media(ms(t));
            m.video_media(ms(t));
            let actions = m.tick(ms(t));
            assert!(!has(&actions, Action::ControlDirect) && !m.control_direct(), "t={t}: video/audio langsung saja tidak cukup");
            t += 50;
        }
        m.heard_control(ms(t));
        let actions = m.tick(ms(t));
        assert!(has(&actions, Action::ControlDirect) && m.control_direct(), "{actions:?}");
    }

    #[test]
    fn control_ready_while_probing_goes_direct_on_the_tick_video_and_audio_do() {
        let mut m = PathMachine::start_with(ms(0), true);
        m.heard_control(ms(50));
        assert_eq!(m.mode(), Mode::Probing);
        assert!(!has(&m.tick(ms(60)), Action::ControlDirect), "video/audio belum langsung");
        m.heard(ms(100), Socket::Video);
        m.heard(ms(100), Socket::Audio);
        let actions = m.tick(ms(100));
        assert!(has(&actions, Action::SwitchedToDirect) && has(&actions, Action::ControlDirect), "{actions:?}");
    }

    #[test]
    fn control_pings_three_times_50ms_apart_then_every_500ms_while_direct() {
        let mut m = direct_with_control(0);
        m.heard_control(ms(0));
        let mut pings = Vec::new();
        for t in 0..2300 {
            m.audio_media(ms(t));
            m.video_media(ms(t));
            if m.tick(ms(t)).contains(&Action::SendControlPing) {
                pings.push(t);
            }
        }
        assert_eq!(pings, vec![0, 50, 100, 500, 1000, 1500, 2000]);
    }

    #[test]
    fn control_follows_video_and_audio_back_to_the_relay_on_the_same_tick() {
        let mut m = direct_with_control(0);
        m.heard_control(ms(0));
        m.tick(ms(0));
        assert!(m.control_direct());
        // Audio mati -> video/audio mundur DAN kontrol relay pada tick yang sama.
        let actions = m.tick(ms(1000));
        assert!(falls_back(&actions) && actions.iter().any(|a| matches!(a, Action::ControlRelay(_))), "{actions:?}");
        assert!(!m.control_direct());
        // Sesudahnya tidak ada ping kontrol lagi.
        let mut t = 1000;
        while t < 4000 {
            assert!(!has(&m.tick(ms(t)), Action::SendControlPing), "t={t}");
            t += 50;
        }
    }

    #[test]
    fn player_toggle_and_disable_move_control_to_the_relay_together_with_media() {
        let mut m = direct_with_control(0);
        m.heard_control(ms(0));
        m.tick(ms(0));
        let actions = m.toggle(ms(100));
        assert_eq!(actions, vec![Action::SwitchedToRelay("dimatikan pemain"), Action::ControlRelay("video/audio kembali ke relay")]);
        assert!(!m.control_direct());
        // Dinyalakan lagi: kesiapan kontrol lama TIDAK terbawa; harus ACK baru.
        assert_eq!(m.toggle(ms(200)), vec![Action::ProbingByPlayer]);
        m.heard(ms(250), Socket::Video);
        m.heard(ms(250), Socket::Audio);
        assert!(!has(&m.tick(ms(250)), Action::ControlDirect), "kontrol belum siap lagi");
        m.heard_control(ms(300));
        assert!(has(&m.tick(ms(300)), Action::ControlDirect));
        assert!(m.set_enabled(ms(400), false).contains(&Action::ControlRelay("video/audio kembali ke relay")));
    }

    #[test]
    fn silent_direct_control_falls_back_and_waits_ten_seconds_before_trying_again() {
        let mut m = direct_with_control(0);
        m.heard_control(ms(0));
        m.tick(ms(0));
        assert_eq!(m.control_failed(ms(1300)), Some(Action::ControlRelay("kontrol langsung tidak menjawab")));
        assert!(!m.control_direct());
        assert_eq!(m.control_failed(ms(1301)), None, "sudah relay");
        // Video/audio tetap langsung selama itu (hanya kontrol yang mundur).
        let mut t = 1300;
        let mut probes = 0;
        while t < 11_300 {
            m.audio_media(ms(t));
            m.video_media(ms(t));
            let actions = m.tick(ms(t));
            assert!(!falls_back(&actions) && !has(&actions, Action::ControlDirect), "t={t}");
            probes += actions.iter().filter(|a| **a == Action::SendControlProbes).count();
            m.heard_control(ms(t)); // ACK yang tiba selama penundaan diabaikan
            t += 50;
        }
        assert_eq!(probes, 0, "tidak memprobe selama penundaan");
        // Setelah 10 detik: probe lagi (200 ms sekali, maks 5 detik); ACK baru -> kontrol langsung lagi.
        let mut after = Vec::new();
        while t < 16_400 {
            m.audio_media(ms(t));
            m.video_media(ms(t));
            if m.tick(ms(t)).contains(&Action::SendControlProbes) {
                after.push(t);
            }
            t += 50;
        }
        assert_eq!(after.len(), 25, "{after:?}");
        assert_eq!(after[0], 11_300);
        m.heard_control(ms(t));
        assert!(has(&m.tick(ms(t)), Action::ControlDirect));
    }

    #[test]
    fn late_control_ack_is_probed_for_five_seconds_after_media_went_direct() {
        let mut m = direct_with_control(1000);
        let mut probes = 0;
        let mut t = 1000;
        while t < 8000 {
            m.audio_media(ms(t));
            m.video_media(ms(t));
            if m.tick(ms(t)).contains(&Action::SendControlProbes) {
                probes += 1;
            }
            t += 20;
        }
        assert_eq!(probes, 25, "PROBE kontrol tiap 200 ms selama 5 detik sejak video/audio langsung");
    }

    #[test]
    fn machine_without_control_support_never_emits_control_actions() {
        let mut m = PathMachine::start(ms(0));
        m.heard_control(ms(0));
        m.heard(ms(10), Socket::Video);
        m.heard(ms(10), Socket::Audio);
        m.heard_control(ms(10));
        let mut t = 10;
        while t < 3000 {
            m.audio_media(ms(t));
            for action in m.tick(ms(t)) {
                assert!(!matches!(action, Action::ControlDirect | Action::ControlRelay(_) | Action::SendControlPing | Action::SendControlRelayPing | Action::SendControlProbes), "{action:?}");
            }
            t += 50;
        }
        assert!(!m.control_direct() && !m.control_supported());
    }

    #[test]
    fn direct_control_keeps_the_relay_path_warm_every_five_seconds_and_only_while_direct() {
        let mut m = direct_with_control(0);
        // Di relay (kontrol belum langsung) tidak ada penjaga relay: jalur itu dipakai ENet sendiri.
        for t in (0..400).step_by(50) {
            m.audio_media(ms(t));
            m.video_media(ms(t));
            assert!(!has(&m.tick(ms(t)), Action::SendControlRelayPing), "t={t}");
        }
        m.heard_control(ms(400));
        let mut at = Vec::new();
        let mut t = 400;
        while t < 20_000 {
            m.audio_media(ms(t));
            m.video_media(ms(t));
            if m.tick(ms(t)).contains(&Action::SendControlRelayPing) {
                at.push(t);
            }
            t += 50;
        }
        assert!(m.control_direct());
        assert_eq!(at, vec![400, 5400, 10_400, 15_400], "satu di saat pindah, lalu tiap 5 detik");
        // Kembali ke relay: berhenti seketika.
        m.toggle(ms(t));
        for u in (t..t + 12_000).step_by(50) {
            assert!(!has(&m.tick(ms(u)), Action::SendControlRelayPing), "u={u}");
        }
    }

    #[test]
    fn control_is_locked_to_the_relay_after_three_direct_failures() {
        let mut m = direct_with_control(0);
        let mut t = 0u64;
        for failure in 1..=MAX_CONTROL_FAILURES {
            m.audio_media(ms(t));
            m.video_media(ms(t));
            m.heard_control(ms(t));
            assert!(has(&m.tick(ms(t)), Action::ControlDirect), "kegagalan ke-{failure}: harus sempat langsung");
            t += 1300;
            let reason = match m.control_failed(ms(t)) {
                Some(Action::ControlRelay(reason)) => reason,
                other => panic!("{other:?}"),
            };
            if failure < MAX_CONTROL_FAILURES {
                assert_eq!(reason, "kontrol langsung tidak menjawab");
                assert!(!m.control_locked());
                t += RETRY_EVERY.as_millis() as u64;
            } else {
                assert_eq!(reason, "kontrol langsung gagal berulang, tetap di relay");
                assert!(m.control_locked());
            }
        }
        // Dikunci: tidak ada PROBE kontrol dan ACK tidak membuatnya langsung lagi, walau video/audio tetap langsung.
        for u in (t..t + 60_000).step_by(50) {
            m.audio_media(ms(u));
            m.video_media(ms(u));
            m.heard_control(ms(u));
            let actions = m.tick(ms(u));
            assert!(!has(&actions, Action::ControlDirect) && !has(&actions, Action::SendControlProbes) && !has(&actions, Action::SendControlRelayPing), "u={u}: {actions:?}");
        }
        assert_eq!(m.mode(), Mode::Direct);
        assert!(!m.control_direct());
    }

    #[test]
    fn control_ack_is_ignored_while_on_the_relay() {
        let mut m = PathMachine::start_with(ms(0), true);
        m.tick(ms(5000)); // probing habis -> relay
        assert_eq!(m.mode(), Mode::Relay);
        m.heard_control(ms(5100));
        m.heard(ms(5100), Socket::Video);
        m.heard(ms(5100), Socket::Audio);
        assert_eq!(m.mode(), Mode::Relay);
        assert!(!m.control_direct());
    }

    // --- Kontrol di atas soket sungguhan (loopback IPv6) ---

    /// Runtime + PathSocket dengan kontrol; `host_ctl` = soket kontrol host tiruan, `relay_ctl` = tujuan relay tiruan.
    struct ControlRig {
        runtime: Runtime,
        client_video: UdpSocket,
        client_audio: UdpSocket,
        host_video: UdpSocket,
        host_audio: UdpSocket,
        host_ctl: UdpSocket,
        relay_ctl: UdpSocket,
        client_ctl: SocketAddr,
        path: cgi_stream_common::path_socket::PathSocket,
        handle: PathHandle,
        key: P2pKey,
        /// Pengirim kontrol host tiruan (penghitung naik terus, seperti host sungguhan).
        host_tx: Sender,
    }

    fn control_rig(drop_after: Option<Duration>) -> Option<ControlRig> {
        let (client_video, host_video) = pair()?;
        let (client_audio, host_audio) = pair()?;
        let (host_ctl, relay_ctl) = pair()?;
        let rikey = [21u8; 16];
        let host = Candidate { video: v6(host_video.local_addr().ok()?), audio: v6(host_audio.local_addr().ok()?), control: Some(v6(host_ctl.local_addr().ok()?)) };
        let mut runtime = Runtime::new(&rikey, host, drop_after, ms(0));
        let ctl = dual_stack_socket(64 * 1024).ok()?;
        let client_ctl: SocketAddr = format!("[::1]:{}", ctl.local_addr().ok()?.port()).parse().ok()?;
        let relay_addr = relay_ctl.local_addr().ok()?;
        let attach = runtime.enable_control(ctl, relay_addr)?;
        let (path, handle) = cgi_stream_common::path_socket::PathSocket::new(attach.udp, Some(wire::normalize_addr(relay_addr)), Some(attach.demux)).ok()?;
        runtime.attach_path(handle.clone());
        Some(ControlRig { runtime, client_video, client_audio, host_video, host_audio, host_ctl, relay_ctl, client_ctl, path, handle, key: P2pKey::derive(&rikey), host_tx: Sender::new(P2pKey::derive(&rikey), Direction::HostToClient, Socket::Control) })
    }

    impl ControlRig {
        /// Satu putaran ENet kosong: biarkan PathSocket membaca (dan menjalankan penyaring paket p2p).
        fn pump(&mut self) {
            use rusty_enet::Socket as _;
            let mut buffer = [0u8; rusty_enet::MTU_MAX];
            std::thread::sleep(ms(5));
            while let Ok(Some(_)) = self.path.receive(&mut buffer) {}
        }

        fn make_media_direct(&mut self, at: u64) {
            let mut vtx = Sender::new(self.key.clone(), Direction::HostToClient, Socket::Video);
            let mut atx = Sender::new(self.key.clone(), Direction::HostToClient, Socket::Audio);
            let (vsrc, asrc) = (self.host_video.local_addr().unwrap(), self.host_audio.local_addr().unwrap());
            self.runtime.datagram(Socket::Video, &self.client_video, vsrc, &vtx.make(Kind::Ack), ms(at));
            self.runtime.datagram(Socket::Audio, &self.client_audio, asrc, &atx.make(Kind::Ack), ms(at));
        }

        fn host_ack(&mut self) {
            self.host_ctl.send_to(&self.host_tx.make(Kind::Ack), self.client_ctl).unwrap();
        }
    }

    #[test]
    fn control_probes_go_to_the_relay_then_the_direct_address_and_only_a_direct_ack_makes_it_ready() {
        let Some(mut rig) = control_rig(None) else { return };
        rig.runtime.tick(ms(0), &rig.client_video, &rig.client_audio);
        let mut buf = [0u8; 2048];
        let (n, _) = rig.relay_ctl.recv_from(&mut buf).expect("PROBE(Control) ke relay kontrol");
        let via_relay = wire::open(&rig.key, Direction::ClientToHost, Socket::Control, &buf[..n]).expect("bertanda kontrol");
        assert_eq!(via_relay.kind, Kind::Probe);
        let (n, _) = rig.host_ctl.recv_from(&mut buf).expect("PROBE(Control) ke alamat kontrol langsung");
        let via_direct = wire::open(&rig.key, Direction::ClientToHost, Socket::Control, &buf[..n]).expect("bertanda kontrol");
        assert!(via_direct.counter > via_relay.counter, "relay DULU, langsung sesudahnya");
        // Paket kontrol tidak bisa dibaca sebagai soket video (ruang nonce terpisah).
        assert!(wire::open(&rig.key, Direction::ClientToHost, Socket::Video, &buf[..n]).is_none());

        rig.make_media_direct(10);
        rig.runtime.tick(ms(10), &rig.client_video, &rig.client_audio);
        assert_eq!(rig.runtime.mode(), Mode::Direct);
        assert!(!rig.runtime.control_is_direct() && rig.handle.direct_addr().is_none(), "ACK kontrol belum ada");

        // PROBE host (bukan ACK) dibalas ACK tetapi TIDAK menandai siap; ACK dari orang asing juga tidak.
        rig.host_ctl.send_to(&rig.host_tx.make(Kind::Probe), rig.client_ctl).unwrap();
        rig.pump();
        // PROBE tambahan dari tick sebelumnya mungkin masih antre di soket host: cari ACK-nya.
        let mut kinds = Vec::new();
        while let Ok((n, _)) = rig.host_ctl.recv_from(&mut buf) {
            kinds.push(wire::open(&rig.key, Direction::ClientToHost, Socket::Control, &buf[..n]).unwrap().kind);
            if kinds.last() == Some(&Kind::Ack) {
                break;
            }
        }
        assert!(kinds.contains(&Kind::Ack), "ACK atas PROBE host: {kinds:?}");
        let stranger = UdpSocket::bind("[::1]:0").unwrap();
        stranger.send_to(&rig.host_tx.make(Kind::Ack), rig.client_ctl).unwrap();
        rig.pump();
        rig.runtime.tick(ms(20), &rig.client_video, &rig.client_audio);
        assert!(!rig.runtime.control_is_direct(), "hanya ACK dari alamat kontrol host yang menghitung");

        rig.host_ack();
        rig.pump();
        let actions = rig.runtime.tick(ms(30), &rig.client_video, &rig.client_audio);
        assert!(actions.contains(&Action::ControlDirect), "{actions:?}");
        assert!(rig.runtime.control_is_direct());
        let direct = rig.handle.direct_addr().expect("ENet kini mengirim ke alamat langsung");
        assert!(same_endpoint(direct, rig.host_ctl.local_addr().unwrap()));
        // Tiga PING(Control) bertanda tiba di alamat langsung (satu di tick perpindahan).
        let mut kinds = Vec::new();
        rig.host_ctl.set_read_timeout(Some(ms(100))).unwrap();
        while let Ok((n, _)) = rig.host_ctl.recv_from(&mut buf) {
            kinds.push(wire::open(&rig.key, Direction::ClientToHost, Socket::Control, &buf[..n]).unwrap().kind);
        }
        assert!(kinds.contains(&Kind::Ping), "PING kontrol bertanda: {kinds:?}");
    }

    #[test]
    fn direct_control_sends_a_signed_ping_to_the_relay_address_too() {
        let Some(mut rig) = control_rig(None) else { return };
        rig.runtime.tick(ms(0), &rig.client_video, &rig.client_audio);
        rig.make_media_direct(10);
        rig.host_ack();
        rig.pump();
        rig.runtime.tick(ms(30), &rig.client_video, &rig.client_audio);
        assert!(rig.runtime.control_is_direct());
        let mut buf = [0u8; 2048];
        rig.relay_ctl.set_read_timeout(Some(ms(100))).unwrap();
        let mut kinds = Vec::new();
        while let Ok((n, _)) = rig.relay_ctl.recv_from(&mut buf) {
            kinds.push(wire::open(&rig.key, Direction::ClientToHost, Socket::Control, &buf[..n]).unwrap().kind);
        }
        assert!(kinds.contains(&Kind::Ping), "PING(Control) bertanda harus tiba di relay saat kontrol pindah langsung: {kinds:?}");
    }

    #[test]
    fn leaving_direct_clears_the_control_path_at_once() {
        let Some(mut rig) = control_rig(None) else { return };
        rig.runtime.tick(ms(0), &rig.client_video, &rig.client_audio);
        rig.make_media_direct(10);
        rig.host_ack();
        rig.pump();
        rig.runtime.tick(ms(30), &rig.client_video, &rig.client_audio);
        assert!(rig.handle.direct_addr().is_some());
        let actions = rig.runtime.toggle(ms(40));
        assert!(actions.contains(&Action::ControlRelay("video/audio kembali ke relay")), "{actions:?}");
        assert!(rig.handle.direct_addr().is_none(), "kembali ke relay seketika, tanpa menunggu tick");
        assert!(!rig.runtime.control_is_direct());
    }

    #[test]
    fn silent_direct_control_address_makes_the_runtime_fall_back_after_1200ms() {
        let Some(mut rig) = control_rig(None) else { return };
        rig.runtime.tick(ms(0), &rig.client_video, &rig.client_audio);
        rig.make_media_direct(10);
        rig.host_ack();
        rig.pump();
        rig.runtime.tick(ms(30), &rig.client_video, &rig.client_audio);
        assert!(rig.runtime.control_is_direct());
        std::thread::sleep(ms(1300));
        rig.runtime.audio_media_for_test(ms(1330));
        let actions = rig.runtime.tick(ms(1330), &rig.client_video, &rig.client_audio);
        assert!(actions.contains(&Action::ControlRelay("kontrol langsung tidak menjawab")), "{actions:?}");
        assert!(rig.handle.direct_addr().is_none() && !rig.runtime.control_is_direct());
        assert_eq!(rig.runtime.mode(), Mode::Direct, "video/audio tidak ikut mundur");
    }

    #[test]
    fn datagrams_from_the_direct_address_keep_control_alive() {
        let Some(mut rig) = control_rig(None) else { return };
        rig.runtime.tick(ms(0), &rig.client_video, &rig.client_audio);
        rig.make_media_direct(10);
        rig.host_ack();
        rig.pump();
        rig.runtime.tick(ms(30), &rig.client_video, &rig.client_audio);
        for round in 0..4 {
            std::thread::sleep(ms(500));
            rig.host_ack(); // ACK sah dari alamat langsung dihitung sebagai tanda hidup (juga ACK ENet lewat PathSocket)
            rig.pump();
            rig.runtime.audio_media_for_test(ms(40 + 500 * round));
            let actions = rig.runtime.tick(ms(40 + 500 * round), &rig.client_video, &rig.client_audio);
            assert!(!actions.iter().any(|a| matches!(a, Action::ControlRelay(_))), "putaran {round}: {actions:?}");
        }
        assert!(rig.runtime.control_is_direct());
    }

    #[test]
    fn test_drop_gate_closes_after_the_delay_and_discards_direct_control_packets() {
        let Some(mut rig) = control_rig(Some(ms(100))) else { return };
        rig.runtime.tick(ms(0), &rig.client_video, &rig.client_audio);
        rig.make_media_direct(10);
        rig.host_ack();
        rig.pump();
        rig.runtime.tick(ms(20), &rig.client_video, &rig.client_audio); // SwitchedToDirect: first_direct = 20 ms
        assert!(rig.runtime.control_is_direct());
        assert!(!rig.runtime.control.as_ref().unwrap().gate.load(Ordering::Relaxed));
        rig.runtime.audio_media_for_test(ms(200));
        rig.runtime.tick(ms(200), &rig.client_video, &rig.client_audio);
        assert!(rig.runtime.control.as_ref().unwrap().gate.load(Ordering::Relaxed), "pintu uji tertutup sesudah 100 ms langsung");
        // ACK dari alamat langsung sekarang dibuang: tidak dibalas/dihitung.
        let handled = rig.handle.stats().handled;
        rig.host_ack();
        rig.pump();
        assert_eq!(rig.handle.stats().handled, handled + 1, "paket p2p tetap tidak bocor ke ENet");
    }
}
