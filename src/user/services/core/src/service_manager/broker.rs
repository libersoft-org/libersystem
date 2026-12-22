// THE TRANSPARENT-RESTART BROKER (the Resolver).
//
// The durable reference a client holds to a service is the capability NAME, not the live channel: a component
// (re-)resolves a name over its kept-alive bootstrap channel (RESOLVE_OP + tag), and the supervisor - the one process
// that starts every service, holds its serve roots, and starts it again - answers with a fresh client channel to the
// CURRENT live instance, minted through the service's CONNECT_OP factory. A resolve is answered only if the requester's
// grant set carries that name (the capability discipline enforced on every connect, not just once at spawn).
//
// ONE AIMED AT A SERVICE THAT IS BEING REPLACED IS HELD UNTIL IT SERVES AGAIN - the client experiences the crash as
// latency, not an error - and no longer than one deadline, set when it was asked. Nothing moves that: not a new attempt,
// not the replacement coming up. A service that is retried for ever would otherwise hold its clients for ever.
//
// AND EACH IS ANSWERED ONCE, with a connection somebody is there to take: whoever asked, what it is a connection to and
// whether there is time left are looked at again before the handle is handed over.

use super::*;
use start::Why;

// The grant set of each resolving component: which capability names its resolves may
// answer. The canary is the standing client that proves the broker; PermissionManager
// re-resolves the grantable clients it mints for governed tools (`config` / `set` /
// `lsdev`); ConsoleService re-resolves its per-VT config/device factories;
// SystemGraphService re-resolves its device-nodes connection. A component migrating
// to the SvcTransport / connect_or_resolve wrappers adds its row here.
fn cap_grants(requester: &[u8]) -> &'static [&'static [u8]] {
	match requester {
		b"watchdog_probe" => &[CAP_CONFIG],
		// AND BLUETOOTHSERVICE'S READ AND OPERATOR ROOTS, resolved rather than handed over at bring-up:
		// a role from a service is a dependency on it, and PermissionManager depending on the Bluetooth
		// stack would make every tool on the machine wait for a radio. It mints each grant from the
		// resolved root, which also keeps its grants working across a restart of that service.
		// POWERSERVICE'S STATE AND CONTROL ROOTS the same way, for the same two reasons.
		// AND SMARTCARDSERVICE'S MINTING ROOT, from which every smart-card grant is minted per launch, and
		// TPMSERVICE'S, from which every TPM grant is.
		// AND MODEMSERVICE'S OBSERVATION AND MINTING ROOTS.
		// AND SPOOLSERVICE'S ROOT, from which every `spool` grant is a fresh connection, and MEDIAIMPORTSERVICE'S,
		// from which every `media-import` grant is.
		// AND ADMINSERVICE'S REQUEST FACTORY, which mints each `admin-request` connection bound to the task a
		// launch prepared; its journal view; and its test controls, which only a development image serves.
		// AND PROCESSORPOWERSERVICE'S OPERATOR ROOT, from which every `processor-power` grant is.
		// AND THIS SUPERVISOR'S OWN TWO, each a door for one launch: the status `restartctl` reads, and the settings it
		// changes. For PermissionManager alone - nobody else decides who an operator is.
		b"permission_manager" => &[
			CAP_CONFIG,
			CAP_DEVICE,
			CAP_BT_READ,
			CAP_BT_OPERATOR,
			CAP_BT_ADMIN,
			CAP_AUDIO_CONTROL,
			CAP_INPUT,
			CAP_POWER_STATE,
			CAP_POWER_CONTROL,
			CAP_SMARTCARD_ADMIN,
			CAP_TPM_ADMIN,
			CAP_MODEM_STATE,
			CAP_MODEM_ADMIN,
			CAP_CAMERA,
			CAP_CAMERA_ADMIN,
			CAP_MIDI,
			CAP_MIDI_ADMIN,
			CAP_SPOOL,
			CAP_MEDIA_IMPORT,
			CAP_ADMIN_FACTORY,
			CAP_ADMIN_AUDIT,
			CAP_ADMIN_TEST,
			CAP_BMC,
			CAP_TYPEC,
			CAP_TYPEC_CONTROL,
			CAP_SLEEP,
			CAP_SLEEP_WAKE,
			CAP_PROCESSOR_POWER,
			CAP_BRIGHTNESS,
			CAP_BRIGHTNESS_CONTROL,
			CAP_SERVICES,
			CAP_RESTART_POLICY,
		],
		// THE PROFILE AUTHORITY, re-resolved when the stack has been restarted and the connection handed
		// over at bring-up went with the instance that ended.
		b"input_service" => &[CAP_BT_PROFILE],
		// THE AUDIO ENDPOINTS, re-resolved in the same way after a restart of the stack.
		b"audio_service" => &[CAP_BT_AUDIO],
		// THE PAN LINKS, likewise.
		b"network_service" => &[CAP_BT_NETWORK],
		b"console_service" => &[CAP_CONFIG, CAP_DEVICE],
		b"system_graph_service" => &[CAP_DEVICE],
		// The shell resolves the system graph rather than holding the connection it was given
		// at bring-up, so `graph` survives that service being stopped and started again.
		b"shell" => &[CAP_GRAPH],
		_ => &[],
	}
}

// THE SERVICE AND THE SERVE ROOT behind a resolvable name.
fn provider_of(name: &[u8]) -> Option<(&'static [u8], &'static [u8])> {
	Some(match name {
		CAP_CONFIG => (b"config_service", b"SERVE"),
		CAP_DEVICE => (b"device_service", b"SERVE"),
		CAP_GRAPH => (b"system_graph_service", b"SERVE"),
		CAP_BT_READ => (b"bluetooth_service", b"SERVE"),
		CAP_BT_OPERATOR => (b"bluetooth_service", b"OPERATOR"),
		CAP_BT_PROFILE => (b"bluetooth_service", b"PROFILE"),
		CAP_BT_ADMIN => (b"bluetooth_service", b"ADMIN"),
		CAP_BT_AUDIO => (b"bluetooth_service", b"AUDIO"),
		CAP_BT_NETWORK => (b"bluetooth_service", b"NETWORK"),
		CAP_AUDIO_CONTROL => (b"audio_service", b"CONTROL"),
		// INPUTSERVICE'S ORDINARY ROOT, for the one grant that could never deliver anything. The
		// `input` capability had been in the vocabulary with no client behind it - PermissionManager's
		// table held zero - so a component granted it received nothing and could not subscribe to a
		// pointer at all.
		CAP_INPUT => (b"input_service", b"SERVE"),
		CAP_POWER_STATE => (b"power_service", b"SERVE"),
		CAP_POWER_CONTROL => (b"power_service", b"CONTROL"),
		CAP_SMARTCARD_ADMIN => (b"smartcard_service", b"ADMIN"),
		CAP_TPM_ADMIN => (b"tpm_service", b"ADMIN"),
		CAP_MODEM_STATE => (b"modem_service", b"SERVE"),
		CAP_MODEM_ADMIN => (b"modem_service", b"ADMIN"),
		CAP_CAMERA => (b"camera_service", b"SERVE"),
		CAP_CAMERA_ADMIN => (b"camera_service", b"ADMIN"),
		CAP_MIDI => (b"midi_service", b"SERVE"),
		CAP_MIDI_ADMIN => (b"midi_service", b"ADMIN"),
		CAP_SPOOL => (b"spool_service", b"SERVE"),
		CAP_MEDIA_IMPORT => (b"media_import_service", b"SERVE"),
		CAP_ADMIN_FACTORY => (b"admin_service", b"FACTORY"),
		CAP_ADMIN_AUDIT => (b"admin_service", b"AUDIT"),
		CAP_ADMIN_TEST => (b"admin_service", b"TEST"),
		CAP_BMC => (b"bmc_service", b"SERVE"),
		CAP_TYPEC => (b"typec_service", b"SERVE"),
		CAP_TYPEC_CONTROL => (b"typec_service", b"CONTROL"),
		CAP_PROCESSOR_POWER => (b"processor_power_service", b"CONTROL"),
		CAP_BRIGHTNESS => (b"display_service", b"BRIGHTNESS"),
		CAP_BRIGHTNESS_CONTROL => (b"brightness_policy", b"CONTROL"),
		_ => return None,
	})
}

// One name asked for and not answered yet.
pub(super) struct Resolve {
	// Whoever asked, by its control channel.
	requester: u64,
	name: Vec<u8>,
	target: usize,
	deadline: u64,
	// The mint under way, and the last instance one was asked of - none is asked twice, since the only way a mint ends with
	// the question still open is that instance's root going from under it.
	ticket: Option<Ticket>,
	epoch: u64,
}

impl Resolve {
	pub(super) fn owns(&self, ticket: Ticket) -> bool {
		self.ticket == Some(ticket)
	}

	pub(super) fn deadline(&self) -> u64 {
		self.deadline
	}
}

// Whether a RESOLVE request opens `request` (the reserved broker opcode).
pub(super) fn is_resolve(request: &[u8]) -> bool {
	request.len() > 2 && u16::from_le_bytes([request[0], request[1]]) == RESOLVE_OP
}

impl Supervisor {
	// ONE RESOLVE from service `idx`, on its control channel `requester`. The reply is b"OK" + the minted channel, or
	// b"DENIED" / b"DOWN" with no handle.
	pub(super) fn ask_resolve(&mut self, requester: u64, idx: usize, request: &[u8]) {
		let name: &[u8] = &request[2..];
		if !cap_grants(name_of(idx)).contains(&name) {
			self.reply(requester, b"DENIED");
			return;
		}
		let deadline = self.start_deadline(clock());
		// THIS SUPERVISOR'S OWN AUTHORITY: minted here, since it serves the interface itself.
		let own: Option<Option<u64>> = match name {
			CAP_SLEEP | CAP_SLEEP_WAKE => Some(sleep::mint_with(name == CAP_SLEEP_WAKE)),
			CAP_SERVICES => Some(self.open_door(Door::Launch)),
			CAP_RESTART_POLICY => Some(self.open_door(Door::Policy)),
			_ => None,
		};
		if let Some(minted) = own {
			match minted {
				// WHERE THE HAND-OFF FAILS THE FAR END IS CLOSED WITH THE MESSAGE, and the near end's door then sees its peer gone.
				Some(minted) => self.out.post(requester, b"OK", minted, deadline),
				None => self.reply(requester, b"DOWN"),
			}
			return;
		}
		let Some(target) = provider_of(name).and_then(|(service, _)| index_of(service)) else {
			self.reply(requester, b"DOWN");
			return;
		};
		self.resolves.push(Resolve { requester, name: name.to_vec(), target, deadline, ticket: None, epoch: 0 });
	}

	// Whether the service is on its way back: between two attempts, or being started again. One that was never up is not.
	fn is_being_replaced(&self, idx: usize) -> bool {
		let row = &self.set.rows[idx];
		MANIFEST[idx].restart == Restart::Transparent
			&& match row.state {
				State::Waiting => row.retry,
				State::Starting => row.attempt.as_ref().is_some_and(|attempt| attempt.why != Why::First),
				_ => false,
			}
	}

	pub(super) fn drive_resolves(&mut self, now: u64) -> bool {
		let mut moved = false;
		let mut at = 0;
		while at < self.resolves.len() {
			let resolve = &self.resolves[at];
			let target = resolve.target;
			// A MINT UNDER WAY ENDS BY THE SAME DEADLINE, on its own line.
			if resolve.ticket.is_some() {
				at += 1;
				continue;
			}
			// ITS ROOT WENT, AND THE INSTANCE WITH IT: nothing is asked of that one again. Whoever asked saw the connection close
			// and may well have been heard before the instance's own channel was, so what becomes of the service is waited for.
			let gone = self.set.ready(target) && self.set.rows[target].epoch == resolve.epoch;
			if now < resolve.deadline && gone {
				at += 1;
				continue;
			}
			if now < resolve.deadline && self.set.ready(target) {
				let root = provider_of(&resolve.name).map_or(0, |(service, tag)| self.kept.end_of(service, tag));
				if root != 0 {
					let (bytes, handles) = io::connect_request();
					let ticket = self.lines.ask(root, bytes, handles, resolve.deadline);
					self.resolves[at].ticket = Some(ticket);
					self.resolves[at].epoch = self.set.rows[target].epoch;
					self.mark(b"resolve", "asked");
					moved = true;
					at += 1;
					continue;
				}
			} else if now < resolve.deadline && self.is_being_replaced(target) {
				at += 1;
				continue;
			}
			let resolve = self.resolves.remove(at);
			self.reply(resolve.requester, b"DOWN");
			self.mark(b"resolve", "down");
			moved = true;
		}
		moved
	}

	pub(super) fn resolve_answered(&mut self, ticket: Ticket, ended: Ended) {
		let Some(at) = self.resolves.iter().position(|resolve| resolve.owns(ticket)) else { return };
		// NOT ANSWERED AND NOT OUT OF TIME: the root closed. The question stands, for the instance after this one.
		if !matches!(ended, Ended::Answered { .. }) && clock() < self.resolves[at].deadline {
			self.resolves[at].ticket = None;
			return;
		}
		let resolve = self.resolves.remove(at);
		let minted = match ended {
			Ended::Answered { handles, .. } => io::connection_in(handles),
			Ended::Unsent | Ended::Unanswered => None,
		};
		let row = &self.set.rows[resolve.target];
		match minted {
			Some(minted) if row.state == State::Ready && row.epoch == resolve.epoch && clock() < resolve.deadline => self.out.post(resolve.requester, b"OK", minted, resolve.deadline),
			minted => {
				io::close_all(&[minted.unwrap_or(0)]);
				self.reply(resolve.requester, b"DOWN");
				self.mark(b"resolve", "down");
			}
		}
	}

	// WHOEVER ASKED ON `channel` HAS GONE, and so has what was going to be said to it.
	pub(super) fn drop_requester(&mut self, channel: u64) {
		let mut at = 0;
		while at < self.resolves.len() {
			if self.resolves[at].requester != channel {
				at += 1;
				continue;
			}
			if let Some(ticket) = self.resolves.remove(at).ticket {
				self.lines.cancel(ticket, &mut io::Wire);
			}
		}
		self.out.retire(channel);
	}

	// Every one still held is answered: nothing it waits for is coming.
	pub(super) fn cancel_resolves(&mut self) {
		for resolve in core::mem::take(&mut self.resolves) {
			if let Some(ticket) = resolve.ticket {
				self.lines.cancel(ticket, &mut io::Wire);
			}
			self.reply(resolve.requester, b"DOWN");
		}
	}
}
