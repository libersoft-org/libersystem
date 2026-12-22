#!/usr/bin/env bash
# Every gate and conformance suite, behind one command.
#
# These were 28 Justfile recipes - 16 `*-check` and 12 `*-conformance` - and the second group was a
# LIST OF DATA written as code: eleven recipes differing only in an image format's name. A caller
# wants all of them (CI) or one of them (a person chasing a failure), and neither wants to read 28
# names to find out which exist.

SCRIPT_NAME=check.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
# EVERY RUN ENDS WITH A VERDICT, from the one EXIT dispatcher in lib.sh - and cleanups REGISTER with
# it rather than installing traps of their own. A run that fails is otherwise indistinguishable from
# a run that is still going, which is exactly how a failed build came to be waited on for half an
# hour. `docs/TESTING.md` states what the line and the terminal record do and do not promise.
arm_run_verdict
source "$SRC_DIR/tools/evidence.sh"
install_guest_cleanup

# EVERY GATE RUNS UNDER `gate`, set here only when unset so an outer runner's value survives: a gate
# is the outermost entry point that knows what kind of boot it is starting, and the test runner it
# invokes for its phases leaves the value alone.
export LIBER_RUN_MODE="${LIBER_RUN_MODE:-gate}"

# name -> command, run from src/. The static-injection family shares one script and differs by its
# argument, which is exactly the shape that became six recipe names.
declare -A GATES=(
	["development-gate"]="tools/check-development-gate.sh"
	# Every symbol in an architecture's compiled contract is a path that
	# architecture can execute. Twenty `todo!()` bodies used to answer the x86 loader hand-off on the
	# two ports that never arrive through it, and nothing but a paragraph of prose separated "dormant
	# by construction" from "unfinished".
	["arch-surface"]="tools/check-arch-surface.sh"
	# The staged-tree consistency check, mutated until it refuses. Eight ways an
	# identity note can be unreadable, missing or contradictory, each applied to the real staged tree
	# and put back - because what a check does with input it cannot read IS the check, and this one
	# used to skip all of them and print that everything matched.
	["staged-consistency"]="tools/check-staged-consistency.sh"
	# The system volume's two shapes are two artifacts, built in both orders. One name for a volume
	# with a kernel and a volume without one meant whichever command ran last decided what every
	# consumer read - a suite booting the shipping kernel, an ISO naming a volume that no longer
	# existed - and five investigations in one round ended at the order of two commands.
	["build-order"]="tools/check-build-order.sh"
	# Every named interrupt and SMP profile, booted, with an oracle per claim.
	# A GICv2, a GICv3 without its ITS, one with it, and a RISC-V AIA, at one core and at four - each
	# of which used to be a runner knob turned by hand once, with its output pasted into a document.
	# aarch64 and riscv64 are emulated here, so this is minutes rather than seconds.
	["qemu-arch-profiles"]="tools/check-qemu-arch-profiles.sh"
	# The capability transfer model, explored exhaustively under each published
	# configuration. It runs TLC from the JAR pinned in `toolchain.lock` with NO NETWORK, and names
	# `./bootstrap.sh tla2tools` when the artifact is absent rather than fetching one.
	["capability-model"]="tools/check-capability-model.sh"
	# A two-node QEMU machine, read from its SRAT and SLIT, with the frame
	# allocator partitioned per node - and placement proved by the physical addresses that come back
	# rather than by timing, which an emulated topology cannot show.
	["qemu-numa"]="tools/check-qemu-numa.sh"
	# The virtio-iommu wire codec, its feature negotiation and its event
	# parser, driven against malformed and hostile answers a real device does not readily produce.
	["virtio-iommu-protocol"]="tools/check-virtio-iommu-protocol.sh"
	# The other half of that, and the one that is isolation evidence rather than enumeration: a
	# QEMU profile with a virtio-iommu and two hostile `edu` endpoints, each told to reach memory it
	# was never given. What is checked is the SENTINEL MEMORY, not the error code.
	["qemu-virtio-iommu-x86_64"]="tools/check-qemu-virtio-iommu-x86_64.sh"
	# THE DMA MODE. The frozen carrier record, its producer and its consumer, on the host in
	# milliseconds; then every row of the x86_64 matrix booted - the development pair, the shipping
	# pair, the host pairing check and every producible refusal; then the two device-tree ports on
	# both entry paths, emulated and slow.
	# THE IPv6 LAYER AGAINST A CONTROLLABLE PEER. Emulated and slow, so it is its own row rather than
	# part of a sweep: it boots three guests, each against a scripted far end of the wire.
	["ipv6-peer"]="tools/check-ipv6-peer.sh"
	# THE SELECTION SLOT, through the real launch path. A consumer with no `DT_NEEDED` edge to its
	# provider, the candidate carried by digest in the authenticated record, and the binding done
	# before the first thread runs - none of which is observable from outside a launch, so this boots
	# a guest and reads what the bound provider actually agreed to.
	["icd-selection"]="tools/check-icd-selection.sh"
	["bluetooth-service"]="tools/check-bluetooth-service.sh"
	["bluetooth-classic"]="tools/check-bluetooth-classic.sh"
	["bluetooth-codecs"]="python3 tools/check-bluetooth-codecs.py"
	["bluetooth-independent"]="python3 tools/check-bluetooth-independent.py"
	["bluetooth-input"]="tools/check-bluetooth-input.sh"
	["bluetooth-le"]="tools/check-bluetooth-le.sh"
	["bluetooth-audio"]="tools/check-bluetooth-audio.sh"
	["bluetooth-transfer"]="tools/check-bluetooth-transfer.sh"
	["bluetooth-le-audio"]="tools/check-bluetooth-le-audio.sh"
	# POWERSERVICE AGAINST THE IN-GUEST POWER FIXTURE: exact canonical units, read denial, one-outlet
	# control, coherent bounded subscriptions, a withheld reply and a restart. Service and
	# normalisation coverage - the fixture's data is decoded HID and ACPI written out, not a device.
	["power-service"]="tools/check-power-service.sh"
	# AND A REAL HID PRODUCER THROUGH IT: a USB UPS the host builds, bound by the xHCI driver's HID Power Device
	# class, read and driven through PowerService by a live client - its reports reach the subscriber, and an
	# operator's turn-off and cancel reach the device.
	["power-ups"]="tools/check-power-ups.sh"
	# DISPLAY BRIGHTNESS THROUGH A USB MONITOR the host builds: bound, joined, set, stepped, floored, read without the set,
	# followed by automatic brightness, and the policy restarted with PowerService.
	["brightness-usb"]="tools/check-brightness-usb.sh"
	# AND THROUGH THE FIRMWARE, on the ACPI fixture: the panel joined by its adapter, its hotkeys, the keypad, automatic
	# brightness through `_ALR` and the stored level restored across a reset.
	["brightness-acpi"]="tools/check-brightness-acpi.sh"
	["brightness-acpi-no-dos"]="tools/check-brightness-acpi.sh --no-dos"
	# IPMI ON x86_64 q35: the five system interfaces against QEMU's simulated BMCs, a pair, the harness's own BMC with
	# its hostile modes, malformed records and an orderly reboot - through the drivers, the BMC service and the tool.
	["ipmi"]="tools/check-ipmi.sh"
	# AND THE HARNESS BMC ITSELF, on the host: the SDR and FRU encodings and the external-BMC framing.
	["ipmi-harness"]="python3 harness/ipmi-harness-bmc.py --self-test"
	# AND THE BMC'S ADMINISTRATIVE ACTIONS through the protected screen, cold, one BMC a boot: the log's erasure
	# declined, approved and cancelled by an event, and the chassis stops, each with its durable oracle.
	["qemu-ipmi-admin"]="tools/check-ipmi-admin.sh"
	# USB TYPE-C OVER UCSI: the fixture SSDT's `PNP0CA0` device and a harness PPM in four profiles, through the
	# `ucsi-acpi` driver, TypeCService, PowerService, the `typec` tool and the probe - the PPM failing any break of the
	# command discipline.
	["typec-ucsi"]="tools/check-typec-ucsi.sh"
	# AND THE HARNESS PPM ITSELF, on the host: its answers, its profiles and its discipline checks.
	["ucsi-ppm"]="python3 harness/ucsi-ppm.py --self-test"
	# A TYPE-C PORT CONTROLLER AND THE POWER DELIVERY SINK THE SYSTEM RUNS: the backend's TCPCI register file and a
	# source partner written from the source side, described by the SSDT, through the `tcpci` driver bound as a child -
	# every safety invariant, every timer's bound, a lost controller renegotiated through Soft_Reset, and the response
	# budget over 200 negotiations under KVM. The partner's model is `i2c-backend`'s suite.
	["typec-tcpci"]="tools/check-typec-tcpci.sh"
	["typec-tcpci-aarch64"]="tools/check-typec-tcpci.sh --arch aarch64"
	["typec-tcpci-riscv64"]="tools/check-typec-tcpci.sh --arch riscv64"
	# SLEEP AND RESUME ON x86_64 q35 WITH S3 OFFERED: suspend to idle and S3 through the transaction, every wake leaving the
	# network, the files, the display, the serial console and the clocks working; the hot-plug slot restored; a stopped
	# job left stopped; a refusing driver and a person's shutdown during a sleep unwinding it; the fixture SSDT's lid,
	# buttons, TAD and power resources; and the fixed ports' soft-off.
	["sleep"]="tools/check-sleep.sh"
	# HIBERNATION ON x86_64 q35 WITH S4 OFFERED AND swtpm: an image written and restored with a running program going
	# on, the boot after finding none, soft-off where S4 is not offered, a modified image, another system image and
	# another machine each refused, hybrid sleep both ways, and with no TPM set up with a warning, its image written with
	# the key in the clear and restored - and refused where a TPM seals.
	["hibernate"]="tools/check-hibernate.sh"
	# HIBERNATION ON aarch64 AND riscv64, one guest at a time, with no TPM: set up with the warning, an image written and
	# the machine off, the next boot replacing memory on the core the image's boot core was and every other core turned
	# on again at its record, a running program going on; the boot after finding none, and a modified image refused.
	["hibernate-ports"]="python3 tools/check-hibernate-ports.py"
	# ONE GATE PER PORT, with a key and a price of its own: run as one step the pair was the longest step of the
	# release rehearsal (6,842 s), both emulated ports one after the other. The pair above stays a command.
	["hibernate-ports-aarch64"]="python3 tools/check-hibernate-ports.py aarch64"
	["hibernate-ports-riscv64"]="python3 tools/check-hibernate-ports.py riscv64"
	# The real SBI system-suspend handshake, retained RTC wake and repeated saved-hart returns; absent firmware too.
	["system-suspend-riscv64"]="python3 tools/check-system-suspend.py"
	# PROCESSOR AND THERMAL POWER ON x86_64 q35 WITH THE FIXTURE'S PROCESSORS, ZONE AND FANS: every core's tables installed
	# from the firmware's objects and C002's model-specific one refused, the state the governor asked for read from the
	# registers at rest, under load, under `_PPC` and under each profile, the `_LPI` states entered or left unentered with
	# the reason, a live latency request, a relaunch installing every table again; the zone heated past `_AC0`, `_PSV` and
	# `_CRT` through the relaunched policy, and past `_CRT` again with it stopped.
	["processor-power"]="tools/check-processor-power.sh"
	# THE HOST SHARE ON A DEVELOPMENT MACHINE: a directory of this host served read-only by virtiofsd, the virtio-fs driver
	# and `vol://host` behind the host-share grant - its names, kinds and bytes the host's, a change on the host read again,
	# no path or link out of it, and neither `cat` nor `ls`, which hold every volume a tool is handed, reaching it.
	["host-share"]="tools/check-host-share.sh"
	# THE MEMORY BALLOON ON A 2 GiB DEVELOPMENT INSTANCE: the host's requests over QMP given within ResourceManager's
	# allowance, the reserve kept against a request for nearly everything, a program's need met by the balloon giving
	# back, the host's cancellation followed, and the guest's statistics in QEMU's hands.
	["balloon"]="tools/check-balloon.sh"
	# PLUGGED MEMORY ON A 2 GiB DEVELOPMENT INSTANCE WITH A 1 GiB virtio-mem REGION: plugged in and counted, used past what
	# the boot had, asked back while held - what is in use staying - given back once freed, and a cancellation followed.
	["memory-hotplug"]="tools/check-memory-hotplug.sh"
	# THE EARLIER USB CONTROLLERS ON A DEVELOPMENT GUEST WITH NO xHCI: UHCI, OHCI and EHCI with its companions under one
	# shared USB core - every controller bound on the shared lines, a full-speed keyboard handed from the EHCI to its
	# companion, keys and tablet moves through each, and `vol://usb` following sticks out and in on all three, one
	# behind a hub.
	["usb-legacy"]="tools/check-usb-legacy.sh"
	# WHAT A DEPARTED USB DEVICE HELD, GIVEN BACK, on the development guest's xHCI: the boot's stick out, one of the gate's
	# own plugged, read through `vol://usb` and taken out, and the driver's DMA memory - read with `lsdev` - the same after
	# as before it came.
	["usb-release"]="tools/check-usb-release.sh"
	# SMARTCARDSERVICE AGAINST THE IN-GUEST SMART-CARD FIXTURE: reader-scoped grants, the PIV allowlist,
	# the pinpad with no PIN anywhere, an authentication signature verified by OpenSSL on the host,
	# queues, removal, recovery, events and a restart. The service and its pinpad policy - not USB CCID.
	["smartcard-service"]="tools/check-smartcard-service.sh"
	# MODEMSERVICE AND NETWORKSERVICE'S RAW-IP LINK AGAINST THE IN-GUEST MODEM FIXTURE: four separate
	# authorities, PIN handling without replay, traffic through ordinary network calls, context loss,
	# rollback, uplink replacement and fallback, and reclamation - on a machine with no NIC and one
	# with. The service and the link - not USB MBIM transport.
	["qemu-modem-service"]="tools/check-modem-service.sh"
	# CAMERASERVICE AGAINST THE IN-GUEST CAMERA FIXTURE: capture grants, exact negotiation, client-owned
	# leased buffers with known bytes, honest timing and loss, busy refusal, owner death, a failed launch,
	# quarantine and replacement. The service - not USB Video transport.
	["qemu-camera-service"]="tools/check-camera-service.sh"
	# MIDISERVICE AGAINST THE IN-GUEST MIDI FIXTURE: the bounded event vocabulary and queue, the decoder over
	# scripted packets, SysEx bounds, typed faults, saturation, loss, unplug, grants and reclamation. The
	# service - not USB MIDI transport, UMP or output.
	["qemu-midi-service"]="tools/check-midi-service.sh"
	# THE GAMEPAD TOOL AGAINST THE IN-GUEST GAMEPAD FIXTURE: `gamepad --lines | gamepadcheck`, the probe reading the
	# tool's own lines - which gamepad pressed what, a range's ends, a hat, a departure and a replug under a new id.
	# The vocabulary, InputService's identities and the tool - not USB transport.
	["qemu-gamepad-tool"]="tools/check-gamepad-tool.sh"
	# SPOOLSERVICE AGAINST PRINTERS THE KERNEL HARNESS PLAYS: admission and bounded staging, exact transmission by
	# acknowledged prefix, stalls, every ending, withdrawal, reset and failed recovery, and PermissionManager's
	# grant of `spool`. The service - not USB printer transport.
	["spool-service"]="tools/check-spool-service.sh"
	# THE I2C AND GPIO BUS CONTRACTS ON THE TRANSLATED MACHINE: the kernel suite's two bus oracles, booted with the
	# virtio-iommu, so the vhost-user controllers' every ring and buffer address crosses the backend's IOTLB -
	# one address and one line per scoped connection, every declared I2C transaction, each GPIO event once.
	["i2c-bus"]="tools/check-i2c-bus.sh"
	# HID OVER I2C ON A DEVELOPMENT GUEST: a touchpad and a touchscreen the backend models, described by the firmware,
	# bound as children through scoped connections, delivering to a live InputService client - a storm reset, the
	# controller disabled and enabled, a malformed descriptor refused.
	["i2c-hid"]="tools/check-i2c-hid.sh"
	# AND THE DEVICE SIDE ITSELF, on the host in milliseconds: the backend's memory table, its IOTLB's updates,
	# misses and invalidations, indirect descriptor tables, the register device's PEC, and the GPIO model.
	["i2c-backend"]="python3 harness/vhost-i2c-gpio.py --self-test"
	# THE HARNESS'S AML EMITTER, which the fixture SSDTs are built with: every encoding checked, and its sample
	# byte-for-byte the one the interpreter's own suite loads.
	["aml-emitter"]="python3 harness/aml_emitter.py --self-test"
	# THE FIRMWARE FIXTURES built with it and beside it: the ACPI gate's SSDT, and the shared device-tree editor the
	# ports' fixture tree and the DMA-mode carrier are written with.
	["firmware-fixtures"]="python3 harness/acpi-fixture.py --self-test && python3 harness/fdt_edit.py --self-test"
	# MEDIAIMPORTSERVICE AGAINST A CAMERA THE KERNEL HARNESS PLAYS: exact pages out of a 40 000-handle snapshot,
	# the over-limit storage refused explicitly, scoped and stale identities, validated completion into a
	# transactional destination, removal as an explicit partial ending, and the grant. Not USB Still Image.
	["media-import-service"]="tools/check-media-import-service.sh"
	# THE TRUSTED ADMINISTRATIVE PATH, cold, in a development image: one confirmation through the emulated
	# keyboard on a protected screen nothing else can cover, one attempt at the confirmed operation, none for
	# anything else, and the decision journal read back after a reboot. The generic seam - not USB DFU.
	["qemu-admin-path"]="tools/check-admin-path.sh"
	# THE SHIPPING FIRMWARE REQUESTER against a runtime DFU target played over `usb-redir`: `dfu` asks, a person
	# confirms on the protected screen, the executor follows the target into DFU mode and writes the image once.
	["qemu-dfu-tool"]="tools/check-dfu-tool.sh"
	# THE TPM FOR APPLICATIONS behind `swtpm`, over QEMU's CRB and then its TIS front-end: the `TPM2` table's platform
	# row, the driver, TpmService, the shipping `tpm` tool and the probe's refusals, a driver and a service restart,
	# and a quote OpenSSL verifies on the host.
	["qemu-tpm-tool"]="tools/check-tpm-tool.sh"
	# OUTPUT PAST ONE STREAM CHUNK, cold in a development image: a 5 KiB file read back whole through the shell's relay,
	# a pipe's edge and `head`'s window - each once showed only its first 4096 bytes.
	["shell-large-output"]="tools/check-shell-large-output.sh"
	# THE COM1 HANDOFF on a development instance of its own: the kernel hands COM1 to its userspace driver and
	# takes it back on a kill and on a disable, counting zero stray register accesses each time; `lab sh` answers
	# through both paths; and a panic reaches the wire past a driver that stopped draining a full ring.
	["serial-handoff"]="tools/check-serial-handoff.sh"
	# THE SYSTEM VOLUME BEHIND NVMe AND BEHIND AHCI, with no virtio-blk system disk: per controller a file written and
	# read back after a cold reboot with `lsblk` naming the controller; the paired volume chosen over an unpaired
	# LiberFS decoy; and a paired volume no driver bound before it can reach refused by name.
	["boot-volume-controllers"]="tools/check-boot-volume-controllers.sh"
	["boot-volume-controllers-aarch64"]="tools/check-boot-volume-controllers.sh --arch aarch64"
	["boot-volume-controllers-riscv64"]="tools/check-boot-volume-controllers.sh --arch riscv64"
	["camera-usb"]="tools/check-camera-usb.sh"
	["camera-usb-aarch64"]="tools/check-camera-usb.sh --arch aarch64"
	["camera-usb-riscv64"]="tools/check-camera-usb.sh --arch riscv64"
	["virtio-gpu-edid"]="tools/check-virtio-gpu-edid.sh"
	["virtio-gpu-edid-aarch64"]="tools/check-virtio-gpu-edid.sh --arch aarch64"
	["virtio-gpu-edid-riscv64"]="tools/check-virtio-gpu-edid.sh --arch riscv64"
	# THE HARDWARE WATCHDOG on development instances of its own, one device at a time: the i6300esb, q35's TCO and a
	# WDAT over it each armed by name and fed through three timeouts, and each expiring - `watchdog` in QEMU's run
	# state under `-action watchdog=pause` - once ServiceManager stops answering `alive`; the i6300esb also through a
	# service kill, a driver kill, an orderly reboot whose notice is answered first, and a real reset it alone reports.
	["watchdog"]="tools/check-watchdog.sh"
	# WHAT BECOMES OF A SERVICE, A DRIVER AND THE MACHINE WHEN ONE OF THEM FAILS: each boot fails a start, a crash, a
	# question or a write on command, and the delays, the number of launches and how late the supervisor ever answered are
	# read off the guest's own clock - from its first service to a restart its policy asks for and the one it refuses.
	["service-restarts"]="python3 tools/check-service-restarts.py"
	["service-restarts-aarch64"]="python3 tools/check-service-restarts.py --arch aarch64"
	["service-restarts-riscv64"]="python3 tools/check-service-restarts.py --arch riscv64"
	# THE FIRMWARE'S NAMESPACE, on development instances of its own: the ACPI service over QEMU's DSDT and the fixture
	# SSDT, the kernel's publication and policy, DeviceManager's node channels and grants, the fixture driver's probes,
	# the CPU hot-plug GPE, a restart reconciled by identity, and `_OSC` granting and refusing native hot-plug.
	["acpi"]="tools/check-acpi.sh"
	["firmware-tree-aarch64"]="tools/check-firmware-tree.sh --arch aarch64"
	["firmware-tree-riscv64"]="tools/check-firmware-tree.sh --arch riscv64"
	# THE GRAPHICS PROFILES, WHICH ARE CODE. Two closed enumerations - `Render2D Core Profile 1` and
	# `Render3D Core Profile 1` - from which every table, checklist, conformance matrix and capability
	# report is generated, hashed so a change to a profile is a line in a diff. It also runs the three
	# checks no reviewer reliably catches: a handler for every backend-owned feature, a conformance
	# test for every feature, and no test claiming a feature the profile does not have. Host-only and
	# seconds; the two coverage halves report NOT PERFORMED until a backend and a suite exist.
	["graphics-profile"]="tools/check-graphics-profile.sh"
	# The frozen native serial replay floor; a missed budget is a failing gate.
	["soft2d-performance"]="tools/check-soft2d-performance.sh"
	# THE OPENTYPE PROFILE, which bounds what a FONT may contain rather than what a backend must
	# draw. Its publication is a START GATE for the parser that reads untrusted font bytes, and a
	# start gate that drifts before the work begins has bounded nothing. Host-only and seconds.
	["opentype-profile"]="tools/check-opentype-profile.sh"
	["text-limits"]="tools/check-text-limits.sh"
	["font-declarations"]="tools/check-font-declarations.sh"
	# THE TEXT CONFORMANCE CORPUS: whole faces, authored and pinned by SHA-256, shaped and compared
	# against expected glyph indices and positions - Latin ligatures and kerning, Arabic in all four
	# joining forms, Hebrew marks in two classes, Devanagari reordering, Thai composition, Khmer
	# stacking, emoji sequences, mixed-direction paragraphs and variable instances whose metrics move
	# independently of their outlines. It also breaks the shaper four ways on a private copy and
	# requires each defect to be caught. Host-only, and under a minute.
	["text-corpus"]="tools/check-text-corpus.sh"
	# Unicode segmentation AND the bidirectional algorithm, measured against Unicode's OWN answers
	# rather than against a sample: five normative conformance files in full - and `BidiTest` alone is
	# seven hundred thousand cases - plus the tables regenerated from the pinned release and compared.
	# Host-only, and still seconds.
	["unicode-segmentation"]="tools/check-unicode-segmentation.sh"
	# Static initialisation is a mechanism the converged closure ADMITS, so it gets positive gates:
	# order across the provider DAG, what a constructor that stopped half way leaves behind,
	# destructors in reverse on a normal exit, and which of them a crash does not run.
	["lifecycle"]="tools/check-lifecycle.sh"
	# The ported loader ITSELF, in a guest, against a synthetic ICD. A substrate that satisfies every
	# undefined symbol and still cannot load an ICD has prepared nothing, and a gate that never runs
	# the thing being ported proves the wrong half.
	["foreign-loader-guest"]="tools/check-foreign-loader-guest.sh"
	# Every admitted foreign ABI facility, called once in a guest with its answer CHECKED. The static
	# gates hold the substrate to its exact surface and none of them shows that a facility works - a
	# symbol that is present and wrong is a link that succeeds and a driver that misbehaves later.
	["foreign-facilities-guest"]="tools/check-foreign-facilities-guest.sh"
	["dma-mode-carrier"]="tools/check-dma-mode-carrier.sh"
	["dma-mode-x86_64"]="tools/check-dma-mode-x86_64.sh"
	["dma-mode-ports"]="tools/check-dma-mode-ports.sh"
	["dma-mode-aarch64"]="tools/check-dma-mode-ports.sh --only aarch64"
	["dma-mode-riscv64"]="tools/check-dma-mode-ports.sh --only riscv64"
	# THE VIRTIO-IOMMU PROFILES OF THE PORTS: five rows of two phases each - a hostile or transition
	# phase on the test kernel, an ordinary phase on the built system - every phase its own gate and
	# its own catalog key, the rows and `iommu-ports` umbrellas a person runs by name. Emulated, so
	# minutes per phase.
	# THE LIVE HALF OF THE 2D DEMO'S PROOF: three timed frames off a real screen, with pixel checks
	# for the things a log cannot say - that the picture MOVES, that a shallow edge is antialiased,
	# that a blend is a mix, that a filtered region is filtered and that the line of text carries a
	# colour glyph in its own palette. It boots its own guest unless one is up, and takes down only
	# what it started.
	["qemu-2d-demo"]="tools/check-qemu-2d-demo.sh"
	# THE FRAME ACCOUNT: where a 2D frame's time goes, layer by layer, on the real virtio-gpu
	# driver. Three boots of one image - the kernel's record buffer armed on `development-trace`, dormant
	# on `development` - and a run refused unless every damage shape's named terms add up to its interval
	# within five percent, each against the demo's own armed report.
	["qemu-2d-account"]="tools/check-qemu-2d-account.sh"
	# AND THE 3D ONE, which asks a different set of questions of a different kind of frame: that a lit
	# object stands in front of a horizon in a bounded central region, that the ground's texture
	# REPEATS, that the translucent panel is a mix rather than either of its operands, that the 2D
	# overlay reached the same frame the 3D scene did, that two stated poses show what those poses
	# must show, that two aspect ratios show the same scene, and that `q` gives the console back.
	["qemu-3d-demo"]="tools/check-qemu-3d-demo.sh"
	# The Extended shadow/HDR phase has separate measurements and no Core 30 FPS threshold.
	["qemu-3d-extended"]="tools/check-qemu-3d-extended.sh"
	# A DEVICE PLUGGED INTO A LIVE MACHINE AND TAKEN OUT OF IT AGAIN, which is the only place the
	# whole hot-plug path happens at once: a port asserts, the kernel reads the slot, the inventory
	# grows a row, a driver binds - and a removal stops the driver and waits for its claim BEFORE the
	# slot goes down. The gate reads those two lines in order, because a log that only counted them
	# would pass for a surprise removal too.
	["qemu-pcie-hotplug"]="tools/check-qemu-pcie-hotplug.sh"
	# THE AUDIO DEVICE MODEL ON A LIVE MACHINE: the boot's two sound providers as devices, a card plugged into the
	# hot-plug slot taking a playing stream and giving it back when it is taken out, the operator's default and level,
	# and a voice session - read through AudioService's own inventory by `audioprobe`.
	["audio-routing"]="tools/check-audio-routing.sh"
	# AN IDLE MACHINE THAT TAKES NO TICK, on all three targets, one guest at a time: bytes typed on the
	# UART echoed within a second, the per-core idle records crediting the wakes to the UART's receive
	# line rather than to a poll, a device plugged over QMP into the idle machine seen - and how often
	# each idle core woke. The paths it drives are the production kernel's alone.
	["tickless-idle"]="python3 tools/check-tickless-idle.py"
	# A PCIe FUNCTION REPORTING AN ERROR ON A LIVE MACHINE, which is the only place that path happens
	# at all: hardware sets a status bit, the kernel reads it through the window ACPI described and
	# says what happened, and a FATAL one stops the function mastering the bus and takes its binding to
	# `Quarantined`. The injection is the point - nothing this system can be asked to do produces an
	# error record, so the gate makes the hardware misbehave.
	["qemu-pcie-aer"]="tools/check-qemu-pcie-aer.sh"
	# THE SECOND PORT OF A VIRTIO-SERIAL DEVICE, proved by the port's OWN chardev: a generic port is
	# opened through the control queue, so a driver without MULTIPORT cannot see it, open it or write
	# to it. What the gate reads is the line on that port's capture and its absence from the
	# console's - which is routing rather than liveness.
	["virtio-multiport"]="tools/check-qemu-virtio-multiport.sh"
	["iommu-ports"]="tools/check-qemu-iommu-ports.sh"
	["iommu-aarch64-direct-gicv2"]="tools/check-qemu-iommu-ports.sh --only aarch64:direct-gicv2"
	["iommu-aarch64-direct-gicv2-hostile"]="tools/check-qemu-iommu-ports.sh --only aarch64:direct-gicv2:hostile"
	["iommu-aarch64-direct-gicv2-ordinary"]="tools/check-qemu-iommu-ports.sh --only aarch64:direct-gicv2:ordinary"
	["iommu-aarch64-direct-gicv3-its"]="tools/check-qemu-iommu-ports.sh --only aarch64:direct-gicv3-its"
	["iommu-aarch64-direct-gicv3-its-transition"]="tools/check-qemu-iommu-ports.sh --only aarch64:direct-gicv3-its:transition"
	["iommu-aarch64-direct-gicv3-its-ordinary"]="tools/check-qemu-iommu-ports.sh --only aarch64:direct-gicv3-its:ordinary"
	["iommu-aarch64-uefi-gicv2"]="tools/check-qemu-iommu-ports.sh --only aarch64:uefi-gicv2"
	["iommu-aarch64-uefi-gicv2-transition"]="tools/check-qemu-iommu-ports.sh --only aarch64:uefi-gicv2:transition"
	["iommu-aarch64-uefi-gicv2-ordinary"]="tools/check-qemu-iommu-ports.sh --only aarch64:uefi-gicv2:ordinary"
	["iommu-aarch64-uefi-gicv2-display"]="tools/check-qemu-iommu-ports.sh --only aarch64:uefi-gicv2:display"
	["iommu-riscv64-direct-aia"]="tools/check-qemu-iommu-ports.sh --only riscv64:direct-aia"
	["iommu-riscv64-direct-aia-hostile"]="tools/check-qemu-iommu-ports.sh --only riscv64:direct-aia:hostile"
	["iommu-riscv64-direct-aia-ordinary"]="tools/check-qemu-iommu-ports.sh --only riscv64:direct-aia:ordinary"
	["iommu-riscv64-uefi-aia"]="tools/check-qemu-iommu-ports.sh --only riscv64:uefi-aia"
	["iommu-riscv64-uefi-aia-transition"]="tools/check-qemu-iommu-ports.sh --only riscv64:uefi-aia:transition"
	["iommu-riscv64-uefi-aia-ordinary"]="tools/check-qemu-iommu-ports.sh --only riscv64:uefi-aia:ordinary"
	["iommu-riscv64-uefi-aia-display"]="tools/check-qemu-iommu-ports.sh --only riscv64:uefi-aia:display"
	# TWO SUITES OF ONE ARCHITECTURE AT ONCE, each proving it ran its OWN selection. The per-run
	# staging of the kernel, the medium and the loader was argued for in comments and reproduced by
	# hand once; this is the standing proof, and it is the one gate here that deliberately overlaps
	# two guests rather than avoiding it.
	["concurrent-selection"]="tools/check-concurrent-selection.sh"
	# The other direction. `capability-model` explores what the model can do; this
	# replays what the KERNEL did against it, and requires the checker to refuse eleven deliberate
	# defects before it is trusted with a real trace.
	["capability-trace"]="tools/check-capability-trace.sh --require-live"
	# The same five defects in the KERNEL rather than in the model, each
	# required to be caught by the QEMU conformance fixture. Builds and boots a mutated kernel from a
	# COPY of the tree - nothing here writes a source file.
	["implementation-mutations"]="tools/check-implementation-mutations.sh"
	# The gate that proves the gate can fail. Six deliberate defects, each required to be
	# caught by the invariant that names it, and nine covers each required to be REFUTED.
	["model-mutations"]="tools/check-model-mutations.sh"
	# THE SAME QUESTION ASKED OF THE DRIVER DECISION MODULES, which the driver roadmap asks for by
	# name: "deterministic malformed mutations", because a family with host tests has a count of
	# tests and not yet any evidence of what they would notice. Ten deliberate defects - the queue
	# length taken from a zero-based register, a completion believed on half its status, a transfer
	# one page short, a command-issue bit read as success, a port bitmap read as a count, a card sized
	# by the wrong CSD version, a capacity bit read before it is valid, a codec verb built with the
	# wrong payload width, a format word written as the numbers it names, and the block wire's
	# refusal collapsed into its device failure - each required to be caught by the test named for it.
	# Every one of them is SILENT in production, which is why each has a test and why the test has to
	# be seen failing. Runs on a copy; nothing here writes the working tree.
	["driver-mutations"]="tools/check-driver-mutations.sh"
	# THE ONE WAIT, ENFORCED. DeviceManager's supervisor loop carries a note saying why it must hold
	# exactly one wait, and five places broke it: a blocking receive or a blocking send with no
	# deadline, on a peer that can go quiet, stops the supervisor dead - no catalogue, no device
	# policy, no bus events, no teardowns, no chassis events. A call that genuinely must wait says so
	# with a marker and a reason; everything else is refused.
	["supervisor-waits"]="tools/check-supervisor-waits.sh"
	# The two trust profiles differ in the BINARY. The test key's private half is
	# published on purpose, which is exactly why a release loader must contain none of it.
	["trust-profile"]="tools/check-trust-profile.sh"
	# The boot that must NOT happen. One successful signed boot proves the
	# pieces fit; only a refused one proves the check is load-bearing.
	["signed-boot"]="tools/check-signed-boot.sh"
	# The firmware verifies the LOADER, or the loader does not run. Preflights its four
	# host tools by name and skips nothing when one is missing.
	["secure-boot"]="tools/check-secure-boot.sh"
	["rollback-floor-x86_64"]="tools/check-rollback-floor-x86_64.sh"
	# The other configuration of the same source, compiled. `development-gate` above checks which
	# artifacts a configuration STAGES; it never builds the one it is guarding, and the profile it
	# guards stopped compiling twice in one release without anything noticing.
	["development-build"]="tools/check-development-build.sh"
	["artifact-metadata"]="tools/check-artifact-metadata.sh"
	["dynamic-report"]="tools/check-dynamic-report.sh --check"
	# The checker above decides whether the tracked reports still describe the tree, and it used to
	# prove itself by re-invoking itself - a second full ELF sweep that accepted any nonzero status
	# as proof. This tests its exit contract from outside, against a fixture, in seconds.
	["dynamic-report-regressions"]="tools/check-dynamic-report-regressions.sh"
	# The same source gives the same bytes wherever the tree is. Each crate is its own Cargo workspace
	# reaching its neighbours by `../` paths, and cargo hashes such a path into every crate identity, so
	# the release built from a sealed copy at another path differed from the same commit built in place.
	# `rustc-wrapper.sh` takes the path out; this holds it to that against a fixture built at two paths,
	# and proves the fixture reaches the defect by building it once without the wrapper.
	["reproducible-build"]="tools/check-reproducible-build.sh"
	["test-tags"]="harness/check-test-tags.sh"
	# The harness that decides whether every other test passed, tested against fakes. An audit found
	# four of its oracles reporting success without measuring their subject; each looked correct on a
	# reading, which is why this is a gate rather than a review note.
	["boot-harness"]="harness/harness-test.py"
	["host-tests"]="tools/check-host-tests.sh"
	# The shell scheduler `verify.sh` is, driven over plans written for it: failed-descendant
	# suppression, a prerequisite shared by two branches, FAIL outranking INCOMPLETE, an unmeasured
	# cost against a budget, and the guest-slot reservation. Everything it decides was unreachable by
	# a test until this existed, which is why its ordering defects were found by reading.
	["verify-scheduler"]="tools/check-verify-scheduler.sh"
	["verify-model"]="cargo run --quiet --manifest-path tools/verify-model/Cargo.toml -- check"
	["verify-model-tests"]="cargo test --quiet --manifest-path tools/verify-model/Cargo.toml"
	# The evidence path's own fixtures: a kept log outlives its producer, a replaced tool or
	# firmware image is not what boots, a release snapshot refuses a write, a moved tree fails
	# its dossier. Boots two short x86_64 guests.
	["verify-evidence"]="tools/check-verify-evidence.sh"
	# THE DEVELOPMENT GUEST'S LIFECYCLE: image, boot, readiness, the four development checks
	# against that instance, teardown - run-private state throughout, so it never depends on a
	# guest somebody left running and never disturbs one. Its catalog row is the lifecycle
	# producer, not a gate row: the development checks name it as their prerequisite.
	["development-lifecycle"]="tools/check-development-lifecycle.sh"
	["static-image"]="tools/check-static-injection.sh static"
	["undeclared-edge"]="tools/check-static-injection.sh undeclared-edge"
	["duplicate-edge"]="tools/check-static-injection.sh duplicate-edge"
	["malformed-dynamic"]="tools/check-static-injection.sh malformed-dynamic"
	["malformed-symbol-relocation"]="tools/check-static-injection.sh malformed-symbol-relocation"
	["identity-note"]="tools/check-static-injection.sh identity-note"
	["volume-layout"]="tools/check-volume-layout.sh ../.build/boot/volume-x86_64.pkg"
	["milestone-index"]="tools/check-milestone-index.sh"
	# EVERY ENTRY POINT ENDS WITH A VERDICT, proved by making them FAIL. A gate that only ran them
	# successfully would prove nothing about the defect it exists for: a failed run and a running run
	# were indistinguishable, and the failure paths are where the shapes differ.
	["run-verdict"]="tools/check-run-verdict.sh"
	# THE DRIVER PROTOCOL VERSION, IN THE BYTES THAT SHIPPED. It is read before a driver is given a
	# device, so a note that did not survive the link and the strip would make that refusal a check
	# of nothing - silently, because a driver with no note reads exactly like one that declares no
	# version.
	["driver-protocol-note"]="tools/check-driver-protocol-note.sh"
	# Generated or compiled artifacts below src, in the working tree and anywhere in reachable
	# history. Two Justfile recipes that nothing called; cheap enough to be part of "check it", and
	# a tree that has committed a build output does not un-commit it by nobody looking.
	# The dependency and licensing policy, which is three refusals rather than a description: an
	# unreviewed licence, a source the build downloads, and a copied implementation whose attribution
	# was lost. Each is a build failure, because a warning on a licence question is read once and the
	# failure it prevents is found by somebody else in a distributed binary.
	["dependency-policy"]="tools/check-dependency-policy.sh"
	# The foreign-substrate lockfile against the tree it pins. A cross file or a sysroot header
	# edited after the freeze changes the ABI every later measurement was taken under, silently -
	# and the inventory would then describe a compile nobody can reproduce.
	["foreign-pin"]="tools/check-foreign-pin.sh"
	# The foreign ABI facilities are EXACTLY what the derived inventory names. "Do not grow a general
	# POSIX layer" is a rule about a direction of travel and every step along it looks reasonable;
	# it holds only if adding a symbol the inventory does not name fails.
	["foreign-facilities"]="tools/check-foreign-facilities.sh"
	# The profile sysroot declares exactly what the substrate provides - the inverse of the bootstrap
	# sysroot's rule, which is sized by the option set. An inversion nobody checks decays back into
	# what it inverted, one declaration at a time, and the link failure arrives weeks later.
	["profile-sysroot"]="tools/check-profile-sysroot.sh"
	# A foreign artifact's identity is load bearing field by field: the compiler, the archiver, the
	# linker, the flags, the sysroot and the configure inputs each change what the artifact IS without
	# changing a source byte, so each must move its digest, its consumer edges and its cache key.
	["foreign-identity"]="tools/check-foreign-identity.sh"
	# Pass 2: the converged audit link. An archive does not resolve its external symbols, so pass 1
	# measures a CANDIDATE surface; what the substrate must provide is what a link actually resolved,
	# and the gate is the fixed point rather than the first link.
	["foreign-audit-link"]="tools/check-foreign-audit-link.sh"
	# The C++ ABI decision matrix, on the artifact. Exception tables, RTTI and `atexit` registration
	# are FORBIDDEN under this pin, which means flags that stop them being emitted AND a check that
	# catches them if a flag, a compiler or a source ever changes that.
	["foreign-cxx-abi"]="tools/check-foreign-cxx-abi.sh"
	# The audit-linked artifact itself, through the generic checks, as a file. This milestone
	# previously exempted the one artifact whose surface it claims - only a synthetic one was checked
	# - which would have let it close with a substrate derived from an ELF the importer rejects.
	["foreign-audit-artifact"]="tools/check-foreign-audit-artifact.sh"
	["source-hygiene"]="tools/check-source-hygiene.sh --current"
	["source-history-hygiene"]="tools/check-source-hygiene.sh --history"
	["single-cap-receive"]="tools/check-single-cap-receive.sh"
	# A kernel allocation ring 3 can trigger must be able to refuse. Three audits closed that class
	# by enumeration and a fourth would have found the next member; this is the rule instead.
	["kernel-allocations"]="tools/check-kernel-allocations.sh"
	# A frame a page table ever pointed at goes back through `frame::retire`. The module's own doc
	# comment said so and the next round still wrote a rollback that unmapped a page and called
	# `deallocate` - a rule in a comment is a rule the next diff does not read.
	["frame-retirement"]="tools/check-frame-retirement.sh"
	# What ServiceManager fills a role with is written by the role's NAME, and the manifest is what
	# names them. A name the manifest does not have is wiring for a role nobody is asked for, and a
	# service that is given something once and is not on the list of those has its one connection
	# spent by the first restart.
	["bootstrap-plan"]="tools/check-bootstrap-plan.py"
	# ServiceManager whole, on the host, against services that fail in every way it has to survive.
	# Its starts, stops, sleeps and power verbs share one wait, and a guest shows none of the orders
	# they can meet in on demand.
	["service-supervision"]="python3 tools/check-service-supervision.py"
	# WHAT A FAILED LAUNCH SAYS AND LEAVES BEHIND: ServiceManager decides from the first whether to try
	# again, and the second adds up with every try. Every step of a launch is failed here once.
	["process-launches"]="python3 tools/check-process-launches.py"
	# The tool an operator runs while services are down, launched by PermissionManager's own code and
	# run as it is: a missing service must take neither the launch nor the next grant with it.
	["restartctl"]="python3 tools/check-restartctl.py"
	# A hand-written `extern` declaration and the generated function it is forwarded to are joined
	# by a bare jump, so a signature that disagrees is a silent argument-register mismatch rather
	# than a link error. One such pair made every transactional write in the system return "no
	# answer", and it compiled without a warning.
	["forwarded-abi"]="tools/check-forwarded-abi.py"
	# A manifest role naming an LSIDL interface that does not exist. The field is a reference and
	# nothing resolved it, so four of the twenty names in the file were wrong from the day they
	# were written - harmlessly, because no generator reads it yet, which is exactly how a
	# declaration rots: it is read by people, who believe it.
	["declared-interfaces"]="tools/check-declared-interfaces.py"
	["no-fixed-provider-slots"]="tools/check-no-fixed-provider-slots.sh"
	["provider-routing"]="tools/check-provider-routing.py"
	["provider-media-order"]="tools/check-provider-media-order.sh"
	# DeviceManager watched the development agent in a SECOND wait in front of its one wait, and that
	# set had no catalogue root in it - so the development configuration deadlocked on the first
	# service to ask the catalogue for a connection, and nothing boots that configuration to notice.
	["one-wait"]="tools/check-one-wait.sh"
	["driver-event-dispatch"]="python3 tools/check-driver-event-dispatch.py"
	["guest-verdict"]="python3 tools/check-guest-verdict.py"
	# A capability the grant loop never walks is one no manifest row can deliver. `lsdev` held
	# `DevicePolicy` from the day the operator verbs were built and received the CONFIG client under
	# its tag, so every operator verb was unreachable; `kill` had the same hole and could end nothing.
	["grant-vocabulary"]="tools/check-grant-vocabulary.sh"
	["smp-core-cap"]="tools/check-smp-core-cap.sh"
	# The line addressed to a tool appears only where a tool is reading it. Two boots, and the
	# ABSENCE on an interactive profile is half of what it proves.
	["perf-anchor"]="tools/check-perf-anchor.sh"
	["gate-result-logs"]="tools/check-gate-result-logs.sh"
	["gate-oracles"]="tools/check-gate-oracles.sh"
	["component-oracles"]="tools/check-component-oracles.sh"
	# ONE ENTRY PER PROFILE, and the umbrella above kept for a person who wants all eight.
	#
	# Eight profiles inside one step is one duration divided eight ways - and `record_step` divides
	# evenly, so every per-profile figure on disk was an artefact of the batching rather than a
	# measurement. An emulated four-core aarch64 profile and a one-core riscv64 one differ by more
	# than that arithmetic can express, and the scheduler needs to be able to tell them apart.
	["arch-profile-aarch64-gicv2-1"]="tools/check-qemu-arch-profiles.sh --only aarch64:gicv2:1"
	["arch-profile-aarch64-gicv2-4"]="tools/check-qemu-arch-profiles.sh --only aarch64:gicv2:4"
	["arch-profile-aarch64-gicv3-1"]="tools/check-qemu-arch-profiles.sh --only aarch64:gicv3:1"
	["arch-profile-aarch64-gicv3-4"]="tools/check-qemu-arch-profiles.sh --only aarch64:gicv3:4"
	["arch-profile-aarch64-gicv3-its-1"]="tools/check-qemu-arch-profiles.sh --only aarch64:gicv3-its:1"
	["arch-profile-aarch64-gicv3-its-4"]="tools/check-qemu-arch-profiles.sh --only aarch64:gicv3-its:4"
	["arch-profile-aarch64-gicv3-its-device-4"]="tools/check-qemu-arch-profiles.sh --only aarch64:gicv3-its-device:4"
	["arch-profile-aarch64-uefi-1"]="tools/check-qemu-arch-profiles.sh --only aarch64:uefi:1"
	["arch-profile-riscv64-aia-1"]="tools/check-qemu-arch-profiles.sh --only riscv64:aia:1"
	["arch-profile-riscv64-aia-4"]="tools/check-qemu-arch-profiles.sh --only riscv64:aia:4"
	["arch-profile-riscv64-uefi-1"]="tools/check-qemu-arch-profiles.sh --only riscv64:uefi:1"
	# THE POSITIVE NO-DEVICE-TREE ROWS. Each builds a loader that declines to pass the firmware's tree
	# on, so the kernel is handed a machine with none and selects the static descriptor its named
	# profile authorises - the half a boot WITH a tree cannot show.
	["arch-profile-aarch64-no-dt-1"]="tools/check-qemu-arch-profiles.sh --only aarch64:no-dt:1"
	["arch-profile-riscv64-no-dt-1"]="tools/check-qemu-arch-profiles.sh --only riscv64:no-dt:1"
	# THE SAME TREELESS ROWS WITH THE DMA-MODE RECORD ABSENT: the fail-closed half on the one path
	# where no carrier that depends on a tree could answer. The loader halts before a kernel loads.
	["arch-profile-aarch64-no-dt-absent-1"]="tools/check-qemu-arch-profiles.sh --only aarch64:no-dt-absent:1"
	["arch-profile-riscv64-no-dt-absent-1"]="tools/check-qemu-arch-profiles.sh --only riscv64:no-dt-absent:1"
	# THE THREE NUMA PROFILES, ONE STEP EACH, for the reason directly above.
	#
	# `qemu-numa` boots x86_64 under KVM and then aarch64 and riscv64 under emulation, and as one
	# step the scheduler could neither run them against each other nor measure them apart: one
	# duration divided three ways, with the KVM boot and the two emulated ones averaged together.
	# It is now the union of these three, and like `qemu-arch-profiles` it stays runnable by name
	# and is never selected.
	["numa-profile-x86_64"]="tools/check-qemu-numa.sh --only x86_64"
	["numa-profile-aarch64"]="tools/check-qemu-numa.sh --only aarch64"
	["numa-profile-riscv64"]="tools/check-qemu-numa.sh --only riscv64"
	# A warning answered by switching the lint off rather than by fixing the code. Ninety-one such
	# attributes had accumulated, hiding a hundred and twenty more warnings than the build printed -
	# and hiding them UNEVENLY, so the same code was reported on one target and silent on another.
	["no-suppression"]="tools/check-no-suppression.sh"
	# The boot manifest and its host-tested verifier were written first, and the two defects the
	# system actually had were in neither: the x86_64 boot medium carried no manifest at all, and the
	# kernel read from a boot medium was checked against nothing. A verifier that is right about files nobody
	# reads is not integrity - this asks the loader's question of the media on disk.
	["boot-manifest"]="tools/check-boot-manifest.sh"
	# The `--artifact` fast path knows a library's DEPENDENCIES, or it reports an artifact as
	# current after a crate it compiles against changed - which makes every test result taken on
	# that artifact meaningless. Its own family's `quick` and `provider` modes are not gates because
	# they rebuild the whole graph; this one is two targeted builds.
	["targeted-cache"]="tools/check-shared-cache.sh targeted"
)

FORMATS=(bmp gif ico icns jpeg pcx png ppm qoi tga webp)

# A gate that can also REGENERATE what it checks, and the command that does it.
#
# The dynamic report is three tracked TSVs describing the staged ELF graph; the gate compares them
# against the tree and `--write` produces them. Those were two Justfile recipes with nothing to say
# they were two halves of one thing - and the writing half is the one that must be reached
# deliberately, since it overwrites files under review.
declare -A REFRESH=(
	["dynamic-report"]="tools/check-dynamic-report.sh --write"
)

# Checks that take arguments, so they are flags rather than gate names - and, like --conformance,
# they run only when asked. Each rebuilds or re-stages something, which is why none belongs in the
# set `./check.sh` with no arguments runs.
#
#   --staged-image [T...]      are the staged images on disk the ones this tree produces
#   --cache-check MODE         quick | provider | targeted - build-cache invalidation, end to end
#   --fast-path [T] [A...]     the targeted build and the authoritative rebuild produce equal bytes

help() {
	usage_and_exit <<EOF
usage: check.sh [--gate NAME[,NAME...]] [--conformance [FORMAT[,FORMAT...]]]
                [--refresh NAME] [--staged-image [TARGET...]] [--cache-check MODE]
                [--fast-path [TARGET] [ARTIFACT...]] [--list]

Runs the build gates and the image conformance suites. With no arguments, runs everything.

  --gate NAME          run these gates only ('all' for every gate)
  --conformance [FMT]  run these conformance suites only (no value, or 'all', means every format)
  --refresh NAME       REGENERATE what a gate checks, instead of checking it
  --staged-image [T]   are the staged images the ones this tree produces (default: all staged)
  --cache-check MODE   build-cache invalidation end to end: quick | provider | targeted
  --fast-path [T] [A]  the targeted build and the authoritative rebuild produce equal bytes
  --list               print the names and exit
  -h, --help           this text

gates:
  ${!GATES[*]}

refreshable:
  ${!REFRESH[*]}

conformance formats:
  ${FORMATS[*]}

examples:
  ./check.sh                            # everything
  ./check.sh --gate volume-layout       # one gate
  ./check.sh --conformance png,webp     # two formats
  ./check.sh --conformance              # every format, no gates
  ./check.sh --refresh dynamic-report   # rewrite the tracked reports from the built tree

The four argument-taking checks rebuild or re-stage something, so they run only when named - never
as part of a bare ./check.sh.

Gates that inspect built artifacts expect a build to exist; run ./build.sh first.
EOF
}

# Report HOW a gate failed, not just that the run stopped.
#
# `set -e` made a failing gate end the run with whatever the gate had printed - which for a gate
# that is KILLED is nothing at all. Three runs ended that way in one night, each at a different
# point, and the empty log left no way to tell a gate that refused its input from one that was
# taken out from under us. A status is not a diagnosis, but it separates those two: an ordinary
# non-zero exit means the gate decided, and a signal means something else decided for it.
run_gate() {
	local name="$1" cmd="${GATES[$1]:-}" status=0 started=$SECONDS
	[[ -n "$cmd" ]] || die "unknown gate '$name' (--list to see them)"
	note "gate: $name"
	# THE KEY THIS GATE DISCHARGES, told to the gate so it can keep its phase logs under it, and
	# used here to publish its envelope. The lifecycle gate is the one `check.sh` gate whose catalog
	# row is not a gate row: it is the development-instance producer, and the development checks
	# it runs publish their own envelopes from inside it.
	local key="gate.$name / host / host / default"
	[[ "$name" == development-lifecycle ]] && key="dev.lifecycle / x86_64 / dev-guest / development"
	export LIBER_GATE_KEY="$key"
	# Backgrounded and waited for, so a signal to this script is acted on now rather than after the
	# gate finishes - see `guest_cleanup` in lib.sh. A gate is also a SUBSHELL, which is why a trap
	# inside the gate script itself does not help: it never hears the signal.
	#
	# INSIDE A RUN THE GATE'S OUTPUT IS ALSO ITS RESULT LOG: captured through `tee` - the person
	# watching still sees it - and copied into the run by the envelope. `pipefail` makes the
	# pipeline's status the gate's, a killed gate included.
	local gate_log="" gate_pid
	# THE TRACE AN INJECTION GATE KEEPS IS NAMED HERE, one per gate, so a failure prints this gate's and removes
	# this gate's: the glob over every `liber-injection-trace.*.log` printed and deleted another gate's beside it.
	local trace
	trace="$(mktemp -u "${TMPDIR:-/tmp}/liber-injection-trace.XXXXXXXX").log"
	export LIBER_INJECTION_TRACE="$trace"
	if evidence_active; then
		gate_log="$(mktemp "${TMPDIR:-/tmp}/liber-gate-$name.XXXXXX")"
		{ (cd "$SRC_DIR" && eval "$cmd") 2>&1 | tee "$gate_log"; } &
	else
		(cd "$SRC_DIR" && eval "$cmd") &
	fi
	gate_pid=$!
	# AND THE GATE IS OWNED, so an interrupted `check.sh` stops the gate it started rather than
	# leaving it to finish into a run nobody is waiting for.
	register_run_child "$gate_pid"
	wait "$gate_pid" || status=$?
	forget_run_child "$gate_pid"
	unset LIBER_GATE_KEY LIBER_INJECTION_TRACE
	# A REFUSED GATE JUDGED NOTHING (`staging-state.sh`): what it boots or pairs was not in the state it
	# needs, and it said so before it ran. So it publishes nothing either way, and its outcome is that of
	# its next run.
	if [[ "$status" -eq "$STATE_REFUSED" ]]; then
		[[ -z "$gate_log" ]] || rm -f "$gate_log"
		rm -f "$trace"
		note "gate '$name' REFUSED to run (exit $status) - it needs another state of the staging, named above"
		return "$status"
	fi
	if [[ -n "$gate_log" ]]; then
		# PUBLISHED BEFORE THE FAILURE IS REPORTED, because reporting returns. `--if-absent`: a gate
		# that published its own envelope - the lifecycle producer - is not published over.
		local outcome=passed
		[[ "$status" -eq 0 ]] || outcome=failed
		evidence_publish "$key" "check.sh gate $name" "$outcome" "$((SECONDS - started))" --if-absent --log "$gate_log"
		rm -f "$gate_log"
	fi
	if [[ "$status" -ne 0 ]]; then
		# Bash reports a killed child as 128 + the signal number.
		if [[ "$status" -gt 128 ]]; then
			note "gate '$name' was KILLED by signal $((status - 128)) - it did not fail, something stopped it"
		else
			note "gate '$name' failed (exit $status)"
		fi
		# And whatever execution trace the gate left behind.
		#
		# The injection gates write one as they go, precisely because their unexplained deaths are the
		# ones where nothing is left alive to report: a signal skips the gate's own EXIT trap, so the
		# gate cannot print its own trace and the only thing that can is out here. Printed and then
		# removed, so a later run is never read as this one's - and only this gate's.
		if [[ -s "$trace" ]]; then
			note "the last commands '$name' ran, from $trace:"
			tail -n 15 "$trace" | sed 's/^/    /' >&2
		fi
		rm -f "$trace"
		return "$status"
	fi
	rm -f "$trace"
}

run_conformance() {
	local fmt="$1"
	[[ " ${FORMATS[*]} " == *" $fmt "* ]] || die "unknown conformance format '$fmt' (--list to see them)"
	note "conformance: $fmt"
	(cd "$SRC_DIR" && cargo run --release --manifest-path "tools/$fmt-conformance/Cargo.toml")
}

gates=()
formats=()
refreshes=()
# Each is "did the caller ask" plus the arguments it gave, because all three take an OPTIONAL list.
staged_image=0
staged_image_targets=()
cache_check=""
fast_path=0
fast_path_args=()
want_gates=1
want_conformance=1

while [[ $# -gt 0 ]]; do
	case "$1" in
	-h | --help) help ;;
	--list)
		echo "gates:       ${!GATES[*]}"
		echo "conformance: ${FORMATS[*]}"
		exit 0
		;;
	--gate)
		[[ $# -ge 2 ]] || die "--gate needs a name"
		# Command substitution, NOT process substitution: `parse_list` refuses an unknown name by
		# exiting, and inside `< <(...)` that exit is the subshell's alone - the script carried on
		# with an empty selection, which then fell through to "nothing selected means everything"
		# and ran every gate. A validation failure that ends up running MORE than was asked is
		# worse than one that runs nothing.
		picked_raw="$(parse_list "$2" gate "${!GATES[*]}")"
		mapfile -t picked <<<"$picked_raw"
		gates+=("${picked[@]}")
		want_conformance=0
		shift 2
		;;
	--conformance)
		# The value is optional: `--conformance` alone means every format.
		if [[ $# -ge 2 && "$2" != -* ]]; then
			picked_raw="$(parse_list "$2" format "${FORMATS[*]}")"
			mapfile -t picked <<<"$picked_raw"
			formats+=("${picked[@]}")
			shift 2
		else
			formats=("${FORMATS[@]}")
			shift
		fi
		want_gates=0
		;;
	--refresh)
		[[ $# -ge 2 ]] || die "--refresh needs a name (refreshable: ${!REFRESH[*]})"
		[[ -n "${REFRESH[$2]:-}" ]] || die "'$2' cannot be refreshed (refreshable: ${!REFRESH[*]})"
		refreshes+=("$2")
		want_gates=0
		want_conformance=0
		shift 2
		;;
	--staged-image)
		staged_image=1
		want_gates=0
		want_conformance=0
		shift
		# Every following non-flag word is a target. With none, the script checks every staged image.
		while [[ $# -gt 0 && "$1" != -* ]]; do
			staged_image_targets+=("$1")
			shift
		done
		;;
	--cache-check)
		[[ $# -ge 2 ]] || die "--cache-check needs a mode (quick, provider or targeted)"
		cache_check="$2"
		want_gates=0
		want_conformance=0
		shift 2
		;;
	--fast-path)
		fast_path=1
		want_gates=0
		want_conformance=0
		shift
		# The target, then the artifacts to sample. With none, the script picks its own defaults.
		while [[ $# -gt 0 && "$1" != -* ]]; do
			fast_path_args+=("$1")
			shift
		done
		;;
	*) die "unexpected argument '$1' (try --help)" ;;
	esac
done

# Nothing selected means everything - the CI case, and the one a person means by "check it".
if [[ ${#gates[@]} -eq 0 && $want_gates -eq 1 ]]; then
	gates=("${!GATES[@]}")
fi
if [[ ${#formats[@]} -eq 0 && $want_conformance -eq 1 ]]; then
	formats=("${FORMATS[@]}")
fi

logs_run_begin
for gate in "${gates[@]:-}"; do
	[[ -n "$gate" ]] && run_gate "$gate"
done
for name in "${refreshes[@]:-}"; do
	[[ -n "$name" ]] || continue
	note "refresh: $name"
	(cd "$SRC_DIR" && eval "${REFRESH[$name]}")
done
if ((staged_image)); then
	note "staged-image: ${staged_image_targets[*]:-every staged target}"
	(cd "$SRC_DIR" && tools/check-staged-image.sh "${staged_image_targets[@]}")
fi
if [[ -n "$cache_check" ]]; then
	note "cache-check: $cache_check"
	(cd "$SRC_DIR" && tools/check-shared-cache.sh "$cache_check")
fi
if ((fast_path)); then
	# The script's own default target when none is named, so the flag alone means what the recipe
	# it replaces meant.
	set -- "${fast_path_args[@]}"
	[[ $# -ge 1 ]] || set -- x86_64
	note "fast-path: $*"
	(cd "$SRC_DIR" && tools/check-fast-path-parity.sh "$@")
fi

note "all selected checks passed"
