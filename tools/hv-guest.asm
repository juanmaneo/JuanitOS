; SPDX-License-Identifier: BSD-3-Clause
; A replacement guest for jos-hv: tools/uefi-test.sh hv-guest assembles it
; (nasm -f bin) and puts it on the boot volume as \EFI\JUANITOS\GUEST.BIN.
; It runs at 0000:7C00 in real mode like a boot sector. It writes two MSRs
; with values the CPU refuses (a reserved EFER bit, an undefined PAT memory
; type), so the hypervisor must deliver a #GP for each; the handler
; reports it and skips the 2-byte wrmsr. Then it says hello and halts.

	bits 16
	org 0x7c00

	cli
	xor ax, ax
	mov ds, ax
	mov ss, ax
	mov sp, 0x7c00
	mov word [13 * 4], gp_handler
	mov word [13 * 4 + 2], 0
	mov ecx, 0xc0000080	; EFER
	mov eax, 1 << 20
	xor edx, edx
	wrmsr
	mov ecx, 0x277		; PAT
	mov eax, 0x02
	wrmsr
	mov si, msg
	call print
	hlt

gp_handler:
	push bp
	mov bp, sp
	add word [bp + 2], 2	; past the wrmsr
	pop bp
	mov si, gp_msg
	call print
	iret

print:
	mov dx, 0x3f8
.next:
	lodsb
	test al, al
	jz .done
	out dx, al
	jmp .next
.done:
	ret

gp_msg:	db "#GP delivered for a refused wrmsr", 10, 0
msg:	db "GUEST.BIN from the boot volume says hello", 10, 0
