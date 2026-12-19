#!/bin/sh
# SPDX-License-Identifier: BSD-3-Clause
# Build the root file system of jos-hv's FreeBSD test guest: an ISO 9660
# image with Rock Ridge (FreeBSD mounts it as cd9660 from the md(4) disk
# jos-hv preloads, \EFI\JUANITOS\GUEST\MFSROOT).
#
#   tools/hv-freebsd-root.sh OUT.iso [RESCUE_DIR] [pci]
#
# RESCUE_DIR is FreeBSD's /rescue (default: target/work/freebsd/rescue,
# from tools/fetch-freebsd.sh rescue): one static crunched binary that
# acts as whichever of its programs argv[0] names. The image holds it
# once, with a symlink per program, /sbin/init and /bin/sh pointing into
# it, and an /etc/rc that reports on the system from userland and powers
# the machine off (ACPI S5).

set -eu

here=$(cd "$(dirname "$0")/.." && pwd)
work=${JOS_WORK:-$here/target/work}
[ $# -ge 1 ] || { sed -n 2,14p "$0"; exit 2; }
iso=$1
rescue=${2:-$work/freebsd/rescue}
pci_test=${3:-}
case "$pci_test" in
	''|pci) ;;
	*) echo "unknown FreeBSD root test: $pci_test" >&2; exit 2 ;;
esac
if [ ! -f "$rescue/rescue" ]; then
	[ -z "${2:-}" ] || { echo "$rescue/rescue not found" >&2; exit 1; }
	"$here/tools/fetch-freebsd.sh" rescue
	rescue=$work/freebsd/rescue
fi

tree=$(mktemp -d)
trap 'rm -rf "$tree"' EXIT
mkdir -p "$tree/rescue" "$tree/bin" "$tree/sbin" "$tree/etc" "$tree/dev" "$tree/tmp"
[ "$pci_test" != pci ] || : > "$tree/etc/jos-freebsd-pci-test"
cp "$rescue/rescue" "$tree/rescue/rescue"
for p in "$rescue"/*; do
	name=${p##*/}
	[ "$name" = rescue ] || ln -s rescue "$tree/rescue/$name"
done
ln -s ../rescue/init "$tree/sbin/init"
ln -s ../rescue/sh "$tree/bin/sh"
: > "$tree/etc/fstab"
# shutdown(8) pipes its warning to wall(8), which /rescue lacks: without
# a reader it dies of SIGPIPE before it signals init(8). This one shows
# the warning on the console.
printf '%s\n' '#!/rescue/sh' 'exec /rescue/cat' > "$tree/rescue/wall"
chmod 755 "$tree/rescue/wall"

# init(8) runs `sh /etc/rc autoboot` on the way to multi-user.
cat > "$tree/etc/rc" <<'EOF'
#!/bin/sh
# The JuanitOS hv test guest: prove userland runs, then switch off.
PATH=/rescue
export PATH
echo "JuanitOS: FreeBSD userland is up (init, $0 $*)"
echo "JuanitOS: $(sysctl -n kern.ostype) $(sysctl -n kern.osrelease)" \
	"$(sysctl -n hw.machine), $(sysctl -n hw.ncpu) CPU," \
	"$(($(sysctl -n hw.physmem) / 1048576)) MiB"
echo "JuanitOS: root: $(mount -p | head -n 1)"
if [ -f /etc/jos-freebsd-pci-test ]; then
	pci_disk=no
	disks=$(sysctl -n kern.disks)
	case " $disks " in
		*" vtbd0 "*)
			pci_disk=yes
			echo "JuanitOS: FreeBSD PCI block device attached: vtbd0" ;;
		*) echo "JuanitOS: FreeBSD PCI block device missing (kern.disks: $disks)" ;;
	esac
	interfaces=$(ifconfig -l)
	case " $interfaces " in
		*" vtnet0 "*) echo "JuanitOS: FreeBSD PCI network device attached: vtnet0" ;;
		*) echo "JuanitOS: FreeBSD PCI network device missing (ifconfig -l: $interfaces)" ;;
	esac
	if [ "$pci_disk" = yes ]; then
		marker='JOS PCI DMA 0123'
		expected=$(
			i=0
			while [ "$i" -lt 32 ]; do
				printf '%s' "$marker"
				i=$((i + 1))
			done | md5 -q
		)
		if {
			i=0
			while [ "$i" -lt 32 ]; do
				printf '%s' "$marker"
				i=$((i + 1))
			done
		} | dd of=/dev/vtbd0 bs=512 seek=32767 count=1 conv=notrunc 2>/dev/null; then
			actual=$(dd if=/dev/vtbd0 bs=512 skip=32767 count=1 2>/dev/null | md5 -q)
			if [ -n "$expected" ] && [ "$expected" = "$actual" ]; then
				echo "JuanitOS: FreeBSD PCI block I/O verified (512-byte virtqueue DMA marker)"
			else
				echo "JuanitOS: FreeBSD PCI block read-back mismatch (expected $expected, got $actual)"
			fi
		else
			echo "JuanitOS: FreeBSD PCI block write failed"
		fi
	fi
fi
sleep 1 && echo "JuanitOS: slept 1 s on the guest's clock"
echo "JuanitOS: powering off"
# shutdown(8) carries on in the background and signals init(8), which
# stops everything (this script too) and powers off.
poweroff
sleep 60
EOF
chmod 755 "$tree/etc/rc"

if command -v xorriso >/dev/null; then
	mkiso() { xorriso -as mkisofs "$@"; }
elif command -v mkisofs >/dev/null; then
	mkiso() { mkisofs "$@"; }
else
	mkiso() { genisoimage "$@"; }
fi
mkiso -quiet -r -V JOS_FREEBSD_ROOT -o "$iso" "$tree"
ls -la "$iso"
