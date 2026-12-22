//! What ServiceManager does when what it depends on does not do its part. Each scenario is a boot of the whole system, and
//! ends with nothing done wrong on the way: see `Bed`.

use super::world::{How, Report, Script, world};
use super::*;
use proto::system::supervisor::Service as _;
use service_logic::restart_policy::Target;
use service_logic::start_failure::Class;

mod deliveries;
mod drills;
mod manager;
mod policies;
mod recording;
mod resolves;
mod routing;
mod sleeps;
mod starts;
mod stops;

/// The boot window every scenario has, in ticks: the one the bounds were written for.
const WINDOW: u64 = 3_000;

/// A booted machine. WHAT THE SUPERVISOR DID WRONG WITH A HANDLE OR A DOMAIN fails the scenario at its end, whatever it was
/// about.
struct Bed(Supervisor);

impl core::ops::Deref for Bed {
	type Target = Supervisor;
	fn deref(&self) -> &Supervisor {
		&self.0
	}
}

impl core::ops::DerefMut for Bed {
	fn deref_mut(&mut self) -> &mut Supervisor {
		&mut self.0
	}
}

impl Drop for Bed {
	fn drop(&mut self) {
		world(|w| {
			if std::thread::panicking() {
				println!("{}\n{:#?}\n{:#?}", w.k.console, w.trace.iter().rev().take(60).rev().collect::<Vec<_>>(), w.k.faults);
			} else {
				assert!(w.k.faults.is_empty(), "{:#?}", w.k.faults);
			}
		});
	}
}

fn at(name: &str) -> usize {
	if name.as_bytes() == PROBE_NAME { PROBE } else { index_of(name.as_bytes()).unwrap_or_else(|| panic!("no service {name}")) }
}

/// A machine that has just been switched on.
fn boot() -> Bed {
	booted(WINDOW, false, false)
}

fn booted(window: u64, live: bool, selftest: bool) -> Bed {
	let bootstrap = world(|w| w.boot(window, live, selftest));
	Bed(Supervisor::new(receive_boot(bootstrap)))
}

/// A machine on which everything has come up.
fn up() -> Bed {
	let mut bed = boot();
	assert!(bed.turn_until(WINDOW, |supervisor| supervisor.announced), "the boot did not end well");
	bed
}

impl Bed {
	fn state(&self, name: &str) -> State {
		self.set.rows[at(name)].state
	}

	fn is(&self, name: &str, state: State) -> bool {
		self.state(name) == state
	}

	/// Let that much time pass.
	fn pass_time(&mut self, ticks: u64) {
		let until = clock() + ticks;
		self.turn_until(until, |_| false);
	}

	/// Turn until `done`, which must come within `ticks`.
	#[track_caller]
	fn wait_for(&mut self, ticks: u64, mut done: impl FnMut(&Bed) -> bool) {
		let until = clock() + ticks;
		while !done(self) {
			assert!(clock() < until, "it did not happen within {ticks} ticks");
			self.turn(until);
		}
	}

	#[track_caller]
	fn wait_until(&mut self, ticks: u64, name: &str, state: State) {
		self.wait_for(ticks, |bed| bed.is(name, state));
	}

	/// How many handles this supervisor holds.
	fn handles(&self) -> usize {
		world(|w| w.k.held_by(super::kernel::SUPERVISOR))
	}
}

/// What the status view says of it.
fn status_of(supervisor: &Supervisor, name: &str) -> SupervisorStat {
	lifecycle::StatsApi { supervisor }.status().unwrap().into_iter().find(|row| row.name == name).unwrap()
}

fn said(text: &str) -> usize {
	world(|w| w.k.console.matches(text).count())
}

fn times(what: &str) -> usize {
	world(|w| w.times(what))
}

fn last(what: &str) -> u64 {
	world(|w| w.last(what)).unwrap_or_else(|| panic!("'{what}' did not happen"))
}

/// The ticks something happened at.
fn all(what: &str) -> Vec<u64> {
	world(|w| w.trace.iter().filter(|(_, said)| said == what).map(|(at, _)| *at).collect())
}
