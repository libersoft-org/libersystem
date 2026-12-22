use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use super::super::handle::Capability;
use super::super::rights::Rights;
use super::{Channel, ChannelError, Message};
use crate::sync::SpinLock;
use crate::{arch, sched, syscall};

crate::tagged_test!(channel_message_and_capability_transfer, [Channel, Ipc], id = "kernel.object.channel.channel_message_and_capability_transfer", covers = ["kernel"]);
fn channel_message_and_capability_transfer() {
	static OK: AtomicBool = AtomicBool::new(false);
	static MARKER: AtomicU64 = AtomicU64::new(0);
	extern "C" fn sender(channel: u64) {
		unsafe {
			let memory = arch::syscall::invoke(syscall::SYS_MEMORY_OBJECT_CREATE, 4096, 0, 0, 0);
			let mapped = arch::syscall::invoke(syscall::SYS_MEMORY_MAP, memory, 0, 0, 0);
			(mapped as *mut u64).write_volatile(0x5151_5151);
			arch::syscall::invoke(syscall::SYS_MEMORY_UNMAP, memory, 0, 0, 0);
			let payload = *b"hi";
			let sent = arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, channel, payload.as_ptr() as u64, payload.len() as u64, memory);
			assert!(!syscall::sys_is_err(sent));
			assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, memory, 0, 0, 0) as i64, syscall::ERR_BAD_HANDLE);
		}
	}
	extern "C" fn receiver(channel: u64) {
		unsafe {
			let mut buf = [0u8; 8];
			let mut transferred = 0u64;
			let length = loop {
				let length = arch::syscall::invoke(syscall::SYS_CHANNEL_RECV, channel, buf.as_mut_ptr() as u64, buf.len() as u64, &mut transferred as *mut u64 as u64);
				if !syscall::sys_is_err(length) {
					break length;
				}
				assert_eq!(length as i64, syscall::ERR_WOULD_BLOCK);
				sched::yield_now();
			};
			assert_eq!(&buf[..length as usize], b"hi");
			assert_ne!(transferred, 0);
			let mapped = arch::syscall::invoke(syscall::SYS_MEMORY_MAP, transferred, 0, 0, 0);
			MARKER.store((mapped as *const u64).read_volatile(), Ordering::SeqCst);
			arch::syscall::invoke(syscall::SYS_MEMORY_UNMAP, transferred, 0, 0, 0);
			arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, transferred, 0, 0, 0);
			OK.store(true, Ordering::SeqCst);
		}
	}
	let (sender_end, receiver_end) = Channel::create();
	sched::spawn_with_object(sender, sender_end, Rights::ALL);
	sched::spawn_with_object(receiver, receiver_end, Rights::ALL);
	sched::run_until_idle();
	assert!(OK.load(Ordering::SeqCst));
	assert_eq!(MARKER.load(Ordering::SeqCst), 0x5151_5151);
}

crate::tagged_test!(a_sender_on_a_full_channel_blocks_and_wakes_on_drain, [Channel, Ipc], id = "kernel.object.channel.a_sender_on_a_full_channel_blocks_and_wakes_on_drain", covers = ["kernel"]);
fn a_sender_on_a_full_channel_blocks_and_wakes_on_drain() {
	static SENDER_REFUSED: AtomicBool = AtomicBool::new(false);
	static SENDER_DONE: AtomicBool = AtomicBool::new(false);
	static RECEIVED: AtomicU64 = AtomicU64::new(0);
	extern "C" fn sender(channel: u64) {
		unsafe {
			for message in [b"m1", b"m2", b"m3"] {
				loop {
					let sent = arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, channel, message.as_ptr() as u64, message.len() as u64, 0);
					if sent as i64 == syscall::ERR_WOULD_BLOCK {
						SENDER_REFUSED.store(true, Ordering::SeqCst);
						let ready = arch::syscall::invoke(syscall::SYS_WAIT, channel, 0, abi::WAIT_WRITABLE, 0);
						assert_eq!(ready as i64, 0, "the writable wait returns ready");
						continue;
					}
					assert!(!syscall::sys_is_err(sent));
					break;
				}
			}
			SENDER_DONE.store(true, Ordering::SeqCst);
		}
	}
	extern "C" fn receiver(channel: u64) {
		unsafe {
			let mut buf = [0u8; 8];
			let mut transferred = 0u64;
			while RECEIVED.load(Ordering::SeqCst) < 3 {
				let length = arch::syscall::invoke(syscall::SYS_CHANNEL_RECV, channel, buf.as_mut_ptr() as u64, buf.len() as u64, &mut transferred as *mut u64 as u64);
				if length as i64 == syscall::ERR_WOULD_BLOCK {
					arch::syscall::invoke(syscall::SYS_WAIT, channel, 0, 0, 0);
					continue;
				}
				assert!(!syscall::sys_is_err(length), "recv failed");
				RECEIVED.fetch_add(1, Ordering::SeqCst);
			}
		}
	}
	let (sender_end, receiver_end) = Channel::try_create_with_depth(2).expect("a channel pair");
	sched::spawn_with_object(sender, sender_end, Rights::ALL);
	sched::run_until_idle();
	assert!(SENDER_REFUSED.load(Ordering::SeqCst), "the depth-2 queue refused the third send");
	sched::spawn_with_object(receiver, receiver_end, Rights::ALL);
	sched::run_until_idle();
	assert!(SENDER_DONE.load(Ordering::SeqCst), "the drain woke the blocked sender");
	assert_eq!(RECEIVED.load(Ordering::SeqCst), 3, "every message was delivered");
}

crate::tagged_test!(channel_endpoint_semantics, [Channel, Ipc], id = "kernel.object.channel.channel_endpoint_semantics", covers = ["kernel"]);
fn channel_endpoint_semantics() {
	let (sender, receiver) = Channel::create();
	assert!(matches!(receiver.recv(), Err(ChannelError::Empty)));
	sender.send(Message::new(alloc::vec![1, 2, 3], alloc::vec::Vec::new())).unwrap();
	let message = receiver.recv().unwrap();
	assert_eq!(message.bytes, alloc::vec![1, 2, 3]);
	drop(sender);
	assert!(receiver.is_peer_closed());
	assert!(matches!(receiver.recv(), Err(ChannelError::PeerClosed)));
}

crate::tagged_test!(channel_peek_reports_the_pending_length, [Channel, Ipc], id = "kernel.object.channel.channel_peek_reports_the_pending_length", covers = ["kernel"]);
fn channel_peek_reports_the_pending_length() {
	let (sender, receiver) = Channel::create();
	assert!(matches!(receiver.peek_len(), Err(ChannelError::Empty)));
	let big: alloc::vec::Vec<u8> = (0..20_000u32).map(|value| value as u8).collect();
	sender.send(Message::new(big.clone(), alloc::vec::Vec::new())).unwrap();
	sender.send(Message::new(alloc::vec![7u8; 3], alloc::vec::Vec::new())).unwrap();
	assert_eq!(receiver.peek_len().unwrap(), 20_000);
	assert_eq!(receiver.peek_len().unwrap(), 20_000, "peek does not dequeue");
	let first = receiver.recv().unwrap();
	assert_eq!(first.bytes, big, "the exactly-sized recv loses nothing");
	assert_eq!(receiver.peek_len().unwrap(), 3, "the next message's length follows");
	let _ = receiver.recv().unwrap();
	assert!(matches!(receiver.peek_len(), Err(ChannelError::Empty)));
	drop(sender);
	assert!(matches!(receiver.peek_len(), Err(ChannelError::PeerClosed)));
}

crate::tagged_test!(blocking_wait_wakes_on_message, [Channel, Ipc], id = "kernel.object.channel.blocking_wait_wakes_on_message", covers = ["kernel"]);
fn blocking_wait_wakes_on_message() {
	static OK: AtomicBool = AtomicBool::new(false);
	static WAIT_RET: AtomicI64 = AtomicI64::new(-999);
	// The server blocks in SYS_WAIT on its empty channel. The client then sends,
	// waking the server; it returns from wait and receives the message.
	extern "C" fn server(channel: u64) {
		unsafe {
			let result = arch::syscall::invoke(syscall::SYS_WAIT, channel, 0, 0, 0);
			WAIT_RET.store(result as i64, Ordering::SeqCst);
			let mut buffer = [0u8; 8];
			let mut transferred = 0u64;
			let length = arch::syscall::invoke(syscall::SYS_CHANNEL_RECV, channel, buffer.as_mut_ptr() as u64, buffer.len() as u64, &mut transferred as *mut u64 as u64);
			assert!(!syscall::sys_is_err(length));
			assert_eq!(&buffer[..length as usize], b"ping");
			OK.store(true, Ordering::SeqCst);
		}
	}
	extern "C" fn client(channel: u64) {
		unsafe {
			let payload = *b"ping";
			let sent = arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, channel, payload.as_ptr() as u64, payload.len() as u64, 0);
			assert!(!syscall::sys_is_err(sent));
		}
	}
	let (server_end, client_end) = Channel::create();
	sched::spawn_with_object(server, server_end, Rights::ALL);
	sched::spawn_with_object(client, client_end, Rights::ALL);
	sched::run_until_idle();
	assert!(OK.load(Ordering::SeqCst));
	assert_eq!(WAIT_RET.load(Ordering::SeqCst), 0);
}

crate::tagged_test!(wait_any_wakes_on_the_ready_handle, [Channel, Ipc], id = "kernel.object.channel.wait_any_wakes_on_the_ready_handle", covers = ["kernel"]);
fn wait_any_wakes_on_the_ready_handle() {
	static SECOND_HANDLE: AtomicU64 = AtomicU64::new(0);
	static WAIT_RET: AtomicI64 = AtomicI64::new(-999);
	static OK: AtomicBool = AtomicBool::new(false);
	// The server blocks in SYS_WAIT_ANY on two channels. Only the second receives a
	// message, so wait_any must return index 1 and remove the waiter's other entry.
	extern "C" fn server(first_handle: u64) {
		unsafe {
			let second_handle = SECOND_HANDLE.load(Ordering::SeqCst);
			let handles = [first_handle, second_handle];
			let result = arch::syscall::invoke(syscall::SYS_WAIT_ANY, handles.as_ptr() as u64, handles.len() as u64, 0, 0);
			WAIT_RET.store(result as i64, Ordering::SeqCst);
			let mut buffer = [0u8; 8];
			let mut transferred = 0u64;
			let length = arch::syscall::invoke(syscall::SYS_CHANNEL_RECV, second_handle, buffer.as_mut_ptr() as u64, buffer.len() as u64, &mut transferred as *mut u64 as u64);
			OK.store(!syscall::sys_is_err(length) && &buffer[..length as usize] == b"pong", Ordering::SeqCst);
		}
	}
	extern "C" fn client(channel: u64) {
		unsafe {
			let payload = *b"pong";
			let _ = arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, channel, payload.as_ptr() as u64, payload.len() as u64, 0);
		}
	}
	let (first_server_end, first_client_end) = Channel::create();
	let (second_server_end, second_client_end) = Channel::create();
	// Spawn the server with the first channel, then install the second channel as a
	// second handle and record it for the server.
	let server = sched::spawn_with_object(server, first_server_end, Rights::ALL);
	let second_handle = server.handles().lock().insert(Capability::new(second_server_end, Rights::ALL)).raw();
	SECOND_HANDLE.store(second_handle, Ordering::SeqCst);
	sched::spawn_with_object(client, second_client_end, Rights::ALL);
	// Hold the first channel's peer open so that handle stays silent; otherwise its
	// peer-close would make it ready and wait_any could return 0.
	let _keep_first_client_end = first_client_end;
	sched::run_until_idle();
	assert_eq!(WAIT_RET.load(Ordering::SeqCst), 1);
	assert!(OK.load(Ordering::SeqCst));
}

crate::tagged_test!(channel_round_trip_delivers_request_and_reply, [Channel, Ipc], id = "kernel.object.channel.channel_round_trip_delivers_request_and_reply", covers = ["kernel"]);
fn channel_round_trip_delivers_request_and_reply() {
	// A request and a reply each deliver their exact bytes through the channel
	// primitive, the path the latency benchmark times.
	let (client, server) = Channel::create();
	client.send(Message::new(alloc::vec::Vec::from(*b"req"), alloc::vec::Vec::new())).unwrap();
	let request = server.recv().unwrap();
	assert_eq!(&request.bytes[..], b"req");
	server.send(Message::new(alloc::vec::Vec::from(*b"reply"), alloc::vec::Vec::new())).unwrap();
	let reply = client.recv().unwrap();
	assert_eq!(&reply.bytes[..], b"reply");
}

crate::tagged_test!(channel_queue_bytes_accounting_is_refunded_on_recv, [Channel, Domain, Ipc, Kernel, Syscall], id = "kernel.object.channel.channel_queue_bytes_accounting_is_refunded_on_recv", covers = ["kernel"]);
fn channel_queue_bytes_accounting_is_refunded_on_recv() {
	use crate::object::domain::{Domain, UNLIMITED};
	static DONE: AtomicBool = AtomicBool::new(false);
	// A thread in a Domain capped at 250 bytes of in-transit IPC. Each 100-byte
	// send charges the sender's queue, so two fit and the third is refused.
	extern "C" fn body(_arg: u64) {
		unsafe {
			let mut handles = [0u64; 2];
			let created = arch::syscall::invoke(syscall::SYS_CHANNEL_CREATE, handles.as_mut_ptr() as u64, handles.as_mut_ptr().add(1) as u64, 0, 0);
			assert_eq!(created as i64, 0, "channel create failed");
			let (sender, receiver) = (handles[0], handles[1]);
			let payload = [0u8; 100];
			let payload_ptr = payload.as_ptr() as u64;
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, sender, payload_ptr, 100, 0) as i64, 0);
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, sender, payload_ptr, 100, 0) as i64, 0);
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, sender, payload_ptr, 100, 0) as i64, syscall::ERR_WOULD_BLOCK, "the third send should hit the queue cap");
			// Receiving one message refunds the sender's queue, so a send fits again.
			let mut buffer = [0u8; 128];
			let length = arch::syscall::invoke(syscall::SYS_CHANNEL_RECV, receiver, buffer.as_mut_ptr() as u64, buffer.len() as u64, 0);
			assert_eq!(length as i64, 100);
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, sender, payload_ptr, 100, 0) as i64, 0, "a send fits after a recv refund");
		}
		DONE.store(true, Ordering::SeqCst);
	}
	let domain = Domain::new(UNLIMITED, UNLIMITED, UNLIMITED);
	domain.account().ipc_queue().set_limit(250);
	assert!(sched::spawn_in(domain.clone(), body, 0).is_some());
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst), "channel queue test thread did not finish");
	// The thread and its channels are reaped, refunding every undelivered message.
	assert_eq!(domain.account().ipc_queue().used(), 0);
}

crate::tagged_test!(receives_in_flight_never_let_the_queue_pass_its_limit, [Channel, Ipc, Kernel], id = "kernel.object.channel.receives_in_flight_never_let_the_queue_pass_its_limit", covers = ["kernel"]);
fn receives_in_flight_never_let_the_queue_pass_its_limit() {
	// N receivers whose copies to userspace fail, against one endpoint, with a sender running.
	//
	// The queue bound is what stops a fast sender from turning a slow reader into unbounded kernel
	// memory. A receive takes its message off the queue BEFORE it knows whether it can deliver it,
	// and puts it back if it cannot - so between the take and the put-back the queue looks like it
	// has room it does not have. A sender that takes that room means the returned messages arrive
	// on top of it, and the endpoint ends up holding more than its limit: one message deeper per
	// failed copy, forever, because a receiver that keeps failing is a receiver passing a bad
	// buffer - which userspace decides.
	//
	// EXERCISED THROUGH THE SYSCALL'S OWN SEQUENCE - `peek_identified`, `recv_identified`, then
	// either `return_to_head` or the commit - with no test-only entry point, because a bound that
	// only holds against a helper written next to the test is not a bound. The interleaving is
	// deterministic rather than raced for: N concurrent receivers can produce this, and N receivers
	// stopped between their take and their put-back always do.
	use crate::object::channel::Channel;
	const DEPTH: usize = 4;
	let (a, b) = Channel::try_create_with_depth(DEPTH).expect("a channel pair");
	let limit = b.queue_limit();
	assert_eq!(limit, DEPTH, "the endpoint has the depth it was created with");

	let fill = |n: usize| {
		let mut sent = 0;
		while sent < n && a.send(Message::new(alloc::vec::Vec::new(), alloc::vec::Vec::new())).is_ok() {
			sent += 1;
		}
		sent
	};
	assert_eq!(fill(limit), limit, "the queue takes messages up to its limit");
	assert_eq!(fill(1), 0, "and refuses the next one");

	// Three rounds, because one message over the limit is a race and a round that grows the queue
	// every time is the actual defect: the depth after each round is the number to watch.
	for round in 1..=3 {
		// Every receiver gets as far as having its message in hand - the point at which the copy
		// to userspace is about to fail.
		let mut in_flight = alloc::vec::Vec::new();
		while let Ok((id, _, _)) = b.peek_identified() {
			match b.recv_identified(id, usize::MAX, abi::MAX_MESSAGE_CAPS) {
				Ok(message) => in_flight.push(message),
				Err(_) => break,
			}
		}
		assert!(!in_flight.is_empty(), "round {round}: there were messages to take");

		// A sender runs while they are in flight. Whatever it is allowed to queue is room the
		// endpoint promised it had.
		let accepted = fill(limit);

		// And now every copy fails, so every message goes back where it came from.
		let returned = in_flight.len();
		for message in in_flight {
			b.return_to_head(message);
		}

		assert!(b.queued() <= limit, "round {round}: the queue is {} deep against a limit of {limit} ({returned} receives in flight, {accepted} sends accepted behind them)", b.queued());
		assert_eq!(b.in_flight(), 0, "round {round}: every receive ended, so no slot is still held");
	}

	// And a receive that SUCCEEDS gives the slot back too - otherwise the bound would drift shut
	// over a machine's uptime instead of open, which is the same defect wearing the other face.
	let (id, _, _) = b.peek_identified().expect("the queue is not empty");
	let Ok(mut delivered) = b.recv_identified(id, usize::MAX, abi::MAX_MESSAGE_CAPS) else {
		panic!("the head is takeable");
	};
	assert_eq!(b.in_flight(), 1, "a receive in flight holds its slot");
	b.commit_delivery(&mut delivered);
	assert_eq!(b.in_flight(), 0, "a committed delivery gives it back");
	assert_eq!(b.queued(), limit - 1, "and the message really left");
	assert_eq!(fill(1), 1, "the freed slot is usable");
	assert_eq!(fill(1), 0, "and it was exactly one");
}

crate::tagged_test!(an_attenuating_send_narrows_what_arrives_and_cannot_widen_it, [Channel, Ipc, Handle, Kernel, Syscall], id = "kernel.object.channel.an_attenuating_send_narrows_what_arrives_and_cannot_widen_it", covers = ["kernel"]);
fn an_attenuating_send_narrows_what_arrives_and_cannot_widen_it() {
	// `SYS_CHANNEL_SEND` moves a handle with the rights it already has, so "arrives without
	// RIGHT_TRANSFER" was not a property of the existing primitive and had to become one.
	//
	// Two things are checked, and the second is the one an implementation is likely to get wrong: a
	// mask naming a right the capability does NOT hold is not an error and does not grant it,
	// because the receiver gets an INTERSECTION and an intersection cannot widen.
	static ARRIVED_RIGHTS: AtomicU64 = AtomicU64::new(u64::MAX);
	static ONWARD: AtomicI64 = AtomicI64::new(0);
	static OK: AtomicBool = AtomicBool::new(false);
	extern "C" fn sender(channel: u64) {
		unsafe {
			let full = arch::syscall::invoke(syscall::SYS_MEMORY_OBJECT_CREATE, 4096, 0, 0, 0);
			// A CAPABILITY THAT GENUINELY LACKS SOMETHING. `SYS_MEMORY_OBJECT_CREATE` mints with
			// every right, so a mask naming one of them intersects to itself and proves nothing -
			// this test asserted otherwise on its first run and was wrong about the tree, which is
			// what the run was for. Duplicating narrows, so this handle really has no EXECUTE.
			let memory = arch::syscall::invoke(syscall::SYS_HANDLE_DUPLICATE, full, (abi::RIGHT_READ | abi::RIGHT_WRITE | abi::RIGHT_TRANSFER) as u64, 0, 0);
			assert!(!syscall::sys_is_err(memory), "a narrowed duplicate is what this test sends");
			arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, full, 0, 0, 0);
			let payload = *b"cap";
			// The mask asks for READ and WRITE - which the capability has - and for RIGHT_EXECUTE,
			// which the narrowed handle above does not. Asking for it is not an error, because an
			// intersection cannot widen.
			let transfer = abi::CapTransfer { handle: memory, rights: abi::RIGHT_READ | abi::RIGHT_WRITE | abi::RIGHT_EXECUTE, _pad: 0 };
			let sent = arch::syscall::invoke(syscall::SYS_CHANNEL_SEND_ATTENUATED, channel, payload.as_ptr() as u64, payload.len() as u64, &transfer as *const abi::CapTransfer as u64);
			assert_eq!(sent as i64, 0, "the attenuating send delivers");
			assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, memory, 0, 0, 0) as i64, syscall::ERR_BAD_HANDLE, "and the sender's handle is spent, exactly as an ordinary transfer spends it");
		}
	}
	extern "C" fn receiver(channel: u64) {
		unsafe {
			let mut buf = [0u8; 8];
			let mut transferred = 0u64;
			loop {
				let length = arch::syscall::invoke(syscall::SYS_CHANNEL_RECV, channel, buf.as_mut_ptr() as u64, buf.len() as u64, &mut transferred as *mut u64 as u64);
				if !syscall::sys_is_err(length) {
					break;
				}
				sched::yield_now();
			}
			assert_ne!(transferred, 0, "the capability arrived");
			let mut info = abi::ObjectInfo { koid: 0, object_type: 0, rights: 0, generation: 0, size: 0 };
			let size = core::mem::size_of::<abi::ObjectInfo>() as u64;
			assert_eq!(arch::syscall::invoke(syscall::SYS_OBJECT_INFO_GET, transferred, &mut info as *mut _ as u64, size, 0) as i64, 1);
			ARRIVED_RIGHTS.store(info.rights as u64, Ordering::SeqCst);
			// AND IT CANNOT BE PASSED ON. Without RIGHT_TRANSFER the move is refused, which is the
			// rule the whole call exists to state: the holder is the end of the line.
			let (mut onward, mut peer): (u64, u64) = (0, 0);
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_CREATE, &mut onward as *mut u64 as u64, &mut peer as *mut u64 as u64, 0, 0) as i64, 0, "a channel to try to pass it on over");
			let payload = *b"x";
			ONWARD.store(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, onward, payload.as_ptr() as u64, payload.len() as u64, transferred) as i64, Ordering::SeqCst);
			OK.store(true, Ordering::SeqCst);
		}
	}
	let (sender_end, receiver_end) = Channel::create();
	sched::spawn_with_object(sender, sender_end, Rights::ALL);
	sched::spawn_with_object(receiver, receiver_end, Rights::ALL);
	sched::run_until_idle();
	assert!(OK.load(Ordering::SeqCst), "both halves ran");
	let arrived = ARRIVED_RIGHTS.load(Ordering::SeqCst) as u32;
	assert_eq!(arrived & abi::RIGHT_READ, abi::RIGHT_READ, "what the mask asked for and the capability had");
	assert_eq!(arrived & abi::RIGHT_WRITE, abi::RIGHT_WRITE);
	assert_eq!(arrived & abi::RIGHT_EXECUTE, 0, "and NOT what the mask asked for and the capability did not have");
	assert_eq!(arrived & abi::RIGHT_TRANSFER, 0, "the holder cannot pass it on");
	assert_eq!(ONWARD.load(Ordering::SeqCst), syscall::ERR_ACCESS_DENIED, "and the attempt to is refused rather than ignored");
}

crate::tagged_test!(an_attenuating_send_that_fails_leaves_the_sender_exactly_where_it_was, [Channel, Ipc, Handle, Kernel, Syscall], id = "kernel.object.channel.an_attenuating_send_that_fails_leaves_the_sender_exactly_where_it_was", covers = ["kernel"]);
fn an_attenuating_send_that_fails_leaves_the_sender_exactly_where_it_was() {
	// The handle still open, at the SAME value, with its rights UNCHANGED.
	//
	// The last of those is what a careless implementation loses: narrowing the capability in place
	// and putting it back would make the restore a widening operation, and a send that failed would
	// have quietly cost the sender authority it never gave away.
	static SAME_HANDLE: AtomicBool = AtomicBool::new(false);
	static RIGHTS_AFTER: AtomicU64 = AtomicU64::new(0);
	static REFUSAL: AtomicI64 = AtomicI64::new(0);
	static OK: AtomicBool = AtomicBool::new(false);
	extern "C" fn body(_arg: u64) {
		unsafe {
			let memory = arch::syscall::invoke(syscall::SYS_MEMORY_OBJECT_CREATE, 4096, 0, 0, 0);
			let mut before = abi::ObjectInfo { koid: 0, object_type: 0, rights: 0, generation: 0, size: 0 };
			let size = core::mem::size_of::<abi::ObjectInfo>() as u64;
			arch::syscall::invoke(syscall::SYS_OBJECT_INFO_GET, memory, &mut before as *mut _ as u64, size, 0);
			// A channel whose peer is CLOSED: the send cannot be delivered, which is what makes
			// this a failure the sender has to be left untouched by.
			let (mut near, mut far): (u64, u64) = (0, 0);
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_CREATE, &mut near as *mut u64 as u64, &mut far as *mut u64 as u64, 0, 0) as i64, 0);
			arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, far, 0, 0, 0);
			let dead = near;
			let payload = *b"x";
			let transfer = abi::CapTransfer { handle: memory, rights: abi::RIGHT_READ, _pad: 0 };
			REFUSAL.store(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND_ATTENUATED, dead, payload.as_ptr() as u64, payload.len() as u64, &transfer as *const abi::CapTransfer as u64) as i64, Ordering::SeqCst);
			let mut after = abi::ObjectInfo { koid: 0, object_type: 0, rights: 0, generation: 0, size: 0 };
			let readable = arch::syscall::invoke(syscall::SYS_OBJECT_INFO_GET, memory, &mut after as *mut _ as u64, size, 0) as i64;
			SAME_HANDLE.store(readable == 1 && after.koid == before.koid, Ordering::SeqCst);
			RIGHTS_AFTER.store(after.rights as u64, Ordering::SeqCst);
			OK.store(true, Ordering::SeqCst);
		}
	}
	sched::spawn_with_object(body, crate::object::event::Event::create().expect("a test event"), Rights::ALL);
	sched::run_until_idle();
	assert!(OK.load(Ordering::SeqCst), "the probe thread ran to completion");
	assert!(REFUSAL.load(Ordering::SeqCst) < 0, "the send was refused");
	assert!(SAME_HANDLE.load(Ordering::SeqCst), "the handle is still open and still names the same object");
	let rights = RIGHTS_AFTER.load(Ordering::SeqCst) as u32;
	assert_eq!(rights & abi::RIGHT_WRITE, abi::RIGHT_WRITE, "and the mask that would have been applied did NOT touch what the sender holds");
	assert_eq!(rights & abi::RIGHT_TRANSFER, abi::RIGHT_TRANSFER, "including the right the send itself needed");
}

crate::tagged_test!(a_multi_capability_attenuating_send_narrows_each_one_on_its_own, [Channel, Ipc, Handle, Kernel, Syscall], id = "kernel.object.channel.a_multi_capability_attenuating_send_narrows_each_one_on_its_own", covers = ["kernel"]);
fn a_multi_capability_attenuating_send_narrows_each_one_on_its_own() {
	// THE MASKS ARE PER CAPABILITY, which is the whole reason this exists beside the single-handle
	// form: the two halves of a completion pair travel in ONE reply and are not the same authority -
	// one end may only SEND and the other may only RECEIVE and WAIT. A service that could only
	// attenuate one at a time would have to send them in two messages, which is a second wire for a
	// record the schema says is one.
	//
	// And neither arrives able to move again, which is what makes "this endpoint belongs to the
	// process that was given it" a property of the kernel rather than a promise in a comment.
	static FIRST: AtomicU64 = AtomicU64::new(u64::MAX);
	static SECOND: AtomicU64 = AtomicU64::new(u64::MAX);
	static ONWARD: AtomicI64 = AtomicI64::new(0);
	static OK: AtomicBool = AtomicBool::new(false);
	extern "C" fn sender(channel: u64) {
		unsafe {
			let (mut producer, mut producer_peer): (u64, u64) = (0, 0);
			let (mut done, mut done_peer): (u64, u64) = (0, 0);
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_CREATE, &mut producer as *mut u64 as u64, &mut producer_peer as *mut u64 as u64, 0, 0) as i64, 0);
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_CREATE, &mut done as *mut u64 as u64, &mut done_peer as *mut u64 as u64, 0, 0) as i64, 0);
			// `[count, CapTransfer * count]` in one buffer, because the four argument registers are
			// already spent on the channel, the payload and its length.
			let mut buffer = [0u8; 8 + 2 * core::mem::size_of::<abi::CapTransfer>()];
			buffer[..8].copy_from_slice(&2u64.to_le_bytes());
			let entry = core::mem::size_of::<abi::CapTransfer>();
			for (index, (handle, mask)) in [(producer_peer, abi::RIGHT_SEND), (done_peer, abi::RIGHT_RECEIVE | abi::RIGHT_WAIT)].into_iter().enumerate() {
				let at = 8 + index * entry;
				buffer[at..at + 8].copy_from_slice(&handle.to_le_bytes());
				buffer[at + 8..at + 12].copy_from_slice(&mask.to_le_bytes());
			}
			let payload = *b"pair";
			let sent = arch::syscall::invoke(syscall::SYS_CHANNEL_SEND_CAPS_ATTENUATED, channel, payload.as_ptr() as u64, payload.len() as u64, buffer.as_ptr() as u64);
			assert_eq!(sent as i64, 0, "the attenuating multi-capability send delivers");
			assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, producer_peer, 0, 0, 0) as i64, syscall::ERR_BAD_HANDLE, "and both handles are spent, exactly as an ordinary transfer spends them");
			assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, done_peer, 0, 0, 0) as i64, syscall::ERR_BAD_HANDLE);
			arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, producer, 0, 0, 0);
			arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, done, 0, 0, 0);
		}
	}
	extern "C" fn receiver(channel: u64) {
		unsafe {
			let mut buf = [0u8; 8];
			// `[count, handle0, handle1, ...]`, the count written back by the kernel.
			let mut packed = [0u64; abi::MAX_MESSAGE_CAPS + 1];
			loop {
				let length = arch::syscall::invoke(syscall::SYS_CHANNEL_RECV_CAPS, channel, buf.as_mut_ptr() as u64, buf.len() as u64, packed.as_mut_ptr() as u64);
				if !syscall::sys_is_err(length) {
					break;
				}
				sched::yield_now();
			}
			assert_eq!(packed[0], 2, "both halves of the pair arrived");
			let size = core::mem::size_of::<abi::ObjectInfo>() as u64;
			for (slot, store) in [(1usize, &FIRST), (2usize, &SECOND)] {
				let mut info = abi::ObjectInfo { koid: 0, object_type: 0, rights: 0, generation: 0, size: 0 };
				assert_eq!(arch::syscall::invoke(syscall::SYS_OBJECT_INFO_GET, packed[slot], &mut info as *mut _ as u64, size, 0) as i64, 1);
				store.store(info.rights as u64, Ordering::SeqCst);
			}
			// AND NEITHER CAN BE PASSED ON. Without RIGHT_TRANSFER the move is refused, which is the
			// rule the whole call exists to state: the holder is the end of the line.
			let (mut onward, mut peer): (u64, u64) = (0, 0);
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_CREATE, &mut onward as *mut u64 as u64, &mut peer as *mut u64 as u64, 0, 0) as i64, 0, "a channel to try to pass one on over");
			let payload = *b"x";
			ONWARD.store(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, onward, payload.as_ptr() as u64, payload.len() as u64, packed[1]) as i64, Ordering::SeqCst);
			OK.store(true, Ordering::SeqCst);
		}
	}
	let (sender_end, receiver_end) = Channel::create();
	sched::spawn_with_object(sender, sender_end, Rights::ALL);
	sched::spawn_with_object(receiver, receiver_end, Rights::ALL);
	sched::run_until_idle();
	assert!(OK.load(Ordering::SeqCst), "both halves ran");
	let producer = FIRST.load(Ordering::SeqCst) as u32;
	let done = SECOND.load(Ordering::SeqCst) as u32;
	assert_eq!(producer & abi::RIGHT_SEND, abi::RIGHT_SEND, "the producer end may send");
	assert_eq!(producer & abi::RIGHT_RECEIVE, 0, "and may not be used as the other half");
	assert_eq!(done & (abi::RIGHT_RECEIVE | abi::RIGHT_WAIT), abi::RIGHT_RECEIVE | abi::RIGHT_WAIT, "the completion end may receive and wait");
	assert_eq!(done & abi::RIGHT_SEND, 0, "and may not be used as the other half either");
	assert_eq!(producer & abi::RIGHT_TRANSFER, 0, "neither carries transfer");
	assert_eq!(done & abi::RIGHT_TRANSFER, 0);
	assert_eq!(ONWARD.load(Ordering::SeqCst), syscall::ERR_ACCESS_DENIED, "and the attempt to pass one on is refused rather than ignored");
}

// The tick now, from the clock a stamp is written from.
fn now() -> u64 {
	unsafe { arch::syscall::invoke(syscall::SYS_CLOCK_GET, 0, 0, 0, 0) }
}

// Queue one message whose arrival tick is KNOWN rather than bracketed: the clock is read on both sides of the send, and a
// send the clock moved across is taken back and made again. A tick is long against one send, so the second attempt all
// but always does it, and the bound turns a clock that never holds still into a failure rather than a hang.
fn send_at_a_known_tick(from: &Channel, to: &Channel, mark: u8, caps: impl Fn() -> alloc::vec::Vec<Capability>) -> u64 {
	for _ in 0..64 {
		let before = now();
		assert!(from.send(Message::new(alloc::vec![mark; 4], caps())).is_ok(), "the message is queued");
		if now() == before {
			return before;
		}
		// TAKEN BACK FROM THE TAIL, which is where it went: anything queued ahead of it stays as it was.
		drop(to.inbox.lock().pop_back());
	}
	panic!("the clock moved across every one of 64 sends");
}

// One stamped receive through the syscall: its answer, and the output words.
unsafe fn stamped_receive(channel: u64, buffer: &mut [u8]) -> (i64, [u64; abi::RECV_CAPS_STAMP_WORD + 1]) {
	let mut out = [u64::MAX; abi::RECV_CAPS_STAMP_WORD + 1];
	let answer = unsafe { arch::syscall::invoke(syscall::SYS_CHANNEL_RECV_CAPS_STAMPED, channel, buffer.as_mut_ptr() as u64, buffer.len() as u64, out.as_mut_ptr() as u64) } as i64;
	(answer, out)
}

fn event_capability() -> Capability {
	Capability::new(crate::object::event::Event::create().expect("an event to carry"), Rights::ALL)
}

crate::tagged_test!(a_message_carries_the_tick_it_was_queued_at, [Channel, Ipc, Kernel], id = "kernel.object.channel.a_message_carries_the_tick_it_was_queued_at", covers = ["kernel"]);
fn a_message_carries_the_tick_it_was_queued_at() {
	// THE STAMP IS THE ENQUEUE'S AND NOT THE RECEIVE'S, which only a receive made LATER can tell apart. The clock is moved
	// between every step, so a stamp taken at the receive, at the wait or at the look before it is a different number.
	static ENDPOINT: SpinLock<Option<Arc<Channel>>> = SpinLock::new(None);
	static TICKS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
	static DONE: AtomicBool = AtomicBool::new(false);
	extern "C" fn receiver(channel: u64) {
		unsafe {
			// QUEUED BEFORE THE WAIT, which then answers at once. A supervisor that was busy elsewhere finds its message
			// exactly like this, and the wake it did not need says nothing about when the message came.
			crate::tests::advance_clock(70);
			let handles = [channel];
			assert_eq!(arch::syscall::invoke(syscall::SYS_WAIT_ANY, handles.as_ptr() as u64, 1, 0, 0), 0, "the queued message makes the endpoint ready at once");
			crate::tests::advance_clock(30);

			let mut buffer = [0u8; 8];
			let (length, out) = stamped_receive(channel, &mut buffer);
			assert_eq!(length, 4, "the first message arrives whole");
			assert_eq!(buffer[0], 1, "and it is the first");
			assert_eq!(out[abi::RECV_CAPS_STAMP_WORD], TICKS[0].load(Ordering::SeqCst), "with the tick it was queued at");
			assert_eq!(out[0], 1, "its capability is counted where it always was");
			assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, out[1], 0, 0, 0) as i64, 0, "and named where it always was");

			let (length, out) = stamped_receive(channel, &mut buffer);
			assert_eq!(length, 4, "the second message follows it");
			assert_eq!(buffer[0], 2, "in the order they were sent");
			assert_eq!(out[abi::RECV_CAPS_STAMP_WORD], TICKS[1].load(Ordering::SeqCst), "with a tick of its own");
			assert_eq!(out[0], 0, "and no capability");
			DONE.store(true, Ordering::SeqCst);
		}
	}
	let (a, b) = Channel::create();
	let first = send_at_a_known_tick(&a, &b, 1, || alloc::vec![event_capability()]);
	crate::tests::advance_clock(5);
	let second = send_at_a_known_tick(&a, &b, 2, alloc::vec::Vec::new);
	assert!(second >= first + 5, "stamps never go down along one queue");
	TICKS[0].store(first, Ordering::SeqCst);
	TICKS[1].store(second, Ordering::SeqCst);
	// The sending end outlives the thread, so nothing here is about a closed peer.
	*ENDPOINT.lock() = Some(a);
	DONE.store(false, Ordering::SeqCst);
	sched::spawn_with_object(receiver, b, Rights::ALL);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst), "the receiver ran to completion");
	drop(ENDPOINT.lock().take());
}

crate::tagged_test!(a_last_message_queued_as_the_peer_closes_is_delivered_before_the_closure, [Channel, Ipc, Kernel], id = "kernel.object.channel.a_last_message_queued_as_the_peer_closes_is_delivered_before_the_closure", covers = ["kernel"]);
fn a_last_message_queued_as_the_peer_closes_is_delivered_before_the_closure() {
	// A receive that finds the inbox empty and then the peer gone has looked at two things at two times, and a peer that
	// says its last word and leaves does both in between. The interleaving is ARRANGED: what the peer does is armed, and
	// the receive runs it exactly there, with the inbox unlocked - see `RacePoint`.
	static KOID: AtomicU64 = AtomicU64::new(0);
	static TICK: AtomicU64 = AtomicU64::new(0);
	static STEP: AtomicU64 = AtomicU64::new(0);
	extern "C" fn receiver(channel: u64) {
		unsafe {
			let mut buffer = [0u8; 8];
			let (length, out) = stamped_receive(channel, &mut buffer);
			assert_eq!(length, 4, "the last message is delivered, not reported as a closure");
			assert_eq!(&buffer[..4], &[9u8; 4], "with the bytes it was sent with");
			assert_eq!(out[abi::RECV_CAPS_STAMP_WORD], TICK.load(Ordering::SeqCst), "the tick it was queued at");
			assert_eq!(out[0], 1, "and the capability it carried");
			let mut info = [0u64; 8];
			assert!(!syscall::sys_is_err(arch::syscall::invoke(syscall::SYS_OBJECT_INFO_GET, out[1], info.as_mut_ptr() as u64, 64, 0)), "which is live here");
			assert_eq!(info[0], KOID.load(Ordering::SeqCst), "and is the one that was sent");
			STEP.store(1, Ordering::SeqCst);
			// EXACTLY ONCE, and only then the closure.
			let (after, _) = stamped_receive(channel, &mut buffer);
			assert_eq!(after, syscall::ERR_PEER_CLOSED, "the message is not delivered twice, and the closure follows it");
			STEP.store(2, Ordering::SeqCst);
		}
	}
	let (a, b) = Channel::create();
	let to = Arc::downgrade(&b);
	super::arm_race(&b, super::RacePoint::PeekFoundNothing, move || {
		let to = to.upgrade().expect("the receiving end is the one receiving");
		let carried = crate::object::event::Event::create().expect("an event to carry");
		KOID.store(crate::object::KernelObject::header(&*carried).koid(), Ordering::SeqCst);
		TICK.store(send_at_a_known_tick(&a, &to, 9, || alloc::vec![Capability::new(carried.clone(), Rights::ALL)]), Ordering::SeqCst);
		// The read below is late on purpose: the stamp is the send's.
		crate::tests::advance_clock(40);
		drop(a);
	});
	sched::spawn_with_object(receiver, b, Rights::ALL);
	sched::run_until_idle();
	assert_eq!(STEP.load(Ordering::SeqCst), 2, "the receiver ran to completion");

	// THE CONTROL: the peer goes in the same place and says nothing, so the closure is reported at once.
	let (a, b) = Channel::create();
	super::arm_race(&b, super::RacePoint::PeekFoundNothing, move || drop(a));
	assert_eq!(b.peek_identified().err(), Some(ChannelError::PeerClosed), "a peer that leaves without a word is a closure on the first look");
}

crate::tagged_test!(a_receive_whose_head_was_taken_looks_again_at_a_closing_peers_last_message, [Channel, Ipc, Kernel], id = "kernel.object.channel.a_receive_whose_head_was_taken_looks_again_at_a_closing_peers_last_message", covers = ["kernel"]);
fn a_receive_whose_head_was_taken_looks_again_at_a_closing_peers_last_message() {
	// The same gap one step later. A receive inspected a head and reserved for it, another receiver took that head, and the
	// inbox is empty when this one comes to take it; the peer's last message and its closure land before the peer check.
	// The answer is that there is a message to look at - and the reservation made for the FIRST one is not the second's.

	// The endpoint's own operations first, where the answer has a name.
	let (a, b) = Channel::create();
	a.send(Message::new(alloc::vec![1u8; 4], alloc::vec::Vec::new())).expect("the head");
	let (inspected, _, _) = b.peek_identified().expect("a head to inspect");
	b.recv().expect("another receiver takes it");
	super::arm_race(&b, super::RacePoint::TakeFoundNothing, move || {
		a.send(Message::new(alloc::vec![2u8; 4], alloc::vec::Vec::new())).expect("the last message");
		drop(a);
	});
	assert!(matches!(b.recv_identified(inspected, usize::MAX, abi::MAX_MESSAGE_CAPS), Err(super::RecvRefusal::Superseded)), "a new head is a message to inspect, not a closure");
	let (last, _, _) = b.peek_identified().expect("which is there");
	assert!(last != inspected, "and is another message");
	let Ok(mut taken) = b.recv_identified(last, usize::MAX, abi::MAX_MESSAGE_CAPS) else {
		panic!("the last message is takeable");
	};
	b.commit_delivery(&mut taken);
	assert_eq!(taken.bytes[0], 2, "the one the peer sent last");
	assert!(matches!(b.recv_identified(last, usize::MAX, abi::MAX_MESSAGE_CAPS), Err(super::RecvRefusal::Gone(ChannelError::PeerClosed))), "and with nothing behind it the closure is a closure");

	// AND THE WHOLE TRANSACTION, for the reservations. The head that goes carries two capabilities and the last message one,
	// so a reservation carried over from the first to the second is a different number.
	static BOOKED: [AtomicU64; 3] = [AtomicU64::new(u64::MAX), AtomicU64::new(u64::MAX), AtomicU64::new(u64::MAX)];
	static RECEIVED: AtomicBool = AtomicBool::new(false);
	fn booked() -> u64 {
		let thread = sched::current_thread().expect("a current thread");
		let count = thread.handles().lock().booked_indices_for_test().len();
		count as u64
	}
	extern "C" fn receiver(channel: u64) {
		unsafe {
			let mut buffer = [0u8; 8];
			let (length, out) = stamped_receive(channel, &mut buffer);
			assert_eq!(length, 4, "the last message is delivered in the same call");
			assert_eq!(buffer[0], 2, "and is the last message, not the one another receiver took");
			assert_eq!(out[0], 1, "with its one capability");
			BOOKED[2].store(booked(), Ordering::SeqCst);
			assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, out[1], 0, 0, 0) as i64, 0, "which is live");
			let (after, _) = stamped_receive(channel, &mut buffer);
			assert_eq!(after, syscall::ERR_PEER_CLOSED, "and then the closure");
			RECEIVED.store(true, Ordering::SeqCst);
		}
	}
	let (a, b) = Channel::create();
	a.send(Message::new(alloc::vec![1u8; 4], alloc::vec![event_capability(), event_capability()])).expect("the head");
	let rival = Arc::downgrade(&b);
	super::arm_race(&b, super::RacePoint::BeforeTake, move || {
		BOOKED[0].store(booked(), Ordering::SeqCst);
		let taken = rival.upgrade().expect("the endpoint both receive from").recv().expect("the head, taken by the other receiver");
		assert_eq!(taken.bytes[0], 1, "the message the first look was at");
	});
	super::arm_race(&b, super::RacePoint::TakeFoundNothing, move || {
		a.send(Message::new(alloc::vec![2u8; 4], alloc::vec![event_capability()])).expect("the last message");
		drop(a);
	});
	super::arm_race(&b, super::RacePoint::BeforeTake, || BOOKED[1].store(booked(), Ordering::SeqCst));
	sched::spawn_with_object(receiver, b, Rights::ALL);
	sched::run_until_idle();
	assert!(RECEIVED.load(Ordering::SeqCst), "the receiver ran to completion");
	assert_eq!(BOOKED[0].load(Ordering::SeqCst), 2, "the first head was reserved for as it was");
	assert_eq!(BOOKED[1].load(Ordering::SeqCst), 1, "that reservation went back and the new head got its own");
	assert_eq!(BOOKED[2].load(Ordering::SeqCst), 0, "and nothing stays booked after the receive");
}
