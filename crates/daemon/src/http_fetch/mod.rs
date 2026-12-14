//! One bounded HTTP GET, shared by the catalog fetch and the update
//! check.
//!
//! The ceiling is enforced twice, exactly like the source's
//! `readBoundedJson`: a declared `content-length` over the limit
//! refuses before any body arrives, and a chunked response is cut
//! while it streams. Callers keep their own client (their own
//! timeout) and map [`FetchError`] to their own sentences — the
//! transport rules live here once, the wording stays at the caller.

/// Why a bounded fetch refused, in transport terms. Each caller maps
/// these to the sentences its own surface already speaks.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FetchError {
    /// The request never completed (connect, TLS, read): the
    /// transport error's own message.
    Transport(String),
    /// The server answered a non-success status.
    HttpStatus(u16),
    /// A declared content length already over the ceiling.
    DeclaredTooLarge { declared: u64, ceiling: u64 },
    /// The streamed body crossed the ceiling.
    BodyTooLarge { ceiling: u64 },
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, format: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Transport(message) => format.write_str(message),
            FetchError::HttpStatus(status) => write!(format, "HTTP {status}"),
            FetchError::DeclaredTooLarge { declared, .. } => {
                write!(format, "declared length {declared} over the ceiling")
            }
            FetchError::BodyTooLarge { .. } => format.write_str("body over the ceiling"),
        }
    }
}

impl std::error::Error for FetchError {}

/// GET `url` through `client`, refusing any body over `ceiling`
/// bytes. `user_agent`, when given, rides the request (some APIs
/// refuse UA-less requests outright).
pub(crate) async fn get_bounded(
    client: &reqwest::Client,
    url: &str,
    ceiling: u64,
    user_agent: Option<&str>,
) -> Result<Vec<u8>, FetchError> {
    let mut request = client.get(url);
    if let Some(user_agent) = user_agent {
        request = request.header(reqwest::header::USER_AGENT, user_agent);
    }
    let mut response = request
        .send()
        .await
        .map_err(|error| FetchError::Transport(error.to_string()))?;
    let status = response.status();
    if !status.is_success() {
        return Err(FetchError::HttpStatus(status.as_u16()));
    }
    if let Some(declared) = response.content_length()
        && declared > ceiling
    {
        return Err(FetchError::DeclaredTooLarge { declared, ceiling });
    }
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| FetchError::Transport(error.to_string()))?
    {
        if body.len() as u64 + chunk.len() as u64 > ceiling {
            return Err(FetchError::BodyTooLarge { ceiling });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Serves one canned HTTP response and captures the request head
    /// (method line + headers) the client sent.
    async fn serve_once(response: Vec<u8>) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("bound address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut head = vec![0u8; 8192];
            let mut request = String::new();
            loop {
                let read = socket.read(&mut head).await.expect("read request");
                if read == 0 {
                    break;
                }
                request.push_str(&String::from_utf8_lossy(&head[..read]));
                if request.contains("\r\n\r\n") {
                    break;
                }
            }
            socket.write_all(&response).await.expect("write response");
            request
        });
        (format!("http://{addr}/"), server)
    }

    #[tokio::test]
    async fn a_bounded_body_arrives_and_the_user_agent_rides() {
        let (url, server) = serve_once(
            b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\nhello".to_vec(),
        )
        .await;
        let body = get_bounded(
            &reqwest::Client::new(),
            &url,
            1024,
            Some("openbutlerd/test"),
        )
        .await
        .expect("the bounded fetch succeeds");
        assert_eq!(body, b"hello");
        let request = server.await.expect("the server task");
        assert!(
            request
                .to_ascii_lowercase()
                .contains("user-agent: openbutlerd/test"),
            "the declared user agent rides the request: {request}"
        );
    }

    #[tokio::test]
    async fn a_non_success_status_is_named() {
        let (url, server) = serve_once(
            b"HTTP/1.1 503 Nope\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_vec(),
        )
        .await;
        let error = get_bounded(&reqwest::Client::new(), &url, 1024, None)
            .await
            .expect_err("a 503 must refuse");
        assert_eq!(error, FetchError::HttpStatus(503));
        assert_eq!(error.to_string(), "HTTP 503");
        let _ = server.await;
    }

    #[tokio::test]
    async fn a_declared_length_over_the_ceiling_refuses_before_the_body() {
        let (url, server) = serve_once(
            b"HTTP/1.1 200 OK\r\ncontent-length: 999999\r\nconnection: close\r\n\r\n".to_vec(),
        )
        .await;
        let error = get_bounded(&reqwest::Client::new(), &url, 1024, None)
            .await
            .expect_err("a declared over-ceiling length must refuse");
        assert_eq!(
            error,
            FetchError::DeclaredTooLarge {
                declared: 999_999,
                ceiling: 1024,
            }
        );
        let _ = server.await;
    }

    #[tokio::test]
    async fn a_chunked_body_is_cut_at_the_ceiling() {
        let (url, server) = serve_once(
            b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n6\r\n123456\r\n6\r\n123456\r\n0\r\n\r\n"
                .to_vec(),
        )
        .await;
        let error = get_bounded(&reqwest::Client::new(), &url, 10, None)
            .await
            .expect_err("a streamed body over the ceiling must refuse");
        assert_eq!(error, FetchError::BodyTooLarge { ceiling: 10 });
        let _ = server.await;
    }
}
