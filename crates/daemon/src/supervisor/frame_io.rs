//! Frame I/O on the control plane's WebSocket.

use std::collections::VecDeque;

use futures_util::{SinkExt, StreamExt};
use openbutler_protocol::{DaemonResponse, FrameDecoder};
use tokio_tungstenite::tungstenite::Message;

use super::PlaneSocket;

/// One newline-framed JSON answer over the WebSocket, in binary the way
/// the host's own socket sends it.
pub(super) async fn send_frame(ws: &mut PlaneSocket, response: &DaemonResponse) -> Result<(), ()> {
    let mut bytes = serde_json::to_vec(response).map_err(|_| ())?;
    bytes.push(b'\n');
    ws.send(Message::Binary(bytes.into())).await.map_err(|_| ())
}

/// One request frame off the WebSocket: text and binary both carry the
/// same newline-delimited JSON the decoder expects.
pub(super) async fn read_ws_frame(
    ws: &mut PlaneSocket,
    decoder: &mut FrameDecoder,
    pending: &mut VecDeque<Vec<u8>>,
) -> Option<Vec<u8>> {
    loop {
        if let Some(frame) = pending.pop_front() {
            return Some(frame);
        }
        match ws.next().await {
            Some(Ok(Message::Text(text))) => {
                let frames = decoder.append(text.as_bytes()).ok()?;
                pending.extend(frames);
            }
            Some(Ok(Message::Binary(bytes))) => {
                let frames = decoder.append(&bytes).ok()?;
                pending.extend(frames);
            }
            Some(Ok(_)) => continue,
            Some(Err(_)) | None => return None,
        }
    }
}
