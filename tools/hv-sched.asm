; SPDX-License-Identifier: BSD-3-Clause
; A guest for jos-hv's scheduler test: tools/uefi-test.sh hv-sched
; assembles it (nasm -f bin), puts it on the boot volume as
; \EFI\JUANITOS\GUEST.BIN and asks for more VMs than processors.
; It runs at 0000:7C00 in real mode like a boot sector. It programs the
; PIC and the PIT (IRQ 0 at 1000 Hz) and counts the ticks. First it spins
; for 200 ticks without ever leaving the guest, so only the host timer
; can give its processor to another VM (preemption); then it halts with
; interrupts on until tick 300, so its processor is free while it waits
; (blocking). Then it says done and halts with interrupts off.

	bits 16
	org 0x7c00

	cli
	cld
	xor ax, ax
	mov ds, ax
	mov ss, ax
	mov sp, 0x7c00
	mov word [8 * 4], tick		; IRQ 0 is vector 8 (ICW2 below)
	mov word [8 * 4 + 2], 0

	; Master: edge, cascade, ICW4; vectors 0x08-0x0F; slave on IRQ 2.
	mov al, 0x11
	out 0x20, al
	mov al, 0x08
	out 0x21, al
	mov al, 0x04
	out 0x21, al
	mov al, 0x01
	out 0x21, al
	; Slave: vectors 0x70-0x77, cascade identity 2.
	mov al, 0x11
	out 0xa0, al
	mov al, 0x70
	out 0xa1, al
	mov al, 0x02
	out 0xa1, al
	mov al, 0x01
	out 0xa1, al
	; Only IRQ 0.
	mov al, 0xfe
	out 0x21, al
	mov al, 0xff
	out 0xa1, al

	; PIT channel 0, lobyte/hibyte, mode 2 (rate generator): 1000 Hz.
	mov al, 0x34
	out 0x43, al
	mov ax, 1193
	out 0x40, al
	mov al, ah
	out 0x40, al

	mov si, spinning
	call print
	sti
.spin:
	cmp word [ticks], 200
	jb .spin
.wait:
	hlt
	cmp word [ticks], 300
	jb .wait

	cli
	mov si, done
	call print
	hlt

tick:
	push ax
	inc word [ticks]
	mov al, 0x20			; non-specific EOI
	out 0x20, al
	pop ax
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

ticks:		dw 0
spinning:	db "spinning until tick 200, then waiting until tick 300", 10, 0
done:		db "done after 300 ticks", 10, 0
