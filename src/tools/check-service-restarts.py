#!/usr/bin/env python3
# check-service-restarts.py - what becomes of a service, a driver and the machine when one of them fails, on a booted
# system: the restart policies end to end, each boot a cold one from this gate's own system disk. On x86_64 every way of
# failing there is below; on an emulated port, where one boot takes minutes, one machine goes through what the machine itself
# has a part in: a start and a driver that fail as it comes up, a crash loop and a restart its policy asks for. And a second
# is given back a device that was turned off, with another ConfigService than the one that was told so.
#
# THE FAULTS ARE WORDS a development build carries out (`service_manager/faults.rs`, `device_manager/faults.rs`): those the
# harness names for the boot over fw_cfg, which hold from the first service on, and those `stop '!drill ...'` brings to a
# running system. Every one is something a kernel, a service or a loader could have done; what comes of it is decided by
# the code a shipping build runs.
#
# THE ORACLE IS THE GUEST'S OWN CLOCK. `trace` has ServiceManager and DeviceManager write down every step of every start
# with its tick, a hundred to the second, so a delay is compared with the tick of the failure it is counted from and a
# number of launches is counted rather than guessed at from what the console happened to show. `alive` has ServiceManager
# asked the hardware watchdog's question over and over, and says how late the latest answer was: nothing it is made to wait
# for here may hold that up. And in the boots with a hardware watchdog armed QEMU's own run state is read as well, which an
# expiry stops for good.
#
# WHAT EACH BOOT SHOWS is written with it below, in `BOOTS`.
#
# usage: check-service-restarts.py [--arch ARCH] [--list] [--no-build] [--keep] [BOOT ...]
#        (default: x86_64, every boot of the architecture, in order)

import contextlib
import importlib.util
import json
import os
import pathlib
import re
import shutil
import signal
import socket
import subprocess
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
SRC = os.path.dirname(HERE)
sys.path.insert(0, os.path.join(SRC, 'harness'))
import lab  # noqa: E402

_spec = importlib.util.spec_from_file_location('tickless', os.path.join(HERE, 'check-tickless-idle.py'))
tickless = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(tickless)
GateError = tickless.GateError

GATE = 'service-restarts'
TARGET = 'x86_64'
# How much longer an emulated port is waited for. THE GUEST'S OWN DELAYS ARE NOT STRETCHED: none may begin early anywhere.
PORT_SCALE = 10
scale = 1
# The guest's clock runs at a hundred ticks a second. How far past the tick it is due a start may begin: the pass it is made
# in may be loading a program first, which for one that comes with the boot takes up to a fifth of a second, twice.
SLACK = 40
# How late `alive` may be answered: far inside the two seconds these boots have the hardware's service allow.
LATE = 60
# AND ON AN EMULATED PORT inside the fifteen seconds between two questions of that service as it ships. ServiceManager is
# held up by nothing it waits for there: its answer waits for the core. A woken thread runs where it was woken, which keeps
# every program on one core, and the kernel of these boots - built without optimisation, and emulated - maps a module in one
# call of up to two seconds that nothing interrupts. Five and ten seconds late were measured as the machine comes up. A
# question answered too late costs that service one of the four its timer lasts for, so the restarted boot has it armed.
PORT_LATE = 1500
# A start's own time, on the machine the bounds were written for - from its beginning, which a program's loading puts a
# little before the tick it is written down as launched at.
START = 1500
LOADING = 30
SHIPPED = [100, 200, 400, 800, 1600]
WATCHDOG = ['-device', 'i6300esb']
# The functions whose drivers are killed here.
FUNCTIONS = {'hda': '8086:2668'}
CONFIG_TREE = 'vol://system/libexec/config_service/config.tree'
# A service that can be started again, lost until a policy of one attempt is spent.
TYPEC_SPENT = 'fail=typec_service:1:killed crash=typec_service'


def note(message):
	print(f'{GATE}: {message}', flush=True)


def need(holds, what):
	if not holds:
		raise GateError(what)


# ------------------------------------------------------------------ one boot

DRILL = re.compile(r'drill: (\d+) (\S+) (.*)$')


class Event:
	def __init__(self, tick, source, what):
		self.tick = tick
		self.source = source
		self.what = what

	def __repr__(self):
		return f'{self.tick} {self.source} {self.what}'


class Guest:
	def __init__(self, work, label, disk, words, extra=(), env=None):
		self.label = label
		self.made = (work, label, disk, words, extra, env)
		self.state = tickless.guest_state(f'{GATE}-{label}')
		self.serial_path = os.path.join(self.state, 'serial.sock')
		self.log_path = os.path.join(work, f'{label}.log')
		self.data = bytearray()
		self.lock = threading.Lock()
		self.ended = False
		drill = os.path.join(self.state, 'drill')
		with open(drill, 'w', encoding='ascii') as out:
			out.write(' '.join(words.split()))
		arguments = ['-fw_cfg', f'name=opt/org.libersystem/drill,file={drill}', *extra]
		run = dict(os.environ, LIBER_DEVELOPMENT='1', DEV_PROFILE='1', COLD='1', SERIAL=f'unix:{self.serial_path},server', SMP='4', LIBER_RUN_MODE='development', LIBER_DEV_STATE=self.state, HOSTFWD_PORT=lab.free_port(), QEMU_EXTRA=' '.join(arguments), WATCHDOG_ACTION='pause')
		run.pop('RUN_DISK', None)
		if disk:
			run['RUN_DISK'] = disk
		if TARGET != 'x86_64':
			# A PORT'S ORDINARY MEDIUM IS PAIRED WITH NO VOLUME, and the system would run from a copy in memory that forgets.
			run.update(UEFI='1', SYSTEM_DISK='nvme')
		run.update(env or {})
		self.runner_log = open(os.path.join(work, f'{label}-runner.log'), 'wb')
		self.log = open(self.log_path, 'wb')
		kernel = os.path.join(lab.BUILD_ROOT, 'cargo', 'kernel', tickless.TRIPLES[TARGET], 'debug', 'kernel')
		self.process = subprocess.Popen(['bash', 'harness/qemu-run.sh', TARGET, kernel], cwd=SRC, env=run, stdout=self.runner_log, stderr=self.runner_log, start_new_session=True)
		self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
		end = time.monotonic() + 300
		while True:
			try:
				self.sock.connect(self.serial_path)
				break
			except OSError:
				if self.process.poll() is not None or time.monotonic() > end:
					self.close()
					raise GateError(f'{label}: the guest never opened its serial line (see {self.runner_log.name})') from None
				time.sleep(0.2)
		self.reader = threading.Thread(target=self.read, daemon=True)
		self.reader.start()
		lab.CHANNEL_OVERRIDE = os.path.join(self.state, 'dev-channel.sock')
		lab.QMP_OVERRIDE = os.path.join(self.state, 'qemu-qmp.sock')
		lab.MON_OVERRIDE = os.path.join(self.state, 'qemu-monitor.sock')
		self.lab = lab.LabGuest(60 * scale)

	# THE SERIAL LINE IS READ ALL THE TIME, whatever this gate is waiting for: a line nobody reads stops the guest's writer.
	def read(self):
		while True:
			try:
				chunk = self.sock.recv(65536)
			except OSError:
				chunk = b''
			if not chunk:
				self.ended = True
				return
			with self.lock:
				self.data += chunk
				self.log.write(chunk)
				self.log.flush()

	def size(self):
		with self.lock:
			return len(self.data)

	def lines(self, since=0):
		with self.lock:
			text = lab.strip_ansi(bytes(self.data[since:]))
		return [line.strip('\r') for line in text.decode(errors='replace').split('\n')[:-1]]

	def events(self, since=0):
		found = (DRILL.search(line) for line in self.lines(since))
		return [Event(int(match.group(1)), match.group(2), match.group(3).strip()) for match in found if match]

	def wait(self, holds, timeout, what, since=0):
		timeout *= scale
		end = time.monotonic() + timeout
		while True:
			answer = holds()
			if answer:
				return answer
			if self.process.poll() is not None or self.ended:
				answer = holds()
				if answer:
					return answer
				raise GateError(f'{what}: the guest is gone')
			if time.monotonic() > end:
				last = '\n    '.join(repr(event) for event in self.events(since)[-25:])
				raise GateError(f'{what}: not within {timeout:.0f} s; the last events are\n    {last}')
			time.sleep(0.05)

	# The first event of `source` that `what` begins, after `since` in the log.
	def event(self, source, what, timeout=60, since=0, count=1):
		def found():
			hits = [event for event in self.events(since) if event.source == source and event.what.startswith(what)]
			return hits[count - 1] if len(hits) >= count else None
		return self.wait(found, timeout, f'{self.label}: {source} {what}' + (f' ({count} times)' if count > 1 else ''), since)

	def line(self, needle, timeout=60, since=0):
		return self.wait(lambda: next((line for line in self.lines(since) if needle in line), None), timeout, f'{self.label}: the line "{needle}"', since)

	def told(self, needle, since=0):
		return [line for line in self.lines(since) if needle in line]

	# UNTIL TOOLS CAN BE RUN: the shell is up, and the development agent launches one.
	def to_shell(self, timeout=150, since=0):
		self.event('shell', 'ready', timeout, since)
		end = time.monotonic() + 60 * scale
		while True:
			with contextlib.suppress(SystemExit, OSError), open(os.devnull, 'w') as quiet, contextlib.redirect_stderr(quiet), contextlib.redirect_stdout(quiet):
				if self.lab.launch('date', '', 'vol://system', 10 * scale):
					self.output(20)
					return
			need(time.monotonic() < end, f'{self.label}: the development agent launched nothing')
			time.sleep(0.5)

	def output(self, timeout):
		out = ''
		timeout *= scale
		end = time.monotonic() + timeout
		while time.monotonic() < end:
			text, over = self.lab.launch_output(max(end - time.monotonic(), 1))
			out += text or ''
			if over or text is None:
				return out
			time.sleep(0.03)
		raise GateError(f'{self.label}: a tool had not finished within {timeout} s; it said\n{out}')

	# ONE TOOL, launched through PermissionManager as the shell launches it, and what it printed.
	def run(self, command, timeout=60):
		name, _, arguments = command.partition(' ')
		self.begin(name, arguments, timeout)
		return self.output(timeout)

	def begin(self, name, arguments='', timeout=60):
		try:
			started = self.lab.launch(name, arguments, 'vol://system', timeout * scale)
		except SystemExit as error:
			raise GateError(f'{self.label}: `{name} {arguments}` could not be asked for: {error}') from None
		need(started, f'{self.label}: `{name} {arguments}` was not launched')

	# What the launch was refused with, 0 where it was not.
	def refusal(self, name, arguments='', timeout=60):
		return self.lab.launch_status(name, arguments, 'vol://system', timeout)

	# A LINE TYPED AT THE SERIAL SHELL, for what a tool launched by itself cannot show.
	def type(self, line):
		self.sock.sendall(line.encode() + b'\r')

	# WHAT A PROGRAM THAT OWNS THE SCREEN DREW, and the keys it is given.
	def drew(self, needle, since, timeout=60):
		def seen():
			with self.lock:
				return needle in lab.strip_ansi(bytes(self.data[since:])).decode(errors='replace')
		self.wait(seen, timeout, f'{self.label}: "{needle}" on the screen', since)

	def keys(self, sequence):
		self.sock.sendall(sequence)

	def drill(self, words):
		said = self.run(f'stop !drill {" ".join(words.split())}')
		need('DRILL' in said, f'{self.label}: the drill `{words}` was not taken: {said}')

	def show(self, name=''):
		said = self.run(f'restartctl show {name} --json-min'.replace('  ', ' '))
		try:
			return json.loads(said)
		except ValueError:
			raise GateError(f'{self.label}: `restartctl show {name} --json-min` printed no JSON:\n{said}') from None

	def service(self, name):
		rows = self.show(name)['services']['rows']
		need(len(rows) == 1, f'{self.label}: one row was wanted for {name}: {rows}')
		return rows[0]

	def change(self, arguments, outcome='stored and in force'):
		said = self.run(f'restartctl {arguments}')
		need(outcome in said, f'{self.label}: `restartctl {arguments}` did not say "{outcome}": {said}')
		return said

	# HOW LATE `alive` WAS EVER ANSWERED since it was last asked, and that it was asked at all.
	def alive(self, since=0, asked=True):
		if asked:
			since = self.size()
			self.drill('alive?')
		told = self.event('alive', '', 30, since).what
		answers, late = (int(number) for number in re.findall(r'\d+', told))
		allowed = LATE if TARGET == 'x86_64' else PORT_LATE
		need(answers > 0 and late <= allowed, f'{self.label}: `alive` was answered {answers} times and once {late} ticks late, where {allowed} are allowed')
		return answers, late

	# HOW MANY BOOTS IN A ROW the tree says were not healthy.
	def stored_count(self):
		said = self.run('config service.restart.unhealthy')
		found = re.findall(r'\d+', said.replace('service.restart.unhealthy', ''))
		return int(found[0]) if found else None

	def kill_driver(self, name):
		need(self.lab.kill_driver(FUNCTIONS[name], 30), f'{self.label}: the driver {name} was not killed')

	# ONE LINE FOR QEMU'S MONITOR, which says what it refuses in prose.
	def monitor(self, command):
		answer = self.lab.monitor(command, 30)
		need(answer is not None and 'rror' not in answer, f'{self.label}: the monitor refused `{command}`: {answer}')

	def running(self):
		state = self.lab.run_state()
		need(state == 'running', f'{self.label}: the machine is {state} - the hardware watchdog ran out')

	def gone(self, timeout=120):
		end = time.monotonic() + timeout * scale
		while self.process.poll() is None:
			need(time.monotonic() < end, f'{self.label}: the machine did not go down')
			time.sleep(0.2)

	def off(self):
		self.begin('stop', '!drill poweroff')
		self.gone()

	# QEMU'S OWN REPORTS, which are to be listened to before the machine ends, and what they say ended it: `guest-reset` for
	# one that restarts, `guest-shutdown` for one that goes off. A port's QEMU runs with `-no-reboot`, so a restart ends it.
	def reports(self):
		told = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
		told.connect(lab.QMP_OVERRIDE)
		told.sendall(b'{"execute": "qmp_capabilities"}\n')
		return told

	def ended_by(self, reports):
		self.gone()
		reports.settimeout(20)
		said = b''
		while chunk := reports.recv(65536):
			said += chunk
		return next((event['data']['reason'] for event in map(json.loads, said.splitlines()) if event.get('event') == 'SHUTDOWN'), None)

	# THE SAME MACHINE STARTED AGAIN: its disk as it was left, its faults and its devices.
	def again(self):
		work, label, *rest = self.made
		return Guest(work, f'{label}-again', *rest)

	def close(self):
		with contextlib.suppress(OSError, subprocess.TimeoutExpired):
			os.killpg(self.process.pid, signal.SIGTERM)
			self.process.wait(timeout=20)
		if self.process.poll() is None:
			with contextlib.suppress(OSError):
				os.killpg(self.process.pid, signal.SIGKILL)
			self.process.wait()
		with contextlib.suppress(OSError):
			self.sock.close()
		lab.CHANNEL_OVERRIDE = lab.QMP_OVERRIDE = lab.MON_OVERRIDE = None
		self.runner_log.close()
		shutil.rmtree(self.state, ignore_errors=True)


# ------------------------------------------------------------------ what is asked of the events

def of(events, source, what=''):
	return [event for event in events if event.source == source and event.what.startswith(what)]


def steps(events, source):
	return [event.what.split(' ')[0] for event in events if event.source == source]


# THE RETRIES OF `source`: each launch after a failure, by how long after it, against the delays its policy gives.
def retried(events, source, delays, what):
	waits = []
	for at, failure in enumerate(events):
		if failure.source == source and failure.what.split(' ')[0] in ('failed', 'crashed'):
			after = of(events[at:], source, 'launched')
			if after:
				waits.append(after[0].tick - failure.tick)
	need(len(waits) == len(delays) and all(delay <= wait <= delay + SLACK * scale for wait, delay in zip(waits, delays)), f'{what}: {source} was launched again {waits} ticks after its failures, and {delays} were wanted')


def given_up_in_time(launched, failed):
	return START - LOADING <= failed.tick - launched.tick <= START + SLACK


def before(events, first, second, what):
	need(first is not None and second is not None and events.index(first) < events.index(second), f'{what}: {first} did not come before {second}')


# ------------------------------------------------------------------ the boots

BOOTS = []
ANEW = 'anew'


# `disk` is whether the boot runs from the system disk these boots share, or from a volume in memory - or from that disk
# made ANEW, for a boot that counts the ones before it, or follows one that left the disk broken.
# `port` is the boot an emulated port is given, which x86_64 has in parts.
def boot(words, disk=True, extra=(), env=None, port=False):
	def add(function):
		BOOTS.append((function.__name__.replace('_', '-'), function, words, disk, extra, env, port))
		return function
	return add


# THE DEVICE MANAGER STOPS BEFORE THE LAST PROBE CONNECTION IT OWES, with the driver of the disk the system is on running
# under it. One failure, at the start's own deadline; no disk it reported is used, nothing that needs one is started, and
# the next one binds the same disk - so the driver of the first is gone and its claim with it. And every `alive` meanwhile
# is answered in time, long before there is a watchdog service to ask it.
#
# Then the settings the later boots start under, and what no setting may be.
@boot('trace alive fail=device_manager:1:last')
def first_boot(guest):
	guest.to_shell()
	events = guest.events()
	manager = [event for event in events if event.source == 'device_manager']
	need(steps(events, 'device_manager')[:7] == ['launched', 'reported', 'failed', 'gone', 'launched', 'reported', 'ready'], f'the device manager did not fail once and come up: {manager}')
	launched, _, failed = manager[:3]
	need(given_up_in_time(launched, failed), f'the device manager was given up {failed.tick - launched.tick} ticks after its launch and not at its deadline of {START}')
	retried(events, 'device_manager', [100], 'the device manager')
	ready = of(events, 'device_manager', 'ready')[0]
	early = [event for event in events[:events.index(ready)] if event.what.startswith('launched') and event.source not in ('log_service', 'device_manager', 'ram_storage', 'tmp_storage')]
	need(not early, f'something was started before the device manager was up: {early}')
	disks = of(events, 'driver.virtio_blk', 'bound')
	need(any(event.tick < failed.tick for event in disks) and any(event.tick > failed.tick for event in disks), f'the boot disk was not bound by both device managers: {disks}')
	need(guest.told('supervisor: device_manager its driver subtree was killed with it'), 'the first device manager left its drivers behind')
	guest.alive()
	# WHAT IS REFUSED, and changes nothing.
	for arguments, why in (('set --services attempts many', 'attempts'), ('set --service no_such_service attempts 3', 'there is no such service'), ('set --driver no_such_driver attempts 3', 'there is no such driver'), ('set --service input_service attempts 3', 'refused'), ('set --services delay 2m', 'refused')):
		said = guest.run(f'restartctl {arguments}')
		need(why in said and 'in force' not in said, f'`restartctl {arguments}` was to be refused for "{why}": {said}')
	for pair in ('service.restart.services attempts=1', 'service.restart.unhealthy 0'):
		said = guest.run(f'set {pair}')
		need('ok' not in said.split(), f'an ordinary write reached the restart settings: `set {pair}` said {said}')
	need(guest.show()['stored']['overrides'] == {}, 'something of what was refused is stored')
	guest.change('set --service tpm_service delay 3s')
	for pair in ('watchdog.enabled on', 'watchdog.device i6300esb', 'watchdog.timeout-ms 15000', 'watchdog.period-ms 4000', 'watchdog.deadline-ms 2000'):
		need('ok' in guest.run(f'set {pair}').split(), f'`set {pair}` was refused')
	guest.off()


# STARTS THAT FAIL BEFORE THE SETTINGS ARE READ go by the ones the system ships with, whatever is stored: the TPM's service
# waits one second here and not the three its record says, and its one attempt is still spent once the record holds.
# Nothing that writes - the journal, the configuration, any other service - is begun before the image component has said
# what it found, however long that takes. And one whose first instance ends after two of the messages it owes brings none of
# its disks.
@boot('trace alive fail=log_service:1:killed fail=device_manager:1:dies:2 fail=tpm_service:1:killed fail=hibernation_service:1:half')
def early_failures(guest):
	guest.to_shell()
	events = guest.events()
	retried(events, 'log_service', [100], 'the first service of all')
	retried(events, 'device_manager', [100], 'a device manager that went in the middle')
	retried(events, 'tpm_service', [100], 'a service that failed before its settings were read')
	retried(events, 'hibernation_service', [100], 'the image component')
	before(events, of(events, 'log_service', 'ready')[0], of(events, 'device_manager', 'launched')[0], 'a dependent waits for a service that is tried again')
	verdict = of(events, 'restore', 'verdict')
	need(len(verdict) == 1, f'the boot was let go on {len(verdict)} times')
	held = events[:events.index(verdict[0])]
	started = {event.source for event in held if event.what.startswith('launched')}
	need(started == {'log_service', 'device_manager', 'storage_service', 'process_service', 'tpm_service', 'hibernation_service'}, f'before the verdict on the image these were started: {started}')
	early = [event for event in held if event.source in ('guard', 'settings') or (event.source == 'journal' and event.what == 'handed over')]
	need(not early and of(events, 'journal', 'handed over'), f'before the verdict there was something that writes: {early}')
	need(of(events, 'settings', 'loaded'), 'the settings were never read')
	row = guest.service('tpm_service')
	need(row['spent'] == 1 and 'delay=3s' in row['policy'], f'the stored delay holds and the attempt made before it is spent: {row}')
	# The later boots have this disk too, and say what is stored on it.
	guest.change('reset tpm_service')
	guest.alive()
	guest.running()
	guest.off()


# WHAT CANNOT SUCCEED IS NOT TRIED AGAIN, and what may is. The image component's program is not on the volume: one failure
# and it stays failed, and the boot goes on without it. The bond store's memory is refused twice: two retries. The session
# service, which the operator's roots of others wait behind, fails between the font catalogue and PermissionManager - and
# the catalogue's admin end, which there is one of, reaches PermissionManager all the same.
#
# Then the same two kinds of failure on a replacement and on an operator's start, each counted once.
@boot('trace alive fail=hibernation_service:1:missing fail=bluetooth_bond_store:2:refused fail=session_service:4:killed fail=device_service:1:half', extra=WATCHDOG)
def what_is_tried_again(guest):
	guest.to_shell()
	events = guest.events()
	need(steps(events, 'hibernation_service')[-3:] == ['refused', 'over', 'gone'] and len(of(events, 'hibernation_service', 'launched')) == 1, f'a program that is not there was tried again: {of(events, "hibernation_service")}')
	need(len(of(events, 'restore', 'verdict')) == 1, 'the boot did not go on without the image component')
	retried(events, 'bluetooth_bond_store', [100, 200], 'a start refused for want of memory')
	retried(events, 'session_service', [100, 200, 400, 800], 'the session service')
	retried(events, 'device_service', [100], 'a start that ended with half of its roles')
	catalogue, manager = of(events, 'font_catalogue', 'ready')[0], of(events, 'permission_manager', 'launched')
	before(events, catalogue, of(events, 'session_service', 'launched')[-1], 'the retry between the catalogue and PermissionManager')
	need(len(manager) == 1, f'PermissionManager was started {len(manager)} times')
	said = guest.run('lsfont --rescan')
	need('refused' not in said and 'no answer' not in said, f'the font catalogue does not take its operator\'s verb: {said}')
	# AN OPERATOR'S START of what could not be started: no late verdict comes of it.
	need('started' in guest.run('start hibernation_service'), 'the image component, whose program is there now, was not started')
	need(len(of(guest.events(), 'restore', 'verdict')) == 1, 'the image was judged again long after the boot went on')
	# A REPLACEMENT THAT FAILS TOO is counted for itself.
	mark = guest.size()
	guest.drill('fail=device_service:1:killed crash=device_service')
	guest.event('device_service', 'ready', 30, mark)
	events = guest.events(mark)
	need(steps(events, 'device_service') == ['crashed', 'gone', 'launched', 'launcher', 'preparing', 'releasing', 'released', 'failed', 'gone', 'launched', 'launcher', 'preparing', 'releasing', 'released', 'ready'], f'a crash and a failed replacement: {steps(events, "device_service")}')
	row = guest.service('device_service')
	need(row['spent'] >= 2 and row['state'] == 'running', f'two retries were made: {row}')
	# AND AN OPERATOR'S START THAT FAILS says so and is not made again.
	need('stopped' in guest.run('stop typec_service'), 'typec_service was not stopped')
	guest.drill('fail=typec_service:1:killed')
	mark = guest.size()
	said = guest.run('start typec_service')
	need('started' not in said, f'a start that failed was called one that did not: {said}')
	need(guest.told('ServiceManager: typec_service: FAILED to start', mark), 'a start that failed was not said to have')
	guest.event('typec_service', 'launched', 30, mark, count=2)
	guest.event('typec_service', 'ready', 30, mark)
	guest.alive()
	guest.running()
	guest.off()


# ONE THAT WAS GIVEN WHAT CANNOT BE GIVEN TWICE has the one attempt, and its policy's `then` at once: the input service has
# taken the queues' only consumer ends by the time it is killed. Whatever needs it stays down, the shell with it.
def once_only(guest, name):
	guest.event(name, 'over', 120)
	time.sleep(3)
	events = guest.events()
	need(len(of(events, name, 'launched')) == 1 and len(of(events, name, 'failed')) == 1, f'{name} was handed a second time what there is one of: {of(events, name)}')
	need(not of(events, 'shell', 'launched'), f'the shell was started without {name}')
	need(not guest.told('orderly reboot'), f'{name} restarted the machine under the shipped policy')
	guest.alive(asked=False)


@boot('trace alive @3500/alive? fail=input_service:1:killed fail=session_service:1:rights')
def handed_over_once(guest):
	once_only(guest, 'input_service')
	# ITS OWN ENDPOINT WITHOUT THE RIGHT TO READ IT is found out by the service, which goes at once: refused, and no more.
	events = guest.events()
	need(steps(events, 'session_service')[-3:] in (['refused', 'over', 'gone'], ['failed', 'over', 'gone']) and len(of(events, 'session_service', 'launched')) == 1, f'an endpoint that can never work was handed out again: {of(events, "session_service")}')


@boot('trace alive @4500/alive? fail=console_service:1:killed')
def console_handed_over_once(guest):
	once_only(guest, 'console_service')


@boot('trace alive @1000/alive? fail=log_service:1:rights')
def nothing_to_stand_on(guest):
	guest.event('log_service', 'gone', 60)
	guest.alive(asked=False)
	events = guest.events()
	need(not of(events, 'log_service', 'ready') and len(of(events, 'log_service', 'launched')) == 1, f'the first service was called up, or tried again: {of(events, "log_service")}')
	need(not [event for event in events if event.what.startswith('launched') and event.source in ('device_manager', 'storage_service', 'process_service')], 'something was started that needs it')


# PERMISSIONMANAGER GOES SILENT AFTER THE SECOND of the nine messages it owes: one failure at the start's own deadline, no
# second one, and nothing it has handed over is used.
@boot('trace alive permission_manager.failed@200/alive? fail=permission_manager:1:stalls:2')
def silent_among_its_proofs(guest):
	guest.event('permission_manager', 'gone', 150)
	guest.alive(asked=False)
	events = guest.events()
	launched, failed = of(events, 'permission_manager', 'launched'), of(events, 'permission_manager', 'failed')
	need(len(launched) == 1 and len(failed) == 1 and given_up_in_time(launched[0], failed[0]), f'one start, given up at its deadline: {launched} {failed}')
	need(not of(events, 'permission_manager', 'ready') and not of(events, 'shell', 'launched') and not of(events, 'console_service', 'launched'), 'something went on without its proofs')


# WHAT A START STANDS ON IS STOPPED UNDER IT, between its report and its last proof: it is ended before that goes, it is
# never up, and nothing of it counts as a failure. And then the machine is shut down with the stopped ones pending.
@boot('trace alive fail=permission_manager:1:stalls:2 permission_manager.reported@50/stop=audio_service permission_manager.reported@400/alive? permission_manager.reported@500/poweroff')
def stopped_under_a_start(guest):
	guest.event('audio_service', 'gone', 150)
	guest.alive(asked=False)
	guest.gone()
	events = guest.events()
	before(events, of(events, 'permission_manager', 'gone')[0], of(events, 'audio_service', 'gone')[0], 'the start and what it stood on')
	need(not [event for event in events if event.source in ('permission_manager', 'audio_service') and event.what.split(' ')[0] in ('failed', 'refused', 'crashed', 'over', 'ready') and event.tick >= of(events, 'permission_manager', 'reported')[0].tick], 'a start that was cancelled counted for something')
	need(len(of(events, 'permission_manager', 'launched')) == 1, 'a start that was cancelled was made again')


# THE POWER GOES OFF WITH A START UNDER WAY AND ANOTHER DUE.
@boot('trace alive fail=permission_manager:1:stalls:2 fail=admin_service:9:killed permission_manager.reported@50/poweroff')
def off_under_a_start(guest):
	guest.event('permission_manager', 'gone', 150)
	guest.gone()
	events = guest.events()
	at = of(events, 'permission_manager', 'reported')[0].tick + 50
	late = [event for event in events if event.tick > at + 5 and event.what.split(' ')[0] in ('launched', 'ready', 'crashed', 'over')]
	need(not late, f'something was started, or given up, once the power was going: {late}')


# NO DISK AT ALL is an answer like any other: the device manager is up, its exchange complete and empty, and the system runs
# from the copy of its volume in memory. Each disk's driver had its three tries, within the boot's own window.
@boot('trace alive bind=virtio_blk:0:99 bind=nvme:0:99 bind=ahci:0:99', disk=False)
def no_disk(guest):
	guest.to_shell()
	events = guest.events()
	need(len(of(events, 'device_manager', 'launched')) == 1 and len(of(events, 'device_manager', 'ready')) == 1, 'a device manager with no disk was called one that failed')
	rows = [row for row in guest.show()['devices']['rows'] if row['artifact'] in ('virtio_blk', 'nvme', 'ahci')]
	need(rows and all(row['state'] != 'online' and row['spent'] == 3 for row in rows), f'the disks\' drivers were each to be tried three times: {rows}')
	need('error' not in guest.run('ls vol://system'), 'the volume in memory does not answer')
	guest.alive()
	guest.off()


# ------------------------------------------------------------------ a system that is up

# WHAT AN OPERATOR AND A PROGRAM SEE of a service that goes down under them, with the hardware watchdog armed: nothing here
# may cost the machine its service.
@boot('trace alive', extra=WATCHDOG)
def device_service_goes(guest):
	guest.to_shell()
	# A BOOT WITH NOTHING WRONG IN IT starts every service at the first try, and inside the time a boot is given.
	failed = [event for event in guest.events() if event.what.startswith('failed') and not event.source.startswith('driver.')]
	late = [line for line in guest.lines() if 'no interactive shell' in line]
	need(not failed and not late, f'a boot with nothing wrong in it did not come up at the first try, in time: {failed} {late}')
	guest.line('watchdog', 60)
	guest.change('set --drivers delay 20s max-delay 20s')
	guest.change('set --service device_service attempts 4 delay 3s backoff 1')
	# A DRIVER THAT IS WAITING, for the live rows to say something: the sound's.
	guest.kill_driver('hda')
	rows = {row['artifact']: row for row in guest.show()['devices']['rows']}
	need(any(row['state'] == 'backoff' and row['due-ms'] is not None and row['due-ms'] <= 20000 and 'delay=20s' in row['policy'] for name, row in rows.items() if 'hda' in name), f'the driver that was killed is not shown waiting: {rows}')
	# IT CRASHES, and `lsdev` is asked for while it is down: PermissionManager's connection is gone, it asks where the
	# service is, and the tool gets the next one's answer.
	mark = guest.size()
	guest.drill('crash=device_service')
	guest.event('device_service', 'crashed', 10, mark)
	said = guest.run('lsdev', 30)
	events = guest.events(mark)
	need(of(events, 'resolve', 'asked'), 'PermissionManager did not ask for the service it had lost')
	need('virtio' in said, f'`lsdev`, launched while the service was down, lists nothing: {said}')
	retried(events, 'device_service', [300], 'a crashed device service')
	# AND THE REPLACEMENT SAYS WHAT RUNS, as the device manager has it.
	listing = guest.show()
	waiting = [row for row in listing['devices']['rows'] if 'hda' in row['artifact']]
	need(listing['devices']['available'] and waiting and 'delay=20s' in waiting[0]['policy'], f'the replacement does not list the driver: {waiting}')
	# A FACTORY THAT STANDS STILL: the replacement is stopped the moment it is up. The question where it is ends at its
	# bound, and the launch with an answer.
	mark = guest.size()
	guest.drill('device_service.ready/stall=device_service crash=device_service')
	guest.event('device_service', 'ready', 20, mark)
	need(guest.refusal('lsdev', '', 60) != 0, '`lsdev` was launched without the service it asks')
	asked = of(guest.events(mark), 'resolve', 'asked')[-1]
	down = guest.event('resolve', 'down', 5, mark)
	need(down.tick - asked.tick <= START + SLACK, f'the question where the service is was held for {down.tick - asked.tick} ticks')
	guest.alive()
	guest.drill('resume=device_service')
	# SOMEBODY WHO ASKS FOR THE STATUS AND GOES WITHOUT IT.
	mark = guest.size()
	guest.drill('unread')
	guest.event('door', 'left with its answer unread', 10, mark)
	# IT IS GIVEN UP, and stays down. What it is shown as, by a tool that starts without it.
	guest.change('set --service device_service attempts 2 then stop')
	mark = guest.size()
	guest.drill('crash=device_service')
	guest.event('device_service', 'over', 30, mark)
	listing = guest.show()
	row = [row for row in listing['services']['rows'] if row['name'] == 'device_service'][0]
	need(row['state'] == 'failed' and row['due-ms'] is None and row['spent'] == 2 and 'attempts=2' in row['policy'], f'a service that was given up is shown as {row}')
	need(not listing['devices']['available'] and listing['stored']['available'], f'the rows only the lost service has are said to be there: {listing["devices"]}')
	text = guest.run('restartctl show')
	need('devices, as they run: unavailable' in text and re.search(r'device_service: failed, spent 2 of 2', text), f'the text does not say what is down: {text}')
	mark = guest.size()
	guest.type('restartctl show --json | grep device_service | wc')
	guest.wait(lambda: any(re.match(r'\s*[1-9]\d*\s+\d+\s+\d+', line) for line in guest.lines(mark)), 40, 'the listing through a pipeline', mark)
	mark = guest.size()
	guest.change('set --service device_service attempts 9')
	time.sleep(2)
	need(not of(guest.events(mark), 'device_service', 'launched'), 'a changed setting brought a service back that had been given up')
	guest.change('reset device_service')
	need('service.device_service' not in guest.show()['stored']['overrides'], 'the override that was taken back is still there')
	need(not of(guest.events(mark), 'device_service', 'launched'), 'a setting that was taken back brought a service back that had been given up')
	# THE OPERATOR BRINGS IT BACK, and its count begins afresh.
	need('started' in guest.run('start device_service'), 'the operator did not bring the device service back')
	need(guest.service('device_service')['spent'] == 0, 'an operator\'s start did not begin the count afresh')
	guest.alive()
	guest.running()
	guest.change('reset')
	guest.off()


# THE SETTINGS' OWN KEEPER IS LOST, before and after it holds: what is stored cannot be said then, what runs can, and an
# operator's change is refused rather than half made. And a write or a clear whose answer does not come in time is called
# uncertain, is not made a second time, and is found out by reading.
@boot('trace alive', extra=WATCHDOG)
def config_service_goes(guest):
	guest.to_shell()
	guest.change('set --service bluetooth_bond_store attempts 7')
	guest.change('set --service config_service attempts 1 delay 200ms')
	guest.event('guard', 'answered', 60, 0, 2)
	# A REPLACEMENT READS IT ALL AGAIN, and this boot is not counted twice.
	mark = guest.size()
	guest.drill('crash=config_service')
	guest.event('settings', 'loaded', 30, mark)
	time.sleep(1)
	need(not of(guest.events(mark), 'guard', 'counting'), 'the replacement of the configuration service had this boot counted twice')
	need(guest.service('bluetooth_bond_store')['policy'].startswith('attempts=7'), 'the replacement did not bring the stored override back')
	guest.change('set --service config_service reset-after 1s')
	# GIVEN UP.
	mark = guest.size()
	guest.drill('fail=config_service:1:killed crash=config_service')
	guest.event('config_service', 'over', 30, mark)
	listing = guest.show()
	rows = {row['name']: row for row in listing['services']['rows']}
	need(not listing['stored']['available'] and listing['devices']['available'], f'what is stored cannot be known: {listing["stored"]}')
	need(rows['config_service']['state'] == 'failed' and rows['config_service']['spent'] == 1 and rows['bluetooth_bond_store']['policy'].startswith('attempts=7'), f'the last policy in force is not shown, or the failure is not: {rows["config_service"]}')
	need('as stored: unavailable' in guest.run('restartctl show'), 'the text does not say that what is stored is unavailable')
	at = guest.size()
	guest.type('restartctl show --json | grep available | wc')
	guest.wait(lambda: any(re.match(r'\s*[1-9]\d*\s+\d+\s+\d+', line) for line in guest.lines(at)), 40, 'the listing through a pipeline', at)
	for arguments in ('set --service bluetooth_bond_store attempts 3', 'reset bluetooth_bond_store'):
		said = guest.run(f'restartctl {arguments}')
		need('in force' not in said and 'pending' not in said, f'a change was taken with nobody to store it: {said}')
	need(guest.service('bluetooth_bond_store')['policy'].startswith('attempts=7'), 'a refused change changed the policy')
	need('started' in guest.run('start config_service'), 'the operator did not bring the configuration service back')
	guest.event('settings', 'loaded', 30, at)
	need(guest.show()['stored']['overrides']['service.bluetooth_bond_store']['attempts'] == '7', 'the stored override is not shown again')
	# A WRITE IT DOES NOT ANSWER, for a change and for one taken back. Released once the read that settles it is waiting.
	for arguments, stored in (('set --service bluetooth_bond_store attempts 6', '6'), ('reset bluetooth_bond_store', None)):
		mark = guest.size()
		guest.drill('settings.writing/stall=config_service settings.uncertain@100/resume=config_service')
		said = guest.run(f'restartctl {arguments}', 60)
		guest.event('settings', 'uncertain', 30, mark)
		need('not known' in said, f'a write whose answer never came was called something else: {said}')
		guest.wait(lambda: (guest.show()['stored'].get('overrides', {}).get('service.bluetooth_bond_store') or {}).get('attempts') == stored and guest.service('bluetooth_bond_store')['policy'].startswith(f'attempts={stored or 5}'), 60, 'what is stored and what is in force to be the same', mark)
		need(len(of(guest.events(mark), 'settings', 'writing')) == 1, f'the write was made again: {of(guest.events(mark), "settings")}')
	# A CLEAR IT DOES NOT ANSWER keeps the count for the next boot, and is not asked for again.
	mark = guest.size()
	guest.drill('guard.clearing/stall=config_service guard.answered@100/resume=config_service')
	guest.change('set --services reset-after 5s')
	guest.event('guard', 'clearing', 60, mark)
	guest.event('guard', 'answered', 60, mark)
	time.sleep(8)
	need(len(of(guest.events(mark), 'guard', 'clearing')) == 1, 'a clear that was sent was sent again')
	guest.alive()
	guest.running()
	guest.change('reset')
	guest.change('reset config_service')
	guest.off()


# THE JOURNAL'S KEEPER, THE SLEEP'S IMAGE AND PROCESSSERVICE EACH HOLD SOMETHING UP while a retry falls due elsewhere: it is
# made on time, and nothing is written, answered or started twice.
@boot('trace alive', extra=WATCHDOG)
def others_hold_it_up(guest):
	guest.to_shell()
	guest.change('set --service device_service attempts unlimited delay 2s backoff 1')
	# THE JOURNAL. Its keeper stands still with a record sent to it, a retry falls due, and the write runs out: it is not made
	# again. Then the supervisor asks for its next connection while a tool's own question to the same service is waiting, and
	# each gets its own answer.
	mark = guest.size()
	guest.drill('journal.writing/stall=log_service journal.minting@500/resume=log_service crash=device_service')
	guest.event('device_service', 'ready', 20, mark)
	retried(guest.events(mark), 'device_service', [200], 'with the journal held up')
	guest.event('journal', 'lost', 30, mark)
	guest.event('journal', 'minting', 30, mark)
	guest.begin('log', '', 60)
	said = guest.output(60)
	need('device_service' in said, f'`log` did not get its own answer: {said[-600:]}')
	need(len(of(guest.events(mark), 'device_service', 'crashed')) == 1, 'one crash was called more')
	told = guest.wait(lambda: [line for line in guest.run('log').split('\n') if 'device_service' in line], 30, 'the journal of the crash')
	need(len([line for line in told if 'crashed' in line]) <= 1, f'a record whose write ran out was written again: {told}')
	mark = guest.size()
	guest.drill('crash=device_service')
	guest.event('device_service', 'ready', 20, mark)
	time.sleep(1)
	after = [line for line in guest.run('log').split('\n') if 'device_service' in line]
	need(len(after) > len(told), f'the journal did not go on after a write that ran out: {after}')
	# THE SAME AS IT IS GIVEN UP: what follows the last failure follows it once.
	guest.change('set --service device_service attempts 1 delay 200ms reset-after 1h')
	mark = guest.size()
	guest.drill('journal.writing/stall=log_service journal.minting@300/resume=log_service crash=device_service')
	guest.event('device_service', 'over', 20, mark)
	guest.event('journal', 'lost', 30, mark)
	time.sleep(4)
	need(len(of(guest.events(mark), 'device_service', 'over')) == 1, 'a service was given up twice')
	guest.change('set --service device_service attempts unlimited delay 2s')
	need('started' in guest.run('start device_service'), 'the operator did not bring the device service back')
	guest.alive()
	# THE SLEEP'S IMAGE: the question about it is not answered, and the status says so in its time - as a hibernation is
	# refused in its time, and is not begun by an answer that comes late.
	mark = guest.size()
	guest.drill('stall=hibernation_service crash=device_service')
	said = guest.run('sleepctl status', 40)
	need('hibernat' in said, f'the status is not whole: {said}')
	guest.event('device_service', 'ready', 20, mark)
	retried(guest.events(mark), 'device_service', [200], 'with the image\'s question held up')
	said = guest.run('sleepctl hibernate', 40)
	need('refused' in said, f'a hibernation nobody answers for was taken: {said}')
	guest.drill('resume=hibernation_service')
	time.sleep(3)
	need(not of(guest.events(mark), 'sleep'), 'a late answer began a sleep that had been refused')
	guest.alive()
	# THE LOADER. A start is taken back before its program was prepared: what ProcessService prepares after that is never
	# run. And the word that a program was let run is lost: one failure when it runs out, and the program that does run is
	# ended before the next one is begun.
	mark = guest.size()
	guest.drill('typec_service.launcher/stall=process_service typec_service.preparing@50/stop=typec_service typec_service.preparing@150/resume=process_service crash=typec_service')
	guest.event('typec_service', 'preparing', 20, mark)
	time.sleep(4)
	events = guest.events(mark)
	need(not of(events, 'typec_service', 'released') and not of(events, 'typec_service', 'ready') and not of(events, 'typec_service', 'failed'), f'a start that was taken back went on: {of(events, "typec_service")}')
	need('started' in guest.run('start typec_service'), 'a service that was stopped while it was starting could not be started')
	mark = guest.size()
	guest.drill('fail=typec_service:1:unheard crash=typec_service')
	guest.event('typec_service', 'ready', 60, mark)
	events = guest.events(mark)
	need(len(of(events, 'typec_service', 'failed')) == 1, f'a word that was lost was not one failure: {of(events, "typec_service")}')
	before(events, of(events, 'typec_service', 'gone')[-1], of(events, 'typec_service', 'launched')[-1], 'the one that ran and the one after it')
	guest.alive()
	guest.running()
	for name in ('device_service', 'typec_service'):
		guest.change(f'reset {name}')
	guest.off()


# THE WATCHDOG'S PROBE CRASHES and its replacement says nothing, while another service's retry falls due: that one is made
# on time, the probe is charged once and given up at its deadline, and nothing is said to have been mended.
@boot('trace alive', extra=WATCHDOG)
def silent_probe(guest):
	guest.to_shell()
	guest.change('set --services attempts 1')
	guest.change('set --service device_service delay 8s')
	mark = guest.size()
	guest.drill('fail=watchdog_probe:1:silent crash=watchdog_probe crash=device_service')
	guest.event('device_service', 'ready', 30, mark)
	guest.event('watchdog_probe', 'over', 60, mark)
	guest.event('watchdog_probe', 'gone', 20, mark)
	time.sleep(3)
	events = guest.events(mark)
	retried(events, 'device_service', [800], 'with a probe that says nothing')
	launched, failed = of(events, 'watchdog_probe', 'launched'), of(events, 'watchdog_probe', 'failed')
	need(len(launched) == 1 and len(failed) == 1 and given_up_in_time(launched[0], failed[0]), f'one replacement, given up at its deadline: {of(events, "watchdog_probe")}')
	need(not [line for line in guest.lines(mark) if 'watchdog_probe' in line and 'restarted' in line], 'a probe that never spoke was said to have been restarted')
	guest.alive()
	guest.running()
	guest.change('reset')
	guest.change('reset device_service')
	guest.off()


# A CRASH LOOP AGAINST THE CLOCK, and what an operator does to one: a stop while it waits, a limit lowered to what is
# spent, a delay that is changed.
@boot('trace alive', extra=WATCHDOG)
def crash_loop(guest):
	guest.to_shell()
	guest.change('set --service typec_service attempts 5 delay 1s backoff 2 max-delay 4s reset-after 10min')
	mark = guest.size()
	guest.drill('fail=typec_service:5:killed crash=typec_service')
	guest.event('typec_service', 'over', 60, mark)
	events = guest.events(mark)
	retried(events, 'typec_service', [100, 200, 400, 400, 400], 'a crash loop')
	said = len([line for line in guest.lines(mark) if not DRILL.search(line) and ('typec_service: FAILED to start' in line or 'typec_service crashed' in line)])
	need(said == 3, f'six failures in a row were said {said} times, where the first, the second and the fourth are')
	row = guest.service('typec_service')
	need(row['spent'] == 5 and row['state'] == 'failed', f'five retries were made: {row}')
	# UNLIMITED goes on past any count, and never faster than its longest wait.
	guest.drill('fail=typec_service:12:killed')
	guest.change('set --service typec_service attempts unlimited delay 200ms backoff 2 max-delay 1s')
	mark = guest.size()
	guest.run('start typec_service')
	guest.event('typec_service', 'ready', 90, mark)
	launches = of(guest.events(mark), 'typec_service', 'launched')
	gaps = [later.tick - earlier.tick for earlier, later in zip(launches, launches[1:])]
	need(len(launches) == 13 and all(100 <= gap <= 160 for gap in gaps[3:]), f'without a limit it was started {len(launches)} times, {gaps} ticks apart')
	# UP FOR LONG ENOUGH, its count begins afresh.
	guest.change('set --service typec_service reset-after 3s delay 1s max-delay 10s')
	time.sleep(4)
	need(guest.service('typec_service')['spent'] == 0, 'a service that has been up for long enough still has its failures')
	mark = guest.size()
	guest.drill('crash=typec_service')
	guest.event('typec_service', 'ready', 20, mark)
	retried(guest.events(mark), 'typec_service', [100], 'after it had been well')
	# A STOP WHILE IT WAITS is the end of it.
	guest.change('set --service typec_service reset-after 10min delay 4s')
	mark = guest.size()
	guest.drill('crash=typec_service')
	guest.event('typec_service', 'crashed', 10, mark)
	need('stopped' in guest.run('stop typec_service'), 'a service that waits was not stopped')
	time.sleep(5)
	need(not of(guest.events(mark), 'typec_service', 'launched'), 'a stopped service was started again')
	need('started' in guest.run('start typec_service'), 'the operator did not bring it back')
	# A CHANGED DELAY COUNTS FROM THE FAILURE, and a limit lowered to what is spent ends it without another launch.
	guest.change('set --service typec_service delay 30s max-delay 30s')
	mark = guest.size()
	guest.drill('crash=typec_service')
	guest.event('typec_service', 'crashed', 10, mark)
	guest.change('set --service typec_service delay 6s')
	guest.event('typec_service', 'ready', 20, mark)
	retried(guest.events(mark), 'typec_service', [600], 'a delay changed while it waited')
	guest.change('set --service typec_service delay 30s')
	mark = guest.size()
	guest.drill('crash=typec_service')
	guest.event('typec_service', 'crashed', 10, mark)
	guest.change('set --service typec_service attempts 1')
	guest.event('typec_service', 'over', 5, mark)
	time.sleep(1)
	events = guest.events(mark)
	need(not of(events, 'typec_service', 'launched') and len(of(events, 'typec_service', 'over')) == 1, f'a limit lowered to what was spent: {of(events, "typec_service")}')
	# A SERVICE THAT IS NOT REPLACED after it has been up is given up at its first crash.
	mark = guest.size()
	guest.drill('crash=spool_service')
	guest.event('spool_service', 'over', 10, mark)
	time.sleep(2)
	need(not of(guest.events(mark), 'spool_service', 'launched'), 'a service nobody can find again was replaced')
	# AND ONE WHOSE END IS NOT SEEN FOR A WHILE: the stop says so in its time, another's retry is not held up by it, and it
	# cannot be started until the old one is gone.
	guest.change('set --service midi_service delay 3s')
	mark = guest.size()
	guest.drill('linger=camera_service:900 crash=midi_service')
	said = guest.run('stop camera_service', 30)
	need('not all of it is down' in said, f'a stop whose service was still there said it was done: {said}')
	need('started' not in guest.run('start camera_service'), 'a service was started while the last one was still there')
	guest.event('midi_service', 'ready', 20, mark)
	retried(guest.events(mark), 'midi_service', [300], 'with another one not gone')
	guest.event('camera_service', 'gone', 30, mark)
	need('started' in guest.run('start camera_service'), 'a service could not be started once the last one was gone')
	guest.alive()
	guest.running()
	for name in ('typec_service', 'midi_service'):
		guest.change(f'reset {name}')
	guest.off()


# ------------------------------------------------------------------ drivers

# THE BINDS OF THE DEVICE AT `index` THAT FAILED, by what each wait was from the failure it follows, and that no bind came
# before its time.
def bound_again(events, source, index):
	mine = [event for event in events if event.source == source and event.what.endswith(f' at {index}')]
	waits, due, failed = [], None, None
	for event in mine:
		word = event.what.split(' ')[0]
		if word == 'failed':
			failed = int(event.what.split(' ')[1])
		elif word == 'waits':
			due = int(event.what.split(' ')[2])
			waits.append(due - failed)
		elif word == 'bound' and due is not None:
			need(event.tick >= due, f'{source} was bound at {event.tick}, and that was due at {due}: {mine}')
	return waits, [event for event in mine if event.what.startswith('bound')], [event for event in mine if event.what.startswith('failed')]


# DRIVERS THAT END AS THEY ARE STARTED, with what is shipped: three binds, the retries a tenth and two tenths of a second
# after the failure each follows, and no fourth. The device behind the development channel has a second driver that would
# take it, and it is not asked: the three were all there were.
@boot('trace alive bind=dev_channel:0:3', extra=WATCHDOG)
def drivers_that_never_live(guest):
	guest.event('shell', 'ready', 150)
	guest.event('driver.dev_channel', 'failed', 30, count=3)
	time.sleep(3)
	events = guest.events()
	index = of(events, 'driver.dev_channel', 'bound')[0].what.split(' at ')[1]
	waits, binds, failed = bound_again(events, 'driver.dev_channel', index)
	need(waits == [10, 20] and len(binds) == 3 and len(failed) == 3, f'three binds were wanted, a tenth and two tenths of a second after the failures: {waits}, {binds}, {failed}')
	others = [event for event in events if event.source.startswith('driver.') and event.source != 'driver.dev_channel' and event.what.endswith(f' at {index}')]
	need(not others, f'another driver was tried on a device whose binds were spent: {others}')
	guest.running()


# A DEVICE WHOSE ONE DRIVER NEVER LIVES, and what is changed then: under one name, for all, for a driver that is not here,
# and taken back.
@boot('trace alive bind=hda:0:3', extra=WATCHDOG)
def drivers_that_end(guest):
	guest.to_shell()
	events = guest.events()
	waits, binds, failed = bound_again(events, 'driver.hda', of(events, 'driver.hda', 'bound')[0].what.split(' at ')[1])
	need(waits == [10, 20] and len(binds) == 3 and len(failed) == 3, f'three binds of the one driver there is: {waits}, {binds}, {failed}')

	def rows(name):
		return [row for row in guest.show()['devices']['rows'] if row['artifact'].endswith(name)]
	row = rows('hda')[0]
	need(row['spent'] == 3 and row['state'] in ('failed', 'quarantined') and row['due-ms'] is None, f'a driver that was given up is shown as {row}')
	# THE SAME DRIVER UNDER TWO DISKS, the system's among them: a changed setting is the data disk's alone.
	disks = rows('virtio_blk')
	need(len(disks) >= 2, f'the system disk and a data disk were to have the same driver: {disks}')
	guest.change('set --drivers attempts 4')
	guest.change('set --driver virtio_blk delay 300ms')
	changed = rows('virtio_blk')
	fixed = [row for row in changed if row['exemption']]
	need(len(fixed) == 1 and not fixed[0]['policy'] and all(row['policy'].startswith('attempts=4') and 'delay=300ms' in row['policy'] for row in changed if row not in fixed) and len(changed) == len(disks), f'the setting is the data disk\'s and never the system disk\'s: {changed}')
	text = guest.run('restartctl show virtio_blk')
	need('attempts=4' in text and fixed[0]['exemption'] in text, f'the text shows other rows: {text}')
	# A DRIVER WITH NO DEVICE HERE, and an override that says what the default says already: both are stored and shown.
	guest.change('set --driver nvdimm attempts 3')
	guest.change('set --driver virtio_net attempts 4')
	overrides = guest.show()['stored']['overrides']
	need(overrides == {'driver.virtio_blk': {'delay': '300ms'}, 'driver.nvdimm': {'attempts': '3'}, 'driver.virtio_net': {'attempts': '4'}}, f'what is stored: {overrides}')
	text = guest.run('restartctl show')
	need(all(line in text for line in ('driver.nvdimm: attempts=3', 'driver.virtio_net: attempts=4', 'drivers: attempts=4')), f'the text does not show it: {text}')
	# A NAMED RESET FALLS BACK to the default that is configured, and one of the defaults to what is shipped - and takes no
	# override with it.
	guest.change('reset driver.virtio_blk')
	need(all('attempts=4' in row['policy'] and 'delay=100ms' in row['policy'] for row in rows('virtio_blk') if row['policy']), 'a driver whose override was taken back does not have the configured default')
	guest.change('reset')
	listing = guest.show()['stored']
	need(set(listing['overrides']) == {'driver.nvdimm', 'driver.virtio_net'} and listing['defaults']['drivers']['stored'] is None, f'the defaults were not taken back, or more was: {listing}')
	need(all('attempts=3' in row['policy'] for row in rows('virtio_blk') if row['policy']), 'the shipped limit does not hold again')
	# SO MANY OTHER KEYS that a whole listing of the tree does not fit an answer: the settings are read all the same.
	for number in range(40):
		need('ok' in guest.run(f'set filler.{"x" * 40}.{number} {"y" * 200}').split(), 'an unrelated key was not stored')
	need(set(guest.show()['stored']['overrides']) == {'driver.nvdimm', 'driver.virtio_net'}, 'the overrides are lost among the other keys')
	guest.change('set --drivers attempts 5')
	guest.alive()
	guest.running()
	guest.off()


# THEY ARE THERE AFTER A BOOT, with every other key; and a driver that waits is held to a limit that is lowered under it,
# once the device manager has said so and not before.
@boot('trace alive', extra=WATCHDOG)
def drivers_under_an_operator(guest):
	guest.to_shell()
	listing = guest.show()
	need(set(listing['stored']['overrides']) == {'driver.nvdimm', 'driver.virtio_net'} and listing['stored']['defaults']['drivers']['stored'] == {'attempts': '5'}, f'the settings did not outlive the boot: {listing["stored"]}')
	need(any('attempts=5' in row['policy'] for row in listing['devices']['rows']), f'the stored settings are not in force: {listing["devices"]}')
	need('driver.nvdimm: attempts=3' in guest.run('restartctl show'), 'the text does not show the override of a driver that is not here')

	def audio():
		return [row for row in guest.show('driver.hda')['devices']['rows']][0]
	guest.change('set --driver hda attempts 3 delay 15s max-delay 15s')
	# SPENT: the bind it was started with and one after it, and the next one waited for.
	guest.kill_driver('hda')
	guest.change('set --driver hda delay 100ms')
	guest.wait(lambda: audio()['state'] == 'online', 20, 'the first retry')
	guest.change('set --driver hda delay 15s')
	guest.kill_driver('hda')
	row = audio()
	need(row['spent'] == 2 and row['state'] == 'backoff' and row['due-ms'] <= 15000, f'one retry was made and the next is waited for: {row}')
	# THE DEVICE MANAGER DOES NOT READ ITS CONTROLS until the retry is all but due.
	mark = guest.size()
	guest.drill('drivers.delivered/stall=device_manager drivers.delivered@300/resume=device_manager')
	guest.change('set --driver hda attempts 2')
	events = guest.events(mark)
	need(of(events, 'drivers', 'confirmed')[0].tick - of(events, 'drivers', 'delivered')[0].tick >= 290, f'a change was called done before the device manager had said so: {of(events, "drivers")}')
	row = audio()
	need(row['state'] in ('failed', 'quarantined') and row['due-ms'] is None and row['spent'] == 2, f'the limit is what is spent, and the driver is shown as {row}')
	guest.alive()
	# AND WHERE ITS ANSWER DOES NOT COME: the change is stored and said to be pending, and is delivered again.
	mark = guest.size()
	guest.drill('drivers.delivered/stall=device_manager drivers.unconfirmed@200/resume=device_manager')
	guest.change('set --driver virtio_net attempts 2', 'application pending')
	guest.event('drivers', 'confirmed', 40, mark)
	need(len(of(guest.events(mark), 'settings', 'writing')) == 1, 'a change that was stored was stored again')
	need(guest.show()['stored']['overrides']['driver.virtio_net'] == {'attempts': '2'}, 'the change is not stored')
	need(not of(guest.events(mark), 'driver.hda', 'bound'), 'a driver that was given up was bound again')
	guest.alive()
	guest.running()
	for name in ('driver.hda', 'driver.nvdimm', 'driver.virtio_net', ''):
		guest.change(f'reset {name}'.strip())
	guest.off()


# A DRIVER'S RETRIES ARE NOT ENDED BY THE TIME ONE RECOVERY IS GIVEN, which is ten seconds here: one that is due after it
# is made when it is due, and one without a limit is made for as long as it takes, each no sooner than its wait. What was
# spent stays spent until the driver has been well for long enough, and then its next failure begins a count of its own.
@boot('trace alive bind=hda:2:9', extra=WATCHDOG)
def drivers_past_a_recovery(guest):
	guest.to_shell()

	def audio():
		return guest.show('driver.hda')['devices']['rows'][0]
	index = of(guest.events(), 'driver.hda', 'bound')[0].what.split(' at ')[1]
	# `failures` in a row, the first of them this kill, and the binds after them the last of which lives.
	def killed(failures, wait, spent):
		mark = guest.size()
		guest.kill_driver('hda')
		guest.wait(lambda: len(of(guest.events(mark), 'driver.hda', 'bound')) == failures and audio()['state'] == 'online', 20 + 3 * failures, f'the driver after {failures} failures', mark)
		waits, binds, failed = bound_again(guest.events(mark), 'driver.hda', index)
		need(waits == [wait] * failures and len(binds) == len(failed) == failures, f'{failures} binds, each {wait} ticks after a failure, were wanted: {waits}, {binds}, {failed}')
		need(audio()['spent'] == spent, f'{spent} binds are spent, and shown is {audio()}')
	guest.change('set --driver hda attempts 3 delay 12s backoff 1 max-delay 12s')
	killed(1, 1200, 2)
	guest.change('set --driver hda attempts unlimited delay 2s max-delay 2s')
	killed(10, 200, 12)
	guest.alive()
	guest.change('set --driver hda delay 200ms max-delay 200ms reset-after 5s')
	guest.wait(lambda: audio()['spent'] == 0, 20, 'the count to be cleared')
	killed(1, 20, 1)
	guest.running()
	guest.off()


# ------------------------------------------------------------------ a policy that restarts the machine

# RESTARTED BY A POLICY, three times and no fourth. The word below holds for every boot the machine makes of itself, so each
# of them loses the service the policy restarts it for; the count of boots that were not healthy is written before the
# service goes, and at the fourth the machine stays up and says why. Then the count's one write against a replaced
# configuration service, and what clears it.
@boot('trace alive guard.answered@300/crash=spool_service', disk=ANEW, extra=WATCHDOG)
def restarted_by_a_policy(guest):
	guest.to_shell()
	guest.event('spool_service', 'over', 60)
	need(guest.stored_count() == 1, f'this boot is not counted: {guest.stored_count()}')
	guest.change('set --service spool_service then reboot')
	guest.change('set --service typec_service attempts 1 then reboot')
	mark = guest.size()
	guest.drill(TYPEC_SPENT)
	guest.event('typec_service', 'over', 20, mark)
	for boots in (2, 3):
		guest.line('orderly reboot begins', 60, mark)
		mark = guest.size()
		guest.event('spool_service', 'over', 200, mark)
	guest.line('orderly reboot begins', 60, mark)
	mark = guest.size()
	guest.event('spool_service', 'over', 200, mark)
	guest.line('its policy restarts the machine, and it does not', 20, mark)
	time.sleep(5)
	need(not guest.told('orderly reboot begins', mark), 'a fourth boot that was not healthy restarted the machine as well')
	guest.to_shell(60, mark)
	need(guest.stored_count() == 4, f'four boots in a row were not healthy, and {guest.stored_count()} are counted')
	mark = guest.size()
	guest.drill('crash=config_service')
	guest.event('settings', 'loaded', 30, mark)
	time.sleep(1)
	need(not of(guest.events(mark), 'guard') and guest.stored_count() == 4, f'the replacement had this boot counted again: {of(guest.events(mark), "guard")}')
	# WELL FOR LONG ENOUGH clears it: every service whose policy restarts the machine, and one that has failed is not well.
	guest.change('set --service typec_service reset-after 5s')
	time.sleep(6)
	need(not of(guest.events(mark), 'guard'), 'the count was cleared with a service down that the machine is restarted for')
	guest.change('reset spool_service')
	guest.event('guard', 'clearing', 40, mark)
	guest.event('guard', 'answered', 20, mark)
	need(guest.stored_count() == 0, f'a healthy boot left the count at {guest.stored_count()}')
	guest.change('set --service spool_service then reboot')
	guest.change('reset typec_service')
	guest.running()
	guest.off()


# A BOOT THAT COULD NOT BE WRITTEN DOWN is never ended by a policy: the write of its count is not answered.
@boot('trace alive guard.counting/stall=config_service guard.counting@1200/resume=config_service guard.counting@1500/crash=spool_service', extra=WATCHDOG)
def a_boot_nobody_wrote_down(guest):
	guest.event('spool_service', 'over', 200)
	guest.line('its policy restarts the machine, and it does not', 20)
	time.sleep(4)
	need(not guest.told('orderly reboot begins'), 'a boot that was not written down was restarted by a policy')
	guest.to_shell()
	# TWO MORE OF THEM, which an operator ends: that one restarts the machine is a policy's question and not a person's. Each
	# count was written in the end, and three are stored.
	for _ in range(2):
		mark = guest.size()
		guest.drill('reboot')
		guest.line('orderly reboot begins', 30, mark)
		mark = guest.size()
		guest.event('spool_service', 'over', 200, mark)
		guest.to_shell(150, mark)
	need(guest.stored_count() == 3, f'three boots that were not healthy are counted as {guest.stored_count()}')
	guest.run(f'write {CONFIG_TREE}.unmapped held')
	guest.alive()
	guest.running()
	guest.off()


# THE TREE CANNOT BE READ at first, with three such boots stored in it: while it cannot, no policy restarts the machine and
# nothing is written over it - and once it can, this is the fourth.
@boot('trace alive guard.counting@600/alive? spool_service.ready@1500/crash=spool_service', extra=WATCHDOG)
def a_count_nobody_can_read(guest):
	guest.to_shell()
	guest.event('spool_service', 'over', 60)
	need(not guest.told('orderly reboot begins'), 'the machine was restarted with its count unread')
	need(not of(guest.events(), 'guard', 'counting'), 'a count was written over one that could not be read')
	mark = guest.size()
	guest.run(f'rm {CONFIG_TREE}.unmapped')
	guest.event('guard', 'counting', 60, mark)
	guest.event('guard', 'answered', 20, mark)
	need(guest.stored_count() == 4, f'the fourth boot in a row is counted as {guest.stored_count()}')
	guest.wait(lambda: guest.show()['stored']['available'], 30, 'the stored settings')
	guest.change('set --service typec_service attempts 1 then reboot')
	mark = guest.size()
	guest.drill(TYPEC_SPENT)
	guest.line('its policy restarts the machine, and it does not', 20, mark)
	# AND A CLEAR WHOSE OUTCOME IS LOST ON THE DISK: the volume keeps what it was asked and cannot say so. The count this
	# boot recorded is what its policy goes by from then on, whatever the tree shows, and it is written neither again nor up.
	guest.change('reset spool_service')
	guest.change('set --service typec_service reset-after 30s')
	mark = guest.size()
	need('started' in guest.run('start typec_service'), 'the operator did not bring the service back')
	guest.run(f'write {CONFIG_TREE}.uncommitted lost')
	need(not of(guest.events(mark), 'guard'), 'the count was cleared before the disk was ready to lose it')
	guest.event('guard', 'clearing', 60, mark)
	guest.event('guard', 'answered', 20, mark)
	guest.drill('crash=config_service')
	guest.event('config_service', 'ready', 30, mark)
	time.sleep(3)
	need(guest.stored_count() == 0, f'the tree does not show what was asked of it: {guest.stored_count()}')
	at = guest.size()
	guest.drill(TYPEC_SPENT)
	guest.event('typec_service', 'over', 20, at)
	guest.line('its policy restarts the machine, and it does not', 20, at)
	time.sleep(3)
	marks = of(guest.events(mark), 'guard')
	need([event.what.split(' ')[0] for event in marks] == ['clearing', 'answered'], f'the count was written again: {marks}')
	need(not guest.told('orderly reboot begins', mark), 'a clear nobody confirmed let a policy restart the machine')
	guest.alive()
	guest.running()
	guest.off()


# ON A MACHINE WHOSE VOLUME IS IN MEMORY a count is gone with the boot it was to count, so a policy that would restart it is
# taken, and does not.
@boot('trace alive device_manager.over@200/ask=ram_storage device_manager.over@500/alive?', disk=False)
def nothing_to_count_on(guest):
	guest.to_shell()
	guest.change('set --service spool_service then reboot')
	mark = guest.size()
	guest.drill('crash=spool_service')
	guest.event('spool_service', 'over', 20, mark)
	guest.line('its policy restarts the machine, and it does not', 20, mark)
	time.sleep(3)
	need(not guest.told('orderly reboot begins', mark), 'a machine that forgets was restarted by a policy')
	# THE DEVICE MANAGER GOES once the machine is up: its drivers are ended with it, no other is started - its claims and
	# disks were handed on - and a storage service that stands on no device goes on answering.
	mark = guest.size()
	guest.drill('@50/crash=device_manager')
	guest.line('device_manager its driver subtree was killed with it', 20, mark)
	guest.event('device_manager', 'over', 20, mark)
	guest.wait(lambda: any('ram_storage answers' in line for line in guest.lines(mark)), 30, 'the storage in memory to answer', mark)
	guest.alive(mark, asked=False)
	need(not of(guest.events(mark), 'device_manager', 'launched'), 'a device manager was started over the claims of the last one')


# ------------------------------------------------------------------ sleeps

# A SLEEP AND A SERVICE THAT IS GOING THROUGH ITS RETRIES. The one the platform is prepared through is waited for, or lost
# on the way in: nothing sleeps without it. The device manager is lost under the drivers' step: its drivers go with it and
# the sleep is unwound, with the probe's retry - due all the while - made when that is over and nothing else is.
@boot('trace alive', disk=ANEW, extra=(*WATCHDOG, '-global', 'ICH9-LPC.disable_s3=0'))
def sleeps(guest):
	guest.to_shell()
	guest.change('set --service acpi_service attempts 9 delay 4s backoff 1 reset-after 10min')
	mark = guest.size()
	guest.drill('crash=acpi_service')
	guest.event('acpi_service', 'crashed', 10, mark)
	said = guest.run('sleepctl suspend ram', 30)
	need('Again' in said, f'a sleep was begun with nobody to prepare the platform: {said}')
	guest.event('acpi_service', 'launched', 20, mark)
	guest.event('acpi_service', 'ready', 20, mark)
	# WHILE IT IS ON ITS WAY UP and not up yet.
	mark = guest.size()
	guest.drill('acpi_service.launched/stall=process_service acpi_service.launched@300/resume=process_service crash=acpi_service')
	guest.event('acpi_service', 'launched', 20, mark)
	guest.event('acpi_service', 'ready', 20, mark)
	need(not guest.told('sleep: entered'), 'the machine slept')
	# LOST AFTER THE SLEEP WAS TAKEN and before the platform was prepared.
	mark = guest.size()
	guest.drill('sleep.drivers/crash=acpi_service')
	guest.begin('sleepctl', 'suspend ram', 40)
	said = guest.output(60)
	need(not guest.told('sleep: entered', mark), 'the machine slept without what prepares its platform')
	need('unwound' in said or 'refused' in said, f'the sleep that was given up is recorded as: {said}')
	guest.event('acpi_service', 'ready', 30, mark)
	# AND WHEN IT IS BACK the machine sleeps and wakes, and its wake is run.
	mark = guest.size()
	guest.begin('sleepctl', 'suspend ram', 40)
	guest.wait(lambda: guest.lab.run_state() == 'suspended', 60, 'the machine to be asleep', mark)
	time.sleep(2)
	guest.lab.monitor('system_wakeup')
	guest.line('sleep: resumed', 60, mark)
	said = guest.output(60)
	need('accepted' in said and 'slept ' in said and 'was woken by' in said, f'the sleep ended as: {said}')
	taken = [line.split('sleep: ')[1] for line in guest.lines(mark) if 'sleep: step platform' in line or 'sleep: step enter' in line or 'sleep: entered' in line]
	need([step.split(' at ')[0].split(' (')[0] for step in taken] == ['step platform', 'step enter', 'entered', 'step platform wake'], f'the platform was not prepared before the machine slept and woken after it: {taken}')
	guest.alive()
	guest.change('reset acpi_service')
	guest.off()


# THE DEVICE MANAGER IS LOST WHILE A SLEEP WAITS FOR IT, with the probe's retry due during the transaction. Its drivers go
# with it, and nothing sleeps. What runs after it is unwound is the probe's one retry; and where the lost one's policy
# restarts the machine, the restart and nothing else.
def lost_in_a_sleep(guest, then):
	guest.to_shell()
	guest.event('guard', 'answered', 60, 0, 2)
	guest.change('set --services delay 200ms')
	if then == 'reboot':
		guest.change('set --service device_manager then reboot')
	mark = guest.size()
	guest.drill('sleep.freeze/crash=watchdog_probe sleep.drivers/crash=device_manager device_manager.over@600/alive?')
	guest.begin('sleepctl', 'suspend ram', 40)
	guest.line('device_manager its driver subtree was killed with it', 60, mark)
	guest.event('device_manager', 'over', 30, mark)
	need(not guest.told('sleep: entered', mark), 'the machine slept with its device manager gone')


@boot('trace alive', extra=(*WATCHDOG, '-global', 'ICH9-LPC.disable_s3=0'))
def manager_lost_in_a_sleep(guest):
	mark = guest.size()
	lost_in_a_sleep(guest, 'stop')
	guest.event('watchdog_probe', 'crashed', 60, mark)
	guest.wait(lambda: any(event.source == 'alive' for event in guest.events(mark)), 60, 'what `alive` was answered', mark)
	events = guest.events(mark)
	crashed = of(events, 'watchdog_probe', 'crashed')[0]
	later = [event for event in events if event.what.startswith('launched') and event.tick >= crashed.tick]
	need([event.source for event in later] == ['watchdog_probe'], f'after the sleep was unwound these were started: {later}')
	need(len(of(events, 'device_manager', 'over')) == 1 and not guest.told('orderly reboot begins', mark), 'the lost device manager was given up more than once, or cost the machine its service')


@boot('trace alive', extra=(*WATCHDOG, '-global', 'ICH9-LPC.disable_s3=0'))
def manager_lost_for_good(guest):
	mark = guest.size()
	lost_in_a_sleep(guest, 'reboot')
	guest.line('orderly reboot begins', 60, mark)
	need(len(guest.told('orderly reboot begins', mark)) == 1, 'the machine was restarted twice')
	events = guest.events(mark)
	over = of(events, 'device_manager', 'over')[0]
	need(not [event for event in events[events.index(over):] if event.what.startswith('launched')], 'something that waited for the sleep to end was started on the way down')
	at = guest.size()
	guest.to_shell(200, at)
	guest.change('reset device_manager')
	guest.change('reset')
	guest.off()


# ------------------------------------------------------------------ two who ask the storage service at once

# A REPLACEMENT'S DIRECTORY AND A PROGRAM'S ARE ASKED FOR AT ONE TIME: the storage service stands still from before the
# first is asked for until the second is waiting too. Each gets its own - the program saves its settings beside itself; the
# configuration service reads its tree, and this boot is counted once; the administrators' service finds the records its
# predecessor wrote; and the bond store, lost until then in every start of this boot, reads its file.
@boot('trace alive fail=bluetooth_bond_store:6:killed', extra=(*WATCHDOG, '-device', 'ipmi-bmc-sim,id=bmc0,guid=11111111-2222-3333-4444-00000000b0c0', '-device', 'isa-ipmi-kcs,bmc=bmc0,irq=0'))
def two_at_the_storage(guest):
	guest.to_shell()
	guest.event('guard', 'answered', 60, 0, 2)
	guest.change('set --service midi_service attempts 7')
	# A request nobody decides, given up by the program that made it, is a record in the administrators' journal.
	mark = guest.size()
	guest.begin('bmc', 'sel clear')
	guest.line('AdminService: request', 30, mark)
	time.sleep(3)
	guest.lab.stop_launch(20)
	time.sleep(3)
	guest.event('bluetooth_bond_store', 'over', 60)
	guest.change('set --service bluetooth_bond_store delay 6s')
	for name in ('config_service', 'admin_service', 'bluetooth_bond_store'):
		mark = guest.size()
		held = f'{name}.released/stall=storage_service {name}.released@400/resume=storage_service'
		if name == 'bluetooth_bond_store':
			# An operator's start of it is lost once more, and its retry is the one.
			guest.drill(f'fail={name}:1:killed start={name}')
			guest.event(name, 'failed', 30, mark)
			mark = guest.size()
			guest.drill(held)
		else:
			guest.drill(f'{held} crash={name}')
		guest.event(name, 'released', 30, mark)
		guest.type('lico')
		guest.event(name, 'ready', 40, mark)
		guest.drew('F10', mark)
		# Its menu, from the first row round to the last but one.
		guest.keys(b'\x1b[20~')
		guest.drew('Save settings', mark, 20)
		guest.keys(b'\x1b[A\x1b[A\r')
		guest.drew('settings saved beside the suite', mark, 20)
		guest.keys(b'\x1b[21~')
		if name == 'config_service':
			guest.event('settings', 'loaded', 30, mark)
		if name == 'admin_service':
			told = guest.line('AdminService: online', 20, mark)
			need(int(re.search(r'(\d+) journal records', told).group(1)) > 0, f'the replacement did not find what its predecessor wrote: {told}')
		time.sleep(2)
	need(not guest.told('bonds could not be read') and not guest.told('is not this store\'s shape'), 'the bond store did not get its own directory')
	need(guest.show()['stored']['overrides']['service.midi_service'] == {'attempts': '7'} and guest.service('midi_service')['policy'].startswith('attempts=7'), 'the stored override was not read again from the disk')
	need(len(of(guest.events(), 'guard', 'counting')) == 1, 'this boot was counted twice')
	guest.alive()
	guest.running()
	for name in ('midi_service', 'bluetooth_bond_store'):
		guest.change(f'reset {name}')
	guest.off()


# ------------------------------------------------------------------ an emulated port

# ONE MACHINE THROUGH ALL OF IT. A service's first start and a driver's first bind are lost as the machine comes up, and each
# is made once more in its time. Then a crash whose replacement is lost twice, what an operator is shown of it, and a
# policy that restarts the machine - which comes up again with the settings it was given, one more boot counted, and the
# hardware watchdog armed all the way up. The driver is the sound card's, as on x86_64, whose card is another one.
@boot('trace alive fail=typec_service:1:killed bind=virtio_snd:0:1', disk=ANEW, extra=WATCHDOG, port=True)
def on_a_port(guest):
	guest.to_shell()
	events = guest.events()
	retried(events, 'typec_service', [100], 'a first start that was lost')
	waits, binds, failed = bound_again(events, 'driver.virtio_snd', of(events, 'driver.virtio_snd', 'bound')[0].what.split(' at ')[1])
	need(waits == [10] and len(binds) == 2 and len(failed) == 1, f'one bind lost and one more: {waits}, {binds}, {failed}')
	guest.event('guard', 'answered', 60, 0, 2)
	# A machine this slow may have been up for the ten minutes that forgive the first failure, and that clear the count.
	guest.change('set --service typec_service attempts 5 delay 1s backoff 2 reset-after 2h')
	spent = guest.service('typec_service')['spent']
	need(spent in (0, 1), f'one start was lost, and {spent} are spent')
	mark = guest.size()
	guest.drill('fail=typec_service:2:killed crash=typec_service')
	guest.event('typec_service', 'ready', 60, mark)
	retried(guest.events(mark), 'typec_service', [100 << spent + retry for retry in range(3)], 'a crash loop')
	row = guest.service('typec_service')
	need(row['spent'] == spent + 3 and row['state'] == 'running' and 'attempts=5' in row['policy'], f'what was spent is shown as {row}')
	guest.alive()
	guest.change(f'set --service typec_service attempts {spent + 3} then reboot')
	for pair in ('watchdog.enabled on', 'watchdog.device i6300esb'):
		need('ok' in guest.run(f'set {pair}').split(), f'`set {pair}` was refused')
	counted = guest.stored_count()
	need(counted in (0, 1), f'one boot is counted as {counted}')
	mark = guest.size()
	with guest.reports() as reports:
		guest.drill('crash=typec_service')
		guest.event('typec_service', 'over', 20, mark)
		guest.line('orderly reboot begins', 60, mark)
		reason = guest.ended_by(reports)
	need(reason == 'guest-reset', f'the machine was to restart, and it ended with {reason}')
	guest = guest.again()
	try:
		guest.to_shell()
		guest.line('WatchdogService: armed i6300esb', 60)
		guest.event('guard', 'answered', 60, 0, 2)
		need(guest.stored_count() == counted + 1, f'the boot after {counted} is counted as {guest.stored_count()}')
		stored = guest.show()['stored']['overrides'].get('service.typec_service', {})
		need(stored.get('attempts') == str(spent + 3) and stored.get('then') == 'reboot', f'the settings did not outlive the restart: {stored}')
		guest.alive()
		guest.running()
		guest.off()
	finally:
		guest.close()


# The binding behind the hot-plug port, so the one that is not on bus 0, as `lsdev` lists it.
def plugged(guest):
	rows = [line.strip() for line in guest.run('lsdev').splitlines() if line.strip().startswith('{index=') and ', artifact=' in line and ', bus=0, ' not in line]
	need(len(rows) == 1, f'one binding was wanted behind the hot-plug port: {rows}')
	return dict(re.findall(r'([a-z-]+)=([^,{}]*)', rows[0]))


# A DEVICE THAT IS AWAY WHILE CONFIGSERVICE IS REPLACED, which on x86_64 is `check-qemu-pcie-hotplug.sh`'s: that one drives
# the standing instance, and a port has none. The disable stored for the device holds when it is plugged in again - once with
# a replacement that reads its tree at once, and once with one that finds it unmapped for as long as a file stands beside
# it: the device waits for its records then, bound by nothing and with no attempt spent, whatever an operator retries. The
# enable goes through the replacement, removes the record, and the device is bound.
@boot('trace', disk=ANEW, port=True)
def a_device_comes_back(guest):
	online = 'driver.virtio-console: online'
	held = 'stays unbound - an operator disabled it and that is stored'
	marker = f'{CONFIG_TREE}.unmapped'

	def listed(state, what):
		guest.wait(lambda: plugged(guest)['state'] == state, 30, f'{what} to be listed {state}')

	guest.to_shell()
	for how in ('mapped', 'unmapped'):
		mark = guest.size()
		guest.monitor(f'device_add virtio-serial-pci,bus=hotplug0,id={how}')
		guest.line(online, 60, mark)
		listed('online', f'{how}: a device nothing is stored about')
		row = plugged(guest)
		key = f'device.policy.{row["bus"]}.{row["dev"]}.{row["func"]}'
		need('accepted' in guest.run(f'lsdev --disable {row["index"]}'), f'{how}: the disable was not accepted')
		listed('disabled', f'{how}: the device that was turned off')
		mark = guest.size()
		guest.monitor(f'device_del {how}')
		guest.wait(lambda: any('the slot behind' in line and 'is empty' in line for line in guest.lines(mark)), 60, f'{how}: the slot to be empty', mark)

		mark = guest.size()
		if how == 'unmapped':
			guest.run(f'write {marker} held')
		guest.drill('crash=config_service')
		guest.event('config_service', 'ready', 30, mark)
		guest.monitor(f'device_add virtio-serial-pci,bus=hotplug0,id={how}')
		if how == 'unmapped':
			guest.line('ConfigService: the stored tree could not be read', 60, mark)
			guest.line('is not started yet: what is stored about its device cannot be read', 60, mark)
			for asked in range(2):
				row = plugged(guest)
				need(row['state'] == 'unbound' and row['attempts'] == '0', f'the device is not waiting for its records: {row}')
				if asked == 0:
					guest.run(f'lsdev --retry {row["index"]}')
					time.sleep(2 * scale)
			need(not guest.told(held, mark), 'the device was decided before its records could be read')
			guest.run(f'rm {marker}')
			guest.line('ConfigService: the stored tree has been read', 60, mark)
		guest.line(held, 60, mark)
		listed('disabled', f'{how}: the device that came back')
		need(not guest.told(online, mark), f'{how}: the disabled device was bound when it came back')
		need('disabled' in guest.run(f'config {key}'), f'{how}: the replacement does not hold {key}')

		need('accepted' in guest.run(f'lsdev --enable {plugged(guest)["index"]}'), f'{how}: the enable was not accepted')
		need('no such key' in guest.run(f'config {key}'), f'{how}: {key} is still held after the enable')
		guest.line(online, 60, mark)
		listed('online', f'{how}: the device that was turned on again')
		mark = guest.size()
		guest.monitor(f'device_del {how}')
		guest.wait(lambda: any('the slot behind' in line and 'is empty' in line for line in guest.lines(mark)), 60, f'{how}: the slot to be empty at the end', mark)
	guest.off()


# ------------------------------------------------------------------ the run

def main():
	global TARGET, scale
	# A GATE THAT IS ENDED ENDS ITS GUEST, which runs in a session of its own.
	signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
	arguments = sys.argv[1:]
	if '--arch' in arguments:
		at = arguments.index('--arch')
		TARGET = (arguments[at + 1:at + 2] or [''])[0]
		if TARGET not in tickless.TRIPLES:
			raise SystemExit(f'{GATE}: --arch takes one of {", ".join(tickless.TRIPLES)}')
		del arguments[at:at + 2]
	port = TARGET != 'x86_64'
	scale = PORT_SCALE if port else 1
	if '--list' in arguments:
		for name, *_, of_a_port in BOOTS:
			if of_a_port == port:
				print(name)
		return
	build = '--no-build' not in arguments
	named = [argument for argument in arguments if not argument.startswith('--')]
	unknown = set(named) - {entry[0] for entry in BOOTS}
	if unknown:
		raise SystemExit(f'{GATE}: there is no such boot: {", ".join(sorted(unknown))}')
	if build:
		tickless.build(TARGET)
		if port:
			# THE VOLUME ITS DISK IS MADE FROM, which the ordinary build of a port does not write; its medium is signed the same.
			volume = [lab.BUILD_SH, '--arch', TARGET, '--kernel-on-volume', '--dma-mode', 'harness', '--part', 'volume']
			if subprocess.run(volume, cwd=SRC, env=dict(os.environ, LIBER_DEVELOPMENT='1')).returncode != 0:
				raise GateError(f'the {TARGET} bootable volume did not build')
	kept = os.path.join(lab.BUILD_ROOT, 'logs', GATE + (f'-{TARGET}' if port else ''))
	os.makedirs(kept, exist_ok=True)
	# THE DISK THESE BOOTS SHARE, made by the first of them from the system's own volume and gone with the last. `--keep`
	# begins with the one an earlier run left and leaves it: for running one of them again. Not one of an older build: that is
	# another system's disk, and the boot would run from its medium.
	keep = '--keep' in arguments
	disk_path = os.path.join(kept, 'system.img')
	volume = os.path.join(lab.BUILD_ROOT, 'boot', f'system-volume-bootable-{TARGET}.img')
	if not keep or (os.path.exists(disk_path) and os.path.getmtime(disk_path) < os.path.getmtime(volume)):
		pathlib.Path(disk_path).unlink(missing_ok=True)
	failed = []
	for name, function, words, disk, extra, env, of_a_port in BOOTS:
		if name not in named if named else of_a_port != port:
			continue
		started = time.monotonic()
		if disk == ANEW:
			pathlib.Path(disk_path).unlink(missing_ok=True)
		guest = Guest(kept, name, disk and disk_path, words, extra, env)
		try:
			function(guest)
			note(f'{name}: PASS in {time.monotonic() - started:.0f} s')
		except GateError as error:
			failed.append(name)
			note(f'{name}: FAIL in {time.monotonic() - started:.0f} s: {error} (the console: {guest.log_path})')
		finally:
			guest.close()
	if not keep:
		pathlib.Path(disk_path).unlink(missing_ok=True)
	if failed:
		raise SystemExit(f'{GATE}: FAIL: {", ".join(failed)}')
	note('PASS')


if __name__ == '__main__':
	main()
