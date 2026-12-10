//! Proves OCR does not open an outbound socket.
//!
//! This binary installs the network sandbox, so it is not part of the library
//! test process.

// Drives the real macOS frameworks; there is nothing to run elsewhere.
#![cfg(target_os = "macos")]

use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use aftersight_capture::{Image, OcrEngine, OcrLevel};
use aftersight_capture_macos::{deny_outbound_network, MacOcrEngine};

#[test]
fn local_recognition_succeeds() {
    if std::env::var_os("AFTERSIGHT_SANDBOX_EXEC").is_some() {
        let address: SocketAddr = "1.1.1.1:443".parse().expect("address");
        let connect = TcpStream::connect_timeout(&address, Duration::from_millis(400));
        assert!(connect.is_err(), "sandbox-exec allowed an outbound socket");
    }
    let rgba = vec![255_u8; 16 * 16 * 4];
    let image = Image { rgba: &rgba, width: 16, height: 16 };
    let result = MacOcrEngine::new().recognize(
        image,
        OcrLevel::Fast,
        Instant::now() + Duration::from_secs(3),
    );
    assert!(result.is_ok(), "on-device recognition failed: {result:?}");
}

#[test]
fn ocr_returns_while_outbound_sockets_are_denied() {
    deny_outbound_network().expect("network sandbox");
    let address: SocketAddr = "1.1.1.1:443".parse().expect("address");
    let connect = TcpStream::connect_timeout(&address, Duration::from_millis(400));
    assert!(connect.is_err(), "an outbound socket was allowed");
    let rgba = vec![255_u8; 16 * 16 * 4];
    let image = Image { rgba: &rgba, width: 16, height: 16 };
    let result = MacOcrEngine::new().recognize(
        image,
        OcrLevel::Fast,
        Instant::now() + Duration::from_secs(3),
    );
    assert!(result.is_ok(), "on-device recognition failed: {result:?}");
}
