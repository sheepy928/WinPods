//! What to do when the receiver closes the connection: bring the stream back, or leave
//! the speaker to whoever has it now.
//!
//! A receiver closes the connection when another device takes it over, when it is told
//! to stop (by a Home app automation, say) and when it restarts; and it drops a sender it
//! lost sight of. All of these look alike on the connection, so the engine
//! asks the receiver itself (unicast mDNS, as discovery does) whether it is still there
//! and whether somebody is using it ([`ReceiverInfo::in_use`]):
//!
//! | had been answering | answers now | in use | the engine                             |
//! |--------------------|-------------|--------|----------------------------------------|
//! | yes                | yes         | yes    | stays off: another device took over    |
//! | yes                | yes         | no     | stays off: the speaker was stopped     |
//! | no                 | yes         | yes    | stays off: somebody else has it by now |
//! | no                 | yes         | no     | reconnects: it had only lost this PC   |
//! | either             | no          | –      | reconnects: a restart, or no network   |
//!
//! "Had been answering" is about the moment of the close: a PC that slept or stood
//! still, or a network that was down, leaves a gap ([`ANSWERING`]).
//!
//! Every other end of a stream (no answers any more, the clock lost, a send that fails)
//! is a dropout, and the engine reconnects without asking. The in-use flag would prove
//! nothing there: the receiver may still be holding this PC's own broken session. After
//! a close it cannot be.
//!
//! [`ReceiverInfo::in_use`]: winpods_airplay::ReceiverInfo::in_use

use std::net::Ipv4Addr;
use std::time::Duration;

use tokio::task::{JoinError, JoinHandle};
use tracing::{info, warn};

use winpods_airplay::mdns;

use crate::connect::LOOKUP_TIMEOUT;
use crate::types::EndedBy;

/// The receiver had been answering until it closed the connection if its last answer is
/// no older than this. A healthy session has one every ~2 s (POST /feedback); a gap this
/// long is no reason yet for a HomePod to give up on a sender.
const ANSWERING: Duration = Duration::from_secs(10);

/// Whom to ask, and how patiently (tests ask a mock responder, and are in a hurry).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Plan {
    /// Port of the receiver's mDNS responder.
    pub port: u16,
    /// From the close to the first question. A HomePod that restarts can still be
    /// reached for a moment (in the one restart on record it was gone after 2 s).
    pub first: Duration,
    /// From there to the second question, which an idle receiver gets: it may be on its
    /// way down after all, or the other device was still connecting.
    pub again: Duration,
    /// How long each question waits for an answer.
    pub timeout: Duration,
}

impl Default for Plan {
    fn default() -> Plan {
        Plan {
            port: mdns::MDNS_PORT,
            first: Duration::from_secs(3),
            again: Duration::from_secs(5),
            timeout: LOOKUP_TIMEOUT,
        }
    }
}

/// The questions to a receiver that closed the connection, asked in the background.
/// Dropping it stops them.
pub(crate) struct Check {
    task: JoinHandle<Option<EndedBy>>,
}

impl Check {
    /// `silent`: how long the receiver had not answered when it closed the connection
    /// (`Session::closed_by_receiver`).
    pub(crate) fn start(address: Ipv4Addr, silent: Duration, plan: Plan) -> Check {
        Check {
            task: tokio::spawn(ask(address, silent <= ANSWERING, plan)),
        }
    }

    /// Who ended the stream, if the speaker is to be left alone; `None` = reconnect.
    /// Cancel-safe.
    pub(crate) async fn verdict(&mut self) -> Result<Option<EndedBy>, JoinError> {
        (&mut self.task).await
    }
}

impl Drop for Check {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn ask(address: Ipv4Addr, was_answering: bool, plan: Plan) -> Option<EndedBy> {
    if !was_answering {
        // It closed the connection long ago, or because of the gap: nothing to wait for.
        return look(address, plan).await?.then_some(EndedBy::OtherDevice);
    }
    tokio::time::sleep(plan.first).await;
    if look(address, plan).await? {
        return Some(EndedBy::OtherDevice);
    }
    tokio::time::sleep(plan.again).await;
    Some(if look(address, plan).await? {
        EndedBy::OtherDevice
    } else {
        EndedBy::Speaker
    })
}

/// Whether the receiver is in use; `None` when it does not answer.
async fn look(address: Ipv4Addr, plan: Plan) -> Option<bool> {
    match mdns::lookup_at(address, plan.port, plan.timeout).await {
        Ok(Some(found)) => {
            let in_use = found.in_use();
            info!(
                "{} is there and {} (status flags {:#x})",
                found.name,
                if in_use { "in use" } else { "not in use" },
                found.status_flags().unwrap_or(0)
            );
            Some(in_use)
        }
        Ok(None) => {
            info!("the receiver at {address} does not answer");
            None
        }
        Err(err) => {
            warn!("could not ask the receiver at {address}: {err}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_receiver::{Advertised, MockMdns};

    fn plan(mdns: &MockMdns) -> Plan {
        Plan {
            port: mdns.port(),
            first: Duration::from_millis(50),
            again: Duration::from_millis(200),
            timeout: Duration::from_millis(300),
        }
    }

    async fn verdict(mdns: &MockMdns, silent: Duration) -> Option<EndedBy> {
        Check::start(Ipv4Addr::LOCALHOST, silent, plan(mdns))
            .verdict()
            .await
            .expect("check task")
    }

    const JUST_ANSWERED: Duration = Duration::from_secs(1);
    const LONG_GONE: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn a_receiver_that_had_been_answering_and_still_does_is_left_alone() {
        let mdns = MockMdns::start(Advertised::InUse);
        assert_eq!(
            verdict(&mdns, JUST_ANSWERED).await,
            Some(EndedBy::OtherDevice)
        );
        mdns.advertise(Advertised::Idle);
        assert_eq!(verdict(&mdns, JUST_ANSWERED).await, Some(EndedBy::Speaker));
        // The limit itself still counts as answering.
        assert_eq!(verdict(&mdns, ANSWERING).await, Some(EndedBy::Speaker));
    }

    #[tokio::test]
    async fn a_receiver_that_had_lost_this_pc_is_only_left_to_somebody_else() {
        let mdns = MockMdns::start(Advertised::Idle);
        assert_eq!(verdict(&mdns, LONG_GONE).await, None, "free: reconnect");
        mdns.advertise(Advertised::InUse);
        assert_eq!(verdict(&mdns, LONG_GONE).await, Some(EndedBy::OtherDevice));
        let just_over = ANSWERING + Duration::from_millis(1);
        mdns.advertise(Advertised::Idle);
        assert_eq!(verdict(&mdns, just_over).await, None);
    }

    #[tokio::test]
    async fn a_receiver_that_does_not_answer_is_reconnected() {
        let mdns = MockMdns::start(Advertised::Silent);
        assert_eq!(verdict(&mdns, JUST_ANSWERED).await, None);
        assert_eq!(verdict(&mdns, LONG_GONE).await, None);
        // Nobody even listens on the port.
        let gone = {
            let mdns = MockMdns::start(Advertised::Idle);
            plan(&mdns)
        };
        let mut check = Check::start(Ipv4Addr::LOCALHOST, JUST_ANSWERED, gone);
        assert_eq!(check.verdict().await.expect("check task"), None);
    }

    #[tokio::test]
    async fn an_idle_receiver_is_asked_again_before_it_counts_as_stopped() {
        // On its way down: it answers once more and is gone.
        let mdns = MockMdns::start(Advertised::Idle);
        let mut check = Check::start(Ipv4Addr::LOCALHOST, JUST_ANSWERED, plan(&mdns));
        mdns.wait_until_asked(1).await;
        mdns.advertise(Advertised::Silent);
        assert_eq!(check.verdict().await.expect("check task"), None);

        // The other device was still connecting at the first question.
        let mdns = MockMdns::start(Advertised::Idle);
        let mut check = Check::start(Ipv4Addr::LOCALHOST, JUST_ANSWERED, plan(&mdns));
        mdns.wait_until_asked(1).await;
        mdns.advertise(Advertised::InUse);
        assert_eq!(
            check.verdict().await.expect("check task"),
            Some(EndedBy::OtherDevice)
        );
    }

    #[tokio::test]
    async fn a_dropped_check_asks_nothing_more() {
        let mdns = MockMdns::start(Advertised::Idle);
        drop(Check::start(
            Ipv4Addr::LOCALHOST,
            JUST_ANSWERED,
            plan(&mdns),
        ));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(mdns.asked(), 0);
    }
}
