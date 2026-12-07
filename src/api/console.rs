use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{routing::get, Router};
use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::debug;

use super::ApiImpl;
use crate::orchestrator::OrchestratorError;
use crate::types::SandboxId;

pub(crate) fn router<I: AsRef<ApiImpl> + Clone + Send + Sync + 'static>(state: I) -> Router {
    Router::new()
        .route("/sandboxes/{sandbox_id}/vnc", get(connect::<I>))
        .with_state(state)
}

async fn connect<I: AsRef<ApiImpl>>(
    State(state): State<I>,
    Path(id): Path<String>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let api = state.as_ref();
    if !api.has_valid_api_key(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Ok(id) = SandboxId::parse_str(&id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let stream = match api.orchestrator().connect_console(id).await {
        Ok(Some(stream)) => stream,
        Ok(None) | Err(OrchestratorError::SandboxNotFound(_)) => {
            return StatusCode::NOT_FOUND.into_response()
        }
        Err(OrchestratorError::InvalidSandboxState { .. }) => {
            return StatusCode::CONFLICT.into_response()
        }
        Err(error) => {
            debug!(sandbox_id = %id, %error, "VNC connection failed");
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };
    upgrade
        .protocols(["binary"])
        .max_message_size(1024 * 1024)
        .max_frame_size(1024 * 1024)
        .on_upgrade(move |socket| async move {
            if let Err(error) = relay(socket, stream).await {
                debug!(sandbox_id = %id, %error, "VNC connection closed");
            }
        })
}

async fn relay(socket: WebSocket, vnc: TcpStream) -> anyhow::Result<()> {
    let (mut client_out, mut client_in) = socket.split();
    let (mut vnc_in, mut vnc_out) = vnc.into_split();
    let to_client = async {
        let mut buffer = vec![0; 32 * 1024];
        loop {
            let size = vnc_in.read(&mut buffer).await?;
            if size == 0 {
                return Ok(());
            }
            client_out
                .send(Message::Binary(buffer[..size].to_vec().into()))
                .await?;
        }
    };
    let to_vnc = async {
        while let Some(message) = client_in.next().await {
            match message? {
                Message::Binary(bytes) => vnc_out.write_all(&bytes).await?,
                Message::Ping(_) | Message::Pong(_) => {}
                _ => break,
            }
        }
        Ok(())
    };
    tokio::select! {
        result = to_client => result,
        result = to_vnc => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message as ClientMessage;

    #[tokio::test]
    async fn console_relays_binary_rfb_in_both_directions() -> anyhow::Result<()> {
        let rfb = TcpListener::bind("127.0.0.1:0").await?;
        let rfb_address = rfb.local_addr()?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("ws://{}/vnc", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let router = Router::new().route(
                "/vnc",
                get(move |ws: WebSocketUpgrade| async move {
                    let stream = TcpStream::connect(rfb_address).await.unwrap();
                    ws.on_upgrade(move |socket| async move {
                        relay(socket, stream).await.unwrap();
                    })
                }),
            );
            axum::serve(listener, router).await.unwrap();
        });
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let (mut client, _) = tokio_tungstenite::connect_async(url).await?;
            let (mut peer, _) = rfb.accept().await?;
            let version = b"RFB 003.008\n";
            peer.write_all(version).await?;
            assert_eq!(
                client.next().await.unwrap()?.into_data(),
                version.as_slice()
            );
            client
                .send(ClientMessage::Binary(version.to_vec().into()))
                .await?;
            let mut received = [0; 12];
            peer.read_exact(&mut received).await?;
            assert_eq!(&received, version);
            Ok::<_, anyhow::Error>(())
        })
        .await;
        server.abort();
        result??;
        Ok(())
    }
}
