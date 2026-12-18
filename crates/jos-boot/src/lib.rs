// SPDX-License-Identifier: BSD-3-Clause
//! The firmware-independent half of `jos-boot`: what the menu offers, how
//! keys move through it, and how the chosen entry becomes `loader.efi`
//! arguments. Everything here is plain data so it can be unit-tested on
//! the development host; `main.rs` wires it to UEFI.
//!
//! # How a quiet boot works (FreeBSD 15.1 `stand/efi/loader`)
//!
//! `loader.efi` splits its `LoadOptions` on spaces and feeds every word to
//! `boot_parse_arg`: `-m` sets `RB_MUTE`, `-v`/`-s` the usual flags, and
//! `name=value` becomes a loader environment variable. Two variables
//! make the loader go straight to the kernel without drawing anything:
//!
//! - `autoboot_delay=-1` — boot immediately, no countdown;
//! - `beastie_disable=YES` — never show the Lua menu;
//!
//! The loader console stays visible: encrypted GELI disks need its
//! passphrase prompt before the kernel starts. `-m` still mutes kernel
//! console output, so its `vt(4)` paints the `splash=` PNG from
//! `loader.conf` instead of console text, and `jos-splash` takes over once
//! `rc(8)` runs. The loader does clear the screen once while it starts
//! (its console init erases the terminal area), so there is a short black
//! gap between this program and the kernel splash; the stock loader offers
//! no way around that.
//!
//! # When a quiet boot never finishes
//!
//! `RB_MUTE` also mutes the kernel console *input* (`cn_mute` in
//! `kern_cons.c`): a root mount failure leaves an invisible `mountroot>`
//! prompt that ignores the keyboard. So before chain-loading a muted
//! entry this program sets the non-volatile UEFI variable
//! [`PENDING_NAME`] (vendor [`PENDING_VENDOR`]); `rc.d/jos-bootok` deletes
//! it once the file systems are mounted. If it is still there on the next
//! start, the previous quiet boot died before `rc(8)`, and the default
//! becomes [`VERBOSE_ENTRY`] with a note on the card. Only userland ever
//! clears it, so a failing verbose boot stays verbose until one succeeds.
//!
//! # On an Intel Mac
//!
//! Apple's Startup Manager starts this program as
//! `System/Library/CoreServices/boot.efi` (see `docs/mac.md`). There it
//! honours what macOS users already know: Command-V or Command-S held at
//! the chime boot verbose or single user at once ([`hotkey_entry`], read
//! through Apple's key map protocol because `SimpleTextInput` only sees
//! key presses, not held keys), and `sudo nvram boot-args=-v` changes the
//! default ([`boot_args_entry`]). The keys that chose the volume in the
//! picker are flushed so they do not open the menu.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

use jos_gfx::scene::Menu;
use jos_gfx::{Scene, Stage};
use uguid::{guid, Guid};

/// Where the installer and the ISO put FreeBSD's loader (see
/// `juanitos_core::dom0::ESP_LOADER`).
pub const LOADER_PATH: &str = "\\EFI\\FREEBSD\\LOADER.EFI";

/// Where the release puts the `jos-hv` hypervisor kernel.
pub const HYPERVISOR_PATH: &str = "\\EFI\\JUANITOS\\JOS-HV.EFI";

/// How long the card is shown before the default entry boots.
pub const COUNTDOWN_MS: u64 = 3000;

/// Vendor GUID of the JuanitOS UEFI variables.
pub const PENDING_VENDOR: Guid = guid!("62c99c6c-b34c-4e15-9e6c-fe06ff08543b");

/// "A muted boot was started and has not reached `rc(8)` yet."
pub const PENDING_NAME: &str = "JuanitOSBootPending";

/// The same variable as `efivar(8)` names it (`GUID-Name`), used by
/// `freebsd/rc.d/jos-bootok`.
pub const PENDING_EFIVAR: &str = "62c99c6c-b34c-4e15-9e6c-fe06ff08543b-JuanitOSBootPending";

/// Shown under the icons when the previous boot did not finish.
pub const PENDING_NOTE: &str = "The last boot did not finish - booting verbose";

/// The entry booted by default after a quiet boot that never finished.
pub const VERBOSE_ENTRY: usize = 1;

/// The single-user entry.
pub const SINGLE_ENTRY: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Chain-load `loader.efi` with the entry's arguments.
    Chain,
    /// Chain-load the `jos-hv` hypervisor kernel, which takes the machine.
    Hypervisor,
    /// Cold reset.
    Reboot,
}

impl Action {
    /// The image an entry with this action chain-loads.
    pub fn image_path(self) -> Option<&'static str> {
        match self {
            Action::Chain => Some(LOADER_PATH),
            Action::Hypervisor => Some(HYPERVISOR_PATH),
            Action::Reboot => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub title: &'static str,
    pub args: &'static str,
    pub action: Action,
}

pub const ENTRIES: [Entry; 6] = [
    Entry {
        title: "Boot JuanitOS",
        args: "-m autoboot_delay=-1 beastie_disable=YES",
        action: Action::Chain,
    },
    Entry {
        title: "Boot verbose",
        args: "-v autoboot_delay=-1 beastie_disable=YES",
        action: Action::Chain,
    },
    Entry {
        title: "Single user",
        args: "-s autoboot_delay=-1 beastie_disable=YES",
        action: Action::Chain,
    },
    Entry {
        title: "FreeBSD loader menu",
        args: "",
        action: Action::Chain,
    },
    Entry {
        title: "Hypervisor kernel (preview)",
        args: "",
        action: Action::Hypervisor,
    },
    Entry {
        title: "Reboot",
        args: "",
        action: Action::Reboot,
    },
];

pub const DEFAULT_ENTRY: usize = 0;

/// The entry Enter, Esc and the timeout boot: verbose if the previous
/// quiet boot is still marked pending, the quiet one otherwise.
pub fn default_entry(pending: bool) -> usize {
    if pending {
        VERBOSE_ENTRY
    } else {
        DEFAULT_ENTRY
    }
}

/// Does booting `entry` mute the console (and so need the pending mark)?
pub fn marks_pending(entry: &Entry) -> bool {
    entry.action == Action::Chain && entry.args.split(' ').any(|w| w == "-m")
}

/// Arguments for a machine without a graphics output (serial-only servers,
/// `qemu -vga none`): there is nothing to draw the card on and no splash
/// to show, so `loader.efi` is chain-loaded straight away and keeps its
/// console — the firmware's text console, which is the serial port there.
pub const HEADLESS_ARGS: &str = "autoboot_delay=-1 beastie_disable=YES";

/// `EFI_CONSOLE_CONTROL_PROTOCOL`, from the EFI 1.x / EDK I era. Intel
/// Macs' firmware still implements it and starts applications in its
/// *graphics* mode, where everything written to `ConOut` is swallowed:
/// a text console stays invisible until someone selects text mode. rEFInd,
/// GRUB and OpenCore all switch it; FreeBSD's `loader.efi` does not, so
/// `jos-boot` sets the mode its child needs before chain-loading. Other
/// firmware does not install the protocol and the calls are skipped.
pub const CONSOLE_CONTROL_GUID: Guid = guid!("f42f7782-012e-4c12-9956-49f94304f721");

/// `EFI_CONSOLE_CONTROL_SCREEN_MODE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleMode {
    Text,
    Graphics,
}

impl ConsoleMode {
    /// The protocol's value for this mode.
    pub fn raw(self) -> u32 {
        match self {
            ConsoleMode::Text => 0,
            ConsoleMode::Graphics => 1,
        }
    }
}

/// The console mode `loader.efi` should start in with `args`. Even the
/// quiet boot uses text so GELI can ask for its boot passphrase; the kernel
/// then stays muted and switches to its splash.
pub fn console_mode_for(args: &str) -> ConsoleMode {
    if args.split(' ').any(|w| w == "console=nullconsole") {
        ConsoleMode::Graphics
    } else {
        ConsoleMode::Text
    }
}

/// Keys the pre-loader reacts to, already decoded from UEFI input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    Enter,
    Escape,
    Other,
}

/// What the countdown screen does with a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Countdown {
    /// Boot the default entry now.
    BootDefault,
    /// Open the menu.
    OpenMenu,
}

pub fn on_countdown_key(key: Key) -> Countdown {
    match key {
        Key::Enter => Countdown::BootDefault,
        _ => Countdown::OpenMenu,
    }
}

/// The menu: a selected index over [`ENTRIES`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuState {
    pub selected: usize,
    /// What Esc chooses (see [`default_entry`]).
    pub default: usize,
}

/// What the menu asks the caller to do after a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuOutcome {
    Redraw,
    Nothing,
    Choose(usize),
}

impl Default for MenuState {
    fn default() -> Self {
        Self::new()
    }
}

impl MenuState {
    pub fn new() -> Self {
        Self::with_default(DEFAULT_ENTRY)
    }

    /// A menu that starts on, and falls back to, `default`.
    pub fn with_default(default: usize) -> Self {
        let default = if default < ENTRIES.len() {
            default
        } else {
            DEFAULT_ENTRY
        };
        MenuState {
            selected: default,
            default,
        }
    }

    pub fn on_key(&mut self, key: Key) -> MenuOutcome {
        match key {
            Key::Up => {
                self.selected = self.selected.checked_sub(1).unwrap_or(ENTRIES.len() - 1);
                MenuOutcome::Redraw
            }
            Key::Down => {
                self.selected = (self.selected + 1) % ENTRIES.len();
                MenuOutcome::Redraw
            }
            Key::Enter => MenuOutcome::Choose(self.selected),
            Key::Escape => MenuOutcome::Choose(self.default),
            Key::Other => MenuOutcome::Nothing,
        }
    }

    pub fn entry(&self) -> Entry {
        ENTRIES
            .get(self.selected)
            .copied()
            .unwrap_or(ENTRIES[DEFAULT_ENTRY])
    }

    /// The card to draw for this menu state.
    pub fn scene(&self) -> Scene {
        let mut scene = Scene::new();
        scene.reach(Stage::Boot);
        scene.menu = Some(Menu {
            items: ENTRIES.iter().map(|e| String::from(e.title)).collect(),
            selected: self.selected,
            hint: String::from("Up/Down select   Enter boot   Esc default"),
        });
        scene
    }
}

/// The card shown during the countdown: the first stage is lit, nothing
/// else; the kernel splash that follows lights the second one. `note`
/// says why the default is not the quiet boot (see [`start`]).
pub fn countdown_scene(note: Option<&str>) -> Scene {
    let mut scene = Scene::new();
    scene.reach(Stage::Boot);
    scene.status = note.map(String::from);
    scene
}

// ---------------------------------------------------------------------
// Intel Macs (see docs/mac.md)

/// Is this Apple's firmware (`EFI_SYSTEM_TABLE.FirmwareVendor`)?
pub fn is_apple_firmware(vendor: &str) -> bool {
    vendor.starts_with("Apple")
}

/// Vendor GUID of Apple's NVRAM variables (`7C436110-...`, what macOS's
/// `nvram(8)` reads and writes without a prefix).
pub const APPLE_VENDOR: Guid = guid!("7c436110-ab2a-4bbb-a880-fe41995c9f82");

/// Apple's kernel arguments variable: `sudo nvram boot-args=-v` in macOS.
pub const BOOT_ARGS_NAME: &str = "boot-args";

/// The entry Darwin's `boot-args` ask for: `-s` single user, `-v`
/// verbose. The value is ASCII, sometimes NUL-terminated.
pub fn boot_args_entry(value: &[u8]) -> Option<usize> {
    let text = value.split(|&b| b == 0).next().unwrap_or_default();
    let mut entry = None;
    for word in text.split(u8::is_ascii_whitespace) {
        match word {
            b"-s" => return Some(SINGLE_ENTRY),
            b"-v" => entry = Some(VERBOSE_ENTRY),
            _ => {}
        }
    }
    entry
}

/// `APPLE_KEY_MAP_AGGREGATOR_PROTOCOL`: the keys held down right now, as
/// Apple's firmware and `boot.efi` read them (OpenCorePkg
/// `Include/Apple/Protocol/AppleKeyMapAggregator.h`).
pub const KEY_MAP_AGGREGATOR_GUID: Guid = guid!("5b213447-6e73-4901-a4f1-b864f3b7a172");

/// Left and right Command in an `APPLE_MODIFIER_MAP`.
pub const APPLE_COMMAND: u16 = 0x08 | 0x80;

/// `APPLE_KEY_CODE`s: the USB HID keyboard page (7) above the usage.
pub const APPLE_KEY_S: u16 = 0x7016;
pub const APPLE_KEY_V: u16 = 0x7019;

/// The entry Command-S (single user) or Command-V (verbose), held as the
/// Mac starts, ask for, as they do for macOS.
pub fn hotkey_entry(modifiers: u16, keys: &[u16]) -> Option<usize> {
    if modifiers & APPLE_COMMAND == 0 {
        None
    } else if keys.contains(&APPLE_KEY_S) {
        Some(SINGLE_ENTRY)
    } else if keys.contains(&APPLE_KEY_V) {
        Some(VERBOSE_ENTRY)
    } else {
        None
    }
}

/// How the pre-loader starts: the entry the countdown boots, whether
/// there is a countdown at all, and what the card says about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Start {
    pub entry: usize,
    pub countdown: bool,
    pub note: Option<&'static str>,
}

/// Decide [`Start`] from a held Mac hotkey ([`hotkey_entry`]), Apple's
/// `boot-args` ([`boot_args_entry`]) and the pending mark, in that order.
/// A held hotkey boots at once: the keys would open the menu otherwise.
pub fn start(pending: bool, hotkey: Option<usize>, boot_args: Option<usize>) -> Start {
    let note = |entry: usize, verbose: &'static str, single: &'static str| {
        Some(if entry == SINGLE_ENTRY {
            single
        } else {
            verbose
        })
    };
    match (hotkey, boot_args) {
        (Some(entry), _) => Start {
            entry,
            countdown: false,
            note: note(
                entry,
                "Command-V held - booting verbose",
                "Command-S held - booting single user",
            ),
        },
        (None, Some(entry)) => Start {
            entry,
            countdown: true,
            note: note(
                entry,
                "boot-args -v - booting verbose",
                "boot-args -s - booting single user",
            ),
        },
        (None, None) => Start {
            entry: default_entry(pending),
            countdown: true,
            note: pending.then_some(PENDING_NOTE),
        },
    }
}

/// Does `(w, h)` look like a monitor (4:3 … 21:9, landscape) rather than
/// a synthetic firmware mode such as 2048x2048 or 320x200?
pub fn is_display_like((w, h): (usize, usize)) -> bool {
    if w < 800 || h < 600 || w < h {
        return false;
    }
    // 1.2 <= w/h <= 2.5 without floats.
    w * 10 >= h * 12 && w * 10 <= h * 25
}

/// The largest framebuffer the kernel is known to map at boot: 4K UHD.
/// FreeBSD 15.1 panics in `pmap_mapdev` on the 127 MB efifb of a
/// 7680x4320 mode (VirtualBox's VMSVGA with 128 MB of VRAM offers one).
pub const MAX_MODE_AREA: usize = 3840 * 2160;

/// Rank for choosing among display-like modes: the largest area up to
/// [`MAX_MODE_AREA`] wins. Bigger modes rank below every mode that fits,
/// the smallest of them first, so one is chosen only when nothing else
/// exists.
pub fn mode_score((w, h): (usize, usize)) -> (bool, usize) {
    let area = w * h;
    if area <= MAX_MODE_AREA {
        (true, area)
    } else {
        (false, usize::MAX - area)
    }
}

/// Encode loader arguments as the NUL-terminated UCS-2 string
/// `LoadOptions` expects. Non-BMP characters cannot occur in our
/// constants; they are replaced if they ever do.
pub fn load_options(args: &str) -> Vec<u16> {
    let mut out: Vec<u16> = args
        .chars()
        .map(|c| u16::try_from(u32::from(c)).unwrap_or(u16::from(b'?')))
        .collect();
    out.push(0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_entry_keeps_the_loader_prompt_visible_and_boots_quietly() {
        let e = ENTRIES[DEFAULT_ENTRY];
        assert_eq!(e.action, Action::Chain);
        for needle in ["-m", "autoboot_delay=-1", "beastie_disable=YES"] {
            assert!(e.args.split(' ').any(|w| w == needle), "missing {needle}");
        }
        // The loader splits on spaces and does not understand quotes.
        assert!(!e.args.contains('"'));
    }

    #[test]
    fn console_mode_follows_what_the_loader_prints() {
        assert_eq!(
            alloc::format!("{CONSOLE_CONTROL_GUID}"),
            "f42f7782-012e-4c12-9956-49f94304f721"
        );
        assert_eq!(ConsoleMode::Text.raw(), 0);
        assert_eq!(ConsoleMode::Graphics.raw(), 1);
        assert_eq!(console_mode_for(ENTRIES[0].args), ConsoleMode::Text);
        for e in &ENTRIES[1..4] {
            assert_eq!(console_mode_for(e.args), ConsoleMode::Text, "{}", e.title);
        }
        assert_eq!(console_mode_for(HEADLESS_ARGS), ConsoleMode::Text);
        assert_eq!(console_mode_for(""), ConsoleMode::Text);
        assert_eq!(
            console_mode_for("-m console=nullconsole"),
            ConsoleMode::Graphics
        );
    }

    #[test]
    fn headless_boot_is_immediate_and_not_muted() {
        for needle in ["autoboot_delay=-1", "beastie_disable=YES"] {
            assert!(
                HEADLESS_ARGS.split(' ').any(|w| w == needle),
                "missing {needle}"
            );
        }
        // Output must reach the serial console: no RB_MUTE, no nullconsole.
        assert!(!HEADLESS_ARGS.split(' ').any(|w| w == "-m"));
        assert!(!HEADLESS_ARGS.contains("nullconsole"));
    }

    #[test]
    fn other_entries_keep_the_console() {
        for e in ENTRIES.iter().skip(1) {
            assert!(!e.args.contains("nullconsole"), "{}", e.title);
            assert!(!e.args.contains("-m"), "{}", e.title);
        }
        assert_eq!(ENTRIES[3].args, "");
        assert_eq!(ENTRIES[4].action, Action::Hypervisor);
        assert_eq!(ENTRIES[5].action, Action::Reboot);
        // Everything that boots directly skips the countdown and the menu.
        for e in ENTRIES.iter().take(3) {
            assert!(e.args.contains("autoboot_delay=-1"), "{}", e.title);
            assert!(e.args.contains("beastie_disable=YES"), "{}", e.title);
        }
    }

    #[test]
    fn entries_chain_load_their_image() {
        assert_eq!(Action::Chain.image_path(), Some(LOADER_PATH));
        assert_eq!(Action::Hypervisor.image_path(), Some(HYPERVISOR_PATH));
        assert_eq!(Action::Reboot.image_path(), None);
        // FAT paths: absolute, backslashes, upper case like the release.
        for p in [LOADER_PATH, HYPERVISOR_PATH] {
            assert!(p.starts_with('\\') && !p.contains('/'), "{p}");
            assert_eq!(p, p.to_uppercase());
        }
    }

    #[test]
    fn menu_wraps_and_chooses() {
        let mut m = MenuState::new();
        assert_eq!(m.on_key(Key::Up), MenuOutcome::Redraw);
        assert_eq!(m.selected, ENTRIES.len() - 1);
        assert_eq!(m.on_key(Key::Down), MenuOutcome::Redraw);
        assert_eq!(m.selected, 0);
        m.on_key(Key::Down);
        m.on_key(Key::Down);
        assert_eq!(m.on_key(Key::Enter), MenuOutcome::Choose(2));
        assert_eq!(m.entry().title, "Single user");
        assert_eq!(m.on_key(Key::Escape), MenuOutcome::Choose(DEFAULT_ENTRY));
        assert_eq!(m.on_key(Key::Other), MenuOutcome::Nothing);
    }

    #[test]
    fn pending_boot_defaults_to_verbose() {
        assert_eq!(default_entry(false), DEFAULT_ENTRY);
        assert_eq!(default_entry(true), VERBOSE_ENTRY);
        let verbose = ENTRIES[VERBOSE_ENTRY];
        assert!(verbose.args.split(' ').any(|w| w == "-v"));
        assert!(!marks_pending(&verbose));

        let mut m = MenuState::with_default(default_entry(true));
        assert_eq!(m.selected, VERBOSE_ENTRY);
        m.on_key(Key::Down);
        assert_eq!(m.on_key(Key::Escape), MenuOutcome::Choose(VERBOSE_ENTRY));
        assert_eq!(MenuState::with_default(99), MenuState::new());
        assert_eq!(MenuState::default(), MenuState::new());
    }

    #[test]
    fn only_muted_boots_are_marked() {
        assert!(marks_pending(&ENTRIES[DEFAULT_ENTRY]));
        for e in ENTRIES.iter().skip(1) {
            assert!(!marks_pending(e), "{}", e.title);
        }
        // "-m" must be a word, not a substring of another argument.
        let e = Entry {
            title: "x",
            args: "-v mode=-mx",
            action: Action::Chain,
        };
        assert!(!marks_pending(&e));
        let r = Entry {
            title: "x",
            args: "-m",
            action: Action::Reboot,
        };
        assert!(!marks_pending(&r));
    }

    #[test]
    fn pending_variable_names_agree() {
        let guid = alloc::format!("{PENDING_VENDOR}");
        assert_eq!(PENDING_EFIVAR, alloc::format!("{guid}-{PENDING_NAME}"));
        assert!(PENDING_NAME.is_ascii());
        // The rc.d script that clears the mark must use the same name.
        let rc = include_str!("../../../freebsd/rc.d/jos-bootok");
        assert!(rc.contains(PENDING_EFIVAR));
        assert!(rc.contains("REQUIRE: FILESYSTEMS"));
    }

    #[test]
    fn countdown_keys() {
        assert_eq!(on_countdown_key(Key::Enter), Countdown::BootDefault);
        assert_eq!(on_countdown_key(Key::Escape), Countdown::OpenMenu);
        assert_eq!(on_countdown_key(Key::Other), Countdown::OpenMenu);
    }

    #[test]
    fn scenes() {
        let c = countdown_scene(None);
        assert!(c.is_lit(Stage::Boot));
        assert!(!c.is_lit(Stage::Kernel));
        assert!(c.menu.is_none());
        assert!(c.status.is_none());
        let p = countdown_scene(Some(PENDING_NOTE));
        assert_eq!(p.status.as_deref(), Some(PENDING_NOTE));
        assert!(p.is_lit(Stage::Boot) && !p.is_lit(Stage::Kernel));
        const { assert!(COUNTDOWN_MS >= 3000) };
        let m = MenuState::new().scene();
        let menu = m.menu.unwrap();
        assert_eq!(menu.items.len(), ENTRIES.len());
        assert_eq!(menu.selected, DEFAULT_ENTRY);
    }

    #[test]
    fn apple_firmware_is_recognised() {
        assert!(is_apple_firmware("Apple"));
        assert!(!is_apple_firmware("EDK II"));
        assert!(!is_apple_firmware("American Megatrends"));
    }

    #[test]
    fn darwin_boot_args_pick_an_entry() {
        assert_eq!(
            alloc::format!("{APPLE_VENDOR}"),
            "7c436110-ab2a-4bbb-a880-fe41995c9f82"
        );
        assert_eq!(BOOT_ARGS_NAME, "boot-args");
        assert_eq!(boot_args_entry(b"-v"), Some(VERBOSE_ENTRY));
        assert_eq!(
            boot_args_entry(b"debug=0x144 -v\0junk -s"),
            Some(VERBOSE_ENTRY)
        );
        assert_eq!(boot_args_entry(b"-v  -s"), Some(SINGLE_ENTRY));
        assert_eq!(boot_args_entry(b"-s\t-v"), Some(SINGLE_ENTRY));
        assert_eq!(boot_args_entry(b"-vx keepsyms=1"), None);
        assert_eq!(boot_args_entry(b""), None);
        assert_eq!(ENTRIES[SINGLE_ENTRY].title, "Single user");
        assert!(ENTRIES[SINGLE_ENTRY].args.split(' ').any(|w| w == "-s"));
    }

    #[test]
    fn command_v_and_command_s_work_as_on_macos() {
        assert_eq!(
            alloc::format!("{KEY_MAP_AGGREGATOR_GUID}"),
            "5b213447-6e73-4901-a4f1-b864f3b7a172"
        );
        let (left, right) = (0x08, 0x80);
        assert_eq!(hotkey_entry(left, &[APPLE_KEY_V]), Some(VERBOSE_ENTRY));
        assert_eq!(
            hotkey_entry(right, &[0x7004, APPLE_KEY_S]),
            Some(SINGLE_ENTRY)
        );
        assert_eq!(
            hotkey_entry(left | 0x01, &[APPLE_KEY_V, APPLE_KEY_S]),
            Some(SINGLE_ENTRY)
        );
        // Without Command, or without the letter.
        assert_eq!(hotkey_entry(0x01 | 0x04, &[APPLE_KEY_V]), None);
        assert_eq!(hotkey_entry(left, &[0x7004]), None);
        assert_eq!(hotkey_entry(left, &[]), None);
    }

    #[test]
    fn a_held_hotkey_boots_at_once_and_boot_args_change_the_default() {
        assert_eq!(
            start(false, None, None),
            Start {
                entry: DEFAULT_ENTRY,
                countdown: true,
                note: None
            }
        );
        assert_eq!(
            start(true, None, None),
            Start {
                entry: VERBOSE_ENTRY,
                countdown: true,
                note: Some(PENDING_NOTE)
            }
        );
        let s = start(true, None, Some(SINGLE_ENTRY));
        assert_eq!((s.entry, s.countdown), (SINGLE_ENTRY, true));
        assert_eq!(s.note, Some("boot-args -s - booting single user"));
        let v = start(false, None, Some(VERBOSE_ENTRY));
        assert_eq!(v.note, Some("boot-args -v - booting verbose"));
        let held = start(true, Some(VERBOSE_ENTRY), Some(SINGLE_ENTRY));
        assert_eq!((held.entry, held.countdown), (VERBOSE_ENTRY, false));
        assert_eq!(held.note, Some("Command-V held - booting verbose"));
        let held = start(false, Some(SINGLE_ENTRY), None);
        assert_eq!(held.note, Some("Command-S held - booting single user"));
        // Every note fits on the card's status line.
        for note in [s.note, v.note, held.note, Some(PENDING_NOTE)] {
            assert!(note.unwrap().len() <= PENDING_NOTE.len());
        }
    }

    #[test]
    fn mode_selection_prefers_real_displays() {
        assert!(is_display_like((1920, 1080)));
        assert!(is_display_like((1024, 768)));
        assert!(is_display_like((2560, 1080)));
        assert!(!is_display_like((2048, 2048)));
        assert!(!is_display_like((640, 480)));
        assert!(!is_display_like((1080, 1920)));
        // MacBook Air panels: Core 2 (1280x800), 11" and 13" (2010+), and
        // the Retina sizes Apple's GOP offers alongside the scaled ones.
        for panel in [(1280, 800), (1366, 768), (1440, 900), (2560, 1600)] {
            assert!(is_display_like(panel));
        }
        assert!(mode_score((1440, 900)) > mode_score((1280, 800)));
        assert!(mode_score((2880, 1800)) > mode_score((1440, 900)));
        assert!(mode_score((1920, 1080)) > mode_score((1280, 800)));
        assert!(mode_score((3840, 2160)) > mode_score((2560, 1600)));
        // Above 4K: below every mode that fits, the smallest of them first.
        assert!(mode_score((1280, 800)) > mode_score((5120, 2880)));
        assert!(mode_score((5120, 2880)) > mode_score((7680, 4320)));
    }

    #[test]
    fn load_options_are_ucs2_with_nul() {
        assert_eq!(
            load_options("-m a=1"),
            alloc::vec![0x2d, 0x6d, 0x20, 0x61, 0x3d, 0x31, 0]
        );
        assert_eq!(load_options(""), alloc::vec![0]);
    }
}
