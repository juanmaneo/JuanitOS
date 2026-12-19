#!/bin/sh
# SPDX-License-Identifier: BSD-3-Clause
# Boot the JuanitOS UEFI applications under QEMU + OVMF on a Linux host.
# Needs: qemu-system-x86_64, OVMF, mtools (mformat/mcopy). No root.
#
#   tools/uefi-test.sh boot            # jos-boot.efi: card, menu, chain-load error path
#   tools/uefi-test.sh boot-loader [L] # same, with FreeBSD's loader.efi at EFI/FREEBSD
#                                      # (default: target/work/freebsd/boot/loader.efi from
#                                      #  tools/fetch-freebsd.sh loader)
#   tools/uefi-test.sh loader-only [L] # control: FreeBSD's loader.efi alone (verbose text boot)
#   tools/uefi-test.sh firewall        # jos-firewall.efi with two virtio-nets + config disk;
#                                      # tools/fw-client.py plays the downstream qube
#   tools/uefi-test.sh hv              # jos-hv.efi: the hypervisor kernel runs its built-in
#                                      # guest (needs KVM: VT-x/AMD-V cannot be emulated)
#   tools/uefi-test.sh hv-shot         # same without the exit device, to capture the screen
#   tools/uefi-test.sh hv-smp          # same on 4 CPUs: one VM per CPU
#   tools/uefi-test.sh hv-guest        # jos-hv with tools/hv-guest.asm as EFI/JUANITOS/GUEST.BIN
#   tools/uefi-test.sh hv-shadow       # hv with shadow paging: on a CPU without NPT/EPT
#                                      # (-cpu host,-npt), then forced by EFI/JUANITOS/PAGING
#   tools/uefi-test.sh hv-sched        # eight tools/hv-sched.asm VMs on 2 CPUs (EFI/JUANITOS/VMS):
#                                      # preemption, blocking in hlt, work stealing
#   tools/uefi-test.sh hv-linux [K]    # jos-hv boots Linux kernel K (default: the host's
#                                      # newest /boot/vmlinuz-*), tools/hv-linux/init.c as /init
#   tools/uefi-test.sh hv-linux-shot [K] # same without the exit device, to capture the screen
#                                      # (RUN_SMP=4 RUN_MEM=2048 for four VMs)
#   tools/uefi-test.sh hv-linux-smp [K]  # same on 4 CPUs: four Linux VMs at once
#   tools/uefi-test.sh hv-linux-vcpu [K] # one Linux VM with four concurrently running vCPUs
#   tools/uefi-test.sh hv-freebsd-vcpu [K] # one FreeBSD VM with two concurrently running vCPUs
#   tools/uefi-test.sh hv-freebsd-pci [K] [RESCUE_DIR] # FreeBSD virtio-pci block/net + DMA
#   tools/uefi-test.sh hv-linux-shadow [K] # hv-linux with shadow paging (-cpu host,-npt)
#   tools/uefi-test.sh hv-linux-sched [K] # four Linux VMs sharing 2 CPUs
#   tools/uefi-test.sh hv-linux-disk [K] # same with an ext4 image (mke2fs) as the VM's
#                                      # virtio disk, /dev/vda: read, write, read back
#   tools/uefi-test.sh hv-linux-net [K]  # two app-role Linux VMs boot virtio-net but
#                                      # cannot reach one another without a firewall role
#   tools/uefi-test.sh boot-hv         # jos-boot's menu -> "Hypervisor kernel" -> jos-hv
#   tools/uefi-test.sh mac             # the Intel Mac ESP layout (docs/mac.md): jos-boot only
#                                      # at System/Library/CoreServices/boot.efi, no BOOTX64
#   tools/uefi-test.sh hv-freebsd [K]  # jos-hv boots FreeBSD kernel K (default: the release's,
#                                      # from tools/fetch-freebsd.sh kernel), bhyveload-style
#   tools/uefi-test.sh build           # just (re)build the .efi files and images
#
# Everything lands in $JOS_WORK/uefi-test/ (JOS_WORK defaults to
# ./target/work, so `cargo clean` wipes it). Screens are captured to
# <name>-NN.ppm via the QEMU monitor; serial output goes to
# <name>.serial.log. Set DISPLAY_QEMU=1 to get a window instead of headless.

set -eu

here=$(cd "$(dirname "$0")/.." && pwd)
work=${JOS_WORK:-$here/target/work}
out="$work/uefi-test"
uefi="$here/target/uefi/x86_64-unknown-uefi/release"
mkdir -p "$out"

ovmf=""
for f in /usr/share/OVMF/OVMF_CODE_4M.fd /usr/share/OVMF/OVMF_CODE.fd \
         /usr/share/edk2/ovmf/OVMF_CODE.fd /usr/share/edk2/x64/OVMF_CODE.4m.fd \
         /usr/share/qemu/OVMF.fd; do
	[ -f "$f" ] && { ovmf="$f"; break; }
done
[ -n "$ovmf" ] || { echo "OVMF not found (apt install ovmf)"; exit 1; }
# Debian: OVMF_VARS_4M.fd; Arch: OVMF_VARS.4m.fd; Fedora: OVMF_VARS.fd.
vars_template=""
for f in OVMF_VARS_4M.fd OVMF_VARS.4m.fd OVMF_VARS.fd; do
	[ -f "$(dirname "$ovmf")/$f" ] && { vars_template=$(dirname "$ovmf")/$f; break; }
done
[ -n "$vars_template" ] || { echo "OVMF_VARS not found next to $ovmf"; exit 1; }
vars="$out/OVMF_VARS.fd"
[ -f "$vars" ] || cp "$vars_template" "$vars"


build() {
	for c in jos-boot jos-firewall jos-hv; do
		(cd "$here/crates/$c" && cargo build --release --target-dir "$here/target/uefi")
	done
}

# fat_image <img> <size-MB> <file>=<dest> ...
fat_image() {
	img=$1; size=$2; shift 2
	rm -f "$img"
	mformat -C -i "$img" -T $((size * 2048)) -v JOSTEST ::
	for spec in "$@"; do
		src=${spec%%=*}; dst=${spec#*=}
		d=$(dirname "$dst")
		p=""
		for comp in $(echo "$d" | tr '/' ' '); do
			p="$p/$comp"
			# -D s: skip silently when the directory exists (mtools
			# otherwise asks on the terminal, even with stdin closed).
			mmd -D s -i "$img" "::$p" 2>/dev/null || true
		done
		mcopy -i "$img" -o "$src" "::$dst"
	done
}

# linux_modules <kernel> <dir>: the host's modules for virtio-mmio and
# virtio-net matching <kernel> (by the version in its header), with what
# they need, into <dir> as <nn>-<name>, in load order. Distribution
# kernels build both as modules; a kernel with them built in needs none.
linux_modules() {
	command -v file >/dev/null || return 0
	version=$(file -b "$1" | sed -n 's/.*version \([^ ]*\).*/\1/p')
	mods=/lib/modules/$version
	[ -n "$version" ] && [ -f "$mods/modules.dep" ] || return 0
	mkdir -p "$2"
	for m in virtio_mmio virtio_net; do
		line=$(grep -E "/$m\.ko(\.[a-z]+)?:" "$mods/modules.dep") || continue
		# Dependencies are listed last-loaded first.
		echo "${line#*:}" | tr ' ' '\n' | sed '/^$/d' | tac
		echo "${line%%:*}"
	done | awk '!seen[$0]++' | {
		n=0
		while read -r path; do
			n=$((n + 1))
			cp "$mods/$path" "$2/$(printf %02d $n)-$(basename "$path")"
		done
	}
}

# monitor <command>: one command to the running QEMU's monitor.
monitor() {
	printf '%s\n' "$1" | socat -T2 - TCP:127.0.0.1:$monport >/dev/null 2>&1 || \
		printf '%s\n' "$1" | nc -w1 127.0.0.1 $monport >/dev/null 2>&1 || true
}

# run <name> <seconds> <qemu args...>; set RUN_CLIENT to a command that is
# started 8 s after QEMU and whose exit status becomes the run's result.
# RUN_KEYS is a list of <second>:<key>[,<key>...] typed on the keyboard at
# that second (QEMU sendkey names). RUN_MEM is the RAM size (256 MB),
# RUN_SMP the number of CPUs (1), RUN_CPU the KVM CPU model (host).
# QEMU's own exit status (isa-debug-exit) is left in $qemu_status.
run() {
	name=$1; secs=$2; shift 2
	client_status=0
	qemu_status=0
	log="$out/$name.serial.log"
	# The monitor is a loopback TCP port derived from our pid: Unix sockets
	# cannot live on some mounts (WSL's DrvFs) and are refused by some
	# sandboxes altogether.
	monport=$((40000 + $$ % 20000))
	rm -f "$log"
	[ "${DISPLAY_QEMU:-}" = 1 ] || set -- -display none "$@"
	if [ -w /dev/kvm ]; then
		set -- -accel kvm -cpu "${RUN_CPU:-host}" "$@"
	else
		set -- -accel tcg "$@"
	fi
	qemu-system-x86_64 -m "${RUN_MEM:-256}" -smp "${RUN_SMP:-1}" -machine q35 \
		-drive if=pflash,format=raw,readonly=on,file="$ovmf" \
		-drive if=pflash,format=raw,file="$vars" \
		-serial file:"$log" -vga std \
		-monitor tcp:127.0.0.1:$monport,server,nowait \
		-no-reboot "$@" &
	pid=$!
	i=0
	while [ $i -lt "$secs" ] && kill -0 $pid 2>/dev/null; do
		sleep 1; i=$((i + 1))
		if [ $i -eq 8 ] && [ -n "${RUN_CLIENT:-}" ]; then
			echo "--- $name: client ---"
			sh -c "$RUN_CLIENT" || client_status=$?
		fi
		for spec in ${RUN_KEYS:-}; do
			[ "${spec%%:*}" -eq $i ] || continue
			for key in $(echo "${spec#*:}" | tr ',' ' '); do
				monitor "sendkey $key"
				sleep 0.2
			done
		done
		if [ $((i % 2)) -eq 0 ]; then
			monitor "$(printf 'screendump %s/%s-%02d.ppm' "$out" "$name" "$i")"
		fi
	done
	kill $pid 2>/dev/null || true
	wait $pid || qemu_status=$?
	echo "--- $name: serial log ---"
	cat "$log" 2>/dev/null || true
	find "$out" -maxdepth 1 -name "$name-*.ppm" | sort | tail -3
	return $client_status
}

case "${1:-}" in
build)
	build ;;
boot)
	[ -f "$uefi/jos-boot.efi" ] || build
	fat_image "$out/boot.img" 8 "$uefi/jos-boot.efi=EFI/BOOT/BOOTX64.EFI"
	run boot 14 -drive format=raw,file="$out/boot.img" ;;
boot-loader)
	loader=${2:-$work/freebsd/boot/loader.efi}
	[ -f "$loader" ] || "$here/tools/fetch-freebsd.sh" loader
	[ -f "$uefi/jos-boot.efi" ] || build
	fat_image "$out/boot-loader.img" 16 \
		"$uefi/jos-boot.efi=EFI/BOOT/BOOTX64.EFI" \
		"$loader=EFI/FREEBSD/LOADER.EFI"
	run boot-loader 20 -drive format=raw,file="$out/boot-loader.img" ;;
loader-only)
	loader=${2:-$work/freebsd/boot/loader.efi}
	[ -f "$loader" ] || "$here/tools/fetch-freebsd.sh" loader
	fat_image "$out/loader-only.img" 16 "$loader=EFI/BOOT/BOOTX64.EFI"
	run loader-only 16 -drive format=raw,file="$out/loader-only.img" ;;
firewall)
	[ -f "$uefi/jos-firewall.efi" ] || build
	fat_image "$out/firewall.img" 4 "$uefi/jos-firewall.efi=EFI/BOOT/BOOTX64.EFI"
	# Config disk: what `jos firewall render` produces, NUL-terminated,
	# padded to a sector. Upstream gets DHCP from QEMU's user network.
	cfg="$out/fwcfg.txt"
	printf 'firewall sys-firewall\ngateway 10.137.0.2\nupstream dhcp\nclient work 10.137.0.3 02:4a:5b:98:d2:60\npolicy work allow\n' > "$cfg"
	raw="$out/fwcfg.raw"
	{ cat "$cfg"; printf '\0'; } > "$raw"
	truncate -s 4096 "$raw"
	# bhyve layout: slot 3 upstream, slot 4 downstream, slot 30 (0x1e)
	# config disk. QEMU takes PCI slots in hex. q35 puts these on the root
	# bus as bhyve does. Disable the firmware's iPXE on the NICs so the
	# SimpleNetwork protocol is what the unikernel gets.
	RUN_CLIENT="python3 '$here/tools/fw-client.py'" \
	run firewall 40 \
		-drive format=raw,file="$out/firewall.img",if=none,id=boot \
		-device virtio-blk-pci,drive=boot,addr=0x2 \
		-netdev user,id=up -device virtio-net-pci,netdev=up,addr=0x3,mac=02:4a:00:00:00:01,romfile= \
		-netdev socket,id=down,listen=:7777 -device virtio-net-pci,netdev=down,addr=0x4,mac=02:4a:00:00:00:02,romfile= \
		-drive format=raw,file="$raw",if=none,id=cfg \
		-device virtio-blk-pci,drive=cfg,addr=0x1e ;;
hv)
	[ -w /dev/kvm ] || { echo "hv needs KVM (/dev/kvm): the hypervisor kernel runs real VT-x/AMD-V"; exit 1; }
	[ -f "$uefi/jos-hv.efi" ] || build
	fat_image "$out/hv.img" 4 "$uefi/jos-hv.efi=EFI/BOOT/BOOTX64.EFI"
	# The kernel reports its result on the isa-debug-exit port: 0x10 when
	# the guest halted cleanly (QEMU exits 33), 0x11 otherwise (35).
	run hv 30 -drive format=raw,file="$out/hv.img" \
		-device isa-debug-exit,iobase=0xf4,iosize=0x04
	[ "$qemu_status" -eq 33 ] || { echo "hv: kernel reported failure (qemu exit $qemu_status)"; exit 1; }
	grep -q 'guest> Long mode: 64-bit code, EFER.LMA set' "$log" || \
		{ echo "hv: the guest did not reach long mode"; exit 1; }
	echo "hv: guest went from real to long mode and halted" ;;
hv-smp)
	[ -w /dev/kvm ] || { echo "hv-smp needs KVM (/dev/kvm)"; exit 1; }
	[ -f "$uefi/jos-hv.efi" ] || build
	fat_image "$out/hv.img" 4 "$uefi/jos-hv.efi=EFI/BOOT/BOOTX64.EFI"
	RUN_SMP=4 run hv-smp 30 -drive format=raw,file="$out/hv.img" \
		-device isa-debug-exit,iobase=0xf4,iosize=0x04
	[ "$qemu_status" -eq 33 ] || { echo "hv-smp: kernel reported failure (qemu exit $qemu_status)"; exit 1; }
	[ "$(grep -c '^vm[0-3]> Long mode: 64-bit code, EFER.LMA set' "$log")" -eq 4 ] || \
		{ echo "hv-smp: not every CPU's guest reached long mode"; exit 1; }
	echo "hv-smp: four guests on four CPUs went to long mode and halted" ;;
hv-shot)
	[ -w /dev/kvm ] || { echo "hv-shot needs KVM (/dev/kvm)"; exit 1; }
	[ -f "$uefi/jos-hv.efi" ] || build
	fat_image "$out/hv.img" 4 "$uefi/jos-hv.efi=EFI/BOOT/BOOTX64.EFI"
	run hv-shot 12 -drive format=raw,file="$out/hv.img" ;;
hv-guest)
	[ -w /dev/kvm ] || { echo "hv-guest needs KVM (/dev/kvm)"; exit 1; }
	[ -f "$uefi/jos-hv.efi" ] || build
	nasm -f bin -o "$out/GUEST.BIN" "$here/tools/hv-guest.asm"
	fat_image "$out/hv-guest.img" 4 \
		"$uefi/jos-hv.efi=EFI/BOOT/BOOTX64.EFI" \
		"$out/GUEST.BIN=EFI/JUANITOS/GUEST.BIN"
	run hv-guest 30 -drive format=raw,file="$out/hv-guest.img" \
		-device isa-debug-exit,iobase=0xf4,iosize=0x04
	[ "$qemu_status" -eq 33 ] || { echo "hv-guest: kernel reported failure (qemu exit $qemu_status)"; exit 1; }
	grep -q 'guest> GUEST.BIN from the boot volume says hello' "$log" || \
		{ echo "hv-guest: GUEST.BIN did not run"; exit 1; }
	[ "$(grep -c 'guest> #GP delivered for a refused wrmsr' "$log")" -eq 2 ] || \
		{ echo "hv-guest: the refused MSR writes did not fault"; exit 1; }
	echo "hv-guest: GUEST.BIN ran, took two #GP and halted" ;;
hv-shadow)
	[ -w /dev/kvm ] || { echo "hv-shadow needs KVM (/dev/kvm)"; exit 1; }
	[ -f "$uefi/jos-hv.efi" ] || build
	fat_image "$out/hv.img" 4 "$uefi/jos-hv.efi=EFI/BOOT/BOOTX64.EFI"
	RUN_CPU=host,-npt run hv-shadow 30 -drive format=raw,file="$out/hv.img" \
		-device isa-debug-exit,iobase=0xf4,iosize=0x04
	[ "$qemu_status" -eq 33 ] || { echo "hv-shadow: kernel reported failure (qemu exit $qemu_status)"; exit 1; }
	grep -q 'guest: virtual CPU on AMD-V with shadow paging' "$log" || \
		{ echo "hv-shadow: shadow paging was not used without NPT"; exit 1; }
	grep -q 'guest> Long mode: 64-bit code, EFER.LMA set' "$log" || \
		{ echo "hv-shadow: the guest did not reach long mode"; exit 1; }
	# tools/hv-paging.asm checks 32-bit and PAE paging: first with nested
	# paging (the CPU's answers), then on shadow tables forced by the
	# PAGING file.
	nasm -f bin -o "$out/PAGING.BIN" "$here/tools/hv-paging.asm"
	printf 'shadow\n' > "$out/PAGING"
	fat_image "$out/hv-paging.img" 4 "$uefi/jos-hv.efi=EFI/BOOT/BOOTX64.EFI" \
		"$out/PAGING.BIN=EFI/JUANITOS/GUEST.BIN"
	fat_image "$out/hv-shadow.img" 4 "$uefi/jos-hv.efi=EFI/BOOT/BOOTX64.EFI" \
		"$out/PAGING.BIN=EFI/JUANITOS/GUEST.BIN" "$out/PAGING=EFI/JUANITOS/PAGING"
	for name in hv-paging-nested hv-paging-shadow; do
		img=$out/hv-paging.img
		[ "$name" = hv-paging-nested ] || img=$out/hv-shadow.img
		run "$name" 30 -drive format=raw,file="$img" \
			-device isa-debug-exit,iobase=0xf4,iosize=0x04
		[ "$qemu_status" -eq 33 ] || { echo "$name: kernel reported failure (qemu exit $qemu_status)"; exit 1; }
		grep -q 'guest> Paging tests passed' "$log" || { echo "$name: the paging tests failed"; exit 1; }
	done
	grep -q 'guest: virtual CPU on AMD-V with shadow paging' "$log" || \
		{ echo "hv-shadow: EFI/JUANITOS/PAGING did not force shadow paging"; exit 1; }
	echo "hv-shadow: real to long mode without NPT; 32-bit and PAE paging tests pass, nested and shadow" ;;
hv-sched)
	[ -w /dev/kvm ] || { echo "hv-sched needs KVM (/dev/kvm)"; exit 1; }
	[ -f "$uefi/jos-hv.efi" ] || build
	nasm -f bin -o "$out/SCHED.BIN" "$here/tools/hv-sched.asm"
	printf '# tools/uefi-test.sh hv-sched\nvms 8\nslice 10\n' > "$out/VMS"
	fat_image "$out/hv-sched.img" 4 \
		"$uefi/jos-hv.efi=EFI/BOOT/BOOTX64.EFI" \
		"$out/SCHED.BIN=EFI/JUANITOS/GUEST.BIN" \
		"$out/VMS=EFI/JUANITOS/VMS"
	RUN_SMP=2 RUN_MEM=512 run hv-sched 60 -drive format=raw,file="$out/hv-sched.img" \
		-device isa-debug-exit,iobase=0xf4,iosize=0x04
	[ "$qemu_status" -eq 33 ] || { echo "hv-sched: kernel reported failure (qemu exit $qemu_status)"; exit 1; }
	grep -q '^Scheduler: 8 VM(s) on 2 processor(s)' "$log" || \
		{ echo "hv-sched: the scheduler did not take 8 VMs on 2 processors"; exit 1; }
	[ "$(grep -c '^vm[0-7]> done after 300 ticks' "$log")" -eq 8 ] || \
		{ echo "hv-sched: not every VM finished"; exit 1; }
	# Without preemption a processor would run its first VM to the end
	# before starting the next: every VM must have started before any
	# finished.
	last_start=$(grep -n '^vm[0-7]> spinning' "$log" | tail -n 1 | cut -d: -f1)
	first_end=$(grep -n '^vm[0-7]> done' "$log" | head -n 1 | cut -d: -f1)
	[ "$(grep -c '^vm[0-7]> spinning' "$log")" -eq 8 ] && [ "$last_start" -lt "$first_end" ] || \
		{ echo "hv-sched: a VM finished before every VM had started"; exit 1; }
	[ "$(grep -cE '^vm[0-7]: halted after .* [1-9][0-9]* waits?, [1-9][0-9]* preemptions?' "$log")" -eq 8 ] || \
		{ echo "hv-sched: some VM was never preempted or never waited"; exit 1; }
	echo "hv-sched: eight VMs shared two CPUs (preempted, blocked in hlt) and halted" ;;
boot-hv)
	[ -w /dev/kvm ] || { echo "boot-hv needs KVM (/dev/kvm)"; exit 1; }
	[ -f "$uefi/jos-boot.efi" ] && [ -f "$uefi/jos-hv.efi" ] || build
	fat_image "$out/boot-hv.img" 8 \
		"$uefi/jos-boot.efi=EFI/BOOT/BOOTX64.EFI" \
		"$uefi/jos-hv.efi=EFI/JUANITOS/JOS-HV.EFI"
	# Fresh variables: a boot left pending by another run would make the
	# menu open on "Boot verbose" instead of the first entry.
	vars="$out/boot-hv-vars.fd"
	cp "$vars_template" "$vars"
	# Any key but Enter during the countdown opens the menu (space does
	# nothing once it is open); Up twice from the first entry wraps to the
	# fifth, "Hypervisor kernel (preview)".
	RUN_KEYS="1:spc 2:spc 3:spc 4:spc 5:spc 6:spc 7:spc 8:spc 9:spc 10:spc 11:up,up,ret" \
	run boot-hv 40 -drive format=raw,file="$out/boot-hv.img" \
		-device isa-debug-exit,iobase=0xf4,iosize=0x04
	[ "$qemu_status" -eq 33 ] || { echo "boot-hv: kernel reported failure (qemu exit $qemu_status)"; exit 1; }
	grep -q 'guest> Hello from a real-mode guest' "$log" || \
		{ echo "boot-hv: the guest did not run"; exit 1; }
	echo "boot-hv: jos-boot chain-loaded jos-hv and the guest halted" ;;
mac)
	[ -w /dev/kvm ] || { echo "mac needs KVM (/dev/kvm)"; exit 1; }
	[ -f "$uefi/jos-boot.efi" ] && [ -f "$uefi/jos-hv.efi" ] || build
	mac="$out/mac-files"
	rm -rf "$mac"
	(cd "$here" && cargo run -q -p jos-release -- mac-files --out "$mac")
	cs=System/Library/CoreServices
	# jos-hv stands in for loader.efi: it reports on isa-debug-exit.
	fat_image "$out/mac.img" 8 \
		"$uefi/jos-boot.efi=$cs/boot.efi" \
		"$uefi/jos-hv.efi=EFI/FREEBSD/LOADER.EFI" \
		"$mac/.VolumeIcon.icns=.VolumeIcon.icns" \
		"$mac/$cs/.disk_label=$cs/.disk_label" \
		"$mac/$cs/.disk_label_2x=$cs/.disk_label_2x" \
		"$mac/$cs/.disk_label.contentDetails=$cs/.disk_label.contentDetails" \
		"$mac/$cs/SystemVersion.plist=$cs/SystemVersion.plist"
	mdir -i "$out/mac.img" ::/EFI/BOOT >/dev/null 2>&1 && \
		{ echo "mac: the image must not have the PC fallback"; exit 1; }
	mdir -a -i "$out/mac.img" "::/$cs"
	# OVMF has no Startup Manager: its only boot entry is the bare file
	# path, as the blessed file is to a Mac. The countdown then boots the
	# default entry, LOADER.EFI.
	vars="$out/mac-vars.fd"
	cp "$vars_template" "$vars"
	python3 "$here/tools/ovmf-boot-entry.py" "$vars" JuanitOS "/$cs/boot.efi"
	run mac 40 -nic none -drive format=raw,file="$out/mac.img" \
		-device isa-debug-exit,iobase=0xf4,iosize=0x04
	grep -q 'starting Boot0000 "JuanitOS" from .System.Library.CoreServices.boot.efi' "$log" || \
		{ echo "mac: the firmware did not start the blessed path"; exit 1; }
	[ "$qemu_status" -eq 33 ] || { echo "mac: kernel reported failure (qemu exit $qemu_status)"; exit 1; }
	grep -q 'guest> Hello from a real-mode guest' "$log" || \
		{ echo "mac: the guest did not run"; exit 1; }
	echo "mac: CoreServices/boot.efi (jos-boot) chain-loaded EFI/FREEBSD/LOADER.EFI" ;;
hv-linux|hv-linux-shot|hv-linux-smp|hv-linux-vcpu|hv-linux-shadow|hv-linux-sched|hv-linux-disk|hv-linux-net)
	mode=$1
	[ -w /dev/kvm ] || { echo "$mode needs KVM (/dev/kvm)"; exit 1; }
	[ -f "$uefi/jos-hv.efi" ] || build
	# Default: the host's newest kernel.
	kernel=${2:-$(printf '%s\n' /boot/vmlinuz-* | sort -V | tail -n 1)}
	[ -n "$kernel" ] && [ -r "$kernel" ] || { echo "$mode: no readable Linux kernel (pass one)"; exit 1; }
	command -v musl-gcc >/dev/null || { echo "$mode: needs musl-gcc for /init"; exit 1; }
	root="$out/hv-linux-root"
	rm -rf "$root"
	mkdir -p "$root/dev" "$root/proc"
	musl-gcc -D_GNU_SOURCE -static -Os -s -o "$root/init" "$here/tools/hv-linux/init.c"
	linux_modules "$kernel" "$root/modules"
	(cd "$root" && find . | cpio -o -H newc -R 0:0 --quiet | gzip -9) > "$out/INITRD"
	# The kernel's informational messages show which timers and
	# interrupt controllers it found (one VM's: four would crowd the
	# serial line).
	verbose=loglevel=7
	case $mode in hv-linux-smp|hv-linux-vcpu|hv-linux-sched) verbose= ;; esac
	set -- "$uefi/jos-hv.efi=EFI/BOOT/BOOTX64.EFI" \
		"$kernel=EFI/JUANITOS/GUEST/VMLINUZ" \
		"$out/INITRD=EFI/JUANITOS/GUEST/INITRD" \
		"$out/CMDLINE=EFI/JUANITOS/GUEST/CMDLINE"
	if [ "$mode" = hv-linux-disk ] || [ "$mode" = hv-linux-net ]; then
		PATH=$PATH:/sbin:/usr/sbin
		command -v mke2fs >/dev/null || { echo "$mode: needs mke2fs (e2fsprogs) for the disk"; exit 1; }
		rm -rf "$out/disk-root" "$out/DISK"
		mkdir -p "$out/disk-root"
		echo 'JuanitOS virtio-blk test disk' > "$out/disk-root/signature"
		mke2fs -q -t ext4 -L josdisk -d "$out/disk-root" "$out/DISK" 16M
		set -- "$@" "$out/DISK=EFI/JUANITOS/GUEST/DISK"
	fi
	if [ "$mode" = hv-linux-net ]; then
		verbose=jostest=net
	fi
	if [ "$mode" = hv-linux-vcpu ]; then
		verbose=jostest=vcpu
		printf 'vcpus 4\n' > "$out/VMS"
		set -- "$@" "$out/VMS=EFI/JUANITOS/VMS"
	fi
	if [ "$mode" = hv-linux-net ]; then
		printf 'vms 2\nnet 0 0 0 app 1 02:6a:6f:73:00:00\nnet 1 1 0 app 1 02:6a:6f:73:00:01\n' > "$out/VMS"
		set -- "$@" "$out/VMS=EFI/JUANITOS/VMS"
	fi
	echo "$verbose" > "$out/CMDLINE"
	fat_image "$out/hv-linux.img" 64 "$@"
	if [ "$mode" = hv-linux-sched ]; then
		RUN_SMP=2 RUN_MEM=2048 run hv-linux-sched 180 -drive format=raw,file="$out/hv-linux.img" \
			-device isa-debug-exit,iobase=0xf4,iosize=0x04
		[ "$qemu_status" -eq 33 ] || { echo "hv-linux-sched: kernel reported failure (qemu exit $qemu_status)"; exit 1; }
		grep -q '^Scheduler: 4 VM(s) on 2 processor(s)' "$log" || \
			{ echo "hv-linux-sched: the scheduler did not take 4 VMs on 2 processors"; exit 1; }
		[ "$(grep -c '^vm[0-3]> Hello from Linux userspace on JuanitOS hv' "$log")" -eq 4 ] || \
			{ echo "hv-linux-sched: not every Linux VM reached userspace"; exit 1; }
		[ "$(grep -c '^vm[0-3]> LOC: *[1-9][0-9]* *Local timer' "$log")" -eq 4 ] || \
			{ echo "hv-linux-sched: not every Linux VM ran on its local APIC timer"; exit 1; }
		# Idle in hlt, each was woken on time by its timer: /init's
		# 100 ms sleep took less than 150 ms despite the contention.
		[ "$(grep -cE '^vm[0-3]> Slept 100 ms in 1[0-4][0-9] ms' "$log")" -eq 4 ] || \
			{ echo "hv-linux-sched: a Linux VM was not woken on time"; exit 1; }
		[ "$(grep -cE '^vm[0-3]: halted after .* [1-9][0-9]* waits?, [1-9][0-9]* preemptions?' "$log")" -eq 4 ] || \
			{ echo "hv-linux-sched: some Linux VM never waited or was never preempted"; exit 1; }
		echo "hv-linux-sched: four Linux VMs on two CPUs booted to userspace and halted"
		exit 0
	fi
	echo "$mode: $kernel"
	if [ "$mode" = hv-linux-shot ]; then
		RUN_MEM=${RUN_MEM:-1024} run hv-linux-shot 60 -drive format=raw,file="$out/hv-linux.img"
		exit 0
	fi
	if [ "$mode" = hv-linux-vcpu ]; then
		RUN_SMP=4 RUN_MEM=2048 run hv-linux-vcpu 180 -drive format=raw,file="$out/hv-linux.img" \
			-device isa-debug-exit,iobase=0xf4,iosize=0x04
		[ "$qemu_status" -eq 33 ] || { echo "hv-linux-vcpu: kernel reported failure (qemu exit $qemu_status)"; exit 1; }
		grep -q '^Scheduler: 4 vCPU(s) on 4 processor(s)' "$log" || \
			{ echo "hv-linux-vcpu: one VM did not schedule four vCPUs on four processors"; exit 1; }
		grep -qF 'SMP: online=4 workers=2 executed on guest CPUs 0 and 1' "$log" || \
			{ echo "hv-linux-vcpu: Linux did not execute workers on guest CPUs 0 and 1"; exit 1; }
		grep -Eq '^Guest guest: peak concurrent vCPU execution: [234]' "$log" || \
			{ echo "hv-linux-vcpu: hypervisor did not observe overlapping vCPU run calls"; exit 1; }
		echo "hv-linux-vcpu: one Linux guest booted with four vCPUs; two pinned workers ran on CPUs 0 and 1, and vCPU run calls overlapped"
		exit 0
	fi
	if [ "$mode" = hv-linux-smp ]; then
		RUN_SMP=4 RUN_MEM=2048 run hv-linux-smp 120 -drive format=raw,file="$out/hv-linux.img" \
			-device isa-debug-exit,iobase=0xf4,iosize=0x04
		[ "$qemu_status" -eq 33 ] || { echo "hv-linux-smp: kernel reported failure (qemu exit $qemu_status)"; exit 1; }
		[ "$(grep -c '^vm[0-3]> Hello from Linux userspace on JuanitOS hv' "$log")" -eq 4 ] || \
			{ echo "hv-linux-smp: not every Linux VM reached userspace"; exit 1; }
		[ "$(grep -c '^vm[0-3]> LOC: *[1-9][0-9]* *Local timer' "$log")" -eq 4 ] || \
			{ echo "hv-linux-smp: not every Linux VM ran on its local APIC timer"; exit 1; }
		echo "hv-linux-smp: four Linux VMs on four CPUs booted to userspace and halted"
		exit 0
	fi
	if [ "$mode" = hv-linux-disk ]; then
		RUN_MEM=1024 run hv-linux-disk 120 -drive format=raw,file="$out/hv-linux.img" \
			-device isa-debug-exit,iobase=0xf4,iosize=0x04
		[ "$qemu_status" -eq 33 ] || { echo "$mode: kernel reported failure (qemu exit $qemu_status)"; exit 1; }
		for want in 'guest> Hello over virtio-console (hvc0)' \
			'guest> vda: 16384 KiB, superblock magic 0xef53, label "josdisk"' \
			'guest> vda: /signature: JuanitOS virtio-blk test disk' \
			'guest> vda: wrote, flushed, remounted and read back: written through virtio-blk'; do
			grep -qF "$want" "$log" || { echo "$mode: missing: $want"; exit 1; }
		done
		# Found in the DSDT, interrupting on level-triggered I/O APIC lines.
		grep -q 'guest> *16: *[1-9][0-9]* *IO-APIC *16-fasteoi *virtio0' "$log" || \
			{ echo "$mode: no virtio interrupts on I/O APIC line 16"; exit 1; }
		echo "$mode: Linux used its virtio disk (ext4 read, write, read back) and hvc0"
		exit 0
	fi
	if [ "$mode" = hv-linux-net ]; then
		vms=${RUN_SMP:-2}
		[ "$vms" -eq 2 ] || { echo "$mode: this isolation test uses exactly two VMs"; exit 1; }
		RUN_SMP=$vms RUN_MEM=${RUN_MEM:-1024} run hv-linux-net 120 \
			-drive format=raw,file="$out/hv-linux.img" \
			-device isa-debug-exit,iobase=0xf4,iosize=0x04
		[ "$qemu_status" -eq 33 ] || { echo "$mode: kernel reported failure (qemu exit $qemu_status)"; exit 1; }
		up=$(grep -c '^vm[01]> eth0: up as ' "$log" || true)
		blocked=$(grep -c '^vm[01]> eth0: no answer from ' "$log" || true)
		pongs=$(grep -c '^vm[01]> eth0: pong from ' "$log" || true)
		[ "$up" -eq 2 ] || { echo "$mode: only $up of 2 NICs came up"; exit 1; }
		[ "$blocked" -eq 2 ] && [ "$pongs" -eq 0 ] || \
			{ echo "$mode: app isolation failed ($blocked blocked, $pongs pongs)"; exit 1; }
		echo "$mode: two app qubes booted; switch blocked direct app-to-app traffic"
		exit 0
	fi
	if [ "$mode" = hv-linux-shadow ]; then
		RUN_CPU=host,-npt RUN_MEM=1024 run hv-linux-shadow 180 -drive format=raw,file="$out/hv-linux.img" \
			-device isa-debug-exit,iobase=0xf4,iosize=0x04
		grep -q 'guest: virtual CPU on AMD-V with shadow paging' "$log" || \
			{ echo "hv-linux-shadow: shadow paging was not used"; exit 1; }
		# Linux used the PCIDs shadow paging offers, and found tables kept.
		grep -q 'shadow paging: .* PCID switches ([1-9][0-9]* kept tables)' "$log" || \
			{ echo "hv-linux-shadow: no shadow tables kept across PCID switches"; exit 1; }
	else
		RUN_MEM=1024 run hv-linux 120 -drive format=raw,file="$out/hv-linux.img" \
			-device isa-debug-exit,iobase=0xf4,iosize=0x04
	fi
	[ "$qemu_status" -eq 33 ] || { echo "$mode: kernel reported failure (qemu exit $qemu_status)"; exit 1; }
	grep -q 'guest> Hello from Linux userspace on JuanitOS hv' "$log" || \
		{ echo "$mode: Linux did not reach userspace"; exit 1; }
	# It found the APICs and the PM timer in the ACPI tables, and used them.
	for found in 'ACPI: RSDP 0x00000000000F0000' 'IOAPIC\[0\]: apic_id 0' \
		'TSC deadline timer available' 'ACPI: Using IOAPIC for interrupt routing' \
		'clocksource: acpi_pm' 'IO-APIC *4-edge *ttyS0' 'LOC: *[1-9][0-9]* *Local timer'; do
		grep -q "guest> .*$found" "$log" || { echo "$mode: no '$found' in the kernel log"; exit 1; }
	done
	echo "$mode: Linux booted to userspace on its APICs and halted" ;;
hv-freebsd|hv-freebsd-vcpu|hv-freebsd-pci)
	mode=$1
	[ -w /dev/kvm ] || { echo "$mode needs KVM (/dev/kvm)"; exit 1; }
	[ -f "$uefi/jos-hv.efi" ] || build
	kernel=${2:-$work/freebsd/boot/kernel/kernel}
	if [ ! -f "$kernel" ]; then
		[ -z "${2:-}" ] || { echo "$mode: $kernel not found"; exit 1; }
		"$here/tools/fetch-freebsd.sh" kernel
		kernel=$work/freebsd/boot/kernel/kernel
	fi
	rescue=${3:-$work/freebsd/rescue}
	if [ ! -f "$rescue/rescue" ]; then
		[ -z "${3:-}" ] || { echo "$mode: $rescue/rescue not found"; exit 1; }
		"$here/tools/fetch-freebsd.sh" rescue
		rescue=$work/freebsd/rescue
	fi
	# The root file system: /rescue, and an /etc/rc that powers off.
	if [ "$mode" = hv-freebsd-pci ]; then
		"$here/tools/hv-freebsd-root.sh" "$out/hv-freebsd-root.iso" "$rescue" pci
	else
		"$here/tools/hv-freebsd-root.sh" "$out/hv-freebsd-root.iso" "$rescue"
	fi
	# The kernel environment, as /boot/loader.conf would set it.
	conf="$out/LOADER.CONF"
	printf '%s\n' 'boot_verbose="YES"' 'kern.panic_reboot_wait_time="0"' > "$conf"
	if [ "$mode" = hv-freebsd-vcpu ]; then
		printf 'vcpus 2\n' > "$out/VMS"
		fat_image "$out/hv-freebsd.img" 96 \
			"$uefi/jos-hv.efi=EFI/BOOT/BOOTX64.EFI" \
			"$kernel=EFI/JUANITOS/GUEST/KERNEL" \
			"$conf=EFI/JUANITOS/GUEST/LOADER.CONF" \
			"$out/hv-freebsd-root.iso=EFI/JUANITOS/GUEST/MFSROOT" \
			"$out/VMS=EFI/JUANITOS/VMS"
	elif [ "$mode" = hv-freebsd-pci ]; then
		command -v mke2fs >/dev/null || { echo "$mode needs mke2fs (e2fsprogs) for the disk"; exit 1; }
		command -v truncate >/dev/null || { echo "$mode needs truncate for the disk image"; exit 1; }
		truncate -s 16M "$out/DISK"
		mke2fs -q -t ext4 -F -L josdisk "$out/DISK" 16M
		printf 'vms 1\nnet 0 0 0 app 1 02:6a:6f:73:00:10\n' > "$out/VMS"
		fat_image "$out/hv-freebsd.img" 96 \
			"$uefi/jos-hv.efi=EFI/BOOT/BOOTX64.EFI" \
			"$kernel=EFI/JUANITOS/GUEST/KERNEL" \
			"$conf=EFI/JUANITOS/GUEST/LOADER.CONF" \
			"$out/hv-freebsd-root.iso=EFI/JUANITOS/GUEST/MFSROOT" \
			"$out/DISK=EFI/JUANITOS/GUEST/DISK" \
			"$out/VMS=EFI/JUANITOS/VMS"
	else
		fat_image "$out/hv-freebsd.img" 96 \
			"$uefi/jos-hv.efi=EFI/BOOT/BOOTX64.EFI" \
			"$kernel=EFI/JUANITOS/GUEST/KERNEL" \
			"$conf=EFI/JUANITOS/GUEST/LOADER.CONF" \
			"$out/hv-freebsd-root.iso=EFI/JUANITOS/GUEST/MFSROOT"
	fi
	echo "$mode: $kernel"
	if [ "$mode" = hv-freebsd-vcpu ]; then
		RUN_SMP=2 RUN_MEM=1024 run "$mode" 120 -drive format=raw,file="$out/hv-freebsd.img" \
			-device isa-debug-exit,iobase=0xf4,iosize=0x04
	elif [ "$mode" = hv-freebsd-pci ]; then
		RUN_MEM=1024 run "$mode" 150 -drive format=raw,file="$out/hv-freebsd.img" \
			-device isa-debug-exit,iobase=0xf4,iosize=0x04
	else
		RUN_MEM=1024 run "$mode" 90 -drive format=raw,file="$out/hv-freebsd.img" \
			-device isa-debug-exit,iobase=0xf4,iosize=0x04
	fi
	# Milestones, in boot order: the kernel's first words, its view of
	# the CPU and memory, the APICs and timers from ACPI, the root file
	# system, userland (/etc/rc), and the ACPI power-off.
	for want in 'Copyright (c) 1992-' 'CPU: ' 'real memory  = ' \
		'ioapic0 <Version 1.1> irqs 0-23' 'Timecounter "ACPI-fast"' \
		'Trying to mount root from cd9660:/dev/md0' \
		'JuanitOS: FreeBSD userland is up' 'powered off after'; do
		grep -qF "$want" "$log" || { echo "$mode: no '$want' on the console"; exit 1; }
	done
	[ "$qemu_status" -eq 33 ] || { echo "$mode: jos-hv reported failure (qemu exit $qemu_status)"; exit 1; }
	if [ "$mode" = hv-freebsd-pci ]; then
		grep -qi 'pci0: <ACPI PCI bus>' "$log" || \
			{ echo "$mode: FreeBSD did not attach the ACPI PCI root bridge"; exit 1; }
		grep -qi 'virtio_pci[0-9]*:' "$log" || \
			{ echo "$mode: FreeBSD did not enumerate a virtio_pci function"; exit 1; }
		grep -qF 'vtblk0: <VirtIO Block Adapter> on virtio_pci' "$log" || \
			{ echo "$mode: FreeBSD did not attach the virtio block driver"; exit 1; }
		grep -qF 'GEOM: new disk vtbd0' "$log" || \
			{ echo "$mode: FreeBSD did not expose the vtbd0 disk"; exit 1; }
		grep -qF 'vtnet0:' "$log" || { echo "$mode: FreeBSD did not attach vtnet0"; exit 1; }
		grep -qF 'JuanitOS: FreeBSD PCI block device attached: vtbd0' "$log" || \
			{ echo "$mode: userland did not confirm the block device"; exit 1; }
		grep -qF 'JuanitOS: FreeBSD PCI network device attached: vtnet0' "$log" || \
			{ echo "$mode: userland did not confirm the network device"; exit 1; }
		grep -qF 'JuanitOS: FreeBSD PCI block I/O verified' "$log" || \
			{ echo "$mode: FreeBSD block read/write/read-back failed"; exit 1; }

		grep -F 'virtio_pci' "$log"
		grep -F 'vtblk0:' "$log"
		grep -F 'GEOM: new disk vtbd0' "$log"
		grep -F 'vtnet0:' "$log"
		echo "$mode: actual FreeBSD virtio-pci block/network attached; block virtqueue DMA read-back passed"
	elif [ "$mode" = hv-freebsd-vcpu ]; then
		grep -qF 'Scheduler: 2 vCPU(s) on 2 processor(s)' "$log" || \
			{ echo "$mode: one VM did not schedule two vCPUs on two processors"; exit 1; }
		grep -qF 'MADT: Found CPU APIC ID 1 ACPI ID 1: enabled' "$log" || \
			{ echo "$mode: FreeBSD did not enumerate its second MADT CPU"; exit 1; }
		grep -qF 'SMP: AP CPU #1 Launched!' "$log" || \
			{ echo "$mode: FreeBSD did not launch its second processor"; exit 1; }
		grep -qF 'JuanitOS: FreeBSD 15.1-RELEASE amd64, 2 CPU,' "$log" || \
			{ echo "$mode: FreeBSD userland did not report two online CPUs"; exit 1; }
		grep -F 'JuanitOS: FreeBSD ' "$log"
		echo "$mode: one FreeBSD guest booted with two CPUs and powered off"
	else
		grep -F 'JuanitOS: FreeBSD ' "$log"
		echo "$mode: FreeBSD booted to userland and powered off"
	fi ;;
*)
	sed -n 2,38p "$0"; exit 2 ;;
esac
