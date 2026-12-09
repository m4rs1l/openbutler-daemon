//! The daemon's client to the control plane: a loopback WebSocket
//! knock plus one request frame (spec: "the daemon's
//! container-management module issues a narrow RPC to the control
//! plane over loopback with machine-identity authentication"). The
//! daemon never opens a docker socket — this client is the whole
//! outward surface, and the peer address is the identity (the plane's
//! own loopback admission rule).

use futures_util::{SinkExt, StreamExt};
use openbutler_protocol::DAEMON_PROTOCOL_VERSION;
use openbutler_protocol::envelope::{DaemonRequest, DaemonResponse};
use serde_json::{Map, Value};

/// The loopback control-plane endpoint the client always dials.
pub fn plane_url() -> String {
    format!(
        "ws://127.0.0.1:{}",
        openbutler_protocol::DEFAULT_CONTROL_PLANE_PORT
    )
}

/// One RPC: knock, ask, read the answer, close.
pub struct SandboxClient {
    url: String,
}

impl Default for SandboxClient {
    fn default() -> Self {
        Self::new()
    }
}

impl SandboxClient {
    pub fn new() -> Self {
        Self { url: plane_url() }
    }

    /// The URL under test (the real client always uses [`plane_url`]).
    pub fn with_url(url: impl Into<String>) -> Self {
        Self { url: url.into() }
    }

    /// Sends one action frame over a fresh connection and returns the
    /// envelope's `result` (or the refusal sentence as `Err`).
    pub async fn request(
        &self,
        action: &str,
        payload: Map<String, Value>,
    ) -> Result<Value, String> {
        let (mut socket, _) = tokio_tungstenite::connect_async(&self.url)
            .await
            .map_err(|error| format!("the control plane is not reachable: {error}"))?;

        socket
            .send(tokio_tungstenite::tungstenite::Message::Binary(
                knock_frame().into(),
            ))
            .await
            .map_err(|error| format!("the knock did not leave: {error}"))?;
        let ack = read_answer(&mut socket).await?;
        if ack.get("ok").and_then(Value::as_bool) != Some(true) {
            let message = ack
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("the control plane refused the knock")
                .to_owned();
            return Err(message);
        }

        let request = DaemonRequest {
            version: DAEMON_PROTOCOL_VERSION,
            id: format!("sandbox-{}", action),
            action: action.to_owned(),
            payload,
        };
        let text = request_frame(&request)
            .map_err(|error| format!("the request frame is malformed: {error}"))?;
        socket
            .send(tokio_tungstenite::tungstenite::Message::Binary(text.into()))
            .await
            .map_err(|error| format!("the request did not leave: {error}"))?;
        let answer = read_answer(&mut socket).await?;
        let response: DaemonResponse = serde_json::from_value(answer)
            .map_err(|error| format!("the answer is not an envelope: {error}"))?;
        match response {
            DaemonResponse::Success { result, .. } => Ok(result),
            DaemonResponse::Failure { error, .. } => Err(error),
        }
    }

    /// The same op from a synchronous caller (the account lifecycle
    /// runs inside the dispatch handler): dispatch itself lives on a
    /// runtime worker, where `block_on` panics ("Cannot block the
    /// current thread from within a runtime") and takes the connection
    /// with it - so the frame gets its own thread, whose runtime is
    /// the only one in that stack. Account events are rare, so the
    /// join never meets the hot path.
    pub fn sandbox_op_sync(&self, payload: Map<String, Value>) -> Result<Value, String> {
        let client = SandboxClient {
            url: self.url.clone(),
        };
        let handle = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| format!("the sandbox client runtime: {error}"))?;
            runtime.block_on(client.sandbox_op(payload))
        });
        handle.join().map_err(|panic| {
            let text = panic
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
                .unwrap_or_else(|| "unknown panic".to_owned());
            format!("the sandbox operation thread panicked: {text}")
        })?
    }

    /// The sandbox lifecycle op: one action, one payload.
    pub async fn sandbox_op(&self, payload: Map<String, Value>) -> Result<Value, String> {
        self.request("sandbox", payload).await
    }
}

/// The loopback admission frame: the peer address is the identity, so
/// the knock carries the marker `local` instead of a secret. The
/// marker must be non-empty - the admission classifier only reads an
/// `auth` frame whose token has at least one character, and the
/// loopback arm never verifies the value (the same marker
/// `connect_local_plane` presents). Newline-terminated: the plane's
/// decoder completes frames the way every other door does, and an
/// unterminated knock waits for admission until it times out.
/// Pinned byte-for-byte by the client tests.
pub fn knock_frame() -> String {
    let mut frame = serde_json::json!({
        "version": DAEMON_PROTOCOL_VERSION,
        "id": "sandbox-knock",
        "action": "auth",
        "token": "local",
    })
    .to_string();
    frame.push('\n');
    frame
}

/// One action frame: the protocol envelope, serialized once here so the
/// wire shape has a single producer - newline-terminated like every
/// other door's frames (the plane's decoder never completes a frame
/// that is not).
pub fn request_frame(request: &DaemonRequest) -> Result<String, serde_json::Error> {
    let mut frame = serde_json::to_string(request)?;
    frame.push('\n');
    Ok(frame)
}

/// Reads one JSON answer off the socket (the plane sends one frame
/// per answer; both text and binary carry the same JSON).
async fn read_answer<S>(socket: &mut tokio_tungstenite::WebSocketStream<S>) -> Result<Value, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio_tungstenite::tungstenite::Message;
    loop {
        let frame = socket
            .next()
            .await
            .ok_or_else(|| "the control plane closed before answering".to_owned())?
            .map_err(|error| format!("the answer stream broke: {error}"))?;
        let text = match frame {
            Message::Text(text) => text.to_string(),
            Message::Binary(bytes) => String::from_utf8(bytes.to_vec())
                .map_err(|_| "the answer is not utf-8".to_owned())?,
            Message::Close(_) => return Err("the control plane closed".to_owned()),
            _ => continue,
        };
        return serde_json::from_str(&text)
            .map_err(|error| format!("the answer is not json: {error}"));
    }
}
