#!/usr/bin/env bash
# THE SYSTEM VOLUME ON A CONTROLLER THAT IS NOT VIRTIO-BLK, END TO END: the disk the medium is paired with put behind
# an NVMe controller and then behind an AHCI one, with no virtio-blk system disk in the machine at all.
#
# A SECONDARY DISK PROVES NOTHING HERE. Both drivers already format, read, write and flush a scratch disk through
# their oracles while the machine boots from virtio-blk; what that cannot show is the staging - a driver loaded from
# the volume cannot be the one that makes the volume reachable - nor how the volume is chosen when several disks are
# present, nor what happens when it cannot be reached. So, per controller:
#   1. two boots on ONE persistent disk: the first from the paired block volume (not a copy in memory), `lsblk`
#      naming the controller as the device under `vol://system`, and a file written; the second, cold, reading that
#      file back - written through that controller, flushed, and found again after a power-off. On x86_64 the first
#      boot also sleeps to RAM between two writes, woken by its RTC alarm: the driver shuts the controller down or
#      stops its port before a sleep that takes the power, and the disk must take the second write after it.
# And once each:
#   2. THE DECOY: an unpaired LiberFS volume on a virtio-blk disk beside the paired one on NVMe. The volume is chosen
#      by the medium's pairing uuid and never by bus order or transport, so `vol://system` is still the NVMe disk.
#   3. TWO CONTROLLERS OF ONE KIND, for NVMe, AHCI and virtio-blk: the paired disk on one and an unpaired LiberFS
#      volume on the other, at fixed addresses. The device the system volume is on refuses `lsdev --disable`, and the
#      other - the same driver, the same place in the bootstrap set - takes it: its driver stops, a cold boot takes it
#      down again before it starts anything from the volume, and `lsdev --enable` removes it. Each row is read by the
#      address the fixture gave it.
#      AND THE MEDIA VOLUME, on the virtio-blk pair's disks: the FAT disk every guest has is turned off too, and the cold
#      boot has nothing behind `vol://media` and no storage instance that failed for want of it; with a second FAT disk beside it that
#      one is served; and once the first is enabled the next cold boot serves the first again. On the ports the disk the
#      firmware starts from is a FAT volume as well, so it is turned off with the first.
#   4. A LIVE BOOT beside a data controller: the volume is in memory, so no disk holds it and the data disk takes the
#      verb. On x86_64 alone: a port boots from the volume's own disk, and there is no medium that copies it to memory.
#   5. THE FALLBACK, which is none by design: the paired volume behind a virtio-scsi controller, which no driver bound
#      before the volume serves. The boot must refuse by name - "selected root volume is missing" - rather than run
#      the system from anything else.
set -euo pipefail
GUEST_GATE_NAME="boot-volume-controllers"
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root/.."
source "$root/tools/guest-gate.sh"

guest_gate_arch "$@"

fail() { guest_gate_fail "$@"; }

bootable="$root/../.build/boot/system-volume-bootable-$GUEST_ARCH.img"
template="$root/../.build/boot/system-volume-$GUEST_ARCH.img"
[[ -f "$bootable" ]] || fail "there is no bootable system volume beside the image - build it:  LIBER_DEVELOPMENT=1 ./build.sh --arch $GUEST_ARCH --kernel-on-volume"
[[ -f "$template" ]] || fail "there is no unpaired system volume to use as the decoy - build it:  LIBER_DEVELOPMENT=1 ./build.sh --arch $GUEST_ARCH --kernel-on-volume"
export NET_NONE=1
# The ports need the emulated boot budget; their boots prove the same effects as x86_64.
served_seconds=150 served_timeout=200 decoy_seconds=120 decoy_timeout=170 refused_seconds=90 refused_timeout=120
if [[ "$GUEST_ARCH" != x86_64 ]]; then
	served_seconds=600 served_timeout=900 decoy_seconds=600 decoy_timeout=900 refused_seconds=600 refused_timeout=900
fi
# ON aarch64 AN AHCI DISK NEEDS FIRMWARE THAT DRIVES ONE. Debian's AAVMF carries no SATA driver, so its loader
# sees no disk behind the controller and the boot runs from the medium instead; `build-aavmf-ahci.sh` builds the
# same firmware with edk2's three. Only the AHCI boots take it - every other boot keeps the firmware it had.
ahci_code="" ahci_vars=""
if [[ "$GUEST_ARCH" == aarch64 ]]; then
	ahci_code="$root/../.build/firmware/AAVMF_CODE.ahci.fd"
	ahci_vars="$root/../.build/firmware/AAVMF_VARS.ahci.fd"
	[[ -f "$ahci_code" && -f "$ahci_vars" ]] || fail "aarch64's AHCI boots need firmware with SATA drivers - build it:  src/tools/build-aavmf-ahci.sh"
fi
boot_through() {
	local bus="$1"
	shift
	if [[ "$bus" == ahci && -n "$ahci_code" ]]; then
		AAVMF_CODE="$ahci_code" AAVMF_VARS="$ahci_vars" guest_gate_run "$@"
	else
		guest_gate_run "$@"
	fi
}
kept="$root/../.build/logs/boot-volume-controllers-$GUEST_ARCH"
mkdir -p "$kept"
keep_evidence() {
	local status=$? name
	for name in nvme-first nvme-second ahci-first ahci-second decoy {nvme,ahci,virtio}-pair-{found,commanded,cold} media-{second,first} live-{found,commanded} fallback guest run driver; do
		[[ ! -f "$guest_gate_work/$name" ]] || cp "$guest_gate_work/$name" "$kept/$name.log"
	done
	guest_gate_cleanup
	return "$status"
}
trap keep_evidence EXIT

expect() {
	local lines="$1" line="$2" why="$3"
	grep -aqF -- "$line" "$lines" || {
		echo "boot-volume-controllers: expected \"$line\" - $why" >&2
		echo "--- guest log ---" >&2
		grep -aE 'loader:|boot:|StorageService|storage:|vol://|driver\.(nvme|ahci|virtio-blk)|bootvol' "$lines" >&2 || cat "$lines" >&2
		exit 1
	}
}

# FROM THE DISK, NOT FROM A COPY OF IT. A volume copied into memory is forgotten by the power-off, so the second boot
# would read back nothing it could have lost.
from_the_disk() {
	local lines="$1"
	if grep -aqF "vol://system is a live copy in memory" "$lines" || ! grep -aqF "boot: the system volume is a paired block volume" "$lines"; then
		fail "$2: the system did not run from the paired disk - a copy of the medium's image in memory proves nothing about the controller"
	fi
}

# `lsblk`'s row for the system volume, as the block driver behind it names its device.
system_device() {
	grep -aoE '^vol://system +[a-z0-9-]+' "$1" | awk '{print $2}' | tail -n 1 || true
}

# ---- 1. per controller: write through it, power off, read it back cold.
for bus in nvme ahci; do
	export SYSTEM_DISK="$bus" RUN_DISK="$guest_gate_work/$bus-system.img"
	export GUEST_GATE_SECONDS="$served_seconds" GUEST_GATE_TIMEOUT="$served_timeout"
	proof="written-through-$bus"
	slept="slept-on-$bus"
	sleep_step="" sleep_read=""
	if [[ "$GUEST_ARCH" == x86_64 ]]; then
		# S3 OFFERED, as the sleep gate offers it; the alarm wakes it with nothing from the host.
		export QEMU_EXTRA="-global ICH9-LPC.disable_s3=0"
		sleep_step=$'\nsleepctl suspend ram 5\nwrite boot-volume-slept.txt '"$slept"
		sleep_read=$'\ncat boot-volume-slept.txt'
	fi
	boot_through "$bus" $'lsblk\nwrite boot-volume-proof.txt '"$proof""$sleep_step"$'\ncat boot-volume-proof.txt\npoweroff' ""
	unset QEMU_EXTRA
	first="$guest_gate_work/$bus-first"
	cp "$GUEST_LINES" "$first"
	from_the_disk "$first" "$bus, first boot"
	expect "$first" "StorageService: online (vol://system)" "the system volume must be served from the $bus disk"
	device="$(system_device "$first")"
	[[ "$device" == "$bus" ]] || fail "$bus, first boot: lsblk named '${device:-nothing}' as the device under vol://system"
	echo "boot-volume-controllers: $bus: vol://system served from the paired disk, and lsblk names $bus as its device"
	expect "$first" "wrote vol://system/boot-volume-proof.txt" "the file must be written to the system volume"
	if [[ "$GUEST_ARCH" == x86_64 ]]; then
		expect "$first" "sleep: resumed (the RTC alarm" "the machine must sleep to RAM on the $bus disk and wake on its alarm"
		expect "$first" "wrote vol://system/boot-volume-slept.txt" "the $bus disk must take a write after a sleep that took its power"
		echo "boot-volume-controllers: $bus: slept to RAM, woke on its alarm, and took a write after it"
	fi
	boot_through "$bus" $'lsblk\ncat boot-volume-proof.txt'"$sleep_read"$'\npoweroff' ""
	second="$guest_gate_work/$bus-second"
	cp "$GUEST_LINES" "$second"
	from_the_disk "$second" "$bus, second boot"
	device="$(system_device "$second")"
	[[ "$device" == "$bus" ]] || fail "$bus, second boot: lsblk named '${device:-nothing}' as the device under vol://system"
	# THE LINE ALONE, which only `cat` prints: the typed command echoes the text after its own name.
	grep -aqxF -- "$proof"$'\r' "$second" || grep -aqxF -- "$proof" "$second" || fail "$bus, second boot: the file written through $bus before the power-off did not read back"
	if [[ "$GUEST_ARCH" == x86_64 ]]; then
		grep -aqxF -- "$slept"$'\r' "$second" || grep -aqxF -- "$slept" "$second" || fail "$bus, second boot: the file written after the sleep did not read back"
	fi
	echo "boot-volume-controllers: $bus: the files written in the first boot read back after a cold reboot"
done

# HOW A VIRTIO DISK IS ATTACHED TO A MACHINE THAT TRANSLATES, which every guest gate's is. A virtio device that is not
# told to go through the controller takes the driver's addresses for the machine's own: it comes online, because its
# configuration is not DMA, and not one of its requests ever completes.
behind_the_iommu="disable-legacy=on,iommu_platform=on"

# ---- 2. the decoy: an unpaired LiberFS volume on virtio-blk beside the paired one on NVMe.
cp --reflink=auto "$template" "$guest_gate_work/decoy.img"
export SYSTEM_DISK=nvme RUN_DISK="$guest_gate_work/decoy-system.img"
export QEMU_EXTRA="-drive file=$guest_gate_work/decoy.img,if=none,id=decoy,format=raw -device virtio-blk-pci,drive=decoy,$behind_the_iommu"
export GUEST_GATE_SECONDS="$decoy_seconds" GUEST_GATE_TIMEOUT="$decoy_timeout"
guest_gate_run $'lsblk\npoweroff' ""
unset QEMU_EXTRA
decoy="$guest_gate_work/decoy"
cp "$GUEST_LINES" "$decoy"
from_the_disk "$decoy" "decoy"
if grep -aqF "selected root volume is ambiguous" "$decoy"; then
	fail "decoy: two LiberFS volumes were read as one choice - the pairing uuid must tell them apart"
fi
device="$(system_device "$decoy")"
[[ "$device" == nvme ]] || fail "decoy: lsblk named '${device:-nothing}' under vol://system, and the paired volume is on NVMe"
echo "boot-volume-controllers: the paired volume on NVMe was chosen over an unpaired LiberFS volume on virtio-blk"

# ---- 3. two controllers of one kind: the device the volume is on refuses the operator, and its twin does not.

# One field of the binding at 00:SLOT.0, out of the listing that follows the line MARK in the log.
binding() {
	python3 - "$1" "$2" "$3" "$4" <<'PY'
import re, sys
log, mark, slot, field = sys.argv[1], sys.argv[2], int(sys.argv[3], 0), sys.argv[4]
listed = False
for raw in open(log, "rb"):
	line = re.sub(rb"\x1b\[[0-9;?]*[A-Za-z]", b"", raw).decode("utf-8", "replace").strip()
	if line == mark:
		listed = True
	elif listed and line.startswith("{index=") and f", bus=0, dev={slot}, func=0, " in line and ", artifact=" in line:
		print(re.search(r"[{ ]" + field + r"=([^,}]*)", line)[1])
		sys.exit(0)
sys.exit(f"no binding for 00:{slot:02x}.0 after '{mark}'")
PY
}

# Whether COMMAND, as typed at the prompt, was answered with the line EXPECTED before the next prompt.
answered() {
	python3 - "$1" "$2" "$3" <<'PY'
import re, sys
log, command, expected = sys.argv[1:]
typed = False
for raw in open(log, "rb"):
	line = re.sub(rb"\x1b\[[0-9;?]*[A-Za-z]", b"", raw).decode("utf-8", "replace").strip()
	# The echo stands on the prompt's line or on one of its own: the harness notes what it sent in between.
	if line in (command, "vol://system> " + command):
		typed = True
	elif line.startswith("vol://system>"):
		typed = False
	elif typed and line == expected:
		sys.exit(0)
sys.exit(1)
PY
}

refusal="this device holds or may hold the system volume, so it takes no policy"
# `-device` for a data disk of the kind BUS at 00:SLOT.0, as the harness attaches the system disk of that kind.
data_disk() {
	local bus="$1" slot="$2" file="$3"
	local place="bus=pcie.0,addr=$slot"
	case "$bus" in
	nvme) echo "-drive file=$file,if=none,id=data,format=raw -device nvme,drive=data,serial=libersystem-data,$place" ;;
	ahci) echo "-drive file=$file,if=none,id=data,format=raw -device ahci,id=datasata,$place -device ide-hd,drive=data,bus=datasata.0" ;;
	virtio) echo "-drive file=$file,if=none,id=data,format=raw -device virtio-blk-pci,drive=data,$place,$behind_the_iommu" ;;
	esac
}

# A binding as the listing after MARK must show it: `online` and publishing its disk, or `disabled` and publishing
# nothing.
expect_binding() {
	local lines="$1" mark="$2" slot="$3" state="$4" why="$5" found providers
	found="$(binding "$lines" "$mark" "$slot" state)" || fail "$why: the listing has no row for the device at $slot"
	providers="$(binding "$lines" "$mark" "$slot" providers)"
	[[ "$found" == "$state" ]] || fail "$why: the device at $slot is '$found', not '$state'"
	if [[ "$state" == online ]]; then
		[[ "$providers" -ge 1 ]] || fail "$why: the device at $slot is online and publishes nothing"
	else
		[[ "$providers" == 0 ]] || fail "$why: the device at $slot is $state and still publishes $providers provider(s)"
	fi
}

# The slot of the disk `vol://media` is on, out of the listing after MARK: the first block device the harness attached
# beside the system disk, so the first in the table that is at neither of the pair's addresses.
media_disk_slot() {
	python3 - "$@" <<'PY'
import re, sys
log, mark, *pair = sys.argv[1:]
listed = False
for raw in open(log, "rb"):
	line = re.sub(rb"\x1b\[[0-9;?]*[A-Za-z]", b"", raw).decode("utf-8", "replace").strip()
	if line == mark:
		listed = True
	elif listed and line.startswith("{index=") and ", type=block," in line:
		slot = int(re.search(r", bus=0, dev=(\d+), func=0,", line)[1])
		if slot not in [int(address, 0) for address in pair]:
			print(slot)
			sys.exit(0)
sys.exit(f"no block device beside the pair after '{mark}'")
PY
}

# A FAT DISK WITH A NAME OF ITS OWN: one file no other volume of the guest has.
second_media="$guest_gate_work/second-media.img"
second_text="the second FAT disk"
truncate -s 16M "$second_media"
printf '%s\n' "$second_text" >"$guest_gate_work/second.txt"
mformat -i "$second_media" -F :: && mcopy -i "$second_media" "$guest_gate_work/second.txt" ::second.txt || fail "the second FAT disk could not be made"
first_text="$(head -n 1 "$root/volume/hello.txt")"

# WHAT IS STORED IS APPLIED BEFORE THE VOLUME'S DRIVERS ARE STARTED: the line that says a disk was turned off, ahead of
# the first of them.
before_the_volume_drivers() {
	local lines="$1" why="$2"
	awk '
		/is disabled in stored policy; it is taken down before the drivers on the volume are started/ { decided = 1 }
		/^(userspace: )?driver\.(virtio-(console|scsi|input|gpu|snd|net)|xhci): online/ && !decided { exit 1 }
		END { exit decided ? 0 : 1 }
	' "$lines" || fail "$why: the stored disable was not applied before the drivers on the volume were started"
}

export GUEST_GATE_SECONDS="$served_seconds" GUEST_GATE_TIMEOUT="$served_timeout"
for bus in nvme ahci virtio; do
	# THE PAIRED DISK AT THE HIGHER ADDRESS on two of the three, so it is the later probe there and the earlier one on
	# the third.
	system_slot=0x18 data_slot=0x17 name="$bus"
	[[ "$bus" != ahci ]] || system_slot=0x17 data_slot=0x18
	[[ "$bus" != virtio ]] || name=virtio-blk
	cp --reflink=auto "$template" "$guest_gate_work/$bus-data.img"
	export SYSTEM_DISK="$bus" SYSTEM_DISK_ADDR="$system_slot" RUN_DISK="$guest_gate_work/$bus-pair.img"
	QEMU_EXTRA="$(data_disk "$bus" "$data_slot" "$guest_gate_work/$bus-data.img")"
	export QEMU_EXTRA
	key="device.policy.0.$((data_slot)).0"
	proof="kept-beside-$bus"
	# THE FIRMWARE'S DISK ON A PORT IS THE NEXT FAT VOLUME `vol://media` WOULD GO ON TO, so the media case knows it by an
	# address of its own.
	firmware_slot=""
	if [[ "$bus" == virtio && "$GUEST_ARCH" != x86_64 ]]; then
		firmware_slot=0x19
		export ESP_DISK_ADDR="$firmware_slot"
	fi

	# WHICH ROW EACH DEVICE IS, from a boot of its own: the verbs take a row of the kernel's table.
	boot_through "$bus" $'lsblk\necho pair-found\nlsdev\nwrite boot-volume-pair.txt '"$proof"$'\npoweroff' ""
	found="$guest_gate_work/$bus-pair-found"
	cp "$GUEST_LINES" "$found"
	from_the_disk "$found" "$bus pair, first boot"
	device="$(system_device "$found")"
	[[ "$device" == "$name" ]] || fail "$bus pair: lsblk named '${device:-nothing}' as the device under vol://system"
	expect "$found" "DeviceManager: the system volume is on 0.$((system_slot)).0; that device refuses policy" "DeviceManager must be told which of the two disks the volume is on"
	expect_binding "$found" pair-found "$system_slot" online "$bus pair, first boot"
	expect_binding "$found" pair-found "$data_slot" online "$bus pair, first boot"
	# A DISK NOTHING WAS EVER STORED ON says so once, and every device is started.
	[[ "$(grep -acF "DeviceManager: no device policy is stored on this volume; every device is started" "$found")" == 1 ]] || fail "$bus pair, first boot: a volume with no stored tree must be named once"
	expect "$found" "wrote vol://system/boot-volume-pair.txt" "the file must be written to the system volume"
	system_row="$(binding "$found" pair-found "$system_slot" index)"
	data_row="$(binding "$found" pair-found "$data_slot" index)"
	media_disable="" media_read=""
	if [[ "$bus" == virtio ]]; then
		media_slot="$(media_disk_slot "$found" pair-found "$system_slot" "$data_slot")" || fail "$bus pair: the first boot lists no disk for vol://media"
		media_row="$(binding "$found" pair-found "$media_slot" index)"
		media_disable=$'\nlsdev --disable '"$media_row"
		if [[ -n "$firmware_slot" ]]; then
			firmware_row="$(binding "$found" pair-found "$firmware_slot" index)"
			media_disable+=$'\nlsdev --disable '"$firmware_row"
		fi
		media_read=$'\ncat vol://media/hello.txt'
	fi

	boot_through "$bus" $'echo pair-before\nlsdev'"$media_read"$'\nlsdev --disable '"$system_row"$'\nlsdev --disable '"$data_row""$media_disable"$'\ncat boot-volume-pair.txt\necho pair-disabled\nlsdev\nconfig '"$key"$'\npoweroff' ""
	commanded="$guest_gate_work/$bus-pair-commanded"
	cp "$GUEST_LINES" "$commanded"
	from_the_disk "$commanded" "$bus pair, second boot"
	[[ "$(binding "$commanded" pair-before "$system_slot" index)" == "$system_row" && "$(binding "$commanded" pair-before "$data_slot" index)" == "$data_row" ]] || fail "$bus pair: the two devices are not the rows the first boot listed them at, so the verbs reached other devices"
	expect_binding "$commanded" pair-before "$data_slot" online "$bus pair, before the disable"
	answered "$commanded" "lsdev --disable $system_row" "$refusal" || fail "$bus pair: disabling the device the system volume is on was not refused with \"$refusal\""
	answered "$commanded" "lsdev --disable $data_row" accepted || fail "$bus pair: the data disk's controller did not take the disable"
	expect "$commanded" "DeviceManager: $name stopped cleanly: an operator disabled it" "the data disk must complete the flush its stop certifies"
	! grep -aqF "no clean stop is claimed for it" "$commanded" || fail "$bus pair: a disk did not complete the flush its stop requires"
	answered "$commanded" "cat boot-volume-pair.txt" "$proof" || fail "$bus pair: the file on the system volume did not read back beside a disabled data disk"
	expect_binding "$commanded" pair-disabled "$system_slot" online "$bus pair, after the disable"
	expect_binding "$commanded" pair-disabled "$data_slot" disabled "$bus pair, after the disable"
	answered "$commanded" "config $key" disabled || fail "$bus pair: $key does not hold the disable"
	echo "boot-volume-controllers: $bus pair: the device under vol://system refused the disable, and its twin took it and stopped"
	if [[ "$bus" == virtio ]]; then
		answered "$commanded" "cat vol://media/hello.txt" "$first_text" || fail "media: the FAT disk every guest has did not serve vol://media before the disable"
		[[ "$(binding "$commanded" pair-before "$media_slot" index)" == "$media_row" ]] || fail "media: its controller is not the row the first boot listed it at"
		answered "$commanded" "lsdev --disable $media_row" accepted || fail "media: its controller did not take the disable"
		expect_binding "$commanded" pair-disabled "$media_slot" disabled "media, after the disable"
		if [[ -n "$firmware_slot" ]]; then
			answered "$commanded" "lsdev --disable $firmware_row" accepted || fail "media: the firmware's disk did not take the disable"
			expect_binding "$commanded" pair-disabled "$firmware_slot" disabled "media, the firmware's disk after the disable"
		fi
	fi

	# COLD, on the same two disks. Both are bound before there is a volume to read the preference from, and the data disk's
	# is taken down as soon as there is.
	boot_through "$bus" $'echo pair-cold\nlsdev'"$media_read"$'\nlsblk\nconfig '"$key"$'\ncat boot-volume-pair.txt\nlsdev --enable '"$data_row"$'\nconfig '"$key"$'\necho pair-config\nconfig\npoweroff' ""
	cold="$guest_gate_work/$bus-pair-cold"
	cp "$GUEST_LINES" "$cold"
	from_the_disk "$cold" "$bus pair, cold boot"
	expect_binding "$cold" pair-cold "$system_slot" online "$bus pair, cold boot"
	expect_binding "$cold" pair-cold "$data_slot" disabled "$bus pair, cold boot"
	before_the_volume_drivers "$cold" "$bus pair, cold boot"
	! grep -aqF "no clean stop is claimed for it" "$cold" || fail "$bus pair, cold boot: a disk did not complete the flush its stop requires"
	if [[ "$bus" == virtio ]]; then
		expect_binding "$cold" pair-cold "$media_slot" disabled "media, cold boot"
		[[ -z "$firmware_slot" ]] || expect_binding "$cold" pair-cold "$firmware_slot" disabled "media, the firmware's disk in the cold boot"
		! answered "$cold" "cat vol://media/hello.txt" "$first_text" || fail "media: the disabled disk still served vol://media in the cold boot"
		# ITS INSTANCE COMES UP EITHER WAY, and says it has no disk by the row `lsblk` gives it.
		grep -aqE "^vol://media +- +- +-" "$cold" || fail "media: with its one disk turned off, lsblk still names something behind vol://media"
		! grep -aqE "storage_[a-z]+.*(failed|did not|timed out)" "$cold" || fail "media: a storage instance failed for want of a disk: $(grep -m 1 -aE "storage_[a-z]+.*(failed|did not|timed out)" "$cold")"
		echo "boot-volume-controllers: media: with its one FAT disk turned off, the cold boot has nothing behind vol://media and no storage instance failed"
	fi
	answered "$cold" "config $key" disabled || fail "$bus pair: $key did not survive the power-off"
	answered "$cold" "cat boot-volume-pair.txt" "$proof" || fail "$bus pair: the file on the system volume did not read back after the power-off"
	[[ "$(binding "$cold" pair-cold "$data_slot" index)" == "$data_row" ]] || fail "$bus pair: the data disk is not the row the first boot listed it at"
	answered "$cold" "lsdev --enable $data_row" accepted || fail "$bus pair: the data disk's controller did not take the enable"
	answered "$cold" "config $key" "config: no such key $key" || fail "$bus pair: $key is still held after the enable"
	# ConfigService STILL ANSWERS, so the missing key is a removal and not a service that is gone.
	sed -n '/^pair-config\r\{0,1\}$/,$p' "$cold" >"$guest_gate_work/$bus-pair-config"
	grep -aqF "{key=" "$guest_gate_work/$bus-pair-config" || fail "$bus pair: ConfigService listed nothing after the enable"
	! grep -aqF "key=$key," "$guest_gate_work/$bus-pair-config" || fail "$bus pair: ConfigService still lists $key"
	echo "boot-volume-controllers: $bus pair: the disable was kept over a power-off and held in the cold boot, and the enable removed it"
done

# ---- 3b. a second FAT disk, on the last pair's system disk, whose own FAT disk is still turned off.
QEMU_EXTRA="$(data_disk virtio "$data_slot" "$second_media")"
guest_gate_run $'echo media-second\nlsdev\ncat vol://media/second.txt\ncat boot-volume-pair.txt\nlsdev --enable '"$media_row"$'\npoweroff' ""
media="$guest_gate_work/media-second"
cp "$GUEST_LINES" "$media"
from_the_disk "$media" "media, second disk"
expect_binding "$media" media-second "$system_slot" online "media, second disk"
expect_binding "$media" media-second "$media_slot" disabled "media, second disk"
expect_binding "$media" media-second "$data_slot" online "media, second disk"
answered "$media" "cat vol://media/second.txt" "$second_text" || fail "media: with the first FAT disk turned off, vol://media must be the second"
answered "$media" "cat boot-volume-pair.txt" "$proof" || fail "media: the file on the system volume did not read back beside the second FAT disk"
[[ "$(binding "$media" media-second "$media_slot" index)" == "$media_row" ]] || fail "media: the first FAT disk's controller is not the row the first boot listed it at"
answered "$media" "lsdev --enable $media_row" accepted || fail "media: the first FAT disk's controller did not take the enable"

guest_gate_run $'echo media-first\nlsdev\ncat vol://media/hello.txt\ncat boot-volume-pair.txt\npoweroff' ""
media="$guest_gate_work/media-first"
cp "$GUEST_LINES" "$media"
from_the_disk "$media" "media, enabled again"
expect_binding "$media" media-first "$media_slot" online "media, enabled again"
expect_binding "$media" media-first "$data_slot" online "media, enabled again"
answered "$media" "cat vol://media/hello.txt" "$first_text" || fail "media: with both FAT disks on, vol://media must be the first again"
answered "$media" "cat boot-volume-pair.txt" "$proof" || fail "media: the file on the system volume did not read back with both FAT disks on"
echo "boot-volume-controllers: media: a second FAT disk served vol://media while the first was turned off, and the first again once it was enabled"
unset SYSTEM_DISK SYSTEM_DISK_ADDR ESP_DISK_ADDR RUN_DISK QEMU_EXTRA

# ---- 4. a live boot: the volume is in memory, and a data disk takes the verb.
live_said=""
if [[ "$GUEST_ARCH" == x86_64 ]]; then
	cp --reflink=auto "$template" "$guest_gate_work/live-data.img"
	QEMU_EXTRA="$(data_disk nvme 0x18 "$guest_gate_work/live-data.img")"
	export QEMU_EXTRA
	guest_gate_run $'echo live-found\nlsdev\npoweroff' ""
	live="$guest_gate_work/live-found"
	cp "$GUEST_LINES" "$live"
	expect "$live" "vol://system is a live copy in memory" "the medium's own image must be what this boot runs from"
	expect "$live" "DeviceManager: the system volume is in memory; no disk is protected" "DeviceManager must be told that no disk holds the volume"
	expect_binding "$live" live-found 0x18 online "live, first boot"
	row="$(binding "$live" live-found 0x18 index)"
	guest_gate_run $'echo live-before\nlsdev\nlsdev --disable '"$row"$'\nlsblk\necho live-disabled\nlsdev\npoweroff' ""
	unset QEMU_EXTRA
	live="$guest_gate_work/live-commanded"
	cp "$GUEST_LINES" "$live"
	expect "$live" "DeviceManager: the system volume is in memory; no disk is protected" "DeviceManager must be told that no disk holds the volume"
	[[ "$(binding "$live" live-before 0x18 index)" == "$row" ]] || fail "live: the data disk is not the row the first boot listed it at"
	answered "$live" "lsdev --disable $row" accepted || fail "live: a data disk's controller must take the disable where the volume is in memory"
	expect_binding "$live" live-disabled 0x18 disabled "live, after the disable"
	echo "boot-volume-controllers: live: the volume is in memory, and the data disk's controller took the disable"
	live_said=" no disk refusing it where the volume is in memory;"
else
	echo "boot-volume-controllers: live: NOT ASKED on $GUEST_ARCH - there is no live medium for it"
fi

# ---- 5. the fallback: the paired volume where no driver bound before it can reach it.
export SYSTEM_DISK=virtio-scsi RUN_DISK="$guest_gate_work/scsi-system.img"
export GUEST_GATE_SECONDS="$refused_seconds" GUEST_GATE_TIMEOUT="$refused_timeout"
guest_gate_run $'lsblk' ""
fallback="$guest_gate_work/fallback"
cp "$GUEST_LINES" "$fallback"
# ON riscv64 THE REFUSAL COMES ONE STEP EARLIER, and by a name of its own. U-Boot drives no virtio-scsi,
# so the loader never sees the paired volume, promotes none and boots the medium's own kernel; StorageService
# then refuses to serve any disk as the system volume. Elsewhere the firmware reads the volume, the loader
# promotes it, and no bootstrap driver reaches it.
if [[ "$GUEST_ARCH" == riscv64 ]]; then
	expect "$fallback" "loader: no LiberFS volume on any block device" "the firmware drives no virtio-scsi, so the loader must find no volume to promote"
	expect "$fallback" "StorageService: the loader promoted no block volume for this boot - refusing to serve one as the system volume" "a boot whose loader promoted no volume must serve none as the system volume"
else
	expect "$fallback" "StorageService: selected root volume is missing; refused" "a paired volume no bootstrap driver reaches must be refused by name"
fi
if grep -aqF "StorageService: online (vol://system)" "$fallback"; then
	fail "fallback: vol://system came online from a disk the medium is not paired with"
fi
echo "boot-volume-controllers: the paired volume behind virtio-scsi was refused by name, and nothing else was served as vol://system"

echo "boot-volume-controllers: PASS on $GUEST_ARCH - the system volume served, written, and read back after a cold reboot through NVMe and through AHCI with lsblk naming each; chosen by its pairing over a decoy; the device it is on refusing policy while its twin takes it and stays off over a cold boot, for NVMe, AHCI and virtio-blk; a disk turned off left out of vol://media;$live_said refused by name where no driver bound before it reaches it"
