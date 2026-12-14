//! Jalur langsung IPv6 (P2P tahap 1) client melawan host CGI Rust sungguhan di loopback IPv6 (`::1`). Alamat langsung dan
//! alamat relay sama-sama `::1` (satu mesin), jadi yang dibuktikan di sini adalah NEGOSIASI dan MESIN-nya: atribut SDP dua
//! arah, PROBE/ACK, pindah ke langsung, ping bertanda, video/audio tetap mengalir tanpa paket p2p menyusup ke statistik.
//! Dilewati bila mesin tidak punya IPv6 loopback.

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use cgi_stream_client::nvhttp::{self, HostAddr};
use cgi_stream_client::p2p::P2pOptions;
use cgi_stream_client::session::{self, CodecChoice, StreamOptions};
use cgi_stream_client::store::Store;
use cgi_stream_host::nvhttp::{self as host_http, HostConfig};
use cgi_stream_host::state::write_pin;

static NEXT_BASE: AtomicU16 = AtomicU16::new(0);
/// Dua host uji di satu proses berebut tangkapan layar: bergiliran.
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
    let start = 38000 + (std::process::id() % 1000) as u16 * 10;
    for _ in 0..50 {
        let base = start + NEXT_BASE.fetch_add(30, Ordering::SeqCst);
        let cfg = HostConfig {
            bind: "::".parse().unwrap(),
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
            test_no_control_offer: false,
        };
        if let Ok(host) = host_http::start(cfg) {
            return Some(Rig { host, addr: HostAddr { host: "::1".into(), http_port: base }, state, data });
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

fn run(rig: &Rig, p2p: P2pOptions, seconds: u64) -> session::StreamReport {
    let store = Store::open(rig.data.path()).unwrap();
    let options = StreamOptions { app: "Desktop".into(), width: 640, height: 360, fps: 30, bitrate_kbps: 2_000, codec: CodecChoice::Auto, p2p, ..Default::default() };
    let started = Instant::now();
    let mut lines = Vec::new();
    let report = session::run_with(&rig.addr, &store, &options, session::Outputs::default(), || started.elapsed() > Duration::from_secs(seconds), |line| lines.push(line)).unwrap();
    nvhttp::quit(&rig.addr, &store).unwrap();
    eprintln!("{}", lines.iter().filter(|l| l.contains("Jalur UDP")).cloned().collect::<Vec<_>>().join("\n"));
    report
}

#[test]
fn p2p_client_and_p2p_host_go_direct_and_media_keeps_flowing() {
    let _turn = STREAMING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rig) = rig(true) else { return };
    pair(&rig);
    let report = run(&rig, P2pOptions { enabled: true, address: Some("::1".parse().unwrap()), drop_direct_after: None, ..Default::default() }, 5);
    let udp = report.udp.expect("p2p disepakati: ringkasan jalur ada");
    assert!(udp.direct_secs > 1.0 && udp.direct_at_end, "{udp:?}");
    assert!(udp.switches >= 1, "{udp:?}");
    assert!(report.video_packets > 20 && report.audio_packets > 20, "media tetap mengalir: {report:?}");
    // Paket p2p tidak masuk hitungan media: tidak ada paket audio/video yang dianggap rusak karenanya.
    assert_eq!(report.audio.invalid, 0, "{report:?}");
    assert_eq!(report.video_lost.unwrap_or(0), 0, "{report:?}");
    drop(rig.host);
}

#[test]
fn without_the_flag_nothing_changes() {
    let _turn = STREAMING.lock().unwrap_or_else(|e| e.into_inner());
    // Host p2p tetapi client tanpa --p2p: client tidak membuka soket dual-stack dan tidak mengirim atribut.
    let Some(rig) = rig(true) else { return };
    pair(&rig);
    let report = run(&rig, P2pOptions::default(), 3);
    assert!(report.udp.is_none());
    assert!(report.video_packets > 10, "{report:?}");
}

#[test]
fn p2p_client_against_a_host_without_p2p_stays_on_the_relay() {
    let _turn = STREAMING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rig) = rig(false) else { return };
    pair(&rig);
    let report = run(&rig, P2pOptions { enabled: true, address: Some("::1".parse().unwrap()), drop_direct_after: None, ..Default::default() }, 3);
    assert!(report.udp.is_none(), "host tidak menawarkan: tidak ada jalur langsung");
    assert!(report.video_packets > 10 && report.audio_packets > 10, "{report:?}");
}
