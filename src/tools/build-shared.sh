#!/usr/bin/env bash
set -euo pipefail

# EVERY ORDERING THIS SCRIPT PRODUCES IS A BYTE ORDERING.
#
# The identity record it writes lists providers in ascending order, and a launch READS that order:
# `parse_identity` refuses a record whose provider lines are not strictly ascending, because that is
# what makes a duplicate impossible to express. `sort` under a UTF-8 locale is not that ordering - it
# folds punctuation away at the first level, so `render3d` sorts BEFORE `render-math` while the byte
# comparison a launch performs puts `render-math` first (`-` is 0x2d, `3` is 0x33). A library built
# against both was staged with a record no launch would read, and the program that needed it was
# refused with every provider present and every digest agreeing.
#
# Every other producer of these records - `mkpackages`, `foreign-audit-link.py` - already sorts by
# bytes, because that is what their languages' `sort` does. This makes the shell agree with them.
export LC_ALL=C

verbose="${LIBER_VERBOSE:-0}"
if [[ "${1:-}" == "--verbose" ]]; then
	verbose=1
	shift
fi
# The rebuild switch, as a FLAG as well as an environment variable.
#
# It is read from the environment because three scripts and two `just` recipes pass it down a
# process tree, which is what an environment variable is for. It is also a flag because a person
# typing a command should not have to know that: `--rebuild` is discoverable from the usage line,
# and `LIBER_IMAGE_REBUILD=1` in front of a command is not.
force_rebuild_flag=0
if [[ "${1:-}" == "--rebuild" ]]; then
	force_rebuild_flag=1
	shift
fi
explain=0
if [[ "${1:-}" == "--explain" ]]; then
	explain=1
	shift
fi
selected_artifact=""
selected_kind=""
# `--verify-staged <target>`: answer the staged-tree question and nothing else.
#
# The check below runs at the end of every library phase, where it belongs. It is reachable on its
# own too because the state it looks for is one a person meets after an interrupted or partial build
# - the moment when running a full build is the very thing they are trying to avoid - and because a
# check nobody can run against a tree by hand is one nobody can show working.
if [[ "${1:-}" == "--verify-staged" ]]; then
	verify_staged_only="${2:-}"
	if [[ -z "$verify_staged_only" ]]; then
		echo "usage: $0 --verify-staged <target>" >&2
		exit 2
	fi
	shift 2
	set -- "$verify_staged_only"
fi
# `--public-arch <target>`: answer the triple-to-public-name mapping and nothing else, so the gate
# that asserts all three mappings asks THIS function rather than keeping a second copy of it.
if [[ "${1:-}" == "--public-arch" ]]; then
	public_arch_only="${2:-}"
	if [[ -z "$public_arch_only" ]]; then
		echo "usage: $0 --public-arch <target>" >&2
		exit 2
	fi
	shift 2
	set -- "$public_arch_only"
fi
if [[ "${1:-}" == "--artifact" ]]; then
	selected_artifact="${2:-}"
	if [[ -z "$selected_artifact" ]]; then
		echo "usage: $0 [--verbose] [--explain] [--rebuild] [--artifact <artifact>] <target> <crate>..." >&2
		exit 2
	fi
	shift 2
	case "$selected_artifact" in
	*.lsexe)
		selected_artifact="${selected_artifact%.lsexe}"
		selected_kind="program"
		;;
	*.lslib)
		selected_artifact="${selected_artifact%.lslib}"
		selected_kind="library"
		;;
	esac
fi
# `--verify-staged` and `--public-arch` name a target and no crates: they compile nothing, so a crate
# list would be a list of things they do not read.
if [[ -z "${verify_staged_only:-}" && -z "${public_arch_only:-}" ]] && { [[ -z "$selected_artifact" && $# -lt 2 ]] || [[ -n "$selected_artifact" && $# -lt 1 ]]; }; then
	echo "usage: $0 [--verbose] [--explain] [--rebuild] [--artifact <artifact>] <target> <crate>..." >&2
	exit 2
fi
if [[ "$verbose" != 0 && "$verbose" != 1 ]]; then
	echo "build-shared: LIBER_VERBOSE must be 0 or 1" >&2
	exit 2
fi

verbose_log() {
	if [[ "$verbose" == 1 ]]; then echo "$*"; fi
}

# Machine-readable phase events, in the format the kernel test driver and the QEMU runner
# already emit: one host-nanosecond timestamp, a phase and an event, appended to the file the
# caller names in `LIBER_TIMING_LOG`. Costed in whole seconds the summary line cannot answer
# where a three-second build went, and a reader that has to parse prose is a reader that stops
# being run. Per-unit events carry their own decision, so what was compiled and what was reused
# is a fact in the record rather than an inference from the totals.
#
# A unit event is `<kind>:<hit|miss>:<name>` and marks the DECISION, not the work: a miss is
# emitted where the cache is found wanting, before the compile it causes. Timing the work is
# what the surrounding phase boundaries are for, and naming these after the work would put a
# `built` event before the building - which is what the first version of them did.
timing_event() {
	if [[ -n "${LIBER_TIMING_LOG:-}" ]]; then printf '%s\t%s\t%s\n' "$(date +%s%N)" "$1" "$2" >>"$LIBER_TIMING_LOG"; fi
}

# THE PREREQUISITES, NAMED, AND BEFORE ANYTHING USES THEM.
#
# Each of these was a bare `command -v tool >/dev/null` further down, which under `set -e` exits
# with status 1 and prints NOTHING - so a build on a machine without `jq` produced one line,
# "status=1", and nothing else. That reads as "the build is broken" when it means "this machine is
# missing a package", and the two want completely different answers.
#
# They are checked TOGETHER and reported together, because a machine missing one of them is usually
# missing several from the same package, and finding them one build at a time is the shape of the
# problem this replaces. And they are checked FIRST, before the manifest is read, because the
# manifest is read with `jq` and `find`: a check that runs after the tools are used reports the
# missing tool underneath the errors of everything that already tried to use it.
missing_tools=""
for tool in awk find flock jq sed sha256sum stat llvm-ar llvm-mc llvm-objcopy llvm-readelf llvm-strip; do
	command -v "$tool" >/dev/null 2>&1 || missing_tools+=" $tool"
done
if [[ -n "$missing_tools" ]]; then
	echo "build-shared: required tools not found:$missing_tools" >&2
	echo "build-shared: the llvm-* tools come with LLVM (Debian/Ubuntu: llvm); everything else is coreutils, jq or util-linux" >&2
	exit 1
fi

target="$1"
shift
root="$(cd "$(dirname "$0")/.." && pwd)"
build_root="$root/../.build"

manifest_json="$("$root/tools/system-manifest.sh" export-json)"
manifest_digest="$(sha256sum <<<"$manifest_json" | awk '{print $1}')"
if [[ -n "$selected_artifact" ]]; then
	if [[ -z "$selected_kind" ]]; then
		# Test the fields directly rather than through `select`. A `select` that rejects emits
		# nothing, and an `if` whose condition emits nothing produces nothing at all, so the
		# `elif` was unreachable and every library resolved as unknown. Indexing a missing
		# program yields null, which compares false and leaves exactly one boolean.
		selected_kind="$(jq -r --arg artifact "$selected_artifact" '
			if (.programs[$artifact].linkage == "dynamic" and .programs[$artifact].stage == "volume") then "program"
			elif .libraries[$artifact] then "library"
			else empty
			end
		' <<<"$manifest_json")"
	elif ! jq -e --arg artifact "$selected_artifact" --arg kind "$selected_kind" '
		if $kind == "program" then
			.programs[$artifact] | select(.linkage == "dynamic" and .stage == "volume")
		else
			.libraries[$artifact]
		end
	' <<<"$manifest_json" >/dev/null; then
		selected_kind=""
	fi
	if [[ -z "$selected_kind" ]]; then
		echo "build-shared: unknown dynamic volume artifact '$selected_artifact'" >&2
		exit 2
	fi
	mapfile -t selected_specs < <(jq -r --arg artifact "$selected_artifact" --arg kind "$selected_kind" '
		def dependencies($root; $name):
			($root.libraries[$name].providers[]? | dependencies($root; .)), $name;
		def depends_on($root; $name; $wanted):
			any($root.libraries[$name].providers[]?;
				. == $wanted or depends_on($root; .; $wanted));
		. as $root |
		(if $kind == "program" then
			($root.programs[$artifact].providers[] | dependencies($root; .))
		else
			(($root.libraries | keys[] as $name |
				select($name == $artifact or depends_on($root; $name; $artifact)) |
				dependencies($root; $name)),
			($root.programs[] |
				select(.linkage == "dynamic" and .stage == "volume") |
				select(any(.providers[]?; depends_on($root; .; $artifact))) |
				.providers[] | dependencies($root; .)))
		end) as $name |
		"\($name)=\($root.libraries[$name].owner)"
	' <<<"$manifest_json" | awk '!seen[$0]++')
	mapfile -t selected_programs < <(jq -r --arg artifact "$selected_artifact" --arg kind "$selected_kind" '
		def depends_on($root; $name; $wanted):
			$name == $wanted or any($root.libraries[$name].providers[]?;
				depends_on($root; .; $wanted));
		. as $root | .programs[] |
		select(.linkage == "dynamic" and .stage == "volume" and .name != "dyn_probe") |
		select(($kind == "program" and .name == $artifact) or
			($kind == "library" and any(.providers[]?; depends_on($root; .; $artifact)))) |
		.name
	' <<<"$manifest_json" | sort -u)
	set -- "${selected_specs[@]}"
fi
declare -A source_owners=()
declare -A source_paths=()
declare -A library_rows=()
declare -A library_destinations=()
declare -A program_destinations=()
declare -A program_owners=()
while IFS=$'\t' read -r record_kind name owner destination features producer objects patches licence providers; do
	case "$record_kind" in
	source)
		source_owners[$name]="$owner"
		source_paths[$owner]="$name"
		;;
	library)
		library_rows[$name]="library"$'\t'"$name"$'\t'"$owner"$'\t'"volume"$'\t'"$destination"$'\t'"$features"$'\t'"$producer"$'\t'"$objects"$'\t'"$patches"$'\t'"$licence"$'\t'"$providers"
		library_destinations[$name]="$destination"
		;;
	program)
		program_owners[$name]="$owner"
		program_destinations[$name]="$destination"
		;;
	esac
done < <(jq -r '
	(.sources[] | ["source", .owner, .path, "", "", "", "", "", "", ""]),
	(.libraries[] | ["library", .name, .owner, .destination,
		(if (.features | length) == 0 then "-" else (.features | join(",")) end),
		.producer,
		(if (.objects | length) == 0 then "-" else (.objects | join(",")) end),
		(if (.patches | length) == 0 then "-" else (.patches | join(",")) end),
		.licence,
		(.providers | join(" "))]),
	(.programs[] | ["program", .name, .owner, .destination, "", "", "", "", "", ""]) |
	@tsv
' <<<"$manifest_json")
requested_arguments=("$@")
artifact_output_root="$build_root/image/$target"
provider_output_dir="$artifact_output_root"
artifact_log_dir="$artifact_output_root/logs"
# THE COMPILER'S OWN STACK, SIZED WITH HEADROOM RATHER THAN TO THE DEEPEST PATH MEASURED SO FAR.
#
# 64 MiB was the number rustc printed the last time it crashed here, and it crashed again - a SIGSEGV
# compiling `config_service` for aarch64 in the shared-image build. Raising it to whatever the latest
# crash advises is fitting the budget to the failure; this is four times the deepest path that has
# ever been observed in this tree, and it matches `test-kernel.sh`, so the two build paths no longer
# hold different opinions about the same compiler.
#
# The cost is address space and not memory: a thread stack is committed page by page as it is used, so
# an oversized bound costs nothing on the builds that do not need it, while an undersized one costs a
# SIGSEGV in whatever happens to compile next.
rust_min_stack="${RUST_MIN_STACK:-268435456}"
force_rebuild="${LIBER_IMAGE_REBUILD:-0}"
if [[ "$force_rebuild_flag" == 1 ]]; then
	force_rebuild=1
	# EXPORTED, so the scripts this one calls rebuild too. `build-exe-start.sh` reads the same
	# variable, and a rebuild that skipped it would leave one cached object in an otherwise fresh
	# image - which is the kind of half-rebuild that makes the next failure impossible to place.
	export LIBER_IMAGE_REBUILD=1
fi
artifact_cache_dir="$build_root/cache/$target"
# One place for every scratch file a build makes. Apart from the outputs, so a leak shows up as
# a directory that should have been empty rather than as litter among the artifacts, and so a
# sweep can be written without keeping a list of patterns true.
build_scratch="$build_root/tmp"

# The name `./build.sh --arch` accepts, from a target triple.
#
# CUTTING AT THE FIRST DASH IS NOT THE MAPPING. It happens to be right for two of the three targets
# and wrong for the one whose triple carries an extension: `riscv64gc-unknown-none-elf` became
# `--arch riscv64gc`, so the one message printed to somebody whose build just failed named a command
# that fails differently.
public_arch() {
	case "$1" in
	x86_64-*) echo "x86_64" ;;
	aarch64-*) echo "aarch64" ;;
	riscv64gc-*) echo "riscv64" ;;
	*) echo "${1%%-*}" ;;
	esac
}

# The sha256 of the identity record inside a staged ELF - the same number a consumer records for it.
# The note is a 20-byte ELF note header (namesz, descsz, type, "LIBER\0\0\0") followed by the record
# and its padding, so the record is `descsz` bytes at offset 20.
#
# EVERY FIELD OF THE HEADER IS CHECKED, not just the one that is used. `descsz` was read and required
# to be non-zero and nothing else was looked at - so a note whose declared length ran past the
# section it came out of was hashed as whatever bytes happened to follow, and a note that was not
# this note's format at all was hashed as if it were. A digest computed off a header nobody validated
# is a number, not an identity.
# The identity note's type field: `LIBER_IDENTITY_NOTE_TYPE` in `bootproto::elf`, which is where the
# packager's own reader gets it. That reader also checks the exact padded length and that the padding
# is zero; this one does not, and does not need to - the packager asserts those independently on
# every artifact, and a trailing byte cannot change a digest taken over exactly `descsz` bytes.
IDENTITY_NOTE_TYPE=1

staged_identity_digest() {
	llvm-objcopy --dump-section .note.liber.identity="$2" "$1" /dev/null 2>/dev/null || return 1
	note_identity_digest "$2"
}

# The same, of a note already dumped to a file.
note_identity_digest() {
	local note="$1" len namesz name section_len note_type
	section_len="$(stat -c%s "$note")"
	# A note shorter than its own header is not a note.
	[[ "$section_len" -ge 20 ]] || return 1
	namesz="$(od -An -tu4 -j0 -N4 "$note" | tr -d ' ')"
	len="$(od -An -tu4 -j4 -N4 "$note" | tr -d ' ')"
	# AND THE THIRD FIELD OF THE HEADER, which was the one left unread. `namesz`, `descsz` and the
	# name bytes were all checked and the TYPE - the field that says what kind of note this is - was
	# not, so a section carrying the right name and a record of some other format was hashed as this
	# one. It is one more `od` beside the two above.
	note_type="$(od -An -tu4 -j8 -N4 "$note" | tr -d ' ')"
	[[ "$note_type" == "$IDENTITY_NOTE_TYPE" ]] || return 1
	# The name is "LIBER\0", six bytes padded to eight - which is what makes the twenty-byte header
	# twenty rather than sixteen, so a different namesz means the record is not where this reader
	# thinks it is.
	[[ "$namesz" == "6" ]] || return 1
	# The header is namesz(4) + descsz(4) + type(4), so the name starts at offset 12 and is padded
	# from six bytes to eight - which is what makes the whole header twenty rather than sixteen.
	name="$(head -c 18 "$note" | tail -c 6 | tr -d '\0')"
	[[ "$name" == "LIBER" ]] || return 1
	[[ -n "$len" && "$len" -gt 0 ]] || return 1
	# AND THE RECORD MUST BE INSIDE THE SECTION IT CAME OUT OF. A declared length past the end is a
	# note describing bytes the file does not contain.
	[[ "$((20 + len))" -le "$section_len" ]] || return 1
	# HEAD READS THE FILE, TAIL READS THE PIPE. `tail ... | head -c` is the same bytes and a
	# pipeline that can fail for no reason: under `pipefail` the reader stops at its byte count, the
	# writer takes SIGPIPE, and the whole pipeline reports failure on a digest that was computed
	# correctly. Nothing downstream of a pipe here stops early.
	head -c "$((20 + len))" "$note" | tail -c "$len" | sha256sum | awk '{print $1}'
}

# EVERY STAGED NOTE, READ ONCE PER CHANGE OF ITS FILE.
#
# The two checks below read the identity note of every staged library and program - the provider
# chains on every build, the selection candidates after every consumer phase - and read each one with
# about a dozen processes: `llvm-objcopy`, `stat`, three `od`, `head`, `tail`, `sha256sum` and
# `grep`, twice over for a library, and a `jq` over the whole manifest per library. With 123 libraries
# and 245 programs that was 36 of the 40 seconds a one-file rebuild took (measured 2026-11-05), so
# what a one-line change cost grew with the tree - the proportionality the development loop's gate
# holds the build to, which had been red since the checks arrived.
#
# THE GUARANTEE IS UNCHANGED: both checks still run over every staged file, against what each file
# holds now. What is kept between builds is what a file's note SAID - whether it has one, the digest
# of its record, the edges and candidates it records - keyed by everything `stat` reports about the
# file: path, device, inode, size, modification and change time. A file written in any way is read
# again, even to the same bytes under a restored mtime, because a write moves its change time and
# only the kernel sets that. And the record is keyed by this script and the `llvm-objcopy` that reads
# the notes, so a changed reader starts from nothing.
#
# Fields are separated by US (0x1f), which `read` does not merge as it merges whitespace, so an empty
# digest stays an empty field rather than moving the ones after it.
staged_notes_reader=""
staged_notes_header() {
	if [[ -z "$staged_notes_reader" ]]; then
		staged_notes_reader="format=liber-staged-notes-v1 reader=$(sha256sum <"$root/tools/build-shared.sh" | awk '{print $1}') objcopy=$(stat -Lc '%n:%s:%y' "$(command -v llvm-objcopy)")"
	fi
	printf '%s\n' "$staged_notes_reader"
}

# AND A VERDICT, KEPT FOR AS LONG AS NOTHING IT WAS REACHED OVER HAS CHANGED. A check below is a
# function of the staged files it reads, the manifest and this reader; when the `stat` of every one
# of those files, the manifest's digest and the reader are what they were at the last pass, running
# it again can only pass again - so the leaf rebuild that touched one program does not re-walk 123
# libraries to learn that. Only a pass is kept: a failure is checked, and reported, every time.
# The key covers the staged libraries; the selection check keeps its programs' own (see there).
staged_verdict_key() {
	local -a files=()
	mapfile -t files < <(find "$provider_output_dir/lib" -name '*.lslib' -type f 2>/dev/null | sort)
	{
		printf 'libraries\n'
		staged_notes_header
		sha256sum <<<"$manifest_json"
		if ((${#files[@]} > 0)); then stat -Lc '%n|%d|%i|%s|%y|%z' "${files[@]}"; fi
	} | sha256sum | awk '{print $1}'
}

declare -A staged_note_present=()
declare -A staged_note_digest=()
declare -A staged_note_providers=()
declare -A staged_note_selections=()
read_staged_notes() {
	local cache="$artifact_cache_dir/staged-notes" header file key present digest providers selections note fresh record listing line separator=$'\x1f'
	local -a files=() lines=()
	local -A keys=() cached_present=() cached_digest=() cached_providers=() cached_selections=()
	staged_note_present=()
	staged_note_digest=()
	staged_note_providers=()
	staged_note_selections=()
	mapfile -t files < <({
		find "$provider_output_dir/lib" -name '*.lslib' -type f 2>/dev/null
		find "$artifact_output_root/bin" "$artifact_output_root/libexec" -type f 2>/dev/null
	} | sort)
	((${#files[@]} > 0)) || return 0
	header="$(staged_notes_header)"
	# READ FROM FILES, NOT PIPES: bash reads a pipe one byte at a time so as not to take a byte past
	# the line it wants, and a regular file in blocks - for a few hundred lines that is most of the
	# cost of this function.
	if [[ -f "$cache" ]]; then
		mapfile -t lines <"$cache"
		if [[ "${lines[0]:-}" == "$header" ]]; then
			for line in "${lines[@]:1}"; do
				key="${line%%"$separator"*}"
				line="${line#*"$separator"}"
				cached_present[$key]="${line%%"$separator"*}"
				line="${line#*"$separator"}"
				cached_digest[$key]="${line%%"$separator"*}"
				line="${line#*"$separator"}"
				cached_providers[$key]="${line%%"$separator"*}"
				cached_selections[$key]="${line#*"$separator"}"
			done
		fi
	fi
	mkdir -p "$artifact_cache_dir" "$build_scratch"
	listing="$(mktemp "$build_scratch/staged-stat.XXXXXX")"
	stat -Lc "%n$separator%n|%d|%i|%s|%y|%z" "${files[@]}" >"$listing" 2>/dev/null || true
	mapfile -t lines <"$listing"
	rm -f "$listing"
	for line in ${lines[@]+"${lines[@]}"}; do
		keys[${line%%"$separator"*}]="${line#*"$separator"}"
	done
	note="$(mktemp "$build_scratch/staged-note.XXXXXX")"
	fresh="$(mktemp "$artifact_cache_dir/staged-notes.XXXXXX")"
	exec {record}>"$fresh"
	printf '%s\n' "$header" >&"$record"
	for file in "${files[@]}"; do
		key="${keys[$file]:-}"
		if [[ -n "$key" && -n "${cached_present[$key]+set}" ]]; then
			present="${cached_present[$key]}"
			digest="${cached_digest[$key]}"
			providers="${cached_providers[$key]}"
			selections="${cached_selections[$key]}"
		else
			present=0 digest="" providers="" selections=""
			if llvm-objcopy --dump-section .note.liber.identity="$note" "$file" /dev/null 2>/dev/null; then
				present=1
				digest="$(note_identity_digest "$note")" || digest=""
				providers="$(grep -a -o 'provider=[a-z0-9_-]*:[0-9a-f]\{64\}' "$note" | tr '\n' ' ' || true)"
				selections="$(grep -a -o 'selection=[a-z0-9-]*:[a-zA-Z0-9_.,=-]*' "$note" | tr '\n' ' ' || true)"
			fi
		fi
		staged_note_present[$file]="$present"
		staged_note_digest[$file]="$digest"
		staged_note_providers[$file]="$providers"
		staged_note_selections[$file]="$selections"
		# A file `stat` could not answer for is read every time and remembered never.
		if [[ -n "$key" ]]; then
			printf '%s\n' "$key$separator$present$separator$digest$separator$providers$separator$selections" >&"$record"
		fi
	done
	exec {record}>&-
	rm -f "$note"
	mv -f "$fresh" "$cache"
}

# WHAT A CHECK DOES WITH INPUT IT CANNOT READ IS THE CHECK.
#
# This had three fail-open branches on one screen: a provider whose identity could not be read became
# an EMPTY digest, a consumer whose note could not be dumped was skipped, and a provider missing from
# the map was skipped. Delete a provider a consumer records and this exited zero saying every library
# matched the providers staged beside it. Every one of them is now a refusal that names the artifact.
verify_staged_provider_chains() {
	local note file artifact provider recorded expected inconsistent=0 slot_kind entry
	local -a recorded_rows=()
	local -A staged_digests=()
	local -A recorded_providers=()
	# AND THE FOURTH ONE, WHICH WAS THE WHOLE INPUT. Both loops below read from
	# `find "$provider_output_dir/lib" ... 2>/dev/null`, so a staged tree that is absent or unreadable
	# ran neither loop, left `inconsistent` at zero, and `--verify-staged` printed that every staged
	# library names the providers staged beside it. A check that cannot read its input has not
	# checked it, and the three refusals below exist to say exactly that about smaller cases.
	if [[ ! -d "$provider_output_dir/lib" ]]; then
		echo "build-shared: no staged tree at $provider_output_dir/lib - there is nothing to check, which is not the same as everything being consistent" >&2
		echo "build-shared: build it first:  ./build.sh --arch $(public_arch "$target")" >&2
		return 1
	fi
	if ! find "$provider_output_dir/lib" -name '*.lslib' -type f >/dev/null; then
		echo "build-shared: the staged tree at $provider_output_dir/lib cannot be read, so nothing about it has been checked" >&2
		return 1
	fi
	local verdict verdict_file="$artifact_cache_dir/staged-chains.verdict"
	verdict="$(staged_verdict_key)"
	if [[ -f "$verdict_file" && "$(<"$verdict_file")" == "$verdict" ]]; then
		return 0
	fi
	# WHAT THE MANIFEST SAYS SHOULD BE THERE, before anything is compared with anything else.
	#
	# Both loops below iterate over the `.lslib` files that HAPPEN to be staged, so the check was
	# entirely relative to its own input: a readable but EMPTY `lib/` ran both loops zero times, left
	# `inconsistent` at zero, and printed that every staged library named the providers beside it. A
	# missing library that no remaining consumer mentions passed the same way. The manifest is
	# already loaded, and it is the only thing that can say what is missing.
	local -A expected_libraries=()
	while IFS= read -r artifact; do
		[[ -n "$artifact" ]] || continue
		expected_libraries[$artifact]=1
	done < <(jq -r '.libraries | keys[]' <<<"$manifest_json")
	if ((${#expected_libraries[@]} == 0)); then
		echo "build-shared: the manifest declares no shared library at all, so this check has no subject" >&2
		return 1
	fi
	local -A staged_present=()
	while IFS= read -r file; do
		file="${file##*/}"
		staged_present["${file%.lslib}"]=1
	done < <(find "$provider_output_dir/lib" -name '*.lslib' -type f)
	if ((${#staged_present[@]} == 0)); then
		echo "build-shared: the staged tree at $provider_output_dir/lib holds no library, and the manifest declares ${#expected_libraries[@]} - an empty tree is not a consistent one" >&2
		return 1
	fi
	for artifact in "${!expected_libraries[@]}"; do
		if [[ -z "${staged_present[$artifact]:-}" ]]; then
			echo "build-shared: the manifest declares $artifact and it is not staged - a library nothing remaining consumes is still one this image should carry" >&2
			inconsistent=1
		fi
	done
	for artifact in "${!staged_present[@]}"; do
		if [[ -z "${expected_libraries[$artifact]:-}" ]]; then
			echo "build-shared: $artifact is staged and the manifest declares no such library - the tree carries something this build did not describe" >&2
			inconsistent=1
		fi
	done
	# EVERY DEPENDENCY THE MANIFEST DECLARES, as a set of `library:provider` pairs. Read once rather
	# than queried per edge: this loop runs over every staged library and every edge each one records.
	local -A manifest_providers=()
	# AND THE SAME EDGES BY LIBRARY, for the reverse question below - one `jq` for the manifest, not
	# one per staged library.
	local -A manifest_providers_of=()
	while IFS= read -r edge; do
		[[ -n "$edge" ]] || continue
		manifest_providers[$edge]=1
		manifest_providers_of[${edge%%:*}]+="${edge#*:} "
	done < <(jq -r '.libraries | to_entries[] | .key as $lib | (.value.providers[]? | "\($lib):\(.)")' <<<"$manifest_json")
	read_staged_notes
	local -a libraries=()
	mapfile -t libraries < <(find "$provider_output_dir/lib" -name '*.lslib' -type f | sort)
	for file in "${libraries[@]}"; do
		artifact="${file##*/}"
		artifact="${artifact%.lslib}"
		if [[ -z "${staged_note_digest[$file]:-}" ]]; then
			echo "build-shared: $file carries no identity note this reader can validate - a staged library without one cannot be checked against anything" >&2
			inconsistent=1
			continue
		fi
		staged_digests[$artifact]="${staged_note_digest[$file]}"
	done
	for file in "${libraries[@]}"; do
		artifact="${file##*/}"
		artifact="${artifact%.lslib}"
		if [[ "${staged_note_present[$file]:-0}" != 1 ]]; then
			echo "build-shared: $file has no .note.liber.identity section - it was not staged by this build" >&2
			inconsistent=1
			continue
		fi
		# THE EDGES AS A SET, not one at a time. A duplicate row for one provider is a note that
		# contradicts itself, and it used to be two comparisons that both passed.
		recorded_providers=()
		read -r -a recorded_rows <<<"${staged_note_providers[$file]}"
		for recorded in ${recorded_rows[@]+"${recorded_rows[@]}"}; do
			provider="${recorded#provider=}"
			provider="${provider%%:*}"
			# TWICE IS TWICE, whether or not the two agree. This compared the rows and complained
			# only when they DISAGREED, so a note recording one provider twice with the same digest
			# passed - and an edge set with a repeated edge is not the set the build produced. The
			# identity note is generated from a sorted provider list, one line each, so a repeat is
			# never something a real build writes.
			if [[ -n "${recorded_providers[$provider]:-}" ]]; then
				if [[ "${recorded_providers[$provider]}" != "$recorded" ]]; then
					echo "build-shared: $artifact records $provider twice with different digests - its identity note contradicts itself" >&2
				else
					echo "build-shared: $artifact records $provider twice - its identity note is not the edge set this build produced" >&2
				fi
				inconsistent=1
			fi
			recorded_providers[$provider]="$recorded"
			if [[ -z "${manifest_providers["$artifact:$provider"]:-}" ]]; then
				echo "build-shared: $artifact records an edge to $provider and the manifest declares no such dependency - the note is not the graph this build was described by" >&2
				inconsistent=1
			fi
			expected="${staged_digests[$provider]:-}"
			if [[ -z "$expected" ]]; then
				echo "build-shared: $artifact was built against $provider, and no readable $provider is staged beside it" >&2
				inconsistent=1
				continue
			fi
			if [[ "$recorded" != "provider=$provider:$expected" ]]; then
				echo "build-shared: $artifact was built against $provider ${recorded#provider=$provider:}, and the staged $provider is $expected" >&2
				inconsistent=1
			fi
		done
		# AND THE EDGES THE MANIFEST DECLARES AND THE NOTE DOES NOT. The loop above walks what the
		# note records, so an edge the manifest declares and the artifact was NOT built against is
		# invisible to it - a library rebuilt without one of its providers records fewer edges and
		# every edge it does record still checks out.
		for provider in ${manifest_providers_of[$artifact]:-}; do
			if [[ -z "${recorded_providers[$provider]:-}" ]]; then
				echo "build-shared: the manifest says $artifact is built against $provider and its identity note records no such edge" >&2
				inconsistent=1
			fi
		done
	done
	if ((inconsistent)); then
		echo "build-shared: the staged tree for $target is inconsistent - a provider was replaced and a library that records it was not rebuilt" >&2
		echo "build-shared: clear it and build again:  rm -rf .build/image/$target && ./build.sh --arch $(public_arch "$target")" >&2
		return 1
	fi
	mkdir -p "$artifact_cache_dir"
	printf '%s\n' "$verdict" >"$verdict_file"
}
# THE SELECTION CANDIDATES, which `verify_staged_provider_chains` cannot see at all.
#
# A slot candidate is recorded by an EXECUTABLE and is not an edge of any library, so a candidate
# replaced after its consumer was built left every check in that function passing - and the consumer
# would then be refused at launch, by a digest comparison, with nothing in the build having said why.
#
# IT IS ITS OWN FUNCTION BECAUSE OF WHEN IT CAN RUN. The provider chains are checked when the library
# phase ends; the executables that record these candidates are built after that, so folding this in
# there refused every build that rebuilt a candidate - correctly describing a tree that was about to
# be finished.
verify_staged_selection_candidates() {
	local note file artifact program candidate recorded expected slot_line slot_kind entry inconsistent=0
	local -a slot_lines=()
	local -A staged_digests=()
	local -A manifest_candidates=()
	[[ -d "$provider_output_dir/lib" ]] || return 0
	while IFS= read -r edge; do
		[[ -n "$edge" ]] || continue
		manifest_candidates[$edge]=1
	done < <(jq -r '.programs | to_entries[] | .key as $program | (.value.selection[]? | .kind as $kind | .candidates[] | "\($program):\($kind):\(.)")' <<<"$manifest_json")
	((${#manifest_candidates[@]} > 0)) || return 0
	# THE LAST PASS, AND WHAT CAN HAVE CHANGED SINCE. A program's candidates are checked against the
	# staged libraries' digests and the manifest, so while those are what they were at the last pass,
	# only a program that changed can make the tree inconsistent - and only one whose note records a
	# candidate. The pass is kept as the libraries' key and every program's `stat`; a program rebuilt
	# since is read again, and the whole check runs when one of them selects anything, or when the
	# libraries or the manifest moved. A leaf rebuild of a program that selects nothing reads one note.
	local verdict verdict_file="$artifact_cache_dir/staged-selection.verdict" changed_file key selecting=0
	local -a programs=() program_keys=() passed=()
	local -A passed_keys=()
	verdict="$(staged_verdict_key)"
	mapfile -t programs < <(find "$artifact_output_root/bin" "$artifact_output_root/libexec" -type f 2>/dev/null | sort)
	if ((${#programs[@]} > 0)); then
		mapfile -t program_keys < <(stat -Lc '%n|%d|%i|%s|%y|%z' "${programs[@]}" 2>/dev/null || true)
	fi
	if ((${#program_keys[@]} == ${#programs[@]})) && [[ -f "$verdict_file" ]]; then
		mapfile -t passed <"$verdict_file"
		if [[ "${passed[0]:-}" == "$verdict" ]]; then
			for key in "${passed[@]:1}"; do passed_keys[$key]=1; done
			note="$(mktemp "$build_scratch/staged-selection.XXXXXX")"
			for key in ${program_keys[@]+"${program_keys[@]}"}; do
				[[ -z "${passed_keys[$key]:-}" ]] || continue
				changed_file="${key%%|*}"
				if llvm-objcopy --dump-section .note.liber.identity="$note" "$changed_file" /dev/null 2>/dev/null && grep -aq 'selection=' "$note"; then
					selecting=1
					break
				fi
			done
			rm -f "$note"
			if ((selecting == 0)); then
				printf '%s\n' "$verdict" ${program_keys[@]+"${program_keys[@]}"} >"$verdict_file"
				return 0
			fi
		fi
	fi
	read_staged_notes
	while IFS= read -r file; do
		artifact="${file##*/}"
		staged_digests[${artifact%.lslib}]="${staged_note_digest[$file]:-}"
	done < <(find "$provider_output_dir/lib" -name '*.lslib' -type f | sort)
	while IFS= read -r file; do
		program="${file##*/}"
		[[ "${staged_note_present[$file]:-0}" == 1 ]] || continue
		read -r -a slot_lines <<<"${staged_note_selections[$file]}"
		for slot_line in ${slot_lines[@]+"${slot_lines[@]}"}; do
			slot_kind="${slot_line#selection=}"
			slot_kind="${slot_kind%%:*}"
			for entry in $(tr ',' ' ' <<<"${slot_line#selection=*:}"); do
				candidate="${entry%%=*}"
				recorded="${entry##*=}"
				artifact="${candidate%.lslib}"
				if [[ -z "${manifest_candidates["$program:$slot_kind:$artifact"]:-}" ]]; then
					echo "build-shared: $program admits $artifact in its $slot_kind slot and the manifest declares no such candidate" >&2
					inconsistent=1
					continue
				fi
				expected="${staged_digests[$artifact]:-}"
				if [[ -z "$expected" ]]; then
					echo "build-shared: $program admits $artifact in its $slot_kind slot, and no readable $artifact is staged" >&2
					inconsistent=1
					continue
				fi
				if [[ "$recorded" != "$expected" ]]; then
					echo "build-shared: $program admits $artifact at $recorded, and the staged $artifact is $expected" >&2
					inconsistent=1
				fi
			done
		done
	done < <(find "$artifact_output_root/bin" "$artifact_output_root/libexec" -type f 2>/dev/null | sort)
	if ((inconsistent)); then
		echo "build-shared: the staged tree for $target holds a selection candidate no consumer was built against" >&2
		echo "build-shared: clear it and build again:  rm -rf .build/image/$target && ./build.sh --arch $(public_arch "$target")" >&2
		rm -f "$verdict_file"
		return 1
	fi
	mkdir -p "$artifact_cache_dir"
	# Only a pass whose every program `stat` answered for is kept; without them the next run checks
	# everything again.
	if ((${#program_keys[@]} == ${#programs[@]})); then
		printf '%s\n' "$verdict" ${program_keys[@]+"${program_keys[@]}"} >"$verdict_file"
	else
		rm -f "$verdict_file"
	fi
}

# THE MAPPING, ASKABLE. `check-staged-consistency.sh` asserts all three triples through this, so the
# public name printed by a failed build's advice and the one the gate checks are the same answer
# rather than two copies of it.
if [[ -n "${public_arch_only:-}" ]]; then
	public_arch "$target"
	exit 0
fi

if [[ -n "${verify_staged_only:-}" ]]; then
	mkdir -p "$build_scratch"
	verify_staged_provider_chains || exit 1
	verify_staged_selection_candidates || exit 1
	echo "build-shared: every staged library in $target names the providers staged beside it"
	exit 0
fi

mkdir -p "$build_scratch"
provider_cargo_target="$build_root/cargo/provider-$target"
rustc_wrapper_digest="$(sha256sum <"$root/tools/rustc-wrapper.sh" | awk '{print $1}')"
cargo_target="$target"
cargo_target_flags=()
build_started=$SECONDS
timing_event build start
provider_cache_hits=0
provider_cache_misses=0
object_cache_hits=0
object_cache_misses=0
executable_cache_hits=0
executable_cache_misses=0
source_inventory_file=""
source_metadata_dir=""
source_inventory_seconds=0
image_graph_seconds=0
provider_seconds=0
consumer_seconds=0
report_seconds=0
warm_snapshot_file=""
warm_snapshot_hit=0
targeted_state_file=""
targeted_state_hit=0
targeted_state_reason=""
object_inputs=""
pending_identity_record=""

# The newest file in `dir` matching `pattern`, by modification time, or empty if there is
# none. Thirteen copies of `find ... | sort -nr | head -n1 | cut` said this before.
#
# `head` closes the pipe once it has its line, so `sort` takes SIGPIPE and `pipefail` makes
# that the status of the pipeline - the same hazard as `grep -q` below, and safe today only
# because a handful of paths fit in the pipe buffer, which is a property nobody is holding
# fixed. `sort` cannot emit anything before it has read ALL of its input, so capturing the
# sorted list and taking its first line with parameter expansion leaves no early reader
# anywhere in the chain.
newest_matching() {
	local dir="$1" pattern="$2" listing first
	listing="$(find "$dir" -maxdepth 1 -name "$pattern" -printf '%T@ %p\n' | LC_ALL=C sort -nr)" || return $?
	[[ -n "$listing" ]] || return 0
	first="${listing%%$'\n'*}"
	printf '%s\n' "${first#* }"
}

# `grep -q` stops at its first match and closes the pipe, so the producer's next write fails
# with EPIPE. llvm-readelf reports that as exit 74, and `pipefail` makes it the status of the
# whole pipeline, so a successful match read as a failed read and rejected an artifact of
# exactly the kind that was being asked for. It is a race against the producer's final flush,
# so it struck a different check on each run and never the same one twice. Match against
# captured output instead: a producer that really failed still fails here, on the capture,
# which is the case a pipeline cannot tell apart from a match.
matches_output() {
	local pattern="$1"
	local output
	shift
	output="$("$@")" || return 2
	grep -Eq -- "$pattern" <<<"$output"
}

matches_line() {
	local value="$1"
	local output
	shift
	output="$("$@")" || return 2
	grep -Fqx -- "$value" <<<"$output"
}

# What the inventory check said, for the summary line. `not-run` is the honest value for every build
# that does not reach it - a targeted build, a kernel-only build, a failed build.
inventory_state=not-run
inventory_stage_ms=0

# THE EXIT STATUS DECIDES, and only one value is a warning.
#
# This turned EVERY failure into the same warning: "the checked dynamic reports need refresh". A
# report that is out of date and a checker that could not run at all - a missing tool, a manifest
# that would not export, a parser that died on an artifact - produced identical output, and the
# build went on to print `status=0`. So the one stage whose job is to notice that the tracked reports
# no longer describe the tree could fail completely and say something reassuring.
#
# The checker's contract is closed: 0 match, 3 needs a refresh, everything else is broken. Only 3 is
# a warning here. Status 4 in particular - a full report differing - cannot come from
# `--check-inventory` at all, so seeing it means the checker is not the one this expects.
check_dynamic_report_inventory() {
	local started_ms finished_ms diagnostics inventory_status=0
	started_ms=${EPOCHREALTIME//[^0-9]/}
	diagnostics="$("$root/tools/check-dynamic-report.sh" --check-inventory 2>&1)" || inventory_status=$?
	finished_ms=${EPOCHREALTIME//[^0-9]/}
	inventory_stage_ms=$(((finished_ms - started_ms) / 1000))
	report_seconds=$((inventory_stage_ms / 1000))
	case "$inventory_status" in
	0)
		inventory_state=match
		verbose_log "build-shared: $diagnostics"
		return 0
		;;
	3)
		inventory_state=refresh-required
		echo "build-shared: checked dynamic reports need refresh after all target graphs are current" >&2
		echo "build-shared: refresh with: cd $root && ./check.sh --refresh dynamic-report" >&2
		if [[ "$verbose" == 1 ]]; then printf '%s\n' "$diagnostics" >&2; fi
		return 0
		;;
	*)
		inventory_state=fatal
		echo "build-shared: the dynamic-report inventory check failed with status $inventory_status, which is not a refresh - the check itself is broken" >&2
		printf '%s\n' "$diagnostics" >&2
		return 1
		;;
	esac
}

report_build_summary() {
	local status=$?
	find "$artifact_output_root" -type f -name "*.$$.expected" -delete 2>/dev/null || true
	find "$artifact_output_root" -type f -name "*.$$.candidate" -delete 2>/dev/null || true
	find "$artifact_cache_dir" -maxdepth 1 -type f -name "*.tmp.$$" -delete 2>/dev/null || true
	find "$artifact_cache_dir" -maxdepth 1 -type f -name "*.$$.expected" -delete 2>/dev/null || true
	if [[ -n "$object_inputs" ]]; then rm -f "$object_inputs"; fi
	# The identity record in flight. Every path that finishes with one removes its own, so what
	# leaked was each build that died between creating one and getting there - thirty of them over
	# five days.
	if [[ -n "$pending_identity_record" ]]; then rm -f "$pending_identity_record"; fi
	rm -f "$build_root/state/warm-$target.state.inputs.current.$$" "$build_root/state/warm-$target.state.inputs.tmp.$$" "$build_root/state/warm-$target.state.tmp.$$"
	rm -f "$build_root/package-dirs.$$.tmp"
	if [[ $status == 0 && $targeted_state_hit == 0 && -n "$targeted_state_file" ]] && declare -F write_targeted_state >/dev/null; then
		write_targeted_state || rm -f "$targeted_state_file.tmp.$$"
	elif [[ $status != 0 && -n "$targeted_state_file" ]]; then
		rm -f "$targeted_state_file.tmp.$$"
	fi
	if [[ -n "$source_inventory_file" ]]; then rm -f "$source_inventory_file"; fi
	if [[ -n "$source_metadata_dir" ]]; then rm -rf "$source_metadata_dir"; fi
	if [[ $status == 0 && $warm_snapshot_hit == 0 && -n "$warm_snapshot_file" ]] && declare -F write_warm_snapshot >/dev/null; then
		write_warm_snapshot || rm -f "$warm_snapshot_file"
	elif [[ $status != 0 && -n "$warm_snapshot_file" ]]; then
		rm -f "$warm_snapshot_file"
	fi
	# Only after a build that SUCCEEDED and was not targeted, and an earlier failure is never
	# replaced: this can raise 0 to 1 and nothing else, so a real build failure keeps its own status
	# and its own message.
	if [[ $status == 0 && -z "$selected_artifact" ]]; then
		check_dynamic_report_inventory || status=1
	fi
	timing_event build end
	echo "build-shared: summary target=$target seconds=$((SECONDS - build_started)) stages=source:$source_inventory_seconds,graph:$image_graph_seconds,providers:$provider_seconds,consumers:$consumer_seconds,reports:$report_seconds inventory_status=$inventory_state inventory_stage_ms=$inventory_stage_ms providers=$provider_cache_hits/$provider_cache_misses objects=$object_cache_hits/$object_cache_misses executables=$executable_cache_hits/$executable_cache_misses status=$status"
	# AND THE PROCESS EXITS WITH WHAT IT JUST PRINTED. `status=` was the value the trap was entered
	# with, so a fatal inventory result was announced and then not returned - the build reported
	# success to its caller with a failure written on the line above it.
	exit "$status"
}

trap report_build_summary EXIT

if [[ "$force_rebuild" != 0 && "$force_rebuild" != 1 ]]; then
	echo "build-shared: LIBER_IMAGE_REBUILD must be 0 or 1" >&2
	exit 2
fi

# The shape of `.build` is created here rather than assumed: every group has a directory whose
# name says what it is for, so a sweep can be written against a place instead of a list of
# filename patterns. `state` holds what the next build reads - the image graph and its seeds'
# diagnostics too, which a cache hit needs -, `cache` the per-target artifact records, and `tmp`
# scratch that should always end up empty. `.build/logs` is the runs' and the gates', and a build
# writes nothing there: its logs rules remove what nobody reads, and a cache is read.
mkdir -p "$build_root" "$build_root/state" "$artifact_cache_dir" "$provider_output_dir" "$artifact_log_dir"
if [[ "${LIBER_IMAGE_LOCK_HELD:-0}" != 1 ]]; then
	exec 9>"$build_root/state/build-$target.lock"
	flock 9
fi
# THE RUSTC WRAPPER DECIDES EVERY CRATE'S IDENTITY, and cargo's own freshness check never sees it: a
# library compiled before the wrapper existed, or under another version of it, stays fresh and keeps
# the identity it had. Its dependents then cannot derive theirs from it and keep cargo's, which is
# the path-dependent one. So a wrapper that is not the one this directory was built with empties the
# directory - under the lock, since another build of this target may be compiling into it - as the
# image graph's below does on a change of its global configuration.
if [[ -d "$provider_cargo_target" && "$(cat "$provider_cargo_target/.liber-rustc-wrapper" 2>/dev/null)" != "$rustc_wrapper_digest" ]]; then
	verbose_log "build-shared: provider Cargo cache built with another rustc wrapper"
	rm -rf "$provider_cargo_target"
fi
mkdir -p "$provider_cargo_target"
printf '%s\n' "$rustc_wrapper_digest" >"$provider_cargo_target/.liber-rustc-wrapper"
if [[ -z "$selected_artifact" ]]; then
	find "$artifact_output_root" -type f \( -name '*.identity' -o -name '*.order' \) -delete 2>/dev/null || true
	find "$artifact_cache_dir" -maxdepth 1 -type f -name '*.order.sha256' -delete 2>/dev/null || true
fi

case "$target" in
x86_64-unknown-none)
	emulation="elf_x86_64"
	rustflags="-C relocation-model=pic"
	cargo_target="$root/user/x86_64-unknown-none.json"
	cargo_target_flags=(-Z json-target-spec)
	;;
aarch64-unknown-none)
	emulation="aarch64elf"
	rustflags="-C relocation-model=pic"
	;;
riscv64gc-unknown-none-elf)
	emulation="elf64lriscv"
	rustflags="-C relocation-model=pic -C code-model=medium"
	;;
*)
	echo "build-shared: unsupported target '$target'" >&2
	exit 2
	;;
esac

lld="$(find "$(rustc --print sysroot)" -path '*/rust-lld' -type f -print -quit)"
if [[ -z "$lld" ]]; then
	echo "build-shared: rust-lld not found in the pinned toolchain" >&2
	exit 1
fi

targeted_plan_record() {
	local library_names program_names
	library_names="$(printf '%s\n' "${selected_specs[@]}" | sed 's/=.*//')"
	program_names="$(printf '%s\n' "${selected_programs[@]}")"
	printf 'target\t%s\n' "$target"
	printf 'artifact\t%s\n' "$selected_artifact"
	printf 'kind\t%s\n' "$selected_kind"
	printf 'rustflags\t%s\n' "$rustflags"
	printf 'cargo-target\t%s\n' "$cargo_target"
	printf 'spec\t%s\n' "${requested_arguments[*]}"
	printf 'tool:rust-lld\t%s\n' "$lld"
	printf 'tool:rustc-wrapper\t%s\n' "$rustc_wrapper_digest"
	for tool in cargo rustc llvm-ar llvm-objcopy llvm-readelf llvm-strip; do
		printf 'tool:%s\t%s\n' "$tool" "$(command -v "$tool")"
	done
	for variable in AR CARGO_BUILD_RUSTC CARGO_BUILD_RUSTC_WRAPPER CARGO_BUILD_RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CC CFLAGS RUSTC RUSTC_BOOTSTRAP RUSTC_WORKSPACE_WRAPPER RUSTC_WRAPPER RUSTUP_TOOLCHAIN; do
		printf 'environment:%s\t%s\n' "$variable" "${!variable-}"
	done
	jq -r --arg libraries "$library_names" --arg programs "$program_names" '
		($libraries | split("\n") | map(select(. != ""))) as $library_names |
		($programs | split("\n") | map(select(. != ""))) as $program_names |
		(.libraries[] | select(.name as $name | $library_names | index($name)) |
			["manifest-library:" + .name, (tojson)] | @tsv),
		(.programs[] | select(.name as $name | $program_names | index($name)) |
			["manifest-program:" + .name, (tojson)] | @tsv)
	' <<<"$manifest_json"
}

targeted_state_stat() {
	stat -Lc $'entry\t%n\t%F\t%s\t%i\t%y\t%z' "$@"
}

targeted_state_valid() {
	local index key expected current path
	local -a expected_plan=() current_plan=() expected_entries=() current_entries=()
	local -a paths=()
	targeted_state_reason=""
	if [[ ! -f "$targeted_state_file" ]]; then
		targeted_state_reason="state missing"
		return 1
	fi
	if [[ "$(sed -n '1p' "$targeted_state_file")" != "format=liber-targeted-state-v2" ]]; then
		targeted_state_reason="state format changed"
		return 1
	fi
	mapfile -t expected_plan < <(sed -n 's/^plan-entry\t//p' "$targeted_state_file")
	mapfile -t current_plan < <(targeted_plan_record)
	for ((index = 0; index < ${#expected_plan[@]} || index < ${#current_plan[@]}; index += 1)); do
		if [[ "${expected_plan[$index]:-}" != "${current_plan[$index]:-}" ]]; then
			key="${current_plan[$index]%%$'\t'*}"
			if [[ -z "$key" ]]; then key="${expected_plan[$index]%%$'\t'*}"; fi
			targeted_state_reason="plan edge changed: $key"
			return 1
		fi
	done
	mapfile -t paths < <(sed -n 's/^entry\t\([^\t]*\)\t.*$/\1/p' "$targeted_state_file")
	if ((${#paths[@]} == 0)); then
		targeted_state_reason="state has no input edges"
		return 1
	fi
	mapfile -t expected_entries < <(sed -n '/^entry\t/p' "$targeted_state_file")
	if ! mapfile -t current_entries < <(stat -Lc $'entry\t%n\t%F\t%s\t%i\t%y\t%z' "${paths[@]}" 2>/dev/null); then
		for path in "${paths[@]}"; do
			if [[ ! -e "$path" ]]; then
				targeted_state_reason="input missing: $path"
				return 1
			fi
		done
		targeted_state_reason="input stat failed"
		return 1
	fi
	for ((index = 0; index < ${#expected_entries[@]}; index += 1)); do
		if [[ "${expected_entries[$index]}" != "${current_entries[$index]:-}" ]]; then
			IFS=$'\t' read -r _ path _ <<<"${expected_entries[$index]}"
			targeted_state_reason="input changed: $path"
			return 1
		fi
	done
	return 0
}

targeted_state_paths() {
	local artifact owner package package_dir source_dir closure_dirs
	{
		printf '%s\n' "$root/tools/build-shared.sh" "$root/tools/build-consumer-object.sh"
		printf '%s\n' "$root/tools/build-exe-start.sh" "$root/tools/exe-start.rs"
		printf '%s\n' "$root/tools/system-manifest.sh" "$root/../product.conf"
		printf '%s\n' "$root/user/build.rs" "$root/user/user.ld"
		printf '%s\n' "$root/user/user-aarch64.ld" "$root/user/user-riscv64.ld"
		printf '%s\n' "$(command -v cargo)" "$(command -v rustc)" "$lld"
		for tool in llvm-ar llvm-objcopy llvm-readelf llvm-strip; do command -v "$tool"; done
		for spec in "${selected_specs[@]}"; do
			artifact="${spec%%=*}"
			owner="${spec#*=}"
			source_dir="$(source_path "$owner")"
			# THE CLOSURE, not the crate's own directory.
			#
			# `provider_closure_sha` made a change to `abi` invalidate `lsrt.lslib` on the FULL build
			# path, and this - the `--artifact` fast path `dev-build.sh` takes - kept recording the
			# owner's own sources and exiting before the closure was computed at all. So the defect
			# the closure was written to remove survived one cache layer up: touch `abi`, run
			# `dev-build lsrt`, and the state matched and the build was skipped.
			#
			# The PROGRAM branch below has had this since the closure existed, reading
			# `$package.dirs`; the library branch is the one that was missing it, which is also the
			# branch the original finding was about. No third walker: both read a dirs file
			# `cargo metadata` wrote. `library_closure_file` writes this one, keyed on the crate's
			# directory, and by the time this function runs - from `write_targeted_state`, at exit -
			# it is on disk. Validation does not recompute paths at all; it reads the list back out
			# of the state file, so recording the right set once is the whole change.
			closure_dirs="$source_metadata_dir/$(closure_key "$source_dir").dirs"
			if [[ -n "$source_metadata_dir" && -f "$closure_dirs" ]]; then
				while read -r package_dir; do
					find "$root/$package_dir" -path '*/target' -prune -o -path '*/shared' -prune -o \( -type d -o -type f \( -name '*.rs' -o -name '*.c' -o -name '*.h' -o -name 'Cargo.toml' -o -name 'Cargo.lock' -o -name 'rust-toolchain.toml' -o -name '*.ld' \) \) -print
				done <"$closure_dirs"
			else
				find "$root/$source_dir" -path '*/target' -prune -o -path '*/shared' -prune -o \( -type d -o -type f \( -name '*.rs' -o -name '*.c' -o -name '*.h' -o -name 'Cargo.toml' -o -name 'Cargo.lock' -o -name 'rust-toolchain.toml' -o -name '*.ld' \) \) -print
			fi
			if [[ "$owner" == *-client-provider ]]; then
				source_dir="$(source_path "${owner%-provider}")"
				closure_dirs="$source_metadata_dir/$(closure_key "$source_dir").dirs"
				if [[ -n "$source_metadata_dir" && -f "$closure_dirs" ]]; then
					while read -r package_dir; do
						find "$root/$package_dir" -path '*/target' -prune -o -path '*/shared' -prune -o \( -type d -o -type f \( -name '*.rs' -o -name '*.c' -o -name '*.h' -o -name 'Cargo.toml' -o -name 'Cargo.lock' -o -name 'rust-toolchain.toml' -o -name '*.ld' \) \) -print
					done <"$closure_dirs"
				else
					find "$root/$source_dir" -path '*/target' -prune -o -path '*/shared' -prune -o \( -type d -o -type f \( -name '*.rs' -o -name '*.c' -o -name '*.h' -o -name 'Cargo.toml' -o -name 'Cargo.lock' -o -name 'rust-toolchain.toml' -o -name '*.ld' \) \) -print
				fi
			fi
			printf '%s\n' "$(library_file "$artifact")"
			find "$artifact_cache_dir" -maxdepth 1 -type f -name "library-$artifact.*" -print
		done
		for program in "${selected_programs[@]}"; do
			package="$(jq -er --arg program "$program" '.programs[$program].owner' <<<"$manifest_json")"
			if [[ "$package" == tools ]]; then
				source_dir="$root/$(source_path tools)"
				printf '%s\n' "$source_dir/Cargo.toml" "$source_dir/Cargo.lock"
				printf '%s\n' "$source_dir/src/lib.rs" "$source_dir/src/$program.rs"
			elif [[ -f "$source_metadata_dir/$package.dirs" ]]; then
				while read -r package_dir; do
					find "$root/$package_dir" -path '*/target' -prune -o -path '*/shared' -prune -o \( -type d -o -type f \( -name '*.rs' -o -name '*.c' -o -name '*.h' -o -name 'Cargo.toml' -o -name 'Cargo.lock' -o -name 'rust-toolchain.toml' -o -name '*.ld' \) \) -print
				done <"$source_metadata_dir/$package.dirs"
			fi
			printf '%s\n' "$(program_file "$program")"
			find "$artifact_cache_dir" -maxdepth 1 -type f \( -name "executable-$program.*" -o -name "object-$program-*" \) -print
		done
		printf '%s\n' "$build_root/state/exe-start-$target.o" "$build_root/state/exe-start-$target.o.build-key"
		if [[ "$selected_kind" == library ]] && matches_output '^pix=' printf '%s\n' "${selected_specs[@]}"; then
			printf '%s\n' "$(program_file dyn_probe)"
			find "$artifact_cache_dir" -maxdepth 1 -type f -name 'executable-dyn_probe.*' -print
		fi
	} | while read -r path; do
		[[ -e "$path" ]] && printf '%s\n' "$path"
	done | sort -u
}

write_targeted_state() {
	local temporary
	local -a paths=()
	temporary="$targeted_state_file.tmp.$$"
	# ONE `stat` FOR EVERY EDGE, as `targeted_state_valid` reads them back - not one per edge, which
	# was sixty processes and a quarter of a second at the end of every one-file rebuild.
	mapfile -t paths < <(targeted_state_paths)
	{
		printf 'format=liber-targeted-state-v2\n'
		targeted_plan_record | sed 's/^/plan-entry\t/'
		if ((${#paths[@]} > 0)); then targeted_state_stat "${paths[@]}"; fi
	} >"$temporary"
	mv "$temporary" "$targeted_state_file"
}

if [[ -n "$selected_artifact" ]]; then
	targeted_state_file="$artifact_cache_dir/targeted-$selected_kind-$selected_artifact.state"
	if [[ "$force_rebuild" == 0 ]] && targeted_state_valid; then
		provider_cache_hits="${#selected_specs[@]}"
		executable_cache_hits="${#selected_programs[@]}"
		if [[ "$selected_kind" == library ]] && matches_output '^pix=' printf '%s\n' "${selected_specs[@]}"; then
			((executable_cache_hits += 1))
		fi
		targeted_state_hit=1
		verbose_log "build-shared: targeted state hit $selected_kind $selected_artifact"
		if [[ "$explain" == 1 ]]; then echo "dev-build: explain decision=hit edge=none reason=unchanged"; fi
		exit 0
	fi
	verbose_log "build-shared: targeted state miss $selected_kind $selected_artifact"
	if [[ "$explain" == 1 ]]; then echo "dev-build: explain decision=miss reason=$targeted_state_reason"; fi
fi

# Whatever the manifest does not declare does not belong in a staged image. This used to look
# at `bin/` and `libexec/` only, so anything left behind under `lib/` stayed forever - and
# something did: the `.objects-lsrt` link inputs, 72 MB per target, which moved to the build's
# scratch area and would otherwise have sat in every existing tree with nothing to remove them.
# The rule here is the same one `check-staged-image.sh` asserts, deliberately: a prune and a
# check that disagree leave a tree that cannot be made to pass.
prune_stale_program_outputs() {
	local file relative
	declare -A expected=()
	while IFS= read -r relative; do
		expected["$relative"]=1
	done < <(
		jq -r '.programs[] | select(.linkage == "dynamic" and .stage == "volume") | .destination | sub("\\.lsexe$"; "")' <<<"$manifest_json"
		jq -r '.libraries[].destination' <<<"$manifest_json"
	)
	# `logs/` is the build's own per-artifact transcripts, host-side by construction, which the
	# warm snapshot excludes from its output fingerprint for the same reason.
	while IFS= read -r -d '' file; do
		relative="${file#"$artifact_output_root/"}"
		if [[ -z "${expected[$relative]:-}" ]]; then
			rm -f "$file"
		fi
	done < <(find "$artifact_output_root" -type f -not -path "$artifact_log_dir/*" -print0 2>/dev/null)
	find "$artifact_output_root" -depth -type d -empty -delete 2>/dev/null || true
	# The empty-directory sweep above takes `logs/` with it whenever the last build left
	# it empty, and the consumer stage REDIRECTS into that directory rather than creating
	# it - so the next build died on a shell redirect with "No such file or directory".
	# It only ever showed up on a from-scratch build of an architecture, because any
	# earlier build left transcripts behind that kept the directory alive.
	mkdir -p "$artifact_output_root" "$artifact_log_dir"
}

if [[ -z "$selected_artifact" ]]; then prune_stale_program_outputs; fi

warm_input_inventory_file=""
if [[ -z "$selected_artifact" ]]; then
	warm_snapshot_file="$build_root/state/warm-$target.state"
	warm_input_inventory_file="$warm_snapshot_file.inputs"
fi

warm_input_inventory() {
	{
		printf 'format=liber-image-warm-input-v1\n'
		printf 'target=%s\n' "$target"
		printf 'manifest=%s\n' "$manifest_digest"
		printf 'spec=%s\n' "${requested_arguments[@]}"
		printf 'rustflags=%s\n' "$rustflags"
		printf 'cargo-target=%s\n' "$cargo_target"
		printf 'rustc=%s\n' "$(rustc -vV | sha256sum | awk '{print $1}')"
		for tool in "$(command -v cargo)" "$(command -v rustc)" "$(command -v llvm-mc)" "$lld" "$(command -v llvm-ar)" "$(command -v llvm-objcopy)" "$(command -v llvm-readelf)" "$(command -v llvm-strip)"; do
			stat -c 'tool\t%n\t%s\t%y' "$tool"
		done
		for variable in AR CARGO_BUILD_RUSTC CARGO_BUILD_RUSTC_WRAPPER CARGO_BUILD_RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CC CFLAGS RUSTC RUSTC_BOOTSTRAP RUSTC_WORKSPACE_WRAPPER RUSTC_WRAPPER RUSTUP_TOOLCHAIN; do
			printf 'env-%s=%s\n' "$variable" "${!variable-}"
		done
		# THE CONFIGURATION IS AN INPUT, and leaving it out made the warm path answer for the wrong
		# image: a development build after a shipping one found every input unchanged and skipped the
		# phase that stages the quarantine artifact, so the development image came out without it.
		printf 'env-LIBER_DEVELOPMENT=%s\n' "${LIBER_DEVELOPMENT:-0}"
		# AND SO IS THE QUARANTINE ARTIFACT ITSELF, which this build does not produce: it is staged
		# from the audit link's output, so a new link is a new input even though nothing in `src/`
		# moved.
		for quarantine in "$build_root/foreign/pass2/$(public_arch "$target")"/*.lsexe; do
			[[ -f "$quarantine" ]] || continue
			stat -c 'input\t%n\t%s\t%y' "$quarantine"
		done
		find "$root/user" "$root/abi" "$root/boot/protocol" "$root/fs" "$root/proto" "$root/term" "$root/wasm" "$root/wire" "$root/tools/system-manifest" -type f -printf 'input\t%p\t%s\t%T@\n'
		for input in "$root/tools/build-shared.sh" "$root/tools/build-consumer-object.sh" "$root/tools/build-exe-start.sh" "$root/tools/exe-start.rs" "$root/tools/rustc-wrapper.sh" "$root/tools/system-manifest.sh" "$root/../product.conf"; do
			stat -c 'input\t%n\t%s\t%y' "$input"
		done
	} | sort
}

warm_input_fingerprint() {
	warm_input_inventory | sha256sum | awk '{print $1}'
}

warm_output_fingerprint() {
	{
		find "$artifact_output_root" -type f ! -path "$artifact_log_dir/*" -printf 'output\t%p\t%s\t%T@\n' 2>/dev/null || true
		find "$artifact_cache_dir" -type f -printf 'cache\t%p\t%s\t%T@\n' 2>/dev/null || true
		for output in "$build_root/state/exe-start-$target.o" "$build_root/state/exe-start-$target.o.build-key"; do
			if [[ -f "$output" ]]; then stat -c 'output\t%n\t%s\t%y' "$output"; fi
		done
	} | sort | sha256sum | awk '{print $1}'
}

write_warm_snapshot() {
	local input output temporary temporary_inputs
	temporary_inputs="$warm_input_inventory_file.tmp.$$"
	warm_input_inventory >"$temporary_inputs"
	input="$(sha256sum "$temporary_inputs" | awk '{print $1}')"
	output="$(warm_output_fingerprint)"
	temporary="$warm_snapshot_file.tmp.$$"
	{
		printf 'format=liber-image-warm-state-v1\n'
		printf 'input=%s\n' "$input"
		printf 'output=%s\n' "$output"
	} >"$temporary"
	mv "$temporary" "$warm_snapshot_file"
	mv "$temporary_inputs" "$warm_input_inventory_file"
}

find "$artifact_output_root" -type f -name '*.expected' -delete 2>/dev/null || true
find "$artifact_cache_dir" -maxdepth 1 -type f -name '*.tmp.*' -delete 2>/dev/null || true
if [[ -z "$selected_artifact" && "$force_rebuild" == 0 && -f "$warm_snapshot_file" ]]; then
	warm_expected_input="$(sed -n 's/^input=//p' "$warm_snapshot_file")"
	warm_expected_output="$(sed -n 's/^output=//p' "$warm_snapshot_file")"
	warm_actual_inputs="$warm_input_inventory_file.current.$$"
	warm_input_inventory >"$warm_actual_inputs"
	warm_actual_input="$(sha256sum "$warm_actual_inputs" | awk '{print $1}')"
	warm_actual_output="$(warm_output_fingerprint)"
	if [[ -n "$warm_expected_input" && -n "$warm_expected_output" && "$warm_expected_input" == "$warm_actual_input" && "$warm_expected_output" == "$warm_actual_output" ]]; then
		provider_cache_hits="$(jq '.libraries | length' <<<"$manifest_json")"
		executable_cache_hits="$(jq '[.programs[] | select(.linkage == "dynamic" and .stage == "volume" and .name != "dyn_probe")] | length' <<<"$manifest_json")"
		warm_snapshot_hit=1
		verbose_log "build-shared: warm image snapshot hit"
		rm -f "$warm_actual_inputs"
		exit 0
	fi
	if [[ "$warm_expected_input" != "$warm_actual_input" ]]; then
		verbose_log "build-shared: warm image snapshot miss (inputs)"
		if [[ "$verbose" == 1 && -f "$warm_input_inventory_file" ]]; then diff -u "$warm_input_inventory_file" "$warm_actual_inputs" || true; fi
	fi
	if [[ "$warm_expected_output" != "$warm_actual_output" ]]; then verbose_log "build-shared: warm image snapshot miss (outputs)"; fi
	rm -f "$warm_actual_inputs"
fi

source_path() {
	local owner="$1"
	[[ -n "${source_owners[$owner]:-}" ]] || return 1
	printf '%s\n' "${source_owners[$owner]}"
}

# The dirs file `local_dependency_source_digest` reads for a library crate. Named after the crate's
# DIRECTORY rather than a package, because a library row carries kind/artifact/crate/stage/
# destination/features/providers and no package column - which is what stopped this being written
# the first time.
closure_key() {
	local crate_dir="$1"
	printf 'closure-%s\n' "${crate_dir//\//_}"
}

# Every local crate a library compiles against, itself included.
#
# A SHARED LIBRARY'S CACHE KEY HAS TO INCLUDE ITS DEPENDENCIES, and it did not. `provider_source_sha`
# was `source_digest "$crate_dir"` - the library's own directory alone - so changing `abi` left
# `lsrt.lslib` a cache hit, every executable relinked against a runtime still compiled at the old
# revision, and the guest refused them at startup. One missed invalidation silently reverted a change
# for the whole userspace, and the only thing that noticed was a constant whose entire job is to
# notice.
#
# ASKED OF CARGO, not walked. A hand-rolled walk over `path = "..."` was written first and measured
# against cargo across all 111 crates in the tree: 40 disagreed. It could not tell a dependency from
# a `[dev-dependencies]` or an `optional` one, and it does not follow workspace members. Cargo is
# also what the EXECUTABLE closure already uses, so asking it here means the two halves of the build
# answer the same question the same way rather than agreeing by coincidence.
#
# `--all-features`, deliberately. An optional dependency is a real compile input for any row that
# enables its feature - `time-proto` reaches `ipc-client` and `rt` through `shared-image` - and this
# runs before the rows are read, so one over-inclusive answer per crate serves all of them. Erring
# wide costs a rebuild; erring narrow costs the defect this whole function exists to remove.
#
# The cost was measured rather than assumed, because it lands on the incremental path: one call is
# 0.137 s and there are 62 library owners, which is 8 s in sequence and 0.48 s across `nproc`.
library_closure_file() {
	local dir="$1"
	local out="$source_metadata_dir/$(closure_key "$dir").dirs"
	# A FOREIGN SOURCE IS ITS OWN CLOSURE. Cargo is what answers "what else does this compile
	# against" for a Cargo package, and a directory of C sources has no such answer to ask for - what
	# it is built from is the ordered object list on its library row. Writing the directory itself
	# keeps every reader below unchanged: the closure digest is then a digest of this source alone,
	# which is the true one rather than a constant.
	if [[ ! -f "$root/$dir/Cargo.toml" ]]; then
		printf '%s\n' "$dir" >"$out"
		return 0
	fi
	(cd "$root" && cargo metadata --format-version 1 --all-features --manifest-path "$root/$dir/Cargo.toml") |
		jq -r --arg root "$root" '.packages[] | select(.source == null) | .manifest_path | sub("/Cargo.toml$"; "") | sub("^" + $root + "/"; "")' |
		sort -u >"$out"
	# A crate always contains itself, so an empty answer means cargo failed. Said out loud, because
	# the alternative is a closure digest over nothing - a constant, which is a cache that never
	# invalidates: the exact defect this replaced, restored quietly.
	if [[ ! -s "$out" ]]; then
		echo "build-shared: could not read the dependency closure of $dir" >&2
		return 1
	fi
}

declare -A source_file_hashes=()
declare -A build_file_hashes=()
declare -A library_closure_digests=()
timing_event source start
source_inventory_started=$SECONDS
source_inventory_file="$build_scratch/image-sources.$$.inventory"
source_metadata_dir="$build_root/image-source-metadata.$$"
source_roots_file="$source_metadata_dir/roots"
library_closure_roots="$source_metadata_dir/library-closure-roots"
mkdir -p "$(dirname "$source_inventory_file")"
mkdir -p "$source_metadata_dir"

if [[ -n "$selected_artifact" ]]; then
	printf '%s\n' "${selected_specs[@]}" | sed 's/^[^=]*=//'
else
	jq -r '.libraries[].owner' <<<"$manifest_json" | sort -u
fi | while read -r crate; do
	crate_dir="$(source_path "$crate")" || {
		echo "build-shared: library owner $crate has no unique source path" >&2
		exit 1
	}
	printf '%s\n' "$crate_dir" >>"$source_roots_file"
	printf '%s\n' "$crate_dir" >>"$library_closure_roots"
	if [[ "$crate" == *-client-provider ]]; then
		printf '%s\n' "$(source_path "${crate%-provider}")" >>"$source_roots_file"
		printf '%s\n' "$(source_path "${crate%-provider}")" >>"$library_closure_roots"
	fi
done

# The closures, in parallel, before the inventory below - which has to cover the dependencies' files
# or no key over them could be computed later even if someone asked for one.
if [[ -s "$library_closure_roots" ]]; then
	sort -u -o "$library_closure_roots" "$library_closure_roots"
	export root source_metadata_dir
	export -f closure_key library_closure_file
	xargs -a "$library_closure_roots" -P "$(nproc)" -I{} bash -c 'library_closure_file "$1"' _ {}
	cat "$source_metadata_dir"/closure-*.dirs >>"$source_roots_file"
fi

if [[ -n "$selected_artifact" ]]; then
	for program in "${selected_programs[@]}"; do printf '%s\n' "${program_owners[$program]}"; done | sort -u
else
	jq -r '.programs[] | select(.linkage == "dynamic" and .stage == "volume") | .owner' <<<"$manifest_json" | sort -u
fi | while read -r package; do
	[[ -n "$package" ]] || continue
	package_dir="$(source_path "$package")" || {
		echo "build-shared: executable owner $package has no unique source path" >&2
		exit 1
	}
	package_dirs="$source_metadata_dir/$package.dirs"
	printf '%s\n' "$package_dir" >>"$source_roots_file"
	(cd "$root" && cargo metadata --format-version 1 --manifest-path "$package_dir/Cargo.toml") |
		jq -r --arg root "$root" '.packages[] | select(.source == null) | .manifest_path | sub("/Cargo.toml$"; "") | sub("^" + $root + "/"; "")' |
		sort -u >"$package_dirs"
	cat "$package_dirs" >>"$source_roots_file"
done
sort -u -o "$source_roots_file" "$source_roots_file"

# ONE REDIRECTION FOR THE WHOLE INVENTORY, not an append per source: twelve hundred opens of the
# same file were a tenth of a one-file rebuild.
while IFS= read -r -d '' record; do
	hash="${record%% *}"
	source="${record#* }"
	source="${source# }"
	source="${source#./}"
	source_file_hashes[$source]="$hash"
	printf '%s\t%s\n' "$source" "$hash"
done < <(
	cd "$root"
	{
		mapfile -t source_roots <"$source_roots_file"
		find "${source_roots[@]}" -path '*/target' -prune -o -path '*/shared' -prune -o -type f \( -name '*.rs' -o -name '*.c' -o -name '*.h' -o -name 'Cargo.toml' -o -name 'Cargo.lock' -o -name 'rust-toolchain.toml' -o -name '*.ld' \) -print0
		printf 'user/build.rs\0user/user.ld\0user/user-aarch64.ld\0user/user-riscv64.ld\0'
		printf '../product.conf\0'
	} | sort -z | xargs -0 sha256sum --zero
) >>"$source_inventory_file"
source_inventory_seconds=$((SECONDS - source_inventory_started))
timing_event source end

source_file_digest() {
	local source="$1"
	local display="${2:-$source}"
	local key="${source#"$root/"}"
	if [[ "$source" == "$root/../product.conf" ]]; then key="../product.conf"; fi
	if [[ -z "${source_file_hashes[$key]:-}" ]]; then
		printf 'missing:%s\n' "$key"
		return
	fi
	printf '%s  %s\n' "${source_file_hashes[$key]}" "$display"
}

build_file_digest() {
	local file="$1"
	if [[ -n "${build_file_hashes[$file]:-}" ]]; then
		printf '%s\n' "${build_file_hashes[$file]}"
	else
		sha256sum "$file" | awk '{print $1}'
	fi
}

# THE FOREIGN PRODUCER'S IDENTITY, COMPUTED ONCE. Three tools, the flags they are given and the
# sysroot they compile against - each able to change the ABI of an artifact without changing a single
# source byte, which is why they are in the identity record rather than only in this script.
#
# THE VERSION LINES ARE TAKEN WITHOUT A PIPE. `clang --version | head -1` closes the pipe on the
# first line, the writer takes SIGPIPE, and `pipefail` turns that into the status of the build. The
# whole output is captured and the first line taken with parameter expansion, which reads nothing
# early and cannot fail that way.
first_line() {
	local text="$1"
	printf '%s\n' "${text%%$'\n'*}"
}
# The ABI, from the one file that describes it - the cross files and the portable static target's
# build read the same one.
# shellcheck source=../foreign/profile-abi.sh
source "$root/foreign/profile-abi.sh"
foreign_profile_abi "$target" || exit 2
foreign_compiler="$(first_line "$(clang --version)")"
# AND THE TOOLS THEMSELVES, BY CONTENT. A version line names a release; two builds of one release
# are two different compilers, and the difference between them is exactly the kind of thing that
# changes code generation without changing a source byte. The record carries both: the version
# because it is what a person reads, the digest because it is what actually compiled.
foreign_compiler_digest="$(sha256sum "$(command -v clang)" | awk '{print $1}')"
foreign_archiver_digest="$(sha256sum "$(command -v llvm-ar)" | awk '{print $1}')"
foreign_linker_digest="$(sha256sum "$lld" | awk '{print $1}')"
foreign_archiver="$(first_line "$(llvm-ar --version)")"
# `-flavor gnu` BECAUSE `rust-lld` IS THE GENERIC DRIVER. Asked for its version without a flavour it
# prints "lld is a generic driver" to stderr and exits 1, which under `set -e` would either kill the
# build or - as it first did here - leave the field EMPTY. An empty linker identity is worse than a
# failure: the launch path refuses the artifact, and the reason it gives is about a record rather
# than about this line.
foreign_linker="$(first_line "$("$lld" -flavor gnu --version)")"
# THE SYSROOT AS ONE NUMBER: every file under it, by path and by content, in sorted order. A header
# edited after an artifact was built has to change this, or the artifact's identity would claim a
# compile nobody can reproduce.
foreign_sysroot_digest="$( (cd "$root/foreign/profile-sysroot" && find . -type f -print0 | sort -z | xargs -0 sha256sum) | sha256sum | awk '{print $1}')"

rustc_commit="$(rustc -vV | sed -n 's/^commit-hash: //p')"
if [[ ! "$rustc_commit" =~ ^[0-9a-f]{40}$ ]]; then
	echo "build-shared: rustc did not report one commit hash" >&2
	exit 1
fi

build_tool_digest="$({
	sha256sum "$root/tools/build-shared.sh" "$root/tools/build-exe-start.sh" "$root/tools/exe-start.rs" "$root/tools/rustc-wrapper.sh" "$lld"
	for tool in llvm-objcopy llvm-readelf llvm-strip; do
		sha256sum "$(command -v "$tool")"
	done
} | sha256sum | awk '{print $1}')"
object_tool_digest="$(sha256sum "$root/tools/build-consumer-object.sh" | awk '{print $1}')"

library_file() {
	local artifact="$1"
	[[ -n "${library_destinations[$artifact]:-}" ]] || return 1
	printf '%s/%s' "$provider_output_dir" "${library_destinations[$artifact]}"
}

program_file() {
	local artifact="$1"
	local destination="${program_destinations[$artifact]:-}"
	[[ "$destination" == *.lsexe ]] || return 1
	printf '%s/%s' "$artifact_output_root" "${destination%.lsexe}"
}

declare -A crate_source_digests=()
declare -A provider_identity_digests=()

compute_source_digest() {
	local crate_dir="$1"
	local api_dir=""
	local owner="${source_paths[$crate_dir]:-}"
	if [[ "$owner" == *-client-provider ]]; then
		api_dir="$(source_path "${owner%-provider}")"
		if [[ ! -f "$root/$api_dir/Cargo.toml" ]]; then
			echo "build-shared: $crate_dir has no public API crate $api_dir" >&2
			return 1
		fi
	fi
	awk -F '\t' -v crate="$crate_dir/" -v api="${api_dir:+$api_dir/}" '
		function source_file(path) {
			# `.c` AND `.h` BESIDE THE RUST ONES: the files of a foreign source are what its
			# artifact is built from, and a digest that could not see them would be a cache key
			# that never moves. No apostrophe in this comment - it sits inside a single-quoted awk
			# program, where one would end the string.
			return path ~ /\.rs$/ || path ~ /\.c$/ || path ~ /\.h$/ || path ~ /(^|\/)Cargo\.toml$/ || path ~ /(^|\/)Cargo\.lock$/ || path ~ /(^|\/)rust-toolchain\.toml$/
		}
		source_file($1) && (index($1, crate) == 1 || (api != "" && index($1, api) == 1)) {
			print $1
			print $2 "  " $1
		}
	' "$source_inventory_file" | sha256sum | awk '{print $1}'
}

source_digest() {
	local crate_dir="$1"
	if [[ -n "${crate_source_digests[$crate_dir]:-}" ]]; then
		printf '%s\n' "${crate_source_digests[$crate_dir]}"
	else
		compute_source_digest "$crate_dir"
	fi
}

executable_source_digest() {
	# RELATIVE TO THE TREE, AS EVERY NAME HASHED BELOW IS. Callers hand the package's directory as an absolute path,
	# and the names the digest covers were then the tree's own path and the file - so the same sources gave every
	# executable another `source-sha256` in a sealed copy than in place (2026-11-07).
	local crate_dir="${1#"$root/"}"
	local package="$2"
	local artifact="$3"
	if [[ "$package" == tools ]]; then
		(
			# The DEPENDENCY CLOSURE, first, and it was missing.
			#
			# This branch hashed only the tool's own files - its manifest, its lock, `lib.rs`, its own
			# `.rs`, the linker scripts and the product config - so a change anywhere BELOW it was a
			# cache hit and the previously staged binary stayed in the image. `rt` and `abi` are below
			# every one of them.
			#
			# What that costs is not a stale timestamp. An `ABI_VERSION` bump rebuilt the kernel and
			# the services and left nineteen tools untouched, so the image booted with binaries built
			# against the old revision - and `rt`'s handshake did exactly what it is for and refused
			# to run them. The failure surfaced as a governed pipeline producing nothing, three layers
			# from anything that mentions a build.
			#
			# The other branch below has always had this line. This one is the same question asked of
			# a different package, and it should have been the same answer.
			printf 'dependency-closure=%s\n' "${package_source_digests[$package]:-$(local_dependency_source_digest "$crate_dir" "$package")}"
			for source in "$crate_dir/Cargo.toml" "$crate_dir/Cargo.lock" "$crate_dir/src/lib.rs" "$crate_dir/src/$artifact.rs" user/build.rs user/user.ld user/user-aarch64.ld user/user-riscv64.ld ../product.conf; do
				printf '%s\n' "$source"
				if [[ "$source" == /* ]]; then
					source_file_digest "$source" "$source"
				else
					source_file_digest "$root/$source" "$source"
				fi
			done
		) | sha256sum | awk '{print $1}'
		return
	fi
	{
		printf 'dependency-closure=%s\n' "${package_source_digests[$package]:-$(source_digest "$crate_dir")}"
		for source in user/build.rs user/user.ld user/user-aarch64.ld user/user-riscv64.ld ../product.conf; do
			source_file_digest "$root/$source" "$source"
		done
		if [[ "$package" == services ]]; then
			printf 'manifest=%s\n' "$manifest_digest"
		fi
	} | sha256sum | awk '{print $1}'
}

local_dependency_source_digest() {
	local crate_dir="$1"
	local package="$2"
	local exclude_root="${3:-0}"
	local package_dirs package_dir
	package_dirs="$build_root/package-dirs.$$.tmp"
	while IFS= read -r package_dir; do
		if [[ "$exclude_root" == 1 && "$package_dir" == "$crate_dir" ]]; then continue; fi
		printf '%s/\n' "$package_dir"
	done <"$source_metadata_dir/$package.dirs" >"$package_dirs"
	awk -F '\t' '
		NR == FNR {prefix[$1] = 1; next}
		{
			if (!($1 ~ /\.rs$/ || $1 ~ /(^|\/)Cargo\.toml$/ || $1 ~ /(^|\/)Cargo\.lock$/ || $1 ~ /(^|\/)rust-toolchain\.toml$/)) next
			for (dir in prefix) {
				if (index($1, dir) == 1) {
					print $1
					print $2 "  " $1
					break
				}
			}
		}
	' "$package_dirs" "$source_inventory_file" | sha256sum | awk '{print $1}'
	rm -f "$package_dirs"
}

source_digest_roots="$source_metadata_dir/digest-roots"
if [[ -n "$selected_artifact" ]]; then
	printf '%s\n' "${selected_specs[@]}" | sed 's/^[^=]*=//'
else
	jq -r '.libraries[].owner' <<<"$manifest_json" | sort -u
fi | while read -r crate; do
	crate_dir="$(source_path "$crate")"
	printf '%s\n' "$crate_dir" >>"$source_digest_roots"
	if [[ "$crate" == *-client-provider ]]; then printf '%s\n' "$(source_path "${crate%-provider}")" >>"$source_digest_roots"; fi
done
if [[ -z "$selected_artifact" ]] || { [[ "$selected_kind" == library ]] && matches_output '^pix=' printf '%s\n' "${selected_specs[@]}"; }; then
	printf '%s\n' "$(source_path dyn_probe)" >>"$source_digest_roots"
fi
sort -u -o "$source_digest_roots" "$source_digest_roots"
while IFS= read -r crate_dir; do
	crate_source_digests[$crate_dir]="$(compute_source_digest "$crate_dir")"
	# And the closure digest beside it, for the provider key below. Computed here, in a redirect
	# rather than a pipeline, because this is where the map survives - the loops that built the
	# dirs files are subshells and could only leave files behind.
	closure_dirs_file="$source_metadata_dir/$(closure_key "$crate_dir").dirs"
	if [[ -f "$closure_dirs_file" ]]; then
		library_closure_digests[$crate_dir]="$(local_dependency_source_digest "$crate_dir" "$(closure_key "$crate_dir")")"
	fi
done <"$source_digest_roots"

# The flags every foreign object in this image is compiled with, as one string. It is recorded in
# the identity beside the tools, so a flag change moves every digest that names the artifact.
foreign_cflags() {
	# NO TRAILING SPACE WHEN THE ABI ARRAY IS EMPTY, which aarch64's is: the triple fixes that ABI
	# completely. A trailing space in an identity record is a byte inside a digest that nothing means,
	# and the difference between two records that read the same is exactly what a reader cannot see.
	local flags="-ffreestanding -nostdlibinc -fPIC -O2 --target=$foreign_triple ${foreign_abi_flags[*]}"
	printf '%s' "${flags% }"
}

# What SELECTED what was built: the target and the object list, in the order the manifest states it.
# Order is part of the answer - link order decides which definition wins where two objects offer one
# - so a reordered list is a different configuration and gets a different digest.
foreign_configure_digest() {
	local objects="$1"
	{
		printf 'target=%s\n' "$target"
		printf 'objects=%s\n' "$objects"
	} | sha256sum | awk '{print $1}'
}

write_identity_record() {
	local kind="$1"
	local artifact="$2"
	local package="$3"
	local source_sha="$4"
	local feature_set="$5"
	local providers="$6"
	local identity="$7"
	local producer="${8:-rust}"
	local objects="${9:--}"
	local selection="${10:--}"
	local patches="${11:-}"
	local licence="${12:-project}"
	local provider digest slot slot_kind slot_rest candidate first
	{
		# THE COMMON SECTION: what every artifact has, whatever produced it. A reader that only needs
		# to know WHICH artifact this is - the publication path, the compatibility rule's field
		# comparison - reads these seven lines and stops.
		printf 'format=liber-image-identity-v2\n'
		printf 'kind=%s\n' "$kind"
		printf 'artifact=%s\n' "$artifact"
		printf 'package=%s\n' "$package"
		printf 'source-sha256=%s\n' "$source_sha"
		printf 'target=%s\n' "$target"
		printf 'profile=release\n'
		# THE LANGUAGE SECTION: keyed by producer, and the key comes first so a reader knows what the
		# lines under it mean before it reads them. Identity still covers the whole record - a
		# consumer HASHES this section, it does not parse it - so a provider that changed its
		# compiler or its flags changes every digest that names it.
		case "$producer" in
		rust)
			printf 'language=rust\n'
			printf 'rustc-commit=%s\n' "$rustc_commit"
			printf 'rustflags=%s\n' "$rustflags"
			printf 'features=%s\n' "$feature_set"
			;;
		foreign)
			printf 'language=foreign\n'
			printf 'compiler=%s\n' "$foreign_compiler"
			printf 'compiler-sha256=%s\n' "$foreign_compiler_digest"
			printf 'archiver=%s\n' "$foreign_archiver"
			printf 'archiver-sha256=%s\n' "$foreign_archiver_digest"
			printf 'linker=%s\n' "$foreign_linker"
			printf 'linker-sha256=%s\n' "$foreign_linker_digest"
			printf 'cflags=%s\n' "$(foreign_cflags)"
			printf 'sysroot-sha256=%s\n' "$foreign_sysroot_digest"
			printf 'configure-sha256=%s\n' "$(foreign_configure_digest "$objects")"
			# THE FINAL OBJECTS, which are what actually went into the link. Everything above says
			# what SHOULD produce them; this says what did, so a record cannot describe one compile
			# and an artifact be another.
			printf 'objects-sha256=%s\n' "$foreign_objects_digest"
			# THE PATCH SERIES AND THE LICENCE. Both are empty or `project` for a source this tree
			# wrote, and both are here because the FORMAT has to be able to carry them: an imported
			# artifact whose sources were patched, or which is carried under somebody else-s licence,
			# is one whose record must say so - and a field added later is a field every artifact
			# built before it is silent about.
			printf 'patches-sha256=%s\n' "$patches"
			printf 'licence=%s\n' "$licence"
			;;
		*)
			echo "build-shared: $artifact has unknown producer '$producer'" >&2
			return 1
			;;
		esac
		for provider in $(tr ' ' '\n' <<<"$providers" | sort); do
			[[ -n "$provider" ]] || continue
			if [[ -z "${provider_identity_digests[$provider]:-}" ]]; then
				echo "build-shared: $artifact has no identity for provider $provider" >&2
				return 1
			fi
			digest="${provider_identity_digests[$provider]}"
			printf 'provider=%s:%s\n' "$provider" "$digest"
		done
		# THE SLOTS COME LAST, AFTER THE PROVIDERS AND NEVER INTERLEAVED. The provider list is read
		# as strictly ascending, which is what makes a duplicate impossible to express; a slot line
		# in the middle of it would break that reading for no benefit.
		#
		# EACH CANDIDATE BY NAME AND BY DIGEST, IN THE CONSUMER-S OWN ORDER. The order is the
		# preference order and is part of what is signed, so "which one runs" is a decision this
		# build makes and a launch may narrow - never widen.
		if [[ "$selection" != - ]]; then
			while IFS= read -r slot; do
				[[ -n "$slot" ]] || continue
				slot_kind="${slot%%:*}"
				slot_rest="${slot##*:}"
				printf 'selection=%s:' "$slot_kind"
				first=1
				for candidate in $(tr ',' ' ' <<<"$slot_rest"); do
					if [[ -z "${provider_identity_digests[$candidate]:-}" ]]; then
						echo "build-shared: $artifact has no identity for selection candidate $candidate" >&2
						return 1
					fi
					if [[ "$first" == 0 ]]; then printf ','; fi
					# THE STAGED NAME, WITH ITS SUFFIX, AND A `provider=` LINE CARRIES THE BARE ONE.
					# The two lines answer different questions: a provider is already in the
					# dependency set, so its line names the provider a dependency RESOLVED TO, while
					# a candidate has to be LOOKED UP before anything about it is known - and what a
					# launch looks up is the staged artifact.
					printf '%s.lslib=%s' "$candidate" "${provider_identity_digests[$candidate]}"
					first=0
				done
				printf '\n'
			done < <(tr ';' '\n' <<<"$selection")
		fi
	} >"$identity"
}

write_identity_note() {
	local record="$1"
	local note="$2"
	local record_len padding escaped
	record_len="$(stat -c %s "$record")"
	if ((record_len == 0 || record_len > 8192)); then
		echo "build-shared: identity record has invalid length $record_len" >&2
		return 1
	fi
	# The note header, written with the shell's own printf rather than through `xxd -r -p`.
	#
	# `xxd` is not in coreutils - it ships with vim - and it was this build's ONLY use of it, for
	# twenty fixed bytes. A machine without vim installed could not build the system, which is a
	# dependency nobody would guess from what the note is for.
	#
	# The bytes are an ELF note: namesz (6, for "LIBER\0"), descsz (the record's length, little
	# endian), type (1), then the name padded to four bytes. The inner printf builds the ESCAPES as
	# text - a command substitution cannot carry the NUL bytes themselves - and `%b` turns them into
	# the bytes on the way to the file.
	escaped="$(printf '\\x06\\x00\\x00\\x00\\x%02x\\x%02x\\x%02x\\x%02x\\x01\\x00\\x00\\x00LIBER\\x00\\x00\\x00' \
		"$((record_len & 0xff))" "$(((record_len >> 8) & 0xff))" "$(((record_len >> 16) & 0xff))" "$(((record_len >> 24) & 0xff))")"
	printf '%b' "$escaped" >"$note"
	cat "$record" >>"$note"
	padding=$(((4 - record_len % 4) % 4))
	if ((padding != 0)); then head -c "$padding" /dev/zero >>"$note"; fi
}

verify_identity_note() {
	local elf="$1"
	local identity="$2"
	local note dumped_note
	note="$(mktemp "$build_scratch/identity-note.XXXXXX")"
	dumped_note="$(mktemp "$build_scratch/identity-note.XXXXXX")"
	rm -f "$dumped_note"
	# Name an explicit output. Given one file, llvm-objcopy edits it in place, so verifying a
	# staged artifact would republish identical bytes under a new inode and mtime and defeat
	# every stat-keyed cache downstream of it.
	if ! write_identity_note "$identity" "$note" || ! llvm-objcopy --dump-section .note.liber.identity="$dumped_note" "$elf" /dev/null 2>/dev/null || ! cmp -s "$note" "$dumped_note"; then
		rm -f "$note" "$dumped_note"
		return 1
	fi
	rm -f "$note" "$dumped_note"
}

emit_identity() {
	local elf="$1"
	local identity="$2"
	local note
	note="$(mktemp "$build_scratch/identity-note.XXXXXX")"
	if ! write_identity_note "$identity" "$note" || ! llvm-objcopy --add-section .note.liber.identity="$note" --set-section-flags .note.liber.identity=alloc,readonly "$elf" || ! verify_identity_note "$elf" "$identity"; then
		rm -f "$note"
		echo "build-shared: $elf identity note differs from its record" >&2
		exit 1
	fi
	rm -f "$note"
}

artifact_cache_record() {
	local kind="$1"
	local manifest_row="$2"
	local identity="$3"
	local extra="$4"
	printf 'format=liber-image-artifact-inputs-v1\n'
	printf 'build-tools=%s\n' "$build_tool_digest"
	printf 'kind=%s\n' "$kind"
	printf 'manifest=%s\n' "$manifest_row"
	printf 'extra=%s\n' "$extra"
	cat "$identity"
}

artifact_audit_cache_valid() {
	local record_file="$1"
	local expected_key="$2"
	local actual_hash="$3"
	local identity_hash="$4"
	local expected_needed="$5"
	local needed index last_index
	local -a record=()
	local -a expected_needed_lines=()
	[[ -f "$record_file" ]] || return 1
	mapfile -t record <"$record_file" || return 1
	if ((${#record[@]} < 7)); then return 1; fi
	last_index=$((${#record[@]} - 1))
	if [[ "${record[0]}" != "format=liber-image-audit-cache-v3" || "${record[1]}" != "schema=elf64-et-dyn-needed-wx-identity-record-v1" || "${record[2]}" != "build-key=$expected_key" || "${record[3]}" != "elf=$actual_hash" || "${record[4]}" != "identity=$identity_hash" || "${record[5]}" != "needed" || "${record[$last_index]}" != "end" ]]; then return 1; fi
	while IFS= read -r needed; do
		[[ -n "$needed" ]] || continue
		expected_needed_lines+=("$needed")
	done <<<"$expected_needed"
	if ((${#expected_needed_lines[@]} != last_index - 6)); then return 1; fi
	for ((index = 0; index < ${#expected_needed_lines[@]}; index += 1)); do
		if [[ "${record[$((index + 6))]}" != "${expected_needed_lines[$index]}" ]]; then return 1; fi
	done
}

record_artifact_audit() {
	local record_file="$1"
	local expected_key="$2"
	local actual_hash="$3"
	local identity_hash="$4"
	local expected_needed="$5"
	{
		printf 'format=liber-image-audit-cache-v3\n'
		printf 'schema=elf64-et-dyn-needed-wx-identity-record-v1\n'
		printf 'build-key=%s\n' "$expected_key"
		printf 'elf=%s\n' "$actual_hash"
		printf 'identity=%s\n' "$identity_hash"
		printf 'needed\n'
		if [[ -n "$expected_needed" ]]; then printf '%s\n' "$expected_needed"; fi
		printf 'end\n'
	} >"$record_file.tmp.$$"
	mv "$record_file.tmp.$$" "$record_file"
}

artifact_cache_valid() {
	local out="$1"
	local cache_prefix="$2"
	local expected_key="$3"
	local expected_identity="$4"
	local expected_needed="$5"
	local actual_needed actual_hash identity_hash program_headers dynamic_section
	[[ -f "$out" && -f "$cache_prefix.build-key" && -f "$cache_prefix.sha256" ]] || return 1
	[[ "$(<"$cache_prefix.build-key")" == "$expected_key" ]] || return 1
	actual_hash="$(build_file_digest "$out")" || return 1
	[[ "$(<"$cache_prefix.sha256")" == "$actual_hash" ]] || return 1
	verify_identity_note "$out" "$expected_identity" || return 1
	identity_hash="$(build_file_digest "$expected_identity")" || return 1
	if artifact_audit_cache_valid "$cache_prefix.audit" "$expected_key" "$actual_hash" "$identity_hash" "$expected_needed"; then return 0; fi
	matches_output 'Type:.*DYN' llvm-readelf -h "$out" || return 1
	actual_needed="$(llvm-readelf -d "$out" 2>/dev/null | sed -n 's/.*Shared library: \[\([^]]*\)\].*/\1/p' | sort -u)" || return 1
	[[ "$actual_needed" == "$expected_needed" ]] || return 1
	program_headers="$(llvm-readelf -l "$out")" || return 1
	! grep -q 'INTERP' <<<"$program_headers" || return 1
	dynamic_section="$(llvm-readelf -d "$out")" || return 1
	! grep -Eq '\((RPATH|RUNPATH|TEXTREL)\)' <<<"$dynamic_section" || return 1
	llvm-readelf -l "$out" | awk '$1 == "LOAD" && $0 ~ /W/ && $0 ~ /E/ {bad=1} END {exit bad}' || return 1
	verify_identity_note "$out" "$expected_identity" || return 1
	record_artifact_audit "$cache_prefix.audit" "$expected_key" "$actual_hash" "$identity_hash" "$expected_needed"
}

record_artifact_cache() {
	local out="$1"
	local cache_prefix="$2"
	local key="$3"
	local inputs="$4"
	mkdir -p "$artifact_cache_dir" "$build_scratch"
	printf '%s\n' "$key" >"$cache_prefix.build-key.tmp"
	build_file_hashes[$out]="$(sha256sum "$out" | awk '{print $1}')"
	printf '%s\n' "${build_file_hashes[$out]}" >"$cache_prefix.sha256.tmp"
	mv "$cache_prefix.build-key.tmp" "$cache_prefix.build-key"
	mv "$cache_prefix.sha256.tmp" "$cache_prefix.sha256"
	mv "$inputs" "$cache_prefix.inputs"
	rm -f "$cache_prefix.audit-key" "$cache_prefix.audit"
}

object_cache_record() {
	local consumer="$1"
	local package="$2"
	local source_sha="$3"
	local providers="$4"
	local provider
	printf 'format=liber-image-object-inputs-v1\n'
	printf 'compile-tool=%s\n' "$object_tool_digest"
	printf 'cargo-config=%s\n' "$image_target_config_value"
	printf 'consumer=%s\n' "$consumer"
	printf 'package=%s\n' "$package"
	printf 'source=%s\n' "$source_sha"
	printf 'features=shared-image\n'
	for provider in $providers; do
		printf 'provider-api=%s:%s\n' "$provider" "${provider_compile_digests[$provider]}"
	done
}

object_cache_valid() {
	local object="$1"
	local cache_prefix="$2"
	local expected_key="$3"
	local actual_hash definitions
	[[ -f "$object" && -f "$cache_prefix.build-key" && -f "$cache_prefix.sha256" ]] || return 1
	[[ "$(cat "$cache_prefix.build-key")" == "$expected_key" ]] || return 1
	actual_hash="$(build_file_digest "$object")" || return 1
	[[ "$(cat "$cache_prefix.sha256")" == "$actual_hash" ]] || return 1
	matches_output 'Type:.*REL' llvm-readelf -h "$object" || return 1
	definitions="$(llvm-readelf --wide --symbols "$object" | awk '$5 == "GLOBAL" && $7 != "UND" && $8 != "" {print $8}' | sort -u)"
	[[ "$definitions" == __user_main ]]
}

record_object_cache() {
	local object="$1"
	local cache_prefix="$2"
	local key="$3"
	local inputs="$4"
	printf '%s\n' "$key" >"$cache_prefix.build-key.tmp"
	build_file_hashes[$object]="$(sha256sum "$object" | awk '{print $1}')"
	printf '%s\n' "${build_file_hashes[$object]}" >"$cache_prefix.sha256.tmp"
	mv "$cache_prefix.build-key.tmp" "$cache_prefix.build-key"
	mv "$cache_prefix.sha256.tmp" "$cache_prefix.sha256"
	mv "$inputs" "$cache_prefix.inputs"
}

object_reference_valid() {
	local reference="$1"
	local object="$2"
	local key="$3"
	local cache_prefix="$4"
	local object_hash object_bytes
	local -a record=()
	[[ -f "$reference" && -f "$object" && -f "$cache_prefix.build-key" && -f "$cache_prefix.sha256" ]] || return 1
	[[ "$(<"$cache_prefix.build-key")" == "$key" ]] || return 1
	object_hash="$(<"$cache_prefix.sha256")"
	object_bytes="$(stat -c %s "$object")"
	mapfile -t record <"$reference" || return 1
	[[ "${#record[@]}" == 5 && "${record[0]}" == "format=liber-image-object-reference-v1" && "${record[1]}" == "key=$key" && "${record[2]}" == "file=$(basename "$object")" && "${record[3]}" == "sha256=$object_hash" && "${record[4]}" == "bytes=$object_bytes" ]]
}

record_object_reference() {
	local reference="$1"
	local object="$2"
	local key="$3"
	local cache_prefix="$4"
	local consumer="$5"
	{
		printf 'format=liber-image-object-reference-v1\n'
		printf 'key=%s\n' "$key"
		printf 'file=%s\n' "$(basename "$object")"
		printf 'sha256=%s\n' "$(<"$cache_prefix.sha256")"
		printf 'bytes=%s\n' "$(stat -c %s "$object")"
	} >"$reference.tmp.$$"
	mv "$reference.tmp.$$" "$reference"
	prune_object_generations "$consumer" "$key"
}

# Keep one object generation per consumer: the one the reference above now names.
#
# The object cache is addressed by a digest of its inputs, so every distinct source content used
# to leave a generation behind and nothing ever removed one. Keeping them buys an instant rebuild
# when an edit is undone or a branch is switched back, and costs a set that grows with edit
# history rather than with the artifact count - and the targeted state path set is built by a
# `find` over that same directory. A build cache that remembers ten versions of one tool is also
# not what anyone expects it to be doing.
#
# Pruning happens only after the new reference is in place, so an interrupted build can lose an
# older generation but never the current one. The key is matched as a full 64-character digest
# rather than by prefix: consumer names collide by prefix (`ls` and `lsblk`), and a glob would
# eventually delete the wrong tool's cache.
prune_object_generations() {
	local consumer="$1"
	local keep="$2"
	local path base rest
	while IFS= read -r path; do
		base="${path##*/}"
		rest="${base#object-$consumer-}"
		[[ "$rest" != "$base" ]] || continue
		[[ "$rest" =~ ^[0-9a-f]{64}(\.[a-z0-9-]+)?$ ]] || continue
		[[ "${rest:0:64}" != "$keep" ]] || continue
		rm -f "$path"
	done < <(find "$artifact_cache_dir" -maxdepth 1 -type f -name "object-$consumer-*" -print)
}

# Per-artifact fast state for the full graph. Proving a warm graph from scratch dumps the
# identity note out of every staged ELF, re-derives every cache key and re-audits the whole
# provider export graph, so concluding that nothing moved costs tens of seconds of process
# spawns. A state records the plan edges that decide one artifact next to a stat signature
# for each file feeding it, so an unchanged artifact is settled by string comparison against
# a single batched stat of the entire graph. The targeted path keeps its own state; this one
# only serves the full build, where the whole-image snapshot is all-or-nothing and any single
# edit drops every artifact back onto the slow proof.
declare -A artifact_state_header=()
declare -A artifact_state_entries=()
declare -A artifact_state_result=()
declare -A artifact_state_stat=()
declare -A artifact_state_hit=()
artifact_state_plan=""
artifact_state_enabled=0
artifact_state_misses=0

load_artifact_states() {
	local key rest
	local -a paths=()
	artifact_state_enabled=1
	# Split on the first tab by hand. Manifest rows carry tabs and can end in one, and `read`
	# with a tab IFS would trim the trailing field away and never match the row it recorded.
	while IFS= read -r rest; do
		key="${rest%%$'\t'*}"
		rest="${rest#*$'\t'}"
		case "$rest" in
		entry$'\t'*) artifact_state_entries[$key]+="${rest#entry$'\t'}"$'\n' ;;
		result$'\t'*) artifact_state_result[$key]="${rest#result$'\t'}" ;;
		*) artifact_state_header[$key]+="$rest"$'\n' ;;
		esac
	done < <(awk 'FNR == 1 { key = FILENAME; sub(/^.*\/state-/, "", key) } { print key "\t" $0 }' "$artifact_cache_dir"/state-* 2>/dev/null)
	if ((${#artifact_state_entries[@]} == 0)); then return 0; fi
	mapfile -t paths < <(printf '%s' "${artifact_state_entries[@]}" | cut -f1 | sort -u)
	while IFS= read -r rest; do
		artifact_state_stat[${rest%%$'\t'*}]="$rest"
	done < <(stat -Lc $'%n\t%F\t%s\t%i\t%y\t%z' -- "${paths[@]}" 2>/dev/null)
	return 0
}

# A provider that did not prove itself invalidates its consumers: a relinked provider changes
# the identity digest its consumers embed, and this comparison never reads the staged bytes.
artifact_state_valid() {
	local key="$1"
	local header="$2"
	local providers="$3"
	local line provider
	((artifact_state_enabled == 1)) || return 1
	# A forced rebuild still records fresh state, so the run after it is fast again; it just
	# refuses to trust any of it.
	[[ "$force_rebuild" == 0 ]] || return 1
	[[ -n "${artifact_state_entries[$key]:-}" ]] || return 1
	[[ "${artifact_state_header[$key]:-}" == "$header" ]] || return 1
	for provider in $providers; do
		[[ -n "${artifact_state_hit[$provider]:-}" ]] || return 1
	done
	while IFS= read -r line; do
		[[ -n "$line" ]] || continue
		[[ "${artifact_state_stat[${line%%$'\t'*}]:-}" == "$line" ]] || return 1
	done <<<"${artifact_state_entries[$key]}"
	return 0
}

write_artifact_state() {
	local key="$1"
	local header="$2"
	local result="$3"
	shift 3
	local file temporary path
	((artifact_state_enabled == 1)) || return 0
	file="$artifact_cache_dir/state-$key"
	temporary="$file.tmp.$$"
	{
		printf '%s' "$header"
		if [[ -n "$result" ]]; then printf 'result\t%s\n' "$result"; fi
		for path in "$@"; do
			if [[ -n "$path" && -e "$path" ]]; then printf '%s\n' "$path"; fi
		done | sort -u | xargs -r -d '\n' stat -Lc $'entry\t%n\t%F\t%s\t%i\t%y\t%z' --
	} >"$temporary"
	mv "$temporary" "$file"
}

manifest_library_row() {
	[[ -n "${library_rows[$1]:-}" ]] || return 1
	printf '%s\n' "${library_rows[$1]}"
}

audit_library_destinations() {
	local expected actual
	expected="$(jq -r '.libraries[].destination' <<<"$manifest_json" | sort)"
	actual="$(find "$provider_output_dir/lib" -type f -name '*.lslib' -printf 'lib/%P\n' 2>/dev/null | sort)"
	if [[ "$actual" != "$expected" ]]; then
		echo "build-shared: staged library paths differ from the manifest" >&2
		diff -u <(printf '%s\n' "$expected") <(printf '%s\n' "$actual") >&2 || true
		exit 1
	fi
}

audit_program_destinations() {
	local expected actual quarantine
	# A QUARANTINE PROGRAM IS EXPECTED ONLY WHERE IT CAN EXIST: in the development configuration, and
	# only when the audit link has produced it. Its link comes from an upstream this tree does not
	# carry, so a shipping image is RIGHT not to have it and a tree without the upstream has nothing
	# to stage - requiring it in either case would fail a build that is behaving correctly.
	expected="$(jq -r '.programs[] | select(.linkage == "dynamic" and .stage == "volume") | .destination | sub("\\.lsexe$"; "")' <<<"$manifest_json" | sort)"
	while IFS= read -r quarantine; do
		[[ -n "$quarantine" ]] || continue
		if [[ "${LIBER_DEVELOPMENT:-0}" != 1 || ! -f "$build_root/foreign/pass2/$(public_arch "$target")/$quarantine.lsexe" ]]; then
			expected="$(grep -vx "libexec/$quarantine" <<<"$expected" || true)"
		fi
	done < <(jq -r '.programs[] | select(.producer == "audit") | .name' <<<"$manifest_json")
	actual="$(find "$artifact_output_root" -type f \( -path "$artifact_output_root/bin/*" -o -path "$artifact_output_root/libexec/*" \) -printf '%P\n' 2>/dev/null | sort)"
	if [[ "$actual" != "$expected" ]]; then
		echo "build-shared: staged program paths differ from the manifest" >&2
		diff -u <(printf '%s\n' "$expected") <(printf '%s\n' "$actual") >&2 || true
		exit 1
	fi
}

manifest_specs="$(jq -r '.libraries[] | "\(.name)=\(.owner)"' <<<"$manifest_json" | sort)"
requested_specs="$(for spec in "$@"; do if [[ "$spec" == *=* ]]; then printf '%s\n' "$spec"; else printf '%s=%s\n' "$spec" "$spec"; fi; done | sort)"
if [[ -z "$selected_artifact" && "$requested_specs" != "$manifest_specs" ]]; then
	echo "build-shared: requested libraries differ from the manifest" >&2
	diff -u <(printf '%s\n' "$manifest_specs") <(printf '%s\n' "$requested_specs") >&2 || true
	exit 1
fi
dynamic_rows() {
	jq -r --arg artifact "$selected_artifact" --arg kind "$selected_kind" '
		def depends_on($root; $name; $wanted):
			$name == $wanted or any($root.libraries[$name].providers[]?;
				depends_on($root; .; $wanted));
		. as $root | .programs[] |
		select(.linkage == "dynamic" and .stage == "volume" and .name != "dyn_probe") |
		select($artifact == "" or
			($kind == "program" and .name == $artifact) or
			($kind == "library" and any(.providers[]?; depends_on($root; .; $artifact)))) |
		["dynamic", .name, .owner, "volume", .destination, .producer,
			(if (.selection | length) == 0 then "-"
			 else ([.selection[] | "\(.kind):\(.symbols | join("+")):\(.candidates | join(","))"] | join(";")) end),
			(.providers | join(" "))] | @tsv
	' <<<"$manifest_json" | sort -k2,2
}

build_file_hash_inventory() {
	local artifact file kind consumer crate stage providers record hash
	if [[ -n "$selected_artifact" ]]; then
		printf '%s\n' "${selected_specs[@]}" | sed 's/=.*//'
	else
		jq -r '.libraries[].name' <<<"$manifest_json"
	fi | while read -r artifact; do
		file="$(library_file "$artifact")"
		if [[ -f "$file" ]]; then printf '%s\0' "$file"; fi
	done
	while read -r kind consumer crate stage destination producer selection providers; do
		file="$artifact_output_root/${destination%.lsexe}"
		if [[ -f "$file" ]]; then printf '%s\0' "$file"; fi
	done < <(dynamic_rows)
	if [[ -z "$selected_artifact" ]] || { [[ "$selected_kind" == library ]] && matches_output '^pix=' printf '%s\n' "${selected_specs[@]}"; }; then
		file="$(program_file dyn_probe)"
		if [[ -f "$file" ]]; then printf '%s\0' "$file"; fi
	fi
	if [[ -n "$selected_artifact" ]]; then
		for consumer in "${selected_programs[@]}"; do
			find "$artifact_cache_dir" -maxdepth 1 -type f -name "object-$consumer-*.o" -print0 2>/dev/null || true
		done
	else
		find "$artifact_cache_dir" -maxdepth 1 -type f -name 'object-*.o' -print0 2>/dev/null || true
	fi
}

while IFS= read -r -d '' record; do
	hash="${record%% *}"
	file="${record#* }"
	file="${file# }"
	build_file_hashes[$file]="$hash"
done < <(build_file_hash_inventory | sort -z -u | xargs -0 -r sha256sum --zero)

timing_event graph start
image_graph_started=$SECONDS
image_graph=""
requested_artifact_names="$(printf '%s\n' "$@" | sed 's/=.*//')"
if grep -Fqx -- lsrt <<<"$requested_artifact_names"; then
	image_target="$build_root/cargo/image-$target"
	image_target_config="$build_root/state/cargo-$target.config"
	image_graph="$build_root/state/cargo-$target.jsonl"
	image_graph_errors="$build_root/state/cargo-$target.stderr"
	image_seed="$build_root/state/image-seed-$target.o"
	target_spec_digest="$(if [[ -f "$cargo_target" ]]; then sha256sum "$cargo_target" | awk '{print $1}'; else printf '%s' "$cargo_target" | sha256sum | awk '{print $1}'; fi)"
	image_target_config_value="$({
		printf 'format=liber-image-cargo-cache-v1\n'
		printf 'workspace=%s\n' "$root"
		printf 'rustc=%s\n' "$(rustc -vV | sha256sum | awk '{print $1}')"
		printf 'cargo=%s\n' "$(cargo -V)"
		printf 'rustc-wrapper=%s\n' "$rustc_wrapper_digest"
		printf 'target=%s\n' "$target"
		printf 'target-spec=%s\n' "$target_spec_digest"
		printf 'profile=release\n'
		printf 'rustflags=%s\n' "$rustflags"
		printf 'cargo-target-flags=%s\n' "${cargo_target_flags[*]}"
		printf 'build-std=core,alloc,compiler_builtins\n'
		printf 'build-std-features=compiler-builtins-mem\n'
		printf 'features=shared-image\n'
		for config in "$root/user/.cargo/config.toml" "$root/user/rust-toolchain.toml"; do
			if [[ -f "$config" ]]; then
				printf 'config=%s:%s\n' "${config#"$root/"}" "$(sha256sum "$config" | awk '{print $1}')"
			fi
		done
		for variable in AR CARGO_BUILD_RUSTC CARGO_BUILD_RUSTC_WRAPPER CARGO_BUILD_RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CC CFLAGS RUSTC RUSTC_BOOTSTRAP RUSTC_WORKSPACE_WRAPPER RUSTC_WRAPPER RUSTUP_TOOLCHAIN; do
			printf 'env-%s=%s\n' "$variable" "${!variable-}"
		done
	} | sha256sum | awk '{print $1}')"
	if [[ "$force_rebuild" == 1 || ! -f "$image_target_config" || "$(cat "$image_target_config")" != "$image_target_config_value" ]]; then
		verbose_log "build-shared: Cargo cache miss (global build configuration)"
		rm -rf "$image_target"
		mkdir -p "$(dirname "$image_target_config")"
		printf '%s\n' "$image_target_config_value" >"$image_target_config.tmp"
		mv "$image_target_config.tmp" "$image_target_config"
	else
		verbose_log "build-shared: Cargo cache hit (global build configuration)"
	fi
	service_seed="$build_root/state/services-seed-$target.o"
	service_seed_errors="$build_root/state/services-seed-$target.stderr"
	if [[ -n "$selected_artifact" ]]; then
		image_graph_key_file="$build_root/state/cargo-$target.graph-key-$selected_kind-$selected_artifact"
	else
		image_graph_key_file="$build_root/state/cargo-$target.graph-key"
	fi
	image_graph_source_digest="$({
		if [[ -n "$selected_artifact" ]]; then
			printf '%s\n' "${selected_specs[@]}" | sed 's/^[^=]*=//'
		else
			jq -r '.libraries[].owner' <<<"$manifest_json" | sort -u
		fi | while read -r crate; do
			crate_dir="$(source_path "$crate")"
			printf '%s=%s\n' "$crate_dir" "$(source_digest "$crate_dir")"
		done
		for source in "$root/user/build.rs" "$root/../product.conf"; do
			source_file_digest "$source"
		done
		# AND THE SERVICES CRATE, whose seed is built in the same graph: a provider it depends on without the image's
		# features is a second archive of that provider, and a graph cached from before the dependency hid it until a
		# target built its graph afresh.
		printf 'services=%s\n' "$(source_digest "$(source_path services)")"
	} | sha256sum | awk '{print $1}')"
	image_graph_key="$({
		printf 'format=liber-image-graph-cache-v1\n'
		printf 'build-tools=%s\n' "$build_tool_digest"
		printf 'cargo-config=%s\n' "$image_target_config_value"
		printf 'provider-sources=%s\n' "$image_graph_source_digest"
	} | sha256sum | awk '{print $1}')"
	image_graph_valid=0
	if [[ "$force_rebuild" == 0 && -f "$image_graph_key_file" && "$(cat "$image_graph_key_file")" == "$image_graph_key" && -f "$image_graph" && -f "$image_graph_errors" && -f "$image_seed" && -f "$service_seed" && -f "$service_seed_errors" ]] && matches_output 'Type:.*REL' llvm-readelf -h "$image_seed" && matches_output 'Type:.*REL' llvm-readelf -h "$service_seed" && grep -q 'duplicate symbol: __rustc::__rust_alloc_error_handler' "$image_graph_errors" && grep -q 'duplicate symbol: __rustc::__rust_no_alloc_shim_is_unstable_v2' "$image_graph_errors" && grep -q 'duplicate symbol: __rustc::__rust_alloc_error_handler' "$service_seed_errors" && grep -q 'duplicate symbol: __rustc::__rust_no_alloc_shim_is_unstable_v2' "$service_seed_errors"; then
		image_graph_valid=1
		verbose_log "build-shared: Cargo image graph cache hit"
	else
		verbose_log "build-shared: Cargo image graph cache miss"
		rm -f "$image_seed" "$service_seed"
		set +e
		(
			cd "$root/$(source_path tools)"
			CARGO_TARGET_DIR="$image_target" RUST_MIN_STACK="$rust_min_stack" RUSTFLAGS="$rustflags" cargo "${cargo_target_flags[@]}" -Z build-std=core,alloc,compiler_builtins -Z build-std-features=compiler-builtins-mem rustc --release --target "$cargo_target" --bin date --no-default-features --features shared-image --message-format=json-render-diagnostics -- --emit="obj=$image_seed"
		) >"$image_graph" 2>"$image_graph_errors"
		graph_status=$?
		set -e
		if [[ "$graph_status" != 101 || ! -f "$image_seed" ]] || ! matches_output 'Type:.*REL' llvm-readelf -h "$image_seed"; then
			echo "build-shared: Cargo image graph did not stop after emitting its ET_REL seed object" >&2
			exit 1
		fi
		if ! grep -q 'duplicate symbol: __rustc::__rust_alloc_error_handler' "$image_graph_errors" || ! grep -q 'duplicate symbol: __rustc::__rust_no_alloc_shim_is_unstable_v2' "$image_graph_errors"; then
			echo "build-shared: Cargo image graph failed outside the expected final-link shim boundary" >&2
			exit 1
		fi
		set +e
		(
			cd "$root/$(source_path services)"
			CARGO_TARGET_DIR="$image_target" RUST_MIN_STACK="$rust_min_stack" RUSTFLAGS="$rustflags" cargo "${cargo_target_flags[@]}" -Z build-std=core,alloc,compiler_builtins -Z build-std-features=compiler-builtins-mem rustc --release --target "$cargo_target" --bin component_host --no-default-features --features shared-image --message-format=json-render-diagnostics -- --emit="obj=$service_seed"
		) >>"$image_graph" 2>"$service_seed_errors"
		service_seed_status=$?
		set -e
		if [[ "$service_seed_status" != 101 || ! -f "$service_seed" ]] || ! matches_output 'Type:.*REL' llvm-readelf -h "$service_seed"; then
			echo "build-shared: services image graph did not stop after emitting its ET_REL seed object" >&2
			exit 1
		fi
		if ! grep -q 'duplicate symbol: __rustc::__rust_alloc_error_handler' "$service_seed_errors" || ! grep -q 'duplicate symbol: __rustc::__rust_no_alloc_shim_is_unstable_v2' "$service_seed_errors"; then
			echo "build-shared: services image graph failed outside the expected final-link shim boundary" >&2
			exit 1
		fi
		printf '%s\n' "$image_graph_key" >"$image_graph_key_file.tmp"
		mv "$image_graph_key_file.tmp" "$image_graph_key_file"
	fi
fi
image_graph_seconds=$((SECONDS - image_graph_started))
timing_event graph end

if [[ -z "$selected_artifact" ]]; then
	artifact_state_plan="$({
		printf 'format=liber-artifact-state-v1\n'
		printf 'target=%s\n' "$target"
		printf 'rustflags=%s\n' "$rustflags"
		printf 'cargo-target=%s\n' "$cargo_target"
		printf 'manifest=%s\n' "$manifest_digest"
		printf 'build-tools=%s\n' "$build_tool_digest"
		printf 'object-tool=%s\n' "$object_tool_digest"
		printf 'rustc-commit=%s\n' "$rustc_commit"
		printf 'cargo-config=%s\n' "${image_target_config_value:-standalone}"
	} | sha256sum | awk '{print $1}')"
	load_artifact_states
fi

graph_archive() {
	local crate_dir="$1"
	local package_prefix="path+file://$root/$crate_dir#"
	local archives
	archives="$(jq -r --arg prefix "$package_prefix" 'select(.reason == "compiler-artifact" and (.package_id | startswith($prefix))) | .filenames[] | select(endswith(".rlib"))' "$image_graph" | sort -u)"
	if [[ "$(wc -l <<<"$archives")" != 1 || -z "$archives" ]]; then
		echo "build-shared: Cargo image graph has no unique archive for $crate_dir" >&2
		exit 1
	fi
	printf '%s' "$archives"
}

declare -A canonical_order_cache=()
declare -A provider_dependencies=()
declare -A provider_symbols=()
declare -A provider_exports=()
declare -A provider_symbols_indexed=()
declare -A provider_export_audit_cache=()

build_provider_index() {
	local providers="$1"
	local provider file kind value symbol_key
	for provider in $providers; do
		if [[ -n "${provider_symbols_indexed[$provider]:-}" ]]; then continue; fi
		file="$(library_file "$provider")"
		if [[ ! -v "provider_dependencies[$provider]" ]]; then provider_dependencies[$provider]=""; fi
		while IFS=$'\t' read -r kind value; do
			case "$kind" in
			D) provider_dependencies[$provider]+=" ${value%.lslib}" ;;
			S)
				symbol_key="$provider|$value"
				if [[ -z "${provider_symbols[$symbol_key]:-}" ]]; then
					provider_symbols[$symbol_key]=1
					provider_exports[$provider]+="$value"$'\n'
				fi
				;;
			esac
		done < <(llvm-readelf --wide -d --dyn-syms "$file" | awk '
			/Shared library:/ {
				name = $0
				sub(/^.*Shared library: \[/, "", name)
				sub(/\].*$/, "", name)
				print "D\t" name
				next
			}
			$1 ~ /^[0-9]+:$/ && $7 != "UND" && ($5 == "GLOBAL" || $5 == "WEAK") && ($4 == "NOTYPE" || $4 == "OBJECT" || $4 == "FUNC") && ($6 == "DEFAULT" || $6 == "PROTECTED") && $8 != "" {print "S\t" $8}
		')
		provider_dependencies[$provider]="$(tr ' ' '\n' <<<"${provider_dependencies[$provider]}" | sed '/^$/d' | sort -u | xargs)"
		provider_symbols_indexed[$provider]=1
	done
}

canonical_provider_order() {
	local roots="$1"
	local cache_key name depth dependency dependencies candidate ready result
	local max_modules=64
	local max_depth=16
	cache_key="$(tr ' ' '\n' <<<"$roots" | sort -u | xargs)"
	if [[ -n "${canonical_order_cache[$cache_key]:-}" ]]; then
		printf '%s' "${canonical_order_cache[$cache_key]}"
		return
	fi
	local -A present=()
	local -A edges=()
	local -A depths=()
	local -A ordered=()
	local -a pending_names=()
	local -a pending_depths=()
	local -a order=()
	for name in $roots; do
		pending_names+=("$name")
		pending_depths+=(0)
	done
	while ((${#pending_names[@]})); do
		name="${pending_names[0]}"
		depth="${pending_depths[0]}"
		pending_names=("${pending_names[@]:1}")
		pending_depths=("${pending_depths[@]:1}")
		[[ -n "$name" ]] || continue
		if ((depth >= max_depth)); then
			echo "build-shared: provider graph exceeds dependency depth $max_depth" >&2
			return 1
		fi
		if [[ -n "${depths[$name]:-}" ]] && ((${depths[$name]} >= depth)); then
			continue
		fi
		depths[$name]="$depth"
		if [[ -z "${artifact_available[$name]:-}" ]]; then
			echo "build-shared: canonical graph names unavailable provider $name" >&2
			return 1
		fi
		if [[ -v "provider_dependencies[$name]" ]]; then
			dependencies="${provider_dependencies[$name]}"
		else
			dependencies="$(llvm-readelf -d "$(library_file "$name")" | sed -n 's/.*Shared library: \[\([^]]*\)\].*/\1/p' | sed 's/\.lslib$//' | sort -u | xargs)"
			provider_dependencies[$name]="$dependencies"
		fi
		if [[ -z "${present[$name]:-}" ]]; then
			if ((${#present[@]} >= max_modules)); then
				echo "build-shared: provider graph exceeds module limit $max_modules" >&2
				return 1
			fi
			present[$name]=1
			edges[$name]="$dependencies"
		fi
		for dependency in $dependencies; do
			pending_names+=("$dependency")
			pending_depths+=($((depth + 1)))
		done
	done
	while ((${#order[@]} < ${#present[@]})); do
		candidate=""
		while read -r name; do
			[[ -n "$name" ]] || continue
			if [[ -n "${ordered[$name]:-}" ]]; then
				continue
			fi
			ready=1
			for dependency in ${edges[$name]}; do
				if [[ -z "${ordered[$dependency]:-}" ]]; then
					ready=0
					break
				fi
			done
			if [[ "$ready" == 1 ]]; then
				candidate="$name"
				break
			fi
		done < <(printf '%s\n' "${!present[@]}" | sort)
		if [[ -z "$candidate" ]]; then
			echo "build-shared: provider graph contains a cycle" >&2
			return 1
		fi
		order+=("$candidate")
		ordered[$candidate]=1
	done
	result="$(printf '%s.lslib\n' "${order[@]}")"$'\n'
	canonical_order_cache[$cache_key]="$result"
	printf '%s' "$result"
}

audit_provider_export_ownership() {
	local roots="$1"
	local cache_key order provider symbol owner
	cache_key="$(tr ' ' '\n' <<<"$roots" | sort -u | xargs)"
	if [[ -n "${provider_export_audit_cache[$cache_key]:-}" ]]; then return; fi
	order="$(canonical_provider_order "$roots")" || return 1
	# Index the closure this audit walks, not just its roots. Providers reached through NEEDED
	# entries export symbols too, and the graph is no longer indexed in full up front.
	local -a closure=()
	mapfile -t closure < <(sed 's/\.lslib$//' <<<"$order")
	build_provider_index "${closure[*]}"
	local -A owners=()
	while IFS= read -r provider; do
		provider="${provider%.lslib}"
		if [[ -z "${provider_symbols_indexed[$provider]:-}" ]]; then
			echo "build-shared: dynamic graph provider $provider has no export index" >&2
			return 1
		fi
		while IFS= read -r symbol; do
			[[ -n "$symbol" ]] || continue
			owner="${owners[$symbol]:-}"
			if [[ -n "$owner" && "$owner" != "$provider" ]]; then
				echo "build-shared: dynamic graph providers $owner and $provider both export $symbol" >&2
				return 1
			fi
			owners[$symbol]="$provider"
		done <<<"${provider_exports[$provider]:-}"
	done <<<"$order"
	provider_export_audit_cache[$cache_key]=1
}

timing_event providers start
provider_started=$SECONDS
artifacts=()
declare -A artifact_available=()
declare -A provider_compile_digests=()
for spec in "$@"; do
	if [[ "$spec" == *=* ]]; then
		artifact="${spec%%=*}"
		crate="${spec#*=}"
	else
		artifact="$spec"
		crate="$spec"
	fi
	crate_rust="${crate//-/_}"
	if [[ ! "$artifact" =~ ^[A-Za-z0-9][A-Za-z0-9_-]*$ || "$artifact" == lib* ]]; then
		echo "build-shared: invalid LiberSystem library name '$artifact'" >&2
		exit 2
	fi
	row="$(manifest_library_row "$artifact")" || {
		echo "build-shared: $artifact has no unique library manifest row" >&2
		exit 1
	}
	read -r row_kind row_artifact row_crate row_stage row_destination row_features row_producer row_objects row_patches row_licence row_providers <<<"$row"
	if [[ "$row_kind" != library || "$row_artifact" != "$artifact" || "$row_crate" != "$crate" || "$row_stage" != volume || ! "$row_destination" =~ ^lib/[a-z0-9][a-z0-9_-]*/$artifact\.lslib$ || -z "$row_features" || -z "$row_producer" || -z "$row_objects" || -z "$row_patches" || -z "$row_licence" ]]; then
		echo "build-shared: $artifact invocation differs from its library manifest row" >&2
		exit 1
	fi
	crate_dir="$(source_path "$crate")"
	# A RUST SOURCE IS A CARGO PACKAGE AND A FOREIGN ONE IS NOT. Requiring a manifest of both is the
	# rule the manifest side already dropped; keeping it here would have made a foreign artifact
	# expressible in the manifest and unbuildable by the build.
	if [[ "$row_producer" != foreign ]]; then
		manifest="$crate_dir/Cargo.toml"
		if [[ ! -f "$manifest" ]]; then
			echo "build-shared: missing $manifest" >&2
			exit 1
		fi
	fi
	out="$(library_file "$artifact")"
	out_dir="$(dirname "$out")"
	mkdir -p "$out_dir"
	features=()
	if [[ "$row_features" != - ]]; then
		if [[ ! "$row_features" =~ ^[A-Za-z0-9_-]+(,[A-Za-z0-9_-]+)*$ ]]; then
			echo "build-shared: $artifact has invalid feature set '$row_features'" >&2
			exit 1
		fi
		if [[ -n "$(tr ',' '\n' <<<"$row_features" | sort | uniq -d)" ]]; then
			echo "build-shared: $artifact repeats a build feature" >&2
			exit 1
		fi
		features=(--no-default-features --features "$row_features")
	fi
	provider_source_sha="${crate_source_digests[$crate_dir]:-$(source_digest "$crate_dir")}"
	# THE CLOSURE, not the crate. `provider_source_sha` above is the library's own directory, which
	# is what a cache hit used to be decided on - so `abi` could move underneath `lsrt.lslib` and the
	# library was never rebuilt. `provider_closure_sha` covers every crate this one compiles against,
	# which is the question a cache key is actually asking.
	provider_closure_sha="${library_closure_digests[$crate_dir]:-$provider_source_sha}"
	if [[ "$row_crate" == *-client-provider ]]; then
		provider_api_dir="$(source_path "${row_crate%-provider}")"
		provider_compile_source="${crate_source_digests[$provider_api_dir]:-$(source_digest "$provider_api_dir")}"
	else
		provider_compile_source="$provider_source_sha"
	fi
	provider_state_key="library-$artifact"
	provider_state_header="plan=$artifact_state_plan"$'\n'"row=$row"$'\n'"source=$provider_source_sha"$'\n'"closure=$provider_closure_sha"$'\n'"compile-source=$provider_compile_source"$'\n'
	for provider in $row_providers; do
		provider_state_header+="provider=$provider:${provider_identity_digests[$provider]:-}:${provider_compile_digests[$provider]:-}"$'\n'
	done
	provider_state_identity=""
	provider_state_compile=""
	IFS=$'\t' read -r provider_state_identity provider_state_compile <<<"${artifact_state_result[$provider_state_key]:-}"
	if [[ -n "$provider_state_identity" && -n "$provider_state_compile" ]] && artifact_state_valid "$provider_state_key" "$provider_state_header" "$row_providers"; then
		provider_identity_digests[$artifact]="$provider_state_identity"
		provider_compile_digests[$artifact]="$provider_state_compile"
		artifact_state_hit[$artifact]=1
		((provider_cache_hits += 1))
		timing_event unit "provider:hit:$artifact"
		verbose_log "build-shared: provider cache hit $artifact"
		artifacts+=("$artifact")
		artifact_available[$artifact]=1
		continue
	fi
	((artifact_state_misses += 1))
	foreign_objects=()
	foreign_objects_digest=""
	foreign_patch_digest=""
	if [[ "$row_producer" == foreign ]]; then
		# THE PINNED C COMPILER, THE PROFILE SYSROOT, AND THE OBJECT LIST IN THE MANIFEST'S ORDER.
		# Everything after this point - the link, the needed list, the import ownership audit, the
		# identity note, the cache and the staging - is the path every Rust library takes, which is
		# what "a first-class kind and not an exception" has to mean to be worth saying.
		foreign_object_dir="$build_scratch/foreign-$artifact-$target"
		rm -rf "$foreign_object_dir"
		mkdir -p "$foreign_object_dir"
		while IFS= read -r object; do
			[[ -n "$object" ]] || continue
			if [[ ! -f "$root/$crate_dir/$object" ]]; then
				echo "build-shared: $artifact names object $object and $crate_dir does not have it" >&2
				exit 1
			fi
			compiled="$foreign_object_dir/$(printf '%s' "$object" | tr '/' '_').o"
			# shellcheck disable=SC2046
			clang --target="$foreign_triple" -ffreestanding -nostdlibinc -fPIC -O2 \
				${foreign_abi_flags[@]+"${foreign_abi_flags[@]}"} \
				-isystem "$root/foreign/profile-sysroot/include" \
				-include "$root/foreign/profile-sysroot/arch/$foreign_arch.h" \
				-c "$root/$crate_dir/$object" -o "$compiled"
			foreign_objects+=("$compiled")
		done < <(tr ',' '\n' <<<"$row_objects")
		if [[ "${#foreign_objects[@]}" == 0 ]]; then
			echo "build-shared: $artifact is a foreign library and names no objects" >&2
			exit 1
		fi
		# THE PATCH SERIES, AS ONE NUMBER, IN THE DECLARED ORDER. A series applied in another order is
		# another source tree, so the order is hashed with the content rather than sorted away. An
		# empty series hashes to the digest of an empty input, which is a definite answer and not a
		# missing one.
		foreign_patch_digest="$({
			if [[ "$row_patches" != - ]]; then
				while IFS= read -r patch; do
					[[ -n "$patch" ]] || continue
					if [[ ! -f "$root/$crate_dir/$patch" ]]; then
						echo "build-shared: $artifact names patch $patch and $crate_dir does not have it" >&2
						exit 1
					fi
					printf '%s\n' "$patch"
					(cd "$root/$crate_dir" && sha256sum "$patch")
				done < <(tr ',' '\n' <<<"$row_patches")
			fi
		} | sha256sum | awk '{print $1}')"
		deps=""
		rlib="${foreign_objects[0]}"
		# BY NAME AND NOT BY PATH, as the audit link's own record is: `sha256sum` prints each file's path beside its
		# digest, and a path under this tree's `.build` made the record of the same objects another number in a
		# sealed copy than in place.
		foreign_objects_digest="$(cd "$foreign_object_dir" && sha256sum "${foreign_objects[@]##*/}" | sha256sum | awk '{print $1}')"
	elif [[ -n "$image_graph" ]]; then
		deps="$image_target/$target/release/deps"
		rlib="$(graph_archive "$crate_dir")"
	else
		(cd "$crate_dir" && CARGO_TARGET_DIR="$provider_cargo_target" RUST_MIN_STACK="$rust_min_stack" RUSTFLAGS="$rustflags" cargo "${cargo_target_flags[@]}" -Z build-std=core,alloc,compiler_builtins -Z build-std-features=compiler-builtins-mem build --quiet --release --target "$cargo_target" --lib "${features[@]}")
		deps="$provider_cargo_target/$target/release/deps"
		rlib="$(newest_matching "$deps" "lib${crate_rust}-*.rlib")"
	fi
	if [[ -z "$rlib" ]]; then
		echo "build-shared: no rlib produced for $crate" >&2
		exit 1
	fi
	provider_compile_digests[$artifact]="$({
		printf 'format=liber-provider-compile-identity-v1\n'
		printf 'source=%s\n' "$provider_compile_source"
		printf 'features=%s\n' "$row_features"
		for provider in $row_providers; do
			if [[ -z "${provider_compile_digests[$provider]:-}" ]]; then
				echo "build-shared: $artifact has no compile identity for provider $provider" >&2
				exit 1
			fi
			printf 'provider=%s:%s\n' "$provider" "${provider_compile_digests[$provider]}"
		done
	} | sha256sum | awk '{print $1}')"
	provider_expected_identity="$(mktemp "$build_scratch/identity-record.XXXXXX")"
	pending_identity_record="$provider_expected_identity"
	write_identity_record library "$artifact" "$crate" "$provider_source_sha" "$row_features" "$row_providers" "$provider_expected_identity" "$row_producer" "$row_objects" - "$foreign_patch_digest" "$row_licence"
	provider_expected_needed="$(for provider in $row_providers; do printf '%s.lslib\n' "$provider"; done | sort -u)"
	provider_cache_prefix="$artifact_cache_dir/library-$artifact"
	provider_cache_inputs="$provider_cache_prefix.inputs.$$.expected"
	# WHAT THE COMPILE PRODUCED, as one number. For a Rust library that is the rlib; for a foreign
	# one it is EVERY object, not the first - `$rlib` holds the first only, so that a foreign library
	# has one path through the code below, and a cache key over it would miss a change in any other
	# object the manifest lists.
	if [[ "$row_producer" == foreign ]]; then
		provider_compile_inputs="objects=$foreign_objects_digest"
	else
		provider_compile_inputs="cargo=${image_target_config_value:-standalone} rlib=$(sha256sum "$rlib" | awk '{print $1}')"
	fi
	artifact_cache_record library "$row" "$provider_expected_identity" "$provider_compile_inputs" >"$provider_cache_inputs"
	provider_cache_key="$(sha256sum "$provider_cache_inputs" | awk '{print $1}')"
	if [[ "$force_rebuild" == 0 ]] && artifact_cache_valid "$out" "$provider_cache_prefix" "$provider_cache_key" "$provider_expected_identity" "$provider_expected_needed"; then
		verbose_log "build-shared: provider cache hit $artifact"
		((provider_cache_hits += 1))
		timing_event unit "provider:hit:$artifact"
		provider_identity_digests[$artifact]="$(build_file_digest "$provider_expected_identity")"
		rm -f "$provider_expected_identity" "$provider_cache_inputs"
		pending_identity_record=""
		write_artifact_state "$provider_state_key" "$provider_state_header" \
			"${provider_identity_digests[$artifact]}"$'\t'"${provider_compile_digests[$artifact]}" \
			"$out" "$provider_cache_prefix.build-key" "$provider_cache_prefix.sha256" \
			"$provider_cache_prefix.audit" "$rlib" "$image_graph"
		artifacts+=("$artifact")
		artifact_available[$artifact]=1
		continue
	fi
	verbose_log "build-shared: provider cache miss $artifact"
	((provider_cache_misses += 1))
	timing_event unit "provider:miss:$artifact"
	link_deps=()
	export_flags=()
	symbolic_flags=(-Bsymbolic)
	archives=("$rlib")
	link_inputs=()
	if [[ "$artifact" == "lsrt" ]]; then
		symbolic_flags=()
		archives=()
		for dependency in core alloc compiler_builtins abi rt; do
			archive="$(newest_matching "$deps" "lib${dependency}-*.rlib")"
			if [[ -z "$archive" ]]; then
				echo "build-shared: missing PIC archive $dependency for lsrt.lslib" >&2
				exit 1
			fi
			archives+=("$archive")
		done
		# Scratch, not staged content. These are the `.o` and `.rmeta` members extracted from
		# the PIC rlibs so their memcpy/memmove/memset/memcmp can be made visible before they
		# are linked into `lsrt.lslib`; nothing reads them after the link and the volume
		# package is assembled from manifest destinations, so they never reached a guest. They
		# did sit inside the staged image - 72 MB per target of files no audit and no digest
		# record covered, the one part of a staged image nothing validated. Moving them to the
		# build's scratch area removes that corner rather than auditing it, and lets
		# `staged-image-check` require that every file in an image is a declared artifact.
		object_root="$build_scratch/objects-lsrt-$target"
		rm -rf "$object_root"
		mkdir -p "$object_root"
		for archive in "${archives[@]}"; do
			archive_path="$(realpath "$archive")"
			archive_name="$(basename "$archive" .rlib)"
			mkdir -p "$object_root/$archive_name"
			(cd "$object_root/$archive_name" && llvm-ar x "$archive_path")
		done
		# IN A FIXED ORDER: the archives as the closure lists them, and each one's members by name. `find` over the
		# extracted tree answered in the directory's own order, which follows the names - and an archive's name
		# carries cargo's `extra-filename`, which follows the path of the tree - so the link order, the padding
		# between functions and the size of `lsrt` came out different in a sealed copy than in place: sixteen bytes
		# on x86_64, every row of the dynamic report that names it (2026-11-07).
		for archive in "${archives[@]}"; do
			while IFS= read -r -d '' object; do
				llvm-objcopy --set-symbol-visibility=memcpy=default --set-symbol-visibility=memmove=default --set-symbol-visibility=memset=default --set-symbol-visibility=memcmp=default --set-symbol-visibility=__udivti3=default --set-symbol-visibility=__umodti3=default "$object"
				link_inputs+=("$object")
			done < <(find "$object_root/$(basename "$archive" .rlib)" -name '*.o' -print0 | sort -z)
		done
	elif [[ "$row_producer" == foreign ]]; then
		# OBJECT FILES AND NOT AN ARCHIVE. `--whole-archive` is how a Rust rlib is kept whole through
		# member selection; objects are already whole, and wrapping them in that pair would say
		# nothing while looking like it said something.
		link_inputs=("${foreign_objects[@]}")
	else
		link_inputs=(--whole-archive "${archives[@]}" --no-whole-archive)
	fi
	case "$artifact" in
	deflate)
		miniz_archive="$(newest_matching "$deps" 'libminiz_oxide-*.rlib')"
		adler_archive="$(newest_matching "$deps" 'libadler2-*.rlib')"
		if [[ -z "$miniz_archive" || -z "$adler_archive" ]]; then
			echo "build-shared: missing miniz_oxide/adler2 archive for deflate.lslib" >&2
			exit 1
		fi
		link_inputs=(--whole-archive "$rlib" "$miniz_archive" "$adler_archive" --no-whole-archive)
		;;
	qoi)
		if [[ -n "$image_graph" ]]; then
			qoi_codec_archive="$(jq -r 'select(.reason == "compiler-artifact" and (.package_id | startswith("registry+") and endswith("#qoi@0.4.1"))) | .filenames[] | select(endswith(".rlib"))' "$image_graph" | sort -u)"
		else
			qoi_codec_archive="$(find "$deps" -maxdepth 1 -name 'libqoi-*.rlib' ! -samefile "$rlib" -print | while read -r candidate; do if ! matches_output 'pix.*RgbaImage' llvm-readelf --wide --symbols "$candidate"; then printf '%s\n' "$candidate"; fi; done | sort -u)"
		fi
		if [[ "$(wc -l <<<"$qoi_codec_archive")" != 1 ]]; then qoi_codec_archive=""; fi
		bytemuck_archive="$(newest_matching "$deps" 'libbytemuck-*.rlib')"
		if [[ -z "$qoi_codec_archive" || -z "$bytemuck_archive" ]]; then
			echo "build-shared: missing qoi/bytemuck archive for qoi.lslib" >&2
			exit 1
		fi
		link_inputs=(--whole-archive "$rlib" "$qoi_codec_archive" "$bytemuck_archive" --no-whole-archive)
		;;
	gif)
		weezl_archive="$(newest_matching "$deps" 'libweezl-*.rlib')"
		if [[ -z "$weezl_archive" ]]; then
			echo "build-shared: missing weezl archive for gif.lslib" >&2
			exit 1
		fi
		link_inputs=(--whole-archive "$rlib" "$weezl_archive" --no-whole-archive)
		;;
	jpeg)
		jpeg_encoder_archive="$(newest_matching "$deps" 'libjpeg_encoder-*.rlib')"
		zune_core_archive="$(newest_matching "$deps" 'libzune_core-*.rlib')"
		zune_jpeg_archive="$(newest_matching "$deps" 'libzune_jpeg-*.rlib')"
		if [[ -z "$jpeg_encoder_archive" || -z "$zune_core_archive" || -z "$zune_jpeg_archive" ]]; then
			echo "build-shared: missing JPEG engine archives for jpeg.lslib" >&2
			exit 1
		fi
		link_inputs=(--whole-archive "$rlib" "$jpeg_encoder_archive" "$zune_core_archive" "$zune_jpeg_archive" --no-whole-archive)
		;;
	webp)
		webp_archives=()
		for dependency in ai_byteorder_lite ai_image_webp ai_quick_error allocator_api2 equivalent foldhash hashbrown memchr no_std_io; do
			archive="$(newest_matching "$deps" "lib${dependency}-*.rlib")"
			if [[ -z "$archive" ]]; then
				echo "build-shared: missing $dependency archive for webp.lslib" >&2
				exit 1
			fi
			webp_archives+=("$archive")
		done
		link_inputs=(--whole-archive "$rlib" "${webp_archives[@]}" --no-whole-archive)
		;;
	mp3)
		nanomp3_archive="$(newest_matching "$deps" 'libnanomp3-*.rlib')"
		if [[ -z "$nanomp3_archive" ]]; then
			echo "build-shared: missing nanomp3 archive for mp3.lslib" >&2
			exit 1
		fi
		link_inputs=(--whole-archive "$rlib" "$nanomp3_archive" --no-whole-archive)
		;;
	vorbis | graphics-core)
		# The transcendentals `core` does not have. A colour pipeline's transfer functions are a
		# `powf` and a decoder's window is an `exp`; both crates carry the same vendored archive
		# INTO their own library rather than importing it, because `libm` is not a provider anything
		# else in this image links against.
		#
		# AND A THIRD CRATE MAY NOT SIMPLY JOIN THEM. `render2d` needs a square root and carrying the
		# archive there too was tried: `soft2d` declares BOTH `graphics-core` and `render2d` as
		# providers, so every libm symbol then had two exporters and the build refused the ambiguity
		# by name - `import ...ceilf has duplicate providers graphics-core and render2d`. A vendored
		# archive is a definition, and two definitions of one symbol in one closure is exactly what a
		# provider graph exists to refuse. `render2d` imports `graphics_core::composite::sqrt_f32`
		# instead, which is `#[inline(never)]` so that all three targets emit the import rather than
		# two of them inlining it away.
		libm_archive="$(newest_matching "$deps" 'liblibm-*.rlib')"
		if [[ -z "$libm_archive" ]]; then
			echo "build-shared: missing libm archive for $artifact.lslib" >&2
			exit 1
		fi
		link_inputs=(--whole-archive "$rlib" "$libm_archive" --no-whole-archive)
		;;
	esac
	expected_needed=""
	provider_count=0
	for provider in $row_providers; do
		if [[ "$provider" == "$artifact" || ! "$provider" =~ ^[A-Za-z0-9][A-Za-z0-9_-]*$ || "$provider" == lib* ]] || ! matches_line "$provider" printf '%s\n' "${artifacts[@]}"; then
			echo "build-shared: library $artifact names invalid or unavailable provider $provider" >&2
			exit 1
		fi
		if grep -qx "$provider.lslib" <<<"$expected_needed"; then
			echo "build-shared: library $artifact repeats provider $provider" >&2
			exit 1
		fi
		link_deps+=("$(library_file "$provider")")
		expected_needed+="$provider.lslib"$'\n'
		provider_count=$((provider_count + 1))
	done
	if [[ "$artifact" != lsrt && "$provider_count" == 0 ]]; then
		echo "build-shared: library $artifact has no direct providers" >&2
		exit 1
	fi
	link_deps+=(--no-allow-shlib-undefined)
	published_out="$out"
	out="$published_out.$$.candidate"
	rm -f "$out"
	"$lld" -flavor gnu -m "$emulation" -shared --hash-style=sysv "${symbolic_flags[@]}" --gc-sections "${export_flags[@]}" "${link_inputs[@]}" "${link_deps[@]}" -soname "$artifact.lslib" -o "$out"
	llvm-strip --strip-debug "$out"
	actual_needed="$(llvm-readelf -d "$out" | sed -n 's/.*Shared library: \[\([^]]*\)\].*/\1/p' | sort -u)"
	expected_needed="$(sort -u <<<"$expected_needed" | sed '/^$/d')"
	if [[ "$actual_needed" != "$expected_needed" ]]; then
		echo "build-shared: $out providers differ from its manifest: $actual_needed" >&2
		exit 1
	fi
	imports="$(llvm-readelf --wide --dyn-syms "$out" | awk '$7 == "UND" && $8 != "" {print $8}' | sort -u)"
	declare -A used_providers=()
	declare -A provider_closures=()
	closure_providers=""
	for provider in $row_providers; do
		provider_closures[$provider]="$(canonical_provider_order "$provider" | sed 's/\.lslib$//')"
		closure_providers+="${provider_closures[$provider]}"$'\n'
	done
	closure_providers="$(sort -u <<<"$closure_providers" | sed '/^$/d')"
	for symbol in $imports; do
		owner=""
		for provider in $closure_providers; do
			if llvm-readelf --wide --dyn-syms "$(library_file "$provider")" | awk -v symbol="$symbol" '$7 != "UND" && $8 == symbol {found=1} END {exit !found}'; then
				if [[ -n "$owner" ]]; then
					echo "build-shared: library $artifact import $symbol has duplicate providers $owner and $provider" >&2
					exit 1
				fi
				owner="$provider"
			fi
		done
		if [[ -z "$owner" ]]; then
			echo "build-shared: library $artifact import $symbol has no direct provider" >&2
			exit 1
		fi
		if grep -qw "$owner" <<<"$row_providers"; then
			used_providers[$owner]=1
		else
			owner_root=""
			for provider in $row_providers; do
				if grep -qx "$owner" <<<"${provider_closures[$provider]}"; then
					if [[ -n "$owner_root" ]]; then
						owner_root="ambiguous"
						break
					fi
					owner_root="$provider"
				fi
			done
			if [[ -n "$owner_root" && "$owner_root" != ambiguous ]]; then
				used_providers[$owner_root]=1
			fi
		fi
	done
	for provider in $row_providers; do
		if [[ -z "${used_providers[$provider]:-}" ]]; then
			echo "build-shared: library $artifact provider $provider satisfies no direct import" >&2
			exit 1
		fi
	done
	if [[ "$artifact" == "ipc-client" ]]; then
		actual_imports="$(llvm-readelf --wide --dyn-syms "$out" | awk '$7 == "UND" && $8 != "" {print $8}' | sort -u)"
		expected_imports="$(printf '%s\n' recv_vec_caps_deadline resolve send_caps_blocking | sort)"
		if [[ "$actual_imports" != "$expected_imports" ]]; then
			echo "build-shared: $out has unexpected runtime imports: $actual_imports" >&2
			exit 1
		fi
		for symbol in $actual_imports; do
			count="$(llvm-readelf --wide --dyn-syms "$(library_file lsrt)" | awk -v symbol="$symbol" '$7 != "UND" && $8 == symbol { count++ } END { print count + 0 }')"
			if [[ "$count" != 1 ]]; then
				echo "build-shared: $symbol has $count providers in lsrt.lslib (expected 1)" >&2
				exit 1
			fi
		done
	fi
	if [[ "$artifact" == "lsrt" ]]; then
		alloc_shim="$(llvm-readelf --wide --dyn-syms "$out" | awk '$8 == "_RNvCshfEkAwg4zv6_7___rustc35___rust_no_alloc_shim_is_unstable_v2" {print $4}')"
		if [[ "$alloc_shim" != "FUNC" ]]; then
			echo "build-shared: lsrt allocator shim alias is not one function" >&2
			exit 1
		fi
		for intrinsic in __udivti3 __umodti3; do
			if [[ "$(llvm-readelf --wide --dyn-syms "$out" | awk -v symbol="$intrinsic" '$7 != "UND" && $8 == symbol {count++} END {print count+0}')" != 1 ]]; then
				echo "build-shared: lsrt does not export exactly one $intrinsic compiler intrinsic" >&2
				exit 1
			fi
		done
	fi
	if ! matches_output 'Type:.*DYN' llvm-readelf -h "$out"; then
		echo "build-shared: $out is not ET_DYN" >&2
		exit 1
	fi
	if llvm-readelf -l "$out" | awk '$1 == "LOAD" && $0 ~ /W/ && $0 ~ /E/ { bad = 1 } END { exit bad }'; then
		:
	else
		echo "build-shared: $out contains a writable executable segment" >&2
		exit 1
	fi
	emit_identity "$out" "$provider_expected_identity"
	mv "$out" "$published_out"
	out="$published_out"
	provider_identity_digests[$artifact]="$(build_file_digest "$provider_expected_identity")"
	record_artifact_cache "$out" "$provider_cache_prefix" "$provider_cache_key" "$provider_cache_inputs"
	rm -f "$provider_expected_identity"
	pending_identity_record=""
	write_artifact_state "$provider_state_key" "$provider_state_header" \
		"${provider_identity_digests[$artifact]}"$'\t'"${provider_compile_digests[$artifact]}" \
		"$out" "$provider_cache_prefix.build-key" "$provider_cache_prefix.sha256" \
		"$provider_cache_prefix.audit" "$rlib" "$image_graph"
	echo "build-shared: $out ($(stat -c %s "$out") bytes)"
	artifacts+=("$artifact")
	artifact_available[$artifact]=1
done
# EVERY STAGED LIBRARY WAS BUILT AGAINST THE PROVIDERS STAGED BESIDE IT.
#
# The packager asks this at the end of `./build.sh` and it is the only thing that ever noticed a
# staged tree going inconsistent - a provider replaced while a library recording its digest was left
# as it was, which took a full architecture rebuild of that target to clear. By then the build has
# compiled a kernel and assembled a volume; here the answer costs one section dump per file.
#
# THE WHOLE STAGED TREE, not the artifacts this run touched. A run that rebuilds ONE provider - the
# `--artifact` fast path `dev-build.sh` takes - leaves every consumer of it behind, and a check
# scoped to what the run visited is blind to exactly that. Reading the directory answers for the
# tree that will be packaged rather than for the subset that was compiled.
#
# READ OFF THE FILES, not from what this run computed: a digest held in memory says what the build
# MEANT to write, and the note inside the ELF says what is there. Those two disagreeing is the
# condition being looked for.

verify_staged_provider_chains || exit 1

# The export index and the ownership audit read only the staged provider ELFs. When every
# provider proved its bytes unchanged, the previous run already audited these exact files.
if ((artifact_state_misses > 0)); then
	build_provider_index "${artifacts[*]}"
	for artifact in "${artifacts[@]}"; do
		audit_provider_export_ownership "$artifact"
	done
fi
provider_seconds=$((SECONDS - provider_started))
timing_event providers end

if [[ -n "$image_graph" ]]; then
	timing_event consumers start
	consumer_started=$SECONDS
	start_obj="$build_root/state/exe-start-$target.o"
	"$root/tools/build-exe-start.sh" "$target" "$start_obj"
	dynamic_rows="$(dynamic_rows)"
	declare -A package_source_digests=()
	while read -r package; do
		[[ -n "$package" ]] || continue
		if [[ "$package" != tools ]]; then
			package_source_digests[$package]="$(local_dependency_source_digest "$(source_path "$package")" "$package")"
		fi
	done < <(awk '{print $3}' <<<"$dynamic_rows" | sort -u)
	manifest_tools="$(awk '$3 == "tools" {print $2}' <<<"$dynamic_rows")"
	cargo_tools="$(cd "$root/$(source_path tools)" && cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.name == "tools") | .targets[] | select(.kind == ["bin"]) | .name' | sort)"
	if [[ -z "$selected_artifact" && "$manifest_tools" != "$cargo_tools" ]]; then
		echo "build-shared: tools-package bins differ from dynamic volume manifest rows" >&2
		diff -u <(printf '%s\n' "$cargo_tools") <(printf '%s\n' "$manifest_tools") >&2 || true
		exit 1
	fi
	# captured, then first-lined: `head` would close the pipe on `uniq` for the same reason
	# `newest_matching` avoids it above.
	duplicate_consumers="$(awk '{print $2}' <<<"$dynamic_rows" | uniq -d)"
	duplicate_consumer="${duplicate_consumers%%$'\n'*}"
	if [[ -n "$duplicate_consumer" ]]; then
		echo "build-shared: duplicate dynamic executable $duplicate_consumer" >&2
		exit 1
	fi
	while read -r kind consumer crate stage destination producer selection providers; do
		if [[ "$kind" != dynamic || "$stage" != volume ]]; then
			continue
		fi
		# THE QUARANTINE PRODUCER. Its object is this tree's own and its LINK is the audit
		# substrate's - the pinned upstream, which is audit-only and is deliberately not in this
		# tree. Nothing this build can do produces it, so it is STAGED from the audit link's output
		# when that output exists and is absent otherwise, which is what "the gate's own test-only
		# image" means: the gate runs where the upstream is, and a tree without it builds and tests
		# exactly as before.
		if [[ "$producer" == audit ]]; then
			quarantine="$build_root/foreign/pass2/$(public_arch "$target")/$consumer.lsexe"
			out="$artifact_output_root/${destination%.lsexe}"
			# NOT IN A SHIPPING IMAGE, EVER. The manifest already says development-only; this is the
			# build honouring it, and removing a copy an earlier development build left behind.
			if [[ "${LIBER_DEVELOPMENT:-0}" != 1 ]]; then
				rm -f "$out"
				continue
			fi
			if [[ ! -f "$quarantine" ]]; then
				# AND A STALE ONE IS REMOVED. The staged tree is shared between configurations, so a
				# development build that staged this artifact would otherwise leave it behind for the
				# next shipping build to carry - which is the one thing a quarantine artifact must
				# never do.
				rm -f "$out"
				echo "build-shared: $consumer is audit-produced and $quarantine does not exist - not staged"
				continue
			fi
			mkdir -p "$(dirname "$out")"
			cp "$quarantine" "$out"
			# THE SAME AUDITS AS ANY OTHER ARTIFACT, on the bytes that were staged. A quarantine
			# artifact gets no parallel audit, because a parallel audit is the thing that drifts.
			if ! matches_output 'Type:.*DYN' llvm-readelf -h "$out"; then
				echo "build-shared: $out is not ET_DYN" >&2
				exit 1
			fi
			if ! llvm-readelf -l "$out" | awk '$1 == "LOAD" && $0 ~ /W/ && $0 ~ /E/ { bad = 1 } END { exit bad }'; then
				echo "build-shared: $out contains a writable executable segment" >&2
				exit 1
			fi
			if ! llvm-objcopy --dump-section .note.liber.identity=/dev/null "$out" /dev/null 2>/dev/null; then
				echo "build-shared: $out carries no identity note" >&2
				exit 1
			fi
			# THE SAME DIGEST RECORD EVERY OTHER STAGED ARTIFACT HAS. Without it the staged-image
			# check reports a file it cannot verify, which is the same answer it gives for one that
			# was tampered with - and a quarantine artifact is exactly the kind that should be
			# verifiable rather than exempt.
			sha256sum "$out" | awk '{print $1}' >"$artifact_cache_dir/executable-$consumer.sha256"
			echo "build-shared: $out ($(stat -c %s "$out") bytes, quarantine)"
			continue
		fi
		if [[ -z "$providers" ]]; then
			echo "build-shared: dynamic $consumer has no direct providers" >&2
			exit 1
		fi
		provider_count="$(wc -w <<<"$providers")"
		providers="$(tr ' ' '\n' <<<"$providers" | sort -u | xargs)"
		if [[ "$(wc -w <<<"$providers")" != "$provider_count" ]]; then
			echo "build-shared: dynamic $consumer repeats a direct provider" >&2
			exit 1
		fi
		# THE SELECTION SLOTS, PARSED AND CHECKED BEFORE THEY ARE USED. Each is
		# `KIND:SYM+SYM:CAND,CAND`, slots separated by `;`, or `-` when the consumer has none.
		slot_symbols=""
		slot_candidates=""
		if [[ "$selection" != - ]]; then
			while IFS= read -r slot; do
				[[ -n "$slot" ]] || continue
				slot_kind="${slot%%:*}"
				slot_rest="${slot#*:}"
				slot_symbol_list="${slot_rest%%:*}"
				slot_candidate_list="${slot_rest##*:}"
				if [[ -z "$slot_kind" || -z "$slot_symbol_list" || -z "$slot_candidate_list" ]]; then
					echo "build-shared: $consumer has a malformed selection slot '$slot'" >&2
					exit 1
				fi
				slot_symbols+="$(tr '+' '\n' <<<"$slot_symbol_list")"$'\n'
				# EVERY CANDIDATE EXPORTS EXACTLY THE KIND-S SYMBOLS, and the check is both ways.
				# A candidate missing one is a provider the consumer cannot call through the slot it
				# was admitted into; a candidate exporting MORE is a wider surface reachable through
				# a position whose whole point is that its surface is closed and the same for every
				# occupant.
				for candidate in $(tr ',' ' ' <<<"$slot_candidate_list"); do
					if ! matches_line "$candidate" printf '%s\n' "${artifacts[@]}"; then
						echo "build-shared: $consumer slot $slot_kind names unavailable candidate $candidate" >&2
						exit 1
					fi
					candidate_exports="$(llvm-readelf --wide --dyn-syms "$(library_file "$candidate")" | awk '$7 != "UND" && $8 != "" && $8 != "Name" {print $8}' | sort -u)"
					wanted_exports="$(tr '+' '\n' <<<"$slot_symbol_list" | sort -u)"
					if [[ "$candidate_exports" != "$wanted_exports" ]]; then
						echo "build-shared: $consumer slot $slot_kind candidate $candidate does not export exactly the kind-s symbols" >&2
						diff -u <(printf '%s\n' "$wanted_exports") <(printf '%s\n' "$candidate_exports") >&2 || true
						exit 1
					fi
					slot_candidates+="$slot_kind $candidate"$'\n'
				done
			done < <(tr ';' '\n' <<<"$selection")
			slot_symbols="$(sort -u <<<"$slot_symbols" | sed '/^$/d')"
			slot_candidates="$(sed '/^$/d' <<<"$slot_candidates")"
		fi
		consumer_dir="$root/$(source_path "$crate")"
		out_dir="$(dirname "$artifact_output_root/${destination%.lsexe}")"
		consumer_errors="$artifact_log_dir/$consumer.stderr"
		out="$artifact_output_root/${destination%.lsexe}"
		mkdir -p "$out_dir"
		consumer_source_sha="$(executable_source_digest "$consumer_dir" "$crate" "$consumer")"
		consumer_state_key="executable-$consumer"
		consumer_state_header="plan=$artifact_state_plan"$'\n'"row=$kind $consumer $crate $stage $destination $providers"$'\n'"source=$consumer_source_sha"$'\n'
		for provider in $providers; do
			consumer_state_header+="provider=$provider:${provider_identity_digests[$provider]:-}:${provider_compile_digests[$provider]:-}"$'\n'
		done
		# A CANDIDATE IS AN INPUT EVEN THOUGH IT IS NOT A DEPENDENCY. Its digest is written into this
		# consumer-s identity record, so a rebuilt candidate makes the record stale - and a state key
		# that did not cover it would keep the stale record and refuse the launch.
		while read -r slot_kind candidate; do
			[[ -n "$candidate" ]] || continue
			consumer_state_header+="selection=$slot_kind:$candidate:${provider_identity_digests[$candidate]:-}"$'\n'
		done <<<"$slot_candidates"
		if artifact_state_valid "$consumer_state_key" "$consumer_state_header" "$providers"; then
			artifact_state_hit[$consumer]=1
			((executable_cache_hits += 1))
			timing_event unit "executable:hit:$consumer"
			verbose_log "build-shared: executable cache hit $consumer"
			continue
		fi
		((artifact_state_misses += 1))
		build_provider_index "$providers"
		audit_provider_export_ownership "$providers"
		consumer_expected_identity="$(mktemp "$build_scratch/identity-record.XXXXXX")"
		pending_identity_record="$consumer_expected_identity"
		write_identity_record executable "$consumer" "$crate" "$consumer_source_sha" shared-image "$providers" "$consumer_expected_identity" rust - "$selection"
		consumer_expected_needed="$(for provider in $providers; do printf '%s.lslib\n' "$provider"; done | sort -u)"
		consumer_cache_prefix="$artifact_cache_dir/executable-$consumer"
		consumer_cache_inputs="$consumer_cache_prefix.inputs.$$.expected"
		artifact_cache_record executable "$kind $consumer $crate $stage $destination $providers" "$consumer_expected_identity" "cargo=$image_target_config_value start=$(sha256sum "$start_obj" | awk '{print $1}')" >"$consumer_cache_inputs"
		consumer_cache_key="$(sha256sum "$consumer_cache_inputs" | awk '{print $1}')"
		object_inputs="$(mktemp "$build_scratch/object-inputs.XXXXXX")"
		object_cache_record "$consumer" "$crate" "$consumer_source_sha" "$providers" >"$object_inputs"
		object_key="$(sha256sum "$object_inputs" | awk '{print $1}')"
		object_cache_prefix="$artifact_cache_dir/object-$consumer-$object_key"
		consumer_obj="$object_cache_prefix.o"
		object_reference="$consumer_cache_prefix.object"
		object_usable=1
		if [[ "$force_rebuild" == 0 ]] && artifact_cache_valid "$out" "$consumer_cache_prefix" "$consumer_cache_key" "$consumer_expected_identity" "$consumer_expected_needed"; then
			canonical_provider_order "$providers" >/dev/null
			if ! object_reference_valid "$object_reference" "$consumer_obj" "$object_key" "$object_cache_prefix"; then
				if object_cache_valid "$consumer_obj" "$object_cache_prefix" "$object_key"; then
					record_object_reference "$object_reference" "$consumer_obj" "$object_key" "$object_cache_prefix" "$consumer"
				else
					# The executable proved its own bytes, but the object it was built from is
					# gone or unusable - which is exactly what a build that died partway leaves
					# behind. Refusing here made that unrepairable from outside: the operator had
					# to know which cache files to delete, and deleting the directory made the
					# builder die on a path it does not create. Rebuilding the object is the same
					# work the miss path below already does, and it restores the invariant, so
					# take that path rather than asking anyone to repair a cache by hand.
					echo "build-shared: $consumer has no valid current ET_REL object; rebuilding it"
					object_usable=0
				fi
			fi
			if [[ "$object_usable" == 1 ]]; then
				verbose_log "build-shared: executable cache hit $consumer"
				((executable_cache_hits += 1))
				timing_event unit "executable:hit:$consumer"
				rm -f "$consumer_expected_identity" "$consumer_cache_inputs" "$object_inputs"
				pending_identity_record=""
				write_artifact_state "$consumer_state_key" "$consumer_state_header" "" \
					"$out" "$consumer_cache_prefix.build-key" "$consumer_cache_prefix.sha256" \
					"$consumer_cache_prefix.audit" "$object_reference" "$consumer_obj" \
					"$object_cache_prefix.build-key" "$object_cache_prefix.sha256" "$start_obj"
				continue
			fi
		fi
		verbose_log "build-shared: executable cache miss $consumer"
		((executable_cache_misses += 1))
		timing_event unit "executable:miss:$consumer"
		if [[ "$force_rebuild" == 0 ]] && object_cache_valid "$consumer_obj" "$object_cache_prefix" "$object_key"; then
			verbose_log "build-shared: object cache hit $consumer"
			((object_cache_hits += 1))
			timing_event unit "object:hit:$consumer"
		else
			verbose_log "build-shared: object cache miss $consumer"
			((object_cache_misses += 1))
			timing_event unit "object:miss:$consumer"
			consumer_obj_tmp="$consumer_obj.tmp.$$"
			rm -f "$consumer_obj_tmp"
			timing_event consumer object-start
			"$root/tools/build-consumer-object.sh" "$consumer_dir" "$image_target" "$rust_min_stack" "$rustflags" "$cargo_target" "$consumer" "$consumer_obj_tmp" "$consumer_errors" "${cargo_target_flags[@]}"
			timing_event consumer object-end
			mv "$consumer_obj_tmp" "$consumer_obj"
			record_object_cache "$consumer_obj" "$object_cache_prefix" "$object_key" "$object_inputs"
			object_inputs=""
		fi
		record_object_reference "$object_reference" "$consumer_obj" "$object_key" "$object_cache_prefix" "$consumer"
		provider_inputs=()
		expected_needed=""
		for provider in $providers; do
			if ! matches_line "$provider" printf '%s\n' "${artifacts[@]}"; then
				echo "build-shared: dynamic $consumer names unavailable provider $provider" >&2
				exit 1
			fi
			provider_inputs+=("$(library_file "$provider")")
			expected_needed+="$provider.lslib"$'\n'
		done
		expected_needed="$(sort -u <<<"$expected_needed" | sed '/^$/d')"
		consumer_imports="$(llvm-readelf --wide --symbols "$consumer_obj" | awk '$5 == "GLOBAL" && $7 == "UND" && $8 != "" {print $8}' | sort -u)"
		build_provider_index "$providers"
		case "$consumer" in
		arp | httpd | ip | nc | nslookup | ping | ss | tcp)
			if ! grep -q '^liber_channel_liber_network_' <<<"$consumer_imports"; then
				echo "build-shared: $consumer does not import the concrete network client provider" >&2
				exit 1
			fi
			if grep -Eq 'ChannelClient|ChannelTransport|VecWriter|^liber_channel_impl_liber_network_' <<<"$consumer_imports"; then
				echo "build-shared: $consumer bypasses the concrete network client provider" >&2
				exit 1
			fi
			;;
		config | set)
			if ! grep -q '^liber_channel_liber_config_' <<<"$consumer_imports"; then
				echo "build-shared: $consumer does not import the concrete config client provider" >&2
				exit 1
			fi
			if grep -Eq 'ChannelClient|ChannelTransport|VecWriter|^liber_channel_impl_liber_config_' <<<"$consumer_imports"; then
				echo "build-shared: $consumer bypasses the concrete config client provider" >&2
				exit 1
			fi
			;;
		lsdev | lsusb)
			if ! grep -q '^liber_channel_liber_device_' <<<"$consumer_imports"; then
				echo "build-shared: $consumer does not import the concrete device client provider" >&2
				exit 1
			fi
			if grep -Eq 'ChannelClient|ChannelTransport|VecWriter|^liber_channel_impl_liber_device_' <<<"$consumer_imports"; then
				echo "build-shared: $consumer bypasses the concrete device client provider" >&2
				exit 1
			fi
			;;
		log)
			if grep -Eq 'ChannelClient|ChannelTransport|VecWriter' <<<"$consumer_imports"; then
				echo "build-shared: log contains a generic channel client implementation" >&2
				exit 1
			fi
			for domain in log time; do
				if ! grep -q "^liber_channel_liber_${domain}_" <<<"$consumer_imports"; then
					echo "build-shared: log does not import the concrete $domain client provider" >&2
					exit 1
				fi
				if grep -Eq "^liber_channel_impl_liber_${domain}_" <<<"$consumer_imports"; then
					echo "build-shared: log bypasses the concrete $domain client provider" >&2
					exit 1
				fi
			done
			;;
		date)
			if ! grep -q '^liber_channel_liber_time_' <<<"$consumer_imports" || grep -Eq 'ChannelClient|ChannelTransport|VecWriter|^liber_channel_impl_liber_time_' <<<"$consumer_imports"; then
				echo "build-shared: date bypasses the concrete time client provider" >&2
				exit 1
			fi
			;;
		lssvc | restartctl)
			if ! grep -q '^liber_channel_liber_observability_' <<<"$consumer_imports" || grep -Eq 'ChannelClient|ChannelTransport|VecWriter|^liber_channel_impl_liber_observability_' <<<"$consumer_imports"; then
				echo "build-shared: $consumer bypasses the concrete observability client provider" >&2
				exit 1
			fi
			;;
		ps | run)
			if ! grep -q '^liber_channel_liber_process_' <<<"$consumer_imports"; then
				echo "build-shared: $consumer does not import the concrete process client provider" >&2
				exit 1
			fi
			if grep -Eq 'ChannelClient|ChannelTransport|VecWriter|^liber_channel_impl_liber_process_' <<<"$consumer_imports"; then
				echo "build-shared: $consumer bypasses the concrete process client provider" >&2
				exit 1
			fi
			if [[ "$consumer" == ps ]] && ! grep -q '^liber_channel_liber_resources_' <<<"$consumer_imports"; then
				echo "build-shared: ps does not import the concrete resources client provider" >&2
				exit 1
			fi
			if [[ "$consumer" == ps ]] && grep -Eq '^liber_channel_impl_liber_resources_' <<<"$consumer_imports"; then
				echo "build-shared: ps bypasses the concrete resources client provider" >&2
				exit 1
			fi
			;;
		usage)
			if ! grep -q '^liber_channel_liber_resources_' <<<"$consumer_imports"; then
				echo "build-shared: $consumer does not import the concrete resources client provider" >&2
				exit 1
			fi
			if grep -Eq 'ChannelClient|ChannelTransport|VecWriter|^liber_channel_impl_liber_resources_' <<<"$consumer_imports"; then
				echo "build-shared: $consumer bypasses the concrete resources client provider" >&2
				exit 1
			fi
			;;
		beep)
			if ! grep -q '^liber_channel_liber_audio_' <<<"$consumer_imports" || grep -Eq 'ChannelClient|ChannelTransport|VecWriter|^liber_channel_impl_liber_audio_' <<<"$consumer_imports"; then
				echo "build-shared: beep bypasses the concrete audio client provider" >&2
				exit 1
			fi
			;;
		play)
			for symbol in audio_open_stream pcm_stream_write pcm_stream_close; do
				if ! grep -q "^liber_channel_liber_audio_${symbol}$" <<<"$consumer_imports"; then
					echo "build-shared: play does not import concrete audio symbol $symbol" >&2
					exit 1
				fi
			done
			if grep -Eq '^liber_channel_impl_liber_audio_' <<<"$consumer_imports"; then
				echo "build-shared: play bypasses the concrete audio client provider" >&2
				exit 1
			fi
			if ! grep -q '^liber_channel_liber_storage_volume_open$' <<<"$consumer_imports" || grep -Eq '^liber_channel_impl_liber_storage_' <<<"$consumer_imports"; then
				echo "build-shared: play bypasses the concrete volume client provider" >&2
				exit 1
			fi
			;;
		cat)
			if ! grep -q '^liber_channel_liber_storage_volume_open$' <<<"$consumer_imports" || grep -Eq 'ChannelClient|ChannelTransport|VecWriter|^liber_channel_impl_liber_storage_' <<<"$consumer_imports"; then
				echo "build-shared: cat bypasses the concrete volume client provider" >&2
				exit 1
			fi
			;;
		rm | mkdir | rmdir)
			method="$consumer"
			if [[ "$consumer" == rm ]]; then method=remove; fi
			if ! grep -q "^liber_channel_liber_storage_volume_${method}$" <<<"$consumer_imports" || grep -Eq 'ChannelClient|ChannelTransport|VecWriter|^liber_channel_impl_liber_storage_' <<<"$consumer_imports"; then
				echo "build-shared: $consumer bypasses the concrete volume client provider" >&2
				exit 1
			fi
			;;
		write)
			for phase in begin finish; do
				if ! grep -q "^liber_channel_liber_storage_volume_write_stream_${phase}$" <<<"$consumer_imports"; then
					echo "build-shared: write does not import concrete write-stream $phase" >&2
					exit 1
				fi
			done
			if grep -Eq 'ChannelClient|ChannelTransport|VecWriter|^liber_channel_impl_liber_storage_' <<<"$consumer_imports"; then
				echo "build-shared: write bypasses the concrete volume client provider" >&2
				exit 1
			fi
			;;
		du | ls | lsvol)
			if ! grep -q '^liber_channel_liber_storage_volume_list$' <<<"$consumer_imports" || grep -Eq 'ChannelClient|ChannelTransport|VecWriter|^liber_channel_impl_liber_storage_' <<<"$consumer_imports"; then
				echo "build-shared: $consumer bypasses the concrete volume list client" >&2
				exit 1
			fi
			;;
		lsblk)
			for method in status capacity; do
				if ! grep -q "^liber_channel_liber_storage_volume_${method}$" <<<"$consumer_imports"; then
					echo "build-shared: lsblk does not import concrete volume symbol $method" >&2
					exit 1
				fi
			done
			if grep -Eq 'ChannelClient|ChannelTransport|VecWriter|^liber_channel_impl_liber_storage_' <<<"$consumer_imports"; then
				echo "build-shared: lsblk bypasses the concrete volume client provider" >&2
				exit 1
			fi
			;;
		snap)
			for method in snap_create snap_list snap_delete snap_open; do
				if ! grep -q "^liber_channel_liber_storage_volume_${method}$" <<<"$consumer_imports"; then
					echo "build-shared: snap does not import concrete volume symbol $method" >&2
					exit 1
				fi
			done
			if grep -Eq 'ChannelClient|ChannelTransport|VecWriter|^liber_channel_impl_liber_storage_' <<<"$consumer_imports"; then
				echo "build-shared: snap bypasses the concrete volume client provider" >&2
				exit 1
			fi
			;;
		volume)
			for method in status set_compression fsck restore; do
				if ! grep -q "^liber_channel_liber_storage_volume_${method}$" <<<"$consumer_imports"; then
					echo "build-shared: volume does not import concrete volume symbol $method" >&2
					exit 1
				fi
			done
			if grep -Eq 'ChannelClient|ChannelTransport|VecWriter|^liber_channel_impl_liber_storage_' <<<"$consumer_imports"; then
				echo "build-shared: volume bypasses the concrete volume client provider" >&2
				exit 1
			fi
			;;
		imgconv)
			for method in open write; do
				if ! grep -q "^liber_channel_liber_storage_volume_${method}$" <<<"$consumer_imports"; then
					echo "build-shared: imgconv does not import concrete volume symbol $method" >&2
					exit 1
				fi
			done
			if grep -Eq 'ChannelClient|ChannelTransport|VecWriter|^liber_channel_impl_liber_storage_' <<<"$consumer_imports"; then
				echo "build-shared: imgconv bypasses the concrete volume client provider" >&2
				exit 1
			fi
			;;
		imgview)
			if ! grep -q '^liber_channel_liber_storage_volume_open$' <<<"$consumer_imports" || grep -Eq 'ChannelClient|ChannelTransport|VecWriter|^liber_channel_impl_liber_storage_' <<<"$consumer_imports"; then
				echo "build-shared: imgview bypasses the concrete volume client provider" >&2
				exit 1
			fi
			;;
		perm)
			if ! grep -q '^liber_channel_liber_security_' <<<"$consumer_imports" || grep -Eq 'ChannelClient|ChannelTransport|VecWriter|^liber_channel_impl_liber_security_' <<<"$consumer_imports"; then
				echo "build-shared: perm bypasses the concrete security client provider" >&2
				exit 1
			fi
			;;
		esac
		declare -A used_consumer_providers=()
		declare -A reached_slot_symbols=()
		for symbol in $consumer_imports; do
			count=0
			owner=""
			for provider in $providers; do
				if [[ -n "${provider_symbols["$provider|$symbol"]:-}" ]]; then
					((count += 1))
					owner="$provider"
				fi
			done
			# A SLOT SYMBOL HAS NO DECLARED PROVIDER AND THAT IS THE POINT. The consumer is built
			# against a SET of candidates, so no `DT_NEEDED` edge names one; what stands behind the
			# symbol is decided at launch, out of the closed set the identity record carries. It may
			# not ALSO have a provider: two answers to "who defines this" is the duplicate the
			# ordinary rule refuses, arriving by another route.
			if [[ -n "$slot_symbols" ]] && grep -qx "$symbol" <<<"$slot_symbols"; then
				if [[ "$count" != 0 ]]; then
					echo "build-shared: $consumer slot symbol $symbol also has $count declared provider(s)" >&2
					exit 1
				fi
				reached_slot_symbols[$symbol]=1
				continue
			fi
			if [[ "$count" != 1 ]]; then
				echo "build-shared: $consumer import $symbol has $count declared providers (expected 1)" >&2
				exit 1
			fi
			used_consumer_providers[$owner]=1
		done
		# AND THE SLOT IS ACTUALLY USED. A declared slot whose symbols nothing imports is a provider
		# position the launch will bind, load and verify for a consumer that never calls through it -
		# which is an image carrying a provider for nobody, decided at build time and invisible after.
		while IFS= read -r symbol; do
			[[ -n "$symbol" ]] || continue
			if [[ -z "${reached_slot_symbols[$symbol]:-}" ]]; then
				echo "build-shared: $consumer declares a selection slot admitting $symbol and imports nothing through it" >&2
				exit 1
			fi
		done <<<"$slot_symbols"
		for provider in $providers; do
			if [[ -z "${used_consumer_providers[$provider]:-}" ]]; then
				echo "build-shared: dynamic $consumer provider $provider satisfies no direct import" >&2
				exit 1
			fi
		done
		published_out="$out"
		out="$published_out.$$.candidate"
		rm -f "$out"
		timing_event consumer link-start
		# `-z undefs` ONLY FOR A CONSUMER WITH SLOTS, and it is not a weakening: the audit above has
		# already decided every undefined symbol individually - each is either defined by exactly one
		# declared provider or admitted by a slot - so what this flag removes is the linker-s
		# SECOND, coarser opinion about a question already answered exactly. Without it the link
		# fails on the slot symbols, because the whole point is that no library on the command line
		# defines them.
		undefined_policy=(--no-allow-shlib-undefined)
		if [[ -n "$slot_symbols" ]]; then
			undefined_policy=(--no-allow-shlib-undefined -z undefs)
		fi
		"$lld" -flavor gnu -m "$emulation" -pie --no-dynamic-linker --hash-style=sysv --gc-sections --build-id=none -e _start "$start_obj" "$consumer_obj" "${provider_inputs[@]}" "${undefined_policy[@]}" -o "$out"
		timing_event consumer link-end
		if ! matches_output 'Type:.*DYN' llvm-readelf -h "$out"; then
			echo "build-shared: $out is not ET_DYN" >&2
			exit 1
		fi
		actual_needed="$(llvm-readelf -d "$out" | sed -n 's/.*Shared library: \[\([^]]*\)\].*/\1/p' | sort -u)"
		if [[ "$actual_needed" != "$expected_needed" ]]; then
			echo "build-shared: $out providers differ from its manifest: $actual_needed" >&2
			exit 1
		fi
		canonical_provider_order "$providers" >/dev/null
		consumer_program_headers="$(llvm-readelf -l "$out")"
		consumer_dynamic_section="$(llvm-readelf -d "$out")"
		if grep -q 'INTERP' <<<"$consumer_program_headers" || grep -Eq '\((RPATH|RUNPATH|TEXTREL)\)' <<<"$consumer_dynamic_section"; then
			echo "build-shared: $out has a forbidden dynamic-loader contract" >&2
			exit 1
		fi
		if ! llvm-readelf -l "$out" | awk '$1 == "LOAD" && $0 ~ /W/ && $0 ~ /E/ { bad = 1 } END { exit bad }'; then
			echo "build-shared: $out contains a writable executable segment" >&2
			exit 1
		fi
		forbidden_definitions="$(llvm-readelf --wide --symbols "$out" | awk '$7 != "UND" && $8 ~ /^(__rust_alloc|__rust_dealloc|rust_begin_unwind|memcpy|memmove|memset|memcmp|liber_rt_start|print|inherit_stdout)$/ {print $8}')"
		if [[ -n "$forbidden_definitions" ]]; then
			echo "build-shared: $out contains runtime/provider definitions: $forbidden_definitions" >&2
			exit 1
		fi
		llvm-strip --strip-debug "$out"
		emit_identity "$out" "$consumer_expected_identity"
		mv "$out" "$published_out"
		out="$published_out"
		record_artifact_cache "$out" "$consumer_cache_prefix" "$consumer_cache_key" "$consumer_cache_inputs"
		if [[ -n "$object_inputs" ]]; then rm -f "$object_inputs"; fi
		rm -f "$consumer_expected_identity"
		pending_identity_record=""
		write_artifact_state "$consumer_state_key" "$consumer_state_header" "" \
			"$out" "$consumer_cache_prefix.build-key" "$consumer_cache_prefix.sha256" \
			"$consumer_cache_prefix.audit" "$object_reference" "$consumer_obj" \
			"$object_cache_prefix.build-key" "$object_cache_prefix.sha256" "$start_obj"
		echo "build-shared: $out ($(stat -c %s "$out") bytes, PIE)"
	done <<<"$dynamic_rows"
	# THE CANDIDATES, NOW THAT THE EXECUTABLES THAT RECORD THEM EXIST.
	verify_staged_selection_candidates || exit 1
	consumer_seconds=$((SECONDS - consumer_started))
	timing_event consumers end
fi

if matches_line pix printf '%s\n' "${artifacts[@]}"; then
	probe="$(source_path dyn_probe)"
	probe_out="$(program_file dyn_probe)"
	probe_dir="$(dirname "$probe_out")"
	mkdir -p "$probe_dir"
	probe_source_sha="$(source_digest "$probe")"
	probe_expected_identity="$(mktemp "$build_scratch/identity-record.XXXXXX")"
	pending_identity_record="$probe_expected_identity"
	write_identity_record executable dyn_probe dyn_probe "$probe_source_sha" - "pix lsrt" "$probe_expected_identity"
	probe_expected_needed="$(printf '%s\n' pix.lslib lsrt.lslib | sort -u)"
	audit_provider_export_ownership "pix lsrt"
	probe_cache_prefix="$artifact_cache_dir/executable-dyn_probe"
	probe_cache_inputs="$probe_cache_prefix.inputs.$$.expected"
	artifact_cache_record executable "dynamic dyn_probe dyn_probe volume libexec/dyn_probe.lsexe pix lsrt" "$probe_expected_identity" "cargo=$image_target_config_value" >"$probe_cache_inputs"
	probe_cache_key="$(sha256sum "$probe_cache_inputs" | awk '{print $1}')"
	if [[ "$force_rebuild" == 0 ]] && artifact_cache_valid "$probe_out" "$probe_cache_prefix" "$probe_cache_key" "$probe_expected_identity" "$probe_expected_needed"; then
		canonical_provider_order "pix lsrt" >/dev/null
		verbose_log "build-shared: executable cache hit dyn_probe"
		rm -f "$probe_expected_identity" "$probe_cache_inputs"
		pending_identity_record=""
		if [[ -z "$selected_artifact" ]]; then
			audit_library_destinations
			audit_program_destinations
		fi
		exit 0
	fi
	verbose_log "build-shared: executable cache miss dyn_probe"
	(cd "$probe" && CARGO_TARGET_DIR="$provider_cargo_target" RUST_MIN_STACK="$rust_min_stack" RUSTFLAGS="$rustflags" cargo -Z build-std=core,alloc,compiler_builtins -Z build-std-features=compiler-builtins-mem build --quiet --release --target "$target" --lib)
	probe_rlib="$(newest_matching "$provider_cargo_target/$target/release/deps" 'libdyn_probe-*.rlib')"
	probe_candidate="$probe_out.$$.candidate"
	rm -f "$probe_candidate"
	"$lld" -flavor gnu -m "$emulation" -pie --no-dynamic-linker --hash-style=sysv -e _start --whole-archive "$probe_rlib" --no-whole-archive "$(library_file pix)" "$(library_file lsrt)" --no-allow-shlib-undefined -o "$probe_candidate"
	llvm-strip --strip-debug "$probe_candidate"
	if ! matches_output 'Type:.*DYN' llvm-readelf -h "$probe_candidate" || ! matches_output 'NEEDED.*pix.lslib' llvm-readelf -d "$probe_candidate"; then
		echo "build-shared: $probe_candidate is not a pix.lslib-linked ET_DYN" >&2
		exit 1
	fi
	emit_identity "$probe_candidate" "$probe_expected_identity"
	mv "$probe_candidate" "$probe_out"
	record_artifact_cache "$probe_out" "$probe_cache_prefix" "$probe_cache_key" "$probe_cache_inputs"
	rm -f "$probe_expected_identity"
	pending_identity_record=""
	echo "build-shared: $probe_out ($(stat -c %s "$probe_out") bytes)"
fi

if [[ -z "$selected_artifact" ]]; then
	audit_library_destinations
	audit_program_destinations
fi
