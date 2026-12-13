<!-- SPDX-License-Identifier: BSD-3-Clause -->
# Secure Boot with your own keys

JuanitOS is not signed by Microsoft, so firmware with its factory keys refuses to run its boot files. Instead, you make your own keys, sign the installed system's boot files, and enroll your keys in the firmware. Everything is done by `jos secureboot`, on the installed system.

The live ISO is not signed. Boot it, and install it, with Secure Boot off.

## The keys

| Key                       | Signs                       | Firmware variable |
|---------------------------|-----------------------------|-------------------|
| PK, Platform Key          | changes to PK and KEK       | `PK`              |
| KEK, Key Exchange Key     | changes to the signature database | `KEK`       |
| db, signature database key | the boot files             | `db`              |

The keys live in `/usr/local/etc/juanitos/secureboot/`, with mode 700. Each key has a private key, certificates, and the files the firmware needs.

**Back up that directory, somewhere other than this machine.** Without `PK.key`, the keys can only be changed by clearing them in the firmware setup. Without `db.key`, nothing new can be signed.

## Commands

```sh
jos secureboot status          # firmware state, keys, and which boot files are signed
jos secureboot keygen          # make PK, KEK and db (--no-vendor, --force)
jos secureboot sign-esp        # sign the JuanitOS boot files on the EFI partition
jos secureboot sign FILE...    # sign any EFI program in place
jos secureboot enroll          # write the keys to a firmware in setup mode
```

- **`keygen`** saves the firmware's own keys next to yours, so the vendor's option ROMs keep working. Many graphics and network cards need them, and without them the screen stays black. `--no-vendor` trusts only your keys. `--force` replaces existing keys, and anything they had enrolled stops working.
- **`sign-esp`** signs only the boot files that are the installed system's own. Another system's file at the same path is reported and left alone.
- **`sign`** replaces any existing signature. The new image is written beside the old one first, so a full disk does not lose it.
- **`enroll`** refuses unless the firmware is in setup mode.

## Turning it on

1. `jos secureboot keygen`, while Secure Boot is still off.
2. `jos secureboot sign-esp`.
3. In the firmware setup, clear the Platform Key. The option is often called "Reset to Setup Mode" or "Delete all Secure Boot keys".
4. `jos secureboot enroll`. If that fails, use the firmware's own key menu. Import the files from `EFI/JUANITOS/keys` on the EFI partition, in this order: `db`, `KEK`, `PK`.
5. Turn Secure Boot on and reboot. `jos secureboot status` should report `Secure Boot: enabled`.

To go back, turn Secure Boot off, or restore the factory keys in the firmware setup.

## After an update

Run `jos secureboot sign-esp` again whenever the boot files change: after a FreeBSD update of the loader, or a new `jos-boot.efi`. An unsigned loader is refused, and the machine will not boot. If that happens, turn Secure Boot off, boot, sign again, and turn it back on.

## Limits

- **The chain stops at the loader.** The firmware checks the pre-loader, and the pre-loader checks FreeBSD's loader. Neither checks the kernel. Secure Boot here keeps foreign bootloaders off the machine. It does not prove the kernel is the one you installed.
- **The firmware's revocation list (dbx) is left alone.**
- **Other systems on a shared EFI partition** are never signed. Without the vendor keys, their own signed loaders (such as Windows Boot Manager or Linux shim) stop booting. With `--no-vendor` they stop too. Keeping the vendor keys avoids that.
- **Real firmware is untested.** Enrolling the keys has only been run against a fake `efivar`. The firmware's own key menu is the fallback.
- The 32-bit loader for old Intel Macs is not signed. Those machines have no Secure Boot.

## Testing under QEMU

```sh
cargo run -p jos-release -- secureboot-test
```

This boots a Secure Boot build of OVMF three times, with a small EFI partition in three states:

| Case              | Boot files                              | Expected result                                  |
|-------------------|-----------------------------------------|--------------------------------------------------|
| `signed`          | signed pre-loader, signed loader        | the loader runs                                  |
| `unsigned-loader` | signed pre-loader, unsigned loader      | the pre-loader refuses the loader (access denied) |
| `unsigned-boot`   | unsigned pre-loader                     | the firmware refuses the pre-loader              |

This test proves the signatures and the key setup. It does not test `enroll`.
