//! One idle Responses connection per provider. No server-side response storage.
//! Only a verified continuation on the same live connection can omit its prefix.
use super::{Endpoint, OpenAiResponsesClient, OpenAiStreamState};
use crate::{
    contracts::ModelEventStream,
    model_standard::{ModelFailure, ModelFailureKind, ModelStreamEvent},
};
use anyhow::{Result, ensure};
use futures_util::{FutureExt, SinkExt, StreamExt};
use reqwest::header::HeaderMap;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        handshake::{client::generate_key, derive_accept_key},
        protocol::Role,
    },
};

mod prefix;
use prefix::Prefix;
type Wire = WebSocketStream<reqwest::Upgraded>;

#[derive(PartialEq)]
pub(super) struct Scope(String, String);

impl Scope {
    pub fn new(m: &BTreeMap<String, String>) -> Option<Self> {
        let session = m.get("session_id").filter(|s| !s.is_empty())?;
        let thread = m.get("thread_id").filter(|s| !s.is_empty())?;
        Some(Self(session.clone(), thread.clone()))
    }
}

#[derive(Default)]
pub(super) struct Pool {
    idle: Mutex<Option<Parked>>,
    retry_after: Mutex<Option<Instant>>,
}
impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ResponsesPool")
    }
}

pub(super) struct Socket {
    scope: Scope,
    headers: HeaderMap,
    wire: Wire,
    prefix: Option<Prefix>,
    touched: Instant,
}

// Service WebSocket control frames while the user reads an answer. Dropping
// the sender (including when the provider or pool is replaced) ends the task.
struct Parked {
    wake: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Option<Socket>>,
}

impl Parked {
    fn new(mut socket: Socket) -> Self {
        let (wake, mut request) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let expiry = tokio::time::sleep(Duration::from_secs(300));
            tokio::pin!(expiry);
            loop {
                tokio::select! {
                    _ = &mut expiry => return None,
                    result = &mut request => return result.ok().map(|_| socket),
                    frame = socket.wire.next() => match frame {
                        // Tungstenite automatically answers ping on the next poll.
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => (),
                        _ => return None,
                    },
                }
            }
        });
        Self { wake, task }
    }

    async fn take(self) -> Option<Socket> {
        self.wake.send(()).ok()?;
        self.task.await.ok()?
    }
}

impl Socket {
    // A silent network drop needn't produce a close frame. Probe only after
    // a pause, before sending any user data, so reconnecting is safe.
    async fn ready(&mut self) -> bool {
        if self.touched.elapsed() < Duration::from_secs(15) {
            return self.wire.next().now_or_never().is_none();
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            let cookie = b"proteus";
            self.wire
                .send(Message::Ping(cookie.as_slice().into()))
                .await
                .ok()?;
            loop {
                match self.wire.next().await?.ok()? {
                    Message::Pong(data) if data.as_ref() == cookie => return Some(()),
                    Message::Ping(_) | Message::Pong(_) => (),
                    _ => return None,
                }
            }
        })
        .await
        .is_ok_and(|pong| pong.is_some())
    }
}

impl Pool {
    pub async fn acquire(
        &self,
        client: &OpenAiResponsesClient,
        scope: Scope,
        auth: &HeaderMap,
        identity: &HeaderMap,
    ) -> Option<Socket> {
        let mut headers = auth.clone();
        headers.extend(identity.clone());
        if matches!(client.endpoint, Endpoint::Codex(_)) || client.model_profile.codex_gateway {
            headers.insert(
                "openai-beta",
                "responses_websockets=2026-02-06".parse().unwrap(),
            );
        }
        let idle = self.idle.lock().unwrap().take();
        if let Some(parked) = idle
            && let Some(mut socket) = parked.take().await
            && socket.scope == scope
            && socket.headers == headers
            && socket.ready().await
        {
            return Some(socket);
        }
        if self
            .retry_after
            .lock()
            .unwrap()
            .is_some_and(|t| t > Instant::now())
        {
            return None;
        }
        // Only the upgrade is replayable over HTTP. Never retry an ambiguous send.
        let Ok(Ok(wire)) =
            tokio::time::timeout(Duration::from_secs(3), connect(&client.base_url, &headers)).await
        else {
            *self.retry_after.lock().unwrap() = Some(Instant::now() + Duration::from_secs(300));
            return None;
        };
        Some(Socket {
            scope,
            headers,
            wire,
            prefix: None,
            touched: Instant::now(),
        })
    }
}

// Keep reqwest's proxy and TLS policy. Never follow a redirect with the
// subscription or gateway headers and never negotiate extensions we can't decode.
async fn connect(base: &str, headers: &HeaderMap) -> Result<Wire> {
    let key = generate_key();
    let response = reqwest::Client::builder()
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .build()?
        .get(format!("{base}/responses"))
        .headers(headers.clone())
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", &key)
        .send()
        .await?;
    let h = response.headers();
    let contains = |name: &str, token: &str| {
        h.get_all(name)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .any(|s| s.trim().eq_ignore_ascii_case(token))
    };
    ensure!(
        response.status() == 101
            && contains("connection", "upgrade")
            && contains("upgrade", "websocket")
            && !h.contains_key("sec-websocket-extensions")
            && !h.contains_key("sec-websocket-protocol")
            && h.get("sec-websocket-accept")
                .is_some_and(|v| v == derive_accept_key(key.as_bytes()).as_str()),
        "invalid Responses upgrade"
    );
    Ok(WebSocketStream::from_raw_socket(response.upgrade().await?, Role::Client, None).await)
}

fn disconnected() -> ModelFailure {
    ModelFailure::new(
        ModelFailureKind::StreamDisconnected,
        "Responses WebSocket disconnected",
    )
}

async fn read(wire: &mut Wire) -> Option<String> {
    loop {
        match wire.next().await? {
            Ok(Message::Text(text)) => return Some(text.to_string()),
            Ok(Message::Ping(_) | Message::Pong(_)) => continue,
            _ => return None,
        }
    }
}
impl Socket {
    pub async fn start(
        mut self,
        client: &OpenAiResponsesClient,
        mut body: Value,
    ) -> Result<ModelEventStream> {
        let pool = Arc::clone(client.websocket.as_ref().unwrap());
        let idle = client.stream_idle_timeout.duration();
        body.as_object_mut().unwrap().remove("stream");
        body["type"] = json!("response.create");
        let (prefix, delta) = Prefix::build(&body, self.prefix.take())?;
        let send = serde_json::to_string(delta.as_ref().unwrap_or(&body))?;
        self.wire
            .send(Message::Text(send.into()))
            .await
            .map_err(|_| disconnected())?;
        // Keep the original only until we know the server recognized the reference.
        let mut full = delta.map(|_| body);
        let events = async_stream::stream! {
           let mut state=OpenAiStreamState::default();
           loop {
             let Ok(Some(frame))=tokio::time::timeout(idle,read(&mut self.wire)).await else {
                yield Ok(ModelStreamEvent::Error{failure:disconnected()});
                break;
             };
             if let Some(original)=full.take() && missing_reference(&frame){
                let retry=serde_json::to_string(&original).expect("JSON value");
                drop(original);
                if self.wire.send(Message::Text(retry.into())).await.is_err(){
                   yield Ok(ModelStreamEvent::Error{failure:disconnected()});
                   break;
                }
                continue;
             }
             let Some(event)=state.translate_frame(frame) else {continue};
             match &event {
               ModelStreamEvent::Response{response}=>{
                 self.prefix=prefix.completed(response);
                 self.touched=Instant::now();
                 *pool.idle.lock().unwrap()=Some(Parked::new(self));
                 yield Ok(event);
                 break;
               }
               ModelStreamEvent::Error{..}=>{yield Ok(event);break;}
               _=>yield Ok(event)
             }
           }
        };
        Ok(Box::pin(events))
    }
}
fn missing_reference(frame: &str) -> bool {
    frame.contains("previous_response_not_found")
        && serde_json::from_str::<Value>(frame).is_ok_and(|v| {
            v["type"] == "error" && v["error"]["code"] == "previous_response_not_found"
        })
}

#[cfg(test)]
mod tests;
