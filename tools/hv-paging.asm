; SPDX-License-Identifier: BSD-3-Clause
; A paging test guest for jos-hv: tools/uefi-test.sh hv-shadow assembles it
; (nasm -f bin) and runs it as \EFI\JUANITOS\GUEST.BIN, with nested paging
; (to check the test against the CPU) and on shadow page tables. From real
; mode at 0000:7C00 it enters 32-bit protected mode and checks what a
; hypervisor's shadow tables must get right: 32-bit paging with 4 KiB and
; 4 MiB pages (an alias of one 4 MiB page, accessed and dirty bits, a page
; fault on a missing table with CR2 and the error code, CR0.WP, INVLPG of
; both halves of a 4 MiB page), then PAE paging (2 MiB pages, dirty bits,
; a no-execute fetch fault). Each part prints a line; a failure prints
; "FAIL: ..." and halts; any other exception triple-faults.

	bits 16
	org 0x7c00

PD	equ 0x10000		; 32-bit page directory
PT	equ 0x11000		; its table for 0-4 MiB
PDPT	equ 0x12000		; PAE
PAE_PD	equ 0x13000		; PAE directory for 0-1 GiB
COM1	equ 0x3f8
P	equ 1
RW	equ 2
PS	equ 0x80
ACC	equ 0x20
DIRTY	equ 0x40

	cli
	xor ax, ax
	mov ds, ax
	mov es, ax
	mov ss, ax
	mov sp, 0x7c00
	lgdt [gdtr]
	mov eax, cr0
	or eax, 1
	mov cr0, eax
	jmp 0x08:pm

	bits 32

; Fail with message %1 unless ZF is set.
%macro expect 1
	je %%ok
	mov esi, %%msg
	jmp fail
%%msg:	db "FAIL: ", %1, 10, 0
%%ok:
%endmacro

; The page-fault test: expect one fault at %1 with error code %2.
%macro expect_fault 3
	cmp dword [pf_count], 1
	expect %3
	cmp dword [pf_cr2], %1
	expect %3
	cmp dword [pf_error], %2
	expect %3
	mov dword [pf_count], 0
%endmacro

pm:
	mov ax, 0x10
	mov ds, ax
	mov es, ax
	mov ss, ax
	mov esp, 0x7c00
	mov eax, pf_handler
	mov [idt + 14 * 8], ax
	mov word [idt + 14 * 8 + 2], 0x08
	mov word [idt + 14 * 8 + 4], 0x8e00
	shr eax, 16
	mov [idt + 14 * 8 + 6], ax
	lidt [idtr]

	; 32-bit paging: 0-4 MiB in 4 KiB pages, 4-8 MiB as one 4 MiB page,
	; 8-12 MiB an alias of it, 12-16 MiB missing.
	mov edi, PD
	mov ecx, 2048
	xor eax, eax
	rep stosd
	mov edi, PT
	mov eax, P | RW
	mov ecx, 1024
.fill:
	stosd
	add eax, 0x1000
	loop .fill
	mov dword [PD + 0 * 4], PT | P | RW
	mov dword [PD + 1 * 4], 0x400000 | P | RW | PS
	mov dword [PD + 2 * 4], 0x400000 | P | RW | PS
	mov eax, cr4
	or eax, 0x10		; PSE
	mov cr4, eax
	mov eax, PD
	mov cr3, eax
	mov eax, cr0
	or eax, 0x80010000	; PG, WP
	mov cr0, eax

	mov dword [0x800100], 0x12345678
	cmp dword [0x400100], 0x12345678
	expect "a write through the 4 MiB alias is not seen"
	mov eax, [PD + 2 * 4]
	and eax, ACC | DIRTY
	cmp eax, ACC | DIRTY
	expect "the written 4 MiB page is not accessed and dirty"
	mov eax, [PD + 1 * 4]
	and eax, ACC | DIRTY
	cmp eax, ACC
	expect "the read 4 MiB page is not accessed and clean"

	mov dword [pf_fix], map_12m
	mov dword [0xc00100], 0xcafe
	expect_fault 0xc00100, 2, "write to a missing table"
	cmp dword [0x400100], 0xcafe
	expect "the page fault handler's mapping is not used"
	mov eax, [PT + 7 * 4]	; the stack's page, written by the fault
	and eax, ACC | DIRTY
	cmp eax, ACC | DIRTY
	expect "the stack's 4 KiB page is not accessed and dirty"

	mov dword [PT + 5 * 4], 0x5000 | P
	invlpg [0x5000]
	mov dword [pf_fix], unprotect_5000
	mov dword [0x5000], 1
	expect_fault 0x5000, 3, "write to a read-only page with CR0.WP"

	mov dword [0x200100], 0x600d
	mov eax, [0xa00100]	; both halves of the alias in the TLB
	mov eax, [0x800100]
	mov dword [PD + 2 * 4], 0 | P | RW | PS
	invlpg [0x800000]
	mov eax, [0x800000 + 0x7c00]
	cmp eax, [0x7c00]
	expect "INVLPG did not drop the first half of a 4 MiB page"
	mov eax, [0xa00000 + 0x100]
	cmp eax, [0x200100]
	expect "INVLPG did not drop the second half of a 4 MiB page"
	mov esi, msg_32
	call print

	; PAE: 0-16 MiB in 2 MiB pages, 6-8 MiB no-execute.
	mov eax, cr0
	and eax, 0x7fffffff
	mov cr0, eax
	mov edi, PDPT
	mov ecx, 2048
	xor eax, eax
	rep stosd
	mov dword [PDPT], PAE_PD | P
	mov eax, P | RW | PS
	mov edi, PAE_PD
	mov ecx, 8
.fill_pae:
	mov [edi], eax
	add eax, 0x200000
	add edi, 8
	loop .fill_pae
	mov dword [PAE_PD + 3 * 8 + 4], 0x80000000
	mov ecx, 0xc0000080	; EFER.NXE
	rdmsr
	or eax, 0x800
	wrmsr
	mov eax, cr4
	or eax, 0x20		; PAE
	mov cr4, eax
	mov eax, PDPT
	mov cr3, eax
	mov eax, cr0
	or eax, 0x80000000
	mov cr0, eax

	mov dword [0x400100], 1
	mov eax, [PAE_PD + 2 * 8]
	and eax, ACC | DIRTY
	cmp eax, ACC | DIRTY
	expect "the written 2 MiB page is not accessed and dirty"
	mov byte [0x600000], 0xc3	; ret, never run
	mov dword [pf_fix], no_fix
	mov dword [pf_resume], .after_nx
	mov eax, 0x600000
	jmp eax
.after_nx:
	mov dword [pf_resume], 0
	expect_fault 0x600000, 0x11, "fetch from a no-execute page"
	mov esi, msg_pae
	call print
	mov esi, msg_done
	call print
	hlt

fail:
	call print
	hlt

; #PF: record the address and error code, let [pf_fix] repair the
; tables, and resume at [pf_resume] if set (else retry).
pf_handler:
	pop dword [pf_error]
	push eax
	mov eax, cr2
	mov [pf_cr2], eax
	inc dword [pf_count]
	call [pf_fix]
	mov eax, [pf_resume]
	test eax, eax
	jz .retry
	mov [esp + 4], eax
.retry:
	pop eax
	iret

map_12m:
	mov dword [PD + 3 * 4], 0x400000 | P | RW | PS
	ret

unprotect_5000:
	mov dword [PT + 5 * 4], 0x5000 | P | RW
	ret

no_fix:
	ret

print:
	mov dx, COM1
.next:
	lodsb
	test al, al
	jz .done
	out dx, al
	jmp .next
.done:
	ret

msg_32:	db "32-bit paging: 4 KiB and 4 MiB pages, accessed/dirty bits, #PF, CR0.WP, INVLPG: OK", 10, 0
msg_pae: db "PAE paging: 2 MiB pages, dirty bits, no-execute fetch fault: OK", 10, 0
msg_done: db "Paging tests passed, halting", 10, 0

	align 8
gdt:	dq 0
	dq 0x00cf9a000000ffff	; 0x08: 32-bit code, flat
	dq 0x00cf92000000ffff	; 0x10: data, flat
gdtr:	dw gdtr - gdt - 1
	dd gdt
idtr:	dw 15 * 8 - 1
	dd idt
pf_fix:	dd no_fix
pf_resume: dd 0
pf_count: dd 0
pf_cr2:	dd 0
pf_error: dd 0
	align 8
idt:	times 15 * 8 db 0
