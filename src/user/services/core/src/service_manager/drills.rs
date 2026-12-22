// THE DRILLS OF A TEST BOOT: the recovery machinery proven on a booted system by breaking it on purpose. The canary is
// crashed and hung; ConfigService - a real service other components hold connections to - is killed under them; and
// DeviceManager is stopped.
//
// THE STANDING LOOP TURNS THROUGHOUT, and each step waits by turning it. The replacement a drill waits for is started by
// that loop, the names its clients resolve again are answered by it, and nothing here does any of it a second way: what is
// proven is what a production boot runs.
//
// EACH REPORT IS SENT UP WHERE IT IS TRUE and not sent where it is not. The kernel's scenarios read them in this order.

use super::*;
use proto::system::permission;

// What a drill waits for on the canary and on a killed service, beyond the start itself: its policy's own delays.
const RECOVERY_TICKS: u64 = 60 * TICKS_PER_SECOND;

impl Supervisor {
	fn report_up(&mut self, report: &[u8]) {
		self.out.post(self.boot.up, report, 0, 0);
	}

	// The next message `idx` sends that is nothing else's, after `request`.
	fn drill_exchange(&mut self, idx: usize, request: &[u8], ticks: u64) -> Option<Vec<u8>> {
		let until = clock().saturating_add(ticks);
		self.heard = None;
		self.listening = Some(idx);
		self.out.post(self.set.channel(idx), request, 0, until);
		self.turn_until(until, |supervisor| supervisor.heard.is_some() || !supervisor.set.ready(idx));
		self.listening = None;
		self.heard.take()
	}

	// One request on a connection of this drill's own, answered while the loop turns.
	fn drill_ask(&mut self, on: u64, bytes: Vec<u8>, handles: Vec<u64>) -> Option<(Vec<u8>, Vec<u64>)> {
		let until = clock().saturating_add(RECOVERY_TICKS);
		self.drill = Some((self.lines.ask(on, bytes, handles, until), None));
		self.turn_until(until, |supervisor| supervisor.drill.as_ref().is_some_and(|(_, ended)| ended.is_some()));
		match self.drill.take() {
			Some((_, Some(Ended::Answered { bytes, handles }))) => Some((bytes, handles)),
			_ => None,
		}
	}

	// Turn until `idx` runs as another instance than `epoch`.
	fn drill_replaced(&mut self, idx: usize, epoch: u64) -> bool {
		self.turn_until(clock().saturating_add(RECOVERY_TICKS), |supervisor| supervisor.set.ready(idx) && supervisor.set.rows[idx].epoch != epoch)
	}

	pub(super) fn drills(&mut self) {
		while !self.brought_up {
			self.turn(0);
		}
		let root = |supervisor: &Supervisor, name: &[u8]| supervisor.kept.end_of(name, CAP_SERVE);
		let valid = provider_checks::routed_volumes(root(self, b"storage_service"), root(self, b"media_storage"), root(self, b"iso_storage"), root(self, b"udf_storage"), root(self, b"usb_storage"));
		self.report_up(if valid { b"ServiceManager: routed volumes read correctly" } else { b"ServiceManager: routed volume read FAILED" });
		// THE CANARY'S FIRST START, which its report follows.
		self.probe_held = false;
		let first = self.start_deadline(clock());
		if self.turn_until(first, |supervisor| supervisor.set.ready(PROBE)) {
			self.canary_drill();
			self.config_drill();
		}
		self.stop_drill();
		// THE ORDER A GRACEFUL `poweroff` WOULD TAKE THE TREE DOWN IN, checked against the live manifest: every running service
		// in it, each dependent before what it depends on. The teardown itself cannot run under the test harness - it would stop
		// QEMU mid-suite - so nothing is torn down here.
		if lifecycle::verify_shutdown_order(&lifecycle::shutdown_order(&self.set), &self.set) {
			self.report_up(b"ServiceManager: shutdown order ok");
		}
		self.report_held = false;
	}

	// A crash is detected by the control channel closing and recovered by the policy's restart; a hang is caught by a missed
	// heartbeat and recovered by a kill and the same restart.
	fn canary_drill(&mut self) {
		let heartbeat: [u8; 2] = HEARTBEAT_OP.to_le_bytes();
		// The heartbeat path on a healthy canary: it answers in time.
		let ticks = self.settings.watchdog_ticks;
		if self.drill_exchange(PROBE, &heartbeat, ticks).is_none() {
			return;
		}
		let epoch = self.set.rows[PROBE].epoch;
		self.out.post(self.set.channel(PROBE), b"CRASH", 0, 0);
		if !self.drill_replaced(PROBE, epoch) {
			return;
		}
		self.report_up(b"WatchdogProbe: restarted");
		let epoch = self.set.rows[PROBE].epoch;
		self.out.post(self.set.channel(PROBE), b"HANG", 0, 0);
		if self.drill_exchange(PROBE, &heartbeat, ticks).is_none() && self.set.ready(PROBE) {
			let row = &mut self.set.rows[PROBE];
			row.trips = row.trips.saturating_add(1);
			row.failure = Failure::Hung;
			signal(row.task, SIG_KILL);
			if self.drill_replaced(PROBE, epoch) {
				self.report_up(b"WatchdogProbe: recovered");
				self.record_event(PROBE_NAME, b"recovered");
			}
		}
	}

	// KILL A REAL STANDING SERVICE other components hold connections to, and prove a live client survives. BEFORE the
	// DeviceManager stop below: the replacement is loaded from the system volume, which stopping it takes away.
	fn config_drill(&mut self) {
		let Some((config, _)) = self.set.at(b"config_service") else { return };
		let before = self.set.rows[config].epoch;
		signal(self.set.rows[config].task, SIG_KILL);
		if !self.drill_replaced(config, before) {
			return;
		}
		self.report_up(b"ConfigService: restarted");
		// REPORTED ONLY IF IT IS TRUE. The epoch is the process koid and the kernel never reuses one, so a replacement that
		// shared its predecessor's would mean the restart had not produced a new process at all - and an endpoint held from
		// before would be indistinguishable from a live one.
		if before != 0 && self.set.rows[config].epoch != 0 {
			self.report_up(b"ConfigService: new epoch");
		}
		// The canary resolves the name again and queries the new instance, and its STORAGE resolve is denied.
		if self.drill_exchange(PROBE, b"CHECK", RECOVERY_TICKS).as_deref() == Some(b"CONFIG-OK DENIED-OK") {
			self.report_up(b"WatchdogProbe: config client survived");
			self.record_event(PROBE_NAME, b"config client survived");
		}
		if self.governed_config().as_deref() == Some(b"LiberSystem\n") {
			self.report_up(b"PermissionManager: config client reconnected");
			self.record_event(b"permission_manager", b"config client reconnected");
		}
	}

	// THE FIRST REAL CLIENT'S PROOF: the governed `config` tool run through PermissionManager, whose own config connection
	// died with the killed instance - so in the middle of the launch it resolves the name again, on its control channel, and
	// the tool prints the live value.
	fn governed_config(&mut self) -> Option<Vec<u8>> {
		let (request, _) = io::connect_request();
		let (_, handles) = self.drill_ask(self.kept.end_of(b"permission_manager", CAP_SERVE), request, Vec::new())?;
		let manager = io::connection_in(handles)?;
		let (output, console) = channel()?;
		let (request, handles) = io::request_of(|script| permission::Client::new(script).run("config", "system.name", "vol://system", &[], &console));
		let answered = self.drill_ask(manager, request, handles);
		self.retire(manager);
		let started = answered.and_then(|(bytes, handles)| io::answer_of(bytes, handles, |script| permission::Client::new(script).run("", "", "", &[], &0)));
		let Some(Ok(started)) = started else {
			close(output);
			return None;
		};
		// The tool prints in pieces (the value, then the newline) and exits, closing its output: collected to the close.
		let mut printed: Vec<u8> = Vec::new();
		self.watching = output;
		let over = self.turn_until(clock().saturating_add(RECOVERY_TICKS), |_| {
			loop {
				match take(output) {
					Taken::Message { bytes, handles } => {
						io::close_all(&handles);
						printed.extend_from_slice(&bytes);
					}
					Taken::Nothing => return false,
					Taken::Gone => return true,
				}
			}
		});
		self.watching = 0;
		io::close_all(&[output, started.task]);
		over.then_some(printed)
	}

	// THE STOP PATH ON A SERVICE THAT CAN BE SPARED: at this point nothing that has to run needs a driver bound anew. It is
	// asked, answers once its drivers are down, and its answer is relayed as its report was.
	fn stop_drill(&mut self) {
		let Some((manager, _)) = self.set.at(b"device_manager") else { return };
		let Some(answer) = self.drill_exchange(manager, b"STOP", RECOVERY_TICKS) else { return };
		self.report_up(&answer);
		if self.set.ready(manager) {
			self.set.rows[manager].state = State::Stopping;
			let abandoned = self.withdraw(manager);
			self.reap(manager, abandoned);
		}
		self.turn_until(clock().saturating_add(RECOVERY_TICKS), |supervisor| supervisor.set.rows[manager].state == State::Stopped);
	}
}
