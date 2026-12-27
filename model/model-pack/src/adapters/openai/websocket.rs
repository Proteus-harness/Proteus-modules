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
        Message, Utf8Bytes,
        handshake::{client::generate_key, derive_accept_key},
        protocol::{Role, frame::coding::CloseCode},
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
    cooldown: Mutex<Cooldown>,
}

// A gateway may accept the upgrade, then return Try Again Later on every
// response.create. HTTP success does not prove that WebSocket has recovered.
#[derive(Default)]
struct Cooldown {
    until: Option<Instant>,
    overload_delay: Duration,
}

impl Cooldown {
    fn active(&self, now: Instant) -> bool {
        self.until.is_some_and(|until| now < until)
    }

    fn defer(&mut self, now: Instant, overloaded: bool) {
        const BASE: Duration = Duration::from_secs(300);
        const LIMIT: Duration = Duration::from_secs(3600);
        let delay = if overloaded {
            self.overload_delay = (self.overload_delay * 2).clamp(BASE, LIMIT);
            self.overload_delay
        } else {
            BASE
        };
        // A concurrent failure must not shorten an existing cooldown.
        self.until = self.until.max(Some(now + delay));
    }

    fn completed(&mut self, now: Instant) {
        if !self.active(now) {
            *self = Self::default();
        }
    }
}

enum Disconnect {
    Closed(CloseCode),
    Other(&'static str),
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ResponsesPool")
    }
}

// Responses caps the lifetime of a connection independently of activity. Leave
// headroom for the next generation, but never interrupt a running response.
const MAX_REUSE_AGE: Duration = Duration::from_secs(55 * 60);

pub(super) struct Socket {
    scope: Scope,
    headers: HeaderMap,
    wire: Wire,
    prefix: Option<Prefix>,
    opened: Instant,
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
            let remaining = MAX_REUSE_AGE.saturating_sub(socket.opened.elapsed());
            let expiry = tokio::time::sleep(remaining.min(Duration::from_secs(300)));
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
    // A write may have reached the server. Let the workflow decide whether
    // to retry from its checkpoint; only change transport for future calls.
    fn disconnected(&self, reason: Disconnect) -> ModelFailure {
        let overloaded = matches!(reason, Disconnect::Closed(CloseCode::Again));
        self.cooldown
            .lock()
            .unwrap()
            .defer(Instant::now(), overloaded);
        let detail = match reason {
            Disconnect::Closed(code) => format!("close code {}", u16::from(code)),
            Disconnect::Other(detail) => detail.to_owned(),
        };
        ModelFailure::new(
            ModelFailureKind::StreamDisconnected,
            format!("Responses WebSocket disconnected ({detail})"),
        )
    }

    pub async fn acquire(
        &self,
        client: &OpenAiResponsesClient,
        scope: Scope,
        auth: &HeaderMap,
        identity: &HeaderMap,
    ) -> Option<Socket> {
        if self.cooldown.lock().unwrap().active(Instant::now()) {
            return None;
        }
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
            && socket.opened.elapsed() < MAX_REUSE_AGE
            && socket.ready().await
        {
            return Some(socket);
        }
        // Only the upgrade is replayable over HTTP. Never retry an ambiguous send.
        let opened = Instant::now();
        let Ok(Ok(wire)) =
            tokio::time::timeout(Duration::from_secs(3), connect(&client.base_url, &headers)).await
        else {
            self.cooldown.lock().unwrap().defer(Instant::now(), false);
            return None;
        };
        Some(Socket {
            scope,
            headers,
            wire,
            prefix: None,
            opened,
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

async fn read(wire: &mut Wire) -> Result<Utf8Bytes, Disconnect> {
    loop {
        match wire.next().await {
            Some(Ok(Message::Text(text))) => return Ok(text),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            // Report the code without exposing arbitrary peer-supplied text.
            Some(Ok(Message::Close(Some(frame)))) => {
                return Err(Disconnect::Closed(frame.code));
            }
            Some(Ok(Message::Close(None))) | None => {
                return Err(Disconnect::Other("closed without code"));
            }
            Some(Err(_)) => return Err(Disconnect::Other("read failed")),
            Some(Ok(_)) => return Err(Disconnect::Other("unexpected frame")),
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
            .map_err(|_| pool.disconnected(Disconnect::Other("send failed")))?;
        // Keep the original only until we know the server recognized the reference.
        let mut full = delta.map(|_| body);
        let events = async_stream::stream! {
            let mut state = OpenAiStreamState::default();
            loop {
                let frame = match tokio::time::timeout(idle, read(&mut self.wire)).await {
                    Ok(Ok(frame)) => frame,
                    Ok(Err(detail)) => {
                        yield Ok(ModelStreamEvent::Error { failure: pool.disconnected(detail) });
                        break;
                    }
                    Err(_) => {
                        yield Ok(ModelStreamEvent::Error { failure: pool.disconnected(Disconnect::Other("idle timeout")) });
                        break;
                    }
                };
                let parsed = match decode_frame(frame, &mut full) {
                    Incoming::Ignore => continue,
                    Incoming::Expired => {
                        // Not an overload. Discard this connection and its prefix; let
                        // the workflow checkpoint any completed tools before retrying
                        // with fresh credentials. Don't replay response.create here.
                        yield Ok(ModelStreamEvent::Error { failure: ModelFailure::new(
                            ModelFailureKind::StreamDisconnected,
                            "Responses WebSocket connection lifetime reached".to_owned(),
                        ) });
                        break;
                    }
                    Incoming::Replay(original) => {
                        let retry = serde_json::to_string(&original).expect("JSON value");
                        drop(original);
                        if self.wire.send(Message::Text(retry.into())).await.is_err() {
                            yield Ok(ModelStreamEvent::Error { failure: pool.disconnected(Disconnect::Other("send failed")) });
                            break;
                        }
                        continue;
                    }
                    Incoming::Event(parsed) => parsed,
                };
                let Some(mut event) = state.translate_parsed(parsed) else { continue };
                match &mut event {
                    ModelStreamEvent::Response { response } => {
                        self.prefix = prefix.completed(response);
                        self.touched = Instant::now();
                        pool.cooldown.lock().unwrap().completed(self.touched);
                        *pool.idle.lock().unwrap() = Some(Parked::new(self));
                        yield Ok(event);
                        break;
                    }
                    ModelStreamEvent::Error { .. } => { yield Ok(event); break; }
                    _ => yield Ok(event),
                }
            }
        };
        Ok(Box::pin(events))
    }
}

enum Incoming {
    Ignore,
    Expired,
    Replay(Value),
    Event(Value),
}

fn decode_frame(frame: Utf8Bytes, full: &mut Option<Value>) -> Incoming {
    // Only the first wire frame can request full replay. Release the
    // retained request before decoding the usual large reply.
    let replay = full.take().filter(|_| frame.contains(MISSING_REFERENCE));
    let Ok(event) = serde_json::from_str::<Value>(frame.as_str()) else {
        return Incoming::Ignore;
    };
    if connection_limit(frame.as_str(), &event) {
        return Incoming::Expired;
    }
    if let Some(original) = replay
        && missing_reference(&event)
    {
        return Incoming::Replay(original);
    }
    Incoming::Event(event)
}

const MISSING_REFERENCE: &str = "previous_response_not_found";

fn connection_limit(frame: &str, event: &Value) -> bool {
    const CODE: &str = "websocket_connection_limit_reached";
    const NOTICE: &str = "Responses websocket connection limit reached (60 minutes). Create a new websocket connection to continue.";
    let error = match event["type"].as_str() {
        Some("error" | "response.error") => event.get("error").unwrap_or(event),
        Some("response.failed") => &event["response"]["error"],
        _ => return false,
    };
    // Preserve the literal wire guard but do not search every text response.
    (error["code"] == CODE || (error["code"].is_null() && error["message"] == NOTICE))
        && (frame.contains(CODE) || frame.contains(NOTICE))
}

fn missing_reference(event: &Value) -> bool {
    event["type"] == "error" && event["error"]["code"] == MISSING_REFERENCE
}

#[cfg(test)]
mod tests;
