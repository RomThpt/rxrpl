use std::time::Duration;

use rxrpl_p2p_proto::codec::PeerCodec;
use rxrpl_primitives::Hash256;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;
use tokio_util::codec::Framed;

use crate::error::OverlayError;
use crate::http;
use crate::identity::NodeIdentity;
use crate::peer_set::PeerSoftware;
use crate::tls::{self, PeerStream};

/// Our outgoing `User-Agent` advertised in the HTTP upgrade headers.
const OUR_USER_AGENT: &str = concat!("rxrpl/", env!("CARGO_PKG_VERSION"));

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum size of an HTTP upgrade request/response (16 KB should be more than enough).
const MAX_HTTP_HEADER_SIZE: usize = 16 * 1024;

/// Node public key base58 prefix (produces "n..." addresses).
const NODE_PUBLIC_KEY_PREFIX: &[u8] = &[0x1C];

/// Encode a node public key to base58 (nXXXX format used by rippled).
pub(crate) fn encode_node_public_key(pubkey_bytes: &[u8]) -> String {
    rxrpl_codec::address::base58::base58check_encode(pubkey_bytes, NODE_PUBLIC_KEY_PREFIX)
}

/// Decode a base58-encoded node public key back to raw bytes.
fn decode_node_public_key(encoded: &str) -> Result<Vec<u8>, OverlayError> {
    let decoded = rxrpl_codec::address::base58::base58check_decode(encoded)
        .map_err(|e| OverlayError::Handshake(format!("invalid node public key: {e}")))?;
    // Strip the 2-byte prefix (0x1C)
    if decoded.len() < 2 {
        return Err(OverlayError::Handshake("node public key too short".into()));
    }
    Ok(decoded[1..].to_vec())
}

/// Build the common XRPL HTTP upgrade headers for the handshake.
///
/// The cookie is the 32-byte SHA-512-Half of the TLS exported keying material.
/// For secp256k1 keys, we sign the cookie using our `sign()` method which
/// internally does SHA-512-Half before ECDSA -- matching rippled's `signDigest`.
fn build_upgrade_headers(
    identity: &NodeIdentity,
    cookie: &Hash256,
    network_id: u32,
    ledger_hash: &Hash256,
) -> Vec<(String, String)> {
    use base64::Engine;
    let signature = identity.sign_digest(cookie.as_bytes());
    let pubkey_b58 = encode_node_public_key(identity.public_key_bytes());
    let sig_b64 = base64::engine::general_purpose::STANDARD.encode(&signature);
    let mut headers = vec![
        ("Upgrade".into(), "XRPL/2.2".into()),
        ("Connection".into(), "Upgrade".into()),
        ("Connect-As".into(), "Peer".into()),
        ("Public-Key".into(), pubkey_b58),
        ("Session-Signature".into(), sig_b64),
        ("Crawl".into(), "public".into()),
        ("User-Agent".into(), OUR_USER_AGENT.into()),
    ];
    // rippled omits Network-ID on mainnet (network 0) and only sends it for
    // non-default networks. Match that so mainnet peers don't see an
    // unexpected header (and so absence is unambiguously network 0).
    if network_id != 0 {
        headers.push(("Network-ID".into(), network_id.to_string()));
    }
    // Only send Closed-Ledger if we have a real ledger hash (rippled expects hex uint256)
    if *ledger_hash != Hash256::ZERO {
        headers.push(("Closed-Ledger".into(), ledger_hash.to_string()));
    }
    headers
}

/// Read from the stream until we find the `\r\n\r\n` HTTP header terminator.
pub(crate) async fn read_until_header_end(
    stream: &mut PeerStream,
) -> Result<Vec<u8>, OverlayError> {
    let mut buf = Vec::with_capacity(1024);
    let mut single = [0u8; 1];

    loop {
        if buf.len() >= MAX_HTTP_HEADER_SIZE {
            return Err(OverlayError::Handshake("HTTP header too large".into()));
        }

        let n = stream
            .read(&mut single)
            .await
            .map_err(|e| OverlayError::Handshake(format!("read HTTP header: {e}")))?;
        if n == 0 {
            return Err(OverlayError::Handshake(
                "connection closed during HTTP header read".into(),
            ));
        }
        buf.push(single[0]);

        if buf.len() >= 4 && buf[buf.len() - 4..] == *b"\r\n\r\n" {
            return Ok(buf);
        }
    }
}

/// Verify a peer's identity from HTTP upgrade headers against the TLS session cookie.
///
/// Returns `(peer_node_id, peer_software, peer_public_key)` where `peer_software`
/// is parsed from the `User-Agent` header (if present, otherwise
/// [`PeerSoftware::Unknown`]) and `peer_public_key` is the decoded 33-byte node
/// key (used to advertise the peer in the crawl response).
fn verify_peer_http_headers(
    headers: &[(String, String)],
    cookie: &Hash256,
    our_identity: &NodeIdentity,
    expected_network_id: u32,
) -> Result<(Hash256, PeerSoftware, Vec<u8>), OverlayError> {
    // Extract required headers
    let peer_pubkey_hex = http::get_header(headers, "Public-Key")
        .ok_or_else(|| OverlayError::Handshake("missing Public-Key header".into()))?;
    let peer_sig_hex = http::get_header(headers, "Session-Signature")
        .ok_or_else(|| OverlayError::Handshake("missing Session-Signature header".into()))?;
    // rippled omits the Network-ID header on mainnet (network 0), so a missing
    // header means network 0 rather than a protocol error — rejecting it dropped
    // every mainnet peer. A present header is parsed and must match.
    let peer_network_id: u32 = match http::get_header(headers, "Network-ID") {
        Some(s) => s
            .parse()
            .map_err(|_| OverlayError::Handshake(format!("invalid Network-ID: {s}")))?,
        None => 0,
    };
    if peer_network_id != expected_network_id {
        return Err(OverlayError::Handshake(format!(
            "network_id mismatch: expected {expected_network_id}, got {peer_network_id}"
        )));
    }

    // Decode public key (base58 nXXXX format) and signature (base64)
    use base64::Engine;
    let peer_pubkey = decode_node_public_key(peer_pubkey_hex)?;
    let peer_sig = base64::engine::general_purpose::STANDARD
        .decode(peer_sig_hex)
        .map_err(|e| OverlayError::Handshake(format!("invalid Session-Signature base64: {e}")))?;

    // Verify the session signature against the TLS session cookie (pre-hashed digest)
    // Determine key type from first byte: 0xED = Ed25519, 0x02/0x03 = secp256k1
    let sig_valid = if peer_pubkey.first() == Some(&0xED) {
        rxrpl_crypto::ed25519::verify(cookie.as_bytes(), &peer_pubkey, &peer_sig)
    } else {
        rxrpl_crypto::secp256k1::verify_digest(cookie.as_bytes(), &peer_pubkey, &peer_sig)
    };
    if !sig_valid {
        return Err(OverlayError::Handshake("invalid Session-Signature".into()));
    }

    // Derive peer node ID
    let peer_node_id = rxrpl_crypto::sha512_half::sha512_half(&[&peer_pubkey]);

    // Self-connection check
    if peer_node_id == our_identity.node_id {
        return Err(OverlayError::Handshake("self-connection detected".into()));
    }

    let software = http::get_header(headers, "User-Agent")
        .map(PeerSoftware::parse)
        .unwrap_or(PeerSoftware::Unknown);

    Ok((peer_node_id, software, peer_pubkey))
}

// rippled uses Server on an upgrade response. rxrpl sends User-Agent
// in both directions.
fn response_software(headers: &[(String, String)], user_agent: PeerSoftware) -> PeerSoftware {
    http::get_header(headers, "Server")
        .filter(|value| !value.trim().is_empty())
        .map(PeerSoftware::parse)
        .unwrap_or(user_agent)
}

/// Perform outbound HTTP upgrade handshake (rippled-compatible).
///
/// Sends an HTTP upgrade request over the raw TLS stream, reads the 101 response,
/// verifies the peer's identity, then wraps the stream in a Framed codec for
/// subsequent protobuf messaging.
pub async fn handshake_outbound_http(
    mut stream: PeerStream,
    identity: &NodeIdentity,
    network_id: u32,
    _ledger_seq: u32,
    ledger_hash: &Hash256,
) -> Result<
    (
        Hash256,
        PeerSoftware,
        Vec<u8>,
        Framed<PeerStream, PeerCodec>,
    ),
    OverlayError,
> {
    let cookie = tls::extract_session_cookie(&stream)?;
    let headers = build_upgrade_headers(identity, &cookie, network_id, ledger_hash);
    let request = http::format_http_request(&headers);

    // Send HTTP upgrade request
    timeout(HANDSHAKE_TIMEOUT, stream.write_all(&request))
        .await
        .map_err(|_| OverlayError::Handshake("send HTTP upgrade timeout".into()))?
        .map_err(|e| OverlayError::Handshake(format!("send HTTP upgrade: {e}")))?;

    timeout(HANDSHAKE_TIMEOUT, stream.flush())
        .await
        .map_err(|_| OverlayError::Handshake("flush HTTP upgrade timeout".into()))?
        .map_err(|e| OverlayError::Handshake(format!("flush HTTP upgrade: {e}")))?;

    // Read HTTP response
    let response_buf = timeout(HANDSHAKE_TIMEOUT, read_until_header_end(&mut stream))
        .await
        .map_err(|_| OverlayError::Handshake("receive HTTP response timeout".into()))??;

    let (status, resp_headers) = http::parse_http_response(&response_buf)
        .map_err(|e| OverlayError::Handshake(format!("parse HTTP response: {e}")))?;

    if status != 101 {
        let req_text = String::from_utf8_lossy(&request);
        let resp_text = String::from_utf8_lossy(&response_buf);
        tracing::error!(
            "HTTP upgrade rejected by peer.\n--- REQUEST ---\n{req_text}--- RESPONSE ---\n{resp_text}"
        );
        return Err(OverlayError::Handshake(format!(
            "expected HTTP 101, got {status}"
        )));
    }

    // Verify peer identity from response headers
    let (peer_node_id, user_agent, public_key) =
        verify_peer_http_headers(&resp_headers, &cookie, identity, network_id)?;
    let software = response_software(&resp_headers, user_agent);

    let framed = Framed::new(stream, PeerCodec);
    Ok((peer_node_id, software, public_key, framed))
}

/// Perform inbound HTTP upgrade handshake (rippled-compatible).
///
/// Reads an HTTP upgrade request from the raw TLS stream, verifies the peer's
/// identity, sends a 101 response with our identity, then wraps the stream in a
/// Framed codec for subsequent protobuf messaging.
pub async fn handshake_inbound_http(
    mut stream: PeerStream,
    identity: &NodeIdentity,
    network_id: u32,
    _ledger_seq: u32,
    ledger_hash: &Hash256,
) -> Result<
    (
        Hash256,
        PeerSoftware,
        Vec<u8>,
        Framed<PeerStream, PeerCodec>,
    ),
    OverlayError,
> {
    let request_buf = timeout(HANDSHAKE_TIMEOUT, read_until_header_end(&mut stream))
        .await
        .map_err(|_| OverlayError::Handshake("receive HTTP request timeout".into()))??;

    let (_target, req_headers) = http::parse_http_request(&request_buf)
        .map_err(|e| OverlayError::Handshake(format!("parse HTTP request: {e}")))?;

    respond_inbound_upgrade(stream, &req_headers, identity, network_id, ledger_hash).await
}

/// Complete an inbound peer upgrade from already-read request headers.
///
/// Split out from [`handshake_inbound_http`] so the accept loop can inspect the
/// request target first and divert `/crawl` requests, then resume the upgrade
/// for ordinary `GET /` peers without re-reading the stream.
pub async fn respond_inbound_upgrade(
    mut stream: PeerStream,
    req_headers: &[(String, String)],
    identity: &NodeIdentity,
    network_id: u32,
    ledger_hash: &Hash256,
) -> Result<
    (
        Hash256,
        PeerSoftware,
        Vec<u8>,
        Framed<PeerStream, PeerCodec>,
    ),
    OverlayError,
> {
    let cookie = tls::extract_session_cookie(&stream)?;

    // Verify peer identity from request headers
    let (peer_node_id, software, public_key) =
        verify_peer_http_headers(req_headers, &cookie, identity, network_id)?;

    // Send HTTP 101 response with our identity
    let headers = build_upgrade_headers(identity, &cookie, network_id, ledger_hash);
    let response = http::format_http_response(101, "Switching Protocols", &headers);

    timeout(HANDSHAKE_TIMEOUT, stream.write_all(&response))
        .await
        .map_err(|_| OverlayError::Handshake("send HTTP response timeout".into()))?
        .map_err(|e| OverlayError::Handshake(format!("send HTTP response: {e}")))?;

    timeout(HANDSHAKE_TIMEOUT, stream.flush())
        .await
        .map_err(|_| OverlayError::Handshake("flush HTTP response timeout".into()))?
        .map_err(|e| OverlayError::Handshake(format!("flush HTTP response: {e}")))?;

    let framed = Framed::new(stream, PeerCodec);
    Ok((peer_node_id, software, public_key, framed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tls;
    use tokio::net::TcpListener;

    #[test]
    fn outbound_version_uses_server_then_user_agent() {
        let server = [("Server".into(), "rippled-2.6.2".into())];
        let user_agent = PeerSoftware::parse("rxrpl/0.1.0");
        assert_eq!(
            response_software(&server, user_agent.clone()),
            PeerSoftware::Rippled("2.6.2".into())
        );
        assert_eq!(response_software(&[], user_agent.clone()), user_agent);
        assert_eq!(
            response_software(&[], PeerSoftware::Unknown),
            PeerSoftware::Unknown
        );
    }

    #[tokio::test]
    async fn http_handshake_success() {
        let network_id = 42;
        let ledger_hash = Hash256::new([0xAA; 32]);

        let id_b = NodeIdentity::from_seed(&rxrpl_crypto::Seed::from_passphrase("http-node-b"));
        let server_config = tls::build_server_config(&id_b);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let handle = tokio::spawn({
            async move {
                let (tcp, _) = listener.accept().await.unwrap();
                let stream = tls::accept_tls(tcp, &server_config).await.unwrap();
                handshake_inbound_http(stream, &id_b, network_id, 1, &ledger_hash).await
            }
        });

        let id_a = NodeIdentity::from_seed(&rxrpl_crypto::Seed::from_passphrase("http-node-a"));
        let client_config = tls::build_client_config();

        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let stream = tls::connect_tls(tcp, &client_config).await.unwrap();

        let result = handshake_outbound_http(stream, &id_a, network_id, 1, &ledger_hash).await;
        assert!(result.is_ok(), "outbound failed: {:?}", result.err());

        let (peer_id_from_client, client_seen_software, _pubkey_client, _framed_client) =
            result.unwrap();

        let inbound_result = handle.await.unwrap();
        assert!(
            inbound_result.is_ok(),
            "inbound failed: {:?}",
            inbound_result.err()
        );
        let (peer_id_from_server, server_seen_software, _pubkey_server, _framed_server) =
            inbound_result.unwrap();

        assert_eq!(
            peer_id_from_client,
            NodeIdentity::from_seed(&rxrpl_crypto::Seed::from_passphrase("http-node-b")).node_id
        );
        assert_eq!(peer_id_from_server, id_a.node_id);
        // Both sides should see each other's User-Agent as rxrpl/<version>.
        assert!(matches!(client_seen_software, PeerSoftware::Rxrpl(_)));
        assert!(matches!(server_seen_software, PeerSoftware::Rxrpl(_)));
    }

    #[tokio::test]
    async fn http_handshake_network_id_mismatch() {
        let ledger_hash = Hash256::new([0xBB; 32]);

        let id_server =
            NodeIdentity::from_seed(&rxrpl_crypto::Seed::from_passphrase("http-server"));
        let server_tls = tls::build_server_config(&id_server);
        let client_tls = tls::build_client_config();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let handle = tokio::spawn(async move {
            let id = NodeIdentity::from_seed(&rxrpl_crypto::Seed::from_passphrase("http-server"));
            let (tcp, _) = listener.accept().await.unwrap();
            let stream = tls::accept_tls(tcp, &server_tls).await.unwrap();
            handshake_inbound_http(stream, &id, 99, 1, &ledger_hash).await
        });

        let id = NodeIdentity::from_seed(&rxrpl_crypto::Seed::from_passphrase("http-client"));
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let stream = tls::connect_tls(tcp, &client_tls).await.unwrap();
        // Client uses network_id=1, server expects 99
        let _result = handshake_outbound_http(stream, &id, 1, 1, &ledger_hash).await;

        let server_result = handle.await.unwrap();
        assert!(server_result.is_err());
        let err = server_result.err().unwrap().to_string();
        assert!(err.contains("network_id mismatch"), "got: {err}");
    }

    /// Mainnet (network 0) handshake: rippled omits the Network-ID header, so
    /// both sides must complete the handshake with no header present. Exercises
    /// the emit-side omission and the receive-side absent-means-0 default.
    #[tokio::test]
    async fn http_handshake_mainnet_no_network_id_header() {
        let network_id = 0;
        let ledger_hash = Hash256::new([0xDD; 32]);

        let id_b = NodeIdentity::from_seed(&rxrpl_crypto::Seed::from_passphrase("mainnet-b"));
        let server_config = tls::build_server_config(&id_b);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let handle = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let stream = tls::accept_tls(tcp, &server_config).await.unwrap();
            handshake_inbound_http(stream, &id_b, network_id, 1, &ledger_hash).await
        });

        let id_a = NodeIdentity::from_seed(&rxrpl_crypto::Seed::from_passphrase("mainnet-a"));
        let client_config = tls::build_client_config();
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let stream = tls::connect_tls(tcp, &client_config).await.unwrap();

        let result = handshake_outbound_http(stream, &id_a, network_id, 1, &ledger_hash).await;
        assert!(
            result.is_ok(),
            "mainnet outbound failed: {:?}",
            result.err()
        );
        let inbound = handle.await.unwrap();
        assert!(
            inbound.is_ok(),
            "mainnet inbound failed: {:?}",
            inbound.err()
        );

        // And the headers we build for network 0 carry no Network-ID at all.
        let id = NodeIdentity::from_seed(&rxrpl_crypto::Seed::from_passphrase("hdr-check"));
        let headers = build_upgrade_headers(&id, &Hash256::new([0x01; 32]), 0, &ledger_hash);
        assert!(!headers.iter().any(|(k, _)| k == "Network-ID"));
        let headers_net2 = build_upgrade_headers(&id, &Hash256::new([0x01; 32]), 2, &ledger_hash);
        assert!(
            headers_net2
                .iter()
                .any(|(k, v)| k == "Network-ID" && v == "2")
        );
    }

    #[tokio::test]
    async fn http_handshake_self_connection() {
        let network_id = 42;
        let ledger_hash = Hash256::new([0xCC; 32]);

        let id = NodeIdentity::from_seed(&rxrpl_crypto::Seed::from_passphrase("self-node"));
        let id_clone = NodeIdentity::from_seed(&rxrpl_crypto::Seed::from_passphrase("self-node"));
        let server_config = tls::build_server_config(&id);
        let client_config = tls::build_client_config();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let handle = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let stream = tls::accept_tls(tcp, &server_config).await.unwrap();
            handshake_inbound_http(stream, &id, network_id, 1, &ledger_hash).await
        });

        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let stream = tls::connect_tls(tcp, &client_config).await.unwrap();
        let result = handshake_outbound_http(stream, &id_clone, network_id, 1, &ledger_hash).await;

        // Either side should detect self-connection
        let client_is_err = result.is_err();
        let server_result = handle.await.unwrap();
        let server_is_err = server_result.is_err();

        assert!(
            client_is_err || server_is_err,
            "at least one side should detect self-connection"
        );
    }
}
