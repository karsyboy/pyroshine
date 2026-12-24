//! Reports which client owns the control stream.

use super::launch_curtain::ShownCurtain;
use super::peers::ControlPeers;
use crate::session::status::ClientPresence;
use tokio::sync::watch;

use super::browser::BrowserControl;

/// Report active-peer ownership and the client's launch curtain to session status. Only a change publishes;
/// otherwise this is a few integer comparisons per service pass, and nothing
/// waits on the receiver.
pub(super) fn publish_presence(
	tx: &watch::Sender<ClientPresence>,
	peers: &ControlPeers,
	browser: &Option<BrowserControl>,
	curtain: Option<ShownCurtain>,
	last: &mut ClientPresence,
) {
	let generation = peers.generation();
	let attached = peers.active().is_some() || browser.is_some();
	let was_attached = attached || (generation == last.generation && last.was_attached);
	let next = ClientPresence {
		generation,
		attached,
		was_attached,
		curtain,
	};
	if next != *last {
		*last = next;
		tx.send_replace(next);
	}
}
