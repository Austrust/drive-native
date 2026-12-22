use super::*;
use crate::diagnostics::{self, Capture, RequestKind};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[test]
fn compatibility_gap_is_bounded_and_can_be_disabled() {
    for value in [None, Some("-1"), Some("1001"), Some("invalid")] {
        assert_eq!(first_frame_gap(value), Duration::from_millis(50));
    }
    assert_eq!(first_frame_gap(Some("0")), Duration::ZERO);
    assert_eq!(first_frame_gap(Some("1000")), Duration::from_secs(1));
}

async fn exchange<S: AsyncRead + AsyncWrite + Unpin + Send>(peer: &mut S, command: u8) {
    let mut header = [0; 8];
    peer.read_exact(&mut header).await.unwrap();
    assert_eq!(header[5], command);
    pstream::decode_from(&mut *peer, None).await.unwrap();
    let mut reply = Vec::new();
    pstream::encode(&pmap! {"alive" => 300u64}, &mut reply).unwrap();
    peer.write_all(&reply).await.unwrap();
    peer.flush().await.unwrap();
}

#[tokio::test]
async fn fresh_verified_channels_measure_only_the_first_server_info_or_connect() {
    let cert = CertificateDer::from_pem_slice(include_bytes!("../tests/fixtures/trust/server.pem"))
        .unwrap();
    let key =
        PrivateKeyDer::from_pem_slice(include_bytes!("../tests/fixtures/trust/server-key.pem"))
            .unwrap();
    let server = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
    let ca =
        crate::trust::parse_trusted_pem(&[include_str!("../tests/fixtures/trust/ca.pem").into()])
            .unwrap();
    let client = Arc::new(build_tls_config_with_ca(TlsMode::Verified, &ca).unwrap());
    let gap = first_frame_gap(
        std::env::var("DRIVE_NATIVE_TLS_FIRST_FRAME_MS")
            .ok()
            .as_deref(),
    );
    for (cmd, action, kind) in [
        (
            frame::SCMD_SERVER_INFO,
            "query_server_info",
            RequestKind::ServerInfo,
        ),
        (frame::SCMD_CONNECT, "connect", RequestKind::Connect),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let acceptor = acceptor.clone();
        let server = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            exchange(&mut tcp, frame::SCMD_SSL_UPGRADE).await;
            let mut tls = acceptor.accept(tcp).await.unwrap();
            exchange(&mut tls, cmd).await;
            exchange(&mut tls, cmd).await;
        });
        let mut channel = Channel::connect(
            "127.0.0.1",
            port,
            Some("localhost"),
            TlsMode::Verified,
            Some(&client),
        )
        .await
        .unwrap();
        let capture = Capture::new();
        let request = pmap! {"_action" => action, "session" => "private-session"};
        for first in [true, false] {
            diagnostics::scope(capture.clone(), channel.request(cmd, &request))
                .await
                .unwrap();
            let snapshot = capture.snapshot();
            assert!(snapshot.valid());
            let json = serde_json::to_string(&snapshot).unwrap();
            assert!(!json.contains("private-session") && !json.contains("127.0.0.1"));
            let sample = snapshot.last_request.unwrap();
            assert_eq!(sample.kind, kind);
            assert_eq!(sample.send_to_first_byte_us.is_some(), first);
            assert_eq!(sample.tls_to_first_send_us.is_some(), first);
            if first {
                assert!(u128::from(sample.tls_to_first_send_us.unwrap()) >= gap.as_micros());
            }
        }
        server.await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn missing_first_byte_retains_the_original_deadline_and_no_read_timing() {
    for tls in [false, true] {
        let (stream, _peer) = tokio::io::duplex(1024);
        let mut channel = Channel::from_stream(stream);
        channel.tls_completed = tls.then(Instant::now);
        let capture = Capture::new();
        let start = tokio::time::Instant::now();
        let request = pmap! {"_action" => "connect"};
        let result = diagnostics::scope(
            capture.clone(),
            channel.request(frame::SCMD_CONNECT, &request),
        )
        .await;
        assert!(matches!(result, Err(Error::Timeout("native response"))));
        assert_eq!(start.elapsed(), Duration::from_secs(30));
        let snapshot = capture.snapshot();
        assert!(snapshot.valid());
        let sample = snapshot.last_failure.unwrap();
        assert_eq!(sample.tls_to_first_send_us.is_some(), tls);
        assert_eq!(sample.send_to_first_byte_us, None);
    }
}
