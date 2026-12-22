//! A mock AirPlay 2 receiver on 127.0.0.1, shared by this crate's control-plane tests
//! and (by path) the engine's tests.
//!
//! It implements the receiver side for real: SRP-6a server math with num-bigint
//! (verifier from the salt and "Pair-Setup:3939", random `b`, `B = k·v + g^b`),
//! verification of the client's M1 and an M4 with the server proof (or an Error TLV to
//! exercise retries), HAP-encrypted RTSP with swapped control keys, an event listener
//! that sends a ~2 KB `POST /command` and checks the reply, and canned
//! SETUP/RECORD/FLUSH/SET_PARAMETER/feedback/TEARDOWN answers (feedback and TEARDOWN
//! can be left unanswered to check the session's time limits). It records every
//! decrypted request.

#![allow(dead_code)] // each user needs another part of it

use std::net::{Ipv4Addr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use num_bigint::BigUint;
use parking_lot::Mutex;
use plist::{Dictionary, Value};
use serde_json::Value as Json;
use sha2::{Digest, Sha512};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use winpods_airplay::hap::{HapSession, SharedSecret};
use winpods_airplay::rtsp::{IncomingRequest, parse_request};
use winpods_airplay::tlv8::{self, tag};
use winpods_airplay::{ReceiverInfo, srp};

pub const SERVER: &str = "AirTunes/980.77.2";
/// `ClockID` the mock reports, as the negative int64 a HomePod may send.
pub const SIGNED_CLOCK_ID: i64 = -960_748_862_324_285_970;
pub const DATA_PORT: u64 = 50_010;
pub const CONTROL_PORT: u64 = 50_011;

// ------------------------------------------------------------------- fixtures
pub fn fixture(name: &str) -> Json {
    let text = match name {
        "rtsp" => include_str!("../fixtures/rtsp_requests.json"),
        "events" => include_str!("../fixtures/event_channel.json"),
        "mdns" => include_str!("../fixtures/mdns.json"),
        _ => unreachable!(),
    };
    serde_json::from_str(text).expect("fixture")
}

pub fn unhex(value: &Json) -> Vec<u8> {
    hex::decode(value.as_str().expect("hex string")).expect("valid hex")
}

pub fn decode_plist(bytes: &[u8]) -> Value {
    Value::from_reader(std::io::Cursor::new(bytes)).expect("plist")
}

fn encode_plist(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    value.to_writer_binary(&mut out).expect("bplist");
    out
}

// ------------------------------------------------------------ SRP server side
fn sha512(parts: &[&[u8]]) -> Vec<u8> {
    let mut hasher = Sha512::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().to_vec()
}

fn pad(value: &BigUint) -> Vec<u8> {
    let bytes = value.to_bytes_be();
    let mut out = vec![0u8; 384 - bytes.len()];
    out.extend_from_slice(&bytes);
    out
}

/// Receiver half of SRP-6a (srptools `SRPServerSession`).
struct SrpServer {
    n: BigUint,
    salt: Vec<u8>,
    verifier: BigUint,
    b: BigUint,
    b_pub: BigUint,
}

impl SrpServer {
    fn new() -> SrpServer {
        let n = BigUint::from_bytes_be(&srp::PRIME_3072);
        let g = BigUint::from(5u32);
        let mut salt = vec![0u8; 16];
        getrandom::fill(&mut salt).expect("rng");
        let mut b = [0u8; 32];
        getrandom::fill(&mut b).expect("rng");
        let b = BigUint::from_bytes_be(&b);
        let x = BigUint::from_bytes_be(&sha512(&[&salt, &sha512(&[b"Pair-Setup:3939"])]));
        let verifier = g.modpow(&x, &n);
        let k = BigUint::from_bytes_be(&sha512(&[&n.to_bytes_be(), &pad(&g)]));
        let b_pub = (&k * &verifier + g.modpow(&b, &n)) % &n;
        SrpServer {
            n,
            salt,
            verifier,
            b,
            b_pub,
        }
    }

    /// Check the client's proof; return (verified, M2, K).
    fn finish(&self, a_pub: &[u8], client_proof: &[u8]) -> (bool, Vec<u8>, [u8; 64]) {
        let a = BigUint::from_bytes_be(a_pub);
        let u = BigUint::from_bytes_be(&sha512(&[&pad(&a), &pad(&self.b_pub)]));
        let s = (&a * self.verifier.modpow(&u, &self.n)).modpow(&self.b, &self.n);
        let key: [u8; 64] = sha512(&[&s.to_bytes_be()]).try_into().expect("64 bytes");
        let h_n = BigUint::from_bytes_be(&sha512(&[&self.n.to_bytes_be()]));
        let h_g = BigUint::from_bytes_be(&sha512(&[&[5u8]]));
        let h_i = BigUint::from_bytes_be(&sha512(&[b"Pair-Setup"]));
        let a_min = a.to_bytes_be();
        let expected = sha512(&[
            &(h_n ^ h_g).to_bytes_be(),
            &h_i.to_bytes_be(),
            &self.salt,
            &a_min,
            &self.b_pub.to_bytes_be(),
            &key,
        ]);
        let m2 = sha512(&[&a_min, client_proof, &key]);
        (expected == client_proof, m2, key)
    }
}

// ---------------------------------------------------------------- mock receiver
#[derive(Clone, Default)]
pub struct MockOptions {
    /// The first N pair-setup attempts get an Authentication error in M4.
    pub failed_pairings: u32,
    /// Status for POST /feedback (200 when 0).
    pub feedback_status: u16,
    /// Put `skipRecord = true` in the base SETUP response.
    pub skip_record: bool,
    /// Answer the stream SETUP with this status instead of 200.
    pub stream_setup_status: u16,
    /// Close the connection after answering the request with this name.
    pub close_after: Option<&'static str>,
    /// Close it with a reset (RST) instead of a normal end (FIN).
    pub reset: bool,
    /// Answer only the first N POST /feedback requests; later ones get no reply
    /// (a receiver that stopped responding). `None` = answer all.
    pub answered_feedback: Option<usize>,
    /// Never answer TEARDOWN.
    pub silent_teardown: bool,
    /// UDP ports for audio and control in the stream SETUP response, for tests that
    /// really stream (default: [`DATA_PORT`] and [`CONTROL_PORT`], where nobody
    /// listens).
    pub udp_ports: Option<(u16, u16)>,
}

#[derive(Default)]
pub struct MockLog {
    /// (name, decrypted request bytes) in arrival order.
    pub requests: Vec<(String, Vec<u8>)>,
    /// Result of checking each client M1 proof.
    pub proofs_verified: Vec<bool>,
    /// The session key of the successful pairing.
    pub secret: Option<[u8; 64]>,
}

pub struct MockReceiver {
    pub port: u16,
    pub log: Arc<Mutex<MockLog>>,
    /// Decrypted reply to the event channel command.
    pub event_reply: Option<oneshot::Receiver<Vec<u8>>>,
    /// Fires when the event channel was closed by the client.
    pub event_closed: Option<oneshot::Receiver<()>>,
    pub task: tokio::task::JoinHandle<()>,
}

/// One side of a (possibly HAP-encrypted) connection.
struct Conn {
    stream: TcpStream,
    hap: Option<HapSession>,
    plain: Vec<u8>,
}

impl Conn {
    async fn next_request(&mut self) -> Option<(IncomingRequest, Vec<u8>)> {
        let mut raw = vec![0u8; 8192];
        loop {
            if let Some((request, used)) = parse_request(&self.plain).expect("request parses") {
                let bytes: Vec<u8> = self.plain.drain(..used).collect();
                return Some((request, bytes));
            }
            let n = self.stream.read(&mut raw).await.ok()?;
            if n == 0 {
                return None;
            }
            match &mut self.hap {
                Some(hap) => hap
                    .decrypt(&raw[..n], &mut self.plain)
                    .expect("HAP decrypt"),
                None => self.plain.extend_from_slice(&raw[..n]),
            }
        }
    }

    async fn send(&mut self, bytes: &[u8]) {
        let out = match &mut self.hap {
            Some(hap) => hap.encrypt(bytes).expect("HAP encrypt"),
            None => bytes.to_vec(),
        };
        self.stream.write_all(&out).await.expect("mock write");
    }
}

fn response(
    status: u16,
    cseq: Option<&str>,
    extra: &[(&str, &str)],
    content_type: Option<&str>,
    body: &[u8],
    http: bool,
) -> Vec<u8> {
    let proto = if http { "HTTP/1.1" } else { "RTSP/1.0" };
    let reason = if status == 200 { "OK" } else { "Error" };
    let mut head = format!(
        "{proto} {status} {reason}\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(ct) = content_type {
        head.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    for (k, v) in extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!("Server: {SERVER}\r\n"));
    if let Some(cseq) = cseq {
        head.push_str(&format!("CSeq: {cseq}\r\n"));
    }
    head.push_str("\r\n");
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    out
}

fn plist_response(cseq: Option<&str>, value: &Value) -> Vec<u8> {
    response(
        200,
        cseq,
        &[],
        Some("application/x-apple-binary-plist"),
        &encode_plist(value),
        false,
    )
}

fn dict(items: Vec<(&str, Value)>) -> Value {
    Value::Dictionary(
        items
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect::<Dictionary>(),
    )
}

fn int(v: i64) -> Value {
    Value::Integer(v.into())
}

/// Name of a request in `rtsp_requests.json` terms.
fn request_name(request: &IncomingRequest) -> String {
    let content_type = request.headers.get("Content-Type").unwrap_or_default();
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/info") => "info".into(),
        ("POST", "/pair-pin-start") => "pair_pin_start".into(),
        ("POST", "/pair-setup") => {
            let tlv = tlv8::decode(&request.body).expect("pair-setup TLV");
            format!("pair_setup_m{}", tlv.get_u8(tag::SEQ_NO).unwrap_or(0))
        }
        ("SETUP", _) => {
            let body = decode_plist(&request.body);
            if body
                .as_dictionary()
                .is_some_and(|d| d.contains_key("streams"))
            {
                "setup_stream".into()
            } else {
                "setup_base".into()
            }
        }
        ("SET_PARAMETER", _) if content_type == "application/x-dmap-tagged" => {
            "set_metadata".into()
        }
        ("SET_PARAMETER", _) => "set_parameter_volume".into(),
        ("RECORD", _) => "record".into(),
        ("POST", "/feedback") => "feedback".into(),
        ("FLUSH", _) => "flush".into(),
        ("TEARDOWN", _) => "teardown".into(),
        (method, path) => format!("unexpected {method} {path}"),
    }
}

/// What discovery would say about a mock receiver on `port`.
pub fn receiver_info(port: u16) -> ReceiverInfo {
    ReceiverInfo {
        name: "Living Room".into(),
        model: "AudioAccessory5,1".into(),
        address: Ipv4Addr::LOCALHOST,
        raop_port: port,
        features: 0x3C35_4BD0_4A7F_CA00,
        metadata_types: vec![0, 1, 2],
        encryption_types: vec![0, 3, 5],
        receiver_ids: vec!["0A0A0A0A-0000-4000-8000-000000000001".into()],
        requires_password: false,
        raop_txt: Vec::new(),
        airplay_txt: Vec::new(),
    }
}

impl MockReceiver {
    pub async fn start(options: MockOptions) -> MockReceiver {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let events = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind events");
        let port = listener.local_addr().expect("addr").port();
        let log = Arc::new(Mutex::new(MockLog::default()));
        let (reply_tx, reply_rx) = oneshot::channel();
        let (closed_tx, closed_rx) = oneshot::channel();
        let serve_log = log.clone();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            serve(stream, events, options, serve_log, reply_tx, closed_tx).await;
        });
        MockReceiver {
            port,
            log,
            event_reply: Some(reply_rx),
            event_closed: Some(closed_rx),
            task,
        }
    }

    pub fn info(&self) -> ReceiverInfo {
        receiver_info(self.port)
    }

    pub fn names(&self) -> Vec<String> {
        self.log
            .lock()
            .requests
            .iter()
            .map(|(n, _)| n.clone())
            .collect()
    }

    pub fn request(&self, name: &str) -> Vec<u8> {
        self.log
            .lock()
            .requests
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, b)| b.clone())
            .unwrap_or_else(|| panic!("no {name} request"))
    }

    /// Wait until `count` requests named `name` have arrived.
    pub async fn wait_for(&self, name: &str, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.names().iter().filter(|n| *n == name).count() < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{count} {name} requests in time"));
    }

    /// Wait for the event channel exchange and return the decrypted reply.
    pub async fn event_reply(&mut self) -> Vec<u8> {
        let rx = self.event_reply.take().expect("event reply taken once");
        tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("event reply in time")
            .expect("event task alive")
    }

    pub async fn finish(self) {
        tokio::time::timeout(Duration::from_secs(5), self.task)
            .await
            .expect("mock finishes")
            .expect("mock task");
    }
}

/// Serve one RTSP connection until the client closes it (or
/// [`MockOptions::close_after`]). The event channel comes in on `events`.
pub async fn serve(
    stream: TcpStream,
    events: TcpListener,
    options: MockOptions,
    log: Arc<Mutex<MockLog>>,
    reply_tx: oneshot::Sender<Vec<u8>>,
    closed_tx: oneshot::Sender<()>,
) {
    let event_port = events.local_addr().expect("addr").port();
    let mut conn = Conn {
        stream,
        hap: None,
        plain: Vec::new(),
    };
    let mut events = Some(events);
    let mut srp_server: Option<SrpServer> = None;
    let mut pairing_attempts = 0;
    let mut event_task = None;
    let mut reply_tx = Some(reply_tx);
    let mut closed_tx = Some(closed_tx);
    let mut feedback_seen = 0usize;

    while let Some((request, bytes)) = conn.next_request().await {
        let name = request_name(&request);
        log.lock().requests.push((name.clone(), bytes));
        let cseq = request.headers.get("CSeq").map(str::to_string);
        let cseq = cseq.as_deref();
        match name.as_str() {
            "info" => {
                let body = dict(vec![
                    ("deviceID", Value::String("02:AA:BB:CC:DD:EE".into())),
                    ("model", Value::String("AudioAccessory5,1".into())),
                    ("name", Value::String("Living Room".into())),
                ]);
                conn.send(&plist_response(cseq, &body)).await;
            }
            "pair_pin_start" => conn.send(&response(200, None, &[], None, &[], true)).await,
            "pair_setup_m1" => {
                let server = SrpServer::new();
                let body = tlv8::encode(&[
                    (tag::SEQ_NO, &[2]),
                    (tag::SALT, &server.salt),
                    (tag::PUBLIC_KEY, &server.b_pub.to_bytes_be()),
                ]);
                srp_server = Some(server);
                conn.send(&response(
                    200,
                    None,
                    &[],
                    Some("application/octet-stream"),
                    &body,
                    true,
                ))
                .await;
            }
            "pair_setup_m3" => {
                pairing_attempts += 1;
                let tlv = tlv8::decode(&request.body).expect("M3 TLV");
                let server = srp_server.take().expect("M1 before M3");
                let (verified, m2, key) = server.finish(
                    tlv.get(tag::PUBLIC_KEY).expect("A"),
                    tlv.get(tag::PROOF).expect("M1 proof"),
                );
                log.lock().proofs_verified.push(verified);
                let fail = pairing_attempts <= options.failed_pairings || !verified;
                let body = if fail {
                    tlv8::encode(&[(tag::SEQ_NO, &[4]), (tag::ERROR, &[2])])
                } else {
                    tlv8::encode(&[(tag::SEQ_NO, &[4]), (tag::PROOF, &m2)])
                };
                conn.send(&response(
                    200,
                    None,
                    &[],
                    Some("application/octet-stream"),
                    &body,
                    true,
                ))
                .await;
                if !fail {
                    let secret = SharedSecret::new(key);
                    log.lock().secret = Some(key);
                    conn.hap = Some(HapSession::new(&secret.control_keys().swapped()));
                }
            }
            "setup_base" => {
                let key = log.lock().secret.expect("paired before SETUP");
                let keys = SharedSecret::new(key).event_keys().swapped();
                let reply = reply_tx.take().expect("one base SETUP");
                let closed = closed_tx.take().expect("one base SETUP");
                let listener = events.take().expect("one base SETUP");
                event_task = Some(tokio::spawn(event_receiver(listener, keys, reply, closed)));
                let mut items = vec![
                    ("eventPort", int(i64::from(event_port))),
                    ("timingPort", int(0)),
                    (
                        "timingPeerInfo",
                        dict(vec![
                            (
                                "Addresses",
                                Value::Array(vec![Value::String("127.0.0.1".into())]),
                            ),
                            ("ClockID", int(SIGNED_CLOCK_ID)),
                            (
                                "ID",
                                Value::String("0D0D0D0D-0000-4000-8000-000000000004".into()),
                            ),
                            ("SupportsClockPortMatchingOverride", Value::Boolean(true)),
                        ]),
                    ),
                ];
                if options.skip_record {
                    items.push(("skipRecord", Value::Boolean(true)));
                }
                conn.send(&plist_response(cseq, &dict(items))).await;
            }
            "setup_stream" => {
                if options.stream_setup_status != 0 {
                    conn.send(&response(
                        options.stream_setup_status,
                        cseq,
                        &[],
                        None,
                        &[],
                        false,
                    ))
                    .await;
                } else {
                    let (data_port, control_port) = match options.udp_ports {
                        Some((data, control)) => (i64::from(data), i64::from(control)),
                        None => (DATA_PORT as i64, CONTROL_PORT as i64),
                    };
                    let stream = dict(vec![
                        ("audioBufferSize", int(8_388_608)),
                        ("controlPort", int(control_port)),
                        ("dataPort", int(data_port)),
                        ("streamID", int(1)),
                        ("type", int(96)),
                        ("arrivalToRenderLatencyMs", int(69)),
                    ]);
                    let body = dict(vec![("streams", Value::Array(vec![stream]))]);
                    conn.send(&plist_response(cseq, &body)).await;
                }
            }
            "record" => {
                conn.send(&response(
                    200,
                    cseq,
                    &[("Audio-Latency", "0")],
                    None,
                    &[],
                    false,
                ))
                .await
            }
            "feedback" => {
                feedback_seen += 1;
                if options.answered_feedback.is_some_and(|n| feedback_seen > n) {
                    // No reply; keep serving the requests that follow.
                } else if options.feedback_status != 0 && options.feedback_status != 200 {
                    conn.send(&response(
                        options.feedback_status,
                        cseq,
                        &[],
                        None,
                        &[],
                        false,
                    ))
                    .await;
                } else {
                    let stream = dict(vec![
                        ("sr", Value::Real(44100.0)),
                        ("streamConnectionID", int(305_419_896)),
                        ("type", int(96)),
                    ]);
                    let body = dict(vec![("streams", Value::Array(vec![stream]))]);
                    conn.send(&plist_response(cseq, &body)).await;
                }
            }
            "teardown" if options.silent_teardown => {}
            "set_metadata" | "flush" | "set_parameter_volume" | "teardown" => {
                conn.send(&response(200, cseq, &[], None, &[], false)).await
            }
            other => panic!("mock got {other}"),
        }
        if options.close_after == Some(name.as_str()) {
            break;
        }
    }
    if options.reset {
        socket2::SockRef::from(&conn.stream)
            .set_linger(Some(Duration::ZERO))
            .expect("linger");
    }
    drop(conn);
    if let Some(task) = event_task {
        task.await.expect("event receiver");
    }
}

/// Receiver side of the event channel: send one ~2 KB command, report the reply,
/// then wait for the client to close the channel.
async fn event_receiver(
    listener: TcpListener,
    keys: winpods_airplay::hap::CipherKeys,
    reply_tx: oneshot::Sender<Vec<u8>>,
    closed_tx: oneshot::Sender<()>,
) {
    let (stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .expect("event channel connects")
        .expect("accept");
    let mut conn = Conn {
        stream,
        hap: Some(HapSession::new(&keys)),
        plain: Vec::new(),
    };
    let command = unhex(&fixture("events")["cases"][0]["input"]);
    assert!(command.len() > 2000);
    conn.send(&command).await;
    let mut raw = vec![0u8; 4096];
    while !conn.plain.ends_with(b"\r\n\r\n") {
        let n = conn.stream.read(&mut raw).await.unwrap_or(0);
        if n == 0 {
            // Closed before replying (a test that tears down early); the full
            // session test waits for the reply and fails on the dropped sender.
            return;
        }
        conn.hap
            .as_mut()
            .expect("hap")
            .decrypt(&raw[..n], &mut conn.plain)
            .expect("event decrypt");
    }
    let _ = reply_tx.send(conn.plain.clone());
    // The client closes the channel during teardown.
    while conn
        .stream
        .read(&mut raw)
        .await
        .map(|n| n > 0)
        .unwrap_or(false)
    {}
    let _ = closed_tx.send(());
}

// ------------------------------------------------------------------- mock mDNS
/// What [`MockMdns`] says about the receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Advertised {
    /// Nobody uses it (status flags 0x080404, as an idle HomePod mini).
    Idle,
    /// Some device has a session with it (0x1a0404).
    InUse,
    /// Nothing: it is restarting, or the network is down.
    Silent,
}

/// Answers unicast mDNS lookups on 127.0.0.1 with a HomePod's recorded (sanitized)
/// packets, on a port of its own.
pub struct MockMdns {
    port: u16,
    advertised: Arc<Mutex<Advertised>>,
    lookups: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MockMdns {
    pub fn start(advertised: Advertised) -> MockMdns {
        let fx = fixture("mdns");
        let list = |key: &str| -> Vec<Vec<u8>> {
            fx[key]
                .as_array()
                .expect("array")
                .iter()
                .map(unhex)
                .collect()
        };
        let (queries, in_use) = (list("queries"), list("responses"));
        // Same packets, but with status bit 17 (session active) and bit 20 clear.
        let idle: Vec<Vec<u8>> = in_use
            .iter()
            .map(|packet| replace(packet, b"0x1a0404", b"0x080404"))
            .collect();
        assert_ne!(idle, in_use, "the recorded packets carry the flags");

        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        socket
            .set_read_timeout(Some(Duration::from_millis(20)))
            .expect("read timeout");
        let port = socket.local_addr().expect("addr").port();
        let advertised = Arc::new(Mutex::new(advertised));
        let lookups = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (says, count, stopped) = (advertised.clone(), lookups.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while !stopped.load(Ordering::SeqCst) {
                let Ok((len, from)) = socket.recv_from(&mut buf) else {
                    continue;
                };
                let index = queries.iter().position(|q| q.as_slice() == &buf[..len]);
                let index = index.expect("one of the lookup's queries");
                let answers = match *says.lock() {
                    Advertised::Idle => &idle,
                    Advertised::InUse => &in_use,
                    Advertised::Silent => continue,
                };
                socket.send_to(&answers[index], from).expect("answer");
                // The last query of a lookup was answered.
                if index + 1 == queries.len() {
                    count.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        MockMdns {
            port,
            advertised,
            lookups,
            stop,
            thread: Some(thread),
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Say something else from now on.
    pub fn advertise(&self, advertised: Advertised) {
        *self.advertised.lock() = advertised;
    }

    /// Lookups answered so far.
    pub fn asked(&self) -> usize {
        self.lookups.load(Ordering::SeqCst)
    }

    pub async fn wait_until_asked(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.asked() < count {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("lookups in time");
    }
}

impl Drop for MockMdns {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            // A failed assertion in there has been printed; report it here.
            assert!(
                thread.join().is_ok() || std::thread::panicking(),
                "mock mDNS responder failed"
            );
        }
    }
}

/// `bytes` with every `from` replaced by the equally long `to`.
fn replace(bytes: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    assert_eq!(from.len(), to.len());
    let mut out = bytes.to_vec();
    for start in 0..=out.len().saturating_sub(from.len()) {
        if out[start..].starts_with(from) {
            out[start..start + to.len()].copy_from_slice(to);
        }
    }
    out
}
