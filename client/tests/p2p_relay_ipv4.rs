//! P2P tahap 1 ujung-ke-ujung dengan DUA jalur sungguhan di satu mesin: relay = alamat IPv4 `127.0.0.1` (soket dual-stack host
//! melihatnya sebagai IPv4-mapped), langsung = `[::1]`. Host sungguhan `--p2p --p2p-address ::1` (bind 0.0.0.0), client
//! sungguhan `--p2p --p2p-address ::1`. Video + audio mulai lewat relay, lalu pindah ke langsung; `--test-p2p-drop-direct`
//! memaksa mundur ke relay tanpa memutus kontrol. Dilewati bila mesin tidak punya IPv6 loopback.

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use cgi_stream_client::nvhttp::{self, HostAddr};
use cgi_stream_client::p2p::P2pOptions;
use cgi_stream_client::session::{self, CodecChoice, StreamOptions, StreamReport};
use cgi_stream_client::store::Store;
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

fn rig(p2p: bool) -> Option<Rig> {
    std::net::UdpSocket::bind("[::1]:0").ok()?;
    let state = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    // Port dasar tinggi, berbeda per proses dan per tes (jauh dari 47989 dan dari p2p_direct.rs).
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos();
    let start = 42000 + ((std::process::id() ^ nanos) % 400) as u16 * 40;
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
            p2p,
            p2p_address: Some("::1".parse().unwrap()),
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

fn run(rig: &Rig, p2p: P2pOptions, seconds: u64) -> (StreamReport, Vec<String>) {
    let store = Store::open(rig.data.path()).unwrap();
    let options = StreamOptions { app: "Desktop".into(), width: 640, height: 360, fps: 30, bitrate_kbps: 2_000, codec: CodecChoice::Auto, p2p, ..Default::default() };
    let started = Instant::now();
    let mut lines = Vec::new();
    let report = session::run_with(&rig.addr, &store, &options, session::Outputs::default(), || started.elapsed() > Duration::from_secs(seconds), |line| lines.push(line)).unwrap();
    nvhttp::quit(&rig.addr, &store).unwrap();
    (report, lines)
}

fn p2p_on() -> P2pOptions {
    P2pOptions { enabled: true, address: Some("::1".parse().unwrap()), drop_direct_after: None }
}

fn path_lines(lines: &[String]) -> Vec<&str> {
    lines.iter().filter(|l| l.contains("Jalur UDP:")).map(|l| l.as_str()).collect()
}

#[test]
fn starts_on_the_ipv4_relay_then_goes_direct_without_phantom_loss() {
    let _turn = STREAMING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rig) = rig(true) else { return };
    pair(&rig);
    let (report, lines) = run(&rig, p2p_on(), 6);
    let paths = path_lines(&lines);
    assert!(paths.first().is_some_and(|l| l.contains("relay")), "mulai lewat relay: {paths:?}");
    assert!(paths.iter().any(|l| l.ends_with("langsung")), "pindah ke langsung: {paths:?}");
    let udp = report.udp.expect("ringkasan jalur ada");
    assert!(udp.direct_at_end && udp.direct_secs > 1.0 && udp.switches >= 1, "{udp:?}");
    assert!(report.video_packets > 30 && report.audio_packets > 30, "media tetap mengalir: {report:?}");
    // Paket p2p (PROBE/ACK/PING) tidak boleh bocor ke statistik: tidak ada "kehilangan" video/audio palsu, tidak ada paket rusak.
    assert_eq!(report.video_lost.unwrap_or(0), 0, "{report:?}");
    assert_eq!(report.audio.invalid, 0, "{report:?}");
    assert_eq!(report.audio.lost, 0, "{report:?}");
    assert!(!report.disconnected && report.termination.is_none(), "{report:?}");
    drop(rig.host);
}

#[test]
fn dropping_the_direct_path_falls_back_to_the_relay_without_cutting_the_stream() {
    let _turn = STREAMING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rig) = rig(true) else { return };
    pair(&rig);
    let opts = P2pOptions { drop_direct_after: Some(Duration::from_secs(3)), ..p2p_on() };
    let (report, lines) = run(&rig, opts, 9);
    let paths = path_lines(&lines);
    let first_direct = paths.iter().position(|l| l.ends_with("langsung")).unwrap_or_else(|| panic!("tidak pernah langsung: {paths:?}"));
    assert!(paths[first_direct + 1..].iter().any(|l| l.contains("relay")), "mundur ke relay setelah langsung: {paths:?}");
    let udp = report.udp.expect("ringkasan jalur ada");
    assert!(udp.switches >= 2, "{udp:?}");
    assert!(udp.direct_secs > 1.0, "{udp:?}");
    // Kontrol tidak tersentuh: tidak putus, tidak diakhiri host, bukan sesi sambung-ulang; media tetap mengalir sampai akhir.
    assert!(!report.disconnected && report.termination.is_none() && !report.resumed, "{report:?}");
    assert!(report.video_packets > 100 && report.audio_packets > 100, "{report:?}");
    assert_eq!(report.audio.invalid, 0, "{report:?}");
    drop(rig.host);
}

#[test]
fn p2p_client_against_a_host_without_p2p_stays_on_the_relay() {
    let _turn = STREAMING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rig) = rig(false) else { return };
    pair(&rig);
    let (report, lines) = run(&rig, p2p_on(), 3);
    assert!(report.udp.is_none(), "host tidak menawarkan: tidak ada jalur langsung");
    assert!(!path_lines(&lines).iter().any(|l| l.ends_with("langsung")), "{lines:?}");
    assert!(report.video_packets > 10 && report.audio_packets > 10, "{report:?}");
    assert_eq!(report.video_lost.unwrap_or(0), 0, "{report:?}");
}

#[test]
fn plain_client_against_a_p2p_host_behaves_as_before() {
    let _turn = STREAMING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rig) = rig(true) else { return };
    pair(&rig);
    let (report, lines) = run(&rig, P2pOptions::default(), 3);
    assert!(report.udp.is_none());
    assert!(path_lines(&lines).is_empty(), "client tanpa --p2p tidak melaporkan jalur: {lines:?}");
    assert!(report.video_packets > 10 && report.audio_packets > 10, "{report:?}");
    assert_eq!(report.video_lost.unwrap_or(0), 0, "{report:?}");
}
