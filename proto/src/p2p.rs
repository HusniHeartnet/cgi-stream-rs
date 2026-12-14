//! Jalur langsung IPv6 untuk video dan audio (P2P tahap 1). EKSTENSI CGI: protokol GameStream tidak punya ini.
//!
//! Modul ini hanya FORMAT KAWAT dan logika murni (tanpa soket, tanpa thread); host dan client mengerjakan sisanya.
//! Semua perilaku ini MATI bawaan dan baru berlaku bila kedua sisi menyatakannya lewat atribut SDP `x-cgi-p2p`.
//!
//! # Ringkasan alur (untuk pelaksana host dan client)
//! 1. Host (`--p2p`, IPv6 global terdeteksi) menambah di DESCRIBE `a=x-cgi-p2p:v=[IPv6]:PORTVIDEO;a=[IPv6]:PORTAUDIO`
//!    (`SDP_ATTRIBUTE`, `Candidate::to_sdp_value`). Client (`--p2p`, IPv6 global) mengirim atribut yang sama di ANNOUNCE
//!    (alamat + port LOKAL soket video/audio-nya). Salah satu sisi tidak mengirim = P2P tidak dipakai sama sekali.
//!    Baca nilai dengan `Candidate::parse` dari `rtsp::sdp_attributes(..)["x-cgi-p2p"]`; format:
//!    `v=[addr]:port;a=[addr]:port` (kunci `v` = video, `a` = audio, urutan bebas, kunci tak dikenal diabaikan,
//!    keduanya wajib, hanya IPv6). Pemeriksaan "global" TIDAK dilakukan `parse` (mode uji boleh loopback):
//!    panggil `Candidate::is_global` / `is_global_ipv6` sendiri.
//! 2. Kedua sisi menurunkan subkunci dengan `P2pKey::derive(&rikey)`. Setelah ANNOUNCE, tiap sisi mengirim `Kind::Probe`
//!    dari soket video dan soket audio-nya ke kandidat lawan (tiap 200 ms selama 5 dtk). Penerima yang melihat PROBE sah
//!    membalas `Kind::Ack` ke ALAMAT PENGIRIM paket itu. "Langsung siap" = sudah menerima PROBE atau ACK sah dari alamat
//!    host di kedua soket.
//! 3. Client yang langsung-siap mengirim `Kind::Ping` bertanda ke alamat langsung host (pengganti ping polos ke relay);
//!    host memperbarui tujuan video/audio dari PING bertanda yang sah, dari alamat mana pun.
//!
//! # Format paket (`PROBE_LEN` = 25 byte, selalu tepat itu)
//! ```text
//! [jenis u8][penghitung u64 LE][tag AES-GCM 16]      (plaintext kosong, tanpa AAD)
//! ```
//! Jenis: 1 PROBE, 2 ACK, 3 PING. Penghitung naik 1 per paket per (arah, soket) dan mulai dari 1.
//! Kunci = `P2pKey` = 16 byte pertama SHA-256(`"cgi-p2p-v1"` || rikey), BUKAN rikey langsung, supaya ruang nonce
//! tidak bertabrakan dengan video/kontrol/RTSP. Nonce 12 byte:
//! ```text
//! [0..8] penghitung LE  [8] arah (1 client->host, 2 host->client)  [9] soket (1 video, 2 audio)  [10] jenis  [11] 'P'
//! ```
//! (byte terakhir beda dari `video_iv` 'V', `control_iv` 'C', `rtsp_iv` 'R'; kuncinya pun beda). Jenis, arah, dan soket
//! ada di nonce, jadi mengubah jenis di kawat membuat tag gagal.
//!
//! # Demux di penerima (WAJIB di tiap soket video/audio yang aktif p2p, SEBELUM media diproses)
//! `Receiver::classify(datagram)`: datagram dengan panjang tepat `PROBE_LEN` DAN tag sah -> `Class::P2p`
//! (atau `Class::Replay` bila penghitungnya tidak naik); selain itu `Class::Media` = perlakukan seperti sekarang.
//! `P2p` dan `Replay` TIDAK PERNAH boleh sampai ke `VideoLoss`/depacketizer video, `AudioDepacketizer`, atau statistik.
//! `PROBE_LEN` lebih pendek dari semua datagram media sah (dijaga tes), jadi media asli tidak pernah dikira paket p2p.
//! Penerima menyimpan satu `Receiver` per soket (jendela anti-ulang per soket).
//!
//! # Kontrol langsung (`Socket::Control`, kunci kandidat `c=`)
//! Kanal kontrol ENet (dasar+10) boleh ikut pindah ke jalur langsung bila KEDUA sisi menawarkan `c=[addr]:port` di
//! kandidatnya (`Candidate::control`). Tanpa `c=` di salah satu sisi kontrol tetap lewat relay. Paket p2p kontrol
//! memakai jenis yang sama (PROBE/ACK/PING) dengan `Socket::Control` di nonce (ruang nonce + penghitung sendiri).
//! Pemakai: `cgi_stream_common::path_socket::PathSocket` menangani pengalihan alamat ENet; host dan client hanya
//! memberinya hook demux yang memanggil `Receiver::classify` dengan `Socket::Control`.
//!
//! # Alamat
//! Soket dual-stack menampilkan peer IPv4 sebagai `::ffff:a.b.c.d`; pakai `normalize_addr` di setiap titik yang
//! membandingkan/menyimpan alamat. `is_mapped_v4` membedakan relay (IPv4) dari IPv6 asli.

use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6};

use aes_gcm::aead::generic_array::GenericArray;
use aes_gcm::aead::{AeadInPlace, KeyInit};
use aes_gcm::Aes128Gcm;
use sha2::{Digest, Sha256};

use crate::audio::FEC_HEADER_SIZE;
use crate::rtp::RTP_HEADER_SIZE;
use crate::video::VIDEO_PACKET_HEADER_SIZE;
use crate::WireError;

/// Nama atribut SDP (`a=x-cgi-p2p:<nilai>`).
pub const SDP_ATTRIBUTE: &str = "x-cgi-p2p";
/// Label pemisah domain penurunan subkunci.
pub const KEY_LABEL: &[u8] = b"cgi-p2p-v1";

pub const TAG_SIZE: usize = 16;
/// Header paket: jenis (1) + penghitung (8).
pub const HEADER_SIZE: usize = 9;
/// Panjang TETAP semua paket p2p.
pub const PROBE_LEN: usize = HEADER_SIZE + TAG_SIZE;

/// Ukuran blok AES-CBC; payload audio terenkripsi paling pendek satu blok (Opus + padding PKCS#7).
pub const AES_BLOCK_SIZE: usize = 16;
/// Datagram video terpendek yang mungkin: header 32 byte + 1 byte payload (belum menghitung prefiks enkripsi 32 byte
/// dan `packetSize` minimum 200 yang dipaksa host; ini batas struktural, jadi aman).
pub const MIN_VIDEO_DATAGRAM: usize = VIDEO_PACKET_HEADER_SIZE + 1;
/// Datagram audio data terpendek: RTP 12 + satu blok CBC.
pub const MIN_AUDIO_DATA_DATAGRAM: usize = RTP_HEADER_SIZE + AES_BLOCK_SIZE;
/// Datagram audio paritas terpendek: RTP 12 + header FEC 12 + payload sepanjang satu blok CBC.
pub const MIN_AUDIO_PARITY_DATAGRAM: usize = RTP_HEADER_SIZE + FEC_HEADER_SIZE + AES_BLOCK_SIZE;
/// Paritas video memakai ukuran shard yang sama dengan shard data, jadi batasnya sama dengan `MIN_VIDEO_DATAGRAM`.
pub const MIN_VIDEO_PARITY_DATAGRAM: usize = MIN_VIDEO_DATAGRAM;

const NONCE_MARK: u8 = b'P';

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Probe = 1,
    Ack = 2,
    Ping = 3,
}

impl Kind {
    pub fn from_wire(v: u8) -> Option<Kind> {
        match v {
            1 => Some(Kind::Probe),
            2 => Some(Kind::Ack),
            3 => Some(Kind::Ping),
            _ => None,
        }
    }
}

/// Arah paket (pengirimnya).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    ClientToHost = 1,
    HostToClient = 2,
}

impl Direction {
    /// Arah lawan (arah paket yang DITERIMA oleh pihak yang mengirim ke `self`).
    pub fn opposite(self) -> Direction {
        match self {
            Direction::ClientToHost => Direction::HostToClient,
            Direction::HostToClient => Direction::ClientToHost,
        }
    }
}

/// Soket media tempat paket lewat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Socket {
    Video = 1,
    Audio = 2,
    /// Kanal kontrol ENet (dasar+10). Byte soket 3 di nonce = ruang nonce terpisah dari Video/Audio.
    Control = 3,
}

/// Subkunci p2p (16 byte), diturunkan dari `rikey`.
#[derive(Clone, PartialEq, Eq)]
pub struct P2pKey([u8; 16]);

impl std::fmt::Debug for P2pKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("P2pKey(..)")
    }
}

impl P2pKey {
    /// 16 byte pertama SHA-256(`KEY_LABEL` || `rikey`).
    pub fn derive(rikey: &[u8; 16]) -> P2pKey {
        let digest = Sha256::new().chain_update(KEY_LABEL).chain_update(rikey).finalize();
        let mut key = [0u8; 16];
        key.copy_from_slice(&digest[..16]);
        P2pKey(key)
    }

    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

/// Nonce AES-GCM 12 byte paket p2p.
pub fn p2p_nonce(counter: u64, dir: Direction, socket: Socket, kind: Kind) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[..8].copy_from_slice(&counter.to_le_bytes());
    nonce[8] = dir as u8;
    nonce[9] = socket as u8;
    nonce[10] = kind as u8;
    nonce[11] = NONCE_MARK;
    nonce
}

/// Susun satu paket (`PROBE_LEN` byte) untuk penghitung yang diberikan. Pemanggil bertanggung jawab atas
/// keunikan penghitung; pakai `Sender` agar otomatis.
pub fn seal(key: &P2pKey, dir: Direction, socket: Socket, kind: Kind, counter: u64) -> [u8; PROBE_LEN] {
    let nonce = p2p_nonce(counter, dir, socket, kind);
    let mut empty: [u8; 0] = [];
    let tag = Aes128Gcm::new(GenericArray::from_slice(&key.0))
        .encrypt_in_place_detached(GenericArray::from_slice(&nonce), b"", &mut empty)
        .expect("AES-GCM pada plaintext kosong tidak bisa gagal");
    let mut out = [0u8; PROBE_LEN];
    out[0] = kind as u8;
    out[1..HEADER_SIZE].copy_from_slice(&counter.to_le_bytes());
    out[HEADER_SIZE..].copy_from_slice(&tag);
    out
}

/// Paket p2p yang sudah lolos pemeriksaan tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packet {
    pub kind: Kind,
    pub counter: u64,
}

/// Periksa satu datagram: panjang tepat `PROBE_LEN`, jenis dikenal, tag sah untuk arah PENGIRIM `from` dan `socket`.
/// Tidak memeriksa anti-ulang (lihat `ReplayWindow`/`Receiver`).
pub fn open(key: &P2pKey, from: Direction, socket: Socket, datagram: &[u8]) -> Option<Packet> {
    if datagram.len() != PROBE_LEN {
        return None;
    }
    let kind = Kind::from_wire(datagram[0])?;
    let mut counter_bytes = [0u8; 8];
    counter_bytes.copy_from_slice(&datagram[1..HEADER_SIZE]);
    let counter = u64::from_le_bytes(counter_bytes);
    let nonce = p2p_nonce(counter, from, socket, kind);
    let mut empty: [u8; 0] = [];
    Aes128Gcm::new(GenericArray::from_slice(&key.0))
        .decrypt_in_place_detached(GenericArray::from_slice(&nonce), b"", &mut empty, GenericArray::from_slice(&datagram[HEADER_SIZE..]))
        .ok()?;
    Some(Packet { kind, counter })
}

/// Penghitung anti-ulang: hanya menerima penghitung yang LEBIH BESAR dari yang tertinggi sejauh ini.
#[derive(Debug, Default, Clone, Copy)]
pub struct ReplayWindow {
    highest: Option<u64>,
}

impl ReplayWindow {
    pub fn new() -> ReplayWindow {
        ReplayWindow::default()
    }

    /// `true` bila `counter` baru (dan langsung dicatat); `false` bila sama atau lebih kecil dari yang pernah diterima.
    pub fn accept(&mut self, counter: u64) -> bool {
        match self.highest {
            Some(h) if counter <= h => false,
            _ => {
                self.highest = Some(counter);
                true
            }
        }
    }
}

/// Pengirim: satu per (arah, soket); penghitung mulai dari 1 dan naik tiap paket.
#[derive(Debug, Clone)]
pub struct Sender {
    key: P2pKey,
    dir: Direction,
    socket: Socket,
    next: u64,
}

impl Sender {
    pub fn new(key: P2pKey, dir: Direction, socket: Socket) -> Sender {
        Sender { key, dir, socket, next: 1 }
    }

    pub fn make(&mut self, kind: Kind) -> [u8; PROBE_LEN] {
        let counter = self.next;
        self.next += 1;
        seal(&self.key, self.dir, self.socket, kind, counter)
    }
}

/// Hasil `classify`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Paket p2p sah dan baru.
    P2p(Packet),
    /// Paket p2p sah tetapi penghitungnya tidak naik (ulangan): buang, JANGAN diperlakukan sebagai media.
    Replay,
    /// Bukan paket p2p: proses sebagai media/ping biasa.
    Media,
}

/// Klasifikasi tanpa status (tanpa anti-ulang). `from` = arah pengirim yang diharapkan.
pub fn classify(datagram: &[u8], key: &P2pKey, from: Direction, socket: Socket) -> Option<Packet> {
    open(key, from, socket, datagram)
}

/// Penerima per soket: kunci + arah pengirim yang diharapkan + jendela anti-ulang.
#[derive(Debug, Clone)]
pub struct Receiver {
    key: P2pKey,
    from: Direction,
    socket: Socket,
    window: ReplayWindow,
}

impl Receiver {
    /// `from` = arah PENGIRIM (host menerima dari `ClientToHost`, client menerima dari `HostToClient`).
    pub fn new(key: P2pKey, from: Direction, socket: Socket) -> Receiver {
        Receiver { key, from, socket, window: ReplayWindow::new() }
    }

    pub fn classify(&mut self, datagram: &[u8]) -> Class {
        match open(&self.key, self.from, self.socket, datagram) {
            None => Class::Media,
            Some(packet) if self.window.accept(packet.counter) => Class::P2p(packet),
            Some(_) => Class::Replay,
        }
    }
}

/// Alamat IPv6 host/client untuk satu sesi: soket video dan audio, plus (opsional) soket kontrol ENet.
/// `control` = None berarti sisi itu tidak menawarkan kontrol langsung: kontrol tetap lewat relay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Candidate {
    pub video: SocketAddrV6,
    pub audio: SocketAddrV6,
    pub control: Option<SocketAddrV6>,
}

impl Candidate {
    /// Nilai atribut: `v=[addr]:port;a=[addr]:port` (+ `;c=[addr]:port` bila `control` ada).
    pub fn to_sdp_value(&self) -> String {
        let mut text = format!("v={};a={}", format_addr(&self.video), format_addr(&self.audio));
        if let Some(control) = &self.control {
            text.push_str(&format!(";c={}", format_addr(control)));
        }
        text
    }

    /// Baris SDP lengkap tanpa pemisah baris: `a=x-cgi-p2p:v=...;a=...`.
    pub fn to_sdp_line(&self) -> String {
        format!("a={}:{}", SDP_ATTRIBUTE, self.to_sdp_value())
    }

    /// Baca nilai atribut. Kunci `v` dan `a` wajib tepat satu kali, `c` (kontrol) boleh tidak ada tetapi tidak boleh
    /// ganda; kunci lain diabaikan; hanya IPv6 bertanda kurung. Nilai `c` yang rusak = galat (seperti `v`/`a`).
    pub fn parse(value: &str) -> Result<Candidate, WireError> {
        let (mut video, mut audio, mut control) = (None, None, None);
        for part in value.trim().split(';') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let (name, addr) = part.split_once('=').ok_or(WireError::Invalid("atribut p2p: bagian tanpa '='"))?;
            let slot = match name {
                "v" => &mut video,
                "a" => &mut audio,
                "c" => &mut control,
                _ => continue,
            };
            if slot.is_some() {
                return Err(WireError::Invalid("atribut p2p: kunci ganda"));
            }
            *slot = Some(parse_addr(addr)?);
        }
        Ok(Candidate { video: video.ok_or(WireError::Invalid("atribut p2p: alamat video hilang"))?, audio: audio.ok_or(WireError::Invalid("atribut p2p: alamat audio hilang"))?, control })
    }

    /// Kedua alamat global unicast (syarat mode produksi).
    pub fn is_global(&self) -> bool {
        is_global_ipv6(self.video.ip()) && is_global_ipv6(self.audio.ip()) && self.control.map_or(true, |c| is_global_ipv6(c.ip()))
    }
}

fn format_addr(a: &SocketAddrV6) -> String {
    format!("[{}]:{}", a.ip(), a.port())
}

fn parse_addr(text: &str) -> Result<SocketAddrV6, WireError> {
    let text = text.trim();
    let inner = text.strip_prefix('[').ok_or(WireError::Invalid("atribut p2p: alamat IPv6 harus bertanda kurung"))?;
    let (ip, port) = inner.split_once("]:").ok_or(WireError::Invalid("atribut p2p: format [alamat]:port salah"))?;
    let ip: Ipv6Addr = ip.parse().map_err(|_| WireError::Invalid("atribut p2p: alamat IPv6 tidak valid"))?;
    let port: u16 = port.parse().map_err(|_| WireError::Invalid("atribut p2p: port tidak valid"))?;
    if port == 0 {
        return Err(WireError::Invalid("atribut p2p: port 0"));
    }
    Ok(SocketAddrV6::new(ip, port, 0, 0))
}

/// IPv6 global unicast (2000::/3). Menolak `::`, `::1`, link-local fe80::/10, ULA fc00::/7, multicast, dan IPv4-mapped.
pub fn is_global_ipv6(addr: &Ipv6Addr) -> bool {
    addr.segments()[0] & 0xE000 == 0x2000
}

/// Alamat IPv4-mapped (`::ffff:a.b.c.d`), yang muncul di soket dual-stack untuk peer IPv4 (relay).
pub fn is_mapped_v4(addr: &SocketAddr) -> bool {
    matches!(addr, SocketAddr::V6(a) if a.ip().to_ipv4_mapped().is_some())
}

/// Ubah alamat IPv4-mapped jadi IPv4 biasa (alamat lain tidak berubah); `flowinfo`/`scope_id` ikut dibuang pada hasil IPv4.
pub fn normalize_addr(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V6(a) => match a.ip().to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(IpAddr::V4(v4), a.port()),
            None => addr,
        },
        v4 => v4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{control_iv, Origin};
    use crate::rtsp::rtsp_iv;
    use crate::video::video_iv;

    fn key() -> P2pKey {
        P2pKey::derive(&[7u8; 16])
    }

    #[test]
    fn every_kind_round_trips_in_both_directions_and_sockets() {
        for dir in [Direction::ClientToHost, Direction::HostToClient] {
            for socket in [Socket::Video, Socket::Audio, Socket::Control] {
                for kind in [Kind::Probe, Kind::Ack, Kind::Ping] {
                    let wire = seal(&key(), dir, socket, kind, 0x0102_0304_0506);
                    assert_eq!(wire.len(), PROBE_LEN);
                    assert_eq!(wire[0], kind as u8);
                    assert_eq!(open(&key(), dir, socket, &wire), Some(Packet { kind, counter: 0x0102_0304_0506 }));
                    // arah atau soket yang salah = tag gagal
                    assert_eq!(open(&key(), dir.opposite(), socket, &wire), None);
                    for other in [Socket::Video, Socket::Audio, Socket::Control] {
                        if other != socket {
                            assert_eq!(open(&key(), dir, other, &wire), None, "soket {other:?} tidak boleh menerima paket {socket:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn wrong_tag_key_kind_or_length_is_rejected() {
        let wire = seal(&key(), Direction::ClientToHost, Socket::Video, Kind::Probe, 5);
        for i in 0..PROBE_LEN {
            let mut bad = wire;
            bad[i] ^= 0x01;
            assert_eq!(open(&key(), Direction::ClientToHost, Socket::Video, &bad), None, "byte {i} diubah harus ditolak");
        }
        let other_key = P2pKey::derive(&[8u8; 16]);
        assert_eq!(open(&other_key, Direction::ClientToHost, Socket::Video, &wire), None);
        assert_eq!(open(&key(), Direction::ClientToHost, Socket::Video, &wire[..PROBE_LEN - 1]), None);
        let mut long = wire.to_vec();
        long.push(0);
        assert_eq!(open(&key(), Direction::ClientToHost, Socket::Video, &long), None);
        assert_eq!(open(&key(), Direction::ClientToHost, Socket::Video, &[]), None);
    }

    #[test]
    fn replay_window_only_accepts_increasing_counters() {
        let mut w = ReplayWindow::new();
        assert!(w.accept(1));
        assert!(!w.accept(1), "ulangan");
        assert!(w.accept(5));
        assert!(!w.accept(3), "lebih kecil dari tertinggi");
        assert!(w.accept(6));
        let mut zero = ReplayWindow::new();
        assert!(zero.accept(0), "penghitung pertama boleh berapa pun");
        assert!(!zero.accept(0));
    }

    #[test]
    fn receiver_classifies_p2p_replay_and_media() {
        let mut sender = Sender::new(key(), Direction::HostToClient, Socket::Audio);
        let mut rx = Receiver::new(key(), Direction::HostToClient, Socket::Audio);
        let first = sender.make(Kind::Probe);
        let second = sender.make(Kind::Ack);
        assert_eq!(rx.classify(&first), Class::P2p(Packet { kind: Kind::Probe, counter: 1 }));
        assert_eq!(rx.classify(&second), Class::P2p(Packet { kind: Kind::Ack, counter: 2 }));
        assert_eq!(rx.classify(&first), Class::Replay, "ulangan");
        assert_eq!(rx.classify(&second), Class::Replay);
        // media palsu sepanjang PROBE_LEN tanpa tag sah tetap media
        assert_eq!(rx.classify(&[0x80; PROBE_LEN]), Class::Media);
        assert_eq!(rx.classify(&[0u8; 1000]), Class::Media);
        // paket dari arah salah = bukan p2p (diperlakukan media)
        let mut wrong = Sender::new(key(), Direction::ClientToHost, Socket::Audio);
        assert_eq!(rx.classify(&wrong.make(Kind::Probe)), Class::Media);
    }

    #[test]
    fn classify_free_function_matches_open() {
        let wire = seal(&key(), Direction::ClientToHost, Socket::Audio, Kind::Ping, 9);
        assert_eq!(classify(&wire, &key(), Direction::ClientToHost, Socket::Audio), Some(Packet { kind: Kind::Ping, counter: 9 }));
        assert_eq!(classify(&[1u8; 40], &key(), Direction::ClientToHost, Socket::Audio), None);
    }

    #[test]
    fn probe_is_shorter_than_every_valid_media_datagram() {
        for (name, min) in [
            ("video", MIN_VIDEO_DATAGRAM),
            ("paritas video", MIN_VIDEO_PARITY_DATAGRAM),
            ("audio data", MIN_AUDIO_DATA_DATAGRAM),
            ("audio paritas", MIN_AUDIO_PARITY_DATAGRAM),
        ] {
            assert!(PROBE_LEN < min, "PROBE_LEN {PROBE_LEN} harus lebih pendek dari datagram {name} terpendek {min}");
        }
        assert_eq!(PROBE_LEN, 25);
        // ping polos (client -> host) 20 byte, jadi tidak pernah sama panjang dengan paket p2p
        assert_ne!(crate::rtp::PING_SIZE, PROBE_LEN);
    }

    #[test]
    fn nonce_never_collides_with_video_control_or_rtsp_ivs() {
        for counter in [0u64, 1, 2, 255, 0x0102_0304, u64::MAX] {
            for dir in [Direction::ClientToHost, Direction::HostToClient] {
                for socket in [Socket::Video, Socket::Audio, Socket::Control] {
                    for kind in [Kind::Probe, Kind::Ack, Kind::Ping] {
                        let n = p2p_nonce(counter, dir, socket, kind);
                        assert_ne!(n, video_iv(counter));
                        let seq = counter as u32;
                        for origin in [Origin::Host, Origin::Client] {
                            assert_ne!(n, control_iv(seq, origin));
                            assert_ne!(n, rtsp_iv(seq, origin));
                        }
                    }
                }
            }
        }
        // byte penanda terakhir unik
        assert_eq!(p2p_nonce(1, Direction::ClientToHost, Socket::Video, Kind::Probe)[11], b'P');
        for other in [b'V', b'C', b'R'] {
            assert_ne!(other, b'P');
        }
    }

    #[test]
    fn control_nonce_space_is_disjoint_from_video_and_audio() {
        let mut seen = std::collections::HashSet::new();
        for counter in [0u64, 1, 2, 300, u64::MAX] {
            for dir in [Direction::ClientToHost, Direction::HostToClient] {
                for socket in [Socket::Video, Socket::Audio, Socket::Control] {
                    for kind in [Kind::Probe, Kind::Ack, Kind::Ping] {
                        assert!(seen.insert(p2p_nonce(counter, dir, socket, kind)), "nonce kembar");
                    }
                }
            }
        }
        // paket kontrol punya penerima/pengirim sendiri dengan penghitung sendiri
        let mut tx = Sender::new(key(), Direction::ClientToHost, Socket::Control);
        let mut rx = Receiver::new(key(), Direction::ClientToHost, Socket::Control);
        let mut video_rx = Receiver::new(key(), Direction::ClientToHost, Socket::Video);
        let ping = tx.make(Kind::Ping);
        assert_eq!(video_rx.classify(&ping), Class::Media, "paket kontrol bukan p2p di soket video");
        assert_eq!(rx.classify(&ping), Class::P2p(Packet { kind: Kind::Ping, counter: 1 }));
        assert_eq!(rx.classify(&ping), Class::Replay);
    }

    #[test]
    fn nonce_differs_for_each_field() {
        let base = p2p_nonce(1, Direction::ClientToHost, Socket::Video, Kind::Probe);
        assert_ne!(base, p2p_nonce(2, Direction::ClientToHost, Socket::Video, Kind::Probe));
        assert_ne!(base, p2p_nonce(1, Direction::HostToClient, Socket::Video, Kind::Probe));
        assert_ne!(base, p2p_nonce(1, Direction::ClientToHost, Socket::Audio, Kind::Probe));
        assert_ne!(base, p2p_nonce(1, Direction::ClientToHost, Socket::Video, Kind::Ack));
    }

    #[test]
    fn subkey_is_derived_not_the_rikey_and_depends_on_it() {
        let rikey = [7u8; 16];
        let k = P2pKey::derive(&rikey);
        assert_ne!(k.as_bytes(), &rikey);
        let digest = Sha256::new().chain_update(b"cgi-p2p-v1").chain_update(rikey).finalize();
        assert_eq!(k.as_bytes()[..], digest[..16]);
        assert_ne!(k, P2pKey::derive(&[8u8; 16]));
        assert_eq!(k, P2pKey::derive(&rikey));
        assert_eq!(format!("{k:?}"), "P2pKey(..)", "kunci tidak ikut tercetak di log");
    }

    #[test]
    fn sender_counter_starts_at_one_and_increases() {
        let mut s = Sender::new(key(), Direction::ClientToHost, Socket::Video);
        let a = s.make(Kind::Probe);
        let b = s.make(Kind::Probe);
        assert_ne!(a, b);
        assert_eq!(open(&key(), Direction::ClientToHost, Socket::Video, &a).unwrap().counter, 1);
        assert_eq!(open(&key(), Direction::ClientToHost, Socket::Video, &b).unwrap().counter, 2);
    }

    #[test]
    fn candidate_sdp_round_trip() {
        let c = Candidate::parse("v=[2402:1234::5]:48000;a=[2402:1234::5]:48002").unwrap();
        assert_eq!(c.video.port(), 48000);
        assert_eq!(c.audio.port(), 48002);
        assert_eq!(c.video.ip(), &"2402:1234::5".parse::<Ipv6Addr>().unwrap());
        assert_eq!(c.to_sdp_value(), "v=[2402:1234::5]:48000;a=[2402:1234::5]:48002");
        assert_eq!(c.to_sdp_line(), "a=x-cgi-p2p:v=[2402:1234::5]:48000;a=[2402:1234::5]:48002");
        assert_eq!(Candidate::parse(&c.to_sdp_value()).unwrap(), c);
        assert!(c.is_global());
    }

    #[test]
    fn candidate_control_key_is_optional_and_round_trips() {
        let with = Candidate::parse("v=[2402:1234::5]:48000;a=[2402:1234::5]:48002;c=[2402:1234::5]:47999").unwrap();
        assert_eq!(with.control, Some("[2402:1234::5]:47999".parse().unwrap()));
        assert_eq!(with.to_sdp_value(), "v=[2402:1234::5]:48000;a=[2402:1234::5]:48002;c=[2402:1234::5]:47999");
        assert_eq!(Candidate::parse(&with.to_sdp_value()).unwrap(), with);
        assert!(with.is_global());
        // urutan bebas
        let reordered = Candidate::parse("c=[2402::9]:1;a=[2402::1]:3;v=[2402::1]:2").unwrap();
        assert_eq!(reordered.control.unwrap().port(), 1);
        // kandidat lama (tanpa c=) tetap valid dan ditulis persis seperti dulu
        let old = Candidate::parse("v=[2402:1234::5]:48000;a=[2402:1234::5]:48002").unwrap();
        assert_eq!(old.control, None);
        assert_eq!(old.to_sdp_value(), "v=[2402:1234::5]:48000;a=[2402:1234::5]:48002");
        // alamat kontrol non-global membuat kandidat tidak global
        let local_control = Candidate::parse("v=[2402::1]:2;a=[2402::1]:3;c=[fe80::1]:4").unwrap();
        assert!(!local_control.is_global());
        // kunci c rusak atau ganda = galat
        for bad in ["v=[2402::1]:2;a=[2402::1]:3;c=1.2.3.4:5", "v=[2402::1]:2;a=[2402::1]:3;c=[2402::1]:0", "v=[2402::1]:2;a=[2402::1]:3;c=[2402::1]:5;c=[2402::1]:6", "v=[2402::1]:2;a=[2402::1]:3;c"] {
            assert!(Candidate::parse(bad).is_err(), "harus galat: {bad:?}");
        }
    }

    #[test]
    fn candidate_survives_the_sdp_attribute_parser() {
        let c = Candidate::parse("v=[2404:a::1]:47998;a=[2404:a::1]:48000").unwrap();
        let sdp = format!("v=0\r\n{}\r\na=x-cgi-mic:1\r\n", c.to_sdp_line());
        let attrs = crate::rtsp::sdp_attributes(sdp.as_bytes());
        assert_eq!(Candidate::parse(&attrs[SDP_ATTRIBUTE]).unwrap(), c);
    }

    #[test]
    fn candidate_parse_accepts_any_order_and_ignores_unknown_keys() {
        let c = Candidate::parse(" a=[::1]:5002 ; x=[::2]:9 ; v=[::1]:5000 ;").unwrap();
        assert_eq!((c.video.port(), c.audio.port()), (5000, 5002));
        assert!(!c.is_global(), "loopback tidak global");
    }

    #[test]
    fn candidate_parse_errors() {
        for bad in [
            "",
            "v=[2402::1]:1",
            "a=[2402::1]:1",
            "v=[2402::1]:1;a=2402::1:2",
            "v=2402::1:1;a=[2402::1]:2",
            "v=[2402::1];a=[2402::1]:2",
            "v=[2402::1]:0;a=[2402::1]:2",
            "v=[2402::1]:70000;a=[2402::1]:2",
            "v=[2402::1]:x;a=[2402::1]:2",
            "v=[nope]:1;a=[2402::1]:2",
            "v=[2402::1]:1;v=[2402::1]:1;a=[2402::1]:2",
            "v=[2402::1]:1;a",
            "v=[192.0.2.1]:1;a=[2402::1]:2",
            "v=1.2.3.4:1;a=[2402::1]:2",
        ] {
            assert!(Candidate::parse(bad).is_err(), "harus galat: {bad:?}");
        }
    }

    #[test]
    fn global_ipv6_classification() {
        let g = |s: &str| is_global_ipv6(&s.parse().unwrap());
        assert!(g("2402:1234::1"));
        assert!(g("2404:8000::1"));
        assert!(g("2001:4860:4860::8888"));
        assert!(!g("fe80::1"));
        assert!(!g("::1"));
        assert!(!g("::"));
        assert!(!g("fc00::"));
        assert!(!g("fd12:3456::1"));
        assert!(!g("ff02::1"));
        assert!(!g("::ffff:192.0.2.1"));
    }

    #[test]
    fn mapped_v4_is_normalized_and_detected() {
        let mapped: SocketAddr = "[::ffff:192.0.2.7]:5000".parse().unwrap();
        assert!(is_mapped_v4(&mapped));
        assert_eq!(normalize_addr(mapped), "192.0.2.7:5000".parse::<SocketAddr>().unwrap());
        let real: SocketAddr = "[2402:1234::1]:5000".parse().unwrap();
        assert!(!is_mapped_v4(&real));
        assert_eq!(normalize_addr(real), real);
        let v4: SocketAddr = "192.0.2.7:5000".parse().unwrap();
        assert!(!is_mapped_v4(&v4));
        assert_eq!(normalize_addr(v4), v4);
        let lo: SocketAddr = "[::1]:1".parse().unwrap();
        assert_eq!(normalize_addr(lo), lo);
    }
}
