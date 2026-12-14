//! Fase H1. Server RTSP (TCP, dasar + 21): OPTIONS, DESCRIBE, SETUP, ANNOUNCE, PLAY, satu pesan per koneksi.
//!
//! Rujukan: `Sunshine/src/rtsp.cpp`. Beda dari Sunshine: HANYA RTSP terenkripsi (`rtspenc://`). `/launch` sudah
//! menolak client tanpa dukungan itu, jadi koneksi yang tidak bisa didekripsi dengan kunci sesi langsung ditutup.

use std::io::Write;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use cgi_stream_proto::control::{encryption, Origin};
use cgi_stream_proto::p2p::Candidate;
use cgi_stream_proto::rtsp::{sdp_attributes, Request, Response};

use crate::nvhttp::Host;
use crate::session::{ConfigError, StreamConfig, StreamSession};
use crate::video::VideoCapabilities;

const IO_TIMEOUT: Duration = Duration::from_secs(10);

pub use cgi_stream_common::secure::{rtsp_read as read_sealed, rtsp_seal as seal};

pub(crate) fn serve(host: Arc<Host>, listener: TcpListener) {
    for stream in listener.incoming().flatten() {
        let host = host.clone();
        thread::spawn(move || handle(&host, stream));
    }
}

fn handle(host: &Arc<Host>, mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    // Hanya dilayani selama ada sesi peluncuran yang masih berlaku; kuncinya satu-satunya cara membaca pesan.
    let pending = host.launch.lock().unwrap().as_ref().filter(|l| !l.expired()).map(|l| (l.id, l.key));
    let Some((launch_id, key)) = pending else { return };
    let Ok(plaintext) = read_sealed(&mut stream, &key, Origin::Client) else {
        host.log(|| "RTSP: pesan ditolak (bukan dari pemilik sesi peluncuran)".into());
        return;
    };
    let Ok(request) = Request::parse(&plaintext) else { return };
    let response = respond(host, launch_id, &request);
    host.log(|| format!("RTSP {} {} -> {}", request.command, request.target, response.status));

    let seq = {
        let mut launch = host.launch.lock().unwrap();
        let Some(launch) = launch.as_mut().filter(|l| l.id == launch_id) else { return };
        launch.rtsp_seq += 1;
        launch.rtsp_seq
    };
    let _ = stream.write_all(&seal(&key, seq, Origin::Host, &response.serialize()));
    let _ = stream.shutdown(Shutdown::Both);
}

fn respond(host: &Arc<Host>, launch_id: u32, request: &Request) -> Response {
    let cseq = request.cseq();
    match request.command.as_str() {
        "OPTIONS" | "PLAY" => Response::new(200, "OK", cseq),
        "DESCRIBE" => Response::new(200, "OK", cseq).with_payload(describe_full(crate::video::capabilities(), host.mic_enabled(), host.p2p_candidate())),
        "SETUP" => setup(host, launch_id, request),
        "ANNOUNCE" => announce(host, launch_id, request),
        _ => Response::new(404, "NOT FOUND", cseq),
    }
}

/// Kemampuan host. Enkripsi kontrol, video, dan audio didukung DAN diminta (wajib, lihat `StreamConfig::from_sdp`).
#[cfg(test)]
fn describe(video: VideoCapabilities, mic: bool) -> String {
    describe_full(video, mic, None)
}

/// `p2p`: alamat IPv6 host untuk jalur langsung (hanya bila host dijalankan dengan `--p2p`), lihat `crate::p2p`.
fn describe_full(video: VideoCapabilities, mic: bool, p2p: Option<Candidate>) -> String {
    let all = encryption::CONTROL_V2 | encryption::VIDEO | encryption::AUDIO;
    let mut lines = vec![
        "a=x-ss-general.featureFlags:0".to_string(),
        format!("a=x-ss-general.encryptionSupported:{all}"),
        format!("a=x-ss-general.encryptionRequested:{all}"),
    ];
    // Client boleh mengirim "invalidasi frame rujukan" alih-alih meminta IDR saat paket hilang.
    if video.ref_invalidation {
        lines.push("a=x-nv-video[0].refPicInvalidation:1".to_string());
    }
    // Penanda HEVC dan AV1 yang dicari Moonlight; sejalan dengan ServerCodecModeSupport di /serverinfo.
    if video.hevc {
        lines.push("sprop-parameter-sets=AAAAAU".to_string());
    }
    if video.av1 {
        lines.push("a=rtpmap:98 AV1/90000".to_string());
    }
    // Opus stereo: 2 kanal, 1 stream, 1 coupled, pemetaan 0,1 (kualitas normal dan tinggi). Surround menyusul di H3.
    lines.push("a=fmtp:97 surround-params=21101".to_string());
    // Ekstensi CGI: host punya keluaran mikrofon, client boleh mengirim suara pemain (`proto::mic`).
    if mic {
        lines.push(format!("a={}:{}", cgi_stream_proto::mic::SDP_ATTRIBUTE, cgi_stream_proto::mic::VERSION));
    }
    if let Some(candidate) = p2p {
        lines.push(candidate.to_sdp_line());
    }
    lines.into_iter().map(|line| line + "\n").collect()
}

/// SETUP memberi tahu port tiap aliran dan data yang harus dibawa client saat menyambung ke sana.
fn setup(host: &Host, launch_id: u32, request: &Request) -> Response {
    let cseq = request.cseq();
    let launch = host.launch.lock().unwrap();
    let Some(launch) = launch.as_ref().filter(|l| l.id == launch_id) else { return Response::new(404, "NOT FOUND", cseq) };
    // Target berbentuk `streamid=video/0/0`.
    let kind = request.target.split_once('=').and_then(|(_, rest)| rest.split('/').next());
    let (port, extra, value) = match kind {
        Some("audio") => (host.ports.audio, "X-SS-Ping-Payload", launch.ping_payload.clone()),
        Some("video") => (host.ports.video, "X-SS-Ping-Payload", launch.ping_payload.clone()),
        Some("control") => (host.ports.control, "X-SS-Connect-Data", launch.connect_data.to_string()),
        _ => return Response::new(404, "NOT FOUND", cseq),
    };
    Response::new(200, "OK", cseq).with_header("Session", "DEADBEEFCAFE;timeout = 90").with_header("Transport", format!("server_port={port}")).with_header(extra, value)
}

/// ANNOUNCE membawa pilihan client; kalau diterima, sesi stream dibuat dan menunggu kanal kontrol.
fn announce(host: &Arc<Host>, launch_id: u32, request: &Request) -> Response {
    let cseq = request.cseq();
    let attributes = sdp_attributes(&request.payload);
    let config = match StreamConfig::from_sdp(&attributes) {
        Ok(config) => config,
        Err(ConfigError::EncryptionRequired) => {
            host.log(|| "RTSP ANNOUNCE ditolak: client tidak menyalakan enkripsi penuh".into());
            return Response::new(403, "Forbidden", cseq);
        }
        Err(ConfigError::Bad(why)) => {
            host.log(|| format!("RTSP ANNOUNCE ditolak: {why}"));
            return Response::new(400, "BAD REQUEST", cseq);
        }
    };
    if !crate::video::capabilities().supports(config.video_format) {
        host.log(|| format!("RTSP ANNOUNCE ditolak: GPU tidak punya encoder untuk codec {}", config.video_format));
        return Response::new(400, "BAD REQUEST", cseq);
    }
    let session = {
        let launch = host.launch.lock().unwrap();
        let Some(launch) = launch.as_ref().filter(|l| l.id == launch_id) else { return Response::new(400, "BAD REQUEST", cseq) };
        let p2p = client_p2p(host, &attributes).map(|client| crate::p2p::P2pSession::new(&launch.key, client));
        StreamSession { launch_id, key: launch.key, key_id: launch.key_id, connect_data: launch.connect_data, ping_payload: launch.ping_payload.clone(), video_client: None, audio_client: None, client_name: launch.client_name.clone(), config, peer: None, out_seq: 0, messages: Default::default(), p2p }
    };
    let p2p_client = session.p2p.as_ref().map(|p| p.client);
    host.log(|| {
        let c = &session.config;
        format!("sesi stream untuk \"{}\": {}x{}@{} {} kbps, codec {}, paket {} byte", session.client_name, c.width, c.height, c.fps, c.bitrate_kbps, c.video_format, c.packet_size)
    });
    // Sesi lama (bila ada) tergantikan; thread kontrol memutus peer-nya karena tidak lagi cocok dengan sesi aktif.
    *host.stream.lock().unwrap() = Some(session);
    if let Some(client) = p2p_client {
        host.log(|| {
            let control = client.control.map_or_else(|| "-".to_string(), |c| c.to_string());
            format!("p2p: disepakati, PROBE dikirim ke client (video {}, audio {}, kontrol {control})", client.video, client.audio)
        });
        crate::p2p::spawn_probes(host.clone(), launch_id);
    }
    Response::new(200, "OK", cseq)
}

/// Alamat client dari atribut `x-cgi-p2p` di ANNOUNCE. `None` = tanpa jalur langsung (semuanya lewat relay): host tidak
/// menyalakan p2p, host tidak punya IPv6 global untuk ditawarkan, client tidak mengirim atribut, atau atributnya cacat/bukan global.
fn client_p2p(host: &Host, attributes: &std::collections::HashMap<String, String>) -> Option<Candidate> {
    let value = attributes.get(cgi_stream_proto::p2p::SDP_ATTRIBUTE)?;
    let p2p = host.p2p.as_ref()?;
    host.p2p_candidate()?;
    let candidate = match Candidate::parse(value) {
        Ok(candidate) => candidate,
        Err(e) => {
            host.log(|| format!("p2p: atribut client ditolak ({e:?}); lewat relay"));
            return None;
        }
    };
    // Mode uji (`--p2p-address`) boleh memakai alamat loopback; produksi hanya IPv6 global.
    if p2p.address_override.is_none() && !candidate.is_global() {
        host.log(|| "p2p: alamat client bukan IPv6 global; lewat relay".into());
        return None;
    }
    Some(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cgi_stream_proto::rtsp::EncryptedHeader;

    #[test]
    fn seal_and_read_round_trip_and_reject_wrong_direction_or_key() {
        let key = [9u8; 16];
        let wire = seal(&key, 5, Origin::Client, b"OPTIONS rtspenc://x RTSP/1.0\r\nCSeq: 1\r\n\r\n");
        assert_eq!(&wire[..4], &[0x80, 0, 0, 41], "bit enkripsi + panjang ciphertext");
        assert_eq!(read_sealed(&mut &wire[..], &key, Origin::Client).unwrap(), b"OPTIONS rtspenc://x RTSP/1.0\r\nCSeq: 1\r\n\r\n");
        assert!(read_sealed(&mut &wire[..], &key, Origin::Host).is_err(), "pesan client tidak boleh terbaca sebagai pesan host");
        assert!(read_sealed(&mut &wire[..], &[8u8; 16], Origin::Client).is_err());
        assert!(read_sealed(&mut &wire[..wire.len() - 1], &key, Origin::Client).is_err());
    }

    #[test]
    fn oversized_length_is_refused_before_allocating() {
        let header = EncryptedHeader { length: 0x7FFF_FFFF, seq: 1, tag: [0; 16] }.write();
        assert!(read_sealed(&mut &header[..], &[0; 16], Origin::Client).is_err());
    }

    #[test]
    fn describe_offers_p2p_only_when_given_an_address_and_it_survives_the_sdp_parser() {
        let caps = VideoCapabilities { h264: true, hevc: true, av1: true, ref_invalidation: true, probed: true };
        assert!(!describe_full(caps, false, None).contains("x-cgi-p2p"));
        let candidate = Candidate::parse("v=[2001:db8::1]:47998;a=[2001:db8::1]:48000").unwrap();
        let sdp = describe_full(caps, true, Some(candidate));
        let attrs = sdp_attributes(sdp.as_bytes());
        assert_eq!(Candidate::parse(attrs.get("x-cgi-p2p").unwrap()), Ok(candidate));
        // Atribut lain tidak terganggu.
        assert_eq!(attrs.get("x-cgi-mic").map(String::as_str), Some("1"));
        assert_eq!(attrs.get("x-ss-general.encryptionRequested").map(String::as_str), Some("7"));
    }

    #[test]
    fn describe_requests_full_encryption_and_advertises_codecs() {
        let all = VideoCapabilities { h264: true, hevc: true, av1: true, ref_invalidation: true, probed: true };
        let sdp = describe(all, false);
        assert!(!sdp.contains("x-cgi-mic"), "tanpa keluaran mikrofon host tidak menawarkannya");
        assert_eq!(sdp_attributes(describe(all, true).as_bytes()).get("x-cgi-mic").map(String::as_str), Some("1"));
        let attrs = sdp_attributes(sdp.as_bytes());
        assert_eq!(attrs.get("x-ss-general.encryptionSupported").map(String::as_str), Some("7"));
        assert_eq!(attrs.get("x-ss-general.encryptionRequested").map(String::as_str), Some("7"));
        assert_eq!(attrs.get("x-nv-video[0].refPicInvalidation").map(String::as_str), Some("1"));
        assert!(sdp.contains("sprop-parameter-sets=AAAAAU\n") && sdp.contains("AV1/90000\n"));

        // GPU tanpa HEVC/AV1/RFI tidak boleh menawarkannya.
        let basic = describe(VideoCapabilities { hevc: false, av1: false, ref_invalidation: false, ..all }, false);
        assert!(!basic.contains("sprop-parameter-sets") && !basic.contains("AV1") && !basic.contains("refPicInvalidation"));
        assert!(basic.contains("encryptionRequested:7"));
    }
}
