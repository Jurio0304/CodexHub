//! One loopback-only HTTP CONNECT relay per managed SSH host.
use base64::{engine::general_purpose::STANDARD, Engine as _};
use sha2::{Digest, Sha256};
use std::io;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

const MAX_CONNECTIONS: usize = 64;
const HEADER_LIMIT: usize = 16 * 1024;
const HANDSHAKE: Duration = Duration::from_secs(12);
const IDLE: Duration = Duration::from_secs(10 * 60);
const DOMAINS: &[&str] = &[
    "openai.com",
    "chatgpt.com",
    "oaistatic.com",
    "oaiusercontent.com",
];

#[derive(Default)]
struct Traffic {
    upload: AtomicU64,
    download: AtomicU64,
    established: AtomicU64,
}

pub(super) struct Relay {
    port: u16,
    traffic: Arc<Traffic>,
    cancel: CancellationToken,
    worker: JoinHandle<()>,
}

impl Relay {
    pub(super) async fn bind(upstream_port: u16, token: &str) -> Result<Self, String> {
        if upstream_port == 0
            || token.len() != 64
            || !token
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err("Invalid local proxy relay configuration.".into());
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| "Could not bind the local proxy relay.")?;
        let port = listener
            .local_addr()
            .map_err(|_| "No local proxy relay address.")?
            .port();
        if port == upstream_port {
            return Err("The local proxy endpoint is unavailable.".into());
        }
        // Keep only a digest of the per-host Basic credential in the listener.
        let expected = credential_digest(token);
        let traffic = Arc::new(Traffic::default());
        let cancel = CancellationToken::new();
        let worker = tokio::spawn(serve(
            listener,
            upstream_port,
            expected,
            traffic.clone(),
            cancel.clone(),
        ));
        Ok(Self {
            port,
            traffic,
            cancel,
            worker,
        })
    }

    pub(super) fn port(&self) -> u16 {
        self.port
    }

    pub(super) fn stats(&self) -> (u64, u64, u64) {
        (
            self.traffic.upload.load(Relaxed),
            self.traffic.download.load(Relaxed),
            self.traffic.established.load(Relaxed),
        )
    }

    pub(super) fn is_alive(&self) -> bool {
        !self.worker.is_finished() && !self.cancel.is_cancelled()
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.cancel.cancel();
        // Dropping the worker's JoinSet also aborts in-flight handshakes and streams.
        self.worker.abort();
    }
}

fn credential_digest(token: &str) -> [u8; 32] {
    Sha256::digest(STANDARD.encode(format!("codexhub:{token}")).as_bytes()).into()
}

async fn serve(
    listener: TcpListener,
    upstream_port: u16,
    expected: [u8; 32],
    traffic: Arc<Traffic>,
    cancel: CancellationToken,
) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = connections.join_next(), if !connections.is_empty() => {},
            accepted = listener.accept() => {
                let Ok((socket, peer)) = accepted else { break };
                if !peer.ip().is_loopback() || connections.len() >= MAX_CONNECTIONS {
                    continue;
                }
                let traffic = traffic.clone();
                connections.spawn(async move {
                    let _ = handle(socket, upstream_port, &expected, &traffic).await;
                });
            }
        }
    }
}

// Fixed responses prevent disclosure of upstream diagnostics and proxy credentials.
const CHALLENGE: &[u8] = b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"CodexHub\"\r\nContent-Length: 0\r\n\r\n";
const BAD_REQUEST: &[u8] =
    b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
const FORBIDDEN: &[u8] =
    b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
const BAD_GATEWAY: &[u8] =
    b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
const ESTABLISHED: &[u8] = b"HTTP/1.1 200 Connection Established\r\n\r\n";

fn allowed_authority(authority: &str) -> bool {
    let Some(host) = authority.strip_suffix(":443") else {
        return false;
    };
    host.len() <= 253
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
        && DOMAINS.iter().any(|domain| {
            host == *domain
                || host
                    .strip_suffix(*domain)
                    .is_some_and(|prefix| prefix.ends_with('.'))
        })
}

fn authorize(header: &[u8], expected: &[u8; 32]) -> Result<String, &'static [u8]> {
    let mut lines = std::str::from_utf8(header)
        .map_err(|_| BAD_REQUEST)?
        .split("\r\n");
    let mut first = lines.next().ok_or(BAD_REQUEST)?.split(' ');
    let (Some("CONNECT"), Some(authority), Some("HTTP/1.0" | "HTTP/1.1"), None) =
        (first.next(), first.next(), first.next(), first.next())
    else {
        return Err(BAD_REQUEST);
    };
    let mut auth = None;
    for line in lines.take_while(|s| !s.is_empty()) {
        let (name, value) = line.split_once(':').ok_or(BAD_REQUEST)?;
        if name.is_empty()
            || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            || value.bytes().any(|c| c.is_ascii_control() && c != b'\t')
            || name.eq_ignore_ascii_case("transfer-encoding")
            || (name.eq_ignore_ascii_case("content-length") && value.trim() != "0")
        {
            return Err(BAD_REQUEST);
        }
        if name.eq_ignore_ascii_case("proxy-authorization") && auth.replace(value.trim()).is_some()
        {
            return Err(BAD_REQUEST);
        }
    }
    let (scheme, encoded) = auth.and_then(|h| h.split_once(' ')).ok_or(CHALLENGE)?;
    let digest: [u8; 32] = Sha256::digest(encoded.trim().as_bytes()).into();
    if !scheme.eq_ignore_ascii_case("basic") || &digest != expected {
        return Err(CHALLENGE);
    }
    let target = authority.to_ascii_lowercase();
    if !allowed_authority(&target) {
        return Err(FORBIDDEN);
    }
    Ok(target)
}

// Bound header memory, keeping any coalesced tunnel data inside the BufReader.
async fn read_head<R: AsyncRead + Unpin>(reader: &mut BufReader<R>) -> io::Result<Vec<u8>> {
    let mut limited = reader.take(HEADER_LIMIT as u64);
    let mut data = Vec::with_capacity(512);
    while !data.ends_with(b"\r\n\r\n") {
        if limited.read_until(b'\n', &mut data).await? == 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    Ok(data)
}

async fn open_upstream(port: u16, target: &str) -> io::Result<BufReader<TcpStream>> {
    let mut proxy = BufReader::new(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?);
    // Never forward client headers, even Host or Proxy-Authorization.
    let request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n");
    proxy.write_all(request.as_bytes()).await?;
    let head = read_head(&mut proxy).await?;
    let status = head.split(|b| *b == b'\r').next().unwrap_or_default();
    let mut fields = status.split(|b| *b == b' ');
    let version = fields.next().unwrap_or_default();
    if (version != b"HTTP/1.0" && version != b"HTTP/1.1")
        || fields.next().unwrap_or_default() != b"200"
    {
        return Err(io::ErrorKind::ConnectionRefused.into());
    }
    Ok(proxy)
}

async fn handle(
    socket: TcpStream,
    port: u16,
    expected: &[u8; 32],
    traffic: &Traffic,
) -> io::Result<()> {
    let mut client = BufReader::new(socket);
    let mut challenged = false;
    let target = loop {
        let request = match timeout(HANDSHAKE, read_head(&mut client)).await {
            Ok(Ok(head)) => authorize(&head, expected),
            Ok(Err(_)) => Err(BAD_REQUEST),
            Err(_) => return Ok(()),
        };
        match request {
            Ok(target) => break target,
            Err(response) => {
                client.write_all(response).await?;
                // Allow one retry by clients which wait for a Basic challenge.
                if response != CHALLENGE || challenged {
                    return Ok(());
                }
                challenged = true;
            }
        }
    };
    let Ok(Ok(proxy)) = timeout(HANDSHAKE, open_upstream(port, &target)).await else {
        return client.write_all(BAD_GATEWAY).await;
    };
    client.write_all(ESTABLISHED).await?;
    traffic.established.fetch_add(1, Relaxed);
    let (from_client, to_client) = tokio::io::split(client);
    let (from_proxy, to_proxy) = tokio::io::split(proxy);
    let active = AtomicBool::new(false);
    // A long, one-way model response keeps the entire connection alive.
    let transfer = async {
        tokio::try_join!(
            pump(from_client, to_proxy, &traffic.upload, &active),
            pump(from_proxy, to_client, &traffic.download, &active)
        )
    };
    tokio::pin!(transfer);
    loop {
        tokio::select! {
            result = &mut transfer => return result.map(|_| ()),
            _ = sleep(IDLE) => if !active.swap(false, Relaxed) { return Ok(()); }
        }
    }
}

async fn pump(
    mut source: impl AsyncRead + Unpin,
    mut dest: impl AsyncWrite + Unpin,
    counter: &AtomicU64,
    active: &AtomicBool,
) -> io::Result<()> {
    let mut buf = vec![0; 16 * 1024];
    loop {
        let n = source.read(&mut buf).await?;
        if n == 0 {
            return dest.shutdown().await;
        }
        timeout(Duration::from_secs(60), dest.write_all(&buf[..n])).await??;
        counter.fetch_add(n as u64, Relaxed);
        active.store(true, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(token: &str, destination: &str) -> String {
        let auth = STANDARD.encode(format!("codexhub:{token}"));
        format!("CONNECT {destination} HTTP/1.1\r\nHost: {destination}\r\nProxy-Authorization: Basic {auth}\r\n\r\n")
    }

    #[test]
    fn only_authenticated_official_https_targets_are_eligible() {
        let token = "a".repeat(64);
        let digest = credential_digest(&token);
        for host in [
            "auth.openai.com",
            "chatgpt.com",
            "cdn.oaistatic.com",
            "files.oaiusercontent.com",
        ] {
            let authority = format!("{host}:443");
            assert_eq!(
                authorize(request(&token, &authority).as_bytes(), &digest),
                Ok(authority)
            );
        }
        for target in [
            "chatgpt.com:80",
            "localhost:443",
            "127.0.0.1:443",
            "[::1]:443",
            "notopenai.com:443",
            "example.com@chatgpt.com:443",
            "openai.com.example.com:443",
            "..openai.com:443",
        ] {
            assert_eq!(
                authorize(request(&token, target).as_bytes(), &digest),
                Err(FORBIDDEN)
            );
        }
        let other_host = request(&"b".repeat(64), "api.openai.com:443");
        assert_eq!(authorize(other_host.as_bytes(), &digest), Err(CHALLENGE));
        let extra = request(&token, "chatgpt.com:443")
            .replace("Host: ", "Proxy-Authorization: Basic invalid\r\nHost: ");
        assert_eq!(authorize(extra.as_bytes(), &digest), Err(BAD_REQUEST));
    }

    #[tokio::test]
    async fn oversized_header_is_rejected_without_waiting_for_eof() {
        let input = vec![b'A'; HEADER_LIMIT + 1];
        let mut reader = BufReader::new(input.as_slice());
        let error = read_head(&mut reader).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn loopback_relay_challenges_strips_credentials_counts_and_closes() {
        timeout(Duration::from_secs(5), async {
            let fixture = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let token = "1".repeat(64);
            let relay = Relay::bind(fixture.local_addr().unwrap().port(), &token)
                .await
                .unwrap();
            assert!(relay.is_alive());
            let socket = TcpStream::connect((Ipv4Addr::LOCALHOST, relay.port()))
                .await
                .unwrap();
            let mut client = BufReader::new(socket);
            client
                .write_all(b"CONNECT chatgpt.com:443 HTTP/1.1\r\nHost: chatgpt.com:443\r\n\r\n")
                .await
                .unwrap();
            assert_eq!(read_head(&mut client).await.unwrap(), CHALLENGE);
            assert_eq!(relay.stats(), (0, 0, 0));
            let with_data = request(&token, "chatgpt.com:443") + "ping";
            client.write_all(with_data.as_bytes()).await.unwrap();

            let mut upstream = BufReader::new(fixture.accept().await.unwrap().0);
            assert_eq!(
                read_head(&mut upstream).await.unwrap(),
                b"CONNECT chatgpt.com:443 HTTP/1.1\r\nHost: chatgpt.com:443\r\n\r\n"
            );
            upstream
                .write_all(b"HTTP/1.1 200 OK\r\n\r\npong!")
                .await
                .unwrap();
            assert_eq!(read_head(&mut client).await.unwrap(), ESTABLISHED);
            let mut upload = [0; 4];
            let mut download = [0; 5];
            upstream.read_exact(&mut upload).await.unwrap();
            client.read_exact(&mut download).await.unwrap();
            assert_eq!(&upload, b"ping");
            assert_eq!(&download, b"pong!");
            assert_eq!(relay.stats(), (4, 5, 1));
            drop(relay);
            assert_eq!(client.read(&mut download).await.unwrap(), 0);
            assert_eq!(upstream.read(&mut upload).await.unwrap(), 0);
        })
        .await
        .expect("local relay fixture stalled");
    }
}
