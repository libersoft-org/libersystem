// WHAT `restartctl` IS HANDED, and by whom.
//
// EACH OF ITS FOUR GRANTS IS ASKED OF THE SUPERVISOR FOR THE ONE LAUNCH IT IS FOR, and none is minted from a client this
// manager holds. The tool is the one an operator runs while services are down, so that is when it has to start: the
// devices and the stored settings may be out of reach, and it then says so for that part of what it shows. What the
// supervisor answers itself - the status of every service, and the settings it changes - is not optional.
//
// SO THE SUPERVISOR'S ANSWER IS READ WHOLE and not as `resolve` gives it, which has one word for a service that is down,
// a name that is refused and a supervisor that has gone. Only the first of the three is a reason to start without it.

use super::*;

// The one program these are for.
const COMPONENT: &str = "restartctl";

// What the supervisor answered to one name.
enum Answer {
	Connection(u64),
	Down,
	Refused(&'static str),
}

// What became of one grant.
pub(super) enum Handed {
	// The program has the connection.
	Over,
	// It has the tag and no connection, for this reason.
	Empty(&'static str),
	// It has nothing, and the launch must not go on.
	Refused(&'static str),
}

pub(super) fn applies_to(component: &str) -> bool {
	component == COMPONENT
}

fn ask(broker: u64, name: &[u8]) -> Answer {
	let mut request: Vec<u8> = Vec::with_capacity(2 + name.len());
	request.extend_from_slice(&RESOLVE_OP.to_le_bytes());
	request.extend_from_slice(name);
	if !send_blocking(broker, &request, 0) {
		return Answer::Refused("the supervisor could not be asked");
	}
	let mut buf: [u8; 32] = [0u8; 32];
	let Received::Message { len, handle } = recv_blocking(broker, &mut buf) else {
		return Answer::Refused("the supervisor did not answer");
	};
	match (&buf[..len], handle) {
		(b"OK", handle) if handle != 0 => Answer::Connection(handle),
		(b"DOWN", 0) => Answer::Down,
		(b"DENIED", 0) => Answer::Refused("the supervisor denies it"),
		(_, handle) => {
			if handle != 0 {
				close(handle);
			}
			Answer::Refused("the supervisor's answer could not be read")
		}
	}
}

// ONE GRANT, asked for and handed over. No handle outlives a launch that does not go on.
pub(super) fn hand(manager_side: u64, broker: u64, cap: Capability) -> Handed {
	let (name, without): (&[u8], Option<&'static str>) = match cap {
		Capability::Device => (CAP_DEVICE, Some("DeviceService is down")),
		Capability::Config => (CAP_CONFIG, Some("ConfigService is down")),
		// NEVER THE STATUS CLIENT `lssvc` IS HANDED A COPY OF: two programs reading one connection take each other's
		// answers, and `status` asks more than once.
		Capability::Services => (CAP_SERVICES, None),
		Capability::RestartPolicy => (CAP_RESTART_POLICY, None),
		_ => return Handed::Refused("it is not one of this tool's"),
	};
	let connection: u64 = match ask(broker, name) {
		Answer::Connection(connection) => connection,
		Answer::Down => {
			let Some(reason) = without else { return Handed::Refused("the supervisor has no place for another one") };
			return if hand_over(manager_side, tag_for(cap), 0) { Handed::Empty(reason) } else { Handed::Refused("its tag could not be delivered") };
		}
		Answer::Refused(why) => return Handed::Refused(why),
	};
	if cap == Capability::Config && config_is_read_only(COMPONENT) && config::Client::new(ChannelTransport { chan: connection }).seal().is_none_or(|answer| answer.is_err()) {
		close(connection);
		return Handed::Refused("the connection could not be made read-only");
	}
	let narrowed: i64 = duplicate(connection, GRANT_RIGHTS);
	close(connection);
	if narrowed <= 0 {
		return Handed::Refused("the connection could not be narrowed");
	}
	if hand_over(manager_side, tag_for(cap), narrowed as u64) { Handed::Over } else { Handed::Refused("it could not be delivered") }
}
