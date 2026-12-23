#!/usr/bin/env bash
# Unified QEMU runner for all architectures: x86_64, aarch64, riscv64.
#
# Usage: qemu-run.sh [x86_64|aarch64|riscv64] [kernel-elf]
# No arguments: detect native arch from uname -m and use default kernel path.
# First arg matching an arch selects it; optional second arg overrides kernel ELF.
# First arg not matching an arch is treated as kernel ELF (backward-compatible).
#
# Environment variables (preserved across all architectures):
#   DEBUG=1   QEMU waits for GDB (-s -S) on port :1234
#   NOKVM=1   disable KVM (more reliable single-stepping under TCG)
#   TEST=1    test mode (isa-debug-exit or semihosting, maps exit code to pass/fail)
#   LIBER_BOOT_PROFILE  which profile name goes over fw_cfg with DEV_PROFILE=1. `development` is the
#                       interactive instance a PERSON boots; `development-trace` is what
#                       `perf-trace.py` boots, and it is the only one the kernel emits its raw
#                       `\x1ePERF` anchor on - a line addressed to a tool, shown only where one is.
#   DEV_PROFILE=1 development profile: names it over fw_cfg so the guest reports it and
#             DeviceManager starts a control agent, and attaches the channel the agent
#             answers on. On x86_64 that is the persistent instance `./dev.sh up` owns; on
#             the other targets it is a one-shot guest a scenario runner drives cold, which
#             is why this is not x86_64-only. Refused together with TEST.
#   SERIAL=   QEMU serial backend (default mon:stdio; e.g. file:boot.log or stdio)
#   SMP=N     override core/hart count (default: nproc, with arch-specific caps)
#   TSC_DEADLINE=on|off
#             x86_64: whether the CPU offers the TSC-deadline timer (default on). An idle core's
#             one-shot is the deadline MSR where CPUID offers it and a local APIC count otherwise,
#             and KVM with the in-kernel local APIC always offers it - so the count is exercised only
#             by a boot that says `off`. A NAMED KNOB RATHER THAN A QEMU_EXTRA RECIPE, because which
#             timer an idle core programmed is what such a run is for.
#   GPU_SIZE=WxH  the x86_64 interactive `virtio-vga`'s scanout size (its xres and yres)
#   VGA=std   x86_64 interactive: q35's own VGA function at 00:01.0 instead of `virtio-vga` - the boot framebuffer in a
#             function's BAR, presented by DisplayService as the boot framebuffer (the brightness gate's ACPI half)
#   MEM=      override RAM (default varies by arch)
#   USB_LEGACY=1  x86_64: UHCI, OHCI and EHCI with its companions, each carrying devices, in place of xHCI - the
#             `usb-legacy` gate's machine; see `qemu_attach_usb_legacy`
#   STRIP=    none | debug | all for a harness-created boot medium (default: all)
#   DISPLAYS= space-separated list of vnc and/or spice (empty = headless)
#   VNC_ADDR= VNC bind address and display (default 0.0.0.0:0 - every interface, unauthenticated)
#   SPICE_PORT= SPICE TCP port (default 5930)
#   SPICE_ADDR= SPICE bind address (default 0.0.0.0 - every interface, unauthenticated; see below)
#   SPICE_ADDR= SPICE bind address (default 127.0.0.1)
#   AUDIO_WAV= capture virtio-sound output to this WAV file (overrides spice/none)
#   AUDIO_OUT_VOICES=N  explicit positive output-voice count for the none audio backend only
#             (default unchanged; refused with AUDIO_WAV or SPICE). Independent emulated cards
#             need separate voices when a crash leaves one active without supplying samples.
#   QEMU_EXTRA= extra QEMU arguments
#   ENTROPY=1   a `virtio-rng-pci` on an aarch64 or riscv64 run outside the suite, which has its own: neither port has
#               a random instruction, so without a device `SYS_RANDOM_GET` refuses - and a hibernation's keys are drawn
#               from it
#   RUN_DISK=   a system disk that outlives the run: created if absent - from the volume the medium is
#               paired with, where there is one - and used as it is if present, so two boots can share
#               one disk for a cold-reboot proof
#   SYSTEM_DISK= virtio | nvme | ahci | virtio-scsi - the controller the system disk sits behind (default
#               virtio). The others are how a gate boots the system from a disk that is not virtio-blk: the
#               same disk, on a controller of its own, so the scratch media the suite attaches stay where
#               its oracles look for them. On aarch64/riscv64, an explicit value also selects the paired
#               bootable volume; without it the ordinary unpaired port boot is unchanged.
#   SYSTEM_DISK_ADDR=  the PCI slot of that controller on `pcie.0` (default: the next free one). A gate that puts a
#               second controller of the same kind beside it reads each one by the address it gave it.
#   ESP_DISK_ADDR=  the same for the disk the firmware starts aarch64 and riscv64 from: a FAT volume like any other once
#               the system is up, so a gate that counts those has to know which one it is. U-Boot starts from its first
#               NVMe or SATA disk, so beside a system disk of that kind the address has to be the lower one.
#   LIBER_RUN_MODE=test|development|public|gate
#             THE RUN MODE, and the one carrier of it. It is REQUIRED: the outermost entry point
#             that knows sets it - `test.sh` says `test`, `run.sh` says `public`, the lab says
#             `development`, `check.sh` and every named gate say `gate` - each only when it is
#             unset, so the outermost one wins. This runner never reads `TEST`, the development
#             profile scalar, `IOMMU` or `BOOT_IMAGE` as a run mode. What the mode decides is the
#             VALUE of the DMA-mode record this runner writes for a boot whose manifests carry
#             none; it never reaches the guest.
#   LIBER_DMA_MODE=enforcing-required|no-iommu
#             A gate that states its own DMA mode. Otherwise the matrix decides on every target:
#             whatever the machine is - `enforcing-required` with a virtio-iommu, `no-iommu`
#             without one - and the machine has one unless `IOMMU=0` (`./run.sh --no-iommu`) or
#             the test row (`TEST=1`), which stays untranslated on all three targets.
#   DMA_RECORD=absent|malformed|other|signed-provenance
#             Refusal fixtures for the carrier: write no record, a malformed one, one naming the
#             other mode, or one whose provenance byte claims `signed`. Used by the DMA-mode gates.
#   DMA_DTB_NODE=1
#             aarch64/riscv64 UEFI: ALSO put the boot-policy node into the firmware's device tree -
#             an independent producer beside the ESP file, which the loader must refuse.
#   DAMAGE_SIGNED_MANIFEST=1
#             aarch64/riscv64 UEFI: flip one byte of the signed manifest on the ESP this script
#             assembles, so a gate can prove the loader refuses a tampered one on the two ports that
#             have no shipping ISO to tamper with. Used by `check-signed-boot.sh` and nothing else.
#   DMA_ORDINARY=1
#             aarch64/riscv64: the REDUCED ORDINARY MACHINE of an enforcing profile - the
#             controller, the system volume, the NIC and (on a UEFI boot) the ESP, and no other bus
#             master. It is the ports' equivalent of what the x86_64 enforcing gate's traffic phase
#             already boots, and it exists because the full interactive machine puts about a dozen
#             translated endpoints through attach-and-map inside DeviceManager's boot window, which
#             an emulated port does not finish in time - the drivers are then torn down and the
#             services never start, on a boot whose isolation was perfectly correct. What it drops
#             is the fixture media, the USB controller and the interactive display, input and audio
#             devices; what it keeps is every endpoint the ordinary claim is about.
#   DMA_DISPLAY=1
#             aarch64/riscv64: the reduced machine above PLUS EXACTLY ONE ENDPOINT, the GPU. A gate
#             whose claim is about the display endpoint under translation needs that endpoint and
#             nothing else: asking for the whole interactive set to prove one device is what the
#             reduction exists to avoid, and one device is the difference between a claim that can be
#             gated and a boot that does not finish attach-and-map in time. Implies the reduced
#             machine, so the two are never spelled together.
#   LIBER_HARNESS_HOLD=FIFO
#             A fixture hook: after every input is BOUND - the medium, the firmware image and the
#             kernel opened once and hashed through their descriptors, the QEMU executable copied to
#             a content-addressed run-private path and hashed there - and before QEMU is started,
#             block until a line is read from FIFO. The evidence gate
#             replaces the tool and the firmware at their PATHNAMES inside that window and requires
#             the boot to use the bound bytes anyway. Never set outside that fixture.
#   LIBER_DEV_STATE=DIR
#             The development instance's run-private state: its control channel, monitor and QMP
#             sockets live in DIR rather than in .build/boot, and its writable image set is named
#             after DIR, so a lifecycle gate's instance never touches a person's and is never
#             refused by its lock. With COLD=1 the sockets live in DIR as well and the image set
#             stays the cold one, so two cold runs of one target each have their own.
#   QEMU_MONITOR_SOCKET=PATH, QEMU_QMP_SOCKET=PATH
#             The monitor and QMP sockets, where a caller names its own (`guest-gate.sh` does,
#             in its run's directory) - two guests of one target then hold two pairs.
#   USB_HOST= vendorid:productid for USB passthrough (x86_64 interactive only)
#   IDLE_FIXTURE=1    aarch64 and riscv64: the machine's tree given `/cpus/idle-states` (`fdt_edit.py idle-fixture`)
#   SYSTEM_SUSPEND_FIXTURE=1  riscv64 UEFI: enable OpenSBI's documented system-suspend test backend through its tree
#   I2C_FIXTURE=bus|hid|tcpc|tree  I2C_SOCKET=  GPIO_SOCKET=
#             attach QEMU's vhost-user I2C and GPIO controllers at their pinned slots, their device side
#             the `vhost-i2c-gpio.py` listening on the two sockets, with the guest's RAM on a shared memfd
#             - see `qemu_attach_i2c_fixture`. `test-kernel.sh` starts the backend and sets all three.
#             With `hid`, the firmware also DESCRIBES the backend's two HID-over-I2C models: on x86_64 an SSDT
#             (`acpi-fixture.py --hid-out`, loaded with `-acpitable`), on aarch64 and riscv64 through UEFI the
#             machine's tree dumped, given the `hid-over-i2c` nodes (`fdt_edit.py hid-fixture`) and handed back
#             with `-dtb` - see `qemu_attach_hid_table` and `i2c_hid_dtb_args`. With `tcpc`, the same for the
#             backend's port controller (`--tcpc`): `acpi-fixture.py --tcpc-out`, `fdt_edit.py tcpc-fixture`.
#   ACPI_FIXTURE=SSDT  ACPI_FIXTURE_MEMORY=FILE
#             x86_64: the ACPI gate's fixture - `SSDT` (`acpi-fixture.py --out`) through `-acpitable`, and an
#             `ivshmem-plain` function at slot 0x14 over the 1 MiB `FILE` the harness reads and writes - see
#             `qemu_attach_acpi_fixture`.
#   PCIE_HOTPLUG=acpi
#             x86_64 interactive: leave q35's ACPI-based PCIe hot-plug on (no
#             `acpi-pci-hotplug-with-bridge-support=off`), so the firmware keeps hot-plug and `_OSC` refuses it.
#   UEFI=1    boot through own UEFI loader (aarch64/riscv64 only)
#   GIC=      aarch64: which interrupt controller the machine has - 2 (default: GICv2 with a
#             GICv2m MSI frame), 3 (GICv3, ITS off: the timer/IPI core profile) or 3its (GICv3
#             with the ITS enabled). A NAMED PROFILE RATHER THAN A QEMU_EXTRA RECIPE, because
#             which controller a boot exercised is the whole claim a discovery result makes.
#   EL2=1     aarch64: start the guest at EL2 (`virtualization=on`), which is where the UEFI
#             specification puts AArch64 firmware on most server-class parts - and which the
#             loader's EL2 branch had never once executed under, because QEMU's `virt` starts at
#             EL1 by default. Only meaningful with UEFI=1: the branch is in the loader.
#   INIT_PKG= boot-module archive for a direct (non-UEFI) aarch64/riscv64 boot
#             (default .build/boot/init-<arch>.pkg)
#   OVMF_*, AAVMF_*, BIOS=, UBOOT=, LOADER_EFI=, DTB_ADDR=, MODULES_ADDR= arch-specific firmware

set -euo pipefail

qemu_parse_displays() {
	local runner="$1"
	want_vnc=0
	want_spice=0
	local display
	for display in ${DISPLAYS:-}; do
		case "$display" in
		vnc) want_vnc=1 ;;
		spice) want_spice=1 ;;
		none | "") ;;
		*)
			echo "$runner: unknown display '$display' (expected vnc and/or spice)" >&2
			return 1
			;;
		esac
	done

	DISPLAY_ARGS=()
	if [[ "$want_vnc" == "1" ]]; then
		# EVERY INTERFACE, DELIBERATELY - the same decision as SPICE below, for the same reason: a
		# console bound to loopback is reachable only from the host, which is the one place the
		# person running this usually is not. `:0` is the DISPLAY number, so this is port 5900.
		#
		# AND WITH NOTHING GUARDING IT. No password is set here and VNC is plaintext, so anyone who
		# can reach the port has this guest's screen and keyboard. `VNC_ADDR=127.0.0.1:0` puts it
		# back on loopback, which with an SSH tunnel is the arrangement that needs no keys.
		DISPLAY_ARGS+=(-vnc "${VNC_ADDR:-0.0.0.0:0}")
		echo "qemu-run: VNC console on ${VNC_ADDR:-0.0.0.0:0} (port 5900 + display) - NO PASSWORD, NO TLS: anyone who can reach that port has this guest's console" >&2
	else
		DISPLAY_ARGS+=(-display none)
	fi
	if [[ "$want_spice" == "1" ]]; then
		# EVERY INTERFACE, DELIBERATELY, AND WITH NOTHING GUARDING IT.
		#
		# A SPICE console bound to loopback is unreachable from anywhere but the host itself, which
		# is the one place a developer running this rarely is: the guest runs on a machine somewhere
		# and the person is not sitting at it. So the default binds `0.0.0.0` and the runner SAYS SO
		# on every start, rather than being quietly useless.
		#
		# WHAT THAT MEANS RIGHT NOW: `disable-ticketing=on` is no password, and this is plain TCP -
		# so anyone who can reach the port has the guest's console, keyboard and pointer. That is
		# acceptable only on a network where that is already true of the host. `SPICE_ADDR=127.0.0.1`
		# puts it back on loopback, and a password and TLS are the two things that would make the
		# open bind safe rather than merely convenient.
		DISPLAY_ARGS+=(-spice "port=${SPICE_PORT:-5930},addr=${SPICE_ADDR:-0.0.0.0},disable-ticketing=on")
		echo "qemu-run: SPICE console on ${SPICE_ADDR:-0.0.0.0}:${SPICE_PORT:-5930} - NO PASSWORD, NO TLS: anyone who can reach that port has this guest's console" >&2
	fi
}

# THE WATCHDOG'S ACTION ON EVERY BOOT WITH A QMP SOCKET: `pause`, so an expiry stops the guest in the run state
# `watchdog` - which `query-status` names at any time after, with no listener standing - rather than resetting it
# silently. `WATCHDOG_ACTION=reset` is the watchdog gate's reset case. TEST-MODE BOOTS KEEP QEMU'S DEFAULT `reset`:
# they have no QMP socket, and under `-no-reboot` a reset is QEMU's exit, which the kernel test runner reports at
# once as a `GUEST RESET`.
qemu_append_watchdog_action() {
	local -n args_ref="$1"
	local action="${WATCHDOG_ACTION:-pause}"
	case "$action" in
	pause | reset | poweroff | shutdown | none | inject-nmi) ;;
	*)
		echo "qemu-run: WATCHDOG_ACTION must be one of pause, reset, poweroff, shutdown, none or inject-nmi, not '$action'" >&2
		exit 2
		;;
	esac
	args_ref+=(-action "watchdog=$action")
}

# The nameref is deliberately not called `arr`: this is called from helpers whose own array
# nameref is, and bash refuses a nameref that points at itself - it warns and appends nothing,
# which left the sound card on the command line with the audio backend it names missing, and
# QEMU refuses to start on that. An interactive aarch64 or riscv64 boot could not come up.
qemu_append_audio() {
	local -n audio_args="$1"
	local output_voices="${AUDIO_OUT_VOICES-}" voice_option=""
	if [[ ${AUDIO_OUT_VOICES+x} == x ]]; then
		# QEMU stores its HW-voice budget in a signed int. Validate before arithmetic
		# and before appending arguments, including an explicitly empty override.
		if [[ ! "$output_voices" =~ ^[1-9][0-9]*$ || ${#output_voices} -gt 10 ]] || ((10#$output_voices > 2147483647)); then
			echo "qemu-run: AUDIO_OUT_VOICES must be a decimal integer from 1 to 2147483647" >&2
			exit 2
		fi
		if [[ -n "${AUDIO_WAV:-}" || "$want_spice" == "1" ]]; then
			echo "qemu-run: AUDIO_OUT_VOICES is supported only by the none backend, not WAV or SPICE" >&2
			exit 2
		fi
		voice_option=",out.voices=$output_voices"
	fi
	if [[ -n "${AUDIO_WAV:-}" ]]; then
		audio_args+=(-audiodev "wav,id=snd0,path=$AUDIO_WAV")
	elif [[ "$want_spice" == "1" ]]; then
		audio_args+=(-audiodev "spice,id=snd0")
	else
		audio_args+=(-audiodev "none,id=snd0$voice_option")
	fi
}

qemu_append_debug_args() {
	local -n arr=$1
	if [[ "${DEBUG:-0}" == "1" ]]; then
		arr+=(-s -S)
		echo "[qemu-run] waiting for GDB on :1234 (run './run.sh --gdb' in another panel)"
	fi
}

# Recreate the system disk when the factory package is newer. Merely overlaying LBA 0
# is insufficient: an older LiberFS backup GPT header at the disk end would remount the
# stale filesystem and stale userspace binaries.
# Lay the system volume onto the disk QEMU attaches.
#
# This used to copy `volume.pkg` - a factory ARCHIVE - to LBA 0, and the storage service formatted
# a filesystem 32 MiB further in and seeded it from that archive on every boot. The volume is now
# built as a real LiberFS image, so the disk carries the volume itself: the same bytes the
# loader reads and the storage service mounts, in one place rather than two.
#
# The image is copied rather than attached directly because a guest writes to its system volume,
# and a test run must not edit the build output it was given.
qemu_prepare_system_disk() {
	local volume_image="$1"
	local disk="$2"
	[[ -f "$volume_image" ]] || return 1

	# Larger than the image so the volume has room to grow; the storage service reports a volume
	# that spans less than its container rather than silently resizing it.
	local size=$((128 * 1024 * 1024))
	# KEYED ON THE VOLUME'S CONTENT, not on its modification time.
	#
	# The test was `existence, exact size, and source -nt destination`. An mtime is not a content
	# identity: a restored file, a checkout, a copy that preserved timestamps, or any build that
	# writes an older stamp leaves the disk untouched with different bytes behind it. And the copy
	# went straight into the canonical path, so an interrupted `dd` left a half-written system disk
	# that the size check then accepted forever.
	local key
	key="$(sha256sum "$volume_image" | awk '{print $1}')"
	local generations="${disk%.img}."
	disk="${generations}$key.img"
	media_sweep "$generations" .img "$disk" || return 1
	if [[ -f "$disk" && "$(stat -c%s "$disk")" -eq "$size" && -f "$disk.key" && "$(<"$disk.key")" == "$key" ]]; then
		printf '%s\n' "$disk"
		return 0
	fi
	local candidate="$disk.$$.candidate"
	rm -f "$candidate"
	truncate -s "$size" "$candidate"
	dd if="$volume_image" of="$candidate" bs=1M conv=notrunc status=none || {
		rm -f "$candidate"
		echo "qemu-run: the system disk could not be written from $volume_image" >&2
		return 1
	}
	sync "$candidate" 2>/dev/null || true
	# The content key is in the path: a different generation cannot replace the template
	# between preparation and this run taking its writable copy.
	mv "$candidate" "$disk"
	printf '%s\n' "$key" >"$disk.key.tmp.$$"
	mv "$disk.key.tmp.$$" "$disk.key"
	printf '%s\n' "$disk"
	return 0
}

# THE DISK A GUEST IS GIVEN IS THIS RUN'S ALONE, AND IT COMES FROM A TEMPLATE.
#
# `qemu_prepare_system_disk` above builds the TEMPLATE - keyed on the volume's content, rebuilt when
# that changes, and never handed to a guest. Before this, that file WAS the guest's disk: two guests
# of one architecture in one mode wrote the same image, which is a result that is green and means
# nothing, and a third run inherited whatever the second had left in it. The content key hid it -
# the key describes the SOURCE, so a disk the previous guest had scribbled on still matched.
#
# Copied rather than shared even when nothing appears to write: a fixture that is only read is a
# claim about every test in the suite, and this is not the place to make it.
#
# `$$` is the run identity here as everywhere in this script, and `scratch_sweep` is the cleanup:
# the script `exec`s QEMU, so no exit trap can run, and a copy owned by a pid that is gone is a copy
# nothing will come back for.
qemu_run_disk() {
	local template="$1"
	local run_disk="${template%.img}.$$.img"
	scratch_sweep "${template%.img}" .img
	cp --reflink=auto "$template" "$run_disk" || return 1
	printf '%s\n' "$run_disk"
}

# THE SYSTEM DISK A RUN ATTACHES, which is the private copy above unless a caller names one that
# outlives the run.
#
# A DISK THAT OUTLIVES ONE RUN is what a cold reboot has to prove anything about: state written in
# one boot being there in the next. Every run otherwise gets a private copy and loses what the guest
# wrote, which is right for a test and wrong for that one question. A gate that asks it names a path
# in its own work directory, so two of ITS boots share one disk and nothing else does. Created the
# first time; used as it is after that. THE SYSTEM DISK ONLY - the USB medium keeps its private copy,
# because two disks resolving to one file is a corruption, not a reboot.
#
# CREATED FROM THE VOLUME THE MEDIUM IS PAIRED WITH, when the caller names one (`paired`): the loader
# runs the system from that volume and from no other disk, so a persistent disk carrying anything
# else is classified and left alone while the system runs from the medium's own image in memory -
# and a reboot proves nothing about a volume the system never used.
qemu_run_system_disk() {
	local template="$1" paired="${2:-}"
	if [[ -n "${RUN_DISK:-}" ]]; then
		if [[ ! -f "$RUN_DISK" ]]; then
			cp --reflink=auto "${paired:-$template}" "$RUN_DISK" || return 1
		fi
		printf '%s\n' "$RUN_DISK"
		return 0
	fi
	qemu_run_disk "$template"
}

# THE FIXTURE MEDIA, AND WHY THEY ARE KEYED RATHER THAN MERELY PRESENT.
#
# These four images used to be generated only when the output path did not exist. Nothing else was
# consulted: not the files copied into them, not the recipe, not the tool that formatted them. So a
# change to `volume/hello.txt`, to `motd.txt`, to the mkfs options or to this script never
# invalidated anything - the images in this tree were dated three weeks before the script that
# claims to produce them, and every run reused them solely because they were there.
#
# Worse than stale: `xorriso` failure was swallowed with `|| true`, and mount, copy and umount
# failures likewise, AFTER the output file had already been created. A formatted but empty image, or
# a half-written one, was left at the canonical path where the existence check would protect it
# forever - so a filesystem test could exercise an empty filesystem and report it as the guest's
# behaviour, and a fixture-setup failure was indistinguishable from a guest regression.
#
# The rule now: build into a candidate, VERIFY the bytes contain what they were supposed to, then
# rename into place and record the key. A failure leaves the previous valid image or no image, never
# a partial canonical one.
FIXTURE_SOURCES=(hello.txt motd.txt)

# What a fixture medium is keyed on: the recipe, the tool that formats it, and every byte of the
# source directory.
media_key() {
	local kind="$1" voldir="$2"
	shift 2
	{
		printf 'format=liber-qemu-fixture-v1\n'
		printf 'kind=%s\n' "$kind"
		printf 'recipe=%s\n' "$(sha256sum "$QEMU_BOOT_DIR/qemu-run.sh" | awk '{print $1}')"
		local tool version
		for tool in "$@"; do
			# Captured whole, THEN first-lined. `$tool --version | head -n 1` inside a command
			# substitution is the shape `check-source-hygiene.sh` refuses: `head` closes the pipe
			# and `pipefail` turns a successful read into a failed pipeline.
			version="$("$tool" --version 2>&1 || echo unknown)"
			printf 'tool=%s path=%s version=%s\n' "$tool" "$(command -v "$tool" 2>/dev/null || echo absent)" "${version%%$'\n'*}"
		done
		find "$voldir" -type f -print0 | LC_ALL=C sort -z | xargs -0 -r sha256sum
	} | sha256sum | awk '{print $1}'
}

media_current() {
	local path="$1" key="$2"
	[[ -f "$path" && -f "$path.key" && "$(<"$path.key")" == "$key" ]]
}

# Retain the selected generation for this runner, then sweep old, unused generations.
# Selection precedes opening the template or starting QEMU, so an open-file check alone misses
# active readers. The PID lease lasts through exec into QEMU. Acquisition and deletion share a
# lock so a sweep cannot pass its last reader check just before a runner acquires the generation.
# NO AGE IS ASKED FOR: the lease and the open-file check are what say a generation is in use, and a
# generation no live run leases or holds open is gone at the next preparation - it used to be kept for
# twelve hours more, one per volume build, so `.build/boot` held every key of the day.
media_sweep() {
	local prefix="$1" ext="$2" keep="$3"
	(
		flock -x 9 || exit 1
		if [[ -n "$keep" ]]; then
			: >"$keep.lease.$$" || exit 1
		fi
		local stale key lease owner retained
		for stale in "$prefix"*"$ext"; do
			[[ -f "$stale" ]] || continue
			key="${stale#"$prefix"}"
			key="${key%"$ext"}"
			# PID-suffixed private copies belong to scratch_sweep, even before QEMU opens them.
			[[ "$key" =~ ^[0-9a-f]{64}$ ]] || continue
			retained=0
			for lease in "$stale".lease.*; do
				[[ -f "$lease" ]] || continue
				owner="${lease##*.}"
				if [[ ! "$owner" =~ ^[0-9]+$ ]] || kill -0 "$owner" 2>/dev/null; then
					retained=1
				else
					rm -f "$lease"
				fi
			done
			((retained == 0)) || continue
			if ! command -v fuser >/dev/null || fuser -s "$stale" 2>/dev/null; then
				continue
			fi
			rm -f "$stale" "$stale.key"
		done
	) 9>"${prefix}lock"
}

# Publish a verified candidate: rename first, then record the key. In that order, because a key
# written before the rename would describe an image that is not there yet.
media_publish() {
	local candidate="$1" final="$2" key="$3"
	mv "$candidate" "$final"
	printf '%s\n' "$key" >"$final.key.tmp.$$"
	mv "$final.key.tmp.$$" "$final.key"
}

# Does this image actually CONTAIN the fixture files? Verification is per format, because "the
# bytes are in there somewhere" is only readable for the format that stores names as plain ASCII.
#
# What every one of these has to distinguish is "formatted and populated" from "formatted and
# empty" - the second is exactly the state that used to be written to the canonical path and then
# protected by the existence check forever.

# ISO9660 keeps its directory records in ASCII, so the names are in the image as written.
media_iso_holds_fixtures() {
	local image="$1" name
	for name in "${FIXTURE_SOURCES[@]}"; do
		grep -qa "$name" "$image" || return 1
	done
	return 0
}

# A FAT built with mtools is read back with mtools.
media_fat_holds_fixtures() {
	local image="$1" listing name
	listing="$(mdir -i "$image" :: 2>/dev/null)" || return 1
	for name in "${FIXTURE_SOURCES[@]}"; do
		# mtools prints the 8.3 and long names in one listing; the stem is what both share.
		grep -qi "${name%%.*}" <<<"$listing" || return 1
	done
	return 0
}

# Mount, copy, VERIFY WHILE MOUNTED, unmount.
#
# The mounted filesystem is the only reader either exFAT or UDF has here, so the check belongs
# inside the mount rather than after it: names on both are UTF-16 and a raw byte search finds
# nothing even when the copy worked. Each file has to be present and be the size of its source,
# which is what separates a copy that happened from one that was suppressed with `|| true`.
#
# And the UNMOUNT IS CHECKED. It used to be suppressed, which leaves a host loop mount live on an
# image QEMU is about to attach writable from the other side - both halves then writing one
# filesystem, which is the corruption this file is otherwise careful to avoid.
media_populate_mounted() {
	local image="$1" mountpoint="$2" options="$3" voldir="$4"
	mkdir -p "$mountpoint"
	mount -o "$options" "$image" "$mountpoint" 2>/dev/null || {
		rmdir "$mountpoint" 2>/dev/null || true
		return 1
	}
	# THE FIXTURE FILES, named. `cp "$voldir"/*` swept in `audio/`, `bin/` and `wallpapers/` too,
	# and `cp` without `-r` refuses a directory - so the copy reported failure on every run for
	# reasons that had nothing to do with the fixtures, which is part of why its status was being
	# thrown away.
	local status=0 name
	for name in "${FIXTURE_SOURCES[@]}"; do
		cp "$voldir/$name" "$mountpoint/$name" 2>/dev/null || status=1
	done
	for name in "${FIXTURE_SOURCES[@]}"; do
		if [[ ! -f "$mountpoint/$name" ]] || [[ "$(stat -c%s "$mountpoint/$name")" -ne "$(stat -c%s "$voldir/$name")" ]]; then
			status=1
		fi
	done
	sync
	if ! umount "$mountpoint" 2>/dev/null; then
		echo "qemu-run: could not unmount $mountpoint - the host still holds $image and QEMU must not attach it" >&2
		return 2
	fi
	rmdir "$mountpoint" 2>/dev/null || true
	return "$status"
}

# Build the reusable exFAT/FAT, ISO9660 and UDF images. The caller owns QEMU attachment
# order and transport flags because those are part of each architecture's device model.
qemu_prepare_media_images() {
	local suffix="$1"
	# Per RUN, not per target: the mount point is created and removed while an image is populated,
	# and two runs sharing the name means one removes the directory the other is mounted on.
	local mount_suffix="$2.$$"
	local udf_mount_options="${3:-loop}"
	local allow_fallbacks="${4:-0}"
	local voldir="$QEMU_BOOT_DIR/../volume"
	if [[ "${TEST:-0}" == "1" ]] && ! command -v mkfs.udf >/dev/null; then
		echo "qemu-run: mkfs.udf is required for the test UDF fixture (install udftools)" >&2
		exit 1
	fi

	# CONTENT-ADDRESSED FINAL NAMES. The key was already content-derived and was written BESIDE a
	# fixed name, so two runs whose fixtures differ - a different volume directory, a different
	# generation of the same one - wrote and read one path: the second published over the first while
	# the first's guest was reading it. The key is in the NAME now, so two generations coexist and a
	# run reads only its own; the `.key` sidecar stays, because it is what says the file was
	# completely written rather than merely named.
	local fat_key candidate
	fat_key="$(media_key fat "$voldir" mkfs.exfat mformat mcopy)"
	FAT_DISK="$QEMU_BUILD_DIR/fat-media${suffix}.$fat_key.img"
	media_sweep "$QEMU_BUILD_DIR/fat-media${suffix}." .img "$FAT_DISK" || return 1
	if ! media_current "$FAT_DISK" "$fat_key"; then
		candidate="$FAT_DISK.$$.candidate"
		rm -f "$candidate"
		if command -v mkfs.exfat >/dev/null; then
			truncate -s 16M "$candidate"
			if mkfs.exfat "$candidate" >/dev/null 2>&1 && media_populate_mounted "$candidate" "$QEMU_BUILD_DIR/media-mnt${mount_suffix}" loop "$voldir"; then
				media_publish "$candidate" "$FAT_DISK" "$fat_key"
			else
				rm -f "$candidate"
			fi
		fi
		if [[ "$allow_fallbacks" == "1" ]] && ! media_current "$FAT_DISK" "$fat_key" && command -v mformat >/dev/null && command -v mcopy >/dev/null; then
			rm -f "$candidate"
			truncate -s 16M "$candidate"
			if mformat -i "$candidate" -F :: && mcopy -i "$candidate" "$voldir/hello.txt" ::hello.txt && mcopy -i "$candidate" "$voldir/motd.txt" ::motd.txt && media_fat_holds_fixtures "$candidate"; then
				media_publish "$candidate" "$FAT_DISK" "$fat_key"
			else
				rm -f "$candidate"
			fi
		fi
	fi

	local iso_key
	iso_key="$(media_key iso "$voldir" xorriso genisoimage)"
	ISO_DISK="$QEMU_BUILD_DIR/iso-media${suffix}.$iso_key.iso"
	media_sweep "$QEMU_BUILD_DIR/iso-media${suffix}." .iso "$ISO_DISK" || return 1
	if ! media_current "$ISO_DISK" "$iso_key"; then
		candidate="$ISO_DISK.$$.candidate"
		rm -f "$candidate"
		local made=0
		if command -v xorriso >/dev/null; then
			xorriso -as mkisofs -quiet -J -R -o "$candidate" "$voldir" 2>/dev/null && made=1
		elif [[ "$allow_fallbacks" == "1" ]] && command -v genisoimage >/dev/null; then
			genisoimage -quiet -J -R -o "$candidate" "$voldir" 2>/dev/null && made=1
		fi
		if ((made == 1)) && media_iso_holds_fixtures "$candidate"; then
			media_publish "$candidate" "$ISO_DISK" "$iso_key"
		else
			rm -f "$candidate"
		fi
	fi

	local udf_key
	udf_key="$(media_key udf "$voldir" mkfs.udf)"
	UDF_DISK="$QEMU_BUILD_DIR/udf-media${suffix}.$udf_key.udf"
	media_sweep "$QEMU_BUILD_DIR/udf-media${suffix}." .udf "$UDF_DISK" || return 1
	if ! media_current "$UDF_DISK" "$udf_key" && command -v mkfs.udf >/dev/null; then
		candidate="$UDF_DISK.$$.candidate"
		rm -f "$candidate"
		dd if=/dev/zero of="$candidate" bs=1M count=8 status=none
		if mkfs.udf --media-type=hd --blocksize=2048 "$candidate" >/dev/null 2>&1 && media_populate_mounted "$candidate" "$QEMU_BUILD_DIR/udf-mnt${mount_suffix}" "$udf_mount_options" "$voldir"; then
			media_publish "$candidate" "$UDF_DISK" "$udf_key"
		else
			rm -f "$candidate"
			# SAID OUT LOUD, because this one failed silently for a long time.
			#
			# The cause was this file's own mount options: the x86_64 caller passed `loop,ro=0`,
			# and util-linux reads that as the `ro` flag and DISCARDS the `=0`, so the image was
			# mounted read-only and every copy failed with `cp: Read-only file system`. It is
			# `loop` now. Nothing is published on failure, so whatever was there stays.
			echo "qemu-run: the UDF fixture could not be populated (mount or copy failed); ${UDF_DISK##*/} is unchanged and holds no fixture files" >&2
		fi
	fi
}

qemu_prepare_usb_image() {
	local suffix="$1"
	local voldir="$QEMU_BOOT_DIR/../volume"
	local key candidate
	key="$(media_key usb "$voldir" mformat mcopy)"
	USB_DISK="$QEMU_BUILD_DIR/usb-media${suffix}.$key.img"
	media_sweep "$QEMU_BUILD_DIR/usb-media${suffix}." .img "$USB_DISK" || return 1
	media_current "$USB_DISK" "$key" && return
	command -v mformat >/dev/null && command -v mcopy >/dev/null || {
		# A 16 MB file of zeros used to be left here when mtools was absent, and a zeroed image is
		# not a FAT filesystem - the guest reports it as unreadable media, which is a true statement
		# about a fixture that was never built.
		echo "qemu-run: mtools (mformat/mcopy) is required for the USB fixture; none was created" >&2
		return
	}
	candidate="$USB_DISK.$$.candidate"
	rm -f "$candidate"
	truncate -s 16M "$candidate"
	if mformat -i "$candidate" -F :: && mcopy -i "$candidate" "$voldir/hello.txt" ::hello.txt && mcopy -i "$candidate" "$voldir/motd.txt" ::motd.txt && media_fat_holds_fixtures "$candidate"; then
		media_publish "$candidate" "$USB_DISK" "$key"
	else
		rm -f "$candidate"
		echo "qemu-run: the USB fixture could not be built; the previous one (if any) is unchanged" >&2
	fi
}

# The per-device virtio options this machine's endpoints carry.
#
# `iommu_platform=on` is how a device tells the guest "the addresses you hand me are not physical
# ones" - `VIRTIO_F_ACCESS_PLATFORM`. It belongs on every endpoint behind a translating controller
# and on none in front of one: a device without it programs raw physical addresses, and under an
# IOMMU that has left bypass those are somebody else's memory. A driver that does not acknowledge
# the bit gets `FEATURES_OK` refused, which is the loud half; the quiet half is a device that was
# never told, and there is no message for that at all.
#
# One place, so an endpoint cannot be added to this profile without it.
qemu_virtio_opts() {
	local base="${1:-}"
	if [[ "${IOMMU:-0}" == "1" ]]; then
		[[ -n "$base" ]] && base="$base,"
		base="${base}iommu_platform=on"
	fi
	printf '%s' "$base"
}

qemu_attach_virtio_blk() {
	local -n arr=$1
	local file="$2"
	local drive_id="$3"
	local legacy="${4:-}"
	# READ-ONLY WHERE THE CALLER SAYS SO, AND THE FIXTURE MEDIA SAY SO.
	#
	# The FAT, ISO9660 and UDF fixtures were attached writable to every guest that took them, which
	# is what made sharing them unsafe rather than merely untidy: two guests of one architecture had
	# one writable image between them. The system already treats them as read-only volumes - the boot
	# hand-off routes the second, third and fourth disks up as the read-only media - so this makes
	# the attachment agree with what the machine above it already believes, and a test that writes to
	# one now fails loudly instead of leaving the next run a different fixture.
	local readonly_flag="${5:-}"
	if [[ "$readonly_flag" == "readonly" ]]; then
		arr+=(-drive "file=$file,if=none,id=$drive_id,format=raw,readonly=on")
	else
		arr+=(-drive "file=$file,if=none,id=$drive_id,format=raw")
	fi
	if [[ -n "$legacy" ]]; then
		arr+=(-device "virtio-blk-pci,drive=$drive_id,$legacy")
	else
		arr+=(-device "virtio-blk-pci,drive=$drive_id")
	fi
}

# THE SYSTEM DISK ON THE CONTROLLER THE RUN NAMES (`SYSTEM_DISK`). `virtio` is the ordinary attachment; the others
# put the same disk behind an NVMe controller, an AHCI controller or a virtio-scsi one of its own. Two of those can
# hold the system volume - their drivers bind before it is mounted - and the third cannot, which is the boot that has
# to refuse by name rather than run from something else.
qemu_attach_system_disk() {
	local -n system_args=$1
	local file="$2" legacy="${3:-}"
	local place="${SYSTEM_DISK_ADDR:+bus=pcie.0,addr=$SYSTEM_DISK_ADDR}"
	case "${SYSTEM_DISK:-virtio}" in
	virtio) qemu_attach_virtio_blk system_args "$file" vblk "$legacy${place:+${legacy:+,}$place}" ;;
	nvme) system_args+=(-drive "file=$file,if=none,id=vblk,format=raw" -device "nvme,drive=vblk,serial=libersystem-system${place:+,$place}") ;;
	ahci) system_args+=(-drive "file=$file,if=none,id=vblk,format=raw" -device "ahci,id=systemsata${place:+,$place}" -device "ide-hd,drive=vblk,bus=systemsata.0") ;;
	virtio-scsi) system_args+=(-drive "file=$file,if=none,id=vblk,format=raw" -device "virtio-scsi-pci,id=systemscsi${legacy:+,$legacy}${place:+,$place}" -device "scsi-hd,drive=vblk,bus=systemscsi.0") ;;
	*)
		echo "qemu-run: SYSTEM_DISK=${SYSTEM_DISK} is none of virtio, nvme, ahci, virtio-scsi" >&2
		return 1
		;;
	esac
}

qemu_attach_virtio_net() {
	local -n arr=$1
	local net_id="$2"
	local hostfwd="${3:-}"
	local legacy="${4:-}"
	# NO NIC AT ALL, when a test needs a machine without one. `NET_NONE=1` attaches nothing: a boot with
	# no network provider, which is a state NetworkService has to stand in - and the one the modem gate
	# installs its first raw-IP link into, with no Ethernet uplink to replace.
	if [[ "${NET_NONE:-}" == 1 ]]; then
		echo "qemu-run: no NIC is attached (NET_NONE=1)" >&2
		return 0
	fi
	local net_user="user,id=$net_id"
	[[ -n "$hostfwd" ]] && net_user="$net_user,$hostfwd"
	# A GUEST KEPT OFF THE OUTSIDE NETWORK, when a test needs a machine that reaches nothing beyond the host's user-mode
	# stack: `NET_RESTRICT=1` makes it `restrict=on` - DHCP and the forwarded port still work, and no packet the guest sends
	# leaves for the outside, DNS included. The sleep gate's TAD boot uses it, so TimeService's SNTP cannot replace the
	# wall clock the TAD's clock gives.
	if [[ "${NET_RESTRICT:-}" == 1 ]]; then
		net_user="$net_user,restrict=on"
		echo "qemu-run: user-mode networking is restricted - the guest reaches nothing outside (NET_RESTRICT=1)" >&2
	fi
	# A CONTROLLABLE PEER INSTEAD OF SLIRP, when one is asked for.
	#
	# User-mode networking is convenient and is not an oracle: it answers what it likes, it will not
	# emit the router advertisement a test wrote, and it cannot be made to send a malformed one. With
	# `NET_PEER_PORT` set, the NIC is attached to a socket netdev instead and QEMU connects to
	# `harness/ipv6-peer.py`, which emits exactly what its scenario names and writes down exactly what
	# came back. Nothing else about the machine changes, so a peer run and an ordinary run differ in
	# the far end of the wire and in nothing else.
	if [[ -n "${NET_PEER_PORT:-}" ]]; then
		net_user="socket,id=$net_id,connect=127.0.0.1:$NET_PEER_PORT"
		echo "qemu-run: the NIC is attached to the controllable peer on port $NET_PEER_PORT, not to user-mode networking" >&2
	fi
	arr+=(-netdev "$net_user")
	# THE LINK'S OWN MTU, when a test needs one the guest cannot choose.
	#
	# `NET_LINK_MTU` sets what the DEVICE reports, which is the number the driver hands the service
	# and the service sizes its frame buffers by. It exists for one case that has no other oracle: a
	# link whose effective MTU is below the 1280 bytes IPv6 requires must leave that family refused
	# while IPv4 keeps working, and nothing a router advertises can produce that - an RA option is
	# ignored on a normal link, which is a different branch proving a different thing.
	local mtu_option=""
	[[ -n "${NET_LINK_MTU:-}" ]] && mtu_option=",host_mtu=$NET_LINK_MTU"
	if [[ -n "$legacy" ]]; then
		arr+=(-device "virtio-net-pci,netdev=$net_id,$legacy$mtu_option")
	else
		arr+=(-device "virtio-net-pci,netdev=$net_id$mtu_option")
	fi
}

# THE NVMe CONTROLLER, AND WHY ITS MEDIUM IS BLANK.
#
# The other fixture media carry something the guest is meant to find: a volume archive, a filesystem,
# a package. This one carries nothing on purpose. What it is here to exercise is the CONTROLLER - the
# reset and enable handshake, the admin queue pair, identify, the I/O queue pair and the block
# provider the driver publishes - and a medium with content would make the first failure of any of
# those look like a content problem instead.
#
# ATTACHED LAST, after the media disks, because the comment above the media block says PCI discovery
# order is what the boot chain's volume and device inventory expects. A new function ahead of them
# would renumber what every one of those expects; behind them it is an addition rather than a
# reshuffle.
#
# Its own per-run copy like every other writable medium: the driver writes to it, and two runs of one
# architecture sharing a file is the isolation failure `qemu_run_disk` exists to prevent.
qemu_attach_nvme() {
	local -n arr=$1
	local disk="$QEMU_BUILD_DIR/nvme-scratch.$$.img"
	scratch_sweep "$QEMU_BUILD_DIR/nvme-scratch" .img
	rm -f "$disk"
	truncate -s 16M "$disk" || {
		echo "qemu-run: could not make this run's NVMe scratch medium at $disk" >&2
		return 1
	}
	# TWO CONTROLLERS, BECAUSE ONE CANNOT SHOW THAT BINDING IS PER FUNCTION. The roadmap's gate rule
	# asks for two instances wherever the standard permits them, and NVMe permits them: two functions
	# are two bindings, two driver processes and two block providers. With one controller, "the rule
	# matched the class triple" and "the rule matched THIS function" are the same observation.
	local second="$QEMU_BUILD_DIR/nvme-second.$$.img"
	scratch_sweep "$QEMU_BUILD_DIR/nvme-second" .img
	rm -f "$second"
	truncate -s 8M "$second" || {
		echo "qemu-run: could not make this run's second NVMe medium at $second" >&2
		return 1
	}
	# AND A SATA CONTROLLER IN AHCI MODE BESIDE THEM, on its own blank medium, for the same reasons
	# and attached in the same place. It is the second consumer of the plain-PCI resource profile and
	# the first whose register file is NOT in BAR 0 - AHCI's ABAR is BAR 5 - so its presence is what
	# makes "the resolver reads the BAR the family names" a thing the boot actually exercises.
	# THE SD MEDIUM IS SIZED TO A POWER OF TWO AND NOT TO TASTE. QEMU's `sd-card` refuses an image
	# whose size is not one, which is the card specification rather than an implementation quirk, and
	# a driver reading a CSD would have no way to express anything else.
	local scsi="$QEMU_BUILD_DIR/scsi-scratch.$$.img"
	scratch_sweep "$QEMU_BUILD_DIR/scsi-scratch" .img
	rm -f "$scsi"
	truncate -s 4M "$scsi" || {
		echo "qemu-run: could not make this run's SCSI medium at $scsi" >&2
		return 1
	}
	# The second SCSI unit's medium: two mebibytes, so its capacity is not the first one's.
	local scsi3="$QEMU_BUILD_DIR/scsi-third.$$.img"
	scratch_sweep "$QEMU_BUILD_DIR/scsi-third" .img
	rm -f "$scsi3"
	truncate -s 1M "$scsi3" || {
		echo "qemu-run: could not make this run's third SCSI medium at $scsi3" >&2
		return 1
	}
	local scsi2="$QEMU_BUILD_DIR/scsi-second.$$.img"
	scratch_sweep "$QEMU_BUILD_DIR/scsi-second" .img
	rm -f "$scsi2"
	truncate -s 2M "$scsi2" || {
		echo "qemu-run: could not make this run's second SCSI medium at $scsi2" >&2
		exit 1
	}
	local sd="$QEMU_BUILD_DIR/sd-scratch.$$.img"
	scratch_sweep "$QEMU_BUILD_DIR/sd-scratch" .img
	rm -f "$sd"
	truncate -s 64M "$sd" || {
		echo "qemu-run: could not make this run's SD medium at $sd" >&2
		return 1
	}
	local sata="$QEMU_BUILD_DIR/ahci-scratch.$$.img"
	scratch_sweep "$QEMU_BUILD_DIR/ahci-scratch" .img
	rm -f "$sata"
	truncate -s 8M "$sata" || {
		echo "qemu-run: could not make this run's AHCI scratch medium at $sata" >&2
		return 1
	}
	arr+=(
		-drive "file=$disk,if=none,id=nvmescratch,format=raw"
		-device "nvme,serial=libersystem-nvme,drive=nvmescratch"
		-drive "file=$second,if=none,id=nvmesecond,format=raw"
		-device "nvme,serial=libersystem-nvme-2,drive=nvmesecond"
		-device "ahci,id=sata"
		-drive "file=$sata,if=none,id=satascratch,format=raw"
		# NAMED SO THE MONITOR CAN ADDRESS IT, WHICH IS ALL THE NAME IS FOR TODAY. A port losing or
		# gaining its device is the one thing the AHCI item excludes, and the reason is now measured
		# rather than assumed: `device_del satadisk` on this QEMU answers "Bus 'sata.0' does not
		# support hotplugging". The name costs nothing and is what a later attempt would need first.
		-device "ide-hd,bus=sata.0,drive=satascratch,id=satadisk"
		-device "sdhci-pci,id=sdhost"
		-drive "file=$sd,if=none,id=sdcard,format=raw"
		-device "sd-card,drive=sdcard"
		-device "intel-hda,id=hdabus"
		# THE CODEC NEEDS AN AUDIO BACKEND NAMED, and `snd0` is the one this harness already builds
		# for virtio-sound - a wav file, a spice sink or none, depending on how the run was asked for.
		# Without it QEMU refuses the codec outright and the guest never starts.
		-device "hda-duplex,bus=hdabus.0,audiodev=snd0"
	)
	# A SECOND CODEC ON THE SAME LINK, AND ONLY WHERE AN ORACLE LOOKS AT IT.
	#
	# With one codec, "take the first that answers" and "walk the codecs until one has a route" are
	# the same code, so the HDA item's remaining open point could not be closed by reading the driver.
	# The oracle that needs it is an in-guest test, so the fixture belongs to the TEST profile.
	#
	# NOT ON THE INTERACTIVE PROFILE, AND THAT IS MEASURED RATHER THAN TIDINESS. This function is
	# shared with the profile `lab.sh` boots, and adding the codec there made
	# `check.sh --gate qemu-pcie-hotplug` fail with "the slot took a device once and not twice - it
	# was left powered down". Taking it back out made the gate pass again, so the extra function on
	# that machine is what moved it - which is the same lesson the hot-plug port taught when it was
	# appended last rather than inserted among the others.
	if [[ "${TEST:-0}" == "1" ]]; then
		arr+=(-device "hda-micro,bus=hdabus.0,audiodev=snd0")
	fi
	arr+=(
		# AND A SCSI HOST CONTROLLER WITH A TARGET BEHIND IT, which is the shape a machine with a real
		# HBA has: the driver speaks the SCSI command set to a target rather than a block device's own
		# tiny request format, and the same block contract comes out of both.
		# AND IT TAKES THE SAME VIRTIO OPTIONS AS EVERY OTHER VIRTIO DEVICE HERE, which it did not.
		# Without `iommu_platform=on` the device does not negotiate ACCESS_PLATFORM, so it masters the
		# bus with guest-physical addresses - and on the profile that puts a virtio-iommu in front of
		# it those are read as addresses to TRANSLATE, which map to nothing. The device then completes
		# no command at all: the driver polled its first one to the end of its budget, never answered
		# its bind, and the manager reported a driver that "never sent an opcode". The suite profile
		# runs without an IOMMU and never saw it.
		-device "virtio-scsi-pci,id=scsibus,${virtio_opts:-disable-legacy=on}"
		-drive "file=$scsi,if=none,id=scsidisk,format=raw"
		-device "scsi-hd,bus=scsibus.0,channel=0,scsi-id=0,lun=0,drive=scsidisk"
		# A SECOND UNIT BEHIND THE SAME TARGET, AND OF A DIFFERENT SIZE.
		#
		# One unit cannot tell a driver that enumerates units from one that takes the first thing that
		# answers - and it cannot tell one that publishes them apart from one that publishes them all
		# under the same name either. Two, with different capacities, make both questions answerable
		# from outside: a consumer that asks for `t0l1` and is handed `t0l0` reads the wrong size.
		-drive "file=$scsi2,if=none,id=scsidisk2,format=raw"
		-device "scsi-hd,bus=scsibus.0,channel=0,scsi-id=0,lun=1,drive=scsidisk2"
		# A UNIT BEHIND A SECOND TARGET, AND OF A THIRD SIZE.
		#
		# TWO LUNS ON ONE TARGET CANNOT TELL A DRIVER THAT WALKS TARGETS FROM ONE THAT STOPS AT THE
		# FIRST THAT ANSWERS: both find everything there is. The walk only becomes observable when
		# something is behind a target the driver has to ask for AFTER the first one has already
		# filled its answer - so this unit is on scsi-id 1, and its capacity differs from both of
		# the others because the size is how the oracle tells which medium it was handed.
		-drive "file=$scsi3,if=none,id=scsidisk3,format=raw"
		-device "scsi-hd,bus=scsibus.0,channel=0,scsi-id=1,lun=0,drive=scsidisk3"
	)
}

# THE HOST STREAM TRANSPORT, AND THE PROCESS ON THE OTHER END OF IT.
#
# vsock is the one device here whose peer is the HOST rather than a model inside QEMU, so an oracle
# that only brings the device up proves nothing: there has to be something listening. `vsock-echo.py`
# is it, and it is started beside QEMU and killed with it.
#
# THE PORT IS THE GUEST'S CONTEXT ID, which is not a cute trick but the only way two runs on one
# machine do not collide. A host vsock port is global to the host - one listener per port, whoever
# binds it first - while `/dev/vhost-vsock` already refuses a context id another guest holds. So the
# id is the unique thing, the port follows it, and the guest needs no configuration at all to know
# where to knock: it asks its own driver what context id the host gave it.
VSOCK_ECHO_PID=""
qemu_attach_vsock() {
	local -n arr=$1
	# Above the three reserved ids (0 hypervisor, 1 local, 2 host) and inside the u32 the wire
	# carries. `$$` is the run identity here as it is everywhere else in this script.
	VSOCK_CID=$((3 + ($$ % 60000)))
	if [[ ! -c /dev/vhost-vsock ]]; then
		echo "qemu-run: this host has no /dev/vhost-vsock, so no vsock device is attached" >&2
		VSOCK_CID=""
		return 0
	fi
	arr+=(-device "vhost-vsock-pci,id=vsock,guest-cid=$VSOCK_CID")
}

# THE PLAIN-PCI FAMILIES AND THE HOST STREAM TRANSPORT THE SUITE'S ORACLES NEED, on a machine that
# is not x86_64.
#
# A DRIVER ITEM CLOSES ON A RUN ON THREE TARGETS, and that sentence is empty if two of the three
# machines do not carry the device. NVMe, AHCI, SDHCI, HDA, virtio-scsi and virtio-vsock were wired
# into the x86_64 machine when each driver was written and into neither of the others, so their
# oracles could only ever fail there - which is exactly what the first three-target run said: "the
# device table should hold at least one AHCI controller". Every one of them is a PCI function and
# both other machines have a PCI bus.
#
# AFTER THE BOOT MEDIUM, AND THAT IS NOT TIDINESS. The riscv64 ESP is attached as an NVMe device on
# purpose, because U-Boot's default boot order tries `nvme 0` first - so two scratch NVMe controllers
# added AHEAD of it make `nvme 0` a blank disk with no partition table, and the machine falls through
# to a TFTP boot that was never going to work. The order of these arguments is the order the firmware
# enumerates.
#
# AND IT PASSES THE ARRAY'S NAME THROUGH RATHER THAN TAKING A NAMEREF OF ITS OWN. Both helpers below
# declare `local -n arr=$1`, so a wrapper that also named its nameref `arr` and passed `arr` on makes
# bash refuse the second binding as a CIRCULAR NAME REFERENCE - and it refuses it with a warning on
# stderr and an empty array, not an error. Every device this function meant to attach went nowhere,
# the machine came up without them, and the only trace was three warning lines in a run log nobody
# reads when the suite is green. It was not green: `the device table should hold at least one AHCI
# controller` was the same message as the harness not attaching it at all.
qemu_attach_suite_devices() {
	local into="$1"
	local reduced="${2:-0}"
	[[ "${TEST:-0}" == "1" && "$reduced" != "1" ]] || return 0
	# ONLY FOR THE RUNS WHOSE TESTS NEED THEM, and that is a measurement rather than a preference.
	#
	# Every oracle these devices exist for is tagged `slow`, and the default suite does not run slow
	# tests. On x86_64 attaching them always costs nothing. On the two emulated targets it costs the
	# BOOT: a machine with twelve devices binding at once puts `virtio-gpu` - the heaviest bring-up
	# here, four megabytes of framebuffer - past the two-second READY deadline on every one of its
	# three attempts, so DisplayService starts without a provider and the five services behind it
	# never start at all. Measured on aarch64: nineteen of twenty-four services, with `display: no
	# framebuffer available` naming the cause.
	#
	# THE FIRST ATTEMPT'S DEADLINE IS NOT THIS HARNESS'S TO WIDEN - it is P02M0162's bind window - and
	# it has not been: what changed on the other side is the patience of the RETRIES, which is the
	# manager's own policy and sits beside the backoff between them. The devices are attached for
	# every run whose tests assert on them, which is every run that is not narrowed to other tags.
	# AN EMPTY TAG LIST IS "ALL TAGS" AND NOT "NO TAGS", which is the shape of the default run and is
	# the case that made this condition wrong the first time: the full suite passes no tags at all and
	# runs every oracle, so a gate written as "only when `slow` is asked for" left it without the
	# devices its own tests assert on.
	#
	# AND `slow` ALONE WAS STILL THE WRONG QUESTION, found by the first three-target run of the driver
	# tags (2026-09-18). What this condition is a proxy for is "does this run assert on these
	# devices", and the proxy has to name the tags those tests actually carry: the NVMe write-and-read
	# and the vsock echo are `[Drivers, Pci, Slow]`, but `device_table_resources_the_nvme_controller`
	# is `[Drivers, Pci]` with no `Slow` - so `--tags drivers` SELECTED it and did not bring its
	# controller, and it failed with "0 found" on a machine that simply had none. It passes on x86_64
	# under the same tags because that profile attaches NVMe unconditionally, which is exactly the
	# kind of difference only a run on the other two ports shows.
	local wanted=",${TEST_TAGS:-},"
	[[ -z "${TEST_TAGS:-}" || "$wanted" == *,slow,* || "$wanted" == *,drivers,* || "$wanted" == *,pci,* ]] || return 0
	qemu_attach_nvme "$into"
	qemu_attach_vsock "$into"
	# AN EMPTY HOT-PLUG SLOT ON THE TEST PROFILE TOO, AND LAST OF ALL.
	#
	# The interactive profile has carried one for a while and the test profile did not, with the
	# reason recorded beside it: adding a function would renumber the bus addresses several oracles
	# print. THAT WAS TRUE OF A FUNCTION ADDED AMONG THEM AND IS NOT TRUE OF ONE ADDED AFTER THEM -
	# QEMU assigns an address to each device without one in the order the arguments appear, so a port
	# appended here takes the next free address and moves nothing. It was checked that way round
	# rather than assumed: the driver oracles print their addresses and they are unchanged.
	#
	# WHY IT IS WORTH HAVING HERE. The slot path is built and armed on all three ports and has only
	# ever had a slot to find on x86_64's interactive profile, so what the emulated ports showed was
	# that the code runs and reports honestly - not that a slot was ever seen. An empty port is a
	# machine SHAPE rather than a device: nothing binds to it, no oracle has to change, and the boot
	# line that says the slot was found is the evidence that the scan reaches it on that machine.
	local -n slot_into="$into"
	slot_into+=(-device "pcie-root-port,id=hotplug0,chassis=1,slot=1,bus=pcie.0")
	# AND AN `edu` FUNCTION AFTER IT, for the platform-row suite's level line - see the x86_64 test block, which
	# attaches the same function for the same suite, and for why its DMA reaches all of memory. Nothing binds
	# it, and last it moves nothing.
	slot_into+=(-device edu,dma_mask=0xffffffffffffffff)
	# AND AN `i6300esb` WATCHDOG, for the declared-register suite, as on x86_64: nothing arms it in a test boot, and
	# last, it moves nothing.
	slot_into+=(-device i6300esb)
}

# THE I2C AND GPIO CONTROLLERS, when a run asks for them with `I2C_FIXTURE`: QEMU's `vhost-user-i2c-pci` and
# `vhost-user-gpio-pci`, whose DEVICE SIDE is `vhost-i2c-gpio.py`. `test-kernel.sh` starts and reaps that
# process, the way it does swtpm, and its two sockets arrive here as `I2C_SOCKET` and `GPIO_SOCKET`.
#
# AT PINNED SLOTS, 0x15 and 0x16: below the 0x17..0x1e the development fixtures' `edu` functions hold, and
# above what QEMU numbers in argument order on these machines, so a run that asks renumbers nothing.
#
# THE GUEST'S RAM ON A SHARED memfd, ON THIS RUN ONLY. A vhost-user backend maps the guest's memory, so the
# memory has to be a file it can be handed; every other run keeps QEMU's private RAM.
#
# `iommu_platform=on` EXACTLY WHEN THE MACHINE HAS THE virtio-iommu, and never `disable-legacy`, which these
# modern-only devices do not have - so neither of a machine's own option strings is used for them. On the
# translated machine the backend serves the vhost-user IOTLB.
qemu_attach_i2c_fixture() {
	local -n fixture_into=$1
	local iommu="$2"
	local mem="$3"
	[[ -n "${I2C_FIXTURE:-}" ]] || return 0
	if [[ -z "${I2C_SOCKET:-}" || -z "${GPIO_SOCKET:-}" ]]; then
		echo "qemu-run: I2C_FIXTURE=$I2C_FIXTURE names no backend sockets - the run that asks starts vhost-i2c-gpio.py and passes I2C_SOCKET and GPIO_SOCKET" >&2
		exit 2
	fi
	local platform=""
	[[ "$iommu" == "1" ]] && platform=",iommu_platform=on"
	fixture_into+=(
		-object "memory-backend-memfd,id=liberfixture,size=$mem,share=on"
		-machine "memory-backend=liberfixture"
		-chardev "socket,id=i2cfixture,path=$I2C_SOCKET"
		-device "vhost-user-i2c-pci,chardev=i2cfixture,bus=pcie.0,addr=0x15$platform"
		-chardev "socket,id=gpiofixture,path=$GPIO_SOCKET"
		-device "vhost-user-gpio-pci,chardev=gpiofixture,bus=pcie.0,addr=0x16$platform"
	)
}

# THE HID-OVER-I2C DEVICES, DESCRIBED AS A LAPTOP'S FIRMWARE DESCRIBES THEM, when a run asks for the HID models
# (`I2C_FIXTURE=hid`) on x86_64: an SSDT - built here with the emitter, no `iasl` - whose two devices sit below the
# virtio-i2c function's node, each with `_CID` `PNP0C50`, its `I2cSerialBusV2` address, a `GpioInt` on the virtio-gpio
# function's node and a `_DSM` answering its descriptor register.
#
# AND THE PORT CONTROLLER (`I2C_FIXTURE=tcpc`) THE SAME WAY: a `PRP0001` device below the same node, `compatible`
# `tcpci` in its `_DSD`, and its connector as the hierarchical data node `connector`.
qemu_attach_hid_table() {
	local -n hid_into=$1
	local table
	case "${I2C_FIXTURE:-}" in
	hid)
		table="$QEMU_BUILD_DIR/i2c-hid-fixture.aml"
		python3 "$HERE/acpi-fixture.py" --hid-out "$table" || {
			echo "qemu-run: the HID-over-I2C SSDT could not be built" >&2
			exit 1
		}
		;;
	tcpc)
		table="$QEMU_BUILD_DIR/tcpc-fixture.aml"
		python3 "$HERE/acpi-fixture.py" --tcpc-out "$table" || {
			echo "qemu-run: the TCPCI SSDT could not be built" >&2
			exit 1
		}
		;;
	*) return 0 ;;
	esac
	hid_into+=(-acpitable "file=$table")
}

# THE SAME DEVICES IN A DEVICE TREE, on aarch64 and riscv64 through UEFI: the machine's tree dumped - without the two
# vhost-user devices, which add no node to it - given the virtio-i2c and virtio-gpio functions' nodes, their
# `virtio,device22` and `virtio,device29` children and the two `hid-over-i2c` nodes, and handed back with `-dtb`, the
# round trip the independent-producer fixture makes. One edited tree per run: refused beside that fixture.
i2c_hid_dtb_args() {
	local qemu="$1"
	shift
	[[ "${I2C_FIXTURE:-}" == "hid" || "${I2C_FIXTURE:-}" == "tcpc" || "${I2C_FIXTURE:-}" == "tree" ]] || return 0
	if [[ "${DMA_DTB_NODE:-0}" == "1" ]]; then
		echo "qemu-run: I2C_FIXTURE=$I2C_FIXTURE and DMA_DTB_NODE=1 each hand the guest an edited tree - one run asks for one" >&2
		exit 1
	fi
	local dumped edited
	local -a edit_args=(--i2c-slot 0x15 --gpio-slot 0x16)
	if [[ "$I2C_FIXTURE" == tree ]]; then
		edit_args=(--slot 0x16 --line 2)
	fi
	dumped="$(mktemp "$QEMU_BUILD_DIR/i2c-hid-XXXXXX.dtb")"
	edited="${dumped%.dtb}.hid.dtb"
	"$qemu" "$@" -machine "$MACHINE_FOR_DUMP,dumpdtb=$dumped" -display none >/dev/null 2>&1 || {
		echo "qemu-run: the machine's device tree could not be dumped for the HID-over-I2C fixture" >&2
		exit 1
	}
	python3 "$HERE/fdt_edit.py" "$I2C_FIXTURE-fixture" "$dumped" "$edited" "${edit_args[@]}" || {
		echo "qemu-run: the $I2C_FIXTURE fixture's nodes could not be added to the device tree" >&2
		exit 1
	}
	printf -- '-dtb\n%s\n' "$edited"
}

# THE IDLE STATES QEMU'S TREES DO NOT CARRY, when a run asks for them with `IDLE_FIXTURE=1` on aarch64 or riscv64: the
# machine's tree dumped, given `/cpus/idle-states` - two retention states the firmware runs and one that loses the core's
# context - and every cpu node's `cpu-idle-states` (`fdt_edit.py idle-fixture`), and handed back with `-dtb`. One edited
# tree per run, as above.
idle_dtb_args() {
	local qemu="$1" binding="$2"
	shift 2
	[[ "${IDLE_FIXTURE:-0}" == "1" ]] || return 0
	if [[ "${DMA_DTB_NODE:-0}" == "1" || "${I2C_FIXTURE:-}" == "hid" || "${I2C_FIXTURE:-}" == "tcpc" || "${I2C_FIXTURE:-}" == "tree" ]]; then
		echo "qemu-run: IDLE_FIXTURE=1 and another fixture each hand the guest an edited tree - one run asks for one" >&2
		exit 1
	fi
	local dumped edited
	dumped="$(mktemp "$QEMU_BUILD_DIR/idle-XXXXXX.dtb")"
	edited="${dumped%.dtb}.idle.dtb"
	"$qemu" "$@" -machine "$MACHINE_FOR_DUMP,dumpdtb=$dumped" -display none >/dev/null 2>&1 || {
		echo "qemu-run: the machine's device tree could not be dumped for the idle-state fixture" >&2
		exit 1
	}
	python3 "$HERE/fdt_edit.py" idle-fixture "$dumped" "$edited" --binding "$binding" || {
		echo "qemu-run: the idle states could not be added to the device tree" >&2
		exit 1
	}
	printf -- '-dtb\n%s\n' "$edited"
}

# OpenSBI consumes this fixture's configuration before handing the tree to U-Boot. No kernel feature flag or
# synthetic wake is added: the guest must probe and execute SBI SUSP, stop its other harts and arm its RTC.
system_suspend_dtb_args() {
	local -n suspend_into=$1
	local qemu="$2"
	shift 2
	[[ "${SYSTEM_SUSPEND_FIXTURE:-0}" == "1" ]] || return 0
	local dumped edited
	dumped="$(mktemp "$QEMU_BUILD_DIR/system-suspend-XXXXXX.dtb")"
	edited="${dumped%.dtb}.suspend.dtb"
	"$qemu" "$@" -machine "$MACHINE_FOR_DUMP,dumpdtb=$dumped" -display none >/dev/null 2>&1 || {
		echo "qemu-run: the machine's tree could not be dumped for the system-suspend fixture" >&2
		exit 1
	}
	python3 "$HERE/fdt_edit.py" system-suspend-fixture "$dumped" "$edited" || {
		echo "qemu-run: OpenSBI's system-suspend test configuration could not be added" >&2
		exit 1
	}
	suspend_into+=(-dtb "$edited")
}

# THE ACPI GATE'S FIXTURE, when a run asks for it with `ACPI_FIXTURE` (the SSDT) and `ACPI_FIXTURE_MEMORY` (the backing
# file): the table through `-acpitable`, and an `ivshmem-plain` function at the pinned slot 0x14 - below the I2C
# fixture's 0x15 and 0x16 - whose BAR2 is the file, shared, so the harness writes what the firmware's methods read.
qemu_attach_acpi_fixture() {
	local -n acpi_into=$1
	[[ -n "${ACPI_FIXTURE:-}" ]] || return 0
	if [[ ! -f "$ACPI_FIXTURE" || -z "${ACPI_FIXTURE_MEMORY:-}" || ! -f "$ACPI_FIXTURE_MEMORY" ]]; then
		echo "qemu-run: ACPI_FIXTURE=$ACPI_FIXTURE needs the SSDT and ACPI_FIXTURE_MEMORY naming its backing file - acpi-fixture.py writes both" >&2
		exit 2
	fi
	# AND NO 64-BIT MMIO APERTURE, so the firmware places the BAR below 4 GiB: q35's DSDT is revision 1, and a
	# namespace of 32-bit integers cannot name a region above it.
	acpi_into+=(
		-fw_cfg "name=opt/ovmf/X-PciMmio64Mb,string=0"
		-acpitable "file=$ACPI_FIXTURE"
		-object "memory-backend-file,id=acpifixture,size=1M,mem-path=$ACPI_FIXTURE_MEMORY,share=on"
		-device "ivshmem-plain,memdev=acpifixture,bus=pcie.0,addr=0x14"
	)
}

vsock_echo_start() {
	[[ -n "${VSOCK_CID:-}" ]] || return 0
	python3 "$HERE/vsock-echo.py" --port "$VSOCK_CID" >&2 &
	VSOCK_ECHO_PID=$!
	# The listener binds before it prints, and the guest cannot reach it before the kernel is up, so
	# there is nothing here to wait for beyond the process existing.
}

vsock_echo_stop() {
	[[ -n "$VSOCK_ECHO_PID" ]] || return 0
	kill "$VSOCK_ECHO_PID" 2>/dev/null || true
	wait "$VSOCK_ECHO_PID" 2>/dev/null || true
	VSOCK_ECHO_PID=""
}

# THE EARLIER USB HOST CONTROLLERS IN PLACE OF xHCI, when a run asks for them (`USB_LEGACY=1`) - the `usb-legacy` gate's
# machine, x86_64 only. No xHCI, so every USB device is on one of these and the USB volume's instance can only take a
# stick one of them publishes:
#
#   UHCI (`piix3-usb-uhci`)  a full-speed hub on port 1 with a keyboard (`lkbd`) on its first port
#   OHCI (`pci-ohci`)        a tablet (`ltab`) on port 1 and the run's USB stick (`lstick`) on port 2
#   EHCI (`ich9-usb-ehci1`)  a high-speed stick (`lstick2`, a second private copy) on port 1, a high-speed tablet
#                            (`ltab2`) on port 2, and a FULL-SPEED keyboard (`lkbd2`, `usb_version=1`) on port 3 -
#                            which the EHCI driver hands to its companion: `ich9-usb-uhci1..3` on the same slot,
#                            two ports each, so port 3 is the second companion's first.
#
# ALL OF THEM ON THE TWO IRQS THE FIRMWARE ROUTES EVERY PCI PIN TO, which is the shared-line case the kernel's level
# lines exist for. The second stick is this run's own copy, swept like the first.
qemu_attach_usb_legacy() {
	local -n legacy_into=$1
	local drive_id="$2"
	local second="${USB_DISK%.img}.legacy.$$.img"
	scratch_sweep "${USB_DISK%.img}.legacy" .img
	cp --reflink=auto "$USB_DISK" "$second" || {
		echo "qemu-run: could not make this run's second USB stick" >&2
		exit 1
	}
	legacy_into+=(
		-device "piix3-usb-uhci,id=luhci"
		-device "usb-hub,bus=luhci.0,port=1,id=lhub"
		-device "usb-kbd,bus=luhci.0,port=1.1,id=lkbd"
		-device "pci-ohci,id=lohci"
		-device "usb-tablet,bus=lohci.0,port=1,id=ltab"
		-device "ich9-usb-ehci1,id=lehci,addr=1d.7,multifunction=on"
		-device "ich9-usb-uhci1,masterbus=lehci.0,firstport=0,addr=1d.0,multifunction=on"
		-device "ich9-usb-uhci2,masterbus=lehci.0,firstport=2,addr=1d.1"
		-device "ich9-usb-uhci3,masterbus=lehci.0,firstport=4,addr=1d.2"
		-drive "file=$second,if=none,id=vusb2,format=raw"
		-device "usb-storage,bus=lehci.0,port=1,drive=vusb2,id=lstick2"
		-device "usb-tablet,bus=lehci.0,port=2,id=ltab2"
		-device "usb-kbd,bus=lehci.0,port=3,id=lkbd2,usb_version=1"
	)
	if [[ -n "$drive_id" ]]; then
		legacy_into+=(-device "usb-storage,bus=lohci.0,port=2,drive=$drive_id,id=lstick")
	fi
}

qemu_attach_xhci() {
	local -n arr=$1
	local usb_drive_id="${2:-}"
	local with_net="${3:-}"
	arr+=(
		-device "qemu-xhci,id=usb"
		-device "usb-hub,bus=usb.0,port=1"
		-device "usb-kbd,bus=usb.0,port=1.1"
		-device "usb-tablet,bus=usb.0,port=1.2"
	)
	if [[ -n "$usb_drive_id" ]]; then
		arr+=(-device "usb-storage,bus=usb.0,drive=$usb_drive_id,id=usbstick")
	fi
	# A DEVICE THIS HARNESS BUILT IN THE HOST'S OWN KERNEL, when a run asked for one.
	#
	# `USB_GADGET_ID` is `vendorid:productid` and is set by `test-kernel.sh`, which owns the gadget's
	# whole lifetime: this script EXECS QEMU, so a teardown here could never run. What arrives here
	# is therefore just an address, and an empty one means no run asked.
	#
	# ON THE HIGHEST PORT AND NOWHERE ELSE, which is what keeps every existing oracle unmoved. QEMU
	# assigns addresses in argument order, so a device inserted among the others renumbers the bus
	# the driver oracles print; appended last, it changes nothing for a run that did not ask for it -
	# and no gate sets `USB_GADGET`, so today that is every run.
	#
	# OR ON ROOT PORT 3, WHEN THE RUN SAYS SO (`USB_GADGET_PORT`). The hub above is a full-speed hub and this
	# driver does not read a hub's own port changes, so a device behind it that leaves is a device the guest
	# never sees leave - and the service-backed classes' oracles unplug theirs mid-job on purpose. Port 3 is
	# the root port nothing else here takes: the hub is on 1, the stick is given 2 and the UAS device 4.
	if [[ -n "${USB_GADGET_ID:-}" ]]; then
		arr+=(-device "usb-host,bus=usb.0,port=${USB_GADGET_PORT:-1.6},vendorid=0x${USB_GADGET_ID%%:*},productid=0x${USB_GADGET_ID##*:}")
	fi
	# QEMU'S OWN STILL IMAGE DEVICE, when a run asks for the PTP oracle: `usb-mtp` over a directory the run made,
	# read-only, on the same root port - see `test-kernel.sh`.
	if [[ -n "${USB_MTP_ROOT:-}" ]]; then
		arr+=(-device "usb-mtp,bus=usb.0,port=3,rootdir=$USB_MTP_ROOT,readonly=on,desc=LiberSystem harness camera")
	fi
	# A DEVICE PLAYED BY A PROCESS OVER `usb-redir`, when a run asks for one: the chardev connects to the socket
	# `test-kernel.sh` made the process listen on, and the device goes on the same root port.
	if [[ -n "${USB_REDIR_SOCKET:-}" ]]; then
		arr+=(-chardev "socket,id=usbredir0,path=$USB_REDIR_SOCKET" -device "usb-redir,chardev=usbredir0,bus=usb.0,port=3")
	fi
	# A CDC ETHERNET ADAPTER ON THE SAME HUB, for the suite only.
	#
	# `usb-net` is QEMU's CDC-ECM device: the two-interface shape the specification describes, with
	# the data interface's endpoints on alternate setting one and a MAC published as a string
	# descriptor. It is QEMU's only Ethernet-over-USB model, so the NCM half of that driver is proved
	# against a host gadget instead - `USB_GADGET=ncm`, the host kernel's own `usb_f_ncm` - and a run
	# that builds one leaves this adapter OFF the bus (`USB_QEMU_NET=off`): the driver binds one
	# adapter, and this one, on hub port 1.3, is enumerated before a gadget on 1.6.
	#
	# TEST MODE ONLY, AND THAT IS A GATE'S REQUIREMENT RATHER THAN A PREFERENCE. An interactive
	# machine with two NICs is a machine where which one NetworkService took is a question nothing
	# interactive here needs answered - and, more importantly, the `dma-degraded` scenario requires
	# the line "no network provider on this boot". `virtio_net` declares `iommu-required` and is
	# refused on that boot; this adapter reaches the bus through a controller that declares
	# `trusted-untranslated` and would be admitted, so attaching it there would give that machine a
	# link and take the gate's subject away.
	if [[ "$with_net" == "1" ]]; then
		if [[ "${USB_QEMU_NET:-on}" != off ]]; then
			arr+=(
				-netdev "user,id=usbnet"
				-device "usb-net,bus=usb.0,port=1.3,netdev=usbnet"
			)
		fi
		# AND A UAS DEVICE, WHICH NOTHING BINDS YET AND WHICH IS THERE TO BE READ. The UAS item says
		# the cheap check is to attach the device and read its pipe-usage and endpoint-companion
		# descriptors BEFORE writing a transfer path, because whether this controller can drive it
		# depends on whether it demands bulk streams. The probe's answer is in the milestone: on this
		# machine it enumerates at SuperSpeed and its three data pipes each advertise sixteen
		# streams.
		#
		# ON A ROOT PORT, AND NOT BEHIND THE HUB, BECAUSE THERE IS NO OTHER PLACE FOR IT. The
		# obvious way to get the high-speed shape - one command at a time over four plain bulk pipes,
		# which this controller could drive - is to put the device behind the hub; QEMU's `usb-hub`
		# is a FULL-speed hub, and it refuses a high-or-super-speed device outright with a speed
		# mismatch. So this harness has no high-speed path to a UAS device at all, which is itself
		# part of the answer.
		local uas="$QEMU_BUILD_DIR/uas-scratch.$$.img"
		scratch_sweep "$QEMU_BUILD_DIR/uas-scratch" .img
		rm -f "$uas"
		if truncate -s 4M "$uas"; then
			# AN AUDIO SINK ON THE BUS, which is the only ISOCHRONOUS device in this harness - the one
			# transfer type the xHCI driver had no code for until the audio class needed it. LEFT OFF when a run
			# plays a speaker of its own (`USB_QEMU_SPEAKER=off`): the driver binds one sink, and the first.
			if [[ "${USB_QEMU_SPEAKER:-on}" != off ]]; then
				local speaker="usb-audio,bus=usb.0,port=1.4,audiodev=snd0"
				if [[ -n "${USB_MIC_PCAP:-}" ]]; then
					speaker+=",pcap=$USB_MIC_PCAP,debug=2"
					echo "qemu-run: microphone duplex sink capture enabled (usb-audio debug=2)"
				fi
				arr+=(-device "$speaker")
			fi
			arr+=(
				-drive "file=$uas,if=none,id=uasdisk,format=raw"
				-device "usb-uas,bus=usb.0,port=4,id=uasbus"
				-device "scsi-hd,bus=uasbus.0,drive=uasdisk"
			)
		else
			echo "qemu-run: could not make this run's UAS medium at $uas - the device is not attached" >&2
		fi
	fi
}

# The development channel: a SECOND single-port virtio-serial device, not a second port on
# the existing one. The guest driver already binds one console port per device and the
# device manager already binds a driver per device, so this needs no MULTIPORT negotiation,
# no control-queue port discovery and no change to the emergency console. Console traffic
# keeps its own device and stays usable if this one fails.
#
# The address is pinned, and high enough that auto-assignment never lands there, so the
# guest identifies the channel by PCI address rather than by enumeration order. Nothing
# above the port depends on that: the framing is carried by the port itself, so a later
# multiport driver can host the same protocol on a named port unchanged.
DEV_CHANNEL_PCI_SLOT="0x1e"

# A DIRECTORY OF THE HOST, for a development machine that asks for one (x86_64).
#
# `VIRTIOFS_SOCKET` names the vhost-user socket of a `virtiofsd` the caller started over that directory - read-only,
# without extended attributes - and the machine gets a `vhost-user-fs-pci` device tagged `host`, which only a
# development image's virtio-fs driver binds. Nothing here starts the daemon or picks the directory: an ambient share
# is exactly what this must never be, so a machine has one only when the run that wants it says so. vhost-user shares
# the guest's memory with the daemon, so the machine's memory is a shared memfd - the backend the I2C fixture takes
# too, and one of them is enough.
#
# AND ON A MACHINE WITHOUT THE IOMMU (`IOMMU=0`), refused otherwise. Behind the controller the driver hands the device
# addresses its domain translates, which the device can only follow through the backend's IOTLB - and `virtiofsd`
# offers none, so QEMU refuses `iommu_platform=on` for it ("not supported by the device"), and without it the device
# would write to what those addresses name untranslated. A share is a development machine's, and the IOMMU is not what
# it is there to exercise.
qemu_attach_host_share() {
	local -n share_into=$1
	local iommu="$2"
	local mem="$3"
	[[ -n "${VIRTIOFS_SOCKET:-}" ]] || return 0
	if [[ ! -S "$VIRTIOFS_SOCKET" ]]; then
		echo "qemu-run: VIRTIOFS_SOCKET=$VIRTIOFS_SOCKET is not a socket - the run that asks for a share starts virtiofsd on it" >&2
		exit 2
	fi
	if [[ -z "${I2C_FIXTURE:-}" ]]; then
		share_into+=(-object "memory-backend-memfd,id=liberfixture,size=$mem,share=on" -machine "memory-backend=liberfixture")
	fi
	if [[ "$iommu" == "1" ]]; then
		echo "qemu-run: a host share needs a machine without the IOMMU (IOMMU=0) - virtiofsd offers no IOTLB, so the device cannot sit behind the controller" >&2
		exit 2
	fi
	share_into+=(-chardev "socket,id=hostshare,path=$VIRTIOFS_SOCKET" -device "vhost-user-fs-pci,chardev=hostshare,tag=host")
	echo "qemu-run: a host share on $VIRTIOFS_SOCKET, tagged host" >&2
}

# MEMORY A HOST PLUGS IN AT RUN TIME, when a run asks for it (`VIRTIO_MEM=1`): a `virtio-mem-pci` device over a 1 GiB
# backend in 2 MiB blocks, nothing requested at the start - the host asks over QMP (`requested-size`) - in the device-
# memory area `maxmem` opens past the RAM.
qemu_attach_virtio_mem() {
	local -n mem_into="$1"
	local mem="$2" opts="$3" mib
	[[ "${VIRTIO_MEM:-0}" == "1" ]] || return 0
	case "$mem" in
	[0-9]*[Gg]) mib="${mem%[Gg]}" && [[ "$mib" =~ ^[0-9]+$ ]] && mib=$((mib * 1024)) ;;
	[0-9]*[Mm]) mib="${mem%[Mm]}" ;;
	*) mib="$mem" ;;
	esac
	if [[ ! "$mib" =~ ^[0-9]+$ ]]; then
		echo "qemu-run: memory size '$mem' is not one this runner can open a device-memory area past - no virtio-mem" >&2
		exit 2
	fi
	mem_into+=(-m "maxmem=$((mib + 2048))M" -object "memory-backend-ram,id=vmem0,size=1G" -device "virtio-mem-pci,id=vmemdev,memdev=vmem0,block-size=2M,requested-size=0${opts:+,$opts}")
}

# THE PERSISTENT-MEMORY MODULES THE NVDIMM SUITE READS (x86_64 test machines).
#
# Two 16 MiB `nvdimm` modules, the second not armed, on a machine that names the memory controller as its persistence
# domain - so QEMU writes an NFIT with two persistent-memory ranges, their state and the platform's capabilities. Each
# module is a file of THIS RUN, named for its process so the reaper removes it when the run ends: nothing is kept. And
# each carries `LIBERSYSTEM NVDIMM <slot> SECTOR <n>` at sectors 0 and 2049, written here before the boot, so the suite
# can tell its driver read the module where the table says it lies.
#
# The modules sit in the machine's device-memory area above its RAM, which `slots` and `maxmem` open: a megabyte count
# QEMU can read, and a gigabyte of room past the RAM. A size this cannot read leaves the modules out, and says so.
qemu_attach_nvdimm() {
	local -n nvdimm_args="$1"
	local mem="$2" mib
	case "$mem" in
	[0-9]*[Gg]) mib="${mem%[Gg]}" && [[ "$mib" =~ ^[0-9]+$ ]] && mib=$((mib * 1024)) ;;
	[0-9]*[Mm]) mib="${mem%[Mm]}" ;;
	*) mib="$mem" ;;
	esac
	if [[ ! "$mib" =~ ^[0-9]+$ ]]; then
		echo "qemu-run: memory size '$mem' is not one this runner can open a device-memory area past - no persistent-memory modules" >&2
		return 0
	fi
	nvdimm_args+=(-machine "nvdimm=on,nvdimm-persistence=mem-ctrl" -m "slots=2,maxmem=$((mib + 1024))M")
	local slot file armed
	for slot in 0 1; do
		file="$QEMU_BUILD_DIR/nvdimm-$slot.$$.img"
		armed=""
		[[ "$slot" != 1 ]] || armed=",unarmed=on"
		rm -f "$file"
		truncate -s 16M "$file"
		printf 'LIBERSYSTEM NVDIMM %s SECTOR 0' "$slot" | dd of="$file" bs=512 seek=0 conv=notrunc status=none
		printf 'LIBERSYSTEM NVDIMM %s SECTOR 2049' "$slot" | dd of="$file" bs=512 seek=2049 conv=notrunc status=none
		nvdimm_args+=(-object "memory-backend-file,id=nvdimm-memory-$slot,share=on,mem-path=$file,size=16M")
		nvdimm_args+=(-device "nvdimm,id=nvdimm-$slot,memdev=nvdimm-memory-$slot$armed")
	done
}

# THE ENTROPY SOURCE THE SUITE SEEDS FROM.
#
# Two of this system's three architectures have no hardware random instruction, so without a device
# here `SYS_RANDOM_GET` refuses on them and the only call that always answers is the one named
# `insecure`. The suite needs BOTH states to be reachable: a guest with no entropy device (every
# profile that does not call this) proves the refusal, and a guest with one proves the seeding.
#
# `virtio-rng-pci` with no backend reads the host's own `/dev/urandom`, which is what a guest gets on
# a real hypervisor and is exactly the source the pool credits conservatively: the guest cannot see
# what is behind it, which is the whole reason the credit is a quarter of the length.
qemu_attach_entropy() {
	local -n arr=$1
	local opts="${2:-}"
	if [[ -n "$opts" ]]; then
		arr+=(-device "virtio-rng-pci,$opts")
	else
		arr+=(-device "virtio-rng-pci")
	fi
}

qemu_attach_dev_channel() {
	local -n arr=$1
	local socket_path="$2"
	local legacy="${3:-}"
	rm -f "$socket_path"
	# QEMU creates the socket under the ordinary umask, and this one carries a protocol that
	# publishes executable code into a running guest. Narrow every file QEMU creates from here
	# on to its owner: on a shared machine the alternative is a control channel anyone logged
	# in can speak to.
	umask 0077
	arr+=(-chardev "socket,id=devchan,path=$socket_path,server=on,wait=off")
	if [[ -n "$legacy" ]]; then
		arr+=(-device "virtio-serial-pci,id=devser,addr=$DEV_CHANNEL_PCI_SLOT,$legacy")
	else
		arr+=(-device "virtio-serial-pci,id=devser,addr=$DEV_CHANNEL_PCI_SLOT")
	fi
	# A console port, not a generic one. Without MULTIPORT there is no control queue to open
	# a generic port with, so a `virtserialport` here never opens and the guest's writes go
	# nowhere - measured, not assumed. The cost is that UEFI firmware writes its console
	# output to every console-class device it enumerates, so on the x86_64 UEFI path the
	# channel carries a firmware preamble before the guest owns the port. Guest console
	# traffic never appears on it, and framing above the port begins at the guest's first
	# byte, so the preamble is skipped rather than negotiated away with MULTIPORT.
	arr+=(-device "virtconsole,chardev=devchan,bus=devser.0")
}

qemu_attach_virt_interactive() {
	local -n arr=$1
	local suffix="$2"
	local legacy="${3:-}"
	# THE GUEST'S OWN OUTPUT, SO IT IS THIS RUN'S OWN FILE. It was one name per mode, which two
	# guests of one architecture shared - and a capture two guests write is a capture that describes
	# neither. Nothing outside this script looks it up by name, so per-run costs nothing; the sweep
	# below removes the ones whose run is gone.
	local vcon_out="$QEMU_BUILD_DIR/virtio-console${suffix}.$$.out"
	scratch_sweep "$QEMU_BUILD_DIR/virtio-console${suffix}" .out
	arr+=(-device "ramfb")
	if [[ -n "$legacy" ]]; then
		arr+=(
			-device "virtio-keyboard-pci,$legacy"
			-device "virtio-tablet-pci,$legacy"
			-device "virtio-serial-pci,$legacy"
		)
	else
		arr+=(
			-device "virtio-keyboard-pci"
			-device "virtio-tablet-pci"
			-device "virtio-serial-pci"
		)
	fi
	arr+=(
		-device "virtconsole,chardev=vcon"
		-chardev "file,id=vcon,path=$vcon_out"
	)
	qemu_append_audio arr
	# THE SOUND CARD TAKES THE SAME OPTIONS AS THE DEVICES ABOVE (2026-11-12). It was added bare, so behind a
	# port's IOMMU it offered no `iommu_platform` and QEMU did its DMA on physical addresses - while the kernel had
	# put it in a translated domain and its driver programmed the IOVAs it was given. QEMU read the available ring
	# from whatever guest page sat at the IOVA's number, found a head past the ring ("Guest says index 65026 is
	# available") and stopped serving the device on every aarch64 boot; a smaller number there would have had it
	# write the device's answers into that page.
	arr+=(-device "virtio-sound-pci,audiodev=snd0${legacy:+,$legacy}")
}

# PER-RUN SCRATCH, SWEPT BY OWNERSHIP.
#
# The mutable boot inputs - the ESP, the stripped kernel, the firmware variable store - were fixed
# per-architecture paths, deleted and repopulated in place with no lock. Two UEFI runs could
# therefore interleave: one deleted and reformatted the ESP while the other was populating it or
# about to attach it, so a guest could boot a partially written filesystem or the other run's
# kernel. The firmware store was worse - each run deleted ALL `ovmf-vars.*.fd` before making its
# own, so a run that had just created its copy, and had not yet opened it, found it gone.
#
# Every one of them now carries this shell's pid, and this shell is the process that BECOMES QEMU
# (the runner execs it) or waits for it. So the pid in the name is alive exactly as long as the file
# is in use, and a sweep can tell a leftover from a live run's file with certainty - no age
# heuristic, no wildcard that reaches into somebody else's run.
scratch_sweep() {
	local prefix="$1" suffix="$2" path owner
	for path in "$prefix".*"$suffix"; do
		[[ -e "$path" ]] || continue
		owner="${path#"$prefix".}"
		owner="${owner%"$suffix"}"
		if [[ ! "$owner" =~ ^[0-9]+$ ]]; then
			# A name from before this scheme - `mktemp` produced random suffixes, which cannot be
			# attributed to a run at all. Removed only when it is a day old, which no live run's
			# file can be.
			[[ -n "$(find "$path" -maxdepth 0 -mtime +1 2>/dev/null)" ]] && rm -f "$path"
			continue
		fi
		[[ "$owner" == "$$" ]] && continue
		kill -0 "$owner" 2>/dev/null && continue
		rm -f "$path"
	done
}

qemu_build_esp() {
	local arch="$1"
	local kernel="$2"
	local loader_efi="$3"
	local boot_name="$4"
	local strip="${STRIP:-all}"
	scratch_sweep "$QEMU_BUILD_DIR/esp-${arch}" .img
	# Left by runners from before the neutral `.staged` name; the pid-aware sweep never removes a
	# file still owned by a live older run.
	scratch_sweep "$QEMU_BUILD_DIR/kernel-${arch}" .stripped
	scratch_sweep "$QEMU_BUILD_DIR/kernel-${arch}" .staged
	ESP="$QEMU_BUILD_DIR/esp-${arch}.$$.img"
	STAGED_KERNEL="$QEMU_BUILD_DIR/kernel-${arch}.$$.staged"
	KERNEL_STRIP_TOOL=llvm-strip "$REPO_ROOT/src/tools/stage-kernel.sh" \
		"$strip" "$kernel" "$STAGED_KERNEL"
	# EVERYTHING THAT GOES ON IT IS COUNTED, WHICH IS NOT WHAT THIS DID.
	#
	# The size was the kernel plus the loader plus sixteen megabytes of slack - and the ESP also
	# carries the BOOTSTRAP SET and the volume ARCHIVE, neither of which was in the sum. That worked
	# while those two were small and stopped working the day they were not: the aarch64 medium failed
	# to assemble with `mcopy` saying "Disk full" and nothing else, one line after a manifest that had
	# signed perfectly, with the bootstrap set at 4.8 MB and the archive at 11.6 MB against 16 MB of
	# slack. A slack figure is not a bound on payload nobody added up.
	local esp_payload=0
	if [[ -d "$QEMU_BUILD_DIR/bootstrap-${arch}" ]]; then
		esp_payload=$(du -sb "$QEMU_BUILD_DIR/bootstrap-${arch}" | cut -f1)
	fi
	if [[ -f "$QEMU_BUILD_DIR/volume-${arch}.pkg" ]]; then
		esp_payload=$((esp_payload + $(stat -c%s "$QEMU_BUILD_DIR/volume-${arch}.pkg")))
	fi
	local esp_mb=$((($(stat -c%s "$STAGED_KERNEL") + $(stat -c%s "$loader_efi") + esp_payload) / 1048576 + 16))
	rm -f "$ESP"
	truncate -s "${esp_mb}M" "$ESP"
	mformat -i "$ESP" ::
	mmd -i "$ESP" ::/EFI ::/EFI/BOOT
	mcopy -i "$ESP" "$loader_efi" "::/EFI/BOOT/$boot_name"
	mcopy -i "$ESP" "$STAGED_KERNEL" ::/kernel
	# The boot packages, so the loader has something to hand over. Without them a UEFI boot comes
	# up with no userspace at all - the device-tree architectures used to get theirs from an
	# archive the runner laid in RAM, which the loader path does not use.
	#
	# The bootstrap set as FILES, the same shape the system volume carries and the same shape the
	# shipping media use. Architecture-qualified: every build writes the unqualified name, so
	# taking that verbatim put x86_64 programs on a riscv64 ESP and the boot died at "failed to
	# load SystemManager", one step after a loader hand-off that had gone perfectly.
	local bootstrap="$QEMU_BUILD_DIR/bootstrap-${arch}"
	if [[ -d "$bootstrap" ]]; then
		mmd -i "$ESP" ::/etc ::/libexec
		mcopy -i "$ESP" "$bootstrap/etc/bootstrap.list" ::/etc/bootstrap.list
		mcopy -i "$ESP" "$bootstrap"/libexec/* ::/libexec/
	fi
	# AND THE MANIFEST FOR THIS MEDIUM. The loader checks what it reads against the manifest of the
	# source it read it from, so a medium with files and no manifest is one it refuses. The kernel
	# row is computed over the independently staged copy above. The volume's digest does not cover
	# this source, even when the selected staging policy happens to produce the same bytes.
	local manifest="$QEMU_BUILD_DIR/boot.manifest.$$"
	if [[ -d "$bootstrap" ]]; then
		cp "$bootstrap/etc/boot.manifest" "$manifest"
	else
		mmd -i "$ESP" ::/etc 2>/dev/null || true
		printf 'liberboot-manifest 1\n' >"$manifest"
	fi
	printf '%s  kernel\n' "$(sha256sum "$STAGED_KERNEL" | cut -d" " -f1)" >>"$manifest"
	mcopy -i "$ESP" "$manifest" ::/etc/boot.manifest
	rm -f "$manifest"
	# THE FACTORY ARCHIVE IS COVERED BY THE MANIFEST, because the loader hands it to the kernel.
	#
	# It is staged below and used to be staged with nothing vouching for it - a `package:` row was
	# what the manifest format has always had for exactly this, and no producer wrote one for this
	# medium. The loader now checks the row before publishing the archive as a boot module, so a
	# medium that carries the file and does not name it is a medium the loader refuses. Resolved
	# before the manifest is signed, because the row has to be in it.
	local volume_pkg="$QEMU_BUILD_DIR/volume-${arch}.pkg"
	stage_signed_boot_manifest "$ESP" "$bootstrap" "$arch" "$volume_pkg"
	# ONE BYTE OF THE SIGNED MANIFEST, FOR THE GATE THAT PROVES THE REFUSAL. The x86_64 signed-boot
	# gate builds its own medium out of the shipping ISO; these two ports have no shipping ISO, and
	# their medium is assembled here - so a gate that means to boot a TAMPERED one on them has to be
	# able to say so. Off unless asked for, named beside the other harness knobs at the top of this
	# file, and used by `check-signed-boot.sh` alone.
	if [[ "${DAMAGE_SIGNED_MANIFEST:-0}" == "1" ]]; then
		local damaged="$QEMU_BUILD_DIR/damaged.$$.manifest2"
		mcopy -i "$ESP" ::/etc/boot.manifest2 "$damaged" || die "there is no signed manifest on this ESP to damage"
		printf '\x01' | dd of="$damaged" bs=1 seek=40 count=1 conv=notrunc status=none
		mcopy -o -i "$ESP" "$damaged" ::/etc/boot.manifest2
		rm -f "$damaged"
		echo "qemu-run: the signed manifest on this ESP was DAMAGED on purpose (DAMAGE_SIGNED_MANIFEST=1)" >&2
	fi
	# The factory archive still travels for the tests that read it as a fixture.
	[[ -f "$volume_pkg" ]] && mcopy -i "$ESP" "$volume_pkg" ::/volume.pkg
	# THE DMA-MODE RECORD, staged beside the loader. This medium's manifest is signed with tag 0 - a
	# test-trust builder's - so the loader takes the mode from this file, validated as the frozen
	# eight bytes, and relays it with `harness` provenance. The device-tree ports carry `no-iommu`
	# on every row until they gain a controller; a gate may state its own value.
	local dma_mode record
	dma_mode="$(dma_mode_value "${PORT_IOMMU:-0}")"
	record="$(dma_record_path "$dma_mode")"
	if [[ -n "$record" ]]; then
		mcopy -i "$ESP" "$record" ::/EFI/BOOT/LSDM
		dma_mode_announce "$dma_mode" "EFI/BOOT/LSDM on the per-run ESP"
	else
		echo "qemu-run: run mode ${LIBER_RUN_MODE}, DMA-mode record ABSENT on purpose (DMA_RECORD=absent)" >&2
	fi
	return 0
}

# THE DIRECT-BOOT CARRIER: the same record, as a property under this product's own node in the tree
# the guest is handed. `$1` is the dumped tree, `$2` where the annotated copy goes. Prints the path
# to use - the annotated copy, or the original for the `absent` fixture.
dma_annotate_dtb() {
	local dumped="$1" annotated="$2" dma_mode shape="ok" mode
	dma_mode="$(dma_mode_value "${PORT_IOMMU:-0}")"
	mode="$dma_mode"
	case "${DMA_RECORD:-}" in
	absent)
		echo "qemu-run: run mode ${LIBER_RUN_MODE}, DMA-mode record ABSENT from the device tree on purpose (DMA_RECORD=absent)" >&2
		printf '%s' "$dumped"
		return 0
		;;
	"" | ok) ;;
	other) if [[ "$mode" == "no-iommu" ]]; then mode=enforcing-required; else mode=no-iommu; fi ;;
	malformed) shape=short ;;
	signed-provenance) shape=signed-provenance ;;
	*)
		echo "qemu-run: DMA_RECORD='${DMA_RECORD}' is not one of absent, malformed, other or signed-provenance" >&2
		exit 1
		;;
	esac
	python3 "$HERE/dma-mode-record.py" dtb "$dumped" "$annotated" "$mode" --shape "$shape" || {
		echo "qemu-run: the device tree could not be annotated with the DMA-mode record" >&2
		exit 1
	}
	dma_mode_announce "$dma_mode" "the device tree's boot-policy node"
	printf '%s' "$annotated"
}

# A UEFI boot that ALSO carries the node in the firmware's tree - the independent-producer fixture.
# QEMU builds the `virt` tree itself, so the machine is dumped first and handed back annotated.
dma_independent_dtb_args() {
	local qemu="$1"
	shift
	[[ "${DMA_DTB_NODE:-0}" == "1" ]] || return 0
	local dumped annotated
	dumped="$(mktemp "$QEMU_BUILD_DIR/dma-independent-XXXXXX.dtb")"
	annotated="${dumped%.dtb}.annotated.dtb"
	"$qemu" "$@" -machine "$MACHINE_FOR_DUMP,dumpdtb=$dumped" -display none >/dev/null 2>&1 || {
		echo "qemu-run: the machine's device tree could not be dumped for the independent-producer fixture" >&2
		exit 1
	}
	python3 "$HERE/dma-mode-record.py" dtb "$dumped" "$annotated" "$(dma_mode_value "${PORT_IOMMU:-0}")" || exit 1
	echo "qemu-run: the firmware's device tree ALSO carries the boot-policy node (DMA_DTB_NODE=1) - an independent producer the loader must refuse" >&2
	printf -- '-dtb\n%s\n' "$annotated"
}

# The SIGNED manifest for the boot medium, beside the text one.
#
# THE KERNEL HERE IS THIS MEDIUM'S STAGED COPY, so this medium needs a manifest over what actually
# sits on it, exactly as the text one does. What the signature adds is who said so.
#
# Signed with the published test key, through the tool that owns it. A build that cannot sign is a
# build that stops here rather than staging a medium whose signed manifest is missing or stale.
# An explicit controller fixture boots the architecture's signed bootable volume. Ordinary port
# boots keep the existing zero pairing; a missing/mismatched fixture is refused before QEMU starts.
qemu_port_volume_pairing() {
	local arch="$1" pairing=00000000000000000000000000000000
	if [[ -n "${SYSTEM_DISK:-}" ]]; then
		local volume="$QEMU_BUILD_DIR/system-volume-bootable-$arch.img"
		local uuid="$QEMU_BUILD_DIR/system-volume-bootable-$arch.uuid"
		if [[ ! -f "$volume" || ! -f "$uuid" ]]; then
			echo "qemu-run: SYSTEM_DISK requires the paired bootable volume and UUID for $arch (build --arch $arch --kernel-on-volume)" >&2
			return 1
		fi
		# AND SIGNED FOR THE MODE THE MEDIUM IS: this port's boot medium is signed `harness`
		# (`stage_signed_boot_manifest`), and the loader refuses a set whose manifests disagree - so a
		# volume recorded for another mode is refused here, as `mkimage.sh` refuses it, not booted.
		local mode_refusal
		if mode_refusal="$(volume_mode_refusal "$volume" harness "$arch")"; then
			echo "qemu-run: $mode_refusal" >&2
			return "$STATE_REFUSED"
		fi
		source "$REPO_ROOT/src/tools/volume-pairing.sh"
		pairing="$(tr -d '[:space:]-' <"$uuid" | tr 'A-F' 'a-f')"
		if [[ ! "$pairing" =~ ^[0-9a-f]{32}$ || "$pairing" == 00000000000000000000000000000000 ]] || ! pairing_matches_volume "$pairing" "$volume"; then
			echo "qemu-run: the $arch bootable volume and its pairing UUID do not agree" >&2
			return 1
		fi
	fi
	printf '%s\n' "$pairing"
}

stage_signed_boot_manifest() {
	local esp="$1" bootstrap="$2" arch="$3" package="${4:-}"
	local out="$QEMU_BUILD_DIR/boot.manifest2.$$" pairing
	pairing="$(qemu_port_volume_pairing "$arch")" || exit $?
	# The release the manifest names, out of the one file that holds it.
	local PRODUCT_VERSION_FOR_MANIFEST
	PRODUCT_VERSION_FOR_MANIFEST="$(sed -n 's/^PRODUCT_VERSION="\(.*\)"/\1/p;/^PRODUCT_VERSION=/q' "$HERE/../../product.conf")"
	local -a rows=(--row "kernel:kernel=$STAGED_KERNEL")
	if [[ -d "$bootstrap" ]]; then
		rows+=(--row "bootstrap-list:etc/bootstrap.list=$bootstrap/etc/bootstrap.list")
		local program
		for program in "$bootstrap"/libexec/*; do
			[[ -f "$program" ]] || continue
			rows+=(--row "program:libexec/$(basename "$program")=$program")
		done
	fi
	# The factory archive, under the destination it is staged at. A medium that carries it and does
	# not name it is one the loader refuses rather than one it takes on trust.
	if [[ -n "$package" && -f "$package" ]]; then
		rows+=(--row "package:volume.pkg=$package")
	fi
	# `--dma-mode harness`: this is a test-trust medium whose boot takes its DMA mode from the
	# harness carrier - the `EFI/BOOT/LSDM` file staged beside the loader, which carries the row's
	# actual `enforcing-required` or `no-iommu`. The manifest says only "take the mode from the
	# carrier", exactly as a shipping development image does. `sign-manifest` began REQUIRING this
	# flag with the DMA-mode field (P02M0172); this harness caller did not pass it, and nothing
	# noticed until a device-tree port's UEFI boot ran, which happens only in the emulated sweep.
	(cd "$HERE/../tools/sign-manifest" && cargo run --quiet -- \
		--profile test-trust --product LiberSystem --arch "$arch" --source boot-medium \
		--release "$PRODUCT_VERSION_FOR_MANIFEST" --dma-mode harness \
		--volume-uuid "$pairing" \
		"${rows[@]}" --out "$out") >&2 || {
		echo "qemu-run: the boot medium's manifest could not be signed" >&2
		exit 1
	}
	mcopy -i "$esp" "$out" ::/etc/boot.manifest2
	rm -f "$out"
}

normalize_arch() {
	case "$1" in
	x86_64) echo "x86_64" ;;
	aarch64 | arm64) echo "aarch64" ;;
	riscv64) echo "riscv64" ;;
	*)
		echo "qemu-run: unknown architecture '$1'" >&2
		return 1
		;;
	esac
}

detect_native_arch() {
	local host
	host="$(uname -m)"
	case "$host" in
	x86_64) echo "x86_64" ;;
	aarch64 | arm64) echo "aarch64" ;;
	riscv64) echo "riscv64" ;;
	*)
		echo "qemu-run: unsupported host architecture '$host'" >&2
		exit 1
		;;
	esac
}

qemu_select_cpu() {
	local -n args=$1
	local target="$2"
	local emulated_cpu="$3"
	local host
	case "$(uname -m)" in
	x86_64) host=x86_64 ;;
	aarch64 | arm64) host=aarch64 ;;
	riscv64) host=riscv64 ;;
	*) host=other ;;
	esac
	if [[ "${NOKVM:-0}" != "1" && "$target" == "$host" && -e /dev/kvm ]]; then
		args=(-enable-kvm -cpu host)
	else
		args=(-cpu "$emulated_cpu")
	fi
}

TARGET_ARCH=""
KERNEL_ELF=""

if [[ $# -eq 0 ]]; then
	TARGET_ARCH="$(detect_native_arch)"
elif [[ $# -eq 1 ]]; then
	if normalize_arch "$1" >/dev/null 2>&1; then
		TARGET_ARCH="$(normalize_arch "$1")"
	else
		TARGET_ARCH="$(detect_native_arch)"
		KERNEL_ELF="$1"
	fi
elif [[ $# -eq 2 ]]; then
	TARGET_ARCH="$(normalize_arch "$1")"
	KERNEL_ELF="$2"
else
	echo "usage: qemu-run.sh [x86_64|aarch64|riscv64] [kernel-elf]" >&2
	exit 1
fi

# THE RUN MODE IS REQUIRED, AND IT IS THE ONLY THING CONSULTED TO PICK THE MATRIX ROW.
#
# `TEST=1` selects the test kernel and the test medium, which is a different question from what
# policy the boot runs under: the enforcing IOMMU gate runs a test-kernel phase under `gate`, and a
# runner that read `TEST` as the mode would put that boot on the `test` row with the wrong value.
# A boot whose run mode was lost is not a boot without an opinion - it is a broken producer, and
# it refuses here.
case "${LIBER_RUN_MODE:-}" in
test | development | public | gate) ;;
"")
	echo "qemu-run: LIBER_RUN_MODE is unset - a boot has to say whether it is a test, development, public or gate run, and the entry point that started it is what knows" >&2
	exit 1
	;;
*)
	echo "qemu-run: LIBER_RUN_MODE='${LIBER_RUN_MODE}' is not one of test, development, public or gate" >&2
	exit 1
	;;
esac

# THE DMA MODE THIS BOOT'S RECORD CARRIES, from the matrix. `LIBER_DMA_MODE` is a gate stating its
# own value; otherwise the row is decided by the target and, on x86_64, by whether the machine has
# a controller - which the caller passes as `$1`, because only the x86_64 arm knows.
dma_mode_value() {
	local has_controller="${1:-0}"
	if [[ -n "${LIBER_DMA_MODE:-}" ]]; then
		case "$LIBER_DMA_MODE" in
		enforcing-required | no-iommu) printf '%s' "$LIBER_DMA_MODE" ;;
		*)
			echo "qemu-run: LIBER_DMA_MODE='${LIBER_DMA_MODE}' is not one of enforcing-required or no-iommu" >&2
			exit 1
			;;
		esac
		return
	fi
	case "$TARGET_ARCH" in
	x86_64)
		# The x86_64 rows: the machine has a controller unless it was taken out, and the record
		# says what the machine is. The test row builds no controller and says `no-iommu`; the
		# enforcing gate builds one and says so.
		if [[ "$has_controller" == "1" ]]; then printf 'enforcing-required'; else printf 'no-iommu'; fi
		;;
	*)
		# THE DEVICE-TREE PORTS FLIPPED WITH THEIR TOPOLOGY (2026-09-09). They carried `no-iommu`
		# on every row until they gained a controller; the enforcing profiles put a virtio-iommu in
		# front of their endpoints now, and the record says what the machine is, exactly as on
		# x86_64: the caller passes whether it built the controller.
		if [[ "$has_controller" == "1" ]]; then printf 'enforcing-required'; else printf 'no-iommu'; fi
		;;
	esac
}

# THE PORTS' MACHINES HAVE AN IOMMU IN THEM TOO, decided the way the x86_64 arm decides: `IOMMU`
# when the caller said, otherwise a controller on every row but the test one. The value is kept in
# `PORT_IOMMU` so the record producers - the ESP file and the device-tree node, both called from
# inside the port arms - name the machine that was actually built.
PORT_IOMMU=""
port_iommu_decide() {
	if [[ -n "${IOMMU:-}" ]]; then
		printf '%s' "$IOMMU"
	elif [[ "${TEST:-0}" == "1" ]]; then
		printf '0'
	else
		printf '1'
	fi
}

# THE UPSTREAM BRIDGE IS PINNED, AND A QEMU THAT CANNOT PIN IT IS REFUSED. Reading the controller's
# bypass byte as off does not say the PCI host routes endpoint DMA through it; the `virt` machine's
# `default-bus-bypass-iommu` and the GPEX host bridge's `bypass-iommu` do, and the qualified QEMU
# defaults the second to off - which is precisely the kind of fact a version bump can change under a
# gate without anything failing. So the property is asked for by name before an enforcing topology
# relies on it, and a QEMU without it refuses rather than builds the machine with a default.
# Captured whole, then matched: a `grep -q` on the pipe would close it on QEMU (pipefail).
port_iommu_probe() {
	local arch="$1" properties=""
	case "$arch" in
	aarch64)
		properties="$(qemu-system-aarch64 -machine virt,help 2>/dev/null || true)"
		grep -q "default-bus-bypass-iommu" <<<"$properties" || {
			echo "qemu-run: this qemu-system-aarch64 offers no default-bus-bypass-iommu on the virt machine - an enforcing topology cannot pin the root bus, so it is REFUSED rather than built on a default" >&2
			exit 1
		}
		;;
	riscv64)
		properties="$(qemu-system-riscv64 -device gpex-pcihost,help 2>/dev/null || true)"
		grep -q "bypass-iommu" <<<"$properties" || {
			echo "qemu-run: this qemu-system-riscv64 offers no bypass-iommu on gpex-pcihost - an enforcing topology cannot pin the host bridge, so it is REFUSED rather than built on a default" >&2
			exit 1
		}
		;;
	esac
}

# The eight-byte record file for `$1`, honouring the `DMA_RECORD` refusal fixtures. Prints the
# path, or nothing for `absent`.
dma_record_path() {
	local mode="$1" other shape="ok"
	[[ "${DMA_RECORD:-}" == "absent" ]] && return 0
	scratch_sweep "$QEMU_BUILD_DIR/dma-mode" .record
	local path="$QEMU_BUILD_DIR/dma-mode.$$.record"
	case "${DMA_RECORD:-}" in
	"" | ok) ;;
	other)
		if [[ "$mode" == "no-iommu" ]]; then mode=enforcing-required; else mode=no-iommu; fi
		;;
	malformed)
		# Seven bytes: the length is part of what the record is, and a truncated one is malformed.
		shape=short
		;;
	signed-provenance) shape=signed-provenance ;;
	*)
		echo "qemu-run: DMA_RECORD='${DMA_RECORD}' is not one of absent, malformed, other or signed-provenance" >&2
		exit 1
		;;
	esac
	python3 "$HERE/dma-mode-record.py" record "$mode" --shape "$shape" >"$path" || {
		echo "qemu-run: the DMA-mode record could not be produced" >&2
		exit 1
	}
	printf '%s' "$path"
}

# Say which row this boot is on, so a gate can assert it ran under its own mode.
dma_mode_announce() {
	local mode="$1" carrier="$2"
	echo "qemu-run: run mode ${LIBER_RUN_MODE}, DMA mode ${mode} (harness provenance) via ${carrier}${DMA_RECORD:+, record fixture ${DMA_RECORD}}" >&2
}

# Reject an unsupported development profile before any image work: the profile changes
# which host workflow owns the instance, so a request it cannot honour must fail loudly
# rather than boot an ordinary guest that merely looks like a development one.
if [[ "${DEV_PROFILE:-0}" == "1" && "${TEST:-0}" == "1" ]]; then
	echo "qemu-run: DEV_PROFILE and TEST are mutually exclusive" >&2
	exit 1
fi
# A PROFILE NAME THE KERNEL DOES NOT KNOW WOULD BOOT AN ORDINARY GUEST THAT LOOKS LIKE A DEVELOPMENT
# ONE, which is the failure this block already exists to prevent - so the two the kernel recognises
# are the two this accepts.
case "${LIBER_BOOT_PROFILE:-development}" in
development | development-trace) ;;
*)
	echo "qemu-run: LIBER_BOOT_PROFILE must be 'development' or 'development-trace'; the kernel recognises no other name and would boot as though none were named" >&2
	exit 1
	;;
esac

# AND REJECT A DRIVEN GUEST ON A DIRECT BOOT, on the two targets whose direct path can carry only
# one blob.
#
# `-kernel` on `virt` has no bootloader module hand-off: the machine takes an initrd and nothing
# else, so a direct boot can be handed the init package and NOT the system volume package beside it.
# That starts SystemManager and stops there - no shell, no development agent, no control channel -
# and `scenario-cold` then waited for a handshake that could never arrive while the guest looked
# alive. The UEFI path hands over both, which is what a driven guest needs, so a request for one on
# these targets says so instead of hanging.
if [[ "${DEV_PROFILE:-0}" == "1" && "${UEFI:-0}" != "1" && "$TARGET_ARCH" != "x86_64" ]]; then
	echo "qemu-run: DEV_PROFILE on $TARGET_ARCH needs UEFI=1 - a direct -kernel boot carries one" >&2
	echo "          module, so it can start SystemManager but not the shell or the dev agent" >&2
	exit 1
fi

# Where a development guest's control channel lives, by target. The persistent instance keeps
# the unsuffixed name it has always had, so nothing that owns one has to learn a new path; the
# other targets get their own so a one-shot run on one of them cannot be mistaken for it, or
# collide with it while it is up.
#
# A COLD RUN NEVER TAKES THE UNSUFFIXED NAME, whatever the target. `scenario-cold` on x86 selected
# exactly this path, unlinked it without checking whether the persistent instance was up, and then
# bound it - so a cold run and the persistent instance this milestone exists to provide destroyed
# each other. The suffix is what keeps them apart, and x86 was the one target that did not get one.
dev_channel_socket() {
	if [[ "${COLD:-0}" == "1" && -n "${LIBER_DEV_STATE:-}" ]]; then
		# A COLD RUN WITH A STATE DIRECTORY OF ITS OWN (`lab.sh scenario-cold` always has one) keeps every socket
		# there, so two cold runs of one target do not take each other's.
		printf '%s/dev-channel.sock' "$LIBER_DEV_STATE"
	elif [[ "${COLD:-0}" == "1" ]]; then
		printf '%s/dev-channel-cold-%s.sock' "$QEMU_BUILD_DIR" "$TARGET_ARCH"
	elif [[ "$TARGET_ARCH" == "x86_64" ]]; then
		printf '%s/dev-channel.sock' "${LIBER_DEV_STATE:-$QEMU_BUILD_DIR}"
	elif [[ -n "${LIBER_DEV_STATE:-}" ]]; then
		# A DEVICE-TREE TARGET'S PRIVATE INSTANCE (`dev.sh up --arch`), whose sockets are all under its state.
		printf '%s/dev-channel.sock' "$LIBER_DEV_STATE"
	else
		printf '%s/dev-channel-%s.sock' "$QEMU_BUILD_DIR" "$TARGET_ARCH"
	fi
}

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$HERE/../.." && pwd)"
QEMU_BOOT_DIR="$HERE"
QEMU_BUILD_DIR="$REPO_ROOT/.build/boot"
mkdir -p "$QEMU_BUILD_DIR"
# shellcheck source=../tools/staging-state.sh
source "$REPO_ROOT/src/tools/staging-state.sh"

timing_event() {
	if [[ -n "${LIBER_TIMING_LOG:-}" ]]; then printf '%s\t%s\t%s\n' "$(date +%s%N)" "$1" "$2" >>"$LIBER_TIMING_LOG"; fi
}

# BOUND TO THE OBJECT, NOT THE NAME.
#
# A tool or a firmware image that is hashed by PATHNAME and then used by pathname is a check-then-use
# race: QEMU is executed through `PATH` after its arguments are built, and it opens the firmware
# pathname later still, so either can be replaced between the hash and the use and restored before
# anything looks again - and the run log then names bytes the guest did not use. Narrowing the
# window to a few syscalls is still a window.
#
# So every input the run log names is opened ONCE, hashed through that descriptor, and used through
# it: `/proc/self/fd/N` resolves to the inode the descriptor holds whatever the pathname holds by
# then, and QEMU inherits the descriptor. The executable takes the other form - a verified copy, see
# `bind_tool` - for a reason of its own. The medium was bound this way first; the firmware, the
# kernel and the tool follow the same rule so a reader does not have to work out why one input is
# bound more weakly than another.
BOUND_INPUTS=()
bind_object() {
	local target="$1" path="$2" label="$3" fd digest
	exec {fd}<"$path" || {
		echo "qemu-run: cannot open $label $path" >&2
		exit 1
	}
	digest="$(sha256sum "/proc/self/fd/$fd" | awk '{print $1}')"
	echo "qemu-run: $label sha256=$digest ($path, held as descriptor $fd)" >&2
	BOUND_INPUTS+=("$label=$digest")
	printf -v "$target" '%s' "/proc/self/fd/$fd"
}

# THE EXECUTABLE TAKES THE VERIFIED-COPY FORM, NOT THE DESCRIPTOR. Executing `/proc/self/fd/N`
# binds the bytes, and it also names the process after the descriptor: the kernel takes `comm` from
# the executed path, so every QEMU became a process called `12`, and `test.sh`'s stray-guest check,
# the lab's bring-up wait and the concurrent gate's watcher all look for `qemu-system-<arch>` by
# name. So the tool is copied ONCE per distinct content into a run-private, content-addressed,
# read-only path that carries its own name - `.build/boot/tools/<digest>/qemu-system-x86_64` -
# hashed THERE, and executed from there. What is on `PATH` afterwards does not matter; what is in
# that directory is written by this function alone, atomically, and never rewritten. A packaged QEMU
# finds its data directory through its compiled-in path when its executable is not under
# `/usr/bin`, which is the case here and the case for `/proc/self/exe` alike.
bind_tool() {
	local target="$1" name="$2" path digest store copy
	path="$(command -v "$name")" || {
		echo "qemu-run: $name is not installed" >&2
		exit 1
	}
	digest="$(sha256sum "$path" | awk '{print $1}')"
	store="$QEMU_BUILD_DIR/tools/$digest"
	copy="$store/$name"
	if [[ ! -f "$copy" ]]; then
		mkdir -p "$store"
		cp "$path" "$copy.tmp.$$" && chmod 0555 "$copy.tmp.$$" && mv -f "$copy.tmp.$$" "$copy" || {
			echo "qemu-run: cannot copy $name to $copy" >&2
			rm -f "$copy.tmp.$$"
			exit 1
		}
	fi
	# Hashed where it is executed from, which is the binding; the name's digest is only how the copy
	# was found.
	digest="$(sha256sum "$copy" | awk '{print $1}')"
	echo "qemu-run: $name sha256=$digest ($path, executed as the verified copy $copy)" >&2
	BOUND_INPUTS+=("$name=$digest")
	printf -v "$target" '%s' "$copy"
}

# The fixture hook described at the top: every input is bound by the time this is reached.
harness_hold() {
	[[ -n "${LIBER_HARNESS_HOLD:-}" ]] || return 0
	echo "qemu-run: HELD - every input is bound (${BOUND_INPUTS[*]}); waiting on $LIBER_HARNESS_HOLD" >&2
	local _release
	read -r _release <"$LIBER_HARNESS_HOLD" || true
	echo "qemu-run: released - starting QEMU on the bound objects" >&2
}

watch_test_timing() {
	local qemu_pid="$1"
	local serial_path="${SERIAL#file:}"
	local kernel_seen=0 tests_seen=0 complete_seen=0
	[[ "${SERIAL:-}" == file:* ]] || return 0
	while kill -0 "$qemu_pid" 2>/dev/null || [[ "$complete_seen" == 0 ]]; do
		if [[ "$kernel_seen" == 0 ]] && grep -q 'kernel is starting' "$serial_path" 2>/dev/null; then
			timing_event kernel start
			kernel_seen=1
		fi
		if [[ "$tests_seen" == 0 ]] && grep -q '^running [0-9].* tests' "$serial_path" 2>/dev/null; then
			timing_event scenario start
			tests_seen=1
		fi
		if [[ "$complete_seen" == 0 ]] && grep -q '^test suite complete:' "$serial_path" 2>/dev/null; then
			timing_event scenario end
			complete_seen=1
		fi
		if ! kill -0 "$qemu_pid" 2>/dev/null && [[ "$complete_seen" == 0 ]]; then break; fi
		sleep 0.01
	done
}

needs_kernel=1
if [[ "$TARGET_ARCH" == x86_64 && -n "${BOOT_IMAGE:-}" ]]; then
	# A shipping ISO contains its own kernel. Keeping a host-side ELF mandatory made `--image` unable
	# to boot an artifact copied into a clean tree, even though the runner never reads that ELF on this
	# path. `run.sh --gdb` checks for symbols separately because that command really does need them.
	needs_kernel=0
fi

if [[ -z "$KERNEL_ELF" && "$needs_kernel" == 1 ]]; then
	case "$TARGET_ARCH" in
	x86_64) KERNEL_ELF="$REPO_ROOT/.build/cargo/kernel/x86_64-unknown-none/debug/kernel" ;;
	aarch64) KERNEL_ELF="$REPO_ROOT/.build/cargo/kernel/aarch64-unknown-none/debug/kernel" ;;
	riscv64) KERNEL_ELF="$REPO_ROOT/.build/cargo/kernel/riscv64gc-unknown-none-elf/debug/kernel" ;;
	esac
fi

[[ "$needs_kernel" == 0 || -f "$KERNEL_ELF" ]] || {
	echo "qemu-run: kernel ELF not found: $KERNEL_ELF" >&2
	exit 1
}

qemu_run_x86_64() {
	local kernel="$1"
	local qemu_args_dma=()
	# WHICH SET OF WRITABLE IMAGES THIS GUEST GETS.
	#
	# A guest writes to its system volume, its media and its USB stick, and QEMU takes a write lock
	# on each - so two guests sharing a set cannot both run, and if they somehow did they would
	# corrupt it. The test profile has had its own `-test` set for a long time. A COLD RUN DID NOT:
	# it took the persistent instance's unsuffixed images, which is the other half of the collision
	# whose control-socket half was separated first. The `-cold-<arch>` set gives it images of its
	# own, which is what makes the disk-conflict check below able to let it through honestly.
	local artifact_suffix=""
	[[ "${TEST:-0}" == "1" ]] && artifact_suffix="-test"
	[[ "${COLD:-0}" == "1" ]] && artifact_suffix="-cold-$TARGET_ARCH"
	# A RUN-PRIVATE DEVELOPMENT INSTANCE gets a set named after its state directory, for the same
	# reason a cold run does: it must not attach the persistent instance's images, and having a
	# set of its own is what lets the disk-conflict check below let it through.
	# A COLD RUN KEEPS THE COLD SET even with a state directory of its own: its writable images are private copies of
	# the set's templates already, and a set per directory would rebuild every fixture medium for every cold run.
	[[ -n "${LIBER_DEV_STATE:-}" && "${COLD:-0}" != "1" ]] && artifact_suffix="-dev-$(basename "$LIBER_DEV_STATE")"
	# AND THE SET GOES WITH THE DIRECTORY: the marker names it, and `run-files.py sweep` removes the set once the
	# directory is gone - a gate killed before its own cleanup ran leaves nothing behind for longer than that.
	if [[ -n "${LIBER_DEV_STATE:-}" && "${COLD:-0}" != "1" ]]; then
		printf '%s\n' "$(cd "$LIBER_DEV_STATE" && pwd)" >"$QEMU_BUILD_DIR/state$artifact_suffix.path"
	fi
	timing_event runner start
	timing_event image start
	# Select an already-assembled ISO, or build the internal test/development medium for callers that
	# invoke this harness directly. The public run.sh always supplies BOOT_IMAGE and therefore never
	# enters the assembly path.
	#
	# The suite boots the TEST medium: it reads `volume.pkg` off it as its fixture source and as
	# the table of expected file contents, which the shipping ISO deliberately no longer carries.
	# BOOT_IMAGE names a medium to boot INSTEAD of building one.
	#
	# Without it this function always built an image, so "boot the thing I just built" was not
	# expressible: the build, the imaging and the run were one step, and what ended up on the medium
	# could not be inspected between them. That is how a disk image came to carry the TEST kernel -
	# nothing sat between assembling it and booting it.
	local iso
	if [[ -n "${BOOT_IMAGE:-}" ]]; then
		[[ -f "$BOOT_IMAGE" ]] || {
			echo "qemu-run: no image at $BOOT_IMAGE" >&2
			exit 1
		}
		iso="$BOOT_IMAGE"
		echo "qemu-run: booting $iso (built elsewhere; nothing was rebuilt)" >&2
	else
		# Direct harness callers, notably the x86_64 kernel suite, still own their test medium. Build the
		# loader only here because an already-assembled BOOT_IMAGE has no use for a fresh loader binary.
		#
		# UNDER THE SAME BUILD LOCK THE TEST KERNEL IS COMPILED WITH, and for the same reason
		# (2026-08-31). The loader shares one Cargo target directory with every other loader build in
		# this tree, and nothing held anything over it: two guests starting together both entered this
		# line, and two concurrent `cargo build`s over one target directory is the race M3's item 0
		# names - an intermediate replaced or removed while the other invocation is reading it. The
		# kernel half was fixed by building under a lock and staging a private copy; this is the other
		# producer that feeds the same medium, and it was left outside.
		#
		# The LOCK ONLY, not the medium: `mkimage.sh` is content-addressed and takes its own assembly
		# lock, so what this has to serialise is the compile.
		#
		# AND IT IS STAGED UNDER THAT LOCK, NOT MERELY COMPILED UNDER IT (2026-08-31). Locking the
		# compile left the result at the ONE shared output path, which `mkimage.sh` then hashes and
		# copies after the lock has been released - and other producers write that same path without
		# taking this lock at all: `build.sh` builds it, and the signed-boot and trust-profile gates
		# deliberately CYCLE trust profiles through it. So a concurrent producer could make image
		# assembly abort at its before/after check, and an A-to-B-to-A profile cycle could restore the
		# original hash while the copy had consumed B - a medium whose recorded identity names bytes
		# it was not built from, which the content key cannot detect because it agrees.
		#
		# A per-run copy made under the lock is immutable for this run by construction, which is
		# exactly what `test-kernel.sh` does for the kernel and for the same reason. It costs one copy
		# of a binary already on this disk.
		mkdir -p "$REPO_ROOT/.build/state"
		local staged_loader="$REPO_ROOT/.build/state/loader-$TARGET_ARCH.$$.efi"
		scratch_sweep "$REPO_ROOT/.build/state/loader-$TARGET_ARCH" .efi
		(
			flock 7
			cd "$HERE/../boot/loader" && cargo build || exit 1
			cp "$REPO_ROOT/.build/cargo/loader/x86_64-unknown-uefi/debug/libersystem-loader.efi" "$staged_loader"
		) 7>"$REPO_ROOT/.build/state/kernel-test-build.lock" >&2 || {
			echo "qemu-run: the loader did not build, or its run-private copy could not be staged" >&2
			exit 1
		}
		local iso_mode="iso"
		[[ "${TEST:-0}" == "1" ]] && iso_mode="testiso"
		# The medium is assembled from the STAGED loader, so nothing that happens to the shared path
		# between here and the copy can reach it.
		iso="$(LOADER_EFI="$staged_loader" "$HERE/mkimage.sh" "$iso_mode" "$kernel")"
	fi

	# UEFI firmware (OVMF): the platform boots through UEFI, not SeaBIOS - the ISO is
	# hybrid, and development deliberately exercises the UEFI path (the own UEFI-only
	# bootloader is the target; see the concept's bootloader choice). The CODE image is
	# read-only and shared; each run gets a private writable copy of the VARS store so
	# concurrent instances (a test suite next to a live run) never fight over NVRAM.
	# The script execs QEMU (no exit trap can clean up), so stale copies from earlier
	# runs are unlinked here instead - a still-running instance keeps its copy alive
	# through its open file descriptor.
	local ovmf_code="${OVMF_CODE:-/usr/share/OVMF/OVMF_CODE_4M.fd}"
	local ovmf_vars_src="${OVMF_VARS_SRC:-/usr/share/OVMF/OVMF_VARS_4M.fd}"
	[[ -f "$ovmf_code" && -f "$ovmf_vars_src" ]] || {
		echo "qemu-run: OVMF firmware not found (install the 'ovmf' package)" >&2
		exit 1
	}
	scratch_sweep "$QEMU_BUILD_DIR/ovmf-vars" .fd
	local ovmf_vars="$QEMU_BUILD_DIR/ovmf-vars.$$.fd"
	cp "$ovmf_vars_src" "$ovmf_vars"

	# THIS MACHINE HAS AN IOMMU IN IT, AND THAT IS THE DEFAULT: `./run.sh --no-iommu` takes it out.
	#
	# `IOMMU` is the plumbing, not the interface - the same shape as `SMP`, `MEM` and `SERIAL` above
	# it: `run.sh` owns the flag and exports the variable, and this layer is the one that speaks to
	# QEMU. Nothing outside `run.sh` and the gates sets it by hand.
	#
	# WHY IT IS THE DEFAULT. The isolation this system implements was exercised by one gate and by no
	# ordinary run, so every developer boot walked the degraded path and none walked the isolated one
	# - and a defect that stopped `virtio-net` receiving a single packet and `virtio-gpu` starting at
	# all lived there in the quiet for as long as that was true. A default is where the bugs are
	# found. This is the whole machine under translation: the controller, and every virtio endpoint
	# told `iommu_platform=on` so it asks the guest for `VIRTIO_F_ACCESS_PLATFORM`.
	#
	# It was opt-in until 2026-08-26 because `virtio-gpu` did not come up behind a translating
	# controller, which was recorded here as a measurement and was a real one. The cause was not the
	# display driver: this domain's IOVA allocator handed the first ring in each domain the address
	# ZERO, and a virtio device reads a queue whose descriptor table is at zero as a queue that was
	# never programmed. One allocator line, and both drivers work.
	#
	# THE SUITE DOES NOT FOLLOW, and that is deliberate rather than an oversight. `test.sh` runs
	# untranslated; `qemu-virtio-iommu-x86_64` owns the enforcing profile, boots the shipping image
	# under it and asserts the bypass-off transition, the hostile cases and a real DHCP lease through
	# the controller. Putting a controller under the whole suite would change what sixty tests are
	# testing without adding a claim that gate does not already make. So an ordinary RUN is
	# translated and the suite is not; `run.sh --help` says so, because a split nobody is told about
	# is a surprise rather than a decision.
	#
	# `boot-bypass=on` because the firmware's own drivers read the boot medium before this kernel
	# exists; the kernel takes it out of bypass and reads the byte back, which is what makes
	# `enforcing` a fact rather than a hope.
	local iommu
	if [[ -n "${IOMMU:-}" ]]; then
		# Asked for explicitly, by `--no-iommu` or by a gate that owns its own profile.
		iommu="$IOMMU"
	elif [[ "${TEST:-0}" == "1" ]]; then
		# The suite, which stays untranslated - see the note above.
		iommu=0
	else
		iommu=1
	fi
	# THE DMA-MODE RECORD, OR THE SIGNED FIELD - never both. A medium whose every manifest carries no
	# mode (the test and development builders' tag-0 set) takes the mode from the harness, over
	# `fw_cfg`; a medium signed for a mode (a shipping image) carries it itself, and a harness record
	# beside it would be a second producer the loader refuses. So the medium is asked which it is,
	# off the medium itself, and a signed image is also checked against the machine about to be
	# built: an enforcing image on a machine with no controller, or a degraded image on one with a
	# controller, is refused HERE with both values named rather than booted into the kernel's
	# refusal.
	local signed_mode
	signed_mode="$("$HERE/image-dma-mode.sh" "$iso")" || {
		echo "qemu-run: could not read the signed DMA mode of $iso" >&2
		exit 1
	}
	local dma_mode
	dma_mode="$(dma_mode_value "$iommu")"
	case "$signed_mode" in
	harness)
		local record
		record="$(dma_record_path "$dma_mode")"
		if [[ -n "$record" ]]; then
			qemu_args_dma=(-fw_cfg "name=opt/org.libersystem.dma-mode,file=$record")
			dma_mode_announce "$dma_mode" "fw_cfg"
		else
			qemu_args_dma=()
			echo "qemu-run: run mode ${LIBER_RUN_MODE}, DMA-mode record ABSENT on purpose (DMA_RECORD=absent)" >&2
		fi
		;;
	enforcing-required | no-iommu)
		if [[ "$signed_mode" != "$dma_mode" ]]; then
			echo "qemu-run: $iso is signed for DMA mode '$signed_mode' and this machine is built for '$dma_mode' (IOMMU=$iommu) - refusing to boot a pairing the kernel would refuse" >&2
			echo "qemu-run:   boot the image assembled for this machine: ./image.sh writes libersystem.iso (enforcing-required) and libersystem-no-iommu.iso (no-iommu)" >&2
			exit 1
		fi
		qemu_args_dma=()
		[[ "${DMA_RECORD:-}" == "" ]] || qemu_args_dma=(-fw_cfg "name=opt/org.libersystem.dma-mode,file=$(dma_record_path "$dma_mode")")
		echo "qemu-run: run mode ${LIBER_RUN_MODE}, DMA mode ${signed_mode} (signed by the medium)" >&2
		;;
	legacy)
		echo "qemu-run: $iso was signed before the DMA-mode record existed - the loader refuses a legacy manifest; rebuild it:  ./image.sh" >&2
		exit 1
		;;
	esac
	# Two option strings, because not every virtio device here takes the same ones: `virtio-vga` and
	# the sound device are attached without `disable-legacy=on` and must not acquire it now.
	local virtio_opts virtio_plain
	virtio_opts="$(IOMMU="$iommu" qemu_virtio_opts disable-legacy=on)"
	virtio_plain="$(IOMMU="$iommu" qemu_virtio_opts)"

	# AND THE MACHINE REFUSES BUS BYPASS WHEN THERE IS A CONTROLLER TO BYPASS (added 2026-09-04).
	#
	# `default-bus-bypass-iommu=off` is the q35 property that stops a device being placed outside the
	# controller's reach by default. Without it the profile has an IOMMU that a device need not be
	# behind, which is not the machine an isolation claim is about - and the hostile fixture was
	# booting exactly that: the gate added the controller through `QEMU_EXTRA` while the machine
	# stayed plain `q35` and every endpoint was built WITHOUT `iommu_platform=on`, so the cases it
	# refused were refused on a topology the milestone does not describe.
	local machine="q35"
	[[ "$iommu" == "1" ]] && machine="q35,default-bus-bypass-iommu=off"
	# THE MEDIUM IS BOUND TO THE OBJECT, NOT THE NAME. QEMU opens `-cdrom` AFTER the exec, so a
	# pathname handed over here is a check-then-use window as long as QEMU's startup: an ISO
	# replaced at its content-keyed path in that window would boot under the digest of the one that
	# was there when this script looked. The file is therefore opened ONCE, hashed through that
	# descriptor, and QEMU is given the descriptor - `/proc/self/fd/N` resolves to the inode the
	# descriptor holds, whatever the pathname holds by then. The kernel it carries is bound the same
	# way by the suite's staging; the two digests are printed together so one run log names both.
	local iso_fd iso_digest
	exec {iso_fd}<"$iso" || {
		echo "qemu-run: cannot open $iso" >&2
		exit 1
	}
	iso_digest="$(sha256sum "/proc/self/fd/$iso_fd" | awk '{print $1}')"
	echo "qemu-run: medium sha256=$iso_digest ($iso, held as descriptor $iso_fd)${LIBER_STAGED_KERNEL_DIGEST:+; staged kernel sha256=$LIBER_STAGED_KERNEL_DIGEST}" >&2
	BOUND_INPUTS+=("medium=$iso_digest")
	# The firmware and the executable, bound the same way - see `bind_object`.
	local ovmf_code_bound qemu_bin
	bind_object ovmf_code_bound "$ovmf_code" "firmware OVMF_CODE"
	bind_tool qemu_bin qemu-system-x86_64
	local qemu_args=(
		-machine "$machine"
		-m "${MEM:-4G}"
		-drive "if=pflash,format=raw,readonly=on,file=$ovmf_code_bound"
		-drive "if=pflash,format=raw,file=$ovmf_vars"
		-cdrom "/proc/self/fd/$iso_fd"
		-boot d
		-serial "${SERIAL:-stdio}"
		"${qemu_args_dma[@]}"
	)
	# BEFORE THE ENDPOINTS IT TRANSLATES, which is the order the gate boots and the order QEMU
	# realizes devices in.
	[[ "$iommu" == "1" ]] && qemu_args+=(-device "virtio-iommu-pci,boot-bypass=on")
	qemu_attach_i2c_fixture qemu_args "$iommu" "${MEM:-4G}"
	qemu_attach_hid_table qemu_args
	qemu_attach_acpi_fixture qemu_args
	qemu_attach_host_share qemu_args "$iommu" "${MEM:-4G}"
	# A MEMORY BALLOON, when a run asks for one (`BALLOON=1`): its target is the host's, set over QMP, and the guest's
	# statistics are asked for every two seconds so the host can read them back.
	[[ "${BALLOON:-0}" != "1" ]] || qemu_args+=(-device "virtio-balloon-pci,id=balloon0,guest-stats-polling-interval=2${virtio_opts:+,$virtio_opts}")
	qemu_attach_virtio_mem qemu_args "${MEM:-4G}" "$virtio_opts"

	# System volume disk: carries the LiberFS volume itself.
	# The DMA test kernel enters its suite directly and reads fixtures from the boot archive.
	# It needs no storage endpoint participating in the enforcing transition.
	local dma_fixture="${DMA_FIXTURE:-0}"
	local volume_image="$QEMU_BUILD_DIR/system-volume-x86_64.img"
	local virtio_disk="$QEMU_BUILD_DIR/virtio-blk${artifact_suffix}.img"
	if [[ "$dma_fixture" != "1" ]] && virtio_disk="$(qemu_prepare_system_disk "$volume_image" "$virtio_disk")"; then
		local run_disk paired_volume="$QEMU_BUILD_DIR/system-volume-bootable-x86_64.img" mode_refusal
		[[ -f "$paired_volume" ]] || paired_volume=""
		# A NEW PERSISTENT DISK IS SEEDED FROM THE BOOTABLE VOLUME, which the medium's loader refuses when it
		# was signed for another mode than the medium: refused here, in `mkimage.sh`'s form, not booted.
		if [[ -n "$paired_volume" && -n "${RUN_DISK:-}" && ! -e "$RUN_DISK" ]] && mode_refusal="$(volume_mode_refusal "$paired_volume" "$signed_mode" x86_64)"; then
			echo "qemu-run: $mode_refusal" >&2
			exit "$STATE_REFUSED"
		fi
		run_disk="$(qemu_run_system_disk "$virtio_disk" "$paired_volume")" || {
			echo "qemu-run: could not create a private system disk from $virtio_disk" >&2
			exit 1
		}
		qemu_attach_system_disk qemu_args "$run_disk" "$virtio_opts" || exit 1
	fi

	# Media volumes: FAT/ISO/UDF images seeded from volume/ directory.
	qemu_prepare_media_images "$artifact_suffix" "$artifact_suffix" loop 1

	# An ad-hoc guest cannot run beside the persistent development instance, and the reason is
	# not the port - it is the disks. Both attach the same raw images, QEMU takes a write lock
	# on each, and the second guest dies on whichever it reaches first: a forwarding rule it
	# cannot bind, or `Failed to get "write" lock` naming an image. Neither message mentions the
	# instance that actually holds them, so the reader debugs QEMU instead of running one
	# command. Two guests writing one image is also the corruption this milestone refuses
	# outright, so the answer is to refuse early rather than to hand out parallel disks.
	# THE EXEMPTION IS FOR A GUEST WITH ITS OWN IMAGES, not for a profile name.
	#
	# The condition was "not TEST and not DEV_PROFILE", and `scenario-cold` runs with DEV_PROFILE=1 -
	# so the one mode that shared the persistent instance's writable images was the one excused from
	# the check that exists to stop exactly that. Now the exemption is `artifact_suffix`: a run that
	# has been given a set of its own may proceed, and a run reaching for the unsuffixed set while a
	# development instance holds it is refused, whatever profile it declares.
	#
	# AND THE INSTANCE'S OWN BOOT IS NOT AN AD-HOC GUEST (2026-09-01). `lab.py`'s `dev-up` takes this
	# very lock - `DEV_LOCK` is this file - and HOLDS it across the `run.sh` it starts, so the guest
	# being brought up was refused by the lock its own parent had taken: `dev.sh up` built the image,
	# wrote the ISO, launched the runner and died with "a development instance is running", naming
	# itself. Reproduced directly: hold the lock and the guard's own `flock -n` returns non-zero.
	# Nothing had noticed because nothing runs the dev-guest checks - `verify-history.json` has no
	# key for any of the three.
	#
	# The exemption is the bring-up itself, and only `cmd_dev_up` sets it. It is deliberately NOT the
	# profile name the comment above rejects: `scenario-cold` declares `DEV_PROFILE=1` too and is
	# covered by `artifact_suffix`, while this marker is set by exactly one caller for exactly the one
	# boot that IS the instance. A second `dev.sh up` cannot reach here - `cmd_dev_up` refuses on its
	# own `dev_state` and its own non-blocking lock long before it starts a runner - and every other
	# guest, having no marker, is refused exactly as it was.
	if [[ "${LIBER_DEV_INSTANCE_BRINGUP:-0}" != "1" ]] && [[ -z "$artifact_suffix" && -e "$QEMU_BUILD_DIR/dev-instance.lock" ]] && ! flock -n "$QEMU_BUILD_DIR/dev-instance.lock" true 2>/dev/null; then
		echo "qemu-run: a development instance is running and holds the system, media and USB images" >&2
		echo "qemu-run: release it with \`./dev.sh down\` (or \`./dev.sh status\` to see what it is)" >&2
		exit 1
	fi

	# Network: user-mode NIC with optional hostfwd for interactive runs.
	#
	# The persistent development instance forwards a different port from an ordinary run,
	# because otherwise the two cannot coexist: the port was hard-coded, so `./run.sh` while a
	# `dev-up` instance was alive died on
	#   Could not set up host forwarding rule 'tcp:127.0.0.1:5555-:80'
	# which names the port and not the reason. That is the same rule the instance already
	# follows for its serial, control and log paths - it owns its own names so an ad-hoc boot
	# cannot collide with it - and the port was the one thing left out.
	#
	# `HOSTFWD_PORT` overrides both, for a second ad-hoc guest or a host where 5555 is taken.
	local hostfwd=""
	if [[ "${TEST:-0}" != "1" ]]; then
		local default_port=5555
		[[ "${DEV_PROFILE:-0}" == "1" ]] && default_port=5556
		local port="${HOSTFWD_PORT:-$default_port}"
		# Fail on the cause rather than leaving QEMU to fail on a rule nobody can read.
		#
		# Capture before matching: `grep -q` stops at its first match and closes the pipe, so
		# `ss` takes SIGPIPE and `pipefail` makes that the status of the pipeline - a port
		# that IS in use could read as a failed check. The same shape the source-hygiene gate
		# refuses everywhere else, which is how it was found.
		local listeners
		listeners="$(ss -ltn "sport = :$port" 2>/dev/null || true)"
		if grep -q LISTEN <<<"$listeners"; then
			echo "qemu-run: host port $port is already in use, so this guest cannot forward it" >&2
			echo "qemu-run: a persistent development instance is the usual holder - check \`./dev.sh status\`, release it with \`./dev.sh down\`" >&2
			echo "qemu-run: or run this guest on another port with HOSTFWD_PORT=<port>" >&2
			exit 1
		fi
		hostfwd="hostfwd=tcp:127.0.0.1:$port-:80"
	fi
	qemu_attach_virtio_net qemu_args vnet0 "$hostfwd" "$virtio_opts"

	# THE DEDICATED DMA FIXTURE STOPS HERE, AND EVERY BUS MASTER BELOW IS WHY IT HAS TO EXIST
	# (added 2026-09-04). `DMA_FIXTURE=1` is the enforcing-IOMMU gate's machine: the firmware boot
	# medium, virtio-net, the controller, and the two `edu` functions supplied by `QEMU_EXTRA`.
	#
	# It exists because the gate used to add those three to the ORDINARY test machine, which brings
	# a virtio-serial console, an xHCI controller with a hub, a keyboard, a tablet and a USB stick,
	# three more virtio-blk media disks, a PCIe-to-PCI bridge with a device behind it, and a
	# virtio-sound card. Every one of them is a bus master, and the transition the gate is about
	# QUIESCES every non-controller endpoint before it turns bypass off - so those devices were not
	# bystanders, they were participants in the security-sensitive step, and the hostile cases were
	# passing on a topology the milestone does not describe. The bridge is named there too, in the
	# opposite sense: the fixture refuses a bridge alias rather than generalizing to it, and the
	# ordinary machine supplies one.
	#
	# Omission only. Nothing here changes what the ordinary machine is, so a run without the flag
	# gets exactly the machine it got before.

	# virtio-serial + virtconsole: mirrors a second console to a file.
	#
	# PER RUN, for the reason `qemu_attach_virt_interactive` gives about the same file: one name per
	# mode is a capture two guests of one architecture write, and a capture two guests write
	# describes neither. Nothing outside this script looks it up by name; the sweep removes the ones
	# whose run is gone.
	if [[ "$dma_fixture" != "1" ]]; then
		local vcon_out="$QEMU_BUILD_DIR/virtio-console${artifact_suffix}.$$.out"
		scratch_sweep "$QEMU_BUILD_DIR/virtio-console${artifact_suffix}" .out
		# AND A SECOND, NAMED, GENERIC PORT ON THE SAME BUS. A `virtserialport` only opens once the
		# guest driver has negotiated MULTIPORT and answered the control queue - which is what makes
		# it an oracle rather than a decoration: a single-port driver cannot see this port at all,
		# and the guest's own report says how many it found.
		local vport_out="$QEMU_BUILD_DIR/virtio-serialport${artifact_suffix}.$$.out"
		scratch_sweep "$QEMU_BUILD_DIR/virtio-serialport${artifact_suffix}" .out
		qemu_args+=(
			-device "virtio-serial-pci,id=multiport,$virtio_opts"
			-device virtconsole,chardev=vcon,bus=multiport.0
			-chardev "file,id=vcon,path=$vcon_out"
			-device "virtserialport,chardev=vport,bus=multiport.0,name=org.libersystem.diag"
			-chardev "file,id=vport,path=$vport_out"
		)
	fi

	# xHCI USB host controller + hub with keyboard, tablet, and optional storage.
	if [[ "$dma_fixture" != "1" ]]; then
		qemu_prepare_usb_image "$artifact_suffix"
		local usb_storage_id=""
		if [[ "${TEST:-0}" == "1" || -z "${USB_HOST:-}" ]]; then
			usb_storage_id="vusb"
			# THE USB FIXTURE IS ATTACHED WRITABLE, so this run gets its own copy.
			#
			# The other three fixture media are attached `readonly=on` and can be shared; this one is not, so
			# two runs of one architecture wrote into the same file - and the stray-guest guard even exempted
			# `usb-media*.img` as though it were read-only. `qemu_run_disk` is the same per-run copy the
			# system disk already takes, and `scratch_sweep` inside it is the cleanup.
			usb_run_disk="$(qemu_run_disk "$USB_DISK")" || {
				# A COPY THAT FAILED IS A RUN THAT CANNOT BE ISOLATED, AND IT FAILS (2026-08-31).
				#
				# This fell back to attaching the shared template WRITABLE - the exact arrangement the three
				# lines above exist to remove, reinstated by a defensive `||` on the one path where it matters.
				# So a full disk, a permission problem or any other copy failure silently turned isolation off,
				# and two guests of one architecture wrote into one fixture again. There is no degraded form of
				# "this run has its own copy": either it does or the run is not the thing that was asked for.
				echo "qemu-run: could not make this run's private copy of $USB_DISK - refusing to attach the shared template writable" >&2
				exit 1
			}
			# FILES A GATE PUTS ON THIS RUN'S STICK - its copy only, so the shared fixture never holds them.
			if [[ -n "${USB_STICK_EXTRA:-}" ]]; then
				local extra
				for extra in $USB_STICK_EXTRA; do
					[[ -f "$extra" ]] && mcopy -o -i "$usb_run_disk" "$extra" "::${extra##*/}" || {
						echo "qemu-run: $extra could not be put on this run's USB stick" >&2
						exit 1
					}
				done
			fi
			qemu_args+=(-drive "file=$usb_run_disk,if=none,id=vusb,format=raw")
		fi
		if [[ "${USB_LEGACY:-0}" == "1" ]]; then
			qemu_attach_usb_legacy qemu_args "$usb_storage_id"
		else
			qemu_attach_xhci qemu_args "$usb_storage_id" "${TEST:-0}"
		fi
		# A TPM, WHEN A RUN ASKS FOR ONE: QEMU's CRB or FIFO front-end at the platform's fixed address, described in
		# the ACPI `TPM2` table QEMU builds, with the `swtpm` `test-kernel.sh` started behind it. Not a PCI device,
		# so it renumbers nothing.
		if [[ -n "${TPM_SOCKET:-}" && ("${TPM_FRONTEND:-}" == "crb" || "${TPM_FRONTEND:-}" == "tis") ]]; then
			qemu_args+=(-chardev "socket,id=chrtpm,path=$TPM_SOCKET" -tpmdev "emulator,id=tpm0,chardev=chrtpm" -device "tpm-$TPM_FRONTEND,tpmdev=tpm0")
		fi

		# Keep media disks after USB in PCI discovery order, matching the historical
		# runner and the volume/device inventory expected by the boot chain.
		#
		# AND `MEDIA_ORDER=swapped` PRESENTS THEM THE OTHER WAY ROUND, which is the profile M2's
		# format routing is written against (added 2026-09-04). Every machine this tree boots
		# presents FAT, then ISO, then UDF - exactly the order the positional assignment expected -
		# so a routing change is a NO-OP on all of them and a mistake in it would show up as a volume
		# silently not mounting on a machine nobody runs. The plan says so in as many words: building
		# the routing without the profile is how this item gets marked done for the third time
		# without the property it names.
		#
		# The three images are the same; only the bus addresses they take differ. That is the whole
		# fixture, and it is the whole point: position now says the wrong thing, so format has to
		# decide.
		if [[ "${MEDIA_ORDER:-}" == "swapped" ]]; then
			[[ -f "$UDF_DISK" ]] && qemu_attach_virtio_blk qemu_args "$UDF_DISK" vudf "$virtio_opts" readonly
			[[ -f "$ISO_DISK" ]] && qemu_attach_virtio_blk qemu_args "$ISO_DISK" viso "$virtio_opts" readonly
			[[ -f "$FAT_DISK" ]] && qemu_attach_virtio_blk qemu_args "$FAT_DISK" vmedia "$virtio_opts" readonly
		else
			[[ -f "$FAT_DISK" ]] && qemu_attach_virtio_blk qemu_args "$FAT_DISK" vmedia "$virtio_opts" readonly
			[[ -f "$ISO_DISK" ]] && qemu_attach_virtio_blk qemu_args "$ISO_DISK" viso "$virtio_opts" readonly
			[[ -f "$UDF_DISK" ]] && qemu_attach_virtio_blk qemu_args "$UDF_DISK" vudf "$virtio_opts" readonly
		fi
	fi

	# AND THE NVMe CONTROLLER AFTER ALL OF THEM, for the reason given at the helper: the media block
	# above says PCI discovery order is what the boot chain's inventory expects, so a new function is
	# added behind them rather than in among them.
	qemu_attach_nvme qemu_args

	# AN EMPTY HOT-PLUG SLOT, WHICH IS A MACHINE SHAPE AND NOT A DEVICE.
	#
	# A `pcie-root-port` carries the PCI Express capability with a slot in it, so the kernel's scan
	# finds one, arms it and says so - which is the only way an empty slot is visible at all. It is
	# what `device_add` plugs into while the system is running, and it is therefore the fixture the
	# hot-plug item's oracle needs.
	#
	# THE INTERACTIVE PROFILE ONLY, deliberately. The test profile's oracles find their devices by
	# scanning and its bus addresses are what several of them print; adding a function there would
	# renumber devices for a fixture no test asserts on yet. It goes in here, where a live boot
	# exercises the slot path on a real machine shape, and joins the test profile with the oracle
	# that drives it.
	#
	# AND NATIVE PCIe HOT-PLUG, EXPLICITLY, because q35's default is not it. QEMU's q35 machine
	# defaults to ACPI-BASED hot-plug even for PCIe root ports: `device_add` attaches the function and
	# signals the guest through an ACPI GPE rather than through the port's own Slot Status, so a
	# kernel that reads the slot registers - which is what the PCI Express specification says a root
	# port reports through - sees nothing at all. Everything looks correct on both sides and the
	# device simply never arrives. Turning the ACPI path off is what makes the port behave the way its
	# capability says it does.
	#
	# UNLESS A RUN ASKS FOR THE FIRMWARE'S HOT-PLUG (`PCIE_HOTPLUG=acpi`), which is how the ACPI gate sees `_OSC` refuse
	# native hot-plug and the kernel leave the slots unarmed.
	if [[ "${PCIE_HOTPLUG:-native}" != "acpi" ]]; then
		qemu_args+=(-global ICH9-LPC.acpi-pci-hotplug-with-bridge-support=off)
	fi
	qemu_args+=(-device "pcie-root-port,id=hotplug0,chassis=1,slot=1,bus=pcie.0")

	# Display backends: parse DISPLAYS env for vnc/spice.
	qemu_parse_displays qemu-run
	qemu_args+=("${DISPLAY_ARGS[@]}")

	# CPU and SMP: KVM for a matching host, otherwise the emulated x86 model.
	local smp
	if [[ "${TEST:-0}" == "1" ]]; then smp="${SMP:-4}"; else smp="${SMP:-$(nproc)}"; fi
	local cpu_args=()
	qemu_select_cpu cpu_args x86_64 qemu64,+rdrand,+smep,+smap
	case "${TSC_DEADLINE:-on}" in
	on) ;;
	off) cpu_args[${#cpu_args[@]} - 1]+=",-tsc-deadline" ;;
	*)
		echo "qemu-run: TSC_DEADLINE is on or off, got '${TSC_DEADLINE}'" >&2
		exit 1
		;;
	esac
	# THE INVARIANT TSC, where a run asks for it (`INVTSC=on`): QEMU leaves it out of `-cpu host` as unmigratable and TCG
	# never offers it, and an idle state deeper than C1 needs it, the clock being the counter. A host whose KVM cannot give
	# it drops the flag with a warning, and the guest's CPUID says so.
	case "${INVTSC:-off}" in
	off) ;;
	on) cpu_args[${#cpu_args[@]} - 1]+=",+invtsc" ;;
	*)
		echo "qemu-run: INVTSC is on or off, got '${INVTSC}'" >&2
		exit 1
		;;
	esac
	qemu_args+=("${cpu_args[@]}" -smp "$smp")

	qemu_append_debug_args qemu_args
	timing_event image end

	if [[ "${TEST:-0}" == "1" ]]; then
		# A SECOND UART, FOR THE PORT-RANGE SUITE: an `isa-serial` at COM2's address and interrupt with a
		# null chardev behind it. Every test that drives a UART drives this one - in loopback, or observed
		# through the test build's record of the kernel's accesses - so the oracle is read inside the guest
		# and nothing reaches the serial log the suite is judged by. It masters nothing, so the DMA
		# fixture's machine carries it as well.
		qemu_args+=(-chardev "null,id=uart2" -device "isa-serial,iobase=0x2f8,irq=3,chardev=uart2")
		# The development channel is present in the cold test configuration too: the same
		# second port on every target is what lets a scenario runner drive a boot over
		# identical framing, including where the persistent profile does not exist.
		[[ "$dma_fixture" == "1" ]] || qemu_attach_dev_channel qemu_args "$QEMU_BUILD_DIR/dev-channel-x86_64-test.$$.sock" "$virtio_opts"
		# A BRIDGE WITH SOMETHING BEHIND IT, so the PCI walk has a second bus to find. The x86
		# enumeration followed no bridges and the q35 default topology puts everything on bus 0,
		# so recursive enumeration could be written and never executed - it is the topology, not
		# the code, that decided the test passed. `pci-testdev` is inert: nothing in this kernel
		# binds it, so what it proves is exactly that the walk reached a bus firmware did not
		# place on the root.
		# AND THE FIXTURE REFUSES THE BRIDGE BY NAME. M2 says the first topology contains
		# direct-root-port endpoints only and that a bridge alias is refused rather than
		# generalized inside it, so the one machine that must not have this is the one the
		# enforcing gate boots.
		if [[ "$dma_fixture" != "1" ]]; then
			qemu_args+=(
				-device "pcie-pci-bridge,id=liberbr,bus=pcie.0,addr=0x1c"
				-device "pci-testdev,bus=liberbr,addr=0x1"
			)
		fi
		# A SOUND DEVICE THE SUITE CAN RECORD FROM. The audio path used to be tested against no
		# device at all - AudioService reporting not-found is a real case and it is the only one that
		# ran - so playback was exercised nowhere and capture could not be exercised at all.
		#
		# The `none` audio backend is a SYNTHETIC SOURCE, not a disabled one: it fills a capture
		# period with silence on the device's own clock, so the receive queue, the stream set-up and
		# the whole inverted used-ring path run exactly as they would with a microphone. What it
		# cannot prove is the sample values, which is why the recording test asserts that what it got
		# IS silence - a path returning stale playback data or uninitialised memory fails that.
		# THE BACKEND IS DEFINED FOR EVERY MACHINE THAT NAMES IT, AND A DMA FIXTURE NAMES IT.
		#
		# This sat inside the branch below with the sound CARD, and the HDA controller attached by
		# `qemu_attach_nvme` names `snd0` on every x86_64 machine this runner builds - so a fixture
		# run got a codec with no backend behind it and QEMU refused to start at all: `audiodev
		# 'snd0' not found`, before a single instruction of the guest. An `-audiodev` is a backend
		# definition and no device; defining it costs a fixture nothing and keeps the machine
		# self-consistent whatever else is left out of it.
		qemu_append_audio qemu_args
		if [[ "$dma_fixture" != "1" ]]; then
			qemu_args+=(-device "virtio-sound-pci,audiodev=snd0")
			qemu_attach_entropy qemu_args
			# AND THE HOST STREAM TRANSPORT, whose other end is a process on this machine rather
			# than a model inside QEMU - which is why it is attached here and started below.
			qemu_attach_vsock qemu_args
		fi
		# AN `edu` FUNCTION, FOR THE PLATFORM-ROW SUITE: its INTx is the LEVEL line that suite claims as a
		# platform row's, raised and held from its registers until acknowledged - so a line left unmasked while its
		# driver runs is a storm the suite counts. Nothing binds it. LAST OF THE PCI DEVICES and without an
		# address, so QEMU gives it the next free slot and renumbers nothing; not on the DMA fixture's machine,
		# whose `edu` functions are its own and arrive through `QEMU_EXTRA`.
		#
		# AND IT REACHES ALL OF MEMORY. The IOMMU suite's baseline case aims this function's DMA at a sentinel
		# wherever the allocator put it, and `edu` masks a DMA address to 28 bits unless told otherwise - so a
		# sentinel above 256 MiB was left untouched while the copy landed on whatever lay at the address's low
		# bits.
		#
		# AND AN `i6300esb` WATCHDOG AFTER IT, for the declared-register suite: its arming registers answer only at
		# their exact widths, which is what that suite reaches. Nothing arms it - a test boot's watchdog policy is off
		# - and last, it renumbers nothing.
		#
		# AND A `virtio-crypto` ENGINE AFTER THAT, for the crypto driver's suite: QEMU's built-in backend does AES in the
		# host process, which is the engine a virtual machine is offered. Last again, so it renumbers nothing.
		#
		# AND TWO PERSISTENT-MEMORY MODULES, for the NVDIMM driver's suite - memory devices on no bus, so they renumber
		# nothing either; see `qemu_attach_nvdimm`. And a MEMORY BALLOON, last of the PCI devices, for the balloon's
		# suite: its host asks for nothing here, so its driver holds nothing, and the kernel's balloon object is what the
		# suite drives through it.
		if [[ "$dma_fixture" != "1" ]]; then
			qemu_args+=(-device edu,dma_mask=0xffffffffffffffff)
			qemu_args+=(-device i6300esb)
			qemu_args+=(-object cryptodev-backend-builtin,id=cryptoengine -device "virtio-crypto-pci,cryptodev=cryptoengine,${virtio_opts:-disable-legacy=on}")
			qemu_attach_nvdimm qemu_args "${MEM:-4G}"
			qemu_args+=(-device "virtio-balloon-pci,id=balloon0,${virtio_opts:-disable-legacy=on}")
		fi
		qemu_args+=(-no-reboot -device isa-debug-exit,iobase=0xf4,iosize=0x04)
		timing_event qemu start
		set +e
		# `QEMU_EXTRA` reaches test mode too. It is documented at the top of this file as extra
		# QEMU arguments and did not apply here, which is the one configuration where it is
		# most wanted: diagnosing a guest that resets needs `-d int,cpu_reset` on the run that
		# reproduces it, and a test run is what reproduces it.
		harness_hold
		vsock_echo_start
		if [[ -n "${LIBER_TIMING_LOG:-}" ]]; then
			"$qemu_bin" "${qemu_args[@]}" ${QEMU_EXTRA:-} &
			local qemu_pid=$!
			watch_test_timing "$qemu_pid" &
			local watcher_pid=$!
			wait "$qemu_pid"
			local code=$?
			wait "$watcher_pid" || true
		else
			"$qemu_bin" "${qemu_args[@]}" ${QEMU_EXTRA:-}
			local code=$?
		fi
		vsock_echo_stop
		set -e
		timing_event qemu end
		# 33 is the debug-exit device reporting a passing suite (the guest wrote 0x10 to
		# port 0xf4, and QEMU reports (0x10<<1)|1); 35 is the same device reporting failure.
		# Anything else is QEMU ending for a reason the guest never asked for. Mapping 33 to 0
		# here without saying which of the two happened is what made a broken run read as a
		# clean one: the caller sees 0 for a passing suite AND for a QEMU that quit on its own.
		echo "qemu-run: test guest ended with QEMU code $code (33 = suite passed, 35 = suite failed)" >&2
		[[ "$code" -eq 33 ]] && exit 0
		exit "$code"
	fi

	# Interactive-only devices: virtio-input keyboard/tablet, virtio-vga, virtio-sound.
	qemu_args+=(-device "virtio-keyboard-pci,$virtio_opts")
	qemu_args+=(-device "virtio-tablet-pci,$virtio_opts")
	# GPU_SIZE=WxH sets the scanout's size, which the frame account varies together with
	# the surface so the direct path is what scales. The size the driver actually reports is what an
	# account records; this only asks the device for it.
	local gpu_size_args=""
	if [[ -n "${GPU_SIZE:-}" ]]; then
		if [[ ! "$GPU_SIZE" =~ ^([0-9]+)x([0-9]+)$ ]]; then
			echo "qemu-run: GPU_SIZE must be WIDTHxHEIGHT, not '$GPU_SIZE'" >&2
			exit 2
		fi
		gpu_size_args=",xres=${BASH_REMATCH[1]},yres=${BASH_REMATCH[2]}"
	fi
	# VGA=std: q35's own VGA function, at 00:01.0, in place of `virtio-vga` - so the boot framebuffer lies in a PCI
	# function's BAR, which is the kernel's "decoder" of it and the function a laptop's firmware backlight is joined to
	# through; no display driver binds it, and DisplayService presents on the boot framebuffer.
	if [[ "${VGA:-}" == "std" ]]; then
		qemu_args+=(-vga std)
	else
		qemu_args+=(-vga none -device "virtio-vga${virtio_plain:+,$virtio_plain}${gpu_size_args}")
	fi
	qemu_append_audio qemu_args
	qemu_args+=(-device "virtio-sound-pci,audiodev=snd0${virtio_plain:+,$virtio_plain}")

	# USB passthrough: real USB device (interactive only).
	if [[ -n "${USB_HOST:-}" ]]; then
		qemu_args+=(-device "usb-host,bus=usb.0,vendorid=0x${USB_HOST%%:*},productid=0x${USB_HOST##*:}")
	fi

	# Development profile: name it over fw_cfg, which the guest reads at boot and prints.
	# This sits below the test early-exit above, so test mode cannot reach it by
	# construction, and it adds no device and rewrites no image, so the profile changes
	# nothing a normal or production boot is built from.
	if [[ "${DEV_PROFILE:-0}" == "1" ]]; then
		qemu_args+=(-fw_cfg "name=opt/org.libersystem/profile,string=${LIBER_BOOT_PROFILE:-development}")
		qemu_attach_dev_channel qemu_args "$(dev_channel_socket)" "$virtio_opts"
	fi

	# Interactive control sockets used by screenshot.sh and lab.py.
	# Same rule as `dev_channel_socket`: a cold run gets its own monitor and QMP names, so it cannot
	# remove or bind the persistent instance's.
	local monitor_socket="${LIBER_DEV_STATE:-$QEMU_BUILD_DIR}/qemu-monitor.sock"
	local qmp_socket="${LIBER_DEV_STATE:-$QEMU_BUILD_DIR}/qemu-qmp.sock"
	if [[ "${COLD:-0}" == "1" && -z "${LIBER_DEV_STATE:-}" ]]; then
		monitor_socket="$QEMU_BUILD_DIR/qemu-monitor-cold-$TARGET_ARCH.sock"
		qmp_socket="$QEMU_BUILD_DIR/qemu-qmp-cold-$TARGET_ARCH.sock"
	fi
	# A CALLER THAT NAMES ITS OWN (`guest-gate.sh` does, in its run's directory) gets them: two guests of one
	# target then hold two pairs of sockets rather than taking one pair from each other.
	monitor_socket="${QEMU_MONITOR_SOCKET:-$monitor_socket}"
	qmp_socket="${QEMU_QMP_SOCKET:-$qmp_socket}"
	rm -f "$monitor_socket" "$qmp_socket"
	qemu_args+=(-monitor "unix:$monitor_socket,server,nowait")
	qemu_args+=(-qmp "unix:$qmp_socket,server,nowait")
	qemu_append_watchdog_action qemu_args

	harness_hold
	exec "$qemu_bin" "${qemu_args[@]}" ${QEMU_EXTRA:-}
}

qemu_run_aarch64() {
	local kernel="$1"
	local serial="${SERIAL:-mon:stdio}"
	local smp="${SMP:-$(nproc | awk '{print ($1 > 8) ? 8 : $1}')}"
	local mem="${MEM:-512M}"
	local dtb_addr="${DTB_ADDR:-0x4A000000}"
	local uefi="${UEFI:-0}"
	local aavmf_code="${AAVMF_CODE:-/usr/share/AAVMF/AAVMF_CODE.fd}"
	local aavmf_vars="${AAVMF_VARS:-/usr/share/AAVMF/AAVMF_VARS.fd}"

	qemu_parse_displays qemu-run

	# The interrupt-controller profile. `its=off` is written out for the GICv3 core profile rather
	# than left to the default, because QEMU turns the ITS ON by default there - and a core profile
	# that quietly had an ITS would not be the profile it says it is.
	local machine
	case "${GIC:-2}" in
	2) machine="virt,gic-version=2" ;;
	3) machine="virt,gic-version=3,its=off" ;;
	3its) machine="virt,gic-version=3,its=on" ;;
	*)
		echo "qemu-run: GIC must be 2, 3 or 3its (got '${GIC}')" >&2
		exit 1
		;;
	esac
	# EL2, the level the specification says AArch64 firmware runs at. The loader reads `CurrentEL`
	# and drops to EL1 before entering the kernel; that path is written from the architecture manual
	# and, until this switch existed, had never been executed on any machine this project has run on.
	if [[ "${EL2:-0}" == "1" ]]; then
		machine="$machine,virtualization=on"
	fi
	local qemu_args=()
	local cpu_args=()
	qemu_select_cpu cpu_args aarch64 cortex-a72

	# THE ENFORCING TOPOLOGY (P02M0173): the controller FIRST, so it is realized before the
	# endpoints it translates; every virtio endpoint modern-only and told `iommu_platform=on`; the
	# root bus pinned so no function is placed outside the controller's reach by default. One
	# decision, one option string, one machine - an endpoint cannot be added behind the controller
	# without the matching access-platform decision, because there is no other string to attach it
	# with. `DMA_FIXTURE=1` is the hostile phase's machine, as on x86_64: the kernel, the controller,
	# virtio-net and the `edu` functions `QEMU_EXTRA` adds - every other bus master is omitted,
	# because the transition quiesces them and a hostile case refused on a topology the milestone
	# does not describe proves nothing about it.
	local iommu
	iommu="$(port_iommu_decide)"
	PORT_IOMMU="$iommu"
	local virtio_opts="disable-legacy=on"
	local dma_fixture="${DMA_FIXTURE:-0}"
	# THE REDUCED MACHINE, and the switches that ask for it. `DMA_FIXTURE` is the hostile phase's
	# machine; `DMA_ORDINARY` is the ordinary phase's, which keeps the system volume and the NIC
	# because its whole claim is that they still work while translation is on. Both drop every bus
	# master neither claim is about - see the header.
	#
	# AND `DMA_DISPLAY` IS THE REDUCED MACHINE PLUS EXACTLY ONE ENDPOINT: the GPU. The display gate's
	# claim is about the display endpoint under translation, and the full interactive machine is what
	# does not finish attach-and-map inside DeviceManager's boot window on an emulated port - so
	# asking for the whole interactive set to prove one endpoint is what the reduction exists to
	# avoid. One device is the difference between a claim that can be gated and a boot that times out.
	local reduced="$dma_fixture"
	[[ "${DMA_ORDINARY:-0}" == "1" ]] && reduced=1
	local dma_display="${DMA_DISPLAY:-0}"
	[[ "$dma_display" == "1" ]] && reduced=1
	if [[ "$iommu" == "1" ]]; then
		port_iommu_probe aarch64
		machine="$machine,default-bus-bypass-iommu=off"
		virtio_opts="disable-legacy=on,iommu_platform=on"
		qemu_args+=(-device "virtio-iommu-pci,boot-bypass=on")
	fi
	# ON THE BOOT COMMANDS AND NOT IN THE TREE'S DUMP: the two vhost-user devices add no node to QEMU's
	# generated tree, and a dump that carried them would connect to the backend's sockets itself.
	local -a fixture_args=()
	qemu_attach_i2c_fixture fixture_args "$iommu" "$mem"

	# System volume disk: virtio-blk holding the factory archive.
	#
	# A cold run gets writable images of its own, like every other target: it shares this machine's
	# `.build/boot` with whatever else is running, and two guests attaching one raw image is a write
	# lock collision at best and corruption at worst.
	local media_suffix="-aarch64"
	[[ "${COLD:-0}" == "1" ]] && media_suffix="-cold-aarch64"
	local volume_pkg="$QEMU_BUILD_DIR/system-volume-aarch64.img"
	local virtio_disk="$QEMU_BUILD_DIR/virtio-blk${media_suffix}.img"
	if virtio_disk="$(qemu_prepare_system_disk "$volume_pkg" "$virtio_disk")"; then
		local run_disk paired_volume=""
		if [[ -n "${SYSTEM_DISK:-}" ]]; then
			qemu_port_volume_pairing aarch64 >/dev/null || exit $?
			paired_volume="$QEMU_BUILD_DIR/system-volume-bootable-aarch64.img"
		fi
		run_disk="$(qemu_run_system_disk "${paired_volume:-$virtio_disk}" "$paired_volume")" || {
			echo "qemu-run: could not create a private system disk from $virtio_disk" >&2
			exit 1
		}
		if [[ -n "${SYSTEM_DISK:-}" ]]; then
			qemu_attach_system_disk qemu_args "$run_disk" "$virtio_opts" || exit 1
		else
			qemu_attach_virtio_blk qemu_args "$run_disk" vol0 "$virtio_opts"
		fi
	fi

	# Media volumes: FAT/ISO/UDF images seeded from volume/ directory.
	if [[ "$reduced" != "1" ]]; then
		qemu_prepare_media_images "$media_suffix" -a64
		[[ -f "$FAT_DISK" ]] && qemu_attach_virtio_blk qemu_args "$FAT_DISK" med0 "$virtio_opts" readonly
		[[ -f "$ISO_DISK" ]] && qemu_attach_virtio_blk qemu_args "$ISO_DISK" iso0 "$virtio_opts" readonly
		[[ -f "$UDF_DISK" ]] && qemu_attach_virtio_blk qemu_args "$UDF_DISK" udf0 "$virtio_opts" readonly
	fi

	# Network: user-mode virtio-net.
	qemu_attach_virtio_net qemu_args vnet0 "" "$virtio_opts"

	# THE ONE ENDPOINT THE DISPLAY PHASE IS ABOUT, on the reduced machine.
	if [[ "$dma_display" == "1" ]]; then
		qemu_args+=(-device "virtio-gpu-pci,$virtio_opts")
	fi

	# A BOOT FRAMEBUFFER ON THE EMULATED TEST PROFILE, WHICH IT HAS NEVER HAD.
	#
	# Both emulated boots print `no GOP framebuffer (serial-only boot log)`, so the loader's
	# simple-framebuffer descriptor path - the one the GOP item calls "read and arithmetic but UNRUN
	# on these two ports" - is never executed there however many times the suites pass. `ramfb` is the
	# cheapest thing that could change that: firmware finds it and the loader builds the descriptor.
	#
	# IT IS NOT `virtio-gpu`, DELIBERATELY. This profile leaves the GPU out because its bring-up is
	# the heaviest here and put itself past the two-second READY deadline under TCG, taking
	# DisplayService and five services behind it down. ramfb has no bring-up to be late for: it is a
	# range firmware describes, which is the whole reason the boot path being tested exists.
	#
	# AND ONLY FOR THE TEST PROFILE, because the interactive one attaches its own ramfb and QEMU
	# refuses the pair outright: `-device ramfb: duplicate fw_cfg file name: vgaroms/vgabios-ramfb.bin`,
	# which takes the guest down before it serves anything. This is the SECOND time a fixture added to
	# a shared path landed on a machine it was not meant for - the HDA codec was the first - and the
	# rule both taught is the same: a fixture one profile needs is attached by that profile.
	if [[ "${TEST:-0}" == "1" ]]; then
		qemu_args+=(-device "ramfb")
	fi

	# xHCI USB host controller + hub with keyboard, tablet, and storage.
	if [[ "$reduced" != "1" ]]; then
		qemu_prepare_usb_image "$media_suffix"
		# THE USB FIXTURE IS ATTACHED WRITABLE, so this run gets its own copy.
		#
		# The other three fixture media are attached `readonly=on` and can be shared; this one is not, so
		# two runs of one architecture wrote into the same file - and the stray-guest guard even exempted
		# `usb-media*.img` as though it were read-only. `qemu_run_disk` is the same per-run copy the
		# system disk already takes, and `scratch_sweep` inside it is the cleanup.
		usb_run_disk="$(qemu_run_disk "$USB_DISK")" || {
			# A COPY THAT FAILED IS A RUN THAT CANNOT BE ISOLATED, AND IT FAILS (2026-08-31).
			#
			# This fell back to attaching the shared template WRITABLE - the exact arrangement the three
			# lines above exist to remove, reinstated by a defensive `||` on the one path where it matters.
			# So a full disk, a permission problem or any other copy failure silently turned isolation off,
			# and two guests of one architecture wrote into one fixture again. There is no degraded form of
			# "this run has its own copy": either it does or the run is not the thing that was asked for.
			echo "qemu-run: could not make this run's private copy of $USB_DISK - refusing to attach the shared template writable" >&2
			exit 1
		}
		qemu_args+=(-drive "if=none,id=vusb,format=raw,file=$usb_run_disk")
		qemu_attach_xhci qemu_args vusb "${TEST:-0}"
	fi

	# Test mode: enable Arm semihosting while retaining the selected serial backend.
	local test_args=()
	if [[ "${TEST:-0}" == "1" ]]; then
		test_args+=(-semihosting)
		# The boot-chain test includes DisplayService and its Console/Shell dependents.
		# Unlike x86, the virt machine has no default VGA device, so test mode supplies
		# the same discoverable GPU path without enabling the interactive peripherals.
		if [[ "$reduced" != "1" ]]; then
			qemu_args+=(-device "virtio-gpu-pci,$virtio_opts")
			qemu_attach_dev_channel qemu_args "$QEMU_BUILD_DIR/dev-channel-aarch64-test.$$.sock" "$virtio_opts"
			# AND A SOUND DEVICE THE SUITE CAN RECORD FROM. The `none` audio backend is a SYNTHETIC
			# SOURCE rather than a disabled one: it fills a capture period with silence on the device's
			# own clock, so the receive queue, the input-stream search and the whole inverted used-ring
			# path run exactly as they would with a microphone. See the same block in the x86_64 test
			# arm for what the recording test can and cannot prove with it.
			qemu_append_audio qemu_args
			qemu_args+=(-device "virtio-sound-pci,audiodev=snd0,$virtio_opts")
			qemu_attach_entropy qemu_args "$virtio_opts"
		fi
	else
		if [[ "$reduced" != "1" ]]; then
			# Interactive-only devices: ramfb, virtio-keyboard/tablet, sound, virtconsole.
			qemu_attach_virt_interactive qemu_args -aarch64 "$virtio_opts"
			# AN ENTROPY DEVICE WHEN ASKED (`ENTROPY=1`) - see `qemu_attach_entropy`.
			if [[ "${ENTROPY:-0}" == "1" ]]; then
				qemu_attach_entropy qemu_args "$virtio_opts"
			fi
			# The development profile is not x86_64's alone: a scenario has to be runnable against
			# a cold boot of every target, and what that needs is a guest that names the profile
			# (so DeviceManager starts an agent) and a channel for the agent to answer on.
			if [[ "${DEV_PROFILE:-0}" == "1" ]]; then
				qemu_args+=(-fw_cfg "name=opt/org.libersystem/profile,string=${LIBER_BOOT_PROFILE:-development}")
				qemu_attach_dev_channel qemu_args "$(dev_channel_socket)" "$virtio_opts"
				# The same discoverable GPU the test configuration supplies, and for the same
				# reason: the virt machine has no VGA device, the interactive set offers ramfb
				# instead, and nothing drives ramfb - so DisplayService never comes up and takes
				# ConsoleService and the shell down with it. A driven guest needs all three.
				qemu_args+=(-device "virtio-gpu-pci,$virtio_opts")
				# The monitor and QMP sockets a driven guest needs: `key` and `pointer` steps go through
				# QMP, which is how a scenario reaches the emulated keyboard and tablet rather than the
				# console. Per target, so a one-shot run cannot be mistaken for the persistent instance's
				# or collide with it. Without these a `key` step reaches nothing and quietly does nothing.
				#
				# AND A COLD RUN TAKES THE COLD NAMES, which is what `scenario-cold` connects to. The x86
				# block below has taken them since the run that destroyed a persistent instance's sockets;
				# these two never did, so on these targets the guest listened on one path while the runner
				# dialled another - and `key` steps failed with "no QEMU QMP socket" against a guest that
				# was up and answering everything else.
				local dev_monitor="$QEMU_BUILD_DIR/qemu-monitor-$TARGET_ARCH.sock"
				local dev_qmp="$QEMU_BUILD_DIR/qemu-qmp-$TARGET_ARCH.sock"
				if [[ "${COLD:-0}" == "1" && -z "${LIBER_DEV_STATE:-}" ]]; then
					dev_monitor="$QEMU_BUILD_DIR/qemu-monitor-cold-$TARGET_ARCH.sock"
					dev_qmp="$QEMU_BUILD_DIR/qemu-qmp-cold-$TARGET_ARCH.sock"
				elif [[ -n "${LIBER_DEV_STATE:-}" ]]; then
					# A PRIVATE INSTANCE'S (`dev.sh up --arch`), where `lab.py` looks for them.
					dev_monitor="$LIBER_DEV_STATE/qemu-monitor.sock"
					dev_qmp="$LIBER_DEV_STATE/qemu-qmp.sock"
				fi
				rm -f "$dev_monitor" "$dev_qmp"
				qemu_args+=(-monitor "unix:$dev_monitor,server,nowait")
				qemu_args+=(-qmp "unix:$dev_qmp,server,nowait")
				qemu_append_watchdog_action qemu_args
			else
				# A GATE'S GUEST GETS THEM TOO, under the same per-target names: `check-i2c-hid.sh` moves the machine's
				# tablet through QMP's `input-send-event` on every target, and these two targets opened QMP only for a
				# development guest - so on them the gate's tablet case dialled a socket that did not exist and failed.
				local gate_monitor="${QEMU_MONITOR_SOCKET:-$QEMU_BUILD_DIR/qemu-monitor-$TARGET_ARCH.sock}"
				local gate_qmp="${QEMU_QMP_SOCKET:-$QEMU_BUILD_DIR/qemu-qmp-$TARGET_ARCH.sock}"
				rm -f "$gate_monitor" "$gate_qmp"
				qemu_args+=(-monitor "unix:$gate_monitor,server,nowait")
				qemu_args+=(-qmp "unix:$gate_qmp,server,nowait")
			fi
		fi
	fi
	qemu_append_debug_args qemu_args

	if [[ "$uefi" == "1" ]]; then
		# Boot through the own UEFI loader under AAVMF.
		local loader_efi="${LOADER_EFI:-$REPO_ROOT/.build/cargo/loader/aarch64-unknown-uefi/debug/libersystem-loader.efi}"
		[[ -f "$loader_efi" ]] || {
			echo "qemu-run: loader EFI not found: $loader_efi (run './build.sh --arch aarch64 --part loader')" >&2
			exit 1
		}
		[[ -f "$aavmf_code" && -f "$aavmf_vars" ]] || {
			echo "qemu-run: AAVMF firmware not found ($aavmf_code / $aavmf_vars)" >&2
			exit 1
		}
		qemu_build_esp aarch64 "$kernel" "$loader_efi" BOOTAA64.EFI
		local aavmf_code_bound qemu_bin
		bind_object aavmf_code_bound "$aavmf_code" "firmware AAVMF_CODE"
		bind_tool qemu_bin qemu-system-aarch64
		# A private copy per run, like the OVMF path above. One shared file means two aarch64 runs
		# write each other's firmware variables, and the script `exec`s QEMU so no trap can clean up
		# afterwards - stale copies from earlier runs are unlinked here instead, while a still-
		# running instance keeps its own alive through its open descriptor.
		scratch_sweep "$QEMU_BUILD_DIR/aavmf-vars" .fd
		local vars="$QEMU_BUILD_DIR/aavmf-vars.$$.fd"
		cp "$aavmf_vars" "$vars"
		# ESP goes last so system volume enumerates ahead of it.
		qemu_attach_virtio_blk qemu_args "$ESP" esp "$virtio_opts${ESP_DISK_ADDR:+${virtio_opts:+,}bus=pcie.0,addr=$ESP_DISK_ADDR}"
		# AN EMPTY HOT-PLUG SLOT, ON THIS PORT TOO AND NOT ONLY UNDER `TEST=1`.
		#
		# `qemu_attach_suite_devices` returns at its first line unless the run is a TEST run, so a
		# cold or interactive boot of this target had no hot-plug port at all - which is what the
		# hot-plug item means when it says the slot path "has only ever had a slot to find on
		# x86_64's interactive profile". The scenario that plugs a device into a live machine runs
		# cold on all three targets by design, and on these two it was answering `Bus 'hotplug0'
		# not found` from the monitor before the guest was ever asked anything.
		#
		# NO `acpi-pci-hotplug-with-bridge-support=off` BESIDE IT, and that is not an omission. That
		# global is q35's: on x86_64 the machine defaults to ACPI-based hot-plug even for PCIe root
		# ports, so the guest is signalled through a GPE and a kernel reading Slot Status sees
		# nothing. `virt` has no such default and signals through the port itself, which is what the
		# PCI Express specification says a root port reports through.
		#
		# LAST OF ALL, so QEMU gives it the next free address and renumbers nothing: the driver
		# oracles print their bus addresses and those are what a renumbering would break.
		#
		# AND ONLY WHEN THE SUITE PATH IS NOT ADDING ONE, which is the condition `qemu_attach_suite_devices`
		# returns on. That function attaches the slot too, for the runs whose tests need the devices
		# beside it - so adding one here unconditionally gave a TEST run TWO ports with one id and
		# QEMU refused the whole machine with `Duplicate ID 'hotplug0' for device`. The two additions
		# are one machine shape expressed in two places, and this is the place that covers the
		# profiles the other one returns before reaching.
		if [[ "${TEST:-0}" != "1" || "$reduced" == "1" ]]; then
			qemu_args+=(-device "pcie-root-port,id=hotplug0,chassis=1,slot=1,bus=pcie.0")
		fi
		qemu_attach_suite_devices qemu_args "$reduced"
		# A TPM, WHEN A RUN ASKS FOR ONE: QEMU's `tpm-tis-device` on the `virt` machine's platform bus - which the device
		# tree describes as a `tcg,tpm-tis-mmio` node under the bus's `simple-bus` - with the `swtpm` the run started
		# behind it. TIS alone: `virt` offers no CRB.
		if [[ -n "${TPM_SOCKET:-}" && "${TPM_FRONTEND:-}" == "tis" ]]; then
			qemu_args+=(-chardev "socket,id=chrtpm,path=$TPM_SOCKET" -tpmdev "emulator,id=tpm0,chardev=chrtpm" -device "tpm-tis-device,tpmdev=tpm0")
		fi
		local -a independent=()
		MACHINE_FOR_DUMP="$machine"
		mapfile -t independent < <(dma_independent_dtb_args qemu-system-aarch64 "${cpu_args[@]}" -smp "$smp" -m "$mem" "${qemu_args[@]}")
		local -a hid_tree=()
		mapfile -t hid_tree < <(i2c_hid_dtb_args qemu-system-aarch64 "${cpu_args[@]}" -smp "$smp" -m "$mem" "${qemu_args[@]}")
		independent+=("${hid_tree[@]}")
		local -a idle_tree=()
		mapfile -t idle_tree < <(idle_dtb_args qemu-system-aarch64 arm "${cpu_args[@]}" -smp "$smp" -m "$mem" "${qemu_args[@]}")
		independent+=("${idle_tree[@]}")
		harness_hold
		vsock_echo_start
		exec "$qemu_bin" \
			-machine "$machine" \
			"${cpu_args[@]}" \
			-smp "$smp" \
			-m "$mem" \
			"${independent[@]}" \
			-drive "if=pflash,format=raw,file=$aavmf_code_bound,readonly=on" \
			-drive "if=pflash,format=raw,file=$vars" \
			-serial "$serial" \
			"${DISPLAY_ARGS[@]}" \
			-no-reboot \
			"${test_args[@]}" \
			"${qemu_args[@]}" \
			"${fixture_args[@]}" \
			${QEMU_EXTRA:-}
	fi

	# THE BOOT MODULES, and they are handed over here rather than not at all.
	#
	# This machine has no bootloader module hand-off, so a direct boot used to reach the kernel with
	# an empty boot archive: the comment that stood here said the archive arrived as an initrd whose
	# range the device tree carried, and neither the dump below nor the command under it had ever
	# had an `-initrd`. The kernel says what that costs - "no boot packages were handed over -
	# userspace is not started" - so every direct aarch64 boot came up with no userspace at all.
	#
	# IT CANNOT ARRIVE AS AN INITRD ON THIS PATH, which is why the archive is loaded at a fixed
	# address instead. The kernel is an ELF rather than a Linux Image, so QEMU enters it with x0 = 0
	# and places no device tree for it (measured: `arch: aarch64 | EL1 | DTB 0x0`) - hence the
	# separate dump loaded at DTB_ADDR. And that dump cannot be taken with the real arguments:
	# `dumpdtb` together with `-kernel` SEGFAULTS qemu-system-aarch64 10.0.11, with and without
	# `-initrd`. So the tree this guest reads is not the tree an initrd would have annotated, and
	# `/chosen/linux,initrd-start` can never appear in it. `-device loader` is the mechanism that is
	# left, it is the same one the DTB itself already uses on this line, and the address is fixed by
	# agreement with the kernel's `arch::aarch64::boot` rather than discovered - the archive names
	# its own length in its PKGARCH1 header, so only the start has to be agreed on.
	#
	# ONE BLOB, so this is the init package alone: the system volume package does not fit through a
	# single hand-off and a driven guest needs it, which is why DEV_PROFILE on this target is
	# refused above unless UEFI=1.
	local modules_addr="${MODULES_ADDR:-0x4B000000}"
	local module_args=()
	if [[ "${TEST:-0}" != "1" ]]; then
		local init_pkg="${INIT_PKG:-$QEMU_BUILD_DIR/init-aarch64.pkg}"
		[[ -f "$init_pkg" ]] || {
			echo "qemu-run: init package not found: $init_pkg (run 'just build --arch aarch64')" >&2
			exit 1
		}
		local init_pkg_bound
		bind_object init_pkg_bound "$init_pkg" "init package"
		module_args+=(-device "loader,file=$init_pkg_bound,addr=$modules_addr")
	fi

	# Direct -kernel boot: dump DTB and load it at DTB_ADDR.
	local dtb_file
	dtb_file="$(mktemp /tmp/qemu-virt-XXXXXX.dtb)"
	trap 'rm -f "$dtb_file" "${dtb_file%.dtb}.annotated.dtb"' EXIT
	# THE DUMPED TREE MUST DESCRIBE THE MACHINE THE GUEST ACTUALLY RUNS ON, so the dump carries the
	# same extra arguments the run below does. Without that, a machine given `-numa` boots with a
	# device tree dumped from a machine that was not - and the guest reads one memory node where its
	# hardware has two, with no way to tell that the tree and the machine disagree.
	qemu-system-aarch64 \
		-machine "$machine,dumpdtb=$dtb_file" \
		"${cpu_args[@]}" \
		-smp "$smp" \
		-m "$mem" \
		-display none ${QEMU_EXTRA:-} >/dev/null 2>&1

	# THE DIRECT-BOOT DMA-MODE CARRIER: the dumped tree gains this product's boot-policy node before
	# it is loaded, so the kernel reads the mode in the same pass that reads the memory map and the
	# interrupt controller - before anything is admitted.
	local annotated_dtb
	annotated_dtb="$(dma_annotate_dtb "$dtb_file" "${dtb_file%.dtb}.annotated.dtb")"
	# NOT `exec`, and the difference is the trap above. Bash does not run an EXIT trap when the
	# shell successfully replaces itself, so every direct aarch64 start since this path existed
	# abandoned its `/tmp/qemu-virt-XXXXXX.dtb`. QEMU runs as a child instead and this shell waits
	# for it, keeping the same foreground process group - a terminal interrupt still reaches QEMU -
	# and then removes exactly the file it created and exits with the child's status.
	local qemu_status=0 kernel_bound qemu_bin
	bind_object kernel_bound "$kernel" kernel
	bind_tool qemu_bin qemu-system-aarch64
	harness_hold
	vsock_echo_start
	"$qemu_bin" \
		-machine "$machine" \
		"${cpu_args[@]}" \
		-smp "$smp" \
		-m "$mem" \
		-kernel "$kernel_bound" \
		-device "loader,file=$annotated_dtb,addr=$dtb_addr" \
		"${module_args[@]}" \
		-serial "$serial" \
		"${DISPLAY_ARGS[@]}" \
		-no-reboot \
		"${test_args[@]}" \
		"${qemu_args[@]}" \
		"${fixture_args[@]}" \
		${QEMU_EXTRA:-} &
	local qemu_pid=$!
	wait "$qemu_pid" || qemu_status=$?
	vsock_echo_stop
	rm -f "$dtb_file" "${dtb_file%.dtb}.annotated.dtb"
	trap - EXIT
	exit "$qemu_status"
}

qemu_run_riscv64() {
	local kernel="$1"
	local serial="${SERIAL:-mon:stdio}"
	local smp="${SMP:-$(nproc)}"
	local mem="${MEM:-512M}"
	local bios="${BIOS:-default}"
	local uefi="${UEFI:-0}"
	local uboot="${UBOOT:-/usr/lib/u-boot/qemu-riscv64_smode/u-boot.bin}"

	qemu_parse_displays qemu-run

	local qemu_args=()
	local cpu_args=()
	qemu_select_cpu cpu_args riscv64 rv64

	# THE ENFORCING TOPOLOGY (P02M0173), as on aarch64 - with two differences this machine has. The
	# `virt` machine has no `default-bus-bypass-iommu`; the equivalent is the GPEX host bridge's own
	# `bypass-iommu`, forced off through `-global`. And every virtio function is MODERN-ONLY from
	# here on, enforcing or not: QEMU cannot offer `VIRTIO_F_ACCESS_PLATFORM` through a transitional
	# function, so `iommu_platform=on` alone is a configuration that cannot negotiate.
	local iommu
	iommu="$(port_iommu_decide)"
	PORT_IOMMU="$iommu"
	local virtio_opts="disable-legacy=on"
	local dma_fixture="${DMA_FIXTURE:-0}"
	# THE REDUCED MACHINE, and the switches that ask for it. `DMA_FIXTURE` is the hostile phase's
	# machine; `DMA_ORDINARY` is the ordinary phase's, which keeps the system volume and the NIC
	# because its whole claim is that they still work while translation is on. Both drop every bus
	# master neither claim is about - see the header.
	#
	# AND `DMA_DISPLAY` IS THE REDUCED MACHINE PLUS EXACTLY ONE ENDPOINT: the GPU. The display gate's
	# claim is about the display endpoint under translation, and the full interactive machine is what
	# does not finish attach-and-map inside DeviceManager's boot window on an emulated port - so
	# asking for the whole interactive set to prove one endpoint is what the reduction exists to
	# avoid. One device is the difference between a claim that can be gated and a boot that times out.
	local reduced="$dma_fixture"
	[[ "${DMA_ORDINARY:-0}" == "1" ]] && reduced=1
	local dma_display="${DMA_DISPLAY:-0}"
	[[ "$dma_display" == "1" ]] && reduced=1
	local -a bridge_args=()
	# THE CONTROLLER IS NOT IN `qemu_args`, and that is the riscv64 difference. The direct boot below
	# hands the guest the DUMPED tree with `-dtb`, and `virtio-iommu-pci` is the one device that
	# writes a device-tree node (`/soc/pci@.../virtio_iommu@...`) - so if it were in the dump AND on
	# the `-dtb` boot, QEMU would add that node twice and abort with FDT_ERR_EXISTS. The endpoints
	# add no node (they are discovered through ECAM, as is the controller itself - the kernel finds
	# it by PCI device type, never by this node). So the controller goes in its own array, added to
	# the real boot commands and left out of the dump; the dumped tree carries no iommu node and the
	# real boot adds it exactly once.
	local -a iommu_args=()
	if [[ "$iommu" == "1" ]]; then
		port_iommu_probe riscv64
		bridge_args=(-global gpex-pcihost.bypass-iommu=off)
		virtio_opts="disable-legacy=on,iommu_platform=on"
		iommu_args=(-device "virtio-iommu-pci,boot-bypass=on")
	fi
	# ON THE BOOT COMMANDS AND NOT IN THE TREE'S DUMP, as on aarch64, and after the controller.
	local -a fixture_args=()
	qemu_attach_i2c_fixture fixture_args "$iommu" "$mem"

	# System volume disk: virtio-blk holding the factory archive.
	#
	# A cold run gets writable images of its own, like every other target: it shares this machine's
	# `.build/boot` with whatever else is running, and two guests attaching one raw image is a write
	# lock collision at best and corruption at worst.
	local media_suffix="-riscv64"
	[[ "${COLD:-0}" == "1" ]] && media_suffix="-cold-riscv64"
	local volume_pkg="$QEMU_BUILD_DIR/system-volume-riscv64.img"
	local virtio_disk="$QEMU_BUILD_DIR/virtio-blk${media_suffix}.img"
	if virtio_disk="$(qemu_prepare_system_disk "$volume_pkg" "$virtio_disk")"; then
		local run_disk paired_volume=""
		if [[ -n "${SYSTEM_DISK:-}" ]]; then
			qemu_port_volume_pairing riscv64 >/dev/null || exit $?
			paired_volume="$QEMU_BUILD_DIR/system-volume-bootable-riscv64.img"
		fi
		run_disk="$(qemu_run_system_disk "${paired_volume:-$virtio_disk}" "$paired_volume")" || {
			echo "qemu-run: could not create a private system disk from $virtio_disk" >&2
			exit 1
		}
		if [[ -n "${SYSTEM_DISK:-}" ]]; then
			qemu_attach_system_disk qemu_args "$run_disk" "$virtio_opts" || exit 1
		else
			qemu_attach_virtio_blk qemu_args "$run_disk" vol0 "$virtio_opts"
		fi
	fi

	# Media volumes: FAT/ISO/UDF images seeded from volume/ directory.
	if [[ "$reduced" != "1" ]]; then
		qemu_prepare_media_images "$media_suffix" -rv64
		[[ -f "$FAT_DISK" ]] && qemu_attach_virtio_blk qemu_args "$FAT_DISK" med0 "$virtio_opts" readonly
		[[ -f "$ISO_DISK" ]] && qemu_attach_virtio_blk qemu_args "$ISO_DISK" iso0 "$virtio_opts" readonly
		[[ -f "$UDF_DISK" ]] && qemu_attach_virtio_blk qemu_args "$UDF_DISK" udf0 "$virtio_opts" readonly
	fi

	# Network: user-mode virtio-net, modern-only like every other function here.
	qemu_attach_virtio_net qemu_args vnet0 "" "$virtio_opts"

	# THE ONE ENDPOINT THE DISPLAY PHASE IS ABOUT, on the reduced machine.
	if [[ "$dma_display" == "1" ]]; then
		qemu_args+=(-device "virtio-gpu-pci,$virtio_opts")
	fi

	# A BOOT FRAMEBUFFER ON THE EMULATED TEST PROFILE, WHICH IT HAS NEVER HAD.
	#
	# Both emulated boots print `no GOP framebuffer (serial-only boot log)`, so the loader's
	# simple-framebuffer descriptor path - the one the GOP item calls "read and arithmetic but UNRUN
	# on these two ports" - is never executed there however many times the suites pass. `ramfb` is the
	# cheapest thing that could change that: firmware finds it and the loader builds the descriptor.
	#
	# IT IS NOT `virtio-gpu`, DELIBERATELY. This profile leaves the GPU out because its bring-up is
	# the heaviest here and put itself past the two-second READY deadline under TCG, taking
	# DisplayService and five services behind it down. ramfb has no bring-up to be late for: it is a
	# range firmware describes, which is the whole reason the boot path being tested exists.
	#
	# AND ONLY FOR THE TEST PROFILE, because the interactive one attaches its own ramfb and QEMU
	# refuses the pair outright: `-device ramfb: duplicate fw_cfg file name: vgaroms/vgabios-ramfb.bin`,
	# which takes the guest down before it serves anything. This is the SECOND time a fixture added to
	# a shared path landed on a machine it was not meant for - the HDA codec was the first - and the
	# rule both taught is the same: a fixture one profile needs is attached by that profile.
	if [[ "${TEST:-0}" == "1" ]]; then
		qemu_args+=(-device "ramfb")
	fi

	# xHCI USB host controller + hub with keyboard, tablet, and storage.
	if [[ "$reduced" != "1" ]]; then
		qemu_prepare_usb_image "$media_suffix"
		# THE USB FIXTURE IS ATTACHED WRITABLE, so this run gets its own copy.
		#
		# The other three fixture media are attached `readonly=on` and can be shared; this one is not, so
		# two runs of one architecture wrote into the same file - and the stray-guest guard even exempted
		# `usb-media*.img` as though it were read-only. `qemu_run_disk` is the same per-run copy the
		# system disk already takes, and `scratch_sweep` inside it is the cleanup.
		usb_run_disk="$(qemu_run_disk "$USB_DISK")" || {
			# A COPY THAT FAILED IS A RUN THAT CANNOT BE ISOLATED, AND IT FAILS (2026-08-31).
			#
			# This fell back to attaching the shared template WRITABLE - the exact arrangement the three
			# lines above exist to remove, reinstated by a defensive `||` on the one path where it matters.
			# So a full disk, a permission problem or any other copy failure silently turned isolation off,
			# and two guests of one architecture wrote into one fixture again. There is no degraded form of
			# "this run has its own copy": either it does or the run is not the thing that was asked for.
			echo "qemu-run: could not make this run's private copy of $USB_DISK - refusing to attach the shared template writable" >&2
			exit 1
		}
		qemu_args+=(-drive "if=none,id=vusb,format=raw,file=$usb_run_disk")
		qemu_attach_xhci qemu_args vusb "${TEST:-0}"
	fi

	# Test mode: enable RISC-V semihosting while retaining the selected serial backend.
	local test_args=()
	if [[ "${TEST:-0}" == "1" ]]; then
		test_args+=(-semihosting)
		# The RISC-V virt machine has no default VGA device, while the boot-chain test
		# requires DisplayService and its Console/Shell dependents.
		if [[ "$reduced" != "1" ]]; then
			qemu_args+=(-device "virtio-gpu-pci,$virtio_opts")
			qemu_attach_dev_channel qemu_args "$QEMU_BUILD_DIR/dev-channel-riscv64-test.$$.sock" "$virtio_opts"
			# AND A SOUND DEVICE THE SUITE CAN RECORD FROM. The `none` audio backend is a SYNTHETIC
			# SOURCE rather than a disabled one: it fills a capture period with silence on the device's
			# own clock, so the receive queue, the input-stream search and the whole inverted used-ring
			# path run exactly as they would with a microphone. See the same block in the x86_64 test
			# arm for what the recording test can and cannot prove with it.
			qemu_append_audio qemu_args
			qemu_args+=(-device "virtio-sound-pci,audiodev=snd0,$virtio_opts")
			qemu_attach_entropy qemu_args "$virtio_opts"
		fi
	else
		if [[ "$reduced" != "1" ]]; then
			# Interactive-only devices: ramfb, virtio-keyboard/tablet, sound, virtconsole.
			qemu_attach_virt_interactive qemu_args -riscv64 "$virtio_opts"
			# AN ENTROPY DEVICE WHEN ASKED (`ENTROPY=1`) - see `qemu_attach_entropy`.
			if [[ "${ENTROPY:-0}" == "1" ]]; then
				qemu_attach_entropy qemu_args "$virtio_opts"
			fi
			if [[ "${DEV_PROFILE:-0}" == "1" ]]; then
				qemu_args+=(-fw_cfg "name=opt/org.libersystem/profile,string=${LIBER_BOOT_PROFILE:-development}")
				qemu_attach_dev_channel qemu_args "$(dev_channel_socket)" "$virtio_opts"
				# The same discoverable GPU the test configuration supplies, and for the same
				# reason: the virt machine has no VGA device, the interactive set offers ramfb
				# instead, and nothing drives ramfb - so DisplayService never comes up and takes
				# ConsoleService and the shell down with it. A driven guest needs all three.
				# The suspend fixture screenshots this GPU; QEMU's primary display is the boot ramfb.
				local suspend_gpu_id=""
				[[ "${SYSTEM_SUSPEND_FIXTURE:-0}" == "1" ]] && suspend_gpu_id=",id=system-suspend-display"
				qemu_args+=(-device "virtio-gpu-pci,$virtio_opts$suspend_gpu_id")
				# The monitor and QMP sockets a driven guest needs: `key` and `pointer` steps go through
				# QMP, which is how a scenario reaches the emulated keyboard and tablet rather than the
				# console. Per target, so a one-shot run cannot be mistaken for the persistent instance's
				# or collide with it. Without these a `key` step reaches nothing and quietly does nothing.
				#
				# AND A COLD RUN TAKES THE COLD NAMES, which is what `scenario-cold` connects to. The x86
				# block below has taken them since the run that destroyed a persistent instance's sockets;
				# these two never did, so on these targets the guest listened on one path while the runner
				# dialled another - and `key` steps failed with "no QEMU QMP socket" against a guest that
				# was up and answering everything else.
				local dev_monitor="$QEMU_BUILD_DIR/qemu-monitor-$TARGET_ARCH.sock"
				local dev_qmp="$QEMU_BUILD_DIR/qemu-qmp-$TARGET_ARCH.sock"
				if [[ "${COLD:-0}" == "1" && -z "${LIBER_DEV_STATE:-}" ]]; then
					dev_monitor="$QEMU_BUILD_DIR/qemu-monitor-cold-$TARGET_ARCH.sock"
					dev_qmp="$QEMU_BUILD_DIR/qemu-qmp-cold-$TARGET_ARCH.sock"
				elif [[ -n "${LIBER_DEV_STATE:-}" ]]; then
					# A PRIVATE INSTANCE'S (`dev.sh up --arch`), where `lab.py` looks for them.
					dev_monitor="$LIBER_DEV_STATE/qemu-monitor.sock"
					dev_qmp="$LIBER_DEV_STATE/qemu-qmp.sock"
				fi
				rm -f "$dev_monitor" "$dev_qmp"
				qemu_args+=(-monitor "unix:$dev_monitor,server,nowait")
				qemu_args+=(-qmp "unix:$dev_qmp,server,nowait")
				qemu_append_watchdog_action qemu_args
			else
				# A GATE'S GUEST GETS THEM TOO, under the same per-target names: `check-i2c-hid.sh` moves the machine's
				# tablet through QMP's `input-send-event` on every target, and these two targets opened QMP only for a
				# development guest - so on them the gate's tablet case dialled a socket that did not exist and failed.
				local gate_monitor="${QEMU_MONITOR_SOCKET:-$QEMU_BUILD_DIR/qemu-monitor-$TARGET_ARCH.sock}"
				local gate_qmp="${QEMU_QMP_SOCKET:-$QEMU_BUILD_DIR/qemu-qmp-$TARGET_ARCH.sock}"
				rm -f "$gate_monitor" "$gate_qmp"
				qemu_args+=(-monitor "unix:$gate_monitor,server,nowait")
				qemu_args+=(-qmp "unix:$gate_qmp,server,nowait")
			fi
		fi
	fi
	qemu_append_debug_args qemu_args

	if [[ "$uefi" == "1" ]]; then
		# Boot through the own UEFI loader under U-Boot.
		#
		# U-Boot is clamped to at most 8 harts, and this is not tidiness - it is the whole reason
		# this path "produced no output at all". `-smp` defaults to `nproc`, and on a host with
		# enough cores that number is passed straight through: measured 2026-08-03, this U-Boot
		# build prints its banner at 50 harts and prints NOTHING at 51, so a 52-core host got a
		# silent failure that looked like the loader or the hand-rolled EFI image was at fault.
		# OpenSBI still ran and still logged, which is what made it read as a boot that got
		# further than it did.
		#
		# The clamp is announced rather than silent: overriding an explicit SMP= without saying so
		# is how a measurement gets attributed to the wrong core count.
		if ((smp > 8)); then
			echo "qemu-run: riscv64 UEFI: capping -smp $smp to 8 (U-Boot stops booting above ~50 harts)" >&2
			smp=8
		fi
		local loader_efi="${LOADER_EFI:-$REPO_ROOT/.build/cargo/loader/riscv64gc-unknown-none-elf/debug/libersystem-loader.efi}"
		[[ -f "$loader_efi" ]] || {
			echo "qemu-run: loader EFI not found: $loader_efi (run './build.sh --arch riscv64 --part loader')" >&2
			exit 1
		}
		[[ -f "$uboot" ]] || {
			echo "qemu-run: U-Boot not found: $uboot (install the u-boot-qemu package)" >&2
			exit 1
		}
		qemu_build_esp riscv64 "$kernel" "$loader_efi" BOOTRISCV64.EFI
		local uboot_bound bios_bound="$bios" qemu_bin
		bind_object uboot_bound "$uboot" "firmware UBOOT"
		[[ "$bios" == default ]] || bind_object bios_bound "$bios" "firmware BIOS"
		bind_tool qemu_bin qemu-system-riscv64
		local esp_place="${ESP_DISK_ADDR:+,bus=pcie.0,addr=$ESP_DISK_ADDR}"
		# U-Boot's default boot targets include only nvme0. Keep the ESP first when
		# this fixture also attaches a system NVMe disk.
		if [[ "${SYSTEM_DISK:-}" == "nvme" ]]; then
			qemu_args=(-drive "if=none,id=esp,format=raw,file=$ESP" -device "nvme,serial=libersystem-esp,drive=esp$esp_place" "${qemu_args[@]}")
		elif [[ "${SYSTEM_DISK:-}" == "ahci" ]]; then
			# AND ON AHCI WHEN THE SYSTEM DISK IS THERE. U-Boot's distro boot tries nvme0 before it
			# ever runs `scsi scan`, so an ESP on NVMe booted with the SATA disks never scanned and the
			# loader found no system volume; and of the SATA disks it tries `scsi0` alone, the first
			# disk of the first controller. An AHCI controller of the ESP's own, ahead of the system
			# disk's, is that disk - and the scan it takes to reach it shows the loader both.
			qemu_args=(-drive "if=none,id=esp,format=raw,file=$ESP" -device "ahci,id=espsata$esp_place" -device "ide-hd,drive=esp,bus=espsata.0" "${qemu_args[@]}")
		else
			qemu_args+=(-drive "if=none,id=esp,format=raw,file=$ESP" -device "nvme,serial=libersystem-esp,drive=esp$esp_place")
		fi
		# AN EMPTY HOT-PLUG SLOT, ON THIS PORT TOO AND NOT ONLY UNDER `TEST=1`.
		#
		# `qemu_attach_suite_devices` returns at its first line unless the run is a TEST run, so a
		# cold or interactive boot of this target had no hot-plug port at all - which is what the
		# hot-plug item means when it says the slot path "has only ever had a slot to find on
		# x86_64's interactive profile". The scenario that plugs a device into a live machine runs
		# cold on all three targets by design, and on these two it was answering `Bus 'hotplug0'
		# not found` from the monitor before the guest was ever asked anything.
		#
		# NO `acpi-pci-hotplug-with-bridge-support=off` BESIDE IT, and that is not an omission. That
		# global is q35's: on x86_64 the machine defaults to ACPI-based hot-plug even for PCIe root
		# ports, so the guest is signalled through a GPE and a kernel reading Slot Status sees
		# nothing. `virt` has no such default and signals through the port itself, which is what the
		# PCI Express specification says a root port reports through.
		#
		# LAST OF ALL, so QEMU gives it the next free address and renumbers nothing: the driver
		# oracles print their bus addresses and those are what a renumbering would break.
		#
		# AND ONLY WHEN THE SUITE PATH IS NOT ADDING ONE, which is the condition `qemu_attach_suite_devices`
		# returns on. That function attaches the slot too, for the runs whose tests need the devices
		# beside it - so adding one here unconditionally gave a TEST run TWO ports with one id and
		# QEMU refused the whole machine with `Duplicate ID 'hotplug0' for device`. The two additions
		# are one machine shape expressed in two places, and this is the place that covers the
		# profiles the other one returns before reaching.
		if [[ "${TEST:-0}" != "1" || "$reduced" == "1" ]]; then
			qemu_args+=(-device "pcie-root-port,id=hotplug0,chassis=1,slot=1,bus=pcie.0")
		fi
		qemu_attach_suite_devices qemu_args "$reduced"
		# A TPM, WHEN A RUN ASKS FOR ONE: QEMU's `tpm-tis-device` on the `virt` machine's platform bus - which the device
		# tree describes as a `tcg,tpm-tis-mmio` node under the bus's `simple-bus` - with the `swtpm` the run started
		# behind it. TIS alone: `virt` offers no CRB.
		if [[ -n "${TPM_SOCKET:-}" && "${TPM_FRONTEND:-}" == "tis" ]]; then
			qemu_args+=(-chardev "socket,id=chrtpm,path=$TPM_SOCKET" -tpmdev "emulator,id=tpm0,chardev=chrtpm" -device "tpm-tis-device,tpmdev=tpm0")
		fi
		local -a independent=()
		MACHINE_FOR_DUMP="virt,aia=aplic-imsic"
		mapfile -t independent < <(dma_independent_dtb_args qemu-system-riscv64 "${cpu_args[@]}" -smp "$smp" -m "$mem" "${qemu_args[@]}")
		local -a hid_tree=()
		mapfile -t hid_tree < <(i2c_hid_dtb_args qemu-system-riscv64 "${cpu_args[@]}" -smp "$smp" -m "$mem" "${qemu_args[@]}")
		independent+=("${hid_tree[@]}")
		local -a idle_tree=()
		mapfile -t idle_tree < <(idle_dtb_args qemu-system-riscv64 riscv "${cpu_args[@]}" -smp "$smp" -m "$mem" "${qemu_args[@]}")
		independent+=("${idle_tree[@]}")
		system_suspend_dtb_args independent qemu-system-riscv64 "${cpu_args[@]}" -smp "$smp" -m "$mem" "${qemu_args[@]}"
		harness_hold
		vsock_echo_start
		exec "$qemu_bin" \
			-machine "virt,aia=aplic-imsic" \
			"${bridge_args[@]}" \
			"${cpu_args[@]}" \
			-smp "$smp" \
			-m "$mem" \
			"${independent[@]}" \
			-bios "$bios_bound" \
			-kernel "$uboot_bound" \
			-serial "$serial" \
			"${DISPLAY_ARGS[@]}" \
			-no-reboot \
			"${iommu_args[@]}" \
			"${qemu_args[@]}" \
			"${fixture_args[@]}" \
			"${test_args[@]}" \
			${QEMU_EXTRA:-}
	fi

	# THE BOOT MODULES, as an initrd - the mechanism this machine actually has.
	#
	# Unlike aarch64 above, OpenSBI hands the kernel a device tree in a1, and it is the tree QEMU
	# generated for THIS invocation. So `-initrd` annotates the tree the kernel reads:
	# `/chosen/linux,initrd-start` and `-end` carry the archive's exact range, which is where
	# `arch::riscv64::boot` takes it from. Measured on qemu-system-riscv64 10.0.11: with
	# `-initrd init-riscv64.pkg` the dumped tree gains both properties, eight bytes each, and their
	# difference is the file's size to the byte.
	#
	# Without this the kernel came up with an empty boot archive and printed that it was starting no
	# userspace, on every direct riscv64 boot. ONE BLOB, as on aarch64: the init package, not the
	# system volume package with it - see the DEV_PROFILE refusal near the top.
	local initrd_args=()
	if [[ "${TEST:-0}" != "1" ]]; then
		local init_pkg="${INIT_PKG:-$QEMU_BUILD_DIR/init-riscv64.pkg}"
		[[ -f "$init_pkg" ]] || {
			echo "qemu-run: init package not found: $init_pkg (run 'just build --arch riscv64')" >&2
			exit 1
		}
		local init_pkg_bound
		bind_object init_pkg_bound "$init_pkg" "init package"
		initrd_args+=(-initrd "$init_pkg_bound")
	fi

	# THE DIRECT-BOOT DMA-MODE CARRIER. OpenSBI hands the kernel the tree QEMU generated for THIS
	# invocation, so the tree is dumped with the same arguments, annotated with this product's
	# boot-policy node, and handed back with `-dtb` - the initrd annotation the kernel reads its
	# archive from is QEMU's, made on the tree it is given, so it survives the round trip.
	local dtb_file annotated_dtb
	dtb_file="$(mktemp "$QEMU_BUILD_DIR/qemu-virt-riscv64-XXXXXX.dtb")"
	trap 'rm -f "$dtb_file" "${dtb_file%.dtb}.annotated.dtb"' EXIT
	# NO `-initrd` HERE, and no `-kernel`: `dumpdtb` generates the tree from the machine and its
	# devices alone, and QEMU refuses `-initrd` without `-kernel`. The real boot below keeps
	# `-initrd`, and QEMU adds the `/chosen` initrd properties to the annotated tree it is given -
	# which is the round trip the comment above describes. The enforcing controller and its
	# endpoints ARE in `qemu_args`, so the dumped tree describes the machine that boots; the bridge
	# pin is a `-global` that changes no device-tree node, so it is not needed for the dump.
	qemu-system-riscv64 \
		-machine "virt,aia=aplic-imsic,dumpdtb=$dtb_file" \
		"${cpu_args[@]}" \
		-smp "$smp" \
		-m "$mem" \
		-bios "$bios" \
		"${qemu_args[@]}" \
		-display none ${QEMU_EXTRA:-} >/dev/null 2>&1 || {
		echo "qemu-run: the riscv64 machine's device tree could not be dumped" >&2
		exit 1
	}
	annotated_dtb="$(dma_annotate_dtb "$dtb_file" "${dtb_file%.dtb}.annotated.dtb")"
	# Direct -kernel boot: OpenSBI jumps to kernel entry. NOT `exec`, for the reason the aarch64
	# arm gives: the EXIT trap has a file to remove.
	local qemu_status=0 kernel_bound bios_bound="$bios" qemu_bin
	bind_object kernel_bound "$kernel" kernel
	[[ "$bios" == default ]] || bind_object bios_bound "$bios" "firmware BIOS"
	bind_tool qemu_bin qemu-system-riscv64
	harness_hold
	vsock_echo_start
	"$qemu_bin" \
		-machine "virt,aia=aplic-imsic" \
		"${bridge_args[@]}" \
		"${cpu_args[@]}" \
		-smp "$smp" \
		-m "$mem" \
		-bios "$bios_bound" \
		-kernel "$kernel_bound" \
		-dtb "$annotated_dtb" \
		"${initrd_args[@]}" \
		-serial "$serial" \
		"${DISPLAY_ARGS[@]}" \
		-no-reboot \
		"${iommu_args[@]}" \
		"${qemu_args[@]}" \
		"${fixture_args[@]}" \
		"${test_args[@]}" \
		${QEMU_EXTRA:-} &
	local qemu_pid=$!
	wait "$qemu_pid" || qemu_status=$?
	vsock_echo_stop
	rm -f "$dtb_file" "${dtb_file%.dtb}.annotated.dtb"
	trap - EXIT
	exit "$qemu_status"
}

if [[ "${SYSTEM_SUSPEND_FIXTURE:-0}" == "1" ]]; then
	if [[ "$TARGET_ARCH" != riscv64 || "${UEFI:-0}" != 1 ]]; then
		echo "qemu-run: SYSTEM_SUSPEND_FIXTURE=1 requires riscv64 with UEFI=1" >&2
		exit 2
	fi
	if [[ "${DMA_DTB_NODE:-0}" == 1 || "${IDLE_FIXTURE:-0}" == 1 || "${I2C_FIXTURE:-}" == hid || "${I2C_FIXTURE:-}" == tcpc || "${I2C_FIXTURE:-}" == tree ]]; then
		echo "qemu-run: SYSTEM_SUSPEND_FIXTURE=1 and another fixture each hand the guest an edited tree - one run asks for one" >&2
		exit 2
	fi
fi

# A RUN LEAVES NOTHING BEHIND IN `.build/boot`. Every file named after this shell's pid is this run's, and
# `scratch_sweep` alone, which looks at one prefix, left a private disk behind for every template key that never came
# back - 743 of them, 30 GB, on 2026-10-16. So every run first removes what any ended run left, whatever its prefix,
# and a detached `run-files.py reap` removes this run's own disks the moment this pid - QEMU, once exec'd - ends. A
# console capture and the USB stick a gate reads after the run stay until the next run's sweep.
python3 "$HERE/run-files.py" sweep "$QEMU_BUILD_DIR" || echo "qemu-run: the sweep of ended runs' files did not finish" >&2
setsid -f python3 "$HERE/run-files.py" reap "$$" "$QEMU_BUILD_DIR" </dev/null >/dev/null 2>&1 || echo "qemu-run: this run's files will be removed by the next run's sweep, not at its end" >&2

# THE STAGING A BOOT READS IS IN THE PROFILE IT BOOTS IN (`staging-state.sh`). The ports boot the staged
# volume itself - the bootable one with `SYSTEM_DISK` - and an x86_64 run with no `BOOT_IMAGE` assembles its
# medium from the staging; a `BOOT_IMAGE` carries its own. A staging another step left in the other profile
# is refused now, by name, with a refusal's status, rather than booted into a failure that blames the code.
staging_parts=(libs user packages volume-test)
volume_mode=""
if [[ "$TARGET_ARCH" == x86_64 ]]; then
	[[ "${TEST:-0}" == 1 ]] || {
		staging_parts=(libs user packages)
		volume_mode="${LIBER_DMA_MODE:-enforcing-required}"
	}
	[[ -z "${BOOT_IMAGE:-}" ]] || staging_parts=() volume_mode=""
elif [[ -n "${SYSTEM_DISK:-}" ]]; then
	staging_parts=(libs user packages)
	volume_mode=harness
fi
# AND THE BOOTABLE VOLUME, IN THE PROFILE AND SIGNED FOR THE MODE THE BOOT PAIRS IT WITH: an x86_64 run that assembles a
# shipping-shaped medium, signed `LIBER_DMA_MODE` (`mkimage.sh iso`, `enforcing-required` by default), and a port's
# `SYSTEM_DISK` boot, whose medium is signed `harness` (`stage_signed_boot_manifest`). Asked here with the staging, so
# one refusal names every state the boot needs and a runner fixes them together - the volume by its own build: the
# staging's leaves it as it was, and a port gate refused for its volume was refused again after that build ran.
staging_refusals=()
if ((${#staging_parts[@]})) && staging_refusal="$(staging_profile_refusal "$REPO_ROOT/.build" "$TARGET_ARCH" "$(run_profile)" "${staging_parts[@]}")"; then
	staging_refusals+=("$staging_refusal")
fi
if [[ -n "$volume_mode" ]] && staging_refusal="$(volume_state_refusal "$REPO_ROOT/.build" "$TARGET_ARCH" "$volume_mode")"; then
	staging_refusals+=("$staging_refusal")
fi
if ((${#staging_refusals[@]})); then
	printf 'qemu-run: %s\n' "${staging_refusals[@]}" >&2
	exit "$STATE_REFUSED"
fi

case "$TARGET_ARCH" in
x86_64) qemu_run_x86_64 "$KERNEL_ELF" ;;
aarch64) qemu_run_aarch64 "$KERNEL_ELF" ;;
riscv64) qemu_run_riscv64 "$KERNEL_ELF" ;;
esac
