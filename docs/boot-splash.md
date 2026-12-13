<!-- SPDX-License-Identifier: BSD-3-Clause -->
# Graphical boot

JuanitOS boots like BeOS or Haiku: a black screen, the logo, and a row of icons that light up as the system starts. No text scrolls by. The boot is three small Rust programs that hand the picture to each other.

![boot card](images/boot-splash.png)

| Phase             | Who draws                    | Icons lit                          |
|-------------------|------------------------------|------------------------------------|
| firmware → loader | `jos-boot.efi` (pre-loader)  | boot                               |
| kernel            | the kernel, with the PNG splash | boot, kernel                    |
| system services   | `jos-splash` daemon          | + storage, network, qubes, desktop |
| login             | the login screen (`jos-greet`) | none                             |

Under the icons, a progress bar reaches the last lit icon. A line of text names the current step, such as *STARTING NETWORK*. At shutdown the icons go out from the right, and the line reads *SHUTTING DOWN*.

## The pre-loader

`jos-boot.efi` runs first. It:

1. Switches the screen to the largest sensible resolution (up to 4K) and draws the card.
2. Waits 3 seconds. **Enter** boots at once. Any other key opens a menu: *Boot JuanitOS*, *Boot verbose*, *Single user*, *FreeBSD loader menu*, *Reboot*.
3. Starts FreeBSD's own loader.

Without a graphics display, such as a serial-only server, it skips the card and boots to the serial console. The live installer then runs in text mode.

## When a boot fails

- **Root cannot be mounted** (for example a broken Ventoy setup): after a few seconds the screen switches from the card to the kernel's messages, with the error. You can then type a valid root.
- **A quiet boot dies before the system starts**: the next start shows *The last boot did not finish - booting verbose*. The mark clears once a boot reaches the system services.
- **Verbose boot**: press any key except Enter while the first card is shown, then choose *Boot verbose*. Every kernel and service message is printed.
- **Esc** on the splash hides the card and shows the text console, so service messages and prompts are visible. Esc again brings the card back.

To force a quiet boot again by hand, delete the mark from a root shell:

```sh
efivar -D -n 62c99c6c-b34c-4e15-9e6c-fe06ff08543b-JuanitOSBootPending
```

## Known limits

- **One black gap of 1 to 3 seconds** between the pre-loader and the kernel's splash, while the loader reads the kernel. The stock loader gives no way to avoid it.
- **BIOS boot** is text only. Those machines get the text installer and the text console.
- **Ventoy's direct boot** (see [installer](installer.md)) skips the pre-loader and the kernel splash.
- **Power-off can hang on some firmware** with the screen frozen and the CPU busy. The installed system sets `hw.efi.poweroff="0"` to avoid this. `sysctl hw.efi.poweroff=1` restores FreeBSD's default if ACPI power-off does not work on your machine.
- A splash process that is killed leaves its terminal on screen. Alt+F1 brings the text console back.
