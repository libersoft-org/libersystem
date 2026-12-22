// THE GATES' FAULTS, in a development build alone: what a healthy machine does not do by itself, done on purpose and on
// time, so that a gate sees what this program makes of it. Nothing here decides what comes of a fault - every one of them
// is something the kernel, a service or the loader could have done, and is found out and answered by the code that would.
//
// THE FAULTS ARE WORDS, from two places: those the harness named for the boot, which are here before the first service is
// started, and those `stop '!drill ...'` brings later. A word is one of
//
//   fail=NAME:COUNT:HOW   the next COUNT starts of NAME go the way HOW says - see `How`
//   stall=NAME            its instance is stopped where it is (SIG_STOP), and says nothing until
//   resume=NAME           it is let go on
//   crash=NAME            it is killed
//   stop=NAME start=NAME reboot poweroff
//                         what an operator's verbs do, with nobody to answer
//   linger=NAME:TICKS     the end of its next instance to go is not seen for so long
//   ask=NAME              it is asked for a connection, and whether it answered is written down
//   unread                the services' status is asked for on a launch's door by somebody who goes without reading it
//   handles=NAME          how many handles it holds is written down
//   trace                 every event below is written down with its tick, from now on
//   alive                 this program is asked `alive` over and over, as the hardware watchdog's service asks it
//   alive?                how many of those it has answered, and how late the latest was, is written down
//
// AND EACH MAY SAY WHEN, in front of a slash: `@TICKS/` from now on, `EVENT/` at the next event of that name, `EVENT@TICKS/`
// that long after it. An event is a name and what happened to it, as `mark` is told: `log_service.ready`.

use super::*;

// How long an answer nobody reads is left where it is.
const UNREAD_TICKS: u64 = 50;
// How often `alive` is asked.
const ALIVE_TICKS: u64 = 25;
// Too little memory for any program's image, and for nothing else's sake.
const CRAMPED_BYTES: u64 = 16 * 1024;
const NO_SUCH_PROGRAM: &str = "no_such_program";

// The way a start goes wrong.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum How {
	// Its program is not where it is looked for.
	Missing,
	// There is no memory to load it in.
	Refused,
	// Its own endpoint reaches it without the right to read what its clients send.
	Rights,
	// It ends when half of what it is owed has been sent to it, and when all of it has; or it stops there and says nothing.
	Half,
	Killed,
	Silent,
	// Of what it says after its report this program hears so many messages, and then nothing: it stops there, or ends.
	Stalls(usize),
	Dies(usize),
	// It stops before the last of them.
	Last,
	// It is let run, and the word that it was is lost.
	Unheard,
}

impl How {
	fn named(word: &str) -> Option<How> {
		let (how, count) = word.split_once(':').unwrap_or((word, "0"));
		let count: usize = count.parse().ok()?;
		Some(match how {
			"missing" => How::Missing,
			"refused" => How::Refused,
			"rights" => How::Rights,
			"half" => How::Half,
			"killed" => How::Killed,
			"silent" => How::Silent,
			"stalls" => How::Stalls(count),
			"dies" => How::Dies(count),
			"last" => How::Last,
			"unheard" => How::Unheard,
			_ => return None,
		})
	}

	// The program ProcessService is asked for in place of `program`, and the memory it may have.
	pub(super) fn launch_of(how: Option<How>, program: &str, given: Option<proto::system::ResourceLimits>) -> (&str, Option<proto::system::ResourceLimits>) {
		match how {
			Some(How::Missing) => (NO_SUCH_PROGRAM, None),
			Some(How::Refused) => (program, Some(proto::system::ResourceLimits { memory: CRAMPED_BYTES, handles: 64, threads: 2, ipc_queue: 64 * 1024, stack: 64 * 1024, dma: 0 })),
			_ => (program, given),
		}
	}

	// The artifact looked for in the init package in place of `artifact`.
	pub(super) fn artifact_of(how: Option<How>, artifact: Vec<u8>) -> Vec<u8> {
		if how == Some(How::Missing) { NO_SUCH_PROGRAM.as_bytes().to_vec() } else { artifact }
	}

	// The Domain a pinned program is loaded into in place of `domain`.
	pub(super) fn domain_of(how: Option<How>, domain: u64) -> u64 {
		if how != Some(How::Refused) {
			return domain;
		}
		let cramped = domain_create(CRAMPED_BYTES, u64::MAX, u64::MAX);
		if cramped > 0 { cramped as u64 } else { domain }
	}
}

struct Fault {
	service: usize,
	left: u32,
	how: How,
}

// The question asked over and over, on a door of its own.
struct Alive {
	near: u64,
	due: u64,
	asked: bool,
	answers: u32,
	worst: u64,
}

pub(crate) struct Faults {
	armed: Vec<Fault>,
	due: Vec<(u64, String)>,
	awaited: Vec<(String, u64, String)>,
	lingering: Vec<(usize, u64)>,
	// The connection a word asked for, and who was asked.
	asked: Option<(Ticket, usize)>,
	// The far end of a launch's door nobody will read, until it is closed.
	unread: u64,
	trace: bool,
	alive: Option<Alive>,
	step: &'static str,
}

impl Faults {
	pub(crate) const fn new() -> Faults {
		Faults { armed: Vec::new(), due: Vec::new(), awaited: Vec::new(), lingering: Vec::new(), asked: None, unread: 0, trace: false, alive: None, step: "" }
	}

	// How the start that begins now goes.
	pub(super) fn next(&mut self, service: usize) -> Option<How> {
		let fault = self.armed.iter_mut().find(|fault| fault.service == service && fault.left > 0)?;
		fault.left -= 1;
		Some(fault.how)
	}

	// Until when the end of the instance of `service` that goes now is not seen, or 0.
	pub(crate) fn lingers(&mut self, service: usize, now: u64) -> u64 {
		match self.lingering.iter().position(|(lingering, _)| *lingering == service) {
			Some(at) => now.saturating_add(self.lingering.remove(at).1),
			None => 0,
		}
	}

	pub(crate) fn owns(&self, ticket: Ticket) -> bool {
		self.asked.is_some_and(|(asked, _)| asked == ticket)
	}

	pub(crate) fn wake_at(&self) -> u64 {
		let alive = self.alive.as_ref().filter(|alive| !alive.asked).map_or(0, |alive| alive.due);
		self.due.iter().fold(alive, |wake, (due, _)| sooner(wake, *due))
	}

	pub(crate) fn watched(&self) -> u64 {
		self.alive.as_ref().map_or(0, |alive| alive.near)
	}
}

// How often a line is offered again to a console that took none of it.
const OFFERS: usize = 1_000;

// ON THE MACHINE'S OWN CONSOLE, whole: a gate counts these lines, and one the console had no room for is offered again.
fn write_down(line: &str) {
	let line = alloc::format!("drill: {} {line}\n", clock());
	let mut left = line.as_bytes();
	for _ in 0..OFFERS {
		left = &left[debug_write(left).min(left.len())..];
		if left.is_empty() {
			return;
		}
		yield_now();
	}
}

fn row_of(name: &str) -> Option<usize> {
	if name.as_bytes() == PROBE_NAME { Some(PROBE) } else { index_of(name.as_bytes()) }
}

impl Supervisor {
	// THE WORDS THE HARNESS NAMED FOR THIS BOOT.
	pub(crate) fn read_boot_drill(&mut self) {
		let mut words = [0u8; 1024];
		let length = boot_drill(&mut words);
		if let Ok(words) = core::str::from_utf8(&words[..length]) {
			self.add_drill(words);
		}
	}

	pub(crate) fn add_drill(&mut self, words: &str) {
		for word in words.split_whitespace() {
			let (when, word) = word.split_once('/').unwrap_or(("", word));
			let (event, after) = when.split_once('@').unwrap_or((when, "0"));
			let after: u64 = after.parse().unwrap_or(0);
			if !event.is_empty() {
				self.faults.awaited.push((String::from(event), after, String::from(word)));
			} else if after != 0 {
				self.faults.due.push((clock().saturating_add(after), String::from(word)));
			} else {
				self.carry_out(word);
			}
		}
	}

	// SOMETHING HAPPENED to `source`: written down where that was asked for, and whatever waited for it is due. A signal that
	// was to be sent at the event itself is sent here: a pass later its target could have done what it is to be kept from.
	pub(crate) fn mark(&mut self, source: &[u8], event: &str) {
		let source = roles::text(source);
		if self.faults.trace {
			write_down(&alloc::format!("{source} {event}"));
		}
		let named = alloc::format!("{source}.{}", event.split(' ').next().unwrap_or(""));
		let mut now: Vec<String> = Vec::new();
		let (awaited, due) = (&mut self.faults.awaited, &mut self.faults.due);
		awaited.retain(|(event, after, word)| {
			if *event != named {
				return true;
			}
			if *after == 0 && ["stall=", "resume=", "crash="].iter().any(|verb| word.starts_with(verb)) {
				now.push(word.clone());
			} else {
				due.push((clock().saturating_add(*after), word.clone()));
			}
			false
		});
		for word in now {
			self.carry_out(&word);
		}
	}

	fn carry_out(&mut self, word: &str) {
		let (verb, name) = word.split_once('=').unwrap_or((word, ""));
		if self.faults.trace {
			write_down(&alloc::format!("fault {word}"));
		}
		let row = row_of(name);
		// THE RUNNING INSTANCE'S TASK, or that of the start under way.
		let task = row.map_or(0, |idx| {
			let row = &self.set.rows[idx];
			if row.task != 0 { row.task } else { row.attempt.as_ref().map_or(0, |attempt| attempt.task) }
		});
		let sent = |signals: u64| task != 0 && signal(task, signals) >= 0;
		let done = match verb {
			"trace" => {
				self.faults.trace = true;
				true
			}
			"alive" => match channel() {
				Some((near, far)) if self.faults.alive.is_none() => {
					self.doors.push((Door::Liveness, far));
					self.faults.alive = Some(Alive { near, due: clock(), asked: false, answers: 0, worst: 0 });
					true
				}
				_ => false,
			},
			"alive?" => match self.faults.alive.as_mut() {
				Some(alive) => {
					write_down(&alloc::format!("alive {} answers, the latest {} tick(s) late", alive.answers, alive.worst));
					(alive.answers, alive.worst) = (0, 0);
					true
				}
				None => false,
			},
			"fail" => {
				let mut parts = name.splitn(3, ':');
				let parts = (parts.next().and_then(row_of), parts.next().and_then(|count| count.parse().ok()), parts.next().and_then(How::named));
				if let (Some(service), Some(left), Some(how)) = parts {
					self.faults.armed.push(Fault { service, left, how });
					true
				} else {
					false
				}
			}
			"stall" => sent(SIG_STOP),
			"resume" => sent(SIG_CONT),
			"crash" => sent(SIG_KILL),
			"linger" => {
				let parts = name.split_once(':').and_then(|(name, ticks)| Some((row_of(name)?, ticks.parse().ok()?)));
				self.faults.lingering.extend(parts);
				parts.is_some()
			}
			"ask" => match row.map(|idx| (idx, self.kept.end_of(name.as_bytes(), CAP_SERVE))) {
				Some((idx, root)) if root != 0 && self.faults.asked.is_none() => {
					let (bytes, handles) = io::connect_request();
					self.faults.asked = Some((self.lines.ask(root, bytes, handles, clock().saturating_add(doors::STATUS_TICKS)), idx));
					true
				}
				_ => false,
			},
			"unread" => match self.open_door(Door::Launch).filter(|_| self.faults.unread == 0) {
				Some(far) => {
					let (bytes, _) = io::request_of(|script| supervisor::Client::new(script).status());
					self.faults.unread = far;
					self.faults.due.push((clock().saturating_add(UNREAD_TICKS), String::from("gone-unread")));
					try_send(far, &bytes, 0)
				}
				None => false,
			},
			"gone-unread" => {
				let far = core::mem::take(&mut self.faults.unread);
				let waiting = channel_peek(far) > 0;
				close(far);
				write_down(if waiting { "door left with its answer unread" } else { "door left with no answer" });
				true
			}
			"handles" => match process_stats(task) {
				Some(stats) => {
					write_down(&alloc::format!("{name} holds {} handles", stats.handle_count));
					true
				}
				None => false,
			},
			"stop" => {
				self.serve_admin(0, name.as_bytes());
				row.is_some()
			}
			"start" => {
				if let Some(idx) = row {
					self.operator_start(idx, 0);
				}
				row.is_some()
			}
			"reboot" | "poweroff" => {
				self.ask_power(if verb == "reboot" { POWER_REBOOT } else { POWER_OFF }, false, String::from("a drill"));
				true
			}
			_ => false,
		};
		if !done {
			write_down(&alloc::format!("fault {word} was not carried out"));
		}
	}

	// The answer to the connection a word asked for.
	pub(crate) fn fault_answered(&mut self, ended: Ended) {
		let Some((_, idx)) = self.faults.asked.take() else { return };
		let connection = match ended {
			Ended::Answered { handles, .. } => io::connection_in(handles),
			Ended::Unsent | Ended::Unanswered => None,
		};
		write_down(&alloc::format!("{} {}", roles::text(name_of(idx)), if connection.is_some() { "answers" } else { "does not answer" }));
		io::close_all(&[connection.unwrap_or(0)]);
	}

	// WHAT IS DUE, and the question. Whether anything of it moved.
	pub(crate) fn drive_faults(&mut self, now: u64) -> bool {
		let mut moved = false;
		while let Some(at) = self.faults.due.iter().position(|(due, _)| now >= *due) {
			let (_, word) = self.faults.due.remove(at);
			self.carry_out(&word);
			moved = true;
		}
		let step = self.sleeper.step_name();
		if step != self.faults.step {
			self.faults.step = step;
			if !step.is_empty() {
				self.mark(b"sleep", step);
			}
		}
		// NO `alive` IS ANSWERED WHILE A SLEEP'S TRANSACTION RUNS, so none is due then.
		let sleeping = self.sleeper.running();
		let Some(alive) = self.faults.alive.as_mut() else { return moved };
		if sleeping {
			alive.due = now;
		}
		if alive.asked {
			if let Taken::Message { handles, .. } = take(alive.near) {
				io::close_all(&handles);
				alive.asked = false;
				alive.answers += 1;
				alive.worst = alive.worst.max(now.saturating_sub(alive.due));
				alive.due = now.saturating_add(ALIVE_TICKS);
				moved = true;
			}
		} else if now >= alive.due && !sleeping {
			let (bytes, _) = io::request_of(|script| proto::system::supervisor_liveness::Client::new(script).alive(&0));
			alive.asked = try_send(alive.near, &bytes, 0);
			moved = true;
		}
		moved
	}

	// WHAT THE FAULT OF THIS START DOES IN PLACE OF ITS NEXT STEP, or None where the step is taken as it comes.
	pub(super) fn fault_step(&mut self, idx: usize) -> Option<Result<bool, (StartFailure, Reason)>> {
		let owed = roles_of(idx).len();
		let attempt = self.set.rows[idx].attempt.as_mut()?;
		let how = attempt.fault?;
		if attempt.gone {
			return None;
		}
		// STOPPED BEFORE THE FIRST ROLE IS SENT, so it has said nothing when it is ended: what it would have reported is not
		// raced for.
		if attempt.step == Step::Roles && !attempt.struck && matches!(how, How::Half | How::Killed | How::Silent) {
			attempt.struck = true;
			signal(attempt.task, SIG_STOP);
		}
		match how {
			How::Rights if attempt.step == Step::Roles => {
				// ANOTHER ENDPOINT IN ITS PLACE, because its own has had the right to be copied taken from it by now.
				if let Some(message) = attempt.messages.front_mut().filter(|message| message.bytes == CAP_SERVE && message.handle != 0 && !attempt.struck)
					&& let Some((near, far)) = channel()
				{
					attempt.struck = true;
					io::close_all(&[near, message.handle]);
					message.handle = io::narrowed(far, RIGHT_SEND | RIGHT_TRANSFER).unwrap_or(0);
				}
				None
			}
			// WHAT IT SAYS ALL THE SAME IS NOT HEARD: a program with no role to wait for has spoken before it could be stopped.
			How::Silent if attempt.step == Step::Report => {
				if !core::mem::replace(&mut attempt.struck, true) {
					signal(attempt.task, SIG_STOP);
				}
				while let Taken::Message { handles, .. } = take(attempt.near) {
					io::close_all(&handles);
				}
				Some(Ok(false))
			}
			How::Half if attempt.step == Step::Roles && attempt.slot * 2 > owed && attempt.messages.is_empty() && attempt.ticket.is_none() => {
				signal(attempt.task, SIG_KILL);
				Some(Ok(false))
			}
			How::Killed | How::Half if attempt.step == Step::Report => {
				signal(attempt.task, SIG_KILL);
				Some(Ok(false))
			}
			How::Stalls(heard) if attempt.step == Step::FollowUps && attempt.followed == heard => Some(attempt.hold()),
			How::Last if attempt.step == Step::FollowUps && attempt.owed == Some(1) => Some(attempt.hold()),
			How::Dies(heard) if attempt.step == Step::FollowUps && attempt.followed == heard => {
				signal(attempt.task, SIG_KILL);
				for (_, handles) in attempt.inbox.drain(..) {
					io::close_all(&handles);
				}
				attempt.gone = true;
				Some(Ok(true))
			}
			_ => None,
		}
	}
}

impl Attempt {
	fn hold(&mut self) -> Result<bool, (StartFailure, Reason)> {
		if !core::mem::replace(&mut self.struck, true) {
			signal(self.task, SIG_STOP);
		}
		Ok(false)
	}
}
