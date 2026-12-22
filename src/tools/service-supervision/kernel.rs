//! A KERNEL FOR ONE PROGRAM: what ServiceManager's runtime asks of the machine, answered on the host. Channels with rights,
//! queues and closing peers, processes that take their time to end, Domains, and a clock that moves only when nothing can
//! happen at the tick it stands at.
//!
//! WHAT IT REFUSES IT WRITES DOWN AS WELL. A program that closes a handle twice, or uses one it gave away, gets an error
//! here as it does from the real kernel and usually goes on - and what it did was wrong all the same. `faults` is empty at
//! the end of a scenario or the scenario has failed.

use abi::*;
use std::collections::{BTreeMap, VecDeque};

pub type Pid = usize;
/// The program under test, and the world that started it.
pub const SUPERVISOR: Pid = 0;
pub const OUTSIDE: Pid = 1;

type Id = usize;

/// What a handle leads to and may do, apart from whose it is: how one travels in a message.
#[derive(Clone, Copy)]
pub struct Cap {
	id: Id,
	rights: u32,
}

struct Message {
	bytes: Vec<u8>,
	caps: Vec<Cap>,
}

enum Kind {
	End { peer: Option<Id>, queue: VecDeque<Message>, depth: usize, stalled: bool },
	Process(Pid),
	Thread(Pid),
	Domain { parent: Option<Id>, killed: bool },
	Memory(&'static [u8]),
	Privilege,
}

struct Object {
	kind: Kind,
	references: usize,
}

struct Held {
	cap: Cap,
	owner: Pid,
}

/// One process. The kernel holds it for as long as it runs, whoever else does.
struct Process {
	id: Id,
	name: String,
	domain: Option<Id>,
	bootstrap: Option<Cap>,
	running: bool,
	ended: bool,
	// How long it takes to end once it is killed, `None` for one that never does, and when it will have.
	dies_in: Option<u64>,
	dies_at: Option<u64>,
}

/// A channel message as its receiver sees it.
pub type Received = (Vec<u8>, Vec<u64>);

pub struct Kernel {
	pub now: u64,
	objects: Vec<Object>,
	handles: BTreeMap<u64, Held>,
	next: u64,
	processes: Vec<Process>,
	pub console: String,
	pub faults: Vec<String>,
	/// How many of the next calls of each kind are refused.
	pub no_domains: u32,
	pub no_domain_kills: u32,
	pub no_channels: u32,
	pub no_loads: u32,
	/// And by its number: the next call of each is answered with the error beside it.
	pub refuses: Vec<(u64, i64)>,
	/// How many messages the channels the program makes from now on hold, where it does not say itself.
	pub depth: usize,
	/// What the machine offers, as `sleep_states` reads it, and what `restore_commit` answers.
	pub sleep_states: u64,
	pub restore: i64,
	pub restores_dropped: u32,
	/// Whose syscall the next one is.
	pub running: Pid,
}

impl Kernel {
	pub fn new() -> Kernel {
		let mut kernel = Kernel {
			now: 100,
			objects: Vec::new(),
			handles: BTreeMap::new(),
			// PAST ANYTHING ELSE A NUMBER COULD BE HERE, so a handle is never mistaken for a count that happens to equal it.
			next: 0x1000,
			processes: Vec::new(),
			console: String::new(),
			faults: Vec::new(),
			no_domains: 0,
			no_domain_kills: 0,
			no_channels: 0,
			no_loads: 0,
			refuses: Vec::new(),
			depth: 64,
			sleep_states: 0,
			restore: 0,
			restores_dropped: 0,
			running: SUPERVISOR,
		};
		for name in ["service_manager", "outside"] {
			kernel.process(name, None);
		}
		kernel
	}

	fn object(&mut self, kind: Kind) -> Id {
		self.objects.push(Object { kind, references: 0 });
		self.objects.len() - 1
	}

	fn hold(&mut self, owner: Pid, cap: Cap) -> u64 {
		let handle = self.next;
		self.next += 1;
		self.handles.insert(handle, Held { cap, owner });
		handle
	}

	fn grant(&mut self, owner: Pid, id: Id, rights: u32) -> u64 {
		self.objects[id].references += 1;
		self.hold(owner, Cap { id, rights })
	}

	// `handle` as `owner` holds it, with every right in `needed`.
	fn find(&mut self, owner: Pid, handle: u64, needed: u32, doing: &str) -> Result<Cap, i64> {
		let Some(cap) = self.handles.get(&handle).filter(|held| held.owner == owner).map(|held| held.cap) else {
			let whose = self.handles.get(&handle).map_or("nobody", |held| self.processes[held.owner].name.as_str());
			let fault = format!("tick {}: {} did `{doing}` with handle {handle:#x}, which is {whose}'s", self.now, self.processes[owner].name);
			self.faults.push(fault);
			return Err(ERR_BAD_HANDLE);
		};
		if cap.rights & needed != needed { Err(ERR_ACCESS_DENIED) } else { Ok(cap) }
	}

	// ---- channels --------------------------------------------------------------------

	pub fn channel(&mut self, owner: Pid) -> Option<(u64, u64)> {
		self.channel_with(owner, 0)
	}

	pub fn channel_with(&mut self, owner: Pid, depth: usize) -> Option<(u64, u64)> {
		if owner == SUPERVISOR && self.no_channels > 0 {
			self.no_channels -= 1;
			return None;
		}
		let depth = match depth {
			0 if owner == SUPERVISOR => self.depth,
			0 => 64,
			said => said,
		};
		let one = self.object(Kind::End { peer: None, queue: VecDeque::new(), depth, stalled: false });
		let other = self.object(Kind::End { peer: Some(one), queue: VecDeque::new(), depth, stalled: false });
		if let Kind::End { peer, .. } = &mut self.objects[one].kind {
			*peer = Some(other);
		}
		Some((self.grant(owner, one, RIGHTS_ALL), self.grant(owner, other, RIGHTS_ALL)))
	}

	/// Who holds the other end of the channel `handle` is an end of, and by which handle.
	pub fn other_end(&self, handle: u64) -> Option<(Pid, u64)> {
		let Kind::End { peer: Some(peer), .. } = self.objects[self.handles.get(&handle)?.cap.id].kind else { return None };
		self.handles.iter().find(|(_, held)| held.cap.id == peer).map(|(other, held)| (held.owner, *other))
	}

	/// Whether everything sent TO this end is refused as to a full queue from now on.
	/// Room for `depth` messages either way on the channel `handle` is an end of.
	pub fn deepen(&mut self, owner: Pid, handle: u64, depth: usize) {
		let Ok(Cap { id: one, .. }) = self.find(owner, handle, 0, "deepen") else { return };
		let other = match self.objects[one].kind {
			Kind::End { peer, .. } => peer,
			_ => None,
		};
		for end in [Some(one), other].into_iter().flatten() {
			if let Kind::End { depth: room, .. } = &mut self.objects[end].kind {
				*room = depth;
			}
		}
	}

	pub fn stall(&mut self, owner: Pid, handle: u64, full: bool) {
		let Ok(cap) = self.find(owner, handle, 0, "stall") else { return };
		if let Kind::End { stalled, .. } = &mut self.objects[cap.id].kind {
			*stalled = full;
		}
	}

	pub fn send(&mut self, owner: Pid, handle: u64, bytes: &[u8], handles: &[u64]) -> i64 {
		let end = match self.find(owner, handle, RIGHT_SEND, "send") {
			Ok(cap) => cap.id,
			Err(error) => return error,
		};
		let mut caps = Vec::new();
		for &moved in handles {
			match self.find(owner, moved, RIGHT_TRANSFER, "give away") {
				Ok(cap) => caps.push(cap),
				Err(error) => return error,
			}
		}
		let Kind::End { peer, .. } = &self.objects[end].kind else { return ERR_INVALID };
		let Some(peer) = *peer else { return ERR_PEER_CLOSED };
		let Kind::End { queue, depth, stalled, .. } = &mut self.objects[peer].kind else { return ERR_INVALID };
		if *stalled || queue.len() >= *depth {
			return ERR_WOULD_BLOCK;
		}
		queue.push_back(Message { bytes: bytes.to_vec(), caps });
		// THE REFERENCE TRAVELS WITH THE MESSAGE: the sender's handle is gone and the object is not.
		handles.iter().for_each(|moved| {
			self.handles.remove(moved);
		});
		0
	}

	pub fn receive(&mut self, owner: Pid, handle: u64) -> Result<Received, i64> {
		let end = self.find(owner, handle, RIGHT_RECEIVE, "receive")?.id;
		let Kind::End { peer, queue, .. } = &mut self.objects[end].kind else { return Err(ERR_INVALID) };
		match queue.pop_front() {
			Some(message) => {
				let handles = message.caps.into_iter().map(|cap| self.hold(owner, cap)).collect();
				Ok((message.bytes, handles))
			}
			None if peer.is_some() => Err(ERR_WOULD_BLOCK),
			None => Err(ERR_PEER_CLOSED),
		}
	}

	fn peek(&mut self, owner: Pid, handle: u64) -> i64 {
		let end = match self.find(owner, handle, RIGHT_RECEIVE, "peek") {
			Ok(cap) => cap.id,
			Err(error) => return error,
		};
		match &self.objects[end].kind {
			Kind::End { queue, .. } if !queue.is_empty() => queue[0].bytes.len() as i64,
			Kind::End { peer: Some(_), .. } => ERR_WOULD_BLOCK,
			Kind::End { .. } => ERR_PEER_CLOSED,
			_ => ERR_INVALID,
		}
	}

	pub fn close(&mut self, owner: Pid, handle: u64) {
		if self.find(owner, handle, 0, "close").is_ok()
			&& let Some(held) = self.handles.remove(&handle)
		{
			self.release(held.cap);
		}
	}

	fn release(&mut self, cap: Cap) {
		self.objects[cap.id].references -= 1;
		if self.objects[cap.id].references != 0 {
			return;
		}
		// A PROGRAM THAT WAS LOADED AND NEVER RUN goes with the last handle that could still have run it.
		if let Kind::Process(pid) | Kind::Thread(pid) = self.objects[cap.id].kind
			&& !self.processes[pid].running
			&& self.objects.iter().any(|object| matches!(object.kind, Kind::Thread(of) if of == pid))
			&& !self.objects.iter().any(|object| object.references != 0 && matches!(object.kind, Kind::Process(of) | Kind::Thread(of) if of == pid))
		{
			self.end(pid);
		}
		// AN END NOBODY HOLDS IS GONE, with what was still in its queue; and the other end finds that out.
		if let Kind::End { peer, queue, .. } = &mut self.objects[cap.id].kind {
			let (peer, queue) = (peer.take(), core::mem::take(queue));
			if let Some(peer) = peer
				&& let Kind::End { peer, .. } = &mut self.objects[peer].kind
			{
				*peer = None;
			}
			queue.into_iter().flat_map(|message| message.caps).for_each(|cap| self.release(cap));
		}
	}

	pub fn duplicate(&mut self, owner: Pid, handle: u64, rights: u32) -> i64 {
		match self.find(owner, handle, RIGHT_DUPLICATE, "duplicate") {
			Ok(cap) if cap.rights & rights == rights => self.grant(owner, cap.id, rights) as i64,
			Ok(_) => ERR_ACCESS_DENIED,
			Err(error) => error,
		}
	}

	pub fn ready(&mut self, owner: Pid, handle: u64) -> Result<bool, i64> {
		let id = self.find(owner, handle, RIGHT_WAIT, "wait on")?.id;
		Ok(match &self.objects[id].kind {
			Kind::End { peer, queue, .. } => peer.is_none() || !queue.is_empty(),
			Kind::Process(pid) => self.processes[*pid].ended,
			_ => false,
		})
	}

	// ---- processes -------------------------------------------------------------------

	fn process(&mut self, name: &str, domain: Option<Id>) -> Pid {
		let pid = self.processes.len();
		let id = self.object(Kind::Process(pid));
		self.processes.push(Process { id, name: String::from(name), domain, bootstrap: None, running: false, ended: false, dies_in: Some(0), dies_at: None });
		pid
	}

	/// A program loaded for `owner` into `within`'s Domain and held stopped, with `bootstrap` given to it. The handle of its
	/// process, and which it is.
	pub fn load(&mut self, owner: Pid, name: &str, within: Pid, bootstrap: u64) -> (u64, Pid) {
		let domain = self.processes[within].domain;
		let pid = self.process(name, domain);
		if bootstrap != 0
			&& let Some(held) = self.handles.remove(&bootstrap)
		{
			self.processes[pid].bootstrap = Some(held.cap);
		}
		let id = self.processes[pid].id;
		(self.grant(owner, id, RIGHTS_ALL), pid)
	}

	/// Whether there has been a process of that number.
	pub fn exists(&self, pid: Pid) -> bool {
		pid < self.processes.len()
	}

	/// `handle` is `owner`'s from here on.
	pub fn adopt(&mut self, handle: u64, owner: Pid) {
		self.handles.get_mut(&handle).unwrap().owner = owner;
	}

	pub fn start(&mut self, pid: Pid) {
		self.processes[pid].running = true;
	}

	/// The process's own handle of the channel it was started with, once.
	pub fn bootstrap(&mut self, pid: Pid) -> u64 {
		self.processes[pid].bootstrap.take().map_or(0, |cap| self.hold(pid, cap))
	}

	pub fn koid(&self, pid: Pid) -> u64 {
		self.processes[pid].id as u64 + 1
	}

	pub fn pid_of_koid(&self, koid: u64) -> Option<Pid> {
		self.processes.iter().position(|process| process.id as u64 + 1 == koid)
	}

	pub fn name(&self, pid: Pid) -> &str {
		&self.processes[pid].name
	}

	pub fn has_ended(&self, pid: Pid) -> bool {
		self.processes[pid].ended
	}

	pub fn runs(&self, pid: Pid) -> bool {
		self.processes[pid].running && !self.processes[pid].ended
	}

	/// Whether it has been killed and not ended yet: it does nothing more, and holds what it held.
	pub fn is_dying(&self, pid: Pid) -> bool {
		self.processes[pid].dies_at.is_some()
	}

	pub fn dies_in(&mut self, pid: Pid, ticks: Option<u64>) {
		self.processes[pid].dies_in = ticks;
		if self.processes[pid].dies_at.is_some() {
			self.processes[pid].dies_at = Some(ticks.map_or(u64::MAX, |ticks| self.now + ticks));
		}
	}

	pub fn kill(&mut self, pid: Pid) {
		if self.processes[pid].ended || self.processes[pid].dies_at.is_some() {
			return;
		}
		match self.processes[pid].dies_in {
			Some(0) => self.end(pid),
			ticks => self.processes[pid].dies_at = Some(ticks.map_or(u64::MAX, |ticks| self.now + ticks)),
		}
	}

	/// It is gone, and everything it held with it.
	pub fn end(&mut self, pid: Pid) {
		if core::mem::replace(&mut self.processes[pid].ended, true) {
			return;
		}
		if let Some(cap) = self.processes[pid].bootstrap.take() {
			self.release(cap);
		}
		let held: Vec<u64> = self.handles.iter().filter(|(_, held)| held.owner == pid).map(|(handle, _)| *handle).collect();
		for handle in held {
			// CLOSING ONE MAY HAVE TAKEN ANOTHER WITH IT: it was in the queue of an end that went.
			if let Some(held) = self.handles.remove(&handle) {
				self.release(held.cap);
			}
		}
	}

	pub fn end_what_is_due(&mut self) {
		for pid in 0..self.processes.len() {
			if self.processes[pid].dies_at.is_some_and(|at| at <= self.now) {
				self.end(pid);
			}
		}
	}

	pub fn next_end(&self) -> Option<u64> {
		self.processes.iter().filter(|process| !process.ended).filter_map(|process| process.dies_at).filter(|&at| at != u64::MAX).min()
	}

	/// How many handles `pid` holds.
	pub fn held_by(&self, pid: Pid) -> usize {
		self.handles.values().filter(|held| held.owner == pid).count()
	}

	/// Whether `owner` still holds `handle`.
	pub fn holds(&self, owner: Pid, handle: u64) -> bool {
		self.handles.get(&handle).is_some_and(|held| held.owner == owner)
	}

	pub fn rights(&self, handle: u64) -> u32 {
		self.handles.get(&handle).map_or(0, |held| held.cap.rights)
	}

	// ---- the rest --------------------------------------------------------------------

	pub fn privilege(&mut self, owner: Pid) -> u64 {
		let id = self.object(Kind::Privilege);
		self.grant(owner, id, RIGHTS_ALL)
	}

	pub fn memory(&mut self, owner: Pid, bytes: Vec<u8>) -> u64 {
		let id = self.object(Kind::Memory(Vec::leak(bytes)));
		self.grant(owner, id, RIGHTS_ALL)
	}

	/// How many Domains somebody still holds.
	pub fn domains(&self) -> usize {
		self.objects.iter().filter(|object| object.references != 0 && matches!(object.kind, Kind::Domain { .. })).count()
	}

	fn is_within(&self, mut domain: Option<Id>, outer: Id) -> bool {
		while let Some(at) = domain {
			if at == outer {
				return true;
			}
			domain = match self.objects[at].kind {
				Kind::Domain { parent, .. } => parent,
				_ => None,
			};
		}
		false
	}

	fn domain_create(&mut self) -> i64 {
		if self.no_domains > 0 {
			self.no_domains -= 1;
			return ERR_RESOURCE_EXHAUSTED;
		}
		let id = self.object(Kind::Domain { parent: None, killed: false });
		self.grant(self.running, id, RIGHTS_ALL) as i64
	}

	fn domain_kill(&mut self, handle: u64) -> i64 {
		let outer = match self.find(self.running, handle, 0, "kill the Domain of") {
			Ok(cap) => cap.id,
			Err(error) => return error,
		};
		if self.no_domain_kills > 0 {
			self.no_domain_kills -= 1;
			return ERR_WOULD_BLOCK;
		}
		if let Kind::Domain { killed, .. } = &mut self.objects[outer].kind {
			*killed = true;
		}
		for pid in 0..self.processes.len() {
			if self.is_within(self.processes[pid].domain, outer) {
				self.kill(pid);
			}
		}
		0
	}

	// THE TWO HALVES OF A LAUNCH. What was loaded is named by its bytes: a package's program is its own name here.
	fn process_create(&mut self, handle: u64) -> i64 {
		let domain = if handle == 0 {
			None
		} else {
			let id = match self.find(self.running, handle, 0, "launch into") {
				Ok(cap) => cap.id,
				Err(error) => return error,
			};
			if matches!(self.objects[id].kind, Kind::Domain { killed: true, .. }) {
				self.faults.push(format!("tick {}: a program was launched into a Domain that was killed", self.now));
				return ERR_INVALID;
			}
			Some(id)
		};
		let pid = self.process("", domain);
		let id = self.processes[pid].id;
		self.grant(self.running, id, RIGHTS_ALL) as i64
	}

	fn pid_of(&mut self, handle: u64, doing: &str) -> Result<Pid, i64> {
		let id = self.find(self.running, handle, 0, doing)?.id;
		match self.objects[id].kind {
			Kind::Process(pid) | Kind::Thread(pid) => Ok(pid),
			_ => Err(ERR_INVALID),
		}
	}

	/// One syscall of the program under test. `None` for the two that wait, which are the world's.
	///
	/// # Safety
	/// The pointers among the arguments are the caller's own, as the runtime's wrappers pass them.
	pub unsafe fn syscall(&mut self, number: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> Option<u64> {
		let me = self.running;
		if let Some(at) = self.refuses.iter().position(|(refused, _)| *refused == number) {
			return Some(self.refuses.remove(at).1 as u64);
		}
		let bytes = |at: u64, length: u64| -> &'static [u8] { if length == 0 { &[] } else { unsafe { core::slice::from_raw_parts(at as *const u8, length as usize) } } };
		let result: i64 = match number {
			SYS_CLOCK_GET => self.now as i64,
			SYS_CLOCK_RTC => (1_800_000_000 + self.now / 100) as i64,
			SYS_CLOCK_BOOT_NS | SYS_CLOCK_MONO_NS => (self.now * 10_000_000) as i64,
			SYS_SLEEP_STATES => self.sleep_states as i64,
			SYS_DEBUG_WRITE => {
				self.console.push_str(&String::from_utf8_lossy(bytes(a0, a1)));
				a1 as i64
			}
			SYS_CHANNEL_CREATE => match self.channel_with(me, a2 as usize) {
				Some((one, other)) => {
					unsafe {
						*(a0 as *mut u64) = one;
						*(a1 as *mut u64) = other;
					}
					0
				}
				None => ERR_NO_MEMORY,
			},
			SYS_CHANNEL_SEND => self.send(me, a0, bytes(a1, a2), if a3 == 0 { &[] } else { core::slice::from_ref(&a3) }),
			SYS_CHANNEL_SEND_CAPS => {
				let packed = unsafe { core::slice::from_raw_parts(a3 as *const u64, MAX_MESSAGE_CAPS + 1) };
				self.send(me, a0, bytes(a1, a2), &packed[1..=packed[0] as usize])
			}
			SYS_CHANNEL_PEEK => self.peek(me, a0),
			SYS_CHANNEL_RECV | SYS_CHANNEL_RECV_CAPS => {
				let length = self.peek(me, a0);
				// A MESSAGE THE BUFFER DOES NOT HOLD STAYS WHERE IT IS.
				if length > a2 as i64 {
					self.faults.push(format!("tick {}: a message of {length} bytes was received into {a2}", self.now));
					return Some(ERR_INVALID as u64);
				}
				match self.receive(me, a0) {
					Ok((message, handles)) => {
						unsafe {
							core::ptr::copy_nonoverlapping(message.as_ptr(), a1 as *mut u8, message.len());
							if number == SYS_CHANNEL_RECV {
								*(a3 as *mut u64) = handles.first().copied().unwrap_or(0);
								handles.iter().skip(1).for_each(|&extra| self.close(me, extra));
							} else {
								*(a3 as *mut u64) = handles.len() as u64;
								core::ptr::copy_nonoverlapping(handles.as_ptr(), (a3 as *mut u64).add(1), handles.len());
							}
						}
						message.len() as i64
					}
					Err(error) => error,
				}
			}
			SYS_HANDLE_CLOSE => {
				self.close(me, a0);
				0
			}
			SYS_HANDLE_DUPLICATE => self.duplicate(me, a0, a1 as u32),
			SYS_OBJECT_INFO_GET => match self.find(me, a0, 0, "ask about") {
				Ok(cap) => {
					let object_type = match self.objects[cap.id].kind {
						Kind::End { .. } => OBJECT_TYPE_CHANNEL,
						Kind::Process(_) => OBJECT_TYPE_PROCESS,
						Kind::Thread(_) => OBJECT_TYPE_THREAD,
						Kind::Domain { .. } => OBJECT_TYPE_DOMAIN,
						Kind::Memory(_) => OBJECT_TYPE_MEMORY_OBJECT,
						Kind::Privilege => OBJECT_TYPE_PRIVILEGE,
					};
					unsafe { *(a1 as *mut ObjectInfo) = ObjectInfo { koid: cap.id as u64 + 1, object_type, rights: cap.rights, generation: 0, size: 0 } };
					1
				}
				Err(error) => error,
			},
			SYS_OBJECT_PROPERTY_SET => 0,
			// NO IMAGE HERE HAS CONSTRUCTORS OR DESTRUCTORS to run.
			SYS_PROCESS_LIFECYCLE => ERR_INVALID,
			SYS_MEMORY_MAP => match self.find(me, a0, RIGHT_MAP, "map") {
				Ok(cap) => match self.objects[cap.id].kind {
					Kind::Memory(bytes) => bytes.as_ptr() as i64,
					_ => ERR_INVALID,
				},
				Err(error) => error,
			},
			SYS_MEMORY_UNMAP => 0,
			SYS_DOMAIN_CREATE => self.domain_create(),
			SYS_DOMAIN_KILL => self.domain_kill(a0),
			SYS_PROCESS_CREATE => self.process_create(a0),
			SYS_PROCESS_LOAD => {
				if self.no_loads > 0 {
					self.no_loads -= 1;
					return Some(ERR_NO_MEMORY as u64);
				}
				match self.pid_of(a0, "load") {
					Ok(pid) => {
						self.processes[pid].name = String::from_utf8_lossy(bytes(a1, a2)).into_owned();
						0
					}
					Err(error) => error,
				}
			}
			SYS_THREAD_CREATE => match (self.pid_of(a0, "prepare"), self.find(me, a3, RIGHT_TRANSFER, "give away")) {
				(Ok(pid), Ok(_)) => {
					self.processes[pid].bootstrap = self.handles.remove(&a3).map(|held| held.cap);
					let id = self.object(Kind::Thread(pid));
					self.grant(me, id, RIGHTS_ALL) as i64
				}
				(Err(error), _) | (_, Err(error)) => error,
			},
			SYS_PROCESS_LOAD_MODULE => self.pid_of(a0, "load a library into").map_or_else(|error| error, |_| 0),
			SYS_PROCESS_STATS_GET => match self.pid_of(a0, "ask about") {
				Ok(pid) => {
					let process = &self.processes[pid];
					let state = if process.running && !process.ended { PROC_STATE_RUNNING } else { PROC_STATE_STOPPED };
					unsafe { *(a1 as *mut ProcessStats) = ProcessStats { messages_sent: 0, messages_received: 0, handle_count: 0, memory_bytes: 0, state, completion: 0, completion_valid: u64::from(process.ended) } };
					1
				}
				Err(error) => error,
			},
			SYS_THREAD_START => match self.pid_of(a0, "start") {
				Ok(pid) => {
					self.start(pid);
					0
				}
				Err(error) => error,
			},
			SYS_PROCESS_SIGNAL => match self.pid_of(a0, "signal") {
				Ok(pid) if a1 == SIG_KILL => {
					self.kill(pid);
					0
				}
				Ok(_) => ERR_INVALID,
				Err(error) => error,
			},
			SYS_RESTORE_COMMIT => {
				self.restores_dropped += u32::from(a1 == 1);
				self.restore
			}
			SYS_USER_EXIT => panic!("ServiceManager ended at tick {}\n{}", self.now, self.console),
			SYS_WAIT | SYS_WAIT_ANY => return None,
			_ => panic!("syscall {number} is not one this kernel has"),
		};
		Some(result as u64)
	}
}
