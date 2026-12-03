//! Push server events to browsers over WebSocket channels, with the
//! `broadcast` feature.
//!
//! [`broadcast`] sends a JSON payload to everyone subscribed to a channel.
//! The channel's name says who may subscribe:
//!
//! - `orders`: public, anyone.
//! - `private-orders.7`: whoever the app's callback allows ([`authorize`]).
//! - `presence-room.1`: the same, and subscribers see who else is there.
//!
//! The browser subscribes over a WebSocket served by [`serve`], on a port of
//! its own beside [`web::serve`](crate::web::serve). Each socket gets a thread
//! of its own, not one of the web pool's, so open sockets never hold up
//! requests. For many thousands of sockets an app on `rustclamp-http` (ADR
//! 0041) drives a [`Hub`] from its own WebSocket handler instead.
//!
//! For a private or presence channel the browser first asks the web app,
//! with its session cookie, for a token: [`authorize`] answers it from the
//! app's callback, which sees the request and so `request.user()` under the
//! `auth` feature. The token is signed with `APP_KEY` and lasts a minute; the
//! socket server checks it and needs no session of its own.
//!
//! With several app instances, `Hub::use_redis` (feature `redis`) sends every broadcast
//! through Redis pub/sub, so each instance delivers it to its own sockets.
//!
//! ```no_run
//! use std::net::TcpListener;
//! use rustclamp::broadcast::{self, authorize};
//! use rustclamp::crypto::Key;
//! use rustclamp::web::{self, Router};
//!
//! let key = Key::generate(); // the app's APP_KEY: Key::from_config(&config)
//! let sockets = TcpListener::bind("0.0.0.0:6001").unwrap();
//! let socket_key = key.clone();
//! std::thread::spawn(move || broadcast::serve(sockets, broadcast::hub().clone(), socket_key));
//!
//! let routes = Router::new().get(
//!     "/broadcasting/auth",
//!     authorize(key, |_request, channel| match channel {
//!         // `request.user()` under `auth`; a presence member is JSON others see.
//!         "presence-room.1" => Some(r#"{"name":"Ada"}"#.into()),
//!         "private-orders.7" => Some(String::new()),
//!         _ => None,
//!     }),
//! );
//!
//! // Anywhere in the app, for example from a handler or a queued job:
//! broadcast::broadcast("orders", r#"{"id":7,"status":"shipped"}"#);
//! # web::serve(routes);
//! ```
//!
//! The starter kits' `resources/js/broadcast.ts` is the browser side. On the
//! wire the browser sends text lines, `subscribe CHANNEL [AUTH MEMBER]` and
//! `unsubscribe CHANNEL`, and receives JSON messages
//! `{"channel":..,"event":..,"data":..}`: `event` is `broadcast` for
//! [`broadcast`], `subscribed` once a subscription starts (with the members on
//! a presence channel), `member_added` and `member_removed` on a presence
//! channel, and `subscription_error` when a token is refused.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::crypto::{Key, base64_encode, hmac_sha256, hmac_verify, sha1};
use crate::error::json_escape;
use crate::web::{Request, Response, json, problem};

/// The Redis pub/sub channel every instance publishes and listens on.
#[cfg(feature = "redis")]
const REDIS_CHANNEL: &str = "rustclamp:broadcast";
/// How long a token from [`authorize`] stays good for its `subscribe`.
const TOKEN_TTL: u64 = 60;
/// Largest message a browser may send; `subscribe` lines are short.
const MAX_FRAME: u64 = 16 * 1024;
/// How long a client may take to send its WebSocket handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Sends `payload`, serialized JSON, to every subscriber of `channel` through
/// the process-wide [`hub`]. A failed Redis publish is logged and the payload
/// still reaches this instance's subscribers.
pub fn broadcast(channel: &str, payload: &str) {
    hub().broadcast(channel, payload);
}

/// The process-wide hub that [`broadcast`] uses; hand it to [`serve`].
pub fn hub() -> &'static Hub {
    static HUB: OnceLock<Hub> = OnceLock::new();
    HUB.get_or_init(Hub::new)
}

/// Channels and their subscribers in this process. Clones share them.
#[derive(Clone, Default)]
pub struct Hub(Arc<Inner>);

#[derive(Default)]
struct Inner {
    channels: Mutex<HashMap<String, Vec<Subscriber>>>,
    next: AtomicU64,
    #[cfg(feature = "redis")]
    redis: OnceLock<crate::redis::Redis>,
}

struct Subscriber {
    id: u64,
    send: Sender<String>,
    member: Option<String>,
}

impl std::fmt::Debug for Hub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hub").finish_non_exhaustive()
    }
}

impl Hub {
    /// An empty hub; most apps use the process-wide [`hub`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Sends `payload`, serialized JSON, to every subscriber of `channel`.
    pub fn broadcast(&self, channel: &str, payload: &str) {
        self.publish(channel, "broadcast", payload);
    }

    /// Subscribes `send` to `channel` and returns the id [`Hub::leave`]
    /// takes. Each message arrives on `send` as one JSON text. `member`, JSON,
    /// makes this a presence subscription: the subscriber is first sent the
    /// channel's members, itself included, and then everyone on the channel,
    /// itself too, gets `member_added`.
    pub fn join(&self, channel: &str, member: Option<String>, send: Sender<String>) -> u64 {
        let id = self.0.next.fetch_add(1, Ordering::Relaxed);
        let members = {
            let mut channels = self.channels();
            let subscribers = channels.entry(channel.to_owned()).or_default();
            subscribers.push(Subscriber {
                id,
                send: send.clone(),
                member: member.clone(),
            });
            members(subscribers)
        };
        let data = match member {
            Some(_) => format!("[{}]", members.join(",")),
            None => "null".into(),
        };
        let _ = send.send(frame(channel, "subscribed", &data));
        if let Some(member) = member {
            self.publish(channel, "member_added", &member);
        }
        id
    }

    /// Ends subscription `id` on `channel`; a presence member's departure is
    /// sent as `member_removed`.
    pub fn leave(&self, channel: &str, id: u64) {
        let gone = {
            let mut channels = self.channels();
            let Some(subscribers) = channels.get_mut(channel) else {
                return;
            };
            let Some(at) = subscribers.iter().position(|s| s.id == id) else {
                return;
            };
            let gone = subscribers.remove(at);
            if subscribers.is_empty() {
                channels.remove(channel);
            }
            gone
        };
        if let Some(member) = gone.member {
            self.publish(channel, "member_removed", &member);
        }
    }

    /// The presence members subscribed to `channel` on this instance.
    // shortcut: members are per instance; with Redis each instance knows only
    // its own sockets' members. Keep them in a Redis hash when that matters.
    pub fn members(&self, channel: &str) -> Vec<String> {
        self.channels()
            .get(channel)
            .map(|s| members(s))
            .unwrap_or_default()
    }

    /// Sends every broadcast through Redis pub/sub and delivers what any
    /// instance publishes to this hub's subscribers. A thread listens, and
    /// subscribes again a second after Redis goes away. Once is enough; later
    /// calls do nothing.
    #[cfg(feature = "redis")]
    pub fn use_redis(&self, redis: crate::redis::Redis) {
        self.attach(redis.clone(), redis);
    }

    /// [`Hub::use_redis`] with separate connections, so tests can tell them apart.
    #[cfg(feature = "redis")]
    fn attach(&self, publish: crate::redis::Redis, listen: crate::redis::Redis) {
        if self.0.redis.set(publish).is_err() {
            return;
        }
        let hub = Arc::downgrade(&self.0);
        std::thread::spawn(move || {
            loop {
                let ended = listen.subscribe(REDIS_CHANNEL, |message| {
                    if let Some(inner) = hub.upgrade() {
                        Hub(inner).receive(message);
                    }
                });
                if hub.strong_count() == 0 {
                    return;
                }
                if let Err(error) = ended {
                    crate::log::Log::warning(format_args!("broadcast: {error}; resubscribing"));
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
    }

    /// A message from Redis: `channel\nevent\ndata`.
    #[cfg(feature = "redis")]
    fn receive(&self, message: &[u8]) {
        let text = String::from_utf8_lossy(message);
        let mut parts = text.splitn(3, '\n');
        if let (Some(channel), Some(event), Some(data)) = (parts.next(), parts.next(), parts.next())
        {
            self.deliver(channel, &frame(channel, event, data));
        }
    }

    fn publish(&self, channel: &str, event: &str, data: &str) {
        #[cfg(feature = "redis")]
        if let Some(redis) = self.0.redis.get() {
            let message = format!("{channel}\n{event}\n{data}");
            match redis.command(&["PUBLISH", REDIS_CHANNEL, &message]) {
                // Redis sends it back to this instance's listener too.
                Ok(_) => return,
                Err(error) => crate::log::Log::error(format_args!(
                    "broadcast on {channel}: {error}; sent to this instance only"
                )),
            }
        }
        self.deliver(channel, &frame(channel, event, data));
    }

    fn deliver(&self, channel: &str, frame: &str) {
        if let Some(subscribers) = self.channels().get_mut(channel) {
            subscribers.retain(|s| s.send.send(frame.to_owned()).is_ok());
        }
    }

    fn channels(&self) -> MutexGuard<'_, HashMap<String, Vec<Subscriber>>> {
        self.0
            .channels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

fn members(subscribers: &[Subscriber]) -> Vec<String> {
    subscribers
        .iter()
        .filter_map(|s| s.member.clone())
        .collect()
}

fn frame(channel: &str, event: &str, data: &str) -> String {
    format!(
        r#"{{"channel":"{}","event":"{}","data":{data}}}"#,
        json_escape(channel),
        json_escape(event)
    )
}

/// A channel name: no spaces or line breaks (the wire is line-based), 1 to 200 bytes.
fn valid(channel: &str) -> bool {
    (1..=200).contains(&channel.len()) && !channel.contains(char::is_whitespace)
}

fn is_presence(channel: &str) -> bool {
    channel.starts_with("presence-")
}

fn needs_auth(channel: &str) -> bool {
    channel.starts_with("private-") || is_presence(channel)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs())
}

fn signed(channel: &str, expires: u64, member: &str) -> Vec<u8> {
    format!("{channel}\n{expires}\n{member}").into_bytes()
}

fn sign(key: &Key, channel: &str, member: &str, expires: u64) -> String {
    let signature = hmac_sha256(key.bytes(), &signed(channel, expires, member));
    format!("{expires}:{signature}")
}

fn verify(key: &Key, channel: &str, member: &str, auth: &str) -> bool {
    let Some((expires, signature)) = auth.split_once(':') else {
        return false;
    };
    let Ok(expires) = expires.parse::<u64>() else {
        return false;
    };
    expires >= unix_now() && hmac_verify(key.bytes(), &signed(channel, expires, member), signature)
}

/// The handler for `GET /broadcasting/auth?channel=NAME`, which hands the
/// browser a token for a private or presence channel. `allow` decides: `None`
/// answers `403`, `Some(member)` a token. On a presence channel `member` is
/// the JSON other subscribers see, such as `{"id":"..","name":".."}`; on a
/// private channel it is ignored, so return `Some(String::new())`.
pub fn authorize(
    key: Key,
    allow: impl Fn(&Request, &str) -> Option<String> + Send + Sync + 'static,
) -> impl Fn(&Request) -> Response + Send + Sync + 'static {
    move |request| {
        let channel = request.query("channel").unwrap_or_default();
        if !valid(&channel) {
            return problem(422, "channel is missing or has spaces");
        }
        if !needs_auth(&channel) {
            return json(r#"{"auth":"","member":""}"#);
        }
        match allow(request, &channel) {
            None => problem(403, "not allowed on this channel"),
            Some(member) => {
                let member = if is_presence(&channel) {
                    member
                } else {
                    String::new()
                };
                let auth = sign(&key, &channel, &member, unix_now() + TOKEN_TTL);
                json(&format!(
                    r#"{{"auth":"{auth}","member":"{}"}}"#,
                    json_escape(&member)
                ))
            }
        }
    }
}

/// Accepts WebSocket connections on `listener` and subscribes them to `hub`'s
/// channels, checking private and presence tokens against `key` (`APP_KEY`).
/// One thread per socket; returns only when the listener fails.
// shortcut: a thread per socket and no pings; fine for hundreds to a few
// thousand sockets. Beyond that, an async WebSocket server on rustclamp-http.
pub fn serve(listener: TcpListener, hub: Hub, key: Key) {
    for stream in listener.incoming().flatten() {
        let (hub, key) = (hub.clone(), key.clone());
        std::thread::spawn(move || session(stream, &hub, &key));
    }
}

fn session(stream: TcpStream, hub: &Hub, key: &Key) {
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let mut reader = BufReader::new(stream);
    let Some(accept) = handshake(&mut reader) else {
        let _ = writer.write_all(
            b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        return;
    };
    let reply = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if writer.write_all(reply.as_bytes()).is_err() {
        return;
    }
    let _ = reader.get_ref().set_read_timeout(None);
    let (send, outbox) = channel::<String>();
    // Ends once the hub and this session drop their senders, or the client goes.
    std::thread::spawn(move || {
        for text in outbox {
            if writer.write_all(&encode(&text)).is_err() {
                break;
            }
        }
        let _ = writer.shutdown(Shutdown::Both);
    });
    let mut joined: Vec<(String, u64)> = Vec::new();
    while let Some(line) = read_text(&mut reader) {
        let mut parts = line.splitn(4, ' ');
        match (parts.next(), parts.next()) {
            (Some("subscribe"), Some(channel))
                if valid(channel) && !joined.iter().any(|(c, _)| c == channel) =>
            {
                let auth = parts.next().unwrap_or_default();
                let member = parts.next().unwrap_or_default();
                if needs_auth(channel) && !verify(key, channel, member, auth) {
                    let _ = send.send(frame(channel, "subscription_error", r#""forbidden""#));
                    continue;
                }
                let member = is_presence(channel).then(|| member.to_owned());
                joined.push((channel.to_owned(), hub.join(channel, member, send.clone())));
            }
            (Some("unsubscribe"), Some(channel)) => {
                if let Some(at) = joined.iter().position(|(c, _)| c == channel) {
                    let (channel, id) = joined.remove(at);
                    hub.leave(&channel, id);
                }
            }
            _ => {}
        }
    }
    for (channel, id) in joined {
        hub.leave(&channel, id);
    }
}

/// Reads the upgrade request and returns its `Sec-WebSocket-Accept`, or
/// `None` when it is not a WebSocket upgrade.
fn handshake(reader: &mut BufReader<TcpStream>) -> Option<String> {
    let (mut key, mut upgrade) = (None, false);
    let mut line = String::new();
    for _ in 0..100 {
        line.clear();
        if reader.by_ref().take(8192).read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim_end();
        if line.is_empty() {
            let key: String = key?;
            let digest = sha1(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
            return upgrade.then(|| base64_encode(&digest));
        }
        if let Some((name, value)) = line.split_once(':') {
            let value = value.trim();
            if name.eq_ignore_ascii_case("sec-websocket-key") {
                key = Some(value.to_owned());
            } else if name.eq_ignore_ascii_case("upgrade") {
                upgrade = value.eq_ignore_ascii_case("websocket");
            }
        }
    }
    None
}

/// The next text message from the client; `None` once it closes, breaks the
/// protocol, or sends an unmasked, fragmented or oversized frame.
fn read_text(reader: &mut impl Read) -> Option<String> {
    loop {
        let mut head = [0; 2];
        reader.read_exact(&mut head).ok()?;
        let length = match head[1] & 0x7f {
            126 => {
                let mut bytes = [0; 2];
                reader.read_exact(&mut bytes).ok()?;
                u64::from(u16::from_be_bytes(bytes))
            }
            127 => {
                let mut bytes = [0; 8];
                reader.read_exact(&mut bytes).ok()?;
                u64::from_be_bytes(bytes)
            }
            short => u64::from(short),
        };
        let (fin, masked) = (head[0] & 0x80 != 0, head[1] & 0x80 != 0);
        if !fin || !masked || length > MAX_FRAME {
            return None;
        }
        let mut mask = [0; 4];
        reader.read_exact(&mut mask).ok()?;
        let mut payload = vec![0; usize::try_from(length).ok()?];
        reader.read_exact(&mut payload).ok()?;
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
        match head[0] & 0x0f {
            0x1 => return String::from_utf8(payload).ok(),
            0x8 => return None,
            _ => {} // ping, pong and binary are ignored
        }
    }
}

/// `text` as one unmasked server text frame.
fn encode(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut frame = vec![0x81];
    match bytes.len() {
        short @ 0..126 => frame.push(short as u8),
        medium @ 126..=0xffff => {
            frame.push(126);
            frame.extend_from_slice(&(medium as u16).to_be_bytes());
        }
        long => {
            frame.push(127);
            frame.extend_from_slice(&(long as u64).to_be_bytes());
        }
    }
    frame.extend_from_slice(bytes);
    frame
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::Receiver;

    fn subscriber() -> (Sender<String>, Receiver<String>) {
        channel()
    }

    fn next(inbox: &Receiver<String>) -> String {
        inbox.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    #[test]
    fn broadcasts_fan_out_to_every_subscriber_of_the_channel() {
        let hub = Hub::new();
        let (a, a_in) = subscriber();
        let (b, b_in) = subscriber();
        let (other, other_in) = subscriber();
        hub.join("orders", None, a);
        hub.join("orders", None, b);
        hub.join("news", None, other);
        for inbox in [&a_in, &b_in, &other_in] {
            assert!(next(inbox).contains(r#""event":"subscribed","data":null"#));
        }
        hub.broadcast("orders", r#"{"id":7}"#);
        let expected = r#"{"channel":"orders","event":"broadcast","data":{"id":7}}"#;
        assert_eq!(next(&a_in), expected);
        assert_eq!(next(&b_in), expected);
        assert!(other_in.try_recv().is_err(), "other channels hear nothing");
    }

    #[test]
    fn presence_announces_joins_and_leaves() {
        let hub = Hub::new();
        let (ada, ada_in) = subscriber();
        let (bob, bob_in) = subscriber();
        hub.join("presence-room", Some(r#"{"name":"Ada"}"#.into()), ada);
        assert_eq!(
            next(&ada_in),
            r#"{"channel":"presence-room","event":"subscribed","data":[{"name":"Ada"}]}"#
        );
        assert!(next(&ada_in).contains(r#""event":"member_added","data":{"name":"Ada"}"#));

        let id = hub.join("presence-room", Some(r#"{"name":"Bob"}"#.into()), bob);
        assert!(next(&bob_in).ends_with(r#""data":[{"name":"Ada"},{"name":"Bob"}]}"#));
        assert!(next(&ada_in).contains(r#""event":"member_added","data":{"name":"Bob"}"#));
        assert_eq!(hub.members("presence-room").len(), 2);

        hub.leave("presence-room", id);
        assert!(next(&ada_in).contains(r#""event":"member_removed","data":{"name":"Bob"}"#));
        assert_eq!(hub.members("presence-room"), [r#"{"name":"Ada"}"#]);
    }

    #[test]
    fn channel_auth_allows_and_denies_through_the_callback() {
        let key = Key::generate();
        let handler = authorize(key.clone(), |request, channel| {
            let user = request.query("as")?; // stands in for request.user()
            match channel {
                "private-orders.7" if user == "owner" => Some(String::new()),
                "presence-room" => Some(format!(r#"{{"name":"{user}"}}"#)),
                _ => None,
            }
        });
        let call = |target: &str| handler(&Request::get(target));

        assert_eq!(call("/auth?channel=private-orders.7&as=guest").status, 403);
        assert_eq!(call("/auth?channel=private-orders.7").status, 403);
        assert_eq!(call("/auth?channel=").status, 422);
        assert_eq!(
            call("/auth?channel=orders").status,
            200,
            "public needs no token"
        );

        let allowed = call("/auth?channel=private-orders.7&as=owner");
        assert_eq!(allowed.status, 200);
        let body = String::from_utf8(allowed.body).unwrap();
        let auth = body.split('"').nth(3).unwrap();
        assert!(verify(&key, "private-orders.7", "", auth));
        assert!(
            !verify(&key, "private-orders.8", "", auth),
            "bound to its channel"
        );
        assert!(!verify(&Key::generate(), "private-orders.7", "", auth));
        let expired = sign(&key, "private-orders.7", "", unix_now() - 1);
        assert!(!verify(&key, "private-orders.7", "", &expired));

        let presence = String::from_utf8(call("/auth?channel=presence-room&as=Ada").body).unwrap();
        assert!(presence.ends_with(r#""member":"{\"name\":\"Ada\"}"}"#));
        let auth = presence.split('"').nth(3).unwrap();
        assert!(verify(&key, "presence-room", r#"{"name":"Ada"}"#, auth));
        assert!(
            !verify(&key, "presence-room", r#"{"name":"Eve"}"#, auth),
            "member is signed"
        );
    }

    /// A masked client text frame.
    fn client_frame(text: &str) -> Vec<u8> {
        let mask = [1, 2, 3, 4];
        let mut frame = vec![0x81, 0x80 | u8::try_from(text.len()).unwrap()];
        frame.extend_from_slice(&mask);
        frame.extend(text.bytes().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        frame
    }

    fn server_text(stream: &mut TcpStream) -> String {
        let mut head = [0; 2];
        stream.read_exact(&mut head).unwrap();
        assert_eq!(head[0], 0x81);
        let mut body = vec![0; usize::from(head[1])];
        stream.read_exact(&mut body).unwrap();
        String::from_utf8(body).unwrap()
    }

    #[test]
    fn sockets_subscribe_and_receive_over_websocket() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (hub, key) = (Hub::new(), Key::generate());
        let (server_hub, server_key) = (hub.clone(), key.clone());
        std::thread::spawn(move || serve(listener, server_hub, server_key));

        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n")
            .unwrap();
        let mut reply = BufReader::new(stream.try_clone().unwrap());
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            reply.read_line(&mut head).unwrap();
        }
        assert!(head.starts_with("HTTP/1.1 101"));
        assert!(head.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));

        stream
            .write_all(&client_frame("subscribe private-x 1:bad"))
            .unwrap();
        assert!(server_text(&mut stream).contains("subscription_error"));

        let auth = sign(&key, "private-x", "", unix_now() + 60);
        stream
            .write_all(&client_frame(&format!("subscribe private-x {auth}")))
            .unwrap();
        assert!(server_text(&mut stream).contains(r#""event":"subscribed""#));
        hub.broadcast("private-x", "1");
        assert_eq!(
            server_text(&mut stream),
            r#"{"channel":"private-x","event":"broadcast","data":1}"#
        );

        drop((stream, reply));
        let start = std::time::Instant::now();
        while hub.channels().contains_key("private-x") {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "a closed socket leaves"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(feature = "redis")]
    #[test]
    fn with_redis_broadcasts_go_through_pub_sub() {
        use crate::redis::{Redis, tests::fake};
        let (publish_url, publisher) = fake(vec![":1\r\n"]);
        let (listen_url, listener) = fake(vec![concat!(
            "*3\r\n$9\r\nsubscribe\r\n$19\r\nrustclamp:broadcast\r\n:1\r\n",
            "*3\r\n$7\r\nmessage\r\n$19\r\nrustclamp:broadcast\r\n$25\r\norders\nbroadcast\n{\"id\":1}\r\n",
        )]);
        let hub = Hub::new();
        let (send, inbox) = subscriber();
        hub.join("orders", None, send);
        next(&inbox);
        hub.attach(
            Redis::connect(&publish_url).unwrap(),
            Redis::connect(&listen_url).unwrap(),
        );

        // Another instance's broadcast arrives through the listener.
        assert_eq!(
            next(&inbox),
            r#"{"channel":"orders","event":"broadcast","data":{"id":1}}"#
        );
        // This instance's broadcast is published, not delivered directly.
        hub.broadcast("orders", r#"{"id":2}"#);
        assert_eq!(
            publisher.join().unwrap(),
            [["PUBLISH", REDIS_CHANNEL, "orders\nbroadcast\n{\"id\":2}"]]
        );
        assert_eq!(listener.join().unwrap(), [["SUBSCRIBE", REDIS_CHANNEL]]);
        assert!(inbox.try_recv().is_err(), "no direct delivery beside Redis");
    }
}
