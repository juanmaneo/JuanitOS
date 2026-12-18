// SPDX-License-Identifier: BSD-3-Clause
//! The installation itself: GPT + ESP + ZFS pool, extract the dom0 tarball
//! the live medium booted from, configure, done.
//!
//! The layout follows what FreeBSD's `bsdinstall zfsboot` produces so that
//! the result is a boring, well-understood FreeBSD-on-ZFS system. Next
//! to other systems ([`InstallPlan::alongside`]) only the free space of
//! the disk is partitioned, swap and pool get the same labels, and the
//! boot loader goes to a directory of its own on the EFI system
//! partition already there. Manual partitioning ([`InstallPlan::manual`])
//! is the general case of that: partitions deleted, a table or an ESP
//! created when the disk has none, swap and pool where the user put them.
//!
//! Encryption ([`InstallPlan::encrypt`], on by default) puts GELI under
//! the pool, which the boot loader unlocks with a passphrase, and ZFS's
//! native encryption on the datasets that hold data, under a key derived
//! from that passphrase (see [`crate::crypt`]).

use std::path::{Path, PathBuf};

use crate::crypt::{self, GeliMeta};
use crate::disks::{partition_index, FreeSpace, ESP_LABEL, MIN_POOL_GIB, SWAP_LABEL, ZFS_LABEL};
use juanitos_core::dom0::{self, Dom0Options, Flavor, ZFS_KEY_FILE};
use juanitos_core::fsops::FsOps;
use juanitos_core::keyboard;
use juanitos_core::pci::{self, PciAddr};
use juanitos_core::release::DistManifest;
use juanitos_core::sys::Runner;
use juanitos_core::zfs::Storage;
use juanitos_core::{Error, GlobalConfig, Result};

/// Everything the installer needs to know; filled in by the prompts or by
/// command-line flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallPlan {
    /// Target disk without `/dev/`.
    pub disk: String,
    /// Install into this free space of the disk, next to the systems
    /// already there; `None` erases the whole disk.
    pub alongside: Option<FreeSpace>,
    /// Partition the disk as the user laid it out; takes precedence over
    /// `alongside`.
    pub manual: Option<Layout>,
    pub pool: String,
    pub hostname: String,
    /// The console keymap (`keyboard::Keymap::name`) of the installed
    /// system; `None` keeps the kernel's `us`.
    pub keymap: Option<String>,
    pub swap_gb: u64,
    pub esp_mb: u64,
    pub gui: bool,
    pub serial_console: bool,
    /// KMS driver for the dom0's GPU (`dom0::gpu_kernel_module`), detected
    /// on the live medium.
    pub gpu_module: Option<String>,
    /// PCI devices reserved for qubes (`pptdevs`), sorted.
    pub pptdevs: Vec<PciAddr>,
    pub root_password: Option<String>,
    /// `(name, password)` of the first unprivileged (wheel) user.
    pub user: Option<(String, String)>,
    /// Encrypt the pool and the swap: GELI for the boot, ZFS native
    /// encryption for the data.
    pub encrypt: bool,
    /// The passphrase of the encryption, asked at every boot; required
    /// with `encrypt` ([`crypt::check_passphrase`] has the rules).
    pub passphrase: Option<String>,
    /// Directory holding `juanitos-dom0.txz` and `MANIFEST`.
    pub dist_dir: String,
    /// Where the new pool is mounted while installing.
    pub target: String,
}

impl Default for InstallPlan {
    fn default() -> Self {
        InstallPlan {
            disk: String::new(),
            alongside: None,
            manual: None,
            pool: "zroot".into(),
            hostname: "juanitos".into(),
            keymap: None,
            swap_gb: 4,
            esp_mb: 260,
            gui: true,
            serial_console: true,
            gpu_module: None,
            pptdevs: Vec::new(),
            root_password: None,
            user: None,
            encrypt: true,
            passphrase: None,
            dist_dir: dom0::DIST_DIR.to_string(),
            target: "/mnt".to_string(),
        }
    }
}

/// A stretch of a disk, in MiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub start_mib: u64,
    pub size_mib: u64,
}

impl Area {
    pub fn size_gib(&self) -> f64 {
        self.size_mib as f64 / 1024.0
    }
}

/// The EFI system partition of a [`Layout`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Esp {
    /// One already on the disk (its provider, `nda0p1`), shared with the
    /// systems there.
    Shared(String),
    /// A new one, at this GPT index (given to `gpart add -i`, so the boot
    /// entry can name it).
    New { area: Area, index: u32 },
}

/// Partition changes on a disk whose other partitions stay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// The disk has no partition table: create a GPT one first.
    pub create_table: bool,
    /// Partitions deleted first (providers, `nda0p2`).
    pub delete: Vec<String>,
    pub esp: Esp,
    pub swap: Option<Area>,
    pub pool: Area,
}

impl Layout {
    /// The install into `space`: swap at its start, the pool in the rest.
    pub fn alongside(space: &FreeSpace, swap_gb: u64) -> Layout {
        let swap_mib = swap_gb * 1024;
        Layout {
            create_table: false,
            delete: Vec::new(),
            esp: Esp::Shared(space.esp.clone()),
            swap: (swap_gb > 0).then_some(Area {
                start_mib: space.start_mib,
                size_mib: swap_mib,
            }),
            pool: Area {
                start_mib: space.start_mib + swap_mib,
                size_mib: space.size_mib.saturating_sub(swap_mib),
            },
        }
    }
}

impl InstallPlan {
    /// The partition changes, unless the whole disk is erased.
    pub fn layout(&self) -> Option<Layout> {
        self.manual.clone().or_else(|| {
            self.alongside
                .as_ref()
                .map(|space| Layout::alongside(space, self.swap_gb))
        })
    }

    pub fn validate(&self) -> Result<()> {
        if self.disk.is_empty() || self.disk.contains('/') {
            return Err(Error::Other(format!(
                "invalid disk name {:?} (expected e.g. ada0)",
                self.disk
            )));
        }
        juanitos_core::config::validate_name(&self.pool)
            .map_err(|_| Error::Other(format!("invalid pool name {:?}", self.pool)))?;
        if self.hostname.is_empty() {
            return Err(Error::Other("hostname must not be empty".into()));
        }
        if let Some((name, _)) = &self.user {
            if name.is_empty() || name == "root" {
                return Err(Error::Other(format!("invalid user name {name:?}")));
            }
        }
        if self.encrypt {
            let passphrase = self.passphrase.as_deref().ok_or_else(|| {
                Error::Other("disk encryption needs a passphrase (or turn it off)".into())
            })?;
            crypt::check_passphrase(passphrase)?;
        }
        if let Some(space) = &self.alongside {
            if (self.swap_gb + MIN_POOL_GIB) * 1024 > space.size_mib {
                return Err(Error::Other(format!(
                    "{:.1} GiB of free space is too little for {} GiB of swap and a \
                     {MIN_POOL_GIB} GiB pool",
                    space.size_gib(),
                    self.swap_gb
                )));
            }
        }
        if let Some(l) = &self.manual {
            if l.pool.size_mib < MIN_POOL_GIB * 1024 {
                return Err(Error::Other(format!(
                    "the ZFS pool partition needs {MIN_POOL_GIB} GiB at least"
                )));
            }
            if let Some(bad) = l
                .delete
                .iter()
                .find(|n| partition_index(&self.disk, n).is_none())
            {
                return Err(Error::Other(format!(
                    "{bad} is not a partition of {}",
                    self.disk
                )));
            }
        }
        Ok(())
    }

    pub fn dev(&self) -> String {
        format!("/dev/{}", self.disk)
    }

    /// The EFI system partition the installed system boots from and
    /// mounts on `/boot/efi`: the one it shares with the other systems,
    /// or its own.
    pub fn esp_device(&self) -> String {
        match self.layout().map(|l| l.esp) {
            Some(Esp::Shared(part)) => format!("/dev/{part}"),
            _ => format!("/dev/gpt/{ESP_LABEL}"),
        }
    }

    /// Does the installed system swap?
    pub fn has_swap(&self) -> bool {
        self.layout().map_or(self.swap_gb > 0, |l| l.swap.is_some())
    }

    /// The provider the pool is made on: the partition, or the GELI volume
    /// on it.
    pub fn pool_device(&self) -> String {
        self.encrypted_device(ZFS_LABEL)
    }

    /// The swap provider of `/etc/fstab`; with the `.eli` suffix, swapon(8)
    /// encrypts it with a key made up at every boot.
    pub fn swap_device(&self) -> String {
        self.encrypted_device(SWAP_LABEL)
    }

    fn encrypted_device(&self, label: &str) -> String {
        let eli = if self.encrypt { ".eli" } else { "" };
        format!("/dev/gpt/{label}{eli}")
    }

    /// What happens to the disk, for the summaries: the warning before
    /// an erase or a deletion, the free space used next to other systems.
    pub fn disk_note(&self) -> String {
        match (&self.manual, &self.alongside) {
            (Some(l), _) if !l.delete.is_empty() => {
                format!("{} WILL BE DELETED", l.delete.join(", "))
            }
            (Some(_), _) => "partitions are added, nothing is erased".into(),
            (None, Some(space)) => format!(
                "next to the systems there: {:.1} GiB free, nothing is erased",
                space.size_gib()
            ),
            (None, None) => "ALL DATA WILL BE ERASED".into(),
        }
    }

    pub fn global_config(&self) -> GlobalConfig {
        GlobalConfig {
            pool: self.pool.clone(),
            ..GlobalConfig::default()
        }
    }

    pub fn dom0_options(&self) -> Dom0Options {
        Dom0Options {
            hostname: self.hostname.clone(),
            gui: self.gui,
            serial_console: self.serial_console,
            gpu_module: self.gpu_module.clone(),
            pptdevs: self.pptdevs.clone(),
            keymap: self.keymap.clone(),
            encrypted: self.encrypt,
        }
    }

    /// What the encryption is, for the summaries.
    pub fn encryption_note(&self) -> &'static str {
        if self.encrypt {
            "AES-256 (GELI and ZFS), passphrase at every boot"
        } else {
            "none"
        }
    }

    /// The reserved devices as shown to the user: `1/0/0 1/0/1` or `none`.
    pub fn passthrough_text(&self) -> String {
        if self.pptdevs.is_empty() {
            "none".into()
        } else {
            pci::addr_list(&self.pptdevs)
        }
    }

    /// Human-readable summary shown before the point of no return.
    pub fn summary(&self) -> String {
        let user = self
            .user
            .as_ref()
            .map(|(n, _)| n.as_str())
            .unwrap_or("(none)");
        format!(
            "  disk      {dev}  ({note})\n  \
             pool      {pool}\n  \
             hostname  {host}\n  \
             keyboard  {keymap}\n  \
             swap      {swap} GiB\n  \
             encrypt   {crypt}\n  \
             desktop   {gui}\n  \
             passthru  {ppt}\n  \
             user      {user}\n  \
             dist      {dist}\n",
            dev = self.dev(),
            note = self.disk_note(),
            pool = self.pool,
            host = self.hostname,
            keymap = self.keymap.as_deref().unwrap_or(keyboard::DEFAULT_KEYMAP),
            swap = self.swap_gb,
            crypt = self.encryption_note(),
            gui = if self.gui { "COSMIC" } else { "console only" },
            ppt = self.passthrough_text(),
            dist = self.dist_dir,
        )
    }
}

/// Groups of the first user: `wheel` for su(1) and doas, `video` for the
/// compositor's KMS and render nodes, `operator` so that shutdown(8)
/// works from the desktop (the COSMIC power menu runs it on FreeBSD,
/// which has no logind).
pub const USER_GROUPS: &str = "wheel,video,operator";

/// Datasets created under the pool, after FreeBSD's `zfsboot` layout.
/// `(name, properties)`; `ROOT/default` is handled separately.
pub const DATASETS: &[(&str, &[&str])] = &[
    ("home", &["-o", "mountpoint=/home"]),
    (
        "tmp",
        &["-o", "mountpoint=/tmp", "-o", "exec=on", "-o", "setuid=off"],
    ),
    ("usr", &["-o", "mountpoint=/usr", "-o", "canmount=off"]),
    ("usr/ports", &["-o", "setuid=off"]),
    ("usr/src", &[]),
    ("var", &["-o", "mountpoint=/var", "-o", "canmount=off"]),
    ("var/audit", &["-o", "exec=off", "-o", "setuid=off"]),
    ("var/crash", &["-o", "exec=off", "-o", "setuid=off"]),
    ("var/log", &["-o", "exec=off", "-o", "setuid=off"]),
    ("var/mail", &["-o", "atime=on"]),
    ("var/tmp", &["-o", "setuid=off"]),
];

/// The datasets of [`DATASETS`] that an encrypted install encrypts, each
/// with its own key load (`var`'s children inherit it). `ROOT/default` is
/// not among them: FreeBSD's loader cannot mount a natively encrypted
/// root, so GELI protects it, and the public `usr` trees stay as they are.
/// `<pool>/juanitos` (the qubes) is encrypted too.
pub const ENCRYPTION_ROOTS: &[&str] = &["home", "tmp", "var"];

/// The native ZFS encryption (`zfs create -o` properties): AES-256, the
/// cipher of the GELI volume under it; the key is a file of 64 hex digits.
const ZFS_CIPHER: &str = "encryption=aes-256-gcm";

/// What [`Installer::run_with`] reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    /// Step `index` (0-based) of `total` is starting.
    Step {
        index: usize,
        total: usize,
        title: String,
    },
    Done,
}

/// Installation steps, as shown to the user.
/// The `freebsd-boot` partition holding `gptzfsboot` (bsdinstall's size)
/// and its GPT index, right after the ESP.
const BIOS_BOOT_SIZE: &str = "512k";
const BIOS_BOOT_INDEX: &str = "2";

pub const STEP_TITLES: [&str; 8] = [
    "Verifying the dom0 distribution",
    "Partitioning the disk",
    "Creating the ZFS pool",
    "Extracting the dom0",
    "Writing the configuration",
    "Installing the boot loader",
    "Creating the accounts",
    "Finishing",
];

pub struct Installer<'a> {
    pub runner: &'a dyn Runner,
    pub fs: FsOps,
    pub plan: &'a InstallPlan,
}

impl<'a> Installer<'a> {
    pub fn new(runner: &'a dyn Runner, dry_run: bool, plan: &'a InstallPlan) -> Self {
        Installer {
            runner,
            fs: FsOps::new(dry_run),
            plan,
        }
    }

    /// `rel` inside the target root, as a FreeBSD path string.
    fn target(&self, rel: &str) -> String {
        format!("{}/{}", self.plan.target, rel.trim_start_matches('/'))
    }

    fn target_path(&self, rel: &str) -> PathBuf {
        PathBuf::from(self.target(rel))
    }

    fn step(&self, msg: &str) {
        println!("==> {msg}");
    }

    /// Run the whole installation.
    pub fn run(&self, doctor_report: &str) -> Result<()> {
        self.run_with(doctor_report, &mut |_| {})
    }

    /// Run the whole installation, reporting each step to `progress`
    /// before it starts (the graphical installer draws a progress bar
    /// from these).
    pub fn run_with(&self, doctor_report: &str, progress: &mut dyn FnMut(Progress)) -> Result<()> {
        self.plan.validate()?;
        let steps: [(&str, &dyn Fn() -> Result<()>); 8] = [
            (STEP_TITLES[0], &|| self.verify_dist()),
            (STEP_TITLES[1], &|| self.partition()),
            (STEP_TITLES[2], &|| self.create_pool()),
            (STEP_TITLES[3], &|| self.extract()),
            (STEP_TITLES[4], &|| self.configure(doctor_report)),
            (STEP_TITLES[5], &|| self.install_bootloader()),
            (STEP_TITLES[6], &|| self.accounts()),
            (STEP_TITLES[7], &|| self.finish()),
        ];
        let total = steps.len();
        for (index, (title, step)) in steps.iter().enumerate() {
            progress(Progress::Step {
                index,
                total,
                title: (*title).to_string(),
            });
            step()?;
        }
        progress(Progress::Done);
        Ok(())
    }

    fn tarball(&self) -> String {
        format!("{}/{}", self.plan.dist_dir, dom0::DIST_TARBALL)
    }

    pub fn verify_dist(&self) -> Result<()> {
        self.step("Verifying dom0 distribution");
        let dist_dir = Path::new(&self.plan.dist_dir);
        let manifest = dist_dir.join(dom0::DIST_MANIFEST);
        if !manifest.is_file() {
            if self.fs.dry_run {
                println!("   (no {} here; skipped in dry run)", manifest.display());
                return Ok(());
            }
            return Err(Error::Other(format!(
                "{} not found: is this the JuanitOS live medium?",
                manifest.display()
            )));
        }
        DistManifest::read(&manifest)?.verify(dist_dir, dom0::DIST_TARBALL)?;
        println!("   {} OK", self.tarball());
        Ok(())
    }

    /// `gpart add` on the plan's disk, aligned to `align`, at `start`
    /// (in MiB, where the free space is), of `size` (`4G`, `300m`) and at
    /// GPT `index`, each when given, with `gpart`'s type `kind` and the
    /// GPT label.
    fn gpart_add(
        &self,
        align: &str,
        start_mib: Option<u64>,
        size: Option<&str>,
        index: Option<u32>,
        kind: &str,
        label: &str,
    ) -> Result<()> {
        let start = start_mib.map(|mib| format!("{mib}m"));
        let index = index.map(|i| i.to_string());
        let mut args = vec!["add", "-a", align];
        if let Some(start) = &start {
            args.extend(["-b", start]);
        }
        if let Some(size) = size {
            args.extend(["-s", size]);
        }
        if let Some(index) = &index {
            args.extend(["-i", index]);
        }
        args.extend(["-t", kind, "-l", label, &self.plan.disk]);
        self.runner.run_checked("gpart", &args).map(drop)
    }

    /// `gpart add` of exactly `area`.
    fn gpart_add_area(
        &self,
        area: Area,
        index: Option<u32>,
        kind: &str,
        label: &str,
    ) -> Result<()> {
        let size = format!("{}m", area.size_mib);
        self.gpart_add("1m", Some(area.start_mib), Some(&size), index, kind, label)
    }

    /// Apply a [`Layout`]: only what it names is touched. There is no
    /// BIOS boot partition (the other systems' loaders stay in charge of
    /// legacy boot).
    fn apply_layout(&self, l: &Layout) -> Result<()> {
        let p = self.plan;
        if l.create_table {
            self.runner
                .run_checked("gpart", &["create", "-s", "gpt", &p.disk])?;
        }
        for part in &l.delete {
            let index = partition_index(&p.disk, part)
                .ok_or_else(|| Error::Other(format!("{part} is not a partition of {}", p.disk)))?
                .to_string();
            self.runner
                .run_checked("gpart", &["delete", "-i", &index, &p.disk])?;
        }
        if let Esp::New { area, index } = &l.esp {
            self.gpart_add_area(*area, Some(*index), "efi", ESP_LABEL)?;
        }
        if let Some(swap) = l.swap {
            self.gpart_add_area(swap, None, "freebsd-swap", SWAP_LABEL)?;
        }
        self.gpart_add_area(l.pool, None, "freebsd-zfs", ZFS_LABEL)?;
        if let Esp::New { .. } = &l.esp {
            self.runner
                .run_checked("newfs_msdos", &["-F", "32", "-c", "1", &p.esp_device()])?;
        }
        Ok(())
    }

    pub fn partition(&self) -> Result<()> {
        let p = self.plan;
        let dev = p.dev();
        if let Some(l) = p.layout() {
            match &p.alongside {
                Some(space) if p.manual.is_none() => self.step(&format!(
                    "Partitioning the free space of {dev} ({:.1} GiB)",
                    space.size_gib()
                )),
                _ => self.step(&format!("Changing the partitions of {dev}")),
            }
            return self.apply_layout(&l);
        }
        self.step(&format!("Partitioning {dev} (GPT, UEFI + BIOS)"));
        // Fails when there is no partition table yet; that is fine.
        let _ = self.runner.run("gpart", &["destroy", "-F", &p.disk]);
        self.runner
            .run_checked("gpart", &["create", "-s", "gpt", &p.disk])?;
        let esp = format!("{}M", p.esp_mb);
        self.gpart_add("4k", None, Some(&esp), None, "efi", ESP_LABEL)?;
        // Index 2, after the ESP so the ESP stays p1: legacy BIOS boot
        // (firmware without UEFI, or 32-bit EFI Macs booting via CSM).
        self.gpart_add(
            "4k",
            None,
            Some(BIOS_BOOT_SIZE),
            None,
            "freebsd-boot",
            "gptboot0",
        )?;
        if p.swap_gb > 0 {
            let swap = format!("{}G", p.swap_gb);
            self.gpart_add("1m", None, Some(&swap), None, "freebsd-swap", SWAP_LABEL)?;
        }
        self.gpart_add("1m", None, None, None, "freebsd-zfs", ZFS_LABEL)?;
        self.runner
            .run_checked("newfs_msdos", &["-F", "32", "-c", "1", &p.esp_device()])?;
        Ok(())
    }

    /// GELI on the pool's partition (boot-time passphrase: `-b -g`, so the
    /// loader asks for it and hands the key to the kernel), attached as
    /// `<partition>.eli`. Returns the key of the ZFS encryption, derived
    /// from the same passphrase and the volume's salt ([`crypt`]).
    ///
    /// `-l 256` with AES-XTS is AES-256: XTS takes two keys of that
    /// length, which geli(8) accounts for itself.
    fn encrypt_partition(&self) -> Result<String> {
        let p = self.plan;
        let passphrase = p
            .passphrase
            .as_deref()
            .ok_or_else(|| Error::Other("disk encryption needs a passphrase".into()))?;
        self.step("Encrypting the pool partition (GELI, AES-256-XTS)");
        let partition = format!("/dev/gpt/{ZFS_LABEL}");
        // Hardware AES; the cipher runs in software without it.
        let _ = self.runner.run("kldload", &["-n", "aesni"]);
        // geli(8) reads the passphrase from stdin up to the newline.
        let input = format!("{passphrase}\n");
        self.runner.run_with_input_checked(
            "geli",
            &[
                "init", "-b", "-g", "-e", "AES-XTS", "-l", "256", "-s", "4096", "-B", "none", "-J",
                "-", &partition,
            ],
            &input,
        )?;
        self.runner
            .run_with_input_checked("geli", &["attach", "-j", "-", &partition], &input)?;
        let dump = self.runner.run_checked("geli", &["dump", &partition])?;
        let meta = match crypt::parse_geli_dump(&dump.stdout) {
            Ok(meta) => meta,
            // Nothing was created in a dry run, so there is nothing to dump.
            Err(_) if self.fs.dry_run => GeliMeta::dry_run(),
            Err(e) => return Err(e),
        };
        Ok(crypt::derive_zfs_key(passphrase, &meta))
    }

    pub fn create_pool(&self) -> Result<()> {
        let p = self.plan;
        self.step(&format!("Creating ZFS pool {}", p.pool));
        let zfs_key = p.encrypt.then(|| self.encrypt_partition()).transpose()?;
        let altroot = format!("altroot={}", p.target);
        self.runner.run_checked(
            "zpool",
            &[
                "create",
                "-f",
                "-o",
                &altroot,
                "-o",
                "cachefile=/tmp/zpool.cache",
                "-O",
                "compression=lz4",
                "-O",
                "atime=off",
                "-O",
                "mountpoint=none",
                "-m",
                "none",
                &p.pool,
                &p.pool_device(),
            ],
        )?;
        let root = format!("{}/ROOT", p.pool);
        let be = format!("{root}/default");
        self.runner
            .run_checked("zfs", &["create", "-o", "mountpoint=none", &root])?;
        self.runner.run_checked(
            "zfs",
            &["create", "-o", "mountpoint=/", "-o", "canmount=noauto", &be],
        )?;
        self.runner.run_checked("zfs", &["mount", &be])?;

        // The key goes into the root dataset just mounted, where the
        // installed system reads it at boot: the encrypted datasets are
        // made with the file at its place under the target, and told the
        // path it has once they are booted.
        let key_file = self.target(ZFS_KEY_FILE);
        let location = format!("keylocation=file://{key_file}");
        let encryption = ["-o", ZFS_CIPHER, "-o", "keyformat=hex", "-o", &location];
        if let Some(key) = &zfs_key {
            self.fs.write_secret(Path::new(&key_file), key)?;
        }
        let encrypted = |name: &str| -> &[&str] {
            if zfs_key.is_some() && ENCRYPTION_ROOTS.contains(&name) {
                &encryption
            } else {
                &[]
            }
        };
        for (name, props) in DATASETS {
            let ds = format!("{}/{name}", p.pool);
            let mut args = vec!["create"];
            args.extend_from_slice(encrypted(name));
            args.extend_from_slice(props);
            args.push(&ds);
            self.runner.run_checked("zfs", &args)?;
        }
        // The qubes' root is made before `Storage::init` finds it missing;
        // everything under it inherits the encryption.
        let cfg = p.global_config();
        let juanitos = cfg.root_dataset();
        if zfs_key.is_some() {
            let mut args = vec!["create"];
            args.extend_from_slice(&encryption);
            args.push(&juanitos);
            self.runner.run_checked("zfs", &args)?;
        }
        let bootfs = format!("bootfs={be}");
        self.runner
            .run_checked("zpool", &["set", &bootfs, &p.pool])?;
        self.runner.run_checked(
            "chmod",
            &["1777", &self.target("tmp"), &self.target("var/tmp")],
        )?;

        // JuanitOS datasets (templates/qubes) — same code path as `jos init`.
        Storage::new(self.runner, &cfg).init()?;

        if zfs_key.is_some() {
            // The key's place in the installed system, for `zfskeys`.
            let location = format!("keylocation=file://{ZFS_KEY_FILE}");
            let roots = ENCRYPTION_ROOTS
                .iter()
                .map(|name| format!("{}/{name}", p.pool))
                .chain([juanitos]);
            for ds in roots {
                self.runner.run_checked("zfs", &["set", &location, &ds])?;
            }
        }
        Ok(())
    }

    pub fn extract(&self) -> Result<()> {
        self.step("Extracting dom0 (this is the same tree the live medium runs)");
        let tarball = self.tarball();
        self.runner.run_checked(
            "tar",
            &["-xpf", &tarball, "-C", &self.plan.target, "--unlink"],
        )?;
        // The template images the medium carries go into the new dom0's
        // image cache, where `jos setup` finds them.
        let images = Path::new(&self.plan.dist_dir).join(dom0::DIST_IMAGES);
        if images.is_dir() {
            let cache = format!("{}/images", self.plan.global_config().cache_dir);
            let dst = self.target_path(&cache);
            self.fs.copy_tree(&images, &dst, &[])?;
            println!("   template images copied to {}", dst.display());
        }
        Ok(())
    }

    pub fn configure(&self, doctor_report: &str) -> Result<()> {
        let p = self.plan;
        self.step("Writing configuration");
        let opts = p.dom0_options();
        self.fs.write(
            &self.target_path("etc/rc.conf"),
            &dom0::rc_conf(Flavor::Installed, &opts),
        )?;
        self.fs.write(
            &self.target_path("boot/loader.conf"),
            &dom0::loader_conf(Flavor::Installed, &opts),
        )?;
        self.fs.write(&self.target_path("etc/fstab"), &fstab(p))?;
        self.fs.mkdir_p(&self.target_path("boot/efi"))?;
        self.fs.mkdir_p(&self.target_path("boot/zfs"))?;
        self.runner.run_checked(
            "cp",
            &["/tmp/zpool.cache", &self.target("boot/zfs/zpool.cache")],
        )?;

        toml_pretty(&p.global_config()).and_then(|jos_toml| {
            self.fs.write(
                &self.target_path("usr/local/etc/juanitos/jos.toml"),
                &jos_toml,
            )
        })?;
        self.fs
            .mkdir_p(&self.target_path("usr/local/etc/juanitos/qubes"))?;
        self.fs.write(
            &self.target_path("usr/local/etc/juanitos/install-report.txt"),
            doctor_report,
        )?;
        Ok(())
    }

    pub fn install_bootloader(&self) -> Result<()> {
        let p = self.plan;
        let layout = p.layout();
        let shared = matches!(layout.as_ref().map(|l| &l.esp), Some(Esp::Shared(_)));
        if shared {
            // The BIOS boot code would go into partition index 2, which
            // here belongs to another system.
            self.step("Installing the boot loader (UEFI, on the shared system partition)");
        } else if layout.is_some() {
            // Partition index 2 may be another system's here too.
            self.step("Installing the boot loader (UEFI)");
        } else {
            self.step("Installing boot loaders (UEFI and BIOS)");
            self.runner.run_checked(
                "gpart",
                &[
                    "bootcode",
                    "-b",
                    dom0::PMBR,
                    "-p",
                    dom0::GPTZFSBOOT,
                    "-i",
                    BIOS_BOOT_INDEX,
                    &p.disk,
                ],
            )?;
        }
        let esp_s = self.target("boot/efi");
        self.runner
            .run_checked("mount", &["-t", "msdosfs", &p.esp_device(), &esp_s])?;
        // Same layout as the live medium's ESP: the graphical pre-loader
        // (when the release ships it) as the default boot file, FreeBSD's
        // loader in EFI/FREEBSD for it to chain-load. On a shared ESP the
        // default boot file is the other systems' and stays theirs.
        let has_jos_boot = self
            .target_path(dom0::JOS_BOOT_EFI.trim_start_matches('/'))
            .is_file();
        let has_ia32 = self
            .target_path(dom0::LOADER_IA32_EFI.trim_start_matches('/'))
            .is_file();
        let has_hv = self
            .target_path(dom0::JOS_HV_EFI.trim_start_matches('/'))
            .is_file();
        // The Intel Mac Startup Manager's name and icon (see docs/mac.md).
        let has_mac = dom0::MAC_FILES
            .iter()
            .all(|(src, _)| self.target_path(src.trim_start_matches('/')).is_file());
        let files = if shared {
            dom0::esp_files_shared(has_jos_boot, has_hv, has_mac && self.mac_entry_free())
        } else {
            dom0::esp_files(has_jos_boot, has_ia32, has_hv, has_mac)
        };
        let result = (|| {
            for (src, dst) in files {
                self.fs.copy(
                    &self.target_path(src.trim_start_matches('/')),
                    &self.target_path(&format!("boot/efi/{dst}")),
                )?;
            }
            Ok::<(), Error>(())
        })();
        let _ = self.runner.run("umount", &[&esp_s]);
        result?;
        self.boot_entry();
        Ok(())
    }

    /// Whether the mounted shared ESP can carry JuanitOS's Mac Startup
    /// Manager entry. Apple's boot policy prefers [`dom0::ESP_MAC_BOOT`]
    /// over the removable default, so with another system's
    /// `EFI/BOOT/BOOTX64.EFI` (a Windows or Linux installed for UEFI) the
    /// entry would take that system's place, and an existing CoreServices
    /// boot file is only replaced when an earlier JuanitOS put it there.
    /// macOS's own ESP has neither.
    fn mac_entry_free(&self) -> bool {
        let esp = self.target_path("boot/efi");
        !esp.join(dom0::ESP_DEFAULT).exists()
            && (!esp.join(dom0::ESP_MAC_BOOT).exists() || esp.join(dom0::ESP_SHARED).exists())
    }

    /// Register a firmware boot entry for the new system; harmless if the
    /// firmware/efivars are not available (e.g. under some hypervisors).
    /// `efibootmgr -c` puts the entry first; next to other systems it
    /// goes last instead, so the machine keeps booting what it did and
    /// JuanitOS is one firmware menu choice (or GRUB entry) away.
    fn boot_entry(&self) {
        let p = self.plan;
        let (part, file, last) = match p.layout().map(|l| l.esp) {
            Some(Esp::Shared(part)) => (part, dom0::ESP_SHARED, true),
            Some(Esp::New { index, .. }) => {
                (format!("{}p{index}", p.disk), dom0::ESP_DEFAULT, false)
            }
            None => (format!("{}p1", p.disk), dom0::ESP_DEFAULT, false),
        };
        let before = if last { self.boot_order(&[]) } else { None };
        let loader = format!("{part}:/{file}");
        let after = self.boot_order(&["-c", "-a", "-l", &loader, "-L", "JuanitOS"]);
        let new = after.and_then(|order| order.into_iter().next());
        if let (Some(before), Some(new)) = (before, new) {
            if !before.is_empty() && !before.contains(&new) {
                let order = [&before[..], &[new]].concat().join(",");
                let _ = self.runner.run("efibootmgr", &["-o", &order]);
            }
        }
    }

    /// `efibootmgr args`, and the `BootOrder` it prints afterwards.
    fn boot_order(&self, args: &[&str]) -> Option<Vec<String>> {
        let out = self.runner.run("efibootmgr", args).ok()?;
        out.success().then(|| parse_boot_order(&out.stdout))
    }

    pub fn accounts(&self) -> Result<()> {
        let p = self.plan;
        let target = p.target.clone();
        if let Some(pw) = &p.root_password {
            self.step("Setting root password");
            self.runner.run_with_input_checked(
                "chroot",
                &[&target, "pw", "usermod", "root", "-h", "0"],
                &format!("{pw}\n"),
            )?;
        }
        if let Some((name, pw)) = &p.user {
            self.step(&format!("Creating user {name}"));
            self.runner.run_with_input_checked(
                "chroot",
                &[
                    &target,
                    "pw",
                    "useradd",
                    name,
                    "-m",
                    "-G",
                    USER_GROUPS,
                    "-s",
                    "/bin/sh",
                    "-h",
                    "0",
                ],
                &format!("{pw}\n"),
            )?;
        }
        Ok(())
    }

    pub fn finish(&self) -> Result<()> {
        self.step("Finishing");
        self.runner.run_checked("sync", &[])?;
        println!(
            "\nJuanitOS is installed on {}. Remove the install medium and reboot.",
            self.plan.dev()
        );
        Ok(())
    }
}

fn toml_pretty(cfg: &GlobalConfig) -> Result<String> {
    toml::to_string_pretty(cfg).map_err(Error::from)
}

/// The boot entries in `efibootmgr`'s report, from its
/// `BootOrder  : 0001, 0003, 0000` line.
pub fn parse_boot_order(report: &str) -> Vec<String> {
    report
        .lines()
        .find_map(|l| l.strip_prefix("BootOrder")?.split_once(':'))
        .map(|(_, order)| {
            order
                .split(',')
                .map(str::trim)
                .filter(|e| !e.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// `/etc/fstab` for the installed system: swap and the ESP (FreeBSD 14
/// keeps it mounted at `/boot/efi`).
pub fn fstab(p: &InstallPlan) -> String {
    let mut s = String::from("# Device\t\tMountpoint\tFStype\tOptions\tDump\tPass#\n");
    if p.has_swap() {
        s.push_str(&format!("{}\t\tnone\t\tswap\tsw\t0\t0\n", p.swap_device()));
    }
    s.push_str(&format!(
        "{}\t/boot/efi\tmsdosfs\trw\t2\t2\n",
        p.esp_device()
    ));
    s
}

/// Does `dir` hold a dom0 tarball and its manifest?
pub fn dist_available(dir: &str) -> bool {
    let dir = Path::new(dir);
    dir.join(dom0::DIST_TARBALL).is_file() && dir.join(dom0::DIST_MANIFEST).is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use juanitos_core::sys::{CmdOutput, MockRunner};

    fn plan() -> InstallPlan {
        InstallPlan {
            disk: "vtbd0".into(),
            hostname: "box".into(),
            root_password: Some("secret".into()),
            user: Some(("alice".into(), "pw".into())),
            dist_dir: "/nonexistent".into(),
            pptdevs: vec![PciAddr::new(1, 0, 0), PciAddr::new(1, 0, 1)],
            encrypt: false,
            ..Default::default()
        }
    }

    const PASSPHRASE: &str = "correct horse";

    /// `p` with the disk encrypted.
    fn encrypted(p: InstallPlan) -> InstallPlan {
        InstallPlan {
            encrypt: true,
            passphrase: Some(PASSPHRASE.into()),
            ..p
        }
    }

    /// A runner that answers `geli dump` like a real volume and finds no
    /// dataset.
    fn geli_mock() -> MockRunner {
        MockRunner::new()
            .respond("zfs", &["list"], CmdOutput::failed(1, ""))
            .respond("geli", &["dump"], CmdOutput::ok(crate::crypt::tests::DUMP))
    }

    /// `plan()` next to the Linux of `disks::tests::linux_disk`.
    fn alongside(p: InstallPlan) -> InstallPlan {
        let d = crate::disks::tests::linux_disk();
        InstallPlan {
            disk: d.name.clone(),
            alongside: Some(d.free_space(std::slice::from_ref(&d)).unwrap()),
            ..p
        }
    }

    /// `plan()` on `disks::tests::linux_disk` laid out by hand: Linux
    /// deleted, a new ESP, swap and the pool in its place (and a table
    /// created, which a disk with partitions never needs, to go through
    /// every change at once).
    fn manual(p: InstallPlan) -> InstallPlan {
        let area = |start_mib, size_mib| Area {
            start_mib,
            size_mib,
        };
        InstallPlan {
            disk: "nda0".into(),
            manual: Some(Layout {
                create_table: true,
                delete: vec!["nda0p2".into(), "nda0p3".into()],
                esp: Esp::New {
                    area: area(301, 260),
                    index: 2,
                },
                swap: Some(area(561, 4096)),
                pool: area(4657, 100 * 1024),
            }),
            ..p
        }
    }

    #[test]
    fn manual_layouts_change_only_what_they_name() {
        let p = manual(plan());
        assert!(p.validate().is_ok());
        let m = MockRunner::new();
        Installer::new(&m, true, &p).partition().unwrap();
        assert_eq!(
            m.calls(),
            [
                "gpart create -s gpt nda0",
                "gpart delete -i 2 nda0",
                "gpart delete -i 3 nda0",
                "gpart add -a 1m -b 301m -s 260m -i 2 -t efi -l efiboot0 nda0",
                "gpart add -a 1m -b 561m -s 4096m -t freebsd-swap -l swap0 nda0",
                "gpart add -a 1m -b 4657m -s 102400m -t freebsd-zfs -l zfs0 nda0",
                "newfs_msdos -F 32 -c 1 /dev/gpt/efiboot0",
            ]
        );
        assert_eq!(p.esp_device(), "/dev/gpt/efiboot0");
        assert!(p.has_swap());
        assert_eq!(p.disk_note(), "nda0p2, nda0p3 WILL BE DELETED");

        // Added next to what is there: only the pool is created.
        let mut p = plan();
        p.disk = "nda0".into();
        p.manual = Some(Layout {
            create_table: false,
            delete: vec![],
            esp: Esp::Shared("nda0p1".into()),
            swap: None,
            pool: Area {
                start_mib: 205_101,
                size_mib: 306_899,
            },
        });
        let m = MockRunner::new();
        Installer::new(&m, true, &p).partition().unwrap();
        assert_eq!(
            m.calls(),
            ["gpart add -a 1m -b 205101m -s 306899m -t freebsd-zfs -l zfs0 nda0"]
        );
        assert_eq!(p.esp_device(), "/dev/nda0p1");
        assert!(!p.has_swap());
        assert!(!fstab(&p).contains("swap"));
        assert_eq!(p.disk_note(), "partitions are added, nothing is erased");
    }

    #[test]
    fn manual_layouts_are_checked() {
        let mut p = manual(plan());
        p.manual.as_mut().unwrap().pool.size_mib = 1024;
        assert!(p.validate().unwrap_err().to_string().contains("16 GiB"));
        let mut p = manual(plan());
        p.manual.as_mut().unwrap().delete = vec!["ada1p2".into()];
        let err = "ada1p2 is not a partition of nda0";
        assert_eq!(p.validate().unwrap_err().to_string(), err);
        // Nothing is deleted with a partition that is not the disk's.
        let m = MockRunner::new();
        let r = Installer::new(&m, true, &p).partition();
        assert_eq!(r.unwrap_err().to_string(), err);
        assert_eq!(m.calls(), ["gpart create -s gpt nda0"]);
    }

    #[test]
    fn a_new_esp_boots_first_without_bios_boot_code() {
        let dir = scratch("manual-esp");
        let p = manual(real_plan(&dir));
        let m = MockRunner::new();
        Installer::new(&m, false, &p).install_bootloader().unwrap();
        let calls = m.calls();
        assert!(!calls.iter().any(|c| c.starts_with("gpart")));
        assert!(calls.contains(&format!(
            "mount -t msdosfs /dev/gpt/efiboot0 {}/boot/efi",
            p.target
        )));
        assert!(dir
            .join("target/boot/efi")
            .join(dom0::ESP_DEFAULT)
            .is_file());
        let entry = format!(
            "efibootmgr -c -a -l nda0p2:/{} -L JuanitOS",
            dom0::ESP_DEFAULT
        );
        assert_eq!(calls.last(), Some(&entry));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validation() {
        assert!(plan().validate().is_ok());
        let mut p = plan();
        p.disk = "/dev/ada0".into();
        assert!(p.validate().is_err());
        let mut p = plan();
        p.user = Some(("root".into(), "x".into()));
        assert!(p.validate().is_err());
        let mut p = plan();
        p.pool = "Bad Pool".into();
        assert!(p.validate().is_err());
        // Next to other systems the swap and the pool must fit the free
        // space.
        let mut p = alongside(plan());
        assert!(p.validate().is_ok());
        p.swap_gb = 300;
        let err = p.validate().unwrap_err().to_string();
        assert!(err.contains("299.7 GiB of free space"), "{err}");
        assert!(err.contains("300 GiB of swap"), "{err}");
    }

    #[test]
    fn encryption_needs_a_good_passphrase() {
        assert!(encrypted(plan()).validate().is_ok());
        // Encryption is the default, and asks for its passphrase.
        let p = InstallPlan {
            passphrase: None,
            ..encrypted(plan())
        };
        let err = p.validate().unwrap_err().to_string();
        assert!(err.contains("needs a passphrase"), "{err}");
        assert!(InstallPlan::default().encrypt);
        for bad in ["short", "pa\u{df}word-long", &"x".repeat(129)] {
            let p = InstallPlan {
                passphrase: Some(bad.into()),
                ..encrypted(plan())
            };
            assert!(p.validate().is_err(), "{bad:?}");
        }
        // Without encryption the passphrase is not looked at.
        let p = InstallPlan {
            passphrase: Some("x".into()),
            ..plan()
        };
        assert!(p.validate().is_ok());
    }

    #[test]
    fn encrypted_plans_use_the_geli_providers() {
        let p = plan();
        assert_eq!(p.pool_device(), "/dev/gpt/zfs0");
        assert_eq!(p.swap_device(), "/dev/gpt/swap0");
        assert_eq!(p.encryption_note(), "none");
        assert!(p.summary().contains("encrypt   none\n"));
        assert!(!p.dom0_options().encrypted);
        let p = encrypted(plan());
        assert_eq!(p.pool_device(), "/dev/gpt/zfs0.eli");
        assert_eq!(p.swap_device(), "/dev/gpt/swap0.eli");
        assert!(p.dom0_options().encrypted);
        let summary = p.summary();
        assert!(
            summary.contains("encrypt   AES-256 (GELI and ZFS)"),
            "{summary}"
        );
        assert!(!summary.contains(PASSPHRASE), "{summary}");
        // The swap of /etc/fstab is encrypted with a key of each boot.
        assert!(fstab(&p).contains("/dev/gpt/swap0.eli\t\tnone\t\tswap"));
        assert!(!fstab(&p).contains("swap0\t"));
    }

    #[test]
    fn alongside_partitions_only_the_free_space() {
        let p = alongside(plan());
        let m = MockRunner::new();
        Installer::new(&m, true, &p).partition().unwrap();
        assert_eq!(
            m.calls(),
            [
                "gpart add -a 1m -b 205101m -s 4096m -t freebsd-swap -l swap0 nda0",
                "gpart add -a 1m -b 209197m -s 302803m -t freebsd-zfs -l zfs0 nda0",
            ]
        );
        let p = InstallPlan { swap_gb: 0, ..p };
        let m = MockRunner::new();
        Installer::new(&m, true, &p).partition().unwrap();
        assert_eq!(
            m.calls(),
            ["gpart add -a 1m -b 205101m -s 306899m -t freebsd-zfs -l zfs0 nda0"]
        );
        // The shared ESP is mounted by its device, in fstab too.
        assert_eq!(p.esp_device(), "/dev/nda0p1");
        assert!(fstab(&p).contains("/dev/nda0p1\t/boot/efi"));
        assert!(p.summary().contains("299.7 GiB free, nothing is erased"));
    }

    #[test]
    fn alongside_shares_the_esp_and_keeps_the_boot_order() {
        let dir = scratch("alongside");
        let p = alongside(real_plan(&dir));
        std::fs::write(dir.join("target/boot/jos-boot.efi"), b"boot").unwrap();
        std::fs::write(dir.join("target/boot/jos-hv.efi"), b"hv").unwrap();
        std::fs::write(dir.join("target/boot/loader_ia32.efi"), b"ia32").unwrap();
        let m = MockRunner::new()
            .respond(
                "efibootmgr",
                &[],
                CmdOutput::ok("BootCurrent: 0001\nBootOrder  : 0001, 0003\n"),
            )
            .respond(
                "efibootmgr",
                &["-c"],
                CmdOutput::ok("BootCurrent: 0001\nBootOrder  : 0005, 0001, 0003\n"),
            );
        Installer::new(&m, false, &p).install_bootloader().unwrap();
        let calls = m.calls();
        assert!(!calls.iter().any(|c| c.starts_with("gpart")), "{calls:?}");
        assert!(calls.contains(&format!(
            "mount -t msdosfs /dev/nda0p1 {}/boot/efi",
            p.target
        )));
        let esp = dir.join("target/boot/efi");
        assert!(esp.join(dom0::ESP_SHARED).is_file());
        assert!(esp.join(dom0::ESP_LOADER).is_file());
        assert!(esp.join(dom0::ESP_HV).is_file());
        assert!(!esp.join("EFI/BOOT").exists(), "the other systems' default");
        let tail = &calls[calls.len() - 3..];
        assert_eq!(
            tail,
            [
                "efibootmgr",
                "efibootmgr -c -a -l nda0p1:/EFI/JUANITOS/BOOTX64.EFI -L JuanitOS",
                "efibootmgr -o 0001,0003,0005",
            ]
        );

        // No reorder when the firmware has no variables (two ways), when
        // there was no order to keep, or when the entry did not move.
        let orders = |m: MockRunner| {
            Installer::new(&m, false, &p).install_bootloader().unwrap();
            let calls = m.calls();
            assert!(
                !calls.iter().any(|c| c.starts_with("efibootmgr -o")),
                "{calls:?}"
            );
            calls.iter().filter(|c| c.starts_with("efibootmgr")).count()
        };
        assert_eq!(orders(MockRunner::new().missing("efibootmgr")), 2);
        assert_eq!(
            orders(MockRunner::new().respond(
                "efibootmgr",
                &[],
                CmdOutput::failed(1, "no efivars")
            )),
            2
        );
        assert_eq!(orders(MockRunner::new()), 2);
        let same = MockRunner::new().respond(
            "efibootmgr",
            &[],
            CmdOutput::ok("BootOrder  : 0001, 0003\n"),
        );
        assert_eq!(orders(same), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn macs_list_juanitos_unless_another_system_owns_the_entry() {
        let dir = scratch("mac");
        let p = alongside(real_plan(&dir));
        let put = |rel: &str, content: &[u8]| {
            let path = dir.join("target").join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        };
        put("boot/jos-boot.efi", b"jos-boot");
        let esp = dir.join("target/boot/efi");
        let mac_boot = esp.join(dom0::ESP_MAC_BOOT);
        let install = || {
            Installer::new(&MockRunner::new(), false, &p)
                .install_bootloader()
                .unwrap();
        };
        // Without the artwork in the root there is no Mac entry.
        install();
        assert!(!mac_boot.exists());
        for (src, _) in dom0::MAC_FILES {
            put(src.trim_start_matches('/'), src.as_bytes());
        }
        // macOS's ESP: neither a removable default nor a CoreServices file.
        install();
        assert_eq!(std::fs::read(&mac_boot).unwrap(), b"jos-boot");
        for (src, dst) in dom0::MAC_FILES {
            assert_eq!(std::fs::read(esp.join(dst)).unwrap(), src.as_bytes());
        }
        // Reinstalled: the entry is JuanitOS's own and gets updated.
        put("boot/jos-boot.efi", b"jos-boot 2");
        install();
        assert_eq!(std::fs::read(&mac_boot).unwrap(), b"jos-boot 2");
        // Someone else's CoreServices boot file stays.
        std::fs::remove_file(esp.join(dom0::ESP_SHARED)).unwrap();
        put("boot/efi/System/Library/CoreServices/boot.efi", b"darwin");
        install();
        assert_eq!(std::fs::read(&mac_boot).unwrap(), b"darwin");
        // So does a UEFI Windows or Linux the picker would lose.
        std::fs::remove_file(&mac_boot).unwrap();
        put("boot/efi/EFI/BOOT/BOOTX64.EFI", b"windows");
        install();
        assert!(!mac_boot.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn boot_order_parsing() {
        assert_eq!(
            parse_boot_order(
                "BootCurrent: 0001\nTimeout    : 2 seconds\nBootOrder  : 0001, 0003, 0000\n"
            ),
            ["0001", "0003", "0000"]
        );
        assert_eq!(parse_boot_order("BootOrder: 0001,0003\n"), ["0001", "0003"]);
        assert_eq!(parse_boot_order("BootOrder  : \n"), Vec::<String>::new());
        assert_eq!(
            parse_boot_order("BootCurrent: 0001\n"),
            Vec::<String>::new()
        );
        assert_eq!(parse_boot_order("BootOrder\n"), Vec::<String>::new());
    }

    #[test]
    fn partition_and_pool_commands() {
        let p = plan();
        let m = MockRunner::new().respond("zfs", &["list"], CmdOutput::failed(1, ""));
        let inst = Installer::new(&m, true, &p);
        inst.partition().unwrap();
        inst.create_pool().unwrap();
        let calls = m.calls();
        assert_eq!(calls[0], "gpart destroy -F vtbd0");
        assert_eq!(calls[1], "gpart create -s gpt vtbd0");
        assert_eq!(calls[2], "gpart add -a 4k -s 260M -t efi -l efiboot0 vtbd0");
        assert_eq!(
            calls[3],
            "gpart add -a 4k -s 512k -t freebsd-boot -l gptboot0 vtbd0"
        );
        assert_eq!(
            calls[4],
            "gpart add -a 1m -s 4G -t freebsd-swap -l swap0 vtbd0"
        );
        assert_eq!(calls[5], "gpart add -a 1m -t freebsd-zfs -l zfs0 vtbd0");
        assert!(calls
            .iter()
            .any(|c| c.starts_with("zpool create -f -o altroot=/mnt")
                && c.ends_with("zroot /dev/gpt/zfs0")));
        assert!(calls.contains(&"zfs mount zroot/ROOT/default".to_string()));
        assert!(calls.contains(&"zpool set bootfs=zroot/ROOT/default zroot".to_string()));
        assert!(calls.contains(&"zfs create -p zroot/juanitos/qubes".to_string()));
        assert!(calls.contains(&"zfs create -p zroot/juanitos/templates".to_string()));
    }

    #[test]
    fn no_swap_skips_swap_partition_and_fstab_entry() {
        let mut p = plan();
        p.swap_gb = 0;
        let m = MockRunner::new();
        Installer::new(&m, true, &p).partition().unwrap();
        assert!(!m.calls().iter().any(|c| c.contains("freebsd-swap")));
        assert!(!fstab(&p).contains("swap"));
        assert!(fstab(&plan()).contains("/dev/gpt/swap0"));
        assert!(fstab(&plan()).contains("/boot/efi"));
    }

    #[test]
    fn an_encrypted_pool_is_made_on_the_geli_volume() {
        let dir = scratch("encrypted-pool");
        let p = encrypted(real_plan(&dir));
        let m = geli_mock();
        Installer::new(&m, false, &p).create_pool().unwrap();
        let calls = m.calls();
        assert_eq!(
            calls[..4],
            [
                "kldload -n aesni",
                "geli init -b -g -e AES-XTS -l 256 -s 4096 -B none -J - /dev/gpt/zfs0",
                "geli attach -j - /dev/gpt/zfs0",
                "geli dump /dev/gpt/zfs0",
            ]
        );
        assert!(calls[4].starts_with("zpool create -f -o altroot="));
        assert!(calls[4].ends_with("zroot /dev/gpt/zfs0.eli"));
        // The passphrase travels on stdin, never in a command line.
        assert!(!calls.iter().any(|c| c.contains(PASSPHRASE)));

        // The key: derived from the passphrase and the volume's header,
        // readable by root alone, in the root dataset before any
        // encrypted dataset is made.
        let key_file = Path::new(&p.target).join("etc/zfs/juanitos.key");
        assert_eq!(
            std::fs::read_to_string(&key_file).unwrap(),
            crate::crypt::derive_zfs_key(PASSPHRASE, &crate::crypt::tests::meta())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&key_file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o400);
        }

        let key = format!("file://{}/etc/zfs/juanitos.key", p.target);
        let enc = format!("-o encryption=aes-256-gcm -o keyformat=hex -o keylocation={key}");
        let create = |args: &str| format!("zfs create {args}");
        let encrypted_creates: Vec<String> = [
            create(&format!("{enc} -o mountpoint=/home zroot/home")),
            create(&format!(
                "{enc} -o mountpoint=/tmp -o exec=on -o setuid=off zroot/tmp"
            )),
            create(&format!(
                "{enc} -o mountpoint=/var -o canmount=off zroot/var"
            )),
            create(&format!("{enc} zroot/juanitos")),
        ]
        .into();
        let position = |call: &str| {
            let at = calls.iter().position(|c| c == call);
            assert!(at.is_some(), "{call} not run, in {calls:?}");
            at.unwrap_or_default()
        };
        let mounted = position("zfs mount zroot/ROOT/default");
        for call in &encrypted_creates {
            assert!(position(call) > mounted, "{call}");
        }
        assert_eq!(
            calls.iter().filter(|c| c.contains("encryption=")).count(),
            encrypted_creates.len(),
            "only the roots are encrypted: {calls:?}"
        );
        // The root, the public trees and var's children are not made with
        // a key of their own.
        for plain in [
            "zfs create -o mountpoint=none zroot/ROOT",
            "zfs create -o mountpoint=/usr -o canmount=off zroot/usr",
            "zfs create -o exec=off -o setuid=off zroot/var/log",
        ] {
            position(plain);
        }
        // The qubes' root is there before `Storage::init` looks for it.
        assert!(
            position(&create(&format!("{enc} zroot/juanitos")))
                < position("zfs create -p zroot/juanitos/qubes")
        );
        // The key's place in the installed system.
        let tail: Vec<&str> = calls[calls.len() - 4..]
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(
            tail,
            [
                "zfs set keylocation=file:///etc/zfs/juanitos.key zroot/home",
                "zfs set keylocation=file:///etc/zfs/juanitos.key zroot/tmp",
                "zfs set keylocation=file:///etc/zfs/juanitos.key zroot/var",
                "zfs set keylocation=file:///etc/zfs/juanitos.key zroot/juanitos",
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unencrypted_pool_has_no_keys() {
        let p = plan();
        let m = geli_mock();
        Installer::new(&m, true, &p).create_pool().unwrap();
        let calls = m.calls();
        assert!(!calls.iter().any(|c| {
            c.starts_with("geli")
                || c.starts_with("kldload")
                || c.contains("encryption")
                || c.contains("keylocation")
        }));
        assert!(calls.iter().any(|c| c.ends_with("zroot /dev/gpt/zfs0")));
    }

    #[test]
    fn encrypting_needs_the_passphrase_and_a_readable_header() {
        // The plan was not validated: nothing is run without a passphrase.
        let p = InstallPlan {
            passphrase: None,
            ..encrypted(plan())
        };
        let m = geli_mock();
        let err = Installer::new(&m, true, &p).create_pool().unwrap_err();
        assert!(err.to_string().contains("needs a passphrase"), "{err}");
        assert!(m.calls().is_empty());

        // A dry run has no volume to dump: a stand-in header goes through
        // the same commands.
        let p = encrypted(plan());
        let m = MockRunner::new();
        Installer::new(&m, true, &p).create_pool().unwrap();
        let calls = m.calls();
        assert!(calls.contains(&"geli dump /dev/gpt/zfs0".to_string()));
        assert!(calls.iter().any(|c| c.ends_with("zroot /dev/gpt/zfs0.eli")));

        // A real one that cannot be read stops before a pool is made on it.
        let dir = scratch("unreadable-header");
        let p = encrypted(real_plan(&dir));
        let m = MockRunner::new();
        let err = Installer::new(&m, false, &p).create_pool().unwrap_err();
        assert!(err.to_string().contains("geli dump"), "{err}");
        assert_eq!(m.calls().last().unwrap(), "geli dump /dev/gpt/zfs0");
        assert!(!m.calls().iter().any(|c| c.starts_with("zpool")));

        // The key cannot be written: no dataset is made without it.
        let key_file = Path::new(&p.target).join("etc/zfs/juanitos.key");
        std::fs::create_dir_all(&key_file).unwrap();
        let m = geli_mock();
        assert!(Installer::new(&m, false, &p).create_pool().is_err());
        assert_eq!(m.calls().last().unwrap(), "zfs mount zroot/ROOT/default");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn accounts_go_through_chroot_and_stdin() {
        let p = plan();
        let m = MockRunner::new();
        Installer::new(&m, true, &p).accounts().unwrap();
        let calls = m.calls();
        assert_eq!(calls[0], "chroot /mnt pw usermod root -h 0");
        assert_eq!(
            calls[1],
            "chroot /mnt pw useradd alice -m -G wheel,video,operator -s /bin/sh -h 0"
        );
        // The password itself never shows up in argv.
        assert!(calls.iter().all(|c| !c.contains("secret")));
        // Without a root password (a plan from elsewhere), root is left alone.
        let p = InstallPlan {
            root_password: None,
            ..plan()
        };
        let m = MockRunner::new();
        Installer::new(&m, true, &p).accounts().unwrap();
        assert_eq!(m.calls().len(), 1);
        assert!(m.calls()[0].contains("useradd alice"));
    }

    #[test]
    fn extract_uses_tarball_from_dist_dir() {
        let p = plan();
        let m = MockRunner::new();
        Installer::new(&m, true, &p).extract().unwrap();
        assert_eq!(
            m.calls()[0],
            "tar -xpf /nonexistent/juanitos-dom0.txz -C /mnt --unlink"
        );
    }

    #[test]
    fn extract_copies_the_template_images_into_the_cache() {
        let dir = scratch("images");
        let p = real_plan(&dir);
        let images = Path::new(&p.dist_dir).join(dom0::DIST_IMAGES);
        std::fs::create_dir_all(&images).unwrap();
        std::fs::write(images.join("fbsd15-net.checksums"), b"sums").unwrap();
        std::fs::write(images.join("image.raw.xz"), b"image").unwrap();
        let m = MockRunner::new();
        Installer::new(&m, false, &p).extract().unwrap();
        let cache = Path::new(&p.target).join("var/cache/juanitos/images");
        assert_eq!(std::fs::read(cache.join("image.raw.xz")).unwrap(), b"image");
        assert_eq!(
            std::fs::read(cache.join("fbsd15-net.checksums")).unwrap(),
            b"sums"
        );
        // A file where the cache goes stops the install.
        std::fs::remove_dir_all(&cache).unwrap();
        std::fs::write(&cache, b"").unwrap();
        assert!(Installer::new(&m, false, &p).extract().is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_with_reports_every_step_in_order() {
        let p = plan();
        let m = MockRunner::new().respond("zfs", &["list"], CmdOutput::failed(1, ""));
        let mut seen = Vec::new();
        let dir = std::env::temp_dir().join(format!("jos-install-run-{}", std::process::id()));
        let p = InstallPlan {
            target: dir.to_string_lossy().into_owned(),
            ..p
        };
        Installer::new(&m, true, &p)
            .run_with("report", &mut |e| seen.push(e))
            .unwrap();
        assert_eq!(seen.len(), STEP_TITLES.len() + 1);
        for (i, e) in seen.iter().take(STEP_TITLES.len()).enumerate() {
            assert_eq!(
                *e,
                Progress::Step {
                    index: i,
                    total: STEP_TITLES.len(),
                    title: STEP_TITLES[i].to_string()
                }
            );
        }
        assert_eq!(seen.last(), Some(&Progress::Done));
        let calls = m.calls();
        assert!(calls.iter().any(|c| c.starts_with("tar -xpf")));
        assert!(calls.iter().any(|c| c.starts_with("efibootmgr -c")));
        assert_eq!(calls.last().map(String::as_str), Some("sync"));
        // Same sequence without a progress sink.
        Installer::new(&MockRunner::new(), true, &p)
            .run("r")
            .unwrap();
    }

    #[test]
    fn failing_step_stops_the_run() {
        let p = plan();
        let m = MockRunner::new().respond("gpart", &["create"], CmdOutput::failed(1, "busy"));
        let mut seen = Vec::new();
        let err = Installer::new(&m, true, &p)
            .run_with("", &mut |e| seen.push(e))
            .unwrap_err();
        assert!(err.to_string().contains("busy"), "{err}");
        let titles: Vec<&str> = STEP_TITLES.iter().take(2).copied().collect();
        let started: Vec<Progress> = titles
            .iter()
            .enumerate()
            .map(|(index, title)| Progress::Step {
                index,
                total: STEP_TITLES.len(),
                title: title.to_string(),
            })
            .collect();
        assert_eq!(seen, started, "stopped in partitioning");
        assert!(!m.calls().iter().any(|c| c.starts_with("zpool")));
    }

    /// A scratch directory for one test, created empty.
    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jos-install-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A plan for a real (not dry) run: a verified dist directory and a
    /// target root holding the boot loader the ESP gets.
    fn real_plan(dir: &Path) -> InstallPlan {
        let dist = dir.join("dist");
        std::fs::create_dir_all(&dist).unwrap();
        std::fs::write(dist.join(dom0::DIST_TARBALL), b"dom0").unwrap();
        let mut manifest = DistManifest::default();
        manifest.add(
            juanitos_core::release::sha256_bytes(b"dom0"),
            4,
            dom0::DIST_TARBALL.to_string(),
        );
        std::fs::write(dist.join(dom0::DIST_MANIFEST), manifest.render()).unwrap();
        let target = dir.join("target");
        std::fs::create_dir_all(target.join("boot")).unwrap();
        std::fs::write(target.join("boot/loader.efi"), b"efi").unwrap();
        InstallPlan {
            dist_dir: dist.to_string_lossy().into_owned(),
            target: target.to_string_lossy().into_owned(),
            ..plan()
        }
    }

    #[test]
    fn every_failing_command_stops_the_install() {
        let dir = scratch("fail-each");
        // No dataset exists yet, so every one is created.
        let mock = geli_mock;
        // Failures the installer shrugs off: no partition table to destroy
        // yet, the ESP already unmounted, no EFI variables, no AES module
        // to load (the cipher runs in software), and existence queries
        // answering "not there".
        let tolerated = |c: &str| {
            [
                "gpart destroy",
                "umount",
                "efibootmgr",
                "zfs list",
                "kldload",
            ]
            .iter()
            .any(|t| c.starts_with(t))
        };
        for p in [
            real_plan(&dir),
            alongside(real_plan(&dir)),
            manual(real_plan(&dir)),
            encrypted(real_plan(&dir)),
            encrypted(manual(real_plan(&dir))),
        ] {
            let m = mock();
            Installer::new(&m, false, &p).run("").unwrap();
            let calls = m.calls();
            for (n, call) in calls.iter().enumerate() {
                let m = mock().fail_call(n);
                let r = Installer::new(&m, false, &p).run("");
                if tolerated(call) {
                    assert!(r.is_ok(), "{call}: {r:?}");
                } else {
                    let err = r.unwrap_err().to_string();
                    assert!(err.contains("mock failure"), "{call}: {err}");
                    assert_eq!(m.calls().len(), n + 1, "{call}: nothing runs after it");
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_unwritable_file_stops_the_configuration() {
        let blocked = [
            "etc/rc.conf",
            "boot/loader.conf",
            "etc/fstab",
            "boot/efi/",
            "boot/zfs/",
            "usr/local/etc/juanitos/jos.toml",
            "usr/local/etc/juanitos/qubes/",
            "usr/local/etc/juanitos/install-report.txt",
        ];
        for rel in blocked {
            let dir = scratch("blocked");
            let p = InstallPlan {
                target: dir.to_string_lossy().into_owned(),
                ..plan()
            };
            // A directory where a file goes, a file where a directory goes.
            let path = dir.join(rel.trim_end_matches('/'));
            if rel.ends_with('/') {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, b"").unwrap();
            } else {
                std::fs::create_dir_all(&path).unwrap();
            }
            let m = MockRunner::new();
            assert!(
                Installer::new(&m, false, &p).configure("").is_err(),
                "{rel}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_broken_dist_or_root_is_reported() {
        let dir = scratch("broken");
        let p = real_plan(&dir);
        let m = MockRunner::new();
        // Not text at all.
        std::fs::write(
            Path::new(&p.dist_dir).join(dom0::DIST_MANIFEST),
            b"\xff\xfe",
        )
        .unwrap();
        let err = Installer::new(&m, false, &p).verify_dist().unwrap_err();
        assert!(err.to_string().contains("UTF-8"), "{err}");
        // No boot loader in the extracted root: nothing for the ESP, and
        // the ESP is unmounted all the same.
        std::fs::remove_file(Path::new(&p.target).join("boot/loader.efi")).unwrap();
        assert!(Installer::new(&m, false, &p).install_bootloader().is_err());
        let last = m.calls().pop().unwrap();
        assert!(last.starts_with("umount "), "{last}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_plan_runs_nothing() {
        let mut p = plan();
        p.disk.clear();
        let m = MockRunner::new();
        assert!(Installer::new(&m, true, &p).run("").is_err());
        assert!(m.calls().is_empty());
        let mut p = plan();
        p.hostname.clear();
        assert!(p.validate().is_err());
        let mut p = plan();
        p.user = Some((String::new(), "x".into()));
        assert!(p.validate().is_err());
    }

    #[test]
    fn dist_detection_and_verification() {
        let dir = std::env::temp_dir().join(format!("jos-install-dist-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_string_lossy().into_owned();
        assert!(!dist_available(&d));
        // Real run without a MANIFEST: a clear error.
        let p = InstallPlan {
            dist_dir: d.clone(),
            ..plan()
        };
        let m = MockRunner::new();
        let err = Installer::new(&m, false, &p).verify_dist().unwrap_err();
        assert!(err.to_string().contains("live medium"), "{err}");
        // With a tarball and a matching manifest it verifies.
        let tarball = dir.join(dom0::DIST_TARBALL);
        std::fs::write(&tarball, b"dom0").unwrap();
        let mut manifest = DistManifest::default();
        manifest.add(
            juanitos_core::release::sha256_bytes(b"dom0"),
            4,
            dom0::DIST_TARBALL.to_string(),
        );
        std::fs::write(dir.join(dom0::DIST_MANIFEST), manifest.render()).unwrap();
        assert!(dist_available(&d));
        Installer::new(&m, false, &p).verify_dist().unwrap();
        // Tampered tarball: rejected.
        std::fs::write(&tarball, b"evil").unwrap();
        assert!(Installer::new(&m, false, &p).verify_dist().is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn configure_writes_the_system_files() {
        let dir = std::env::temp_dir().join(format!("jos-install-cfg-{}", std::process::id()));
        let p = InstallPlan {
            target: dir.to_string_lossy().into_owned(),
            ..plan()
        };
        let m = MockRunner::new();
        let inst = Installer::new(&m, false, &p);
        inst.configure("doctor says ok").unwrap();
        let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).unwrap();
        assert!(read("etc/rc.conf").contains("hostname=\"box\""));
        assert!(read("etc/rc.conf").contains("jos_login_enable=\"YES\""));
        assert!(read("boot/loader.conf").contains("zfs_load=\"YES\""));
        assert!(read("boot/loader.conf").contains("\npptdevs=\"1/0/0 1/0/1\"\n"));
        assert!(read("etc/fstab").contains("/boot/efi"));
        // The login screen has a VT of its own: the base's ttys/gettytab
        // stay as FreeBSD ships them.
        assert!(!dir.join("etc/ttys").exists());
        assert!(!dir.join("etc/gettytab").exists());
        assert!(read("usr/local/etc/juanitos/jos.toml").contains("zroot"));
        assert_eq!(
            read("usr/local/etc/juanitos/install-report.txt"),
            "doctor says ok"
        );
        assert!(dir.join("usr/local/etc/juanitos/qubes").is_dir());
        assert!(m
            .calls()
            .iter()
            .any(|c| c.starts_with("cp /tmp/zpool.cache")));

        // Boot loader: the ESP gets loader.efi (no jos-boot.efi in this root).
        std::fs::create_dir_all(dir.join("boot")).unwrap();
        std::fs::write(dir.join("boot/loader.efi"), b"efi").unwrap();
        inst.install_bootloader().unwrap();
        let calls = m.calls();
        assert!(calls.iter().any(|c| c.starts_with("mount -t msdosfs")));
        assert!(calls.iter().any(|c| c.starts_with("umount")));
        assert!(calls
            .iter()
            .any(|c| c == "gpart bootcode -b /boot/pmbr -p /boot/gptzfsboot -i 2 vtbd0"));
        assert!(dir.join("boot/efi").join(dom0::ESP_DEFAULT).is_file());
        assert!(!dir.join("boot/efi").join(dom0::ESP_IA32).exists());
        // A base with loader_ia32.efi also boots 32-bit UEFI firmware.
        std::fs::write(dir.join("boot/loader_ia32.efi"), b"ia32").unwrap();
        inst.install_bootloader().unwrap();
        assert!(dir.join("boot/efi").join(dom0::ESP_IA32).is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn console_only_installs_have_no_login_screen() {
        let dir = std::env::temp_dir().join(format!("jos-install-nogui-{}", std::process::id()));
        let p = InstallPlan {
            target: dir.to_string_lossy().into_owned(),
            gui: false,
            keymap: Some("fr.macbook".into()),
            ..plan()
        };
        let m = MockRunner::new();
        Installer::new(&m, false, &p)
            .configure("doctor says ok")
            .unwrap();
        let rc = std::fs::read_to_string(dir.join("etc/rc.conf")).unwrap();
        assert!(!rc.contains("jos_login_enable"));
        // The keyboard layout chosen in the installer is the console's.
        assert!(rc.contains("keymap=\"fr.macbook\""), "{rc}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summary_mentions_disk_and_gui() {
        let s = plan().summary();
        assert!(s.contains("/dev/vtbd0"));
        assert!(s.contains("COSMIC"));
        assert!(s.contains("alice"));
        assert!(s.contains("passthru  1/0/0 1/0/1\n"), "{s}");
        assert!(s.contains("keyboard  us\n"), "{s}");
        let french = InstallPlan {
            keymap: Some("fr.macbook".into()),
            ..plan()
        };
        assert!(french.summary().contains("keyboard  fr.macbook\n"));
        let none = InstallPlan {
            pptdevs: Vec::new(),
            ..plan()
        };
        assert!(none.summary().contains("passthru  none\n"));
    }
}
