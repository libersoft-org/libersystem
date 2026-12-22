use super::*;

fn record(fields: &[(&str, &str)]) -> Record {
	let mut record = Record::default();
	fields.iter().for_each(|(name, value)| record.set(name, value).expect("a good value"));
	record
}

#[test]
fn the_shipped_policies_are_the_agreed_ones() {
	assert_eq!(Kind::Service.shipped(), record(&[("attempts", "5"), ("delay", "1s"), ("backoff", "2"), ("max-delay", "1min"), ("reset-after", "10min"), ("then", "stop")]).over(Kind::Driver.shipped()));
	assert_eq!(Kind::Driver.shipped(), record(&[("attempts", "3"), ("delay", "100ms"), ("backoff", "2"), ("max-delay", "1s"), ("reset-after", "10min"), ("then", "stop")]).over(Kind::Service.shipped()));
}

#[test]
fn a_record_keeps_only_what_was_given() {
	let given = record(&[("delay", "1s"), ("attempts", "unlimited")]);
	assert_eq!(given.encode(), "attempts=unlimited delay=1s");
	assert_eq!(Record::decode(&given.encode()), Some(given));
	assert_eq!(given.value("backoff"), None);
	// EQUAL TO THE DEFAULT IS STILL GIVEN: it stays when the default moves.
	let slower = record(&[("delay", "5s"), ("backoff", "3")]);
	assert_eq!(effective(Kind::Service, Some(slower), Some(given)).delay, 1000);
	assert_eq!(effective(Kind::Service, Some(slower), Some(given)).backoff, 3);
}

#[test]
fn the_longest_record_fits_one_configuration_request() {
	let longest = record(&[("attempts", "4294967295"), ("delay", "2591999999ms"), ("backoff", "100"), ("max-delay", "2591999999ms"), ("reset-after", "2591999999ms"), ("then", "reboot")]);
	let text = longest.encode();
	assert!(text.len() <= RECORD_BYTES, "{} bytes", text.len());
	assert_eq!(Record::decode(&text), Some(longest));
	let key = Target::Driver("d".repeat(64)).key();
	assert!(2 + 4 + 2 + key.len() + 2 + RECORD_BYTES <= 512);
}

#[test]
fn a_stored_record_that_is_not_whole_is_none() {
	for text in ["", "attempts", "attempts=", "attempts=five", "attempts=1 attempts=2", "delay=1s  then=stop", "speed=3", "then=halt", "delay=0ms"] {
		assert_eq!(Record::decode(text), None, "{text:?}");
	}
}

#[test]
fn a_refused_value_says_which_and_why() {
	let mut record = Record::default();
	for (name, value, why) in [
		("attempts", "-1", "a count"),
		("backoff", "0", "from 1 to 100"),
		("backoff", "101", "from 1 to 100"),
		("delay", "10", "a time such as"),
		("delay", "5ms", "shorter than 10ms"),
		("reset-after", "10ms", "shorter than 1s"),
		("max-delay", "9000h", "thirty days"),
		("max-delay", "99999999999999999999h", "a time such as"),
		("then", "halt", "stop or reboot"),
		("speed", "3", "no such parameter"),
	] {
		let refusal = record.set(name, value).expect_err(value);
		assert!(refusal.starts_with(name) && refusal.contains(why), "{refusal}");
	}
	assert!(record.is_empty());
}

#[test]
fn a_later_change_keeps_the_parameters_it_does_not_name() {
	let changed = record(&[("attempts", "7"), ("delay", "2s")]).with(record(&[("delay", "3s")]));
	assert_eq!(changed.encode(), "attempts=7 delay=3s");
}

#[test]
fn times_read_back_in_the_unit_that_says_them() {
	for (text, ms) in [("10ms", 10), ("1500ms", 1500), ("1s", 1000), ("90s", 90_000), ("10min", 600_000), ("2h", 7_200_000)] {
		assert_eq!(parse_time(text), Some(ms));
		assert_eq!(time_text(ms), text);
	}
	assert_eq!(parse_time("60s").map(time_text).as_deref(), Some("1min"));
	assert_eq!((ticks(10), ticks(11), ticks(1000)), (1, 2, 100));
}

#[test]
fn waits_grow_to_the_cap_and_stay_there() {
	let policy = Kind::Service.shipped();
	assert_eq!([1, 2, 3, 6, 7, 8, u32::MAX].map(|failures| policy.wait_ticks(failures)), [100, 200, 400, 3200, 6000, 6000, 6000]);
	let constant = Policy { backoff: 1, ..policy };
	assert_eq!([1, 2, u32::MAX].map(|failures| constant.wait_ticks(failures)), [100, 100, 100]);
	let wide = Policy { delay: LONGEST_MS, max_delay: u64::MAX, backoff: 100, ..policy };
	assert_eq!(wide.wait_ticks(u32::MAX), u64::MAX.div_ceil(TICK_MS), "and the arithmetic saturates");
}

#[test]
fn what_cannot_apply_is_refused_with_the_reason() {
	let reboot = record(&[("then", "reboot")]);
	assert!(refusal(&Target::Drivers, &reboot, None).is_some());
	assert!(refusal(&Target::Driver("ahci".into()), &reboot, None).is_some());
	assert!(refusal(&Target::Drivers, &record(&[("attempts", "0")]), None).is_some());
	assert_eq!(refusal(&Target::Services, &record(&[("attempts", "0"), ("then", "reboot")]), None), None);
	let shell = Target::Service("shell".into());
	let once = Some(ServiceStart { repeatable: false, replaced: false });
	assert_eq!(refusal(&shell, &reboot, once), None);
	assert!(refusal(&shell, &record(&[("then", "stop"), ("delay", "1s")]), once).is_some_and(|why| why.starts_with("delay")));
	for start in [ServiceStart { repeatable: true, replaced: false }, ServiceStart { repeatable: true, replaced: true }] {
		assert_eq!(refusal(&shell, &record(&[("delay", "1s")]), Some(start)), None);
	}
}

#[test]
fn a_delay_past_its_own_cap_is_named() {
	assert_eq!(conflict(&Kind::Service.shipped()), None);
	assert!(conflict(&Policy { delay: 120_000, ..Kind::Service.shipped() }).is_some_and(|why| why.contains("2min") && why.contains("1min")));
}

#[test]
fn every_target_has_a_key_of_its_own_in_the_namespace() {
	let keys = [Target::Services, Target::Drivers, Target::Service("tpm_service".into()), Target::Driver("ahci".into())].map(|target| target.key());
	assert_eq!(keys, ["service.restart.services", "service.restart.drivers", "service.restart.service.tpm_service", "service.restart.driver.ahci"]);
	assert!(UNHEALTHY_KEY.starts_with(NAMESPACE) && !keys.contains(&String::from(UNHEALTHY_KEY)));
}

#[test]
fn a_target_is_named_and_stored_under_one_text() {
	for (target, name) in [
		(Target::Services, "services"),
		(Target::Drivers, "drivers"),
		(Target::Service(String::from("config_service")), "service.config_service"),
		(Target::Driver(String::from("xhci")), "driver.xhci"),
	] {
		assert_eq!(target.name(), name);
		assert_eq!(Target::named(name), Some(target.clone()));
		assert_eq!(target.key(), format!("service.restart.{name}"));
	}
	for name in ["", "service", "unhealthy", "system.name", "Services"] {
		assert_eq!(Target::named(name), None, "{name}");
	}
}

#[test]
fn a_whole_policy_is_written_as_a_record_with_every_parameter() {
	for kind in [Kind::Service, Kind::Driver] {
		let record = Record::decode(&kind.shipped().text()).expect("it reads back");
		assert!(PARAMETERS.iter().all(|name| record.value(name).is_some()));
		assert_eq!(record.over(Policy { attempts: Attempts::Unlimited, delay: 1, backoff: 7, max_delay: 2, reset_after: 3, then: Then::Reboot }), kind.shipped());
	}
}
