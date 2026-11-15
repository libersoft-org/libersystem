/* Linker script riscv64 - higher-half kernel.
 *
 * QEMU `-machine virt` boots OpenSBI (M-mode) which jumps to the kernel ELF entry
 * (`_start`) in S-mode, MMU off, a0 = hartid, a1 = DTB pointer. QEMU `-kernel`
 * loads the ELF by its physical addresses into DRAM (base 0x8000_0000, OpenSBI
 * takes the first 2 MiB), so the boot stub lives in a low, identity-linked
 * `.boot` section at physical 0x8020_0000: it is position-independent, builds the
 * boot Sv39 table, turns on paging (SATP), then jumps into the higher half.
 *
 * Everything else is linked at KOFF + physical (KOFF = 0xFFFF_FFC0_0000_0000, the
 * base of the Sv39 high canonical half), so the kernel runs from the higher half
 * and the low half is free for userspace. Each high section's load address (AT) is
 * its virtual address minus KOFF, so QEMU still loads it physically just above the
 * boot stub. */

OUTPUT_FORMAT(elf64-littleriscv)
ENTRY(_start)

KOFF = 0xFFFFFFC000000000;

PHDRS
{
	boot	PT_LOAD FLAGS(7); /* RWX - the low boot stub + boot table */
	text	PT_LOAD FLAGS(5); /* RX  */
	rodata	PT_LOAD FLAGS(4); /* R   */
	data	PT_LOAD FLAGS(6); /* RW  */
}

SECTIONS
{
	/* Low, identity-linked boot section (physical == virtual). */
	. = 0x80200000;

	.boot : {
		KEEP(*(.text.boot.entry))
		KEEP(*(.text.boot))
		*(.data.boot)
		. = ALIGN(4096);
		__boot_tables = .;
		. += 4096; /* one Sv39 root table (512 * 8 B) */
		. = ALIGN(4096);
	} :boot
	/* TWO-MEGABYTE BOUNDARY, so the direct map can be split here (KERN-ARCH-006).
	 *
	 * The kernel runs out of the direct map - virtual = KOFF + physical - and the boot stub maps it
	 * with 1 GiB leaves carrying V|R|W|X: every page of RAM is executable through it and the
	 * kernel's own text is writable through it. `harden_direct_map` replaces those leaves with
	 * 2 MiB ones and gives each the permissions its contents want, which needs each permission
	 * boundary to BE a 2 MiB boundary. Outside the section, so the gap costs address space rather
	 * than image bytes. */
	. = ALIGN(2M);
	__boot_phys_end = .;

	/* Higher-half kernel: virtual = KOFF + physical (load address). */
	. = __boot_phys_end + KOFF;
	/* Where the kernel was loaded, as a higher-half address the kernel can take: the start of the image a hibernation's
	 * snapshot copies whole (`bootmem::retained_map`). */
	__kernel_load = ADDR(.boot) + KOFF;
	/* The read-execute span, as higher-half addresses - `harden_direct_map` masks KOFF off, the way
	 * `usable_region` already does for `__kernel_end`. */
	__kernel_rx_start = .;
	/* THE KERNEL'S CODE AND READ-ONLY DATA, from here to `__kernel_image_end`: what a hibernation image's system digest
	 * reads of the kernel it was written by. */
	__kernel_image_start = .;

	.text : AT(ADDR(.text) - KOFF) {
		*(.text .text.*)
	} :text
	/* Where the kernel's code ends: the scheduler's list of a boot that stopped names a word on a stack as code by it. */
	__kernel_text_end = .;

	. = ALIGN(4096);

	.rodata : AT(ADDR(.rodata) - KOFF) {
		*(.rodata .rodata.*)
		*(.srodata .srodata.*)
	} :rodata

	/* Where a kernel instruction is allowed to fault, and where it resumes.
	 *
	 * Emitted by the user-copy routines themselves (see kernel/extable.rs), so a routine that is
	 * compiled out takes its entries with it and nothing has to register anything at boot. Read-only
	 * data: the table is generated at link time and never written.
	 */
	. = ALIGN(8);
	.extable : AT(ADDR(.extable) - KOFF) {
		__extable_start = .;
		KEEP(*(.extable))
		__extable_end = .;
	} :rodata
	__kernel_image_end = .;

	/* And the second boundary: everything above here is written, so nothing above here may be
	 * executable. */
	. = ALIGN(2M);
	__kernel_rx_end = .;

	.data : AT(ADDR(.data) - KOFF) {
		*(.data .data.*)
		*(.sdata .sdata.*)
	} :data

	.bss (NOLOAD) : AT(ADDR(.bss) - KOFF) {
		__bss_start = .;
		*(.bss .bss.*)
		*(.sbss .sbss.*)
		*(COMMON)
		. = ALIGN(16);
		__bss_end = .;
		/* boot stack: reserved RAM (uninitialized), higher-half addresses. */
		. = ALIGN(16);
		__boot_stack_bottom = .;
		/* 256 KiB, for the same reason as aarch64: the test suite formats a LiberFS volume in
		   the kernel to build its storage fixture, which walks a B-tree and a transaction log and
		   overflowed 64 KiB into .bss. The symptom is corruption rather than a fault - the serial
		   port dumps memory - so the cost of getting it wrong is high and the reserved image is
		   cheap. Fixed on aarch64 first; this one was missed, and riscv64 failed the same way. */
		. += 0x40000;
		__boot_stack_top = .;
	} :data

	/* End of the loaded image; a higher-half VA (mask off KOFF for the physical
	   address). The frame allocator seeds from free DRAM above it. */
	__kernel_end = .;

	/DISCARD/ : {
		*(.eh_frame)
		*(.eh_frame_hdr)
		*(.note .note.*)
		*(.comment)
		*(.riscv.attributes)
	}
}
