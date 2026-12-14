//! P2P: kanal KONTROL (ENet: input, IDR/RFI) ikut pindah relay <-> langsung tanpa memutus ENet. Dua jalur sungguhan di satu
//! mesin seperti `p2p_relay_ipv4.rs`: relay = `127.0.0.1`, langsung = `[::1]`. Host dan client sungguhan; client mengirim
//! gerak mouse bernomor urut tiap ~20 ms selama seluruh sesi, dan host (`--test-record-input`) harus menerima urutan itu
//! utuh: berurutan, tanpa hilang, tanpa ganda, walau jalur berpindah. Dilewati bila mesin tidak punya IPv6 loopback.

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use cgi_stream_client::input::{channel, InputPacket};
use cgi_stream_client::nvhttp::{self, HostAddr};
use cgi_stream_client::p2p::P2pOptions;
use cgi_stream_client::session::{self, CodecChoice, StreamOptions, StreamReport, VideoSink};
use cgi_stream_client::store::Store;
use cgi_stream_host::input::Action;
use cgi_stream_host::nvhttp::{self as host_http, HostConfig};
use cgi_stream_host::state::write_pin;

static NEXT_BASE: AtomicU16 = AtomicU16::new(0);
/// Host uji di satu proses berebut tangkapan layar: bergiliran.
static STREAMING: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Rig {
    host: std::sync::Arc<host_http::Host>,
    addr: HostAddr,
    state: tempfile::TempDir,
    data: tempfile::TempDir,
}

fn rig(no_control_offer: bool) -> Option<Rig> {
    std::net::UdpSocket::bind("[::1]:0").ok()?;
    let state = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos();
    let start = 44000 + ((std::process::id() ^ nanos) % 300) as u16 * 40;
    for _ in 0..50 {
        let base = start + NEXT_BASE.fetch_add(40, Ordering::SeqCst);
        let cfg = HostConfig {
            bind: "0.0.0.0".parse().unwrap(),
            base_port: base,
            name: "PC Uji".into(),
            state_dir: state.path().to_path_buf(),
            uniqueid: None,
            pin_wait: Duration::from_secs(10),
            verbose: false,
            test_drop_video_every: 0,
            test_drop_video_burst: 1,
            test_silent_audio: true,
            test_drop_audio_every: 0,
            test_record_input: true,
            test_rumble: false,
            mic: None,
            p2p: true,
            p2p_address: Some("::1".parse().unwrap()),
            test_no_control_offer: no_control_offer,
        };
        if let Ok(host) = host_http::start(cfg) {
            return Some(Rig { host, addr: HostAddr { host: "127.0.0.1".into(), http_port: base }, state, data });
        }
    }
    None
}

fn pair(rig: &Rig) {
    let state = rig.state.path().to_path_buf();
    let feeder = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        write_pin(&state, "4821", "cgi-uji").unwrap();
    });
    let mut store = Store::open(rig.data.path()).unwrap();
    nvhttp::pair(&rig.addr, &mut store, "4821").unwrap();
    feeder.join().unwrap();
}

/// Jendela tiruan: gerak mouse relatif bernomor urut (dx = 1, 2, 3, ...) tiap 20 ms.
struct Feeder {
    next: i16,
    last: Instant,
}

impl VideoSink for Feeder {
    fn start(&mut self, _: cgi_stream_client::rtsp::Codec) {}
    fn frame(&mut self, _: cgi_stream_client::video::depacketize::VideoFrame) {}
    fn take_idr_request(&mut self) -> bool {
        false
    }
    fn closed(&self) -> bool {
        false
    }
    fn take_input(&mut self) -> Vec<InputPacket> {
        if self.last.elapsed() < Duration::from_millis(20) {
            return Vec::new();
        }
        self.last = Instant::now();
        let packet = InputPacket { channel: channel::MOUSE, data: cgi_stream_proto::input::mouse_move_rel(self.next, 0) };
        self.next += 1;
        vec![packet]
    }
}

struct Outcome {
    report: StreamReport,
    lines: Vec<String>,
    /// Nomor gerak mouse yang diterima host, sesuai urutan tiba.
    received: Vec<i32>,
    sent: u64,
    /// Berapa kali HOST memindahkan tujuan kirim kontrol ke langsung.
    host_direct_switches: u32,
}

fn run(rig: &Rig, p2p: P2pOptions, seconds: u64) -> Outcome {
    let store = Store::open(rig.data.path()).unwrap();
    let options = StreamOptions { app: "Desktop".into(), width: 640, height: 360, fps: 30, bitrate_kbps: 2_000, codec: CodecChoice::Auto, p2p, ..Default::default() };
    let started = Instant::now();
    let mut lines = Vec::new();
    let mut feeder = Feeder { next: 1, last: Instant::now() };
    let outputs = session::Outputs { video: Some(&mut feeder), ..Default::default() };
    let report = session::run_with(&rig.addr, &store, &options, outputs, || started.elapsed() > Duration::from_secs(seconds), |line| lines.push(line)).unwrap();
    let sent = (feeder.next - 1) as u64;
    nvhttp::quit(&rig.addr, &store).unwrap();
    let received = rig.host.take_recorded_input().into_iter().filter_map(|a| if let Action::MouseMove { dx, .. } = a { Some(dx) } else { None }).collect();
    Outcome { report, lines, received, sent, host_direct_switches: rig.host.control_direct_switches() }
}

fn p2p_on() -> P2pOptions {
    P2pOptions { enabled: true, address: Some("::1".parse().unwrap()), drop_direct_after: None, ..Default::default() }
}

fn control_lines(lines: &[String]) -> Vec<&str> {
    lines.iter().filter(|l| l.contains("Jalur kontrol:")).map(|l| l.as_str()).collect()
}

fn is_direct(line: &&str) -> bool {
    line.ends_with("langsung")
}

fn is_relay(line: &&str) -> bool {
    line.contains("relay")
}

/// Input harus tiba persis 1, 2, 3, ... tanpa lubang, ganda, atau terbalik; hanya beberapa terakhir boleh belum sempat tiba.
fn assert_input_intact(o: &Outcome) {
    for (i, n) in o.received.iter().enumerate() {
        assert_eq!(*n, i as i32 + 1, "urutan input rusak di indeks {i} (diterima {} dari {} dikirim)", o.received.len(), o.sent);
    }
    assert!(o.sent > 100, "pengirim uji terlalu sedikit mengirim: {}", o.sent);
    assert!(o.received.len() as u64 + 10 >= o.sent, "input hilang di ujung: terkirim {}, diterima {}", o.sent, o.received.len());
}

fn assert_stream_alive(o: &Outcome) {
    let r = &o.report;
    assert!(!r.disconnected && r.termination.is_none() && !r.resumed, "ENet putus atau sambung ulang: {r:?}");
    assert!(r.video_packets > 100 && r.audio_packets > 100, "media berhenti: {r:?}");
    assert_eq!(r.video_lost.unwrap_or(0), 0, "{r:?}");
    assert_eq!(r.audio.invalid, 0, "{r:?}");
}

#[test]
fn control_goes_direct_with_media_and_input_stays_in_order() {
    let _turn = STREAMING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rig) = rig(false) else { return };
    pair(&rig);
    let o = run(&rig, p2p_on(), 8);
    let lines = control_lines(&o.lines);
    assert!(lines.iter().any(is_direct), "kontrol tidak pernah pindah ke langsung: {lines:?}\n{:?}", o.lines);
    assert!(o.report.udp.is_some_and(|u| u.direct_at_end), "{:?}", o.report);
    assert!(o.host_direct_switches >= 1, "host tidak pernah mengirim kontrol lewat langsung");
    assert_input_intact(&o);
    assert_stream_alive(&o);
    drop(rig.host);
}

#[test]
fn control_follows_the_player_toggle_to_relay_and_back_without_cutting_enet() {
    let _turn = STREAMING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rig) = rig(false) else { return };
    pair(&rig);
    let opts = P2pOptions { test_toggle_at: [6, 12].iter().map(|s| Duration::from_secs(*s)).collect(), ..p2p_on() };
    let o = run(&rig, opts, 22);
    let lines = control_lines(&o.lines);
    let first = lines.iter().position(is_direct).unwrap_or_else(|| panic!("tidak pernah langsung: {lines:?}"));
    let off = lines.iter().skip(first + 1).position(is_relay).map(|i| i + first + 1).unwrap_or_else(|| panic!("tidak kembali ke relay: {lines:?}"));
    assert!(lines.iter().skip(off + 1).any(is_direct), "tidak balik ke langsung: {lines:?}");
    assert!(o.host_direct_switches >= 2, "host harus ikut pindah dua kali: {}", o.host_direct_switches);
    assert_input_intact(&o);
    assert_stream_alive(&o);
    drop(rig.host);
}

#[test]
fn control_falls_back_by_itself_when_the_direct_path_goes_silent() {
    let _turn = STREAMING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rig) = rig(false) else { return };
    pair(&rig);
    let opts = P2pOptions { drop_direct_after: Some(Duration::from_secs(3)), ..p2p_on() };
    let o = run(&rig, opts, 11);
    let lines = control_lines(&o.lines);
    let first = lines.iter().position(is_direct).unwrap_or_else(|| panic!("tidak pernah langsung: {lines:?}"));
    assert!(lines.iter().skip(first + 1).any(is_relay), "tidak mundur ke relay: {lines:?}");
    assert_input_intact(&o);
    assert_stream_alive(&o);
    drop(rig.host);
}

#[test]
fn host_without_control_offer_keeps_control_on_the_relay() {
    let _turn = STREAMING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rig) = rig(true) else { return };
    pair(&rig);
    let o = run(&rig, p2p_on(), 7);
    assert!(!control_lines(&o.lines).iter().any(is_direct), "kontrol tidak boleh langsung: {:?}", o.lines);
    assert_eq!(o.host_direct_switches, 0);
    // Video/audio tetap boleh pindah (perilaku tahap 1 tidak berubah).
    assert!(o.report.udp.is_some_and(|u| u.direct_at_end), "{:?}", o.report);
    assert_input_intact(&o);
    assert_stream_alive(&o);
    drop(rig.host);
}
