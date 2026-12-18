; SPDX-License-Identifier: BSD-3-Clause
; A replacement guest for jos-hv: tools/uefi-test.sh hv-guest assembles it
; (nasm -f bin) and puts it on the boot volume as \EFI\JUANITOS\GUEST.BIN.
; It runs at 0000:7C00 in real mode like a boot sector, writes one line to
; COM1 and halts.

	bits 16
	org 0x7c00

	cli
	xor ax, ax
	mov ds, ax
	mov ss, ax
	mov sp, 0x7c00
	mov dx, 0x3f8
	mov si, msg
.next:
	lodsb
	test al, al
	jz .done
	out dx, al
	jmp .next
.done:
	hlt

msg:	db "GUEST.BIN from the boot volume says hello", 10, 0
