//! Control-plane integration tests against a mock AirPlay 2 receiver on 127.0.0.1.
//!
//! The mock ([`support`]) implements the receiver side for real and records every
//! decrypted request; the tests compare the order with the plan appendix and the bytes
//! with `fixtures/rtsp_requests.json` after normalising random fields.
//!
//! PTP is not exercised here (`ptp::PtpService` belongs to another workstream);
//! sessions use `TimingSetup::Ntp`. The PTP body logic is unit-tested in `bodies`
//! and `session`.

mod support;

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use plist::Value;
use support::{
    CONTROL_PORT, DATA_PORT, MockOptions, MockReceiver, SIGNED_CLOCK_ID, decode_plist, fixture,
    unhex,
};
use winpods_airplay::hap::SharedSecret;
use winpods_airplay::session::{
    Session, SessionConfig, SessionError, TEARDOWN_TIMEOUT, TimingSetup,
};
use winpods_airplay::tlv8::{self, tag};
use winpods_airplay::{Codec, ReceiverInfo, TimingProtocol};

const OUR_CONTROL_PORT: u16 = 6001;
const OUR_TIMING_PORT: u16 = 6002;

fn split_head(bytes: &[u8]) -> (String, Vec<u8>) {
    let end = bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("header end");
    (
        String::from_utf8(bytes[..end].to_vec()).expect("utf-8 head"),
        bytes[end + 4..].to_vec(),
    )
}

fn config(volume_pct: Option<f32>) -> SessionConfig {
    SessionConfig {
        sender_name: "WinPods".into(),
        device_id: "02:11:22:33:44:55".into(),
        latency_ms: 100,
        codec: Codec::Alac,
        volume_pct,
        title: "Windows audio".into(),
    }
}

// ------------------------------------------------------------- normalisation
/// Header text of a fixture request with the fixture's random values replaced by
/// this session's, and plist Content-Length values masked.
fn normalise_head(head: &str, dacp: &str, active_remote: &str, uri: &str, seq: u16) -> String {
    head.replace("0123456789ABCDEF", dacp)
        .replace(
            "Active-Remote: 1234567890",
            &format!("Active-Remote: {active_remote}"),
        )
        .replace("rtsp://192.168.1.57/305419896", uri)
        .replace("seq=12345;", &format!("seq={seq};"))
}

fn mask_plist_length(head: &str) -> String {
    if !head.contains("application/x-apple-binary-plist") {
        return head.to_string();
    }
    head.lines()
        .map(|l| {
            if l.starts_with("Content-Length:") {
                "Content-Length: <plist>"
            } else {
                l
            }
        })
        .collect::<Vec<_>>()
        .join("\r\n")
}

fn header_value(head: &str, name: &str) -> String {
    head.lines()
        .find_map(|l| l.strip_prefix(&format!("{name}: ")))
        .unwrap_or_else(|| panic!("no {name} header"))
        .to_string()
}

// ------------------------------------------------------------------- tests
#[tokio::test]
async fn full_session_matches_python_transcript() {
    let mut mock = MockReceiver::start(MockOptions::default()).await;
    let mut session = Session::connect(&mock.info(), config(Some(40.0)))
        .await
        .expect("connect");
    assert_eq!(session.pairing_retries(), 0);
    assert_eq!(session.local_ip(), Ipv4Addr::LOCALHOST);
    assert!(session.end_reason().is_none());

    let params = session
        .setup(
            TimingSetup::Ntp {
                timing_port: OUR_TIMING_PORT,
            },
            OUR_CONTROL_PORT,
        )
        .await
        .expect("setup");
    let secret = SharedSecret::new(mock.log.lock().secret.expect("paired"));
    assert_eq!(params.receiver, Ipv4Addr::LOCALHOST);
    assert_eq!(params.local_ip, Ipv4Addr::LOCALHOST);
    assert_eq!(u64::from(params.data_port), DATA_PORT);
    assert_eq!(u64::from(params.control_port), CONTROL_PORT);
    assert_eq!(params.shk, secret.shk());
    assert_eq!(params.codec, Codec::Alac);
    assert_eq!(params.timing, TimingProtocol::Ntp);
    assert_eq!((params.latency_ms, params.latency_frames), (100, 4410));
    assert_eq!(params.render_ms, Some(69));
    assert_eq!(params.clock_id, Some(SIGNED_CLOCK_ID as u64));
    assert_eq!(params.first_ts, 4410);

    session
        .start_playback(&params)
        .await
        .expect("start playback");
    let feedback = session.last_feedback().expect("first feedback decoded");
    assert!(
        feedback.contains("'streamConnectionID': 305419896"),
        "{feedback}"
    );

    let event_reply = mock.event_reply().await;
    let expected_reply = String::from_utf8(unhex(&fixture("events")["cases"][0]["responses"][0]))
        .expect("utf-8")
        .replace(
            "pyatv-www/0.18.0",
            &format!("WinPods/{}", env!("CARGO_PKG_VERSION")),
        );
    assert_eq!(
        String::from_utf8(event_reply).expect("utf-8"),
        expected_reply
    );

    session.teardown().await;
    let closed = mock.event_closed.take().expect("closed signal");
    tokio::time::timeout(Duration::from_secs(5), closed)
        .await
        .expect("event channel closed by teardown")
        .expect("event task alive");

    // Order: plan appendix steps 2-16 (and rtsp_requests.json).
    let fx = fixture("rtsp");
    let expected_names: Vec<String> = fx["requests"]
        .as_array()
        .expect("requests")
        .iter()
        .map(|r| r["name"].as_str().expect("name").to_string())
        .collect();
    assert_eq!(mock.names(), expected_names);
    assert!(mock.log.lock().proofs_verified.iter().all(|v| *v));

    // Bytes, after normalising the random fields.
    let (base_head, _) = split_head(&mock.request("setup_base"));
    let dacp = header_value(&base_head, "DACP-ID");
    let active_remote = header_value(&base_head, "Active-Remote");
    assert_eq!(header_value(&base_head, "Client-Instance"), dacp);
    assert!(u64::from_str_radix(&dacp, 16).is_ok(), "{dacp}");
    let uri = format!("rtsp://127.0.0.1/{}", params.ssrc);
    assert!(base_head.starts_with(&format!("SETUP {uri} RTSP/1.0\r\n")));

    for entry in fx["requests"].as_array().expect("requests") {
        let name = entry["name"].as_str().expect("name");
        let (expected_head, expected_body) = split_head(&unhex(&entry["bytes"]));
        let (head, body) = split_head(&mock.request(name));
        let expected_head = normalise_head(
            &expected_head,
            &dacp,
            &active_remote,
            &uri,
            params.first_seq,
        );
        assert_eq!(
            mask_plist_length(&head),
            mask_plist_length(&expected_head),
            "{name} head"
        );
        match name {
            "setup_base" => {
                // The transcript used PTP; this session uses NTP, so its body must be
                // the transcript's with the timing keys swapped (setup_bodies "ntp").
                let mut want = decode_plist(&expected_body)
                    .into_dictionary()
                    .expect("dict");
                let got = decode_plist(&body).into_dictionary().expect("dict");
                let uuid = got["sessionUUID"].as_string().expect("uuid").to_string();
                assert_eq!(uuid, uuid.to_uppercase());
                assert_eq!(
                    uuid::Uuid::parse_str(&uuid)
                        .expect("uuid")
                        .get_version_num(),
                    4
                );
                want.insert("sessionUUID".into(), Value::String(uuid));
                want.insert("timingProtocol".into(), Value::String("NTP".into()));
                want.remove("timingPeerInfo");
                want.insert("timingPort".into(), Value::from(OUR_TIMING_PORT));
                assert_eq!(got, want, "{name} body");
            }
            "setup_stream" => {
                let mut want = decode_plist(&expected_body);
                let stream = want.as_dictionary_mut().expect("dict")["streams"]
                    .as_array_mut()
                    .expect("streams")[0]
                    .as_dictionary_mut()
                    .expect("stream");
                stream.insert("shk".into(), Value::Data(secret.shk().to_vec()));
                stream.insert("streamConnectionID".into(), Value::from(params.ssrc));
                assert_eq!(decode_plist(&body), want, "{name} body");
            }
            "pair_setup_m3" => {
                let tlv = tlv8::decode(&body).expect("M3");
                let tags: Vec<(u8, usize)> = tlv.iter().map(|(t, v)| (t, v.len())).collect();
                assert_eq!(
                    tags,
                    vec![(tag::SEQ_NO, 1), (tag::PUBLIC_KEY, 384), (tag::PROOF, 64)]
                );
                assert_eq!(tlv.get_u8(tag::SEQ_NO), Some(3));
            }
            _ => assert_eq!(body, expected_body, "{name} body"),
        }
    }
    mock.finish().await;
}

#[tokio::test]
async fn volume_changes_go_through_the_session_task() {
    let mock = MockReceiver::start(MockOptions::default()).await;
    let mut session = Session::connect(&mock.info(), config(None))
        .await
        .expect("connect");
    let params = session
        .setup(TimingSetup::Ntp { timing_port: 1 }, 2)
        .await
        .expect("setup");
    session.start_playback(&params).await.expect("start");
    session.set_volume(66.7).await.expect("volume");
    session.set_volume(0.0).await.expect("mute");
    session.teardown().await;
    let names = mock.names();
    assert_eq!(
        names[names.len() - 3..],
        ["set_parameter_volume", "set_parameter_volume", "teardown"]
    );
    let bodies: Vec<String> = mock
        .log
        .lock()
        .requests
        .iter()
        .filter(|(n, _)| n == "set_parameter_volume")
        .map(|(_, b)| String::from_utf8(split_head(b).1).expect("utf-8"))
        .collect();
    assert_eq!(bodies, ["volume: -9.989999999999998", "volume: -144.0"]);
    // No initial volume configured: none sent before the explicit changes.
    assert!(!names[..names.len() - 3].contains(&"set_parameter_volume".to_string()));
    mock.finish().await;
}

#[tokio::test]
async fn skip_record_sends_flush_before_the_first_feedback() {
    let mock = MockReceiver::start(MockOptions {
        skip_record: true,
        ..Default::default()
    })
    .await;
    let mut session = Session::connect(&mock.info(), config(Some(40.0)))
        .await
        .expect("connect");
    let params = session
        .setup(TimingSetup::Ntp { timing_port: 1 }, 2)
        .await
        .expect("setup");
    session.start_playback(&params).await.expect("start");
    session.teardown().await;
    let names = mock.names();
    assert_eq!(
        names[4..],
        [
            "setup_base",
            "setup_stream",
            "set_metadata",
            "flush",
            "feedback",
            "set_parameter_volume",
            "teardown"
        ]
    );
    mock.finish().await;
}

#[tokio::test]
async fn rejected_pairing_is_retried_and_counted() {
    let mock = MockReceiver::start(MockOptions {
        failed_pairings: 2,
        ..Default::default()
    })
    .await;
    let session = Session::connect(&mock.info(), config(None))
        .await
        .expect("connect");
    assert_eq!(session.pairing_retries(), 2);
    let names = mock.names();
    assert_eq!(names.iter().filter(|n| *n == "pair_setup_m3").count(), 3);
    assert_eq!(names.iter().filter(|n| *n == "pair_pin_start").count(), 3);
    assert_eq!(names[0], "info");
    // Every client proof was valid; the failures were the receiver's choice.
    assert!(mock.log.lock().proofs_verified.iter().all(|v| *v));
    // Dropping the session without teardown closes the connection.
    drop(session);
    mock.finish().await;
}

#[tokio::test]
async fn pairing_gives_up_after_three_retries() {
    let mock = MockReceiver::start(MockOptions {
        failed_pairings: u32::MAX,
        ..Default::default()
    })
    .await;
    let err = Session::connect(&mock.info(), config(None))
        .await
        .unwrap_err();
    assert!(matches!(err, SessionError::Pairing(_)), "{err}");
    assert!(err.to_string().contains("Authentication"), "{err}");
    assert_eq!(
        mock.names()
            .iter()
            .filter(|n| *n == "pair_setup_m3")
            .count(),
        4,
        "one attempt plus three retries"
    );
    mock.finish().await;
}

/// Wait for the session to end and say why it did.
async fn end_reason(session: &Session) -> String {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(reason) = session.end_reason() {
                return reason;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("end reason in time")
}

#[tokio::test]
async fn closed_connection_sets_end_reason() {
    let mock = MockReceiver::start(MockOptions {
        close_after: Some("set_parameter_volume"),
        ..Default::default()
    })
    .await;
    let mut session = Session::connect(&mock.info(), config(Some(50.0)))
        .await
        .expect("connect");
    let params = session
        .setup(TimingSetup::Ntp { timing_port: 1 }, 2)
        .await
        .expect("setup");
    assert_eq!(session.closed_by_receiver(), None, "still connected");
    session.start_playback(&params).await.expect("start");
    assert_eq!(end_reason(&session).await, "receiver closed the connection");
    // It had been answering until then.
    let silent = session.closed_by_receiver().expect("closed by the mock");
    assert!(silent < PROMPT, "{silent:?}");
    assert!(session.set_volume(10.0).await.is_err());
    session.teardown().await;
    assert!(!mock.names().contains(&"teardown".to_string()));
    mock.finish().await;
}

#[tokio::test]
async fn a_reset_connection_was_closed_by_the_receiver_too() {
    let mock = MockReceiver::start(MockOptions {
        close_after: Some("set_parameter_volume"),
        reset: true,
        ..Default::default()
    })
    .await;
    let mut session = Session::connect(&mock.info(), config(None))
        .await
        .expect("connect");
    let params = session
        .setup(TimingSetup::Ntp { timing_port: 1 }, 2)
        .await
        .expect("setup");
    session.start_playback(&params).await.expect("start");
    // The reset overtakes the answer.
    assert!(session.set_volume(50.0).await.is_err());
    let reason = end_reason(&session).await;
    assert!(
        reason.starts_with("connection to the receiver failed"),
        "{reason}"
    );
    let silent = session.closed_by_receiver().expect("reset by the mock");
    assert!(silent < PROMPT, "{silent:?}");
    session.teardown().await;
    mock.finish().await;
}

/// A receiver that hung up on a PC it had lost sight of: the time without answers
/// tells that apart from one that was fine until then.
#[tokio::test]
async fn silence_before_the_receiver_closed_is_reported() {
    let mock = MockReceiver::start(MockOptions {
        answered_feedback: Some(1),
        ..Default::default()
    })
    .await;
    let mut session = Session::connect(&mock.info(), config(None))
        .await
        .expect("connect");
    let params = session
        .setup(TimingSetup::Ntp { timing_port: 1 }, 2)
        .await
        .expect("setup");
    session.start_playback(&params).await.expect("start");
    // Nothing is answered from the second feedback (2 s after the first) on.
    mock.wait_for("feedback", 2).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(session.end_reason(), None);
    mock.task.abort();
    assert_eq!(end_reason(&session).await, "receiver closed the connection");
    let silent = session.closed_by_receiver().expect("closed by the mock");
    assert!(
        silent >= Duration::from_secs(3) && silent < Duration::from_secs(5),
        "{silent:?}"
    );
    session.teardown().await;
}

/// pyatv only logs failed feedback requests. A receiver that answers POST /feedback
/// with an error status is still there, so the session must keep going (it used to
/// end after the third error status).
#[tokio::test]
async fn rejected_feedback_does_not_end_the_session() {
    let mock = MockReceiver::start(MockOptions {
        feedback_status: 500,
        ..Default::default()
    })
    .await;
    let mut session = Session::connect(&mock.info(), config(None))
        .await
        .expect("connect");
    let params = session
        .setup(TimingSetup::Ntp { timing_port: 1 }, 2)
        .await
        .expect("setup");
    session
        .start_playback(&params)
        .await
        .expect("feedback errors do not fail playback");
    // More rejected feedbacks than FEEDBACK_FAILURE_LIMIT (one every 2 s).
    tokio::time::timeout(Duration::from_secs(10), async {
        while mock.names().iter().filter(|n| *n == "feedback").count() < 4 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("four feedback requests");
    // Let the fourth response be handled before looking.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(session.end_reason(), None);
    assert!(session.last_feedback().is_none());
    // The session still works.
    session
        .set_volume(30.0)
        .await
        .expect("volume after rejected feedback");
    session.teardown().await;
    assert!(mock.names().contains(&"teardown".to_string()));
    mock.finish().await;
}

/// Bound for a request the mock answers at once, even with a feedback outstanding
/// (an unanswered feedback would otherwise hold it for up to 10 s).
const PROMPT: Duration = Duration::from_secs(1);

#[tokio::test]
async fn unanswered_feedback_does_not_hold_up_volume_or_teardown() {
    let mock = MockReceiver::start(MockOptions {
        answered_feedback: Some(1),
        ..Default::default()
    })
    .await;
    let mut session = Session::connect(&mock.info(), config(Some(40.0)))
        .await
        .expect("connect");
    let params = session
        .setup(TimingSetup::Ntp { timing_port: 1 }, 2)
        .await
        .expect("setup");
    session.start_playback(&params).await.expect("start");
    assert!(session.last_feedback().is_some(), "first feedback answered");
    // The periodic feedback 2 s later is never answered.
    mock.wait_for("feedback", 2).await;

    let started = Instant::now();
    session.set_volume(50.0).await.expect("volume");
    let volume_time = started.elapsed();
    assert!(volume_time < PROMPT, "set_volume took {volume_time:?}");
    assert!(session.end_reason().is_none());

    let started = Instant::now();
    session.teardown().await;
    let teardown_time = started.elapsed();
    assert!(teardown_time < PROMPT, "teardown took {teardown_time:?}");
    let names = mock.names();
    assert_eq!(
        names[names.len() - 3..],
        ["feedback", "set_parameter_volume", "teardown"]
    );
    mock.finish().await;
}

#[tokio::test]
async fn unanswered_first_feedback_does_not_delay_flush() {
    let mock = MockReceiver::start(MockOptions {
        answered_feedback: Some(0),
        ..Default::default()
    })
    .await;
    let mut session = Session::connect(&mock.info(), config(Some(40.0)))
        .await
        .expect("connect");
    let params = session
        .setup(TimingSetup::Ntp { timing_port: 1 }, 2)
        .await
        .expect("setup");
    let started = Instant::now();
    session.start_playback(&params).await.expect("start");
    let start_time = started.elapsed();
    assert!(start_time < PROMPT, "start_playback took {start_time:?}");
    assert!(session.last_feedback().is_none());
    assert_eq!(
        mock.names()[4..],
        [
            "setup_base",
            "setup_stream",
            "set_metadata",
            "record",
            "feedback",
            "flush",
            "set_parameter_volume"
        ]
    );
    let started = Instant::now();
    session.teardown().await;
    let teardown_time = started.elapsed();
    assert!(teardown_time < PROMPT, "teardown took {teardown_time:?}");
    mock.finish().await;
}

#[tokio::test]
async fn teardown_is_bounded_when_the_receiver_stops_answering() {
    let mut mock = MockReceiver::start(MockOptions {
        answered_feedback: Some(0),
        silent_teardown: true,
        ..Default::default()
    })
    .await;
    let mut session = Session::connect(&mock.info(), config(None))
        .await
        .expect("connect");
    let params = session
        .setup(TimingSetup::Ntp { timing_port: 1 }, 2)
        .await
        .expect("setup");
    session.start_playback(&params).await.expect("start");

    let started = Instant::now();
    session.teardown().await;
    let elapsed = started.elapsed();
    // It waited for the TEARDOWN response, but no longer than the limit.
    assert!(
        elapsed >= TEARDOWN_TIMEOUT - Duration::from_millis(50),
        "{elapsed:?}"
    );
    assert!(
        elapsed < TEARDOWN_TIMEOUT + Duration::from_millis(500),
        "{elapsed:?}"
    );
    assert_eq!(mock.names().last().map(String::as_str), Some("teardown"));
    let closed = mock.event_closed.take().expect("closed signal");
    tokio::time::timeout(Duration::from_secs(5), closed)
        .await
        .expect("event channel closed by teardown")
        .expect("event task alive");
    mock.finish().await;
}

#[tokio::test]
async fn rejected_stream_setup_is_an_error() {
    let mock = MockReceiver::start(MockOptions {
        stream_setup_status: 500,
        ..Default::default()
    })
    .await;
    let mut session = Session::connect(&mock.info(), config(None))
        .await
        .expect("connect");
    let err = session
        .setup(TimingSetup::Ntp { timing_port: 1 }, 2)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, SessionError::Rejected { method, code: 500, .. } if method == "SETUP"),
        "{err}"
    );
    session.teardown().await;
    assert_eq!(mock.names().last().map(String::as_str), Some("teardown"));
    mock.finish().await;
}

#[tokio::test]
async fn unreachable_receiver_is_a_network_error() {
    // Bind and drop to get a port nobody listens on.
    let port = {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        listener.local_addr().expect("addr").port()
    };
    let mut info = ReceiverInfo {
        name: "Nobody".into(),
        model: String::new(),
        address: Ipv4Addr::LOCALHOST,
        raop_port: port,
        features: 1 << 48,
        metadata_types: Vec::new(),
        encryption_types: Vec::new(),
        receiver_ids: Vec::new(),
        requires_password: false,
        raop_txt: Vec::new(),
        airplay_txt: Vec::new(),
    };
    let err = Session::connect(&info, config(None)).await.unwrap_err();
    assert!(matches!(err, SessionError::Io(_)), "{err}");
    info.features = 0;
    assert!(matches!(
        Session::connect(&info, config(None)).await.unwrap_err(),
        SessionError::Pairing(_)
    ));
}
