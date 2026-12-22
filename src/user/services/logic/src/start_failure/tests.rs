use super::*;

#[test]
fn a_request_that_is_wrong_is_permanent_and_one_that_came_too_early_is_not() {
	for error in [Error::Denied, Error::NotFound, Error::Invalid, Error::Unsupported, Error::Corrupt] {
		assert_eq!(class_of(error), Class::Permanent, "{error:?}");
	}
	for error in [Error::Again, Error::Closed, Error::TimedOut, Error::Exhausted, Error::NoSpace, Error::Io, Error::Cancelled, Error::CommitUncertain] {
		assert_eq!(class_of(error), Class::Transient, "{error:?}");
	}
}

#[test]
fn what_the_kernel_had_no_room_for_may_fit_the_next_time() {
	for code in [abi::ERR_NO_MEMORY, abi::ERR_RESOURCE_EXHAUSTED, abi::ERR_WOULD_BLOCK] {
		assert_eq!(class_of(refusal_of(code)), Class::Transient, "{code}");
	}
	for code in [abi::ERR_INVALID, abi::ERR_ACCESS_DENIED, abi::ERR_BAD_HANDLE, -1] {
		assert_eq!(class_of(refusal_of(code)), Class::Permanent, "{code}");
	}
}

#[test]
fn of_two_tries_the_one_that_may_still_succeed_speaks_for_both() {
	assert_eq!(weightier(Error::NotFound, Error::Again), Error::Again);
	assert_eq!(weightier(Error::Again, Error::Invalid), Error::Again);
	assert_eq!(weightier(Error::NotFound, Error::Invalid), Error::Invalid);
	assert_eq!(weightier(Error::Invalid, Error::NotFound), Error::Invalid);
}

#[test]
fn a_failure_is_never_taken_for_a_report() {
	let mut buffer = [0u8; abi::boot_report::FAILURE_BYTES];
	let length = abi::boot_report::write_failure(&mut buffer, Class::Permanent, b"SERVE", b"role never arrived");
	assert_eq!(read_report(&buffer[..length], b"log_service"), Report::Failed(StartFailure::permanent("SERVE: role never arrived")));
}

#[test]
fn a_report_names_its_program() {
	for (message, program) in [
		(&b"LogService: online"[..], &b"log_service"[..]),
		(b"TypeCService: online", b"typec_service"),
		(b"Shell: online", b"shell"),
		(b"StorageService: online (vol://usb) routed", b"storage_service"),
		(b"WatchdogProbe: online", b"watchdog_probe"),
	] {
		assert_eq!(read_report(message, program), Report::Online { text: message, rest: b"" }, "{message:?}");
	}
	assert_eq!(read_report(b"StorageService: online (vol://system)\0\x05\x04", b"storage_service"), Report::Online { text: b"StorageService: online (vol://system)", rest: b"\x05\x04" });
}

#[test]
fn anything_else_says_nothing_about_the_program() {
	for message in [&b""[..], b"online", b"LogService: onlineish", b"LogService: stopped", b"ConfigService: online", b"BLOCKS\0\0\0\0", b"BOOTFAIL no class"] {
		assert_eq!(read_report(message, b"log_service"), Report::Unexpected, "{message:?}");
	}
}
