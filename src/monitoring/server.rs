//! The HTTP side: three paths, GET only, one request per connection.
//!
//! hyper and hyper-util are what loxwebsocket already brings along, so serving
//! this costs no further crate.

use std::convert::Infallible;
use std::io::{self, Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Full;
use hyper::header::{ALLOW, CACHE_CONTROL, CONTENT_TYPE, HeaderValue};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use log::debug;
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::{JoinHandle, JoinSet};

use super::{Monitor, Overall};
use crate::config::AppConfig;

/// Connections from other hosts served at once; one more is closed unanswered.
const MAX_REMOTE_CONNECTIONS: usize = 64;

/// The same for this host, counted apart so that nothing on the network can
/// keep [`healthcheck`] waiting.
const MAX_LOCAL_CONNECTIONS: usize = 8;

/// How long one connection may take from accept to close.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);

/// Pause after a failed accept, which usually means no file descriptors.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(500);

/// How long [`healthcheck`] waits; Docker is told five seconds.
const HEALTHCHECK_TIMEOUT: Duration = Duration::from_secs(3);

/// The most [`healthcheck`] reads of an answer.
const HEALTHCHECK_ANSWER_LIMIT: u64 = 16 * 1024;

/// The running endpoint.
pub(crate) struct Server {
    task: JoinHandle<()>,
    #[cfg(test)]
    address: SocketAddr,
}

impl Server {
    /// Close the port and every connection on it.
    pub(crate) async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

/// Bind `address` and answer on it until [`Server::stop`].
pub(crate) async fn start(address: SocketAddr, monitor: Arc<Monitor>) -> io::Result<Server> {
    let listener = TcpListener::bind(address).await?;
    #[cfg(test)]
    let address = listener.local_addr()?;
    Ok(Server {
        task: tokio::spawn(serve(listener, monitor)),
        #[cfg(test)]
        address,
    })
}

/// Who may be served right now.
struct Slots {
    local: Arc<Semaphore>,
    remote: Arc<Semaphore>,
}

impl Slots {
    fn new() -> Self {
        Self {
            local: Arc::new(Semaphore::new(MAX_LOCAL_CONNECTIONS)),
            remote: Arc::new(Semaphore::new(MAX_REMOTE_CONNECTIONS)),
        }
    }

    /// A slot for a connection from `peer` to our address `ours`, if one is
    /// free. A peer with our own address is this host as much as loopback is.
    fn admit(&self, peer: IpAddr, ours: IpAddr) -> Option<OwnedSemaphorePermit> {
        let peer = peer.to_canonical();
        let slots = if peer.is_loopback() || peer == ours.to_canonical() {
            &self.local
        } else {
            &self.remote
        };
        Arc::clone(slots).try_acquire_owned().ok()
    }
}

async fn serve(listener: TcpListener, monitor: Arc<Monitor>) {
    // Owned by this task, so that stopping it ends the connections as well.
    let mut connections = JoinSet::new();
    let slots = Slots::new();
    loop {
        while connections.try_join_next().is_some() {}
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                debug!("Monitoring endpoint could not accept a connection: {e}");
                tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                continue;
            }
        };
        let slot = stream
            .local_addr()
            .ok()
            .and_then(|ours| slots.admit(peer.ip(), ours.ip()));
        let Some(slot) = slot else {
            debug!("Monitoring endpoint is busy, closing a connection from {peer}");
            continue;
        };
        let monitor = Arc::clone(&monitor);
        connections.spawn(async move {
            let _slot = slot;
            let service = service_fn(move |request| {
                let response = respond(&request, &monitor);
                async move { Ok::<_, Infallible>(response) }
            });
            let connection = hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(TokioIo::new(stream), service);
            // Covers a client that never finishes its request as well as one
            // that never reads the answer.
            match tokio::time::timeout(CONNECTION_TIMEOUT, connection).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => debug!("Monitoring connection failed: {e}"),
                Err(_) => debug!("Monitoring connection timed out"),
            }
        });
    }
}

fn respond<B>(request: &Request<B>, monitor: &Monitor) -> Response<Full<Bytes>> {
    let path = request.uri().path();
    if !matches!(path, "/health" | "/live" | "/metrics") {
        return plain(StatusCode::NOT_FOUND, "not found\n");
    }
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        let mut response = plain(StatusCode::METHOD_NOT_ALLOWED, "GET only\n");
        response
            .headers_mut()
            .insert(ALLOW, HeaderValue::from_static("GET, HEAD"));
        return response;
    }
    match path {
        "/health" => {
            let health = monitor.health();
            let status = match health.status() {
                Overall::Ok | Overall::Degraded => StatusCode::OK,
                Overall::Down => StatusCode::SERVICE_UNAVAILABLE,
            };
            let body = serde_json::to_vec(&health).unwrap_or_default();
            answer(status, "application/json", body)
        }
        "/metrics" => answer(
            StatusCode::OK,
            "text/plain; version=0.0.4; charset=utf-8",
            monitor.prometheus(),
        ),
        _ => plain(StatusCode::OK, "ok\n"),
    }
}

fn plain(status: StatusCode, body: &'static str) -> Response<Full<Bytes>> {
    answer(status, "text/plain; charset=utf-8", body)
}

fn answer(
    status: StatusCode,
    content_type: &'static str,
    body: impl Into<Bytes>,
) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(body.into()));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Ask the relay running with this configuration how it is, for `--healthcheck`.
///
/// Returns what it answered, or why that is not good enough. The request is
/// written by hand: it is one line, and this runs every thirty seconds in a
/// process of its own that should start and end quickly.
pub fn healthcheck(config: &AppConfig) -> Result<String, String> {
    let Some(address) = config.monitoring.address() else {
        return Err(
            "the monitoring endpoint is switched off ('enabled = false' in [monitoring])".into(),
        );
    };
    ask(reachable(address))
        .map_err(|e| format!("no answer from the monitoring endpoint on {address}: {e}"))
        .and_then(|(status, body)| match status.as_str() {
            "200" => Ok(body),
            _ => Err(format!("status {status}: {body}")),
        })
}

/// Listening on every address is asked on this machine's own.
fn reachable(mut address: SocketAddr) -> SocketAddr {
    if address.ip().is_unspecified() {
        address.set_ip(match address {
            SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
    }
    address
}

/// `GET /health`, as status code and body.
fn ask(address: SocketAddr) -> io::Result<(String, String)> {
    let mut stream = std::net::TcpStream::connect_timeout(&address, HEALTHCHECK_TIMEOUT)?;
    stream.set_read_timeout(Some(HEALTHCHECK_TIMEOUT))?;
    stream.set_write_timeout(Some(HEALTHCHECK_TIMEOUT))?;
    write!(
        stream,
        "GET /health HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )?;
    let mut answer = Vec::new();
    stream
        .take(HEALTHCHECK_ANSWER_LIMIT)
        .read_to_end(&mut answer)?;
    let answer = String::from_utf8_lossy(&answer);
    let (head, body) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
    let status = head
        .strip_prefix("HTTP/1.")
        .and_then(|rest| rest.split_ascii_whitespace().nth(1))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "that is not HTTP"))?;
    Ok((status.to_owned(), body.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitoring::testing::monitor;
    use crate::process::testing::config;

    fn request(method: Method, path: &str) -> Request<()> {
        Request::builder()
            .method(method)
            .uri(path)
            .body(())
            .expect("a request")
    }

    #[test]
    fn each_path_answers_for_itself() {
        let monitor = monitor(config(), false);
        let status = |method, path| respond(&request(method, path), &monitor).status();

        // Nothing is connected, but the process runs.
        assert_eq!(status(Method::GET, "/live"), 200);
        assert_eq!(status(Method::GET, "/health"), 503);
        assert_eq!(status(Method::GET, "/health?verbose"), 503);
        assert_eq!(status(Method::HEAD, "/metrics"), 200);
        assert_eq!(status(Method::GET, "/"), 404);
        assert_eq!(status(Method::POST, "/health"), 405);
    }

    #[test]
    fn other_hosts_cannot_take_the_slots_of_this_one() {
        let ip = |text: &str| text.parse::<IpAddr>().expect("an address");
        let slots = Slots::new();
        let ours = ip("192.0.2.7");

        let crowd: Vec<_> = (0..MAX_REMOTE_CONNECTIONS)
            .map(|_| slots.admit(ip("192.0.2.99"), ours).expect("a free slot"))
            .collect();
        assert!(slots.admit(ip("192.0.2.100"), ours).is_none());

        for peer in ["127.0.0.1", "::1", "::ffff:127.0.0.1", "192.0.2.7"] {
            assert!(slots.admit(ip(peer), ours).is_some(), "{peer}");
        }

        drop(crowd);
        assert!(slots.admit(ip("192.0.2.100"), ours).is_some());
    }

    #[test]
    fn an_unspecified_address_is_asked_on_localhost() {
        for (listen, asked) in [
            ("0.0.0.0:9109", "127.0.0.1:9109"),
            ("[::]:9109", "[::1]:9109"),
            ("192.0.2.7:80", "192.0.2.7:80"),
        ] {
            let listen: SocketAddr = listen.parse().expect("an address");
            assert_eq!(reachable(listen).to_string(), asked);
        }
    }

    #[test]
    fn a_healthcheck_without_an_endpoint_fails() {
        let mut config = AppConfig::default();
        config.monitoring.enabled = false;
        let error = healthcheck(&config).expect_err("nothing to ask");
        assert!(error.contains("switched off"), "{error}");
    }

    /// Server and healthcheck against each other, over a real socket.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_healthcheck_reads_what_the_server_says() {
        let any = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let server = start(any, Arc::new(monitor(config(), false)))
            .await
            .expect("a free port");
        let mut config = AppConfig::default();
        config.monitoring.listen = server.address.to_string();

        let check = {
            let config = config.clone();
            tokio::task::spawn_blocking(move || healthcheck(&config))
        };
        let error = check.await.expect("no panic").expect_err("it is down");
        assert!(error.starts_with("status 503: {"), "{error}");
        assert!(error.contains(r#""status":"down""#), "{error}");

        // Stopping frees the port, which the re-exec after a config change
        // needs.
        let address = server.address;
        server.stop().await;
        drop(TcpListener::bind(address).await.expect("the port is free"));
        let check = tokio::task::spawn_blocking(move || healthcheck(&config));
        let error = check.await.expect("no panic").expect_err("nobody is there");
        assert!(error.starts_with("no answer"), "{error}");
    }
}
