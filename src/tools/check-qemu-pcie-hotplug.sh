#!/usr/bin/env bash
# check-qemu-pcie-hotplug.sh - a device plugged into a LIVE machine, and taken out of it again.
#
# WHAT NO HOST TEST CAN SHOW. The slot protocol's own tests drive a fake config space and the
# inventory's tests drive the table directly; both are about pieces. What this is about is the whole
# of it happening at once, on a machine that is already running: a port asserts, a kernel reads a
# slot, an inventory grows a row, a manager binds a driver to it - and then somebody asks for the
# device back, the driver is stopped, its claim is released, and only THEN does the slot go down.
#
# THE ORDER IS THE CLAIM. A removal that powered the slot off first would work just as well in a log
# that only counted the lines, and would be the surprise removal this whole path is defined against.
# So the lines are read IN ORDER, and the run fails if the slot goes down before the driver says it
# has let go.
#
# AND WHAT AN OPERATOR STORED ABOUT A DEVICE HOLDS WHILE IT IS AWAY. A device disabled, unplugged and plugged in again is
# the same device, and between the two ConfigService - which holds the preference - is killed and replaced. The device is
# bound by nothing until its records have been read, also where the replacement cannot read them yet: a development build
# leaves the stored tree unmapped for as long as a file stands beside it, and the device waits for as long as it does.
#
# IT BOOTS ITS OWN GUEST, in a state directory of its own, and takes it down.

SCRIPT_NAME=check-qemu-pcie-hotplug.sh
source "$(dirname "${BASH_SOURCE[0]}")/../../lib.sh"

# THE LAB GUEST IS THIS GATE'S OWN: `lab.sh` keeps its sockets and logs in the directory `LIBER_DEV_STATE` names and
# forwards a host port of its own, so a second lab gate beside this one boots, drives and reads a guest of its own -
# and a guest a person left up in `.build/boot` is neither reused nor touched.
LIBER_DEV_STATE="$(mktemp -d "${TMPDIR:-/tmp}/liber-lab.XXXXXX")"
export LIBER_DEV_STATE
BOOTED=0
cleanup() {
	if ((BOOTED)); then
		"$REPO_ROOT/lab.sh" quit >/dev/null 2>&1 || true
	fi
	rm -rf "$LIBER_DEV_STATE"
}
trap cleanup EXIT

if ! "$REPO_ROOT/lab.sh" sh uname >/dev/null 2>&1; then
	note "no instance is up - booting one"
	# IN THE DEVELOPMENT PROFILE THIS GATE DECLARES: `lab.sh boot` builds in its caller's, which under `verify.sh` is the
	# shipping one - and rebuilt the shared staging under the development steps running beside it (2026-11-01).
	LIBER_DEVELOPMENT=1 "$REPO_ROOT/lab.sh" boot >/dev/null || die "the guest did not boot"
	BOOTED=1
fi

# THE SLOT HAS TO BE THERE BEFORE ANYTHING IS PLUGGED INTO IT, and the boot says so: an empty slot is
# invisible otherwise, and a gate that plugged into a machine with no slot would report the kernel
# ignoring a device it was never told about.
"$REPO_ROOT/lab.sh" log "carries hot-plug slot" 2>/dev/null | grep -q . || die "this machine has no hot-plug slot - the fixture is missing from the profile"

# How many lines of the guest's log match a pattern, right now.
#
# COUNTED AND NOT MATCHED, and this is the difference between a gate and a gate that passes on
# yesterday's evidence. An instance that is already up has a log with every previous cycle in it, so
# "does a line matching this exist" is answered `yes` before anything is plugged in - and the whole
# run then passes in three seconds without a device having moved. What a step means is that a line
# ARRIVED, which is a count that GREW.
seen() {
	"$REPO_ROOT/lab.sh" log "$1" 2>/dev/null | grep -c . || true
}

# Wait for a new line to appear, or give up saying which one did not come.
await_line() {
	local needle="$1" what="$2" baseline="$3"
	for _ in $(seq 1 60); do
		if (($(seen "$needle") > baseline)); then
			return 0
		fi
		sleep 1
	done
	die "$what (waited for a new line matching: $needle)"
}

monitor() {
	"$REPO_ROOT/lab.sh" monitor "$1" >/dev/null 2>&1 || die "the monitor refused: $1"
}

# 1. PLUG. A virtio-serial function, because this system has a driver for one and the point is that a
#    driver BINDS - a device nothing can drive would prove the kernel noticed and nothing more.
arrived=$(seen "a device arrived in the slot behind")
bound=$(seen "DeviceManager: a device arrived on the bus")
monitor "device_add virtio-serial-pci,bus=hotplug0,id=liberhp"
await_line "a device arrived in the slot behind" "the kernel never noticed the device that was plugged in" "$arrived"
await_line "DeviceManager: a device arrived on the bus" "the kernel saw the arrival and nothing was told to bind it" "$bound"

# 2. ASK FOR IT BACK. `device_del` presses the attention button; it does NOT take the device out.
requested=$(seen "the removal of device .* was requested at the slot behind")
asked=$(seen "device was removed from the bus; stopping it")
landed=$(seen "the node is removed from the bus")
powered_down=$(seen "nothing holds the device .* powering the slot down")
emptied=$(seen "the slot behind .* is empty")
monitor "device_del liberhp"
await_line "the removal of device .* was requested at the slot behind" "the request never reached the kernel" "$requested"
await_line "device was removed from the bus; stopping it" "the driver was never asked to stop" "$asked"
await_line "the node is removed from the bus" "the binding never landed at removed" "$landed"
await_line "nothing holds the device .* powering the slot down" "the slot was never powered down, so the device is still in it" "$powered_down"
await_line "the slot behind .* is empty" "the port never took the device out" "$emptied"

# 3. AND THE ORDER, WHICH IS THE WHOLE CLAIM. Read the lines back and check that the slot went down
#    AFTER the driver let go. A run where they came the other way round is a surprise removal, and
#    every line above would be present for it.
# `lab log PATTERN` is a grep over the whole serial log, which is what "in order" needs: the tail
# the bare form prints is the last few lines and the first cycle's are long gone by then.
log="$("$REPO_ROOT/lab.sh" log "the node is removed from the bus\|powering the slot down" 2>/dev/null)"
stopped=$(grep -n "the node is removed from the bus" <<<"$log" | tail -n 1 | cut -d: -f1)
powered=$(grep -n "powering the slot down" <<<"$log" | tail -n 1 | cut -d: -f1)
[[ -n "$stopped" && -n "$powered" ]] || die "the two lines the order is about are not both in the log"
((stopped < powered)) || die "the slot was powered down at line $powered, before the driver let go at line $stopped - that is a surprise removal"

# 4. AND THE SLOT WORKS TWICE. A slot left powered down after a removal is a slot that works exactly
#    once, and nothing above would notice: every line of the first cycle is already in the log.
before=$(seen "a device arrived in the slot behind")
monitor "device_add virtio-serial-pci,bus=hotplug0,id=liberhp2"
await_line "a device arrived in the slot behind" "the slot took a device once and not twice - it was left powered down" "$before"
emptied=$(seen "the slot behind .* is empty")
monitor "device_del liberhp2"
await_line "the slot behind .* is empty" "the port never took the second device out" "$emptied"

# 5. A DISABLE STORED FOR THE DEVICE, over its absence and over ConfigService's death.
guest() {
	"$REPO_ROOT/lab.sh" sh "$@" || die "the guest's shell did not answer: $*"
}

# One field of the hot-plugged device's binding - the one behind the port, so not on bus 0 - out of `lsdev`.
field() {
	guest lsdev | python3 -c '
import re, sys
for line in sys.stdin:
	line = re.sub(r"\x1b\[[0-9;?]*[A-Za-z]", "", line).strip()
	if line.startswith("{index=") and ", artifact=" in line and not re.search(r", bus=0, ", line):
		print(re.search(r"[{ ]" + sys.argv[1] + r"=([^,}]*)", line)[1])
		sys.exit(0)
sys.exit("the listing has no binding behind the hot-plug port")' "$1"
}

await_state() {
	local state="$1" what="$2" found=""
	for _ in $(seq 1 60); do
		found="$(field state 2>/dev/null || true)"
		[[ "$found" == "$state" ]] && return 0
		sleep 1
	done
	die "$what (its state is '${found:-not listed}', not '$state')"
}

driver_online="driver.virtio-console: online"
unmapped="vol://system/libexec/config_service/config.tree.unmapped"

# `held` is what this round makes of the replacement's first read of its tree: `mapped`, or `unmapped` until the device
# has come back and has been left waiting.
policy_round() {
	local held="$1" id="liberpolicy-$1" row key before restarted
	before=$(seen "$driver_online")
	monitor "device_add virtio-serial-pci,bus=hotplug0,id=$id"
	await_line "$driver_online" "$held: the device was not bound when nothing was stored about it" "$before"
	await_state online "$held: the device was not listed online"
	row="$(field index)"
	key="device.policy.$(field bus).$(field dev).$(field func)"
	[[ "$(guest lsdev --disable "$row")" == *accepted* ]] || die "$held: the disable was not accepted"
	await_state disabled "$held: the disabled device did not stop"
	emptied=$(seen "the slot behind .* is empty")
	monitor "device_del $id"
	await_line "the slot behind .* is empty" "$held: the port never took the disabled device out" "$emptied"

	before=$(seen "$driver_online")
	restarted=$(seen "config_service.*restarted")
	local unread decided waiting read
	unread=$(seen "ConfigService: the stored tree could not be read")
	[[ "$held" == mapped ]] || guest write "$unmapped" held >/dev/null
	guest stop '!crash config_service' | grep -q CRASHED || die "$held: ConfigService was not killed"
	await_line "config_service.*restarted" "$held: ConfigService was not replaced" "$restarted"
	decided=$(seen "stays unbound - an operator disabled it and that is stored")
	waiting=$(seen "is not started yet: what is stored about its device cannot be read")
	monitor "device_add virtio-serial-pci,bus=hotplug0,id=$id"
	if [[ "$held" == unmapped ]]; then
		await_line "ConfigService: the stored tree could not be read" "$held: the replacement read a tree it was to find unmapped" "$unread"
		await_line "is not started yet: what is stored about its device cannot be read" "$held: the device's arrival did not wait for its records" "$waiting"
		[[ "$(field state)" == unbound && "$(field attempts)" == 0 ]] || die "$held: the waiting device is '$(field state)' after $(field attempts) attempt(s), not unbound after none"
		# AND AN OPERATOR'S RETRY IS NO PERMISSION EITHER: the device goes on waiting for its records.
		guest lsdev --retry "$row" >/dev/null
		sleep 2
		[[ "$(field state)" == unbound && "$(field attempts)" == 0 ]] || die "$held: a retry bound a device whose records had not been read"
		(($(seen "stays unbound - an operator disabled it and that is stored") == decided)) || die "$held: the device was decided before its records could be read"
		read=$(seen "ConfigService: the stored tree has been read")
		guest rm "$unmapped" >/dev/null
		await_line "ConfigService: the stored tree has been read" "$held: the replacement never read its tree once it could" "$read"
	fi
	await_line "stays unbound - an operator disabled it and that is stored" "$held: the returning device was not held by the stored disable" "$decided"
	await_state disabled "$held: the returning device is not listed disabled"
	(($(seen "$driver_online") == before)) || die "$held: the disabled device was bound when it came back"
	[[ "$(guest config "$key")" == *disabled* ]] || die "$held: $key is not held by the replacement"

	# LIFTED THROUGH THE REPLACEMENT, which removes the record, and the device binds.
	[[ "$(guest lsdev --enable "$(field index)")" == *accepted* ]] || die "$held: the enable was not accepted"
	[[ "$(guest config "$key")" == *"no such key"* ]] || die "$held: $key is still held after the enable"
	await_line "$driver_online" "$held: the enabled device was not bound" "$before"
	await_state online "$held: the enabled device was not listed online"
	emptied=$(seen "the slot behind .* is empty")
	monitor "device_del $id"
	await_line "the slot behind .* is empty" "$held: the port never took the device out at the end" "$emptied"
}

policy_round mapped
note "a disabled device came back after ConfigService was replaced, and stayed unbound until it was enabled through the replacement"
policy_round unmapped
note "and where the replacement could not read its tree the device waited, unbound and with no attempt spent, until it could"

note "a device was plugged into a live machine and bound, asked for and given back in that order, the slot took another one afterwards, and a stored disable held over its absence"
