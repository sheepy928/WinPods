//! The whole engine when the receiver ends a stream: it pairs with the mock receiver on
//! 127.0.0.1, negotiates and streams the test tone to it, and then the mock hangs up.
//! Nothing is played and no AirPlay device is contacted.

use std::net::UdpSocket;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::net::TcpListener;
use tokio::task::JoinSet;
use winpods_airplay::TimingProtocol;

use super::tests::{settings, test_runtime, wait_until};
use super::*;
use crate::mock_receiver::{self, Advertised, MockMdns, MockOptions};

/// A speaker that takes one session after the other and hangs up when told to.
struct Speaker {
    port: u16,
    mdns: MockMdns,
    sessions: Arc<AtomicUsize>,
    hang_up: UnboundedSender<()>,
    /// Where the audio and the control packets go.
    _udp: [UdpSocket; 2],
}

impl Speaker {
    fn start() -> Speaker {
        let udp = [0; 2].map(|port| UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).expect("bind"));
        let [data, control] = [&udp[0], &udp[1]].map(|s| s.local_addr().expect("addr").port());
        let options = MockOptions {
            udp_ports: Some((data, control)),
            ..MockOptions::default()
        };
        let sessions = Arc::new(AtomicUsize::new(0));
        let accepted = sessions.clone();
        let (hang_up, mut hang_ups) = unbounded_channel();
        let (port_tx, port_rx) = std_mpsc::channel();
        std::thread::spawn(move || {
            test_runtime().block_on(async move {
                let bind = || TcpListener::bind((Ipv4Addr::LOCALHOST, 0));
                let listener = bind().await.expect("bind");
                let port = listener.local_addr().expect("addr").port();
                port_tx.send(port).expect("the test waits for it");
                let mut open = JoinSet::new();
                loop {
                    tokio::select! {
                        connection = listener.accept() => {
                            let (stream, _) = connection.expect("accept");
                            accepted.fetch_add(1, Ordering::SeqCst);
                            open.spawn(mock_receiver::serve(
                                stream,
                                bind().await.expect("bind events"),
                                options.clone(),
                                Arc::default(),
                                oneshot::channel().0,
                                oneshot::channel().0,
                            ));
                        }
                        told = hang_ups.recv() => match told {
                            Some(()) => open.abort_all(),
                            None => break, // the test is over
                        },
                    }
                }
            });
        });
        Speaker {
            port: port_rx.recv().expect("mock speaker starts"),
            mdns: MockMdns::start(Advertised::InUse),
            sessions,
            hang_up,
            _udp: udp,
        }
    }

    /// Close every connection, as a HomePod does when it is taken over.
    fn hang_up(&self) {
        self.hang_up.send(()).expect("mock speaker runs");
    }

    fn sessions(&self) -> usize {
        self.sessions.load(Ordering::SeqCst)
    }

    /// An engine that already discovered this speaker. `first`: how long it waits before
    /// it asks why the speaker hung up.
    fn engine(&self, yield_speaker: bool, first: Duration) -> EngineHandle {
        let receiver = mock_receiver::receiver_info(self.port);
        let plan = takeover::Plan {
            port: self.mdns.port(),
            first,
            again: Duration::from_millis(100),
            timeout: Duration::from_millis(300),
        };
        EngineHandle::spawn(
            EngineSettings {
                yield_speaker,
                ..settings("127.0.0.1", TimingProtocol::Ntp)
            },
            Box::new(move |engine| {
                engine.receiver = Some(receiver);
                engine.check_plan = plan;
            }),
        )
        .expect("engine starts")
    }
}

/// Long enough to be seen asking, even on a busy machine.
const SOON: Duration = Duration::from_millis(800);
/// Longer than any of these tests.
const LATER: Duration = Duration::from_secs(60);

fn wait_for_state(engine: &EngineHandle, state: State) -> Duration {
    wait_until(state.label(), Duration::from_secs(8), || {
        engine.snapshot().state == state
    })
}

fn wait_for_check(engine: &EngineHandle) {
    let mut snap = engine.snapshot();
    wait_until("the engine to ask", Duration::from_secs(3), || {
        snap = engine.snapshot();
        snap.checking
    });
    assert_eq!(snap.state, State::Reconnecting);
    assert_eq!(snap.error, "receiver closed the connection");
}

/// Over the first reconnect delay: is it still disconnected, and on its own terms?
fn assert_stays_off(engine: &EngineHandle, speaker: &Speaker, by: EndedBy) {
    let sessions = speaker.sessions();
    std::thread::sleep(Duration::from_secs(BACKOFF_SECS[0]) + Duration::from_millis(500));
    let snap = engine.snapshot();
    assert_eq!(snap.state, State::Disconnected);
    assert_eq!(snap.ended_by, Some(by));
    assert_eq!(snap.error, "", "not a failure");
    assert!(!snap.checking);
    assert_eq!(snap.capture_name, "", "capture stopped as well");
    assert_eq!(speaker.sessions(), sessions, "the speaker was left alone");
}

#[test]
fn a_speaker_that_was_taken_over_is_left_alone_until_the_next_connect() {
    let speaker = Speaker::start();
    let engine = speaker.engine(true, SOON);
    engine.send(Command::Connect);
    wait_for_state(&engine, State::Streaming);
    assert_eq!(speaker.sessions(), 1);
    assert_eq!(engine.snapshot().ended_by, None);

    speaker.hang_up();
    wait_for_check(&engine);
    wait_for_state(&engine, State::Disconnected);
    assert_eq!(engine.snapshot().yields, 1);
    assert_stays_off(&engine, &speaker, EndedBy::OtherDevice);

    // The user wants it back.
    engine.send(Command::Connect);
    wait_for_state(&engine, State::Streaming);
    assert_eq!(speaker.sessions(), 2);
    let snap = engine.snapshot();
    assert_eq!((snap.ended_by, snap.yields), (None, 1));

    // A Disconnect by the user is not a takeover.
    engine.send(Command::Disconnect);
    wait_for_state(&engine, State::Disconnected);
    let snap = engine.snapshot();
    assert_eq!((snap.ended_by, snap.yields), (None, 1));
    engine.shutdown();
}

#[test]
fn a_speaker_that_was_stopped_is_left_alone_too() {
    let speaker = Speaker::start();
    let engine = speaker.engine(true, SOON);
    engine.send(Command::Connect);
    wait_for_state(&engine, State::Streaming);

    speaker.mdns.advertise(Advertised::Idle);
    speaker.hang_up();
    wait_for_state(&engine, State::Disconnected);
    assert_stays_off(&engine, &speaker, EndedBy::Speaker);

    // Another address: the note was about the other speaker.
    engine.send(Command::SetDeviceIp("192.0.2.1".into()));
    wait_until("the note to go", Duration::from_secs(2), || {
        engine.snapshot().ended_by.is_none()
    });
    assert_eq!(engine.snapshot().state, State::Disconnected);
    engine.shutdown();
}

#[test]
fn a_speaker_that_restarts_is_reconnected() {
    let speaker = Speaker::start();
    let engine = speaker.engine(true, SOON);
    engine.send(Command::Connect);
    wait_for_state(&engine, State::Streaming);

    speaker.mdns.advertise(Advertised::Silent);
    speaker.hang_up();
    wait_for_check(&engine);
    wait_until("the reconnect delay", Duration::from_secs(3), || {
        let snap = engine.snapshot();
        !snap.checking && snap.retry_in_s > 0.0
    });
    assert_eq!(engine.snapshot().error, "receiver closed the connection");
    wait_for_state(&engine, State::Streaming);
    assert_eq!(speaker.sessions(), 2);
    let snap = engine.snapshot();
    assert_eq!((snap.ended_by, snap.yields), (None, 0));
    engine.shutdown();
}

#[test]
fn with_yielding_off_the_speaker_is_taken_back_without_asking() {
    let speaker = Speaker::start();
    let engine = speaker.engine(false, SOON);
    engine.send(Command::Connect);
    wait_for_state(&engine, State::Streaming);

    speaker.hang_up();
    wait_until("the second session", Duration::from_secs(8), || {
        let snap = engine.snapshot();
        assert!(!snap.checking && snap.state != State::Disconnected);
        speaker.sessions() == 2
    });
    wait_for_state(&engine, State::Streaming);
    assert_eq!(speaker.mdns.asked(), 0);
    assert_eq!(engine.snapshot().yields, 0);
    engine.shutdown();
}

#[test]
fn the_user_does_not_have_to_wait_for_the_answer() {
    let speaker = Speaker::start();
    let engine = speaker.engine(true, LATER);
    engine.send(Command::Connect);
    wait_for_state(&engine, State::Streaming);

    // Off means off, at once.
    speaker.hang_up();
    wait_for_check(&engine);
    engine.send(Command::Disconnect);
    let took = wait_for_state(&engine, State::Disconnected);
    assert!(took < Duration::from_secs(1), "Disconnect took {took:?}");
    let snap = engine.snapshot();
    assert!(!snap.checking);
    assert_eq!((snap.ended_by, snap.yields), (None, 0));

    // On means on.
    engine.send(Command::Connect);
    wait_for_state(&engine, State::Streaming);
    speaker.hang_up();
    wait_for_check(&engine);
    engine.send(Command::Connect);
    wait_for_state(&engine, State::Streaming);
    assert_eq!(speaker.sessions(), 3);

    // So does "always take it back".
    speaker.hang_up();
    wait_for_check(&engine);
    engine.send(Command::SetYieldSpeaker(false));
    wait_for_state(&engine, State::Streaming);
    assert_eq!(speaker.sessions(), 4);
    assert_eq!(speaker.mdns.asked(), 0);

    // Quit does not wait either.
    engine.send(Command::SetYieldSpeaker(true));
    speaker.hang_up();
    wait_for_check(&engine);
    let started = Instant::now();
    engine.shutdown();
    let took = started.elapsed();
    assert!(took < Duration::from_secs(2), "Quit took {took:?}");
}

#[test]
fn a_setting_changed_while_asking_does_not_take_the_speaker_back() {
    let speaker = Speaker::start();
    let engine = speaker.engine(true, SOON);
    engine.send(Command::Connect);
    wait_for_state(&engine, State::Streaming);

    speaker.hang_up();
    wait_for_check(&engine);
    engine.send(Command::SetLatency(150));
    wait_for_state(&engine, State::Disconnected);
    assert_stays_off(&engine, &speaker, EndedBy::OtherDevice);
    assert_eq!(speaker.sessions(), 1);

    // It applies from the next connection on.
    engine.send(Command::Connect);
    wait_for_state(&engine, State::Streaming);
    assert_eq!(engine.snapshot().latency_ms, 150);
    assert_eq!(speaker.sessions(), 2);
    engine.shutdown();
}
