/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Peers that stop answering must not stall a request forever: TLS handshake and response
//! timeouts, HTTP/2 keep-alive pings, and one retry of a safe request whose connection died.

use std::convert::Infallible;
use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use net::async_runtime::{spawn_blocking_task, spawn_task};
use net::connector::{
    BoxedBody, CACertificates, CertificateErrorOverrideManager, NetworkTimeouts, ServoClient,
    create_http_client_with_timeouts, create_tls_config,
};
use net::http_loader::{SendRequestError, bodyless_copy, send_request};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Generous upper bound for anything the limits below should cut short.
const QUICK: Duration = Duration::from_secs(5);

fn timeouts() -> NetworkTimeouts {
    NetworkTimeouts {
        connect: Duration::from_secs(2),
        tls_handshake: Some(Duration::from_millis(300)),
        http2_keep_alive_interval: Some(Duration::from_millis(300)),
        http2_keep_alive_timeout: Duration::from_millis(300),
        tcp_keep_alive: Some(Duration::from_secs(30)),
    }
}

fn client(timeouts: NetworkTimeouts) -> ServoClient {
    // Starts the shared runtime the client spawns its connection tasks on.
    let _ = net::test_util::create_embedder_proxy();
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let tls = create_tls_config(
        CACertificates::Default,
        true, /* ignore_certificate_errors: the test server is self-signed */
        CertificateErrorOverrideManager::new(),
    );
    create_http_client_with_timeouts(tls, timeouts)
}

fn get(url: &str) -> Request<BoxedBody> {
    Request::builder()
        .method(Method::GET)
        .uri(url)
        .body(Empty::new().map_err(|_| unreachable!()).boxed())
        .unwrap()
}

async fn listen() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

/// Reads until the end of the request headers (the tests only send bodyless requests).
async fn read_request(stream: &mut TcpStream) {
    let mut request = Vec::new();
    let mut buf = [0u8; 1024];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut buf).await.unwrap();
        if n == 0 {
            return;
        }
        request.extend_from_slice(&buf[..n]);
    }
}

#[test]
fn tls_handshake_that_never_completes_times_out() {
    let client = client(timeouts());
    spawn_blocking_task(async move {
        // Accepts the TCP connection and then says nothing.
        let (listener, port) = listen().await;
        spawn_task(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });

        let start = Instant::now();
        let result = tokio::time::timeout(
            QUICK,
            send_request(
                &client,
                get(&format!("https://127.0.0.1:{port}/")),
                None,
                None,
            ),
        )
        .await
        .expect("the TLS handshake limit did not end the request");
        match result {
            Err(SendRequestError::Hyper(error)) => assert!(error.is_connect(), "{error:?}"),
            other => panic!("expected a connect error, got {other:?}"),
        }
        assert!(start.elapsed() < QUICK);
    });
}

#[test]
fn response_that_never_arrives_times_out() {
    let client = client(timeouts());
    spawn_blocking_task(async move {
        // Reads the request and never answers.
        let (listener, port) = listen().await;
        spawn_task(async move {
            let mut held = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                read_request(&mut stream).await;
                held.push(stream);
            }
        });

        let limit = Duration::from_millis(300);
        let result = tokio::time::timeout(
            QUICK,
            send_request(
                &client,
                get(&format!("http://127.0.0.1:{port}/")),
                None,
                Some(limit),
            ),
        )
        .await
        .expect("the response limit did not end the request");
        assert!(matches!(result, Err(SendRequestError::TimedOut(l)) if l == limit));
    });
}

/// Serves `http://127.0.0.1:<port>/`: the first connection reads the request and closes without
/// answering, like a keep-alive connection the server dropped; later ones answer 200.
async fn server_that_drops_the_first_connection() -> (u16, Arc<AtomicUsize>) {
    let (listener, port) = listen().await;
    let connections = Arc::new(AtomicUsize::new(0));
    let counter = connections.clone();
    spawn_task(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let n = counter.fetch_add(1, Ordering::SeqCst);
            spawn_task(async move {
                read_request(&mut stream).await;
                if n > 0 {
                    let _ = stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                        .await;
                }
            });
        }
    });
    (port, connections)
}

#[test]
fn safe_request_is_sent_again_when_its_connection_dies() {
    let client = client(timeouts());
    spawn_blocking_task(async move {
        let (port, connections) = server_that_drops_the_first_connection().await;
        let request = get(&format!("http://127.0.0.1:{port}/"));
        let replay = Some(bodyless_copy(&request));

        let response = send_request(&client, request, replay, Some(QUICK))
            .await
            .expect("the retry should have succeeded");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(connections.load(Ordering::SeqCst), 2);
    });
}

#[test]
fn request_without_replay_is_not_sent_again() {
    let client = client(timeouts());
    spawn_blocking_task(async move {
        let (port, connections) = server_that_drops_the_first_connection().await;
        let result = send_request(
            &client,
            get(&format!("http://127.0.0.1:{port}/")),
            None,
            Some(QUICK),
        )
        .await;
        assert!(
            matches!(result, Err(SendRequestError::Hyper(_))),
            "{result:?}"
        );
        assert_eq!(connections.load(Ordering::SeqCst), 1);
    });
}

/// An HTTP/2 server over TLS, as most big sites are.
async fn h2_server() -> u16 {
    let certificates = CertificateDer::pem_reader_iter(&mut Cursor::new(include_bytes!(
        "self_signed_certificate_for_testing.crt"
    )))
    .collect::<Result<Vec<_>, _>>()
    .unwrap();
    let key = PrivateKeyDer::from_pem_reader(&mut Cursor::new(include_bytes!(
        "privatekey_for_testing.key"
    )))
    .unwrap();
    let mut config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certificates, key)
        .unwrap();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));

    let (listener, port) = listen().await;
    spawn_task(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            spawn_task(async move {
                let Ok(stream) = acceptor.accept(stream).await else {
                    return;
                };
                let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(|_: Request<Incoming>| async {
                            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from("ok"))))
                        }),
                    )
                    .await;
            });
        }
    });
    port
}

/// A TCP relay to `backend`. Setting the returned flag makes every connection open at that
/// moment silently swallow all traffic, like a NAT that forgot it; newer connections still work.
async fn freezable_relay(backend: u16) -> (u16, Arc<AtomicBool>, Arc<AtomicUsize>) {
    let (listener, port) = listen().await;
    let freeze = Arc::new(AtomicBool::new(false));
    let connections = Arc::new(AtomicUsize::new(0));
    let (freeze_all, counter) = (freeze.clone(), connections.clone());
    spawn_task(async move {
        while let Ok((client_side, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            // Each connection gets its own flag, set by the shared one only while it is open.
            let frozen = Arc::new(AtomicBool::new(false));
            let watcher = frozen.clone();
            let freeze_all = freeze_all.clone();
            let was_frozen = freeze_all.load(Ordering::SeqCst);
            spawn_task(async move {
                if was_frozen {
                    return;
                }
                while !freeze_all.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                watcher.store(true, Ordering::SeqCst);
            });
            let server_side = TcpStream::connect(("127.0.0.1", backend)).await.unwrap();
            let (client_read, client_write) = client_side.into_split();
            let (server_read, server_write) = server_side.into_split();
            spawn_task(pump(client_read, server_write, frozen.clone()));
            spawn_task(pump(server_read, client_write, frozen));
        }
    });
    (port, freeze, connections)
}

async fn pump(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    frozen: Arc<AtomicBool>,
) {
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        if frozen.load(Ordering::SeqCst) {
            // Swallow the data and keep both sockets open: the peer sees silence, not a close.
            continue;
        }
        if to.write_all(&buf[..n]).await.is_err() {
            return;
        }
    }
}

#[test]
fn dead_http2_connection_is_detected_by_pings_and_the_request_retried() {
    let client = client(timeouts());
    spawn_blocking_task(async move {
        let backend = h2_server().await;
        let (port, freeze, connections) = freezable_relay(backend).await;
        let url = format!("https://localhost:{port}/");

        let response = send_request(&client, get(&url), None, Some(QUICK))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.version(), http::Version::HTTP_2);
        response.into_body().collect().await.unwrap();

        // The pooled connection goes silent; the next request is multiplexed onto it.
        freeze.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(20)).await;
        let request = get(&url);
        let replay = Some(bodyless_copy(&request));
        let start = Instant::now();
        let response = send_request(&client, request, replay, Some(Duration::from_secs(30)))
            .await
            .expect("the request should have moved to a new connection");
        assert_eq!(response.status(), StatusCode::OK);
        assert!(start.elapsed() < QUICK, "took {:?}", start.elapsed());
        assert_eq!(connections.load(Ordering::SeqCst), 2);
    });
}
